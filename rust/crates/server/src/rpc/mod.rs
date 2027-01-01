//! The RPC methods a signed-in socket may call.
//!
//! The method table (`methods.rs`) is generated from the TypeScript contracts,
//! so the tags, the permission each needs, and which ones stream cannot drift
//! from what the clients were built against.

#[rustfmt::skip]
mod methods;
mod git;

use std::future::Future;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use wire_rpc::{Call, Failure, Router, StreamItem, UnaryResult};

pub use methods::{LEGACY_SCOPE_PARENTS, METHODS};

use crate::assets::Assets;
use crate::auth::http::{Auth, Session};
use crate::auth::sessions::Change;
use crate::auth::{access, now_millis, to_iso};
use crate::commands::launch::Launcher;
use crate::commands::{self, Commands};
use crate::config_stream;
use crate::contract_data::check_payload;
use crate::device_hosts;
use crate::environment::Environment;
use crate::lifecycle::Lifecycle;
use crate::live::Hub;
use crate::project_file;
use crate::providers;
use crate::settings::{self, SettingsClient, scopes};
use crate::shell::{self, ShellStore};
use crate::thread;
use crate::trace_diagnostics;
use crate::vcs::live::Statuses;
use crate::workspace::Workspaces;

/// Who is calling: the signed-in session, and what its client can decode.
#[derive(Clone)]
pub struct Caller {
    pub session: Session,
    pub settings_client: SettingsClient,
    /// Kept by everything done for this connection, and gone with it.
    pub connection: Arc<()>,
}

pub struct Method {
    pub tag: &'static str,
    /// The permission a session needs to call it.
    pub scope: &'static str,
    pub stream: bool,
}

pub fn method(tag: &str) -> Option<&'static Method> {
    METHODS
        .binary_search_by(|method| method.tag.cmp(tag))
        .ok()
        .map(|index| &METHODS[index])
}

/// The original scope a fine-grained permission grew out of.
pub(crate) fn legacy_scope(permission: &str) -> &str {
    LEGACY_SCOPE_PARENTS
        .iter()
        .find(|(scope, _)| *scope == permission)
        .map_or(permission, |(_, parent)| *parent)
}

/// The typed error a client gets when its session lacks a permission. It names
/// the original scope too, for clients that predate fine-grained permissions.
pub fn authorization_error(required: &str) -> Value {
    json!({
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {required}."),
        "requiredScope": legacy_scope(required),
        "requiredPermission": required,
    })
}

pub fn authorize(session: &Session, method: &Method) -> Result<(), Failure> {
    require(session, method.scope)
}

/// Refuses a session without a permission. A few calls need more than their
/// method does, for what they carry.
fn require(session: &Session, permission: &str) -> Result<(), Failure> {
    match session.scopes.iter().any(|scope| scope == permission) {
        true => Ok(()),
        false => Err(Failure::Fail(authorization_error(permission))),
    }
}

fn require_all(session: &Session, permissions: &[&str]) -> Result<(), Failure> {
    let mut permissions = permissions.iter();
    permissions.try_for_each(|permission| require(session, permission))
}

/// A payload as its contract reads it, or why it cannot be read.
fn decoded(tag: &str, payload: &Value) -> Result<Value, Failure> {
    settings::payload(tag, payload).map_err(|reason| Failure::Die(reason.into()))
}

/// With `T3CODE_TRACE_RPC=1`, prints each call a client makes: the quickest
/// way to see what a client needs that is not ported yet. Only the names of
/// what it carries, as the values can hold keys and tokens.
fn trace(tag: &str, call: &Call) {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("T3CODE_TRACE_RPC").is_some());
    if *ENABLED {
        let fields = call.payload.as_object().into_iter().flatten();
        let names: Vec<&str> = fields.map(|(name, _)| name.as_str()).collect();
        eprintln!("rpc {tag} {}", names.join(","));
    }
}

/// Builds the router. A method can only be registered under a tag the
/// contract knows, and its permission check cannot be left out.
pub struct Methods {
    router: Router<Caller>,
    registered: Vec<&'static str>,
}

impl Methods {
    pub fn new() -> Self {
        Self {
            router: Router::new(),
            registered: Vec::new(),
        }
    }

    pub fn unary<F, Fut>(self, tag: &'static str, handler: F) -> Self
    where
        F: Fn(Caller, Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UnaryResult> + Send + 'static,
    {
        self.unary_after(authorize, tag, handler)
    }

    /// Registers a method that checks the permission itself, because which one
    /// it takes depends on what is sent.
    fn unary_by_payload<F, Fut>(self, tag: &'static str, handler: F) -> Self
    where
        F: Fn(Caller, Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UnaryResult> + Send + 'static,
    {
        self.unary_after(|_, _| Ok(()), tag, handler)
    }

    fn unary_after<F, Fut>(
        mut self,
        authorize: fn(&Session, &Method) -> Result<(), Failure>,
        tag: &'static str,
        handler: F,
    ) -> Self
    where
        F: Fn(Caller, Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UnaryResult> + Send + 'static,
    {
        let method = method(tag).unwrap_or_else(|| panic!("{tag} is not in the contract"));
        assert!(
            !method.stream,
            "{tag} is a streaming method in the contract"
        );
        self.registered.push(tag);
        self.router = self.router.unary(tag, move |caller: Caller, call| {
            trace(tag, &call);
            let outcome = authorize(&caller.session, method).map(|()| handler(caller, call));
            async move {
                match outcome {
                    Ok(running) => running.await,
                    Err(denied) => Err(denied),
                }
            }
        });
        self
    }

    /// Registers a method that answers with a stream. A caller without the
    /// permission gets the denial as the stream's end.
    pub fn stream<F, S>(self, tag: &'static str, open: F) -> Self
    where
        F: Fn(Caller, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        self.stream_after(authorize, tag, open)
    }

    /// As `unary_by_payload`, for a stream.
    fn stream_by_payload<F, S>(self, tag: &'static str, open: F) -> Self
    where
        F: Fn(Caller, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        self.stream_after(|_, _| Ok(()), tag, open)
    }

    fn stream_after<F, S>(
        mut self,
        authorize: fn(&Session, &Method) -> Result<(), Failure>,
        tag: &'static str,
        open: F,
    ) -> Self
    where
        F: Fn(Caller, Call) -> S + Send + Sync + 'static,
        S: Stream<Item = StreamItem> + Send + 'static,
    {
        let method = method(tag).unwrap_or_else(|| panic!("{tag} is not in the contract"));
        assert!(method.stream, "{tag} answers once in the contract");
        self.registered.push(tag);
        self.router = self.router.stream(tag, move |caller: Caller, call| {
            trace(tag, &call);
            match authorize(&caller.session, method) {
                Ok(()) => open(caller, call).left_stream(),
                Err(denied) => futures::stream::iter([Err(denied)]).right_stream(),
            }
        });
        self
    }

    /// Registers a method that only reads the state database.
    pub fn read(
        self,
        tag: &'static str,
        store: &Arc<ShellStore>,
        read: fn(&ShellStore, &Value) -> UnaryResult,
    ) -> Self {
        let store = store.clone();
        self.unary(tag, move |_caller, call| {
            let store = store.clone();
            blocking(move || {
                check_payload(tag, &call.payload)?;
                read(&store, &call.payload)
            })
        })
    }

    /// Finishes the router. Contract methods with no handler yet still check
    /// the caller's permission, then say plainly that they are not ported.
    pub fn build(mut self) -> Router<Caller> {
        for method in METHODS
            .iter()
            .filter(|method| !self.registered.contains(&method.tag))
        {
            let pending = move |session: &Session| {
                authorize(session, method).err().unwrap_or_else(|| {
                    Failure::Die(
                        format!("{} is not ported to the Rust server yet.", method.tag).into(),
                    )
                })
            };
            self.router = if method.stream {
                self.router.stream(method.tag, move |caller: Caller, call| {
                    trace(method.tag, &call);
                    futures::stream::iter([Err(pending(&caller.session))])
                })
            } else {
                self.router.unary(method.tag, move |caller: Caller, call| {
                    trace(method.tag, &call);
                    let failure = pending(&caller.session);
                    async move { Err(failure) }
                })
            };
        }
        self.router
    }
}

impl Default for Methods {
    fn default() -> Self {
        Self::new()
    }
}

/// What the methods read from.
#[derive(Clone)]
pub struct Services {
    pub auth: Arc<Auth>,
    pub environment: Arc<Environment>,
    pub shell: Arc<ShellStore>,
    pub hub: Arc<Hub>,
    pub assets: Arc<Assets>,
    pub lifecycle: Arc<Lifecycle>,
    pub commands: Arc<Commands>,
    pub workspaces: Arc<Workspaces>,
    pub statuses: Arc<Statuses>,
}

/// Every method ported so far.
pub fn router(services: Services) -> Router<Caller> {
    ported(services).build()
}

/// Runs a handler that waits on the disk where that holds up nothing else.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|panic| Err(Failure::Die(panic.to_string().into())))
}

/// Sends what is known when a client subscribes, then stays open without
/// another item: nothing here notices later changes yet.
fn opening(
    read: impl Future<Output = Result<Vec<Value>, Failure>> + Send + 'static,
) -> impl Stream<Item = StreamItem> + Send {
    futures::stream::once(read).flat_map(|read| match read {
        Ok(items) => futures::stream::iter(items.into_iter().map(Ok))
            .chain(futures::stream::pending())
            .left_stream(),
        Err(failure) => futures::stream::iter([Err(failure)]).right_stream(),
    })
}

async fn access_snapshot(
    auth: &Arc<Auth>,
    current: &Arc<str>,
    revision: u64,
) -> Result<Value, Failure> {
    let (auth, current) = (auth.clone(), current.clone());
    blocking(move || {
        access::snapshot(&auth.sessions, &current, now_millis(), revision).map_err(
            |(message, error)| {
                eprintln!("{message} {error}");
                Failure::Fail(json!({ "_tag": "AuthAccessStreamError", "message": message }))
            },
        )
    })
    .await
}

/// Who can sign in and who has, then each change to that.
fn watch_access(auth: Arc<Auth>, current: &str) -> impl Stream<Item = StreamItem> + Send + use<> {
    let current: Arc<str> = current.into();
    // Watching starts first, so that no change falls between it and the list.
    let changes = auth.sessions.changes();
    let next = move |state: Option<(broadcast::Receiver<Change>, u64)>| {
        let (auth, current) = (auth.clone(), current.clone());
        async move {
            let (mut changes, seen) = state?;
            let revision = seen + 1;
            let event = match seen {
                0 => None,
                _ => match changes.recv().await {
                    Ok(change) => access::event(&change, &current, revision),
                    // Too far behind to catch up change by change.
                    Err(broadcast::error::RecvError::Lagged(_)) => None,
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
            };
            let item = match event {
                Some(event) => Ok(event),
                None => access_snapshot(&auth, &current, revision).await,
            };
            let state = item.is_ok().then_some((changes, revision));
            Some((item, state))
        }
    };
    futures::stream::unfold(Some((changes, 0)), next)
}

fn ported(services: Services) -> Methods {
    let Services {
        auth,
        environment,
        shell,
        hub,
        assets,
        lifecycle,
        commands,
        workspaces,
        statuses,
    } = services;
    let for_settings = environment.clone();
    let for_updates = environment.clone();
    let for_upserts = environment.clone();
    let for_removals = environment.clone();
    let for_stream = environment.clone();
    let for_refresh = environment.clone();
    let for_files = environment.clone();
    let for_traces = environment.clone();
    let statuses_told = statuses.clone();
    let launcher = Launcher {
        commands: commands.clone(),
        shell: shell.clone(),
        workspaces: workspaces.clone(),
        statuses: statuses.clone(),
    };
    let launching = launcher.clone();
    let setups = commands.setups.clone();
    let cancelling = setups.clone();
    let local = Arc::new(git::Local {
        environment: environment.clone(),
        workspaces,
        statuses,
    });
    let for_projects = commands.clone();
    let for_new = commands.clone();
    let for_scratch = commands.clone();
    let for_threads = shell.clone();
    let opened = shell.clone();
    let shell_hub = hub.clone();
    let terminal_manager_id = uuid::Uuid::new_v4().to_string();
    let methods = Methods::new()
        .unary("server.probe", |_caller, _call| async {
            Ok(json!({ "serverTime": to_iso(now_millis()) }))
        })
        .unary("server.getConfig", move |caller, _call| {
            let environment = environment.clone();
            async move { Ok(environment.config(caller.settings_client)) }
        })
        .unary("server.getSettings", move |caller, _call| {
            let settings = for_settings.settings.clone();
            blocking(move || match settings.get() {
                Ok(settings) => Ok(settings.for_client(caller.settings_client)),
                Err(error) => Err(Failure::Fail(error.to_wire())),
            })
        })
        .unary_by_payload("server.updateSettings", move |caller, call| {
            let settings = for_updates.settings.clone();
            async move {
                let mut sent = decoded("server.updateSettings", &call.payload)?;
                require_all(&caller.session, &scopes::for_update(&sent))?;
                if let Some(Value::Array(hosts)) = sent["patch"].get_mut("deviceHosts") {
                    *hosts = device_hosts::remote(std::mem::take(hosts)).await;
                }
                blocking(move || {
                    let patch = sent["patch"].as_object().cloned().unwrap_or_default();
                    let updated = settings.update(patch, sent.get("providerInstanceMutation"));
                    let updated = updated.map_err(|error| Failure::Fail(error.to_wire()))?;
                    let client = caller.settings_client;
                    Ok(config_stream::settings_answer(&updated, client, &sent))
                })
                .await
            }
        })
        .unary("server.upsertKeybinding", move |_caller, call| {
            let keybindings = for_upserts.keybindings.clone();
            blocking(move || {
                let sent = decoded("server.upsertKeybinding", &call.payload)?;
                let changed = keybindings.upsert(&sent);
                let changed = changed.map_err(|error| Failure::Fail(error.to_wire()))?;
                Ok(config_stream::keybindings_answer(&changed, &sent))
            })
        })
        .unary("server.removeKeybinding", move |_caller, call| {
            let keybindings = for_removals.keybindings.clone();
            blocking(move || {
                let sent = decoded("server.removeKeybinding", &call.payload)?;
                let changed = keybindings.remove(&sent);
                let changed = changed.map_err(|error| Failure::Fail(error.to_wire()))?;
                Ok(config_stream::keybindings_answer(&changed, &sent))
            })
        })
        .unary("server.refreshProviders", move |_caller, call| {
            let providers = for_refresh.providers.clone();
            async move {
                let input = decoded("server.refreshProviders", &call.payload)?;
                Ok(providers::refreshed(&providers, &input).await)
            }
        })
        .stream("subscribeServerConfig", move |caller, call| {
            config_stream::subscribe(for_stream.clone(), caller.settings_client, call.payload)
        })
        .stream("orchestration.subscribeShell", move |_caller, call| {
            shell::subscribe(shell.clone(), shell_hub.clone(), call.payload)
        })
        .stream(
            "orchestration.subscribeThread",
            move |_caller, call| match check_payload("orchestration.subscribeThread", &call.payload)
            {
                Ok(()) => {
                    thread::subscribe(opened.clone(), hub.clone(), call.payload).left_stream()
                }
                Err(refused) => futures::stream::iter([Err(refused)]).right_stream(),
            },
        )
        .read(
            "orchestration.getThreadProjection",
            &for_threads,
            thread::projection,
        )
        .read("orchestration.getTurnItem", &for_threads, thread::turn_item)
        .read(
            "orchestration.getThreadTitles",
            &for_threads,
            thread::titles,
        )
        .read(
            "orchestration.getThreadLinkMetadata",
            &for_threads,
            thread::link_metadata,
        )
        .read("orchestration.getThreadFamily", &for_threads, shell::family)
        .read(
            "orchestration.getArchivedShellSnapshot",
            &for_threads,
            shell::archive,
        )
        .read(
            "orchestration.getOlderSettledThreads",
            &for_threads,
            shell::older_settled,
        )
        .unary("orchestration.dispatchCommand", move |caller, call| {
            let launcher = launcher.clone();
            blocking(move || {
                if commands::signs_out(&call.payload) {
                    require(&caller.session, "providers:manage")?;
                }
                match call.payload["type"] == "prepared-run.retry" {
                    true => launcher.retry(&call.payload),
                    false => launcher.commands.dispatch(&call.payload),
                }
            })
        })
        .unary("orchestration.launchThread", move |caller, call| {
            let launcher = launching.clone();
            blocking(move || {
                if commands::signs_out(&call.payload) {
                    require(&caller.session, "providers:manage")?;
                }
                launcher.launch(&call.payload)
            })
        })
        .stream(
            "subscribeWorktreeSetup",
            move |_caller, call| match check_payload("subscribeWorktreeSetup", &call.payload) {
                Ok(()) => setups
                    .stream(
                        call.payload["threadId"].as_str().unwrap_or_default(),
                        call.payload["acceptProjectStage"] == true,
                    )
                    .left_stream(),
                Err(refused) => futures::stream::iter([Err(refused)]).right_stream(),
            },
        )
        .unary("worktreeSetup.cancel", move |_caller, call| {
            let setups = cancelling.clone();
            blocking(move || {
                check_payload("worktreeSetup.cancel", &call.payload)?;
                let thread = call.payload["threadId"].as_str().unwrap_or_default();
                Ok(json!({ "cancelled": setups.cancel(thread) }))
            })
        })
        .unary("projects.mutate", move |caller, call| {
            let commands = for_projects.clone();
            blocking(move || {
                let sent = decoded("projects.mutate", &call.payload)?;
                require_all(&caller.session, &scopes::for_project(&sent))?;
                commands.mutate_project(&sent)
            })
        })
        .unary("projects.createNew", move |_caller, call| {
            let commands = for_new.clone();
            blocking(move || {
                commands.create_new_project(&decoded("projects.createNew", &call.payload)?)
            })
        })
        .unary("projects.ensureScratch", move |_caller, _call| {
            let commands = for_scratch.clone();
            blocking(move || commands.ensure_scratch())
        })
        // A suggestion follows a finished turn, and no turn runs here. The
        // original keeps none between runs of the server either.
        .stream(
            "orchestration.subscribePromptSuggestion",
            |_caller, call| {
                opening(std::future::ready(
                    check_payload("orchestration.subscribePromptSuggestion", &call.payload)
                        .map(|()| vec![Value::Null]),
                ))
            },
        )
        .unary("server.reportClientActivity", move |caller, call| {
            let checked = check_payload("server.reportClientActivity", &call.payload);
            let done = checked.map(|()| {
                let presence = &statuses_told.presence;
                presence.report(&caller.connection, call.payload);
                Value::Null
            });
            std::future::ready(done)
        })
        // Limits are per running provider, and none runs here.
        .unary(
            "server.getProviderRuntimeModeLimits",
            |_caller, call| async move {
                check_payload("server.getProviderRuntimeModeLimits", &call.payload)?;
                Ok(json!({ "limits": [] }))
            },
        )
        .unary("server.getTraceDiagnostics", move |_caller, _call| {
            let environment = for_traces.clone();
            blocking(move || Ok(trace_diagnostics::read(environment.state_dir())))
        })
        .unary("projects.readFile", move |_caller, call| {
            let environment = for_files.clone();
            blocking(move || project_file::read(environment.state_dir(), &call.payload))
        })
        .unary("assets.createUrl", move |_caller, call| {
            let assets = assets.clone();
            blocking(move || assets.create_url(&call.payload))
        })
        .stream("subscribeServerLifecycle", move |_caller, _call| {
            opening(std::future::ready(Ok(lifecycle.events())))
        })
        .stream("subscribeAuthAccess", move |caller, _call| {
            watch_access(auth.clone(), &caller.session.session_id)
        })
        // This server starts no terminals and clones no projects yet, so both
        // lists are empty.
        .stream("subscribeTerminalMetadata", move |_caller, _call| {
            let snapshot = json!({
                "type": "snapshot",
                "terminals": [],
                "managerId": terminal_manager_id,
            });
            opening(std::future::ready(Ok(vec![snapshot])))
        })
        .stream("subscribeProjectClones", |_caller, _call| {
            opening(std::future::ready(Ok(vec![json!([])])))
        });
    git::register(methods, &local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::secrets::SecretStore;
    use crate::auth::sessions::SessionMethod;
    use crate::keybindings::KeybindingsStore;
    use crate::ownership::Ownership;
    use crate::settings::SettingsStore;

    fn session(scopes: &[&str]) -> Session {
        Session {
            session_id: "s".into(),
            subject: "test".into(),
            method: SessionMethod::BearerAccessToken,
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            expires_at: i64::MAX,
            proof_key_thumbprint: None,
        }
    }

    #[test]
    fn the_generated_table_is_searchable_and_complete() {
        assert!(
            METHODS.windows(2).all(|pair| pair[0].tag < pair[1].tag),
            "sorted, no duplicates"
        );
        assert_eq!(METHODS.len(), 285);
        assert_eq!(METHODS.iter().filter(|method| method.stream).count(), 35);
        let probe = method("server.probe").unwrap();
        assert_eq!((probe.scope, probe.stream), ("orchestration:read", false));
        assert!(method("server.doesNotExist").is_none());
    }

    #[test]
    fn a_session_without_the_permission_gets_the_typed_denial() {
        let probe = method("server.probe").unwrap();
        assert!(authorize(&session(&["orchestration:read"]), probe).is_ok());
        let Err(Failure::Fail(error)) = authorize(&session(&["terminal:read"]), probe) else {
            panic!("expected a denial");
        };
        assert_eq!(error["_tag"], "EnvironmentAuthorizationError");
        assert_eq!(error["requiredPermission"], "orchestration:read");

        // A fine-grained permission also names the original scope it grew out of.
        let denied = authorization_error("settings:write");
        assert_eq!(denied["requiredScope"], "orchestration:operate");
        assert_eq!(denied["requiredPermission"], "settings:write");
        assert_eq!(
            denied["message"],
            "The authenticated token is missing required scope: settings:write."
        );
    }

    #[test]
    fn ported_methods_are_not_replaced_by_the_not_ported_answer() {
        let config = crate::auth::http::AuthConfig {
            state_dir: "/nowhere".into(),
            mode: crate::auth::http::ServerMode::Web,
            port: 1,
            host: None,
            environment_id: String::new(),
            dev_origin: None,
            extra_allowed_origins: vec![],
            dev_token: None,
        };
        let nowhere = std::path::Path::new("/nowhere");
        let secrets = tempfile::tempdir().unwrap();
        let owner = Arc::new(Ownership::of(secrets.path()));
        let settings = SettingsStore::open(secrets.path(), owner.clone()).unwrap();
        let settings = Arc::new(settings);
        let environment = Environment::new(
            nowhere.into(),
            String::new(),
            crate::auth::http::descriptor(&config),
            settings.clone(),
            Arc::new(KeybindingsStore::new(secrets.path(), owner.clone())),
        );
        let hub = Arc::new(Hub::default());
        let shell = Arc::new(ShellStore::new(nowhere));
        let services = Services {
            workspaces: Arc::new(Workspaces::new(nowhere, shell.clone(), settings.clone())),
            statuses: Arc::new(Statuses::new(nowhere, settings.clone(), shell.clone())),
            auth: Arc::new(Auth::new(
                &config,
                crate::auth::sessions::tests::store(),
                SecretStore::open(secrets.path().to_owned()).unwrap(),
            )),
            lifecycle: Arc::new(Lifecycle::starting(&environment, "")),
            environment: Arc::new(environment),
            shell,
            assets: Arc::new(Assets::new(nowhere, vec![0; 32])),
            commands: Arc::new(Commands::new(
                nowhere,
                owner,
                settings,
                hub.clone(),
                Arc::default(),
            )),
            hub,
        };
        assert_eq!(
            ported(services).registered,
            [
                "server.probe",
                "server.getConfig",
                "server.getSettings",
                "server.updateSettings",
                "server.upsertKeybinding",
                "server.removeKeybinding",
                "server.refreshProviders",
                "subscribeServerConfig",
                "orchestration.subscribeShell",
                "orchestration.subscribeThread",
                "orchestration.getThreadProjection",
                "orchestration.getTurnItem",
                "orchestration.getThreadTitles",
                "orchestration.getThreadLinkMetadata",
                "orchestration.getThreadFamily",
                "orchestration.getArchivedShellSnapshot",
                "orchestration.getOlderSettledThreads",
                "orchestration.dispatchCommand",
                "orchestration.launchThread",
                "subscribeWorktreeSetup",
                "worktreeSetup.cancel",
                "projects.mutate",
                "projects.createNew",
                "projects.ensureScratch",
                "orchestration.subscribePromptSuggestion",
                "server.reportClientActivity",
                "server.getProviderRuntimeModeLimits",
                "server.getTraceDiagnostics",
                "projects.readFile",
                "assets.createUrl",
                "subscribeServerLifecycle",
                "subscribeAuthAccess",
                "subscribeTerminalMetadata",
                "subscribeProjectClones",
                "filesystem.browse",
                "filesystem.getMetadata",
                "projects.listEntries",
                "projects.listIgnoredFiles",
                "projects.writeFile",
                "workspace.listFolders",
                "workspace.scanFolders",
                "workspace.taskFolder",
                "orchestration.getWorktreeThreadIds",
                "orchestration.getTurnDiff",
                "orchestration.getFullThreadDiff",
                "review.getBranchCommits",
                "review.getDiffPreview",
                "review.getDiffFileContents",
                "vcs.listRefs",
                "vcs.createRef",
                "vcs.switchRef",
                "vcs.init",
                "vcs.pull",
                "vcs.createWorktree",
                "vcs.removeWorktree",
                "vcs.refreshStatus",
                "vcs.refreshBranch",
                "git.runStackedAction",
                "subscribeVcsStatus",
                "subscribeVcsBranch",
            ]
        );
    }

    #[test]
    #[should_panic(expected = "not in the contract")]
    fn a_method_outside_the_contract_cannot_be_registered() {
        let _ = Methods::new().unary("server.madeUp", |_, _| async { Ok(Value::Null) });
    }
}

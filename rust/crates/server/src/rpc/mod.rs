//! The RPC methods a signed-in socket may call.
//!
//! The method table (`methods.rs`) is generated from the TypeScript contracts,
//! so the tags, the permission each needs, and which ones stream cannot drift
//! from what the clients were built against.

#[rustfmt::skip]
mod methods;

use std::future::Future;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use wire_rpc::{Call, Failure, Router, StreamItem, UnaryResult};

pub use methods::{LEGACY_SCOPE_PARENTS, METHODS};

use crate::auth::http::Session;
use crate::auth::{now_millis, to_iso};
use crate::config_stream;
use crate::environment::Environment;
use crate::settings::{Settings, SettingsClient};
use crate::shell::{self, ShellStore};

/// Who is calling: the signed-in session, and what its client can decode.
#[derive(Clone)]
pub struct Caller {
    pub session: Session,
    pub settings_client: SettingsClient,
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

/// The typed error a client gets when its session lacks a permission. It names
/// the original scope too, for clients that predate fine-grained permissions.
pub fn authorization_error(required: &str) -> Value {
    let legacy = LEGACY_SCOPE_PARENTS
        .iter()
        .find(|(scope, _)| *scope == required)
        .map_or(required, |(_, parent)| *parent);
    json!({
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {required}."),
        "requiredScope": legacy,
        "requiredPermission": required,
    })
}

pub fn authorize(session: &Session, method: &Method) -> Result<(), Failure> {
    if session.scopes.iter().any(|scope| scope == method.scope) {
        Ok(())
    } else {
        Err(Failure::Fail(authorization_error(method.scope)))
    }
}

/// With `T3CODE_TRACE_RPC=1`, prints each call a client makes: the quickest
/// way to see what a client needs that is not ported yet.
fn trace(tag: &str, call: &Call) {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("T3CODE_TRACE_RPC").is_some());
    if *ENABLED {
        eprintln!("rpc {tag} {}", call.payload);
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

    pub fn unary<F, Fut>(mut self, tag: &'static str, handler: F) -> Self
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
    pub fn stream<F, S>(mut self, tag: &'static str, open: F) -> Self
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

/// Every method ported so far.
pub fn router(environment: Arc<Environment>, shell: Arc<ShellStore>) -> Router<Caller> {
    ported(environment, shell).build()
}

fn ported(environment: Arc<Environment>, shell: Arc<ShellStore>) -> Methods {
    let for_settings = environment.clone();
    let for_stream = environment.clone();
    Methods::new()
        .unary("server.probe", |_caller, _call| async {
            Ok(json!({ "serverTime": to_iso(now_millis()) }))
        })
        // Both read their files on every call: there is no file watcher yet,
        // so this is how a hand edit is picked up.
        .unary("server.getConfig", move |caller, _call| {
            let environment = environment.clone();
            async move { Ok(environment.config(caller.settings_client)) }
        })
        .unary("server.getSettings", move |caller, _call| {
            let environment = for_settings.clone();
            async move {
                let (settings, unreadable) = Settings::load(environment.state_dir());
                if let Some(reason) = unreadable {
                    eprintln!("settings.json {reason}; answering with the defaults");
                }
                Ok(settings.for_client(caller.settings_client))
            }
        })
        .stream("subscribeServerConfig", move |caller, call| {
            config_stream::subscribe(for_stream.clone(), caller.settings_client, call.payload)
        })
        .stream("orchestration.subscribeShell", move |_caller, call| {
            shell::subscribe(shell.clone(), call.payload)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::sessions::SessionMethod;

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
        };
        let environment = Environment::new(
            "/nowhere".into(),
            String::new(),
            crate::auth::http::descriptor(&config),
        );
        assert_eq!(
            ported(
                Arc::new(environment),
                Arc::new(ShellStore::new(std::path::Path::new("/nowhere")))
            )
            .registered,
            [
                "server.probe",
                "server.getConfig",
                "server.getSettings",
                "subscribeServerConfig",
                "orchestration.subscribeShell",
            ]
        );
    }

    #[test]
    #[should_panic(expected = "not in the contract")]
    fn a_method_outside_the_contract_cannot_be_registered() {
        let _ = Methods::new().unary("server.madeUp", |_, _| async { Ok(Value::Null) });
    }
}

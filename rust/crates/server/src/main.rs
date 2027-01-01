//! The server binary. It serves only what has been ported so far.
//!
//!   server --state-dir <home>/userdata [--port 13773] [--host 127.0.0.1]
//!   server pair --state-dir <home>/userdata [--port 13773] [--ttl-seconds 300] [--label <text>]
//!   server issue-session --state-dir <home>/userdata [--ttl-seconds 3600] [--label <text>]
//!
//! `--dev-origin <origin>` names the web dev server's origin, and turns on the
//! reusable sign-in token in `T3CODE_DEV_AUTH_TOKEN`. With it, `--node <program>`
//! and `--replay-agent <script>` set up the free provider that replays turns.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use server::app::{AppState, app};
use server::assets::Assets;
use server::auth::client::Client;
use server::auth::http::{Auth, AuthConfig, ServerMode};
use server::auth::pairing::NewLink;
use server::auth::sessions::{IssueInput, SessionMethod, standard_scopes};
use server::auth::{now_millis, to_iso};
use server::commands::Commands;
use server::cors::Cors;
use server::environment::Environment;
use server::keybindings::KeybindingsStore;
use server::lifecycle::Lifecycle;
use server::live::Hub;
use server::ownership::Ownership;
use server::providers;
use server::rpc::Services;
use server::settings::SettingsStore;
use server::shell::ShellStore;
use server::vcs::live::Statuses;
use server::workspace::Workspaces;

fn flag(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next();
        }
    }
    None
}

/// Prints a bearer token for a headless client, like `t3 auth session issue --token-only`.
fn issue_session(config: &AuthConfig) -> Result<(), Box<dyn std::error::Error>> {
    let ttl: u64 = flag("--ttl-seconds")
        .map(|ttl| ttl.parse())
        .transpose()?
        .unwrap_or(3600);
    let issued = Auth::open(config)?.sessions.issue(IssueInput {
        ttl: Some(Duration::from_secs(ttl)),
        subject: Some("cli-issued-session".into()),
        method: Some(SessionMethod::BearerAccessToken),
        client: Client {
            label: flag("--label"),
            device_type: "bot".into(),
            ..Client::default()
        },
        ..IssueInput::default()
    })?;
    println!("{}", issued.token);
    Ok(())
}

/// Sets up the free development agent when `--replay-agent <script>` and
/// `--node <program>` say where it is. Only a development server has it.
fn seed_replay(settings: &SettingsStore) {
    let (Some(script), Some(node)) = (flag("--replay-agent"), flag("--node")) else {
        return;
    };
    let (script, node) = (PathBuf::from(script), PathBuf::from(node));
    if !script.exists() {
        return;
    }
    if let Err(error) = providers::seed_replay(settings, &node, &script) {
        eprintln!("the replay agent is unavailable: {}", error.message());
    }
}

/// Where a browser finds this server.
fn address(config: &AuthConfig) -> String {
    if let Some(origin) = &config.dev_origin {
        return origin.clone();
    }
    let host = match config.host.as_deref() {
        None | Some("127.0.0.1" | "::1" | "0.0.0.0" | "::" | "") => "localhost".to_owned(),
        Some(host) if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
        Some(host) => host.to_owned(),
    };
    format!("http://{host}:{}", config.port)
}

fn encoded(name: &str, value: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair(name, value)
        .finish()
}

fn pairing_url(config: &AuthConfig, credential: &str) -> String {
    format!("{}/pair#{}", address(config), encoded("token", credential))
}

/// Prints a one-time link that signs another device in, like `t3 pair`. The
/// server that uses the state directory accepts it whether or not it is this one.
fn pair(config: &AuthConfig) -> Result<(), Box<dyn std::error::Error>> {
    let mut link = NewLink::plain(standard_scopes());
    link.label = Some(flag("--label").unwrap_or_else(|| "t3 pair".into()));
    if let Some(ttl) = flag("--ttl-seconds") {
        link.ttl = ttl.parse::<u32>()?.max(1) as i64 * 1000;
    }
    let link = Auth::open(config)?
        .create_link(None, link)
        .map_err(|failure| format!("could not create a pairing link: {failure:?}"))?;
    let url = pairing_url(config, &link.credential);
    println!("Pairing URL: {url}");
    println!("App link: t3code://pair?{}", encoded("pairingUrl", &url));
    println!("Token: {}", link.credential);
    println!("Expires: {}", to_iso(link.expires_at));
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state_dir = PathBuf::from(flag("--state-dir").ok_or("--state-dir is required")?);
    let port: u16 = flag("--port")
        .map(|port| port.parse())
        .transpose()?
        .unwrap_or(13773);
    let host = flag("--host");
    let environment_id = std::fs::read_to_string(state_dir.join("environment-id"))
        .map(|id| id.trim().to_owned())
        .unwrap_or_default();

    let config = AuthConfig {
        state_dir,
        mode: ServerMode::Web,
        port,
        host: host.clone(),
        environment_id,
        dev_origin: flag("--dev-origin"),
        extra_allowed_origins: std::env::var("T3CODE_DEV_ALLOWED_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(|origin| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty())
            .collect(),
        dev_token: std::env::var("T3CODE_DEV_AUTH_TOKEN").ok(),
    };
    match std::env::args().nth(1).as_deref() {
        Some("issue-session") => return issue_session(&config),
        Some("pair") => return pair(&config),
        _ => {}
    }
    let auth = Arc::new(Auth::open(&config)?);
    let owner = Arc::new(Ownership::of(&config.state_dir));
    let settings = Arc::new(SettingsStore::open(&config.state_dir, owner.clone())?);
    let keybindings = Arc::new(KeybindingsStore::new(&config.state_dir, owner.clone()));
    if config.dev_origin.is_some() {
        seed_replay(&settings);
    }
    let environment = Arc::new(Environment::new(
        config.state_dir.clone(),
        config.environment_id.clone(),
        auth.descriptor.clone(),
        settings.clone(),
        keybindings.clone(),
    ));
    let shell = Arc::new(ShellStore::new(&config.state_dir));
    let hub = Arc::new(Hub::default());
    let commands = Arc::new(Commands::new(
        &config.state_dir,
        owner,
        settings.clone(),
        hub.clone(),
        shell.identities.clone(),
    ));
    let assets = Arc::new(Assets::open(&config.state_dir)?);

    let cors = Cors::new(config.dev_origin.as_deref(), &config.extra_allowed_origins);
    let bind = host.unwrap_or_else(|| "127.0.0.1".into());
    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    let follow_settings = settings.start();
    let follow_keybindings = keybindings.start();
    let lifecycle = Lifecycle::starting(&environment, &to_iso(now_millis()));
    let services = Services {
        auth: auth.clone(),
        environment: environment.clone(),
        shell: shell.clone(),
        assets: assets.clone(),
        lifecycle: Arc::new(lifecycle),
        hub: hub.clone(),
        commands: commands.clone(),
        workspaces: Arc::new(Workspaces::new(
            &config.state_dir,
            shell.clone(),
            settings.clone(),
        )),
        statuses: Arc::new(Statuses::new(
            &config.state_dir,
            settings.clone(),
            shell.clone(),
        )),
    };
    // Before a client is served, so that every cursor belongs to this run's log.
    if let Err(reason) = commands.open() {
        eprintln!("serving without saving changes: {reason}");
    } else if let Err(reason) = commands.recover() {
        eprintln!("ending the turns of the last server: {reason}");
    }
    tokio::spawn(follow_settings);
    tokio::spawn(follow_keybindings);
    tokio::spawn(environment.providers.clone().run());
    tokio::spawn(commands.clone().clean_up_forever());
    tokio::spawn(commands.clone().run_turns_forever());
    tokio::spawn(auth.clone().prune_forever());
    match auth.startup_credential() {
        Ok(credential) => println!("  pairingUrl: {}", pairing_url(&config, &credential)),
        Err(failure) => eprintln!("could not create a pairing link: {failure:?}"),
    }
    let state = AppState {
        auth,
        rpc: Arc::new(server::rpc::router(services)),
        shell,
        hub,
        environment,
        assets,
    };
    println!("listening {}", listener.local_addr()?);
    let app = app(state, cors).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).await?;
    Ok(())
}

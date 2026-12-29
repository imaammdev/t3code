//! The server binary. It serves only what has been ported so far.
//!
//!   server --state-dir <home>/userdata [--port 13773] [--host 127.0.0.1]
//!   server issue-session --state-dir <home>/userdata [--ttl-seconds 3600] [--label <text>]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use server::app::{AppState, app};
use server::assets::Assets;
use server::auth::http::{Auth, AuthConfig, ServerMode};
use server::auth::sessions::{IssueInput, STANDARD_CLIENT_SCOPES, SessionMethod};
use server::auth::{now_millis, to_iso};
use server::commands::Commands;
use server::environment::Environment;
use server::lifecycle::Lifecycle;
use server::live::Hub;
use server::rpc::Services;
use server::shell::ShellStore;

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
    let scopes = STANDARD_CLIENT_SCOPES
        .iter()
        .chain(["relay:read", "access:read", "access:write", "relay:write"].iter())
        .map(|scope| (*scope).to_owned())
        .collect();
    let issued = Auth::open(config)?.sessions.issue(IssueInput {
        ttl: Some(Duration::from_secs(ttl)),
        subject: Some("cli-issued-session".into()),
        scopes: Some(scopes),
        method: Some(SessionMethod::BearerAccessToken),
        client_label: flag("--label"),
        client_device_type: Some("bot".into()),
        proof_key_thumbprint: None,
    })?;
    println!("{}", issued.token);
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
        extra_allowed_origins: vec![],
    };
    if std::env::args().nth(1).as_deref() == Some("issue-session") {
        return issue_session(&config);
    }
    let auth = Arc::new(Auth::open(&config)?);
    let environment = Arc::new(Environment::new(
        config.state_dir.clone(),
        config.environment_id.clone(),
        auth.descriptor.clone(),
    ));
    let shell = Arc::new(ShellStore::new(&config.state_dir));
    let hub = Arc::new(Hub::default());
    let commands = Arc::new(Commands::new(&config.state_dir, hub.clone()));
    let assets = Arc::new(Assets::open(&config.state_dir)?);

    let bind = host.unwrap_or_else(|| "127.0.0.1".into());
    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    let lifecycle = Lifecycle::starting(&environment, &to_iso(now_millis()));
    let services = Services {
        auth: auth.clone(),
        environment: environment.clone(),
        shell: shell.clone(),
        assets: assets.clone(),
        lifecycle: Arc::new(lifecycle),
        hub: hub.clone(),
        commands: commands.clone(),
    };
    // Before a client is served, so that every cursor belongs to this run's log.
    if let Err(reason) = commands.open() {
        eprintln!("serving without saving changes: {reason}");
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
    axum::serve(listener, app(state)).await?;
    Ok(())
}

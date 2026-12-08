//! The agent binary: `ductkit-agent <config.toml>`.
//!
//! It reads the config file, reads the secrets and the proxy address from the
//! environment, and runs the agent on the TCP transport with no end.
//! The log level comes from `RUST_LOG`. The default is `info`.

use std::path::PathBuf;
use std::process::ExitCode;

use ductkit_agent::{Agent, AgentConfig, RelaySettings, proxy_from_env, tcp_transport};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: ductkit-agent <config.toml>");
        return ExitCode::from(2);
    };
    let path = PathBuf::from(path);
    let env = |name: &str| std::env::var(name).ok();

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("ductkit-agent: cannot read {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let config = match AgentConfig::from_toml(&text, env) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("ductkit-agent: {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let settings = match RelaySettings::from_toml(&text) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("ductkit-agent: {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let transport = match tcp_transport(&settings, proxy_from_env(env)) {
        Ok(transport) => transport,
        Err(error) => {
            eprintln!("ductkit-agent: the transport to the relay is not correct: {error}");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(host = %settings.host, port = settings.port, "the agent starts");
    Agent::new(config, transport).start().await;
    ExitCode::SUCCESS
}

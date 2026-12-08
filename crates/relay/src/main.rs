//! The relay binary: `ductkit-relay <config.toml>`.
//!
//! It reads the config file and runs the relay on the TCP transport.
//! The log level comes from `RUST_LOG`. The default is `info`.

use std::path::PathBuf;
use std::process::ExitCode;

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
        eprintln!("usage: ductkit-relay <config.toml>");
        return ExitCode::from(2);
    };
    let config = match ductkit_relay::load_config(&PathBuf::from(path)) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("ductkit-relay: {error}");
            return ExitCode::FAILURE;
        }
    };
    match ductkit_relay::run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ductkit-relay: the relay cannot start: {error}");
            ExitCode::FAILURE
        }
    }
}

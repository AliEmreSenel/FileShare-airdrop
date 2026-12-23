//! The plugin FileShare starts: AirDrop on its stdin and stdout.

use fileshare_airdrop::{awdl::Service, AirDrop};
use fileshare_ipc::plugin;
use std::{path::PathBuf, process::ExitCode, sync::Arc};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> ExitCode {
    let Some(data) = std::env::var_os(plugin::DATA_DIR).map(PathBuf::from) else {
        eprintln!("This is a FileShare plugin: `fsh plugin install` installs it.");
        return ExitCode::FAILURE;
    };
    // FileShare's log has the time and all already.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .init();
    let airdrop = AirDrop::new(Arc::new(Service), data);
    let (stop, stopped) = watch::channel(false);
    let running = tokio::spawn(airdrop.clone().run(stopped));
    let served = plugin::serve_stdio(airdrop).await;
    // Say goodbye to those who see us.
    let _ = stop.send(true);
    let _ = running.await;
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("lost FileShare: {e}");
            ExitCode::FAILURE
        }
    }
}

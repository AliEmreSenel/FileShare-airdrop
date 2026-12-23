//! The module FileShare runs.

use fileshare_airdrop::{awdl::Service, AirDrop};
use fileshare_module::{run, DATA};
use std::{process::ExitCode, sync::Arc};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    run(AirDrop::new(Arc::new(Service), DATA.into()), AirDrop::run).await
}

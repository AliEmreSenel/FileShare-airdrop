//! The module FileShare runs.

#[tokio::main(flavor = "current_thread")]
async fn main() -> fileshare_module::ipc::Result<()> {
    fileshare_airdrop::airdrop().await
}

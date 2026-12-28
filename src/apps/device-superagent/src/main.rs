#[tokio::main]
async fn main() -> anyhow::Result<()> {
    openbitfun_device_superagent_host::standalone().await
}

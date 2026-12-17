#[tokio::main]
async fn main() -> anyhow::Result<()> {
    openbitfun_device_agent::standalone().await
}

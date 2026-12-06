//! worker 入口。

use anyhow::Context;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use tracing_subscriber::filter::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,im_worker=debug"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .compact()
        .init();

    im_worker::run().await.context("im-worker 异常退出")?;
    Ok(())
}

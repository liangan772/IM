//! API 进程入口。实际的启动逻辑在 `im_api::run()`，这里只负责日志与退出码。

use anyhow::Context;

fn init_tracing() {
    use tracing_subscriber::filter::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,im_api=debug,im_db=debug,sqlx=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .compact()
        .init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    im_api::run().await.context("im-api 异常退出")?;

    tracing::info!("im-api 已停止");
    Ok(())
}

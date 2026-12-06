//! HTTP API。消息上行走这里，下行由 `im-gateway` 的 WS 负责。
//!
//! # 为什么上下行分开
//!
//! WS 双向收发看着省事，但会带来三个问题：写路径要跨节点转发（WS 连接
//! 只在某一台上）、背压会沿着 socket 反压到业务事务、以及断线重连期间
//! 的写请求无处可去。拆成「HTTP 写 + WS 读」之后：
//!
//! * 写路径是无状态的，随便横向扩；
//! * WS 网关只读不写，慢连接不会拖累任何事务；
//! * 断线期间客户端照样能发（HTTP 200），只是收不到实时推送，重连补洞。
//!
//! # 中间件顺序（不可随意调换）
//!
//! ```text
//! TraceLayer          ← 最先，保证日志里有 request_id
//! TimeoutLayer        ← 30s，兜住卡死的下游
//! BodyLimitLayer      ← 1MB，防止大 JSON 打爆内存
//! CorsLayer
//! ```
//!
//! 鉴权**不做成全局中间件**，而是每个 handler 用 `AuthUser` 提取器声明。
//! 原因是有一部分接口必须匿名可访问（登录、注册、证书验真、健康检查），
//! 全局中间件会逼着维护一张豁免表，而豁免表一定会漏。

pub mod auth;
pub mod cert;
pub mod error;
pub mod ip;
pub mod risk;
pub mod routes;
pub mod state;
pub mod storage;

pub use error::ApiError;
pub use state::{AppState, Ctx};

use std::sync::Arc;

use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

/// 组装完整路由。测试里也调这个函数，保证测的就是跑的那份。
pub fn router(state: Ctx) -> Router {
    let api = routes::router();

    Router::new()
        // 管理控制台。故意放在 `/v1` 外面：它不是一个 API，而是一个静态
        // 页面（外加两个静态资源）。放在同一个 nest 里会让「所有 /v1 路径
        // 都是 JSON」这条约定失效，客户端与网关的规则都得加例外。
        //
        // `/admin` 必须重定向到 `/admin/`：页面里的资源是相对路径
        // （`app.css`），少了结尾斜杠会解析成 `/app.css`，直接 404。
        .route(
            "/admin",
            axum::routing::get(|| async { axum::response::Redirect::permanent("/admin/") }),
        )
        .route("/admin/", axum::routing::get(admin_page))
        .route("/admin/app.css", axum::routing::get(admin_css))
        .route("/admin/app.js", axum::routing::get(admin_js))
        .nest("/v1", api)
        .layer(TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            std::time::Duration::from_secs(30),
        ))
        .layer(RequestBodyLimitLayer::new(1024 * 1024))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// 控制台是编译进二进制的：部署时不需要额外挂一个静态目录，
/// 也不会出现「页面版本和接口版本对不上」——它们永远一起发布。
const ADMIN_HTML: &str = include_str!("../assets/admin.html");
const ADMIN_CSS: &str = include_str!("../assets/app.css");
const ADMIN_JS: &str = include_str!("../assets/app.js");

/// 控制台的 CSP。
///
/// * 脚本只允许同源文件，**没有 `'unsafe-inline'`**——这页能封号、能下架
///   内容，一旦被注入一段脚本，攻击面比普通页面大得多。所以事件全部用
///   委托绑定，模板里不出现 `onclick`。
/// * 样式放了 `'unsafe-inline'`：页面里确实有少量内联的 `style`（错峰动画
///   的 `--i`、图表定位）。样式注入的危害远小于脚本，而且所有值都来自
///   本地模板，不拼用户输入。
const ADMIN_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     connect-src 'self'; img-src 'self' data:; base-uri 'none'; \
     form-action 'none'; frame-ancestors 'none'";

fn static_page(
    body: &'static str,
    content_type: &'static str,
) -> impl axum::response::IntoResponse {
    use axum::http::header;
    (
        [
            (header::CONTENT_TYPE, content_type),
            // 后台页面不该被缓存：接口权限可能刚被撤销，缓存下来的页面
            // 会让人以为「我还能进」。
            (header::CACHE_CONTROL, "no-store"),
            (
                header::HeaderName::from_static("content-security-policy"),
                ADMIN_CSP,
            ),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
            (
                header::HeaderName::from_static("referrer-policy"),
                "no-referrer",
            ),
        ],
        body,
    )
}

async fn admin_page() -> impl axum::response::IntoResponse {
    static_page(ADMIN_HTML, "text/html; charset=utf-8")
}

async fn admin_css() -> impl axum::response::IntoResponse {
    static_page(ADMIN_CSS, "text/css; charset=utf-8")
}

async fn admin_js() -> impl axum::response::IntoResponse {
    static_page(ADMIN_JS, "text/javascript; charset=utf-8")
}

/// 启动前的自检。缺什么就报什么，不要等到第一个请求进来才 500。
pub async fn preflight(state: &AppState) -> anyhow::Result<()> {
    state
        .db
        .ping()
        .await
        .map_err(|e| anyhow::anyhow!("数据库不可用：{e}"))?;
    state
        .cache
        .ping()
        .await
        .map_err(|e| anyhow::anyhow!("缓存不可用：{e}"))?;

    if state.cfg.is_dev_secret() {
        tracing::warn!("IM_JWT_SECRET 仍是开发默认值，生产环境必须替换");
    }
    if state.cache.is_memory() {
        tracing::warn!("缓存走的是进程内内存后端，多实例部署会各算各的限流计数");
    }
    if state.cache.is_cluster() {
        tracing::info!("缓存与广播使用 Redis Cluster 模式");
    }
    if state.risk.is_degraded() {
        tracing::warn!("风控规则集为空或未编译成功，当前所有请求按 Allow 放行");
    }
    if state.cfg.trusted_proxies.is_empty() {
        // 这不是错误：直连部署时没有代理，按对端地址算就是对的。
        // 但前面若有反向代理而这里为空，所有用户会被算成代理那一个 IP。
        tracing::info!("未配置 IM_TRUSTED_PROXIES：IP 维度限流按 TCP 对端地址计算");
    }
    if state.cfg.s3.is_none() {
        tracing::info!("未配置对象存储（IM_S3_*），/v1/uploads/presign 将返回 503");
    }
    Ok(())
}

/// 常驻入口。返回时进程应当退出。
pub async fn run() -> anyhow::Result<()> {
    let cfg = im_shared::Config::from_env();
    let db = im_db::Db::connect(&cfg.database_url, cfg.pool_max)
        .await
        .map_err(|e| anyhow::anyhow!("连接数据库失败：{e}"))?;

    if cfg.run_migrations {
        db.migrate()
            .await
            .map_err(|e| anyhow::anyhow!("迁移失败：{e}"))?;
    }

    let cache = im_cache::Cache::connect(cfg.redis_url.as_deref(), cfg.redis_cluster)
        .await
        .map_err(|e| anyhow::anyhow!("连接缓存失败：{e}"))?;

    let engine = risk::RiskEngine::load(&db, cfg.risk_enabled)
        .await
        .map_err(|e| anyhow::anyhow!("加载规则集失败：{e}"))?;

    // 确认接口的 HTTP 客户端。超时压到 5 秒：确认是同步接口，与其让
    // 一个 worker 等 30 秒（外层 TimeoutLayer 的上限），不如早点失败让
    // 客户端重试。连接池保活 60 秒，覆盖「连续确认多个文件」的场景。
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .pool_idle_timeout(std::time::Duration::from_secs(60))
        .user_agent(concat!("im-api/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| anyhow::anyhow!("构造对象存储客户端失败：{e}"))?;

    let state: Ctx = Arc::new(AppState {
        db,
        cache,
        cfg: cfg.clone(),
        risk: Arc::new(engine),
        cert: cert::CertSigner::from_env(),
        http,
        started_at: std::time::Instant::now(),
    });

    preflight(&state).await?;

    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .map_err(|e| anyhow::anyhow!("监听 {} 失败：{e}", cfg.bind))?;

    tracing::info!(bind = %cfg.bind, "im-api 已启动");

    // `into_make_service_with_connect_info` 是 IP 限流的前提：没有它，
    // handler 里拿不到 TCP 对端地址，所有请求都会被当成「来源未知」，
    // IP 维度限流静默失效（而不是报错）。这是一个容易漏的配置项，
    // 所以启动时单独检查一遍。
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("收到退出信号，等待在途请求完成");
}

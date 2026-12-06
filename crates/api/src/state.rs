//! 进程内共享状态。
//!
//! `AppState` 被 `Arc` 包住塞进 axum。里面的每个字段都必须是 `Clone + Send + Sync`：
//! `Db` 是连接池的句柄，`Cache` 是连接管理器的句柄，`RiskEngine` 内部是
//! `ArcSwap`。**这里不许放 `Mutex<HashMap>` 之类的可变全局状态**——那会把
//! 整个服务的并发度锁死在 1。

use std::sync::Arc;
use std::time::Instant;

use im_cache::Cache;
use im_db::Db;
use im_shared::Config;

use crate::cert::CertSigner;
use crate::risk::RiskEngine;

pub struct AppState {
    pub db: Db,
    pub cache: Cache,
    pub cfg: Config,
    pub risk: Arc<RiskEngine>,
    /// 证书签发器。进程启动时构造一次，私钥只在内存里。
    pub cert: CertSigner,
    /// 访问对象存储用的 HTTP 客户端（上传确认的 HEAD / DELETE）。
    ///
    /// 只在这里建一个：`reqwest::Client` 内部就是连接池，每个请求新建一个
    /// 会让每次确认都多一次 TCP + TLS 握手。超时压得比较短——确认是同步
    /// 接口，宁可让客户端重试，也不要挂住一个 worker。
    pub http: reqwest::Client,
    pub started_at: Instant,
}

pub type Ctx = Arc<AppState>;

impl AppState {
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

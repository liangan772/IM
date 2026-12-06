use std::env;

/// 进程配置。全部来自环境变量，缺失时用开发默认值。
///
/// 生产环境必须显式提供 `DATABASE_URL` 与 `IM_JWT_SECRET`；
/// 默认 secret 只用于本地开发，启动时会打印一条警告。
#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub gateway_bind: String,
    pub database_url: String,
    pub redis_url: Option<String>,
    pub pool_max: u32,
    pub run_migrations: bool,
    pub jwt_secret: String,
    pub access_ttl_secs: i64,
    pub refresh_ttl_secs: i64,
    pub shards: usize,
    pub max_conn_per_user: usize,
    pub max_conn_per_shard: usize,
    pub risk_enabled: bool,
    /// 管理接口白名单（handle）。留空则管理接口全部关闭——
    /// 默认开放比默认关闭危险得多。
    pub admin_handles: Vec<String>,
    /// 可信反向代理网段。**留空表示不信任任何 `X-Forwarded-For`**。
    ///
    /// 这不是「配了更好」的可选项：配错的后果是「按 IP 限流实际在按
    /// 代理 IP 限流」，所有用户被算成同一个人，全站一起被限。所以默认
    /// 空，由部署方显式声明自己的代理地址。
    pub trusted_proxies: Vec<crate::net::Cidr>,
    /// Redis 是否 Cluster 模式。Cluster 下命令要按 key 路由到对应分片，
    /// 单节点连接会收到 MOVED 重定向错误。
    pub redis_cluster: bool,
    /// 对象存储。四个必填项缺任何一个就是 `None`——**半配置的存储比没有
    /// 存储更危险**：接口存在但每次都返回 500，客户端会以为是自己传错了。
    pub s3: Option<S3Config>,
}

/// S3 / MinIO 预签名配置。
#[derive(Debug, Clone)]
pub struct S3Config {
    /// 例如 `http://127.0.0.1:9000` 或 `https://s3.us-east-1.amazonaws.com`。
    pub endpoint: String,
    pub bucket: String,
    /// MinIO 默认 `us-east-1`；真实 S3 必须填对，否则签名对不上。
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    /// 对外可读前缀（CDN 域名）。未配置时用 `{endpoint}/{bucket}`。
    pub public_base: Option<String>,
    /// 对象键前缀，多环境共用一个 bucket 时用来隔离。
    pub path_prefix: String,
}

impl S3Config {
    /// `host[:port]`，必须与客户端 PUT 时的 Host 头完全一致。
    pub fn host(&self) -> String {
        self.endpoint
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string()
    }

    pub fn public_url(&self, key: &str) -> String {
        match &self.public_base {
            Some(base) => format!("{}/{}", base.trim_end_matches('/'), key),
            None => format!(
                "{}/{}/{}",
                self.endpoint.trim_end_matches('/'),
                self.bucket,
                key
            ),
        }
    }
}

pub const DEV_SECRET: &str = "dev-only-secret-change-me-0123456789abcdef";

impl Config {
    pub fn from_env() -> Self {
        let shards = env_usize("IM_SHARDS").unwrap_or(0);
        let shards = if shards == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        } else {
            shards
        };

        Self {
            bind: env_str("IM_BIND", "0.0.0.0:8080"),
            gateway_bind: env_str("IM_GATEWAY_BIND", "0.0.0.0:8081"),
            database_url: env_str("DATABASE_URL", "postgres://im:impass@localhost:5432/im"),
            redis_url: env::var("REDIS_URL").ok().filter(|s| !s.trim().is_empty()),
            pool_max: env_usize("IM_POOL_MAX").unwrap_or(12) as u32,
            run_migrations: env_bool("IM_RUN_MIGRATIONS", true),
            jwt_secret: env_str("IM_JWT_SECRET", DEV_SECRET),
            access_ttl_secs: env_i64("IM_ACCESS_TTL_SECS", 900),
            refresh_ttl_secs: env_i64("IM_REFRESH_TTL_SECS", 2_592_000),
            shards,
            max_conn_per_user: env_usize("IM_MAX_CONN_PER_USER").unwrap_or(5),
            max_conn_per_shard: env_usize("IM_MAX_CONN_PER_SHARD").unwrap_or(12_500),
            risk_enabled: env_bool("IM_RISK_ENABLED", true),
            admin_handles: env_list("IM_ADMIN_HANDLES"),
            trusted_proxies: env_cidrs("IM_TRUSTED_PROXIES"),
            redis_cluster: env_bool("IM_REDIS_CLUSTER", false),
            s3: s3_from_env(),
        }
    }

    pub fn is_dev_secret(&self) -> bool {
        self.jwt_secret == DEV_SECRET
    }

    /// 空列表时返回空切片，调用方无须判 `Option`。
    pub fn trusted(&self) -> &[crate::net::Cidr] {
        &self.trusted_proxies
    }
}

fn env_str(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_usize(key: &str) -> Option<usize> {
    env::var(key).ok()?.trim().parse().ok()
}

fn env_i64(key: &str, default: i64) -> i64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_list(key: &str) -> Vec<String> {
    env::var(key)
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// 解析 CIDR 列表。**非法项直接丢弃并告警**，不让整个进程起不来——
/// 一个写错的网段不该变成一次全站故障，而「悄悄忽略」又太危险，
/// 所以至少要打日志。
fn env_cidrs(key: &str) -> Vec<crate::net::Cidr> {
    env_list(key)
        .into_iter()
        .filter_map(|s| match crate::net::Cidr::parse(&s) {
            Some(c) => Some(c),
            None => {
                tracing::error!(value = %s, "忽略无法解析的可信代理网段");
                None
            }
        })
        .collect()
}

fn env_bool(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

/// 四个必填项齐全才启用对象存储。
fn s3_from_env() -> Option<S3Config> {
    let endpoint = env::var("IM_S3_ENDPOINT").ok()?.trim().to_string();
    let bucket = env::var("IM_S3_BUCKET").ok()?.trim().to_string();
    let access_key = env::var("IM_S3_ACCESS_KEY").ok()?.trim().to_string();
    let secret_key = env::var("IM_S3_SECRET_KEY").ok()?.trim().to_string();

    if endpoint.is_empty() || bucket.is_empty() || access_key.is_empty() || secret_key.is_empty() {
        return None;
    }

    Some(S3Config {
        endpoint,
        bucket,
        region: env_str("IM_S3_REGION", "us-east-1"),
        access_key,
        secret_key,
        public_base: env::var("IM_S3_PUBLIC_BASE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        path_prefix: env_str("IM_S3_PATH_PREFIX", "im"),
    })
}

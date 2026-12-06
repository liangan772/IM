//! 跨 crate 共享的类型与工具：配置、错误、ID、时间、摘要。

pub mod config;
pub mod crypto;
pub mod error;
pub mod id;
pub mod net;
pub mod sigv4;
pub mod time;
pub mod token;

pub use config::{Config, S3Config};
pub use error::{Error, Result};

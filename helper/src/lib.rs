//! otter-helper 的库部分:S3 兼容客户端和存储配置。命令行在 `main.rs`;
//! 主程序(App)也直接引用它,用来在本机测试存储账号能不能连通(决策 0016)。

pub mod config;
pub mod s3;
pub mod sign;

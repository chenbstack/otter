//! otter-helper 的库部分:S3 兼容客户端、存储配置与 DNS 服务商客户端。命令行在 `main.rs`;
//! 主程序(App)也直接引用它,用来在本机测试存储账号和 DNS 账号能不能连通(决策 0016)。

pub mod b64;
pub mod config;
pub mod dns;
pub mod dns_more;
pub mod http;
pub mod s3;
pub mod sign;
pub mod util;

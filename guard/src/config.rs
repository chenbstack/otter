//! 配置结构、路径约定与 IP/CIDR 白名单匹配。

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

pub const DEFAULT_DIR: &str = "/opt/otter/guard";
pub const CONFIG_FILE: &str = "config.json";
pub const STATE_FILE: &str = "state.json";
pub const EVENTS_FILE: &str = "events.jsonl";
pub const MAX_BAN_SECS: u64 = 30 * 24 * 3600; // 30 天上限

pub fn default_web_log_dirs() -> Vec<String> {
    vec!["/opt/otter/websites/logs".to_string()]
}

pub fn default_ssh_log_files() -> Vec<String> {
    vec![
        "/var/log/auth.log".to_string(),
        "/var/log/secure".to_string(),
    ]
}

pub fn default_whitelist() -> Vec<String> {
    vec![
        "127.0.0.1/8".to_string(),
        "::1".to_string(),
        "10.0.0.0/8".to_string(),
        "172.16.0.0/12".to_string(),
        "192.168.0.0/16".to_string(),
    ]
}

fn default_true() -> bool {
    true
}
fn default_ssh_maxretry() -> u32 {
    5
}
fn default_ssh_findtime() -> u64 {
    600
}
fn default_ssh_bantime() -> u64 {
    3600
}
fn default_probe_maxretry() -> u32 {
    5
}
fn default_probe_findtime() -> u64 {
    300
}
fn default_probe_bantime() -> u64 {
    86400
}
fn default_scan_maxretry() -> u32 {
    30
}
fn default_scan_findtime() -> u64 {
    60
}
fn default_scan_bantime() -> u64 {
    3600
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ssh_maxretry")]
    pub maxretry: u32,
    #[serde(default = "default_ssh_findtime")]
    pub findtime: u64,
    #[serde(default = "default_ssh_bantime")]
    pub bantime: u64,
}

impl RuleConfig {
    pub fn ssh_default() -> Self {
        Self {
            enabled: true,
            maxretry: default_ssh_maxretry(),
            findtime: default_ssh_findtime(),
            bantime: default_ssh_bantime(),
        }
    }

    pub fn web_probe_default() -> Self {
        Self {
            enabled: true,
            maxretry: default_probe_maxretry(),
            findtime: default_probe_findtime(),
            bantime: default_probe_bantime(),
        }
    }

    pub fn web_scan_default() -> Self {
        Self {
            enabled: true,
            maxretry: default_scan_maxretry(),
            findtime: default_scan_findtime(),
            bantime: default_scan_bantime(),
        }
    }

    pub fn web_cc_default() -> Self {
        Self {
            enabled: false,
            maxretry: 200,
            findtime: 10,
            bantime: 600,
        }
    }
}

fn default_ssh_port() -> u16 {
    22
}
fn default_knock_window() -> u64 {
    10
}
fn default_knock_open() -> u64 {
    60
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnockConfig {
    /// 是否启用 SSH 前置敲门（默认关闭）
    #[serde(default)]
    pub enabled: bool,
    /// 受保护的 SSH 端口（默认 22）
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    /// 顺序敲门的 UDP 高位端口序列（通常 3 个，范围 20000-60000）
    #[serde(default)]
    pub ports: Vec<u16>,
    /// 完成全部敲门的时间窗口（秒，默认 10 秒）
    #[serde(default = "default_knock_window")]
    pub window_secs: u64,
    /// 敲门成功后对来源 IP 放行 SSH 的时长（秒，默认 60 秒；已建立会话不断开）
    #[serde(default = "default_knock_open")]
    pub open_secs: u64,
}

impl Default for KnockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ssh_port: default_ssh_port(),
            ports: Vec::new(),
            window_secs: default_knock_window(),
            open_secs: default_knock_open(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardConfig {
    #[serde(default = "RuleConfig::ssh_default")]
    pub ssh: RuleConfig,
    #[serde(default = "RuleConfig::web_probe_default")]
    pub web_probe: RuleConfig,
    #[serde(default = "RuleConfig::web_scan_default")]
    pub web_scan: RuleConfig,
    /// 单 IP 高频请求防刷（CC 防护，默认关闭避免误伤高并发正常站点）
    #[serde(default = "RuleConfig::web_cc_default")]
    pub web_cc: RuleConfig,
    /// 24 小时内累犯封禁时长翻倍（上限 30 天）
    #[serde(default = "default_true")]
    pub escalate: bool,
    #[serde(default = "default_whitelist")]
    pub whitelist: Vec<String>,
    #[serde(default = "default_web_log_dirs")]
    pub web_log_dirs: Vec<String>,
    /// 开启网站防护的站点列表（对应 `<site>.access.log` 的站点名；默认为空 = 不对任何站点生效）
    #[serde(default)]
    pub web_sites: Vec<String>,
    #[serde(default = "default_ssh_log_files")]
    pub ssh_log_files: Vec<String>,
    /// 自定义敏感路径关键字（为空则仅用内置列表）
    #[serde(default)]
    pub extra_probe_paths: Vec<String>,
    /// SSH 前置敲门（Port Knocking，可选，默认关闭）
    #[serde(default)]
    pub knock: KnockConfig,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            ssh: RuleConfig::ssh_default(),
            web_probe: RuleConfig::web_probe_default(),
            web_scan: RuleConfig::web_scan_default(),
            web_cc: RuleConfig::web_cc_default(),
            escalate: true,
            whitelist: default_whitelist(),
            web_log_dirs: default_web_log_dirs(),
            web_sites: Vec::new(),
            ssh_log_files: default_ssh_log_files(),
            extra_probe_paths: Vec::new(),
            knock: KnockConfig::default(),
        }
    }
}

impl GuardConfig {
    pub fn load(dir: &Path) -> Self {
        let p = dir.join(CONFIG_FILE);
        let Ok(raw) = std::fs::read_to_string(&p) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn config_path(dir: &Path) -> PathBuf {
        dir.join(CONFIG_FILE)
    }

    /// 检查 IP 是否命中硬编码保护白名单或用户配置的白名单
    pub fn is_whitelisted(&self, ip: IpAddr) -> bool {
        if is_always_safe(ip) {
            return true;
        }
        self.whitelist
            .iter()
            .filter_map(|s| IpCidr::parse(s))
            .any(|c| c.contains(ip))
    }
}

/// 永远不可封禁的地址（回环、未指定、链路本地）
pub fn is_always_safe(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || ((v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpCidr {
    V4(u32, u8),
    V6(u128, u8),
}

impl IpCidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        if let Some((ip_s, pfx_s)) = s.split_once('/') {
            let ip: IpAddr = ip_s.trim().parse().ok()?;
            let pfx: u8 = pfx_s.trim().parse().ok()?;
            match ip {
                IpAddr::V4(v4) if pfx <= 32 => Some(Self::V4(u32::from(v4), pfx)),
                IpAddr::V6(v6) if pfx <= 128 => Some(Self::V6(u128::from(v6), pfx)),
                _ => None,
            }
        } else {
            let ip: IpAddr = s.parse().ok()?;
            match ip {
                IpAddr::V4(v4) => Some(Self::V4(u32::from(v4), 32)),
                IpAddr::V6(v6) => Some(Self::V6(u128::from(v6), 128)),
            }
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (Self::V4(net, pfx), IpAddr::V4(v4)) => {
                if pfx == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - pfx);
                (net & mask) == (u32::from(v4) & mask)
            }
            (Self::V6(net, pfx), IpAddr::V6(v6)) => {
                if pfx == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - pfx);
                (net & mask) == (u128::from(v6) & mask)
            }
            // IPv4-mapped IPv6 (::ffff:1.2.3.4)
            (Self::V4(_, _), IpAddr::V6(v6)) => {
                if let Some(v4) = ipv4_mapped(v6) {
                    self.contains(IpAddr::V4(v4))
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

fn ipv4_mapped(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let segs = v6.segments();
    if segs[0..5] == [0, 0, 0, 0, 0] && segs[5] == 0xffff {
        Some(Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_and_whitelist_matching() {
        let mut cfg = GuardConfig::default();
        cfg.whitelist.push("203.0.113.42".into());
        cfg.whitelist.push("2001:db8::/32".into());

        assert!(cfg.is_whitelisted("127.0.0.1".parse().unwrap()));
        assert!(cfg.is_whitelisted("::1".parse().unwrap()));
        assert!(cfg.is_whitelisted("10.20.30.40".parse().unwrap()));
        assert!(cfg.is_whitelisted("172.18.0.5".parse().unwrap()));
        assert!(cfg.is_whitelisted("203.0.113.42".parse().unwrap()));
        assert!(cfg.is_whitelisted("2001:db8::1234".parse().unwrap()));
        assert!(!cfg.is_whitelisted("198.51.100.7".parse().unwrap()));
        assert!(!cfg.is_whitelisted("2001:db9::1".parse().unwrap()));
    }
}

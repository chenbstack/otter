//! 独立轻量入侵防护组件 `otter-guard` 的客户端协议、部署与控制封装。
//! - 二进制按需部署到 `/usr/local/bin/otter-guard` 并注册 `otter-guard.service`（systemd 硬限额 32MB / 10% CPU）；
//! - 零端口暴露，所有状态探测、封禁/解封与配置变更统一通过现有 SSH 执行 CLI。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GUARD_BIN: &str = "/usr/local/bin/otter-guard";
pub const GUARD_DIR: &str = "/opt/otter/guard";
pub const GUARD_VERSION: &str = env!("GUARD_VERSION");

static GUARD_X86: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guard-x86_64.gz"));
static GUARD_ARM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guard-aarch64.gz"));

/// 常用封禁时长档位（秒）
pub const BANTIMES: [(u64, &str); 5] = [
    (600, "10 分钟"),
    (3600, "1 小时"),
    (86400, "1 天"),
    (604800, "7 天"),
    (0, "永久"),
];

/// 常用统计窗口档位（秒）
pub const FINDTIMES: [(u64, &str); 3] = [(300, "5 分钟"), (600, "10 分钟"), (1800, "30 分钟")];

/// 常用失败次数档位
pub const MAXRETRIES: [u32; 4] = [3, 5, 10, 20];

/// 网站高频扫描触发次数档位
pub const WEB_SCAN_MAXRETRIES: [u32; 4] = [15, 30, 60, 100];
/// 网站高频扫描统计窗口档位（秒）
pub const WEB_SCAN_FINDTIMES: [(u64, &str); 3] = [(60, "1 分钟"), (300, "5 分钟"), (600, "10 分钟")];
/// 网站 CC 防刷触发次数档位
pub const WEB_CC_MAXRETRIES: [u32; 4] = [100, 200, 500, 1000];
/// 网站 CC 防刷统计窗口档位（秒）
pub const WEB_CC_FINDTIMES: [(u64, &str); 3] = [(10, "10 秒"), (30, "30 秒"), (60, "1 分钟")];
/// 手动封禁时长档位（秒）
pub const MANUAL_BANTIMES: [(u64, &str); 4] = [(3600, "1 小时"), (86400, "1 天"), (604800, "7 天"), (0, "永久")];
/// SSH 敲门后放行时长档位（秒）
pub const KNOCK_OPENTIMES: [(u64, &str); 4] = [(30, "30 秒"), (60, "1 分钟"), (300, "5 分钟"), (600, "10 分钟")];

pub fn guard_gz(arch: &str) -> Option<&'static [u8]> {
    let b = match arch {
        "x86_64" | "amd64" => GUARD_X86,
        "aarch64" | "arm64" => GUARD_ARM,
        _ => return None,
    };
    (!b.is_empty()).then_some(b)
}

pub fn guard_base64(arch: &str) -> Option<String> {
    guard_gz(arch).map(b64_encode)
}

fn b64_encode(input: &[u8]) -> String {
    const TAB: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TAB[((n >> 18) & 63) as usize] as char);
        out.push(TAB[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TAB[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TAB[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardRuleConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_maxretry")]
    pub maxretry: u32,
    #[serde(default = "default_findtime")]
    pub findtime: u64,
    #[serde(default = "default_bantime")]
    pub bantime: u64,
}

fn default_true() -> bool {
    true
}
fn default_maxretry() -> u32 {
    5
}
fn default_findtime() -> u64 {
    600
}
fn default_bantime() -> u64 {
    3600
}

impl GuardRuleConfig {
    pub fn ssh_default() -> Self {
        Self { enabled: true, maxretry: 5, findtime: 600, bantime: 3600 }
    }
    pub fn web_probe_default() -> Self {
        Self { enabled: true, maxretry: 5, findtime: 300, bantime: 86400 }
    }
    pub fn web_scan_default() -> Self {
        Self { enabled: true, maxretry: 30, findtime: 60, bantime: 3600 }
    }
    pub fn web_cc_default() -> Self {
        Self { enabled: false, maxretry: 200, findtime: 10, bantime: 600 }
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
pub struct GuardKnockConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default = "default_knock_window")]
    pub window_secs: u64,
    #[serde(default = "default_knock_open")]
    pub open_secs: u64,
}

impl Default for GuardKnockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ssh_port: 22,
            ports: Vec::new(),
            window_secs: 10,
            open_secs: 60,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardConfig {
    #[serde(default = "GuardRuleConfig::ssh_default")]
    pub ssh: GuardRuleConfig,
    #[serde(default = "GuardRuleConfig::web_probe_default")]
    pub web_probe: GuardRuleConfig,
    #[serde(default = "GuardRuleConfig::web_scan_default")]
    pub web_scan: GuardRuleConfig,
    #[serde(default = "GuardRuleConfig::web_cc_default")]
    pub web_cc: GuardRuleConfig,
    #[serde(default = "default_true")]
    pub escalate: bool,
    #[serde(default = "default_whitelist")]
    pub whitelist: Vec<String>,
    #[serde(default = "default_web_log_dirs")]
    pub web_log_dirs: Vec<String>,
    #[serde(default)]
    pub web_sites: Vec<String>,
    #[serde(default = "default_ssh_log_files")]
    pub ssh_log_files: Vec<String>,
    #[serde(default)]
    pub extra_probe_paths: Vec<String>,
    #[serde(default)]
    pub knock: GuardKnockConfig,
}

fn default_whitelist() -> Vec<String> {
    vec![
        "127.0.0.1/8".into(),
        "::1".into(),
        "10.0.0.0/8".into(),
        "172.16.0.0/12".into(),
        "192.168.0.0/16".into(),
    ]
}

fn default_web_log_dirs() -> Vec<String> {
    vec!["/opt/otter/websites/logs".into()]
}

fn default_ssh_log_files() -> Vec<String> {
    vec!["/var/log/auth.log".into(), "/var/log/secure".into()]
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            ssh: GuardRuleConfig::ssh_default(),
            web_probe: GuardRuleConfig::web_probe_default(),
            web_scan: GuardRuleConfig::web_scan_default(),
            web_cc: GuardRuleConfig::web_cc_default(),
            escalate: true,
            whitelist: default_whitelist(),
            web_log_dirs: default_web_log_dirs(),
            web_sites: Vec::new(),
            ssh_log_files: default_ssh_log_files(),
            extra_probe_paths: Vec::new(),
            knock: GuardKnockConfig::default(),
        }
    }
}

impl GuardConfig {
    /// 构建初始配置，自动把本次 SSH 连接来源 IP 加入白名单防止误封
    pub fn initial(client_ip: &str) -> Self {
        let mut cfg = Self::default();
        let ip = client_ip.trim();
        if !ip.is_empty() && !cfg.whitelist.iter().any(|w| w == ip) {
            cfg.whitelist.push(ip.to_string());
        }
        cfg
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveBan {
    pub ip: String,
    pub rule: String,
    pub reason: String,
    #[serde(default)]
    pub sample: String,
    pub banned_at: u64,
    pub expires_at: u64,
    pub duration_secs: u64,
    #[serde(default)]
    pub offenses: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BanEvent {
    pub ts: u64,
    pub action: String,
    pub ip: String,
    pub rule: String,
    pub reason: String,
    #[serde(default)]
    pub sample: String,
    pub duration_secs: u64,
    #[serde(default)]
    pub offenses: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuardStatus {
    pub checked: bool,
    pub installed: bool,
    pub active: bool,
    pub arch: String,
    pub client: String,
    pub version: String,
    pub backend: String,
    pub now: u64,
    pub total_bans: u64,
    pub ssh_lines: u64,
    pub ssh_hits: u64,
    pub web_lines: u64,
    pub web_hits: u64,
    pub failing_now: usize,
    pub cpu_pct: Option<String>,
    pub peak_cpu_pct: Option<String>,
    pub rss_kb: Option<u64>,
    pub peak_rss_kb: Option<u64>,
    pub uptime_secs: u64,
    pub active_bans: Vec<ActiveBan>,
    pub recent_events: Vec<BanEvent>,
    pub available_web_sites: Vec<String>,
    pub config: GuardConfig,
}

impl GuardStatus {
    pub fn needs_upgrade(&self) -> bool {
        self.installed && !self.version.is_empty() && self.version != GUARD_VERSION
    }
}

/// 探测服务器架构、`otter-guard` 安装/运行状态、当前 SSH 来源 IP 与规则详情
pub fn status_script() -> String {
    format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         echo \"arch=$(uname -m)\"\n\
         echo \"client=${{SSH_CONNECTION%% *}}\"\n\
         if [ -x '{b}' ]; then echo 'installed=1'; else echo 'installed=0'; fi\n\
         if systemctl is-active --quiet otter-guard 2>/dev/null; then\n\
           echo 'active=1'\n\
           PID=$(systemctl show -p MainPID --value otter-guard 2>/dev/null || true)\n\
           if [ -n \"$PID\" ] && [ \"$PID\" != \"0\" ]; then\n\
             ps -p \"$PID\" -o pcpu=,rss= 2>/dev/null | awk '{{printf \"cpu=%s\\nrss_kb=%s\\n\",$1,$2}}'\n\
           fi\n\
         else\n\
           echo 'active=0'\n\
         fi\n\
         if [ -x '{b}' ]; then echo \"json=$('{b}' status 2>/dev/null || true)\"; fi\n",
        b = GUARD_BIN
    )
}

pub fn parse_status(raw: &str) -> GuardStatus {
    let mut st = GuardStatus {
        checked: true,
        config: GuardConfig::default(),
        ..Default::default()
    };
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("arch=") {
            st.arch = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("client=") {
            st.client = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("installed=") {
            st.installed = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("active=") {
            st.active = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("cpu=") {
            let t = v.trim();
            if !t.is_empty() {
                st.cpu_pct = Some(t.to_string());
            }
        } else if let Some(v) = line.strip_prefix("rss_kb=") {
            st.rss_kb = v.trim().parse::<u64>().ok();
        } else if let Some(j) = line.strip_prefix("json=")
            && let Ok(v) = serde_json::from_str::<Value>(j.trim())
        {
            st.version = v.get("version").and_then(|x| x.as_str()).unwrap_or("").to_string();
            st.backend = v.get("backend").and_then(|x| x.as_str()).unwrap_or("").to_string();
            st.now = v.get("now").and_then(|x| x.as_u64()).unwrap_or(0);
            st.total_bans = v.get("total_bans").and_then(|x| x.as_u64()).unwrap_or(0);
            st.ssh_lines = v.get("ssh_lines").and_then(|x| x.as_u64()).unwrap_or(0);
            st.ssh_hits = v.get("ssh_hits").and_then(|x| x.as_u64()).unwrap_or(0);
            st.web_lines = v.get("web_lines").and_then(|x| x.as_u64()).unwrap_or(0);
            st.web_hits = v.get("web_hits").and_then(|x| x.as_u64()).unwrap_or(0);
            st.failing_now = v.get("failing_now").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            if let Some(arr) = v.get("active_bans")
                && let Ok(list) = serde_json::from_value::<Vec<ActiveBan>>(arr.clone())
            {
                st.active_bans = list;
            }
            if let Some(arr) = v.get("recent_events")
                && let Ok(list) = serde_json::from_value::<Vec<BanEvent>>(arr.clone())
            {
                st.recent_events = list;
            }
            if let Some(arr) = v.get("available_web_sites")
                && let Ok(list) = serde_json::from_value::<Vec<String>>(arr.clone())
            {
                st.available_web_sites = list;
            }
            if let Some(m) = v.get("metrics") {
                if let Some(c) = m.get("cpu_pct_x10").and_then(|x| x.as_u64()) {
                    st.cpu_pct = Some(format!("{:.1}", c as f64 / 10.0));
                }
                if let Some(pc) = m.get("peak_cpu_pct_x10").and_then(|x| x.as_u64()) {
                    st.peak_cpu_pct = Some(format!("{:.1}", pc as f64 / 10.0));
                }
                if let Some(r) = m.get("rss_kb").and_then(|x| x.as_u64()) {
                    st.rss_kb = Some(r);
                }
                if let Some(pr) = m.get("peak_rss_kb").and_then(|x| x.as_u64()) {
                    st.peak_rss_kb = Some(pr);
                }
                st.uptime_secs = m.get("uptime_secs").and_then(|x| x.as_u64()).unwrap_or(0);
            }
            if let Some(cfg) = v.get("config")
                && let Ok(parsed) = serde_json::from_value::<GuardConfig>(cfg.clone())
            {
                st.config = parsed;
            }
        }
    }
    st
}

/// 生成部署/升级 `otter-guard` 的脚本（stdin 传入 base64 编码的 gzip 二进制）
/// 若服务器上尚无 `config.json`，写入带当前客户端白名单的初始配置；若已有配置则保留不覆盖。
pub fn install_script(arch: &str, initial_cfg: &GuardConfig) -> Result<(String, String), String> {
    let b64 = guard_base64(arch)
        .ok_or_else(|| format!("当前构建未内嵌 {arch} 架构的 otter-guard 二进制，请先运行 scripts/build-guard.sh"))?;
    let cfg_json = serde_json::to_string_pretty(initial_cfg)
        .map_err(|e| format!("序列化初始配置失败: {e}"))?;
    let script = format!(
        "set -e\n\
         PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         mkdir -p /usr/local/bin '{d}'\n\
         base64 -d | gunzip > '{b}.tmp'\n\
         chmod 755 '{b}.tmp'\n\
         mv '{b}.tmp' '{b}'\n\
         if [ ! -f '{d}/config.json' ]; then\n\
         cat > '{d}/config.json' <<'OTTER_GUARD_CFG'\n\
         {cfg_json}\n\
         OTTER_GUARD_CFG\n\
         fi\n\
         cat > /etc/systemd/system/otter-guard.service <<'EOF'\n\
         [Unit]\n\
         Description=Otter Lightweight Intrusion Prevention Daemon\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={b} run\n\
         ExecStopPost=-{b} clear\n\
         Restart=always\n\
         RestartSec=3\n\
         Nice=10\n\
         MemoryMax=32M\n\
         CPUQuota=10%\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n\
         EOF\n\
         systemctl daemon-reload\n\
         systemctl enable --now otter-guard\n\
         systemctl restart otter-guard\n\
         '{b}' status\n",
        b = GUARD_BIN,
        d = GUARD_DIR,
    );
    Ok((script, b64))
}

/// 保存配置到 `/opt/otter/guard/config.json`（stdin 传入 JSON）
pub fn save_config_script(cfg: &GuardConfig) -> Result<(String, String), String> {
    let json = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败: {e}"))?;
    let script = format!(
        "set -e\n\
         mkdir -p '{d}'\n\
         cat > '{d}/config.json.tmp'\n\
         mv '{d}/config.json.tmp' '{d}/config.json'\n\
         echo ok\n",
        d = GUARD_DIR
    );
    Ok((script, json))
}

/// 在服务器上避开常见端口与使用中端口随机生成 3 个高位敲门端口，并直接原子更新 config.json
pub fn rotate_knock_ports_script(cfg: &GuardConfig, enable: bool, ssh_port: u16) -> Result<(String, String), String> {
    let mut next = cfg.clone();
    next.knock.enabled = enable;
    if ssh_port > 0 {
        next.knock.ssh_port = ssh_port;
    }
    if next.knock.window_secs == 0 {
        next.knock.window_secs = 10;
    }
    if next.knock.open_secs == 0 {
        next.knock.open_secs = 60;
    }
    let exclude = cfg
        .knock
        .ports
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    // 用占位标记让远端脚本替换为新生成的 JSON 数组，无需依赖 jq/python
    next.knock.ports = vec![65531, 65532, 65533];
    let tpl = serde_json::to_string_pretty(&next).map_err(|e| format!("序列化配置失败: {e}"))?;
    let needle = "[\n      65531,\n      65532,\n      65533\n    ]";
    if !tpl.contains(needle) {
        return Err("生成敲门配置模板失败".into());
    }
    let tpl_marked = tpl.replace(needle, "__OTTER_KNOCK_PORTS__");
    let excl_arg = if exclude.is_empty() {
        String::new()
    } else {
        format!(" --exclude '{}'", exclude)
    };
    let script = format!(
        "set -e\n\
         PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         mkdir -p '{d}'\n\
         PORTS=$('{b}' pick-knock-ports --count 3{excl_arg})\n\
         case \"$PORTS\" in\n\
           \\[*\\]) ;;\n\
           *) echo \"挑选空闲高位端口失败: $PORTS\" >&2; exit 1 ;;\n\
         esac\n\
         sed \"s/__OTTER_KNOCK_PORTS__/$PORTS/g\" > '{d}/config.json.tmp'\n\
         mv '{d}/config.json.tmp' '{d}/config.json'\n\
         echo \"NEW_PORTS=$PORTS\"\n",
        b = GUARD_BIN,
        d = GUARD_DIR,
    );
    Ok((script, tpl_marked))
}

/// 启动或停止 `otter-guard.service`
pub fn service_script(enable: bool) -> String {
    if enable {
        "set -e\nsystemctl enable --now otter-guard\necho ok\n".to_string()
    } else {
        format!(
            "set -e\n\
             systemctl disable --now otter-guard 2>/dev/null || true\n\
             if [ -x '{b}' ]; then '{b}' clear 2>/dev/null || true; fi\n\
             echo ok\n",
            b = GUARD_BIN
        )
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn ban_script(ip: &str, duration_secs: u64, reason: &str) -> Result<String, String> {
    let ip = ip.trim();
    if ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("「{ip}」不是有效的 IP 地址"));
    }
    Ok(format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         '{b}' ban {ip} --duration {duration_secs} --reason {reason}\n",
        b = GUARD_BIN,
        ip = sh_quote(ip),
        reason = sh_quote(reason),
    ))
}

pub fn unban_script(ip: &str) -> Result<String, String> {
    let ip = ip.trim();
    if ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("「{ip}」不是有效的 IP 地址"));
    }
    Ok(format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         '{b}' unban {ip}\n",
        b = GUARD_BIN,
        ip = sh_quote(ip),
    ))
}

pub fn unban_all_script() -> String {
    format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         '{b}' unban-all\n",
        b = GUARD_BIN
    )
}

pub fn fmt_secs(secs: u64) -> String {
    if secs == 0 {
        return "永久".into();
    }
    if secs % 86400 == 0 {
        format!("{} 天", secs / 86400)
    } else if secs % 3600 == 0 {
        format!("{} 小时", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{secs} 秒")
    }
}

pub fn fmt_remaining(expires_at: u64, now: u64) -> String {
    if expires_at == 0 {
        return "永久".into();
    }
    let rem = expires_at.saturating_sub(now);
    if rem == 0 {
        return "即将到期".into();
    }
    if rem >= 86400 {
        format!("{}天{}小时", rem / 86400, (rem % 86400) / 3600)
    } else if rem >= 3600 {
        format!("{}小时{}分", rem / 3600, (rem % 3600) / 60)
    } else if rem >= 60 {
        format!("{}分{}秒", rem / 60, rem % 60)
    } else {
        format!("{rem}秒")
    }
}

pub fn rule_label(rule: &str) -> &'static str {
    match rule {
        "ssh" => "SSH 防爆破",
        "web-probe" => "网站敏感探测",
        "web-scan" => "网站高频扫描",
        "web-cc" => "网站高频防刷",
        "knock" => "SSH 敲门放行",
        "manual" => "手动封禁",
        _ => "防护规则",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_guard_status_json() {
        let raw = "arch=x86_64\nclient=203.0.113.9\ninstalled=1\nactive=1\njson={\"version\":\"0.1.0\",\"backend\":\"nftables\",\"now\":1700000100,\"total_bans\":12,\"active_bans\":[{\"ip\":\"198.51.100.7\",\"rule\":\"ssh\",\"reason\":\"SSH 暴力破解\",\"sample\":\"Failed password\",\"banned_at\":1700000000,\"expires_at\":1700003600,\"duration_secs\":3600,\"offenses\":2}],\"recent_events\":[],\"config\":{\"ssh\":{\"enabled\":true,\"maxretry\":5,\"findtime\":600,\"bantime\":3600},\"web_probe\":{\"enabled\":true,\"maxretry\":5,\"findtime\":300,\"bantime\":86400},\"web_scan\":{\"enabled\":true,\"maxretry\":30,\"findtime\":60,\"bantime\":3600},\"escalate\":true,\"whitelist\":[\"127.0.0.1/8\",\"203.0.113.9\"]}}\n";
        let st = parse_status(raw);
        assert!(st.installed);
        assert!(st.active);
        assert_eq!(st.arch, "x86_64");
        assert_eq!(st.client, "203.0.113.9");
        assert_eq!(st.backend, "nftables");
        assert_eq!(st.total_bans, 12);
        assert_eq!(st.active_bans.len(), 1);
        assert_eq!(st.active_bans[0].ip, "198.51.100.7");
        assert_eq!(st.active_bans[0].offenses, 2);
        assert_eq!(st.config.whitelist.len(), 2);
    }
}

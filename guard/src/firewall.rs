//! 防火墙执行层：优先使用 nftables 独立表（inet otter_guard + set timeout，O(1) 且兼容 Docker forward），
//! 不可用时自动降级到 iptables/ip6tables 独立链（OTTER-GUARD，挂载到 INPUT 与 DOCKER-USER）。

use crate::config::{IpCidr, KnockConfig};
use std::net::IpAddr;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirewallBackend {
    Nftables,
    Iptables,
    None,
}

impl FirewallBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nftables => "nftables",
            Self::Iptables => "iptables",
            Self::None => "none",
        }
    }

    /// 探测当前宿主机可用的防火墙后端
    pub fn detect() -> Self {
        if cmd_ok("nft", &["list", "tables"]) {
            return Self::Nftables;
        }
        if cmd_ok("iptables", &["-L", "-n"]) {
            return Self::Iptables;
        }
        Self::None
    }

    /// 幂等初始化独立表/链（不会触碰用户原有规则）
    pub fn ensure_setup(&self) -> Result<(), String> {
        match self {
            Self::Nftables => {
                // 使用 nft -f - 原子创建表、集合与双 hook（input + forward）
                let script = r#"
table inet otter_guard {
    set ban4 {
        type ipv4_addr
        flags timeout
    }
    set ban6 {
        type ipv6_addr
        flags timeout
    }
    set knock_allow4 {
        type ipv4_addr
        flags timeout
    }
    set knock_allow6 {
        type ipv6_addr
        flags timeout
    }
    chain input {
        type filter hook input priority -10; policy accept;
        ip saddr @ban4 drop
        ip6 saddr @ban6 drop
    }
    chain forward {
        type filter hook forward priority -10; policy accept;
        ip saddr @ban4 drop
        ip6 saddr @ban6 drop
    }
}
"#;
                // 若表已存在，nft -f - 会安全合并而不清空已有元素
                run_stdin("nft", &["-f", "-"], script)
            }
            Self::Iptables => {
                setup_iptables_family("iptables")?;
                // IPv6 尽力初始化（宿主机可能禁用了 IPv6）
                let _ = setup_iptables_family("ip6tables");
                Ok(())
            }
            Self::None => Err("未检测到 nftables 或 iptables".to_string()),
        }
    }

    /// 封禁指定 IP（duration_secs > 0 时使用内核 timeout；0 表示永久）
    pub fn ban(&self, ip: IpAddr, duration_secs: u64) -> Result<(), String> {
        match self {
            Self::Nftables => {
                let set = match ip {
                    IpAddr::V4(_) => "ban4",
                    IpAddr::V6(_) => "ban6",
                };
                // 先删再加，确保已有 IP 的 timeout 能被刷新（续期/累犯加倍）
                let _ = run("nft", &["delete", "element", "inet", "otter_guard", set, &format!("{{ {ip} }}")]);
                let elem = if duration_secs > 0 {
                    format!("{{ {ip} timeout {duration_secs}s }}")
                } else {
                    format!("{{ {ip} }}")
                };
                run("nft", &["add", "element", "inet", "otter_guard", set, &elem])
            }
            Self::Iptables => {
                let bin = match ip {
                    IpAddr::V4(_) => "iptables",
                    IpAddr::V6(_) => "ip6tables",
                };
                let ip_s = ip.to_string();
                if !cmd_ok(bin, &["-C", "OTTER-GUARD", "-s", &ip_s, "-j", "DROP"]) {
                    run(bin, &["-I", "OTTER-GUARD", "1", "-s", &ip_s, "-j", "DROP"])?;
                }
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    /// 解封指定 IP
    pub fn unban(&self, ip: IpAddr) -> Result<(), String> {
        match self {
            Self::Nftables => {
                let set = match ip {
                    IpAddr::V4(_) => "ban4",
                    IpAddr::V6(_) => "ban6",
                };
                // 不存在时忽略报错
                let _ = run("nft", &["delete", "element", "inet", "otter_guard", set, &format!("{{ {ip} }}")]);
                Ok(())
            }
            Self::Iptables => {
                let bin = match ip {
                    IpAddr::V4(_) => "iptables",
                    IpAddr::V6(_) => "ip6tables",
                };
                let ip_s = ip.to_string();
                for _ in 0..8 {
                    if !cmd_ok(bin, &["-D", "OTTER-GUARD", "-s", &ip_s, "-j", "DROP"]) {
                        break;
                    }
                }
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    /// 清空全部已封禁 IP（仅清空黑名单集合/链，不影响 SSH 敲门规则与防护运行）
    pub fn flush_bans(&self) -> Result<(), String> {
        match self {
            Self::Nftables => {
                let _ = run("nft", &["flush", "set", "inet", "otter_guard", "ban4"]);
                let _ = run("nft", &["flush", "set", "inet", "otter_guard", "ban6"]);
                Ok(())
            }
            Self::Iptables => {
                let _ = run("iptables", &["-F", "OTTER-GUARD"]);
                let _ = run("ip6tables", &["-F", "OTTER-GUARD"]);
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    /// 同步 SSH 前置敲门防火墙规则（已建立连接、回环、白名单、已敲门 IP 放行，其余 SSH 流量 DROP）
    pub fn sync_knock(&self, cfg: &KnockConfig, whitelist: &[String]) -> Result<(), String> {
        let active = cfg.enabled && cfg.ssh_port > 0 && cfg.ports.len() >= 2;
        match self {
            Self::Nftables => {
                let mut script = String::from(
                    "flush chain inet otter_guard input\n\
                     add rule inet otter_guard input ip saddr @ban4 drop\n\
                     add rule inet otter_guard input ip6 saddr @ban6 drop\n",
                );
                if active {
                    let sp = cfg.ssh_port;
                    // 已建立连接与回环永远放行，防止开启瞬间断开当前 SSH 会话
                    script.push_str("add rule inet otter_guard input ct state established,related accept\n");
                    script.push_str("add rule inet otter_guard input iifname \"lo\" accept\n");
                    // 白名单 IP/CIDR 跳过敲门
                    for wl in whitelist {
                        let s = wl.trim();
                        if let Some(cidr) = IpCidr::parse(s) {
                            match cidr {
                                IpCidr::V4(_, _) => script.push_str(&format!(
                                    "add rule inet otter_guard input ip saddr {s} tcp dport {sp} accept\n"
                                )),
                                IpCidr::V6(_, _) => script.push_str(&format!(
                                    "add rule inet otter_guard input ip6 saddr {s} tcp dport {sp} accept\n"
                                )),
                            }
                        }
                    }
                    // 已敲门放行集合
                    script.push_str(&format!(
                        "add rule inet otter_guard input ip saddr @knock_allow4 tcp dport {sp} accept\n\
                         add rule inet otter_guard input ip6 saddr @knock_allow6 tcp dport {sp} accept\n\
                         add rule inet otter_guard input tcp dport {sp} drop\n"
                    ));
                }
                run_stdin("nft", &["-f", "-"], &script)?;
                // 若宿主机同时存在 iptables（如 ufw / 1Panel / Docker 规则），在 INPUT 头部维护独立链放行敲门 UDP 端口
                sync_iptables_knock_udp("iptables", active, &cfg.ports);
                sync_iptables_knock_udp("ip6tables", active, &cfg.ports);
                Ok(())
            }
            Self::Iptables => {
                sync_iptables_knock("iptables", active, cfg.ssh_port, whitelist, false)?;
                let _ = sync_iptables_knock("ip6tables", active, cfg.ssh_port, whitelist, true);
                sync_iptables_knock_udp("iptables", active, &cfg.ports);
                sync_iptables_knock_udp("ip6tables", active, &cfg.ports);
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    /// 敲门成功后临时放行来源 IP 访问 SSH 端口
    pub fn allow_knock_ip(&self, ip: IpAddr, open_secs: u64) -> Result<(), String> {
        let secs = open_secs.clamp(10, 3600);
        match self {
            Self::Nftables => {
                let set = match ip {
                    IpAddr::V4(_) => "knock_allow4",
                    IpAddr::V6(_) => "knock_allow6",
                };
                let _ = run("nft", &["delete", "element", "inet", "otter_guard", set, &format!("{{ {ip} }}")]);
                run("nft", &["add", "element", "inet", "otter_guard", set, &format!("{{ {ip} timeout {secs}s }}")])
            }
            Self::Iptables => {
                let bin = match ip {
                    IpAddr::V4(_) => "iptables",
                    IpAddr::V6(_) => "ip6tables",
                };
                let ip_s = ip.to_string();
                if cmd_ok(bin, &["-L", "OTTER-KNOCK", "-n"])
                    && !cmd_ok(bin, &["-C", "OTTER-KNOCK", "-s", &ip_s, "-j", "ACCEPT"])
                {
                    let _ = run(bin, &["-I", "OTTER-KNOCK", "1", "-s", &ip_s, "-j", "ACCEPT"]);
                }
                Ok(())
            }
            Self::None => Ok(()),
        }
    }

    /// 清空并移除 Otter 独立表/链（停用服务时调用）
    pub fn clear(&self) -> Result<(), String> {
        // 清理可能挂载的敲门 UDP 放行独立链
        sync_iptables_knock_udp("iptables", false, &[]);
        sync_iptables_knock_udp("ip6tables", false, &[]);
        match self {
            Self::Nftables => {
                let _ = run("nft", &["delete", "table", "inet", "otter_guard"]);
                Ok(())
            }
            Self::Iptables => {
                clear_iptables_family("iptables");
                clear_iptables_family("ip6tables");
                Ok(())
            }
            Self::None => Ok(()),
        }
    }
}

fn setup_iptables_family(bin: &str) -> Result<(), String> {
    if !cmd_ok(bin, &["-L", "OTTER-GUARD", "-n"]) {
        run(bin, &["-N", "OTTER-GUARD"])?;
    }
    if !cmd_ok(bin, &["-C", "INPUT", "-j", "OTTER-GUARD"]) {
        run(bin, &["-I", "INPUT", "1", "-j", "OTTER-GUARD"])?;
    }
    // 如果存在 Docker 的 DOCKER-USER 链，则一并挂载以拦截容器端口流量
    if cmd_ok(bin, &["-L", "DOCKER-USER", "-n"])
        && !cmd_ok(bin, &["-C", "DOCKER-USER", "-j", "OTTER-GUARD"])
    {
        let _ = run(bin, &["-I", "DOCKER-USER", "1", "-j", "OTTER-GUARD"]);
    }
    Ok(())
}

/// 在宿主机 iptables/ip6tables 的 INPUT 顶部维护独立链 `OTTER-KNOCK-UDP`，
/// 确保敲门 UDP 包不会被 ufw / 1Panel / 自定义默认 DROP 规则拦在 otter-guard 之外。
fn sync_iptables_knock_udp(bin: &str, active: bool, ports: &[u16]) {
    if !cmd_ok(bin, &["-L", "INPUT", "-n"]) {
        return;
    }
    if !active || ports.is_empty() {
        for _ in 0..4 {
            if !cmd_ok(bin, &["-D", "INPUT", "-j", "OTTER-KNOCK-UDP"]) {
                break;
            }
        }
        let _ = run(bin, &["-F", "OTTER-KNOCK-UDP"]);
        let _ = run(bin, &["-X", "OTTER-KNOCK-UDP"]);
        return;
    }
    if !cmd_ok(bin, &["-L", "OTTER-KNOCK-UDP", "-n"]) {
        if run(bin, &["-N", "OTTER-KNOCK-UDP"]).is_err() {
            return;
        }
    }
    let _ = run(bin, &["-F", "OTTER-KNOCK-UDP"]);
    for &p in ports {
        let ps = p.to_string();
        let _ = run(bin, &["-A", "OTTER-KNOCK-UDP", "-p", "udp", "--dport", &ps, "-j", "ACCEPT"]);
    }
    if !cmd_ok(bin, &["-C", "INPUT", "-j", "OTTER-KNOCK-UDP"]) {
        let _ = run(bin, &["-I", "INPUT", "1", "-j", "OTTER-KNOCK-UDP"]);
    }
}

fn sync_iptables_knock(
    bin: &str,
    active: bool,
    ssh_port: u16,
    whitelist: &[String],
    ipv6: bool,
) -> Result<(), String> {
    if !active {
        for _ in 0..4 {
            if !cmd_ok(bin, &["-D", "INPUT", "-p", "tcp", "--dport", &ssh_port.to_string(), "-j", "OTTER-KNOCK"]) {
                break;
            }
        }
        let _ = run(bin, &["-F", "OTTER-KNOCK"]);
        let _ = run(bin, &["-X", "OTTER-KNOCK"]);
        return Ok(());
    }
    if !cmd_ok(bin, &["-L", "OTTER-KNOCK", "-n"]) {
        run(bin, &["-N", "OTTER-KNOCK"])?;
    }
    let _ = run(bin, &["-F", "OTTER-KNOCK"]);
    let _ = run(bin, &["-A", "OTTER-KNOCK", "-m", "conntrack", "--ctstate", "ESTABLISHED,RELATED", "-j", "ACCEPT"]);
    let _ = run(bin, &["-A", "OTTER-KNOCK", "-i", "lo", "-j", "ACCEPT"]);
    for wl in whitelist {
        let s = wl.trim();
        let is_v6 = matches!(IpCidr::parse(s), Some(IpCidr::V6(_, _)));
        let is_v4 = matches!(IpCidr::parse(s), Some(IpCidr::V4(_, _)));
        if (ipv6 && is_v6) || (!ipv6 && is_v4) {
            let _ = run(bin, &["-A", "OTTER-KNOCK", "-s", s, "-j", "ACCEPT"]);
        }
    }
    let _ = run(bin, &["-A", "OTTER-KNOCK", "-j", "DROP"]);
    let sp = ssh_port.to_string();
    if !cmd_ok(bin, &["-C", "INPUT", "-p", "tcp", "--dport", &sp, "-j", "OTTER-KNOCK"]) {
        run(bin, &["-A", "INPUT", "-p", "tcp", "--dport", &sp, "-j", "OTTER-KNOCK"])?;
    }
    Ok(())
}

fn clear_iptables_family(bin: &str) {
    for _ in 0..4 {
        if !cmd_ok(bin, &["-D", "INPUT", "-j", "OTTER-GUARD"]) {
            break;
        }
    }
    for _ in 0..4 {
        if !cmd_ok(bin, &["-D", "DOCKER-USER", "-j", "OTTER-GUARD"]) {
            break;
        }
    }
    let _ = run(bin, &["-F", "OTTER-GUARD"]);
    let _ = run(bin, &["-X", "OTTER-GUARD"]);
    let _ = run(bin, &["-F", "OTTER-KNOCK"]);
    let _ = run(bin, &["-X", "OTTER-KNOCK"]);
}

fn cmd_ok(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run(bin: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("执行 {bin} 失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("{bin} {:?} 失败: {err}", args))
    }
}

fn run_stdin(bin: &str, args: &[&str], input: &str) -> Result<(), String> {
    use std::io::Write;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 {bin} 失败: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("等待 {bin} 失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("{bin} 失败: {err}"))
    }
}

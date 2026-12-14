//! 防火墙管理的纯逻辑:读取脚本、输出解析、各种写入脚本。页面在 `pages/firewallpage.rs`;设计见 `docs/modules/firewall.md`。
//!
//! 支持 ufw 和 firewalld(完整读写),nftables/iptables 只读显示。全程 SSH + root 命令,服务器上不装东西;
//! 规则持久化交给 ufw/firewalld 自己。所有写入脚本里的值先过校验(端口、IP/网段、区域名),不拼未校验的文本。
//! 防锁死:启用前先放行 SSH 端口;删除放行 SSH 端口的规则由调用方挡住(`is_ssh_rule`)。

use std::net::IpAddr;

use crate::sysops::quote;

/// 读取脚本(root):装了什么、哪个在生效、SSH 端口、规则
pub const READ_SCRIPT: &str = r#"PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH
has=; for c in ufw firewall-cmd nft iptables; do command -v $c >/dev/null 2>&1 && has="$has $c"; done
echo "@@HAS$has"
on=
command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q '^Status: active' && on="$on ufw"
command -v firewall-cmd >/dev/null 2>&1 && systemctl is-active --quiet firewalld 2>/dev/null && on="$on firewalld"
echo "@@ON$on"
p=$( (sshd -T 2>/dev/null | awk '$1=="port"{print $2}'; ss -tlnp 2>/dev/null | awk '/sshd/{n=split($4,a,":"); print a[n]}') | sort -u | tr '\n' ' ')
echo "@@SSH $p"
if command -v ufw >/dev/null 2>&1; then echo "@@UFW"; ufw status verbose 2>&1; echo "@@UFWN"; ufw status numbered 2>&1; fi
case " $on " in *" firewalld "*)
  echo "@@FWD $(firewall-cmd --get-default-zone 2>/dev/null)"
  for z in $(firewall-cmd --get-active-zones 2>/dev/null | grep -v '^[[:space:]]'); do echo "@@ZONE $z"; firewall-cmd --permanent --zone="$z" --list-all 2>&1; done;;
esac
case "$on" in *ufw*|*firewalld*) ;; *)
  echo "@@RAW"; if command -v nft >/dev/null 2>&1; then nft list ruleset 2>&1 | head -n 300; elif command -v iptables >/dev/null 2>&1; then iptables -S 2>&1 | head -n 300; fi;;
esac
command -v nft >/dev/null 2>&1 && nft list table inet otter >/dev/null 2>&1 && echo "@@NFTON"
ST=; if [ -x /opt/otter/bin/otter-helper ]; then ST=$(/opt/otter/bin/otter-helper state read firewall 2>/dev/null | head -n1); case "$ST" in '{"api":'*) ;; *) ST= ;; esac; fi
echo "@@STATE"; printf '%s\n' "$ST"
echo "@@NFT"; [ -n "$ST" ] || cat /opt/otter/firewall/nftables.conf 2>/dev/null
echo "@@IPT"; [ -n "$ST" ] || cat /opt/otter/firewall/iptables.conf 2>/dev/null
echo "@@POL $(iptables -w -S INPUT 2>/dev/null | sed -n 's/^-P INPUT //p')"
iptables -w -C INPUT -j OTTER-INPUT >/dev/null 2>&1 && echo "@@IPTON"
case "$on" in *ufw*|*firewalld*) ;; *)
  echo "@@IPTX"
  if command -v iptables >/dev/null 2>&1; then
    iptables -w -S INPUT 2>/dev/null | head -n 200
    seen=" INPUT OTTER-INPUT "
    todo=$(iptables -w -S INPUT 2>/dev/null | sed -n 's/^-A INPUT.* -j \([A-Za-z0-9_.-]*\).*$/\1/p' | sort -u)
    for pass in 1 2; do
      next=
      for ch in $todo; do
        case "$ch" in ACCEPT|DROP|REJECT|RETURN|LOG|QUEUE|NFQUEUE|MASQUERADE|DNAT|SNAT) continue;; esac
        case "$seen" in *" $ch "*) continue;; esac
        seen="$seen$ch "
        iptables -w -S "$ch" 2>/dev/null | head -n 200
        next="$next $(iptables -w -S "$ch" 2>/dev/null | sed -n 's/^-A [^ ]*.* -j \([A-Za-z0-9_.-]*\).*$/\1/p' | sort -u)"
      done
      todo="$next"
    done
  fi;;
esac
echo "@@DU"; [ -n "$ST" ] || cat /opt/otter/firewall/docker-ports.conf 2>/dev/null
dbe=$(cat /opt/otter/firewall/docker-backend 2>/dev/null)
echo "@@DBE $dbe"
command -v nft >/dev/null 2>&1 && nft list table ip docker-bridges >/dev/null 2>&1 && echo "@@DNFT"
echo "@@DUL"
if [ "$dbe" = nftables ]; then command -v nft >/dev/null 2>&1 && nft list table inet otter_docker 2>/dev/null | grep 'otter:dp'
else command -v iptables >/dev/null 2>&1 && iptables -w -S OTTER-DOCKER 2>/dev/null | grep 'otter:dp'; fi
exit 0
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Front {
    Ufw,
    Firewalld,
    /// 没有 ufw / firewalld 时,Otter 在 iptables 里自己建的 `OTTER-INPUT` 链
    Iptables,
    /// Otter 在 nftables 里自己建的 `inet otter` 表
    Nftables,
}

impl Front {
    pub fn label(self) -> &'static str {
        match self {
            Front::Ufw => "ufw",
            Front::Firewalld => "firewalld",
            Front::Iptables => "iptables",
            Front::Nftables => "nftables",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Allow,
    Deny,
    Reject,
    Limit,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Allow => "放行",
            Action::Deny => "丢弃",
            Action::Reject => "拒绝",
            Action::Limit => "限速",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleKind {
    /// ufw 的编号
    Ufw(u32),
    Port,
    Service,
    Source,
    Rich,
    /// Otter 的 iptables 规则(key 是 conf 里的整行)
    Ipt,
    /// Otter 的 nftables 规则(key 是 conf 里的整行)
    Nft,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub kind: RuleKind,
    /// firewalld 的区域;ufw 为空
    pub zone: String,
    /// 目标:`22/tcp`、`80`、服务名
    pub to: String,
    pub action: Action,
    /// 来源:`Anywhere` 或地址/网段
    pub from: String,
    pub v6: bool,
    /// 删除用:ufw 是 `to|action|from`(删前核对),firewalld 是端口/服务名/网段/富规则原文
    pub key: String,
}

/// 服务器上别人(面板、手写脚本)写在 iptables 里的端口规则,只读显示
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRule {
    /// 规则所在的链:`INPUT`、面板自己的链……
    pub chain: String,
    pub proto: String,
    pub port: String,
    pub action: Action,
    /// 来源地址;空表示任意
    pub from: String,
}

/// 一条链里「按来源封禁」的规则合起来(安全软件自动封爆破 IP 会写很多条)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BanGroup {
    pub chain: String,
    /// 被封的不同来源个数
    pub sources: usize,
    /// 涉及的端口/协议,如 `22/tcp`
    pub targets: Vec<String>,
    pub rules: Vec<LiveRule>,
}

impl BanGroup {
    pub fn summary(&self) -> String {
        let mut t: Vec<String> = self.targets.iter().take(4).cloned().collect();
        if self.targets.len() > 4 {
            t.push(format!("等 {} 项", self.targets.len()));
        }
        format!("封禁了 {} 个来源 · {}", self.sources, t.join("、"))
    }
}

/// 拆成:普通规则(放行、不限来源的拒绝)和按链合并的封禁组(拒绝/丢弃且指定了来源)。保持读到的顺序
pub fn group_live(rules: &[LiveRule]) -> (Vec<LiveRule>, Vec<BanGroup>) {
    let (mut normal, mut groups): (Vec<LiveRule>, Vec<BanGroup>) = (Vec::new(), Vec::new());
    for r in rules {
        if r.action == Action::Allow || r.from.is_empty() {
            normal.push(r.clone());
            continue;
        }
        let g = match groups.iter().position(|g| g.chain == r.chain) {
            Some(i) => &mut groups[i],
            None => {
                groups.push(BanGroup { chain: r.chain.clone(), sources: 0, targets: Vec::new(), rules: Vec::new() });
                groups.last_mut().unwrap()
            }
        };
        g.rules.push(r.clone());
    }
    for g in &mut groups {
        let mut srcs: Vec<&str> = g.rules.iter().map(|r| r.from.as_str()).collect();
        srcs.sort_unstable();
        srcs.dedup();
        g.sources = srcs.len();
        for r in &g.rules {
            let t = format!("{}/{}", r.port, r.proto);
            if !g.targets.contains(&t) {
                g.targets.push(t);
            }
        }
    }
    (normal, groups)
}

/// 读 `iptables -S` 的输出:带端口的放行/丢弃/拒绝规则 → 列表;其余放行/丢弃/拒绝规则(状态跟踪、回环等)只数个数
pub fn parse_ipt_live(text: &str) -> (Vec<LiveRule>, usize) {
    let (mut rules, mut other) = (Vec::new(), 0usize);
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() < 3 || t[0] != "-A" || t[1] == "OTTER-INPUT" {
            continue;
        }
        let (mut proto, mut src, mut dport, mut target, mut odd) = (String::new(), String::new(), String::new(), "", false);
        let mut i = 2;
        while i < t.len() {
            let val = t.get(i + 1).copied().unwrap_or("");
            match t[i] {
                "-p" | "--protocol" => proto = val.to_string(),
                "-s" | "--source" => src = val.to_string(),
                "--dport" | "--dports" | "--destination-port" | "--destination-ports" => dport = val.to_string(),
                "-j" | "--jump" | "-g" => target = val,
                "!" | "-i" | "-o" | "--sport" | "--sports" | "--match-set" | "--set" => {
                    // 取反、网卡、源端口、ipset 这些:不当成简单的端口规则
                    if t[i] != "--sport" && t[i] != "--sports" {
                        odd = true;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let action = match target {
            "ACCEPT" => Action::Allow,
            "DROP" => Action::Deny,
            "REJECT" => Action::Reject,
            _ => continue,
        };
        let src = if src == "0.0.0.0/0" { String::new() } else { src };
        if odd || dport.is_empty() || !matches!(proto.as_str(), "tcp" | "udp") {
            other += 1;
            continue;
        }
        for p in dport.split(',').filter(|p| !p.is_empty()) {
            rules.push(LiveRule { chain: t[1].to_string(), proto: proto.clone(), port: p.replace(':', "-"), action, from: src.clone() });
        }
    }
    (rules, other)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FwInfo {
    /// 经 helper `state read` 读到的 Otter 配置文件:相对路径 → sha256;`via_helper` 为假时(旧脚本兜底)不做冲突检查
    pub hashes: std::collections::BTreeMap<String, String>,
    pub via_helper: bool,
    pub ufw_installed: bool,
    pub firewalld_installed: bool,
    pub ufw_active: bool,
    pub firewalld_active: bool,
    pub ssh_ports: Vec<u16>,
    /// ufw 的默认入站策略(`deny`/`allow`/`reject`),firewalld 为空
    pub default_in: String,
    pub default_zone: String,
    pub rules: Vec<Rule>,
    /// 没有 ufw/firewalld 在生效时,nftables/iptables 的原始规则(只读)
    pub raw: String,
    /// 有 nftables 或 iptables
    pub low_level: bool,
    /// 有 iptables 命令(Docker 端口控制要用)
    pub iptables: bool,
    /// Otter 写的 Docker 发布端口限制
    pub du: Vec<PortLimit>,
    /// iptables 的 INPUT 链默认策略(`ACCEPT`/`DROP`)
    pub input_policy: String,
    /// `OTTER-INPUT` 链在 iptables 里并被 INPUT 链调用
    pub ipt_live: bool,
    /// 有 nft 命令
    pub nft: bool,
    /// Docker 用原生 nftables 后端(有 `ip docker-bridges` 表,Docker ≥ 29 实验性),没有 DOCKER-USER 链
    pub docker_nft: bool,
    /// 用户选的容器端口防护方式是 nftables(服务器上 `docker-backend` 文件里写着 nftables),否则是 iptables
    pub du_nft: bool,
    /// Otter 的 `inet otter` 表在 nftables 里(表在就生效)
    pub nft_live: bool,
    /// 服务器 iptables 里已有的端口规则(面板等写的),只读
    pub ext_rules: Vec<LiveRule>,
    /// 已有的不含端口的放行/丢弃规则个数(状态跟踪、回环等)
    pub ext_other: usize,
}

impl FwInfo {
    /// 能不能限制容器发布的端口:Docker 用 nftables 后端要有 nft,否则要有 iptables
    pub fn du_ok(&self) -> bool {
        if self.du_nft { self.nft } else { self.iptables }
    }

    /// 正在生效的前端;两个都在生效是冲突,返回 None 并由 `conflict` 提示
    pub fn active(&self) -> Option<Front> {
        match (self.ufw_active, self.firewalld_active) {
            (true, false) => Some(Front::Ufw),
            (false, true) => Some(Front::Firewalld),
            _ => None,
        }
    }

    pub fn conflict(&self) -> bool {
        self.ufw_active && self.firewalld_active
    }

    /// 页面管理哪个:生效的那个;都没生效就取 Otter 正在用的 iptables 规则链,再取装了的(ufw 优先)
    pub fn manage(&self) -> Option<Front> {
        self.active().or(if self.conflict() {
            None
        } else if self.ipt_live {
            // Otter 的 iptables 规则链正在生效:不因为另装了个没启用的 ufw / firewalld 就换掉它
            Some(Front::Iptables)
        } else if self.nft_live {
            Some(Front::Nftables)
        } else if self.ufw_installed {
            Some(Front::Ufw)
        } else if self.firewalld_installed {
            Some(Front::Firewalld)
        } else if self.iptables {
            Some(Front::Iptables)
        } else if self.nft {
            Some(Front::Nftables)
        } else {
            None
        })
    }
}

impl FwInfo {
    /// 给改配置文件的脚本加写前校验:只检查脚本里提到的 Otter 配置文件,读到时的哈希和现在不同就拒绝(退出码 1)
    pub fn guard(&self, script: String) -> String {
        if !self.via_helper {
            return script;
        }
        let g: Vec<(String, String)> = [IPT_CONF, NFT_CONF, DU_CONF]
            .iter()
            .filter(|p| script.contains(**p))
            .map(|p| (p.to_string(), self.hashes.get(p.trim_start_matches("/opt/otter/")).cloned().unwrap_or_else(|| "none".into())))
            .collect();
        crate::srvdata::with_guards_as(script, &g, true)
    }
}

pub fn parse(out: &str) -> FwInfo {
    let mut info = FwInfo::default();
    let (mut sec, mut zone) = ("", String::new());
    let mut ufw_verbose = String::new();
    let mut ufw_num = String::new();
    let mut zone_text: Vec<(String, String)> = Vec::new();
    let mut state_json = String::new();
    let (mut du_conf, mut du_live, mut ipt_conf, mut ipt_ext, mut nft_conf) = (String::new(), String::new(), String::new(), String::new(), String::new());
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("@@") {
            let (tag, arg) = rest.split_once(' ').unwrap_or((rest, ""));
            match tag {
                "HAS" => {
                    let names: Vec<&str> = arg.split_whitespace().collect();
                    info.ufw_installed = names.contains(&"ufw");
                    info.firewalld_installed = names.contains(&"firewall-cmd");
                    info.low_level = names.contains(&"nft") || names.contains(&"iptables");
                    info.iptables = names.contains(&"iptables");
                    info.nft = names.contains(&"nft");
                }
                "ON" => {
                    info.ufw_active = arg.split_whitespace().any(|x| x == "ufw");
                    info.firewalld_active = arg.split_whitespace().any(|x| x == "firewalld");
                }
                "SSH" => {
                    for p in arg.split_whitespace().filter_map(|p| p.parse::<u16>().ok()) {
                        if !info.ssh_ports.contains(&p) {
                            info.ssh_ports.push(p);
                        }
                    }
                }
                "POL" => info.input_policy = arg.trim().to_string(),
                "IPTON" => info.ipt_live = true,
                "NFTON" => info.nft_live = true,
                "DNFT" => info.docker_nft = true,
                "DBE" => info.du_nft = arg.trim() == "nftables",
                "FWD" => info.default_zone = arg.trim().to_string(),
                "ZONE" => {
                    zone = arg.trim().to_string();
                    zone_text.push((zone.clone(), String::new()));
                }
                _ => {}
            }
            sec = tag;
            continue;
        }
        match sec {
            "UFW" => {
                ufw_verbose.push_str(line);
                ufw_verbose.push('\n');
            }
            "UFWN" => {
                ufw_num.push_str(line);
                ufw_num.push('\n');
            }
            "ZONE" => {
                if let Some(z) = zone_text.last_mut() {
                    z.1.push_str(line);
                    z.1.push('\n');
                }
            }
            "RAW" => {
                info.raw.push_str(line);
                info.raw.push('\n');
            }
            "STATE" => state_json.push_str(line),
            "NFT" => {
                nft_conf.push_str(line);
                nft_conf.push('\n');
            }
            "IPT" => {
                ipt_conf.push_str(line);
                ipt_conf.push('\n');
            }
            "IPTX" => {
                ipt_ext.push_str(line);
                ipt_ext.push('\n');
            }
            "DU" => {
                du_conf.push_str(line);
                du_conf.push('\n');
            }
            "DUL" => {
                du_live.push_str(line);
                du_live.push('\n');
            }
            _ => {}
        }
    }
    if let Some(doc) = crate::srvdata::StateDoc::parse(&state_json) {
        info.via_helper = true;
        doc.log("防火墙");
        for f in doc.files("firewall") {
            info.hashes.insert(f.path.clone(), f.sha256.clone());
            match f.path.as_str() {
                "firewall/nftables.conf" => nft_conf = f.text,
                "firewall/iptables.conf" => ipt_conf = f.text,
                "firewall/docker-ports.conf" => du_conf = f.text,
                _ => {}
            }
        }
    }
    if let Some(l) = ufw_verbose.lines().find_map(|l| l.strip_prefix("Default:")) {
        info.default_in = l.trim().split_whitespace().next().unwrap_or("").to_string();
    }
    info.du = parse_du(&du_conf, &du_live);
    (info.ext_rules, info.ext_other) = parse_ipt_live(&ipt_ext);
    if info.manage() == Some(Front::Iptables) {
        info.rules = parse_ipt(&ipt_conf);
    } else if info.manage() == Some(Front::Nftables) {
        info.rules = parse_nft(&nft_conf);
    }
    info.rules.extend(parse_ufw_numbered(&ufw_num));
    for (z, t) in zone_text {
        info.rules.extend(parse_zone(&z, &t));
    }
    info
}

/// `ufw status numbered`:`[ 1] 22/tcp   ALLOW IN   Anywhere   # 备注`
pub fn parse_ufw_numbered(text: &str) -> Vec<Rule> {
    let mut v = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix('[') else { continue };
        let Some((n, body)) = rest.split_once(']') else { continue };
        let Ok(n) = n.trim().parse::<u32>() else { continue };
        let body = body.trim();
        let body = body.split_once(" # ").map(|(a, _)| a).unwrap_or(body).trim_end();
        let parts: Vec<&str> = split_cols(body);
        if parts.len() < 3 {
            continue;
        }
        let (mut to, act, mut from) = (parts[0].to_string(), parts[1], parts[2].to_string());
        let v6 = to.ends_with("(v6)") || from.ends_with("(v6)");
        to = to.trim_end_matches("(v6)").trim().to_string();
        from = from.trim_end_matches("(v6)").trim().to_string();
        let action = match act.split_whitespace().next().unwrap_or("") {
            "ALLOW" => Action::Allow,
            "DENY" => Action::Deny,
            "REJECT" => Action::Reject,
            "LIMIT" => Action::Limit,
            _ => continue,
        };
        let key = format!("{}|{}|{}", parts[0], act, parts[2]);
        v.push(Rule { kind: RuleKind::Ufw(n), zone: String::new(), to, action, from, v6, key });
    }
    v
}

/// 按两个以上的空格切列
fn split_cols(s: &str) -> Vec<&str> {
    let mut v = Vec::new();
    let b = s.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < b.len() {
        if b[i] == b' ' && i + 1 < b.len() && b[i + 1] == b' ' {
            if i > start {
                v.push(&s[start..i]);
            }
            while i < b.len() && b[i] == b' ' {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    if start < b.len() {
        v.push(&s[start..]);
    }
    v
}

/// `firewall-cmd --permanent --zone=X --list-all` 的输出
pub fn parse_zone(zone: &str, text: &str) -> Vec<Rule> {
    let mut v = Vec::new();
    let mut in_rich = false;
    let mk = |kind: RuleKind, to: String, action: Action, from: &str, key: String| Rule { kind, zone: zone.to_string(), to, action, from: from.to_string(), v6: false, key };
    for line in text.lines() {
        let t = line.trim();
        if in_rich {
            if line.starts_with(['\t', ' ']) && t.starts_with("rule ") {
                v.push(parse_rich(zone, t));
                continue;
            }
            in_rich = false;
        }
        let Some((k, val)) = t.split_once(':') else { continue };
        let val = val.trim();
        match k {
            "services" => v.extend(val.split_whitespace().map(|s| mk(RuleKind::Service, s.to_string(), Action::Allow, "Anywhere", s.to_string()))),
            "ports" => v.extend(val.split_whitespace().map(|p| mk(RuleKind::Port, p.to_string(), Action::Allow, "Anywhere", p.to_string()))),
            "sources" => v.extend(val.split_whitespace().map(|s| mk(RuleKind::Source, "全部端口".into(), Action::Allow, s, s.to_string()))),
            "rich rules" => in_rich = true,
            _ => {}
        }
    }
    v
}

/// `rule family="ipv4" source address="1.2.3.4" port port="22" protocol="tcp" accept` 拆出主要字段;`key` 保留原文
fn parse_rich(zone: &str, text: &str) -> Rule {
    let attr = |name: &str| -> Option<String> {
        let pat = format!("{name}=\"");
        let i = text.find(&pat)? + pat.len();
        Some(text[i..].split('"').next()?.to_string())
    };
    let port = attr("port port");
    let proto = attr("protocol");
    let to = match (&port, proto) {
        (Some(p), Some(pr)) => format!("{p}/{pr}"),
        (Some(p), None) => p.clone(),
        _ => attr("service name").unwrap_or_else(|| "(高级规则)".into()),
    };
    let from = attr("source address").unwrap_or_else(|| "Anywhere".into());
    let action = if text.ends_with("accept") {
        Action::Allow
    } else if text.ends_with("reject") {
        Action::Reject
    } else if text.ends_with("drop") {
        Action::Deny
    } else {
        Action::Allow
    };
    Rule { kind: RuleKind::Rich, zone: zone.to_string(), to, action, from, v6: text.contains("family=\"ipv6\""), key: text.to_string() }
}

// ---- 新规则 ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRule {
    pub action: Action,
    /// `80` 或 `8000-8100`
    pub port: String,
    pub proto: Proto,
    /// 空是任意来源
    pub from: String,
}

/// 端口或端口段:`80`、`8000-8100`(也接受 `8000:8100`),返回 (起, 止)
pub fn parse_port(s: &str) -> Option<(u16, u16)> {
    let s = s.trim();
    let p = |x: &str| x.trim().parse::<u16>().ok().filter(|n| *n >= 1);
    match s.split_once(['-', ':']) {
        Some((a, b)) => {
            let (a, b) = (p(a)?, p(b)?);
            (a <= b).then_some((a, b))
        }
        None => p(s).map(|n| (n, n)),
    }
}

/// 来源:IPv4/IPv6 地址,可带 `/掩码`
pub fn valid_source(s: &str) -> bool {
    let (addr, mask) = match s.split_once('/') {
        Some((a, m)) => (a, Some(m)),
        None => (s, None),
    };
    let Ok(ip) = addr.parse::<IpAddr>() else { return false };
    match mask {
        None => true,
        Some(m) => m.parse::<u8>().is_ok_and(|n| n <= if ip.is_ipv4() { 32 } else { 128 }),
    }
}

impl NewRule {
    pub fn validate(&self) -> Result<(), String> {
        parse_port(&self.port).ok_or("端口要写成 80 或 8000-8100(1–65535)")?;
        if !self.from.is_empty() && !valid_source(&self.from) {
            return Err("来源要写成 IP 或网段,如 203.0.113.5、10.0.0.0/8".into());
        }
        if self.action == Action::Limit {
            return Err("暂不支持限速规则".into());
        }
        Ok(())
    }

    fn protos(&self) -> Vec<&'static str> {
        match self.proto {
            Proto::Tcp => vec!["tcp"],
            Proto::Udp => vec!["udp"],
            Proto::Both => vec!["tcp", "udp"],
        }
    }

    /// 一句话:「放行 80/tcp,来自任意地址」
    pub fn describe(&self) -> String {
        let p = match self.proto {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
            Proto::Both => "tcp+udp",
        };
        format!("{} {}/{p},来自{}", self.action.label(), self.port, if self.from.is_empty() { "任意地址" } else { &self.from })
    }
}

// ---- 防锁死 ----

/// 这条规则放行了 SSH 端口吗(删它可能把自己关在外面)。ufw 的 `22/tcp`、`22`、`OpenSSH`,firewalld 的 `ssh` 服务和 `22/tcp`
pub fn is_ssh_rule(r: &Rule, ssh: &[u16]) -> bool {
    if r.action != Action::Allow {
        return false;
    }
    let to = r.to.as_str();
    if matches!(to, "OpenSSH" | "SSH" | "ssh") && ssh.contains(&22) {
        return true;
    }
    let port = to.split('/').next().unwrap_or("");
    match parse_port(port) {
        Some((a, b)) => ssh.iter().any(|p| (a..=b).contains(p)) && !to.ends_with("/udp"),
        None => false,
    }
}

/// 新规则会不会把 SSH 端口挡掉:拒绝/丢弃规则、不限来源、端口覆盖 SSH 端口
pub fn blocks_ssh(n: &NewRule, ssh: &[u16]) -> bool {
    if n.action == Action::Allow || !n.from.is_empty() || n.proto == Proto::Udp {
        return false;
    }
    parse_port(&n.port).is_some_and(|(a, b)| ssh.iter().any(|p| (a..=b).contains(p)))
}

// ---- 防锁死:启用前检查 + 服务器上的定时回滚 ----

/// 脚本里带这个标记的操作,执行器会在成功后检查能不能新建 SSH 连接,连不上就让服务器自己回滚
pub const GUARD_MARK: &str = "# otter-guard";
/// 服务器等多久还没人取消就回滚
pub const GUARD_SECS: u32 = 120;
const GUARD_UNIT: &str = "otter-fw-rollback";
const GUARD_SH: &str = "/run/otter-fw-rollback.sh";

/// 取消定时回滚(能连上之后执行)
pub fn guard_cancel() -> String {
    format!("systemctl stop {GUARD_UNIT}.timer {GUARD_UNIT}.service >/dev/null 2>&1; systemctl reset-failed {GUARD_UNIT}.service >/dev/null 2>&1; true")
}

/// 排一个 `GUARD_SECS` 秒后执行 `rollback` 的临时 systemd 定时器;没有 systemd-run 就不排(操作照常做)
fn guard_arm(rollback: &str) -> String {
    // 回滚命令写成脚本文件再让定时器跑它:命令行里带 `;` 的话,systemd 252(CentOS 9)重载后会认不出这个临时单元的命令,
    // 回滚脚本里第一个 `systemctl disable` 触发的重载就把后面的命令全杀了(2026-11-26 真机测出)
    format!(
        "{GUARD_MARK}\nsystemctl stop {GUARD_UNIT}.timer {GUARD_UNIT}.service >/dev/null 2>&1 || true\ncat >{GUARD_SH} <<'OTTER_RB'\nPATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n{rollback}\nOTTER_RB\ncommand -v systemd-run >/dev/null 2>&1 && systemd-run --quiet --unit={GUARD_UNIT} --on-active={GUARD_SECS} --timer-property=AccuracySec=1s /bin/sh {GUARD_SH} || true\n"
    )
}

/// 已有的拒绝规则会不会挡住这些 SSH 端口:有就报出那一条并退出。`@P@` 换成端口,`@LIST@` 换成列规则的命令
const DENY_AWK: &str = r#"for p in @PORTS@; do
bad=$(@LIST@ | awk -v p="$p" '@AWK@')
if [ -n "$bad" ]; then echo "已有规则会挡住 SSH 端口 ${p}:${bad}。请先删掉这条规则,再启用防火墙,否则会把自己锁在外面" >&2; exit 1; fi
done
"#;

const UFW_AWK: &str = r#"/^ufw (deny|reject) / { if ($0 ~ / from / && $0 !~ / from any( |$)/) next; if ($0 ~ /proto udp|\/udp/) next; n=split($0,w," "); for(i=1;i<=n;i++){ t=w[i]; sub(/\/tcp$/,"",t); if (t ~ /^[0-9]+(:[0-9]+)?$/) { split(t,r,":"); lo=r[1]+0; hi=(r[2]==""?lo:r[2]+0); if (p+0>=lo && p+0<=hi) { print; exit } } } }"#;

const FWD_AWK: &str = r#"/<rule/ && !/<source/ && /<(drop|reject)/ && /protocol="tcp"/ { if (match($0, /port="[0-9]+(-[0-9]+)?"/)) { t=substr($0,RSTART+6,RLENGTH-7); split(t,r,"-"); lo=r[1]+0; hi=(r[2]==""?lo:r[2]+0); if (p+0>=lo && p+0<=hi) { print t "/tcp 拒绝"; exit } } }"#;

fn deny_check(ssh: &[u16], list: &str, awk: &str) -> String {
    let ports = ssh.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ");
    DENY_AWK.replace("@PORTS@", &ports).replace("@LIST@", list).replace("@AWK@", awk)
}

/// ufw 里已有的「拒绝」规则(不限来源)是否覆盖 SSH 端口
fn ufw_preflight(ssh: &[u16]) -> String {
    deny_check(ssh, "ufw show added 2>/dev/null", UFW_AWK)
}

/// firewalld 的永久配置里不限来源的拒绝富规则是否覆盖 SSH 端口
fn fwd_preflight(ssh: &[u16]) -> String {
    deny_check(ssh, "{ cat /etc/firewalld/zones/*.xml 2>/dev/null | tr '\\n' ' ' | sed 's#</rule>#&\\n#g'; }", FWD_AWK)
}

fn ssh_ports_ok(ssh: &[u16]) -> Result<(), String> {
    if ssh.is_empty() { Err("读不到 SSH 端口,为避免把自己锁在外面,不能启用防火墙".into()) } else { Ok(()) }
}

// ---- ufw 写入 ----

fn ufw_word(a: Action) -> &'static str {
    match a {
        Action::Allow => "allow",
        Action::Deny => "deny",
        Action::Reject => "reject",
        Action::Limit => "limit",
    }
}

pub fn ufw_add(n: &NewRule) -> Result<String, String> {
    n.validate()?;
    let (a, b) = parse_port(&n.port).ok_or("端口不合法")?;
    let port = if a == b { a.to_string() } else { format!("{a}:{b}") };
    let word = ufw_word(n.action);
    // 端口段必须带协议;单端口选「全部」可以不写协议
    let protos: Vec<Option<&str>> = if n.proto == Proto::Both && a == b { vec![None] } else { n.protos().into_iter().map(Some).collect() };
    let mut s = String::from("PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\nset -e\n");
    for pr in protos {
        let cmd = if n.from.is_empty() {
            match pr {
                Some(p) => format!("ufw {word} {port}/{p}"),
                None => format!("ufw {word} {port}"),
            }
        } else {
            match pr {
                Some(p) => format!("ufw {word} proto {p} from {} to any port {port}", n.from),
                None => format!("ufw {word} from {} to any port {port}", n.from),
            }
        };
        s.push_str(&cmd);
        s.push('\n');
    }
    Ok(s)
}

/// 删 ufw 规则:删前核对这个编号现在还是显示的那一条(列表可能已经变了),对不上就不删
pub fn ufw_delete(n: u32, key: &str) -> Result<String, String> {
    if key.contains(['\'', '\n', '\\']) {
        return Err("规则里有不支持的字符,请到终端里处理".into());
    }
    Ok(format!(
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\ncur=$(ufw status numbered | grep -E '^\\[ *{n}\\]' | sed -E 's/^\\[ *[0-9]+\\] *//; s/ +# .*$//; s/ +$//; s/ {{2,}}/|/g')\n[ \"$cur\" = {} ] || {{ echo '规则列表已经变了,请刷新后再删' >&2; exit 1; }}\nufw --force delete {n}\n",
        quote(&key.split('|').map(|p| p.trim()).collect::<Vec<_>>().join("|"))
    ))
}

fn ufw_ssh_lines(ssh: &[u16]) -> String {
    ssh.iter().map(|p| format!("ufw allow {p}/tcp >/dev/null\n")).collect()
}

pub fn ufw_enable(ssh: &[u16]) -> Result<String, String> {
    ssh_ports_ok(ssh)?;
    Ok(format!("PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\nset -e\n{}{}{}ufw --force enable\n", ufw_preflight(ssh), guard_arm("ufw disable"), ufw_ssh_lines(ssh)))
}

pub fn ufw_disable() -> String {
    "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\nufw disable\n".into()
}

/// 一键安装 ufw 或 firewalld（仅安装软件包，绝不自动启用防火墙，也不修改现有规则）。
pub fn install_script(f: Front) -> Result<String, String> {
    let (pkg, bin, rhel_hint) = match f {
        Front::Ufw => ("ufw", "ufw", "当前系统软件源中没有 ufw，建议改用系统原生的 firewalld"),
        Front::Firewalld => ("firewalld", "firewall-cmd", "当前系统软件源中没有 firewalld，建议改用 ufw"),
        Front::Iptables | Front::Nftables => return Err(format!("暂不支持一键安装 {}", f.label())),
    };
    let pf = PROGRESS_FILE;
    let mark = PROGRESS_MARK;
    let epel_block = if f == Front::Ufw {
        format!(
            "  if ! $PM install -y {pkg}; then\n\
             \x20   echo '正在启用 EPEL 软件源' > {pf}\n\
             \x20   $PM install -y epel-release || true\n\
             \x20   echo '正在安装 {pkg}' > {pf}\n\
             \x20   $PM install -y {pkg} || {{ echo '{rhel_hint}' >&2; exit 1; }}\n\
             \x20 fi\n"
        )
    } else {
        format!("  $PM install -y {pkg} || {{ echo '{rhel_hint}' >&2; exit 1; }}\n")
    };
    Ok(format!(
        "{mark}\n\
         PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\n\
         set -e\n\
         trap 'rm -f {pf}' EXIT\n\
         if command -v {bin} >/dev/null 2>&1; then\n\
           echo '{pkg} 已安装'\n\
           exit 0\n\
         fi\n\
         if command -v apt-get >/dev/null 2>&1; then\n\
           echo '正在更新软件源' > {pf}\n\
           DEBIAN_FRONTEND=noninteractive apt-get update -qq\n\
           echo '正在安装 {pkg}' > {pf}\n\
           DEBIAN_FRONTEND=noninteractive apt-get install -y -qq {pkg}\n\
         elif command -v dnf >/dev/null 2>&1 || command -v yum >/dev/null 2>&1; then\n\
           PM=yum; command -v dnf >/dev/null 2>&1 && PM=dnf\n\
           echo '正在安装 {pkg}' > {pf}\n\
         {epel_block}\
         elif command -v pacman >/dev/null 2>&1; then\n\
           echo '正在安装 {pkg}' > {pf}\n\
           pacman -Sy --noconfirm --needed {pkg}\n\
         elif command -v zypper >/dev/null 2>&1; then\n\
           echo '正在安装 {pkg}' > {pf}\n\
           zypper --non-interactive install {pkg}\n\
         elif command -v apk >/dev/null 2>&1; then\n\
           echo '正在安装 {pkg}' > {pf}\n\
           apk add --no-cache {pkg}\n\
         else\n\
           echo '未识别到支持的包管理器(apt/dnf/yum/pacman/zypper/apk)，请手动安装 {pkg}' >&2\n\
           exit 1\n\
         fi\n\
         command -v {bin} >/dev/null 2>&1 || {{ echo '{pkg} 安装后未找到 {bin} 命令' >&2; exit 1; }}\n"
    ))
}

// ---- firewalld 写入 ----

pub fn valid_zone(z: &str) -> bool {
    !z.is_empty() && z.len() <= 64 && z.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

const FWD_PATH: &str = "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\nset -e\n";

pub fn fwd_add(zone: &str, n: &NewRule) -> Result<String, String> {
    n.validate()?;
    if !valid_zone(zone) {
        return Err("区域名不合法".into());
    }
    let (a, b) = parse_port(&n.port).ok_or("端口不合法")?;
    let port = if a == b { a.to_string() } else { format!("{a}-{b}") };
    let mut s = String::from(FWD_PATH);
    for pr in n.protos() {
        // 任意来源的放行用普通端口规则,其余(限来源、拒绝、丢弃)用富规则
        if n.from.is_empty() && n.action == Action::Allow {
            s.push_str(&format!("firewall-cmd --permanent --zone={zone} --add-port={port}/{pr}\n"));
        } else {
            let fam = if n.from.is_empty() { String::new() } else { format!("family=\"{}\" source address=\"{}\" ", if n.from.contains(':') { "ipv6" } else { "ipv4" }, n.from) };
            let verb = match n.action {
                Action::Allow => "accept",
                Action::Deny => "drop",
                Action::Reject => "reject",
                Action::Limit => return Err("暂不支持限速规则".into()),
            };
            let rule = format!("rule {fam}port port=\"{port}\" protocol=\"{pr}\" {verb}");
            s.push_str(&format!("firewall-cmd --permanent --zone={zone} --add-rich-rule={}\n", quote(&rule)));
        }
    }
    s.push_str("firewall-cmd --reload\n");
    Ok(s)
}

pub fn fwd_delete(r: &Rule) -> Result<String, String> {
    if !valid_zone(&r.zone) || r.key.contains(['\n', '\r']) {
        return Err("规则里有不支持的字符,请到终端里处理".into());
    }
    let z = &r.zone;
    let opt = match r.kind {
        RuleKind::Port => format!("--remove-port={}", quote(&r.key)),
        RuleKind::Service => format!("--remove-service={}", quote(&r.key)),
        RuleKind::Source => format!("--remove-source={}", quote(&r.key)),
        RuleKind::Rich => format!("--remove-rich-rule={}", quote(&r.key)),
        RuleKind::Ufw(_) | RuleKind::Ipt | RuleKind::Nft => return Err("不是 firewalld 的规则".into()),
    };
    Ok(format!("{FWD_PATH}firewall-cmd --permanent --zone={z} {opt}\nfirewall-cmd --reload\n"))
}

pub fn fwd_enable(ssh: &[u16]) -> Result<String, String> {
    ssh_ports_ok(ssh)?;
    let adds: String = ssh.iter().map(|p| format!("firewall-cmd --permanent --add-port={p}/tcp >/dev/null\n")).collect();
    let offline: String = ssh.iter().map(|p| format!("firewall-offline-cmd --add-port={p}/tcp >/dev/null 2>&1 || true\n")).collect();
    let arm = guard_arm("systemctl disable --now firewalld");
    Ok(format!("{FWD_PATH}{}if systemctl is-active --quiet firewalld; then\n{adds}firewall-cmd --reload\nelse\n{arm}{offline}systemctl enable --now firewalld\nfi\n", fwd_preflight(ssh)))
}

pub fn fwd_disable() -> String {
    format!("{FWD_PATH}systemctl disable --now firewalld\n")
}

// ---- 切换防火墙(必要时先安装)-----------------------------------------------------------
//
// ufw ↔ firewalld,以及从 Otter 的 iptables 规则 / 什么都没有 切到 ufw 或 firewalld。
// 顺序:安装(可能很慢)→ 预检 → 排定时回滚 → 停旧的 → 放行 SSH 端口 + 迁移规则 → 启用新的。
// 回滚 = 停掉新的、把旧的恢复回来。只迁移简单的端口规则,其余列出来让用户知道会丢。

/// 脚本里带这个标记的操作会往 `PROGRESS_FILE` 写当前阶段,执行器边跑边读,显示在页面上
pub const PROGRESS_MARK: &str = "# otter-progress";
pub const PROGRESS_FILE: &str = "/run/otter-fw-progress";

/// 脚本里的一行:记下现在做到哪一步(写不进去也不影响操作)
pub fn stage(text: &str) -> String {
    format!("printf '%s' {} >{PROGRESS_FILE} 2>/dev/null || true\n", quote(text))
}

/// 给任何防火墙操作的脚本加上进度标记和第一个阶段
pub fn with_progress(first: &str, script: &str) -> String {
    format!("{PROGRESS_MARK}\n{}{script}", stage(first))
}

/// 常见 firewalld 服务名对应的端口
fn service_ports(name: &str) -> Option<&'static [(&'static str, &'static str)]> {
    Some(match name {
        "ssh" => &[("22", "tcp")],
        "http" => &[("80", "tcp")],
        "https" => &[("443", "tcp")],
        "ftp" => &[("21", "tcp")],
        "smtp" => &[("25", "tcp")],
        "dns" => &[("53", "tcp"), ("53", "udp")],
        "mysql" => &[("3306", "tcp")],
        "postgresql" => &[("5432", "tcp")],
        "redis" => &[("6379", "tcp")],
        _ => return None,
    })
}

/// 现有规则里能带到新防火墙的 → (规则, 带不走的说明)
pub fn migrate_rules(rules: &[Rule], ssh: &[u16], to: Front) -> (Vec<NewRule>, Vec<String>) {
    let (mut ok, mut skip): (Vec<NewRule>, Vec<String>) = (Vec::new(), Vec::new());
    let mut push = |n: NewRule, what: &str, ok: &mut Vec<NewRule>, skip: &mut Vec<String>| {
        if n.validate().is_err() {
            skip.push(format!("{what}(格式不支持)"));
        } else if to == Front::Iptables && !n.from.is_empty() && !valid_du_source(&n.from) {
            skip.push(format!("{what}(iptables 只支持 IPv4 来源)"));
        } else if blocks_ssh(&n, ssh) {
            skip.push(format!("{what}(会挡住 SSH 端口)"));
        } else if !ok.contains(&n) {
            ok.push(n);
        }
    };
    for r in rules {
        if r.v6 {
            continue;
        }
        let from = if r.from.eq_ignore_ascii_case("anywhere") { String::new() } else { r.from.clone() };
        let what = format!("{} {} 来自{}", r.action.label(), r.to, if from.is_empty() { "任意地址" } else { &from });
        match r.kind {
            RuleKind::Ufw(_) | RuleKind::Ipt | RuleKind::Nft | RuleKind::Port => {
                let (port, proto) = match r.to.split_once('/') {
                    Some((p, "tcp")) => (p, Proto::Tcp),
                    Some((p, "udp")) => (p, Proto::Udp),
                    Some(_) => {
                        skip.push(format!("{what}(协议不支持)"));
                        continue;
                    }
                    None => (r.to.as_str(), Proto::Both),
                };
                if r.action == Action::Limit || parse_port(port).is_none() {
                    skip.push(format!("{what}(不是简单的端口规则)"));
                    continue;
                }
                push(NewRule { action: r.action, port: port.replace(':', "-"), proto, from }, &what, &mut ok, &mut skip);
            }
            RuleKind::Service => match service_ports(&r.to) {
                Some(ps) => {
                    for (port, pr) in ps {
                        let proto = if *pr == "tcp" { Proto::Tcp } else { Proto::Udp };
                        push(NewRule { action: Action::Allow, port: port.to_string(), proto, from: String::new() }, &what, &mut ok, &mut skip);
                    }
                }
                None => skip.push(format!("服务 {}(没有对应的端口)", r.to)),
            },
            RuleKind::Source => skip.push(format!("来源 {}(整个来源放行)", r.to)),
            RuleKind::Rich => skip.push(format!("富规则 {}", r.key)),
        }
    }
    (ok, skip)
}

/// 目标前端必须已经装好:Otter 不替用户装软件(装完服务可能自己启动、按旧配置生效,风险比切换大)
fn require_installed(to: Front) -> String {
    let (cmd, name) = match to {
        Front::Ufw => ("ufw", "ufw"),
        Front::Firewalld => ("firewall-cmd", "firewalld"),
        Front::Iptables => ("iptables", "iptables"),
        Front::Nftables => ("nft", "nftables"),
    };
    format!("command -v {cmd} >/dev/null 2>&1 || {{ echo '服务器上没有安装 {name},Otter 不代装,请先自己装好再切换' >&2; exit 1; }}\n")
}

/// 切换:`from` 是现在管理的前端(没有就是 None)
pub fn switch_script(from: Option<Front>, to: Front, rules: &[Rule], ssh: &[u16]) -> Result<String, String> {
    if from == Some(to) || (matches!(to, Front::Iptables | Front::Nftables) && from.is_none()) {
        return Err("不需要切换".into());
    }
    ssh_ports_ok(ssh)?;
    let (moved, _) = migrate_rules(rules, ssh, to);
    // 停旧的 / 回滚时恢复旧的
    let (stop_old, restore_old) = match from {
        Some(Front::Ufw) => ("ufw disable >/dev/null 2>&1 || true\n", "ufw --force enable"),
        Some(Front::Firewalld) => ("systemctl disable --now firewalld\n", "systemctl enable --now firewalld"),
        Some(Front::Iptables) => (&*ipt_disable_cmds(), "sh /opt/otter/firewall/iptables.sh; systemctl enable otter-iptables.service"),
        Some(Front::Nftables) => (&*nft_disable_cmds(), "sh /opt/otter/firewall/nftables.sh; systemctl enable otter-nftables.service"),
        None => ("", "true"),
    };
    let undo_new = match to {
        Front::Ufw => "ufw disable".to_string(),
        Front::Firewalld => "systemctl disable --now firewalld".to_string(),
        Front::Iptables => ipt_disable_cmds().trim_end().replace('\n', "; "),
        Front::Nftables => nft_disable_cmds().trim_end().replace('\n', "; "),
    };
    let rollback = format!("{undo_new}; {restore_old}");
    let mut s = format!("{PROGRESS_MARK}\n{FWD_PATH}{}", require_installed(to));
    let old_name = from.map(Front::label).unwrap_or("");
    let stop_stage = if from.is_some() { stage(&format!("正在停用 {old_name}")) } else { String::new() };
    let move_stage = stage(&format!("正在放行 SSH 端口并带过去 {} 条规则", moved.len()));
    match to {
        Front::Iptables => {
            s.push_str(&stage("正在设置自动回滚保险"));
            s.push_str(&guard_arm(&rollback));
            s.push_str(&stop_stage);
            s.push_str(stop_old);
            s.push_str(&move_stage);
            let mut all: Vec<NewRule> = ssh.iter().map(|p| NewRule { action: Action::Allow, port: p.to_string(), proto: Proto::Tcp, from: String::new() }).collect();
            all.extend(moved.iter().cloned());
            s.push_str(&ipt_add_many(&all, &[])?);
        }
        Front::Nftables => {
            s.push_str(&stage("正在设置自动回滚保险"));
            s.push_str(&guard_arm(&rollback));
            s.push_str(&stop_stage);
            s.push_str(stop_old);
            s.push_str(&move_stage);
            let mut all: Vec<NewRule> = ssh.iter().map(|p| NewRule { action: Action::Allow, port: p.to_string(), proto: Proto::Tcp, from: String::new() }).collect();
            all.extend(moved.iter().cloned());
            s.push_str(&nft_add_many(&all, &[])?);
        }
        Front::Ufw => {
            s.push_str(&stage("正在检查有没有规则挡住 SSH 端口"));
            s.push_str(&ufw_preflight(ssh));
            s.push_str(&stage("正在设置自动回滚保险"));
            s.push_str(&guard_arm(&rollback));
            s.push_str(&stop_stage);
            s.push_str(stop_old);
            s.push_str(&move_stage);
            s.push_str(&ufw_ssh_lines(ssh));
            for n in &moved {
                s.push_str(&ufw_add(n)?.lines().filter(|l| l.starts_with("ufw ")).map(|l| format!("{l} >/dev/null\n")).collect::<String>());
            }
            s.push_str(&stage("正在启用 ufw"));
            s.push_str("ufw --force enable\n");
        }
        _ => {
            s.push_str(&stage("正在检查有没有规则挡住 SSH 端口"));
            s.push_str(&fwd_preflight(ssh));
            s.push_str(&stage("正在设置自动回滚保险"));
            s.push_str(&guard_arm(&rollback));
            s.push_str(&stop_stage);
            s.push_str(stop_old);
            s.push_str(&stage("正在启用 firewalld"));
            s.push_str("systemctl enable --now firewalld\nz=$(firewall-cmd --get-default-zone)\n");
            s.push_str(&move_stage);
            for p in ssh {
                s.push_str(&format!("firewall-cmd --permanent --add-port={p}/tcp >/dev/null\n"));
            }
            for n in &moved {
                s.push_str(&fwd_add("public", n)?.lines().filter(|l| l.starts_with("firewall-cmd --permanent")).map(|l| format!("{} >/dev/null\n", l.replace("--zone=public", "--zone=\"$z\""))).collect::<String>());
            }
            s.push_str("firewall-cmd --reload\n");
        }
    }
    Ok(s)
}

/// 停掉 Otter 的 iptables 规则链。每行后面加 `|| true`:单元不存在时 `systemctl disable` 会失败,不能让 `set -e` 在这里退出
fn ipt_disable_cmds() -> String {
    ipt_disable().lines().skip(1).filter(|l| !l.starts_with("exit")).map(|l| format!("{l} || true\n")).collect()
}

// ---- iptables(没有 ufw / firewalld 时)------------------------------------------------
//
// 不碰已有的规则:Otter 只管自己的 `OTTER-INPUT` 链(INPUT 链第一条跳进去),规则存在
// `/opt/otter/firewall/iptables.conf`,由 `otter-iptables.service` 在开机时套用(先建新链再换名,没有空窗)。
// 每条规则都带 `! -i lo`,不影响本机访问本机。只支持 IPv4。

const IPT_CONF: &str = "/opt/otter/firewall/iptables.conf";
const IPT_SH: &str = "/opt/otter/firewall/iptables.sh";
const IPT_UNIT: &str = "/etc/systemd/system/otter-iptables.service";

fn ipt_word(a: Action) -> Option<&'static str> {
    match a {
        Action::Allow => Some("allow"),
        Action::Deny => Some("drop"),
        Action::Reject => Some("reject"),
        Action::Limit => None,
    }
}

/// conf 的一行:`allow tcp 80 -` / `drop tcp 8000:8100 203.0.113.0/24`
pub fn parse_ipt(conf: &str) -> Vec<Rule> {
    parse_conf(conf, RuleKind::Ipt)
}

pub fn parse_nft(conf: &str) -> Vec<Rule> {
    parse_conf(conf, RuleKind::Nft)
}

fn parse_conf(conf: &str, kind: RuleKind) -> Vec<Rule> {
    let mut v = Vec::new();
    for line in conf.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let action = match f[0] {
            "allow" => Action::Allow,
            "drop" => Action::Deny,
            "reject" => Action::Reject,
            _ => continue,
        };
        if !matches!(f[1], "tcp" | "udp") || parse_port(f[2]).is_none() {
            continue;
        }
        let from = if f[3] == "-" { "Anywhere".to_string() } else { f[3].to_string() };
        v.push(Rule { kind: kind.clone(), zone: String::new(), to: format!("{}/{}", f[2], f[1]), action, from, v6: false, key: f[..4].join(" ") });
    }
    v
}

fn ipt_apply_script() -> String {
    let edge = crate::srvdata::EDGE_NET;
    let br = crate::srvdata::EDGE_BRIDGE;
    format!(
        r#"#!/bin/sh
# Otter 生成:把 {IPT_CONF} 里的规则写进 OTTER-INPUT 链。开机时由 otter-iptables.service 套用;请在 Otter 里修改,手改会被覆盖
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
CONF={IPT_CONF}
iptables -w -F OTTER-NEW >/dev/null 2>&1; iptables -w -X OTTER-NEW >/dev/null 2>&1
iptables -w -N OTTER-NEW || exit 1
iptables -w -A OTTER-NEW -i {br} -j ACCEPT || {{ iptables -w -F OTTER-NEW; iptables -w -X OTTER-NEW; exit 1; }}
if command -v docker >/dev/null 2>&1; then
  EDGE_IF=$(docker network inspect -f '{{{{index .Options "com.docker.network.bridge.name"}}}}' '{edge}' 2>/dev/null || true)
  if [ -z "$EDGE_IF" ] || [ "$EDGE_IF" = "<no value>" ]; then
    EDGE_ID=$(docker network inspect -f '{{{{.Id}}}}' '{edge}' 2>/dev/null | cut -c1-12)
    [ -n "$EDGE_ID" ] && EDGE_IF="br-$EDGE_ID"
  fi
  case "$EDGE_IF" in
    ''|'{br}'|*[!A-Za-z0-9_.-]*) ;;
    *) iptables -w -A OTTER-NEW -i "$EDGE_IF" -j ACCEPT || {{ iptables -w -F OTTER-NEW; iptables -w -X OTTER-NEW; exit 1; }} ;;
  esac
fi
if [ -f "$CONF" ]; then
  while read -r act proto port src; do
    case "$act" in allow) j=ACCEPT;; drop) j=DROP;; reject) j=REJECT;; *) continue;; esac
    case "$proto" in tcp|udp) ;; *) continue;; esac
    case "$port" in ''|*[!0-9:]*) continue;; esac
    s=; [ -n "$src" ] && [ "$src" != "-" ] && s="-s $src"
    iptables -w -A OTTER-NEW ! -i lo -p "$proto" --dport "$port" $s -j "$j" || {{ iptables -w -F OTTER-NEW; iptables -w -X OTTER-NEW; exit 1; }}
  done <"$CONF"
fi
iptables -w -I INPUT 1 -j OTTER-NEW
while iptables -w -D INPUT -j OTTER-INPUT 2>/dev/null; do :; done
iptables -w -F OTTER-INPUT 2>/dev/null; iptables -w -X OTTER-INPUT 2>/dev/null
iptables -w -E OTTER-NEW OTTER-INPUT
exit 0
"#
    )
}

/// 把 `rules`(conf 行)写成 conf、装脚本和单元、立即套用
fn ipt_install(lines: &[String]) -> String {
    let mut conf = String::from("# Otter 管理的 iptables 入站规则:动作 协议 端口 来源(- 表示任意)\n");
    for l in lines {
        conf.push_str(l);
        conf.push('\n');
    }
    let apply = ipt_apply_script();
    format!(
        r#"PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH
set -e
command -v iptables >/dev/null 2>&1 || {{ echo '服务器上没有 iptables 命令' >&2; exit 1; }}
command -v systemctl >/dev/null 2>&1 || {{ echo '服务器没有 systemd,没法让规则在重启后保留,所以没有改动' >&2; exit 1; }}
mkdir -p {DU_DIR}; chmod 750 {DU_DIR}
cat >{IPT_CONF} <<'OTTER_EOF'
{conf}OTTER_EOF
cat >{IPT_SH} <<'OTTER_EOF'
{apply}OTTER_EOF
chmod 700 {IPT_SH}
cat >{IPT_UNIT} <<'OTTER_EOF'
[Unit]
Description=Otter: iptables inbound rules
Wants=network-pre.target
Before=network-pre.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={IPT_SH}

[Install]
WantedBy=multi-user.target
OTTER_EOF
systemctl daemon-reload
systemctl enable otter-iptables.service >/dev/null 2>&1
{IPT_SH}
"#
    )
}

/// 打开开关:按现有规则重新写 conf、装单元并套用
pub fn ipt_enable(current: &[Rule]) -> String {
    let lines: Vec<String> = current.iter().filter(|r| r.kind == RuleKind::Ipt).map(|r| r.key.clone()).collect();
    ipt_install(&lines)
}

/// 关掉开关:停开机套用,把 OTTER-INPUT 从 INPUT 链摘掉(规则和 conf 保留)
pub fn ipt_disable() -> String {
    "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\ncommand -v systemctl >/dev/null 2>&1 && systemctl disable otter-iptables.service >/dev/null 2>&1\nwhile iptables -w -D INPUT -j OTTER-INPUT 2>/dev/null; do :; done\nexit 0\n".to_string()
}

pub fn ipt_add(n: &NewRule, current: &[Rule]) -> Result<String, String> {
    ipt_add_many(std::slice::from_ref(n), current)
}

/// 一次加多条(端口列表拆出来的),合在一起写一次
pub fn ipt_add_many(ns: &[NewRule], current: &[Rule]) -> Result<String, String> {
    let lines: Vec<String> = current.iter().filter(|r| r.kind == RuleKind::Ipt).map(|r| r.key.clone()).collect();
    Ok(ipt_install(&conf_add(ns, lines, true)?))
}

/// 在 conf 行里加上新规则(去重);`v4_only` 时来源只能是 IPv4
fn conf_add(ns: &[NewRule], mut lines: Vec<String>, v4_only: bool) -> Result<Vec<String>, String> {
    for n in ns {
        n.validate()?;
        if n.action == Action::Limit {
            return Err("暂不支持限速规则".into());
        }
        if v4_only && !n.from.is_empty() && !valid_du_source(&n.from) {
            return Err("来源要写成 IPv4 地址或网段,如 203.0.113.5、10.0.0.0/8".into());
        }
        let (a, b) = parse_port(&n.port).ok_or("端口不合法")?;
        let port = if a == b { a.to_string() } else { format!("{a}:{b}") };
        let word = ipt_word(n.action).ok_or("动作不支持")?;
        for pr in n.protos() {
            let l = format!("{word} {pr} {port} {}", if n.from.is_empty() { "-" } else { &n.from });
            if !lines.contains(&l) {
                lines.push(l);
            }
        }
    }
    Ok(lines)
}

pub fn ipt_delete(r: &Rule, current: &[Rule]) -> Result<String, String> {
    if r.kind != RuleKind::Ipt {
        return Err("不是 Otter 的 iptables 规则".into());
    }
    let lines: Vec<String> = current.iter().filter(|x| x.kind == RuleKind::Ipt && x.key != r.key).map(|x| x.key.clone()).collect();
    Ok(ipt_install(&lines))
}

// ---- nftables(Otter 自己的表)-----------------------------------------------------------
//
// 不碰已有的表:Otter 只管 `table inet otter`(链 `input`,policy accept),规则存在
// `/opt/otter/firewall/nftables.conf`(和 iptables.conf 同一种行),由 `otter-nftables.service` 开机套用。
// 套用时整张表在一次 `nft -f -` 里删掉重建,没有空窗。每条规则带 `iifname != "lo"`;IPv4、IPv6 同表。

const NFT_CONF: &str = "/opt/otter/firewall/nftables.conf";
const NFT_SH: &str = "/opt/otter/firewall/nftables.sh";
const NFT_UNIT: &str = "/etc/systemd/system/otter-nftables.service";

fn nft_apply_script() -> String {
    let edge = crate::srvdata::EDGE_NET;
    let br = crate::srvdata::EDGE_BRIDGE;
    format!(
        r#"#!/bin/sh
# Otter 生成:把 {NFT_CONF} 里的规则写进 nftables 的 inet otter 表。开机时由 otter-nftables.service 套用;请在 Otter 里修改,手改会被覆盖
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
CONF={NFT_CONF}
{{
  echo "table inet otter"
  echo "delete table inet otter"
  echo "table inet otter {{"
  echo "  chain input {{"
  echo "    type filter hook input priority 0; policy accept;"
  echo "    iifname \"{br}\" accept"
  if command -v docker >/dev/null 2>&1; then
    EDGE_IF=$(docker network inspect -f '{{{{index .Options "com.docker.network.bridge.name"}}}}' '{edge}' 2>/dev/null || true)
    if [ -z "$EDGE_IF" ] || [ "$EDGE_IF" = "<no value>" ]; then
      EDGE_ID=$(docker network inspect -f '{{{{.Id}}}}' '{edge}' 2>/dev/null | cut -c1-12)
      [ -n "$EDGE_ID" ] && EDGE_IF="br-$EDGE_ID"
    fi
    case "$EDGE_IF" in
      ''|'{br}'|*[!A-Za-z0-9_.-]*) ;;
      *) echo "    iifname \"$EDGE_IF\" accept" ;;
    esac
  fi
  if [ -f "$CONF" ]; then
    while read -r act proto port src; do
      case "$act" in allow) v=accept;; drop) v=drop;; reject) v=reject;; *) continue;; esac
      case "$proto" in tcp|udp) ;; *) continue;; esac
      case "$port" in ''|*[!0-9:]*) continue;; esac
      dp=$(printf '%s' "$port" | tr : -)
      s=
      if [ -n "$src" ] && [ "$src" != "-" ]; then
        case "$src" in *[!0-9a-fA-F:./]*) continue;; esac
        case "$src" in *:*) s="ip6 saddr $src";; *) s="ip saddr $src";; esac
      fi
      echo "    iifname != \"lo\" $proto dport $dp $s $v"
    done <"$CONF"
  fi
  echo "  }}"
  echo "}}"
}} | nft -f - || exit 1
exit 0
"#
    )
}

/// 为 `otter-edge` 网桥接口放行宿主机入站流量，确保 bridge 模式下的 `otter-openresty`
/// 通过 `host.docker.internal` 反代宿主机端口时不会被 ufw / firewalld / iptables（含 1Panel 等自定义子链）/ nftables 拦截。
pub fn allow_edge_bridge_script() -> String {
    let edge = crate::srvdata::EDGE_NET;
    format!(
        r#"EDGE_IF=$(docker network inspect -f '{{{{index .Options "com.docker.network.bridge.name"}}}}' '{edge}' 2>/dev/null || true)
if [ -z "$EDGE_IF" ] || [ "$EDGE_IF" = "<no value>" ]; then
  EDGE_ID=$(docker network inspect -f '{{{{.Id}}}}' '{edge}' 2>/dev/null | cut -c1-12)
  if [ -n "$EDGE_ID" ]; then EDGE_IF="br-$EDGE_ID"; fi
fi
case "$EDGE_IF" in
  ''|*[!A-Za-z0-9_.-]*) EDGE_IF="" ;;
esac
if [ -n "$EDGE_IF" ]; then
  _FW_MANAGED=0
  if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -qi "Status: active"; then
    _FW_MANAGED=1
    ufw allow in on "$EDGE_IF" comment 'otter-edge' >/dev/null 2>&1 || true
  fi
  if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
    _FW_MANAGED=1
    firewall-cmd --zone=trusted --add-interface="$EDGE_IF" >/dev/null 2>&1 || true
    firewall-cmd --permanent --zone=trusted --add-interface="$EDGE_IF" >/dev/null 2>&1 || true
  fi
  if command -v iptables >/dev/null 2>&1 && iptables -w -C INPUT -j OTTER-INPUT >/dev/null 2>&1; then
    _FW_MANAGED=1
    iptables -w -C OTTER-INPUT -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || iptables -w -I OTTER-INPUT 1 -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || true
  fi
  if command -v nft >/dev/null 2>&1 && nft list table inet otter >/dev/null 2>&1; then
    _FW_MANAGED=1
    if ! nft list chain inet otter input 2>/dev/null | grep -q "iifname \"$EDGE_IF\" accept"; then
      nft insert rule inet otter input iifname "$EDGE_IF" accept >/dev/null 2>&1 || true
    fi
  fi
  # 宿主机存在其他 iptables 规则（如 1Panel/YJ-FIREWALL 等自定义子链或默认 DROP 策略）时，在 INPUT 链首放行 otter-edge 网桥并持久化开机生效
  if [ "$_FW_MANAGED" = "0" ] && command -v iptables >/dev/null 2>&1; then
    if iptables -w -S INPUT 2>/dev/null | grep -Eq '^-P INPUT DROP|^-A INPUT '; then
      iptables -w -C INPUT -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || iptables -w -I INPUT 1 -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || true
      if command -v systemctl >/dev/null 2>&1; then
        mkdir -p {DU_DIR}
        cat >{DU_DIR}/edge-bridge.sh <<'OTTER_EDGE_FW'
#!/bin/sh
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
EDGE_IF=$(docker network inspect -f '{{{{index .Options "com.docker.network.bridge.name"}}}}' '{edge}' 2>/dev/null || true)
if [ -z "$EDGE_IF" ] || [ "$EDGE_IF" = "<no value>" ]; then
  EDGE_ID=$(docker network inspect -f '{{{{.Id}}}}' '{edge}' 2>/dev/null | cut -c1-12)
  if [ -n "$EDGE_ID" ]; then EDGE_IF="br-$EDGE_ID"; fi
fi
case "$EDGE_IF" in ''|*[!A-Za-z0-9_.-]*) exit 0 ;; esac
iptables -w -C INPUT -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || iptables -w -I INPUT 1 -i "$EDGE_IF" -j ACCEPT >/dev/null 2>&1 || true
OTTER_EDGE_FW
        chmod 700 {DU_DIR}/edge-bridge.sh
        cat >/etc/systemd/system/otter-edge-fw.service <<'OTTER_EDGE_UNIT'
[Unit]
Description=Otter: allow otter-edge bridge inbound
After=docker.service network-online.target
Wants=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={DU_DIR}/edge-bridge.sh

[Install]
WantedBy=multi-user.target
OTTER_EDGE_UNIT
        systemctl daemon-reload >/dev/null 2>&1 || true
        systemctl enable otter-edge-fw.service >/dev/null 2>&1 || true
      fi
    fi
  fi
fi"#
    )
}

fn nft_install(lines: &[String]) -> String {
    let mut conf = String::from("# Otter 管理的 nftables 入站规则:动作 协议 端口 来源(- 表示任意)\n");
    for l in lines {
        conf.push_str(l);
        conf.push('\n');
    }
    let apply = nft_apply_script();
    format!(
        r#"PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH
set -e
command -v nft >/dev/null 2>&1 || {{ echo '服务器上没有 nft 命令' >&2; exit 1; }}
command -v systemctl >/dev/null 2>&1 || {{ echo '服务器没有 systemd,没法让规则在重启后保留,所以没有改动' >&2; exit 1; }}
mkdir -p {DU_DIR}; chmod 750 {DU_DIR}
cat >{NFT_CONF} <<'OTTER_EOF'
{conf}OTTER_EOF
cat >{NFT_SH} <<'OTTER_EOF'
{apply}OTTER_EOF
chmod 700 {NFT_SH}
cat >{NFT_UNIT} <<'OTTER_EOF'
[Unit]
Description=Otter: nftables inbound rules
Wants=network-pre.target
Before=network-pre.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={NFT_SH}

[Install]
WantedBy=multi-user.target
OTTER_EOF
systemctl daemon-reload
systemctl enable otter-nftables.service >/dev/null 2>&1
{NFT_SH}
"#
    )
}

/// 绑定:按现有规则重新写 conf、装单元并套用
pub fn nft_enable(current: &[Rule]) -> String {
    let lines: Vec<String> = current.iter().filter(|r| r.kind == RuleKind::Nft).map(|r| r.key.clone()).collect();
    nft_install(&lines)
}

/// 解绑:停开机套用,删掉 inet otter 表(规则和 conf 保留)
pub fn nft_disable() -> String {
    "PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH\ncommand -v systemctl >/dev/null 2>&1 && systemctl disable otter-nftables.service >/dev/null 2>&1\nnft delete table inet otter 2>/dev/null\nexit 0\n".to_string()
}

/// 每行后面加 `|| true`,放进 `set -e` 的脚本里不会因为表或单元不存在而退出
fn nft_disable_cmds() -> String {
    nft_disable().lines().skip(1).filter(|l| !l.starts_with("exit")).map(|l| format!("{l} || true\n")).collect()
}

pub fn nft_add_many(ns: &[NewRule], current: &[Rule]) -> Result<String, String> {
    let lines: Vec<String> = current.iter().filter(|r| r.kind == RuleKind::Nft).map(|r| r.key.clone()).collect();
    Ok(nft_install(&conf_add(ns, lines, false)?))
}

pub fn nft_delete(r: &Rule, current: &[Rule]) -> Result<String, String> {
    if r.kind != RuleKind::Nft {
        return Err("不是 Otter 的 nftables 规则".into());
    }
    let lines: Vec<String> = current.iter().filter(|x| x.kind == RuleKind::Nft && x.key != r.key).map(|x| x.key.clone()).collect();
    Ok(nft_install(&lines))
}

// ---- Docker 发布端口(DOCKER-USER 链)------------------------------------------------
//
// Docker 发布的端口先 DNAT 再走 FORWARD 链,ufw / firewalld 管 INPUT 链的规则对它们不起作用。
// 这里往 iptables 的 `DOCKER-USER` 链写规则(它在 Docker 自己的规则之前,Docker 重启不会清空),用
// `--ctorigdstport` 按「宿主机端口」匹配。规则的真相源是服务器上的 `/opt/otter/firewall/docker-ports.conf`,
// 由 `otter-docker-user.service`(开机、Docker 重启后)调 `docker-user.sh` 重新套用,与 ufw / firewalld 无关。

pub const DU_DIR: &str = "/opt/otter/firewall";
pub const DU_CONF: &str = "/opt/otter/firewall/docker-ports.conf";
const DU_SH: &str = "/opt/otter/firewall/docker-user.sh";
const DU_UNIT: &str = "/etc/systemd/system/otter-docker-user.service";
const DU_TAG: &str = "otter:dp";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortMode {
    /// 禁止外部访问(本机和 Docker 内部网络不受影响)
    Deny,
    /// 只允许这些来源(IPv4 地址或网段)
    Only(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortLimit {
    pub proto: String,
    pub port: u16,
    pub mode: PortMode,
    /// 这条规则现在确实在 iptables 里(没有就是还没套用,比如 Docker 没启动)
    pub live: bool,
}

/// 读 conf 和 `iptables -S DOCKER-USER` 里带 Otter 标记的行
pub fn parse_du(conf: &str, live: &str) -> Vec<PortLimit> {
    let mut v = Vec::new();
    for line in conf.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || !matches!(f[0], "tcp" | "udp") {
            continue;
        }
        let Ok(port) = f[1].parse::<u16>() else { continue };
        let mode = match f[2] {
            "deny" => PortMode::Deny,
            "only" => PortMode::Only(f.get(3).map(|x| x.split(',').filter(|s| !s.is_empty()).map(String::from).collect()).unwrap_or_default()),
            _ => continue,
        };
        let proto = f[0].to_string();
        let has = live.lines().any(|l| {
            (l.contains(&format!("-p {proto} ")) && l.contains(&format!("--ctorigdstport {port} ")) && l.contains("-j DROP"))
                || (l.contains(&format!("meta l4proto {proto} ")) && l.contains(&format!("ct original proto-dst {port} ")) && l.trim_end().contains(" drop"))
        });
        v.push(PortLimit { proto, port, mode, live: has });
    }
    v
}

/// 限制来源只支持 IPv4(Docker 的 IPv6 端口发布不走这条链)
pub fn valid_du_source(s: &str) -> bool {
    valid_source(s) && !s.contains(':')
}

/// 端口规则的匹配条件(写在 `OTTER-DOCKER` 链里;来自 docker0/网桥的流量由链首的两条 RETURN 放过,因为 iptables 不允许一条规则写两个 -i)
fn du_match(proto: &str, port: u16) -> String {
    format!("-p {proto} -m conntrack --ctorigdstport {port} --ctdir ORIGINAL -m comment --comment {DU_TAG}")
}

/// 给用户看的预览:最终会写进 DOCKER-USER 的 iptables 规则
pub fn du_preview(proto: &str, port: u16, mode: &PortMode, nft: bool) -> Vec<String> {
    if nft {
        let m = format!("meta l4proto {proto} ct original proto-dst {port} iifname != \"docker0\" iifname != \"br-*\"");
        let mut v = Vec::new();
        if let PortMode::Only(src) = mode {
            for s in src {
                v.push(format!("add rule inet otter_docker forward {m} ip saddr {s} return comment \"{DU_TAG}\""));
            }
        }
        v.push(format!("add rule inet otter_docker forward {m} drop comment \"{DU_TAG}\""));
        return v;
    }
    let m = du_match(proto, port);
    let mut v = vec!["iptables -N OTTER-DOCKER(DOCKER-USER 第一条跳到它;链首放过 docker0 和 br-* 来的流量)".to_string()];
    if let PortMode::Only(src) = mode {
        for s in src {
            v.push(format!("iptables -A OTTER-DOCKER {m} -s {s} -j RETURN"));
        }
    }
    v.push(format!("iptables -A OTTER-DOCKER {m} -j DROP"));
    v
}

/// 套用脚本:按选定的后端只写一种。iptables 写 `DOCKER-USER` 链;nftables(Docker ≥ 29 的原生后端没有 DOCKER-USER)
/// 在 `inet otter_docker` 表里挂一条 forward 链,优先级在 Docker 的链之前。切换后端时顺手清掉另一种留下的规则
fn du_apply_script(conf: &str, nft: bool) -> String {
    let body = if nft {
        format!(
            r#"if command -v iptables >/dev/null 2>&1; then
  iptables -w -S DOCKER-USER 2>/dev/null | grep -- 'comment {DU_TAG}' | sed 's/^-A /-D /' | while read -r l; do iptables -w $l; done
  for _i in 1 2 3; do iptables -w -D DOCKER-USER -m comment --comment otter:if -j OTTER-DOCKER 2>/dev/null || break; done
  iptables -w -F OTTER-DOCKER 2>/dev/null
  iptables -w -X OTTER-DOCKER 2>/dev/null
fi
{{
  echo "table inet otter_docker"
  echo "delete table inet otter_docker"
  echo "table inet otter_docker {{"
  echo "  chain forward {{"
  echo "    type filter hook forward priority -1; policy accept;"
  if [ -f "$CONF" ]; then
    while read -r proto port mode srcs; do
      case "$proto" in tcp|udp) ;; *) continue;; esac
      case "$port" in ''|*[!0-9]*) continue;; esac
      m="meta l4proto $proto ct original proto-dst $port iifname != \"docker0\" iifname != \"br-*\""
      case "$mode" in
        deny) echo "    $m drop comment \"{DU_TAG}\"";;
        only) for s in $(echo "$srcs" | tr ',' ' '); do
                case "$s" in *[!0-9./]*) continue;; esac
                echo "    $m ip saddr $s return comment \"{DU_TAG}\""
              done
              echo "    $m drop comment \"{DU_TAG}\"";;
      esac
    done <"$CONF"
  fi
  echo "  }}"
  echo "}}"
}} | nft -f - || exit 1
exit 0
"#
        )
    } else {
        format!(
            r#"command -v nft >/dev/null 2>&1 && nft delete table inet otter_docker >/dev/null 2>&1
iptables -w -n -L DOCKER-USER >/dev/null 2>&1 || iptables -w -N DOCKER-USER || exit 1
# 先清掉旧的:老版本直接写在 DOCKER-USER 里的规则、跳转和 OTTER-DOCKER 链
iptables -w -S DOCKER-USER | grep -- 'comment {DU_TAG}' | sed 's/^-A /-D /' | while read -r l; do iptables -w $l; done
for _i in 1 2 3; do iptables -w -D DOCKER-USER -m comment --comment otter:if -j OTTER-DOCKER 2>/dev/null || break; done
iptables -w -F OTTER-DOCKER 2>/dev/null
iptables -w -X OTTER-DOCKER 2>/dev/null
grep -qE '^(tcp|udp) ' "$CONF" 2>/dev/null || exit 0
iptables -w -N OTTER-DOCKER || exit 1
# 容器自己(docker0、自定义网桥)出来的流量不受限制:一条规则里不能写两个 -i,所以在链首各放一条 RETURN
iptables -w -A OTTER-DOCKER -i docker0 -m comment --comment otter:if -j RETURN || exit 1
iptables -w -A OTTER-DOCKER -i br-+ -m comment --comment otter:if -j RETURN || exit 1
while read -r proto port mode srcs; do
  case "$proto" in tcp|udp) ;; *) continue;; esac
  case "$port" in ''|*[!0-9]*) continue;; esac
  m="-p $proto -m conntrack --ctorigdstport $port --ctdir ORIGINAL -m comment --comment {DU_TAG}"
  case "$mode" in
    deny) iptables -w -A OTTER-DOCKER $m -j DROP || exit 1;;
    only) for s in $(echo "$srcs" | tr ',' ' '); do iptables -w -A OTTER-DOCKER $m -s "$s" -j RETURN || exit 1; done
          iptables -w -A OTTER-DOCKER $m -j DROP || exit 1;;
  esac
done <"$CONF"
iptables -w -I DOCKER-USER 1 -m comment --comment otter:if -j OTTER-DOCKER || exit 1
exit 0
"#
        )
    };
    format!(
        r#"#!/bin/sh
# Otter 生成:把 {conf} 里的规则写进{target}。开机和 Docker 重启后由 otter-docker-user.service 重新套用;请在 Otter 里修改,手改会被覆盖
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
CONF={conf}
{body}"#,
        target = if nft { " nftables 的 inet otter_docker 表" } else { " DOCKER-USER 链(跳到 OTTER-DOCKER 链)" }
    )
}

fn du_conf_text(list: &[PortLimit]) -> String {
    let mut s = String::from("# Otter 管理的 Docker 发布端口限制:协议 端口 deny|only 来源列表\n");
    for l in list {
        match &l.mode {
            PortMode::Deny => s.push_str(&format!("{} {} deny\n", l.proto, l.port)),
            PortMode::Only(src) => s.push_str(&format!("{} {} only {}\n", l.proto, l.port, src.join(","))),
        }
    }
    s
}

/// 设置(`Some`)或取消(`None`)一个端口的限制,返回 root 脚本:写 conf、装脚本和 systemd 单元、立即套用。
/// `current` 是现有的限制;`ssh` 里的端口不允许限制
pub fn du_set(proto: &str, port: u16, mode: Option<&PortMode>, current: &[PortLimit], ssh: &[u16], nft: bool) -> Result<String, String> {
    if !matches!(proto, "tcp" | "udp") || port == 0 {
        return Err("端口或协议不合法".into());
    }
    if ssh.contains(&port) && proto == "tcp" {
        return Err("这是 SSH 端口,限制它可能把自己锁在服务器外面".into());
    }
    if let Some(PortMode::Only(src)) = mode {
        if src.is_empty() {
            return Err("至少填一个允许访问的来源".into());
        }
        if let Some(bad) = src.iter().find(|s| !valid_du_source(s)) {
            return Err(format!("来源「{bad}」不对:要写成 IPv4 地址或网段,如 203.0.113.5、10.0.0.0/8"));
        }
    }
    let mut list: Vec<PortLimit> = current.iter().filter(|l| !(l.proto == proto && l.port == port)).cloned().collect();
    if let Some(m) = mode {
        list.push(PortLimit { proto: proto.into(), port, mode: m.clone(), live: false });
    }
    list.sort_by(|a, b| (a.port, &a.proto).cmp(&(b.port, &b.proto)));
    Ok(du_install(&list, nft))
}

/// 换容器端口防护的后端:现有的限制原样搬过去,另一种后端留下的规则由套用脚本清掉
pub fn du_backend(nft: bool, current: &[PortLimit]) -> Result<String, String> {
    Ok(du_install(current, nft))
}

fn du_install(list: &[PortLimit], nft: bool) -> String {
    let conf = du_conf_text(list);
    let apply = du_apply_script(DU_CONF, nft);
    let (cmd, backend) = if nft { ("nft", "nftables") } else { ("iptables", "iptables") };
    format!(
        r#"PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH; export PATH
set -e
command -v {cmd} >/dev/null 2>&1 || {{ echo '服务器上没有 {cmd} 命令' >&2; exit 1; }}
command -v systemctl >/dev/null 2>&1 || {{ echo '服务器没有 systemd,没法让规则在重启后保留,所以没有改动' >&2; exit 1; }}
mkdir -p {DU_DIR}; chmod 750 {DU_DIR}
echo {backend} >{DU_DIR}/docker-backend
cat >{DU_CONF} <<'OTTER_EOF'
{conf}OTTER_EOF
cat >{DU_SH} <<'OTTER_EOF'
{apply}OTTER_EOF
chmod 700 {DU_SH}
cat >{DU_UNIT} <<'OTTER_EOF'
[Unit]
Description=Otter: Docker published port rules
After=docker.service network.target
PartOf=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={DU_SH}

[Install]
WantedBy=multi-user.target
OTTER_EOF
systemctl daemon-reload
systemctl enable otter-docker-user.service >/dev/null 2>&1
{DU_SH}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const UFW_NUM: &str = "Status: active\n\n     To                         Action      From\n     --                         ------      ----\n[ 1] 22/tcp                     ALLOW IN    Anywhere\n[ 2] 80/tcp                     ALLOW IN    203.0.113.0/24             # web\n[ 3] 22/tcp (v6)                ALLOW IN    Anywhere (v6)\n[ 4] 3306                       DENY IN     Anywhere\n";

    #[test]
    fn ufw_rules() {
        let v = parse_ufw_numbered(UFW_NUM);
        assert_eq!(v.len(), 4);
        assert_eq!((v[0].to.as_str(), v[0].action, v[0].from.as_str(), v[0].v6), ("22/tcp", Action::Allow, "Anywhere", false));
        assert_eq!(v[1].from, "203.0.113.0/24");
        assert_eq!(v[1].key, "80/tcp|ALLOW IN|203.0.113.0/24");
        assert!(v[2].v6);
        assert_eq!(v[3].action, Action::Deny);
    }

    #[test]
    fn full_parse() {
        let out = format!("@@HAS ufw nft\n@@ON ufw\n@@SSH 22 2222 \n@@UFW\nStatus: active\nLogging: on (low)\nDefault: deny (incoming), allow (outgoing), disabled (routed)\n@@UFWN\n{UFW_NUM}");
        let i = parse(&out);
        assert!(i.ufw_installed && i.ufw_active && !i.firewalld_active && i.low_level);
        assert_eq!(i.ssh_ports, [22, 2222]);
        assert_eq!(i.default_in, "deny");
        assert_eq!(i.rules.len(), 4);
        assert_eq!(i.manage(), Some(Front::Ufw));
    }

    #[test]
    fn firewalld_zone() {
        let t = "public (active)\n  target: default\n  interfaces: eth0\n  sources: 10.0.0.0/8\n  services: cockpit ssh\n  ports: 80/tcp 8000-8100/udp\n  rich rules: \n\trule family=\"ipv4\" source address=\"1.2.3.4\" port port=\"22\" protocol=\"tcp\" accept\n\trule port port=\"3306\" protocol=\"tcp\" drop\n";
        let v = parse_zone("public", t);
        assert_eq!(v.len(), 7);
        assert_eq!(v[2].kind, RuleKind::Service);
        assert_eq!(v[5].to, "22/tcp");
        assert_eq!((v[5].from.as_str(), v[5].action), ("1.2.3.4", Action::Allow));
        assert_eq!((v[6].to.as_str(), v[6].action), ("3306/tcp", Action::Deny));
        let out = format!("@@HAS firewall-cmd\n@@ON firewalld\n@@SSH 22\n@@FWD public\n@@ZONE public\n{t}");
        let i = parse(&out);
        assert_eq!((i.default_zone.as_str(), i.rules.len(), i.manage()), ("public", 7, Some(Front::Firewalld)));
    }

    #[test]
    fn nothing_active() {
        let i = parse("@@HAS ufw firewall-cmd\n@@ON\n@@SSH 22\n@@UFW\nStatus: inactive\n@@UFWN\nStatus: inactive\n@@RAW\ntable inet filter {}\n");
        assert_eq!(i.active(), None);
        assert_eq!(i.manage(), Some(Front::Ufw));
        assert!(i.raw.contains("table inet"));
        let both = FwInfo { ufw_active: true, firewalld_active: true, ..Default::default() };
        assert!(both.conflict() && both.manage().is_none());
    }

    #[test]
    fn validation() {
        assert_eq!(parse_port("80"), Some((80, 80)));
        assert_eq!(parse_port("8000-8100"), Some((8000, 8100)));
        assert_eq!(parse_port("8000:8100"), Some((8000, 8100)));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("9000-8000"), None);
        assert_eq!(parse_port("80; rm"), None);
        assert!(valid_source("203.0.113.5") && valid_source("10.0.0.0/8") && valid_source("2001:db8::/32"));
        assert!(!valid_source("10.0.0.0/33") && !valid_source("a; b") && !valid_source("1.2.3"));
    }

    fn nr(a: Action, port: &str, proto: Proto, from: &str) -> NewRule {
        NewRule { action: a, port: port.into(), proto, from: from.into() }
    }

    #[test]
    fn ssh_guard() {
        let v = parse_ufw_numbered(UFW_NUM);
        assert!(is_ssh_rule(&v[0], &[22]) && is_ssh_rule(&v[2], &[22]));
        assert!(!is_ssh_rule(&v[1], &[22]) && !is_ssh_rule(&v[3], &[22]));
        assert!(blocks_ssh(&nr(Action::Deny, "20-30", Proto::Tcp, ""), &[22]));
        assert!(!blocks_ssh(&nr(Action::Deny, "22", Proto::Tcp, "1.2.3.4"), &[22]));
        assert!(!blocks_ssh(&nr(Action::Allow, "22", Proto::Tcp, ""), &[22]));
        assert!(ufw_enable(&[]).is_err() && fwd_enable(&[]).is_err());
    }

    fn sh_ok(script: &str) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("otter-fw-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.sh");
        std::fs::write(&f, script).unwrap();
        let out = std::process::Command::new("sh").arg("-n").arg(&f).output().unwrap();
        assert!(out.status.success(), "{script}\n{}", String::from_utf8_lossy(&out.stderr));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 在临时目录里放假的 ufw,跑预检脚本,返回 (退出码, stderr)
    fn run_pre(script: &str, fake: &str) -> (i32, String) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("otter-fwp-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ufw"), fake).unwrap();
        std::process::Command::new("chmod").arg("+x").arg(dir.join("ufw")).status().unwrap();
        std::fs::write(dir.join("t.sh"), script).unwrap();
        let out = std::process::Command::new("sh").arg(dir.join("t.sh")).env("PATH", format!("{}:/usr/bin:/bin", dir.display())).output().unwrap();
        std::fs::remove_dir_all(&dir).ok();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).to_string())
    }

    #[test]
    fn preflight_refuses_deny_on_ssh() {
        let pre = ufw_preflight(&[22, 2222]);
        let fake = |rules: &str| format!("#!/bin/sh\nif [ \"$1 $2\" = \"show added\" ]; then printf 'Added user rules (see runtime for all):\\n{rules}'; fi\n");
        // 不限来源的拒绝 22:拒绝
        let (c, e) = run_pre(&pre, &fake("ufw deny 22/tcp\\n"));
        assert_eq!(c, 1, "{e}");
        assert!(e.contains("22") && e.contains("ufw deny 22/tcp"), "{e}");
        // 端口段覆盖
        assert_eq!(run_pre(&pre, &fake("ufw deny 2000:3000/tcp\\n")).0, 1);
        // 只挡某个来源、或者 udp、或者别的端口、或者放行:通过
        assert_eq!(run_pre(&pre, &fake("ufw deny from 1.2.3.4 to any port 22\\n")).0, 0);
        assert_eq!(run_pre(&pre, &fake("ufw deny 22/udp\\nufw deny 80/tcp\\nufw allow 22/tcp\\n")).0, 0);
        // from any 等同不限来源
        assert_eq!(run_pre(&pre, &fake("ufw deny from any to any port 2222\\n")).0, 1);
    }

    #[test]
    fn switch_and_migrate() {
        let ufw = parse("@@HAS ufw\n@@ON ufw\n@@SSH 22\n@@UFW\nStatus: active\nDefault: deny (incoming), allow (outgoing), disabled (routed)\n@@UFWN\nStatus: active\n\n     To                         Action      From\n     --                         ------      ----\n[ 1] 22/tcp                     ALLOW IN    Anywhere\n[ 2] 80/tcp                     ALLOW IN    Anywhere\n[ 3] 3306/tcp                   ALLOW IN    10.0.0.0/8\n[ 4] 22/tcp (v6)                ALLOW IN    Anywhere (v6)\n[ 5] OpenSSH                    ALLOW IN    Anywhere\n");
        let (ok, skip) = migrate_rules(&ufw.rules, &[22], Front::Firewalld);
        assert!(ok.iter().any(|n| n.port == "80" && n.proto == Proto::Tcp && n.from.is_empty()), "{ok:?} {skip:?}");
        assert!(ok.iter().any(|n| n.port == "3306" && n.from == "10.0.0.0/8"));
        assert!(!skip.is_empty());
        let s = switch_script(Some(Front::Ufw), Front::Firewalld, &ufw.rules, &[22]).unwrap();
        assert!(s.contains(GUARD_MARK) && s.contains("command -v firewall-cmd") && !s.contains("apt-get") && s.contains("ufw disable") && s.contains("--add-port=80/tcp") && s.contains("--zone=\"$z\""), "{s}");
        sh_ok(&s);
        let s = switch_script(Some(Front::Firewalld), Front::Ufw, &[], &[22]).unwrap();
        assert!(s.contains("command -v ufw") && !s.contains("apt-get") && s.contains("systemctl disable --now firewalld") && s.contains("ufw --force enable"));
        sh_ok(&s);
        sh_ok(&switch_script(Some(Front::Iptables), Front::Ufw, &[], &[22]).unwrap());
        sh_ok(&switch_script(None, Front::Firewalld, &[], &[22, 2222]).unwrap());
        let s = switch_script(Some(Front::Ufw), Front::Iptables, &ufw.rules, &[22]).unwrap();
        assert!(s.contains(GUARD_MARK) && s.contains("ufw disable") && s.contains("allow tcp 80 -") && s.contains("allow tcp 3306 10.0.0.0/8") && s.contains("ufw --force enable"), "{s}");
        sh_ok(&s);
        assert!(switch_script(None, Front::Iptables, &[], &[22]).is_err());
        assert!(switch_script(Some(Front::Ufw), Front::Ufw, &[], &[22]).is_err());
        assert!(switch_script(None, Front::Ufw, &[], &[]).is_err());
    }

    #[test]
    fn stopping_iptables_survives_set_e() {
        // 单元不存在时 systemctl disable 失败,脚本不能因此退出
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("otter-fws-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        for c in ["systemctl", "iptables"] {
            std::fs::write(dir.join(c), "#!/bin/sh\nexit 1\n").unwrap();
            std::process::Command::new("chmod").arg("+x").arg(dir.join(c)).status().unwrap();
        }
        let script = format!("set -e\n{}echo reached\n", ipt_disable_cmds());
        std::fs::write(dir.join("t.sh"), script).unwrap();
        let out = std::process::Command::new("sh").arg(dir.join("t.sh")).env("PATH", format!("{}:/usr/bin:/bin", dir.display())).output().unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(String::from_utf8_lossy(&out.stdout).contains("reached"), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn live_iptables_not_replaced_by_installed_ufw() {
        let i = FwInfo { ufw_installed: true, iptables: true, ipt_live: true, ..Default::default() };
        assert_eq!(i.manage(), Some(Front::Iptables));
        let i = FwInfo { ufw_installed: true, iptables: true, ..Default::default() };
        assert_eq!(i.manage(), Some(Front::Ufw));
        let i = FwInfo { ufw_installed: true, ufw_active: true, iptables: true, ipt_live: true, ..Default::default() };
        assert_eq!(i.manage(), Some(Front::Ufw));
    }

    #[test]
    fn existing_iptables_rules() {
        let text = "-P INPUT ACCEPT\n-A INPUT -j 1PANEL-INPUT\n-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT\n-A INPUT -i lo -j ACCEPT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 22 -j ACCEPT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 28000 -s 10.0.0.0/8 -j ACCEPT\n-A 1PANEL-INPUT -p udp -m multiport --dports 443,8000:8100 -j ACCEPT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 3306 -j DROP\n-A OTTER-INPUT -p tcp --dport 80 -j ACCEPT\n";
        let (r, other) = parse_ipt_live(text);
        assert_eq!(other, 2);
        assert_eq!(r.len(), 5, "{r:?}");
        assert_eq!((r[0].chain.as_str(), r[0].port.as_str(), r[0].action, r[0].from.as_str()), ("1PANEL-INPUT", "22", Action::Allow, ""));
        assert_eq!(r[1].from, "10.0.0.0/8");
        assert_eq!((r[2].proto.as_str(), r[2].port.as_str()), ("udp", "443"));
        assert_eq!(r[3].port, "8000-8100");
        assert_eq!(r[4].action, Action::Deny);
        // 读取脚本语法
        sh_ok(READ_SCRIPT);
        let i = parse("@@HAS iptables\n@@ON\n@@SSH 22\n@@IPTX\n-A 1PANEL-INPUT -p tcp -m tcp --dport 22 -j ACCEPT\n@@DU\n");
        assert_eq!(i.ext_rules.len(), 1);
    }

    #[test]
    fn read_script_finds_other_chains() {
        // 假 iptables:INPUT 里只有一条直接跳到面板链的规则(没有别的条件),面板链里有端口规则
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("otter-fwr-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = "#!/bin/sh\ncase \"$*\" in\n*\"-S INPUT\"*) printf '%s\\n' '-P INPUT ACCEPT' '-A INPUT -j 1PANEL_INPUT' '-A INPUT -m state --state ESTABLISHED -j ACCEPT';;\n*\"-S 1PANEL_INPUT\"*) printf '%s\\n' '-N 1PANEL_INPUT' '-A 1PANEL_INPUT -p tcp -m tcp --dport 22 -j ACCEPT' '-A 1PANEL_INPUT -p tcp -m tcp --dport 28000 -j ACCEPT';;\nesac\nexit 0\n";
        std::fs::write(dir.join("iptables"), fake).unwrap();
        std::fs::write(dir.join("t.sh"), READ_SCRIPT).unwrap();
        std::process::Command::new("chmod").arg("+x").arg(dir.join("iptables")).status().unwrap();
        let out = std::process::Command::new("sh").arg(dir.join("t.sh")).env("PATH", format!("{}:/usr/bin:/bin", dir.display())).output().unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let info = parse(&String::from_utf8_lossy(&out.stdout));
        let ports: Vec<&str> = info.ext_rules.iter().map(|r| r.port.as_str()).collect();
        assert_eq!(ports, ["22", "28000"], "{}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(info.ext_other, 1);
    }

    #[test]
    fn ban_groups() {
        let mk = |chain: &str, port: &str, proto: &str, a: Action, from: &str| LiveRule { chain: chain.into(), proto: proto.into(), port: port.into(), action: a, from: from.into() };
        let rules = vec![
            mk("1PANEL_BASIC", "443", "tcp", Action::Allow, ""),
            mk("YJ", "22", "tcp", Action::Reject, "1.1.1.1/32"),
            mk("YJ", "22", "udp", Action::Reject, "1.1.1.1/32"),
            mk("YJ", "22", "tcp", Action::Reject, "2.2.2.2/32"),
            mk("YJ", "22", "udp", Action::Reject, "2.2.2.2/32"),
            mk("X", "3306", "tcp", Action::Deny, ""),
        ];
        let (normal, groups) = group_live(&rules);
        assert_eq!(normal.len(), 2);
        assert_eq!(groups.len(), 1);
        assert_eq!((groups[0].sources, groups[0].rules.len()), (2, 4));
        assert_eq!(groups[0].summary(), "封禁了 2 个来源 · 22/tcp、22/udp");
    }

    #[test]
    fn guard_scripts() {
        let u = ufw_enable(&[22]).unwrap();
        assert!(u.contains(GUARD_MARK) && u.contains("systemd-run") && u.contains("ufw disable"));
        sh_ok(&u);
        let f = fwd_enable(&[22]).unwrap();
        assert!(f.contains(GUARD_MARK) && f.contains("disable --now firewalld"));
        sh_ok(&f);
        sh_ok(&guard_cancel());
        assert!(!ufw_disable().contains(GUARD_MARK));
    }

    #[test]
    fn scripts() {
        sh_ok(READ_SCRIPT);
        let u = ufw_add(&nr(Action::Allow, "80", Proto::Both, "")).unwrap();
        assert!(u.contains("ufw allow 80\n"));
        let u = ufw_add(&nr(Action::Deny, "8000-8100", Proto::Both, "10.0.0.0/8")).unwrap();
        assert!(u.contains("ufw deny proto tcp from 10.0.0.0/8 to any port 8000:8100") && u.contains("proto udp"));
        sh_ok(&u);
        sh_ok(&ufw_delete(3, "22/tcp|ALLOW IN|Anywhere").unwrap());
        assert!(ufw_delete(3, "x'y").is_err());
        sh_ok(&ufw_enable(&[22, 2222]).unwrap());
        sh_ok(&ufw_disable());
        let f = fwd_add("public", &nr(Action::Allow, "80", Proto::Tcp, "")).unwrap();
        assert!(f.contains("--add-port=80/tcp"));
        let f = fwd_add("public", &nr(Action::Deny, "3306", Proto::Tcp, "")).unwrap();
        assert!(f.contains("rule port port=\"3306\" protocol=\"tcp\" drop"));
        sh_ok(&f);
        let f = fwd_add("public", &nr(Action::Allow, "22", Proto::Tcp, "2001:db8::/32")).unwrap();
        assert!(f.contains("family=\"ipv6\""));
        sh_ok(&f);
        assert!(fwd_add("pub lic", &nr(Action::Allow, "80", Proto::Tcp, "")).is_err());
        assert!(fwd_add("public", &nr(Action::Allow, "80; id", Proto::Tcp, "")).is_err());
        for r in parse_zone("public", "  ports: 80/tcp\n  services: ssh\n  sources: 10.0.0.0/8\n  rich rules: \n\trule port port=\"1\" protocol=\"tcp\" drop\n") {
            sh_ok(&fwd_delete(&r).unwrap());
        }
        sh_ok(&fwd_enable(&[22]).unwrap());
        sh_ok(&fwd_disable());
        sh_ok(&install_script(Front::Ufw).unwrap());
        sh_ok(&install_script(Front::Firewalld).unwrap());
        assert!(install_script(Front::Iptables).is_err());
        assert!(install_script(Front::Nftables).is_err());
    }

    #[test]
    fn docker_port_limits() {
        let conf = "# x\ntcp 8080 deny\ntcp 3306 only 203.0.113.5,10.0.0.0/8\nbad line\n";
        let live = "-A DOCKER-USER -p tcp -m conntrack --ctorigdstport 8080 --ctdir ORIGINAL ! -i docker0 ! -i br-+ -m comment --comment otter:dp -j DROP\n";
        let v = parse_du(conf, live);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].port, &v[0].mode, v[0].live), (8080, &PortMode::Deny, true));
        assert_eq!(v[1].mode, PortMode::Only(vec!["203.0.113.5".into(), "10.0.0.0/8".into()]));
        assert!(!v[1].live);
        let i = parse(&format!("@@HAS iptables\n@@ON\n@@SSH 22\n@@DU\n{conf}@@DUL\n{live}"));
        assert!(i.iptables && i.du.len() == 2);

        let only = PortMode::Only(vec!["203.0.113.5".into()]);
        let s = du_set("tcp", 5432, Some(&only), &v, &[22], false).unwrap();
        sh_ok(&s);
        assert!(s.contains("tcp 5432 only 203.0.113.5") && s.contains("tcp 8080 deny"));
        // 取消限制:conf 里不再有这个端口
        let s = du_set("tcp", 8080, None, &v, &[22], false).unwrap();
        assert!(!s.contains("tcp 8080 deny") && s.contains("tcp 3306 only"));
        // 拒绝:SSH 端口、IPv6 来源、空来源、坏来源
        assert!(du_set("tcp", 22, Some(&PortMode::Deny), &[], &[22], false).is_err());
        assert!(du_set("tcp", 80, Some(&PortMode::Only(vec!["2001:db8::1".into()])), &[], &[22], false).is_err());
        assert!(du_set("tcp", 80, Some(&PortMode::Only(vec![])), &[], &[22], false).is_err());
        assert!(du_set("tcp", 80, Some(&PortMode::Only(vec!["1.2.3.4; id".into()])), &[], &[22], false).is_err());
        assert_eq!(du_preview("tcp", 80, &only, false).len(), 3);
    }

    /// 测试用临时目录:离开作用域(含断言 panic)就删掉,避免在 $TMPDIR 里留下 otter-fwd* 残留
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// 跑套用脚本,最多等 20 秒;超时就杀掉脚本再失败,不让它在后台一直空转
    fn run_apply(sh: &std::path::Path) -> std::process::Output {
        use std::process::Stdio;
        let mut child = std::process::Command::new("sh").arg(sh).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let t0 = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if t0.elapsed() > std::time::Duration::from_secs(20) {
                child.kill().ok();
                child.wait().ok();
                panic!("套用脚本 20 秒没跑完,已杀掉: {}", sh.display());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    /// 用假的 iptables 跑一遍套用脚本:先清掉旧的 Otter 规则,再按 conf 写,允许来源在 DROP 之前
    #[test]
    fn docker_apply_script_with_fake_iptables() {
        let scratch = Scratch::new("otter-fwdu");
        let dir = scratch.0.clone();
        let (log, conf) = (dir.join("log"), dir.join("ports.conf"));
        std::fs::write(&conf, "tcp 8080 deny\ntcp 3306 only 1.2.3.4,10.0.0.0/8\nxx 1 deny\n").unwrap();
        let fake = dir.join("iptables");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" >>{}\ncase \"$*\" in *-S*) echo '-A DOCKER-USER -p tcp -m conntrack --ctorigdstport 9 --ctdir ORIGINAL ! -i docker0 ! -i br-+ -m comment --comment otter:dp -j DROP';; esac\nexit 0\n", log.display())).unwrap();
        std::process::Command::new("chmod").arg("755").arg(&fake).status().unwrap();
        let sh = dir.join("apply.sh");
        std::fs::write(&sh, du_apply_script(conf.to_str().unwrap(), false).replace("PATH=/usr/local/sbin", &format!("PATH={}:/usr/local/sbin", dir.display()))).unwrap();
        let out = run_apply(&sh);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let log = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.iter().any(|l| l.starts_with("-w -D DOCKER-USER") && l.contains("--ctorigdstport 9 ")), "{log}");
        let at = |needle: &str| lines.iter().position(|l| l.starts_with("-w -A OTTER-DOCKER") && l.contains(needle)).unwrap_or_else(|| panic!("{needle}\n{log}"));
        let (drop, ret1, ret2) = (at("--ctorigdstport 3306 --ctdir ORIGINAL -m comment --comment otter:dp -j DROP"), at("-s 1.2.3.4 -j RETURN"), at("-s 10.0.0.0/8 -j RETURN"));
        assert!(ret1 < drop && ret2 < drop);
        assert!(lines.iter().any(|l| l.contains("-A OTTER-DOCKER -i docker0")) && lines.iter().any(|l| l.contains("-A OTTER-DOCKER -i br-+")), "{log}");
        assert!(lines.iter().any(|l| l.starts_with("-w -I DOCKER-USER 1") && l.ends_with("-j OTTER-DOCKER")), "{log}");
        assert!(lines.iter().any(|l| l.contains("--ctorigdstport 8080") && l.ends_with("-j DROP")));
        assert!(!log.contains("xx"));
    }

    /// 切到 nftables:带走规则、SSH 端口先放行,回滚里删掉 inet otter 表;目标必须已安装
    #[test]
    fn switch_to_nftables() {
        let ufw = parse("@@HAS ufw nft\n@@ON ufw\n@@SSH 22\n@@UFW\nStatus: active\nDefault: deny (incoming), allow (outgoing), disabled (routed)\n@@UFWN\nStatus: active\n\n     To                         Action      From\n     --                         ------      ----\n[ 1] 22/tcp                     ALLOW IN    Anywhere\n[ 2] 80/tcp                     ALLOW IN    Anywhere\n[ 3] 3306/tcp                   ALLOW IN    2001:db8::/32\n");
        let s = switch_script(Some(Front::Ufw), Front::Nftables, &ufw.rules, &[22]).unwrap();
        assert!(s.contains("command -v nft") && !s.contains("apt-get") && s.contains(GUARD_MARK) && s.contains("ufw disable"), "{s}");
        assert!(s.contains("allow tcp 22 -") && s.contains("allow tcp 80 -") && s.contains("allow tcp 3306 2001:db8::/32"), "{s}");
        assert!(s.contains("nft delete table inet otter"), "{s}");
        sh_ok(&s);
        sh_ok(&switch_script(Some(Front::Nftables), Front::Ufw, &[], &[22]).unwrap());
        sh_ok(&switch_script(Some(Front::Nftables), Front::Iptables, &[], &[22]).unwrap());
        assert!(switch_script(None, Front::Nftables, &[], &[22]).is_err());
        assert!(switch_script(Some(Front::Nftables), Front::Nftables, &[], &[22]).is_err());
    }

    /// 容器端口防护选 nftables:套用脚本用 inet otter_docker 表,按 ct original proto-dst 匹配,来源在 drop 之前;切换后端时清另一边
    #[test]
    fn docker_port_nft_backend() {
        let scratch = Scratch::new("otter-fwdnft");
        let dir = scratch.0.clone();
        let (log, conf) = (dir.join("log"), dir.join("ports.conf"));
        std::fs::write(&conf, "tcp 8080 deny\ntcp 3306 only 1.2.3.4,10.0.0.0/8,2001:db8::1\nxx 1 deny\n").unwrap();
        for (name, body) in [("nft", format!("#!/bin/sh\necho \"$@\" >>{0}\ncase \"$1\" in -f) cat >>{0};; esac\nexit 0\n", log.display())), ("iptables", format!("#!/bin/sh\necho \"iptables $@\" >>{0}\ncase \"$*\" in *-S*) echo '-A DOCKER-USER -p tcp -m conntrack --ctorigdstport 9 --ctdir ORIGINAL ! -i docker0 ! -i br-+ -m comment --comment otter:dp -j DROP';; esac\nexit 0\n", log.display()))] {
            let fake = dir.join(name);
            std::fs::write(&fake, body).unwrap();
            std::process::Command::new("chmod").arg("755").arg(&fake).status().unwrap();
        }
        let sh = dir.join("apply.sh");
        std::fs::write(&sh, du_apply_script(conf.to_str().unwrap(), true).replace("PATH=/usr/local/sbin", &format!("PATH={}:/usr/local/sbin", dir.display()))).unwrap();
        let out = run_apply(&sh);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let log = std::fs::read_to_string(&log).unwrap();
        assert!(log.contains("iptables -w -D DOCKER-USER") && log.contains("--ctorigdstport 9 "), "{log}");
        assert!(log.contains("delete table inet otter_docker") && log.contains("type filter hook forward priority -1; policy accept;"), "{log}");
        assert!(log.contains("meta l4proto tcp ct original proto-dst 8080 iifname != \"docker0\" iifname != \"br-*\" drop comment \"otter:dp\""), "{log}");
        let (r1, r2, dr) = (log.find("proto-dst 3306 iifname != \"docker0\" iifname != \"br-*\" ip saddr 1.2.3.4 return comment \"otter:dp\""), log.find("ip saddr 10.0.0.0/8 return"), log.rfind("proto-dst 3306"));
        assert!(r1.is_some() && r2.is_some() && r1 < r2 && r2 < dr, "{log}");
        assert!(!log.contains("2001:db8") && !log.contains(" xx "), "{log}");
        // 解析:live 的 nft 行也算已套用
        let live = "\t\tmeta l4proto tcp ct original proto-dst 8080 iifname != \"docker0\" iifname != \"br-*\" comment \"otter:dp\" drop\n";
        assert!(parse_du("tcp 8080 deny\n", live)[0].live);
        // 读取:backend 文件决定用哪种;DNFT 只是检测到 Docker 用 nftables
        let i = parse("@@HAS nft iptables\n@@ON\n@@DBE nftables\n@@DNFT\n@@DU\ntcp 8080 deny\n@@DUL\n");
        assert!(i.du_nft && i.docker_nft && i.du_ok());
        assert!(!parse("@@HAS nft iptables\n@@ON\n@@DBE \n@@DNFT\n").du_nft);
        assert!(!parse("@@HAS nft\n@@ON\n@@DBE \n").du_ok());
        // 安装脚本:写 backend 文件、检查对应命令、预览
        let s = du_set("tcp", 8080, Some(&PortMode::Deny), &[], &[22], true).unwrap();
        sh_ok(&s);
        assert!(s.contains("echo nftables >") && s.contains("服务器上没有 nft 命令") && !s.contains("服务器上没有 iptables 命令"), "{s}");
        let b = du_backend(false, &[]).unwrap();
        sh_ok(&b);
        assert!(b.contains("echo iptables >") && b.contains("服务器上没有 iptables 命令"));
        assert!(du_preview("tcp", 80, &PortMode::Deny, true)[0].starts_with("add rule inet otter_docker forward meta l4proto tcp"));
    }

    #[test]
    fn nftables_front() {
        let i = parse("@@HAS nft\n@@ON\n@@SSH 22\n@@NFTON\n@@NFT\n# c\nallow tcp 80 -\ndrop tcp 8000:8100 2001:db8::/32\nbad\n@@IPT\n@@DU\n@@DUL\n");
        assert_eq!(i.manage(), Some(Front::Nftables));
        assert!(i.nft && i.nft_live);
        assert_eq!(i.rules.len(), 2);
        assert!(i.rules.iter().all(|r| r.kind == RuleKind::Nft));
        // 没有表、只有 nft 命令时也管 nftables;有已装的 ufw 就还是 ufw
        assert_eq!(parse("@@HAS nft\n@@ON\n").manage(), Some(Front::Nftables));
        assert_eq!(parse("@@HAS ufw nft\n@@ON\n").manage(), Some(Front::Ufw));
        let s = nft_add_many(&[nr(Action::Allow, "443", Proto::Both, "2001:db8::1")], &i.rules).unwrap();
        sh_ok(&s);
        assert!(s.contains("allow tcp 443 2001:db8::1") && s.contains("allow udp 443 2001:db8::1") && s.contains("allow tcp 80 -"));
        let d = nft_delete(&i.rules[0], &i.rules).unwrap();
        assert!(!d.contains("allow tcp 80 -") && d.contains("drop tcp 8000:8100 2001:db8::/32"));
        assert!(nft_delete(&Rule { kind: RuleKind::Ipt, ..i.rules[0].clone() }, &i.rules).is_err());
        sh_ok(&nft_enable(&i.rules));
        sh_ok(&nft_disable());
    }

    /// 用假的 nft 跑套用脚本:一次 `nft -f -` 删表重建,规则带 iifname,IPv6 来源用 ip6 saddr,坏行被跳过
    #[test]
    fn nft_apply_script_with_fake_nft() {
        let scratch = Scratch::new("otter-fwnft");
        let dir = scratch.0.clone();
        let (log, conf) = (dir.join("log"), dir.join("nft.conf"));
        std::fs::write(&conf, "allow tcp 80 -\ndrop tcp 8000:8100 203.0.113.0/24\nreject udp 53 2001:db8::/32\nallow tcp 22 ;rm\nxx tcp 1 -\n").unwrap();
        let fake = dir.join("nft");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" >>{0}\ncat >>{0}\nexit 0\n", log.display())).unwrap();
        std::process::Command::new("chmod").arg("755").arg(&fake).status().unwrap();
        let sh = dir.join("apply.sh");
        std::fs::write(&sh, nft_apply_script().replace(NFT_CONF, conf.to_str().unwrap()).replace("PATH=/usr/local/sbin", &format!("PATH={}:/usr/local/sbin", dir.display()))).unwrap();
        let out = run_apply(&sh);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let log = std::fs::read_to_string(&log).unwrap();
        assert!(log.starts_with("-f -\n"), "{log}");
        let pos = |n: &str| log.find(n).unwrap_or_else(|| panic!("{n}\n{log}"));
        assert!(pos("delete table inet otter") < pos("table inet otter {"));
        assert!(log.contains("iifname != \"lo\" tcp dport 80  accept"), "{log}");
        assert!(log.contains("tcp dport 8000-8100 ip saddr 203.0.113.0/24 drop"), "{log}");
        assert!(log.contains("udp dport 53 ip6 saddr 2001:db8::/32 reject"), "{log}");
        assert!(!log.contains(";rm") && !log.contains("xx"), "{log}");
    }

    #[test]
    fn iptables_front() {
        let i = parse("@@HAS iptables nft\n@@ON\n@@SSH 22\n@@RAW\n-P INPUT ACCEPT\n@@IPT\n# c\nallow tcp 80 -\ndrop tcp 8000:8100 203.0.113.0/24\nbad\n@@POL ACCEPT\n@@IPTON\n@@DU\n@@DUL\n");
        assert_eq!(i.manage(), Some(Front::Iptables));
        assert!(i.ipt_live && i.input_policy == "ACCEPT");
        assert_eq!(i.rules.len(), 2);
        assert_eq!((i.rules[1].to.as_str(), i.rules[1].action, i.rules[1].from.as_str()), ("8000:8100/tcp", Action::Deny, "203.0.113.0/24"));
        let s = ipt_add(&nr(Action::Allow, "443", Proto::Both, ""), &i.rules).unwrap();
        sh_ok(&s);
        assert!(s.contains("allow tcp 443 -\nallow udp 443 -") && s.contains("allow tcp 80 -"));
        sh_ok(&ipt_disable());
        sh_ok(&ipt_enable(&i.rules));
        let s = ipt_delete(&i.rules[0], &i.rules).unwrap();
        assert!(!s.contains("allow tcp 80 -") && s.contains("drop tcp 8000:8100 203.0.113.0/24"));
        assert!(ipt_add(&nr(Action::Allow, "80", Proto::Tcp, "2001:db8::1"), &[]).is_err());
        assert!(ipt_add(&nr(Action::Allow, "80; id", Proto::Tcp, ""), &[]).is_err());
        // ufw 装了就不用 iptables 前端
        let u = parse("@@HAS ufw iptables\n@@ON\n@@SSH 22\n");
        assert_eq!(u.manage(), Some(Front::Ufw));
    }

    /// 套用脚本先建新链、填规则、换名,每条规则都排除 lo
    #[test]
    fn iptables_apply_with_fake() {
        let scratch = Scratch::new("otter-fwipt");
        let dir = scratch.0.clone();
        let (log, conf) = (dir.join("log"), dir.join("c.conf"));
        std::fs::write(&conf, "allow tcp 80 -\ndrop tcp 8000:8100 1.2.3.4\nreject udp 53 -\n").unwrap();
        let fake = dir.join("iptables");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" >>{}\ncase \"$*\" in *-D*) exit 1;; esac\nexit 0\n", log.display())).unwrap();
        std::process::Command::new("chmod").arg("755").arg(&fake).status().unwrap();
        let sh = dir.join("a.sh");
        std::fs::write(&sh, ipt_apply_script().replace(IPT_CONF, conf.to_str().unwrap()).replace("PATH=/usr/local/sbin", &format!("PATH={}:/usr/local/sbin", dir.display()))).unwrap();
        let out = run_apply(&sh);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let log = std::fs::read_to_string(&log).unwrap();
        assert!(log.contains("-w -A OTTER-NEW ! -i lo -p tcp --dport 80 -j ACCEPT"), "{log}");
        assert!(log.contains("--dport 8000:8100 -s 1.2.3.4 -j DROP") && log.contains("-p udp --dport 53 -j REJECT"), "{log}");
        assert!(log.trim_end().ends_with("-w -E OTTER-NEW OTTER-INPUT"), "{log}");
    }
}

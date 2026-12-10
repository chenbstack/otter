//! 服务器横向 4 泳道因果拓扑模型、依赖推断与 Sugiyama 减交叉布局引擎。
//!
//! 设计借鉴 `zeabur-oss/zeabur` 的 Architecture Map：
//! - 4 条横向泳道（左 → 右）：`Web（对外入口）→ Internal（内部服务）→ Worker（后台任务）→ Data（数据存储）`；
//! - 同应用多副本 / 同 Compose 服务自动聚合为单张卡片，避免多副本刷屏；
//! - 明确区分两类连线置信度：`Declared`（实线，已配置反代 / 显式网络 / 同栈声明）与 `Inferred`（虚线，环境变量主机引用 / 共享自定义网络推断）；
//! - 跨泳道连线自动插入 Sugiyama 虚拟穿行点，保证连线沿卡片行间隙穿过而不遮挡卡片。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::apps::{AppService, AppsSnapshot};
use crate::dbinst;
use crate::docker::{Container, Snapshot};
use crate::web::{Backend, SiteKind, WebState};

// ---- 布局常量（对齐 Zeabur 紧凑工程比例）---------------------------------------

pub const CARD_W: f32 = 224.0;
pub const CARD_H: f32 = 92.0;
pub const VOL_H: f32 = 24.0;
pub const GAP_X: f32 = 96.0;
pub const GAP_Y: f32 = 18.0;
pub const GAP_COL: f32 = 20.0;
pub const ROWS_PER_COL: usize = 6;
pub const MAX_COLS: usize = 3;
pub const FRAME_PAD: f32 = 16.0;
pub const FRAME_HEAD: f32 = 28.0;

// ---- 核心模型 ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TopoLane {
    Web = 0,
    Internal = 1,
    Worker = 2,
    Data = 3,
}

impl TopoLane {
    pub const ALL: [Self; 4] = [Self::Web, Self::Internal, Self::Worker, Self::Data];

    pub fn label(self) -> &'static str {
        match self {
            Self::Web => "对外入口",
            Self::Internal => "内部服务",
            Self::Worker => "后台任务",
            Self::Data => "数据存储",
        }
    }

    pub fn sub_en(self) -> &'static str {
        match self {
            Self::Web => "Web",
            Self::Internal => "Internal",
            Self::Worker => "Worker",
            Self::Data => "Data",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TopoHealth {
    Ok = 0,
    Stopped = 1,
    Warn = 2,
    Fail = 3,
}

impl TopoHealth {
    pub fn worst(iter: impl IntoIterator<Item = Self>) -> Self {
        iter.into_iter().max().unwrap_or(Self::Ok)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopoKind {
    AppService { app_id: String, svc_name: String },
    Database { engine: String },
    ComposeService { project: String, service: String },
    Standalone,
}

impl TopoKind {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::AppService { .. } => "应用",
            Self::Database { .. } => "数据库",
            Self::ComposeService { .. } => "堆栈",
            Self::Standalone => "容器",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopoVolume {
    pub name: String,
    pub target: String,
    pub size: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TopoReplica {
    pub id: String,
    pub name: String,
    pub state: String,
    pub status: String,
    pub restarts: u32,
    pub oom_killed: bool,
    pub health: String,
    pub cpu: Option<f32>,
    pub mem: Option<u64>,
}

impl TopoReplica {
    pub fn running(&self) -> bool {
        self.state == "running"
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TopoNode {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub group_label: Option<String>,
    pub lane: TopoLane,
    pub kind: TopoKind,
    pub health: TopoHealth,
    pub status_word: String,
    pub issue: Option<String>,
    pub ready: usize,
    pub desired: usize,
    pub image: String,
    pub domains: Vec<String>,
    pub host_ports: Vec<String>,
    pub networks: Vec<String>,
    pub volumes: Vec<TopoVolume>,
    pub replicas: Vec<TopoReplica>,
    pub is_infra: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopoEdgeKind {
    /// 已配置（实线）：OpenResty 反代、显式附加网络、同应用/同栈明确关系
    Declared,
    /// 推断（虚线）：环境变量主机引用、共享自定义桥接网络
    Inferred,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopoEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: TopoEdgeKind,
    pub evidence: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TopoFilter {
    #[default]
    All,
    AppsOnly,
    IssuesOnly,
}

#[derive(Clone, Debug, Default)]
pub struct TopoGraph {
    pub nodes: Vec<TopoNode>,
    pub edges: Vec<TopoEdge>,
    pub hidden_infra: usize,
}

// ---- 服务器端只读深度探针（单次 docker inspect）--------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerProbe {
    pub name: String,
    pub networks: Vec<String>,
    pub ips: Vec<String>,
    pub aliases: Vec<String>,
    /// `(type: "volume"|"bind", name_or_source, destination)`
    pub mounts: Vec<(String, String, String)>,
    pub restarts: u32,
    pub oom_killed: bool,
    pub health: String,
    /// `(环境变量名, 从值里提取出的主机名 token)` —— 永不保存密码/密钥字面量
    pub env_hosts: Vec<(String, Vec<String>)>,
    /// `(环境变量名, 宿主机/回环端口)` —— 用于匹配 `127.0.0.1:3306` / `DB_PORT=3306`
    pub env_ports: Vec<(String, u16)>,
    /// 活跃 `ESTABLISHED` TCP 出向连接 `(remote_ip, remote_port)`（来自 `/proc/<pid>/net/tcp`）
    pub tcp_peers: Vec<(String, u16)>,
}

#[derive(Clone, Debug, Default)]
pub struct TopoProbe {
    pub by_name: HashMap<String, ContainerProbe>,
    pub loaded: bool,
}

/// 单条只读 POSIX shell 脚本：
/// 1) 批量 `docker inspect` 容器网络/IP/别名/挂载/重启/OOM/健康与环境变量；
/// 2) 读取各运行中容器的 `/proc/$PID/net/tcp` 活跃 `ESTABLISHED` 连接（不依赖容器内 `ss`/`netstat`）。
/// 注意：不在服务器上安装任何常驻组件；原始环境变量仅在本地解析时提取主机名与端口，敏感值立即丢弃。
pub fn probe_script() -> String {
    r#"set -u
IDS=$(docker ps -aq 2>/dev/null || true)
[ -z "$IDS" ] && exit 0
echo "@@CT"
docker inspect --format '{{.Name}}{{"\t"}}{{.RestartCount}}{{"\t"}}{{.State.OOMKilled}}{{"\t"}}{{if .State.Health}}{{.State.Health.Status}}{{end}}{{"\t"}}{{.State.Pid}}{{"\t"}}{{range $k,$v := .NetworkSettings.Networks}}{{$k}}={{$v.IPAddress}}|{{range $a := $v.Aliases}}{{$a}},{{end}};{{end}}{{"\t"}}{{range .Mounts}}{{.Type}}|{{if .Name}}{{.Name}}{{else}}{{.Source}}{{end}}=>{{.Destination}};{{end}}{{"\t"}}{{range .Config.Env}}{{.}}{{"\x1e"}}{{end}}' $IDS 2>/dev/null || true
echo "@@TCP"
docker inspect --format '{{.Name}} {{.State.Pid}}' $IDS 2>/dev/null | while read -r n p; do
  n="${n#/}"
  [ -n "$p" ] && [ "$p" -gt 0 ] 2>/dev/null && [ -r "/proc/$p/net/tcp" ] || continue
  peers=$(awk 'NR>1 && $4=="01" { if (!seen[$3]++) printf "%s,", $3 }' "/proc/$p/net/tcp" 2>/dev/null || true)
  [ -n "$peers" ] && printf '%s\t%s\n' "$n" "$peers"
done
"#
    .to_string()
}

pub fn parse_probe(raw: &str) -> TopoProbe {
    let mut out = TopoProbe { by_name: HashMap::new(), loaded: true };
    let mut sec = "CT";
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line == "@@CT" {
            sec = "CT";
            continue;
        }
        if line == "@@TCP" {
            sec = "TCP";
            continue;
        }
        if sec == "TCP" {
            let Some((name, peers)) = line.split_once('\t') else { continue };
            let name = name.trim().trim_start_matches('/');
            if let Some(cp) = out.by_name.get_mut(name) {
                for tok in peers.split(',').filter(|s| !s.is_empty()) {
                    if let Some((ip, port)) = parse_proc_tcp_addr(tok) {
                        if !cp.tcp_peers.contains(&(ip.clone(), port)) {
                            cp.tcp_peers.push((ip, port));
                        }
                    }
                }
            }
            continue;
        }

        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let name = cols[0].trim().trim_start_matches('/').to_string();
        if name.is_empty() {
            continue;
        }
        let restarts = cols[1].trim().parse::<u32>().unwrap_or(0);
        let oom_killed = cols[2].trim().eq_ignore_ascii_case("true");
        let health = cols[3].trim().to_string();
        // cols[4] 是 Pid

        let mut networks = Vec::new();
        let mut ips = Vec::new();
        let mut aliases = Vec::new();
        for seg in cols[5].split(';').filter(|s| !s.is_empty()) {
            let (net, rest) = seg.split_once('=').unwrap_or((seg, ""));
            let net = net.trim();
            if !net.is_empty() && !networks.iter().any(|x| x == net) {
                networks.push(net.to_string());
            }
            let (ip, al) = rest.split_once('|').unwrap_or(("", rest));
            let ip = ip.trim();
            if !ip.is_empty() && !ips.iter().any(|x| x == ip) {
                ips.push(ip.to_string());
            }
            for a in al.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !aliases.iter().any(|x| x == a) {
                    aliases.push(a.to_string());
                }
            }
        }

        let mut mounts = Vec::new();
        for seg in cols[6].split(';').filter(|s| !s.is_empty()) {
            if let Some((left, dst)) = seg.split_once("=>") {
                let (mtype, src) = left.split_once('|').unwrap_or(("bind", left));
                let mtype = mtype.trim();
                let src = src.trim();
                let dst = dst.trim();
                if !dst.is_empty() {
                    mounts.push((mtype.to_string(), src.to_string(), dst.to_string()));
                }
            }
        }

        let mut env_hosts = Vec::new();
        let mut env_ports = Vec::new();
        if let Some(env_col) = cols.get(7) {
            for kv in env_col.split('\x1e').filter(|s| !s.is_empty()) {
                let Some((k, v)) = kv.split_once('=') else { continue };
                let k = k.trim();
                if k.is_empty() || is_sensitive_env_key(k) {
                    continue;
                }
                let tokens = extract_host_tokens(v);
                if !tokens.is_empty() {
                    env_hosts.push((k.to_string(), tokens));
                }
                for p in extract_env_ports(k, v) {
                    if !env_ports.iter().any(|(ek, ep)| ek == k && *ep == p) {
                        env_ports.push((k.to_string(), p));
                    }
                }
            }
        }

        out.by_name.insert(
            name.clone(),
            ContainerProbe { name, networks, ips, aliases, mounts, restarts, oom_killed, health, env_hosts, env_ports, tcp_peers: Vec::new() },
        );
    }
    out
}

/// 解析 `/proc/<pid>/net/tcp` 的十六进制 `AABBCCDD:PPPP`（小端 IPv4 + 十六进制端口）
pub fn parse_proc_tcp_addr(s: &str) -> Option<(String, u16)> {
    let (ip_hex, port_hex) = s.trim().split_once(':')?;
    if ip_hex.len() != 8 {
        return None;
    }
    let b0 = u8::from_str_radix(&ip_hex[6..8], 16).ok()?;
    let b1 = u8::from_str_radix(&ip_hex[4..6], 16).ok()?;
    let b2 = u8::from_str_radix(&ip_hex[2..4], 16).ok()?;
    let b3 = u8::from_str_radix(&ip_hex[0..2], 16).ok()?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    if port == 0 {
        return None;
    }
    Some((format!("{b0}.{b1}.{b2}.{b3}"), port))
}

fn extract_env_ports(key: &str, val: &str) -> Vec<u16> {
    let mut ports = BTreeSet::new();
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Vec::new();
    }
    let uk = key.to_ascii_uppercase();
    // 1) 明确的 *_PORT 变量（排除容器自身监听的 SERVER_PORT / APP_PORT / PORT）
    if uk.ends_with("_PORT")
        && !matches!(uk.as_str(), "PORT" | "APP_PORT" | "SERVER_PORT" | "HTTP_PORT" | "LISTEN_PORT" | "WEB_PORT")
    {
        if let Ok(p) = trimmed.parse::<u16>() {
            if p >= 1024 {
                ports.insert(p);
            }
        }
    }
    // 2) URL / host:port 中指向本机/网关/内网的端口（如 127.0.0.1:3306、172.17.0.1:6379、host.docker.internal:5432）
    let mut rest = trimmed;
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let auth_end = after.find(|c: char| matches!(c, '/' | '?' | '#' | ',' | ';' | ' ' | '\t')).unwrap_or(after.len());
        let auth = &after[..auth_end];
        let host_port = auth.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(auth);
        if let Some((h, p_str)) = host_port.rsplit_once(':') {
            if is_local_or_private_host(h) {
                if let Ok(p) = p_str.parse::<u16>() {
                    if p >= 1024 {
                        ports.insert(p);
                    }
                }
            }
        }
        rest = &after[auth_end..];
    }
    ports.into_iter().collect()
}

fn is_local_or_private_host(h: &str) -> bool {
    let l = h.trim().to_ascii_lowercase();
    matches!(l.as_str(), "localhost" | "127.0.0.1" | "host.docker.internal" | "gateway.docker.internal")
        || l.starts_with("172.")
        || l.starts_with("10.")
        || l.starts_with("192.168.")
}

fn is_sensitive_env_key(k: &str) -> bool {
    let u = k.to_ascii_uppercase();
    // 允许 *_URL / *_URI / *_DSN / *_HOST / *_ADDR（只从中抽主机名，不保留账密）；屏蔽纯密钥/密码字段
    if u.ends_with("_URL") || u.ends_with("_URI") || u.ends_with("_DSN") || u.ends_with("_HOST") || u.ends_with("_HOSTS") || u.ends_with("_ADDR") || u.ends_with("_ENDPOINT") {
        return false;
    }
    ["PASSWORD", "PASSWD", "SECRET", "TOKEN", "PRIVATE", "API_KEY", "APIKEY", "CERT", "CREDENTIAL"]
        .iter()
        .any(|pat| u.contains(pat))
}

/// 从环境变量值中提取可能的服务/容器主机名 token（例如 `redis://:pass@redis:6379/0` → `["redis"]`）。
/// 永不保留账密或路径片段。
pub fn extract_host_tokens(val: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Vec::new();
    }

    // 1. 识别 URL / DSN 中的 authority host（scheme://[user:pass@]host[:port][/path]）
    let mut rest = trimmed;
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let auth_end = after.find(|c: char| matches!(c, '/' | '?' | '#' | ',' | ';' | ' ' | '\t')).unwrap_or(after.len());
        let auth = &after[..auth_end];
        let host_port = auth.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(auth);
        let host = host_port.trim_start_matches('[').split(':').next().unwrap_or("").trim_end_matches(']');
        push_valid_host(host, &mut found);
        rest = &after[auth_end..];
    }

    // 2. 识别纯主机名或 host:port（如 `postgres`、`redis:6379`、`api:8080,worker:9000`）
    if !trimmed.contains("://") && !trimmed.contains('/') {
        for part in trimmed.split([',', ';', ' ']).map(str::trim) {
            if part.is_empty() {
                continue;
            }
            let host = part.split(':').next().unwrap_or("").trim();
            push_valid_host(host, &mut found);
        }
    }

    found.into_iter().collect()
}

fn push_valid_host(raw: &str, out: &mut BTreeSet<String>) {
    let h = raw.trim().to_ascii_lowercase();
    if h.len() < 2 || h.len() > 80 {
        return;
    }
    // 排除 IP、localhost、常见噪音词与公网域名（含两段以上且非 .local / .internal）
    if matches!(h.as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "true" | "false" | "production" | "development" | "utf8" | "utf8mb4" | "info" | "warn" | "debug" | "error") {
        return;
    }
    if h.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return;
    }
    if !h.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.') {
        return;
    }
    // 外网域名（含点且不是内部后缀）不作为本机容器名匹配
    if h.contains('.') && !(h.ends_with(".local") || h.ends_with(".internal") || h.ends_with(".otter")) {
        return;
    }
    let head = h.split('.').next().unwrap_or(&h);
    if head.len() >= 2 {
        out.insert(head.to_string());
    }
}

// ---- 角色分类与图构建 -----------------------------------------------------------

fn is_data_image(image: &str) -> Option<&'static str> {
    let base = image.rsplit('/').next().unwrap_or(image).split(':').next().unwrap_or(image).to_ascii_lowercase();
    let table: &[(&str, &str)] = &[
        ("postgres", "PostgreSQL"),
        ("postgis", "PostgreSQL"),
        ("timescaledb", "TimescaleDB"),
        ("mysql", "MySQL"),
        ("mariadb", "MariaDB"),
        ("redis", "Redis"),
        ("valkey", "Valkey"),
        ("dragonfly", "Dragonfly"),
        ("memcached", "Memcached"),
        ("mongo", "MongoDB"),
        ("clickhouse", "ClickHouse"),
        ("elasticsearch", "Elasticsearch"),
        ("opensearch", "OpenSearch"),
        ("meilisearch", "Meilisearch"),
        ("typesense", "Typesense"),
        ("minio", "MinIO"),
        ("rabbitmq", "RabbitMQ"),
        ("kafka", "Kafka"),
        ("redpanda", "Redpanda"),
        ("nats", "NATS"),
        ("etcd", "etcd"),
        ("influxdb", "InfluxDB"),
        ("qdrant", "Qdrant"),
        ("milvus", "Milvus"),
        ("neo4j", "Neo4j"),
    ];
    for (pat, label) in table {
        if base == *pat || base.starts_with(&format!("{pat}-")) || base.starts_with(&format!("{pat}_")) || base.contains(pat) {
            return Some(label);
        }
    }
    None
}

fn is_infra_container(c: &Container) -> bool {
    let n = c.name.to_ascii_lowercase();
    n == "otter-openresty" || n == "otter-acme" || n.starts_with("otter-helper")
}

fn is_worker_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    ["worker", "queue", "cron", "celery", "scheduler", "consumer", "job", "sync", "bot", "beat", "poller"]
        .iter()
        .any(|k| l.contains(k))
}

fn short_image(img: &str) -> String {
    let no_digest = img.split('@').next().unwrap_or(img);
    no_digest.rsplit('/').next().unwrap_or(no_digest).to_string()
}

fn is_custom_network(net: &str) -> bool {
    !matches!(net, "" | "bridge" | "host" | "none" | "otter-edge" | "ingress")
}

/// 综合 Docker 快照、Otter 单机应用、OpenResty 网站与深度探针构建服务器因果拓扑图。
pub fn build_graph(
    snap: &Snapshot,
    apps: &AppsSnapshot,
    web: Option<&WebState>,
    probe: &TopoProbe,
    filter: TopoFilter,
    show_infra: bool,
) -> TopoGraph {
    // 1. 整理 OpenResty 网站反代目标：container_name/port -> Vec<(domain, path)>
    let mut web_by_port: HashMap<u16, Vec<(String, String)>> = HashMap::new();
    let mut web_by_host: HashMap<String, Vec<(String, String)>> = HashMap::new();
    // 同一站点下多 location 路径映射（如 `/` -> 前端，`/api` -> 后端），用于建立显式反代依赖
    let mut site_routes: Vec<Vec<(String, Option<u16>, Option<String>)>> = Vec::new();
    if let Some(ws) = web {
        for entry in &ws.sites {
            if !entry.enabled {
                continue;
            }
            if let Some(spec) = &entry.spec {
                let domains = spec.domains();
                let primary = domains.first().cloned().unwrap_or_else(|| spec.name.clone());
                if let SiteKind::Proxy { ref locations, ref upstreams } = spec.kind {
                    let mut cur_routes = Vec::new();
                    for loc in locations {
                        match &loc.backend {
                            Backend::Url(u) if !u.trim().is_empty() => {
                                let (p, h) = record_upstream_target(&primary, &loc.path, u, &mut web_by_port, &mut web_by_host);
                                cur_routes.push((loc.path.clone(), p, h));
                            }
                            Backend::Group { name, .. } => {
                                if let Some(up) = upstreams.iter().find(|u| &u.name == name) {
                                    for srv in &up.servers {
                                        let (p, h) = record_upstream_target(&primary, &loc.path, &srv.addr, &mut web_by_port, &mut web_by_host);
                                        cur_routes.push((loc.path.clone(), p, h));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if cur_routes.len() >= 2 {
                        site_routes.push(cur_routes);
                    }
                }
            } else if !entry.text.is_empty() {
                // 兼容手工编辑/外部导入的无 spec 站点原文：抽取 server_name 与 proxy_pass
                let mut primary = String::new();
                let mut cur_routes = Vec::new();
                let mut cur_loc = "/".to_string();
                for raw_line in entry.text.lines() {
                    let line = raw_line.split('#').next().unwrap_or("").trim();
                    if let Some(rest) = line.strip_prefix("server_name") {
                        let first = rest.trim_end_matches(';').split_whitespace().find(|s| !s.is_empty() && *s != "_");
                        if let Some(d) = first {
                            if primary.is_empty() {
                                primary = d.to_string();
                            }
                        }
                    } else if let Some(rest) = line.strip_prefix("location") {
                        let tokens: Vec<&str> = rest.trim_end_matches('{').split_whitespace().collect();
                        if let Some(p) = tokens.last() {
                            cur_loc = (*p).to_string();
                        }
                    } else if let Some(rest) = line.strip_prefix("proxy_pass") {
                        let target = rest.trim().trim_end_matches(';').trim();
                        if !target.is_empty() && !target.starts_with('$') {
                            let dom = if primary.is_empty() { entry.file.trim_end_matches(".conf").to_string() } else { primary.clone() };
                            let (p, h) = record_upstream_target(&dom, &cur_loc, target, &mut web_by_port, &mut web_by_host);
                            cur_routes.push((cur_loc.clone(), p, h));
                        }
                    }
                }
                if cur_routes.len() >= 2 {
                    site_routes.push(cur_routes);
                }
            }
        }
        for ext_ng in &ws.ext {
            for ext in &ext_ng.sites {
                if ext.kind == "反向代理" && !ext.target.trim().is_empty() {
                    if let Some(primary) = ext.names.first() {
                        record_upstream_target(primary, "/", &ext.target, &mut web_by_port, &mut web_by_host);
                    }
                }
            }
        }
    }

    // 2. 索引体积（Volume size lookup）
    let vol_sizes: HashMap<&str, &str> = snap
        .volumes
        .iter()
        .filter_map(|v| v.size.as_deref().map(|sz| (v.name.as_str(), sz)))
        .collect();

    // 3. 检测数据库容器集合（包含引擎名与版本）
    let db_map: HashMap<String, String> = dbinst::detect(&snap.containers)
        .into_iter()
        .map(|d| {
            let eng = match d.kind {
                dbinst::DbKind::Postgres => "PostgreSQL",
                dbinst::DbKind::Mysql => "MySQL",
                dbinst::DbKind::Mariadb => "MariaDB",
                dbinst::DbKind::Redis => "Redis",
            };
            let label = if d.version.is_empty() { eng.to_string() } else { format!("{eng} {}", d.version) };
            (d.container.name, label)
        })
        .collect();

    // 4. 先收录全部 Otter 单机应用服务（即使副本暂为 0 也能看到卡片！）
    let mut nodes: Vec<TopoNode> = Vec::new();
    let mut claimed_containers: HashSet<String> = HashSet::new();
    // 用于反查：alias/name -> node_id，IP -> node_id，host_port -> node_id
    let mut host_to_node: HashMap<String, String> = HashMap::new();
    let mut ip_to_node: HashMap<String, String> = HashMap::new();
    let mut port_to_node: HashMap<u16, String> = HashMap::new();
    // 应用级额外信息，用于后续边推断
    let mut app_service_meta: HashMap<String, (String, AppService)> = HashMap::new();

    for rec in &apps.apps {
        let Some(app) = &rec.spec else { continue };
        for svc in &app.services {
            let nid = format!("app:{}:{}", app.id, svc.name);
            let prefix = format!("otter-app-{}-{}-", app.id, svc.name);
            let alias = format!("otter-app-{}-{}", app.id, svc.name);

            let mut reps: Vec<TopoReplica> = Vec::new();
            let mut nets: BTreeSet<String> = BTreeSet::new();
            let mut vols: BTreeMap<String, TopoVolume> = BTreeMap::new();
            let mut host_ports: BTreeSet<String> = BTreeSet::new();

            nets.insert(format!("otter-app-{}", app.id));
            if !svc.domains.is_empty() {
                nets.insert(crate::srvdata::EDGE_NET.to_string());
            }
            for en in &svc.extra_networks {
                if !en.trim().is_empty() {
                    nets.insert(en.trim().to_string());
                }
            }
            if svc.host_port > 0 {
                host_ports.insert(format!(":{} → {}", svc.host_port, svc.container_port));
                port_to_node.insert(svc.host_port, nid.clone());
            }
            for m in &svc.mounts {
                let key = if m.source.is_empty() { m.target.clone() } else { m.source.clone() };
                vols.entry(key.clone()).or_insert_with(|| TopoVolume {
                    name: short_mount_label(&key),
                    target: m.target.clone(),
                    size: vol_sizes.get(m.source.as_str()).map(|s| (*s).to_string()),
                });
            }

            // 匹配运行中的容器副本
            for ct in &snap.containers {
                let matched = ct.name.starts_with(&prefix)
                    || (ct.app.as_deref() == Some(app.id.as_str()) && ct.service.as_deref() == Some(svc.name.as_str()));
                if !matched {
                    continue;
                }
                claimed_containers.insert(ct.name.clone());
                let p = probe.by_name.get(&ct.name);
                let st = snap.stats.get(&ct.id);
                if let Some(pr) = p {
                    for n in &pr.networks {
                        nets.insert(n.clone());
                    }
                    for ip in &pr.ips {
                        ip_to_node.insert(ip.clone(), nid.clone());
                    }
                    for a in &pr.aliases {
                        host_to_node.insert(a.to_ascii_lowercase(), nid.clone());
                    }
                }
                host_to_node.insert(ct.name.to_ascii_lowercase(), nid.clone());
                reps.push(TopoReplica {
                    id: ct.id.clone(),
                    name: ct.name.clone(),
                    state: ct.state.clone(),
                    status: ct.status.clone(),
                    restarts: p.map(|x| x.restarts).unwrap_or(0),
                    oom_killed: p.is_some_and(|x| x.oom_killed),
                    health: p.map(|x| x.health.clone()).unwrap_or_else(|| status_health_hint(&ct.status)),
                    cpu: st.map(|x| x.cpu),
                    mem: st.map(|x| x.mem),
                });
            }

            let desired = svc.replicas as usize;
            let ready = reps.iter().filter(|r| r.running() && r.health != "unhealthy").count();
            let (health, status_word, issue) = summarize_replicas(&reps, desired);

            let domains: Vec<String> = svc.domains.iter().map(|d| d.host.clone()).collect();
            let subtitle = domains
                .first()
                .cloned()
                .or_else(|| host_ports.iter().next().cloned())
                .unwrap_or_else(|| short_image(&svc.image));

            let lane = if is_data_image(&svc.image).is_some() {
                TopoLane::Data
            } else if !domains.is_empty() || svc.host_port > 0 {
                TopoLane::Web
            } else if svc.container_port == 0 || is_worker_name(&svc.name) {
                TopoLane::Worker
            } else {
                TopoLane::Internal
            };

            let display_name = if app.services.len() == 1 {
                app.name.clone()
            } else {
                format!("{} / {}", app.name, svc.name)
            };

            host_to_node.insert(alias.to_ascii_lowercase(), nid.clone());
            host_to_node.insert(svc.name.to_ascii_lowercase(), nid.clone());
            app_service_meta.insert(nid.clone(), (app.id.clone(), svc.clone()));

            nodes.push(TopoNode {
                id: nid,
                name: display_name,
                subtitle,
                group_label: Some(app.name.clone()),
                lane,
                kind: TopoKind::AppService { app_id: app.id.clone(), svc_name: svc.name.clone() },
                health,
                status_word,
                issue,
                ready,
                desired,
                image: svc.image.clone(),
                domains,
                host_ports: host_ports.into_iter().collect(),
                networks: nets.into_iter().collect(),
                volumes: vols.into_values().take(3).collect(),
                replicas: reps,
                is_infra: false,
            });
        }
    }

    // 5. 归组剩余容器：按 Compose (project, service) 聚合，其余为独立容器
    let mut compose_groups: BTreeMap<(String, String), Vec<&Container>> = BTreeMap::new();
    let mut standalone: Vec<&Container> = Vec::new();

    for ct in &snap.containers {
        if claimed_containers.contains(&ct.name) {
            continue;
        }
        if let (Some(proj), Some(svc)) = (&ct.project, &ct.service) {
            if !proj.is_empty() && !svc.is_empty() {
                compose_groups.entry((proj.clone(), svc.clone())).or_default().push(ct);
                continue;
            }
        }
        standalone.push(ct);
    }

    // 5a. Compose 服务节点（数据库容器自动识别为 Database，通用服务名 `db`/`app` 自动展示项目/容器名）
    for ((proj, svc), cts) in compose_groups {
        let nid = format!("compose:{proj}:{svc}");
        let db_engine = cts
            .iter()
            .find_map(|ct| db_map.get(&ct.name).cloned().or_else(|| is_data_image(&ct.image).map(str::to_string)));
        let kind = match db_engine {
            Some(engine) => TopoKind::Database { engine },
            None => TopoKind::ComposeService { project: proj.clone(), service: svc.clone() },
        };
        let display_name = pretty_compose_name(&proj, &svc, &cts);
        let node = build_container_group_node(
            &nid,
            &display_name,
            Some(proj.clone()),
            kind,
            &cts,
            snap,
            probe,
            &vol_sizes,
            &db_map,
            &web_by_port,
            &web_by_host,
            &mut host_to_node,
            &mut ip_to_node,
            &mut port_to_node,
        );
        if !is_generic_service_name(&svc) {
            host_to_node.insert(svc.to_ascii_lowercase(), nid.clone());
        }
        host_to_node.insert(proj.to_ascii_lowercase(), nid.clone());
        nodes.push(node);
    }

    // 5b. 独立容器节点
    for ct in standalone {
        let nid = format!("ct:{}", ct.name);
        let kind = if let Some(engine) = db_map.get(&ct.name).cloned().or_else(|| is_data_image(&ct.image).map(str::to_string)) {
            TopoKind::Database { engine }
        } else {
            TopoKind::Standalone
        };
        let node = build_container_group_node(
            &nid,
            &ct.name,
            ct.app.clone(),
            kind,
            &[ct],
            snap,
            probe,
            &vol_sizes,
            &db_map,
            &web_by_port,
            &web_by_host,
            &mut host_to_node,
            &mut ip_to_node,
            &mut port_to_node,
        );
        nodes.push(node);
    }

    // 6. 过滤基础设施容器（默认隐藏健康的基础设施，例如 otter-openresty；若异常则始终显示以便发现根因）
    let mut hidden_infra = 0usize;
    nodes.retain(|n| {
        if n.is_infra && !show_infra && n.health == TopoHealth::Ok {
            hidden_infra += 1;
            false
        } else {
            true
        }
    });

    // 7. 构建全部因果依赖边（先在未过滤全量节点上构建，确保关系准确）
    let node_by_id: HashMap<String, &TopoNode> = nodes.iter().map(|n| (n.id.clone(), n)).collect();
    let mut edge_map: BTreeMap<(String, String), (TopoEdgeKind, BTreeSet<String>)> = BTreeMap::new();
    let mut add_edge = |from: &str, to: &str, kind: TopoEdgeKind, reason: String, if_absent: bool| {
        if from == to || !node_by_id.contains_key(from) || !node_by_id.contains_key(to) {
            return;
        }
        let key = (from.to_string(), to.to_string());
        if if_absent && edge_map.contains_key(&key) {
            return;
        }
        let entry = edge_map.entry(key).or_insert_with(|| (kind, BTreeSet::new()));
        // Declared 优先级高于 Inferred
        if kind == TopoEdgeKind::Declared {
            entry.0 = TopoEdgeKind::Declared;
        }
        entry.1.insert(reason);
    };

    // 7a. Otter App 反向代理规则指向的显式服务 / 容器（Declared）
    for (nid, (app_id, svc)) in &app_service_meta {
        for dom in &svc.domains {
            for r in &dom.routes {
                if !r.target_service.is_empty() && r.target_service != svc.name {
                    let target_id = format!("app:{app_id}:{}", r.target_service);
                    add_edge(nid, &target_id, TopoEdgeKind::Declared, format!("反代路由 {}", r.path), false);
                } else if !r.target_url.is_empty() {
                    for tok in extract_host_tokens(&r.target_url) {
                        if let Some(tid) = host_to_node.get(&tok) {
                            add_edge(nid, tid, TopoEdgeKind::Declared, format!("反代路由 {} → {tok}", r.path), false);
                        }
                    }
                }
            }
        }
        // App 环境变量主机引用（Inferred）
        for e in &svc.env {
            if is_sensitive_env_key(&e.key) {
                continue;
            }
            for tok in extract_host_tokens(&e.value) {
                if let Some(tid) = host_to_node.get(&tok) {
                    add_edge(nid, tid, TopoEdgeKind::Inferred, format!("环境变量 {} → {tok}", e.key), false);
                }
            }
        }
        // App 显式 extra_networks 连接到同网络中的下游 Data/Internal 节点（Declared）
        for en in &svc.extra_networks {
            if !is_custom_network(en) {
                continue;
            }
            for other in &nodes {
                if other.id == *nid || !other.networks.iter().any(|x| x == en) {
                    continue;
                }
                if other.lane > node_by_id[nid].lane || other.lane == TopoLane::Data {
                    add_edge(nid, &other.id, TopoEdgeKind::Declared, format!("附加网络 {en}"), false);
                }
            }
        }
    }

    // 7b. 容器深度探针：实时活跃 TCP 连接（Declared）+ 环境变量主机/端口引用（Inferred）
    for n in &nodes {
        for rep in &n.replicas {
            let Some(pr) = probe.by_name.get(&rep.name) else { continue };
            // 活跃 ESTABLISHED TCP 连接
            for (peer_ip, peer_port) in &pr.tcp_peers {
                if let Some(tid) = ip_to_node.get(peer_ip) {
                    add_edge(&n.id, tid, TopoEdgeKind::Declared, format!("实时连接 :{peer_port}"), false);
                } else if is_local_or_private_host(peer_ip) {
                    if let Some(tid) = port_to_node.get(peer_port) {
                        add_edge(&n.id, tid, TopoEdgeKind::Declared, format!("实时连接 :{peer_port}"), false);
                    }
                }
            }
            // 环境变量主机引用
            for (var, tokens) in &pr.env_hosts {
                for tok in tokens {
                    if let Some(tid) = host_to_node.get(tok) {
                        add_edge(&n.id, tid, TopoEdgeKind::Inferred, format!("环境变量 {var} → {tok}"), false);
                    }
                }
            }
            // 环境变量本机/宿主机端口引用（如 127.0.0.1:3306、REDIS_PORT=6379）
            for (var, port) in &pr.env_ports {
                if let Some(tid) = port_to_node.get(port) {
                    if let Some(target) = node_by_id.get(tid) {
                        if target.lane >= n.lane || target.lane == TopoLane::Data {
                            add_edge(&n.id, tid, TopoEdgeKind::Inferred, format!("环境变量 {var} → :{port}"), false);
                        }
                    }
                }
            }
        }
    }

    // 7b2. 同一 OpenResty 站点下的多路径分发关系（例如 `/` -> 前端，`/api` -> 后端）
    for routes in &site_routes {
        let resolve = |port: Option<u16>, host: &Option<String>| -> Option<&String> {
            host.as_ref()
                .and_then(|h| host_to_node.get(h))
                .or_else(|| port.and_then(|p| port_to_node.get(&p)))
        };
        let root_id = routes
            .iter()
            .find(|(path, _, _)| path == "/")
            .and_then(|(_, p, h)| resolve(*p, h));
        if let Some(rid) = root_id {
            for (path, p, h) in routes {
                if path == "/" {
                    continue;
                }
                if let Some(tid) = resolve(*p, h) {
                    add_edge(rid, tid, TopoEdgeKind::Declared, format!("同站反代路由 {path}"), false);
                }
            }
        }
    }

    // 7c. 同应用 / 同 Compose 项目分层连接（Declared）
    let mut by_group: HashMap<String, Vec<&TopoNode>> = HashMap::new();
    for n in &nodes {
        match &n.kind {
            TopoKind::AppService { app_id, .. } => by_group.entry(format!("app:{app_id}")).or_default().push(n),
            TopoKind::ComposeService { project, .. } => by_group.entry(format!("compose:{project}")).or_default().push(n),
            _ => {}
        }
    }
    for (gk, members) in by_group {
        if members.len() < 2 {
            continue;
        }
        let label = if gk.starts_with("app:") { "同应用内网" } else { "Compose 同栈网络" };
        for a in &members {
            for b in &members {
                if a.id == b.id || a.lane >= b.lane {
                    continue;
                }
                // 避免如果已经有更具体的边则重复添加泛化边；只连接相邻泳道或直连 Data
                let has_mid = members.iter().any(|m| m.lane > a.lane && m.lane < b.lane);
                if !has_mid || b.lane == TopoLane::Data {
                    add_edge(&a.id, &b.id, TopoEdgeKind::Declared, label.to_string(), true);
                }
            }
        }
    }

    // 7d. 共享自定义 Docker 桥接网络（跨泳道推断，Inferred）
    let mut by_net: HashMap<&str, Vec<&TopoNode>> = HashMap::new();
    for n in &nodes {
        for net in &n.networks {
            if is_custom_network(net) {
                by_net.entry(net.as_str()).or_default().push(n);
            }
        }
    }
    for (net, members) in by_net {
        // 如果某个共享网络里挂了超过 12 个容器，跳过避免网状噪点
        if members.len() < 2 || members.len() > 12 {
            continue;
        }
        for a in &members {
            for b in &members {
                if a.id == b.id || a.lane >= b.lane {
                    continue;
                }
                if b.lane == TopoLane::Data || a.lane == TopoLane::Web {
                    add_edge(&a.id, &b.id, TopoEdgeKind::Inferred, format!("共享网络 {net}"), true);
                }
            }
        }
    }

    let mut edges: Vec<TopoEdge> = edge_map
        .into_iter()
        .enumerate()
        .map(|(i, ((from, to), (kind, reasons)))| TopoEdge {
            id: format!("e:{i}:{from}->{to}"),
            from,
            to,
            kind,
            evidence: reasons.into_iter().take(2).collect::<Vec<_>>().join(" · "),
        })
        .collect();

    // 8. 应用视图筛选（保留异常节点的直接上下游上下文）
    match filter {
        TopoFilter::All => {}
        TopoFilter::AppsOnly => {
            let app_ids: HashSet<String> = nodes
                .iter()
                .filter(|n| matches!(n.kind, TopoKind::AppService { .. }))
                .map(|n| n.id.clone())
                .collect();
            let mut keep = app_ids.clone();
            for e in &edges {
                if app_ids.contains(&e.from) {
                    keep.insert(e.to.clone());
                }
                if app_ids.contains(&e.to) {
                    keep.insert(e.from.clone());
                }
            }
            nodes.retain(|n| keep.contains(&n.id));
        }
        TopoFilter::IssuesOnly => {
            let bad: HashSet<String> = nodes
                .iter()
                .filter(|n| n.health != TopoHealth::Ok)
                .map(|n| n.id.clone())
                .collect();
            let mut keep = bad.clone();
            for e in &edges {
                if bad.contains(&e.from) {
                    keep.insert(e.to.clone());
                }
                if bad.contains(&e.to) {
                    keep.insert(e.from.clone());
                }
            }
            nodes.retain(|n| keep.contains(&n.id));
        }
    }

    let valid_ids: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    edges.retain(|e| valid_ids.contains(e.from.as_str()) && valid_ids.contains(e.to.as_str()));

    TopoGraph { nodes, edges, hidden_infra }
}

#[allow(clippy::too_many_arguments)]
fn build_container_group_node(
    nid: &str,
    name: &str,
    group_label: Option<String>,
    kind: TopoKind,
    cts: &[&Container],
    snap: &Snapshot,
    probe: &TopoProbe,
    vol_sizes: &HashMap<&str, &str>,
    db_map: &HashMap<String, String>,
    web_by_port: &HashMap<u16, Vec<(String, String)>>,
    web_by_host: &HashMap<String, Vec<(String, String)>>,
    host_to_node: &mut HashMap<String, String>,
    ip_to_node: &mut HashMap<String, String>,
    port_to_node: &mut HashMap<u16, String>,
) -> TopoNode {
    let mut reps = Vec::new();
    let mut nets = BTreeSet::new();
    let mut vols: BTreeMap<String, TopoVolume> = BTreeMap::new();
    let mut domains = BTreeSet::new();
    let mut host_ports = BTreeSet::new();
    let mut first_host_port: Option<u16> = None;
    let mut any_public_port = false;
    let mut any_port = false;
    let mut is_db = matches!(kind, TopoKind::Database { .. });
    let mut is_infra = false;
    let image = cts.first().map(|c| c.image.clone()).unwrap_or_default();

    for ct in cts {
        if is_infra_container(ct) {
            is_infra = true;
        }
        if db_map.contains_key(&ct.name) || is_data_image(&ct.image).is_some() {
            is_db = true;
        }
        host_to_node.insert(ct.name.to_ascii_lowercase(), nid.to_string());
        if let Some(hits) = web_by_host.get(&ct.name.to_ascii_lowercase()) {
            for (d, _) in hits {
                domains.insert(d.clone());
            }
        }
        if !ct.ports.is_empty() {
            any_port = true;
        }
        for pubp in &ct.publish {
            any_port = true;
            if pubp.wildcard() {
                any_public_port = true;
            }
            host_ports.insert(format!(":{} → {}", pubp.host, pubp.container));
            if let Ok(hp) = pubp.host.parse::<u16>() {
                if first_host_port.is_none() {
                    first_host_port = Some(hp);
                }
                port_to_node.insert(hp, nid.to_string());
                if let Some(hits) = web_by_port.get(&hp) {
                    for (d, _) in hits {
                        domains.insert(d.clone());
                    }
                }
            }
        }
        let p = probe.by_name.get(&ct.name);
        if let Some(pr) = p {
            for n in &pr.networks {
                nets.insert(n.clone());
            }
            for ip in &pr.ips {
                ip_to_node.insert(ip.clone(), nid.to_string());
            }
            for a in &pr.aliases {
                host_to_node.insert(a.to_ascii_lowercase(), nid.to_string());
                if let Some(hits) = web_by_host.get(&a.to_ascii_lowercase()) {
                    for (d, _) in hits {
                        domains.insert(d.clone());
                    }
                }
            }
            for (mtype, src, dst) in &pr.mounts {
                if !is_meaningful_mount(mtype, src, dst) {
                    continue;
                }
                let key = if src.is_empty() { dst.clone() } else { src.clone() };
                let label = if mtype == "volume" {
                    short_mount_label(src)
                } else {
                    short_mount_label(dst)
                };
                vols.entry(dst.clone()).or_insert_with(|| TopoVolume {
                    name: label,
                    target: dst.clone(),
                    size: vol_sizes.get(src.as_str()).map(|s| (*s).to_string()),
                });
                let _ = key;
            }
        } else {
            // 仅收录非截断的命名卷（跳过 docker ps 自带 `...` 截断的宿主机路径）
            for m in &ct.mounts {
                if m.contains("...") || m.contains('…') || m.starts_with('/') {
                    continue;
                }
                vols.entry(m.clone()).or_insert_with(|| TopoVolume {
                    name: short_mount_label(m),
                    target: String::new(),
                    size: vol_sizes.get(m.as_str()).map(|s| (*s).to_string()),
                });
            }
        }
        let st = snap.stats.get(&ct.id);
        reps.push(TopoReplica {
            id: ct.id.clone(),
            name: ct.name.clone(),
            state: ct.state.clone(),
            status: ct.status.clone(),
            restarts: p.map(|x| x.restarts).unwrap_or(0),
            oom_killed: p.is_some_and(|x| x.oom_killed),
            health: p.map(|x| x.health.clone()).unwrap_or_else(|| status_health_hint(&ct.status)),
            cpu: st.map(|x| x.cpu),
            mem: st.map(|x| x.mem),
        });
    }

    let desired = reps.len();
    let ready = reps.iter().filter(|r| r.running() && r.health != "unhealthy").count();
    let (health, status_word, issue) = summarize_replicas(&reps, desired);

    let lane = if is_db {
        TopoLane::Data
    } else if !domains.is_empty() || any_public_port {
        TopoLane::Web
    } else if !any_port || is_worker_name(name) {
        TopoLane::Worker
    } else {
        TopoLane::Internal
    };

    let domains_vec: Vec<String> = domains.into_iter().collect();
    let host_ports_vec: Vec<String> = host_ports.into_iter().collect();
    let subtitle = if let TopoKind::Database { ref engine } = kind {
        match first_host_port {
            Some(p) => format!("{engine} · :{p}"),
            None => engine.clone(),
        }
    } else {
        domains_vec
            .first()
            .cloned()
            .or_else(|| host_ports_vec.first().cloned())
            .unwrap_or_else(|| short_image(&image))
    };

    TopoNode {
        id: nid.to_string(),
        name: name.to_string(),
        subtitle,
        group_label,
        lane,
        kind,
        health,
        status_word,
        issue,
        ready,
        desired,
        image,
        domains: domains_vec,
        host_ports: host_ports_vec,
        networks: nets.into_iter().collect(),
        volumes: vols.into_values().take(2).collect(),
        replicas: reps,
        is_infra,
    }
}

fn is_generic_service_name(svc: &str) -> bool {
    matches!(
        svc.to_ascii_lowercase().as_str(),
        "db" | "database" | "app" | "web" | "server" | "service" | "main" | "default"
    )
}

fn pretty_compose_name(proj: &str, svc: &str, cts: &[&Container]) -> String {
    if !is_generic_service_name(svc) {
        return svc.to_string();
    }
    if let Some(ct) = cts.first() {
        let cn = ct.name.trim_start_matches("otter-db-").trim_start_matches("otter-");
        if !cn.is_empty() && !is_generic_service_name(cn) {
            return cn.to_string();
        }
    }
    let clean_proj = proj.trim_start_matches("otter-db-").trim_start_matches("otter-");
    if !clean_proj.is_empty() {
        clean_proj.to_string()
    } else {
        svc.to_string()
    }
}

fn is_meaningful_mount(mtype: &str, src: &str, dst: &str) -> bool {
    if dst == "/etc/localtime" || dst == "/etc/timezone" || dst == "/var/run/docker.sock" || dst.starts_with("/proc") || dst.starts_with("/sys") {
        return false;
    }
    if mtype == "volume" {
        return true;
    }
    // 跳过配置文件单文件挂载（*.conf / *.yml / *.yaml / *.json / *.ini / *.cnf）
    let dl = dst.to_ascii_lowercase();
    if [".conf", ".cnf", ".yml", ".yaml", ".json", ".ini", ".toml", ".env", ".crt", ".key", ".pem"]
        .iter()
        .any(|ext| dl.ends_with(ext))
    {
        return false;
    }
    // 保留持久化数据目录（跳过普通只读代码/配置目录）
    if src.contains("/opt/otter/docker/") && !(dl.contains("data") || dl.contains("mysql") || dl.contains("postgres") || dl.contains("redis") || dl.contains("upload") || dl.contains("storage") || dl.contains("log")) {
        return false;
    }
    dl.starts_with("/var/lib/")
        || dl.contains("/data")
        || dl.contains("/upload")
        || dl.contains("/storage")
        || dl.contains("/files")
        || dl.contains("/bitnami")
        || dl == "/data"
}

fn record_upstream_target(
    domain: &str,
    path: &str,
    upstream: &str,
    by_port: &mut HashMap<u16, Vec<(String, String)>>,
    by_host: &mut HashMap<String, Vec<(String, String)>>,
) -> (Option<u16>, Option<String>) {
    let trimmed = upstream.trim().trim_start_matches("http://").trim_start_matches("https://");
    let host_port = trimmed.split('/').next().unwrap_or("");
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.trim(), p.parse::<u16>().ok()),
        None => (host_port.trim(), None),
    };
    if matches!(host, "127.0.0.1" | "localhost" | "host.docker.internal" | "0.0.0.0") {
        if let Some(p) = port {
            by_port.entry(p).or_default().push((domain.to_string(), path.to_string()));
            return (Some(p), None);
        }
    } else if !host.is_empty() {
        let h = host.to_ascii_lowercase();
        by_host.entry(h.clone()).or_default().push((domain.to_string(), path.to_string()));
        return (port, Some(h));
    }
    (None, None)
}

fn short_mount_label(src: &str) -> String {
    if src.contains('/') {
        src.rsplit('/').find(|s| !s.is_empty()).unwrap_or(src).to_string()
    } else if src.len() > 26 {
        format!("{}…", &src[..25])
    } else {
        src.to_string()
    }
}

fn status_health_hint(status: &str) -> String {
    if status.contains("(unhealthy)") {
        "unhealthy".into()
    } else if status.contains("(healthy)") {
        "healthy".into()
    } else if status.contains("(starting)") {
        "starting".into()
    } else {
        String::new()
    }
}

fn summarize_replicas(reps: &[TopoReplica], desired: usize) -> (TopoHealth, String, Option<String>) {
    if desired == 0 {
        return (TopoHealth::Stopped, "已缩容为 0".into(), None);
    }
    if reps.is_empty() {
        return (TopoHealth::Stopped, "未启动".into(), Some("无运行容器".into()));
    }
    let oom = reps.iter().any(|r| r.oom_killed);
    let unhealthy = reps.iter().any(|r| r.health == "unhealthy");
    let restarting = reps.iter().any(|r| r.state == "restarting");
    let max_restarts = reps.iter().map(|r| r.restarts).max().unwrap_or(0);
    let running = reps.iter().filter(|r| r.running()).count();

    if oom {
        return (TopoHealth::Fail, "OOM 异常".into(), Some("内存溢出 (OOMKilled)".into()));
    }
    if restarting {
        return (TopoHealth::Fail, "反复重启".into(), Some(format!("重启中 ({max_restarts} 次)")));
    }
    if unhealthy {
        return (TopoHealth::Fail, "不健康".into(), Some("健康检查失败".into()));
    }
    if running == 0 {
        let non_zero = reps.iter().any(|r| r.status.contains("Exited (") && !r.status.contains("Exited (0)"));
        if non_zero {
            return (TopoHealth::Fail, "异常退出".into(), Some("进程非 0 退出".into()));
        }
        return (TopoHealth::Stopped, "已停止".into(), None);
    }
    if running < desired {
        return (TopoHealth::Warn, "部分运行".into(), Some(format!("仅 {running}/{desired} 副本就绪")));
    }
    if max_restarts >= 5 {
        return (TopoHealth::Warn, "运行中".into(), Some(format!("历史重启 {max_restarts} 次")));
    }
    (TopoHealth::Ok, "运行中".into(), None)
}

// ---- Sugiyama 减交叉横向布局引擎 -----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

impl Pt {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathSeg {
    Line(Pt, Pt),
    Cubic(Pt, Pt, Pt, Pt),
}

#[derive(Clone, Debug)]
pub struct LaidNode {
    pub node: TopoNode,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug)]
pub struct LaidEdge {
    pub edge: TopoEdge,
    pub segs: Vec<PathSeg>,
    pub mid: Pt,
    pub end: Pt,
    /// 终点单位切线方向（用于绘制箭头）
    pub end_dir: (f32, f32),
}

#[derive(Clone, Debug)]
pub struct LaneFrame {
    pub lane: TopoLane,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub ready: usize,
    pub total: usize,
    pub health: TopoHealth,
}

#[derive(Clone, Debug, Default)]
pub struct TopoLayout {
    pub nodes: Vec<LaidNode>,
    pub edges: Vec<LaidEdge>,
    pub frames: Vec<LaneFrame>,
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

impl TopoLayout {
    pub fn width(&self) -> f32 {
        (self.max_x - self.min_x).max(1.0)
    }
    pub fn height(&self) -> f32 {
        (self.max_y - self.min_y).max(1.0)
    }
    pub fn fitted_zoom(&self, vw: f32, vh: f32) -> f32 {
        if self.nodes.is_empty() || vw <= 120.0 || vh <= 120.0 {
            return 1.0;
        }
        // 为左上角缩放控件(68px)与左下角图例(58px)留出充足安全边距
        let avail_w = (vw - 68.0 - 36.0).max(160.0);
        let avail_h = (vh - 28.0 - 58.0).max(160.0);
        let zx = avail_w / self.width();
        let zy = avail_h / self.height();
        zx.min(zy).clamp(0.45, 1.05)
    }

    /// 命中测试：在图坐标系中查找距 `(gx, gy)` 最近且在 `tol` 内的连线 ID
    pub fn hit_test_edge(&self, gx: f32, gy: f32, tol: f32) -> Option<String> {
        let mut best: Option<(f32, &str)> = None;
        for le in &self.edges {
            let d = dist_to_segs(Pt::new(gx, gy), &le.segs);
            if d <= tol && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, le.edge.id.as_str()));
            }
        }
        best.map(|(_, id)| id.to_string())
    }
}

fn is_real_id(id: &str) -> bool {
    !id.starts_with("dummy:")
}

fn spread_offset(list: &[String], id: &str) -> f32 {
    let idx = list.iter().position(|x| x == id).unwrap_or(0) as f32;
    let len = list.len() as f32;
    (idx - (len - 1.0) / 2.0) * 12.0
}

pub fn layout_graph(graph: &TopoGraph) -> TopoLayout {
    if graph.nodes.is_empty() {
        return TopoLayout::default();
    }

    // 1. 初始化每个节点的高度（主卡片 + 底部存储卷芯片）
    let mut node_map: HashMap<String, LaidNode> = HashMap::new();
    for n in &graph.nodes {
        let h = CARD_H + (n.volumes.len() as f32) * VOL_H;
        node_map.insert(n.id.clone(), LaidNode { node: n.clone(), x: 0.0, y: 0.0, w: CARD_W, h });
    }

    // 2. 按 4 条泳道分组（仅保留非空泳道），组内确定性排序
    struct LaneBucket {
        lane: TopoLane,
        ids: Vec<String>,
    }
    let mut lanes: Vec<LaneBucket> = Vec::new();
    for lane in TopoLane::ALL {
        let mut ids: Vec<String> = graph.nodes.iter().filter(|n| n.lane == lane).map(|n| n.id.clone()).collect();
        ids.sort();
        if !ids.is_empty() {
            lanes.push(LaneBucket { lane, ids });
        }
    }

    let mut lane_idx: HashMap<String, usize> = HashMap::new();
    for (li, b) in lanes.iter().enumerate() {
        for id in &b.ids {
            lane_idx.insert(id.clone(), li);
        }
    }

    // 3. 跨泳道边插入 Sugiyama dummy 占位点，使曲线沿行间隙平滑穿过
    let mut neighbours: HashMap<String, Vec<String>> = HashMap::new();
    let mut link = |a: &str, b: &str| {
        neighbours.entry(a.to_string()).or_default().push(b.to_string());
        neighbours.entry(b.to_string()).or_default().push(a.to_string());
    };
    let mut dummies: HashMap<String, Vec<String>> = HashMap::new();

    for edge in &graph.edges {
        let Some(&from_li) = lane_idx.get(&edge.from) else { continue };
        let Some(&to_li) = lane_idx.get(&edge.to) else { continue };
        if to_li <= from_li + 1 {
            link(&edge.from, &edge.to);
            continue;
        }
        let mut chain = Vec::new();
        for li in (from_li + 1)..to_li {
            let did = format!("dummy:{}:{li}", edge.id);
            lanes[li].ids.push(did.clone());
            lane_idx.insert(did.clone(), li);
            chain.push(did);
        }
        let mut prev = edge.from.as_str();
        for d in &chain {
            link(prev, d);
            prev = d.as_str();
        }
        link(prev, &edge.to);
        dummies.insert(edge.id.clone(), chain);
    }

    // 4. Sugiyama 双向重心法（4 轮：从左到右 + 从右到左）减少连线交叉
    for _round in 0..4 {
        for dir in [-1i32, 1i32] {
            let order: Vec<usize> = if dir == -1 { (0..lanes.len()).collect() } else { (0..lanes.len()).rev().collect() };
            for li in order {
                let mut pos: HashMap<String, f32> = HashMap::new();
                for l in &lanes {
                    let denom = l.ids.len().max(1) as f32;
                    for (i, id) in l.ids.iter().enumerate() {
                        pos.insert(id.clone(), (i as f32 + 0.5) / denom);
                    }
                }
                let mut scored: Vec<(f32, String)> = lanes[li]
                    .ids
                    .iter()
                    .map(|id| {
                        let ns: Vec<f32> = neighbours
                            .get(id)
                            .into_iter()
                            .flatten()
                            .filter(|n| {
                                let nl = *lane_idx.get(*n).unwrap_or(&li);
                                if dir == -1 { nl < li } else { nl > li }
                            })
                            .filter_map(|n| pos.get(n).copied())
                            .collect();
                        let s = if ns.is_empty() { *pos.get(id).unwrap_or(&0.0) } else { ns.iter().sum::<f32>() / ns.len() as f32 };
                        (s, id.clone())
                    })
                    .collect();
                scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                lanes[li].ids = scored.into_iter().map(|(_, id)| id).collect();
            }
        }
    }

    // 5. 计算每条泳道的行列网格尺寸，所有泳道按最高泳道垂直居中对齐
    let grid_info = |ids: &[String], nm: &HashMap<String, LaidNode>| -> (usize, Vec<f32>, f32) {
        let cards: Vec<&String> = ids.iter().filter(|id| is_real_id(id)).collect();
        let cols = cards.len().div_ceil(ROWS_PER_COL).clamp(1, MAX_COLS);
        let mut rows: Vec<f32> = Vec::new();
        for (i, id) in cards.iter().enumerate() {
            let r = i / cols;
            let h = nm.get(*id).map(|n| n.h).unwrap_or(CARD_H);
            if r >= rows.len() {
                rows.push(h);
            } else if h > rows[r] {
                rows[r] = h;
            }
        }
        let h_sum: f32 = rows.iter().sum();
        let gaps = if rows.len() > 1 { GAP_Y * (rows.len() - 1) as f32 } else { 0.0 };
        (cols, rows, h_sum + gaps)
    };

    let tallest = lanes.iter().map(|l| grid_info(&l.ids, &node_map).2).fold(0.0f32, f32::max);

    #[derive(Clone, Copy)]
    struct PassGap {
        y: f32,
        left: f32,
        right: f32,
    }
    let mut passes: HashMap<String, PassGap> = HashMap::new();
    let mut frames: Vec<LaneFrame> = Vec::new();
    let mut cursor_x = 0.0f32;

    for l in &lanes {
        let (cols, rows, height) = grid_info(&l.ids, &node_map);
        let width = (cols as f32) * CARD_W + ((cols.saturating_sub(1)) as f32) * GAP_COL;
        let top0 = (tallest - height) / 2.0;
        let mut row_top: Vec<f32> = Vec::with_capacity(rows.len());
        let mut acc = top0;
        for &rh in &rows {
            row_top.push(acc);
            acc += rh + GAP_Y;
        }

        let mut after: BTreeMap<isize, Vec<String>> = BTreeMap::new();
        let mut card_index = 0usize;
        let mut last_row: isize = -1;
        let mut member_ids: Vec<String> = Vec::new();

        for id in &l.ids {
            if !is_real_id(id) {
                after.entry(last_row).or_default().push(id.clone());
                continue;
            }
            let r = card_index / cols;
            let c = card_index % cols;
            last_row = r as isize;
            if let Some(node) = node_map.get_mut(id) {
                node.x = cursor_x + (c as f32) * (CARD_W + GAP_COL);
                node.y = *row_top.get(r).unwrap_or(&top0);
                member_ids.push(id.clone());
            }
            card_index += 1;
        }

        for (r, dids) in after {
            let top = if r < 0 {
                row_top.first().copied().unwrap_or(0.0) - 48.0
            } else {
                let ru = r as usize;
                row_top.get(ru).copied().unwrap_or(0.0) + rows.get(ru).copied().unwrap_or(CARD_H)
            };
            let bottom = if (r + 1) >= 0 && ((r + 1) as usize) < rows.len() {
                row_top[(r + 1) as usize]
            } else {
                top + 48.0
            };
            let count = dids.len() as f32;
            for (i, did) in dids.into_iter().enumerate() {
                let gy = top + ((i as f32 + 1.0) * (bottom - top)) / (count + 1.0);
                passes.insert(did, PassGap { y: gy, left: cursor_x - FRAME_PAD, right: cursor_x + width + FRAME_PAD });
            }
        }

        if !member_ids.is_empty() {
            let mut f_top = f32::INFINITY;
            let mut f_bot = f32::NEG_INFINITY;
            let mut ready = 0usize;
            let mut worst = TopoHealth::Ok;
            for mid in &member_ids {
                if let Some(n) = node_map.get(mid) {
                    f_top = f_top.min(n.y);
                    f_bot = f_bot.max(n.y + n.h);
                    if n.node.health == TopoHealth::Ok {
                        ready += 1;
                    }
                    worst = TopoHealth::worst([worst, n.node.health]);
                }
            }
            frames.push(LaneFrame {
                lane: l.lane,
                x: cursor_x - FRAME_PAD,
                y: f_top - FRAME_PAD - FRAME_HEAD,
                w: width + FRAME_PAD * 2.0,
                h: (f_bot - f_top) + FRAME_PAD * 2.0 + FRAME_HEAD,
                ready,
                total: member_ids.len(),
                health: worst,
            });
        }

        cursor_x += width + GAP_X;
    }

    // 6. 生成水平三次贝塞尔连线，多条出入边在卡片侧边均匀错开
    let mut outs: HashMap<&str, Vec<String>> = HashMap::new();
    let mut ins: HashMap<&str, Vec<String>> = HashMap::new();
    for e in &graph.edges {
        outs.entry(e.from.as_str()).or_default().push(e.id.clone());
        ins.entry(e.to.as_str()).or_default().push(e.id.clone());
    }
    let edge_by_id: HashMap<&str, &TopoEdge> = graph.edges.iter().map(|e| (e.id.as_str(), e)).collect();
    for list in outs.values_mut() {
        list.sort_by(|a, b| {
            let ya = edge_by_id.get(a.as_str()).and_then(|e| node_map.get(&e.to)).map(|n| n.y).unwrap_or(0.0);
            let yb = edge_by_id.get(b.as_str()).and_then(|e| node_map.get(&e.to)).map(|n| n.y).unwrap_or(0.0);
            ya.total_cmp(&yb)
        });
    }
    for list in ins.values_mut() {
        list.sort_by(|a, b| {
            let ya = edge_by_id.get(a.as_str()).and_then(|e| node_map.get(&e.from)).map(|n| n.y).unwrap_or(0.0);
            let yb = edge_by_id.get(b.as_str()).and_then(|e| node_map.get(&e.from)).map(|n| n.y).unwrap_or(0.0);
            ya.total_cmp(&yb)
        });
    }

    let anchor_y = |n: &LaidNode| n.y + n.h.min(CARD_H) * 0.5;
    let mut laid_edges: Vec<LaidEdge> = Vec::with_capacity(graph.edges.len());

    for edge in &graph.edges {
        let (Some(a), Some(b)) = (node_map.get(&edge.from), node_map.get(&edge.to)) else { continue };
        let x1 = a.x + a.w;
        let y1 = anchor_y(a) + outs.get(edge.from.as_str()).map(|l| spread_offset(l, &edge.id)).unwrap_or(0.0);
        let forward = b.x > a.x + a.w - 4.0;
        let x2 = if forward { b.x } else { b.x + b.w };
        let y2 = anchor_y(b) + ins.get(edge.to.as_str()).map(|l| spread_offset(l, &edge.id)).unwrap_or(0.0);

        if !forward {
            let bend = 64.0;
            let p0 = Pt::new(x1, y1);
            let c1 = Pt::new(x1 + bend, y1);
            let c2 = Pt::new(x2 + bend, y2);
            let p3 = Pt::new(x2, y2);
            laid_edges.push(LaidEdge {
                edge: edge.clone(),
                segs: vec![PathSeg::Cubic(p0, c1, c2, p3)],
                mid: Pt::new(x1.max(x2) + bend * 0.72, (y1 + y2) * 0.5),
                end: p3,
                end_dir: (-1.0, 0.0),
            });
            continue;
        }

        let mut pts: Vec<Pt> = vec![Pt::new(x1, y1)];
        if let Some(chain) = dummies.get(&edge.id) {
            for did in chain {
                if let Some(pg) = passes.get(did) {
                    pts.push(Pt::new(pg.left, pg.y));
                    pts.push(Pt::new(pg.right, pg.y));
                }
            }
        }
        pts.push(Pt::new(x2, y2));

        let mut segs: Vec<PathSeg> = Vec::new();
        for i in 1..pts.len() {
            let p = pts[i - 1];
            let q = pts[i];
            let straight = i % 2 == 0 && i < pts.len() - 1;
            if straight {
                segs.push(PathSeg::Line(p, q));
            } else {
                let dx = ((q.x - p.x) * 0.5).max(24.0);
                segs.push(PathSeg::Cubic(p, Pt::new(p.x + dx, p.y), Pt::new(q.x - dx, q.y), q));
            }
        }
        let mid_idx = pts.len() / 2;
        let ma = pts[mid_idx.saturating_sub(1)];
        let mb = pts[mid_idx.min(pts.len() - 1)];
        let mid = Pt::new((ma.x + mb.x) * 0.5, (ma.y + mb.y) * 0.5);
        laid_edges.push(LaidEdge {
            edge: edge.clone(),
            segs,
            mid,
            end: Pt::new(x2, y2),
            end_dir: (1.0, 0.0),
        });
    }

    // 7. 保持确定顺序并计算边界
    let mut laid_nodes: Vec<LaidNode> = Vec::with_capacity(node_map.len());
    for l in &lanes {
        for id in &l.ids {
            if let Some(n) = node_map.remove(id) {
                laid_nodes.push(n);
            }
        }
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for f in &frames {
        min_x = min_x.min(f.x);
        min_y = min_y.min(f.y);
        max_x = max_x.max(f.x + f.w);
        max_y = max_y.max(f.y + f.h);
    }
    for n in &laid_nodes {
        min_x = min_x.min(n.x);
        min_y = min_y.min(n.y);
        max_x = max_x.max(n.x + n.w);
        max_y = max_y.max(n.y + n.h);
    }

    TopoLayout { nodes: laid_nodes, edges: laid_edges, frames, min_x, min_y, max_x, max_y }
}

// ---- 几何采样与命中辅助 ---------------------------------------------------------

pub fn eval_cubic(p0: Pt, p1: Pt, p2: Pt, p3: Pt, t: f32) -> Pt {
    let u = 1.0 - t;
    let tt = t * t;
    let uu = u * u;
    let uuu = uu * u;
    let ttt = tt * t;
    Pt::new(
        uuu * p0.x + 3.0 * uu * t * p1.x + 3.0 * u * tt * p2.x + ttt * p3.x,
        uuu * p0.y + 3.0 * uu * t * p1.y + 3.0 * u * tt * p2.y + ttt * p3.y,
    )
}

pub fn sample_segs(segs: &[PathSeg], steps_per_cubic: usize) -> Vec<Pt> {
    let mut out = Vec::new();
    for (si, seg) in segs.iter().enumerate() {
        match *seg {
            PathSeg::Line(a, b) => {
                if si == 0 {
                    out.push(a);
                }
                out.push(b);
            }
            PathSeg::Cubic(p0, p1, p2, p3) => {
                let start = if si == 0 { 0 } else { 1 };
                for i in start..=steps_per_cubic {
                    let t = i as f32 / steps_per_cubic as f32;
                    out.push(eval_cubic(p0, p1, p2, p3, t));
                }
            }
        }
    }
    out
}

fn dist_to_segs(p: Pt, segs: &[PathSeg]) -> f32 {
    let pts = sample_segs(segs, 16);
    let mut best = f32::INFINITY;
    for w in pts.windows(2) {
        best = best.min(point_seg_dist(p, w[0], w[1]));
    }
    best
}

fn point_seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let l2 = dx * dx + dy * dy;
    if l2 <= 1e-6 {
        return ((p.x - a.x).powi(2) + (p.y - a.y).powi(2)).sqrt();
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0);
    let proj_x = a.x + t * dx;
    let proj_y = a.y + t * dy;
    ((p.x - proj_x).powi(2) + (p.y - proj_y).powi(2)).sqrt()
}

// ---- 单元测试 ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::{AppDomain, AppEnv, AppRecord, AppSpec};

    #[test]
    fn extract_host_tokens_ignores_credentials_and_parses_urls() {
        assert_eq!(extract_host_tokens("redis://:s3cr3t@redis:6379/0"), vec!["redis"]);
        assert_eq!(extract_host_tokens("postgres://admin:pwd@shop-db:5432/app"), vec!["shop-db"]);
        assert_eq!(extract_host_tokens("http://api:8080/v1"), vec!["api"]);
        assert_eq!(extract_host_tokens("https://api.example.com/v1"), Vec::<String>::new());
        assert_eq!(extract_host_tokens("127.0.0.1:6379"), Vec::<String>::new());
        assert_eq!(extract_host_tokens("mysql,redis:6379"), vec!["mysql", "redis"]);
    }

    #[test]
    fn build_graph_groups_app_replicas_and_infers_edges() {
        let mut svc = AppService {
            name: "web".into(),
            image: "shop-web:1.0".into(),
            replicas: 2,
            container_port: 8080,
            ..Default::default()
        };
        svc.domains.push(AppDomain { host: "shop.example.com".into(), ..Default::default() });
        svc.env.push(AppEnv { key: "DATABASE_URL".into(), value: "postgres://u:p@pg-main:5432/shop".into(), secret: true, has_saved: false });
        svc.extra_networks.push("db-net".into());
        let app = AppSpec { id: "shop".into(), name: "商城系统".into(), revision: 1, updated_at: String::new(), services: vec![svc] };
        let apps = AppsSnapshot {
            apps: vec![AppRecord { spec: Some(app), revisions: Vec::new() }],
            ..Default::default()
        };
        let snap = Snapshot {
            containers: vec![
                Container { id: "c1".into(), name: "otter-app-shop-web-1".into(), image: "shop-web:1.0".into(), state: "running".into(), status: "Up 2h".into(), ..Default::default() },
                Container { id: "c2".into(), name: "otter-app-shop-web-2".into(), image: "shop-web:1.0".into(), state: "running".into(), status: "Up 2h".into(), ..Default::default() },
                Container { id: "c3".into(), name: "pg-main".into(), image: "postgres:16".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
                Container { id: "c4".into(), name: "otter-openresty".into(), image: "openresty/openresty:alpine".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let mut probe = TopoProbe { by_name: HashMap::new(), loaded: true };
        probe.by_name.insert(
            "pg-main".into(),
            ContainerProbe { name: "pg-main".into(), networks: vec!["db-net".into()], mounts: vec![("volume".into(), "pgdata".into(), "/var/lib/postgresql/data".into())], ..Default::default() },
        );

        let g = build_graph(&snap, &apps, None, &probe, TopoFilter::All, false);
        assert_eq!(g.hidden_infra, 1);
        assert_eq!(g.nodes.len(), 2);
        let web_node = g.nodes.iter().find(|n| n.id == "app:shop:web").unwrap();
        assert_eq!(web_node.lane, TopoLane::Web);
        assert_eq!(web_node.ready, 2);
        assert_eq!(web_node.desired, 2);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.edges[0].from, "app:shop:web");
        assert_eq!(g.edges[0].to, "ct:pg-main");
        assert_eq!(g.edges[0].kind, TopoEdgeKind::Declared);
    }

    #[test]
    fn parse_proc_tcp_and_generic_db_names() {
        // 127.0.0.1:3306 => 0100007F:0CEA
        assert_eq!(parse_proc_tcp_addr("0100007F:0CEA"), Some(("127.0.0.1".into(), 3306)));
        // 172.17.0.1:6379 => 010011AC:18EB
        assert_eq!(parse_proc_tcp_addr("010011AC:18EB"), Some(("172.17.0.1".into(), 6379)));

        let raw = "@@CT\n/admin\t0\tfalse\t\t123\tbridge=172.17.0.2|;\t\tREDIS_PORT=6379\x1e\n/otter-mysql\t0\tfalse\t\t456\tbridge=172.17.0.3|;\tvolume|mysql-data=>/var/lib/mysql;\t\n@@TCP\nadmin\t0100007F:0CEA,\n";
        let probe = parse_probe(raw);
        assert_eq!(probe.by_name["admin"].tcp_peers, vec![("127.0.0.1".into(), 3306)]);
        assert_eq!(probe.by_name["admin"].env_ports, vec![("REDIS_PORT".into(), 6379)]);

        let snap = Snapshot {
            containers: vec![
                Container { id: "a".into(), name: "admin".into(), image: "admin:1".into(), state: "running".into(), status: "Up 1h".into(), project: Some("admin".into()), service: Some("admin".into()), publish: crate::docker::parse_publish("127.0.0.1:8500->8080/tcp"), ..Default::default() },
                Container { id: "m".into(), name: "otter-mysql".into(), image: "mysql:8.0".into(), state: "running".into(), status: "Up 5d".into(), project: Some("otter-db-mysql".into()), service: Some("db".into()), publish: crate::docker::parse_publish("127.0.0.1:3306->3306/tcp"), ..Default::default() },
                Container { id: "r".into(), name: "otter-redis".into(), image: "redis:7".into(), state: "running".into(), status: "Up 5d".into(), project: Some("otter-db-redis".into()), service: Some("db".into()), publish: crate::docker::parse_publish("127.0.0.1:6379->6379/tcp"), ..Default::default() },
            ],
            ..Default::default()
        };
        let g = build_graph(&snap, &AppsSnapshot::default(), None, &probe, TopoFilter::All, false);
        let names: Vec<&str> = g.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"mysql"), "expected mysql in {names:?}");
        assert!(names.contains(&"redis"), "expected redis in {names:?}");
        // admin 应通过 TCP :3306 连到 mysql（实线），并通过 REDIS_PORT=6379 连到 redis（虚线）
        assert_eq!(g.edges.len(), 2);
        assert!(g.edges.iter().any(|e| e.kind == TopoEdgeKind::Declared && e.evidence.contains(":3306")));
        assert!(g.edges.iter().any(|e| e.kind == TopoEdgeKind::Inferred && e.evidence.contains(":6379")));
    }

    #[test]
    fn sugiyama_layout_places_4_lanes_and_inserts_dummies() {
        let g = TopoGraph {
            nodes: vec![
                TopoNode { id: "w".into(), name: "web".into(), subtitle: "a.com".into(), group_label: None, lane: TopoLane::Web, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "nginx".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], is_infra: false },
                TopoNode { id: "i".into(), name: "api".into(), subtitle: "api:1".into(), group_label: None, lane: TopoLane::Internal, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "api".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], is_infra: false },
                TopoNode { id: "d".into(), name: "db".into(), subtitle: "postgres:16".into(), group_label: None, lane: TopoLane::Data, kind: TopoKind::Database { engine: "Postgres".into() }, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "postgres:16".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![TopoVolume { name: "pgdata".into(), target: "/var/lib/postgresql/data".into(), size: Some("2.1 GB".into()) }], replicas: vec![], is_infra: false },
            ],
            edges: vec![
                TopoEdge { id: "e1".into(), from: "w".into(), to: "i".into(), kind: TopoEdgeKind::Declared, evidence: "反代".into() },
                TopoEdge { id: "e2".into(), from: "w".into(), to: "d".into(), kind: TopoEdgeKind::Inferred, evidence: "共享网络".into() },
            ],
            hidden_infra: 0,
        };
        let l = layout_graph(&g);
        assert_eq!(l.frames.len(), 3);
        let nw = l.nodes.iter().find(|n| n.node.id == "w").unwrap();
        let ni = l.nodes.iter().find(|n| n.node.id == "i").unwrap();
        let nd = l.nodes.iter().find(|n| n.node.id == "d").unwrap();
        assert!(nw.x < ni.x && ni.x < nd.x);
        assert!(nd.h > CARD_H);
        // 跨泳道边 w -> d 必须包含 3 段（入弯 + 穿过 Internal 的水平直段 + 出弯）
        let e2 = l.edges.iter().find(|e| e.edge.id == "e2").unwrap();
        assert_eq!(e2.segs.len(), 3);
    }

    #[test]
    fn probe_script_is_valid_sh() {
        let s = probe_script();
        let out = std::process::Command::new("sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write as _;
                c.stdin.as_mut().unwrap().write_all(s.as_bytes())?;
                c.wait_with_output()
            })
            .expect("sh -n");
        assert!(out.status.success(), "probe_script syntax error: {}", String::from_utf8_lossy(&out.stderr));
    }
}

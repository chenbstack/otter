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
use crate::i18n::{is_en, tr};
use crate::web::{Backend, SiteKind, WebState};

// ---- 布局常量（对齐 Zeabur 紧凑工程比例）---------------------------------------

pub const CARD_W: f32 = 224.0;
pub const CARD_H: f32 = 104.0;
pub const VOL_H: f32 = 24.0;
pub const GAP_X: f32 = 112.0;
pub const GAP_Y: f32 = 26.0;
pub const GAP_COL: f32 = 28.0;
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
            Self::Web => tr("对外入口", "Web"),
            Self::Internal => tr("业务服务", "Services"),
            Self::Worker => tr("后台任务", "Worker"),
            Self::Data => tr("数据存储", "Data"),
        }
    }

    pub fn sub_en(self) -> &'static str {
        match self {
            Self::Web => "Web",
            Self::Internal => "Services",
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
            Self::AppService { .. } => tr("应用", "App"),
            Self::Database { .. } => tr("数据库", "Database"),
            Self::ComposeService { .. } => tr("堆栈", "Stack"),
            Self::Standalone => tr("容器", "Container"),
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
    /// 单独一行的端口监听信息（如 `:3103` 表示全网卡、`127.0.0.1:3103` 表示仅本机、`内网 :3103` 表示仅容器内监听）
    pub listen_line: Option<String>,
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
    /// 当前是否正在镜像更新/零中断切换（阶段代码：`pulling`/`starting`/`switching`）
    pub updating: Option<String>,
}

impl TopoNode {
    /// 根据卡片实际内容动态计算主卡片高度：常规内容保持紧凑 `CARD_H`，多域名或异常横幅时自动增高避免裁切
    pub fn card_height(&self) -> f32 {
        let extra_dom_lines = if matches!(self.kind, TopoKind::Database { .. }) || self.domains.len() <= 1 {
            0
        } else {
            (self.domains.len().min(3) - 1) as u32
        };
        let extra_issue = if self.issue.is_some() { 28.0 } else { 0.0 };
        CARD_H + (extra_dom_lines as f32) * 16.0 + extra_issue
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopoEdgeKind {
    /// 已配置（实线）：OpenResty 反代、显式附加网络、同应用/同栈明确关系
    Declared,
    /// 推断（虚线）：环境变量主机引用、共享自定义桥接网络
    Inferred,
}

/// 单条拓扑连线的实时流量与活跃度指标（来自 OpenResty 访问日志 + TCP 并发连接与 `tcp_info` 字节量）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EdgeTraffic {
    /// 实时吞吐速率（bytes/sec）
    pub bytes_per_sec: f64,
    /// 实时发送（上行）速率（bytes/sec）
    pub tx_bytes_per_sec: f64,
    /// 实时接收（下行）速率（bytes/sec）
    pub rx_bytes_per_sec: f64,
    /// 最近 60s HTTP 请求数（OpenResty 反代链路）
    pub reqs_per_min: u32,
    /// 最近窗口 HTTP 状态码分布（2xx / 3xx / 4xx / 5xx）
    pub s2xx: u32,
    pub s3xx: u32,
    pub s4xx: u32,
    /// 最近 60s 5xx 异常数（OpenResty 反代链路）
    pub err_5xx: u32,
    /// OpenResty → 应用 响应延迟分布（毫秒）：平均 / P50 / P95 / 最大
    pub avg_ms: Option<u32>,
    pub p50_ms: Option<u32>,
    pub p95_ms: Option<u32>,
    pub max_ms: Option<u32>,
    /// 最近窗口最慢请求（仅当 max_ms >= 300ms 时有值，如 `GET /api/sync`）
    pub slow_req: Option<String>,
    /// 长轮询 / WebSocket / SSE 等长连接请求数（不计入常规延迟分布）
    pub long_reqs: u32,
    /// 延迟加权合并时的常规请求样本权重
    pub lat_weight: u32,
    /// 当前活跃 `ESTABLISHED` TCP 连接数
    pub active_conns: u32,
    /// `TIME_WAIT` 连接数（短连接风暴/未开连接池信号）
    pub time_wait: u32,
    /// TCP 累计重传次数（链路抖动信号）
    pub retrans: u32,
    /// 当前活跃连接累计发送字节数
    pub tx_bytes: u64,
    /// 当前活跃连接累计接收字节数
    pub rx_bytes: u64,
    /// 当前活跃连接累计传输字节数（`tx + rx`，用于两次采样做差算真实速率）
    pub total_bytes: u64,
    /// 活跃 TCP 连接平均往返延迟（毫秒，来自 `tcp_info.tcpi_rtt`）
    pub rtt_ms: Option<f32>,
    /// 数据库链路感知指标（PostgreSQL / MySQL / Redis）
    pub db_name: Option<String>,
    pub db_active: Option<u32>,
    pub db_idle: Option<u32>,
    pub db_idle_tx: u32,
    pub db_lock_wait: u32,
    pub db_pool_used: u32,
    pub db_pool_max: u32,
    pub db_hit_permille: Option<u32>,
    pub db_slow_ms: Option<u32>,
    pub db_slow_sql: Option<String>,
    /// 归一化流量强度 `[0.0, 1.0]`，驱动光纤束股数、亮度与流光速率
    pub intensity: f32,
}

impl EdgeTraffic {
    /// 是否存在任何已观测到的真实流量或活跃连接
    pub fn has_signal(&self) -> bool {
        self.bytes_per_sec > 0.5 || self.reqs_per_min > 0 || self.active_conns > 0 || self.total_bytes > 0
    }

    /// 按对数压缩计算归一化强度 `[0.0, 1.0]`，覆盖几十 B/s 到数十 MB/s 的自然层次
    pub fn recompute_intensity(&mut self) {
        let mut score = 0.0f32;
        if self.bytes_per_sec > 1.0 {
            // 100 B/s -> ~0.22, 10 KB/s -> ~0.48, 256 KB/s -> ~0.68, 5 MB/s -> ~0.92, 20+ MB/s -> 1.0
            let log_bps = (self.bytes_per_sec + 1.0).log10() as f32;
            score = score.max(((log_bps - 1.0) / 6.3).clamp(0.16, 1.0));
        }
        if self.reqs_per_min > 0 {
            // 1 req/min -> 0.22, 15 req/min -> 0.48, 120 req/min -> 0.72, 1000+ req/min -> 1.0
            let log_rpm = (self.reqs_per_min as f32 + 1.0).log10();
            score = score.max((0.14 + log_rpm * 0.28).clamp(0.20, 1.0));
        }
        if self.active_conns > 0 {
            // 1 条连接 -> ~0.24, 4 条连接 -> ~0.42, 12 条连接 -> ~0.58, 40+ 条连接 -> ~0.76
            let c_score = (0.14 + ((self.active_conns as f32) + 1.0).ln() * 0.16).clamp(0.20, 0.78);
            score = score.max(c_score);
            // 若该连接已传输过大量数据（如数据库热连接池），在首次采样尚未出瞬时差值时略微提升基础热度
            if self.total_bytes >= 64 * 1024 && self.bytes_per_sec <= 1.0 {
                let hist = (((self.total_bytes as f64).log10() as f32 - 4.5) * 0.07).clamp(0.04, 0.22);
                score = (score + hist).min(0.82);
            }
        }
        self.intensity = score.clamp(0.0, 1.0);
    }

    /// 格式化悬停浮标中的流量摘要文本
    pub fn summary_text(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if self.reqs_per_min > 0 {
            parts.push(format!("{} req/min", self.reqs_per_min));
        }
        if self.bytes_per_sec >= 1.0 {
            parts.push(format_bps(self.bytes_per_sec));
        } else if self.total_bytes > 0 {
            let short = format_bytes_short(self.total_bytes);
            parts.push(if is_en() { format!("Total {short}") } else { format!("累计 {short}") });
        }
        if self.active_conns > 0 {
            parts.push(if is_en() {
                if self.active_conns == 1 { "1 conn".to_string() } else { format!("{} conns", self.active_conns) }
            } else {
                format!("{} 条连接", self.active_conns)
            });
        }
        if self.err_5xx > 0 {
            parts.push(format!("{}×5xx", self.err_5xx));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }
}

pub fn format_bps(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / (1024.0 * 1024.0))
    } else if bps >= 1024.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps)
    }
}

pub fn format_bytes_short(b: u64) -> String {
    let f = b as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.1} KB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

pub fn format_rtt_ms(ms: f32) -> String {
    if !ms.is_finite() || ms < 0.1 {
        "< 0.1 ms".to_string()
    } else if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TopoEdge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: TopoEdgeKind,
    pub evidence: String,
    pub traffic: EdgeTraffic,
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
}

// ---- 服务器端只读深度探针（单次 docker inspect）--------------------------------

/// 单对 `(remote_ip, remote_port)` 的实时 TCP 活跃统计（来自 `/proc/<pid>/net/tcp` + `NETLINK_SOCK_DIAG`）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TcpPeerMetric {
    pub ip: String,
    pub port: u16,
    pub conns: u32,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub rtt_us: u32,
    pub time_wait: u32,
    pub retrans: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DbPeerMetric {
    pub ip: String,
    pub db: String,
    pub active: u32,
    pub idle: u32,
    pub idle_tx: u32,
    pub lock_wait: u32,
    pub slow_ms: u32,
    pub slow_sql: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DbInstanceMetric {
    pub container: String,
    pub engine: String,
    pub max_conns: u32,
    pub total_conns: u32,
    pub hit_permille: Option<u32>,
    pub peers: Vec<DbPeerMetric>,
}

/// 单个 OpenResty / Nginx 站点的近期访问日志流量统计
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebSiteTraffic {
    pub reqs_60s: u32,
    pub bytes_60s: u64,
    pub err5xx_60s: u32,
    pub reqs_5m: u32,
    pub bytes_5m: u64,
    pub s2xx: u32,
    pub s3xx: u32,
    pub s4xx: u32,
    pub s5xx: u32,
    pub avg_ms: Option<u32>,
    pub p50_ms: Option<u32>,
    pub p95_ms: Option<u32>,
    pub max_ms: Option<u32>,
    pub slow_req: Option<String>,
    pub long_reqs: u32,
}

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
    /// 活跃 `ESTABLISHED` TCP 出向连接及其连接数/累计收发字节数
    pub tcp_peers: Vec<TcpPeerMetric>,
    /// 容器内真实监听的 TCP 端口（来自 `/proc/<pid>/net/tcp{,6}` 或 `host` 网络的 `ss`）
    pub listen_ports: Vec<u16>,
    /// `network_mode: host` 容器在宿主机上真实监听的端口（直接并入 `port_to_node`，供 OpenResty `127.0.0.1:port` 反代匹配）
    pub host_listen_ports: Vec<u16>,
    /// `HostConfig.PortBindings` 配置的宿主机端口绑定 `(host_ip, host_port, container_port)`（停止态也不丢失）
    pub port_bindings: Vec<(String, u16, String)>,
    /// 容器独立网卡总接收/发送字节（`/proc/<pid>/net/dev`）
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    /// 容器是否声明了 Traefik Docker Labels 路由（`traefik.enable=true` 或 `traefik.http.routers.*.rule`）
    pub traefik_enabled: bool,
    /// 从 Traefik Docker Labels 提取出的反代域名（如 `Host(\`a.example.com\`)`）
    pub traefik_hosts: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct TopoProbe {
    pub by_name: HashMap<String, ContainerProbe>,
    /// OpenResty / Nginx 站点访问日志统计（键为小写站点名，`_global` 表示未分站的全局日志）
    pub web_traffic: HashMap<String, WebSiteTraffic>,
    /// PostgreSQL / MySQL / Redis 实时连接池与慢查询统计
    pub db_metrics: Vec<DbInstanceMetric>,
    /// 当前正在执行镜像更新/蓝绿切换的容器名 -> 阶段（`pulling`/`starting`/`switching`）
    pub updating: HashMap<String, String>,
    /// 从 OpenResty / Nginx 网关挂载目录（含 1Panel `include .../proxy/*.conf`）解析出的 `(gw_name, domain, target_url)`
    pub gw_routes: Vec<(String, String, String)>,
    /// helper 采样时间戳（Unix 毫秒）
    pub ts_ms: u64,
    pub loaded: bool,
}

/// 单条只读 POSIX shell 脚本：
/// 1) 批量 `docker inspect` 容器网络/IP/别名/挂载/重启/OOM/健康/环境变量与宿主机端口绑定（停止态同样可读）；
/// 2) 读取各运行中容器的 `/proc/$PID/net/tcp{,6}` 活跃 `ESTABLISHED` 出向连接与 `LISTEN` 监听端口（不依赖容器内 `ss`/`netstat`）。
/// 注意：不在服务器上安装任何常驻组件；原始环境变量仅在本地解析时提取主机名与端口，敏感值立即丢弃。
/// 拓扑探针采集脚本：
/// - 优先直接执行服务器端一次性工具 `/opt/otter/bin/otter-helper topo`（纯 Rust 直连 docker.sock + /proc，零 shell 拼接，毫秒级返回单行 JSON）；
/// - 若服务器上尚未安装或还是旧版 helper，自动退回只读 POSIX shell 兜底脚本，确保零中断。
pub fn probe_script() -> String {
    format!(
        r#"set -u
if [ -x {h} ] && {h} topo 2>/dev/null; then
  exit 0
fi
IDS=$(docker ps -aq 2>/dev/null || true)
[ -z "$IDS" ] && exit 0
echo "@@CT"
docker inspect --format '{{{{.Name}}}}{{{{"\t"}}}}{{{{.RestartCount}}}}{{{{"\t"}}}}{{{{.State.OOMKilled}}}}{{{{"\t"}}}}{{{{if .State.Health}}}}{{{{.State.Health.Status}}}}{{{{end}}}}{{{{"\t"}}}}{{{{.State.Pid}}}}{{{{"\t"}}}}{{{{range $k,$v := .NetworkSettings.Networks}}}}{{{{$k}}}}={{{{$v.IPAddress}}}}|{{{{range $a := $v.Aliases}}}}{{{{$a}}}},{{{{end}}}};{{{{end}}}}{{{{"\t"}}}}{{{{range .Mounts}}}}{{{{.Type}}}}|{{{{if .Name}}}}{{{{.Name}}}}{{{{else}}}}{{{{.Source}}}}{{{{end}}}}=>{{{{.Destination}}}};{{{{end}}}}{{{{"\t"}}}}{{{{range .Config.Env}}}}{{{{.}}}}{{{{"\x1e"}}}}{{{{end}}}}' $IDS 2>/dev/null || true
echo "@@PB"
docker inspect --format '{{{{.Name}}}}{{{{"\t"}}}}{{{{range $k,$v := .HostConfig.PortBindings}}}}{{{{range $b := $v}}}}{{{{$b.HostIP}}}}:{{{{$b.HostPort}}}}->{{{{$k}}}};{{{{end}}}}{{{{end}}}}' $IDS 2>/dev/null || true
echo "@@TCP"
host_ns=$(readlink /proc/1/ns/pid 2>/dev/null || true)
docker inspect --format '{{{{.Name}}}} {{{{.State.Pid}}}} {{{{.HostConfig.NetworkMode}}}}' $IDS 2>/dev/null | while read -r n p nm; do
  n="${{n#/}}"
  [ -n "$p" ] && [ "$p" -gt 0 ] 2>/dev/null || continue
  if [ "$nm" = "host" ]; then
    cns=$(readlink "/proc/$p/ns/pid" 2>/dev/null || true)
    [ -n "$cns" ] && [ "$cns" != "$host_ns" ] && printf '@NS\t%s\t%s\n' "$cns" "$n"
  else
    if [ -r "/proc/$p/net/tcp" ]; then
      peers=$(awk 'NR>1 && $4=="01" {{ if (!seen[$3]++) printf "%s,", $3 }}' "/proc/$p/net/tcp" 2>/dev/null || true)
      [ -n "$peers" ] && printf '%s\t%s\n' "$n" "$peers"
    fi
    lports=""
    for f in "/proc/$p/net/tcp" "/proc/$p/net/tcp6"; do
      [ -r "$f" ] || continue
      lp=$(awk 'NR>1 && $4=="0A" {{ split($2,a,":"); if (a[2]!="" && !seen[a[2]]++) printf "%s,", a[2] }}' "$f" 2>/dev/null || true)
      lports="$lports$lp"
    done
    [ -n "$lports" ] && printf '@L\t%s\t%s\n' "$n" "$lports"
  fi
done
if command -v ss >/dev/null 2>&1; then
  ss -Hanpt 2>/dev/null | awk '($1=="LISTEN" || $1=="ESTAB") && match($0, /pid=[0-9]+/) {{
    pid=substr($0, RSTART+4, RLENGTH-4);
    addr=($1=="LISTEN" ? $4 : $5);
    printf "%s\t%s\t%s\n", ($1=="LISTEN" ? "L" : "E"), pid, addr;
  }}' | while read -r kind pid addr; do
    cns=$(readlink "/proc/$pid/ns/pid" 2>/dev/null || true)
    [ -n "$cns" ] && [ "$cns" != "$host_ns" ] && printf '@H%s\t%s\t%s\n' "$kind" "$cns" "$addr"
  done
fi
"#,
        h = crate::srvdata::HELPER
    )
}

/// 轻量级高频流量探针脚本（供 1s 轮询使用）：
/// - 优先运行 `otter-helper topo --traffic-only`（仅采 TCP 连接字节/RTT 与 OpenResty 访问日志）；
/// - 若旧版 helper 不支持 `--traffic-only`，自动回退到 `otter-helper topo`；
/// - 若服务器上未安装 helper，静默退出 0（不触发重型 shell 全量扫描）。
pub fn traffic_probe_script() -> String {
    format!(
        r#"set -u
if [ -x {h} ]; then
  {h} topo --traffic-only 2>/dev/null || {h} topo 2>/dev/null || true
fi
"#,
        h = crate::srvdata::HELPER
    )
}

/// 将高频流量探针返回的单行 JSON（兼容 `--traffic-only` 与全量 `topo` JSON）合并进已有 `TopoProbe`：
/// - 保留各容器的拓扑结构字段（networks / ips / aliases / mounts / env_hosts / env_ports / port_bindings / listen_ports / host_listen_ports）；
/// - 仅更新 `ts_ms`、`web_traffic`，以及已有容器的 `tcp_peers`、`net_rx_bytes`、`net_tx_bytes`。
pub fn merge_traffic_probe(base: &mut TopoProbe, raw: &str) -> bool {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed.lines().next().unwrap_or(trimmed)) else {
        return false;
    };
    let Some(arr) = v.get("containers").and_then(serde_json::Value::as_array) else {
        return false;
    };
    let ts_ms = v.get("ts_ms").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if ts_ms > 0 {
        base.ts_ms = ts_ms;
    }
    base.web_traffic = parse_web_traffic_json(&v);
    base.db_metrics = parse_db_metrics_json(&v);
    if v.get("updating").is_some() {
        base.updating = parse_updating_json(&v);
    }
    for cp in base.by_name.values_mut() {
        cp.tcp_peers.clear();
    }
    for item in arr {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(cp) = base.by_name.get_mut(name) {
            cp.tcp_peers = parse_tcp_peers_json(item);
            if let Some(rx) = item.get("net_rx_bytes").and_then(serde_json::Value::as_u64) {
                cp.net_rx_bytes = rx;
            }
            if let Some(tx) = item.get("net_tx_bytes").and_then(serde_json::Value::as_u64) {
                cp.net_tx_bytes = tx;
            }
        }
    }
    true
}

pub fn parse_probe(raw: &str) -> TopoProbe {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') {
        if let Some(parsed) = parse_helper_json(trimmed) {
            return parsed;
        }
    }
    let mut out = TopoProbe { by_name: HashMap::new(), web_traffic: HashMap::new(), db_metrics: Vec::new(), updating: HashMap::new(), gw_routes: Vec::new(), ts_ms: 0, loaded: true };
    let mut ns_to_name: HashMap<String, String> = HashMap::new();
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
        if line == "@@PB" {
            sec = "PB";
            continue;
        }
        if line == "@@TCP" {
            sec = "TCP";
            continue;
        }
        if sec == "PB" {
            let Some((name, pb_col)) = line.split_once('\t') else { continue };
            let name = name.trim().trim_start_matches('/');
            if let Some(cp) = out.by_name.get_mut(name) {
                parse_port_bindings_into(pb_col, &mut cp.port_bindings);
            }
            continue;
        }
        if sec == "TCP" {
            if let Some(rest) = line.strip_prefix("@NS\t") {
                if let Some((ns, name)) = rest.split_once('\t') {
                    let ns = ns.trim();
                    let name = name.trim().trim_start_matches('/');
                    if !ns.is_empty() && !name.is_empty() {
                        ns_to_name.insert(ns.to_string(), name.to_string());
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("@HL\t") {
                if let Some((ns, addr)) = rest.split_once('\t') {
                    if let Some(name) = ns_to_name.get(ns.trim()) {
                        if let Some((_, port)) = parse_ss_addr(addr) {
                            if let Some(cp) = out.by_name.get_mut(name) {
                                if !cp.host_listen_ports.contains(&port) {
                                    cp.host_listen_ports.push(port);
                                }
                                if !cp.listen_ports.contains(&port) {
                                    cp.listen_ports.push(port);
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("@HE\t") {
                if let Some((ns, addr)) = rest.split_once('\t') {
                    if let Some(name) = ns_to_name.get(ns.trim()) {
                        if let Some((ip, port)) = parse_ss_addr(addr) {
                            if let Some(cp) = out.by_name.get_mut(name) {
                                push_tcp_peer_conn(&mut cp.tcp_peers, ip, port);
                            }
                        }
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("@L\t") {
                let Some((name, ports)) = rest.split_once('\t') else { continue };
                let name = name.trim().trim_start_matches('/');
                if let Some(cp) = out.by_name.get_mut(name) {
                    for hex in ports.split(',').filter(|s| !s.is_empty()) {
                        if let Ok(port) = u16::from_str_radix(hex.trim(), 16) {
                            if port > 0 && !cp.listen_ports.contains(&port) {
                                cp.listen_ports.push(port);
                            }
                        }
                    }
                }
                continue;
            }
            let Some((name, peers)) = line.split_once('\t') else { continue };
            let name = name.trim().trim_start_matches('/');
            if let Some(cp) = out.by_name.get_mut(name) {
                for tok in peers.split(',').filter(|s| !s.is_empty()) {
                    if let Some((ip, port)) = parse_proc_tcp_addr(tok) {
                        push_tcp_peer_conn(&mut cp.tcp_peers, ip, port);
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

        let mut port_bindings = Vec::new();
        if let Some(pb_col) = cols.get(8) {
            parse_port_bindings_into(pb_col, &mut port_bindings);
        }

        out.by_name.insert(
            name.clone(),
            ContainerProbe {
                name,
                networks,
                ips,
                aliases,
                mounts,
                restarts,
                oom_killed,
                health,
                env_hosts,
                env_ports,
                tcp_peers: Vec::new(),
                listen_ports: Vec::new(),
                host_listen_ports: Vec::new(),
                port_bindings,
                net_rx_bytes: 0,
                net_tx_bytes: 0,
                traefik_enabled: false,
                traefik_hosts: Vec::new(),
            },
        );
    }
    out
}

fn push_tcp_peer_conn(peers: &mut Vec<TcpPeerMetric>, ip: String, port: u16) {
    if let Some(existing) = peers.iter_mut().find(|p| p.ip == ip && p.port == port) {
        existing.conns = existing.conns.saturating_add(1);
    } else {
        peers.push(TcpPeerMetric { ip, port, conns: 1, tx_bytes: 0, rx_bytes: 0, rtt_us: 0, time_wait: 0, retrans: 0 });
    }
}

fn parse_web_traffic_json(v: &serde_json::Value) -> HashMap<String, WebSiteTraffic> {
    let mut web_traffic = HashMap::new();
    if let Some(wt_arr) = v.get("web_traffic").and_then(serde_json::Value::as_array) {
        for w in wt_arr {
            let Some(site) = w.get("site").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let st = WebSiteTraffic {
                reqs_60s: w.get("reqs_60s").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                bytes_60s: w.get("bytes_60s").and_then(serde_json::Value::as_u64).unwrap_or(0),
                err5xx_60s: w.get("err5xx_60s").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                reqs_5m: w.get("reqs_5m").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                bytes_5m: w.get("bytes_5m").and_then(serde_json::Value::as_u64).unwrap_or(0),
                s2xx: w.get("s2xx").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                s3xx: w.get("s3xx").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                s4xx: w.get("s4xx").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                s5xx: w.get("s5xx").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                avg_ms: w.get("avg_ms").and_then(serde_json::Value::as_u64).map(|x| x as u32),
                p50_ms: w.get("p50_ms").and_then(serde_json::Value::as_u64).map(|x| x as u32),
                p95_ms: w.get("p95_ms").and_then(serde_json::Value::as_u64).map(|x| x as u32),
                max_ms: w.get("max_ms").and_then(serde_json::Value::as_u64).map(|x| x as u32),
                slow_req: w.get("slow_req").and_then(serde_json::Value::as_str).map(str::to_string),
                long_reqs: w.get("long_reqs").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
            };
            web_traffic.insert(site.to_ascii_lowercase(), st);
        }
    }
    web_traffic
}

fn parse_tcp_peers_json(item: &serde_json::Value) -> Vec<TcpPeerMetric> {
    item.get("tcp_peers")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|tp| {
                    let tp = tp.as_array()?;
                    let ip = tp.first()?.as_str()?.to_string();
                    let port = u16::try_from(tp.get(1)?.as_u64()?).ok()?;
                    let conns = tp.get(2).and_then(serde_json::Value::as_u64).unwrap_or(1).max(1) as u32;
                    let tx_bytes = tp.get(3).and_then(serde_json::Value::as_u64).unwrap_or(0);
                    let rx_bytes = tp.get(4).and_then(serde_json::Value::as_u64).unwrap_or(0);
                    let rtt_us = tp.get(5).and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
                    let time_wait = tp.get(6).and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
                    let retrans = tp.get(7).and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
                    Some(TcpPeerMetric { ip, port, conns, tx_bytes, rx_bytes, rtt_us, time_wait, retrans })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_db_metrics_json(v: &serde_json::Value) -> Vec<DbInstanceMetric> {
    let mut out = Vec::new();
    let Some(arr) = v.get("db_metrics").and_then(serde_json::Value::as_array) else {
        return out;
    };
    for m in arr {
        let Some(container) = m.get("container").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let engine = m.get("engine").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
        let max_conns = m.get("max_conns").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
        let total_conns = m.get("total_conns").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
        let hit_permille = m.get("hit_permille").and_then(serde_json::Value::as_u64).map(|x| x as u32);
        let peers = m
            .get("peers")
            .and_then(serde_json::Value::as_array)
            .map(|pa| {
                pa.iter()
                    .filter_map(|p| {
                        let ip = p.get("ip").and_then(serde_json::Value::as_str)?.trim().to_string();
                        if ip.is_empty() {
                            return None;
                        }
                        Some(DbPeerMetric {
                            ip,
                            db: p.get("db").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                            active: p.get("active").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            idle: p.get("idle").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            idle_tx: p.get("idle_tx").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            lock_wait: p.get("lock_wait").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            slow_ms: p.get("slow_ms").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                            slow_sql: p.get("slow_sql").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push(DbInstanceMetric {
            container: container.to_string(),
            engine,
            max_conns,
            total_conns,
            hit_permille,
            peers,
        });
    }
    out
}

fn parse_updating_json(v: &serde_json::Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(obj) = v.get("updating").and_then(serde_json::Value::as_object) else {
        return out;
    };
    for (k, val) in obj {
        let name = k.trim();
        let stage = val.as_str().unwrap_or("updating").trim();
        if !name.is_empty() {
            out.insert(name.to_string(), stage.to_string());
        }
    }
    out
}

/// 解析 `otter-helper topo` 输出的单行 JSON
fn parse_helper_json(raw: &str) -> Option<TopoProbe> {
    let v: serde_json::Value = serde_json::from_str(raw.lines().next().unwrap_or(raw)).ok()?;
    let arr = v.get("containers")?.as_array()?;
    let ts_ms = v.get("ts_ms").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if let Some(us) = v.get("elapsed_us").and_then(serde_json::Value::as_u64) {
        crate::logs::push(crate::logs::Level::Debug, "helper", format!("topo: {} 个容器, helper 内部 {} µs", arr.len(), us));
    }
    let web_traffic = parse_web_traffic_json(&v);
    let db_metrics = parse_db_metrics_json(&v);
    let updating = parse_updating_json(&v);
    let gw_routes: Vec<(String, String, String)> = v
        .get("gw_routes")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let a = item.as_array()?;
                    Some((
                        a.first()?.as_str()?.to_string(),
                        a.get(1)?.as_str()?.to_string(),
                        a.get(2)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = TopoProbe { by_name: HashMap::new(), web_traffic, db_metrics, updating, gw_routes, ts_ms, loaded: true };
    for item in arr {
        let Some(name) = item.get("name").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let restarts = item.get("restarts").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
        let oom_killed = item.get("oom_killed").and_then(serde_json::Value::as_bool).unwrap_or(false);
        let health = item.get("health").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
        let str_vec = |k: &str| -> Vec<String> {
            item.get(k)
                .and_then(serde_json::Value::as_array)
                .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };
        let u16_vec = |k: &str| -> Vec<u16> {
            item.get(k)
                .and_then(serde_json::Value::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_u64().and_then(|n| u16::try_from(n).ok())).collect())
                .unwrap_or_default()
        };
        let mounts: Vec<(String, String, String)> = item
            .get("mounts")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        let m = m.as_array()?;
                        Some((m.first()?.as_str()?.to_string(), m.get(1)?.as_str()?.to_string(), m.get(2)?.as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let port_bindings: Vec<(String, u16, String)> = item
            .get("port_bindings")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|pb| {
                        let pb = pb.as_array()?;
                        let hip = pb.first()?.as_str()?.to_string();
                        let hp = u16::try_from(pb.get(1)?.as_u64()?).ok()?;
                        let cp = pb.get(2)?.as_str()?.to_string();
                        Some((hip, hp, cp))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tcp_peers = parse_tcp_peers_json(item);
        let net_rx_bytes = item.get("net_rx_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);
        let net_tx_bytes = item.get("net_tx_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);

        let mut env_hosts = Vec::new();
        let mut env_ports = Vec::new();
        for kv in str_vec("env") {
            let Some((k, val)) = kv.split_once('=') else { continue };
            let k = k.trim();
            if k.is_empty() || is_sensitive_env_key(k) {
                continue;
            }
            let tokens = extract_host_tokens(val);
            if !tokens.is_empty() {
                env_hosts.push((k.to_string(), tokens));
            }
            for p in extract_env_ports(k, val) {
                if !env_ports.iter().any(|(ek, ep)| ek == k && *ep == p) {
                    env_ports.push((k.to_string(), p));
                }
            }
        }

        out.by_name.insert(
            name.to_string(),
            ContainerProbe {
                name: name.to_string(),
                networks: str_vec("networks"),
                ips: str_vec("ips"),
                aliases: str_vec("aliases"),
                mounts,
                restarts,
                oom_killed,
                health,
                env_hosts,
                env_ports,
                tcp_peers,
                listen_ports: u16_vec("listen_ports"),
                host_listen_ports: u16_vec("host_listen_ports"),
                port_bindings,
                net_rx_bytes,
                net_tx_bytes,
                traefik_enabled: item.get("traefik_enabled").and_then(serde_json::Value::as_bool).unwrap_or(false),
                traefik_hosts: str_vec("traefik_hosts"),
            },
        );
    }
    Some(out)
}

/// 解析 `ss -Hanpt` 输出的地址端口（如 `0.0.0.0:8080`、`127.0.0.1:5432`、`[::]:8080`、`[::ffff:127.0.0.1]:3000`、`*:80`）
fn parse_ss_addr(s: &str) -> Option<(String, u16)> {
    let s = s.trim();
    let (host, port_s) = s.rsplit_once(':')?;
    let port = port_s.trim().parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    let h = h.strip_prefix("::ffff:").unwrap_or(h);
    let ip = match h {
        "*" | "::" | "" => "127.0.0.1".to_string(),
        "::1" => "127.0.0.1".to_string(),
        other => other.split('%').next().unwrap_or(other).to_string(),
    };
    Some((ip, port))
}

fn parse_port_bindings_into(pb_col: &str, out: &mut Vec<(String, u16, String)>) {
    for seg in pb_col.split(';').filter(|s| !s.is_empty()) {
        let Some((left, cport)) = seg.split_once("->") else { continue };
        let Some((hip, hport_s)) = left.rsplit_once(':') else { continue };
        let Ok(hport) = hport_s.trim().parse::<u16>() else { continue };
        if hport == 0 {
            continue;
        }
        let hip = hip.trim().trim_start_matches('[').trim_end_matches(']').to_string();
        let cport = cport.trim().split('/').next().unwrap_or(cport.trim()).to_string();
        let item = (hip, hport, cport);
        if !out.contains(&item) {
            out.push(item);
        }
    }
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
    // 效仿 Zeabur：排除指标采集器、管理后台和客户端工具，避免把 redis_exporter / mongo-express 误判成数据库
    if ["exporter", "express", "admin", "commander", "insight", "bouncer", "backup", "client", "cli", "proxy"]
        .iter()
        .any(|ex| base.contains(ex))
    {
        return None;
    }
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

fn is_gateway_image(image: &str) -> bool {
    let base = image.rsplit('/').next().unwrap_or(image).split(':').next().unwrap_or(image).to_ascii_lowercase();
    if base.contains("exporter") {
        return false;
    }
    ["openresty", "nginx", "caddy", "traefik", "haproxy", "envoy", "httpd", "apache", "cloudflared"]
        .iter()
        .any(|pat| base == *pat || base.starts_with(&format!("{pat}-")) || base.starts_with(&format!("{pat}_")))
}

fn is_worker_role(name: &str, image: &str) -> bool {
    let base = image.rsplit('/').next().unwrap_or(image).split(':').next().unwrap_or(image).to_ascii_lowercase();
    let nl = name.to_ascii_lowercase();
    let pats = [
        "worker", "queue", "cron", "celery", "scheduler", "consumer", "job", "sync", "bot", "beat", "poller",
        "watchtower", "ouroboros", "diun", "ofelia", "backup", "migrator", "seeder", "indexer", "crawler", "scraper",
        "exporter", "collector", "promtail", "fluentbit", "fluent-bit", "filebeat", "telegraf", "cadvisor",
    ];
    pats.iter().any(|k| nl.contains(k) || base.contains(k))
}

fn format_bind_port(ip: &str, port: u16) -> String {
    let ip = ip.trim().trim_matches(|c| c == '[' || c == ']');
    if ip.is_empty() || ip == "0.0.0.0" || ip == "::" {
        format!(":{port}")
    } else if ip == "127.0.0.1" || ip == "::1" {
        format!("127.0.0.1:{port}")
    } else {
        format!("{ip}:{port}")
    }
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
) -> TopoGraph {
    // 1. 整理 OpenResty 网站反代目标：container_name/port -> Vec<(domain, path)>
    let mut web_by_port: HashMap<u16, Vec<(String, String)>> = HashMap::new();
    let mut web_by_host: HashMap<String, Vec<(String, String)>> = HashMap::new();
    // 按网关归属记录反代目标：(gateway_hint, 主域名, 候选站点日志键, 端口, 主机)
    struct GwRoute {
        gw_hint: Option<String>,
        dom: String,
        site_keys: Vec<String>,
        port: Option<u16>,
        host: Option<String>,
    }
    let mut gw_routes: Vec<GwRoute> = Vec::new();
    // 同一站点下多 location 路径映射（如 `/` -> 前端，`/api` -> 后端），用于建立显式反代依赖
    let mut site_routes: Vec<Vec<(String, Option<u16>, Option<String>)>> = Vec::new();
    if let Some(ws) = web {
        for entry in &ws.sites {
            if !entry.enabled {
                continue;
            }
            let file_stem = entry.file.trim_end_matches(".conf").to_ascii_lowercase();
            if let Some(spec) = &entry.spec {
                let domains = spec.domains();
                let primary = domains.first().cloned().unwrap_or_else(|| spec.name.clone());
                let mut keys = vec![spec.name.to_ascii_lowercase(), file_stem.clone()];
                for d in &domains {
                    keys.push(d.to_ascii_lowercase());
                }
                if let SiteKind::Proxy { ref locations, ref upstreams } = spec.kind {
                    let mut cur_routes = Vec::new();
                    for loc in locations {
                        match &loc.backend {
                            Backend::Url(u) if !u.trim().is_empty() => {
                                let (p, h) = record_upstream_target(&primary, &loc.path, u, &mut web_by_port, &mut web_by_host);
                                gw_routes.push(GwRoute { gw_hint: None, dom: primary.clone(), site_keys: keys.clone(), port: p, host: h.clone() });
                                cur_routes.push((loc.path.clone(), p, h));
                            }
                            Backend::Group { name, .. } => {
                                if let Some(up) = upstreams.iter().find(|u| &u.name == name) {
                                    for srv in &up.servers {
                                        let (p, h) = record_upstream_target(&primary, &loc.path, &srv.addr, &mut web_by_port, &mut web_by_host);
                                        gw_routes.push(GwRoute { gw_hint: None, dom: primary.clone(), site_keys: keys.clone(), port: p, host: h.clone() });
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
            }
            if entry.spec.is_none() || entry.modified {
                // 兼容手工编辑/外部导入/手改的站点原文：抽取 upstream、server_name 与 proxy_pass
                let mut primary = String::new();
                let mut raw_domains: Vec<String> = Vec::new();
                let mut cur_routes = Vec::new();
                let mut cur_loc = "/".to_string();
                let mut raw_upstreams: HashMap<String, Vec<String>> = HashMap::new();
                let mut raw_vars: HashMap<String, String> = HashMap::new();
                let mut in_upstream: Option<String> = None;
                for raw_line in entry.text.lines() {
                    let clean = raw_line.split('#').next().unwrap_or("");
                    for chunk in clean.split(['{', '}', ';']) {
                        let line = chunk.trim();
                        if line.is_empty() {
                            continue;
                        }
                        if let Some(uname) = in_upstream.clone() {
                            if let Some(rest) = line.strip_prefix("server") {
                                if rest.starts_with(char::is_whitespace) {
                                    if let Some(addr) = rest.trim().split_whitespace().next() {
                                        if !addr.is_empty() {
                                            raw_upstreams.entry(uname).or_default().push(addr.to_string());
                                        }
                                    }
                                    continue;
                                }
                            }
                            // 遇到其它块/指令说明已离开 upstream 块
                            if line.starts_with("server_name") || line.starts_with("location") || line.starts_with("listen") || line == "server" {
                                in_upstream = None;
                            } else {
                                continue;
                            }
                        }
                        if let Some(rest) = line.strip_prefix("upstream") {
                            if rest.starts_with(char::is_whitespace) {
                                if let Some(uname) = rest.trim().split_whitespace().next() {
                                    if !uname.is_empty() {
                                        in_upstream = Some(uname.to_string());
                                    }
                                }
                            }
                        } else if let Some(rest) = line.strip_prefix("server_name") {
                            let mut first_in_block = true;
                            for d in rest.split_whitespace().filter(|s| !s.is_empty() && *s != "_") {
                                if first_in_block {
                                    primary = d.to_string();
                                    first_in_block = false;
                                }
                                raw_domains.push(d.to_ascii_lowercase());
                            }
                        } else if let Some(rest) = line.strip_prefix("location") {
                            let tokens: Vec<&str> = rest.split_whitespace().collect();
                            if let Some(p) = tokens.last() {
                                cur_loc = (*p).to_string();
                            }
                        } else if let Some(rest) = line.strip_prefix("set") {
                            if rest.starts_with(char::is_whitespace) {
                                let mut parts = rest.trim().split_whitespace();
                                if let (Some(var), Some(val)) = (parts.next(), parts.next())
                                    && var.starts_with('$')
                                {
                                    raw_vars.insert(var.to_string(), val.trim_matches(['"', '\'']).to_string());
                                }
                            }
                        } else if let Some(rest) = line.strip_prefix("proxy_pass") {
                            let raw_t = rest.trim();
                            let target = if raw_t.starts_with('$') {
                                raw_vars.get(raw_t).map(String::as_str).unwrap_or("")
                            } else {
                                raw_t
                            };
                            if !target.is_empty() && !target.starts_with('$') {
                                let dom = if primary.is_empty() { entry.file.trim_end_matches(".conf").to_string() } else { primary.clone() };
                                let mut keys = vec![file_stem.clone(), dom.to_ascii_lowercase()];
                                keys.extend(raw_domains.iter().cloned());
                                let bare_host = target
                                    .trim_start_matches("http://")
                                    .trim_start_matches("https://")
                                    .split('/')
                                    .next()
                                    .unwrap_or("")
                                    .split(':')
                                    .next()
                                    .unwrap_or("");
                                if let Some(addrs) = raw_upstreams.get(bare_host) {
                                    for addr in addrs {
                                        let (p, h) = record_upstream_target(&dom, &cur_loc, addr, &mut web_by_port, &mut web_by_host);
                                        gw_routes.push(GwRoute { gw_hint: None, dom: dom.clone(), site_keys: keys.clone(), port: p, host: h.clone() });
                                        cur_routes.push((cur_loc.clone(), p, h));
                                    }
                                } else {
                                    let (p, h) = record_upstream_target(&dom, &cur_loc, target, &mut web_by_port, &mut web_by_host);
                                    gw_routes.push(GwRoute { gw_hint: None, dom, site_keys: keys, port: p, host: h.clone() });
                                    cur_routes.push((cur_loc.clone(), p, h));
                                }
                            }
                        }
                    }
                    if clean.contains('}') {
                        in_upstream = None;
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
                        let (p, h) = record_upstream_target(primary, "/", &ext.target, &mut web_by_port, &mut web_by_host);
                        let keys: Vec<String> = ext.names.iter().map(|n| n.to_ascii_lowercase()).collect();
                        gw_routes.push(GwRoute { gw_hint: Some(ext_ng.name.clone()), dom: primary.clone(), site_keys: keys, port: p, host: h });
                    }
                }
            }
        }
    }

    // 1b. 合并深度探针从外部 OpenResty / Nginx（含 1Panel `include .../proxy/*.conf`）解析出的反代路由
    for (gw_name, dom, target) in &probe.gw_routes {
        let (p, h) = record_upstream_target(dom, "/", target, &mut web_by_port, &mut web_by_host);
        let keys = vec![dom.to_ascii_lowercase()];
        gw_routes.push(GwRoute {
            gw_hint: Some(gw_name.clone()),
            dom: dom.clone(),
            site_keys: keys,
            port: p,
            host: h,
        });
    }

    // 当网关（如 otter-openresty / traefik / nginx）在画布上时，仅靠它反代暴露的后端留在 Internal，让流量从 Web(网关) → Internal(服务) → Data(存储) 顺畅排开
    let otter_gw_visible = snap
        .containers
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case("otter-openresty") || is_gateway_image(&c.image));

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
            let subtitle = if domains.is_empty() {
                short_image(&svc.image)
            } else {
                domains.join(" · ")
            };
            let listen_line = if svc.host_port > 0 {
                Some(format!(":{}", svc.host_port))
            } else {
                None
            };

            let lane = if is_data_image(&svc.image).is_some() {
                TopoLane::Data
            } else if is_gateway_image(&svc.image)
                || matches!(svc.host_port, 80 | 443)
                || (!domains.is_empty() && !otter_gw_visible)
            {
                TopoLane::Web
            } else if svc.container_port == 0 || is_worker_role(&svc.name, &svc.image) {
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

            let updating = node_updating_stage(&reps, snap, probe);
            nodes.push(TopoNode {
                id: nid,
                name: display_name,
                subtitle,
                listen_line,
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
                updating,
            });
        }
    }

    // 5. 归组剩余容器：按 Compose (project, service) 聚合，其余为独立容器
    let mut compose_groups: BTreeMap<(String, String), Vec<&Container>> = BTreeMap::new();
    let mut standalone: Vec<&Container> = Vec::new();

    for ct in &snap.containers {
        if claimed_containers.contains(&ct.name) || is_temp_update_container(&ct.name) {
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
            otter_gw_visible,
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
            otter_gw_visible,
            &mut host_to_node,
            &mut ip_to_node,
            &mut port_to_node,
        );
        nodes.push(node);
    }

    // 6. 构建全部因果依赖边（先在未过滤全量节点上构建，确保关系准确）
    let node_by_id: HashMap<String, &TopoNode> = nodes.iter().map(|n| (n.id.clone(), n)).collect();
    let mut edge_map: BTreeMap<(String, String), (TopoEdgeKind, BTreeSet<String>)> = BTreeMap::new();
    let mut edge_traffic_map: HashMap<(String, String), EdgeTraffic> = HashMap::new();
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
                    let ev = if is_en() { format!("Proxy route {}", r.path) } else { format!("反代路由 {}", r.path) };
                    add_edge(nid, &target_id, TopoEdgeKind::Declared, ev, false);
                } else if !r.target_url.is_empty() {
                    for tok in extract_host_tokens(&r.target_url) {
                        if let Some(tid) = host_to_node.get(&tok) {
                            let ev = if is_en() { format!("Proxy route {} → {tok}", r.path) } else { format!("反代路由 {} → {tok}", r.path) };
                            add_edge(nid, tid, TopoEdgeKind::Declared, ev, false);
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
                    let ev = if is_en() { format!("Env {} → {tok}", e.key) } else { format!("环境变量 {} → {tok}", e.key) };
                    add_edge(nid, tid, TopoEdgeKind::Inferred, ev, false);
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
                    let ev = if is_en() { format!("Attached network {en}") } else { format!("附加网络 {en}") };
                    add_edge(nid, &other.id, TopoEdgeKind::Declared, ev, false);
                }
            }
        }
    }

    // 7b. 容器深度探针：实时活跃 TCP 连接（Declared）+ 环境变量主机/端口引用（Inferred）
    let mut edge_rtt_acc: HashMap<(String, String), (u64, u64)> = HashMap::new();
    for n in &nodes {
        for rep in &n.replicas {
            let Some(pr) = probe.by_name.get(&rep.name) else { continue };
            // 活跃 ESTABLISHED TCP 连接及其连接数 / 累计收发字节数 / 加权 RTT
            for peer in &pr.tcp_peers {
                let target_id = ip_to_node
                    .get(&peer.ip)
                    .or_else(|| if is_local_or_private_host(&peer.ip) { port_to_node.get(&peer.port) } else { None });
                if let Some(tid) = target_id {
                    let ev = if is_en() { format!("Live conn :{}", peer.port) } else { format!("实时连接 :{}", peer.port) };
                    add_edge(&n.id, tid, TopoEdgeKind::Declared, ev, false);
                    let key = (n.id.clone(), tid.clone());
                    let tr = edge_traffic_map.entry(key.clone()).or_default();
                    let weight = peer.conns.max(1);
                    tr.active_conns = tr.active_conns.saturating_add(peer.conns);
                    tr.time_wait = tr.time_wait.saturating_add(peer.time_wait);
                    tr.retrans = tr.retrans.saturating_add(peer.retrans);
                    tr.tx_bytes = tr.tx_bytes.saturating_add(peer.tx_bytes);
                    tr.rx_bytes = tr.rx_bytes.saturating_add(peer.rx_bytes);
                    tr.total_bytes = tr.total_bytes.saturating_add(peer.tx_bytes.saturating_add(peer.rx_bytes));
                    if peer.rtt_us > 0 {
                        let acc = edge_rtt_acc.entry(key).or_insert((0, 0));
                        acc.0 = acc.0.saturating_add((peer.rtt_us as u64).saturating_mul(weight as u64));
                        acc.1 = acc.1.saturating_add(weight as u64);
                    }
                }
            }
            // 环境变量主机引用
            for (var, tokens) in &pr.env_hosts {
                for tok in tokens {
                    if let Some(tid) = host_to_node.get(tok) {
                        let ev = if is_en() { format!("Env {var} → {tok}") } else { format!("环境变量 {var} → {tok}") };
                        add_edge(&n.id, tid, TopoEdgeKind::Inferred, ev, false);
                    }
                }
            }
            // 环境变量本机/宿主机端口引用（如 127.0.0.1:3306、REDIS_PORT=6379）
            for (var, port) in &pr.env_ports {
                if let Some(tid) = port_to_node.get(port) {
                    if let Some(target) = node_by_id.get(tid) {
                        if target.lane >= n.lane || target.lane == TopoLane::Data {
                            let ev = if is_en() { format!("Env {var} → :{port}") } else { format!("环境变量 {var} → :{port}") };
                            add_edge(&n.id, tid, TopoEdgeKind::Inferred, ev, false);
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
                    let ev = if is_en() { format!("Site proxy route {path}") } else { format!("同站反代路由 {path}") };
                    add_edge(rid, tid, TopoEdgeKind::Declared, ev, false);
                }
            }
        }
    }

    // 7b3. 若画布上存在对应的网关反代容器（otter-openresty 或外部 nginx/openresty），将其与反代的上游服务连起来（Declared）
    //      并把 OpenResty 站点访问日志流量精准挂到对应的 `网关 → 后端` 边上
    let web_gw_name = web.map(|w| w.target.container.trim()).filter(|s| !s.is_empty());
    let otter_gw_id = web_gw_name
        .and_then(|cname| {
            nodes
                .iter()
                .find(|n| {
                    n.replicas.iter().any(|r| r.name.eq_ignore_ascii_case(cname))
                        || n.name.eq_ignore_ascii_case(cname)
                })
                .map(|n| n.id.clone())
        })
        .or_else(|| {
            nodes
                .iter()
                .find(|n| n.replicas.iter().any(|r| r.name.eq_ignore_ascii_case("otter-openresty")))
                .map(|n| n.id.clone())
        })
        .or_else(|| {
            nodes
                .iter()
                .find(|n| {
                    let img = n.image.to_ascii_lowercase();
                    img.contains("openresty") || img.contains("nginx")
                })
                .map(|n| n.id.clone())
        });
    let mut matched_gw_edges: Vec<(String, String)> = Vec::new();
    let mut gw_edge_doms: HashMap<(String, String), (Vec<String>, String)> = HashMap::new();
    let mut matched_any_site_log = false;
    let mut consumed_site_logs: HashSet<String> = HashSet::new();
    for route in &gw_routes {
        let gid = match &route.gw_hint {
            None => otter_gw_id.as_ref(),
            Some(cname) => host_to_node.get(&cname.to_ascii_lowercase()),
        };
        let Some(gid) = gid else { continue };
        let tid = route
            .host
            .as_ref()
            .and_then(|h| host_to_node.get(h).or_else(|| ip_to_node.get(h)))
            .or_else(|| route.port.and_then(|p| port_to_node.get(&p)));
        if let Some(tid) = tid {
            if gid != tid {
                if let Some(target) = node_by_id.get(tid) {
                    let dst = route
                        .host
                        .as_deref()
                        .map(str::to_string)
                        .or_else(|| route.port.map(|p| format!(":{p}")))
                        .unwrap_or_default();
                    let edge_key = (gid.clone(), tid.clone());
                    let entry = gw_edge_doms.entry(edge_key.clone()).or_insert_with(|| (Vec::new(), dst.clone()));
                    if !route.dom.is_empty() && !entry.0.iter().any(|d| d.eq_ignore_ascii_case(&route.dom)) {
                        entry.0.push(route.dom.clone());
                    }
                    if !matched_gw_edges.contains(&edge_key) {
                        matched_gw_edges.push(edge_key.clone());
                    }
                    // 按站点名/域名匹配 OpenResty 访问日志流量（同一日志文件只归属一次，避免多 location 重复累加）
                    if let Some((log_key, wt)) = find_site_traffic(&probe.web_traffic, &route.site_keys, &target.name) {
                        matched_any_site_log = true;
                        if consumed_site_logs.insert(format!("{log_key}->{tid}")) {
                            let tr = edge_traffic_map.entry(edge_key).or_default();
                            merge_web_traffic_into_edge(tr, wt);
                        }
                    }
                }
            }
        }
    }
    for (gid, tid) in &matched_gw_edges {
        if let Some((doms, dst)) = gw_edge_doms.get(&(gid.clone(), tid.clone())) {
            let reason = if doms.is_empty() {
                if is_en() { format!("Proxy → {dst}") } else { format!("反代 → {dst}") }
            } else {
                doms.iter()
                    .map(|d| if is_en() { format!("Proxy {d} → {dst}") } else { format!("反代 {d} → {dst}") })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            add_edge(gid, tid, TopoEdgeKind::Declared, reason, false);
        }
    }
    // 兜底：若用户未开分站日志、全部请求打到了统一 access.log（`_global`），按网关下游均分基础入口流量
    if !matched_any_site_log && !matched_gw_edges.is_empty() {
        if let Some(wt) = probe.web_traffic.get("_global") {
            let n = matched_gw_edges.len() as u64;
            let share = WebSiteTraffic {
                reqs_60s: ((wt.reqs_60s as u64 + n - 1) / n) as u32,
                bytes_60s: wt.bytes_60s / n,
                err5xx_60s: wt.err5xx_60s,
                reqs_5m: ((wt.reqs_5m as u64 + n - 1) / n) as u32,
                bytes_5m: wt.bytes_5m / n,
                s2xx: ((wt.s2xx as u64 + n - 1) / n) as u32,
                s3xx: ((wt.s3xx as u64 + n - 1) / n) as u32,
                s4xx: ((wt.s4xx as u64 + n - 1) / n) as u32,
                s5xx: wt.s5xx,
                avg_ms: wt.avg_ms,
                p50_ms: wt.p50_ms,
                p95_ms: wt.p95_ms,
                max_ms: wt.max_ms,
                slow_req: wt.slow_req.clone(),
                long_reqs: wt.long_reqs,
            };
            for edge_key in &matched_gw_edges {
                let tr = edge_traffic_map.entry(edge_key.clone()).or_default();
                merge_web_traffic_into_edge(tr, share.clone());
            }
        }
    }

    // 7b4. Traefik Docker Labels 显式反代连接（Declared）
    let traefik_gw_ids: Vec<String> = nodes
        .iter()
        .filter(|n| {
            let img = n.image.to_ascii_lowercase();
            let nm = n.name.to_ascii_lowercase();
            img.contains("traefik") || nm == "traefik" || nm.starts_with("traefik-") || nm.starts_with("traefik_")
        })
        .map(|n| n.id.clone())
        .collect();
    if !traefik_gw_ids.is_empty() {
        for n in &nodes {
            if is_gateway_image(&n.image) || traefik_gw_ids.contains(&n.id) {
                continue;
            }
            let mut tf_enabled = false;
            let mut tf_hosts: Vec<String> = Vec::new();
            for rep in &n.replicas {
                let Some(pr) = probe.by_name.get(&rep.name) else { continue };
                if pr.traefik_enabled {
                    tf_enabled = true;
                }
                for h in &pr.traefik_hosts {
                    if !tf_hosts.iter().any(|x| x == h) {
                        tf_hosts.push(h.clone());
                    }
                }
            }
            if !tf_enabled && tf_hosts.is_empty() {
                continue;
            }
            let reason = if tf_hosts.is_empty() {
                tr("Traefik 标签路由", "Traefik label route").to_string()
            } else {
                let hosts = tf_hosts.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
                if is_en() { format!("Traefik proxy {hosts}") } else { format!("Traefik 反代 {hosts}") }
            };
            // 若有多个 Traefik 实例，优先连共享自定义网络的实例；否则连全部（通常只有 1 个）
            let matched_gws: Vec<&String> = traefik_gw_ids
                .iter()
                .filter(|gid| {
                    node_by_id.get(*gid).is_some_and(|gw| {
                        gw.networks.iter().any(|net| is_custom_network(net) && n.networks.iter().any(|x| x == net))
                    })
                })
                .collect();
            let targets: Vec<&String> = if matched_gws.is_empty() {
                traefik_gw_ids.iter().take(1).collect()
            } else {
                matched_gws
            };
            for gid in targets {
                add_edge(gid, &n.id, TopoEdgeKind::Declared, reason.clone(), false);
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
        let label = if gk.starts_with("app:") {
            tr("同应用内网", "App internal network")
        } else {
            tr("Compose 同栈网络", "Compose stack network")
        };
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
                    let ev = if is_en() { format!("Shared network {net}") } else { format!("共享网络 {net}") };
                    add_edge(&a.id, &b.id, TopoEdgeKind::Inferred, ev, true);
                }
            }
        }
    }

    for (key, (rtt_us_sum, rtt_weight)) in edge_rtt_acc {
        if rtt_weight > 0 {
            if let Some(tr) = edge_traffic_map.get_mut(&key) {
                tr.rtt_ms = Some((rtt_us_sum as f64 / rtt_weight as f64 / 1000.0) as f32);
            }
        }
    }

    // 7d. 数据库容器实时指标关联到「应用 → 数据库」连线（优先按客户端容器 IP 精准归属；
    //     SNAT/host.docker.internal 场景下再按唯一库名二次归属，实例级指标兜底）
    for dbm in &probe.db_metrics {
        let Some(db_nid) = nodes
            .iter()
            .find(|n| n.replicas.iter().any(|r| r.name == dbm.container))
            .map(|n| n.id.clone())
        else {
            continue;
        };
        let incoming: Vec<(String, String)> = edge_map
            .keys()
            .filter(|(_, dst)| *dst == db_nid)
            .cloned()
            .collect();
        // 为每条指向该 DB 的入边提取可用于库名匹配的特征词（节点名、应用组名、环境变量前缀）
        let edge_db_hints: Vec<((String, String), HashSet<String>)> = incoming
            .iter()
            .map(|key| {
                let mut hints = HashSet::new();
                if let Some(sn) = node_by_id.get(&key.0) {
                    let nm = sn.name.to_ascii_lowercase();
                    if nm.len() >= 2 {
                        hints.insert(nm.clone());
                        for part in nm.split(['-', '_', ' ', '/']) {
                            if part.len() >= 3 {
                                hints.insert(part.to_string());
                            }
                        }
                    }
                    if let Some(ref grp) = sn.group_label {
                        let g = grp.to_ascii_lowercase();
                        if g.len() >= 2 {
                            hints.insert(g);
                        }
                    }
                }
                if let Some((_, reasons)) = edge_map.get(key) {
                    for r in reasons {
                        if let Some(rest) = r.strip_prefix("环境变量 ").or_else(|| r.strip_prefix("Env ")) {
                            let var = rest.split_whitespace().next().unwrap_or("");
                            for part in var.to_ascii_lowercase().split('_') {
                                if part.len() >= 3
                                    && !matches!(
                                        part,
                                        "database" | "db" | "pg" | "postgres" | "postgresql" | "mysql" | "mariadb" | "redis" | "url" | "dsn" | "uri" | "host" | "port" | "addr" | "conn" | "connection" | "server" | "app" | "api" | "service"
                                    )
                                {
                                    hints.insert(part.to_string());
                                }
                            }
                        }
                    }
                }
                (key.clone(), hints)
            })
            .collect();

        let mut matched_edges: HashSet<(String, String)> = HashSet::new();
        for peer in &dbm.peers {
            let target_edge: Option<(String, String)> = if let Some(src_nid) = ip_to_node.get(&peer.ip) {
                if src_nid != &db_nid {
                    Some((src_nid.clone(), db_nid.clone()))
                } else {
                    None
                }
            } else {
                let db_low = peer.db.trim().to_ascii_lowercase();
                if !db_low.is_empty()
                    && !matches!(
                        db_low.as_str(),
                        "postgres" | "template0" | "template1" | "mysql" | "information_schema" | "performance_schema" | "sys"
                    )
                {
                    let db_parts: Vec<&str> = db_low.split(['-', '_']).filter(|s| s.len() >= 3).collect();
                    let hits: Vec<&(String, String)> = edge_db_hints
                        .iter()
                        .filter(|(_, hints)| {
                            hints.contains(&db_low) || db_parts.iter().any(|p| hints.contains(*p))
                        })
                        .map(|(k, _)| k)
                        .collect();
                    if hits.len() == 1 {
                        Some(hits[0].clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(key) = target_edge {
                let tr = edge_traffic_map.entry(key.clone()).or_default();
                if !peer.db.is_empty() && tr.db_name.is_none() {
                    tr.db_name = Some(peer.db.clone());
                }
                tr.db_active = Some(tr.db_active.unwrap_or(0).saturating_add(peer.active));
                tr.db_idle = Some(tr.db_idle.unwrap_or(0).saturating_add(peer.idle));
                tr.db_idle_tx = tr.db_idle_tx.saturating_add(peer.idle_tx);
                tr.db_lock_wait = tr.db_lock_wait.saturating_add(peer.lock_wait);
                tr.db_pool_used = dbm.total_conns;
                tr.db_pool_max = dbm.max_conns;
                tr.db_hit_permille = dbm.hit_permille;
                if peer.slow_ms >= 1000 && tr.db_slow_ms.is_none_or(|old| peer.slow_ms >= old) {
                    tr.db_slow_ms = Some(peer.slow_ms);
                    if !peer.slow_sql.is_empty() {
                        tr.db_slow_sql = Some(peer.slow_sql.clone());
                    }
                }
                matched_edges.insert(key);
            }
        }
        for key in incoming {
            if matched_edges.contains(&key) {
                continue;
            }
            let tr = edge_traffic_map.entry(key).or_default();
            if tr.db_pool_max == 0 {
                tr.db_pool_used = dbm.total_conns;
                tr.db_pool_max = dbm.max_conns;
            }
            if tr.db_hit_permille.is_none() {
                tr.db_hit_permille = dbm.hit_permille;
            }
        }
    }

    // 合并同一对节点之间的反向边（如 host 网络容器在 /proc/net/tcp 中同时产生的 A→B 与 B→A），
    // 统一归并为主方向（泳道靠前者 → 靠后者，或有「反代」依据的一方），反向收发字节折算并入主方向，
    // 保证每对服务在逻辑与悬停交互上始终是一条边（视觉上由画布统一绘制双色双向流光）。
    let all_pairs: Vec<(String, String)> = edge_map.keys().cloned().collect();
    let mut removed_rev: HashSet<(String, String)> = HashSet::new();
    for (a, b) in all_pairs {
        let rev_key = (b.clone(), a.clone());
        if removed_rev.contains(&(a.clone(), b.clone())) || !edge_map.contains_key(&rev_key) {
            continue;
        }
        let lane_a = node_by_id.get(&a).map(|n| n.lane).unwrap_or(TopoLane::Internal);
        let lane_b = node_by_id.get(&b).map(|n| n.lane).unwrap_or(TopoLane::Internal);
        let a_has_proxy = edge_map.get(&(a.clone(), b.clone())).is_some_and(|(_, rs)| rs.iter().any(|r| r.contains("反代") || r.contains("Proxy") || r.contains("proxy")));
        let b_has_proxy = edge_map.get(&rev_key).is_some_and(|(_, rs)| rs.iter().any(|r| r.contains("反代") || r.contains("Proxy") || r.contains("proxy")));
        let keep_ab = if lane_a != lane_b {
            lane_a < lane_b
        } else if a_has_proxy != b_has_proxy {
            a_has_proxy
        } else {
            a < b
        };
        let (fwd, rev) = if keep_ab { ((a, b), rev_key) } else { (rev_key, (a, b)) };
        removed_rev.insert(rev.clone());
        if let Some((rev_kind, _)) = edge_map.remove(&rev) {
            if let Some((fwd_kind, _)) = edge_map.get_mut(&fwd)
                && rev_kind == TopoEdgeKind::Declared
            {
                *fwd_kind = TopoEdgeKind::Declared;
            }
        }
        if let Some(rev_tr) = edge_traffic_map.remove(&rev) {
            let fwd_tr = edge_traffic_map.entry(fwd).or_default();
            fwd_tr.active_conns = fwd_tr.active_conns.max(rev_tr.active_conns);
            fwd_tr.time_wait = fwd_tr.time_wait.max(rev_tr.time_wait);
            fwd_tr.retrans = fwd_tr.retrans.max(rev_tr.retrans);
            // 反向发送 = 正向接收，反向接收 = 正向发送
            fwd_tr.rx_bytes = fwd_tr.rx_bytes.max(rev_tr.tx_bytes);
            fwd_tr.tx_bytes = fwd_tr.tx_bytes.max(rev_tr.rx_bytes);
            fwd_tr.total_bytes = fwd_tr.tx_bytes.saturating_add(fwd_tr.rx_bytes).max(fwd_tr.total_bytes).max(rev_tr.total_bytes);
            if fwd_tr.rtt_ms.is_none() {
                fwd_tr.rtt_ms = rev_tr.rtt_ms;
            }
            if fwd_tr.db_name.is_none() {
                fwd_tr.db_name = rev_tr.db_name;
            }
            if fwd_tr.db_active.is_none() {
                fwd_tr.db_active = rev_tr.db_active;
                fwd_tr.db_idle = rev_tr.db_idle;
                fwd_tr.db_idle_tx = rev_tr.db_idle_tx;
                fwd_tr.db_lock_wait = rev_tr.db_lock_wait;
            }
            if fwd_tr.db_pool_max == 0 {
                fwd_tr.db_pool_used = rev_tr.db_pool_used;
                fwd_tr.db_pool_max = rev_tr.db_pool_max;
            }
            if fwd_tr.db_hit_permille.is_none() {
                fwd_tr.db_hit_permille = rev_tr.db_hit_permille;
            }
            if fwd_tr.db_slow_ms.is_none() {
                fwd_tr.db_slow_ms = rev_tr.db_slow_ms;
                fwd_tr.db_slow_sql = rev_tr.db_slow_sql;
            }
            fwd_tr.reqs_per_min = fwd_tr.reqs_per_min.max(rev_tr.reqs_per_min);
            fwd_tr.s2xx = fwd_tr.s2xx.max(rev_tr.s2xx);
            fwd_tr.s3xx = fwd_tr.s3xx.max(rev_tr.s3xx);
            fwd_tr.s4xx = fwd_tr.s4xx.max(rev_tr.s4xx);
            fwd_tr.err_5xx = fwd_tr.err_5xx.max(rev_tr.err_5xx);
            fwd_tr.long_reqs = fwd_tr.long_reqs.max(rev_tr.long_reqs);
            if fwd_tr.avg_ms.is_none() {
                fwd_tr.avg_ms = rev_tr.avg_ms;
                fwd_tr.p50_ms = rev_tr.p50_ms;
                fwd_tr.p95_ms = rev_tr.p95_ms;
                fwd_tr.max_ms = rev_tr.max_ms;
                fwd_tr.slow_req = rev_tr.slow_req.clone();
                fwd_tr.lat_weight = rev_tr.lat_weight;
            }
        }
    }

    let mut edges: Vec<TopoEdge> = edge_map
        .into_iter()
        .enumerate()
        .map(|(i, ((from, to), (kind, reasons)))| {
            let mut traffic = edge_traffic_map.remove(&(from.clone(), to.clone())).unwrap_or_default();
            traffic.recompute_intensity();
            TopoEdge {
                id: format!("e:{i}:{from}->{to}"),
                from,
                to,
                kind,
                evidence: reasons.into_iter().take(2).collect::<Vec<_>>().join(" · "),
                traffic,
            }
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

    TopoGraph { nodes, edges }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EdgeRateSnapshot {
    pub total_bps: f64,
    pub tx_bps: f64,
    pub rx_bps: f64,
}

/// 将外部基于两次采样差值计算出的实时字节速率叠加到拓扑边上，并重算归一化流量强度
pub fn apply_edge_rates(graph: &mut TopoGraph, live_rates: &HashMap<(String, String), EdgeRateSnapshot>) {
    for e in &mut graph.edges {
        if let Some(rate) = live_rates.get(&(e.from.clone(), e.to.clone())) {
            if rate.total_bps.is_finite() && rate.total_bps > e.traffic.bytes_per_sec {
                e.traffic.bytes_per_sec = rate.total_bps;
            }
            if rate.tx_bps.is_finite() && rate.tx_bps > 0.0 {
                e.traffic.tx_bytes_per_sec = rate.tx_bps;
            }
            if rate.rx_bps.is_finite() && rate.rx_bps > 0.0 {
                e.traffic.rx_bytes_per_sec = rate.rx_bps;
            }
        }
        e.traffic.recompute_intensity();
    }
}

fn find_site_traffic(
    web_traffic: &HashMap<String, WebSiteTraffic>,
    site_keys: &[String],
    target_name: &str,
) -> Option<(String, WebSiteTraffic)> {
    if web_traffic.is_empty() {
        return None;
    }
    for key in site_keys {
        let k = key.trim().to_ascii_lowercase();
        if k.is_empty() || k == "_" {
            continue;
        }
        if let Some(wt) = web_traffic.get(&k) {
            return Some((k, wt.clone()));
        }
        let norm = crate::srvdata::name_of_domain(&k);
        if let Some(wt) = web_traffic.get(&norm) {
            return Some((norm, wt.clone()));
        }
        // 兼容按域名拆分的应用站点日志名：app-<id>-<svc>-<host>
        let suffix = format!("-{norm}");
        if let Some((mk, wt)) = web_traffic.iter().find(|(sk, _)| sk.starts_with("app-") && sk.ends_with(&suffix)) {
            return Some((mk.clone(), wt.clone()));
        }
        if let Some(stripped) = k.strip_prefix("www.") {
            if let Some(wt) = web_traffic.get(stripped) {
                return Some((stripped.to_string(), wt.clone()));
            }
        }
    }
    let tn = target_name.trim().to_ascii_lowercase();
    if !tn.is_empty() {
        if let Some(wt) = web_traffic.get(&tn) {
            return Some((tn, wt.clone()));
        }
    }
    None
}

fn merge_web_traffic_into_edge(dst: &mut EdgeTraffic, wt: WebSiteTraffic) {
    if wt.reqs_60s > 0 || wt.bytes_60s > 0 {
        dst.reqs_per_min = dst.reqs_per_min.saturating_add(wt.reqs_60s);
        dst.bytes_per_sec += wt.bytes_60s as f64 / 60.0;
        dst.err_5xx = dst.err_5xx.saturating_add(wt.err5xx_60s.max(wt.s5xx));
        dst.total_bytes = dst.total_bytes.saturating_add(wt.bytes_60s);
    } else if wt.reqs_5m > 0 || wt.bytes_5m > 0 {
        // 最近 60s 恰好无请求但 5 分钟内有流量：折算温和余温，避免刚访问完立刻变暗
        dst.reqs_per_min = dst.reqs_per_min.saturating_add((wt.reqs_5m / 5).max(1));
        dst.bytes_per_sec += wt.bytes_5m as f64 / 300.0;
        dst.total_bytes = dst.total_bytes.saturating_add(wt.bytes_5m);
        dst.err_5xx = dst.err_5xx.saturating_add(wt.s5xx);
    }
    dst.s2xx = dst.s2xx.saturating_add(wt.s2xx);
    dst.s3xx = dst.s3xx.saturating_add(wt.s3xx);
    dst.s4xx = dst.s4xx.saturating_add(wt.s4xx);
    dst.long_reqs = dst.long_reqs.saturating_add(wt.long_reqs);
    // 按常规请求数加权合并 Avg / P50，避免低流量慢站点拉偏高流量快站点
    let w_new = (wt.s2xx + wt.s3xx + wt.s4xx + wt.s5xx).saturating_sub(wt.long_reqs).max(1);
    let w_old = dst.lat_weight;
    if let Some(v) = wt.avg_ms {
        dst.avg_ms = Some(match dst.avg_ms {
            None => v,
            Some(old) => (((old as u64) * (w_old.max(1) as u64) + (v as u64) * (w_new as u64)) / ((w_old.max(1) + w_new) as u64)) as u32,
        });
    }
    if let Some(v) = wt.p50_ms {
        dst.p50_ms = Some(match dst.p50_ms {
            None => v,
            Some(old) => (((old as u64) * (w_old.max(1) as u64) + (v as u64) * (w_new as u64)) / ((w_old.max(1) + w_new) as u64)) as u32,
        });
    }
    if wt.avg_ms.is_some() || wt.p50_ms.is_some() {
        dst.lat_weight = w_old.saturating_add(w_new);
    }
    if let Some(v) = wt.p95_ms {
        dst.p95_ms = Some(dst.p95_ms.map_or(v, |old| old.max(v)));
    }
    if let Some(v) = wt.max_ms {
        if dst.max_ms.is_none_or(|old| v >= old) {
            dst.max_ms = Some(v);
            if wt.slow_req.is_some() {
                dst.slow_req = wt.slow_req;
            }
        }
    }
}

pub fn format_latency_ms(ms: u32) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.2}s", ms as f64 / 1000.0)
    }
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
    otter_gw_visible: bool,
    host_to_node: &mut HashMap<String, String>,
    ip_to_node: &mut HashMap<String, String>,
    port_to_node: &mut HashMap<u16, String>,
) -> TopoNode {
    let mut reps = Vec::new();
    let mut nets = BTreeSet::new();
    let mut vols: BTreeMap<String, TopoVolume> = BTreeMap::new();
    let mut domains = BTreeSet::new();
    let mut host_ports = BTreeSet::new();
    let mut bind_entries = BTreeSet::new();
    let mut host_listen_only = BTreeSet::new();
    let mut inner_listen_only = BTreeSet::new();
    let mut first_host_port: Option<u16> = None;
    let mut any_web_entry_port = false;
    let mut any_local_publish = false;
    let mut any_exposed_port = false;
    let mut any_listen_port = false;
    let mut is_db = matches!(kind, TopoKind::Database { .. });
    let image = cts.first().map(|c| c.image.clone()).unwrap_or_default();

    for ct in cts {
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
            any_exposed_port = true;
        }
        for pubp in &ct.publish {
            any_local_publish = true;
            host_ports.insert(format!(":{} → {}", pubp.host, pubp.container));
            if let Ok(hp) = pubp.host.parse::<u16>() {
                bind_entries.insert((hp, format_bind_port(&pubp.ip, hp)));
                if pubp.wildcard() && matches!(hp, 80 | 443) {
                    any_web_entry_port = true;
                }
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
            if !pr.listen_ports.is_empty() {
                any_listen_port = true;
                for &lp in &pr.listen_ports {
                    inner_listen_only.insert(lp);
                }
            }
            // host 网络容器在宿主机上直接监听的端口并入 port_to_node，供 OpenResty 反代与本机连接解析
            for &hp in &pr.host_listen_ports {
                host_listen_only.insert(hp);
                if matches!(hp, 80 | 443) {
                    any_web_entry_port = true;
                }
                port_to_node.entry(hp).or_insert_with(|| nid.to_string());
                if let Some(hits) = web_by_port.get(&hp) {
                    for (d, _) in hits {
                        domains.insert(d.clone());
                    }
                }
            }
            // 从 docker inspect 的 HostConfig.PortBindings 补齐宿主机端口（容器停止时 docker ps 不会输出 Ports）
            for (hip, hp, cport) in &pr.port_bindings {
                any_local_publish = true;
                bind_entries.insert((*hp, format_bind_port(hip, *hp)));
                if (hip.is_empty() || hip == "0.0.0.0" || hip == "::") && matches!(*hp, 80 | 443) {
                    any_web_entry_port = true;
                }
                host_ports.insert(format!(":{hp} → {cport}"));
                if first_host_port.is_none() {
                    first_host_port = Some(*hp);
                }
                port_to_node.insert(*hp, nid.to_string());
                if let Some(hits) = web_by_port.get(hp) {
                    for (d, _) in hits {
                        domains.insert(d.clone());
                    }
                }
            }
            for h in &pr.traefik_hosts {
                domains.insert(h.clone());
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
    let any_running = reps.iter().any(|r| r.running());
    let is_host_net = nets.iter().any(|n| n == "host");
    let (health, status_word, issue) = summarize_replicas(&reps, desired);

    // 效仿 Zeabur 角色语义并适配 Docker：
    // 1. Data：数据库/缓存/存储镜像（已排除 exporter / 管理工具）；
    // 2. Web（对外入口）：仅放 80/443 公网入口、网关反代镜像（openresty/nginx/caddy 等），或无可见网关时绑定域名的服务；
    // 3. Worker：明确后台任务/守护镜像（worker/cron/watchtower 等），不受 Dockerfile EXPOSE 干扰；
    // 4. Internal（业务服务）：所有常规业务容器（含非 80/443 宿主机端口映射、有监听端口、host 网络或未探针/已停止服务）；
    // 5. 其余运行中且无任何监听端口的静默后台进程归入 Worker。
    let lane = if is_db {
        TopoLane::Data
    } else if any_web_entry_port || is_gateway_image(&image) || (!domains.is_empty() && !otter_gw_visible) {
        TopoLane::Web
    } else if is_worker_role(name, &image) {
        TopoLane::Worker
    } else if any_listen_port || any_local_publish || any_exposed_port || is_host_net || !domains.is_empty() || !probe.loaded || !any_running {
        TopoLane::Internal
    } else {
        TopoLane::Worker
    };

    let domains_vec: Vec<String> = domains.into_iter().collect();
    let mut host_ports_vec: Vec<String> = host_ports.into_iter().collect();
    if host_ports_vec.is_empty() {
        for &hp in host_listen_only.iter().take(4) {
            host_ports_vec.push(format!(":{hp}"));
        }
    }

    // 生成单独一行的宿主机端口监听信息（仅显示宿主机映射或 host 网络监听，不显示仅容器内监听）：
    // - 宿主机全网卡监听（0.0.0.0 / :: / 空）：`:3103`
    // - 仅本机回环（127.0.0.1 / ::1）：`127.0.0.1:3103`
    let listen_line = if !bind_entries.is_empty() {
        // 同一端口若同时存在 IPv4/IPv6 通配，去重为 `:port`
        let mut dedup: Vec<String> = Vec::new();
        for (_, label) in &bind_entries {
            if !dedup.iter().any(|x| x == label) {
                dedup.push(label.clone());
            }
        }
        let shown: Vec<String> = dedup.iter().take(2).cloned().collect();
        let extra = dedup.len().saturating_sub(shown.len());
        Some(if extra > 0 { format!("{} +{extra}", shown.join(", ")) } else { shown.join(", ") })
    } else if !host_listen_only.is_empty() {
        let shown: Vec<String> = host_listen_only.iter().take(2).map(|p| format!(":{p}")).collect();
        let extra = host_listen_only.len().saturating_sub(shown.len());
        Some(if extra > 0 { format!("{} +{extra}", shown.join(", ")) } else { shown.join(", ") })
    } else {
        None
    };

    let _ = inner_listen_only;

    let subtitle = if let TopoKind::Database { ref engine } = kind {
        engine.clone()
    } else if !domains_vec.is_empty() {
        domains_vec.join(" · ")
    } else {
        short_image(&image)
    };

    let _ = first_host_port;

    let updating = node_updating_stage(&reps, snap, probe);
    TopoNode {
        id: nid.to_string(),
        name: name.to_string(),
        subtitle,
        listen_line,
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
        updating,
    }
}

fn is_temp_update_container(name: &str) -> bool {
    name.contains("-otter-new-")
        || name.contains("-otter-old-")
        || (name.starts_with("otter-app-") && name.ends_with("-new"))
}

fn node_updating_stage(reps: &[TopoReplica], snap: &Snapshot, probe: &TopoProbe) -> Option<String> {
    for r in reps {
        if let Some(st) = probe.updating.get(&r.name) {
            return Some(st.clone());
        }
    }
    for r in reps {
        let pfx_new = format!("{}-otter-new-", r.name);
        let exact_new = format!("{}-new", r.name);
        if snap.containers.iter().any(|c| c.name.starts_with(&pfx_new) || c.name == exact_new) {
            return Some("switching".to_string());
        }
    }
    None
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
    if matches!(host, "127.0.0.1" | "localhost" | "host.docker.internal" | "gateway.docker.internal" | "0.0.0.0")
        || (host.starts_with("172.") && host.ends_with(".0.1"))
    {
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
        return (TopoHealth::Stopped, tr("已缩容为 0", "Scaled to 0").into(), None);
    }
    if reps.is_empty() {
        return (TopoHealth::Stopped, tr("未启动", "Not started").into(), Some(tr("无运行容器", "No running containers").into()));
    }
    let oom = reps.iter().any(|r| r.oom_killed);
    let unhealthy = reps.iter().any(|r| r.running() && r.health == "unhealthy");
    let restarting = reps.iter().any(|r| r.state == "restarting");
    let max_restarts = reps.iter().map(|r| r.restarts).max().unwrap_or(0);
    let running = reps.iter().filter(|r| r.running()).count();

    if oom {
        return (TopoHealth::Fail, tr("OOM 异常", "OOM killed").into(), Some(tr("内存溢出 (OOMKilled)", "Out of memory (OOMKilled)").into()));
    }
    if restarting {
        let detail = if is_en() { format!("Restarting ({max_restarts}x)") } else { format!("重启中 ({max_restarts} 次)") };
        return (TopoHealth::Fail, tr("反复重启", "Crash looping").into(), Some(detail));
    }
    if unhealthy {
        return (TopoHealth::Fail, tr("不健康", "Unhealthy").into(), None);
    }
    if running == 0 {
        let non_zero = reps.iter().any(|r| {
            r.status.contains("Exited (")
                && !r.status.contains("Exited (0)")
                && !r.status.contains("Exited (143)")
                && !r.status.contains("Exited (137)")
        });
        if non_zero {
            return (TopoHealth::Fail, tr("异常退出", "Exited abnormally").into(), Some(tr("进程非 0 退出", "Process exited non-zero").into()));
        }
        return (TopoHealth::Stopped, tr("已停止", "Stopped").into(), None);
    }
    if running < desired {
        let detail = if is_en() { format!("Only {running}/{desired} replicas ready") } else { format!("仅 {running}/{desired} 副本就绪") };
        return (TopoHealth::Warn, tr("部分运行", "Partial").into(), Some(detail));
    }
    if max_restarts >= 5 {
        let detail = if is_en() { format!("{max_restarts} restarts") } else { format!("历史重启 {max_restarts} 次") };
        return (TopoHealth::Warn, tr("运行中", "Running").into(), Some(detail));
    }
    (TopoHealth::Ok, tr("运行中", "Running").into(), None)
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
    /// 主卡片自身高度（不含底部存储卷芯片）
    pub card_h: f32,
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

fn rounded_ortho_segs(wps: &[Pt], radius: f32) -> (Vec<PathSeg>, Pt) {
    // 1. 去重并合并共线点，避免极短段或除零产生 NaN
    let mut pts: Vec<Pt> = Vec::with_capacity(wps.len());
    for &p in wps {
        if let Some(&last) = pts.last() {
            if (p.x - last.x).hypot(p.y - last.y) < 0.5 {
                continue;
            }
        }
        if pts.len() >= 2 {
            let a = pts[pts.len() - 2];
            let b = pts[pts.len() - 1];
            let dx1 = b.x - a.x;
            let dy1 = b.y - a.y;
            let dx2 = p.x - b.x;
            let dy2 = p.y - b.y;
            let d1 = dx1.hypot(dy1);
            let d2 = dx2.hypot(dy2);
            let cross = (dx1 * dy2 - dy1 * dx2).abs();
            let dot = dx1 * dx2 + dy1 * dy2;
            if d1 > 0.1 && d2 > 0.1 && cross < 0.01 * d1 * d2 && dot > 0.0 {
                *pts.last_mut().unwrap() = p;
                continue;
            }
        }
        pts.push(p);
    }

    if pts.len() < 2 {
        return (Vec::new(), pts.first().copied().unwrap_or(Pt::new(0.0, 0.0)));
    }
    if pts.len() == 2 {
        let mid = Pt::new((pts[0].x + pts[1].x) * 0.5, (pts[0].y + pts[1].y) * 0.5);
        return (vec![PathSeg::Line(pts[0], pts[1])], mid);
    }

    // 2. 逐个内部拐角生成平滑四分之一圆弧（三次贝塞尔近似 k = 0.5522848）
    const K: f32 = 0.5522848;
    let mut segs: Vec<PathSeg> = Vec::with_capacity(pts.len() * 2);
    let mut cur = pts[0];
    for i in 1..(pts.len() - 1) {
        let prev = pts[i - 1];
        let p = pts[i];
        let next = pts[i + 1];
        let vx1 = prev.x - p.x;
        let vy1 = prev.y - p.y;
        let d1 = vx1.hypot(vy1);
        let vx2 = next.x - p.x;
        let vy2 = next.y - p.y;
        let d2 = vx2.hypot(vy2);
        let r = radius.min(d1 * 0.45).min(d2 * 0.45);
        if r > 0.5 && d1 > 0.5 && d2 > 0.5 {
            let t1 = Pt::new(p.x + vx1 / d1 * r, p.y + vy1 / d1 * r);
            let t2 = Pt::new(p.x + vx2 / d2 * r, p.y + vy2 / d2 * r);
            if (t1.x - cur.x).hypot(t1.y - cur.y) > 0.5 {
                segs.push(PathSeg::Line(cur, t1));
            }
            let c1 = Pt::new(t1.x + (p.x - t1.x) * K, t1.y + (p.y - t1.y) * K);
            let c2 = Pt::new(t2.x + (p.x - t2.x) * K, t2.y + (p.y - t2.y) * K);
            segs.push(PathSeg::Cubic(t1, c1, c2, t2));
            cur = t2;
        } else {
            if (p.x - cur.x).hypot(p.y - cur.y) > 0.5 {
                segs.push(PathSeg::Line(cur, p));
            }
            cur = p;
        }
    }
    let last = *pts.last().unwrap();
    if (last.x - cur.x).hypot(last.y - cur.y) > 0.5 {
        segs.push(PathSeg::Line(cur, last));
    }

    // 3. 取最长直线段的中点作为连线信息卡片锚点
    let mut best_len = -1.0f32;
    let mut mid = pts[pts.len() / 2];
    for seg in &segs {
        if let PathSeg::Line(a, b) = *seg {
            let len = (b.x - a.x).hypot(b.y - a.y);
            if len > best_len {
                best_len = len;
                mid = Pt::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
            }
        }
    }
    (segs, mid)
}

pub fn layout_graph(graph: &TopoGraph) -> TopoLayout {
    if graph.nodes.is_empty() {
        return TopoLayout::default();
    }

    // 1. 初始化每个节点的高度（按内容动态计算主卡片高度 + 底部存储卷芯片）
    let mut node_map: HashMap<String, LaidNode> = HashMap::new();
    for n in &graph.nodes {
        let card_h = n.card_height();
        let h = card_h + (n.volumes.len() as f32) * VOL_H;
        node_map.insert(n.id.clone(), LaidNode { node: n.clone(), x: 0.0, y: 0.0, w: CARD_W, h, card_h });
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
        let (lo_li, hi_li) = if from_li <= to_li { (from_li, to_li) } else { (to_li, from_li) };
        if hi_li <= lo_li + 1 {
            link(&edge.from, &edge.to);
            continue;
        }
        // 正向或反向跨泳道边均插入 dummy 穿行点，保证绕行中间泳道外缘走廊，绝不穿透卡片
        let mid_range: Vec<usize> = if from_li < to_li {
            ((from_li + 1)..to_li).collect()
        } else {
            ((to_li + 1)..from_li).rev().collect()
        };
        let mut chain = Vec::new();
        for li in mid_range {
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

    // 4b. 在每条泳道内区分「有连线的活跃服务」与「无连线的独立服务」：
    // - 活跃服务优先单列垂直排在泳道上半区（<= ROWS_PER_COL 时左右 100% 直通无遮挡卡片，绝不穿卡）；
    // - 无连线的独立服务沉底按多列紧凑网格排布，彻底不挡住任何连线走廊。
    let mut has_any_edge: HashSet<&str> = HashSet::new();
    for e in &graph.edges {
        has_any_edge.insert(e.from.as_str());
        has_any_edge.insert(e.to.as_str());
    }

    struct LanePlan {
        lane: TopoLane,
        conn_ids: Vec<String>,
        iso_ids: Vec<String>,
        dummy_ids: Vec<String>,
        conn_cols: usize,
        iso_cols: usize,
        width: f32,
        rows: Vec<f32>,
        height: f32,
    }

    let mut lane_plans: Vec<LanePlan> = Vec::with_capacity(lanes.len());
    for l in &lanes {
        let conn_ids: Vec<String> = l.ids.iter().filter(|id| is_real_id(id) && has_any_edge.contains(id.as_str())).cloned().collect();
        let iso_ids: Vec<String> = l.ids.iter().filter(|id| is_real_id(id) && !has_any_edge.contains(id.as_str())).cloned().collect();
        let dummy_ids: Vec<String> = l.ids.iter().filter(|id| !is_real_id(id)).cloned().collect();

        // 活跃服务 <= ROWS_PER_COL 时强制单列直通；孤立服务在超过 3 个或总卡片多时用 2 列紧凑排列
        let conn_cols = if conn_ids.is_empty() {
            0
        } else {
            conn_ids.len().div_ceil(ROWS_PER_COL).clamp(1, MAX_COLS)
        };
        let iso_cols = if iso_ids.is_empty() {
            0
        } else if conn_ids.is_empty() {
            iso_ids.len().div_ceil(ROWS_PER_COL).clamp(1, MAX_COLS)
        } else if iso_ids.len() >= 2 {
            iso_ids.len().div_ceil(3).clamp(2, MAX_COLS)
        } else {
            1
        };
        let max_cols = conn_cols.max(iso_cols).max(1);
        let width = (max_cols as f32) * CARD_W + ((max_cols.saturating_sub(1)) as f32) * GAP_COL;

        let mut rows: Vec<f32> = Vec::new();
        if !conn_ids.is_empty() {
            let c = conn_cols.max(1);
            let conn_row_n = conn_ids.len().div_ceil(c);
            for r in 0..conn_row_n {
                let mut rh = CARD_H;
                for ci in 0..c {
                    if let Some(id) = conn_ids.get(r * c + ci) {
                        rh = rh.max(node_map.get(id).map(|n| n.h).unwrap_or(CARD_H));
                    }
                }
                rows.push(rh);
            }
        }
        if !iso_ids.is_empty() {
            let c = iso_cols.max(1);
            let iso_row_n = iso_ids.len().div_ceil(c);
            for r in 0..iso_row_n {
                let mut rh = CARD_H;
                for ci in 0..c {
                    if let Some(id) = iso_ids.get(r * c + ci) {
                        rh = rh.max(node_map.get(id).map(|n| n.h).unwrap_or(CARD_H));
                    }
                }
                rows.push(rh);
            }
        }
        let h_sum: f32 = rows.iter().sum();
        let gaps = if rows.len() > 1 { GAP_Y * (rows.len() - 1) as f32 } else { 0.0 };
        // 活跃区与孤立区之间额外留 10px 视觉呼吸间隔
        let section_gap = if !conn_ids.is_empty() && !iso_ids.is_empty() { 10.0 } else { 0.0 };
        let height = h_sum + gaps + section_gap;

        lane_plans.push(LanePlan {
            lane: l.lane,
            conn_ids,
            iso_ids,
            dummy_ids,
            conn_cols,
            iso_cols,
            width,
            rows,
            height,
        });
    }

    let tallest = lane_plans.iter().map(|p| p.height).fold(0.0f32, f32::max);

    #[derive(Clone, Copy)]
    struct PassGap {
        y: f32,
        left: f32,
        right: f32,
    }
    let mut passes: HashMap<String, PassGap> = HashMap::new();
    let mut frames: Vec<LaneFrame> = Vec::new();
    let mut cursor_x = 0.0f32;

    for plan in &lane_plans {
        let top0 = (tallest - plan.height) / 2.0;
        let conn_row_n = if plan.conn_ids.is_empty() { 0 } else { plan.conn_ids.len().div_ceil(plan.conn_cols.max(1)) };
        let mut row_top: Vec<f32> = Vec::with_capacity(plan.rows.len());
        let mut acc = top0;
        for (ri, &rh) in plan.rows.iter().enumerate() {
            if conn_row_n > 0 && ri == conn_row_n && !plan.iso_ids.is_empty() {
                acc += 10.0;
            }
            row_top.push(acc);
            acc += rh + GAP_Y;
        }

        let mut member_ids: Vec<String> = Vec::new();

        // 放置上半区（活跃服务：若为单列且泳道宽于单卡，居中对齐，左右连线对称舒展）
        if !plan.conn_ids.is_empty() {
            let c = plan.conn_cols.max(1);
            let conn_w = (c as f32) * CARD_W + ((c.saturating_sub(1)) as f32) * GAP_COL;
            let x_off = (plan.width - conn_w) * 0.5;
            for (idx, id) in plan.conn_ids.iter().enumerate() {
                let r = idx / c;
                let col = idx % c;
                if let Some(node) = node_map.get_mut(id) {
                    node.x = cursor_x + x_off + (col as f32) * (CARD_W + GAP_COL);
                    node.y = *row_top.get(r).unwrap_or(&top0);
                    member_ids.push(id.clone());
                }
            }
        }

        // 放置下半区（独立孤立服务：多列紧凑网格）
        if !plan.iso_ids.is_empty() {
            let c = plan.iso_cols.max(1);
            let iso_w = (c as f32) * CARD_W + ((c.saturating_sub(1)) as f32) * GAP_COL;
            let x_off = (plan.width - iso_w) * 0.5;
            for (idx, id) in plan.iso_ids.iter().enumerate() {
                let r = conn_row_n + idx / c;
                let col = idx % c;
                if let Some(node) = node_map.get_mut(id) {
                    node.x = cursor_x + x_off + (col as f32) * (CARD_W + GAP_COL);
                    node.y = *row_top.get(r).unwrap_or(&top0);
                    member_ids.push(id.clone());
                }
            }
        }

        // 跨泳道穿行点统一走泳道底边外侧安全走廊（严格绕过虚线框）
        if !plan.dummy_ids.is_empty() {
            let last_r = plan.rows.len().saturating_sub(1);
            let frame_bottom = row_top.get(last_r).copied().unwrap_or(top0) + plan.rows.get(last_r).copied().unwrap_or(CARD_H) + FRAME_PAD;
            for (i, did) in plan.dummy_ids.iter().enumerate() {
                let gy = frame_bottom + 18.0 + (i as f32) * 14.0;
                passes.insert(did.clone(), PassGap { y: gy, left: cursor_x - FRAME_PAD - 6.0, right: cursor_x + plan.width + FRAME_PAD + 6.0 });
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
                lane: plan.lane,
                x: cursor_x - FRAME_PAD,
                y: f_top - FRAME_PAD - FRAME_HEAD,
                w: plan.width + FRAME_PAD * 2.0,
                h: (f_bot - f_top) + FRAME_PAD * 2.0 + FRAME_HEAD,
                ready,
                total: member_ids.len(),
                health: worst,
            });
        }

        cursor_x += plan.width + GAP_X;
    }

    // 6. 生成圆角正交连线（横平竖直 + 12px 圆角），按实际出入侧均匀错开端口与垂直通道，绝不穿过任何卡片
    // (node_id, is_right_side) -> 挂在该侧的边列表（含出边与入边，统一按对端 Y 排序错开，杜绝端点重叠）
    let mut side_ports: HashMap<(&str, bool), Vec<(String, f32)>> = HashMap::new();
    let mut gap_channels: HashMap<(usize, usize), Vec<String>> = HashMap::new();

    for e in &graph.edges {
        let (Some(a), Some(b)) = (node_map.get(&e.from), node_map.get(&e.to)) else { continue };
        let forward = b.x >= a.x + a.w - 4.0;
        let backward = a.x >= b.x + b.w - 4.0;
        let (a_right, b_right) = if forward {
            (true, false)
        } else if backward {
            (false, true)
        } else {
            (true, true)
        };
        side_ports.entry((e.from.as_str(), a_right)).or_default().push((e.id.clone(), b.y));
        side_ports.entry((e.to.as_str(), b_right)).or_default().push((e.id.clone(), a.y));

        if let (Some(&fl), Some(&tl)) = (lane_idx.get(&e.from), lane_idx.get(&e.to)) {
            if fl != tl {
                let first_gap = if fl < tl { (fl, fl + 1) } else { (fl - 1, fl) };
                gap_channels.entry(first_gap).or_default().push(e.id.clone());
                let last_gap = if fl < tl { (tl - 1, tl) } else { (tl, tl + 1) };
                if last_gap != first_gap {
                    gap_channels.entry(last_gap).or_default().push(e.id.clone());
                }
            }
        }
    }
    for list in side_ports.values_mut() {
        list.sort_by(|x, y| x.1.total_cmp(&y.1).then_with(|| x.0.cmp(&y.0)));
    }
    for list in gap_channels.values_mut() {
        list.sort();
        list.dedup();
    }

    let side_offset = |nid: &str, right: bool, eid: &str| -> f32 {
        let Some(list) = side_ports.get(&(nid, right)) else { return 0.0 };
        let idx = list.iter().position(|(id, _)| id == eid).unwrap_or(0) as f32;
        let len = list.len() as f32;
        ((idx - (len - 1.0) / 2.0) * 12.0).clamp(-34.0, 34.0)
    };
    let channel_offset = |gap: (usize, usize), eid: &str| -> f32 {
        let Some(list) = gap_channels.get(&gap) else { return 0.0 };
        let idx = list.iter().position(|id| id == eid).unwrap_or(0) as f32;
        let len = list.len() as f32;
        ((idx - (len - 1.0) / 2.0) * 12.0).clamp(-26.0, 26.0)
    };

    // 记录每个泳道框的左右边界，供垂直走廊严格落在泳道间隙中央
    let frame_bounds: Vec<(f32, f32)> = frames.iter().map(|f| (f.x, f.x + f.w)).collect();
    let gap_center_x = |left_li: usize, right_li: usize| -> Option<f32> {
        let (_, l_right) = *frame_bounds.get(left_li)?;
        let (r_left, _) = *frame_bounds.get(right_li)?;
        Some((l_right + r_left) * 0.5)
    };

    let anchor_y = |n: &LaidNode| n.y + n.card_h * 0.5;
    let segs_hit_other_node = |segs: &[PathSeg], from_id: &str, to_id: &str| -> bool {
        let pts = sample_segs(segs, 18);
        const PAD: f32 = 6.0;
        pts.iter().any(|p| {
            node_map.values().any(|n| {
                n.node.id != from_id
                    && n.node.id != to_id
                    && p.x >= n.x - PAD
                    && p.x <= n.x + n.w + PAD
                    && p.y >= n.y - PAD
                    && p.y <= n.y + n.h + PAD
            })
        })
    };
    let mut laid_edges: Vec<LaidEdge> = Vec::with_capacity(graph.edges.len());

    for edge in &graph.edges {
        let (Some(a), Some(b)) = (node_map.get(&edge.from), node_map.get(&edge.to)) else { continue };
        let forward = b.x >= a.x + a.w - 4.0;
        let backward = a.x >= b.x + b.w - 4.0;

        if !forward && !backward {
            // 同列上下两个节点：平滑 C 形贝塞尔弧线外绕，绝不穿卡
            let x1 = a.x + a.w;
            let y1 = anchor_y(a) + side_offset(&edge.from, true, &edge.id);
            let x2 = b.x + b.w;
            let y2 = anchor_y(b) + side_offset(&edge.to, true, &edge.id);
            let base_x = x1.max(x2);
            let has_right_sibling = node_map.values().any(|n| n.x > base_x + 2.0 && n.x < base_x + GAP_COL + 16.0);
            let p0 = Pt::new(x1, y1);
            let p3 = Pt::new(x2, y2);
            let (segs, mid) = if has_right_sibling {
                let out_x = base_x + GAP_COL * 0.5;
                rounded_ortho_segs(&[p0, Pt::new(out_x, y1), Pt::new(out_x, y2), p3], 10.0)
            } else {
                let out_x = base_x + 42.0;
                let c1 = Pt::new(out_x, y1);
                let c2 = Pt::new(out_x, y2);
                (vec![PathSeg::Cubic(p0, c1, c2, p3)], eval_cubic(p0, c1, c2, p3, 0.5))
            };
            laid_edges.push(LaidEdge {
                edge: edge.clone(),
                segs,
                mid,
                end: p3,
                end_dir: (-1.0, 0.0),
            });
            continue;
        }

        let (x1, y1, x2, y2, end_dir) = if forward {
            (
                a.x + a.w,
                anchor_y(a) + side_offset(&edge.from, true, &edge.id),
                b.x,
                anchor_y(b) + side_offset(&edge.to, false, &edge.id),
                (1.0, 0.0),
            )
        } else {
            (
                a.x,
                anchor_y(a) + side_offset(&edge.from, false, &edge.id),
                b.x + b.w,
                anchor_y(b) + side_offset(&edge.to, true, &edge.id),
                (-1.0, 0.0),
            )
        };
        let p0 = Pt::new(x1, y1);
        let p_end = Pt::new(x2, y2);

        if let Some(chain) = dummies.get(&edge.id) {
            // 跨泳道长连线（正向或反向）：平滑贝塞尔入弯 + 外缘安全走廊直线 + 平滑贝塞尔出弯，绝不穿透中间泳道卡片
            let mut segs: Vec<PathSeg> = Vec::new();
            let mut cur = p0;
            let sign = if forward { 1.0f32 } else { -1.0f32 };
            let mut mid = Pt::new((x1 + x2) * 0.5, (y1 + y2) * 0.5);
            let mut best_line = -1.0f32;

            for did in chain {
                let Some(pg) = passes.get(did) else { continue };
                // 水平直线端点适度内收，为底部转角留出更宽大圆润的贝塞尔弧度
                let inset = ((pg.right - pg.left) * 0.12).clamp(0.0, 32.0);
                let (enter_x, exit_x) = if forward {
                    (pg.left + inset, pg.right - inset)
                } else {
                    (pg.right - inset, pg.left + inset)
                };
                let enter = Pt::new(enter_x, pg.y);
                let exit = Pt::new(exit_x, pg.y);
                let dx1 = ((enter.x - cur.x).abs() * 0.45).clamp(28.0, 96.0);
                let dx2 = ((enter.x - cur.x).abs() * 0.78).clamp(58.0, 128.0);
                segs.push(PathSeg::Cubic(
                    cur,
                    Pt::new(cur.x + sign * dx1, cur.y),
                    Pt::new(enter.x - sign * dx2, enter.y),
                    enter,
                ));
                segs.push(PathSeg::Line(enter, exit));
                let len = (exit.x - enter.x).abs();
                if len > best_line {
                    best_line = len;
                    mid = Pt::new((enter.x + exit.x) * 0.5, pg.y);
                }
                cur = exit;
            }
            let dx1 = ((p_end.x - cur.x).abs() * 0.78).clamp(58.0, 128.0);
            let dx2 = ((p_end.x - cur.x).abs() * 0.45).clamp(28.0, 96.0);
            segs.push(PathSeg::Cubic(
                cur,
                Pt::new(cur.x + sign * dx1, cur.y),
                Pt::new(p_end.x - sign * dx2, p_end.y),
                p_end,
            ));

            laid_edges.push(LaidEdge {
                edge: edge.clone(),
                segs,
                mid,
                end: p_end,
                end_dir,
            });
            continue;
        }

        // 相邻泳道连线：优先尝试多档平滑三次贝塞尔 S 曲线（标准对称 → 泳道间隙导向），
        // 仅当存在同泳道相邻列遮挡导致任何单段曲线都会撞卡时，才降级圆角绕行
        let fl = lane_idx.get(&edge.from).copied().unwrap_or(0);
        let tl = lane_idx.get(&edge.to).copied().unwrap_or(0);
        let gap = if fl < tl { (fl, tl) } else { (tl, fl) };
        let bx = if fl != tl {
            gap_center_x(gap.0, gap.1)
                .map(|cx| cx + channel_offset(gap, &edge.id))
                .unwrap_or((x1 + x2) * 0.5)
        } else {
            (x1 + x2) * 0.5
        };

        let sign = if forward { 1.0f32 } else { -1.0f32 };
        let dx = ((x2 - x1).abs() * 0.48).clamp(36.0, 128.0);
        let candidates = [
            // 1. 标准对称 S 曲线
            (Pt::new(x1 + sign * dx, y1), Pt::new(x2 - sign * dx, y2)),
            // 2. 泳道间隙导向 S 曲线：先沿源高度平滑越过下方孤立卡片上空，在泳道空白间隙优雅弯入目标
            (Pt::new(bx, y1), Pt::new(bx, y2)),
            // 3. 加强间隙导向 S 曲线：更晚开始弯折，进一步远离相邻卡片边角
            (Pt::new(bx + sign * 28.0, y1), Pt::new(bx - sign * 28.0, y2)),
        ];

        let mut picked: Option<(Vec<PathSeg>, Pt)> = None;
        for (c1, c2) in candidates {
            let cand = vec![PathSeg::Cubic(p0, c1, c2, p_end)];
            if !segs_hit_other_node(&cand, &edge.from, &edge.to) {
                picked = Some((cand, eval_cubic(p0, c1, c2, p_end, 0.5)));
                break;
            }
        }

        let (segs, mid) = if let Some(res) = picked {
            res
        } else {
            let blocked_on_y1 = node_map.values().any(|n| {
                n.node.id != edge.from
                    && n.node.id != edge.to
                    && n.x + n.w > x1.min(bx) + 4.0
                    && n.x < x1.max(bx) - 4.0
                    && n.y <= y1 + 4.0
                    && n.y + n.h >= y1 - 4.0
            });
            let blocked_on_y2 = node_map.values().any(|n| {
                n.node.id != edge.from
                    && n.node.id != edge.to
                    && n.x + n.w > x2.min(bx) + 4.0
                    && n.x < x2.max(bx) - 4.0
                    && n.y <= y2 + 4.0
                    && n.y + n.h >= y2 - 4.0
            });
            let mut wps = vec![p0];
            let mut cur_y = y1;
            if blocked_on_y1 {
                let stub_x = if forward { x1 + GAP_COL * 0.5 } else { x1 - GAP_COL * 0.5 };
                let row_gap_y = if y2 < y1 { a.y - GAP_Y * 0.5 } else { a.y + a.h + GAP_Y * 0.5 };
                wps.push(Pt::new(stub_x, y1));
                wps.push(Pt::new(stub_x, row_gap_y));
                cur_y = row_gap_y;
            }
            if blocked_on_y2 {
                let stub_x = if forward { x2 - GAP_COL * 0.5 } else { x2 + GAP_COL * 0.5 };
                let row_gap_y = if cur_y < y2 { b.y - GAP_Y * 0.5 } else { b.y + b.h + GAP_Y * 0.5 };
                wps.push(Pt::new(bx, cur_y));
                wps.push(Pt::new(bx, row_gap_y));
                wps.push(Pt::new(stub_x, row_gap_y));
                wps.push(Pt::new(stub_x, y2));
            } else if (cur_y - y2).abs() > 2.0 {
                wps.push(Pt::new(bx, cur_y));
                wps.push(Pt::new(bx, y2));
            }
            wps.push(p_end);
            rounded_ortho_segs(&wps, 16.0)
        };

        laid_edges.push(LaidEdge {
            edge: edge.clone(),
            segs,
            mid,
            end: p_end,
            end_dir,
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
    for e in &laid_edges {
        for seg in &e.segs {
            match *seg {
                PathSeg::Line(a, b) => {
                    for p in [a, b] {
                        min_x = min_x.min(p.x);
                        min_y = min_y.min(p.y);
                        max_x = max_x.max(p.x);
                        max_y = max_y.max(p.y);
                    }
                }
                PathSeg::Cubic(p0, p1, p2, p3) => {
                    for p in [p0, p1, p2, p3] {
                        min_x = min_x.min(p.x);
                        min_y = min_y.min(p.y);
                        max_x = max_x.max(p.x);
                        max_y = max_y.max(p.y);
                    }
                }
            }
        }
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

/// 演示模式(`--demo`)用的生产级多泳道项目拓扑:覆盖 Web 入口 / 业务服务 / 后台任务 / 数据存储四条泳道与实时光纤流量
pub fn demo_graph(filter: TopoFilter) -> TopoGraph {
    let mk_rep = |name: &str, cpu: f32, mem_mb: u64, n: usize| -> Vec<TopoReplica> {
        (0..n)
            .map(|i| TopoReplica {
                id: format!("demo-{name}-{i}"),
                name: if n == 1 { name.to_string() } else { format!("{name}-{}", i + 1) },
                state: "running".into(),
                status: "Up 18 days (healthy)".into(),
                restarts: 0,
                oom_killed: false,
                health: "healthy".into(),
                cpu: Some(cpu / (n as f32)),
                mem: Some((mem_mb * 1024 * 1024) / (n as u64)),
            })
            .collect()
    };

    let mut nodes = vec![
        // 泳道 1:对外入口 (Web)
        TopoNode {
            id: "edge".into(),
            name: "otter-edge".into(),
            subtitle: "openresty:1.27".into(),
            listen_line: Some(":443 · :80".into()),
            group_label: Some(tr("网关入口", "Edge Gateway").into()),
            lane: TopoLane::Web,
            kind: TopoKind::AppService { app_id: "edge".into(), svc_name: "otter-edge".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 2,
            desired: 2,
            image: "openresty/openresty:1.27-alpine".into(),
            domains: vec!["app.acme.dev".into(), "api.acme.dev".into()],
            host_ports: vec!["0.0.0.0:443->443/tcp".into(), "0.0.0.0:80->80/tcp".into()],
            networks: vec!["acme-edge".into(), "acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("otter-edge", 2.8, 248, 2),
            updating: None,
        },
        TopoNode {
            id: "docs".into(),
            name: "docs-portal".into(),
            subtitle: "nginx:1.27-alpine".into(),
            listen_line: Some(tr("内网 :3000", "Internal :3000").into()),
            group_label: Some(tr("前端门户", "Web Portal").into()),
            lane: TopoLane::Web,
            kind: TopoKind::AppService { app_id: "docs".into(), svc_name: "docs-portal".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "nginx:1.27-alpine".into(),
            domains: vec!["docs.acme.dev".into()],
            host_ports: vec![],
            networks: vec!["acme-edge".into(), "acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("docs-portal", 0.5, 64, 1),
            updating: None,
        },
        // 泳道 2:业务服务 (Services)
        TopoNode {
            id: "api".into(),
            name: "api-gateway".into(),
            subtitle: "acme/api:2.4.1".into(),
            listen_line: Some(tr("内网 :8080", "Internal :8080").into()),
            group_label: Some(tr("核心业务", "Core Services").into()),
            lane: TopoLane::Internal,
            kind: TopoKind::AppService { app_id: "acme".into(), svc_name: "api-gateway".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 2,
            desired: 2,
            image: "ghcr.io/acme/api:2.4.1".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("api-gateway", 6.4, 512, 2),
            updating: None,
        },
        TopoNode {
            id: "auth".into(),
            name: "auth-service".into(),
            subtitle: "acme/auth:1.8.0".into(),
            listen_line: Some(tr("内网 :8081", "Internal :8081").into()),
            group_label: Some(tr("核心业务", "Core Services").into()),
            lane: TopoLane::Internal,
            kind: TopoKind::AppService { app_id: "acme".into(), svc_name: "auth-service".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 2,
            desired: 2,
            image: "ghcr.io/acme/auth:1.8.0".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("auth-service", 1.9, 218, 2),
            updating: None,
        },
        TopoNode {
            id: "copilot".into(),
            name: "ai-copilot".into(),
            subtitle: "acme/copilot:0.9.3".into(),
            listen_line: Some(tr("内网 :8090", "Internal :8090").into()),
            group_label: Some(tr("AI 引擎", "AI Engine").into()),
            lane: TopoLane::Internal,
            kind: TopoKind::AppService { app_id: "copilot".into(), svc_name: "ai-copilot".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "ghcr.io/acme/copilot:0.9.3".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("ai-copilot", 11.2, 1220, 1),
            updating: None,
        },
        // 泳道 3:后台任务 (Worker)
        TopoNode {
            id: "worker".into(),
            name: "order-worker".into(),
            subtitle: "acme/worker:2.4.1".into(),
            listen_line: None,
            group_label: Some(tr("异步队列", "Async Queue").into()),
            lane: TopoLane::Worker,
            kind: TopoKind::ComposeService { project: "acme".into(), service: "order-worker".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 2,
            desired: 2,
            image: "ghcr.io/acme/worker:2.4.1".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("order-worker", 3.6, 342, 2),
            updating: None,
        },
        TopoNode {
            id: "indexer".into(),
            name: "media-indexer".into(),
            subtitle: "acme/indexer:1.3.0".into(),
            listen_line: None,
            group_label: Some(tr("异步队列", "Async Queue").into()),
            lane: TopoLane::Worker,
            kind: TopoKind::ComposeService { project: "acme".into(), service: "media-indexer".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "ghcr.io/acme/indexer:1.3.0".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![],
            replicas: mk_rep("media-indexer", 4.1, 486, 1),
            updating: None,
        },
        // 泳道 4:数据存储 (Data)
        TopoNode {
            id: "pg".into(),
            name: "postgres-main".into(),
            subtitle: "postgres:17".into(),
            listen_line: Some("127.0.0.1:5432".into()),
            group_label: Some(tr("关系数据库", "Relational DB").into()),
            lane: TopoLane::Data,
            kind: TopoKind::Database { engine: "PostgreSQL".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "postgres:17-alpine".into(),
            domains: vec![],
            host_ports: vec!["127.0.0.1:5432->5432/tcp".into()],
            networks: vec!["acme-mesh".into()],
            volumes: vec![TopoVolume { name: "pg-data".into(), target: "/var/lib/postgresql/data".into(), size: Some("42.6 GB".into()) }],
            replicas: mk_rep("postgres-main", 5.2, 1420, 1),
            updating: None,
        },
        TopoNode {
            id: "redis".into(),
            name: "redis-cache".into(),
            subtitle: "redis:7.4-alpine".into(),
            listen_line: Some(tr("内网 :6379", "Internal :6379").into()),
            group_label: Some(tr("缓存与队列", "Cache & Queue").into()),
            lane: TopoLane::Data,
            kind: TopoKind::Database { engine: "Redis".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "redis:7.4-alpine".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![TopoVolume { name: "redis-aof".into(), target: "/data".into(), size: Some("1.8 GB".into()) }],
            replicas: mk_rep("redis-cache", 1.8, 312, 1),
            updating: None,
        },
        TopoNode {
            id: "minio".into(),
            name: "minio-assets".into(),
            subtitle: "minio/minio:2026".into(),
            listen_line: Some(tr("内网 :9000", "Internal :9000").into()),
            group_label: Some(tr("对象存储", "Object Storage").into()),
            lane: TopoLane::Data,
            kind: TopoKind::ComposeService { project: "storage".into(), service: "minio-assets".into() },
            health: TopoHealth::Ok,
            status_word: tr("运行中", "Running").into(),
            issue: None,
            ready: 1,
            desired: 1,
            image: "minio/minio:latest".into(),
            domains: vec![],
            host_ports: vec![],
            networks: vec!["acme-mesh".into()],
            volumes: vec![TopoVolume { name: "s3-buckets".into(), target: "/data".into(), size: Some("128 GB".into()) }],
            replicas: mk_rep("minio-assets", 1.1, 584, 1),
            updating: None,
        },
    ];

    let mk_edge = |from: &str, to: &str, kind: TopoEdgeKind, ev: &str, bps: f64, rpm: u32, conns: u32, rtt: f32| -> TopoEdge {
        let mut tr = EdgeTraffic {
            bytes_per_sec: bps,
            tx_bytes_per_sec: bps * 0.35,
            rx_bytes_per_sec: bps * 0.65,
            reqs_per_min: rpm,
            active_conns: conns,
            total_bytes: (bps * 180.0) as u64,
            rtt_ms: Some(rtt),
            ..Default::default()
        };
        tr.recompute_intensity();
        TopoEdge {
            id: format!("{from}->{to}"),
            from: from.into(),
            to: to.into(),
            kind,
            evidence: ev.into(),
            traffic: tr,
        }
    };

    let mb = 1024.0 * 1024.0;
    let kb = 1024.0;
    let mut edges = vec![
        mk_edge("edge", "api", TopoEdgeKind::Declared, tr("OpenResty 反代 /api", "OpenResty proxy /api"), 4.8 * mb, 640, 28, 1.2),
        mk_edge("edge", "auth", TopoEdgeKind::Declared, tr("OpenResty 反代 /auth", "OpenResty proxy /auth"), 520.0 * kb, 190, 9, 0.9),
        mk_edge("edge", "copilot", TopoEdgeKind::Declared, tr("OpenResty 反代 /ai", "OpenResty proxy /ai"), 2.1 * mb, 110, 14, 2.4),
        mk_edge("api", "worker", TopoEdgeKind::Declared, tr("任务派发队列", "Task dispatch queue"), 680.0 * kb, 0, 8, 0.5),
        mk_edge("api", "pg", TopoEdgeKind::Declared, "DATABASE_URL", 3.4 * mb, 0, 22, 0.7),
        mk_edge("api", "redis", TopoEdgeKind::Declared, "REDIS_URL", 2.2 * mb, 0, 18, 0.3),
        mk_edge("auth", "pg", TopoEdgeKind::Declared, "DATABASE_URL", 280.0 * kb, 0, 6, 0.6),
        mk_edge("auth", "redis", TopoEdgeKind::Declared, "SESSION_REDIS", 920.0 * kb, 0, 12, 0.3),
        mk_edge("copilot", "indexer", TopoEdgeKind::Declared, tr("向量索引管道", "Vector index pipeline"), 580.0 * kb, 0, 6, 0.8),
        mk_edge("worker", "pg", TopoEdgeKind::Declared, tr("订单事务写入", "Order transaction write"), 840.0 * kb, 0, 10, 0.8),
        mk_edge("worker", "redis", TopoEdgeKind::Declared, tr("延迟队列", "Delayed queue"), 210.0 * kb, 0, 5, 0.4),
        mk_edge("indexer", "minio", TopoEdgeKind::Declared, "S3_ENDPOINT", 4.2 * mb, 0, 16, 1.1),
        mk_edge("docs", "minio", TopoEdgeKind::Inferred, tr("静态资源 CDN 回源", "Static asset CDN origin"), 180.0 * kb, 0, 4, 0.9),
    ];

    match filter {
        TopoFilter::All => {}
        TopoFilter::AppsOnly => {
            nodes.retain(|n| matches!(n.kind, TopoKind::AppService { .. }));
        }
        TopoFilter::IssuesOnly => {
            nodes.retain(|n| n.health != TopoHealth::Ok);
        }
    }
    let keep: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    edges.retain(|e| keep.contains(e.from.as_str()) && keep.contains(e.to.as_str()));

    TopoGraph { nodes, edges }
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
        let app = AppSpec { id: "shop".into(), name: "商城系统".into(), revision: 1, updated_at: String::new(), services: vec![svc], log_max_mb: 0 };
        let apps = AppsSnapshot {
            apps: vec![AppRecord { spec: Some(app), revisions: Vec::new(), updates: Vec::new() }],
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
        let mut probe = TopoProbe { by_name: HashMap::new(), loaded: true, ..Default::default() };
        probe.by_name.insert(
            "pg-main".into(),
            ContainerProbe { name: "pg-main".into(), networks: vec!["db-net".into()], mounts: vec![("volume".into(), "pgdata".into(), "/var/lib/postgresql/data".into())], ..Default::default() },
        );

        let g = build_graph(&snap, &apps, None, &probe, TopoFilter::All);
        assert_eq!(g.nodes.len(), 3);
        let web_node = g.nodes.iter().find(|n| n.id == "app:shop:web").unwrap();
        // 存在可见网关 otter-openresty 时，非 80/443 的业务服务归入 Internal（业务服务），不与网关挤在 Web 泳道
        assert_eq!(web_node.lane, TopoLane::Internal);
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
        assert_eq!(probe.by_name["admin"].tcp_peers, vec![TcpPeerMetric { ip: "127.0.0.1".into(), port: 3306, conns: 1, tx_bytes: 0, rx_bytes: 0, rtt_us: 0, time_wait: 0, retrans: 0 }]);
        assert_eq!(probe.by_name["admin"].env_ports, vec![("REDIS_PORT".into(), 6379)]);

        let snap = Snapshot {
            containers: vec![
                Container { id: "a".into(), name: "admin".into(), image: "admin:1".into(), state: "running".into(), status: "Up 1h".into(), project: Some("admin".into()), service: Some("admin".into()), publish: crate::docker::parse_publish("127.0.0.1:8500->8080/tcp"), ..Default::default() },
                Container { id: "m".into(), name: "otter-mysql".into(), image: "mysql:8.0".into(), state: "running".into(), status: "Up 5d".into(), project: Some("otter-db-mysql".into()), service: Some("db".into()), publish: crate::docker::parse_publish("127.0.0.1:3306->3306/tcp"), ..Default::default() },
                Container { id: "r".into(), name: "otter-redis".into(), image: "redis:7".into(), state: "running".into(), status: "Up 5d".into(), project: Some("otter-db-redis".into()), service: Some("db".into()), publish: crate::docker::parse_publish("127.0.0.1:6379->6379/tcp"), ..Default::default() },
            ],
            ..Default::default()
        };
        let g = build_graph(&snap, &AppsSnapshot::default(), None, &probe, TopoFilter::All);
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
                TopoNode { id: "w".into(), name: "web".into(), subtitle: "a.com".into(), listen_line: None, group_label: None, lane: TopoLane::Web, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "nginx".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], updating: None },
                TopoNode { id: "i".into(), name: "api".into(), subtitle: "api:1".into(), listen_line: None, group_label: None, lane: TopoLane::Internal, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "api".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], updating: None },
                TopoNode { id: "d".into(), name: "db".into(), subtitle: "postgres:16".into(), listen_line: None, group_label: None, lane: TopoLane::Data, kind: TopoKind::Database { engine: "Postgres".into() }, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "postgres:16".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![TopoVolume { name: "pgdata".into(), target: "/var/lib/postgresql/data".into(), size: Some("2.1 GB".into()) }], replicas: vec![], updating: None },
            ],
            edges: vec![
                TopoEdge { id: "e1".into(), from: "w".into(), to: "i".into(), kind: TopoEdgeKind::Declared, evidence: "反代".into(), traffic: EdgeTraffic::default() },
                TopoEdge { id: "e2".into(), from: "w".into(), to: "d".into(), kind: TopoEdgeKind::Inferred, evidence: "共享网络".into(), traffic: EdgeTraffic::default() },
            ],
        };
        let l = layout_graph(&g);
        assert_eq!(l.frames.len(), 3);
        let nw = l.nodes.iter().find(|n| n.node.id == "w").unwrap();
        let ni = l.nodes.iter().find(|n| n.node.id == "i").unwrap();
        let nd = l.nodes.iter().find(|n| n.node.id == "d").unwrap();
        assert!(nw.x < ni.x && ni.x < nd.x);
        assert!(nd.h > CARD_H);
        // 跨泳道边 w -> d 必须包含 3 段（平滑入弯 + 穿过 Internal 外缘走廊水平直段 + 平滑出弯）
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

    #[test]
    fn lane_classification_handles_watchtower_stopped_openresty_and_listen_ports() {
        let raw = concat!(
            "@@CT\n",
            "/openresty\t0\tfalse\t\t0\tweb=|\t\t\n",
            "/watchtower\t0\tfalse\t\t100\tbridge=172.17.0.2|;\t\t\n",
            "/velum-server\t0\tfalse\t\t101\tapp=172.18.0.2|;\t\t\n",
            "/silent-bg\t0\tfalse\t\t102\tapp=172.18.0.3|;\t\t\n",
            "/redis-exporter\t0\tfalse\t\t103\tapp=172.18.0.4|;\t\t\n",
            "@@PB\n",
            "/openresty\t0.0.0.0:80->80/tcp;\n",
            "@@TCP\n",
            "@L\tvelum-server\t1F90,\n",
        );
        let probe = parse_probe(raw);
        assert_eq!(probe.by_name["velum-server"].listen_ports, vec![8080]);
        assert_eq!(probe.by_name["openresty"].port_bindings, vec![("0.0.0.0".into(), 80, "80".into())]);

        let snap = Snapshot {
            containers: vec![
                Container { id: "1".into(), name: "openresty".into(), image: "openresty:1.31.8.1-2-1-noble".into(), state: "exited".into(), status: "Exited (0) 3h ago".into(), ..Default::default() },
                Container { id: "2".into(), name: "watchtower".into(), image: "containrrr/watchtower:latest".into(), state: "running".into(), status: "Up 5d".into(), ports: vec!["8080/tcp".into()], ..Default::default() },
                Container { id: "3".into(), name: "velum-server".into(), image: "velum-server:latest".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
                Container { id: "4".into(), name: "silent-bg".into(), image: "custom/runner-x:1".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
                Container { id: "5".into(), name: "redis-exporter".into(), image: "oliver006/redis_exporter:v1".into(), state: "running".into(), status: "Up 5d".into(), ports: vec!["9121/tcp".into()], ..Default::default() },
            ],
            ..Default::default()
        };
        let g = build_graph(&snap, &AppsSnapshot::default(), None, &probe, TopoFilter::All);
        let lane_of = |name: &str| g.nodes.iter().find(|n| n.name == name).unwrap().lane;
        assert_eq!(lane_of("openresty"), TopoLane::Web);
        assert_eq!(lane_of("watchtower"), TopoLane::Worker);
        assert_eq!(lane_of("velum-server"), TopoLane::Internal);
        assert_eq!(lane_of("silent-bg"), TopoLane::Worker);
        assert_eq!(lane_of("redis-exporter"), TopoLane::Worker);
    }

    #[test]
    fn host_network_ss_probe_links_openresty_and_bypass_edges_clear_lane_frames() {
        let raw = concat!(
            "@@CT\n",
            "/otter-openresty\t0\tfalse\t\t10\thost=|\t\t\n",
            "/velum-server\t0\tfalse\t\t20\thost=|\t\t\n",
            "/postgresql\t0\tfalse\t\t30\tbridge=172.17.0.3|;\t\t\n",
            "@@PB\n",
            "/postgresql\t127.0.0.1:5432->5432/tcp;\n",
            "@@TCP\n",
            "@NS\tpid:[111]\totter-openresty\n",
            "@NS\tpid:[222]\tvelum-server\n",
            "@HL\tpid:[111]\t0.0.0.0:80\n",
            "@HL\tpid:[222]\t[::]:8080\n",
            "@HE\tpid:[222]\t127.0.0.1:5432\n",
        );
        let probe = parse_probe(raw);
        assert_eq!(probe.by_name["velum-server"].host_listen_ports, vec![8080]);
        assert!(probe.by_name["otter-openresty"].tcp_peers.is_empty());

        let snap = Snapshot {
            containers: vec![
                Container { id: "1".into(), name: "otter-openresty".into(), image: "openresty/openresty:alpine".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
                Container { id: "2".into(), name: "velum-server".into(), image: "velum-server:latest".into(), state: "running".into(), status: "Up 5d".into(), ..Default::default() },
                Container { id: "3".into(), name: "postgresql".into(), image: "postgres:18-alpine".into(), state: "running".into(), status: "Up 5d".into(), publish: crate::docker::parse_publish("127.0.0.1:5432->5432/tcp"), ..Default::default() },
            ],
            ..Default::default()
        };
        let mut ws = crate::web::WebState::default();
        ws.sites.push(crate::web::SiteEntry {
            file: "velum.conf".into(),
            enabled: true,
            spec: None,
            modified: false,
            from_conf: false,
            lost: vec![],
            text: "server {\n  server_name velum.example.com;\n  location / { proxy_pass http://127.0.0.1:8080; }\n}\n".into(),
            sha256: None,
        });
        let g = build_graph(&snap, &AppsSnapshot::default(), Some(&ws), &probe, TopoFilter::All);
        assert!(g.edges.iter().any(|e| e.from == "ct:otter-openresty" && e.to == "ct:velum-server" && e.kind == TopoEdgeKind::Declared));
        assert!(g.edges.iter().any(|e| e.from == "ct:velum-server" && e.to == "ct:postgresql" && e.kind == TopoEdgeKind::Declared));
        assert!(!g.edges.iter().any(|e| e.from == "ct:otter-openresty" && e.to == "ct:postgresql"));

        // 验证跨泳道顶部/底部穿行边不压过中间泳道边框
        let g2 = TopoGraph {
            nodes: vec![
                TopoNode { id: "w".into(), name: "web".into(), subtitle: "".into(), listen_line: None, group_label: None, lane: TopoLane::Web, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "nginx".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], updating: None },
                TopoNode { id: "i".into(), name: "api".into(), subtitle: "".into(), listen_line: None, group_label: None, lane: TopoLane::Internal, kind: TopoKind::Standalone, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "api".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], updating: None },
                TopoNode { id: "d".into(), name: "db".into(), subtitle: "".into(), listen_line: None, group_label: None, lane: TopoLane::Data, kind: TopoKind::Database { engine: "Postgres".into() }, health: TopoHealth::Ok, status_word: "运行中".into(), issue: None, ready: 1, desired: 1, image: "postgres:16".into(), domains: vec![], host_ports: vec![], networks: vec![], volumes: vec![], replicas: vec![], updating: None },
            ],
            edges: vec![TopoEdge { id: "e1".into(), from: "w".into(), to: "d".into(), kind: TopoEdgeKind::Declared, evidence: "test".into(), traffic: EdgeTraffic::default() }],
        };
        let l = layout_graph(&g2);
        let mid_frame = l.frames.iter().find(|f| f.lane == TopoLane::Internal).unwrap();
        let pass_y = l.edges[0]
            .segs
            .iter()
            .filter_map(|s| match *s {
                PathSeg::Line(a, b) if (a.y - b.y).abs() < 0.5 && (b.x - a.x).abs() > mid_frame.w * 0.5 => Some(a.y),
                _ => None,
            })
            .next()
            .expect("expected horizontal bypass segment");
        assert!(pass_y < mid_frame.y || pass_y > mid_frame.y + mid_frame.h, "pass_y={pass_y} collided with frame {}..{}", mid_frame.y, mid_frame.y + mid_frame.h);

        // 验证反向跨泳道边（Data -> Web）同样绕行中间泳道外缘走廊，不穿透中间泳道框
        let g3 = TopoGraph {
            nodes: g2.nodes.clone(),
            edges: vec![TopoEdge { id: "e_rev".into(), from: "d".into(), to: "w".into(), kind: TopoEdgeKind::Declared, evidence: "rev".into(), traffic: EdgeTraffic::default() }],
        };
        let l3 = layout_graph(&g3);
        let mid_frame3 = l3.frames.iter().find(|f| f.lane == TopoLane::Internal).unwrap();
        let rev_pass_y = l3.edges[0]
            .segs
            .iter()
            .filter_map(|s| match *s {
                PathSeg::Line(a, b) if (a.y - b.y).abs() < 0.5 && (b.x - a.x).abs() > mid_frame3.w * 0.5 => Some(a.y),
                _ => None,
            })
            .next()
            .expect("expected reverse horizontal bypass segment");
        assert!(
            rev_pass_y < mid_frame3.y || rev_pass_y > mid_frame3.y + mid_frame3.h,
            "rev_pass_y={rev_pass_y} collided with frame {}..{}",
            mid_frame3.y,
            mid_frame3.y + mid_frame3.h
        );
    }

    #[test]
    fn parse_probe_accepts_helper_topo_json() {
        let json = r#"{"ts_ms":1700000000000,"elapsed_us":1840,"containers":[{"name":"velum-server","restarts":1,"oom_killed":false,"health":"healthy","networks":["host"],"ips":[],"aliases":[],"mounts":[["bind","/data","/data"]],"env":["DB_URL=postgres://u:p@127.0.0.1:5432/v"],"port_bindings":[],"listen_ports":[8080],"host_listen_ports":[8080],"tcp_peers":[["127.0.0.1",5432,6,120000,980000]],"net_rx_bytes":500,"net_tx_bytes":700}],"web_traffic":[{"site":"velum.example.com","reqs_60s":120,"bytes_60s":2400000,"err5xx_60s":0,"reqs_5m":500,"bytes_5m":9000000}]}"#;
        let p = parse_probe(json);
        let c = &p.by_name["velum-server"];
        assert_eq!(c.restarts, 1);
        assert_eq!(c.health, "healthy");
        assert_eq!(c.host_listen_ports, vec![8080]);
        assert_eq!(
            c.tcp_peers,
            vec![TcpPeerMetric { ip: "127.0.0.1".into(), port: 5432, conns: 6, tx_bytes: 120000, rx_bytes: 980000, rtt_us: 0, time_wait: 0, retrans: 0 }]
        );
        assert_eq!(c.env_ports, vec![("DB_URL".into(), 5432)]);
        assert_eq!(p.web_traffic["velum.example.com"].reqs_60s, 120);
        assert_eq!(p.web_traffic["velum.example.com"].bytes_60s, 2400000);
    }

    #[test]
    fn traffic_probe_script_is_valid_sh() {
        let s = traffic_probe_script();
        assert!(s.contains("--traffic-only"));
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
        assert!(out.status.success(), "traffic_probe_script syntax error: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn merge_traffic_probe_updates_metrics_and_preserves_topology_fields() {
        let full_json = r#"{"ts_ms":1000,"containers":[{"name":"api","networks":["app-net"],"ips":["172.18.0.2"],"aliases":["api"],"mounts":[["volume","data","/data"]],"env":["DB_HOST=pg"],"port_bindings":[["127.0.0.1",8080,"8080"]],"listen_ports":[8080],"host_listen_ports":[],"tcp_peers":[["172.18.0.3",5432,2,1000,2000,400]],"net_rx_bytes":100,"net_tx_bytes":200},{"name":"worker","networks":["app-net"],"ips":["172.18.0.4"],"aliases":[],"mounts":[],"env":[],"port_bindings":[],"listen_ports":[],"host_listen_ports":[],"tcp_peers":[["172.18.0.3",5432,1,500,500,800]],"net_rx_bytes":10,"net_tx_bytes":20}],"web_traffic":[{"site":"example.com","reqs_60s":10,"bytes_60s":5000,"err5xx_60s":0,"reqs_5m":50,"bytes_5m":25000}]}"#;
        let mut base = parse_probe(full_json);
        assert_eq!(base.ts_ms, 1000);
        assert_eq!(base.by_name["api"].tcp_peers[0].rtt_us, 400);

        // 非法或空输出返回 false 且不破坏原数据
        assert!(!merge_traffic_probe(&mut base, ""));
        assert!(!merge_traffic_probe(&mut base, "not json"));
        assert_eq!(base.by_name["worker"].tcp_peers.len(), 1);

        // 合并 --traffic-only JSON：api 更新新 peer 与 rtt_us，worker 未出现在新连接中则 tcp_peers 被清空，拓扑结构字段完好保留
        let delta_json = r#"{"ts_ms":2000,"containers":[{"name":"api","tcp_peers":[["172.18.0.3",5432,4,5000,9000,650]],"net_rx_bytes":999,"net_tx_bytes":888}],"web_traffic":[{"site":"example.com","reqs_60s":25,"bytes_60s":12000,"err5xx_60s":1,"reqs_5m":60,"bytes_5m":30000}]}"#;
        assert!(merge_traffic_probe(&mut base, delta_json));
        assert_eq!(base.ts_ms, 2000);
        assert_eq!(base.web_traffic["example.com"].reqs_60s, 25);
        assert_eq!(base.web_traffic["example.com"].err5xx_60s, 1);

        let api = &base.by_name["api"];
        assert_eq!(api.networks, vec!["app-net"]);
        assert_eq!(api.ips, vec!["172.18.0.2"]);
        assert_eq!(api.aliases, vec!["api"]);
        assert_eq!(api.mounts, vec![("volume".into(), "data".into(), "/data".into())]);
        assert_eq!(api.listen_ports, vec![8080]);
        assert_eq!(api.port_bindings, vec![("127.0.0.1".into(), 8080, "8080".into())]);
        assert_eq!(api.net_rx_bytes, 999);
        assert_eq!(api.net_tx_bytes, 888);
        assert_eq!(
            api.tcp_peers,
            vec![TcpPeerMetric { ip: "172.18.0.3".into(), port: 5432, conns: 4, tx_bytes: 5000, rx_bytes: 9000, rtt_us: 650, time_wait: 0, retrans: 0 }]
        );
        // worker 的已断开连接被清空
        assert!(base.by_name["worker"].tcp_peers.is_empty());
    }

    #[test]
    fn build_graph_aggregates_tx_rx_weighted_rtt_and_apply_edge_rates() {
        let json = r#"{"ts_ms":3000,"containers":[{"name":"api-1","networks":["app"],"ips":["172.18.0.2"],"aliases":[],"mounts":[],"env":[],"port_bindings":[],"listen_ports":[8080],"host_listen_ports":[],"tcp_peers":[["172.18.0.9",5432,3,3000,6000,400],["172.18.0.9",5432,1,1000,2000,1200]],"net_rx_bytes":0,"net_tx_bytes":0},{"name":"pg","networks":["app"],"ips":["172.18.0.9"],"aliases":[],"mounts":[],"env":[],"port_bindings":[],"listen_ports":[5432],"host_listen_ports":[],"tcp_peers":[],"net_rx_bytes":0,"net_tx_bytes":0}],"web_traffic":[]}"#;
        let probe = parse_probe(json);
        let snap = Snapshot {
            containers: vec![
                Container { id: "1".into(), name: "api-1".into(), image: "my-api:1".into(), state: "running".into(), status: "Up 1h".into(), ..Default::default() },
                Container { id: "2".into(), name: "pg".into(), image: "postgres:16".into(), state: "running".into(), status: "Up 1h".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let mut g = build_graph(&snap, &AppsSnapshot::default(), None, &probe, TopoFilter::All);
        let edge = g.edges.iter().find(|e| e.from == "ct:api-1" && e.to == "ct:pg").unwrap();
        assert_eq!(edge.traffic.active_conns, 4);
        assert_eq!(edge.traffic.tx_bytes, 4000);
        assert_eq!(edge.traffic.rx_bytes, 8000);
        assert_eq!(edge.traffic.total_bytes, 12000);
        // 加权平均 RTT: (400*3 + 1200*1) / 4 = 600 us = 0.6 ms
        let rtt = edge.traffic.rtt_ms.expect("rtt_ms");
        assert!((rtt - 0.6).abs() < 1e-4, "expected 0.6 ms, got {rtt}");

        let mut rates = HashMap::new();
        rates.insert(
            ("ct:api-1".into(), "ct:pg".into()),
            EdgeRateSnapshot { total_bps: 2048.0, tx_bps: 512.0, rx_bps: 1536.0 },
        );
        apply_edge_rates(&mut g, &rates);
        let edge = g.edges.iter().find(|e| e.from == "ct:api-1" && e.to == "ct:pg").unwrap();
        assert_eq!(edge.traffic.bytes_per_sec, 2048.0);
        assert_eq!(edge.traffic.tx_bytes_per_sec, 512.0);
        assert_eq!(edge.traffic.rx_bytes_per_sec, 1536.0);
        assert!(edge.traffic.intensity > 0.0);

        assert_eq!(format_rtt_ms(0.05), "< 0.1 ms");
        assert_eq!(format_rtt_ms(0.42), "0.4 ms");
        assert_eq!(format_rtt_ms(12.4), "12 ms");
        assert_eq!(format_bytes_short(1536), "1.5 KB");
    }

    #[test]
    fn traefik_labels_link_gateway_and_populate_domains() {
        let json = r#"{"ts_ms":4000,"containers":[{"name":"traefik","networks":["proxy"],"ips":["172.20.0.2"],"aliases":[],"mounts":[],"env":[],"port_bindings":[["0.0.0.0",80,"80"]],"listen_ports":[80],"host_listen_ports":[],"tcp_peers":[],"net_rx_bytes":0,"net_tx_bytes":0,"traefik_enabled":false,"traefik_hosts":[]},{"name":"gitlab","networks":["proxy"],"ips":["172.20.0.3"],"aliases":[],"mounts":[],"env":[],"port_bindings":[["0.0.0.0",180,"80"]],"listen_ports":[80],"host_listen_ports":[],"tcp_peers":[],"net_rx_bytes":0,"net_tx_bytes":0,"traefik_enabled":true,"traefik_hosts":["git.example.com"]},{"name":"rsshub","networks":["bridge"],"ips":["172.17.0.5"],"aliases":[],"mounts":[],"env":[],"port_bindings":[["0.0.0.0",1200,"1200"]],"listen_ports":[1200],"host_listen_ports":[],"tcp_peers":[],"net_rx_bytes":0,"net_tx_bytes":0,"traefik_enabled":false,"traefik_hosts":[]}],"web_traffic":[]}"#;
        let probe = parse_probe(json);
        let snap = Snapshot {
            containers: vec![
                Container { id: "1".into(), name: "traefik".into(), image: "traefik:v2.11".into(), state: "running".into(), status: "Up 1h".into(), ..Default::default() },
                Container { id: "2".into(), name: "gitlab".into(), image: "gitlab/gitlab-ce:latest".into(), state: "running".into(), status: "Up 1h".into(), ..Default::default() },
                Container { id: "3".into(), name: "rsshub".into(), image: "diygod/rsshub:latest".into(), state: "running".into(), status: "Up 1h".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let g = build_graph(&snap, &AppsSnapshot::default(), None, &probe, TopoFilter::All);
        let gitlab = g.nodes.iter().find(|n| n.name == "gitlab").unwrap();
        assert_eq!(gitlab.lane, TopoLane::Internal);
        assert_eq!(gitlab.domains, vec!["git.example.com"]);
        let edge = g.edges.iter().find(|e| e.from == "ct:traefik" && e.to == "ct:gitlab").expect("traefik -> gitlab edge");
        assert_eq!(edge.kind, TopoEdgeKind::Declared);
        assert!(edge.evidence.contains("git.example.com"));
        assert!(!g.edges.iter().any(|e| e.from == "ct:traefik" && e.to == "ct:rsshub"));
    }
}

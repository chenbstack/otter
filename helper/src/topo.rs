//! `otter-helper topo`：一次性只读采集服务器拓扑与实时流量探针数据。
//!
//! 全部在单进程内纯 Rust 完成（不依赖 `docker` CLI、`ss`、`awk`）：
//! 1. 通过 `/var/run/docker.sock` 直接读取全部容器的详细配置（网络/IP/别名/挂载/PortBindings/重启/OOM/健康/非敏感环境变量）；
//! 2. 直接读取 `/proc/<pid>/net/tcp{,6}` + Linux `NETLINK_SOCK_DIAG` (`tcp_info`)：
//!    - 统计每对 `(remote_ip, remote_port)` 的活跃 `ESTABLISHED` 连接数及累计收发字节数（`tcpi_bytes_acked` / `tcpi_bytes_received`）；
//!    - `host` 网络容器按 `/proc/<pid>/ns/pid` + `/proc/<pid>/fd` socket inode 精确归属，杜绝宿主机其他进程串台；
//! 3. 轻量读取 OpenResty / Nginx 站点 `access_log` 末尾（单文件最多 256 KB），统计最近 60s 与 5m 的请求量、字节吞吐与 5xx 异常数；
//! 4. 输出单行 JSON 到标准输出（永不输出敏感密码/密钥环境变量）。

use crate::docker_sock::DockerSock;
use crate::util::{R, op};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_TAIL_BYTES: u64 = 256 * 1024;

#[derive(Default)]
struct PeerStat {
    conns: u32,
    time_wait: u32,
    tx_bytes: u64,
    rx_bytes: u64,
    retrans: u32,
    rtt_us_sum: u64,
    rtt_samples: u32,
}

impl PeerStat {
    fn record(&mut self, tx: u64, rx: u64, rtt_us: u32, retrans: u32) {
        self.conns = self.conns.saturating_add(1);
        self.tx_bytes = self.tx_bytes.saturating_add(tx);
        self.rx_bytes = self.rx_bytes.saturating_add(rx);
        self.retrans = self.retrans.saturating_add(retrans);
        if rtt_us > 0 {
            self.rtt_us_sum = self.rtt_us_sum.saturating_add(rtt_us as u64);
            self.rtt_samples = self.rtt_samples.saturating_add(1);
        }
    }

    fn record_time_wait(&mut self) {
        self.time_wait = self.time_wait.saturating_add(1);
    }

    fn avg_rtt_us(&self) -> u32 {
        if self.rtt_samples > 0 {
            (self.rtt_us_sum / self.rtt_samples as u64) as u32
        } else {
            0
        }
    }
}

#[derive(Default, Debug)]
struct DbPeerMetric {
    ip: String,
    db: String,
    active: u32,
    idle: u32,
    idle_tx: u32,
    lock_wait: u32,
    slow_ms: u32,
    slow_sql: String,
}

#[derive(Default, Debug)]
struct DbInstanceMetric {
    container: String,
    engine: String,
    max_conns: u32,
    total_conns: u32,
    hit_permille: Option<u32>,
    peers: Vec<DbPeerMetric>,
}

struct CtRaw {
    name: String,
    image: String,
    restarts: u32,
    oom_killed: bool,
    health: String,
    pid: u32,
    network_mode: String,
    networks: Vec<String>,
    ips: Vec<String>,
    aliases: Vec<String>,
    mounts: Vec<(String, String, String)>,
    env: Vec<String>,
    port_bindings: Vec<(String, u16, String)>,
    listen_ports: Vec<u16>,
    host_listen_ports: Vec<u16>,
    tcp_peers: BTreeMap<(String, u16), PeerStat>,
    net_rx_bytes: u64,
    net_tx_bytes: u64,
    traefik_enabled: bool,
    traefik_hosts: Vec<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct SiteTraffic {
    reqs_60s: u32,
    bytes_60s: u64,
    s2xx_60s: u32,
    s3xx_60s: u32,
    s4xx_60s: u32,
    err5xx_60s: u32,
    reqs_5m: u32,
    bytes_5m: u64,
    s2xx_5m: u32,
    s3xx_5m: u32,
    s4xx_5m: u32,
    err5xx_5m: u32,
    long_60s: u32,
    long_5m: u32,
    lat_60s: Vec<u32>,
    lat_5m: Vec<u32>,
    max_60s: (u32, Option<String>),
    max_5m: (u32, Option<String>),
}

impl SiteTraffic {
    fn summarize_latency(&self) -> (Option<u32>, Option<u32>, Option<u32>, Option<u32>, Option<&str>) {
        let (samples, max_info) = if !self.lat_60s.is_empty() {
            (&self.lat_60s, &self.max_60s)
        } else if !self.lat_5m.is_empty() {
            (&self.lat_5m, &self.max_5m)
        } else {
            return (None, None, None, None, None);
        };
        let mut sorted = samples.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let sum: u64 = sorted.iter().map(|&v| v as u64).sum();
        let avg = (sum / n as u64) as u32;
        let p50 = sorted[((n * 50).div_ceil(100)).saturating_sub(1).min(n - 1)];
        let p95 = sorted[((n * 95).div_ceil(100)).saturating_sub(1).min(n - 1)];
        let max_ms = *sorted.last().unwrap_or(&0);
        let slow = if max_ms >= 300 { max_info.1.as_deref() } else { None };
        (Some(avg), Some(p50), Some(p95), Some(max_ms), slow)
    }

    fn status_counts(&self) -> (u32, u32, u32, u32) {
        if self.reqs_60s > 0 {
            (self.s2xx_60s, self.s3xx_60s, self.s4xx_60s, self.err5xx_60s)
        } else {
            (self.s2xx_5m, self.s3xx_5m, self.s4xx_5m, self.err5xx_5m)
        }
    }

    fn long_reqs(&self) -> u32 {
        if self.reqs_60s > 0 { self.long_60s } else { self.long_5m }
    }
}

fn is_long_lived_request(status: u16, rt_ms: u32, req_path: Option<&str>) -> bool {
    if status == 101 {
        return true;
    }
    if status / 100 == 2 && rt_ms >= 5_000 {
        if let Some(p) = req_path {
            let low = p.to_ascii_lowercase();
            return ["/poll", "longpoll", "/sse", "/stream", "/events", "/ws", "/watch", "/subscribe"]
                .iter()
                .any(|kw| low.contains(kw));
        }
    }
    false
}

pub fn run(sock_path: &str, timeout_secs: u64, traffic_only: bool) -> R<()> {
    let t0 = Instant::now();
    let sock = DockerSock::new(sock_path);
    let timeout = Duration::from_secs(timeout_secs.clamp(3, 60));

    let list_path = if traffic_only { "/containers/json" } else { "/containers/json?all=1" };
    let list_resp = sock.get(list_path, &[], timeout)?;
    if list_resp.status >= 400 {
        return Err(op(format!("列出容器失败: {}", list_resp.error_message())));
    }
    let list_json = list_resp.json()?;
    let items = list_json.as_array().ok_or_else(|| op("Docker /containers/json 返回非数组"))?;

    let mut cts: Vec<CtRaw> = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str) else { continue };
        let Ok(resp) = sock.get(&format!("/containers/{id}/json"), &[], timeout) else { continue };
        if resp.status >= 400 {
            continue;
        }
        let Ok(v) = resp.json() else { continue };
        if let Some(ct) = parse_inspect_json(&v, traffic_only) {
            cts.push(ct);
        }
    }

    // 读取 /proc 与 NETLINK_SOCK_DIAG 获取实时 TCP 监听端口、连接数、单连接字节吞吐及 RTT
    collect_proc_sockets(&mut cts);

    // 轻量读取 OpenResty / Nginx 站点访问日志末尾，汇总最近 60s / 5m 流量
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let web_traffic = collect_web_traffic(&cts, now_unix);
    let db_metrics = collect_db_metrics(&cts);
    let updating = collect_updating(now_unix);
    let gw_routes = if traffic_only { Vec::new() } else { collect_nginx_proxy_routes(&cts) };

    let ts_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let payload = build_output_payload(cts, web_traffic, db_metrics, updating, gw_routes, ts_ms, t0.elapsed().as_micros() as u64, traffic_only);
    println!("{payload}");
    Ok(())
}

fn build_output_payload(
    cts: Vec<CtRaw>,
    web_traffic: BTreeMap<String, SiteTraffic>,
    db_metrics: Vec<DbInstanceMetric>,
    updating: BTreeMap<String, String>,
    gw_routes: Vec<(String, String, String)>,
    ts_ms: u64,
    elapsed_us: u64,
    traffic_only: bool,
) -> Value {
    let out_cts: Vec<Value> = cts
        .into_iter()
        .map(|c| {
            let tcp_peers: Vec<Value> = c
                .tcp_peers
                .into_iter()
                .map(|((ip, p), st)| json!([ip, p, st.conns, st.tx_bytes, st.rx_bytes, st.avg_rtt_us(), st.time_wait, st.retrans]))
                .collect();
            if traffic_only {
                json!({
                    "name": c.name,
                    "tcp_peers": tcp_peers,
                    "net_rx_bytes": c.net_rx_bytes,
                    "net_tx_bytes": c.net_tx_bytes,
                })
            } else {
                let mounts: Vec<Value> = c.mounts.into_iter().map(|(t, s, d)| json!([t, s, d])).collect();
                let port_bindings: Vec<Value> = c.port_bindings.into_iter().map(|(ip, hp, cp)| json!([ip, hp, cp])).collect();
                json!({
                    "name": c.name,
                    "restarts": c.restarts,
                    "oom_killed": c.oom_killed,
                    "health": c.health,
                    "networks": c.networks,
                    "ips": c.ips,
                    "aliases": c.aliases,
                    "mounts": mounts,
                    "env": c.env,
                    "port_bindings": port_bindings,
                    "listen_ports": c.listen_ports,
                    "host_listen_ports": c.host_listen_ports,
                    "tcp_peers": tcp_peers,
                    "net_rx_bytes": c.net_rx_bytes,
                    "net_tx_bytes": c.net_tx_bytes,
                    "traefik_enabled": c.traefik_enabled,
                    "traefik_hosts": c.traefik_hosts,
                })
            }
        })
        .collect();

    let out_web: Vec<Value> = web_traffic
        .into_iter()
        .map(|(site, st)| {
            let (s2xx, s3xx, s4xx, s5xx) = st.status_counts();
            let (avg_ms, p50_ms, p95_ms, max_ms, slow_req) = st.summarize_latency();
            let mut obj = serde_json::Map::new();
            obj.insert("site".into(), json!(site));
            obj.insert("reqs_60s".into(), json!(st.reqs_60s));
            obj.insert("bytes_60s".into(), json!(st.bytes_60s));
            obj.insert("err5xx_60s".into(), json!(st.err5xx_60s));
            obj.insert("reqs_5m".into(), json!(st.reqs_5m));
            obj.insert("bytes_5m".into(), json!(st.bytes_5m));
            obj.insert("s2xx".into(), json!(s2xx));
            obj.insert("s3xx".into(), json!(s3xx));
            obj.insert("s4xx".into(), json!(s4xx));
            obj.insert("s5xx".into(), json!(s5xx));
            let lr = st.long_reqs();
            if lr > 0 {
                obj.insert("long_reqs".into(), json!(lr));
            }
            if let Some(v) = avg_ms {
                obj.insert("avg_ms".into(), json!(v));
            }
            if let Some(v) = p50_ms {
                obj.insert("p50_ms".into(), json!(v));
            }
            if let Some(v) = p95_ms {
                obj.insert("p95_ms".into(), json!(v));
            }
            if let Some(v) = max_ms {
                obj.insert("max_ms".into(), json!(v));
            }
            if let Some(s) = slow_req {
                obj.insert("slow_req".into(), json!(s));
            }
            Value::Object(obj)
        })
        .collect();

    let out_db: Vec<Value> = db_metrics
        .into_iter()
        .map(|m| {
            let peers: Vec<Value> = m
                .peers
                .into_iter()
                .map(|p| {
                    let mut po = serde_json::Map::new();
                    po.insert("ip".into(), json!(p.ip));
                    if !p.db.is_empty() {
                        po.insert("db".into(), json!(p.db));
                    }
                    po.insert("active".into(), json!(p.active));
                    po.insert("idle".into(), json!(p.idle));
                    if p.idle_tx > 0 {
                        po.insert("idle_tx".into(), json!(p.idle_tx));
                    }
                    if p.lock_wait > 0 {
                        po.insert("lock_wait".into(), json!(p.lock_wait));
                    }
                    if p.slow_ms >= 1000 && !p.slow_sql.is_empty() {
                        po.insert("slow_ms".into(), json!(p.slow_ms));
                        po.insert("slow_sql".into(), json!(p.slow_sql));
                    }
                    Value::Object(po)
                })
                .collect();
            let mut obj = serde_json::Map::new();
            obj.insert("container".into(), json!(m.container));
            obj.insert("engine".into(), json!(m.engine));
            obj.insert("max_conns".into(), json!(m.max_conns));
            obj.insert("total_conns".into(), json!(m.total_conns));
            if let Some(h) = m.hit_permille {
                obj.insert("hit_permille".into(), json!(h));
            }
            obj.insert("peers".into(), Value::Array(peers));
            Value::Object(obj)
        })
        .collect();

    if traffic_only {
        json!({
            "traffic_only": true,
            "ts_ms": ts_ms,
            "elapsed_us": elapsed_us,
            "containers": out_cts,
            "web_traffic": out_web,
            "db_metrics": out_db,
            "updating": updating,
        })
    } else {
        let out_gw_routes: Vec<Value> = gw_routes
            .into_iter()
            .map(|(gw, dom, target)| json!([gw, dom, target]))
            .collect();
        json!({
            "ts_ms": ts_ms,
            "elapsed_us": elapsed_us,
            "containers": out_cts,
            "web_traffic": out_web,
            "db_metrics": out_db,
            "updating": updating,
            "gw_routes": out_gw_routes,
        })
    }
}

/// 扫描 `/var/lib/otter/updating/*.json`，返回当前仍在进行的容器镜像更新阶段（`pulling`/`starting`/`switching`）。
/// 校验时间不超过 15 分钟且对应 PID 仍在 `/proc/<pid>` 存活，失效文件自动清理。
fn collect_updating(now_unix: i64) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir("/var/lib/otter/updating") else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
        let pid = v.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let expired = ts <= 0 || now_unix.saturating_sub(ts) > 900;
        let dead_pid = pid > 0 && !Path::new(&format!("/proc/{pid}")).exists();
        if expired || dead_pid {
            let _ = fs::remove_file(&path);
            continue;
        }
        let container = v.get("container").and_then(Value::as_str).unwrap_or("").trim();
        let stage = v.get("stage").and_then(Value::as_str).unwrap_or("updating").trim();
        if !container.is_empty() {
            out.insert(container.to_string(), stage.to_string());
        }
    }
    out
}

/// 扫描 OpenResty / Nginx 网关容器挂载的站点配置（含 1Panel 的 `include /www/sites/*/proxy/*.conf` 一层展开），
/// 提取 `(gateway_container_name, domain, proxy_pass_target)`。
fn collect_nginx_proxy_routes(cts: &[CtRaw]) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();

    for c in cts {
        let img = c.image.to_ascii_lowercase();
        let nm = c.name.to_ascii_lowercase();
        let is_ng = img.contains("openresty")
            || img.contains("nginx")
            || nm.contains("openresty")
            || nm.contains("nginx");
        if !is_ng {
            continue;
        }
        // 收集 bind 挂载映射 (host_src, container_dst)，按容器路径长度降序做最长前缀翻译
        let mut bind_mounts: Vec<(&str, &str)> = c
            .mounts
            .iter()
            .filter(|(t, src, dst)| t == "bind" && src.starts_with('/') && dst.starts_with('/'))
            .map(|(_, src, dst)| (src.as_str(), dst.as_str()))
            .collect();
        bind_mounts.sort_by(|a, b| b.1.len().cmp(&a.1.len()));

        // 查找候选配置目录：包含 conf.d / sites-enabled / vhost，或容器内挂到 nginx/conf 下的子目录
        let mut conf_dirs: Vec<PathBuf> = Vec::new();
        for &(src, dst) in &bind_mounts {
            let p = Path::new(src);
            if !p.is_dir() {
                continue;
            }
            let dl = dst.to_ascii_lowercase();
            let sl = src.to_ascii_lowercase();
            if dl.ends_with("/conf.d")
                || dl.ends_with("/sites-enabled")
                || dl.ends_with("/vhost")
                || sl.ends_with("/conf.d")
                || sl.ends_with("/sites-enabled")
                || sl.ends_with("/vhost")
            {
                if !conf_dirs.iter().any(|x| x == p) {
                    conf_dirs.push(p.to_path_buf());
                }
            } else {
                for sub in ["conf.d", "conf/conf.d", "sites-enabled", "vhost"] {
                    let cand = p.join(sub);
                    if cand.is_dir() && !conf_dirs.iter().any(|x| x == &cand) {
                        conf_dirs.push(cand);
                    }
                }
            }
        }

        let mut scanned = 0usize;
        for dir in conf_dirs {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                if scanned >= 64 {
                    break;
                }
                let path = entry.path();
                if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("conf") {
                    continue;
                }
                let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if fname.starts_with("00-default") || fname == "default.conf" {
                    continue;
                }
                scanned += 1;
                let Ok(text) = read_small_text(&path, 128 * 1024) else { continue };
                let fallback_dom = fname.trim_end_matches(".conf").to_string();
                let mut combined = text.clone();
                // 展开一层 include（如 1Panel 的 `include /www/sites/git.puzizi.cn/proxy/*.conf;`）
                for inc in extract_nginx_includes(&text) {
                    for host_file in resolve_include_files(&inc, &bind_mounts) {
                        if let Ok(sub_txt) = read_small_text(&host_file, 64 * 1024) {
                            combined.push('\n');
                            combined.push_str(&sub_txt);
                        }
                    }
                }
                for (dom, target) in parse_nginx_site_proxies(&combined, &fallback_dom) {
                    let key = (c.name.clone(), dom.clone(), target.clone());
                    if seen.insert(key.clone()) {
                        out.push(key);
                    }
                }
            }
        }
    }
    out
}

fn read_small_text(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut buf = Vec::new();
    f.by_ref().take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_nginx_includes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let clean = raw.split('#').next().unwrap_or("");
        for chunk in clean.split(['{', '}', ';']) {
            let line = chunk.trim();
            if let Some(rest) = line.strip_prefix("include") {
                if rest.starts_with(char::is_whitespace) {
                    let pat = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !pat.is_empty() && !pat.contains("mime.types") && !pat.contains("fastcgi") {
                        out.push(pat.to_string());
                    }
                }
            }
        }
    }
    out
}

fn translate_container_path(cpath: &str, bind_mounts: &[(&str, &str)]) -> Option<PathBuf> {
    for &(src, dst) in bind_mounts {
        let dst_trim = dst.trim_end_matches('/');
        if cpath == dst_trim {
            return Some(PathBuf::from(src));
        }
        if let Some(rest) = cpath.strip_prefix(dst_trim) {
            if let Some(rel) = rest.strip_prefix('/') {
                return Some(Path::new(src).join(rel));
            }
        }
    }
    if Path::new(cpath).exists() {
        Some(PathBuf::from(cpath))
    } else {
        None
    }
}

fn resolve_include_files(pattern: &str, bind_mounts: &[(&str, &str)]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(star) = pattern.find('*') {
        let dir_part = pattern[..star].trim_end_matches('/');
        let suffix = &pattern[star + 1..];
        let Some(host_dir) = translate_container_path(dir_part, bind_mounts) else { return files };
        let Ok(entries) = fs::read_dir(&host_dir) else { return files };
        for entry in entries.flatten().take(16) {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if suffix.is_empty() || name.ends_with(suffix) {
                        files.push(p);
                    }
                }
            }
        }
    } else if let Some(host_file) = translate_container_path(pattern, bind_mounts) {
        if host_file.is_file() {
            files.push(host_file);
        }
    }
    files
}

fn parse_nginx_site_proxies(text: &str, fallback_dom: &str) -> Vec<(String, String)> {
    let mut cur_dom = String::new();
    let mut upstreams: HashMap<String, Vec<String>> = HashMap::new();
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut in_upstream: Option<String> = None;
    let mut raw_targets: Vec<(String, String)> = Vec::new();

    for raw in text.lines() {
        let clean = raw.split('#').next().unwrap_or("");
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
                                upstreams.entry(uname).or_default().push(addr.to_string());
                            }
                        }
                        continue;
                    }
                }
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
                if let Some(d) = rest.split_whitespace().find(|s| !s.is_empty() && *s != "_") {
                    cur_dom = d.to_string();
                }
            } else if let Some(rest) = line.strip_prefix("set") {
                if rest.starts_with(char::is_whitespace) {
                    let mut parts = rest.trim().split_whitespace();
                    if let (Some(var), Some(val)) = (parts.next(), parts.next()) {
                        if var.starts_with('$') {
                            vars.insert(var.to_string(), val.trim_matches(['"', '\'']).to_string());
                        }
                    }
                }
            } else if let Some(rest) = line.strip_prefix("proxy_pass") {
                let raw_t = rest.trim();
                let resolved = if raw_t.starts_with('$') {
                    vars.get(raw_t).map(String::as_str).unwrap_or("")
                } else {
                    raw_t
                };
                if !resolved.is_empty() && !resolved.starts_with('$') {
                    let dom = if cur_dom.is_empty() { fallback_dom.to_string() } else { cur_dom.clone() };
                    raw_targets.push((dom, resolved.to_string()));
                }
            }
        }
        if clean.contains('}') {
            in_upstream = None;
        }
    }

    let mut out = Vec::new();
    for (dom, t) in raw_targets {
        let bare = t
            .trim_start_matches("http://")
            .trim_start_matches("https://")
            .split('/')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("");
        if let Some(addrs) = upstreams.get(bare) {
            for a in addrs {
                out.push((dom.clone(), a.clone()));
            }
        } else {
            out.push((dom, t));
        }
    }
    out
}

fn parse_inspect_json(v: &Value, traffic_only: bool) -> Option<CtRaw> {
    let name = v.get("Name").and_then(Value::as_str)?.trim().trim_start_matches('/').to_string();
    if name.is_empty() {
        return None;
    }
    let image = v.get("Config").and_then(|c| c.get("Image")).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let state = v.get("State");
    let pid = state.and_then(|s| s.get("Pid")).and_then(Value::as_u64).unwrap_or(0) as u32;
    let hc = v.get("HostConfig");
    let network_mode = hc.and_then(|h| h.get("NetworkMode")).and_then(Value::as_str).unwrap_or("").to_string();

    let mut mounts = Vec::new();
    let need_mounts = !traffic_only || is_gateway_name_or_image(&name, &image);
    if need_mounts {
        if let Some(arr) = v.get("Mounts").and_then(Value::as_array) {
            for m in arr {
                let mtype = m.get("Type").and_then(Value::as_str).unwrap_or("bind").trim();
                let src = m
                    .get("Name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| m.get("Source").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim();
                let dst = m.get("Destination").and_then(Value::as_str).unwrap_or("").trim();
                if !dst.is_empty() {
                    mounts.push((mtype.to_string(), src.to_string(), dst.to_string()));
                }
            }
        }
    }

    if traffic_only {
        return Some(CtRaw {
            name,
            image,
            restarts: 0,
            oom_killed: false,
            health: String::new(),
            pid,
            network_mode,
            networks: Vec::new(),
            ips: Vec::new(),
            aliases: Vec::new(),
            mounts,
            env: Vec::new(),
            port_bindings: Vec::new(),
            listen_ports: Vec::new(),
            host_listen_ports: Vec::new(),
            tcp_peers: BTreeMap::new(),
            net_rx_bytes: 0,
            net_tx_bytes: 0,
            traefik_enabled: false,
            traefik_hosts: Vec::new(),
        });
    }

    let restarts = v.get("RestartCount").and_then(Value::as_u64).unwrap_or(0) as u32;
    let oom_killed = state.and_then(|s| s.get("OOMKilled")).and_then(Value::as_bool).unwrap_or(false);
    let health = state
        .and_then(|s| s.get("Health"))
        .and_then(|h| h.get("Status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut networks = Vec::new();
    let mut ips = Vec::new();
    let mut aliases = Vec::new();
    if let Some(nets) = v.get("NetworkSettings").and_then(|n| n.get("Networks")).and_then(Value::as_object) {
        for (net_name, nv) in nets {
            if !net_name.is_empty() && !networks.iter().any(|x| x == net_name) {
                networks.push(net_name.clone());
            }
            if let Some(ip) = nv.get("IPAddress").and_then(Value::as_str) {
                let ip = ip.trim();
                if !ip.is_empty() && !ips.iter().any(|x| x == ip) {
                    ips.push(ip.to_string());
                }
            }
            if let Some(arr) = nv.get("Aliases").and_then(Value::as_array) {
                for a in arr.iter().filter_map(Value::as_str) {
                    let a = a.trim();
                    if !a.is_empty() && !aliases.iter().any(|x| x == a) {
                        aliases.push(a.to_string());
                    }
                }
            }
        }
    }

    let mut env = Vec::new();
    if let Some(arr) = v.get("Config").and_then(|c| c.get("Env")).and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            let Some((k, val)) = item.split_once('=') else { continue };
            let k = k.trim();
            if k.is_empty() || val.len() > 512 || is_sensitive_env_key(k) {
                continue;
            }
            env.push(item.to_string());
        }
    }

    let mut port_bindings = Vec::new();
    if let Some(pbs) = hc.and_then(|h| h.get("PortBindings")).and_then(Value::as_object) {
        for (cport_key, list) in pbs {
            let cport = cport_key.split('/').next().unwrap_or(cport_key).trim().to_string();
            let Some(arr) = list.as_array() else { continue };
            for b in arr {
                let hip = b.get("HostIp").and_then(Value::as_str).unwrap_or("").trim().trim_start_matches('[').trim_end_matches(']').to_string();
                let Ok(hp) = b.get("HostPort").and_then(Value::as_str).unwrap_or("").trim().parse::<u16>() else { continue };
                if hp == 0 {
                    continue;
                }
                let entry = (hip, hp, cport.clone());
                if !port_bindings.contains(&entry) {
                    port_bindings.push(entry);
                }
            }
        }
    }

    let (traefik_enabled, traefik_hosts) = extract_traefik_labels(v.get("Config").and_then(|c| c.get("Labels")).and_then(Value::as_object));

    Some(CtRaw {
        name,
        image,
        restarts,
        oom_killed,
        health,
        pid,
        network_mode,
        networks,
        ips,
        aliases,
        mounts,
        env,
        port_bindings,
        listen_ports: Vec::new(),
        host_listen_ports: Vec::new(),
        tcp_peers: BTreeMap::new(),
        net_rx_bytes: 0,
        net_tx_bytes: 0,
        traefik_enabled,
        traefik_hosts,
    })
}

fn extract_traefik_labels(labels: Option<&serde_json::Map<String, Value>>) -> (bool, Vec<String>) {
    let Some(map) = labels else {
        return (false, Vec::new());
    };
    if let Some(en) = map.get("traefik.enable").and_then(Value::as_str) {
        if en.trim().eq_ignore_ascii_case("false") {
            return (false, Vec::new());
        }
    }
    let mut enabled = map
        .get("traefik.enable")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
    let mut hosts: Vec<String> = Vec::new();
    let mut push_host = |raw: &str| {
        let h = raw.trim().trim_matches(|c| c == '`' || c == '\'' || c == '"').to_ascii_lowercase();
        if !h.is_empty() && h != "*" && h.contains('.') && !hosts.iter().any(|x| x == &h) {
            hosts.push(h);
        }
    };

    for (k, v) in map {
        let Some(val) = v.as_str() else { continue };
        let kl = k.to_ascii_lowercase();
        if (kl.starts_with("traefik.http.routers.") || kl.starts_with("traefik.tcp.routers.")) && kl.ends_with(".rule") {
            enabled = true;
            // 解析 Host(`a.com`, `b.com`) / HostSNI(`a.com`) 等 Traefik v2/v3 规则
            let bytes = val.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                let rem = &val[i..];
                let matched_len = if rem.len() >= 8 && rem[..8].eq_ignore_ascii_case("hostsni(") {
                    Some(8)
                } else if rem.len() >= 5 && rem[..5].eq_ignore_ascii_case("host(") {
                    Some(5)
                } else {
                    None
                };
                if let Some(mlen) = matched_len {
                    let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                    if prev_ok {
                        let start = i + mlen;
                        if let Some(end_rel) = val[start..].find(')') {
                            for part in val[start..start + end_rel].split(',') {
                                push_host(part);
                            }
                            i = start + end_rel + 1;
                            continue;
                        }
                    }
                }
                i += 1;
            }
        } else if kl == "traefik.frontend.rule" {
            enabled = true;
            for seg in val.split(';') {
                if let Some(rest) = seg.trim().strip_prefix("Host:").or_else(|| seg.trim().strip_prefix("host:")) {
                    for part in rest.split(',') {
                        push_host(part);
                    }
                }
            }
        }
    }
    (enabled, hosts)
}

fn is_sensitive_env_key(k: &str) -> bool {
    let u = k.to_ascii_uppercase();
    if u.ends_with("_URL")
        || u.ends_with("_URI")
        || u.ends_with("_DSN")
        || u.ends_with("_HOST")
        || u.ends_with("_HOSTS")
        || u.ends_with("_ADDR")
        || u.ends_with("_ENDPOINT")
        || u.ends_with("_PORT")
    {
        return false;
    }
    ["PASSWORD", "PASSWD", "SECRET", "TOKEN", "PRIVATE", "API_KEY", "APIKEY", "CERT", "CREDENTIAL"]
        .iter()
        .any(|pat| u.contains(pat))
}

fn collect_proc_sockets(cts: &mut [CtRaw]) {
    let host_ns = fs::read_link("/proc/1/ns/pid").ok().map(|p| p.to_string_lossy().into_owned());
    let mut ns_to_idx: HashMap<String, usize> = HashMap::new();
    // 缓存独立 netns 的 NETLINK_SOCK_DIAG 字节、RTT 与重传映射（共享同一 netns 的容器只查一次）
    let mut netns_diag_cache: HashMap<String, HashMap<u64, (u64, u64, u32, u32)>> = HashMap::new();

    for (idx, ct) in cts.iter_mut().enumerate() {
        if ct.pid == 0 {
            continue;
        }
        if ct.network_mode == "host" {
            if let Ok(link) = fs::read_link(format!("/proc/{}/ns/pid", ct.pid)) {
                let ns = link.to_string_lossy().into_owned();
                if host_ns.as_deref() != Some(ns.as_str()) {
                    ns_to_idx.insert(ns, idx);
                }
            }
        } else {
            // 读取容器独立网卡收发总字节
            if let Ok(dev_text) = fs::read_to_string(format!("/proc/{}/net/dev", ct.pid)) {
                let (rx, tx) = parse_proc_net_dev(&dev_text);
                ct.net_rx_bytes = rx;
                ct.net_tx_bytes = tx;
            }
            let net_ns_path = format!("/proc/{}/ns/net", ct.pid);
            let diag_map = if let Ok(link) = fs::read_link(&net_ns_path) {
                let key = link.to_string_lossy().into_owned();
                netns_diag_cache.entry(key).or_insert_with(|| query_netns_tcp_bytes(Some(Path::new(&net_ns_path))))
            } else {
                netns_diag_cache.entry(String::new()).or_default()
            };

            let mut lset = HashSet::new();
            for path in [format!("/proc/{}/net/tcp", ct.pid), format!("/proc/{}/net/tcp6", ct.pid)] {
                let Ok(text) = fs::read_to_string(&path) else { continue };
                let is_v6 = path.ends_with("tcp6");
                for row in parse_proc_net_tcp(&text, is_v6) {
                    if row.state == 0x0A {
                        if row.local_port > 0 && lset.insert(row.local_port) {
                            ct.listen_ports.push(row.local_port);
                        }
                    } else if row.state == 0x01 {
                        if let Some(ip) = row.remote_ip {
                            if row.remote_port > 0 {
                                let (tx, rx, rtt_us, retrans) = diag_map.get(&row.inode).copied().unwrap_or((0, 0, 0, 0));
                                let st = ct.tcp_peers.entry((ip, row.remote_port)).or_default();
                                st.record(tx, rx, rtt_us, retrans);
                            }
                        }
                    } else if row.state == 0x06 {
                        if let Some(ip) = row.remote_ip {
                            if row.remote_port > 0 {
                                let st = ct.tcp_peers.entry((ip, row.remote_port)).or_default();
                                st.record_time_wait();
                            }
                        }
                    }
                }
            }
        }
    }

    // 针对 host 网络容器：通过 /proc/<pid>/ns/pid + /proc/<pid>/fd socket inode 精确归属 /proc/1/net/tcp{,6}
    if ns_to_idx.is_empty() {
        return;
    }
    let mut inode_to_idx: HashMap<u64, usize> = HashMap::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(s) = fname.to_str() else { continue };
            if !s.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let pdir = entry.path();
            let Ok(link) = fs::read_link(pdir.join("ns/pid")) else { continue };
            let ns = link.to_string_lossy();
            let Some(&idx) = ns_to_idx.get(ns.as_ref()) else { continue };
            collect_fd_inodes(&pdir.join("fd"), idx, &mut inode_to_idx);
        }
    }
    if inode_to_idx.is_empty() {
        return;
    }

    // 一次性查询宿主机 netns 的全部 ESTABLISHED TCP socket 累计收发字节
    let host_diag = query_netns_tcp_bytes(None);

    for (path, is_v6) in [("/proc/1/net/tcp", false), ("/proc/1/net/tcp6", true)] {
        let Ok(text) = fs::read_to_string(path) else { continue };
        for row in parse_proc_net_tcp(&text, is_v6) {
            let Some(&idx) = inode_to_idx.get(&row.inode) else { continue };
            let ct = &mut cts[idx];
            if row.state == 0x0A {
                if row.local_port > 0 {
                    if !ct.host_listen_ports.contains(&row.local_port) {
                        ct.host_listen_ports.push(row.local_port);
                    }
                    if !ct.listen_ports.contains(&row.local_port) {
                        ct.listen_ports.push(row.local_port);
                    }
                }
            } else if row.state == 0x01 {
                if let Some(ip) = row.remote_ip {
                    if row.remote_port > 0 {
                        let (tx, rx, rtt_us, retrans) = host_diag.get(&row.inode).copied().unwrap_or((0, 0, 0, 0));
                        let st = ct.tcp_peers.entry((ip, row.remote_port)).or_default();
                        st.record(tx, rx, rtt_us, retrans);
                    }
                }
            } else if row.state == 0x06 {
                if let Some(ip) = row.remote_ip {
                    if row.remote_port > 0 {
                        let st = ct.tcp_peers.entry((ip, row.remote_port)).or_default();
                        st.record_time_wait();
                    }
                }
            }
        }
    }
}

fn parse_proc_net_dev(text: &str) -> (u64, u64) {
    let mut rx_total = 0u64;
    let mut tx_total = 0u64;
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else { continue };
        let iface = iface.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() >= 10 {
            let rx = cols[0].parse::<u64>().unwrap_or(0);
            let tx = cols[8].parse::<u64>().unwrap_or(0);
            rx_total = rx_total.saturating_add(rx);
            tx_total = tx_total.saturating_add(tx);
        }
    }
    (rx_total, tx_total)
}

fn collect_fd_inodes(fd_dir: &Path, idx: usize, out: &mut HashMap<u64, usize>) {
    let Ok(entries) = fs::read_dir(fd_dir) else { return };
    for entry in entries.flatten() {
        let Ok(link) = fs::read_link(entry.path()) else { continue };
        let s = link.to_string_lossy();
        if let Some(inner) = s.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']')) {
            if let Ok(ino) = inner.parse::<u64>() {
                if ino > 0 {
                    out.entry(ino).or_insert(idx);
                }
            }
        }
    }
}

// ---- Linux NETLINK_SOCK_DIAG (`tcp_info`) 单连接字节量查询 --------------------

#[cfg(target_os = "linux")]
fn query_netns_tcp_bytes(netns_path: Option<&Path>) -> HashMap<u64, (u64, u64, u32, u32)> {
    use std::os::unix::io::AsRawFd;

    struct NetNsGuard(Option<File>);
    impl Drop for NetNsGuard {
        fn drop(&mut self) {
            if let Some(ref f) = self.0 {
                unsafe {
                    libc::setns(f.as_raw_fd(), libc::CLONE_NEWNET);
                }
            }
        }
    }

    let _guard = if let Some(path) = netns_path {
        let Ok(orig) = File::open("/proc/self/ns/net") else { return HashMap::new() };
        let Ok(target) = File::open(path) else { return HashMap::new() };
        let rc = unsafe { libc::setns(target.as_raw_fd(), libc::CLONE_NEWNET) };
        if rc != 0 {
            return HashMap::new();
        }
        NetNsGuard(Some(orig))
    } else {
        NetNsGuard(None)
    };

    let mut out = HashMap::new();
    for family in [libc::AF_INET as u8, libc::AF_INET6 as u8] {
        query_sock_diag_family(family, &mut out);
    }
    out
}

#[cfg(target_os = "linux")]
fn query_sock_diag_family(family: u8, out: &mut HashMap<u64, (u64, u64, u32, u32)>) {
    const NETLINK_SOCK_DIAG: libc::c_int = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_DUMP: u16 = 0x0300;
    const NLMSG_DONE: u16 = 3;
    const NLMSG_ERROR: u16 = 2;
    const INET_DIAG_INFO: u16 = 2;
    const TCP_ESTABLISHED_BIT: u32 = 1 << 1;

    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
    if fd < 0 {
        return;
    }

    // 设置极短超时避免任何意外阻塞
    let tv = libc::timeval { tv_sec: 1, tv_usec: 0 };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }

    // 构造 nlmsghdr (16B) + inet_diag_req_v2 (56B) = 72B
    let mut req = [0u8; 72];
    req[0..4].copy_from_slice(&72u32.to_ne_bytes());
    req[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes());
    req[16] = family;
    req[17] = libc::IPPROTO_TCP as u8;
    req[18] = 1 << (INET_DIAG_INFO - 1); // 请求 INET_DIAG_INFO (struct tcp_info)
    req[20..24].copy_from_slice(&TCP_ESTABLISHED_BIT.to_ne_bytes());

    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;

    let sent = unsafe {
        libc::sendto(
            fd,
            req.as_ptr().cast(),
            req.len(),
            0,
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        unsafe { libc::close(fd) };
        return;
    }

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut off = 0usize;
        let mut done = false;
        while off + 16 <= n {
            let nl_len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
            let nl_type = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap());
            if nl_len < 16 || off + nl_len > n {
                done = true;
                break;
            }
            if nl_type == NLMSG_DONE || nl_type == NLMSG_ERROR {
                done = true;
                break;
            }
            // inet_diag_msg 固定 72 字节：idiag_inode 位于 offset 68..72
            if nl_type == SOCK_DIAG_BY_FAMILY && nl_len >= 16 + 72 {
                let msg = &buf[off + 16..off + nl_len];
                let inode = u32::from_ne_bytes(msg[68..72].try_into().unwrap()) as u64;
                if inode > 0 {
                    // 遍历紧跟在 inet_diag_msg 后的 rtattr 列表
                    let mut aoff = 72usize;
                    while aoff + 4 <= msg.len() {
                        let rta_len = u16::from_ne_bytes(msg[aoff..aoff + 2].try_into().unwrap()) as usize;
                        let rta_type = u16::from_ne_bytes(msg[aoff + 2..aoff + 4].try_into().unwrap());
                        if rta_len < 4 || aoff + rta_len > msg.len() {
                            break;
                        }
                        if rta_type == INET_DIAG_INFO {
                            let info = &msg[aoff + 4..aoff + rta_len];
                            // struct tcp_info (Linux 4.2+, x86_64/aarch64):
                            // tcpi_rtt @ 68..72 (us), tcpi_total_retrans @ 100..104,
                            // tcpi_bytes_acked @ 120..128, tcpi_bytes_received @ 128..136
                            if info.len() >= 136 {
                                let rtt_us = u32::from_ne_bytes(info[68..72].try_into().unwrap());
                                let retrans = u32::from_ne_bytes(info[100..104].try_into().unwrap());
                                let acked = u64::from_ne_bytes(info[120..128].try_into().unwrap());
                                let recvd = u64::from_ne_bytes(info[128..136].try_into().unwrap());
                                out.insert(inode, (acked, recvd, rtt_us, retrans));
                            }
                            break;
                        }
                        aoff += (rta_len + 3) & !3;
                    }
                }
            }
            off += (nl_len + 3) & !3;
        }
        if done {
            break;
        }
    }
    unsafe { libc::close(fd) };
}

#[cfg(not(target_os = "linux"))]
fn query_netns_tcp_bytes(_netns_path: Option<&Path>) -> HashMap<u64, (u64, u64, u32, u32)> {
    HashMap::new()
}

// ---- 数据库容器（PostgreSQL / MySQL / Redis）轻量只读状态采集 --------------------

fn run_cmd_timeout(args: &[&str], max_ms: u64) -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(max_ms);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return None;
                }
                let mut buf = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_string(&mut buf);
                }
                return Some(buf);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    }
}

fn collect_db_metrics(cts: &[CtRaw]) -> Vec<DbInstanceMetric> {
    let mut out = Vec::new();
    for c in cts {
        if c.pid == 0 {
            continue;
        }
        let img = c.image.to_ascii_lowercase();
        let name = c.name.to_ascii_lowercase();
        if img.contains("postgres") || img.contains("timescale") || img.contains("postgis") || name.contains("postgres") {
            if let Some(m) = probe_postgres(&c.name) {
                out.push(m);
            }
        } else if img.contains("mysql") || img.contains("mariadb") || name.contains("mysql") || name.contains("mariadb") {
            if let Some(m) = probe_mysql(&c.name) {
                out.push(m);
            }
        } else if img.contains("redis") || img.contains("valkey") || name.contains("redis") || name.contains("valkey") {
            if let Some(m) = probe_redis(&c.name) {
                out.push(m);
            }
        }
    }
    out
}

fn probe_postgres(container: &str) -> Option<DbInstanceMetric> {
    let sql = concat!(
        "SELECT 'META', current_setting('max_connections')::int, ",
        "(SELECT count(*) FROM pg_stat_activity WHERE backend_type='client backend' AND pid<>pg_backend_pid()), ",
        "COALESCE((SELECT round(sum(blks_hit)*1000.0/NULLIF(sum(blks_hit+blks_read),0))::int FROM pg_stat_database WHERE datname NOT LIKE 'template%'), -1);\n",
        "SELECT 'PEER', COALESCE(host(client_addr),'local'), COALESCE(datname,''), ",
        "count(*) FILTER (WHERE state='active'), ",
        "count(*) FILTER (WHERE state='idle'), ",
        "count(*) FILTER (WHERE state LIKE 'idle in transaction%'), ",
        "count(*) FILTER (WHERE wait_event_type='Lock'), ",
        "COALESCE(max(EXTRACT(EPOCH FROM (now()-query_start))*1000) FILTER (WHERE state='active'),0)::int, ",
        "COALESCE(max(CASE WHEN state='active' AND now()-query_start >= interval '1 second' THEN left(replace(regexp_replace(query,E'\\\\s+',' ','g'),'|',' '),64) ELSE '' END),'') ",
        "FROM pg_stat_activity WHERE backend_type='client backend' AND pid<>pg_backend_pid() GROUP BY 2,3;"
    );
    let sh = format!(
        "export PGPASSWORD=\"${{POSTGRES_PASSWORD:-${{PGPASSWORD:-}}}}\"; U=\"${{POSTGRES_USER:-postgres}}\"; D=\"${{POSTGRES_DB:-postgres}}\"; \
         run_q() {{ psql -X -q -At -F '|' \"$@\" <<'OTTER_SQL_EOF'\n{sql}\nOTTER_SQL_EOF\n}}; \
         run_q -U \"$U\" -d \"$D\" 2>/dev/null \
         || run_q -U \"$U\" 2>/dev/null \
         || run_q -h 127.0.0.1 -U \"$U\" -d \"$D\" 2>/dev/null \
         || su -s /bin/sh postgres -c \"psql -X -q -At -F '|'\" <<'OTTER_SQL_EOF' 2>/dev/null\n{sql}\nOTTER_SQL_EOF"
    );
    let out = run_cmd_timeout(&["exec", container, "sh", "-c", &sh], 1500)?;
    let mut inst = DbInstanceMetric {
        container: container.to_string(),
        engine: "postgres".to_string(),
        ..Default::default()
    };
    let mut got_meta = false;
    for line in out.lines() {
        let cols: Vec<&str> = line.split('|').collect();
        if cols.first().copied() == Some("META") && cols.len() >= 4 {
            inst.max_conns = cols[1].parse().unwrap_or(0);
            inst.total_conns = cols[2].parse().unwrap_or(0);
            if let Ok(hp) = cols[3].parse::<i32>() {
                if hp >= 0 {
                    inst.hit_permille = Some(hp as u32);
                }
            }
            got_meta = true;
        } else if cols.first().copied() == Some("PEER") && cols.len() >= 9 {
            inst.peers.push(DbPeerMetric {
                ip: cols[1].to_string(),
                db: cols[2].to_string(),
                active: cols[3].parse().unwrap_or(0),
                idle: cols[4].parse().unwrap_or(0),
                idle_tx: cols[5].parse().unwrap_or(0),
                lock_wait: cols[6].parse().unwrap_or(0),
                slow_ms: cols[7].parse().unwrap_or(0),
                slow_sql: cols[8].trim().to_string(),
            });
        }
    }
    got_meta.then_some(inst)
}

fn probe_mysql(container: &str) -> Option<DbInstanceMetric> {
    let sh = concat!(
        "BIN=$(command -v mariadb || command -v mysql); [ -n \"$BIN\" ] || exit 1; ",
        "PW=\"${MYSQL_ROOT_PASSWORD:-${MARIADB_ROOT_PASSWORD:-}}\"; ",
        "if [ -n \"$PW\" ]; then export MYSQL_PWD=\"$PW\"; fi; ",
        "\"$BIN\" -uroot -N -B -e \"",
        "SELECT 'META', @@max_connections, (SELECT count(*) FROM information_schema.processlist); ",
        "SELECT 'PEER', SUBSTRING_INDEX(HOST,':',1), COALESCE(DB,''), ",
        "SUM(CASE WHEN COMMAND<>'Sleep' THEN 1 ELSE 0 END), ",
        "SUM(CASE WHEN COMMAND='Sleep' THEN 1 ELSE 0 END), ",
        "SUM(CASE WHEN STATE LIKE '%lock%' THEN 1 ELSE 0 END), ",
        "COALESCE(MAX(CASE WHEN COMMAND<>'Sleep' THEN TIME*1000 ELSE 0 END),0), ",
        "COALESCE(LEFT(MAX(CASE WHEN COMMAND<>'Sleep' AND TIME>=1 THEN REPLACE(REPLACE(INFO,'\\n',' '),'\\t',' ') ELSE '' END),64),'') ",
        "FROM information_schema.processlist WHERE ID<>CONNECTION_ID() GROUP BY 2,3;\" 2>/dev/null"
    );
    let out = run_cmd_timeout(&["exec", container, "sh", "-c", sh], 1500)?;
    let mut inst = DbInstanceMetric {
        container: container.to_string(),
        engine: "mysql".to_string(),
        ..Default::default()
    };
    let mut got_meta = false;
    for line in out.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.first().copied() == Some("META") && cols.len() >= 3 {
            inst.max_conns = cols[1].parse().unwrap_or(0);
            inst.total_conns = cols[2].parse().unwrap_or(0);
            got_meta = true;
        } else if cols.first().copied() == Some("PEER") && cols.len() >= 8 {
            inst.peers.push(DbPeerMetric {
                ip: cols[1].to_string(),
                db: cols[2].to_string(),
                active: cols[3].parse().unwrap_or(0),
                idle: cols[4].parse().unwrap_or(0),
                idle_tx: 0,
                lock_wait: cols[5].parse().unwrap_or(0),
                slow_ms: cols[6].parse().unwrap_or(0),
                slow_sql: cols[7].trim().to_string(),
            });
        }
    }
    got_meta.then_some(inst)
}

fn probe_redis(container: &str) -> Option<DbInstanceMetric> {
    let sh = concat!(
        "BIN=$(command -v redis-cli || command -v valkey-cli); [ -n \"$BIN\" ] || exit 1; ",
        "PW=\"${REDIS_PASSWORD:-${REDIS_PASS:-}}\"; ",
        "if [ -n \"$PW\" ]; then export REDISCLI_AUTH=\"$PW\"; fi; ",
        "\"$BIN\" INFO stats clients 2>/dev/null; echo '@@CLIENTS'; \"$BIN\" CLIENT LIST 2>/dev/null"
    );
    let out = run_cmd_timeout(&["exec", container, "sh", "-c", sh], 1500)?;
    let (info_part, clients_part) = out.split_once("@@CLIENTS").unwrap_or((&out, ""));
    let mut inst = DbInstanceMetric {
        container: container.to_string(),
        engine: "redis".to_string(),
        ..Default::default()
    };
    let mut hits = 0u64;
    let mut misses = 0u64;
    let mut got = false;
    for line in info_part.lines() {
        let l = line.trim();
        if let Some((k, v)) = l.split_once(':') {
            match k {
                "connected_clients" => {
                    inst.total_conns = v.parse().unwrap_or(0);
                    got = true;
                }
                "maxclients" => inst.max_conns = v.parse().unwrap_or(0),
                "keyspace_hits" => hits = v.parse().unwrap_or(0),
                "keyspace_misses" => misses = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    if hits + misses > 0 {
        inst.hit_permille = Some(((hits * 1000) / (hits + misses)) as u32);
    }
    let mut by_ip: HashMap<String, (u32, u32)> = HashMap::new();
    for line in clients_part.lines() {
        let mut ip = "";
        let mut idle = 0u32;
        for tok in line.split_whitespace() {
            if let Some(addr) = tok.strip_prefix("addr=") {
                ip = addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(addr);
            } else if let Some(v) = tok.strip_prefix("idle=") {
                idle = v.parse().unwrap_or(0);
            }
        }
        if !ip.is_empty() {
            let e = by_ip.entry(ip.to_string()).or_default();
            if idle <= 1 {
                e.0 = e.0.saturating_add(1);
            } else {
                e.1 = e.1.saturating_add(1);
            }
        }
    }
    for (ip, (active, idle)) in by_ip {
        inst.peers.push(DbPeerMetric { ip, active, idle, ..Default::default() });
    }
    got.then_some(inst)
}

// ---- OpenResty / Nginx 站点访问日志轻量流量统计 --------------------------------

fn is_gateway_name_or_image(name: &str, image: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let img = image.to_ascii_lowercase();
    ["openresty", "nginx", "caddy", "traefik", "haproxy"]
        .iter()
        .any(|k| n.contains(k) || img.contains(k))
}

fn is_gateway_container(ct: &CtRaw) -> bool {
    is_gateway_name_or_image(&ct.name, &ct.image)
}

fn collect_web_traffic(cts: &[CtRaw], now_unix: i64) -> BTreeMap<String, SiteTraffic> {
    let mut dirs: Vec<PathBuf> = vec![PathBuf::from("/opt/otter/websites/logs")];
    let mut seen_dirs: HashSet<PathBuf> = dirs.iter().cloned().collect();

    for ct in cts {
        if !is_gateway_container(ct) {
            continue;
        }
        for (mtype, src, dst) in &ct.mounts {
            if mtype != "bind" || !src.starts_with('/') {
                continue;
            }
            let dl = dst.to_ascii_lowercase();
            let sl = src.to_ascii_lowercase();
            if dl.contains("log") || sl.contains("log") {
                let p = PathBuf::from(src);
                if p.is_dir() && seen_dirs.insert(p.clone()) {
                    dirs.push(p);
                }
            }
        }
    }

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();

    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() || !seen_files.insert(p.clone()) {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
            let low = fname.to_ascii_lowercase();
            if low.contains("error") || low.ends_with(".gz") || low.ends_with(".zst") {
                continue;
            }
            if let Some(site) = fname.strip_suffix(".access.log").or_else(|| fname.strip_suffix("_access.log")) {
                if !site.is_empty() {
                    files.push((site.to_string(), p));
                }
            } else if low == "access.log" {
                files.push(("_global".to_string(), p));
            }
        }
    }

    // 兼容 1Panel / 传统多站点目录：/www/sites/<site>/log/access.log
    if let Ok(entries) = fs::read_dir("/www/sites") {
        for entry in entries.flatten() {
            let site_dir = entry.path();
            if !site_dir.is_dir() {
                continue;
            }
            let logp = site_dir.join("log/access.log");
            if logp.is_file() && seen_files.insert(logp.clone()) {
                if let Some(site) = site_dir.file_name().and_then(|s| s.to_str()) {
                    files.push((site.to_string(), logp));
                }
            }
        }
    }

    let mut out: BTreeMap<String, SiteTraffic> = BTreeMap::new();
    for (site, path) in files {
        // 先用 mtime 快速过滤掉 5 分钟内无写入的冷日志，避免无谓读盘
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let m_unix = mtime.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
                if now_unix - m_unix > 310 {
                    continue;
                }
            }
        }
        let Ok(tail) = read_log_tail(&path, MAX_LOG_TAIL_BYTES) else { continue };
        let st = parse_access_log_window(&tail, now_unix);
        if st.reqs_5m > 0 || st.reqs_60s > 0 {
            let acc = out.entry(site).or_default();
            acc.reqs_60s = acc.reqs_60s.saturating_add(st.reqs_60s);
            acc.bytes_60s = acc.bytes_60s.saturating_add(st.bytes_60s);
            acc.s2xx_60s = acc.s2xx_60s.saturating_add(st.s2xx_60s);
            acc.s3xx_60s = acc.s3xx_60s.saturating_add(st.s3xx_60s);
            acc.s4xx_60s = acc.s4xx_60s.saturating_add(st.s4xx_60s);
            acc.err5xx_60s = acc.err5xx_60s.saturating_add(st.err5xx_60s);
            acc.reqs_5m = acc.reqs_5m.saturating_add(st.reqs_5m);
            acc.bytes_5m = acc.bytes_5m.saturating_add(st.bytes_5m);
            acc.s2xx_5m = acc.s2xx_5m.saturating_add(st.s2xx_5m);
            acc.s3xx_5m = acc.s3xx_5m.saturating_add(st.s3xx_5m);
            acc.s4xx_5m = acc.s4xx_5m.saturating_add(st.s4xx_5m);
            acc.err5xx_5m = acc.err5xx_5m.saturating_add(st.err5xx_5m);
            acc.long_60s = acc.long_60s.saturating_add(st.long_60s);
            acc.long_5m = acc.long_5m.saturating_add(st.long_5m);
            acc.lat_60s.extend(st.lat_60s);
            acc.lat_5m.extend(st.lat_5m);
            if st.max_60s.0 >= acc.max_60s.0 && st.max_60s.1.is_some() {
                acc.max_60s = st.max_60s;
            }
            if st.max_5m.0 >= acc.max_5m.0 && st.max_5m.1.is_some() {
                acc.max_5m = st.max_5m;
            }
        }
    }
    out
}

fn read_log_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let skip_first_line = len > max_bytes;
    if skip_first_line {
        f.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    f.read_to_end(&mut buf)?;
    let s = String::from_utf8_lossy(&buf);
    if skip_first_line {
        if let Some((_, rest)) = s.split_once('\n') {
            return Ok(rest.to_string());
        }
    }
    Ok(s.into_owned())
}

fn parse_access_log_window(text: &str, now_unix: i64) -> SiteTraffic {
    let mut st = SiteTraffic::default();
    for line in text.lines() {
        let Some((ts, status, bytes, rt_ms, req_path)) = parse_nginx_log_line(line) else { continue };
        let age = now_unix - ts;
        if !(-15..=300).contains(&age) {
            continue;
        }
        st.reqs_5m = st.reqs_5m.saturating_add(1);
        st.bytes_5m = st.bytes_5m.saturating_add(bytes);
        match status / 100 {
            2 => st.s2xx_5m = st.s2xx_5m.saturating_add(1),
            3 => st.s3xx_5m = st.s3xx_5m.saturating_add(1),
            4 => st.s4xx_5m = st.s4xx_5m.saturating_add(1),
            5 => st.err5xx_5m = st.err5xx_5m.saturating_add(1),
            _ => {}
        }
        let long_lived = rt_ms.is_some_and(|ms| is_long_lived_request(status, ms, req_path.as_deref())) || status == 101;
        if long_lived {
            st.long_5m = st.long_5m.saturating_add(1);
        } else if let Some(ms) = rt_ms {
            st.lat_5m.push(ms);
            if ms >= st.max_5m.0 {
                st.max_5m = (ms, req_path.clone());
            }
        }
        if age <= 60 {
            st.reqs_60s = st.reqs_60s.saturating_add(1);
            st.bytes_60s = st.bytes_60s.saturating_add(bytes);
            match status / 100 {
                2 => st.s2xx_60s = st.s2xx_60s.saturating_add(1),
                3 => st.s3xx_60s = st.s3xx_60s.saturating_add(1),
                4 => st.s4xx_60s = st.s4xx_60s.saturating_add(1),
                5 => st.err5xx_60s = st.err5xx_60s.saturating_add(1),
                _ => {}
            }
            if long_lived {
                st.long_60s = st.long_60s.saturating_add(1);
            } else if let Some(ms) = rt_ms {
                st.lat_60s.push(ms);
                if ms >= st.max_60s.0 {
                    st.max_60s = (ms, req_path);
                }
            }
        }
    }
    st
}

/// 解析标准 Nginx / OpenResty combined/main 日志行：
/// `1.2.3.4 - - [10/Dec/2026:16:02:15 +0800] "GET /api HTTP/2.0" 200 15432 "-" "curl" 0.012`
fn parse_nginx_log_line(line: &str) -> Option<(i64, u16, u64, Option<u32>, Option<String>)> {
    let lb = line.find('[')?;
    let rb_rel = line[lb + 1..].find(']')?;
    let ts_str = &line[lb + 1..lb + 1 + rb_rel];
    let ts = parse_nginx_time_local(ts_str)?;

    let after_ts = &line[lb + 1 + rb_rel + 1..];
    let q1 = after_ts.find('"')?;
    let req_rest = &after_ts[q1 + 1..];
    // 跳过请求字符串中的转义引号
    let mut esc = false;
    let mut q2 = None;
    for (i, b) in req_rest.bytes().enumerate() {
        if esc {
            esc = false;
            continue;
        }
        if b == b'\\' {
            esc = true;
        } else if b == b'"' {
            q2 = Some(i);
            break;
        }
    }
    let q2 = q2?;
    let req_line = &req_rest[..q2];
    let req_path = {
        let mut sp = req_line.split_whitespace();
        match (sp.next(), sp.next()) {
            (Some(method), Some(uri)) if !method.is_empty() && !uri.is_empty() => {
                let path_no_q = uri.split('?').next().unwrap_or(uri);
                let mut s = format!("{method} {path_no_q}");
                if s.len() > 56 {
                    s.truncate(56);
                }
                Some(s)
            }
            _ => None,
        }
    };
    let rest_after_req = &req_rest[q2 + 1..];
    let mut tail = rest_after_req.split_whitespace();
    let status = tail.next()?.parse::<u16>().ok()?;
    if !(100..=599).contains(&status) {
        return None;
    }
    let bytes = match tail.next() {
        Some("-") | None => 0,
        Some(s) => s.parse::<u64>().unwrap_or(0),
    };
    // 解析行尾 `$request_time`（秒，如 0.012 → 12ms）
    let rt_ms = rest_after_req.split_whitespace().last().and_then(|tok| {
        if tok.contains('"') || tok == "-" {
            return None;
        }
        let secs: f64 = tok.parse().ok()?;
        if (0.0..=3600.0).contains(&secs) && tok.contains('.') {
            Some((secs * 1000.0).round() as u32)
        } else {
            None
        }
    });
    Some((ts, status, bytes, rt_ms, req_path))
}

/// 解析 Nginx `$time_local`：`10/Dec/2026:16:02:15 +0800` → Unix epoch 秒
fn parse_nginx_time_local(s: &str) -> Option<i64> {
    let (dt, tz) = s.trim().split_once(' ')?;
    let (date_part, time_part) = dt.split_once(':')?;
    let mut dp = date_part.split('/');
    let day = dp.next()?.parse::<u32>().ok()?;
    let mon = match dp.next()? {
        "Jan" => 1u32,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = dp.next()?.parse::<i32>().ok()?;

    let mut tp = time_part.split(':');
    let hour = tp.next()?.parse::<i64>().ok()?;
    let min = tp.next()?.parse::<i64>().ok()?;
    let sec = tp.next()?.parse::<i64>().ok()?;

    let tz = tz.trim();
    if tz.len() != 5 {
        return None;
    }
    let sign = match tz.as_bytes()[0] {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let tz_h = tz[1..3].parse::<i64>().ok()?;
    let tz_m = tz[3..5].parse::<i64>().ok()?;
    let tz_offset = sign * (tz_h * 3600 + tz_m * 60);

    let days = days_from_civil(year, mon, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset)
}

/// Howard Hinnant 算法：公历年月日 → 距 1970-01-01 的天数
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = (year - if month <= 2 { 1 } else { 0 }) as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let d = day as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

struct ProcTcpRow {
    local_port: u16,
    remote_ip: Option<String>,
    remote_port: u16,
    state: u8,
    inode: u64,
}

fn parse_proc_net_tcp(text: &str, is_v6: bool) -> Vec<ProcTcpRow> {
    let mut rows = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        let Ok(state) = u8::from_str_radix(cols[3], 16) else { continue };
        if state != 0x0A && state != 0x01 {
            continue;
        }
        let local_port = cols[1].split_once(':').and_then(|(_, p)| u16::from_str_radix(p, 16).ok()).unwrap_or(0);
        let (remote_ip, remote_port) = parse_proc_endpoint(cols[2], is_v6);
        let inode = cols[9].parse::<u64>().unwrap_or(0);
        rows.push(ProcTcpRow { local_port, remote_ip, remote_port, state, inode });
    }
    rows
}

fn parse_proc_endpoint(ep: &str, is_v6: bool) -> (Option<String>, u16) {
    let Some((ip_hex, port_hex)) = ep.split_once(':') else { return (None, 0) };
    let port = u16::from_str_radix(port_hex, 16).unwrap_or(0);
    if !is_v6 {
        if ip_hex.len() == 8 {
            let b0 = u8::from_str_radix(&ip_hex[6..8], 16).ok();
            let b1 = u8::from_str_radix(&ip_hex[4..6], 16).ok();
            let b2 = u8::from_str_radix(&ip_hex[2..4], 16).ok();
            let b3 = u8::from_str_radix(&ip_hex[0..2], 16).ok();
            if let (Some(a), Some(b), Some(c), Some(d)) = (b0, b1, b2, b3) {
                return (Some(format!("{a}.{b}.{c}.{d}")), port);
            }
        }
        return (None, port);
    }
    // IPv6：支持 ::1（映射为 127.0.0.1）与 IPv4-mapped ::ffff:a.b.c.d
    if ip_hex.len() == 32 {
        if ip_hex == "00000000000000000000000001000000" {
            return (Some("127.0.0.1".to_string()), port);
        }
        // Linux /proc/net/tcp6 按 4 个小端 u32 存放，::ffff:a.b.c.d 前三组为 00000000 00000000 FFFF0000
        if &ip_hex[0..16] == "0000000000000000" && ip_hex[16..24].eq_ignore_ascii_case("FFFF0000") {
            let v4 = &ip_hex[24..32];
            let b0 = u8::from_str_radix(&v4[6..8], 16).ok();
            let b1 = u8::from_str_radix(&v4[4..6], 16).ok();
            let b2 = u8::from_str_radix(&v4[2..4], 16).ok();
            let b3 = u8::from_str_radix(&v4[0..2], 16).ok();
            if let (Some(a), Some(b), Some(c), Some(d)) = (b0, b1, b2, b3) {
                return (Some(format!("{a}.{b}.{c}.{d}")), port);
            }
        }
    }
    (None, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_tcp_v4_and_v6_mapped() {
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12345 1 0\n   1: 0100007F:C350 0100007F:1538 01 00000000:00000000 00:00000000 00:00000000     0        0 67890 1 0\n";
        let rows = parse_proc_net_tcp(v4, false);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, 0x0A);
        assert_eq!(rows[0].local_port, 8080);
        assert_eq!(rows[0].inode, 12345);
        assert_eq!(rows[1].state, 0x01);
        assert_eq!(rows[1].remote_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(rows[1].remote_port, 5432);
        assert_eq!(rows[1].inode, 67890);

        let v6 = "  sl  local_address rem_address st tx rx tr tm retr uid timeout inode\n   0: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 0:0 0:0 0 0 0 99999\n   1: 0000000000000000FFFF00000100007F:A000 0000000000000000FFFF00000100007F:1538 01 0:0 0:0 0 0 0 88888\n";
        let r6 = parse_proc_net_tcp(v6, true);
        assert_eq!(r6[0].local_port, 3000);
        assert_eq!(r6[1].remote_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(r6[1].remote_port, 5432);
    }

    #[test]
    fn parses_nginx_access_log_and_time_window() {
        assert_eq!(parse_nginx_time_local("01/Jan/1970:00:00:00 +0000"), Some(0));
        let now = parse_nginx_time_local("10/Dec/2026:16:05:00 +0800").unwrap();
        let log = concat!(
            "10.0.0.1 - - [10/Dec/2026:16:04:40 +0800] \"GET /api/list HTTP/2.0\" 200 12000 \"-\" \"Mozilla/5.0\" 0.012\n",
            "10.0.0.2 - - [10/Dec/2026:16:04:55 +0800] \"POST /api/save HTTP/1.1\" 502 512 \"-\" \"curl\" 0.500\n",
            "10.0.0.5 - - [10/Dec/2026:16:04:56 +0800] \"GET /v1/edge/poll HTTP/2.0\" 200 64 \"-\" \"edge\" 25.004\n",
            "10.0.0.3 - - [10/Dec/2026:16:02:00 +0800] \"GET /old HTTP/1.1\" 200 4096 \"-\" \"curl\" 0.01\n",
            "10.0.0.4 - - [10/Dec/2026:15:50:00 +0800] \"GET /too-old HTTP/1.1\" 200 99999 \"-\" \"curl\" 0.01\n",
        );
        let st = parse_access_log_window(log, now);
        assert_eq!(st.reqs_60s, 3);
        assert_eq!(st.bytes_60s, 12576);
        assert_eq!(st.s2xx_60s, 2);
        assert_eq!(st.err5xx_60s, 1);
        assert_eq!(st.long_60s, 1);
        assert_eq!(st.reqs_5m, 4);
        assert_eq!(st.bytes_5m, 16672);
        let (avg, p50, p95, max_ms, slow) = st.summarize_latency();
        assert_eq!(avg, Some(256));
        assert_eq!(p50, Some(12));
        assert_eq!(p95, Some(500));
        assert_eq!(max_ms, Some(500));
        assert_eq!(slow, Some("POST /api/save"));
    }

    #[test]
    fn peer_stat_averages_nonzero_rtt_samples() {
        let mut st = PeerStat::default();
        assert_eq!(st.avg_rtt_us(), 0);

        st.record(100, 200, 0, 0);
        assert_eq!(st.conns, 1);
        assert_eq!(st.tx_bytes, 100);
        assert_eq!(st.rx_bytes, 200);
        assert_eq!(st.rtt_samples, 0);
        assert_eq!(st.avg_rtt_us(), 0);

        st.record(300, 400, 1200, 2);
        st.record(500, 600, 1800, 1);
        st.record(50, 50, 0, 0);
        st.record_time_wait();
        assert_eq!(st.conns, 4);
        assert_eq!(st.time_wait, 1);
        assert_eq!(st.retrans, 3);
        assert_eq!(st.tx_bytes, 950);
        assert_eq!(st.rx_bytes, 1250);
        assert_eq!(st.rtt_samples, 2);
        assert_eq!(st.avg_rtt_us(), 1500);
    }

    #[test]
    fn traffic_only_inspect_and_payload_keep_lightweight_fields() {
        let app_v = json!({
            "Name": "/api-server",
            "RestartCount": 2,
            "State": { "Pid": 1234, "OOMKilled": true, "Health": { "Status": "healthy" } },
            "Config": { "Image": "myorg/api:latest", "Env": ["DB_HOST=pg", "SECRET_KEY=abc"] },
            "HostConfig": {
                "NetworkMode": "bridge",
                "PortBindings": { "8080/tcp": [{ "HostIp": "0.0.0.0", "HostPort": "8080" }] }
            },
            "NetworkSettings": {
                "Networks": { "appnet": { "IPAddress": "172.18.0.2", "Aliases": ["api"] } }
            },
            "Mounts": [{ "Type": "bind", "Source": "/data/api", "Destination": "/app/data" }]
        });
        let gw_v = json!({
            "Name": "/openresty",
            "State": { "Pid": 5678 },
            "Config": { "Image": "openresty/openresty:alpine" },
            "HostConfig": { "NetworkMode": "host" },
            "Mounts": [{ "Type": "bind", "Source": "/var/log/nginx", "Destination": "/var/log/nginx" }]
        });

        let mut app = parse_inspect_json(&app_v, true).unwrap();
        assert_eq!(app.name, "api-server");
        assert_eq!(app.pid, 1234);
        assert_eq!(app.network_mode, "bridge");
        assert!(app.env.is_empty());
        assert!(app.port_bindings.is_empty());
        assert!(app.aliases.is_empty());
        assert!(app.networks.is_empty());
        assert!(app.mounts.is_empty());

        let gw = parse_inspect_json(&gw_v, true).unwrap();
        assert_eq!(gw.mounts.len(), 1);
        assert_eq!(gw.mounts[0].1, "/var/log/nginx");

        let mut peer = PeerStat::default();
        peer.record(1024, 2048, 800, 0);
        peer.record(512, 1024, 1200, 1);
        peer.record_time_wait();
        app.tcp_peers.insert(("10.0.0.5".to_string(), 5432), peer);
        app.net_rx_bytes = 9999;
        app.net_tx_bytes = 8888;

        let payload = build_output_payload(vec![app], BTreeMap::new(), Vec::new(), BTreeMap::new(), Vec::new(), 1700000000000, 420, true);
        assert_eq!(payload["traffic_only"], json!(true));
        assert_eq!(payload["ts_ms"], json!(1700000000000u64));
        assert_eq!(payload["elapsed_us"], json!(420u64));
        assert!(payload["web_traffic"].is_array());
        assert!(payload["db_metrics"].is_array());

        let ct_obj = payload["containers"][0].as_object().unwrap();
        assert_eq!(ct_obj.len(), 4);
        assert_eq!(ct_obj.get("name"), Some(&json!("api-server")));
        assert_eq!(ct_obj.get("net_rx_bytes"), Some(&json!(9999)));
        assert_eq!(ct_obj.get("net_tx_bytes"), Some(&json!(8888)));
        assert_eq!(
            ct_obj.get("tcp_peers"),
            Some(&json!([["10.0.0.5", 5432, 2, 1536, 3072, 1000, 1, 1]]))
        );
        assert!(!ct_obj.contains_key("env"));
        assert!(!ct_obj.contains_key("networks"));
        assert!(!ct_obj.contains_key("port_bindings"));

        // 完整模式仍保留完整字段且 tcp_peers 为 8 元素，顶层不含 traffic_only
        let mut full_app = parse_inspect_json(&app_v, false).unwrap();
        let mut full_peer = PeerStat::default();
        full_peer.record(10, 20, 500, 0);
        full_app.tcp_peers.insert(("10.0.0.5".to_string(), 5432), full_peer);
        let full_payload = build_output_payload(vec![full_app], BTreeMap::new(), Vec::new(), BTreeMap::new(), Vec::new(), 1700000000000, 800, false);
        assert!(full_payload.get("traffic_only").is_none());
        let full_ct = full_payload["containers"][0].as_object().unwrap();
        assert!(full_ct.contains_key("env"));
        assert!(full_ct.contains_key("networks"));
        assert!(full_ct.contains_key("port_bindings"));
        assert_eq!(
            full_ct.get("tcp_peers"),
            Some(&json!([["10.0.0.5", 5432, 1, 10, 20, 500, 0, 0]]))
        );
    }
}

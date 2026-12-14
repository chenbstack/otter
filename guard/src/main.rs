//! `otter-guard` CLI 与守护进程入口。
//!
//! 子命令：
//! - `run`：前台运行守护进程（由 systemd 托管）
//! - `status`：输出当前状态 JSON（活跃封禁、配置、防火墙后端、最近事件）
//! - `ban <ip> [--duration <secs>] [--reason <text>]`：手动封禁 IP
//! - `unban <ip>`：手动解封 IP
//! - `clear`：清空 Otter 防火墙独立表/链
//! - `version`：打印版本号

use otter_guard::collector::{
    LogEvent, WebWatchConfig, discover_web_sites, spawn_ssh_collector, spawn_web_collector,
};
use otter_guard::config::{DEFAULT_DIR, GuardConfig};
use otter_guard::engine::{ActiveBan, BanEvent, Engine, GuardState, append_event, now_secs, read_recent_events};
use otter_guard::firewall::FirewallBackend;
use otter_guard::knock::{KnockHandle, pick_safe_high_ports};
use otter_guard::parser::{is_scan_status, is_sensitive_probe, parse_nginx_line, parse_ssh_line};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RUNTIME_METRICS_PATH: &str = "/run/otter-guard-metrics.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RuntimeMetrics {
    /// 当前 CPU 占用（千分比/十分之一百分比，如 12 表示 1.2%）
    pub cpu_pct_x10: u32,
    /// 本次启动以来峰值 CPU 占用（十分之一百分比）
    pub peak_cpu_pct_x10: u32,
    /// 当前物理内存 RSS（KB）
    pub rss_kb: u64,
    /// 本次启动以来峰值物理内存 VmHWM（KB）
    pub peak_rss_kb: u64,
    /// 进程连续运行时长（秒）
    pub uptime_secs: u64,
}

struct MetricsSampler {
    started_at: Instant,
    last_at: Instant,
    last_cpu_ticks: u64,
    peak_cpu_pct_x10: u32,
    peak_rss_kb: u64,
}

impl MetricsSampler {
    fn new() -> Self {
        let now = Instant::now();
        let ticks = read_self_cpu_ticks();
        let (rss, hwm) = read_self_mem_kb();
        Self {
            started_at: now,
            last_at: now,
            last_cpu_ticks: ticks,
            peak_cpu_pct_x10: 0,
            peak_rss_kb: hwm.max(rss),
        }
    }

    fn sample_and_write(&mut self) {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_at).as_secs_f64();
        let ticks = read_self_cpu_ticks();
        let cpu_x10 = if dt >= 0.5 && ticks >= self.last_cpu_ticks {
            // Linux USER_HZ 通常为 100 ticks/sec
            let cpu_secs = (ticks - self.last_cpu_ticks) as f64 / 100.0;
            ((cpu_secs / dt) * 1000.0).round() as u32
        } else {
            0
        };
        self.last_at = now;
        self.last_cpu_ticks = ticks;
        if cpu_x10 > self.peak_cpu_pct_x10 {
            self.peak_cpu_pct_x10 = cpu_x10;
        }
        let (rss_kb, hwm_kb) = read_self_mem_kb();
        self.peak_rss_kb = self.peak_rss_kb.max(hwm_kb).max(rss_kb);

        let m = RuntimeMetrics {
            cpu_pct_x10: cpu_x10,
            peak_cpu_pct_x10: self.peak_cpu_pct_x10,
            rss_kb,
            peak_rss_kb: self.peak_rss_kb,
            uptime_secs: self.started_at.elapsed().as_secs(),
        };
        if let Ok(data) = serde_json::to_vec(&m) {
            let tmp = format!("{RUNTIME_METRICS_PATH}.tmp");
            if std::fs::write(&tmp, &data).is_ok() {
                let _ = std::fs::rename(&tmp, RUNTIME_METRICS_PATH);
            }
        }
    }
}

fn read_self_cpu_ticks() -> u64 {
    let Ok(raw) = std::fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    // comm 字段可能包含空格，用最后一个 ')' 定位
    let Some(pos) = raw.rfind(')') else {
        return 0;
    };
    let fields: Vec<&str> = raw[pos + 1..].split_whitespace().collect();
    // 跳过 ')' 后：index 0 = state(3), ..., index 11 = utime(14), index 12 = stime(15)
    let utime: u64 = fields.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
    utime.saturating_add(stime)
}

fn read_self_mem_kb() -> (u64, u64) {
    let Ok(raw) = std::fs::read_to_string("/proc/self/status") else {
        return (0, 0);
    };
    let mut rss = 0u64;
    let mut hwm = 0u64;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    (rss, hwm)
}

fn load_runtime_metrics() -> Option<RuntimeMetrics> {
    let raw = std::fs::read_to_string(RUNTIME_METRICS_PATH).ok()?;
    serde_json::from_str(&raw).ok()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::env::var("OTTER_GUARD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_DIR));

    match args.first().map(|s| s.as_str()) {
        Some("version") | Some("--version") | Some("-V") => {
            println!("{VERSION}");
        }
        Some("status") => cmd_status(&dir),
        Some("run") => cmd_run(&dir),
        Some("ban") => cmd_ban(&dir, &args[1..]),
        Some("unban") => cmd_unban(&dir, &args[1..]),
        Some("unban-all") => cmd_unban_all(&dir),
        Some("clear") => cmd_clear(),
        Some("pick-knock-ports") => cmd_pick_knock_ports(&args[1..]),
        _ => {
            eprintln!("用法: otter-guard <run|status|ban|unban|clear|pick-knock-ports|version>");
            std::process::exit(2);
        }
    }
}

#[derive(Serialize)]
struct StatusOut {
    version: &'static str,
    backend: &'static str,
    now: u64,
    total_bans: u64,
    ssh_lines: u64,
    ssh_hits: u64,
    web_lines: u64,
    web_hits: u64,
    failing_now: usize,
    active_bans: Vec<ActiveBan>,
    recent_events: Vec<BanEvent>,
    available_web_sites: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<RuntimeMetrics>,
    config: GuardConfig,
}

fn cmd_status(dir: &Path) {
    let now = now_secs();
    let cfg = GuardConfig::load(dir);
    let mut state = GuardState::load(dir);
    // 展示时过滤掉已过期的条目
    state
        .active_bans
        .retain(|b| b.expires_at == 0 || b.expires_at > now);
    state.active_bans.sort_by(|a, b| b.banned_at.cmp(&a.banned_at));
    let recent = read_recent_events(dir, 30);
    let backend = FirewallBackend::detect();
    let available_web_sites = discover_web_sites(&cfg.web_log_dirs);
    let metrics = load_runtime_metrics();

    let out = StatusOut {
        version: VERSION,
        backend: backend.as_str(),
        now,
        total_bans: state.total_bans,
        ssh_lines: state.ssh_lines,
        ssh_hits: state.ssh_hits,
        web_lines: state.web_lines,
        web_hits: state.web_hits,
        failing_now: state.failing_now,
        active_bans: state.active_bans,
        recent_events: recent,
        available_web_sites,
        metrics,
        config: cfg,
    };
    if let Ok(json) = serde_json::to_string(&out) {
        println!("{json}");
    }
}

fn cmd_ban(dir: &Path, args: &[String]) {
    let Some(ip_raw) = args.first() else {
        eprintln!("缺少 IP 参数");
        std::process::exit(2);
    };
    let ip: IpAddr = match ip_raw.parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("无效的 IP 地址: {ip_raw}");
            std::process::exit(2);
        }
    };
    let mut duration: u64 = 86400;
    let mut reason = "手动封禁".to_string();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--duration" if i + 1 < args.len() => {
                duration = args[i + 1].parse().unwrap_or(86400);
                i += 2;
            }
            "--reason" if i + 1 < args.len() => {
                reason = args[i + 1].clone();
                i += 2;
            }
            _ => i += 1,
        }
    }

    let cfg = GuardConfig::load(dir);
    if cfg.is_whitelisted(ip) {
        eprintln!("该 IP 位于白名单或受保护回环网段，拒绝封禁: {ip}");
        std::process::exit(1);
    }
    let fw = FirewallBackend::detect();
    if let Err(e) = fw.ensure_setup() {
        eprintln!("初始化防火墙失败: {e}");
        std::process::exit(1);
    }
    let mut eng = Engine::new(dir.to_path_buf(), cfg, fw);
    eng.apply_ban(ip, "manual", &reason, "", duration, 1, true, now_secs());
    println!("ok");
}

fn cmd_unban(dir: &Path, args: &[String]) {
    let Some(ip_raw) = args.first() else {
        eprintln!("缺少 IP 参数");
        std::process::exit(2);
    };
    let ip: IpAddr = match ip_raw.parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("无效的 IP 地址: {ip_raw}");
            std::process::exit(2);
        }
    };
    let cfg = GuardConfig::load(dir);
    let fw = FirewallBackend::detect();
    let mut eng = Engine::new(dir.to_path_buf(), cfg, fw);
    if let Err(e) = eng.unban(ip, now_secs()) {
        eprintln!("解封失败: {e}");
        std::process::exit(1);
    }
    println!("ok");
}

fn cmd_unban_all(dir: &Path) {
    let cfg = GuardConfig::load(dir);
    let fw = FirewallBackend::detect();
    let mut eng = Engine::new(dir.to_path_buf(), cfg, fw);
    if let Err(e) = eng.unban_all(now_secs()) {
        eprintln!("一键解封失败: {e}");
        std::process::exit(1);
    }
    println!("ok");
}

fn cmd_pick_knock_ports(args: &[String]) {
    let mut count = 3usize;
    let mut exclude: Vec<u16> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--count" if i + 1 < args.len() => {
                count = args[i + 1].parse().unwrap_or(3);
                i += 2;
            }
            "--exclude" if i + 1 < args.len() => {
                for tok in args[i + 1].split(',') {
                    if let Ok(p) = tok.trim().parse::<u16>() {
                        exclude.push(p);
                    }
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    let ports = pick_safe_high_ports(count, &exclude);
    if let Ok(j) = serde_json::to_string(&ports) {
        println!("{j}");
    }
}

fn cmd_clear() {
    let fw = FirewallBackend::detect();
    if let Err(e) = fw.clear() {
        eprintln!("清理防火墙规则失败: {e}");
        std::process::exit(1);
    }
    println!("ok");
}

fn cmd_run(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let cfg = GuardConfig::load(dir);
    let fw = FirewallBackend::detect();
    if let Err(e) = fw.ensure_setup() {
        eprintln!("[otter-guard] 防火墙初始化警告: {e}");
    }

    let mut eng = Engine::new(dir.to_path_buf(), cfg.clone(), fw);
    eng.restore_active_bans(now_secs());
    if let Err(e) = eng.firewall.sync_knock(&eng.config.knock, &eng.config.whitelist) {
        eprintln!("[otter-guard] knock 防火墙同步警告: {e}");
    }

    let (tx, rx) = mpsc::channel::<LogEvent>();
    spawn_ssh_collector(tx.clone(), cfg.ssh_log_files.clone());
    let web_watch = Arc::new(RwLock::new(WebWatchConfig {
        log_dirs: cfg.web_log_dirs.clone(),
        sites: cfg.web_sites.clone(),
    }));
    spawn_web_collector(tx, web_watch.clone());

    let (knock_tx, knock_rx) = mpsc::channel::<IpAddr>();
    let mut knock_handle: Option<KnockHandle> = if cfg.knock.enabled && cfg.knock.ports.len() >= 2 {
        Some(KnockHandle::spawn(
            cfg.knock.ports.clone(),
            cfg.knock.window_secs,
            knock_tx.clone(),
        ))
    } else {
        None
    };

    let cfg_path = GuardConfig::config_path(dir);
    let mut last_cfg_mtime = file_mtime(&cfg_path);
    let mut last_sweep = now_secs();
    let mut stats_dirty = false;
    let mut sampler = MetricsSampler::new();
    sampler.sample_and_write();

    loop {
        // 先处理已完成的敲门开门事件（非阻塞）
        while let Ok(ip) = knock_rx.try_recv() {
            let open_secs = eng.config.knock.open_secs.clamp(10, 3600);
            if let Err(e) = eng.firewall.allow_knock_ip(ip, open_secs) {
                eprintln!("[otter-guard] knock allow {ip} failed: {e}");
            } else {
                append_event(
                    dir,
                    &BanEvent {
                        ts: now_secs(),
                        action: "knock_allow".to_string(),
                        ip: ip.to_string(),
                        rule: "knock".to_string(),
                        reason: format!("敲门成功，放行 SSH {}", open_secs),
                        sample: format!("UDP {:?}", eng.config.knock.ports),
                        duration_secs: open_secs,
                        offenses: 0,
                    },
                );
            }
        }

        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(LogEvent::SshLine(line)) => {
                eng.state.ssh_lines = eng.state.ssh_lines.saturating_add(1);
                stats_dirty = true;
                if let Some(ip) = parse_ssh_line(&line) {
                    eng.state.ssh_hits = eng.state.ssh_hits.saturating_add(1);
                    let now = now_secs();
                    eng.record_hit("ssh", ip, "SSH 暴力破解", &line, now);
                }
            }
            Ok(LogEvent::WebLine { source, line }) => {
                eng.state.web_lines = eng.state.web_lines.saturating_add(1);
                stats_dirty = true;
                if let Some(hit) = parse_nginx_line(&line) {
                    let now = now_secs();
                    let sample = format!("[{source}] {} {} -> {}", hit.method, hit.path, hit.status);
                    if is_sensitive_probe(&hit.path, &eng.config.extra_probe_paths)
                        && is_scan_status(hit.status)
                    {
                        eng.state.web_hits = eng.state.web_hits.saturating_add(1);
                        eng.record_hit("web-probe", hit.ip, "网站敏感路径探测", &sample, now);
                    } else if is_scan_status(hit.status) {
                        eng.state.web_hits = eng.state.web_hits.saturating_add(1);
                        eng.record_hit("web-scan", hit.ip, "网站高频异常扫描", &sample, now);
                    }
                    if eng.config.web_cc.enabled {
                        eng.record_hit("web-cc", hit.ip, "网站高频请求防刷", &sample, now);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = now_secs();
        if now.saturating_sub(last_sweep) >= 10 {
            last_sweep = now;
            sampler.sample_and_write();
            eng.sweep_expired(now);
            let fn_cnt = eng.failing_count(now);
            if stats_dirty || eng.state.failing_now != fn_cnt {
                eng.state.failing_now = fn_cnt;
                let _ = eng.state.save(dir);
                stats_dirty = false;
            }
            let cur_mtime = file_mtime(&cfg_path);
            if cur_mtime != last_cfg_mtime {
                last_cfg_mtime = cur_mtime;
                let prev_knock = eng.config.knock.clone();
                let prev_wl = eng.config.whitelist.clone();
                eng.config = GuardConfig::load(dir);
                if let Ok(mut w) = web_watch.write() {
                    w.log_dirs = eng.config.web_log_dirs.clone();
                    w.sites = eng.config.web_sites.clone();
                }
                // 白名单变更时，自动解封刚加入白名单的 IP
                let to_unban: Vec<IpAddr> = eng
                    .state
                    .active_bans
                    .iter()
                    .filter_map(|b| b.ip.parse::<IpAddr>().ok())
                    .filter(|ip| eng.config.is_whitelisted(*ip))
                    .collect();
                for ip in to_unban {
                    let _ = eng.unban(ip, now);
                }
                // 敲门配置或白名单变化时，热重建敲门监听器与防火墙规则
                if eng.config.knock != prev_knock || eng.config.whitelist != prev_wl {
                    if let Some(h) = knock_handle.take() {
                        h.stop();
                    }
                    let _ = eng.firewall.sync_knock(&eng.config.knock, &eng.config.whitelist);
                    if eng.config.knock.enabled && eng.config.knock.ports.len() >= 2 {
                        knock_handle = Some(KnockHandle::spawn(
                            eng.config.knock.ports.clone(),
                            eng.config.knock.window_secs,
                            knock_tx.clone(),
                        ));
                    }
                }
            }
        }
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

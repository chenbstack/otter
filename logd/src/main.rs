use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use otter_logd::config::{DEFAULT_BASE_DIR, LogdConfig, ServiceLogRule, load_app_log_limits, load_app_log_rules};
use otter_logd::docker::{ContainerTarget, discover_app_containers, resolve_container_path};
use otter_logd::store::{LogEntry, LogStore, QueryRequest, parse_level_mask};
use otter_logd::tailer::{
    OffsetBook, expand_host_glob, now_ms, parse_docker_json_line, parse_plain_file_line,
    read_new_lines,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("otter-logd {VERSION}\n用法: otter-logd <daemon|query|status|version> [选项]");
        return ExitCode::from(2);
    };
    match cmd {
        "version" | "-v" | "--version" => {
            println!("{VERSION}");
            ExitCode::SUCCESS
        }
        "status" => cmd_status(&args[1..]),
        "query" => cmd_query(&args[1..]),
        "daemon" => cmd_daemon(&args[1..]),
        _ => {
            eprintln!("未知子命令: {cmd}");
            ExitCode::from(2)
        }
    }
}

fn default_config_path() -> PathBuf {
    PathBuf::from(format!("{DEFAULT_BASE_DIR}/config.json"))
}

fn find_flag(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{name}=")) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

fn cmd_status(args: &[String]) -> ExitCode {
    let cfg_path = find_flag(args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let cfg = LogdConfig::load(&cfg_path);
    let store = LogStore::new(cfg.data_path());
    let (disk_bytes, file_count, app_bytes) = store.disk_usage_by_app();
    let containers = discover_app_containers(Path::new(&cfg.docker_sock))
        .map(|v| v.len())
        .unwrap_or(0);
    let out = serde_json::json!({
        "version": VERSION,
        "retention_days": cfg.retention_days,
        "max_bytes": cfg.max_bytes,
        "disk_bytes": disk_bytes,
        "app_bytes": app_bytes,
        "file_count": file_count,
        "containers": containers,
        "data_dir": cfg.data_dir,
    });
    println!("{out}");
    ExitCode::SUCCESS
}

fn cmd_query(args: &[String]) -> ExitCode {
    let cfg_path = find_flag(args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let cfg = LogdConfig::load(&cfg_path);
    let Some(app) = find_flag(args, "--app").filter(|s| !s.is_empty()) else {
        eprintln!("缺少 --app <id>");
        return ExitCode::from(2);
    };
    let req = QueryRequest {
        app,
        service: find_flag(args, "--service").filter(|s| !s.is_empty()),
        container: find_flag(args, "--container").filter(|s| !s.is_empty()),
        source: find_flag(args, "--source").filter(|s| !s.is_empty()),
        since_ms: find_flag(args, "--since-ms").and_then(|s| s.parse().ok()),
        until_ms: find_flag(args, "--until-ms").and_then(|s| s.parse().ok()),
        level_mask: find_flag(args, "--level").map(|s| parse_level_mask(&s)).unwrap_or(0),
        keyword: find_flag(args, "--q").filter(|s| !s.trim().is_empty()),
        limit: find_flag(args, "--limit").and_then(|s| s.parse().ok()).unwrap_or(300),
    };
    let store = LogStore::new(cfg.data_path());
    match store.query(&req) {
        Ok(res) => match serde_json::to_string(&res) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("序列化失败: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("查询失败: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_daemon(args: &[String]) -> ExitCode {
    let cfg_path = find_flag(args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(default_config_path);
    let mut cfg = LogdConfig::load(&cfg_path);
    let store = LogStore::new(cfg.data_path());
    let mut offsets = OffsetBook::load(&cfg.offsets_file());

    let mut targets: Vec<ContainerTarget> = Vec::new();
    let mut rules: HashMap<(String, String), ServiceLogRule> = HashMap::new();
    let mut buffers: HashMap<(String, String), (Vec<LogEntry>, usize)> = HashMap::new();

    let mut last_discover = Instant::now() - Duration::from_secs(60);
    let mut last_flush = Instant::now();
    let mut last_prune = Instant::now() - Duration::from_secs(600);
    let mut offsets_dirty = false;

    loop {
        if last_discover.elapsed() >= Duration::from_secs(5) {
            cfg = LogdConfig::load(&cfg_path);
            rules = load_app_log_rules(Path::new(&cfg.apps_dir));
            if let Ok(found) = discover_app_containers(Path::new(&cfg.docker_sock)) {
                targets = found;
            }
            last_discover = Instant::now();
        }

        let mut total_buf_bytes = 0usize;
        for ct in &targets {
            let key = (ct.app.clone(), ct.service.clone());
            let rule = rules.get(&key).cloned().unwrap_or_default();

            // 模式 A：stdout / stderr（Docker json-file）
            if rule.capture_stdout && !ct.log_path.is_empty() {
                let off_key = format!("docker:{}", ct.id);
                if let Ok(lines) = read_new_lines(Path::new(&ct.log_path), &off_key, &mut offsets, 1000)
                    && !lines.is_empty()
                {
                    offsets_dirty = true;
                    let (vec, bytes) = buffers.entry(key.clone()).or_insert_with(|| (Vec::new(), 0));
                    for line in lines {
                        if let Some(entry) = parse_docker_json_line(&line, &ct.name) {
                            *bytes += entry.msg.len() + 64;
                            vec.push(entry);
                        }
                    }
                }
            }

            // 模式 B：容器内文件采集（优先 Mounts 映射，未挂载走 /proc/<pid>/root）
            for pat in &rule.file_paths {
                let Some(host_pat) = resolve_container_path(pat, &ct.mounts, ct.pid) else {
                    continue;
                };
                for host_file in expand_host_glob(&host_pat) {
                    // 反推展示用的容器内文件名
                    let display_src = if pat.contains('*') || pat.contains('?') {
                        let base_dir = Path::new(pat)
                            .parent()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let fname = host_file
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default();
                        format!("{}/{fname}", base_dir.trim_end_matches('/'))
                    } else {
                        pat.clone()
                    };
                    let off_key = format!("file:{}:{}", ct.id, host_file.display());
                    if let Ok(lines) = read_new_lines(&host_file, &off_key, &mut offsets, 1000)
                        && !lines.is_empty()
                    {
                        offsets_dirty = true;
                        let (vec, bytes) = buffers.entry(key.clone()).or_insert_with(|| (Vec::new(), 0));
                        for line in lines {
                            if let Some(entry) = parse_plain_file_line(&line, &ct.name, &display_src) {
                                *bytes += entry.msg.len() + 64;
                                vec.push(entry);
                            }
                        }
                    }
                }
            }
        }

        for (_, bytes) in buffers.values() {
            total_buf_bytes += *bytes;
        }

        if total_buf_bytes >= cfg.flush_bytes
            || (total_buf_bytes > 0 && last_flush.elapsed() >= Duration::from_secs(cfg.flush_interval_secs.max(1)))
        {
            for ((app, svc), (entries, bytes)) in buffers.iter_mut() {
                if !entries.is_empty() {
                    let _ = store.append_entries(app, svc, entries);
                    entries.clear();
                    *bytes = 0;
                }
            }
            if offsets_dirty {
                let _ = offsets.save(&cfg.offsets_file());
                offsets_dirty = false;
            }
            last_flush = Instant::now();
        }

        if last_prune.elapsed() >= Duration::from_secs(600) {
            let app_limits = load_app_log_limits(Path::new(&cfg.apps_dir));
            let _ = store.enforce_retention_with_app_limits(cfg.retention_days, cfg.max_bytes, &app_limits, now_ms());
            last_prune = Instant::now();
        }

        thread::sleep(Duration::from_millis(cfg.poll_interval_ms.clamp(200, 10_000)));
    }
}

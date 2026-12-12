//! `otter-helper diagnose`：一次性只读采集服务器深度巡检事实（JSON）。
//!
//! 只做只读读取，不修改任何状态，永不输出环境变量值或敏感私钥：
//! 1. 通过 `/var/run/docker.sock` 读取所有容器的重启次数、OOMKilled、ExitCode、Health 状态与最后一条健康检查输出、内存上限及环境变量键名（仅键名）；
//! 2. 读取失败的 systemd 单元（`systemctl --failed --no-legend --plain`，若无 systemctl 则静默为空）；
//! 3. 扫描 Otter 运维日志（`renew.log` / `update.log` / `.schedule.log`）末尾最多 32KB，抽取最近报错摘要；
//! 4. 检查 `/opt/otter` 关键索引目录与配置文件权限是否过宽（不依赖 `find`）。

use crate::docker_sock::DockerSock;
use crate::util::{R, op};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_TAIL_BYTES: u64 = 32 * 1024;
const MAX_AUTH_TAIL_BYTES: u64 = 512 * 1024;
const MAX_LOG_ERRORS: usize = 12;
const LARGE_LOG_MIN_BYTES: u64 = 256 * 1024 * 1024;

pub fn run(sock_path: &str, timeout_secs: u64) -> R<()> {
    let t0 = Instant::now();
    let timeout = Duration::from_secs(timeout_secs.clamp(3, 60));

    let (containers, large_logs, container_software) = collect_containers(sock_path, timeout);
    let failed_units = collect_failed_units();
    let log_errors = collect_log_errors();
    let perm_issues = collect_perm_issues();
    let ssh_brute = collect_ssh_brute();
    let firewall = collect_firewall();
    let inode_high = collect_high_inodes();
    let docker_2375_exposed = detect_docker_2375_exposed();
    let ntp_synced = detect_ntp_synced();
    let db_backups = collect_db_backups();
    let updatable_containers = collect_updatable_containers();
    let software = collect_software_packages();

    let ts_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let payload = json!({
        "ts_ms": ts_ms,
        "elapsed_us": t0.elapsed().as_micros() as u64,
        "containers": containers,
        "large_logs": large_logs,
        "failed_units": failed_units,
        "log_errors": log_errors,
        "perm_issues": perm_issues,
        "ssh_brute": ssh_brute,
        "firewall": firewall,
        "inode_high": inode_high,
        "docker_2375_exposed": docker_2375_exposed,
        "ntp_synced": ntp_synced,
        "db_backups": db_backups,
        "updatable_containers": updatable_containers,
        "software": software,
        "container_software": container_software,
    });
    println!("{payload}");
    Ok(())
}

fn collect_containers(sock_path: &str, timeout: Duration) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let sock = DockerSock::new(sock_path);
    let Ok(list_resp) = sock.get("/containers/json?all=1", &[], timeout) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    if list_resp.status >= 400 {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let Ok(list_json) = list_resp.json() else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let Some(items) = list_json.as_array() else {
        return (Vec::new(), Vec::new(), Vec::new());
    };

    let mut out = Vec::with_capacity(items.len());
    let mut large_logs = Vec::new();
    let mut probe_targets: Vec<(String, String, Vec<(String, String)>)> = Vec::new();
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str) else { continue };
        let status = item.get("Status").and_then(Value::as_str).unwrap_or("").to_string();
        let Ok(resp) = sock.get(&format!("/containers/{id}/json"), &[], timeout) else { continue };
        if resp.status >= 400 {
            continue;
        }
        let Ok(v) = resp.json() else { continue };
        if let Some(row) = parse_container_diag(&v, &status) {
            let cname = row.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let image = row.get("image").and_then(Value::as_str).unwrap_or("").to_string();
            let is_running = row.get("state").and_then(Value::as_str) == Some("running");
            if let Some(log_path) = v.get("LogPath").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if let Ok(meta) = fs::metadata(log_path) {
                    if meta.len() >= LARGE_LOG_MIN_BYTES {
                        large_logs.push(json!({
                            "name": cname,
                            "path": log_path,
                            "size_bytes": meta.len(),
                        }));
                    }
                }
            }
            if is_running && !cname.is_empty() && probe_targets.len() < 16 {
                let env_runtimes = extract_public_runtime_envs(&v);
                probe_targets.push((cname, image, env_runtimes));
            }
            out.push(row);
        }
    }
    let ct_sw = collect_container_software(&probe_targets);
    (out, large_logs, ct_sw)
}

/// 仅提取公开的官方运行时版本环境变量（白名单，绝不触碰任何业务/机密环境变量）
fn extract_public_runtime_envs(v: &Value) -> Vec<(String, String)> {
    const ALLOW: &[(&str, &str)] = &[
        ("PHP_VERSION", "php"),
        ("NGINX_VERSION", "nginx"),
        ("RESTY_VERSION", "openresty"),
        ("NODE_VERSION", "node"),
        ("PYTHON_VERSION", "python"),
        ("GOLANG_VERSION", "go"),
        ("PG_VERSION", "postgresql"),
        ("PG_MAJOR", "postgresql"),
        ("REDIS_VERSION", "redis"),
        ("MYSQL_VERSION", "mysql"),
        ("MARIADB_VERSION", "mariadb"),
        ("JAVA_VERSION", "java"),
    ];
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    if let Some(arr) = v.pointer("/Config/Env").and_then(Value::as_array) {
        for item in arr {
            let Some(kv) = item.as_str() else { continue };
            let Some((k, val)) = kv.split_once('=') else { continue };
            let val = val.trim();
            if val.is_empty() {
                continue;
            }
            for &(ek, rt) in ALLOW {
                if k == ek && seen.insert(rt) {
                    out.push((rt.to_string(), val.to_string()));
                }
            }
        }
    }
    out
}

/// 并发探测运行中容器内的 OS 生态、核心软件包与自编译运行时版本（如 PHP）
fn collect_container_software(targets: &[(String, String, Vec<(String, String)>)]) -> Vec<Value> {
    if targets.is_empty() || !cmd_exists("docker") {
        return Vec::new();
    }
    let script = r#"
printf '@@OS\n'
[ -f /etc/os-release ] && cat /etc/os-release 2>/dev/null || true
printf '\n@@PHP\n'
if command -v php >/dev/null 2>&1; then php -r 'echo PHP_VERSION;' 2>/dev/null || true; fi
printf '\n@@PKGS\n'
if command -v dpkg-query >/dev/null 2>&1; then
  printf 'TYPE=dpkg\n'
  dpkg-query -W -f='${Package}\t${Source}\t${Version}\n' 'php*' 'nginx*' 'openresty*' 'openssl' 'libssl*' 'curl' 'libcurl*' 'python3*' 'nodejs' 'redis*' 'postgresql*' 'mariadb*' 'mysql*' 'libc6' 2>/dev/null || true
elif command -v apk >/dev/null 2>&1; then
  printf 'TYPE=apk\n'
  apk info -v 2>/dev/null | grep -E '^(php|nginx|openresty|openssl|libssl|curl|libcurl|python3|nodejs|redis|postgresql|mariadb|mysql|musl)' | head -n 40 || true
elif command -v rpm >/dev/null 2>&1; then
  printf 'TYPE=rpm\n'
  rpm -qa --qf '%{NAME}\t%{SOURCERPM}\t%{VERSION}-%{RELEASE}\n' 'php*' 'nginx*' 'openresty*' 'openssl*' 'curl*' 'python3*' 'nodejs*' 'redis*' 'postgresql*' 'mariadb*' 'mysql*' 'glibc' 2>/dev/null | head -n 40 || true
fi
"#;

    let results: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for (cname, image, env_rts) in targets {
            let res_ref = &results;
            s.spawn(move || {
                let mut runtimes = env_rts.clone();
                let mut ecosystem = String::new();
                let mut os_id = String::new();
                let mut packages: Vec<Value> = Vec::new();

                let out_opt = if cmd_exists("timeout") {
                    Command::new("timeout")
                        .args(["2", "docker", "exec", cname, "sh", "-c", script])
                        .output()
                        .ok()
                } else {
                    Command::new("docker")
                        .args(["exec", cname, "sh", "-c", script])
                        .output()
                        .ok()
                };
                if let Some(o) = out_opt
                    && o.status.success()
                {
                    let txt = String::from_utf8_lossy(&o.stdout);
                    if let Some((_, after_os)) = txt.split_once("@@OS\n") {
                        let (os_sec, rest) = after_os.split_once("@@PHP\n").unwrap_or((after_os, ""));
                        let (php_sec, pkg_sec) = rest.split_once("@@PKGS\n").unwrap_or((rest, ""));
                        let (oid, _over, eco) = parse_os_release(os_sec);
                        os_id = oid;
                        ecosystem = eco;
                        let php_ver = php_sec.trim();
                        if !php_ver.is_empty() && !runtimes.iter().any(|(r, _)| r == "php") {
                            runtimes.push(("php".to_string(), php_ver.to_string()));
                        }
                        if let Some(body) = pkg_sec.strip_prefix("TYPE=dpkg\n") {
                            packages = parse_dpkg_lines(body);
                        } else if let Some(body) = pkg_sec.strip_prefix("TYPE=apk\n") {
                            packages = parse_apk_lines(body);
                        } else if let Some(body) = pkg_sec.strip_prefix("TYPE=rpm\n") {
                            packages = parse_rpm_lines(body);
                        }
                    }
                }

                if !runtimes.is_empty() || !packages.is_empty() {
                    let rt_json: Vec<Value> = runtimes
                        .into_iter()
                        .map(|(n, v)| json!({ "name": n, "version": v }))
                        .collect();
                    if let Ok(mut g) = res_ref.lock() {
                        g.push(json!({
                            "container": cname,
                            "image": image,
                            "os_id": os_id,
                            "ecosystem": ecosystem,
                            "runtimes": rt_json,
                            "packages": packages,
                        }));
                    }
                }
            });
        }
    });
    let mut out = results.into_inner().unwrap_or_default();
    out.sort_by(|a, b| {
        a.get("container")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("container").and_then(Value::as_str).unwrap_or(""))
    });
    out
}

fn parse_container_diag(v: &Value, status_summary: &str) -> Option<Value> {
    let name = v.get("Name").and_then(Value::as_str)?.trim().trim_start_matches('/').to_string();
    if name.is_empty() {
        return None;
    }
    let cfg = v.get("Config");
    let image = cfg.and_then(|c| c.get("Image")).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let restarts = v.get("RestartCount").and_then(Value::as_u64).unwrap_or(0) as u32;
    let state = v.get("State");
    let state_status = state.and_then(|s| s.get("Status")).and_then(Value::as_str).unwrap_or("").to_string();
    let oom_killed = state.and_then(|s| s.get("OOMKilled")).and_then(Value::as_bool).unwrap_or(false);
    let exit_code = state.and_then(|s| s.get("ExitCode")).and_then(Value::as_i64).unwrap_or(0) as i32;
    let health_obj = state.and_then(|s| s.get("Health"));
    let health = health_obj.and_then(|h| h.get("Status")).and_then(Value::as_str).unwrap_or("").to_string();
    let health_log = health_obj
        .and_then(|h| h.get("Log"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|last| last.get("Output"))
        .and_then(Value::as_str)
        .map(|s| truncate_utf8(s.trim(), 240))
        .unwrap_or_default();
    let mem_limit = v.get("HostConfig").and_then(|h| h.get("Memory")).and_then(Value::as_u64).unwrap_or(0);

    // 严格脱敏：只输出环境变量键名，永不输出任何值
    let mut env_keys: Vec<String> = Vec::new();
    if let Some(arr) = cfg.and_then(|c| c.get("Env")).and_then(Value::as_array) {
        for item in arr {
            let Some(kv) = item.as_str() else { continue };
            let key = kv.split_once('=').map(|(k, _)| k).unwrap_or(kv).trim();
            if !key.is_empty() && !env_keys.iter().any(|k| k == key) {
                env_keys.push(key.to_string());
            }
        }
    }

    Some(json!({
        "name": name,
        "image": image,
        "state": state_status,
        "status": status_summary,
        "restarts": restarts,
        "oom_killed": oom_killed,
        "exit_code": exit_code,
        "health": health,
        "health_log": health_log,
        "mem_limit": mem_limit,
        "env_keys": env_keys,
    }))
}

fn collect_failed_units() -> Vec<Value> {
    let Ok(out) = Command::new("systemctl")
        .args(["--failed", "--no-legend", "--plain", "--no-pager"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_failed_units(&String::from_utf8_lossy(&out.stdout))
}

fn parse_failed_units(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let _load = parts.next().unwrap_or("");
        let _active = parts.next().unwrap_or("");
        let sub = parts.next().unwrap_or("failed");
        let desc = parts.collect::<Vec<_>>().join(" ");
        out.push(json!({
            "name": name,
            "sub": sub,
            "desc": truncate_utf8(&desc, 160),
        }));
        if out.len() >= 20 {
            break;
        }
    }
    out
}

fn collect_log_errors() -> Vec<Value> {
    let sources = [
        ("renew.log", "/opt/otter/websites/logs/renew.log"),
        ("update.log", "/opt/otter/docker/update.log"),
        ("schedule.log", "/opt/otter/jobs/.schedule.log"),
    ];
    let mut out = Vec::new();
    for (label, path) in sources {
        let Some(tail) = read_tail_text(Path::new(path), MAX_LOG_TAIL_BYTES) else { continue };
        for line in extract_error_lines(&tail, 4) {
            out.push(json!({
                "source": label,
                "line": line,
            }));
            if out.len() >= MAX_LOG_ERRORS {
                return out;
            }
        }
    }
    out
}

fn read_tail_text(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    let _ = f.take(max_bytes).read_to_end(&mut buf);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_error_lines(text: &str, max_count: usize) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines().rev() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_ascii_lowercase();
        let is_err = low.contains("err") || low.contains("fail") || low.contains("fatal") || t.contains("失败") || t.contains("报错");
        if is_err {
            found.push(truncate_utf8(t, 220));
            if found.len() >= max_count {
                break;
            }
        }
    }
    found.reverse();
    found
}

#[cfg(unix)]
fn collect_perm_issues() -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;

    let mut issues = Vec::new();
    let tight_dirs = [
        "/opt/otter/websites/accounts",
        "/opt/otter/websites/certs",
        "/opt/otter/firewall",
        "/opt/otter/secrets",
    ];
    for dir in tight_dirs {
        if let Ok(meta) = fs::metadata(dir) {
            if meta.permissions().mode() & 0o007 != 0 {
                issues.push(dir.to_string());
            }
        }
    }
    let tight_files = [
        "/opt/otter/websites/target.env",
        "/opt/otter/websites/conf/nginx.conf",
    ];
    for f in tight_files {
        if let Ok(meta) = fs::metadata(f) {
            if meta.permissions().mode() & 0o004 != 0 {
                issues.push(f.to_string());
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/opt/otter/websites/conf/conf.d") {
        for entry in entries.flatten().take(50) {
            let path = entry.path();
            if path.is_file() {
                if let Ok(meta) = entry.metadata() {
                    if meta.permissions().mode() & 0o004 != 0 {
                        issues.push(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    issues
}

#[cfg(not(unix))]
fn collect_perm_issues() -> Vec<String> {
    Vec::new()
}

// ---- SSH 24h 暴力破解统计 -----------------------------------------------------

fn collect_ssh_brute() -> Value {
    let mut text_24h = String::new();
    let mut text_7d = String::new();
    // 优先 journalctl（24h 爆破 + 7d 登录审计，支持无 auth.log 的现代发行版）
    if let Ok(out) = Command::new("journalctl")
        .args(["-u", "ssh", "-u", "sshd", "--since", "24 hours ago", "--no-pager", "-q", "-n", "5000"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            text_24h = String::from_utf8_lossy(&out.stdout).into_owned();
        }
    }
    if let Ok(out) = Command::new("journalctl")
        .args(["-u", "ssh", "-u", "sshd", "--since", "7 days ago", "--no-pager", "-q", "-n", "8000"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            text_7d = String::from_utf8_lossy(&out.stdout).into_owned();
        }
    }
    // 兜底读取 /var/log/auth.log 或 /var/log/secure 末尾
    if text_24h.trim().is_empty() || text_7d.trim().is_empty() {
        for p in ["/var/log/auth.log", "/var/log/secure"] {
            if let Some(tail) = read_tail_text(Path::new(p), MAX_AUTH_TAIL_BYTES) {
                if !tail.trim().is_empty() {
                    if text_24h.trim().is_empty() {
                        text_24h = tail.clone();
                    }
                    if text_7d.trim().is_empty() {
                        text_7d = tail;
                    }
                    break;
                }
            }
        }
    }

    let (failed_24h, unique_ips, top_ips) = parse_ssh_brute_log(&text_24h);
    let (accepted_7d, accepted_ips, recent_logins) = parse_ssh_accepted_log(&text_7d);
    let current_client_ip = detect_current_ssh_client_ip();
    let (password_auth, permit_root_login) = detect_sshd_security();
    let top_json: Vec<Value> = top_ips.into_iter().map(|(ip, cnt)| json!([ip, cnt])).collect();
    let acc_ips_json: Vec<Value> = accepted_ips
        .into_iter()
        .map(|(ip, cnt, pw, users)| json!([ip, cnt, pw, users]))
        .collect();
    let recent_json: Vec<Value> = recent_logins
        .into_iter()
        .map(|(ts, user, ip, method)| json!([ts, user, ip, method]))
        .collect();
    json!({
        "failed_24h": failed_24h,
        "unique_ips": unique_ips,
        "top_ips": top_json,
        "password_auth": password_auth,
        "permit_root_login": permit_root_login,
        "current_client_ip": current_client_ip,
        "accepted_7d": accepted_7d,
        "accepted_ips": acc_ips_json,
        "recent_logins": recent_json,
    })
}

fn detect_current_ssh_client_ip() -> Option<String> {
    for var in ["SSH_CONNECTION", "SSH_CLIENT"] {
        if let Ok(val) = std::env::var(var) {
            if let Some(tok) = val.split_whitespace().next() {
                let clean = tok.trim_matches(|c: char| matches!(c, '[' | ']'));
                if is_ip_token(clean) {
                    return Some(clean.to_string());
                }
            }
        }
    }
    None
}

/// 解析 SSH 成功登录记录：`Accepted <method> for <user> from <ip> port ...`
fn parse_ssh_accepted_log(text: &str) -> (u32, Vec<(String, u32, bool, String)>, Vec<(String, String, String, String)>) {
    let mut total: u32 = 0;
    // ip -> (count, has_password, users)
    let mut by_ip: HashMap<String, (u32, bool, Vec<String>)> = HashMap::new();
    let mut recent: Vec<(String, String, String, String)> = Vec::new();

    for line in text.lines() {
        let Some(acc_idx) = line.find("Accepted ") else { continue };
        let rest = &line[acc_idx + 9..];
        let parts: Vec<&str> = rest.split_whitespace().collect();
        // 典型格式: Accepted publickey for root from 1.2.3.4 port 54321 ssh2
        if parts.len() < 5 || parts[1] != "for" || parts[3] != "from" {
            continue;
        }
        let method = parts[0].to_ascii_lowercase();
        let user = parts[2].to_string();
        let ip = parts[4].trim_matches(|c: char| matches!(c, '[' | ']' | ',' | ';')).to_string();
        if !is_ip_token(&ip) {
            continue;
        }
        // 提取行首时间（兼容 `Dec 11 10:15:23` 与 `2026-12-11T10:15:23+0800`）
        let ts = extract_log_time_prefix(line);
        let is_pw = method.contains("password") || method.contains("keyboard-interactive");
        total = total.saturating_add(1);
        let entry = by_ip.entry(ip.clone()).or_insert_with(|| (0, false, Vec::new()));
        entry.0 = entry.0.saturating_add(1);
        if is_pw {
            entry.1 = true;
        }
        if !entry.2.iter().any(|u| u == &user) && entry.2.len() < 4 {
            entry.2.push(user.clone());
        }
        recent.push((ts, user, ip, method));
    }

    let mut ips: Vec<(String, u32, bool, String)> = by_ip
        .into_iter()
        .map(|(ip, (cnt, pw, users))| (ip, cnt, pw, users.join(",")))
        .collect();
    ips.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ips.truncate(12);

    recent.reverse();
    recent.truncate(8);
    (total, ips, recent)
}

fn extract_log_time_prefix(line: &str) -> String {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.is_empty() {
        return String::new();
    }
    // ISO 格式：2026-12-11T10:15:23+08:00
    if cols[0].len() >= 16 && cols[0].as_bytes().get(4) == Some(&b'-') {
        return cols[0][..16].replace('T', " ");
    }
    // syslog 格式：Dec 11 10:15:23
    if cols.len() >= 3 && cols[2].contains(':') {
        return format!("{} {} {}", cols[0], cols[1], cols[2]);
    }
    cols[0].to_string()
}

fn parse_ssh_brute_log(text: &str) -> (u32, u32, Vec<(String, u32)>) {
    let mut total: u32 = 0;
    let mut by_ip: HashMap<String, u32> = HashMap::new();
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        let is_ssh = low.contains("sshd");
        let is_fail = low.contains("failed password")
            || low.contains("invalid user")
            || low.contains("authentication failure")
            || low.contains("failed publickey")
            || low.contains("connection closed by authenticating user")
            || low.contains("maximum authentication attempts exceeded");
        if !is_fail || (!is_ssh && !low.contains("failed password") && !low.contains("invalid user")) {
            continue;
        }
        total = total.saturating_add(1);
        if let Some(ip) = extract_ssh_ip(line) {
            *by_ip.entry(ip).or_insert(0) += 1;
        }
    }
    let unique = by_ip.len() as u32;
    let mut pairs: Vec<(String, u32)> = by_ip.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    pairs.truncate(5);
    (total, unique, pairs)
}

fn extract_ssh_ip(line: &str) -> Option<String> {
    // 1. 常见格式：`from <ip> port ...`
    if let Some(idx) = line.find(" from ") {
        let rest = &line[idx + 6..];
        if let Some(tok) = rest.split_whitespace().next() {
            let clean = tok.trim_matches(|c: char| matches!(c, '[' | ']' | ',' | ';'));
            if is_ip_token(clean) {
                return Some(clean.to_string());
            }
        }
    }
    // 2. PAM 格式：`rhost=<ip>`
    if let Some(idx) = line.find("rhost=") {
        let rest = &line[idx + 6..];
        if let Some(tok) = rest.split_whitespace().next() {
            let clean = tok.trim_matches(|c: char| matches!(c, '[' | ']' | ',' | ';'));
            if is_ip_token(clean) {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn is_ip_token(s: &str) -> bool {
    s.parse::<std::net::IpAddr>().is_ok()
}

fn detect_sshd_security() -> (Option<bool>, Option<String>) {
    let mut pw_auth = None;
    let mut root_login = None;
    if let Ok(out) = Command::new("sshd").arg("-T").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                let Some(k) = parts.next() else { continue };
                let Some(v) = parts.next() else { continue };
                if k.eq_ignore_ascii_case("passwordauthentication") {
                    pw_auth = Some(v.eq_ignore_ascii_case("yes"));
                } else if k.eq_ignore_ascii_case("permitrootlogin") {
                    root_login = Some(v.to_ascii_lowercase());
                }
            }
        }
    }
    (pw_auth, root_login)
}

// ---- 防火墙状态检测 -----------------------------------------------------------

fn collect_firewall() -> Value {
    let mut installed: Vec<&str> = Vec::new();
    let mut backends: Vec<&str> = Vec::new();

    if cmd_exists("ufw") {
        installed.push("ufw");
        if let Ok(out) = Command::new("ufw").arg("status").output() {
            let s = String::from_utf8_lossy(&out.stdout);
            if s.lines().any(|l| l.trim().eq_ignore_ascii_case("Status: active")) {
                backends.push("ufw");
            }
        }
    }

    if cmd_exists("firewall-cmd") {
        installed.push("firewalld");
        if Command::new("systemctl")
            .args(["is-active", "--quiet", "firewalld"])
            .status()
            .is_ok_and(|st| st.success())
        {
            backends.push("firewalld");
        }
    }

    if cmd_exists("nft") {
        installed.push("nftables");
        let nft_active = Command::new("nft")
            .args(["list", "table", "inet", "otter"])
            .output()
            .is_ok_and(|o| o.status.success())
            || Command::new("nft")
                .args(["list", "ruleset"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .is_some_and(|o| nft_ruleset_active(&String::from_utf8_lossy(&o.stdout)));
        if nft_active {
            backends.push("nftables");
        }
    }

    if cmd_exists("iptables") {
        installed.push("iptables");
        let ipt_active = Command::new("iptables")
            .args(["-w", "-S"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| iptables_filter_active(&String::from_utf8_lossy(&o.stdout)));
        if ipt_active {
            backends.push("iptables");
        }
    }

    json!({
        "checked": true,
        "active": !backends.is_empty(),
        "backends": backends,
        "installed": installed,
    })
}

/// 判断 `iptables -S`（filter 表）中 `INPUT` 链是否处于有效拦截状态：
/// - `INPUT` 默认策略为 DROP/REJECT
/// - `INPUT` 挂载了 `OTTER-INPUT`
/// - `INPUT` 或从 `INPUT` 可达的任意自定义跳转链（如 1PANEL_BASIC / YJ-FIREWALL-INPUT / f2b-* 等）包含 DROP/REJECT 规则
fn iptables_filter_active(rules: &str) -> bool {
    let mut jumps: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut has_drop_or_reject: HashSet<&str> = HashSet::new();

    for raw in rules.lines() {
        let line = raw.trim();
        if line == "-P INPUT DROP" || line == "-P INPUT REJECT" {
            return true;
        }
        let Some(rest) = line.strip_prefix("-A ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(chain) = parts.next() else {
            continue;
        };
        let mut target: Option<&str> = None;
        while let Some(tok) = parts.next() {
            if tok == "-j" || tok == "--jump" || tok == "-g" || tok == "--goto" {
                target = parts.next();
                break;
            }
        }
        let Some(t) = target else {
            continue;
        };
        if chain == "INPUT" && t == "OTTER-INPUT" {
            return true;
        }
        if t == "DROP" || t == "REJECT" {
            has_drop_or_reject.insert(chain);
        } else if !matches!(t, "ACCEPT" | "RETURN" | "LOG" | "NFLOG" | "MARK" | "CONNMARK") {
            jumps.entry(chain).or_default().push(t);
        }
    }

    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: Vec<&str> = vec!["INPUT"];
    while let Some(cur) = queue.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if has_drop_or_reject.contains(cur) {
            return true;
        }
        if let Some(nexts) = jumps.get(cur) {
            for &nx in nexts {
                if !visited.contains(nx) {
                    queue.push(nx);
                }
            }
        }
    }
    false
}

/// 判断 `nft list ruleset` 中是否存在生效的 input 拦截链（policy drop 或含 drop/reject 规则）
fn nft_ruleset_active(ruleset: &str) -> bool {
    let mut in_input_chain = false;
    let mut depth = 0i32;
    for raw in ruleset.lines() {
        let line = raw.trim();
        if !in_input_chain {
            if line.contains("hook input") {
                if line.contains("policy drop") || line.contains("policy reject") {
                    return true;
                }
                in_input_chain = true;
                depth = 1;
            }
        } else {
            if line.contains('{') {
                depth += line.matches('{').count() as i32;
            }
            if line.contains("policy drop")
                || line.contains("policy reject")
                || line.split_whitespace().any(|tok| tok == "drop" || tok == "reject")
            {
                return true;
            }
            if line.contains('}') {
                depth -= line.matches('}').count() as i32;
                if depth <= 0 {
                    in_input_chain = false;
                    depth = 0;
                }
            }
        }
    }
    false
}

fn cmd_exists(bin: &str) -> bool {
    for dir in ["/usr/sbin", "/usr/bin", "/sbin", "/bin"] {
        if Path::new(dir).join(bin).is_file() {
            return true;
        }
    }
    false
}

// ---- 磁盘 inode 水位检测 ------------------------------------------------------

fn collect_high_inodes() -> Vec<Value> {
    let Ok(out) = Command::new("df").args(["-PTi"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_df_inodes(&String::from_utf8_lossy(&out.stdout))
}

fn parse_df_inodes(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let fstype = cols[1].to_ascii_lowercase();
        if matches!(fstype.as_str(), "tmpfs" | "devtmpfs" | "squashfs" | "overlay" | "proc" | "sysfs" | "cgroup" | "cgroup2") {
            continue;
        }
        let total: u64 = cols[2].parse().unwrap_or(0);
        let used: u64 = cols[3].parse().unwrap_or(0);
        let pct_str = cols[5].trim_end_matches('%');
        let pct: u32 = pct_str.parse().unwrap_or(0);
        let mount = cols[6..].join(" ");
        if total > 0 && pct >= 80 && !mount.starts_with("/snap/") {
            out.push(json!({
                "mount": mount,
                "used_pct": pct,
                "used": used,
                "total": total,
            }));
        }
    }
    out
}

// ---- Docker 2375 未加密远程端口暴露检测 --------------------------------------

fn detect_docker_2375_exposed() -> bool {
    for (path, is_v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        if let Ok(text) = fs::read_to_string(path) {
            if proc_net_has_exposed_port(&text, 2375, is_v6) {
                return true;
            }
        }
    }
    false
}

fn proc_net_has_exposed_port(text: &str, target_port: u16, is_v6: bool) -> bool {
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 || cols[3] != "0A" {
            continue;
        }
        let Some((ip_hex, port_hex)) = cols[1].split_once(':') else { continue };
        let Ok(port) = u16::from_str_radix(port_hex, 16) else { continue };
        if port != target_port {
            continue;
        }
        // 非回环监听才算暴露（IPv4 127.x.x.x 小端末字节为 7F；IPv6 ::1 末 8 字节为 01000000）
        let is_loopback = if !is_v6 {
            ip_hex.len() == 8 && ip_hex.ends_with("7F")
        } else {
            ip_hex == "00000000000000000000000001000000"
        };
        if !is_loopback {
            return true;
        }
    }
    false
}

// ---- 系统时钟 NTP 同步检测 ----------------------------------------------------

fn detect_ntp_synced() -> Option<bool> {
    let out = Command::new("timedatectl")
        .args(["show", "-p", "NTPSynchronized", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
    match val.as_str() {
        "yes" | "true" | "1" => Some(true),
        "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

// ---- 数据库最近备份时间戳扫描 -------------------------------------------------

fn collect_db_backups() -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    let root = Path::new("/opt/otter/databases/backups");
    let Ok(entries) = fs::read_dir(root) else { return map };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let mut latest: u64 = 0;
        if let Ok(files) = fs::read_dir(&path) {
            for f in files.flatten() {
                let fname = f.file_name();
                if fname.to_str().is_some_and(|s| s.starts_with('.')) {
                    continue;
                }
                if let Ok(meta) = f.metadata() {
                    if meta.is_file() && meta.len() > 0 {
                        if let Ok(mt) = meta.modified() {
                            let secs = mt.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                            if secs > latest {
                                latest = secs;
                            }
                        }
                    }
                }
            }
        }
        if latest > 0 {
            map.insert(name, json!(latest));
        }
    }
    map
}

// ---- 读取 check-cache.json 汇总有可用更新的容器 -------------------------------

fn collect_updatable_containers() -> Vec<String> {
    let Ok(text) = fs::read_to_string("/opt/otter/docker/check-cache.json") else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(map) = v.get("containers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<String> = map
        .iter()
        .filter(|(_, rec)| rec.get("status").and_then(Value::as_str) == Some("update"))
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[allow(dead_code)]
fn _keep_op_import() {
    let _ = op("");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_container_diag_strips_env_values_and_keeps_health() {
        let v = json!({
            "Name": "/api-1",
            "RestartCount": 4,
            "Config": {
                "Image": "ghcr.io/demo/api:latest",
                "Env": ["DATABASE_URL=postgres://secret:pass@db/app", "PORT=8080", "API_KEY=sk-12345"]
            },
            "HostConfig": { "Memory": 536870912 },
            "State": {
                "Status": "running",
                "OOMKilled": true,
                "ExitCode": 137,
                "Health": {
                    "Status": "unhealthy",
                    "Log": [{ "Output": "curl: (7) Failed to connect" }]
                }
            }
        });
        let row = parse_container_diag(&v, "Up 5m (unhealthy)").unwrap();
        let text = row.to_string();
        assert!(!text.contains("secret"));
        assert!(!text.contains("sk-12345"));
        assert_eq!(row["name"], "api-1");
        assert_eq!(row["restarts"], 4);
        assert_eq!(row["oom_killed"], true);
        assert_eq!(row["exit_code"], 137);
        assert_eq!(row["health"], "unhealthy");
        assert_eq!(row["env_keys"], json!(["DATABASE_URL", "PORT", "API_KEY"]));
    }

    #[test]
    fn parse_failed_units_and_extract_errors_work() {
        let units = parse_failed_units("docker.service loaded failed failed Docker Application Container Engine\n");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0]["name"], "docker.service");
        assert_eq!(units[0]["sub"], "failed");

        let errs = extract_error_lines("2026-12-10 OK\n2026-12-10 ERR cert renew failed\n2026-12-10 done\n", 4);
        assert_eq!(errs, vec!["2026-12-10 ERR cert renew failed"]);
    }

    #[test]
    fn parse_ssh_brute_log_counts_and_ranks_ips() {
        let log = "\
Dec 11 08:01:01 srv sshd[123]: Failed password for root from 203.0.113.5 port 44122 ssh2
Dec 11 08:01:02 srv sshd[124]: Failed password for invalid user admin from 203.0.113.5 port 44123 ssh2
Dec 11 08:01:03 srv sshd[125]: Invalid user test from 198.51.100.7 port 51000
Dec 11 08:01:04 srv sshd[126]: pam_unix(sshd:auth): authentication failure; logname= uid=0 rhost=203.0.113.5
Dec 11 08:01:05 srv sshd[127]: Accepted publickey for root from 192.0.2.1 port 55555 ssh2
";
        let (total, uniq, top) = parse_ssh_brute_log(log);
        assert_eq!(total, 4);
        assert_eq!(uniq, 2);
        assert_eq!(top, vec![("203.0.113.5".to_string(), 3), ("198.51.100.7".to_string(), 1)]);
    }

    #[test]
    fn parse_df_inodes_and_docker_2375_detect_correctly() {
        let df = "\
Filesystem     Type     Inodes  IUsed   IFree IUse% Mounted on
/dev/vda1      ext4    1000000 920000   80000   92% /
tmpfs          tmpfs    500000 450000   50000   90% /run
/dev/vdb1      xfs     2000000 100000 1900000    5% /data
";
        let hi = parse_df_inodes(df);
        assert_eq!(hi.len(), 1);
        assert_eq!(hi[0]["mount"], "/");
        assert_eq!(hi[0]["used_pct"], 92);

        let tcp_exposed = "  sl  local_address rem_address   st\n   0: 00000000:0947 00000000:0000 0A\n";
        let tcp_local = "  sl  local_address rem_address   st\n   0: 0100007F:0947 00000000:0000 0A\n";
        assert!(proc_net_has_exposed_port(tcp_exposed, 2375, false));
        assert!(!proc_net_has_exposed_port(tcp_local, 2375, false));
    }

    #[test]
    fn parse_ssh_accepted_log_extracts_methods_and_recent_logins() {
        let log = "\
Dec 11 08:01:05 srv sshd[127]: Accepted publickey for root from 198.51.100.10 port 55555 ssh2
2026-12-11T09:12:30+08:00 srv sshd[201]: Accepted password for root from 203.0.113.88 port 51234 ssh2
Dec 11 10:00:01 srv sshd[300]: Accepted publickey for deploy from 198.51.100.10 port 56000 ssh2
";
        let (total, ips, recent) = parse_ssh_accepted_log(log);
        assert_eq!(total, 3);
        assert_eq!(ips.len(), 2);
        assert_eq!(ips[0].0, "198.51.100.10");
        assert_eq!(ips[0].1, 2);
        assert!(!ips[0].2);
        assert_eq!(ips[1].0, "203.0.113.88");
        assert!(ips[1].2);
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[0].1, "deploy");
        assert_eq!(recent[1].0, "2026-12-11 09:12");
        assert_eq!(recent[1].3, "password");
    }

    #[test]
    fn iptables_and_nft_detect_third_party_chains() {
        let empty = "-P INPUT ACCEPT\n-P FORWARD DROP\n-P OUTPUT ACCEPT\n-A FORWARD -j DOCKER-USER\n";
        assert!(!iptables_filter_active(empty));

        let orphan = "-P INPUT ACCEPT\n-N UNUSED_CHAIN\n-A UNUSED_CHAIN -j DROP\n";
        assert!(!iptables_filter_active(orphan));

        let panel_and_yj = "\
-P INPUT ACCEPT
-N 1PANEL_BASIC_BEFORE
-N 1PANEL_BASIC
-N YJ-FIREWALL-INPUT
-A INPUT -j 1PANEL_BASIC_BEFORE
-A INPUT -j 1PANEL_BASIC
-A INPUT -j YJ-FIREWALL-INPUT
-A 1PANEL_BASIC -p tcp --dport 443 -j ACCEPT
-A YJ-FIREWALL-INPUT -s 117.137.24.4/32 -p tcp --dport 22 -j REJECT
";
        assert!(iptables_filter_active(panel_and_yj));

        let nft_open = "table inet filter {\n  chain input {\n    type filter hook input priority 0; policy accept;\n  }\n}\n";
        assert!(!nft_ruleset_active(nft_open));

        let nft_drop = "table inet filter {\n  chain input {\n    type filter hook input priority 0; policy drop;\n  }\n}\n";
        assert!(nft_ruleset_active(nft_drop));
    }

    #[test]
    fn parse_os_release_and_dpkg_packages_work() {
        let os_rel = "PRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\nID=debian\nVERSION_ID=\"13\"\n";
        let (id, ver, eco) = parse_os_release(os_rel);
        assert_eq!(id, "debian");
        assert_eq!(ver, "13");
        assert_eq!(eco, "Debian:13");

        let dpkg = "openssh-server\topenssh\t1:9.9p1-3\nlibssl3t64\topenssl (3.5.0-1)\t3.5.0-1\nsudo\t\t1.9.16p2-1\n";
        let pkgs = parse_dpkg_lines(dpkg);
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0]["name"], "openssh-server");
        assert_eq!(pkgs[0]["source"], "openssh");
        assert_eq!(pkgs[1]["source"], "openssl");
        assert_eq!(pkgs[2]["source"], "sudo");
    }
}

// ---- 核心软件包与发行版版本采集（供桌面端 OSV.dev + CISA KEV 漏洞比对） -------

const WATCHED_PKGS: &[&str] = &[
    "openssh-server",
    "openssh",
    "openssl",
    "libssl3",
    "libssl3t64",
    "sudo",
    "curl",
    "libcurl4",
    "libcurl4t64",
    "nginx",
    "nginx-core",
    "nginx-full",
    "openresty",
    "docker-ce",
    "docker.io",
    "containerd.io",
    "containerd",
    "redis-server",
    "redis",
    "postgresql",
    "mysql-server",
    "mariadb-server",
    "libc6",
    "glibc",
    "xz-utils",
    "zlib1g",
    "gnupg",
    "git",
    "python3",
    "systemd",
];

fn collect_software_packages() -> Value {
    let os_rel = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let (os_id, os_version, ecosystem) = parse_os_release(&os_rel);
    let kernel = Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let packages = if cmd_exists("dpkg-query") {
        let mut args = vec!["-W", "-f=${Package}\t${Source}\t${Version}\n"];
        args.extend(WATCHED_PKGS.iter().copied());
        Command::new("dpkg-query")
            .args(&args)
            .output()
            .ok()
            .map(|o| parse_dpkg_lines(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    } else if cmd_exists("rpm") {
        let mut args = vec!["-q", "--qf", "%{NAME}\t%{SOURCERPM}\t%{VERSION}-%{RELEASE}\n"];
        args.extend(WATCHED_PKGS.iter().copied());
        Command::new("rpm")
            .args(&args)
            .output()
            .ok()
            .map(|o| parse_rpm_lines(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    } else if cmd_exists("apk") {
        let mut args = vec!["info", "-v"];
        args.extend(WATCHED_PKGS.iter().copied());
        Command::new("apk")
            .args(&args)
            .output()
            .ok()
            .map(|o| parse_apk_lines(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    json!({
        "os_id": os_id,
        "os_version": os_version,
        "ecosystem": ecosystem,
        "kernel": kernel,
        "packages": packages,
    })
}

fn parse_os_release(text: &str) -> (String, String, String) {
    let mut id = String::new();
    let mut ver = String::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("ID=") {
            id = v.trim_matches('"').trim_matches('\'').to_ascii_lowercase();
        } else if let Some(v) = t.strip_prefix("VERSION_ID=") {
            ver = v.trim_matches('"').trim_matches('\'').to_string();
        }
    }
    let major = ver.split('.').next().unwrap_or(&ver);
    let ecosystem = match id.as_str() {
        "debian" if !major.is_empty() => format!("Debian:{major}"),
        "ubuntu" if !ver.is_empty() => format!("Ubuntu:{ver}"),
        "alpine" if !ver.is_empty() => {
            let mm: Vec<&str> = ver.split('.').take(2).collect();
            format!("Alpine:v{}", mm.join("."))
        }
        "almalinux" if !major.is_empty() => format!("AlmaLinux:{major}"),
        "rocky" if !major.is_empty() => format!("Rocky Linux:{major}"),
        _ => String::new(),
    };
    (id, ver, ecosystem)
}

fn parse_dpkg_lines(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen_src: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[0].trim();
        let raw_src = parts[1].trim();
        let ver = parts[2].trim();
        if name.is_empty() || ver.is_empty() {
            continue;
        }
        // dpkg `${Source}` 可能带括号版本如 `openssl (3.5.0-1)`，只取包名部分；为空则源包名即自身
        let src = raw_src.split_whitespace().next().filter(|s| !s.is_empty()).unwrap_or(name);
        if !seen_src.insert(src.to_string()) {
            continue;
        }
        out.push(json!({
            "name": name,
            "source": src,
            "version": ver,
        }));
    }
    out
}

fn parse_rpm_lines(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in text.lines() {
        if line.contains("is not installed") {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[0].trim();
        let ver = parts[2].trim();
        if name.is_empty() || ver.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        out.push(json!({
            "name": name,
            "source": name,
            "version": ver,
        }));
    }
    out
}

fn parse_apk_lines(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("WARNING:") {
            continue;
        }
        // apk info -v 格式: `openssh-server-9.7_p1-r4`
        if let Some(pos) = t.rfind('-') {
            if let Some(pos2) = t[..pos].rfind('-') {
                let name = &t[..pos2];
                let ver = &t[pos2 + 1..];
                if !name.is_empty() && !ver.is_empty() && seen.insert(name.to_string()) {
                    out.push(json!({
                        "name": name,
                        "source": name,
                        "version": ver,
                    }));
                }
            }
        }
    }
    out
}

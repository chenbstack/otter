//! 轻量日志采集器：
//! 1. SSH 日志：优先通过 `journalctl -f` 流式读取，不可用时轮询 tail `/var/log/auth.log` / `/var/log/secure`；
//! 2. OpenResty/Nginx 网站日志：增量 tail `/opt/otter/websites/logs/*.access.log` 等文件（自动处理 logrotate 截断与重建）。

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock, mpsc::Sender};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum LogEvent {
    SshLine(String),
    WebLine { source: String, line: String },
}

/// 启动 SSH 日志采集线程
pub fn spawn_ssh_collector(tx: Sender<LogEvent>, fallback_files: Vec<String>) {
    thread::spawn(move || {
        // 优先尝试 journalctl 流式读取（适配 Debian 12+/Ubuntu 24.04 ssh.socket + sshd-session / RHEL 等系统）
        // 使用 `+` 显式 OR 组合，避免 `-u` 与 `-t` 混用变成 AND 导致漏掉 sshd-session 或 ssh@*.service
        if has_journalctl() {
            loop {
                let child = Command::new("journalctl")
                    .args([
                        "SYSLOG_IDENTIFIER=sshd",
                        "+",
                        "SYSLOG_IDENTIFIER=sshd-session",
                        "+",
                        "_SYSTEMD_UNIT=ssh.service",
                        "+",
                        "_SYSTEMD_UNIT=sshd.service",
                        "-n",
                        "0",
                        "-f",
                        "--no-pager",
                        "-o",
                        "short-iso",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn();

                if let Ok(mut ch) = child {
                    if let Some(stdout) = ch.stdout.take() {
                        let reader = BufReader::new(stdout);
                        for line in reader.lines().map_while(Result::ok) {
                            if !line.trim().is_empty() && tx.send(LogEvent::SshLine(line)).is_err() {
                                let _ = ch.kill();
                                return;
                            }
                        }
                    }
                    let _ = ch.wait();
                }
                thread::sleep(Duration::from_secs(3));
            }
        } else {
            // 降级：轮询 tail 传统 auth.log / secure
            let mut tails: HashMap<PathBuf, TailState> = HashMap::new();
            loop {
                for f in &fallback_files {
                    let p = PathBuf::from(f);
                    if p.is_file() {
                        let st = tails.entry(p.clone()).or_insert_with(|| TailState::at_end(&p));
                        for line in st.read_new_lines(&p) {
                            if tx.send(LogEvent::SshLine(line)).is_err() {
                                return;
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    });
}

/// 扫描日志目录与 OpenResty 站点配置目录，列出所有可开启网站防护的站点名
pub fn discover_web_sites(log_dirs: &[String]) -> Vec<String> {
    let mut sites = BTreeSet::new();
    for entry in log_dirs {
        let p = Path::new(entry);
        if p.is_dir()
            && let Ok(rd) = std::fs::read_dir(p)
        {
            for ent in rd.flatten() {
                if !ent.path().is_file() {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().to_string();
                if let Some(site) = name.strip_suffix(".access.log")
                    && !site.is_empty()
                {
                    sites.insert(site.to_string());
                } else if name == "access.log" {
                    sites.insert("default".to_string());
                }
            }
        }
    }
    // 同时补充 Otter OpenResty 配置目录里已建站但尚未产生日志文件的站点
    let conf_dir = Path::new("/opt/otter/websites/conf/conf.d");
    if conf_dir.is_dir()
        && let Ok(rd) = std::fs::read_dir(conf_dir)
    {
        for ent in rd.flatten() {
            if !ent.path().is_file() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            if let Some(site) = name.strip_suffix(".conf")
                && !site.is_empty()
                && !site.starts_with('_')
            {
                sites.insert(site.to_string());
            }
        }
    }
    sites.into_iter().collect()
}

/// 共享的网站日志监控目标（支持配置热重载实时生效）
#[derive(Clone, Debug)]
pub struct WebWatchConfig {
    pub log_dirs: Vec<String>,
    pub sites: Vec<String>,
}

/// 启动 OpenResty/Nginx 网站日志采集线程（仅采集 `watch.sites` 中选中的站点；空列表表示默认不采集）
pub fn spawn_web_collector(tx: Sender<LogEvent>, watch: Arc<RwLock<WebWatchConfig>>) {
    thread::spawn(move || {
        let mut tails: HashMap<PathBuf, TailState> = HashMap::new();
        loop {
            let (log_dirs, sites) = watch
                .read()
                .map(|w| (w.log_dirs.clone(), w.sites.clone()))
                .unwrap_or_default();

            let mut active_files = Vec::new();
            if !sites.is_empty() {
                let allow_all = sites.iter().any(|s| s == "*");
                for entry in &log_dirs {
                    let p = Path::new(entry);
                    if p.is_file() {
                        if allow_all {
                            active_files.push(p.to_path_buf());
                        }
                    } else if p.is_dir()
                        && let Ok(rd) = std::fs::read_dir(p)
                    {
                        for ent in rd.flatten() {
                            let fp = ent.path();
                            if !fp.is_file() {
                                continue;
                            }
                            let name = ent.file_name().to_string_lossy().to_string();
                            let site_key = if let Some(s) = name.strip_suffix(".access.log") {
                                Some(s)
                            } else if name == "access.log" {
                                Some("default")
                            } else {
                                None
                            };
                            if let Some(sk) = site_key
                                && (allow_all || sites.iter().any(|s| s == sk))
                            {
                                active_files.push(fp);
                            }
                        }
                    }
                }
            }

            // 移除已经不再监控或不存在的文件状态
            tails.retain(|k, _| active_files.contains(k));

            for fp in active_files {
                let st = tails.entry(fp.clone()).or_insert_with(|| TailState::at_end(&fp));
                let src = fp
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("access.log")
                    .to_string();
                for line in st.read_new_lines(&fp) {
                    if tx
                        .send(LogEvent::WebLine {
                            source: src.clone(),
                            line,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn has_journalctl() -> bool {
    Command::new("journalctl")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

struct TailState {
    inode: u64,
    offset: u64,
    pending: String,
}

impl TailState {
    fn at_end(path: &Path) -> Self {
        let meta = std::fs::metadata(path).ok();
        let inode = meta.as_ref().map(file_inode).unwrap_or(0);
        let offset = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        Self {
            inode,
            offset,
            pending: String::new(),
        }
    }

    fn read_new_lines(&mut self, path: &Path) -> Vec<String> {
        let Ok(meta) = std::fs::metadata(path) else {
            return Vec::new();
        };
        let ino = file_inode(&meta);
        let len = meta.len();

        // 处理 logrotate 重建或 truncate
        if ino != self.inode || len < self.offset {
            self.inode = ino;
            self.offset = 0;
            self.pending.clear();
        }
        if len == self.offset {
            return Vec::new();
        }

        let Ok(mut f) = File::open(path) else {
            return Vec::new();
        };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        // 单次最多读取 256 KB 防止单次脉冲占内存
        let to_read = (len - self.offset).min(256 * 1024) as usize;
        let mut buf = vec![0u8; to_read];
        let Ok(n) = f.read(&mut buf) else {
            return Vec::new();
        };
        if n == 0 {
            return Vec::new();
        }
        self.offset += n as u64;
        let chunk = String::from_utf8_lossy(&buf[..n]);
        self.pending.push_str(&chunk);

        let mut lines = Vec::new();
        while let Some(pos) = self.pending.find('\n') {
            let line = self.pending[..pos].trim_end_matches('\r').to_string();
            self.pending.drain(..=pos);
            if !line.is_empty() {
                lines.push(line);
            }
        }
        // 避免超长无换行行撑爆内存
        if self.pending.len() > 16 * 1024 {
            self.pending.clear();
        }
        lines
    }
}

#[cfg(unix)]
fn file_inode(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn file_inode(_meta: &Metadata) -> u64 {
    0
}

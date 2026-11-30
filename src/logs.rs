//! 应用日志:连接、认证、主机密钥等事件。内存里是环形缓冲(界面读它);有本地库时同时由后台线程批量落盘,
//! 启动时读回最近一批,保留 30 天(见 `store::LOG_KEEP_DAYS`)。不记终端内容和任何秘密。
//! 终端会话在后台 tokio 线程里写入,界面线程读取,所以用全局锁而不是 `Home` 的字段。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAP: usize = 1000;

#[derive(Clone, Copy, PartialEq)]
pub enum Level {
    /// 连接过程的分步细节;日志页默认不显示,连接页照常显示
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone)]
pub struct Entry {
    /// 显示用:今天 HH:MM:SS,更早 MM-DD HH:MM
    pub time: String,
    /// Unix 毫秒
    pub ts: i64,
    pub level: Level,
    /// 事件对应的主机,如 `root@1.2.3.4:22`;没有则为空
    pub host: String,
    pub msg: String,
}

/// 日志保留天数(设置页可改,存 `log_keep_days`)
static KEEP_DAYS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(crate::store::LOG_KEEP_DAYS);
pub const KEY_KEEP_DAYS: &str = "log_keep_days";

pub fn keep_days() -> i64 {
    KEEP_DAYS.load(Ordering::Relaxed)
}

pub fn set_keep_days(d: i64) {
    KEEP_DAYS.store(d.clamp(1, 3650), Ordering::Relaxed);
}

static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
static VERSION: AtomicUsize = AtomicUsize::new(0);

impl Level {
    fn code(self) -> i64 {
        match self {
            Level::Debug => 0,
            Level::Info => 1,
            Level::Warn => 2,
            Level::Error => 3,
        }
    }
    fn from_code(c: i64) -> Self {
        match c {
            0 => Level::Debug,
            2 => Level::Warn,
            3 => Level::Error,
            _ => Level::Info,
        }
    }
}

enum Msg {
    Entry(Entry),
    Clear,
}

static WRITER: Mutex<Option<std::sync::mpsc::Sender<Msg>>> = Mutex::new(None);

/// 今天的只显示时分秒,更早的带上月-日
fn fmt_time(ts_ms: i64) -> String {
    use chrono::TimeZone as _;
    let Some(t) = chrono::Local.timestamp_millis_opt(ts_ms).single() else { return String::new() };
    if t.date_naive() == chrono::Local::now().date_naive() { t.format("%H:%M:%S").to_string() } else { t.format("%m-%d %H:%M").to_string() }
}

/// 启动时从库里读回最近的日志,放在内存缓冲的最前面(此前已写入的新条目保持在后)
pub fn restore(st: &crate::store::Store) {
    if let Some(d) = st.get_setting(KEY_KEEP_DAYS).and_then(|v| v.parse::<i64>().ok()) {
        set_keep_days(d);
    }
    let day_ms = 24 * 3600 * 1000;
    let now = chrono::Local::now().timestamp_millis();
    let _ = st.log_purge(now - keep_days() * day_ms, crate::store::LOG_KEEP_ROWS);
    let Ok(rows) = st.log_recent(CAP) else { return };
    let old: Vec<Entry> = rows.into_iter().map(|(ts, lv, host, msg)| Entry { time: fmt_time(ts), ts, level: Level::from_code(lv), host, msg }).collect();
    if let Ok(mut log) = LOG.lock() {
        for e in old.into_iter().rev() {
            log.push_front(e);
        }
        while log.len() > CAP {
            log.pop_front();
        }
    }
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// 开始落盘:后台线程自己开一个库连接,每 0.5 秒或攒够 50 条写一批,每天清一次过期记录。
pub fn start_writer() {
    let Ok(mut st) = crate::store::Store::open_default() else { return };
    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let spawned = std::thread::Builder::new().name("log-writer".into()).spawn(move || {
        let flush = |st: &mut crate::store::Store, batch: &mut Vec<(i64, i64, String, String)>| {
            if !batch.is_empty() {
                if let Err(e) = st.log_insert(batch) {
                    eprintln!("写日志失败: {e}");
                }
                batch.clear();
            }
        };
        let mut batch = Vec::new();
        let mut last_purge = std::time::Instant::now();
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(Msg::Entry(e)) => {
                    batch.push((e.ts, e.level.code(), e.host, e.msg));
                    if batch.len() >= 50 {
                        flush(&mut st, &mut batch);
                    }
                }
                Ok(Msg::Clear) => {
                    batch.clear();
                    if let Err(e) = st.log_clear() {
                        eprintln!("清空日志失败: {e}");
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => flush(&mut st, &mut batch),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    flush(&mut st, &mut batch);
                    return;
                }
            }
            if last_purge.elapsed() > std::time::Duration::from_secs(24 * 3600) {
                last_purge = std::time::Instant::now();
                let now = chrono::Local::now().timestamp_millis();
                let _ = st.log_purge(now - keep_days() * 24 * 3600 * 1000, crate::store::LOG_KEEP_ROWS);
            }
        }
    });
    if spawned.is_ok() {
        if let Ok(mut w) = WRITER.lock() {
            *w = Some(tx);
        }
    }
}

pub fn push(level: Level, host: &str, msg: impl Into<String>) {
    let ts = chrono::Local::now().timestamp_millis();
    let entry = Entry { time: fmt_time(ts), ts, level, host: host.to_string(), msg: msg.into() };
    if let Ok(f) = FILE_TX.lock() {
        if let Some(tx) = f.as_ref() {
            let _ = tx.send(file_line(&entry));
        }
    }
    if let Ok(w) = WRITER.lock() {
        if let Some(tx) = w.as_ref() {
            let _ = tx.send(Msg::Entry(entry.clone()));
        }
    }
    if let Ok(mut log) = LOG.lock() {
        if log.len() >= CAP {
            log.pop_front();
        }
        log.push_back(entry);
    }
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// 最新的在前
pub fn snapshot() -> Vec<Entry> {
    LOG.lock().map(|l| l.iter().rev().cloned().collect()).unwrap_or_default()
}

pub fn len() -> usize {
    LOG.lock().map(|l| l.len()).unwrap_or(0)
}

/// 每写入或清空一次加一,界面据此判断要不要重绘
pub fn version() -> usize {
    VERSION.load(Ordering::Relaxed)
}

/// 清空内存里的和库里的
pub fn clear() {
    if let Ok(w) = WRITER.lock() {
        if let Some(tx) = w.as_ref() {
            let _ = tx.send(Msg::Clear);
        }
    }
    if let Ok(mut log) = LOG.lock() {
        log.clear();
    }
    VERSION.fetch_add(1, Ordering::Relaxed);
}

// ---- 文件日志 -----------------------------------------------------------------
// `~/Library/Logs/Otter/otter.log`:和界面日志同一份内容,另外多记所有经 SSH 执行的命令(见 `ssh_cmd`)。
// 单文件到 5 MB 轮转,留 5 份。排查问题先看它。

static FILE_TX: Mutex<Option<std::sync::mpsc::Sender<String>>> = Mutex::new(None);
const FILE_MAX: u64 = 5 * 1024 * 1024;
const FILE_KEEP: usize = 5;

/// 日志文件路径
pub fn file_path() -> std::path::PathBuf {
    let home = crate::platform::home_dir();
    #[cfg(target_os = "macos")]
    let dir = home.join("Library/Logs/Otter");
    #[cfg(not(target_os = "macos"))]
    let dir = home.join(".otter/logs");
    dir.join("otter.log")
}

fn file_line(e: &Entry) -> String {
    use chrono::TimeZone as _;
    let t = chrono::Local.timestamp_millis_opt(e.ts).single().map(|t| t.format("%Y-%m-%d %H:%M:%S%.3f").to_string()).unwrap_or_default();
    let lv = match e.level {
        Level::Debug => "DEBUG",
        Level::Info => "INFO ",
        Level::Warn => "WARN ",
        Level::Error => "ERROR",
    };
    let host = if e.host.is_empty() { String::new() } else { format!("[{}] ", e.host) };
    format!("{t} {lv} {host}{}\n", e.msg.replace('\n', "⏎").replace('\r', ""))
}

fn rotate(path: &std::path::Path) {
    for i in (1..FILE_KEEP).rev() {
        let from = path.with_extension(format!("log.{i}"));
        if from.exists() {
            let _ = std::fs::rename(&from, path.with_extension(format!("log.{}", i + 1)));
        }
    }
    let _ = std::fs::rename(path, path.with_extension("log.1"));
}

/// 启动文件日志:后台线程写,不阻塞界面。启动时先写一行版本和系统信息
pub fn start_file() {
    let path = file_path();
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let spawned = std::thread::Builder::new().name("log-file".into()).spawn(move || {
        use std::io::Write as _;
        let open = |p: &std::path::Path| std::fs::OpenOptions::new().create(true).append(true).open(p).ok();
        let mut f = open(&path);
        let mut size = f.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
        while let Ok(first) = rx.recv() {
            let mut batch = first;
            while let Ok(more) = rx.try_recv() {
                batch.push_str(&more);
                if batch.len() > 64 * 1024 {
                    break;
                }
            }
            if size + batch.len() as u64 > FILE_MAX {
                drop(f.take());
                rotate(&path);
                f = open(&path);
                size = 0;
            }
            if let Some(w) = f.as_mut() {
                if w.write_all(batch.as_bytes()).is_ok() {
                    size += batch.len() as u64;
                }
            }
        }
    });
    if spawned.is_ok() {
        if let Ok(mut w) = FILE_TX.lock() {
            *w = Some(tx);
        }
        push(Level::Info, "", format!("Otter {} 启动({} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
    }
}

/// 命令文本里的敏感内容打码:`password=…`、`token: …` 这类键值、mysql 的 `-p密码`、长 base64 串(多半是写进服务器的文件内容)
pub fn redact(s: &str) -> String {
    const KEYS: [&str; 8] = ["password", "passwd", "secret", "token", "authorization", "api_key", "apikey", "private"];
    let b = s.as_bytes();
    let low = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        // 长 base64 串
        if b[i].is_ascii_alphanumeric() || b[i] == b'+' || b[i] == b'/' {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || matches!(b[j], b'+' | b'/' | b'=')) {
                j += 1;
            }
            if j - i >= 40 {
                out.push_str(&format!("<{} 字节编码内容>", j - i));
                i = j;
                continue;
            }
        }
        if let Some(k) = KEYS.iter().find(|k| low[i..].starts_with(**k)) {
            let mut j = i + k.len();
            // 键名后面可以再跟几个字母/下划线(PASSWORD_FILE、TOKEN_KEY),然后是 = 或 :
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') && j - i < 24 {
                j += 1;
            }
            if j < b.len() && (b[j] == b'=' || b[j] == b':') {
                let mut v = j + 1;
                while v < b.len() && b[v] == b' ' {
                    v += 1;
                }
                let quote = if v < b.len() && (b[v] == b'\'' || b[v] == b'"') { Some(b[v]) } else { None };
                let mut e = if quote.is_some() { v + 1 } else { v };
                while e < b.len() && match quote {
                    Some(q) => b[e] != q,
                    None => !b[e].is_ascii_whitespace() && b[e] != b';' && b[e] != b'\'' && b[e] != b'"',
                } {
                    e += 1;
                }
                if quote.is_some() && e < b.len() {
                    e += 1;
                }
                // `Authorization: Bearer xxx`:连后面的凭据一起遮
                if quote.is_none() && matches!(low[v..e].as_ref(), "bearer" | "basic") {
                    while e < b.len() && b[e] == b' ' {
                        e += 1;
                    }
                    while e < b.len() && !b[e].is_ascii_whitespace() && b[e] != b'"' && b[e] != b'\'' {
                        e += 1;
                    }
                }
                out.push_str(&s[i..=j]);
                out.push_str("***");
                i = e;
                continue;
            }
        }
        // mysql -pSECRET / -p'SECRET'
        if b[i] == b'-' && i + 2 < b.len() && b[i + 1] == b'p' && (i == 0 || b[i - 1] == b' ') && !b[i + 2].is_ascii_whitespace() && b[i + 2] != b'-' {
            let mut e = i + 2;
            while e < b.len() && !b[e].is_ascii_whitespace() {
                e += 1;
            }
            out.push_str("-p***");
            i = e;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 记一次经 SSH 执行的命令。成功的相同命令 30 秒内只记一次(界面轮询会反复跑同一条);失败、超时一定记。`stdin` 内容永不记。
pub fn ssh_cmd(cmd: &str, started: std::time::Instant, res: Result<(u32, &[u8]), &str>) {
    use std::collections::HashMap;
    static SEEN: Mutex<Option<HashMap<String, std::time::Instant>>> = Mutex::new(None);
    let ms = started.elapsed().as_millis();
    let text: String = redact(cmd).chars().take(200).collect::<String>().replace('\n', "⏎");
    let ok = matches!(res, Ok((0, _)));
    if ok {
        if let Ok(mut g) = SEEN.lock() {
            let m = g.get_or_insert_with(HashMap::new);
            if m.len() > 500 {
                m.retain(|_, t| t.elapsed().as_secs() < 30);
            }
            if m.get(&text).is_some_and(|t| t.elapsed().as_secs() < 30) {
                return;
            }
            m.insert(text.clone(), std::time::Instant::now());
        }
    }
    match res {
        Ok((0, _)) => push(Level::Debug, "", format!("ssh 执行 {text} → 0 ({ms}ms)")),
        Ok((code, err)) => {
            let e = String::from_utf8_lossy(err);
            let last: String = redact(e.trim().lines().last().unwrap_or("")).chars().take(300).collect();
            push(Level::Warn, "", format!("ssh 执行 {text} → 退出码 {code} ({ms}ms):{last}"));
        }
        Err(e) => push(Level::Warn, "", format!("ssh 执行 {text} → 失败 ({ms}ms):{e}")),
    }
}

#[cfg(test)]
mod redact_tests {
    use super::*;

    #[test]
    fn secrets_are_masked() {
        assert_eq!(redact("docker exec -e MYSQL_ROOT_PASSWORD=abc123 x"), "docker exec -e MYSQL_ROOT_PASSWORD=*** x");
        assert_eq!(redact(r#"curl -H "Authorization: Bearer xyz" u"#), r#"curl -H "Authorization:***" u"#);
        assert_eq!(redact("mysql -uroot -pSecret1 -e 'x'"), "mysql -uroot -p*** -e 'x'");
        assert_eq!(redact("export TOKEN='a b c'; ls"), "export TOKEN=***; ls");
        let b64 = "A".repeat(60);
        assert_eq!(redact(&format!("printf %s {b64} | base64 -d")), "printf %s <60 字节编码内容> | base64 -d");
        assert_eq!(redact("ls -la /opt/otter 中文"), "ls -la /opt/otter 中文");
    }
}

//! 双模式增量日志采集器：
//! - 模式 A：Docker `json-file`（stdout / stderr）
//! - 模式 B：容器内普通文本日志（支持宿主机挂载路径映射、`/proc/<pid>/root` 直读、通配符 `*.log` 与 logrotate 追踪）

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use serde::{Deserialize, Serialize};

use crate::store::{LogEntry, detect_level};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOffset {
    pub dev: u64,
    pub ino: u64,
    pub offset: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OffsetBook {
    pub files: HashMap<String, FileOffset>,
}

impl OffsetBook {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// 读取文件自上次位点以来新增的完整行（自动识别 logrotate：inode 变化或文件被截断时自动从 0 开始）
pub fn read_new_lines(
    host_path: &Path,
    key: &str,
    offsets: &mut OffsetBook,
    max_lines: usize,
) -> io::Result<Vec<String>> {
    let meta = fs::metadata(host_path)?;
    if !meta.is_file() {
        return Ok(Vec::new());
    }
    let (dev, ino) = file_id(&meta);
    let len = meta.len();

    let prev = offsets.files.get(key).cloned();
    let mut start = match prev {
        Some(o) if o.dev == dev && o.ino == ino && o.offset <= len => o.offset,
        // 首次发现超大旧日志文件时，只从末尾最后 128 KiB 开始追，避免冷启动瞬间灌入数 GB 历史
        None if len > 128 * 1024 => len - 128 * 1024,
        // inode 变更或文件被 truncate（logrotate copytruncate）→ 从头读取
        _ => 0,
    };

    if start >= len {
        offsets.files.insert(key.to_string(), FileOffset { dev, ino, offset: len });
        return Ok(Vec::new());
    }

    let mut f = File::open(host_path)?;
    f.seek(SeekFrom::Start(start))?;
    // 若冷启动跳到中间，丢弃第一段残行
    let mut reader = BufReader::new(f);
    if start > 0 && offsets.files.get(key).is_none() {
        let mut discard = String::new();
        if let Ok(n) = reader.read_line(&mut discard) {
            start += n as u64;
        }
    }

    let mut out = Vec::new();
    let mut cur = start;
    while out.len() < max_lines {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        // 只消费以换行结束的完整行，防止半写入 JSON/文本被截断
        if !line.ends_with('\n') {
            break;
        }
        cur += n as u64;
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        if !line.is_empty() {
            out.push(line);
        }
    }

    offsets.files.insert(key.to_string(), FileOffset { dev, ino, offset: cur });
    Ok(out)
}

/// 解析 Docker `json-file` 单行日志为 `LogEntry`
pub fn parse_docker_json_line(line: &str, container: &str) -> Option<LogEntry> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let raw_msg = v.get("log")?.as_str()?;
    let msg = raw_msg.trim_end_matches(['\r', '\n']).to_string();
    if msg.is_empty() {
        return None;
    }
    let stream = v.get("stream").and_then(|x| x.as_str()).unwrap_or("stdout").to_string();
    let ts_ms = v
        .get("time")
        .and_then(|x| x.as_str())
        .and_then(parse_rfc3339_ms)
        .unwrap_or_else(now_ms);
    let level = detect_level(&msg, &stream);
    Some(LogEntry {
        ts_ms,
        level,
        source: stream.clone(),
        stream,
        container: container.to_string(),
        msg,
    })
}

/// 将容器内普通文本日志行转为 `LogEntry`
pub fn parse_plain_file_line(line: &str, container: &str, container_file_path: &str) -> Option<LogEntry> {
    let msg = line.trim_end_matches(['\r', '\n']);
    if msg.is_empty() {
        return None;
    }
    let level = detect_level(msg, "file");
    Some(LogEntry {
        ts_ms: now_ms(),
        level,
        stream: "file".to_string(),
        container: container.to_string(),
        source: container_file_path.to_string(),
        msg: msg.to_string(),
    })
}

/// 轻量通配符/目录展开：
/// - 单个文件：直接返回；
/// - 目录路径（如 `/data/logs`）：自动展开该目录下所有普通文件（优先 `.log` / `.txt` / 无后缀文本）；
/// - 通配符（如 `/data/logs/*.log`）：匹配目录内符合 `*` / `?` 的文件。
pub fn expand_host_glob(pattern: &str) -> Vec<PathBuf> {
    if !pattern.contains('*') && !pattern.contains('?') {
        let p = PathBuf::from(pattern);
        if p.is_file() {
            return vec![p];
        }
        if p.is_dir() {
            let Ok(rd) = fs::read_dir(&p) else { return Vec::new() };
            let mut out: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|path| path.is_file())
                .collect();
            out.sort();
            return out;
        }
        return Vec::new();
    }
    let p = Path::new(pattern);
    let Some(parent) = p.parent() else { return Vec::new() };
    let Some(name_pat) = p.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(parent) else { return Vec::new() };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_file() {
            continue;
        }
        let fname = ent.file_name().to_string_lossy().to_string();
        if wildcard_match(name_pat, &fname) {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// 简单通配符匹配（`*` 与 `?`）
pub fn wildcard_match(pat: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 解析 RFC3339 时间戳（如 `2026-12-12T10:15:30.123456789Z`）为 UTC 毫秒
pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b' ') {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    let days = days_from_civil(year, month, day);
    let mut ms = (days * 86_400 + hour * 3600 + min * 60 + sec) * 1000;
    if bytes.len() > 20 && bytes[19] == b'.' {
        let frac: String = s[20..].chars().take_while(|c| c.is_ascii_digit()).take(3).collect();
        if !frac.is_empty() {
            let mut val: i64 = frac.parse().ok()?;
            for _ in frac.len()..3 {
                val *= 10;
            }
            ms += val;
        }
    }
    Some(ms)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tailer_reads_incremental_and_handles_truncate_and_glob() {
        let dir = std::env::temp_dir().join(format!("otter-logd-tail-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("app.log");
        fs::write(&log_file, "INFO boot\nERROR fail\n").unwrap();

        let mut offsets = OffsetBook::default();
        let l1 = read_new_lines(&log_file, "k1", &mut offsets, 100).unwrap();
        assert_eq!(l1, vec!["INFO boot", "ERROR fail"]);

        // 无新增时返回空
        let l2 = read_new_lines(&log_file, "k1", &mut offsets, 100).unwrap();
        assert!(l2.is_empty());

        // 追加新行
        let mut f = fs::OpenOptions::new().append(true).open(&log_file).unwrap();
        writeln!(f, "WARN slow query").unwrap();
        let l3 = read_new_lines(&log_file, "k1", &mut offsets, 100).unwrap();
        assert_eq!(l3, vec!["WARN slow query"]);

        // 模拟 copytruncate 截断轮转
        fs::write(&log_file, "INFO rotated\n").unwrap();
        let l4 = read_new_lines(&log_file, "k1", &mut offsets, 100).unwrap();
        assert_eq!(l4, vec!["INFO rotated"]);

        // glob 匹配
        let found = expand_host_glob(&format!("{}/*.log", dir.display()));
        assert_eq!(found.len(), 1);

        // Docker json-file 解析
        let j = r#"{"log":"2026/12/12 ERROR boom\n","stream":"stderr","time":"2026-12-12T10:00:00.250Z"}"#;
        let parsed = parse_docker_json_line(j, "otter-app-tally-tally-1").unwrap();
        assert_eq!(parsed.stream, "stderr");
        assert_eq!(parsed.msg, "2026/12/12 ERROR boom");
        assert_eq!(parsed.level, crate::store::LVL_ERROR);
        assert!(parsed.ts_ms > 1_700_000_000_000);

        let _ = fs::remove_dir_all(&dir);
    }
}

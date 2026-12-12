use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};

const BLOCK_MAGIC: &[u8; 4] = b"OLG1";
const CODEC_DEFLATE: u8 = 1;
const HEADER_LEN: usize = 32;

pub const LVL_ERROR: u8 = 1 << 0;
pub const LVL_WARN: u8 = 1 << 1;
pub const LVL_INFO: u8 = 1 << 2;
pub const LVL_DEBUG: u8 = 1 << 3;
pub const LVL_UNKNOWN: u8 = 1 << 4;

pub fn level_name(bit: u8) -> &'static str {
    match bit {
        LVL_ERROR => "error",
        LVL_WARN => "warn",
        LVL_INFO => "info",
        LVL_DEBUG => "debug",
        _ => "info",
    }
}

pub fn parse_level_mask(spec: &str) -> u8 {
    let mut mask = 0u8;
    for part in spec.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "error" | "err" | "fatal" | "crit" | "critical" => mask |= LVL_ERROR,
            "warn" | "warning" => mask |= LVL_WARN,
            "info" => mask |= LVL_INFO | LVL_UNKNOWN,
            "debug" | "trace" => mask |= LVL_DEBUG,
            _ => {}
        }
    }
    mask
}

/// 快速从日志行推断级别（支持 JSON `"level":"error"` 与常见文本前缀）
pub fn detect_level(line: &str, stream: &str) -> u8 {
    let sample: String = line.chars().take(160).collect();
    let low = sample.to_ascii_lowercase();
    if low.contains("\"level\":\"error\"")
        || low.contains("\"level\":\"fatal\"")
        || low.contains("\"lvl\":\"error\"")
        || low.contains(" level=error")
        || low.contains(" level=fatal")
        || low.contains("[error]")
        || low.contains(" error ")
        || low.starts_with("error")
        || low.contains("fatal:")
        || low.contains("panic:")
        || low.contains("traceback (most recent")
    {
        return LVL_ERROR;
    }
    if low.contains("\"level\":\"warn\"")
        || low.contains("\"level\":\"warning\"")
        || low.contains(" level=warn")
        || low.contains("[warn]")
        || low.contains("[warning]")
        || low.contains(" warn ")
        || low.contains(" warning ")
        || low.starts_with("warn")
    {
        return LVL_WARN;
    }
    if low.contains("\"level\":\"debug\"")
        || low.contains("\"level\":\"trace\"")
        || low.contains(" level=debug")
        || low.contains("[debug]")
        || low.contains(" debug ")
    {
        return LVL_DEBUG;
    }
    if low.contains("\"level\":\"info\"")
        || low.contains(" level=info")
        || low.contains("[info]")
        || low.contains(" info ")
    {
        return LVL_INFO;
    }
    if stream.eq_ignore_ascii_case("stderr") {
        // stderr 没标明确级别时保留 Unknown/Info，不强行标 Error（很多 Go/Nginx 服务把普通日志打 stderr）
        return LVL_UNKNOWN;
    }
    LVL_UNKNOWN
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogEntry {
    pub ts_ms: i64,
    pub level: u8,
    pub stream: String,
    pub container: String,
    /// `stdout` / `stderr` 或容器内文件路径（如 `/data/logs/app.log`）
    pub source: String,
    pub msg: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueryEntry {
    pub ts_ms: i64,
    pub level: &'static str,
    pub app: String,
    pub service: String,
    pub container: String,
    pub source: String,
    pub stream: String,
    pub msg: String,
}

#[derive(Clone, Debug, Default)]
pub struct QueryRequest {
    pub app: String,
    pub service: Option<String>,
    pub container: Option<String>,
    pub source: Option<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    /// 0 表示不过滤级别
    pub level_mask: u8,
    pub keyword: Option<String>,
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct QueryResult {
    pub entries: Vec<QueryEntry>,
    pub scanned_blocks: usize,
    pub has_more: bool,
    pub sources: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PruneStats {
    pub deleted_files: usize,
    pub deleted_bytes: u64,
    pub remaining_bytes: u64,
}

pub struct LogStore {
    root: PathBuf,
}

impl LogStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 按 UTC 日期+小时分桶，压缩追加写入 `.olog` 文件
    pub fn append_entries(&self, app: &str, service: &str, entries: &[LogEntry]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut buckets: BTreeMap<(String, String), Vec<&LogEntry>> = BTreeMap::new();
        for e in entries {
            let (date, hour) = format_utc_date_hour(e.ts_ms);
            buckets.entry((date, hour)).or_default().push(e);
        }
        let safe_app = sanitize_seg(app);
        let safe_svc = sanitize_seg(service);
        for ((date, hour), group) in buckets {
            let dir = self.root.join(&safe_app).join(&safe_svc).join(&date);
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{hour}.olog"));
            write_block(&path, &group)?;
        }
        Ok(())
    }

    /// 多条件检索归档日志（按目录时间与 32 字节块头剪枝，仅解压命中块）
    pub fn query(&self, req: &QueryRequest) -> io::Result<QueryResult> {
        let limit = req.limit.clamp(1, 2000);
        let safe_app = sanitize_seg(&req.app);
        let app_dir = self.root.join(&safe_app);
        if !app_dir.exists() {
            return Ok(QueryResult {
                entries: Vec::new(),
                scanned_blocks: 0,
                has_more: false,
                sources: Vec::new(),
            });
        }

        let services: Vec<String> = if let Some(s) = &req.service {
            vec![sanitize_seg(s)]
        } else {
            list_dir_names(&app_dir)
        };

        let since_day_hr = req.since_ms.map(format_utc_date_hour);
        let until_day_hr = req.until_ms.map(format_utc_date_hour);
        let kw_low = req.keyword.as_ref().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());

        let mut files: Vec<(String, String, String, PathBuf)> = Vec::new();
        for svc in services {
            let svc_dir = app_dir.join(&svc);
            if !svc_dir.is_dir() {
                continue;
            }
            for date in list_dir_names(&svc_dir) {
                if let Some((ref sd, _)) = since_day_hr
                    && date < *sd
                {
                    continue;
                }
                if let Some((ref ud, _)) = until_day_hr
                    && date > *ud
                {
                    continue;
                }
                let date_dir = svc_dir.join(&date);
                let Ok(rd) = fs::read_dir(&date_dir) else { continue };
                for ent in rd.flatten() {
                    let fname = ent.file_name().to_string_lossy().to_string();
                    let Some(hour) = fname.strip_suffix(".olog") else { continue };
                    if let Some((ref sd, ref sh)) = since_day_hr
                        && date == *sd
                        && hour < sh.as_str()
                    {
                        continue;
                    }
                    if let Some((ref ud, ref uh)) = until_day_hr
                        && date == *ud
                        && hour > uh.as_str()
                    {
                        continue;
                    }
                    files.push((date.clone(), hour.to_string(), svc.clone(), ent.path()));
                }
            }
        }
        // 按时间倒序扫描（最新日志优先）
        files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let mut matched: Vec<QueryEntry> = Vec::new();
        let mut sources_set = std::collections::BTreeSet::new();
        let mut scanned_blocks = 0usize;
        let mut has_more = false;

        for (_, _, svc, path) in files {
            let Ok(mut f) = File::open(&path) else { continue };
            let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
            let mut pos = 0u64;
            let mut file_blocks: Vec<(u64, BlockHeader)> = Vec::new();
            while pos + HEADER_LEN as u64 <= file_len {
                let mut hdr_buf = [0u8; HEADER_LEN];
                if f.read_exact(&mut hdr_buf).is_err() {
                    break;
                }
                let Some(hdr) = parse_header(&hdr_buf) else {
                    break;
                };
                let payload_pos = pos + HEADER_LEN as u64;
                let next_pos = payload_pos + hdr.payload_len as u64;
                if next_pos > file_len {
                    break;
                }
                file_blocks.push((payload_pos, hdr));
                pos = next_pos;
                if f.seek(SeekFrom::Start(pos)).is_err() {
                    break;
                }
            }
            // 同小时文件内也倒序扫描块
            for (payload_pos, hdr) in file_blocks.into_iter().rev() {
                if let Some(since) = req.since_ms
                    && hdr.max_ts_ms < since
                {
                    continue;
                }
                if let Some(until) = req.until_ms
                    && hdr.min_ts_ms > until
                {
                    continue;
                }
                if req.level_mask != 0 && (hdr.level_mask & req.level_mask) == 0 {
                    continue;
                }
                scanned_blocks += 1;
                if f.seek(SeekFrom::Start(payload_pos)).is_err() {
                    continue;
                }
                let mut compressed = vec![0u8; hdr.payload_len as usize];
                if f.read_exact(&mut compressed).is_err() {
                    continue;
                }
                let Ok(raw_lines) = decompress_block(&compressed) else {
                    continue;
                };
                for line in raw_lines.lines().rev() {
                    let Ok(e) = serde_json::from_str::<LogEntry>(line) else {
                        continue;
                    };
                    sources_set.insert(e.source.clone());
                    if let Some(since) = req.since_ms
                        && e.ts_ms < since
                    {
                        continue;
                    }
                    if let Some(until) = req.until_ms
                        && e.ts_ms > until
                    {
                        continue;
                    }
                    if req.level_mask != 0 && (e.level & req.level_mask) == 0 {
                        continue;
                    }
                    if let Some(ref ct) = req.container
                        && !ct.is_empty()
                        && e.container != *ct
                    {
                        continue;
                    }
                    if let Some(ref src) = req.source
                        && !src.is_empty()
                        && e.source != *src
                    {
                        continue;
                    }
                    if let Some(ref kw) = kw_low
                        && !e.msg.to_ascii_lowercase().contains(kw)
                    {
                        continue;
                    }
                    if matched.len() >= limit {
                        has_more = true;
                        break;
                    }
                    matched.push(QueryEntry {
                        ts_ms: e.ts_ms,
                        level: level_name(e.level),
                        app: req.app.clone(),
                        service: svc.clone(),
                        container: e.container,
                        source: e.source,
                        stream: e.stream,
                        msg: e.msg,
                    });
                }
                if has_more {
                    break;
                }
            }
            if has_more {
                break;
            }
        }

        // 多服务聚合时统一按时间戳正序（老→新）呈现，符合日志阅读习惯
        matched.sort_by_key(|e| e.ts_ms);

        Ok(QueryResult {
            entries: matched,
            scanned_blocks,
            has_more,
            sources: sources_set.into_iter().collect(),
        })
    }

    /// 统计归档磁盘总占用与文件数
    pub fn disk_usage(&self) -> (u64, usize) {
        let mut bytes = 0u64;
        let mut count = 0usize;
        for (_, _, _, path, sz) in self.list_all_olog_files() {
            let _ = path;
            bytes = bytes.saturating_add(sz);
            count += 1;
        }
        (bytes, count)
    }

    /// 统计总占用以及按应用分摊的磁盘占用字节数
    pub fn disk_usage_by_app(&self) -> (u64, usize, std::collections::HashMap<String, u64>) {
        let mut bytes = 0u64;
        let mut count = 0usize;
        let mut by_app: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for (_, _, app_svc, _, sz) in self.list_all_olog_files() {
            bytes = bytes.saturating_add(sz);
            count += 1;
            let app = app_svc.split('/').next().unwrap_or("").to_string();
            if !app.is_empty() {
                *by_app.entry(app).or_insert(0) += sz;
            }
        }
        (bytes, count, by_app)
    }

    /// 按保留天数 + 最大字节上限自动淘汰最旧日志块
    pub fn enforce_retention(&self, retention_days: u32, max_bytes: u64, now_ms: i64) -> io::Result<PruneStats> {
        let empty = std::collections::HashMap::new();
        self.enforce_retention_with_app_limits(retention_days, max_bytes, &empty, now_ms)
    }

    /// 按保留天数 + 应用级独立空间上限 + 全局总空间上限依次淘汰最旧日志块
    pub fn enforce_retention_with_app_limits(
        &self,
        retention_days: u32,
        max_bytes: u64,
        app_limits: &std::collections::HashMap<String, u64>,
        now_ms: i64,
    ) -> io::Result<PruneStats> {
        let mut stats = PruneStats::default();
        let cutoff_ms = now_ms - (retention_days as i64) * 86_400_000;
        let (cutoff_date, _) = format_utc_date_hour(cutoff_ms);

        let mut files = self.list_all_olog_files();
        // 按 (date, hour) 从旧到新排序
        files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut after_days: Vec<(String, String, String, PathBuf, u64)> = Vec::new();
        let mut app_totals: std::collections::HashMap<String, u64> = std::collections::HashMap::new();

        for (date, hour, app_svc, path, sz) in files {
            if retention_days > 0 && date < cutoff_date {
                if fs::remove_file(&path).is_ok() {
                    stats.deleted_files += 1;
                    stats.deleted_bytes = stats.deleted_bytes.saturating_add(sz);
                    cleanup_empty_parents(&path, &self.root);
                }
            } else {
                let app = app_svc.split('/').next().unwrap_or("").to_string();
                *app_totals.entry(app.clone()).or_insert(0) += sz;
                after_days.push((date, hour, app, path, sz));
            }
        }

        // 第 2 步：按每个应用独立的空间上限淘汰该应用最旧块
        let mut remaining: Vec<(String, String, PathBuf, u64)> = Vec::new();
        let mut total_bytes = 0u64;
        for (date, hour, app, path, sz) in after_days {
            let limit = app_limits.get(&app).copied().unwrap_or(0);
            let cur_app = app_totals.get(&app).copied().unwrap_or(0);
            if limit > 0 && cur_app > limit {
                if fs::remove_file(&path).is_ok() {
                    if let Some(v) = app_totals.get_mut(&app) {
                        *v = v.saturating_sub(sz);
                    }
                    stats.deleted_files += 1;
                    stats.deleted_bytes = stats.deleted_bytes.saturating_add(sz);
                    cleanup_empty_parents(&path, &self.root);
                    continue;
                }
            }
            total_bytes = total_bytes.saturating_add(sz);
            remaining.push((date, hour, path, sz));
        }

        // 第 3 步：按全局总空间上限兜底淘汰最旧块
        if max_bytes > 0 && total_bytes > max_bytes {
            for (_, _, path, sz) in remaining {
                if total_bytes <= max_bytes {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total_bytes = total_bytes.saturating_sub(sz);
                    stats.deleted_files += 1;
                    stats.deleted_bytes = stats.deleted_bytes.saturating_add(sz);
                    cleanup_empty_parents(&path, &self.root);
                }
            }
        }

        stats.remaining_bytes = total_bytes;
        Ok(stats)
    }

    fn list_all_olog_files(&self) -> Vec<(String, String, String, PathBuf, u64)> {
        let mut out = Vec::new();
        for app in list_dir_names(&self.root) {
            let app_dir = self.root.join(&app);
            for svc in list_dir_names(&app_dir) {
                let svc_dir = app_dir.join(&svc);
                for date in list_dir_names(&svc_dir) {
                    let date_dir = svc_dir.join(&date);
                    let Ok(rd) = fs::read_dir(&date_dir) else { continue };
                    for ent in rd.flatten() {
                        let fname = ent.file_name().to_string_lossy().to_string();
                        let Some(hour) = fname.strip_suffix(".olog") else { continue };
                        let sz = ent.metadata().map(|m| m.len()).unwrap_or(0);
                        out.push((date.clone(), hour.to_string(), format!("{app}/{svc}"), ent.path(), sz));
                    }
                }
            }
        }
        out
    }
}

struct BlockHeader {
    level_mask: u8,
    min_ts_ms: i64,
    max_ts_ms: i64,
    payload_len: u32,
}

fn write_block(path: &Path, entries: &[&LogEntry]) -> io::Result<()> {
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    let mut level_mask = 0u8;
    let mut raw = Vec::with_capacity(entries.len() * 128);
    for e in entries {
        min_ts = min_ts.min(e.ts_ms);
        max_ts = max_ts.max(e.ts_ms);
        level_mask |= e.level;
        serde_json::to_writer(&mut raw, e).map_err(io::Error::other)?;
        raw.push(b'\n');
    }
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&raw)?;
    let compressed = enc.finish()?;

    let mut hdr = [0u8; HEADER_LEN];
    hdr[0..4].copy_from_slice(BLOCK_MAGIC);
    hdr[4] = CODEC_DEFLATE;
    hdr[5] = level_mask;
    hdr[8..16].copy_from_slice(&min_ts.to_le_bytes());
    hdr[16..24].copy_from_slice(&max_ts.to_le_bytes());
    hdr[24..28].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    hdr[28..32].copy_from_slice(&(compressed.len() as u32).to_le_bytes());

    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(&hdr)?;
    f.write_all(&compressed)?;
    Ok(())
}

fn parse_header(buf: &[u8; HEADER_LEN]) -> Option<BlockHeader> {
    if &buf[0..4] != BLOCK_MAGIC || buf[4] != CODEC_DEFLATE {
        return None;
    }
    let level_mask = buf[5];
    let min_ts_ms = i64::from_le_bytes(buf[8..16].try_into().ok()?);
    let max_ts_ms = i64::from_le_bytes(buf[16..24].try_into().ok()?);
    let payload_len = u32::from_le_bytes(buf[28..32].try_into().ok()?);
    Some(BlockHeader {
        level_mask,
        min_ts_ms,
        max_ts_ms,
        payload_len,
    })
}

fn decompress_block(data: &[u8]) -> io::Result<String> {
    let mut dec = DeflateDecoder::new(data);
    let mut s = String::new();
    dec.read_to_string(&mut s)?;
    Ok(s)
}

fn sanitize_seg(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    if out.is_empty() || out == "." || out == ".." {
        "_".to_string()
    } else {
        out
    }
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    out.sort();
    out
}

fn cleanup_empty_parents(file_path: &Path, stop_at: &Path) {
    let mut cur = file_path.parent();
    while let Some(p) = cur {
        if p == stop_at || !p.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(p).is_err() {
            break;
        }
        cur = p.parent();
    }
}

/// 纯 Rust UTC 时间戳（毫秒）→ (`YYYY-MM-DD`, `HH`)（Howard Hinnant 算法，零外部时间库依赖）
pub fn format_utc_date_hour(ts_ms: i64) -> (String, String) {
    let secs = ts_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (format!("{year:04}-{m:02}-{d:02}"), format!("{hour:02}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::temp_dir().join(format!("otter-logd-test-{tag}-{nanos}"));
        let _ = fs::create_dir_all(&p);
        p
    }

    #[test]
    fn append_query_level_prune_and_retention() {
        let dir = tmp_dir("store");
        let store = LogStore::new(dir.clone());
        let base_ts = 1_765_500_000_000i64; // 2025-12-12 UTC

        let entries = vec![
            LogEntry {
                ts_ms: base_ts,
                level: detect_level("INFO server started on :3103", "stdout"),
                stream: "stdout".into(),
                container: "otter-app-tally-tally-1".into(),
                source: "stdout".into(),
                msg: "INFO server started on :3103".into(),
            },
            LogEntry {
                ts_ms: base_ts + 2000,
                level: detect_level("ERROR db connection refused", "stderr"),
                stream: "stderr".into(),
                container: "otter-app-tally-tally-1".into(),
                source: "/data/logs/app.log".into(),
                msg: "ERROR db connection refused".into(),
            },
        ];
        store.append_entries("tally", "tally", &entries).unwrap();

        // 仅查询 error 级别
        let q = store
            .query(&QueryRequest {
                app: "tally".into(),
                service: Some("tally".into()),
                level_mask: LVL_ERROR,
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q.entries.len(), 1);
        assert_eq!(q.entries[0].level, "error");
        assert_eq!(q.entries[0].source, "/data/logs/app.log");

        // 关键词搜索
        let q2 = store
            .query(&QueryRequest {
                app: "tally".into(),
                keyword: Some("3103".into()),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q2.entries.len(), 1);
        assert!(q2.entries[0].msg.contains("3103"));

        // 过期清理（模拟 20 天后，保留 14 天）
        let prune = store.enforce_retention(14, 1024 * 1024, base_ts + 20 * 86_400_000).unwrap();
        assert_eq!(prune.deleted_files, 1);
        assert_eq!(prune.remaining_bytes, 0);

        let _ = fs::remove_dir_all(&dir);
    }
}

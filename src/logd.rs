//! 独立轻量日志归档组件 `otter-logd` 的客户端协议、部署与查询封装。
//! - 二进制按需部署到 `/usr/local/bin/otter-logd` 并注册 `otter-logd.service`（systemd 硬限额 64MB / 15% CPU）；
//! - 零端口暴露，所有状态探测与历史日志检索统一通过现有 SSH 执行 CLI。

use serde_json::Value;

pub const LOGD_BIN: &str = "/usr/local/bin/otter-logd";
pub const LOGD_DIR: &str = "/opt/otter/logd";
pub const LOGD_VERSION: &str = env!("LOGD_VERSION");

static LOGD_X86: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logd-x86_64.gz"));
static LOGD_ARM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logd-aarch64.gz"));

pub fn logd_gz(arch: &str) -> Option<&'static [u8]> {
    let b = match arch {
        "x86_64" | "amd64" => LOGD_X86,
        "aarch64" | "arm64" => LOGD_ARM,
        _ => return None,
    };
    (!b.is_empty()).then_some(b)
}

pub fn logd_base64(arch: &str) -> Option<String> {
    logd_gz(arch).map(b64_encode)
}

fn b64_encode(input: &[u8]) -> String {
    const TAB: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TAB[((n >> 18) & 63) as usize] as char);
        out.push(TAB[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TAB[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TAB[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogdStatus {
    pub checked: bool,
    pub installed: bool,
    pub active: bool,
    pub arch: String,
    pub version: String,
    pub retention_days: u32,
    pub max_bytes: u64,
    pub disk_bytes: u64,
    pub app_bytes: std::collections::HashMap<String, u64>,
    pub file_count: usize,
    pub containers: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveLogEntry {
    pub ts_ms: i64,
    pub level: String,
    pub app: String,
    pub service: String,
    pub container: String,
    pub source: String,
    pub stream: String,
    pub msg: String,
}

#[derive(Clone, Debug, Default)]
pub struct ArchiveQueryResult {
    pub entries: Vec<ArchiveLogEntry>,
    pub scanned_blocks: usize,
    pub has_more: bool,
    pub sources: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ArchiveQueryReq {
    pub app: String,
    pub service: Option<String>,
    pub source: Option<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub level: Option<String>,
    pub keyword: Option<String>,
    pub limit: usize,
}

/// 探测服务器架构、`otter-logd` 安装/运行状态及磁盘占用
pub fn status_script() -> String {
    format!(
        "echo \"arch=$(uname -m)\"\n\
         if [ -x '{b}' ]; then echo 'installed=1'; else echo 'installed=0'; fi\n\
         if systemctl is-active --quiet otter-logd 2>/dev/null; then echo 'active=1'; else echo 'active=0'; fi\n\
         if [ -x '{b}' ]; then echo \"json=$('{b}' status 2>/dev/null || true)\"; fi\n",
        b = LOGD_BIN
    )
}

pub fn parse_status(raw: &str) -> LogdStatus {
    let mut st = LogdStatus {
        checked: true,
        retention_days: 14,
        max_bytes: 2 * 1024 * 1024 * 1024,
        ..Default::default()
    };
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("arch=") {
            st.arch = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("installed=") {
            st.installed = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("active=") {
            st.active = v.trim() == "1";
        } else if let Some(j) = line.strip_prefix("json=")
            && let Ok(v) = serde_json::from_str::<Value>(j.trim())
        {
            st.version = v.get("version").and_then(|x| x.as_str()).unwrap_or("").to_string();
            st.retention_days = v.get("retention_days").and_then(|x| x.as_u64()).unwrap_or(14) as u32;
            st.max_bytes = v.get("max_bytes").and_then(|x| x.as_u64()).unwrap_or(2 * 1024 * 1024 * 1024);
            st.disk_bytes = v.get("disk_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
            if let Some(ab) = v.get("app_bytes").and_then(|x| x.as_object()) {
                for (k, val) in ab {
                    if let Some(n) = val.as_u64() {
                        st.app_bytes.insert(k.clone(), n);
                    }
                }
            }
            st.file_count = v.get("file_count").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            st.containers = v.get("containers").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
        }
    }
    st
}

/// 一键安装并启动 `otter-logd.service`（stdin 传入 base64 编码的 gzip 二进制）
pub fn install_script(retention_days: u32, max_mb: u64) -> String {
    let max_bytes = max_mb.max(128) * 1024 * 1024;
    let days = retention_days.clamp(1, 365);
    format!(
        "set -e\n\
         mkdir -p /usr/local/bin '{d}/data'\n\
         base64 -d | gunzip > '{b}.tmp'\n\
         chmod 755 '{b}.tmp'\n\
         mv '{b}.tmp' '{b}'\n\
         cat > '{d}/config.json' <<'EOF'\n\
         {{\n\
           \"data_dir\": \"{d}/data\",\n\
           \"offsets_path\": \"{d}/offsets.json\",\n\
           \"apps_dir\": \"/opt/otter/apps\",\n\
           \"docker_sock\": \"/var/run/docker.sock\",\n\
           \"retention_days\": {days},\n\
           \"max_bytes\": {max_bytes}\n\
         }}\n\
         EOF\n\
         cat > /etc/systemd/system/otter-logd.service <<'EOF'\n\
         [Unit]\n\
         Description=Otter Lightweight Log Archive Daemon\n\
         After=docker.service\n\
         Wants=docker.service\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={b} daemon --config {d}/config.json\n\
         Restart=always\n\
         RestartSec=3\n\
         Nice=10\n\
         IOSchedulingClass=idle\n\
         MemoryMax=64M\n\
         CPUQuota=15%\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n\
         EOF\n\
         systemctl daemon-reload\n\
         systemctl enable --now otter-logd\n\
         '{b}' status\n",
        b = LOGD_BIN,
        d = LOGD_DIR,
    )
}

/// 停止并禁用 `otter-logd.service`（保留已有归档数据，不误删）
pub fn disable_script() -> String {
    "systemctl disable --now otter-logd 2>/dev/null || true\necho ok\n".to_string()
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// 生成 `otter-logd query` 命令
pub fn query_script(req: &ArchiveQueryReq) -> String {
    let mut parts = vec![
        sh_quote(LOGD_BIN),
        "query".to_string(),
        "--app".to_string(),
        sh_quote(&req.app),
        "--limit".to_string(),
        req.limit.clamp(20, 1000).to_string(),
    ];
    if let Some(ref s) = req.service
        && !s.trim().is_empty()
    {
        parts.push("--service".into());
        parts.push(sh_quote(s.trim()));
    }
    if let Some(ref src) = req.source
        && !src.trim().is_empty()
    {
        parts.push("--source".into());
        parts.push(sh_quote(src.trim()));
    }
    if let Some(since) = req.since_ms {
        parts.push("--since-ms".into());
        parts.push(since.to_string());
    }
    if let Some(until) = req.until_ms {
        parts.push("--until-ms".into());
        parts.push(until.to_string());
    }
    if let Some(ref lvl) = req.level
        && !lvl.trim().is_empty()
    {
        parts.push("--level".into());
        parts.push(sh_quote(lvl.trim()));
    }
    if let Some(ref kw) = req.keyword
        && !kw.trim().is_empty()
    {
        parts.push("--q".into());
        parts.push(sh_quote(kw.trim()));
    }
    parts.join(" ")
}

pub fn parse_query_result(raw: &str) -> ArchiveQueryResult {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ArchiveQueryResult::default();
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return ArchiveQueryResult {
            error: Some("解析归档日志返回失败".into()),
            ..Default::default()
        };
    };
    let entries = v
        .get("entries")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    Some(ArchiveLogEntry {
                        ts_ms: e.get("ts_ms")?.as_i64()?,
                        level: e.get("level").and_then(|x| x.as_str()).unwrap_or("info").to_string(),
                        app: e.get("app").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        service: e.get("service").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        container: e.get("container").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        source: e.get("source").and_then(|x| x.as_str()).unwrap_or("stdout").to_string(),
                        stream: e.get("stream").and_then(|x| x.as_str()).unwrap_or("stdout").to_string(),
                        msg: e.get("msg").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let sources = v
        .get("sources")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    ArchiveQueryResult {
        entries,
        scanned_blocks: v.get("scanned_blocks").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        has_more: v.get("has_more").and_then(|x| x.as_bool()).unwrap_or(false),
        sources,
        error: None,
    }
}

/// 将 UTC 毫秒时间戳格式化为简洁本地可读时间 `MM-DD HH:MM:SS`（UTC+8 偏移由标准本地时间或简化 UTC 显示）
pub fn fmt_ts_short(ts_ms: i64) -> String {
    let secs = ts_ms.div_euclid(1000) + 8 * 3600;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_query_parsing_work() {
        let raw = "arch=x86_64\ninstalled=1\nactive=1\njson={\"version\":\"0.1.0\",\"retention_days\":14,\"max_bytes\":2147483648,\"disk_bytes\":4096,\"file_count\":2,\"containers\":3}\n";
        let st = parse_status(raw);
        assert!(st.installed && st.active);
        assert_eq!(st.arch, "x86_64");
        assert_eq!(st.disk_bytes, 4096);
        assert_eq!(st.containers, 3);

        let cmd = query_script(&ArchiveQueryReq {
            app: "tally".into(),
            service: Some("api".into()),
            level: Some("error".into()),
            keyword: Some("db timeout".into()),
            limit: 100,
            ..Default::default()
        });
        assert!(cmd.contains("--app 'tally'"));
        assert!(cmd.contains("--service 'api'"));
        assert!(cmd.contains("--q 'db timeout'"));

        let q = parse_query_result(
            r#"{"entries":[{"ts_ms":1765500000000,"level":"error","app":"tally","service":"api","container":"c1","source":"/data/app.log","stream":"file","msg":"boom"}],"scanned_blocks":1,"has_more":false,"sources":["/data/app.log"]}"#,
        );
        assert_eq!(q.entries.len(), 1);
        assert_eq!(q.entries[0].source, "/data/app.log");
    }
}

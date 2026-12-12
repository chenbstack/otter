use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_BASE_DIR: &str = "/opt/otter/logd";
pub const DEFAULT_APPS_DIR: &str = "/opt/otter/apps";
pub const DEFAULT_DOCKER_SOCK: &str = "/var/run/docker.sock";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LogdConfig {
    pub data_dir: String,
    pub offsets_path: String,
    pub apps_dir: String,
    pub docker_sock: String,
    /// 保留天数（默认 14 天）
    pub retention_days: u32,
    /// 最大归档磁盘上限（字节，默认 2 GiB）
    pub max_bytes: u64,
    /// 采集轮询间隔（毫秒，默认 1000ms）
    pub poll_interval_ms: u64,
    /// 刷盘间隔（秒，默认 3s）
    pub flush_interval_secs: u64,
    /// 单块触发刷盘的未压缩字节阈值（默认 64 KiB）
    pub flush_bytes: usize,
}

impl Default for LogdConfig {
    fn default() -> Self {
        Self {
            data_dir: format!("{DEFAULT_BASE_DIR}/data"),
            offsets_path: format!("{DEFAULT_BASE_DIR}/offsets.json"),
            apps_dir: DEFAULT_APPS_DIR.to_string(),
            docker_sock: DEFAULT_DOCKER_SOCK.to_string(),
            retention_days: 14,
            max_bytes: 2 * 1024 * 1024 * 1024,
            poll_interval_ms: 1000,
            flush_interval_secs: 3,
            flush_bytes: 64 * 1024,
        }
    }
}

impl LogdConfig {
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn data_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir)
    }

    pub fn offsets_file(&self) -> PathBuf {
        PathBuf::from(&self.offsets_path)
    }
}

/// 单个应用的单服务日志采集规则（直接从 `/opt/otter/apps/<id>/app.json` 读取）
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServiceLogRule {
    pub capture_stdout: bool,
    pub file_paths: Vec<String>,
}

impl Default for ServiceLogRule {
    fn default() -> Self {
        Self {
            capture_stdout: true,
            file_paths: Vec::new(),
        }
    }
}

/// 从 `/opt/otter/apps/*/app.json` 读取所有 `(app_id, service_name) -> ServiceLogRule`
pub fn load_app_log_rules(apps_dir: &Path) -> HashMap<(String, String), ServiceLogRule> {
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(apps_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let app_json = ent.path().join("app.json");
        let Ok(raw) = fs::read_to_string(&app_json) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(app_id) = v.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let Some(svcs) = v.get("services").and_then(|x| x.as_array()) else {
            continue;
        };
        for s in svcs {
            let Some(sname) = s.get("name").and_then(|x| x.as_str()) else {
                continue;
            };
            let rule = s
                .get("log_collect")
                .and_then(|lc| serde_json::from_value::<ServiceLogRule>(lc.clone()).ok())
                .unwrap_or_default();
            out.insert((app_id.to_string(), sname.to_string()), rule);
        }
    }
    out
}

/// 从 `/opt/otter/apps/*/app.json` 读取每个应用独立的聚合日志空间上限（字节，0 表示跟随全局）
pub fn load_app_log_limits(apps_dir: &Path) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(apps_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let app_json = ent.path().join("app.json");
        let Ok(raw) = fs::read_to_string(&app_json) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(app_id) = v.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let mb = v.get("log_max_mb").and_then(|x| x.as_u64()).unwrap_or(0);
        if mb > 0 {
            out.insert(app_id.to_string(), mb.saturating_mul(1024 * 1024));
        }
    }
    out
}

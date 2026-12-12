//! 服务器巡检与根因分层诊断引擎（参考 zeabur-gaps 根因分层 + 事故聚合 + 脱敏诊断包）。
//!
//! 两级采集：
//! 1. **即时层（零额外 SSH 开销）**：直接复用内存中的 `MonSnapshot`、`docker::Snapshot`、`AppsSnapshot`、`WebState`；
//! 2. **深度层（进页或点击「重新巡检」触发）**：调用一次性只读命令 `otter-helper diagnose` 采集容器重启/OOM/Health、失败 systemd 单元、日志报错与敏感目录权限。
//!
//! 所有导出与复制文本均严格脱敏：环境变量仅输出 `KEY=(hidden)`，日志经过 `logs::redact` 过滤。

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::apps::AppsSnapshot;
use crate::docker::{self, Snapshot};
use crate::monitor::MonSnapshot;
use crate::web::WebState;

/// 根因分层（按排查优先级自上而下排序）
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RootLayer {
    /// 宿主机资源瓶颈（磁盘、内存、CPU/Load）
    Host,
    /// 核心基础组件（Docker / OpenResty / 关键 systemd 单元）
    Component,
    /// 应用与容器运行异常（OOM、崩溃退出、反复重启、Unhealthy、副本不足）
    App,
    /// 配置、证书与权限隐患（证书过期/临期、权限过宽）
    Config,
    /// 软件组件已知漏洞（OSV.dev + CISA KEV）
    Vuln,
    /// 上游与后台任务报错（ACME 续期、自动更新、计划任务）
    Upstream,
    /// 可优化提示（可回收镜像、已停止容器）
    Notice,
}

impl RootLayer {
    pub const ALL: [RootLayer; 7] = [
        RootLayer::Host,
        RootLayer::Component,
        RootLayer::App,
        RootLayer::Config,
        RootLayer::Vuln,
        RootLayer::Upstream,
        RootLayer::Notice,
    ];

    pub fn label(self) -> &'static str {
        match self {
            RootLayer::Host => "宿主机",
            RootLayer::Component => "核心组件",
            RootLayer::App => "应用与容器",
            RootLayer::Config => "安全与配置",
            RootLayer::Vuln => "漏洞",
            RootLayer::Upstream => "上游与任务",
            RootLayer::Notice => "优化提示",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            RootLayer::Host => "磁盘、内存、CPU 与系统负载",
            RootLayer::Component => "OpenResty 网关与关键系统服务",
            RootLayer::App => "容器 OOM、崩溃重启、健康检查与副本数",
            RootLayer::Config => "防火墙、SSH 爆破、HTTPS 证书与权限",
            RootLayer::Vuln => "OSV.dev 与 CISA KEV 已知漏洞比对",
            RootLayer::Upstream => "证书续期、自动更新与计划任务报错",
            RootLayer::Notice => "可清理的悬空镜像与长期停止容器",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Critical,
    Warn,
    Info,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Critical => "严重",
            Severity::Warn => "告警",
            Severity::Info => "提示",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FixAction {
    OpenContainerLogs(String),
    OpenContainer(String),
    OpenApp(String),
    OpenWebsites,
    OpenFirewall,
    OpenServices,
    OpenStorage,
    OpenImages,
    OpenConfig,
    OpenDatabase,
    OpenToolbox,
    OpenContainers,
    OpenTopology,
}

impl FixAction {
    pub fn label(&self) -> &'static str {
        match self {
            FixAction::OpenContainerLogs(_) => "查看日志",
            FixAction::OpenContainer(_) => "查看容器",
            FixAction::OpenApp(_) => "打开应用",
            FixAction::OpenWebsites => "前往网站",
            FixAction::OpenFirewall => "前往防火墙",
            FixAction::OpenServices => "前往服务",
            FixAction::OpenStorage => "查看存储",
            FixAction::OpenImages => "去清理镜像",
            FixAction::OpenConfig => "配置日志轮转",
            FixAction::OpenDatabase => "前往数据库",
            FixAction::OpenToolbox => "检查时间同步",
            FixAction::OpenContainers => "前往容器更新",
            FixAction::OpenTopology => "查看拓扑",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagItem {
    pub id: String,
    pub layer: RootLayer,
    pub severity: Severity,
    pub title: String,
    pub target: String,
    pub why: String,
    pub fix: String,
    pub evidence: Vec<String>,
    /// 事故聚合吞并的从属症状数（如网关宕机影响 N 个站点）
    pub impact_count: usize,
    pub action: Option<FixAction>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagReport {
    pub items: Vec<DiagItem>,
    pub critical_count: usize,
    pub warn_count: usize,
    pub info_count: usize,
    pub deep_loaded: bool,
    pub deep_ts_ms: u64,
}

impl DiagReport {
    pub fn summary_line(&self) -> String {
        if self.critical_count == 0 && self.warn_count == 0 && self.info_count == 0 {
            return "当前服务器状态健康，未发现需要立即处理的异常。".to_string();
        }
        let mut parts = Vec::new();
        if self.critical_count > 0 {
            parts.push(format!("{} 个严重问题", self.critical_count));
        }
        if self.warn_count > 0 {
            parts.push(format!("{} 项告警", self.warn_count));
        }
        if self.info_count > 0 {
            parts.push(format!("{} 条优化提示", self.info_count));
        }
        format!("本次巡检发现 {}，已按根因分层去重排序。", parts.join("、"))
    }
}

// ---- `otter-helper diagnose` 深度探针数据结构 --------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepContainerDiag {
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub restarts: u32,
    pub oom_killed: bool,
    pub exit_code: i32,
    pub health: String,
    pub health_log: String,
    pub mem_limit: u64,
    pub env_keys: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FailedUnit {
    pub name: String,
    pub sub: String,
    pub desc: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogError {
    pub source: String,
    pub line: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshAcceptedIp {
    pub ip: String,
    pub count: u32,
    pub has_password: bool,
    pub users: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshLoginEntry {
    pub time: String,
    pub user: String,
    pub ip: String,
    pub method: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SshBruteStat {
    pub failed_24h: u32,
    pub unique_ips: u32,
    pub top_ips: Vec<(String, u32)>,
    pub password_auth: Option<bool>,
    pub permit_root_login: Option<String>,
    pub current_client_ip: Option<String>,
    pub accepted_7d: u32,
    pub accepted_ips: Vec<SshAcceptedIp>,
    pub recent_logins: Vec<SshLoginEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FirewallDiag {
    pub checked: bool,
    pub active: bool,
    pub backends: Vec<String>,
    pub installed: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LargeLogEntry {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InodeHighEntry {
    pub mount: String,
    pub used_pct: u32,
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepDiagProbe {
    pub ts_ms: u64,
    pub elapsed_us: u64,
    pub loaded: bool,
    pub containers: Vec<DeepContainerDiag>,
    pub large_logs: Vec<LargeLogEntry>,
    pub failed_units: Vec<FailedUnit>,
    pub log_errors: Vec<LogError>,
    pub perm_issues: Vec<String>,
    pub ssh_brute: SshBruteStat,
    pub firewall: FirewallDiag,
    pub inode_high: Vec<InodeHighEntry>,
    pub docker_2375_exposed: bool,
    pub ntp_synced: Option<bool>,
    pub db_backups: HashMap<String, u64>,
    pub updatable_containers: Vec<String>,
    pub software: crate::vuln::SoftwareInventory,
    pub container_software: Vec<crate::vuln::ContainerSoftware>,
}

/// 深度只读巡检脚本：优先调用 `otter-helper diagnose`；若服务器上尚未升级 helper，静默退出 0（前端继续使用即时层）。
pub fn probe_script() -> String {
    format!(
        "if [ -x {h} ]; then {h} diagnose 2>/dev/null || true; fi",
        h = crate::srvdata::HELPER
    )
}

pub fn parse_deep_probe(raw: &str) -> Option<DeepDiagProbe> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let ts_ms = v.get("ts_ms").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let elapsed_us = v.get("elapsed_us").and_then(serde_json::Value::as_u64).unwrap_or(0);

    let containers = v
        .get("containers")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let name = c.get("name")?.as_str()?.to_string();
                    Some(DeepContainerDiag {
                        name,
                        image: c.get("image").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        state: c.get("state").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        status: c.get("status").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        restarts: c.get("restarts").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
                        oom_killed: c.get("oom_killed").and_then(serde_json::Value::as_bool).unwrap_or(false),
                        exit_code: c.get("exit_code").and_then(serde_json::Value::as_i64).unwrap_or(0) as i32,
                        health: c.get("health").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        health_log: c.get("health_log").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        mem_limit: c.get("mem_limit").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        env_keys: c
                            .get("env_keys")
                            .and_then(serde_json::Value::as_array)
                            .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let failed_units = v
        .get("failed_units")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|u| {
                    Some(FailedUnit {
                        name: u.get("name")?.as_str()?.to_string(),
                        sub: u.get("sub").and_then(serde_json::Value::as_str).unwrap_or("failed").to_string(),
                        desc: u.get("desc").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let log_errors = v
        .get("log_errors")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    Some(LogError {
                        source: l.get("source")?.as_str()?.to_string(),
                        line: l.get("line")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let perm_issues = v
        .get("perm_issues")
        .and_then(serde_json::Value::as_array)
        .map(|arr| arr.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();

    let ssh_brute = v
        .get("ssh_brute")
        .map(|sb| SshBruteStat {
            failed_24h: sb.get("failed_24h").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
            unique_ips: sb.get("unique_ips").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
            top_ips: sb
                .get("top_ips")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let p = p.as_array()?;
                            Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_u64()? as u32))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            password_auth: sb.get("password_auth").and_then(serde_json::Value::as_bool),
            permit_root_login: sb.get("permit_root_login").and_then(serde_json::Value::as_str).map(str::to_string),
            current_client_ip: sb.get("current_client_ip").and_then(serde_json::Value::as_str).map(str::to_string),
            accepted_7d: sb.get("accepted_7d").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32,
            accepted_ips: sb
                .get("accepted_ips")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let p = p.as_array()?;
                            Some(SshAcceptedIp {
                                ip: p.first()?.as_str()?.to_string(),
                                count: p.get(1)?.as_u64()? as u32,
                                has_password: p.get(2).and_then(serde_json::Value::as_bool).unwrap_or(false),
                                users: p.get(3).and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            recent_logins: sb
                .get("recent_logins")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let p = p.as_array()?;
                            Some(SshLoginEntry {
                                time: p.first()?.as_str()?.to_string(),
                                user: p.get(1)?.as_str()?.to_string(),
                                ip: p.get(2)?.as_str()?.to_string(),
                                method: p.get(3)?.as_str()?.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .unwrap_or_default();

    let large_logs = v
        .get("large_logs")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    Some(LargeLogEntry {
                        name: l.get("name")?.as_str()?.to_string(),
                        path: l.get("path").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
                        size_bytes: l.get("size_bytes")?.as_u64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let inode_high = v
        .get("inode_high")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| {
                    Some(InodeHighEntry {
                        mount: x.get("mount")?.as_str()?.to_string(),
                        used_pct: x.get("used_pct")?.as_u64()? as u32,
                        used: x.get("used").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        total: x.get("total").and_then(serde_json::Value::as_u64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let docker_2375_exposed = v
        .get("docker_2375_exposed")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let ntp_synced = v.get("ntp_synced").and_then(serde_json::Value::as_bool);
    let db_backups: HashMap<String, u64> = v
        .get("db_backups")
        .and_then(serde_json::Value::as_object)
        .map(|m| m.iter().filter_map(|(k, val)| Some((k.clone(), val.as_u64()?))).collect())
        .unwrap_or_default();
    let updatable_containers: Vec<String> = v
        .get("updatable_containers")
        .and_then(serde_json::Value::as_array)
        .map(|arr| arr.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();

    let firewall = v
        .get("firewall")
        .map(|fw| FirewallDiag {
            checked: fw.get("checked").and_then(serde_json::Value::as_bool).unwrap_or(false),
            active: fw.get("active").and_then(serde_json::Value::as_bool).unwrap_or(false),
            backends: fw
                .get("backends")
                .and_then(serde_json::Value::as_array)
                .map(|arr| arr.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            installed: fw
                .get("installed")
                .and_then(serde_json::Value::as_array)
                .map(|arr| arr.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
        })
        .unwrap_or_default();

    let software = v
        .get("software")
        .map(|sw| crate::vuln::SoftwareInventory {
            os_id: sw.get("os_id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            os_version: sw.get("os_version").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            ecosystem: sw.get("ecosystem").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            kernel: sw.get("kernel").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            packages: sw
                .get("packages")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let name = p.get("name").and_then(|x| x.as_str())?.to_string();
                            let source = p.get("source").and_then(|x| x.as_str()).unwrap_or(&name).to_string();
                            let version = p.get("version").and_then(|x| x.as_str())?.to_string();
                            Some(crate::vuln::SoftwarePackage { name, source, version })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .unwrap_or_default();

    let container_software: Vec<crate::vuln::ContainerSoftware> = v
        .get("container_software")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|cs| {
                    let container = cs.get("container").and_then(|x| x.as_str())?.to_string();
                    let image = cs.get("image").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let os_id = cs.get("os_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let ecosystem = cs.get("ecosystem").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let runtimes = cs
                        .get("runtimes")
                        .and_then(|x| x.as_array())
                        .map(|ra| {
                            ra.iter()
                                .filter_map(|r| {
                                    Some(crate::vuln::ContainerRuntime {
                                        name: r.get("name").and_then(|x| x.as_str())?.to_string(),
                                        version: r.get("version").and_then(|x| x.as_str())?.to_string(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let packages = cs
                        .get("packages")
                        .and_then(|x| x.as_array())
                        .map(|pa| {
                            pa.iter()
                                .filter_map(|p| {
                                    let name = p.get("name").and_then(|x| x.as_str())?.to_string();
                                    let source = p.get("source").and_then(|x| x.as_str()).unwrap_or(&name).to_string();
                                    let version = p.get("version").and_then(|x| x.as_str())?.to_string();
                                    Some(crate::vuln::SoftwarePackage { name, source, version })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(crate::vuln::ContainerSoftware {
                        container,
                        image,
                        os_id,
                        ecosystem,
                        runtimes,
                        packages,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(DeepDiagProbe {
        ts_ms,
        elapsed_us,
        loaded: true,
        containers,
        large_logs,
        failed_units,
        log_errors,
        perm_issues,
        ssh_brute,
        firewall,
        inode_high,
        docker_2375_exposed,
        ntp_synced,
        db_backups,
        updatable_containers,
        software,
        container_software,
    })
}

/// 综合即时层与深度层事实，计算根因分层且事故聚合后的巡检报告。
pub fn evaluate(
    mon: Option<&MonSnapshot>,
    snap: &Snapshot,
    apps: &AppsSnapshot,
    web: Option<&WebState>,
    deep: &DeepDiagProbe,
) -> DiagReport {
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    evaluate_at(mon, snap, apps, web, deep, now_unix)
}

/// 将桌面端 OSV.dev + CISA KEV 在线漏洞扫描结果（宿主机 + 运行中容器 + EOL 老旧运行时）并入巡检报告
pub fn append_vuln_items(report: &mut DiagReport, vuln: &crate::vuln::VulnScanResult, os_id: &str) {
    if !vuln.checked || (vuln.items.is_empty() && vuln.eol_items.is_empty()) {
        return;
    }
    for pv in &vuln.items {
        let has_kev = pv.findings.iter().any(|f| f.in_kev);
        let has_crit = pv.findings.iter().any(|f| f.severity.eq_ignore_ascii_case("CRITICAL"));
        let has_high = pv.findings.iter().any(|f| f.severity.eq_ignore_ascii_case("HIGH"));
        let has_med = pv
            .findings
            .iter()
            .any(|f| matches!(f.severity.to_ascii_uppercase().as_str(), "MEDIUM" | "MODERATE"));
        let sev = if has_kev || has_crit {
            Severity::Critical
        } else if has_high || has_med {
            Severity::Warn
        } else {
            Severity::Info
        };
        let top_lvl = if has_kev || has_crit {
            "严重"
        } else if has_high {
            "高危"
        } else if has_med {
            "中危"
        } else {
            "低危"
        };
        let n = pv.findings.len();
        let eco = if !pv.ecosystem.is_empty() {
            pv.ecosystem.as_str()
        } else {
            vuln.ecosystem.as_str()
        };
        let top_cves: Vec<String> = pv
            .findings
            .iter()
            .take(3)
            .map(|f| if !f.cve.is_empty() { f.cve.clone() } else { f.id.clone() })
            .collect();
        let has_fix = pv.findings.iter().any(|f| !f.fixed_version.is_empty());

        let (id, title, target, why, fix, header_ev, action) = if let Some(cname) = &pv.container {
            let title = if has_kev {
                format!("容器 {cname} 组件 {} 存在 {n} 个{top_lvl}漏洞（含在野利用）", pv.package)
            } else {
                format!("容器 {cname} 组件 {} 存在 {n} 个{top_lvl}漏洞", pv.package)
            };
            let why = format!(
                "容器 {cname} 内 {} {} 在 {eco} 漏洞库中命中 {}（{}）。",
                pv.package,
                pv.version,
                top_cves.join("、"),
                if has_kev { "已列入 CISA 在野利用清单" } else { "发行版已收录安全通告" }
            );
            let fix = if has_fix {
                "建议升级容器基础镜像至包含最新安全补丁的版本并重建容器。".to_string()
            } else {
                "发行版暂未发布修复补丁，建议限制该容器公网暴露并持续关注基础镜像安全更新。".to_string()
            };
            (
                format!("cfg:vuln:ct:{cname}:{}", pv.package),
                title,
                format!("{cname} · {} {}", pv.package, pv.version),
                why,
                fix,
                format!("容器：{cname} · 软件包：{}（源包 {}） · 当前版本：{} · 生态：{eco}", pv.package, pv.source, pv.version),
                Some(FixAction::OpenContainer(cname.clone())),
            )
        } else {
            let title = if has_kev {
                format!("组件 {} 存在 {n} 个{top_lvl}漏洞（含在野利用）", pv.package)
            } else {
                format!("组件 {} 存在 {n} 个{top_lvl}漏洞", pv.package)
            };
            let why = format!(
                "当前版本 {} 在 {eco} 漏洞库中命中 {}（{}）。",
                pv.version,
                top_cves.join("、"),
                if has_kev { "已列入 CISA 在野利用清单" } else { "发行版已收录安全通告" }
            );
            let upgrade_cmd = match os_id {
                "debian" | "ubuntu" => format!("apt update && apt install --only-upgrade -y {}", pv.package),
                "almalinux" | "rocky" | "rhel" | "centos" => format!("dnf upgrade -y {}", pv.package),
                "alpine" => format!("apk upgrade {}", pv.package),
                _ => format!("升级软件包 {} 至发行版最新安全版本", pv.package),
            };
            let fix = if has_fix {
                format!("发行版已提供修复补丁，建议执行：{upgrade_cmd}")
            } else {
                "发行版暂未发布修复补丁，建议限制该组件公网暴露并持续关注安全更新。".to_string()
            };
            (
                format!("cfg:vuln:host:{}", pv.package),
                title,
                format!("{} {}", pv.package, pv.version),
                why,
                fix,
                format!("软件包：{}（源包 {}） · 当前版本：{}", pv.package, pv.source, pv.version),
                None,
            )
        };

        let mut evidence: Vec<String> = vec![header_ev];
        for f in pv.findings.iter().take(10) {
            let cid = if !f.cve.is_empty() { &f.cve } else { &f.id };
            let lvl = if f.in_kev || f.severity.eq_ignore_ascii_case("CRITICAL") {
                "严重"
            } else if f.severity.eq_ignore_ascii_case("HIGH") {
                "高危"
            } else if matches!(f.severity.to_ascii_uppercase().as_str(), "MEDIUM" | "MODERATE") {
                "中危"
            } else {
                "低危"
            };
            let kev_tag = if f.in_kev { "[在野利用] " } else { "" };
            let cvss_tag = f.cvss.map(|sc| format!(" · CVSS {sc:.1}")).unwrap_or_default();
            let ease_tag = if !f.exploit_ease.is_empty() {
                format!(" · 利用难度 {}", f.exploit_ease)
            } else {
                String::new()
            };
            let fix_tag = if !f.fixed_version.is_empty() {
                format!(" · 修复版本 {}", f.fixed_version)
            } else {
                String::new()
            };
            let sum = if !f.summary.is_empty() {
                let s: String = f.summary.chars().take(160).collect();
                format!(" — {s}")
            } else {
                String::new()
            };
            evidence.push(format!("[{lvl}] {kev_tag}{cid}{cvss_tag}{ease_tag}{fix_tag}{sum}"));
        }
        report.items.push(DiagItem {
            id,
            layer: RootLayer::Vuln,
            severity: sev,
            title,
            target,
            why,
            fix,
            evidence,
            impact_count: 0,
            action,
        });
    }

    for eol in &vuln.eol_items {
        let sev = if eol.severity.eq_ignore_ascii_case("CRITICAL") {
            Severity::Critical
        } else {
            Severity::Warn
        };
        let lvl_tag = if sev == Severity::Critical { "严重风险" } else { "高危风险" };
        report.items.push(DiagItem {
            id: format!("cfg:eol:{}:{}", eol.container, eol.runtime),
            layer: RootLayer::Vuln,
            severity: sev,
            title: format!(
                "容器 {} 使用已停止维护的 {} {}（EOL · {lvl_tag}）",
                eol.container, eol.runtime, eol.version
            ),
            target: format!("{} · {} {}", eol.container, eol.runtime, eol.version),
            why: eol.note.clone(),
            fix: format!(
                "建议将容器 {} 的镜像（{}）升级至官方仍在安全维护周期内的受支持版本并重建。",
                eol.container, eol.image
            ),
            evidence: vec![format!(
                "容器：{} · 镜像：{} · 检测到运行时：{} {}",
                eol.container, eol.image, eol.runtime, eol.version
            )],
            impact_count: 0,
            action: Some(FixAction::OpenContainer(eol.container.clone())),
        });
    }

    let danger_rank = |item: &DiagItem| -> u8 {
        if item.title.contains("在野利用") {
            5
        } else if item.severity == Severity::Critical || item.title.contains("严重漏洞") || item.title.contains("严重风险") {
            4
        } else if item.title.contains("高危漏洞") || item.title.contains("高危风险") {
            3
        } else if item.severity == Severity::Warn || item.title.contains("中危漏洞") {
            2
        } else {
            1
        }
    };
    report.items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| danger_rank(b).cmp(&danger_rank(a)))
            .then_with(|| a.layer.cmp(&b.layer))
            .then_with(|| a.title.cmp(&b.title))
    });
    report.critical_count = report.items.iter().filter(|i| i.severity == Severity::Critical).count();
    report.warn_count = report.items.iter().filter(|i| i.severity == Severity::Warn).count();
    report.info_count = report.items.iter().filter(|i| i.severity == Severity::Info).count();
}

pub fn evaluate_at(
    mon: Option<&MonSnapshot>,
    snap: &Snapshot,
    apps: &AppsSnapshot,
    web: Option<&WebState>,
    deep: &DeepDiagProbe,
    now_unix: i64,
) -> DiagReport {
    let mut items: Vec<DiagItem> = Vec::new();

    // ---- 1. Host 层：磁盘 / 内存 / CPU ------------------------------------
    if let Some(m) = mon {
        let now = &m.now;
        for d in &now.disks {
            if d.total == 0 {
                continue;
            }
            let pct = (d.used as f64 / d.total as f64) * 100.0;
            if pct >= 90.0 {
                items.push(DiagItem {
                    id: format!("host:disk:{}", d.mount),
                    layer: RootLayer::Host,
                    severity: Severity::Critical,
                    title: format!("磁盘空间即将耗尽：{}", d.mount),
                    target: d.mount.clone(),
                    why: format!("挂载点 {} 已用 {:.1}%（{} / {}），随时可能导致数据库写入失败或容器崩溃。", d.mount, pct, fmt_bytes(d.used), fmt_bytes(d.total)),
                    fix: "立即清理无用 Docker 镜像、旧日志或大文件，必要时扩容磁盘。".to_string(),
                    evidence: vec![format!("设备 {} · 挂载 {} · 已用 {:.1}%", d.dev, d.mount, pct)],
                    impact_count: 0,
                    action: Some(FixAction::OpenStorage),
                });
            } else if pct >= 80.0 {
                items.push(DiagItem {
                    id: format!("host:disk:{}", d.mount),
                    layer: RootLayer::Host,
                    severity: Severity::Warn,
                    title: format!("磁盘使用率偏高：{}", d.mount),
                    target: d.mount.clone(),
                    why: format!("挂载点 {} 已用 {:.1}%（{} / {}），接近高水位阈值（80%）。", d.mount, pct, fmt_bytes(d.used), fmt_bytes(d.total)),
                    fix: "建议前往「存储」或「镜像」清理历史缓存与悬空镜像。".to_string(),
                    evidence: vec![format!("设备 {} · 挂载 {} · 已用 {:.1}%", d.dev, d.mount, pct)],
                    impact_count: 0,
                    action: Some(FixAction::OpenStorage),
                });
            }
        }

        if now.mem_total > 0 {
            let mem_pct = (now.mem_used as f64 / now.mem_total as f64) * 100.0;
            if mem_pct >= 92.0 {
                items.push(DiagItem {
                    id: "host:mem".to_string(),
                    layer: RootLayer::Host,
                    severity: Severity::Critical,
                    title: format!("宿主机内存严重不足（{:.0}%）", mem_pct),
                    target: "内存".to_string(),
                    why: format!("当前已用内存 {} / {}（{:.1}%），极易触发内核 OOM Killer 强杀业务容器。", fmt_bytes(now.mem_used), fmt_bytes(now.mem_total), mem_pct),
                    fix: "检查高内存进程与容器上限，必要时限制非核心服务内存或扩容主机内存。".to_string(),
                    evidence: vec![format!("已用 {} · 总量 {} · Swap 已用 {}", fmt_bytes(now.mem_used), fmt_bytes(now.mem_total), fmt_bytes(now.swap_used))],
                    impact_count: 0,
                    action: Some(FixAction::OpenTopology),
                });
            } else if mem_pct >= 85.0 {
                items.push(DiagItem {
                    id: "host:mem".to_string(),
                    layer: RootLayer::Host,
                    severity: Severity::Warn,
                    title: format!("宿主机内存使用率偏高（{:.0}%）", mem_pct),
                    target: "内存".to_string(),
                    why: format!("当前已用内存 {} / {}（{:.1}%）。", fmt_bytes(now.mem_used), fmt_bytes(now.mem_total), mem_pct),
                    fix: "留意是否有容器内存持续增长，建议为关键应用设置合理内存上限。".to_string(),
                    evidence: vec![format!("已用 {} / {}", fmt_bytes(now.mem_used), fmt_bytes(now.mem_total))],
                    impact_count: 0,
                    action: Some(FixAction::OpenTopology),
                });
            }
        }

        if now.cpu >= 92.0 {
            items.push(DiagItem {
                id: "host:cpu".to_string(),
                layer: RootLayer::Host,
                severity: Severity::Warn,
                title: format!("宿主机 CPU 负载过高（{:.0}%）", now.cpu),
                target: "CPU".to_string(),
                why: format!("当前总 CPU 占用 {:.1}%，Load {:.2} / {:.2} / {:.2}。", now.cpu, now.load[0], now.load[1], now.load[2]),
                fix: "排查是否有失控进程或异常容器持续跑满 CPU。".to_string(),
                evidence: vec![format!("user {:.1}% · sys {:.1}% · iowait {:.1}%", now.cpu_user, now.cpu_sys, now.cpu_wait)],
                impact_count: 0,
                action: Some(FixAction::OpenTopology),
            });
        }

        // Swap 使用率过高
        if now.swap_total >= 128 * 1024 * 1024 {
            let swap_pct = (now.swap_used as f64 / now.swap_total as f64) * 100.0;
            if swap_pct >= 70.0 {
                items.push(DiagItem {
                    id: "host:swap".to_string(),
                    layer: RootLayer::Host,
                    severity: if swap_pct >= 90.0 { Severity::Critical } else { Severity::Warn },
                    title: format!("Swap 交换空间占用偏高（{:.0}%）", swap_pct),
                    target: "Swap".to_string(),
                    why: format!("已用 Swap {} / {}（{:.1}%），表明物理内存曾承受持续压力，服务响应可能明显变慢。", fmt_bytes(now.swap_used), fmt_bytes(now.swap_total), swap_pct),
                    fix: "排查高内存容器或进程，适当扩容内存或收紧容器内存上限。".to_string(),
                    evidence: vec![format!("Swap {} / {} · 物理内存 {} / {}", fmt_bytes(now.swap_used), fmt_bytes(now.swap_total), fmt_bytes(now.mem_used), fmt_bytes(now.mem_total))],
                    impact_count: 0,
                    action: Some(FixAction::OpenTopology),
                });
            }
        }
    }

    // 磁盘 inode 使用率过高（深度探针）
    for ino in &deep.inode_high {
        let sev = if ino.used_pct >= 90 { Severity::Critical } else { Severity::Warn };
        items.push(DiagItem {
            id: format!("host:inode:{}", ino.mount),
            layer: RootLayer::Host,
            severity: sev,
            title: format!("磁盘 inode 即将耗尽：{}（{}%）", ino.mount, ino.used_pct),
            target: ino.mount.clone(),
            why: format!("挂载点 {} inode 已用 {}%（{} / {}）；即使磁盘容量还有剩余，inode 用尽也会导致无法创建任何新文件或容器。", ino.mount, ino.used_pct, ino.used, ino.total),
            fix: "排查并清理大量碎片小文件（如 session、缓存、临时日志目录）。".to_string(),
            evidence: vec![format!("挂载点 {} · inode {} / {} ({}%)", ino.mount, ino.used, ino.total, ino.used_pct)],
            impact_count: 0,
            action: Some(FixAction::OpenStorage),
        });
    }

    // 系统时钟 NTP 未同步（深度探针）
    if deep.ntp_synced == Some(false) {
        items.push(DiagItem {
            id: "host:ntp".to_string(),
            layer: RootLayer::Host,
            severity: Severity::Warn,
            title: "系统时钟未开启 NTP 同步".to_string(),
            target: "系统时钟".to_string(),
            why: "宿主机时间偏差会导致 ACME 证书申请失败、JWT 鉴权异常以及对象存储 S3 备份签名报 RequestTimeTooSkewed。".to_string(),
            fix: "前往「工具箱 → 时间与时区」检查并启用 systemd-timesyncd 或 chrony 同步。".to_string(),
            evidence: vec!["timedatectl NTPSynchronized = no".to_string()],
            impact_count: 0,
            action: Some(FixAction::OpenToolbox),
        });
    }

    // ---- 2. Component 层：OpenResty 网关 & 失败 systemd 单元 --------------
    let mut gateway_down = false;
    if let Some(w) = web {
        if let Some((ref state, ref image)) = w.container {
            let low = state.to_ascii_lowercase();
            let running = low.starts_with("up") || low == "running";
            if !running && !w.sites.is_empty() {
                gateway_down = true;
                let enabled_sites: Vec<String> = w.sites.iter().filter(|s| s.enabled).map(|s| s.title()).collect();
                let impact = enabled_sites.len().max(w.sites.len());
                let mut ev = vec![format!("网关容器 {} · 镜像 {} · 当前状态 {}", w.target.container, image, state)];
                if !enabled_sites.is_empty() {
                    ev.push(format!("受影响站点（{} 个）：{}", enabled_sites.len(), enabled_sites.iter().take(6).cloned().collect::<Vec<_>>().join("、")));
                }
                items.push(DiagItem {
                    id: format!("comp:gateway:{}", w.target.container),
                    layer: RootLayer::Component,
                    severity: Severity::Critical,
                    title: format!("入口网关 {} 已停止运行", w.target.container),
                    target: w.target.container.clone(),
                    why: format!("反向代理容器当前状态为「{}」，已自动归并其下属 {} 个站点的不可达告警。", state, impact),
                    fix: "查看网关容器日志定位配置或端口冲突原因，确认无误后重新启动容器。".to_string(),
                    evidence: ev,
                    impact_count: impact,
                    action: Some(FixAction::OpenContainerLogs(w.target.container.clone())),
                });
            }
        }
    }

    for u in &deep.failed_units {
        let is_core = ["docker", "containerd", "openresty", "nginx", "sshd", "ssh"]
            .iter()
            .any(|k| u.name.to_ascii_lowercase().contains(k));
        items.push(DiagItem {
            id: format!("comp:unit:{}", u.name),
            layer: RootLayer::Component,
            severity: if is_core { Severity::Critical } else { Severity::Warn },
            title: format!("系统服务异常：{}", u.name),
            target: u.name.clone(),
            why: format!("systemd 单元 {} 处于 {} 状态。", u.name, u.sub),
            fix: "前往「服务」页查看该单元的 journalctl 日志并尝试重启。".to_string(),
            evidence: if u.desc.is_empty() { vec![format!("{} ({})", u.name, u.sub)] } else { vec![u.desc.clone()] },
            impact_count: 0,
            action: Some(FixAction::OpenServices),
        });
    }

    // ---- 3. App 层：容器 OOM / 崩溃重启 / Unhealthy / 应用副本缺失 --------
    let deep_by_name: HashMap<&str, &DeepContainerDiag> = deep.containers.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut handled_containers: HashSet<String> = HashSet::new();

    // 3a. 优先按深度探针合并同一容器的多重症状（OOM > 反复重启/异常退出 > Unhealthy）
    for dc in &deep.containers {
        let low_state = dc.state.to_ascii_lowercase();
        let low_health = dc.health.to_ascii_lowercase();
        let is_gateway = web.is_some_and(|w| w.target.container == dc.name);
        if is_gateway && gateway_down {
            handled_containers.insert(dc.name.clone());
            continue;
        }

        if dc.oom_killed {
            handled_containers.insert(dc.name.clone());
            let mut ev = vec![format!("镜像 {} · OOMKilled=true · ExitCode={} · 重启 {} 次", dc.image, dc.exit_code, dc.restarts)];
            if dc.mem_limit > 0 {
                ev.push(format!("当前内存上限：{}", fmt_bytes(dc.mem_limit)));
            }
            items.push(DiagItem {
                id: format!("app:oom:{}", dc.name),
                layer: RootLayer::App,
                severity: Severity::Critical,
                title: format!("容器 {} 发生内存溢出（OOMKilled）", dc.name),
                target: dc.name.clone(),
                why: format!("容器因超出内存限制被内核强杀（ExitCode {}，已重启 {} 次）。", dc.exit_code, dc.restarts),
                fix: "调高该容器/服务的内存上限，或排查应用内存泄漏后重新部署。".to_string(),
                evidence: ev,
                impact_count: 0,
                action: Some(FixAction::OpenContainerLogs(dc.name.clone())),
            });
        } else if low_state == "restarting" || (low_state == "exited" && dc.exit_code != 0) || dc.restarts >= 3 {
            handled_containers.insert(dc.name.clone());
            items.push(DiagItem {
                id: format!("app:crash:{}", dc.name),
                layer: RootLayer::App,
                severity: Severity::Critical,
                title: format!("容器 {} 异常退出或频繁重启", dc.name),
                target: dc.name.clone(),
                why: format!("当前状态 {}，退出码 {}，累计重启 {} 次。", dc.state, dc.exit_code, dc.restarts),
                fix: "优先查看容器崩溃前的尾部日志，排查配置缺失、端口占用或依赖连接失败。".to_string(),
                evidence: vec![format!("镜像 {} · 状态 {} · ExitCode={} · 重启 {} 次", dc.image, dc.status, dc.exit_code, dc.restarts)],
                impact_count: 0,
                action: Some(FixAction::OpenContainerLogs(dc.name.clone())),
            });
        } else if low_health == "unhealthy" {
            handled_containers.insert(dc.name.clone());
            let mut ev = vec![format!("镜像 {} · Health=unhealthy · 状态 {}", dc.image, dc.status)];
            if !dc.health_log.is_empty() {
                ev.push(format!("最近健康检查输出：{}", dc.health_log));
            }
            items.push(DiagItem {
                id: format!("app:unhealthy:{}", dc.name),
                layer: RootLayer::App,
                severity: Severity::Warn,
                title: format!("容器 {} 健康检查不通过（Unhealthy）", dc.name),
                target: dc.name.clone(),
                why: "容器虽在运行，但健康检查探针连续失败，上游流量可能无法正常响应。".to_string(),
                fix: "检查服务监听端口与健康检查路径，查看容器日志确认启动或依赖状态。".to_string(),
                evidence: ev,
                impact_count: 0,
                action: Some(FixAction::OpenContainerLogs(dc.name.clone())),
            });
        }
    }

    // 3b. 即时层兜底：当深度探针尚未加载或未覆盖时，直接从 docker::Snapshot 检测重启中 / Unhealthy / 异常退出
    let mut stopped_idle_cts: Vec<String> = Vec::new();
    for c in &snap.containers {
        if handled_containers.contains(&c.name) {
            continue;
        }
        let is_gateway = web.is_some_and(|w| w.target.container == c.name);
        if is_gateway && gateway_down {
            continue;
        }
        let st_low = c.status.to_ascii_lowercase();
        let state_low = c.state.to_ascii_lowercase();
        if state_low == "restarting" {
            items.push(DiagItem {
                id: format!("app:restarting:{}", c.name),
                layer: RootLayer::App,
                severity: Severity::Critical,
                title: format!("容器 {} 正在循环重启", c.name),
                target: c.name.clone(),
                why: format!("容器状态为「{}」，进程启动后很快退出。", c.status),
                fix: "立即查看容器日志定位启动失败原因。".to_string(),
                evidence: vec![format!("镜像 {} · 状态 {}", c.image, c.status)],
                impact_count: 0,
                action: Some(FixAction::OpenContainerLogs(c.name.clone())),
            });
        } else if st_low.contains("unhealthy") {
            items.push(DiagItem {
                id: format!("app:unhealthy:{}", c.name),
                layer: RootLayer::App,
                severity: Severity::Warn,
                title: format!("容器 {} 健康检查异常", c.name),
                target: c.name.clone(),
                why: format!("容器当前状态为「{}」。", c.status),
                fix: "查看容器日志或检查健康检查命令配置。".to_string(),
                evidence: vec![format!("镜像 {} · 状态 {}", c.image, c.status)],
                impact_count: 0,
                action: Some(FixAction::OpenContainerLogs(c.name.clone())),
            });
        } else if state_low == "exited" {
            let non_zero_exit = st_low.contains("exited (") && !st_low.contains("exited (0)");
            if non_zero_exit {
                items.push(DiagItem {
                    id: format!("app:exited:{}", c.name),
                    layer: RootLayer::App,
                    severity: Severity::Warn,
                    title: format!("容器 {} 异常退出", c.name),
                    target: c.name.clone(),
                    why: format!("容器以非 0 退出码停止（{}）。", c.status),
                    fix: "查看日志确认退出原因；若为临时一次性容器可删除清理。".to_string(),
                    evidence: vec![format!("镜像 {} · 状态 {}", c.image, c.status)],
                    impact_count: 0,
                    action: Some(FixAction::OpenContainerLogs(c.name.clone())),
                });
            } else {
                stopped_idle_cts.push(c.name.clone());
            }
        }
    }

    // 3c. 单机应用副本缺失检查
    for rec in &apps.apps {
        let Some(spec) = &rec.spec else { continue };
        for svc in &spec.services {
            if svc.replicas == 0 {
                continue;
            }
            let prefix = format!("otter-app-{}-{}-", spec.id, svc.name);
            let running = snap
                .containers
                .iter()
                .filter(|c| {
                    c.name.starts_with(&prefix)
                        && c.name[prefix.len()..].chars().all(|ch| ch.is_ascii_digit())
                        && c.state.eq_ignore_ascii_case("running")
                })
                .count() as u32;
            if running < svc.replicas {
                items.push(DiagItem {
                    id: format!("app:replicas:{}:{}", spec.id, svc.name),
                    layer: RootLayer::App,
                    severity: if running == 0 { Severity::Critical } else { Severity::Warn },
                    title: format!("应用 {}/{} 副本数不足（{}/{}）", spec.name, svc.name, running, svc.replicas),
                    target: format!("{}/{}", spec.id, svc.name),
                    why: format!("声明副本数为 {}，当前仅运行 {} 个副本。", svc.replicas, running),
                    fix: "前往「应用」详情检查容器日志并重新应用部署以补齐副本。".to_string(),
                    evidence: vec![format!("镜像 {} · 期望 {} 副本 · 实测 {} 运行中", svc.image, svc.replicas, running)],
                    impact_count: 0,
                    action: Some(FixAction::OpenApp(spec.id.clone())),
                });
            }
        }
    }

    // 3d. 容器单个日志文件膨胀（深度探针）
    for lg in &deep.large_logs {
        let sev = if lg.size_bytes >= 1024 * 1024 * 1024 {
            Severity::Critical
        } else if lg.size_bytes >= 512 * 1024 * 1024 {
            Severity::Warn
        } else {
            Severity::Info
        };
        items.push(DiagItem {
            id: format!("app:logsize:{}", lg.name),
            layer: RootLayer::App,
            severity: sev,
            title: format!("容器 {} 日志文件已达 {}", lg.name, fmt_bytes(lg.size_bytes)),
            target: lg.name.clone(),
            why: "Docker 默认 json-file 日志不限制体积，持续写入容易将系统盘彻底占满。".to_string(),
            fix: "前往 Docker「配置」页为 daemon.json 开启 log-opts（如 max-size: 50m、max-file: 3）并清理旧日志。".to_string(),
            evidence: vec![format!("{} · {}", lg.path, fmt_bytes(lg.size_bytes))],
            impact_count: 0,
            action: Some(FixAction::OpenConfig),
        });
    }

    // ---- 4. Config / 安全层：Docker 2375、防火墙、SSH、高危端口、502 断链、TLS 证书与权限 ----
    // 4.0 Docker 2375 未加密远程端口暴露（极高危）
    if deep.docker_2375_exposed {
        items.push(DiagItem {
            id: "cfg:docker_2375".to_string(),
            layer: RootLayer::Config,
            severity: Severity::Critical,
            title: "Docker 2375 未加密远程管理端口已暴露".to_string(),
            target: "dockerd :2375".to_string(),
            why: "检测到宿主机在非回环地址监听 2375 端口，公网攻击者可无需认证直接控制 Docker 并获取宿主机 root 权限（极易中挖矿木马）。".to_string(),
            fix: "立即移除 dockerd 的 tcp://0.0.0.0:2375 监听并在「防火墙」封禁 2375 端口。".to_string(),
            evidence: vec!["/proc/net/tcp{,6} 检测到非回环 LISTEN :2375".to_string()],
            impact_count: 0,
            action: Some(FixAction::OpenFirewall),
        });
    }
    // 4a. 即时层即可检测：数据库/缓存容器高危端口直接绑定 0.0.0.0 / ::（Docker 会绕过 ufw/firewalld）
    let mut exposed_db_ports: Vec<String> = Vec::new();
    for c in &snap.containers {
        if !c.running() {
            continue;
        }
        for p in &c.publish {
            if !p.wildcard() {
                continue;
            }
            let cport: u16 = p.container.parse().unwrap_or(0);
            let hport: u16 = p.host.parse().unwrap_or(0);
            let sensitive = matches!(cport, 3306 | 5432 | 6379 | 27017 | 9200 | 9300 | 11211 | 2375)
                || matches!(hport, 3306 | 5432 | 6379 | 27017 | 9200 | 9300 | 11211 | 2375);
            if sensitive {
                exposed_db_ports.push(format!("{} ({}:{} → {})", c.name, p.ip, p.host, p.container));
            }
        }
    }
    if !exposed_db_ports.is_empty() {
        items.push(DiagItem {
            id: "cfg:exposed_ports".to_string(),
            layer: RootLayer::Config,
            severity: Severity::Warn,
            title: format!("{} 个数据库/内部服务端口绑定在公网地址", exposed_db_ports.len()),
            target: "公网暴露端口".to_string(),
            why: "Docker 映射在 0.0.0.0 / :: 的端口默认会绕过 ufw/firewalld 入站规则，直接暴露在公网风险中。".to_string(),
            fix: "建议改为仅绑定 127.0.0.1，或在「防火墙」页面启用 Docker 暴露端口限制。".to_string(),
            evidence: exposed_db_ports.iter().take(8).cloned().collect(),
            impact_count: 0,
            action: Some(FixAction::OpenFirewall),
        });
    }

    // 4b. 防火墙状态检测（深度探针）
    if deep.firewall.checked && !deep.firewall.active {
        let severe = !exposed_db_ports.is_empty() || deep.ssh_brute.failed_24h >= 50;
        let inst_txt = if deep.firewall.installed.is_empty() {
            "未检测到已安装的防火墙后端".to_string()
        } else {
            format!("已安装但未启用：{}", deep.firewall.installed.join("、"))
        };
        items.push(DiagItem {
            id: "cfg:firewall_off".to_string(),
            layer: RootLayer::Config,
            severity: if severe { Severity::Critical } else { Severity::Warn },
            title: "宿主机防火墙未启用".to_string(),
            target: "防火墙".to_string(),
            why: format!("ufw、firewalld、nftables 与 iptables 均未处于拦截生效状态（{inst_txt}），所有监听端口直接暴露。"),
            fix: "前往「防火墙」页面先放行 SSH 与业务端口，再启用防火墙保护。".to_string(),
            evidence: vec![inst_txt],
            impact_count: 0,
            action: Some(FixAction::OpenFirewall),
        });
    }

    // 4c. SSH 24h 暴力破解统计（深度探针）
    if deep.ssh_brute.failed_24h >= 10 {
        let cnt = deep.ssh_brute.failed_24h;
        let uniq = deep.ssh_brute.unique_ips;
        let sev = if cnt >= 500 {
            Severity::Critical
        } else if cnt >= 50 {
            Severity::Warn
        } else {
            Severity::Info
        };
        let mut why = format!("最近 24 小时共记录 {cnt} 次 SSH 登录认证失败，来自 {uniq} 个不同来源 IP。");
        if deep.ssh_brute.password_auth == Some(true) {
            why.push_str(" 且当前 sshd 仍允许密码登录（PasswordAuthentication yes），风险较高。");
        }
        let fix = if deep.ssh_brute.password_auth == Some(true) {
            "强烈建议改用 SSH 密钥并关闭密码登录（PasswordAuthentication no），同时在「防火墙」限制 22 端口来源 IP。".to_string()
        } else {
            "建议在「防火墙」限制 SSH 端口访问来源 IP，或更换非默认端口减少扫描噪音。".to_string()
        };
        let mut ev: Vec<String> = deep
            .ssh_brute
            .top_ips
            .iter()
            .map(|(ip, n)| format!("{ip} — {n} 次失败"))
            .collect();
        if let Some(pw) = deep.ssh_brute.password_auth {
            ev.push(format!("sshd PasswordAuthentication = {}", if pw { "yes" } else { "no" }));
        }
        items.push(DiagItem {
            id: "cfg:ssh_brute".to_string(),
            layer: RootLayer::Config,
            severity: sev,
            title: format!("最近 24 小时 SSH 遭受 {cnt} 次爆破尝试"),
            target: "sshd".to_string(),
            why,
            fix,
            evidence: ev,
            impact_count: 0,
            action: Some(FixAction::OpenFirewall),
        });
    }

    // 4c2. SSH 弱配置：允许 root 密码登录
    if deep.ssh_brute.permit_root_login.as_deref() == Some("yes") && deep.ssh_brute.password_auth != Some(false) {
        items.push(DiagItem {
            id: "cfg:ssh_root_pw".to_string(),
            layer: RootLayer::Config,
            severity: Severity::Warn,
            title: "SSH 允许 root 使用密码直接登录".to_string(),
            target: "sshd_config".to_string(),
            why: "sshd 同时开启了 PermitRootLogin yes 与密码认证，面对公网字典爆破时存在较高被撞库风险。".to_string(),
            fix: "建议配置好 SSH 密钥登录测试无误后，将 sshd_config 改为 PermitRootLogin prohibit-password 并关闭 PasswordAuthentication。".to_string(),
            evidence: vec!["PermitRootLogin = yes · PasswordAuthentication = yes".to_string()],
            impact_count: 0,
            action: Some(FixAction::OpenFirewall),
        });
    }

    // 4c3. SSH 异常登录审计（近 7 天成功登录：公网密码登录成功 + 非常用公网网段成功登录）
    if !deep.ssh_brute.accepted_ips.is_empty() {
        let cur_ip = deep.ssh_brute.current_client_ip.as_deref();
        let format_recent = |filter_pw: bool| -> Vec<String> {
            deep.ssh_brute
                .recent_logins
                .iter()
                .filter(|r| !filter_pw || r.method.contains("password") || r.method.contains("keyboard-interactive"))
                .take(5)
                .map(|r| {
                    if r.time.is_empty() {
                        format!("{}@{} · {}", r.user, r.ip, r.method)
                    } else {
                        format!("{} · {}@{} · {}", r.time, r.user, r.ip, r.method)
                    }
                })
                .collect()
        };

        // 1) 公网密码方式登录成功（尤其是 root）
        let pw_public: Vec<&SshAcceptedIp> = deep
            .ssh_brute
            .accepted_ips
            .iter()
            .filter(|a| a.has_password && is_public_ip(&a.ip))
            .collect();
        if !pw_public.is_empty() {
            let root_pw = pw_public.iter().any(|a| a.users.split(',').any(|u| u == "root"));
            let mut ev: Vec<String> = pw_public
                .iter()
                .take(5)
                .map(|a| format!("{}（{}，密码登录 {} 次）", a.ip, if a.users.is_empty() { "unknown" } else { &a.users }, a.count))
                .collect();
            for line in format_recent(true).into_iter().take(3) {
                ev.push(line);
            }
            items.push(DiagItem {
                id: "cfg:ssh_pw_login".to_string(),
                layer: RootLayer::Config,
                severity: if root_pw { Severity::Critical } else { Severity::Warn },
                title: if root_pw {
                    "近 7 天存在 root 公网密码 SSH 登录成功".to_string()
                } else {
                    "近 7 天存在公网密码方式 SSH 登录成功".to_string()
                },
                target: "SSH 登录审计".to_string(),
                why: format!(
                    "共有 {} 个公网来源 IP 通过密码认证成功登录 SSH，请核实是否为本人操作，并警惕弱口令或凭据泄露。",
                    pw_public.len()
                ),
                fix: "建议改为 SSH 密钥登录并关闭 PasswordAuthentication，同时核对 ~/.ssh/authorized_keys 与登录明细。".to_string(),
                evidence: ev,
                impact_count: 0,
                action: Some(FixAction::OpenFirewall),
            });
        }

        // 2) 非常用公网网段成功登录（自动放行内网/回环/Tailscale 以及与当前会话同 /24 或 /64 网段）
        let mut unfamiliar: Vec<&SshAcceptedIp> = Vec::new();
        let mut distinct_prefixes: Vec<String> = Vec::new();
        for a in &deep.ssh_brute.accepted_ips {
            if !is_public_ip(&a.ip) {
                continue;
            }
            let pfx = ip_net_prefix(&a.ip);
            if !distinct_prefixes.contains(&pfx) {
                distinct_prefixes.push(pfx);
            }
            if let Some(cur) = cur_ip {
                if !same_ip_prefix(&a.ip, cur) {
                    unfamiliar.push(a);
                }
            }
        }
        let trigger_unfamiliar = if cur_ip.is_some() { !unfamiliar.is_empty() } else { distinct_prefixes.len() >= 3 };
        if trigger_unfamiliar {
            let mut ev = Vec::new();
            if let Some(cur) = cur_ip {
                ev.push(format!("当前连接 IP：{cur}"));
            }
            for a in unfamiliar.iter().take(4) {
                ev.push(format!("非常用来源 {}（{} · {} 次）", a.ip, if a.users.is_empty() { "unknown" } else { &a.users }, a.count));
            }
            for line in format_recent(false).into_iter().take(5) {
                ev.push(line);
            }
            let title = if !unfamiliar.is_empty() {
                format!("检测到 {} 个非常用公网 IP 的 SSH 成功登录", unfamiliar.len())
            } else {
                format!("近 7 天共有 {} 个不同公网网段成功登录 SSH", distinct_prefixes.len())
            };
            items.push(DiagItem {
                id: "cfg:ssh_unfamiliar_login".to_string(),
                layer: RootLayer::Config,
                severity: Severity::Warn,
                title,
                target: "SSH 登录审计".to_string(),
                why: "近 7 天内存在非当前常用网段的公网 IP 成功登录 SSH（已自动排除同 /24 网段与内网地址），请核实是否为本人切换网络或设备。".to_string(),
                fix: "如发现非本人来源 IP，请立即排查 ~/.ssh/authorized_keys、修改密码，并在「防火墙」限制 22 端口来源。".to_string(),
                evidence: ev,
                impact_count: 0,
                action: Some(FixAction::OpenFirewall),
            });
        }
    }

    // 4c3. 反代站点后端不可达（必 502，网关自身停止时自动归并不重复报）
    if !gateway_down {
        if let Some(w) = web {
            let mut broken_sites: Vec<String> = Vec::new();
            for s in &w.sites {
                if !s.enabled {
                    continue;
                }
                let Some(spec) = &s.spec else { continue };
                if let crate::web::SiteKind::Proxy { locations, .. } = &spec.kind {
                    for loc in locations {
                        if let crate::web::Backend::Url(url) = &loc.backend {
                            if let Some(reason) = detect_dead_proxy_backend(url, snap) {
                                broken_sites.push(format!("{} ({}) → {}", s.title(), loc.path, reason));
                                break;
                            }
                        }
                    }
                }
            }
            if !broken_sites.is_empty() {
                items.push(DiagItem {
                    id: "cfg:proxy_502".to_string(),
                    layer: RootLayer::Config,
                    severity: Severity::Warn,
                    title: format!("{} 个反向代理站点后端容器已停止（可能 502）", broken_sites.len()),
                    target: "OpenResty 站点".to_string(),
                    why: "站点配置仍处于启用状态，但其转发目标对应的后端容器当前未运行，外部访问将返回 502 Bad Gateway。".to_string(),
                    fix: "前往「网站」检查反代目标，或重新启动对应的后端服务容器。".to_string(),
                    evidence: broken_sites.into_iter().take(8).collect(),
                    impact_count: 0,
                    action: Some(FixAction::OpenWebsites),
                });
            }
        }
    }

    // 4d. TLS 证书到期 & 敏感目录权限
    if let Some(w) = web {
        for cert in &w.certs {
            let Some(days) = cert.days_left(now_unix) else { continue };
            if days <= 0 {
                items.push(DiagItem {
                    id: format!("cfg:cert:{}", cert.name),
                    layer: RootLayer::Config,
                    severity: Severity::Critical,
                    title: format!("HTTPS 证书已过期：{}", cert.name),
                    target: cert.name.clone(),
                    why: format!("证书已过期 {} 天，浏览器访问对应域名将报安全错误。", days.unsigned_abs()),
                    fix: "立即前往「网站 → 证书」手动续期或重新签发证书，并检查续期日志。".to_string(),
                    evidence: vec![format!("域名：{} · 颁发机构：{}", cert.domains.join(", "), cert.issuer)],
                    impact_count: 0,
                    action: Some(FixAction::OpenWebsites),
                });
            } else if days <= 14 {
                items.push(DiagItem {
                    id: format!("cfg:cert:{}", cert.name),
                    layer: RootLayer::Config,
                    severity: Severity::Warn,
                    title: format!("HTTPS 证书即将到期（剩余 {} 天）：{}", days, cert.name),
                    target: cert.name.clone(),
                    why: format!("证书将在 {} 天内过期，自动续期可能尚未生效或失败。", days),
                    fix: "前往「网站 → 证书」确认自动续期计划与 DNS/HTTP 验证状态。".to_string(),
                    evidence: vec![format!("域名：{} · 颁发机构：{}", cert.domains.join(", "), cert.issuer)],
                    impact_count: 0,
                    action: Some(FixAction::OpenWebsites),
                });
            }
        }

        // 合并网站权限检查与深度探针权限检查
        let mut perm_all: Vec<String> = w.health.clone();
        for p in &deep.perm_issues {
            if !perm_all.iter().any(|x| x == p) {
                perm_all.push(p.clone());
            }
        }
        if !perm_all.is_empty() {
            items.push(DiagItem {
                id: "cfg:perms".to_string(),
                layer: RootLayer::Config,
                severity: Severity::Warn,
                title: format!("{} 处配置或凭据目录权限过宽", perm_all.len()),
                target: "/opt/otter".to_string(),
                why: "部分账号索引或配置文件对其他系统用户可读，存在凭据泄露风险。".to_string(),
                fix: "前往「网站」页面执行权限修复，或收紧目录为 0750 / 配置文件为 0640。".to_string(),
                evidence: perm_all.into_iter().take(8).collect(),
                impact_count: 0,
                action: Some(FixAction::OpenWebsites),
            });
        }
    } else if !deep.perm_issues.is_empty() {
        items.push(DiagItem {
            id: "cfg:perms".to_string(),
            layer: RootLayer::Config,
            severity: Severity::Warn,
            title: format!("{} 处配置或凭据目录权限过宽", deep.perm_issues.len()),
            target: "/opt/otter".to_string(),
            why: "部分账号索引或配置文件对其他系统用户可读。".to_string(),
            fix: "收紧目录权限为 0750、配置文件权限为 0640。".to_string(),
            evidence: deep.perm_issues.iter().take(8).cloned().collect(),
            impact_count: 0,
            action: Some(FixAction::OpenWebsites),
        });
    }

    // ---- 5. Upstream 层：后台任务/续期/更新日志报错 -----------------------
    if !deep.log_errors.is_empty() {
        let mut by_src: HashMap<&str, Vec<String>> = HashMap::new();
        for e in &deep.log_errors {
            by_src.entry(e.source.as_str()).or_default().push(crate::logs::redact(&e.line));
        }
        for (src, lines) in by_src {
            let (title, action) = match src {
                "renew.log" => ("证书自动续期最近出现报错", FixAction::OpenWebsites),
                "update.log" => ("容器镜像自动更新最近出现报错", FixAction::OpenImages),
                _ => ("后台计划任务最近出现报错", FixAction::OpenServices),
            };
            items.push(DiagItem {
                id: format!("up:log:{src}"),
                layer: RootLayer::Upstream,
                severity: Severity::Warn,
                title: format!("{title}（{} 条）", lines.len()),
                target: src.to_string(),
                why: format!("在 {} 末尾检测到最近错误记录。", src),
                fix: "核对网络连通性、远端凭据或任务配置后重试。".to_string(),
                evidence: lines,
                impact_count: 0,
                action: Some(action),
            });
        }
    }

    // 5b. 运行中数据库长期未备份（MySQL / MariaDB / PostgreSQL，跳过 Redis）
    if deep.loaded {
        let mut stale_dbs: Vec<String> = Vec::new();
        for inst in crate::dbinst::detect(&snap.containers) {
            if matches!(inst.kind, crate::dbinst::DbKind::Redis) || !inst.container.running() {
                continue;
            }
            match deep.db_backups.get(&inst.container.name) {
                None => stale_dbs.push(format!("{}（从未备份）", inst.container.name)),
                Some(&last_ts) => {
                    let age_days = now_unix.saturating_sub(last_ts as i64) / 86_400;
                    if age_days >= 7 {
                        stale_dbs.push(format!("{}（已 {} 天未备份）", inst.container.name, age_days));
                    }
                }
            }
        }
        if !stale_dbs.is_empty() {
            items.push(DiagItem {
                id: "up:db_backup".to_string(),
                layer: RootLayer::Upstream,
                severity: Severity::Warn,
                title: format!("{} 个运行中数据库超过 7 天无备份", stale_dbs.len()),
                target: "数据库备份".to_string(),
                why: "未在 /opt/otter/databases/backups/ 找到近 7 天内的有效备份文件，误删或故障时存在数据丢失风险。".to_string(),
                fix: "前往「数据库」页执行一次手动备份，并配置定时自动备份（可选同步至对象存储）。".to_string(),
                evidence: stale_dbs,
                impact_count: 0,
                action: Some(FixAction::OpenDatabase),
            });
        }
    }

    // ---- 6. Notice 层：可清理提示（悬空镜像、长期停止容器、可用镜像更新） --
    if !deep.updatable_containers.is_empty() {
        items.push(DiagItem {
            id: "notice:updates".to_string(),
            layer: RootLayer::Notice,
            severity: Severity::Info,
            title: format!("有 {} 个容器镜像存在可用新版本", deep.updatable_containers.len()),
            target: "镜像更新".to_string(),
            why: "根据最近一次远端镜像摘要缓存（check-cache.json），以下容器已有新版本镜像发布。".to_string(),
            fix: "前往「容器」页确认变更说明后按需升级。".to_string(),
            evidence: deep.updatable_containers.iter().take(10).cloned().collect(),
            impact_count: 0,
            action: Some(FixAction::OpenContainers),
        });
    }
    let unused_imgs: Vec<&docker::Image> = snap
        .images
        .iter()
        .filter(|img| !snap.containers.iter().any(|c| img.matches(&c.image)))
        .collect();
    let unused_bytes: u64 = unused_imgs.iter().map(|i| i.size_bytes).sum();
    if unused_imgs.len() >= 3 && unused_bytes >= 256 * 1024 * 1024 {
        items.push(DiagItem {
            id: "notice:images".to_string(),
            layer: RootLayer::Notice,
            severity: Severity::Info,
            title: format!("有 {} 个未使用镜像可释放约 {}", unused_imgs.len(), fmt_bytes(unused_bytes)),
            target: "Docker 镜像".to_string(),
            why: "镜像升级或测试残留会持续占用系统磁盘空间。".to_string(),
            fix: "前往「镜像」页按需一键清理未使用镜像。".to_string(),
            evidence: unused_imgs
                .iter()
                .take(6)
                .map(|i| format!("{}:{} ({})", i.repo, i.tag, fmt_bytes(i.size_bytes)))
                .collect(),
            impact_count: 0,
            action: Some(FixAction::OpenImages),
        });
    }

    if stopped_idle_cts.len() >= 3 {
        items.push(DiagItem {
            id: "notice:stopped_cts".to_string(),
            layer: RootLayer::Notice,
            severity: Severity::Info,
            title: format!("有 {} 个长期停止的容器", stopped_idle_cts.len()),
            target: "容器".to_string(),
            why: "不再使用的停止容器会干扰排查并占用元数据与可写层空间。".to_string(),
            fix: "核对后可前往「容器」页移除不再需要的容器。".to_string(),
            evidence: stopped_idle_cts.iter().take(8).cloned().collect(),
            impact_count: 0,
            action: stopped_idle_cts.first().cloned().map(FixAction::OpenContainer),
        });
    }

    let _ = deep_by_name;

    // 按 (RootLayer, Severity, title) 确定性排序
    items.sort_by(|a, b| a.layer.cmp(&b.layer).then(a.severity.cmp(&b.severity)).then(a.title.cmp(&b.title)));

    let critical_count = items.iter().filter(|i| i.severity == Severity::Critical).count();
    let warn_count = items.iter().filter(|i| i.severity == Severity::Warn).count();
    let info_count = items.iter().filter(|i| i.severity == Severity::Info).count();

    DiagReport {
        items,
        critical_count,
        warn_count,
        info_count,
        deep_loaded: deep.loaded,
        deep_ts_ms: deep.ts_ms,
    }
}

/// 生成严格脱敏的整机巡检 Markdown（适合直接贴给 AI 或团队排障）。
pub fn format_server_markdown(host_label: &str, report: &DiagReport, mon: Option<&MonSnapshot>, snap: &Snapshot) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Otter 服务器诊断报告：{host_label}\n\n"));
    out.push_str(&format!("- 摘要：{}\n", report.summary_line()));
    if let Some(m) = mon {
        let now = &m.now;
        out.push_str(&format!(
            "- 宿主机：{} ({}) · CPU {:.1}% · 内存 {} / {} · Load {:.2}/{:.2}/{:.2}\n",
            now.host.os,
            now.host.arch,
            now.cpu,
            fmt_bytes(now.mem_used),
            fmt_bytes(now.mem_total),
            now.load[0],
            now.load[1],
            now.load[2],
        ));
    }
    let running = snap.containers.iter().filter(|c| c.state.eq_ignore_ascii_case("running")).count();
    out.push_str(&format!("- 容器：{running}/{} 运行中 · 镜像 {} 个\n\n", snap.containers.len(), snap.images.len()));

    if report.items.is_empty() {
        out.push_str("当前未检测到异常项。\n");
        return out;
    }

    for layer in RootLayer::ALL {
        let group: Vec<&DiagItem> = report.items.iter().filter(|i| i.layer == layer).collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(&format!("## {}（{}）\n\n", layer.label(), group.len()));
        for item in group {
            out.push_str(&format!("### [{}] {}\n", item.severity.label(), item.title));
            out.push_str(&format!("- 原因：{}\n", crate::logs::redact(&item.why)));
            out.push_str(&format!("- 建议：{}\n", item.fix));
            if item.impact_count > 0 {
                out.push_str(&format!("- 影响面：已归并 {} 项下属告警\n", item.impact_count));
            }
            if !item.evidence.is_empty() {
                out.push_str("- 证据：\n");
                for ev in &item.evidence {
                    out.push_str(&format!("  - `{}`\n", crate::logs::redact(ev)));
                }
            }
            out.push('\n');
        }
    }
    out
}

/// 生成严格脱敏的单服务诊断包 Markdown（环境变量全部显示为 `KEY=(hidden)`，日志经过脱敏并截取末尾 50 行）。
pub fn format_service_markdown(
    host_label: &str,
    service_name: &str,
    image: &str,
    replicas_text: &str,
    items: &[&DiagItem],
    env_keys: &[String],
    log_tail: &str,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Otter 服务诊断包：{service_name}\n\n"));
    out.push_str(&format!("- 服务器：{host_label}\n"));
    out.push_str(&format!("- 镜像：`{image}`\n"));
    out.push_str(&format!("- 副本：{replicas_text}\n\n"));

    out.push_str("## 诊断结论\n\n");
    if items.is_empty() {
        out.push_str("- 当前未检测到该服务的明确异常。\n\n");
    } else {
        for item in items {
            out.push_str(&format!("- **[{}] {}**：{}\n", item.severity.label(), item.title, crate::logs::redact(&item.why)));
            out.push_str(&format!("  - 建议：{}\n", item.fix));
            for ev in &item.evidence {
                out.push_str(&format!("  - 证据：`{}`\n", crate::logs::redact(ev)));
            }
        }
        out.push('\n');
    }

    out.push_str("## 脱敏环境变量（仅键名）\n\n");
    if env_keys.is_empty() {
        out.push_str("（无环境变量记录）\n\n");
    } else {
        for k in env_keys {
            let key = k.split_once('=').map(|(a, _)| a).unwrap_or(k).trim();
            if !key.is_empty() {
                out.push_str(&format!("- `{key}=(hidden)`\n"));
            }
        }
        out.push('\n');
    }

    let trimmed_log = log_tail.trim();
    if !trimmed_log.is_empty() {
        out.push_str("## 最近日志（最多 50 行，已脱敏）\n\n```text\n");
        let lines: Vec<&str> = trimmed_log.lines().collect();
        let start = lines.len().saturating_sub(50);
        for line in &lines[start..] {
            out.push_str(&crate::logs::redact(line));
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out
}

fn detect_dead_proxy_backend(url: &str, snap: &Snapshot) -> Option<String> {
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let (host, port_str) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.trim_matches(|c| c == '[' || c == ']'), Some(p)),
        None => (host_port.trim_matches(|c| c == '[' || c == ']'), None),
    };
    let port: Option<u16> = port_str.and_then(|p| p.parse().ok());

    // 1. 指向本机 127.0.0.1 / localhost / host.docker.internal 端口：检查是否明确映射到某个已停止容器
    if matches!(host, "127.0.0.1" | "localhost" | "::1" | "host.docker.internal") {
        let p = port?;
        let has_running = snap.containers.iter().any(|c| {
            c.running() && c.publish.iter().any(|pubp| pubp.host.parse::<u16>().ok() == Some(p))
        });
        if has_running {
            return None;
        }
        if let Some(stopped) = snap.containers.iter().find(|c| {
            !c.running() && c.publish.iter().any(|pubp| pubp.host.parse::<u16>().ok() == Some(p))
        }) {
            return Some(format!("容器 {}（端口 :{p}）已停止", stopped.name));
        }
        return None;
    }

    // 2. 指向单机应用别名 `otter-app-<id>-<svc>` 或明确容器名
    let prefix = format!("{host}-");
    let matching: Vec<&docker::Container> = snap
        .containers
        .iter()
        .filter(|c| c.name == host || (host.starts_with("otter-app-") && c.name.starts_with(&prefix)))
        .collect();
    if !matching.is_empty() && !matching.iter().any(|c| c.running()) {
        return Some(format!("容器 {host} 未运行"));
    }
    None
}

fn is_public_ip(s: &str) -> bool {
    let Ok(ip) = s.trim().parse::<std::net::IpAddr>() else {
        return false;
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_multicast()
                && !v4.is_unspecified()
                && !is_cgnat
        }
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_ll = (seg0 & 0xffc0) == 0xfe80;
            !v6.is_loopback() && !v6.is_unspecified() && !v6.is_multicast() && !is_ula && !is_ll
        }
    }
}

fn ip_net_prefix(s: &str) -> String {
    match s.trim().parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            let o = v4.octets();
            format!("{}.{}.{}", o[0], o[1], o[2])
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            let seg = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}", seg[0], seg[1], seg[2], seg[3])
        }
        Err(_) => s.trim().to_string(),
    }
}

fn same_ip_prefix(a: &str, b: &str) -> bool {
    ip_net_prefix(a) == ip_net_prefix(b)
}

fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.1} KB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{DiskUse, Metrics};
    use crate::web::{CertEntry, SiteEntry, Target};

    #[test]
    fn layers_sort_and_gateway_incident_aggregates_sites() {
        let mut mon = MonSnapshot::default();
        mon.now = Metrics {
            cpu: 40.0,
            mem_total: 8 * 1024 * 1024 * 1024,
            mem_used: 7_600_000_000, // ~88% -> Warn
            disks: vec![DiskUse { mount: "/".into(), dev: "/dev/vda1".into(), total: 100, used: 95 }],
            ..Default::default()
        };

        let web = WebState {
            target: Target::own(),
            container: Some(("Exited (1) 2m ago".into(), "openresty:alpine".into())),
            sites: vec![
                SiteEntry { file: "a.conf".into(), enabled: true, spec: None, modified: false, from_conf: false, lost: vec![], text: String::new(), sha256: None },
                SiteEntry { file: "b.conf".into(), enabled: true, spec: None, modified: false, from_conf: false, lost: vec![], text: String::new(), sha256: None },
            ],
            certs: vec![CertEntry { name: "expired".into(), not_after: Some(1_000), domains: vec!["a.example.com".into()], ..Default::default() }],
            ..Default::default()
        };

        let deep = DeepDiagProbe {
            loaded: true,
            ts_ms: 1_700_000_000_000,
            containers: vec![DeepContainerDiag {
                name: "api".into(),
                image: "demo/api:1".into(),
                state: "exited".into(),
                status: "Exited (137)".into(),
                restarts: 5,
                oom_killed: true,
                exit_code: 137,
                health: "unhealthy".into(),
                mem_limit: 512 * 1024 * 1024,
                env_keys: vec!["DB_PASS".into()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let report = evaluate_at(Some(&mon), &Snapshot::default(), &AppsSnapshot::default(), Some(&web), &deep, 86_400 * 5);
        assert!(report.critical_count >= 4);
        // 排序：Host -> Component -> App -> Config
        let layers: Vec<RootLayer> = report.items.iter().map(|i| i.layer).collect();
        assert_eq!(layers[0], RootLayer::Host);
        assert!(layers.windows(2).all(|w| w[0] <= w[1]));

        // 网关停止归并了 2 个站点
        let gw = report.items.iter().find(|i| i.id.starts_with("comp:gateway:")).unwrap();
        assert_eq!(gw.impact_count, 2);

        // api 同时 OOM + Exited + Unhealthy + Restarts，只生成 1 条主因（OOM）
        let api_items: Vec<&DiagItem> = report.items.iter().filter(|i| i.target == "api").collect();
        assert_eq!(api_items.len(), 1);
        assert!(api_items[0].id.starts_with("app:oom:"));
    }

    #[test]
    fn service_markdown_never_leaks_env_values() {
        let md = format_service_markdown(
            "prod-1",
            "api",
            "demo/api:1",
            "1/1",
            &[],
            &["DATABASE_URL=postgres://admin:supersecret@db/app".into(), "JWT_SECRET".into()],
            "line1\npassword=my_raw_secret\n",
        );
        assert!(md.contains("`DATABASE_URL=(hidden)`"));
        assert!(md.contains("`JWT_SECRET=(hidden)`"));
        assert!(!md.contains("supersecret"));
        assert!(!md.contains("my_raw_secret"));
    }

    #[test]
    fn parse_deep_probe_json_roundtrip() {
        let raw = r#"{"ts_ms":1730000000000,"elapsed_us":900,"containers":[{"name":"web","image":"nginx","state":"running","status":"Up","restarts":0,"oom_killed":false,"exit_code":0,"health":"healthy","health_log":"","mem_limit":0,"env_keys":["PORT"]}],"failed_units":[{"name":"foo.service","sub":"failed","desc":"boom"}],"log_errors":[{"source":"renew.log","line":"ERR failed"}],"perm_issues":["/opt/otter/secrets"],"ssh_brute":{"failed_24h":128,"unique_ips":6,"top_ips":[["203.0.113.5",90]],"password_auth":true},"firewall":{"checked":true,"active":false,"backends":[],"installed":["ufw"]}}"#;
        let p = parse_deep_probe(raw).unwrap();
        assert!(p.loaded);
        assert_eq!(p.containers.len(), 1);
        assert_eq!(p.failed_units.len(), 1);
        assert_eq!(p.log_errors.len(), 1);
        assert_eq!(p.perm_issues, vec!["/opt/otter/secrets"]);
        assert_eq!(p.ssh_brute.failed_24h, 128);
        assert_eq!(p.ssh_brute.password_auth, Some(true));
        assert!(p.firewall.checked && !p.firewall.active);

        let report = evaluate_at(None, &Snapshot::default(), &AppsSnapshot::default(), None, &p, 1_700_000_000);
        assert!(report.items.iter().any(|i| i.id == "cfg:firewall_off" && i.severity == Severity::Critical));
        assert!(report.items.iter().any(|i| i.id == "cfg:ssh_brute" && i.severity == Severity::Warn));
    }

    #[test]
    fn ssh_login_audit_flags_unfamiliar_public_ip_and_root_password_while_allowing_same_slash24() {
        let raw = r#"{"ts_ms":1730000000000,"elapsed_us":500,"containers":[],"failed_units":[],"log_errors":[],"perm_issues":[],"ssh_brute":{"failed_24h":0,"unique_ips":0,"top_ips":[],"current_client_ip":"198.51.100.12","accepted_7d":5,"accepted_ips":[["198.51.100.88",3,false,"root"],["10.0.0.5",1,true,"root"],["203.0.113.77",1,true,"root"]],"recent_logins":[["Dec 11 10:00:01","root","203.0.113.77","password"],["Dec 11 09:00:00","root","198.51.100.88","publickey"]]},"firewall":{"checked":true,"active":true,"backends":["ufw"],"installed":["ufw"]}}"#;
        let p = parse_deep_probe(raw).unwrap();
        let report = evaluate_at(None, &Snapshot::default(), &AppsSnapshot::default(), None, &p, 1_700_000_000);
        assert!(report.items.iter().any(|i| i.id == "cfg:ssh_pw_login" && i.severity == Severity::Critical));
        let unf = report.items.iter().find(|i| i.id == "cfg:ssh_unfamiliar_login").expect("unfamiliar ip item");
        // 同 /24 (198.51.100.88) 与内网 (10.0.0.5) 均已排除，只报 203.0.113.77 这 1 个
        assert!(unf.title.contains("1 个非常用公网 IP"));
    }
}

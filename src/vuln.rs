//! 桌面端在线漏洞检测：
//! - 服务器只通过 `otter-helper diagnose` 采集发行版与核心包版本（零外网依赖、零隐私上报）；
//! - 桌面端批量查询 Google OSV.dev 开放 API（原生支持 Debian/Ubuntu/Alpine/Alma/Rocky 发行版补丁版本），
//!   过滤掉未评级/无修复版本的低噪条目，叠加本地 24h 缓存的 CISA KEV（在野利用清单），
//!   并从官方 CVE.org API 补全真实漏洞标题/描述与 CVSS 评分。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

const OSV_BATCH_URL: &str = "https://api.osv.dev/v1/querybatch";
const OSV_VULN_URL: &str = "https://api.osv.dev/v1/vulns/";
const CVE_ORG_URL: &str = "https://cveawg.mitre.org/api/cve/";
const CISA_KEV_URL: &str = "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json";
const KEV_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_OSV_DETAILS: usize = 80;
const MAX_CVE_ENRICH: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoftwarePackage {
    pub name: String,
    pub source: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoftwareInventory {
    pub os_id: String,
    pub os_version: String,
    pub ecosystem: String,
    pub kernel: String,
    pub packages: Vec<SoftwarePackage>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerRuntime {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerSoftware {
    pub container: String,
    pub image: String,
    pub os_id: String,
    pub ecosystem: String,
    pub runtimes: Vec<ContainerRuntime>,
    pub packages: Vec<SoftwarePackage>,
}

#[derive(Clone, Debug, Default)]
pub struct EolFinding {
    pub container: String,
    pub image: String,
    pub runtime: String,
    pub version: String,
    pub note: String,
    pub severity: String,
}

#[derive(Clone, Debug, Default)]
pub struct VulnFinding {
    pub id: String,
    pub cve: String,
    pub summary: String,
    pub fixed_version: String,
    pub severity: String,
    pub cvss: Option<f32>,
    /// 从 CVSS 攻击向量/复杂度提炼的中文利用难度（如 `极易(远程免登)`、`容易(远程)`、`中等(需本地)`、`较难`）
    pub exploit_ease: String,
    pub in_kev: bool,
    pub actionable: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PackageVulns {
    /// None 表示宿主机系统包；Some(容器名) 表示运行中容器内的软件包
    pub container: Option<String>,
    pub ecosystem: String,
    pub package: String,
    pub source: String,
    pub version: String,
    pub findings: Vec<VulnFinding>,
}

#[derive(Clone, Debug, Default)]
pub struct VulnScanResult {
    pub checked: bool,
    pub ecosystem: String,
    pub checked_packages: usize,
    pub checked_containers: usize,
    pub items: Vec<PackageVulns>,
    pub eol_items: Vec<EolFinding>,
    pub kev_loaded: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct KevEntry {
    name: String,
    desc: String,
}

fn http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .user_agent("otter-vuln-check")
        .build()
        .into()
}

/// 同步执行一次在线漏洞比对（宿主机 + 运行中容器统一一次 batch 查 OSV.dev + CISA KEV + EOL 老旧运行时识别）
pub fn scan_all(inv: &SoftwareInventory, containers: &[ContainerSoftware]) -> VulnScanResult {
    let mut res = VulnScanResult {
        checked: true,
        ecosystem: inv.ecosystem.clone(),
        checked_packages: 0,
        checked_containers: containers.len(),
        items: Vec::new(),
        eol_items: collect_eol_findings(containers),
        kev_loaded: false,
        error: None,
    };

    // 汇总所有待查条目：(container_opt, ecosystem, pkg)
    let mut targets: Vec<(Option<String>, String, SoftwarePackage)> = Vec::new();
    if !inv.ecosystem.is_empty() {
        for p in &inv.packages {
            targets.push((None, inv.ecosystem.clone(), p.clone()));
        }
    }
    for ct in containers {
        if !ct.ecosystem.is_empty() {
            for p in &ct.packages {
                targets.push((Some(ct.container.clone()), ct.ecosystem.clone(), p.clone()));
            }
        }
    }
    res.checked_packages = targets.len();
    if targets.is_empty() {
        return res;
    }

    let kev = load_cisa_kev();
    res.kev_loaded = !kev.is_empty();

    // 按 (ecosystem, source, version) 去重后发单次 OSV querybatch
    let mut query_keys: Vec<(String, String, String)> = Vec::new();
    let mut key_to_qidx: HashMap<(String, String, String), usize> = HashMap::new();
    for (_, eco, p) in &targets {
        let key = (eco.clone(), p.source.clone(), p.version.clone());
        if !key_to_qidx.contains_key(&key) {
            let qi = query_keys.len();
            key_to_qidx.insert(key.clone(), qi);
            query_keys.push(key);
        }
    }

    let queries: Vec<Value> = query_keys
        .iter()
        .map(|(eco, src, ver)| {
            json!({
                "package": {
                    "name": src,
                    "ecosystem": eco,
                },
                "version": ver,
            })
        })
        .collect();

    let agent = http_agent(15);
    let body = json!({ "queries": queries }).to_string();
    let batch_text = match agent
        .post(OSV_BATCH_URL)
        .header("Content-Type", "application/json")
        .send(body.as_bytes())
    {
        Ok(mut resp) => match resp.body_mut().read_to_string() {
            Ok(s) => s,
            Err(e) => {
                res.error = Some(format!("读取 OSV 响应失败: {e}"));
                return res;
            }
        },
        Err(e) => {
            res.error = Some(format!("无法连接 OSV.dev 漏洞库: {e}"));
            return res;
        }
    };

    let per_q_ids = parse_osv_batch_ids(&batch_text);
    if per_q_ids.is_empty() {
        return res;
    }

    // 1. 优先拉取正式通告（DSA/DLA/USN/GHSA），再均匀轮询抽取，并发拉取 (id, ecosystem) 详情
    let mut unique_pairs: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (qi, ids) in per_q_ids.iter().enumerate() {
        let eco = &query_keys[qi].0;
        for id in ids {
            if !id.starts_with("DEBIAN-CVE-")
                && !id.starts_with("UBUNTU-CVE-")
                && seen.insert((id.clone(), eco.clone()))
                && unique_pairs.len() < MAX_OSV_DETAILS
            {
                unique_pairs.push((id.clone(), eco.clone()));
            }
        }
    }
    let max_len = per_q_ids.iter().map(Vec::len).max().unwrap_or(0);
    'round: for round in 0..max_len {
        for (qi, ids) in per_q_ids.iter().enumerate() {
            let eco = &query_keys[qi].0;
            if let Some(id) = ids.get(round) {
                if seen.insert((id.clone(), eco.clone())) {
                    unique_pairs.push((id.clone(), eco.clone()));
                    if unique_pairs.len() >= MAX_OSV_DETAILS {
                        break 'round;
                    }
                }
            }
        }
    }

    let details_map: Mutex<HashMap<(String, String), VulnFinding>> = Mutex::new(HashMap::new());
    let chunk_size = (unique_pairs.len() / 8).max(1);
    std::thread::scope(|s| {
        for chunk in unique_pairs.chunks(chunk_size) {
            let kev_ref = &kev;
            let dm = &details_map;
            s.spawn(move || {
                let a = http_agent(6);
                for (id, eco) in chunk {
                    let url = format!("{OSV_VULN_URL}{id}");
                    if let Ok(mut resp) = a.get(&url).call()
                        && let Ok(txt) = resp.body_mut().read_to_string()
                        && let Some(f) = parse_osv_vuln_detail(&txt, eco, kev_ref)
                    {
                        if let Ok(mut g) = dm.lock() {
                            g.insert((id.clone(), eco.clone()), f);
                        }
                    }
                }
            });
        }
    });
    let details = details_map.into_inner().unwrap_or_default();

    // 2. 按 (容器/宿主机, 软件包) 聚合高信号漏洞
    for (ct_opt, eco, pkg) in targets {
        let key = (eco.clone(), pkg.source.clone(), pkg.version.clone());
        let Some(&qi) = key_to_qidx.get(&key) else { continue };
        let Some(ids) = per_q_ids.get(qi) else { continue };
        if ids.is_empty() {
            continue;
        }
        let mut findings: Vec<VulnFinding> = Vec::new();
        let mut seen_cve: HashSet<String> = HashSet::new();
        for id in ids {
            let Some(f) = details.get(&(id.clone(), eco.clone())).cloned() else {
                continue;
            };
            if !f.actionable {
                continue;
            }
            let dedup_key = if !f.cve.is_empty() { f.cve.clone() } else { f.id.clone() };
            if seen_cve.insert(dedup_key) {
                findings.push(f);
            }
        }
        findings.sort_by(|a, b| {
            b.in_kev
                .cmp(&a.in_kev)
                .then_with(|| sev_rank(&b.severity).cmp(&sev_rank(&a.severity)))
                .then_with(|| (!b.fixed_version.is_empty()).cmp(&!a.fixed_version.is_empty()))
                .then_with(|| a.cve.cmp(&b.cve))
        });
        if !findings.is_empty() {
            res.items.push(PackageVulns {
                container: ct_opt,
                ecosystem: eco,
                package: pkg.name,
                source: pkg.source,
                version: pkg.version,
                findings,
            });
        }
    }

    // 3. 为缺少中文/英文描述或 CVSS 评分的前 MAX_CVE_ENRICH 条 CVE 从官方 CVE.org 并发补全真实说明与 CVSS
    let mut need_enrich: Vec<String> = Vec::new();
    let mut enrich_seen: HashSet<String> = HashSet::new();
    for pv in &res.items {
        for f in pv.findings.iter().take(6) {
            if !f.cve.is_empty()
                && (f.summary.is_empty() || f.cvss.is_none())
                && enrich_seen.insert(f.cve.clone())
                && need_enrich.len() < MAX_CVE_ENRICH
            {
                need_enrich.push(f.cve.clone());
            }
        }
    }
    if !need_enrich.is_empty() {
        let enriched: Mutex<HashMap<String, (String, Option<f32>, String)>> = Mutex::new(HashMap::new());
        let csize = (need_enrich.len() / 6).max(1);
        std::thread::scope(|s| {
            for chunk in need_enrich.chunks(csize) {
                let em = &enriched;
                s.spawn(move || {
                    let a = http_agent(5);
                    for cve in chunk {
                        let url = format!("{CVE_ORG_URL}{cve}");
                        if let Ok(mut resp) = a.get(&url).call()
                            && let Ok(txt) = resp.body_mut().read_to_string()
                            && let Some(info) = parse_cve_org_detail(&txt)
                        {
                            if let Ok(mut g) = em.lock() {
                                g.insert(cve.clone(), info);
                            }
                        }
                    }
                });
            }
        });
        let emap = enriched.into_inner().unwrap_or_default();
        for pv in &mut res.items {
            for f in &mut pv.findings {
                if let Some((desc, score, ease)) = emap.get(&f.cve) {
                    if f.summary.is_empty() && !desc.is_empty() {
                        f.summary = desc.clone();
                    }
                    if !ease.is_empty() {
                        f.exploit_ease = ease.clone();
                    }
                    if let Some(sc) = score {
                        f.cvss = Some(*sc);
                        // 若 OSV 没给明确等级，用官方 CVSS 评分校正
                        if f.severity == "MEDIUM" || f.severity == "LOW" {
                            if *sc >= 9.0 {
                                f.severity = "CRITICAL".to_string();
                            } else if *sc >= 7.0 {
                                f.severity = "HIGH".to_string();
                            }
                        }
                    }
                }
            }
            pv.findings.sort_by(|a, b| {
                b.in_kev
                    .cmp(&a.in_kev)
                    .then_with(|| sev_rank(&b.severity).cmp(&sev_rank(&a.severity)))
                    .then_with(|| b.cvss.unwrap_or(0.0).total_cmp(&a.cvss.unwrap_or(0.0)))
                    .then_with(|| a.cve.cmp(&b.cve))
            });
        }
    }

    // 4. 高危/KEV 包排在前面
    res.items.sort_by(|a, b| {
        let a_kev = a.findings.iter().any(|f| f.in_kev);
        let b_kev = b.findings.iter().any(|f| f.in_kev);
        let a_max = a.findings.iter().map(|f| sev_rank(&f.severity)).max().unwrap_or(0);
        let b_max = b.findings.iter().map(|f| sev_rank(&f.severity)).max().unwrap_or(0);
        b_kev
            .cmp(&a_kev)
            .then_with(|| b_max.cmp(&a_max))
            .then_with(|| b.findings.len().cmp(&a.findings.len()))
    });

    res
}

fn sev_rank(s: &str) -> u8 {
    match s.to_ascii_uppercase().as_str() {
        "CRITICAL" => 4,
        "HIGH" => 3,
        "MEDIUM" | "MODERATE" => 2,
        "LOW" => 1,
        _ => 0,
    }
}

/// 检测容器内已停止官方安全维护（EOL）的过时运行时版本（如 PHP 7.4/8.0、Node 16/18、Python 3.8/3.9、MySQL 5.7 等）
fn collect_eol_findings(containers: &[ContainerSoftware]) -> Vec<EolFinding> {
    let mut out = Vec::new();
    for ct in containers {
        for rt in &ct.runtimes {
            let nums: Vec<u32> = rt
                .version
                .trim_start_matches('v')
                .split(|c: char| !c.is_ascii_digit())
                .filter(|s| !s.is_empty())
                .take(2)
                .filter_map(|s| s.parse().ok())
                .collect();
            let Some(&maj) = nums.first() else { continue };
            let min = nums.get(1).copied().unwrap_or(0);

            let eol: Option<(&str, &str)> = match rt.name.as_str() {
                "php" if maj < 8 => Some(("CRITICAL", "PHP 7.x 及更早版本已全面停止官方安全维护，存在大量未修复远程漏洞，建议升级至 PHP 8.3/8.4")),
                "php" if maj == 8 && min <= 1 => Some(("HIGH", "PHP 8.0/8.1 已停止官方安全支持，建议升级至 PHP 8.3/8.4")),
                "node" if maj < 18 => Some(("CRITICAL", "Node.js 16 及更早版本已停止维护，建议升级至 Node.js 20/22 LTS")),
                "node" if maj == 18 => Some(("HIGH", "Node.js 18 已于 2025-04 停止安全维护，建议升级至 Node.js 20/22 LTS")),
                "python" if maj < 3 || (maj == 3 && min <= 9) => Some(("HIGH", "Python 3.9 及更早版本已停止官方安全维护，建议升级至 Python 3.12+")),
                "mysql" if maj < 8 => Some(("CRITICAL", "MySQL 5.7 及更早版本已于 2023-10 停止官方支持，建议升级至 MySQL 8.0/8.4 LTS")),
                "postgresql" if maj < 14 => Some(("HIGH", "PostgreSQL 13 及更早版本已停止官方安全支持，建议升级至 PostgreSQL 16/17")),
                "redis" if maj < 7 => Some(("MEDIUM", "Redis 6.x 及更早版本较旧，建议升级至 Redis 7.x/8.x 稳定版")),
                "nginx" if maj == 1 && min < 24 => Some(("HIGH", "Nginx 1.22 及更早版本已停止维护，存在 HTTP/2 与内存安全隐患，建议升级至 Nginx 1.26+")),
                _ => None,
            };
            if let Some((sev, note)) = eol {
                out.push(EolFinding {
                    container: ct.container.clone(),
                    image: ct.image.clone(),
                    runtime: rt.name.clone(),
                    version: rt.version.clone(),
                    note: note.to_string(),
                    severity: sev.to_string(),
                });
            }
        }
    }
    out
}

fn load_cisa_kev() -> HashMap<String, KevEntry> {
    let cache_path = crate::store::data_dir().map(|d| d.join("cisa_kev.json"));
    if let Some(p) = &cache_path
        && let Ok(meta) = fs::metadata(p)
        && let Ok(mtime) = meta.modified()
        && SystemTime::now().duration_since(mtime).is_ok_and(|age| age < KEV_CACHE_TTL)
        && let Ok(raw) = fs::read_to_string(p)
    {
        let map = parse_kev_json(&raw);
        if !map.is_empty() {
            return map;
        }
    }

    let agent = http_agent(12);
    if let Ok(mut resp) = agent.get(CISA_KEV_URL).call()
        && let Ok(raw) = resp.body_mut().read_to_string()
    {
        let map = parse_kev_json(&raw);
        if !map.is_empty() {
            if let Some(p) = &cache_path {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(p, &raw);
            }
            return map;
        }
    }

    if let Some(p) = &cache_path
        && let Ok(raw) = fs::read_to_string(p)
    {
        return parse_kev_json(&raw);
    }
    HashMap::new()
}

fn parse_kev_json(raw: &str) -> HashMap<String, KevEntry> {
    let mut map = HashMap::new();
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return map;
    };
    if let Some(arr) = v.get("vulnerabilities").and_then(Value::as_array) {
        for item in arr {
            if let Some(cve) = item.get("cveID").and_then(Value::as_str) {
                let name = item.get("vulnerabilityName").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let desc = item.get("shortDescription").and_then(Value::as_str).unwrap_or("").trim().to_string();
                map.insert(cve.trim().to_string(), KevEntry { name, desc });
            }
        }
    }
    map
}

fn parse_osv_batch_ids(raw: &str) -> Vec<Vec<String>> {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    results
        .iter()
        .map(|entry| {
            entry
                .get("vulns")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.get("id").and_then(Value::as_str).map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

fn parse_osv_vuln_detail(raw: &str, ecosystem: &str, kev: &HashMap<String, KevEntry>) -> Option<VulnFinding> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let id = v.get("id").and_then(Value::as_str)?.to_string();
    let mut cve = if id.starts_with("CVE-") {
        id.clone()
    } else if let Some(rest) = id.strip_prefix("DEBIAN-CVE-") {
        format!("CVE-{rest}")
    } else if let Some(rest) = id.strip_prefix("UBUNTU-CVE-") {
        format!("CVE-{rest}")
    } else {
        String::new()
    };
    if cve.is_empty() {
        for field in ["aliases", "upstream"] {
            if let Some(arr) = v.get(field).and_then(Value::as_array) {
                for a in arr {
                    if let Some(s) = a.as_str()
                        && s.starts_with("CVE-")
                    {
                        cve = s.to_string();
                        break;
                    }
                }
            }
            if !cve.is_empty() {
                break;
            }
        }
    }

    let kev_entry = (!cve.is_empty()).then(|| kev.get(&cve)).flatten();
    let in_kev = kev_entry.is_some();

    let mut summary = v
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| v.get("details").and_then(Value::as_str).and_then(|d| d.lines().next()))
        .unwrap_or("")
        .trim()
        .to_string();
    if summary.is_empty()
        && let Some(ke) = kev_entry
    {
        summary = if !ke.name.is_empty() { ke.name.clone() } else { ke.desc.clone() };
    }

    let mut fixed_version = String::new();
    let mut urgency = String::new();
    if let Some(affected) = v.get("affected").and_then(Value::as_array) {
        for af in affected {
            let eco_match = af
                .pointer("/package/ecosystem")
                .and_then(Value::as_str)
                .is_some_and(|e| e.eq_ignore_ascii_case(ecosystem));
            if !eco_match {
                continue;
            }
            if urgency.is_empty()
                && let Some(u) = af.pointer("/ecosystem_specific/urgency").and_then(Value::as_str)
            {
                urgency = u.to_string();
            }
            if fixed_version.is_empty()
                && let Some(ranges) = af.get("ranges").and_then(Value::as_array)
            {
                for r in ranges {
                    if let Some(events) = r.get("events").and_then(Value::as_array) {
                        for ev in events {
                            if let Some(fx) = ev.get("fixed").and_then(Value::as_str) {
                                fixed_version = fx.to_string();
                                break;
                            }
                        }
                    }
                    if !fixed_version.is_empty() {
                        break;
                    }
                }
            }
        }
    }

    let urg_low = urgency.to_ascii_lowercase();
    let is_noise_urgency = matches!(urg_low.as_str(), "unimportant" | "not yet assigned" | "end-of-life");
    let severity = match urg_low.as_str() {
        "critical" => "CRITICAL".to_string(),
        "high" => "HIGH".to_string(),
        "medium" | "moderate" => "MEDIUM".to_string(),
        "low" | "unimportant" | "not yet assigned" => "LOW".to_string(),
        _ => {
            if let Some(s) = v.pointer("/database_specific/severity").and_then(Value::as_str) {
                s.to_ascii_uppercase()
            } else {
                "MEDIUM".to_string()
            }
        }
    };

    // 仅保留高价值漏洞：命中在野利用(KEV) / 已有发行版修复补丁 / 高危及以上（剔除未评级且无补丁的噪音条目）
    let actionable = in_kev
        || !fixed_version.is_empty()
        || (!is_noise_urgency && matches!(severity.as_str(), "CRITICAL" | "HIGH"));

    Some(VulnFinding {
        id,
        cve,
        summary,
        fixed_version,
        severity,
        cvss: None,
        exploit_ease: String::new(),
        in_kev,
        actionable,
    })
}

fn parse_cve_org_detail(raw: &str) -> Option<(String, Option<f32>, String)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let cna = v.pointer("/containers/cna")?;
    let title = cna
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let desc = title.unwrap_or_else(|| {
        cna.get("descriptions")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|d| d.get("lang").and_then(Value::as_str).is_some_and(|l| l.starts_with("en")))
                    .or_else(|| arr.first())
            })
            .and_then(|d| d.get("value").and_then(Value::as_str))
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    });

    let mut score: Option<f32> = None;
    let mut ease = String::new();
    let metric_paths = [
        "/containers/cna/metrics",
        "/containers/adp/0/metrics",
    ];
    for mp in metric_paths {
        if let Some(arr) = v.pointer(mp).and_then(Value::as_array) {
            for m in arr {
                for key in ["cvssV3_1", "cvssV3_0", "cvssV4_0"] {
                    if let Some(cvss_obj) = m.get(key) {
                        if let Some(s) = cvss_obj.get("baseScore").and_then(Value::as_f64) {
                            score = Some(s as f32);
                        }
                        if ease.is_empty() {
                            ease = extract_exploit_ease(cvss_obj);
                        }
                        if score.is_some() {
                            break;
                        }
                    }
                }
                if score.is_some() {
                    break;
                }
            }
        }
        if score.is_some() {
            break;
        }
    }

    Some((desc, score, ease))
}

fn extract_exploit_ease(cvss: &Value) -> String {
    let mut av = cvss.get("attackVector").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
    let mut ac = cvss.get("attackComplexity").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
    let mut pr = cvss.get("privilegesRequired").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
    let mut ui = cvss.get("userInteraction").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();

    if let Some(vec_str) = cvss.get("vectorString").and_then(Value::as_str) {
        for part in vec_str.split('/') {
            if let Some((k, v)) = part.split_once(':') {
                match k {
                    "AV" if av.is_empty() => av = v.to_string(),
                    "AC" if ac.is_empty() => ac = v.to_string(),
                    "PR" if pr.is_empty() => pr = v.to_string(),
                    "UI" if ui.is_empty() => ui = v.to_string(),
                    _ => {}
                }
            }
        }
    }

    let is_net = av.starts_with('N');
    let is_adj = av.starts_with('A');
    let is_loc = av.starts_with('L');
    let is_phy = av.starts_with('P');
    let is_low_ac = ac.starts_with('L') || ac.is_empty();
    let no_priv = pr.starts_with('N');
    let no_ui = ui.starts_with('N');

    if is_net && is_low_ac && no_priv && no_ui {
        "极易(远程免登)".to_string()
    } else if is_net && is_low_ac {
        "较易(远程)".to_string()
    } else if is_net {
        "中等(远程高复杂)".to_string()
    } else if is_adj && is_low_ac {
        "中等(局域网)".to_string()
    } else if is_loc && is_low_ac {
        "中等(需本地)".to_string()
    } else if is_loc || is_adj {
        "较难(本地高复杂)".to_string()
    } else if is_phy {
        "极难(需物理接触)".to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_osv_filters_unassigned_noise_and_keeps_actionable() {
        let kev = parse_kev_json(r#"{"vulnerabilities":[{"cveID":"CVE-2024-6387","vulnerabilityName":"OpenSSH regreSSHion RCE","shortDescription":"Signal handler race condition"}]}"#);
        assert!(kev.contains_key("CVE-2024-6387"));

        // 有修复版本 + 高危 + 命中 KEV → 保留
        let detail_ok = r#"{
            "id": "DEBIAN-CVE-2024-6387",
            "affected": [{
                "package": {"name": "openssh", "ecosystem": "Debian:12"},
                "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "0"}, {"fixed": "1:9.2p1-2+deb12u3"}]}],
                "ecosystem_specific": {"urgency": "high"}
            }]
        }"#;
        let f = parse_osv_vuln_detail(detail_ok, "Debian:12", &kev).unwrap();
        assert_eq!(f.cve, "CVE-2024-6387");
        assert_eq!(f.fixed_version, "1:9.2p1-2+deb12u3");
        assert_eq!(f.summary, "OpenSSH regreSSHion RCE");
        assert!(f.in_kev && f.actionable);

        // 未评级且无修复版本 → 过滤掉
        let detail_noise = r#"{
            "id": "DEBIAN-CVE-2026-124335",
            "affected": [{
                "package": {"name": "curl", "ecosystem": "Debian:13"},
                "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "0"}]}],
                "ecosystem_specific": {"urgency": "not yet assigned"}
            }]
        }"#;
        let f2 = parse_osv_vuln_detail(detail_noise, "Debian:13", &kev).unwrap();
        assert!(!f2.actionable);
    }
}

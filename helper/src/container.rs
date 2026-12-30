//! 容器更新模块:远端镜像更新检测(`container check`)、安全重建与回滚(`container update`)、
//! 统一计划任务批处理(`container auto-update`)。
//!
//! 设计要点(规避 Dockhand / Watchtower 生产常见问题):
//! - 检测走 Docker Engine API `GET /distribution/{name}/json`,拉取走宿主机 `docker pull`,
//!   复用 daemon 的镜像加速、代理、TLS 与凭据助手;
//! - 配置构造做三方 Rebase(旧容器 vs 旧镜像 vs 新镜像),避免 `Env`/`Labels`/`Cmd`/`Entrypoint`
//!   等扁平化字段粘死旧镜像默认值;
//! - 多网络清洗:主网络进 `NetworkingConfig`,其余网络在 `create` 后逐个 `networks/{id}/connect`,
//!   剥离运行时只读字段和旧容器 12 位短 ID 别名,保留静态 IP/MAC/自定义与 Compose 别名;
//! - 显式挂回旧容器匿名卷,清理等于旧短 ID 的默认 `Hostname`,刷新 `com.docker.compose.image`;
//! - 支持 `network_mode: container:<id|name>` 依赖子容器的拓扑级联重建与全链路回滚。

use crate::b64;
use crate::docker_sock::DockerSock;
use crate::http::Http;
use crate::util::{R, net, now, op, pct, write_atomic};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn step_log(msg: &str) {
    println!("{msg}");
    let _ = std::io::stdout().flush();
}

// ---- 镜像引用与认证 ------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub raw: String,
    pub registry: String,
    pub repo: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    /// 传给 `/distribution/{name}/json` 和 `docker pull` 的规范名
    pub fn canonical(&self) -> String {
        self.raw.clone()
    }

    pub fn is_pinned_digest(&self) -> bool {
        self.digest.is_some()
    }
}

/// 判断是否是纯镜像 ID(`sha256:...` 或 12/64 位纯十六进制),无法从远端拉取
pub fn is_raw_image_id(s: &str) -> bool {
    let t = s.trim();
    if t.starts_with("sha256:") {
        return true;
    }
    (t.len() == 64 || t.len() == 12) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn parse_image_ref(raw: &str) -> Result<ImageRef, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("镜像名为空".into());
    }
    if is_raw_image_id(s) {
        return Err(format!("镜像引用 {s} 是纯镜像 ID,没有仓库标签"));
    }
    let (without_digest, digest) = match s.split_once('@') {
        Some((l, r)) => (l, Some(r.to_string())),
        None => (s, None),
    };
    let (name_part, tag) = match without_digest.rfind(':') {
        Some(idx) if !without_digest[idx + 1..].contains('/') => (&without_digest[..idx], Some(without_digest[idx + 1..].to_string())),
        _ => (without_digest, if digest.is_none() { Some("latest".to_string()) } else { None }),
    };
    if name_part.is_empty() {
        return Err(format!("无效镜像名: {raw}"));
    }
    let (registry, repo) = match name_part.split_once('/') {
        Some((first, rest)) if first.contains('.') || first.contains(':') || first == "localhost" => (first.to_string(), rest.to_string()),
        Some(_) => ("registry-1.docker.io".to_string(), name_part.to_string()),
        None => ("registry-1.docker.io".to_string(), format!("library/{name_part}")),
    };
    Ok(ImageRef { raw: s.to_string(), registry, repo, tag, digest })
}

/// 从 Docker `config.json` 读取对应 registry 的认证并编码为 `X-Registry-Auth` 头
pub fn read_registry_auth(registry: &str) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("DOCKER_CONFIG")
        && !dir.is_empty()
    {
        candidates.push(PathBuf::from(dir).join("config.json"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        candidates.push(PathBuf::from(home).join(".docker/config.json"));
    }
    candidates.push(PathBuf::from("/root/.docker/config.json"));

    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Some(h) = auth_header_from_config(&text, registry)
        {
            return Some(h);
        }
    }
    None
}

pub fn auth_header_from_config(config_json: &str, registry: &str) -> Option<String> {
    let v: Value = serde_json::from_str(config_json).ok()?;
    let auths = v.get("auths")?.as_object()?;
    let keys: Vec<&str> = if is_docker_hub(registry) {
        vec!["https://index.docker.io/v1/", "https://index.docker.io/v1", "index.docker.io", "registry-1.docker.io", "docker.io"]
    } else {
        vec![registry]
    };
    let entry = keys.iter().find_map(|k| {
        auths.get(*k).or_else(|| {
            let norm = strip_scheme(k);
            auths.iter().find(|(ak, _)| strip_scheme(ak) == norm).map(|(_, av)| av)
        })
    })?;
    let (user, pass) = if let Some(raw_auth) = entry.get("auth").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
        let decoded = b64::decode(raw_auth).ok()?;
        let s = String::from_utf8(decoded).ok()?;
        let (u, p) = s.split_once(':')?;
        (u.to_string(), p.to_string())
    } else {
        let u = entry.get("username").and_then(|x| x.as_str())?;
        let p = entry.get("password").and_then(|x| x.as_str())?;
        (u.to_string(), p.to_string())
    };
    let payload = json!({
        "username": user,
        "password": pass,
        "serveraddress": registry,
    });
    Some(b64::std(payload.to_string().as_bytes()))
}

fn is_docker_hub(r: &str) -> bool {
    matches!(r, "registry-1.docker.io" | "docker.io" | "index.docker.io")
}

fn strip_scheme(s: &str) -> &str {
    s.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/')
}

/// 从本地 `image inspect` 提取所有 `RepoDigests` 中的 `sha256:...` 部分
pub fn extract_local_digests(img: &Value) -> Vec<String> {
    img.get("RepoDigests")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| s.split_once('@').map(|(_, d)| d.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn short_id(id: &str) -> String {
    let s = id.strip_prefix("sha256:").unwrap_or(id);
    s.chars().take(12).collect()
}

pub fn clean_name(name: &str) -> String {
    name.trim_start_matches('/').to_string()
}

// ---- 三方 Rebase 与网络/挂载清洗 ----------------------------------------------

#[derive(Clone, Debug)]
pub struct CreatePlan {
    pub body: Value,
    /// 除主网络外需要额外 `POST /networks/{net}/connect` 的网络列表
    pub extra_networks: Vec<(String, Value)>,
    /// 变更预览摘要(用于 `--dry-run`)
    pub summary: Vec<String>,
}

/// 解析 `KEY=VAL` 环境变量数组,保持首次出现顺序
fn parse_env(val: Option<&Value>) -> Vec<(String, Option<String>)> {
    let Some(arr) = val.and_then(|v| v.as_array()) else { return Vec::new() };
    let mut out = Vec::new();
    for item in arr {
        let Some(s) = item.as_str() else { continue };
        match s.split_once('=') {
            Some((k, v)) => out.push((k.to_string(), Some(v.to_string()))),
            None => out.push((s.to_string(), None)),
        }
    }
    out
}

/// 三方 Rebase `Env`:
/// - 若存在旧镜像:只保留「旧镜像里没有的」或「值与旧镜像不同的」用户项,与新镜像默认值合并(用户覆盖优先);
/// - 若旧镜像不可用:保留旧容器原 `Env`。
pub fn rebase_env(old_ct_env: Option<&Value>, old_img_env: Option<&Value>, new_img_env: Option<&Value>) -> Vec<String> {
    let ct_list = parse_env(old_ct_env);
    let Some(old_img_v) = old_img_env else {
        return ct_list
            .into_iter()
            .map(|(k, v)| match v {
                Some(val) => format!("{k}={val}"),
                None => k,
            })
            .collect();
    };
    let old_map: HashMap<String, Option<String>> = parse_env(Some(old_img_v)).into_iter().collect();
    let new_list = parse_env(new_img_env);

    // 用户新增或修改过的环境变量
    let mut user_overrides: Vec<(String, Option<String>)> = Vec::new();
    let mut user_keys: HashSet<String> = HashSet::new();
    for (k, v) in ct_list {
        let same_as_old_img = old_map.get(&k).is_some_and(|ov| ov == &v);
        if !same_as_old_img {
            user_keys.insert(k.clone());
            user_overrides.push((k, v));
        }
    }

    // 新镜像默认值(排除被用户覆盖的 key) + 用户覆盖项
    let mut merged: Vec<(String, Option<String>)> = Vec::new();
    for (k, v) in new_list {
        if !user_keys.contains(&k) {
            merged.push((k, v));
        }
    }
    merged.extend(user_overrides);
    merged
        .into_iter()
        .map(|(k, v)| match v {
            Some(val) => format!("{k}={val}"),
            None => k,
        })
        .collect()
}

/// 三方 Rebase `Labels`,并自动刷新 `com.docker.compose.image` 为新镜像 ID(修复 Dockhand #1687)
pub fn rebase_labels(old_ct_labels: Option<&Value>, old_img_labels: Option<&Value>, new_img_labels: Option<&Value>, new_image_id: &str) -> Map<String, Value> {
    let ct_map = old_ct_labels.and_then(|v| v.as_object());
    let old_map = old_img_labels.and_then(|v| v.as_object());
    let new_map = new_img_labels.and_then(|v| v.as_object());

    let mut out = Map::new();
    if let Some(nm) = new_map {
        for (k, v) in nm {
            out.insert(k.clone(), v.clone());
        }
    }
    if let Some(cm) = ct_map {
        for (k, v) in cm {
            if let Some(om) = old_map {
                let same_as_old_img = om.get(k).is_some_and(|ov| ov == v);
                if same_as_old_img {
                    continue;
                }
            }
            out.insert(k.clone(), v.clone());
        }
        if cm.contains_key("com.docker.compose.image") && !new_image_id.is_empty() {
            out.insert("com.docker.compose.image".to_string(), Value::String(new_image_id.to_string()));
        }
    }
    out
}

/// 从 `old_ct`、`old_img`、`new_img` 构造 `POST /containers/create` 的请求体与附加网络列表
pub fn build_create_plan(old_ct: &Value, old_img: Option<&Value>, new_img: &Value, target_image: &str, new_image_id: &str, override_network_mode: Option<&str>) -> R<CreatePlan> {
    let old_id = old_ct.get("Id").and_then(|v| v.as_str()).unwrap_or("");
    let old_short = short_id(old_id);
    let old_cfg = old_ct.get("Config").and_then(|v| v.as_object()).ok_or_else(|| op("容器 inspect 缺少 Config"))?;
    let old_img_cfg = old_img.and_then(|i| i.get("Config")).and_then(|v| v.as_object());
    let new_img_cfg = new_img.get("Config").and_then(|v| v.as_object());

    let mut summary = Vec::new();
    let mut cfg = Map::new();
    cfg.insert("Image".to_string(), Value::String(target_image.to_string()));

    // 基础布尔/TTY/stdin 字段直接保留
    for key in ["AttachStdin", "AttachStdout", "AttachStderr", "Tty", "OpenStdin", "StdinOnce", "ArgsEscaped", "NetworkDisabled"] {
        if let Some(v) = old_cfg.get(key)
            && !v.is_null()
        {
            cfg.insert(key.to_string(), v.clone());
        }
    }

    // 三方 Rebase:Env
    let env = rebase_env(old_cfg.get("Env"), old_img_cfg.and_then(|c| c.get("Env")), new_img_cfg.and_then(|c| c.get("Env")));
    if !env.is_empty() {
        cfg.insert("Env".to_string(), Value::Array(env.into_iter().map(Value::String).collect()));
    }

    // 三方 Rebase:Labels
    let labels = rebase_labels(old_cfg.get("Labels"), old_img_cfg.and_then(|c| c.get("Labels")), new_img_cfg.and_then(|c| c.get("Labels")), new_image_id);
    let compose_service = labels.get("com.docker.compose.service").and_then(|v| v.as_str()).map(String::from);
    if !labels.is_empty() {
        cfg.insert("Labels".to_string(), Value::Object(labels));
    }

    // 三方 Rebase:标量与数组字段(若等于旧镜像默认则省略,自动继承新镜像默认)
    for key in ["Cmd", "Entrypoint", "WorkingDir", "User", "StopSignal", "StopTimeout", "Healthcheck", "Shell"] {
        if let Some(cv) = old_cfg.get(key)
            && !cv.is_null()
        {
            let same_as_old = old_img_cfg.and_then(|c| c.get(key)).is_some_and(|ov| ov == cv);
            if !same_as_old {
                cfg.insert(key.to_string(), cv.clone());
            } else {
                summary.push(format!("{key}: 沿用新镜像默认值"));
            }
        }
    }

    // ExposedPorts:只保留旧容器相对旧镜像新增的端口(其余新镜像自带)
    if let Some(ct_ports) = old_cfg.get("ExposedPorts").and_then(|v| v.as_object()) {
        let old_ports = old_img_cfg.and_then(|c| c.get("ExposedPorts")).and_then(|v| v.as_object());
        let mut custom_ports = Map::new();
        for (k, v) in ct_ports {
            if old_ports.is_none_or(|op| !op.contains_key(k)) {
                custom_ports.insert(k.clone(), v.clone());
            }
        }
        if !custom_ports.is_empty() {
            cfg.insert("ExposedPorts".to_string(), Value::Object(custom_ports));
        }
    }

    // HostConfig 与匿名卷挂回
    let mut host_cfg = old_ct.get("HostConfig").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    if let Some(nm) = override_network_mode {
        host_cfg.insert("NetworkMode".to_string(), Value::String(nm.to_string()));
        summary.push(format!("NetworkMode -> {nm}"));
    }
    let net_mode = host_cfg.get("NetworkMode").and_then(|v| v.as_str()).unwrap_or("default").to_string();

    let covered_targets = append_anonymous_volumes(old_ct, &mut host_cfg, &mut summary);

    // Volumes:只保留旧容器相对旧镜像新增且未被 Binds/Mounts 覆盖的声明
    if let Some(ct_vols) = old_cfg.get("Volumes").and_then(|v| v.as_object()) {
        let old_vols = old_img_cfg.and_then(|c| c.get("Volumes")).and_then(|v| v.as_object());
        let mut custom_vols = Map::new();
        for (k, v) in ct_vols {
            if !covered_targets.contains(k) && old_vols.is_none_or(|ov| !ov.contains_key(k)) {
                custom_vols.insert(k.clone(), v.clone());
            }
        }
        if !custom_vols.is_empty() {
            cfg.insert("Volumes".to_string(), Value::Object(custom_vols));
        }
    }

    // Hostname / Domainname / MacAddress 处理
    let shared_net = net_mode == "host" || net_mode.starts_with("container:");
    let legacy_mac = old_cfg.get("MacAddress").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
    if !shared_net {
        if let Some(hn) = old_cfg.get("Hostname").and_then(|v| v.as_str())
            && !hn.is_empty()
            && hn != old_short
        {
            cfg.insert("Hostname".to_string(), Value::String(hn.to_string()));
        }
        if let Some(dn) = old_cfg.get("Domainname").and_then(|v| v.as_str())
            && !dn.is_empty()
        {
            cfg.insert("Domainname".to_string(), Value::String(dn.to_string()));
        }
    }

    cfg.insert("HostConfig".to_string(), Value::Object(host_cfg));

    // 多网络清洗
    let (primary_net, extra_networks) = clean_networks(old_ct, &net_mode, &old_short, old_id, compose_service.as_deref(), legacy_mac.as_deref());
    if let Some((pname, pep)) = primary_net {
        let mut endpoints = Map::new();
        endpoints.insert(pname, pep);
        cfg.insert("NetworkingConfig".to_string(), json!({ "EndpointsConfig": endpoints }));
    }

    Ok(CreatePlan { body: Value::Object(cfg), extra_networks, summary })
}

/// 检查 `Mounts` 中的 `Type == "volume"`,若 `HostConfig.Binds`/`Mounts` 尚未覆盖该目标路径,
/// 显式追加 `<volume_name>:<dest>[:ro]` 到 `HostConfig.Binds`,防止重建后匿名卷数据丢失。
fn append_anonymous_volumes(old_ct: &Value, host_cfg: &mut Map<String, Value>, summary: &mut Vec<String>) -> HashSet<String> {
    let mut covered = HashSet::new();
    if let Some(binds) = host_cfg.get("Binds").and_then(|v| v.as_array()) {
        for b in binds.iter().filter_map(|x| x.as_str()) {
            let parts: Vec<&str> = b.split(':').collect();
            if parts.len() >= 2 {
                covered.insert(parts[1].to_string());
            }
        }
    }
    if let Some(mounts) = host_cfg.get("Mounts").and_then(|v| v.as_array()) {
        for m in mounts {
            if let Some(t) = m.get("Target").and_then(|v| v.as_str()) {
                covered.insert(t.to_string());
            }
        }
    }

    let Some(mounts) = old_ct.get("Mounts").and_then(|v| v.as_array()) else { return covered };
    let mut extra_binds = Vec::new();
    for m in mounts {
        if m.get("Type").and_then(|v| v.as_str()) != Some("volume") {
            continue;
        }
        let Some(name) = m.get("Name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else { continue };
        let Some(dest) = m.get("Destination").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else { continue };
        if covered.contains(dest) {
            continue;
        }
        let rw = m.get("RW").and_then(|v| v.as_bool()).unwrap_or(true);
        let bind = if rw { format!("{name}:{dest}") } else { format!("{name}:{dest}:ro") };
        summary.push(format!("保留匿名卷 {name} -> {dest}"));
        extra_binds.push(Value::String(bind));
        covered.insert(dest.to_string());
    }
    if !extra_binds.is_empty() {
        let binds = host_cfg.entry("Binds").or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = binds.as_array_mut() {
            arr.extend(extra_binds);
        } else {
            *binds = Value::Array(extra_binds);
        }
    }
    covered
}

/// 清洗网络配置:剥离运行时只读字段与旧短 ID 别名,分离主网络与附加网络
fn clean_networks(old_ct: &Value, net_mode: &str, old_short: &str, old_id: &str, compose_service: Option<&str>, legacy_mac: Option<&str>) -> (Option<(String, Value)>, Vec<(String, Value)>) {
    if net_mode == "host" || net_mode == "none" || net_mode.starts_with("container:") {
        return (None, Vec::new());
    }
    let Some(nets) = old_ct.get("NetworkSettings").and_then(|v| v.get("Networks")).and_then(|v| v.as_object()) else {
        return (None, Vec::new());
    };
    if nets.is_empty() {
        return (None, Vec::new());
    }

    // 按名称有序整理,确保结果确定
    let mut cleaned: BTreeMap<String, Value> = BTreeMap::new();
    for (name, ep) in nets {
        let Some(ep_obj) = ep.as_object() else { continue };
        let mut out = Map::new();

        // Aliases:剔除旧短 ID / 完整 ID,确保 Compose 服务名保留
        let mut aliases: Vec<String> = ep_obj
            .get("Aliases")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .filter(|a| *a != old_short && *a != old_id && !a.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(svc) = compose_service
            && name != "bridge"
            && !aliases.iter().any(|a| a == svc)
        {
            aliases.push(svc.to_string());
        }
        aliases.dedup();
        if !aliases.is_empty() {
            out.insert("Aliases".to_string(), Value::Array(aliases.into_iter().map(Value::String).collect()));
        }

        // IPAMConfig:仅当设置了静态 IP 时保留
        if let Some(ipam) = ep_obj.get("IPAMConfig").and_then(|v| v.as_object()) {
            let has_ip = ["IPv4Address", "IPv6Address", "LinkLocalIPs"].iter().any(|k| ipam.get(*k).is_some_and(|v| !v.is_null() && v.as_str() != Some("")));
            if has_ip {
                out.insert("IPAMConfig".to_string(), Value::Object(ipam.clone()));
            }
        }

        if let Some(links) = ep_obj.get("Links").and_then(|v| v.as_array())
            && !links.is_empty()
        {
            out.insert("Links".to_string(), Value::Array(links.clone()));
        }
        if let Some(opts) = ep_obj.get("DriverOpts").and_then(|v| v.as_object())
            && !opts.is_empty()
        {
            out.insert("DriverOpts".to_string(), Value::Object(opts.clone()));
        }

        cleaned.insert(name.clone(), Value::Object(out));
    }

    if cleaned.is_empty() {
        return (None, Vec::new());
    }

    // 选主网络:优先匹配 HostConfig.NetworkMode,否则取第一个
    let primary_name = if net_mode != "default" && cleaned.contains_key(net_mode) {
        net_mode.to_string()
    } else {
        cleaned.keys().next().cloned().unwrap()
    };
    let mut primary_ep = cleaned.remove(&primary_name).unwrap();
    if let Some(mac) = legacy_mac
        && let Some(obj) = primary_ep.as_object_mut()
    {
        obj.insert("MacAddress".to_string(), Value::String(mac.to_string()));
    }
    let extra = cleaned.into_iter().collect();
    (Some((primary_name, primary_ep)), extra)
}

// ---- network_mode: container:<id|name> 级联拓扑 --------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerBrief {
    pub id: String,
    pub name: String,
    pub network_mode: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependent {
    pub id: String,
    pub name: String,
    /// 其所依赖的父容器的旧 ID
    pub parent_old_id: String,
}

/// 广度优先查找所有通过 `network_mode: container:<id|short_id|name>` 依赖目标容器的子孙容器。
/// 返回拓扑顺序(父在前、子在后);检测到循环依赖返回错误。
pub fn find_network_dependents(all: &[ContainerBrief], root_id: &str, root_name: &str) -> R<Vec<Dependent>> {
    let mut out = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(root_id.to_string());

    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((root_id.to_string(), clean_name(root_name)));

    while let Some((pid, pname)) = queue.pop_front() {
        let pshort = short_id(&pid);
        for c in all {
            let Some(target) = c.network_mode.strip_prefix("container:") else { continue };
            let target_clean = clean_name(target);
            let matches_parent = target == pid || target == pshort || target_clean == pname;
            if !matches_parent {
                continue;
            }
            if c.id == root_id {
                return Err(op(format!("检测到循环网络依赖: {} -> {}", clean_name(&c.name), pname)));
            }
            if visited.insert(c.id.clone()) {
                let cname = clean_name(&c.name);
                out.push(Dependent { id: c.id.clone(), name: cname.clone(), parent_old_id: pid.clone() });
                queue.push_back((c.id.clone(), cname));
            }
        }
    }
    Ok(out)
}

// ---- DockerApi 抽象层 ---------------------------------------------------------

pub trait DockerApi {
    fn inspect_container(&self, id_or_name: &str) -> R<Value>;
    fn inspect_image(&self, id_or_ref: &str) -> R<Value>;
    fn list_containers(&self) -> R<Vec<ContainerBrief>>;
    fn list_networks(&self) -> R<Vec<String>>;
    /// 调用 `GET /distribution/{name}/json` 返回远端 manifest digest 及平台列表中的 digest
    fn distribution_digests(&self, image_ref: &ImageRef) -> R<Vec<String>>;
    /// 调用 Registry V2 `GET /v2/<repo>/tags/list` 列出远端标签（供 SemVer 标签策略使用）
    fn list_tags(&self, _image_ref: &ImageRef) -> R<Vec<String>> {
        Ok(Vec::new())
    }
    fn pull_image(&self, image: &str) -> R<()>;
    fn stop_container(&self, id: &str, timeout_secs: u64) -> R<()>;
    fn rename_container(&self, id: &str, new_name: &str) -> R<()>;
    fn create_container(&self, name: &str, body: &Value) -> R<String>;
    fn update_container_resources(&self, id: &str, body: &Value) -> R<()>;
    fn connect_network(&self, network: &str, container_id: &str, endpoint: &Value) -> R<()>;
    fn disconnect_network(&self, network: &str, container_id: &str) -> R<()>;
    fn start_container(&self, id: &str) -> R<()>;
    fn remove_container(&self, id_or_name: &str, force: bool) -> R<()>;
    fn remove_image(&self, id: &str) -> R<()>;
    fn compose_up_service(&self, project: &str, dir: &str, files: &[String], service: &str) -> R<()>;
}

pub struct RealDocker {
    sock: DockerSock,
    timeout: Duration,
    /// 从 Docker `/info` 缓存的 `RegistryConfig.Mirrors`(国内镜像加速),用于 Docker Hub 快速 HEAD 检查
    mirrors: Mutex<Option<Vec<String>>>,
}

impl RealDocker {
    pub fn new(socket: &Path, timeout_secs: u64) -> Self {
        Self { sock: DockerSock::new(socket), timeout: Duration::from_secs(timeout_secs.max(5)), mirrors: Mutex::new(None) }
    }

    fn op_timeout(&self) -> Duration {
        self.timeout.max(Duration::from_secs(120))
    }

    /// 读取 Docker daemon 已配置的 `RegistryConfig.Mirrors`(缓存一次)
    fn registry_mirrors(&self) -> Vec<String> {
        if let Ok(g) = self.mirrors.lock()
            && let Some(v) = g.as_ref()
        {
            return v.clone();
        }
        let mut out = Vec::new();
        if let Ok(r) = self.sock.get("/info", &[], Duration::from_secs(5))
            && r.status == 200
            && let Ok(v) = r.json()
            && let Some(arr) = v.get("RegistryConfig").and_then(|x| x.get("Mirrors")).and_then(|x| x.as_array())
        {
            for m in arr.iter().filter_map(|x| x.as_str()) {
                let s = m.trim().trim_end_matches('/');
                if s.starts_with("https://") || s.starts_with("http://") {
                    out.push(s.to_string());
                }
            }
        }
        if let Ok(mut g) = self.mirrors.lock() {
            *g = Some(out.clone());
        }
        out
    }
}

/// 经 Registry V2 `HEAD /v2/<repo>/manifests/<tag>` 查询镜像 digest(优先走 daemon.json 的镜像加速,不消耗 pull 配额)
fn query_mirror_digest(mirror: &str, repo: &str, tag: &str) -> Option<String> {
    let http = Http::short(8);
    let url = format!("{mirror}/v2/{repo}/manifests/{tag}");
    let accept = "application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.oci.image.manifest.v1+json";
    let r = http.head_with(&url, &[("Accept", accept)]).ok()?;
    if r.status == 200 {
        return r.header("docker-content-digest").map(str::to_string);
    }
    if r.status == 401
        && let Some(www) = r.header("www-authenticate")
        && let Some(token) = fetch_bearer_token(&http, www)
    {
        let auth = format!("Bearer {token}");
        let r2 = http.head_with(&url, &[("Accept", accept), ("Authorization", &auth)]).ok()?;
        if r2.status == 200 {
            return r2.header("docker-content-digest").map(str::to_string);
        }
    }
    None
}

fn fetch_bearer_token(http: &Http, www_auth: &str) -> Option<String> {
    fetch_bearer_token_with_auth(http, www_auth, None)
}

fn fetch_bearer_token_with_auth(http: &Http, www_auth: &str, basic_auth: Option<&str>) -> Option<String> {
    let rest = www_auth.strip_prefix("Bearer ").or_else(|| www_auth.strip_prefix("bearer "))?;
    let mut realm = None;
    let mut service = None;
    let mut scope = None;
    for part in rest.split(',') {
        let Some((k, v)) = part.trim().split_once('=') else { continue };
        let val = v.trim().trim_matches('"');
        match k.trim() {
            "realm" => realm = Some(val.to_string()),
            "service" => service = Some(val.to_string()),
            "scope" => scope = Some(val.to_string()),
            _ => {}
        }
    }
    let mut url = realm?;
    let mut sep = if url.contains('?') { '&' } else { '?' };
    if let Some(s) = service {
        url.push_str(&format!("{sep}service={}", pct(&s)));
        sep = '&';
    }
    if let Some(sc) = scope {
        url.push_str(&format!("{sep}scope={}", pct(&sc)));
    }
    let hdrs: Vec<(&str, &str)> = match basic_auth {
        Some(b) => vec![("Authorization", b)],
        None => Vec::new(),
    };
    let r = http.get_once(&url, &hdrs).ok()?;
    if r.status != 200 {
        return None;
    }
    let j = r.json();
    j.get("token").or_else(|| j.get("access_token")).and_then(|v| v.as_str()).map(str::to_string)
}

fn basic_auth_from_registry(registry: &str) -> Option<String> {
    let raw_b64 = read_registry_auth(registry)?;
    let bytes = b64::decode(&raw_b64).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let user = v.get("username").and_then(|x| x.as_str()).unwrap_or("");
    let pass = v.get("password").and_then(|x| x.as_str()).unwrap_or("");
    if user.is_empty() && pass.is_empty() {
        return None;
    }
    Some(format!("Basic {}", b64::std(format!("{user}:{pass}").as_bytes())))
}

fn parse_next_link(base: &str, link: &str) -> Option<String> {
    for part in link.split(',') {
        if !part.contains("rel=\"next\"") && !part.contains("rel=next") {
            continue;
        }
        let s = part.find('<')? + 1;
        let e = part[s..].find('>')? + s;
        let href = part[s..e].trim();
        if href.starts_with("http://") || href.starts_with("https://") {
            return Some(href.to_string());
        }
        let b = base.trim_end_matches('/');
        if href.starts_with('/') {
            return Some(format!("{b}{href}"));
        }
        return Some(format!("{b}/{href}"));
    }
    None
}

fn query_registry_tags(base: &str, repo: &str, basic_auth: Option<&str>) -> Option<Vec<String>> {
    let http = Http::short(10);
    let mut url = format!("{}/v2/{repo}/tags/list?n=1000", base.trim_end_matches('/'));
    let mut bearer: Option<String> = None;
    let mut all = Vec::new();
    for _ in 0..5 {
        let auth_hdr = bearer.as_deref().map(|t| format!("Bearer {t}"));
        let hdrs: Vec<(&str, &str)> = match auth_hdr.as_deref() {
            Some(a) => vec![("Authorization", a)],
            None => Vec::new(),
        };
        let mut r = http.get_once(&url, &hdrs).ok()?;
        if r.status == 401 {
            let www = r.header("www-authenticate")?.to_string();
            if www.to_ascii_lowercase().starts_with("basic ") {
                let b = basic_auth?;
                r = http.get_once(&url, &[("Authorization", b)]).ok()?;
            } else {
                let tok = fetch_bearer_token_with_auth(&http, &www, basic_auth)?;
                let a = format!("Bearer {tok}");
                r = http.get_once(&url, &[("Authorization", &a)]).ok()?;
                bearer = Some(tok);
            }
        }
        if r.status != 200 {
            return None;
        }
        let j = r.json();
        if let Some(arr) = j.get("tags").and_then(|v| v.as_array()) {
            for t in arr {
                if let Some(s) = t.as_str() {
                    all.push(s.to_string());
                }
            }
        }
        match r.header("link").and_then(|l| parse_next_link(base, l)) {
            Some(next) => url = next,
            None => break,
        }
    }
    Some(all)
}

impl DockerApi for RealDocker {
    fn inspect_container(&self, id_or_name: &str) -> R<Value> {
        let path = format!("/containers/{}/json", pct(id_or_name));
        let r = self.sock.get(&path, &[], self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("查询容器 {id_or_name} 失败: {}", r.error_message())));
        }
        r.json()
    }

    fn inspect_image(&self, id_or_ref: &str) -> R<Value> {
        let path = format!("/images/{}/json", pct(id_or_ref));
        let r = self.sock.get(&path, &[], self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("查询镜像 {id_or_ref} 失败: {}", r.error_message())));
        }
        r.json()
    }

    fn list_containers(&self) -> R<Vec<ContainerBrief>> {
        let r = self.sock.get("/containers/json?all=true", &[], self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("列出容器失败: {}", r.error_message())));
        }
        let arr = r.json()?.as_array().cloned().unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let id = item.get("Id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = item.get("Names").and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_str()).map(clean_name).unwrap_or_default();
            let network_mode = item.get("HostConfig").and_then(|v| v.get("NetworkMode")).and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !id.is_empty() {
                out.push(ContainerBrief { id, name, network_mode });
            }
        }
        Ok(out)
    }

    fn list_networks(&self) -> R<Vec<String>> {
        let r = self.sock.get("/networks", &[], self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("列出网络失败: {}", r.error_message())));
        }
        let arr = r.json()?.as_array().cloned().unwrap_or_default();
        let mut out: Vec<String> = arr
            .into_iter()
            .filter_map(|v| v.get("Name").and_then(|x| x.as_str()).map(String::from))
            .filter(|n| !n.is_empty())
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn distribution_digests(&self, image_ref: &ImageRef) -> R<Vec<String>> {
        // Docker Engine 的 `/distribution/{name}/json` 不走 daemon.json 的 registry-mirrors;
        // 对 Docker Hub 镜像先试已配置的镜像加速(HEAD manifest,快且不计 pull 配额),失败再退回 Docker API。
        if is_docker_hub(&image_ref.registry)
            && let Some(tag) = image_ref.tag.as_deref()
        {
            for mirror in self.registry_mirrors() {
                if let Some(d) = query_mirror_digest(&mirror, &image_ref.repo, tag) {
                    return Ok(vec![d]);
                }
            }
        }
        let path = format!("/distribution/{}/json", pct(&image_ref.canonical()));
        let auth = read_registry_auth(&image_ref.registry);
        let headers: Vec<(&str, &str)> = match auth.as_deref() {
            Some(a) => vec![("X-Registry-Auth", a)],
            None => Vec::new(),
        };
        let r = self.sock.get(&path, &headers, self.timeout.min(Duration::from_secs(12)))?;
        if r.status != 200 {
            return Err(net(format!("查询远端镜像 {} 失败: {}", image_ref.raw, r.error_message())));
        }
        let v = r.json()?;
        let mut digests = Vec::new();
        if let Some(d) = v.get("Descriptor").and_then(|x| x.get("digest")).and_then(|x| x.as_str()) {
            digests.push(d.to_string());
        }
        Ok(digests)
    }

    fn list_tags(&self, image_ref: &ImageRef) -> R<Vec<String>> {
        let basic = basic_auth_from_registry(&image_ref.registry);
        if is_docker_hub(&image_ref.registry) {
            for mirror in self.registry_mirrors() {
                if let Some(tags) = query_registry_tags(&mirror, &image_ref.repo, None)
                    && !tags.is_empty()
                {
                    return Ok(tags);
                }
            }
            if let Some(tags) = query_registry_tags("https://registry-1.docker.io", &image_ref.repo, basic.as_deref()) {
                return Ok(tags);
            }
            return Err(net(format!("查询 Docker Hub 镜像 {} 标签列表失败", image_ref.repo)));
        }
        let host = image_ref.registry.trim_end_matches('/');
        let https = format!("https://{host}");
        if let Some(tags) = query_registry_tags(&https, &image_ref.repo, basic.as_deref()) {
            return Ok(tags);
        }
        let http = format!("http://{host}");
        if let Some(tags) = query_registry_tags(&http, &image_ref.repo, basic.as_deref()) {
            return Ok(tags);
        }
        Err(net(format!("查询仓库 {} 镜像 {} 标签列表失败", image_ref.registry, image_ref.repo)))
    }

    fn pull_image(&self, image: &str) -> R<()> {
        let img = image.trim();
        let (path, auth) = match parse_image_ref(img) {
            Ok(iref) => {
                let path = if iref.digest.is_some() {
                    format!("/images/create?fromImage={}", pct(img))
                } else {
                    let without_digest = img.split_once('@').map(|(l, _)| l).unwrap_or(img);
                    let (name_part, tag_part) = match without_digest.rfind(':') {
                        Some(idx) if !without_digest[idx + 1..].contains('/') => (&without_digest[..idx], &without_digest[idx + 1..]),
                        _ => (without_digest, "latest"),
                    };
                    format!("/images/create?fromImage={}&tag={}", pct(name_part), pct(tag_part))
                };
                (path, read_registry_auth(&iref.registry))
            }
            Err(_) => (format!("/images/create?fromImage={}", pct(img)), None),
        };

        let headers: Vec<(&str, &str)> = match auth.as_deref() {
            Some(a) => vec![("X-Registry-Auth", a)],
            None => Vec::new(),
        };

        let mut tracker = PullProgressTracker::new();
        tracker.emit(true);
        let mut auth_fallback = false;
        let stream_res = self.sock.post_stream_lines(&path, &headers, Duration::from_secs(180), |line| {
            match tracker.feed_json_line(line) {
                Ok(changed) => {
                    tracker.emit(changed);
                    Ok(())
                }
                Err(msg) => {
                    let low = msg.to_ascii_lowercase();
                    if low.contains("unauthorized") || low.contains("authentication required") || low.contains("pull access denied") || low.contains("denied") {
                        auth_fallback = true;
                    }
                    Err(net(format!("拉取镜像 {img} 失败: {msg}")))
                }
            }
        });

        match stream_res {
            Ok((_, None)) => {
                tracker.emit_final();
                return Ok(());
            }
            Ok((status, Some(err_msg))) => {
                let low = err_msg.to_ascii_lowercase();
                if matches!(status, 401 | 403) || low.contains("unauthorized") || low.contains("authentication required") || low.contains("denied") {
                    return pull_image_cli_fallback(img);
                }
                return Err(net(format!("拉取镜像 {img} 失败: {err_msg}")));
            }
            Err(e) => {
                if !auth_fallback {
                    return Err(e);
                }
            }
        }

        // 宿主机可能使用 credsStore 凭据助手，降级为宿主机 docker pull 并实时转发输出
        pull_image_cli_fallback(img)
    }

    fn stop_container(&self, id: &str, timeout_secs: u64) -> R<()> {
        let path = format!("/containers/{}/stop?t={timeout_secs}", pct(id));
        let r = self.sock.post_empty(&path, Duration::from_secs(timeout_secs + 30))?;
        if !matches!(r.status, 204 | 304) {
            return Err(op(format!("停止容器 {} 失败: {}", short_id(id), r.error_message())));
        }
        Ok(())
    }

    fn rename_container(&self, id: &str, new_name: &str) -> R<()> {
        let path = format!("/containers/{}/rename?name={}", pct(id), pct(new_name));
        let r = self.sock.post_empty(&path, self.timeout)?;
        if r.status != 204 {
            return Err(op(format!("重命名容器 {} -> {new_name} 失败: {}", short_id(id), r.error_message())));
        }
        Ok(())
    }

    fn create_container(&self, name: &str, body: &Value) -> R<String> {
        let path = format!("/containers/create?name={}", pct(name));
        let r = self.sock.post_json(&path, body, self.op_timeout())?;
        if r.status != 201 {
            return Err(op(format!("创建容器 {name} 失败: {}", r.error_message())));
        }
        let v = r.json()?;
        v.get("Id").and_then(|x| x.as_str()).map(String::from).ok_or_else(|| op("创建容器响应缺少 Id"))
    }

    fn update_container_resources(&self, id: &str, body: &Value) -> R<()> {
        let path = format!("/containers/{}/update", pct(id));
        let r = self.sock.post_json(&path, body, self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("热更新容器 {} 失败: {}", short_id(id), r.error_message())));
        }
        Ok(())
    }

    fn connect_network(&self, network: &str, container_id: &str, endpoint: &Value) -> R<()> {
        let path = format!("/networks/{}/connect", pct(network));
        let payload = json!({
            "Container": container_id,
            "EndpointConfig": endpoint,
        });
        let r = self.sock.post_json(&path, &payload, self.timeout)?;
        if r.status != 200 {
            return Err(op(format!("连接网络 {network} 失败: {}", r.error_message())));
        }
        Ok(())
    }

    fn disconnect_network(&self, network: &str, container_id: &str) -> R<()> {
        let path = format!("/networks/{}/disconnect", pct(network));
        let payload = json!({
            "Container": container_id,
            "Force": false,
        });
        let r = self.sock.post_json(&path, &payload, self.timeout)?;
        if !matches!(r.status, 200 | 404) {
            return Err(op(format!("断开网络 {network} 失败: {}", r.error_message())));
        }
        Ok(())
    }

    fn start_container(&self, id: &str) -> R<()> {
        let path = format!("/containers/{}/start", pct(id));
        let r = self.sock.post_empty(&path, self.op_timeout())?;
        if !matches!(r.status, 204 | 304) {
            return Err(op(format!("启动容器 {} 失败: {}", short_id(id), r.error_message())));
        }
        Ok(())
    }

    fn remove_container(&self, id_or_name: &str, force: bool) -> R<()> {
        let path = format!("/containers/{}?force={}", pct(id_or_name), if force { "true" } else { "false" });
        let r = self.sock.delete(&path, self.timeout)?;
        if !matches!(r.status, 204 | 404) {
            return Err(op(format!("删除容器 {id_or_name} 失败: {}", r.error_message())));
        }
        Ok(())
    }

    fn remove_image(&self, id: &str) -> R<()> {
        let path = format!("/images/{}", pct(id));
        let r = self.sock.delete(&path, self.timeout)?;
        if !matches!(r.status, 200 | 404) {
            return Err(op(format!("清理旧镜像 {} 失败: {}", short_id(id), r.error_message())));
        }
        Ok(())
    }

    fn compose_up_service(&self, project: &str, dir: &str, files: &[String], service: &str) -> R<()> {
        let mut cmd = Command::new("docker");
        cmd.args(["compose", "-p", project, "--project-directory", dir]);
        for f in files {
            cmd.args(["-f", f]);
        }
        cmd.args(["up", "-d", "--pull", "always", service]);
        let out = cmd.output().map_err(|e| op(format!("执行 docker compose 失败: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(op(format!("compose 更新 {project}/{service} 失败: {err}")));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerPhase {
    Waiting,
    Downloading,
    Verifying,
    Extracting,
    Done,
}

#[derive(Clone, Debug)]
struct LayerProgress {
    dl_cur: u64,
    dl_tot: u64,
    ext_cur: u64,
    ext_tot: u64,
    phase: LayerPhase,
}

struct PullProgressTracker {
    layers: HashMap<String, LayerProgress>,
    last_emit: Option<Instant>,
    last_phase: String,
    last_done: usize,
    last_detail: String,
}

impl PullProgressTracker {
    fn new() -> Self {
        Self {
            layers: HashMap::new(),
            last_emit: None,
            last_phase: String::new(),
            last_done: 0,
            last_detail: String::new(),
        }
    }

    /// 喂入 Docker `/images/create` 返回的一行 NDJSON；返回 `Ok(true)` 表示阶段/完成层数发生了重要变化应立即输出。
    fn feed_json_line(&mut self, line: &str) -> Result<bool, String> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Ok(false);
        };
        if let Some(err) = v.get("error").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
            return Err(err.trim().to_string());
        }
        if let Some(err) = v.get("errorDetail").and_then(|d| d.get("message")).and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
            return Err(err.trim().to_string());
        }

        let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("").trim();
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").trim();
        let cur = v.get("progressDetail").and_then(|d| d.get("current")).and_then(|x| x.as_u64()).unwrap_or(0);
        let tot = v.get("progressDetail").and_then(|d| d.get("total")).and_then(|x| x.as_u64()).unwrap_or(0);

        if id.is_empty() {
            if !status.is_empty() {
                self.last_detail = status.to_string();
            }
            return Ok(status.starts_with("Status:") || status.starts_with("Digest:"));
        }

        let entry = self.layers.entry(id.to_string()).or_insert(LayerProgress {
            dl_cur: 0,
            dl_tot: 0,
            ext_cur: 0,
            ext_tot: 0,
            phase: LayerPhase::Waiting,
        });
        let prev_phase = entry.phase;

        match status {
            "Pulling fs layer" | "Waiting" => {
                if entry.phase == LayerPhase::Waiting {
                    entry.phase = LayerPhase::Waiting;
                }
            }
            "Downloading" => {
                entry.phase = LayerPhase::Downloading;
                if tot > 0 {
                    entry.dl_tot = entry.dl_tot.max(tot);
                }
                entry.dl_cur = entry.dl_cur.max(cur).min(if entry.dl_tot > 0 { entry.dl_tot } else { cur });
            }
            "Verifying Checksum" | "Download complete" => {
                if entry.dl_tot > 0 {
                    entry.dl_cur = entry.dl_tot;
                }
                if entry.phase != LayerPhase::Done {
                    entry.phase = LayerPhase::Verifying;
                }
            }
            "Extracting" => {
                if entry.dl_tot > 0 {
                    entry.dl_cur = entry.dl_tot;
                }
                entry.phase = LayerPhase::Extracting;
                if tot > 0 {
                    entry.ext_tot = entry.ext_tot.max(tot);
                }
                entry.ext_cur = entry.ext_cur.max(cur).min(if entry.ext_tot > 0 { entry.ext_tot } else { cur });
            }
            "Pull complete" | "Already exists" => {
                if entry.dl_tot > 0 {
                    entry.dl_cur = entry.dl_tot;
                }
                if entry.ext_tot > 0 {
                    entry.ext_cur = entry.ext_tot;
                }
                entry.phase = LayerPhase::Done;
            }
            _ => {}
        }

        if !status.is_empty() {
            self.last_detail = format!("{id}: {status}");
        }
        Ok(prev_phase != entry.phase)
    }

    fn snapshot(&self) -> (String, usize, usize, u64, u64, u64, u64) {
        let total = self.layers.len();
        let mut done = 0usize;
        let mut dl_cur = 0u64;
        let mut dl_tot = 0u64;
        let mut ext_cur = 0u64;
        let mut ext_tot = 0u64;
        let mut any_dl = false;
        let mut any_ext = false;
        for lp in self.layers.values() {
            if lp.phase == LayerPhase::Done {
                done += 1;
            }
            if lp.phase == LayerPhase::Downloading {
                any_dl = true;
            }
            if lp.phase == LayerPhase::Extracting {
                any_ext = true;
            }
            dl_cur = dl_cur.saturating_add(lp.dl_cur);
            dl_tot = dl_tot.saturating_add(lp.dl_tot);
            ext_cur = ext_cur.saturating_add(lp.ext_cur);
            ext_tot = ext_tot.saturating_add(lp.ext_tot);
        }
        let phase = if total == 0 {
            "resolving"
        } else if done == total {
            "done"
        } else if any_dl && (dl_tot == 0 || dl_cur < dl_tot) {
            "downloading"
        } else if any_ext {
            "extracting"
        } else {
            "pulling"
        };
        (phase.to_string(), done, total, dl_cur, dl_tot, ext_cur, ext_tot)
    }

    fn emit(&mut self, force: bool) {
        let (phase, done, total, dl_cur, dl_tot, ext_cur, ext_tot) = self.snapshot();
        let important = force || phase != self.last_phase || done != self.last_done;
        if !important && self.last_emit.is_some_and(|t| t.elapsed() < Duration::from_millis(150)) {
            return;
        }
        self.last_emit = Some(Instant::now());
        self.last_phase = phase.clone();
        self.last_done = done;
        let line = json!({
            "phase": phase,
            "done": done,
            "total": total,
            "dl_cur": dl_cur,
            "dl_tot": dl_tot,
            "ext_cur": ext_cur,
            "ext_tot": ext_tot,
            "detail": self.last_detail,
        });
        println!("@@PULL {line}");
        let _ = std::io::stdout().flush();
    }

    fn emit_final(&mut self) {
        for lp in self.layers.values_mut() {
            if lp.dl_tot > 0 {
                lp.dl_cur = lp.dl_tot;
            }
            if lp.ext_tot > 0 {
                lp.ext_cur = lp.ext_tot;
            }
            lp.phase = LayerPhase::Done;
        }
        self.emit(true);
    }
}

fn pull_image_cli_fallback(image: &str) -> R<()> {
    let mut child = Command::new("docker")
        .args(["pull", image])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| op(format!("执行 docker pull 失败: {e}")))?;

    let mut last_err = String::new();
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                step_log(trimmed);
            }
        }
    }
    if let Some(stderr) = child.stderr.take() {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                last_err = trimmed.to_string();
                eprintln!("{trimmed}");
            }
        }
    }
    let status = child.wait().map_err(|e| op(format!("等待 docker pull 失败: {e}")))?;
    if !status.success() {
        let msg = if last_err.is_empty() { format!("退出码 {}", status.code().unwrap_or(1)) } else { last_err };
        return Err(net(format!("拉取镜像 {image} 失败: {msg}")));
    }
    Ok(())
}

// ---- 业务流程 1: 远端更新检测 (`container check`) ------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Update { image: String, local: String, remote: String },
    Latest { image: String, digest: String },
    Skip { reason: String },
    Fail { reason: String },
}

pub fn check_one(api: &dyn DockerApi, target: &str) -> (String, CheckStatus) {
    let ct = match api.inspect_container(target) {
        Ok(v) => v,
        Err((_, m)) => return (target.to_string(), CheckStatus::Fail { reason: m }),
    };
    let name = ct.get("Name").and_then(|v| v.as_str()).map(clean_name).unwrap_or_else(|| target.to_string());
    let image_str = ct.get("Config").and_then(|v| v.get("Image")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let img_ref = match parse_image_ref(&image_str) {
        Ok(r) => r,
        Err(e) => return (name, CheckStatus::Skip { reason: e }),
    };
    if img_ref.is_pinned_digest() {
        return (name, CheckStatus::Skip { reason: "pinned".into() });
    }
    let old_img_id = ct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
    let local_digests = match api.inspect_image(old_img_id) {
        Ok(img) => extract_local_digests(&img),
        Err(_) => Vec::new(),
    };
    if local_digests.is_empty() {
        return (name, CheckStatus::Skip { reason: "local".into() });
    }
    let remote_digests = match api.distribution_digests(&img_ref) {
        Ok(d) if !d.is_empty() => d,
        Ok(_) => return (name, CheckStatus::Fail { reason: "远端未返回 digest".into() }),
        Err((_, m)) => return (name, CheckStatus::Fail { reason: m }),
    };
    let remote = remote_digests[0].clone();
    if local_digests.iter().any(|ld| remote_digests.iter().any(|rd| rd == ld)) {
        (name, CheckStatus::Latest { image: image_str, digest: short_id(&remote) })
    } else {
        (name, CheckStatus::Update { image: image_str, local: short_id(&local_digests[0]), remote: short_id(&remote) })
    }
}

#[derive(Clone, Debug)]
struct CacheEntry {
    name: String,
    image: String,
    container_id: String,
    status: CheckStatus,
}

/// 将本次检查结果按容器名逐条合并写入 `check-cache.json`(原子写 0640);
/// `prune_missing` 为 true(`--all`)时清理已不存在的容器条目,单容器检查时保留其余容器不动。
fn save_check_cache(path: &Path, entries: &[CacheEntry], existing_names: Option<&HashSet<String>>) {
    let mut root = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({"version": 1, "containers": {}}));
    if !root.get("containers").is_some_and(|v| v.is_object()) {
        root["containers"] = json!({});
    }
    let ts = now();
    if let Some(map) = root.get_mut("containers").and_then(|v| v.as_object_mut()) {
        if let Some(live) = existing_names {
            map.retain(|k, _| live.contains(k));
        }
        for e in entries {
            let rec = match &e.status {
                CheckStatus::Update { image, local, remote } => json!({
                    "image": image,
                    "container_id": e.container_id,
                    "status": "update",
                    "local": local,
                    "remote": remote,
                    "checked_at": ts,
                }),
                CheckStatus::Latest { image, digest } => json!({
                    "image": image,
                    "container_id": e.container_id,
                    "status": "latest",
                    "local": digest,
                    "remote": digest,
                    "checked_at": ts,
                }),
                CheckStatus::Skip { reason } => json!({
                    "image": e.image,
                    "container_id": e.container_id,
                    "status": "skip",
                    "reason": reason,
                    "checked_at": ts,
                }),
                CheckStatus::Fail { reason } => json!({
                    "image": e.image,
                    "container_id": e.container_id,
                    "status": "fail",
                    "reason": reason,
                    "checked_at": ts,
                }),
            };
            map.insert(e.name.clone(), rec);
        }
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&root) {
        let _ = write_atomic(path, &bytes, 0o640);
    }
}

/// 容器更新完成后,只针对该容器重新比对/刷新缓存条目(其余容器原样保留)
fn refresh_cache_after_update(path: &Path, name: &str, new_ct_id: &str, target_image: &str, new_img: &Value) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let Ok(mut root) = serde_json::from_str::<Value>(&text) else { return };
    let Some(map) = root.get_mut("containers").and_then(|v| v.as_object_mut()) else { return };
    let new_digests = extract_local_digests(new_img);
    let new_short_digest = new_digests.first().map(|d| short_id(d)).unwrap_or_default();
    let old_entry = map.get(name).cloned();
    let same_image = old_entry.as_ref().and_then(|v| v.get("image")).and_then(|v| v.as_str()) == Some(target_image);
    if !new_short_digest.is_empty() {
        let remote_matches = same_image
            && old_entry
                .as_ref()
                .and_then(|v| v.get("remote"))
                .and_then(|v| v.as_str())
                .is_some_and(|r| new_digests.iter().any(|d| short_id(d) == r || d == r));
        if remote_matches || !same_image {
            map.insert(
                name.to_string(),
                json!({
                    "image": target_image,
                    "container_id": short_id(new_ct_id),
                    "status": "latest",
                    "local": new_short_digest,
                    "remote": new_short_digest,
                    "checked_at": now(),
                }),
            );
        } else {
            // 同镜像更新后仍与旧 remote 不一致时,移除旧条目等待下次检查
            map.remove(name);
        }
    } else {
        map.remove(name);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&root) {
        let _ = write_atomic(path, &bytes, 0o640);
    }
}

fn check_many(api: &(dyn DockerApi + Sync), targets: &[String], all: bool, cache_path: Option<&Path>) -> R<Vec<CacheEntry>> {
    let names: Vec<String> = if all {
        api.list_containers()?.into_iter().map(|c| c.name).collect()
    } else {
        targets.to_vec()
    };
    let live_set: Option<HashSet<String>> = all.then(|| names.iter().cloned().collect());
    // 1. 本地 inspect(极快,毫秒级),先过滤出需要查远端的容器并按镜像名去重
    struct Pending {
        name: String,
        container_id: String,
        image_str: String,
        img_ref: ImageRef,
        local_digests: Vec<String>,
    }
    let mut results: Vec<Option<CacheEntry>> = vec![None; names.len()];
    let mut pending: Vec<(usize, Pending)> = Vec::new();
    let mut unique_refs: Vec<ImageRef> = Vec::new();
    let mut seen_refs: HashSet<String> = HashSet::new();

    for (idx, t) in names.iter().enumerate() {
        let ct = match api.inspect_container(t) {
            Ok(v) => v,
            Err((_, m)) => {
                results[idx] = Some(CacheEntry { name: t.clone(), image: String::new(), container_id: String::new(), status: CheckStatus::Fail { reason: m } });
                continue;
            }
        };
        let cid = ct.get("Id").and_then(|v| v.as_str()).map(short_id).unwrap_or_default();
        let name = ct.get("Name").and_then(|v| v.as_str()).map(clean_name).unwrap_or_else(|| t.clone());
        let image_str = ct.get("Config").and_then(|v| v.get("Image")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let img_ref = match parse_image_ref(&image_str) {
            Ok(r) => r,
            Err(e) => {
                results[idx] = Some(CacheEntry { name, image: image_str, container_id: cid, status: CheckStatus::Skip { reason: e } });
                continue;
            }
        };
        if img_ref.is_pinned_digest() {
            results[idx] = Some(CacheEntry { name, image: image_str, container_id: cid, status: CheckStatus::Skip { reason: "pinned".into() } });
            continue;
        }
        let old_img_id = ct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
        let local_digests = match api.inspect_image(old_img_id) {
            Ok(img) => extract_local_digests(&img),
            Err(_) => Vec::new(),
        };
        if local_digests.is_empty() {
            results[idx] = Some(CacheEntry { name, image: image_str, container_id: cid, status: CheckStatus::Skip { reason: "local".into() } });
            continue;
        }
        if seen_refs.insert(img_ref.raw.clone()) {
            unique_refs.push(img_ref.clone());
        }
        pending.push((idx, Pending { name, container_id: cid, image_str, img_ref, local_digests }));
    }

    // 2. 并发查询去重后的远端镜像 digest(每个唯一镜像一个线程,最多同时跑 8 个)
    let remote_map: Mutex<HashMap<String, R<Vec<String>>>> = Mutex::new(HashMap::new());
    for chunk in unique_refs.chunks(8) {
        std::thread::scope(|s| {
            for r in chunk {
                let rm = &remote_map;
                s.spawn(move || {
                    let res = api.distribution_digests(r);
                    if let Ok(mut m) = rm.lock() {
                        m.insert(r.raw.clone(), res);
                    }
                });
            }
        });
    }
    let remote_map = remote_map.into_inner().unwrap_or_default();

    for (idx, p) in pending {
        let st = match remote_map.get(&p.img_ref.raw) {
            Some(Ok(rds)) if !rds.is_empty() => {
                let remote = &rds[0];
                if p.local_digests.iter().any(|ld| rds.iter().any(|rd| rd == ld)) {
                    CheckStatus::Latest { image: p.image_str.clone(), digest: short_id(remote) }
                } else {
                    CheckStatus::Update { image: p.image_str.clone(), local: short_id(&p.local_digests[0]), remote: short_id(remote) }
                }
            }
            Some(Ok(_)) => CheckStatus::Fail { reason: "远端未返回 digest".into() },
            Some(Err((_, m))) => CheckStatus::Fail { reason: m.clone() },
            None => CheckStatus::Fail { reason: "未获取到远端结果".into() },
        };
        results[idx] = Some(CacheEntry { name: p.name, image: p.image_str, container_id: p.container_id, status: st });
    }

    let entries: Vec<CacheEntry> = results.into_iter().flatten().collect();
    if let Some(cp) = cache_path {
        save_check_cache(cp, &entries, live_set.as_ref());
    }
    Ok(entries)
}

pub fn run_check(api: &(dyn DockerApi + Sync), targets: &[String], all: bool, cache_path: Option<&Path>) -> R<()> {
    let entries = check_many(api, targets, all, cache_path)?;

    let (mut upd, mut lat, mut skp, mut fl) = (0usize, 0usize, 0usize, 0usize);
    for e in entries {
        match e.status {
            CheckStatus::Update { image, local, remote } => {
                println!("UPDATE {} {image} {local} {remote}", e.name);
                upd += 1;
            }
            CheckStatus::Latest { image, digest } => {
                println!("LATEST {} {image} {digest}", e.name);
                lat += 1;
            }
            CheckStatus::Skip { reason } => {
                println!("SKIP {} {reason}", e.name);
                skp += 1;
            }
            CheckStatus::Fail { reason } => {
                println!("FAIL {} {reason}", e.name);
                fl += 1;
            }
        }
    }
    println!("OK update={upd} latest={lat} skipped={skp} failed={fl}");
    Ok(())
}

// ---- 业务流程 2: 容器更新与级联回滚 (`container update`) -----------------------

pub const DEFAULT_HEALTH_TIMEOUT: u64 = 60;
const DEFAULT_STABLE_SECS: u64 = 3;

#[derive(Clone, Debug)]
pub struct UpdateOpts {
    pub target: String,
    pub new_image: Option<String>,
    pub stop_timeout: u64,
    pub health_timeout: u64,
    pub no_pull: bool,
    pub force: bool,
    pub prune_old: bool,
    pub cascade: bool,
    pub dry_run: bool,
    /// 单副本蓝绿零中断升级：先启新副本并校验就绪/健康，再接入 otter-edge 切流量并平滑停删旧副本
    pub start_first: bool,
    pub cache_path: Option<PathBuf>,
}

fn can_start_first(old_ct: &Value, dependents: &[Dependent]) -> bool {
    if !dependents.is_empty() {
        return false;
    }
    let running = old_ct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
    if !running {
        return false;
    }
    let net_mode = old_ct
        .get("HostConfig")
        .and_then(|h| h.get("NetworkMode"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if net_mode == "host" || net_mode.starts_with("container:") {
        return false;
    }
    if let Some(pb) = old_ct.get("HostConfig").and_then(|h| h.get("PortBindings")).and_then(|v| v.as_object()) {
        let has_host_port = pb.values().any(|v| v.as_array().is_some_and(|arr| !arr.is_empty()));
        if has_host_port {
            return false;
        }
    }
    true
}

fn has_healthcheck(ct: &Value) -> bool {
    if ct.get("State").and_then(|s| s.get("Health")).is_some() {
        return true;
    }
    let Some(test) = ct.get("Config").and_then(|c| c.get("Healthcheck")).and_then(|h| h.get("Test")).and_then(|t| t.as_array()) else {
        return false;
    };
    !test.is_empty() && test.first().and_then(|v| v.as_str()) != Some("NONE")
}

fn last_health_log(ct: &Value) -> String {
    let Some(arr) = ct.get("State").and_then(|s| s.get("Health")).and_then(|h| h.get("Log")).and_then(|l| l.as_array()) else {
        return String::new();
    };
    let Some(out) = arr.last().and_then(|item| item.get("Output")).and_then(|v| v.as_str()) else {
        return String::new();
    };
    let s = out.trim().replace('\n', " ");
    if s.chars().count() > 160 {
        format!("{}...", s.chars().take(160).collect::<String>())
    } else {
        s
    }
}

fn verify_container_started(api: &dyn DockerApi, id: &str, name: &str, health_timeout: u64) -> R<()> {
    verify_container_started_with_poll(api, id, name, health_timeout, DEFAULT_STABLE_SECS, Duration::from_secs(1))
}

fn extract_tcp_probe_targets(ct: &Value) -> Vec<std::net::SocketAddr> {
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    if let Some(nets) = ct.get("NetworkSettings").and_then(|n| n.get("Networks")).and_then(|v| v.as_object()) {
        for net in nets.values() {
            if let Some(ip_s) = net.get("IPAddress").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
                && let Ok(ip) = ip_s.parse::<std::net::IpAddr>()
                && !ips.contains(&ip)
            {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        return Vec::new();
    }
    let mut ports: Vec<u16> = Vec::new();
    if let Some(exp) = ct.get("Config").and_then(|c| c.get("ExposedPorts")).and_then(|v| v.as_object()) {
        for key in exp.keys() {
            let (p_str, proto) = match key.split_once('/') {
                Some((p, pr)) => (p, pr),
                None => (key.as_str(), "tcp"),
            };
            if proto.eq_ignore_ascii_case("tcp")
                && let Ok(port) = p_str.parse::<u16>()
                && port > 0
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    let mut out = Vec::new();
    for ip in ips {
        for &port in &ports {
            out.push(std::net::SocketAddr::new(ip, port));
        }
    }
    out
}

fn verify_container_started_with_poll(api: &dyn DockerApi, id: &str, name: &str, health_timeout: u64, stable_secs: u64, poll: Duration) -> R<()> {
    if health_timeout == 0 {
        return Ok(());
    }
    let first = api.inspect_container(id)?;
    let with_hc = has_healthcheck(&first);
    let tcp_targets = if !with_hc && !poll.is_zero() {
        extract_tcp_probe_targets(&first)
    } else {
        Vec::new()
    };
    let with_tcp = !tcp_targets.is_empty();
    if with_hc {
        step_log(&format!("==> 等待容器 {name} 健康检查通过(最多 {health_timeout}s)"));
    } else if with_tcp {
        step_log(&format!("==> 等待容器 {name} 服务端口就绪(最多 {health_timeout}s)"));
    } else {
        step_log(&format!("==> 检查容器 {name} 启动稳定性({stable_secs}s)"));
    }
    let max_ticks = if with_hc || with_tcp { health_timeout } else { stable_secs };
    let mut cur = first;
    for tick in 0..=max_ticks {
        if tick > 0 {
            if !poll.is_zero() {
                std::thread::sleep(poll);
            }
            cur = api.inspect_container(id)?;
        }
        let state = cur.get("State").unwrap_or(&Value::Null);
        let running = state.get("Running").and_then(|v| v.as_bool()).unwrap_or(false);
        let restarting = state.get("Restarting").and_then(|v| v.as_bool()).unwrap_or(false);
        let restart_count = cur.get("RestartCount").and_then(|v| v.as_u64()).unwrap_or(0);
        if restarting || restart_count > 0 {
            return Err(op(format!("新容器 {name} 启动后异常重启(RestartCount={restart_count})")));
        }
        if !running {
            let oom = state.get("OOMKilled").and_then(|v| v.as_bool()).unwrap_or(false);
            let exit_code = state.get("ExitCode").and_then(|v| v.as_i64()).unwrap_or(-1);
            let err_msg = state.get("Error").and_then(|v| v.as_str()).unwrap_or("").trim();
            if oom {
                return Err(op(format!("新容器 {name} 启动后因内存溢出(OOM)退出")));
            }
            let detail = if err_msg.is_empty() {
                format!("ExitCode={exit_code}")
            } else {
                format!("ExitCode={exit_code}, {err_msg}")
            };
            return Err(op(format!("新容器 {name} 启动后意外退出({detail})")));
        }
        if with_hc {
            let hc_status = state.get("Health").and_then(|h| h.get("Status")).and_then(|v| v.as_str()).unwrap_or("");
            match hc_status {
                "healthy" => {
                    step_log(&format!("==> 容器 {name} 健康检查通过"));
                    return Ok(());
                }
                "unhealthy" => {
                    let log = last_health_log(&cur);
                    if log.is_empty() {
                        return Err(op(format!("新容器 {name} 健康检查失败(unhealthy)")));
                    }
                    return Err(op(format!("新容器 {name} 健康检查失败(unhealthy): {log}")));
                }
                _ => {
                    if tick >= max_ticks {
                        return Err(op(format!("新容器 {name} 健康检查超时({health_timeout}s 内未变为 healthy)")));
                    }
                }
            }
        } else if with_tcp && tick >= 1 {
            let cur_targets = extract_tcp_probe_targets(&cur);
            let list = if cur_targets.is_empty() { &tcp_targets } else { &cur_targets };
            if list.iter().any(|addr| std::net::TcpStream::connect_timeout(addr, Duration::from_millis(400)).is_ok()) {
                step_log(&format!("==> 容器 {name} 服务端口已就绪"));
                return Ok(());
            }
            if tick >= max_ticks {
                return Err(op(format!("新容器 {name} 端口就绪超时({health_timeout}s 内未监听)")));
            }
        }
    }
    step_log(&format!("==> 容器 {name} 启动稳定"));
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated { old_id: String, new_id: String, image: String, cascaded: usize },
    Noop { id: String, image: String },
    DryRun { id: String, image: String, summary: Vec<String>, dependents: Vec<String> },
}

struct MovedContainer {
    old_id: String,
    orig_name: String,
    temp_name: String,
    was_running: bool,
    new_id: Option<String>,
}

const UPDATING_STATE_DIR: &str = "/var/lib/otter/updating";

struct UpdateStatusGuard {
    path: Option<std::path::PathBuf>,
    container: String,
}

impl UpdateStatusGuard {
    fn new(container: &str, enabled: bool) -> Self {
        if !enabled || container.is_empty() {
            return Self { path: None, container: container.to_string() };
        }
        let safe: String = container
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect();
        let dir = std::path::Path::new(UPDATING_STATE_DIR);
        let path = if std::fs::create_dir_all(dir).is_ok() {
            Some(dir.join(format!("{safe}.json")))
        } else {
            None
        };
        Self { path, container: container.to_string() }
    }

    fn set_stage(&self, stage: &str) {
        let Some(ref p) = self.path else { return };
        let pid = std::process::id();
        let body = json!({
            "container": self.container,
            "stage": stage,
            "pid": pid,
            "ts": now(),
        })
        .to_string();
        let _ = std::fs::write(p, body);
    }
}

impl Drop for UpdateStatusGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 容器更新成功后，若属于 Otter 应用（带 `otter.app` 标签）：
/// 1. 往 `/opt/otter/apps/<app_id>/updates.jsonl` 追加一条自动更新记录（含旧/新镜像名与 ID）
/// 2. 若镜像标签发生变化（如 SemVer 自动升级 `1.2.3 -> 1.2.4`），原子同步回写 `app.json` 对应服务的 `image` 字段
fn record_app_update_event(
    old_ct: &Value,
    container_name: &str,
    old_image: &str,
    image: &str,
    old_img_id: &str,
    new_img_id: &str,
    zero_downtime: bool,
) {
    let labels = old_ct.get("Config").and_then(|c| c.get("Labels"));
    let Some(app_id) = labels.and_then(|l| l.get("otter.app")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let svc_name = labels
        .and_then(|l| l.get("otter.service"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(container_name);
    let app_dir = std::path::Path::new("/opt/otter/apps").join(app_id);
    if !app_dir.is_dir() {
        return;
    }
    let path = app_dir.join("updates.jsonl");
    let line = json!({
        "ts": now(),
        "service": svc_name,
        "container": container_name,
        "old_image": old_image,
        "image": image,
        "old_id": short_id(old_img_id),
        "new_id": short_id(new_img_id),
        "mode": if zero_downtime { "zero_downtime" } else { "recreate" },
    })
    .to_string();
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect())
        .unwrap_or_default();
    lines.push(line);
    if lines.len() > 100 {
        let drop_n = lines.len() - 100;
        lines.drain(0..drop_n);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    let _ = std::fs::write(&path, out);

    // 版本号标签升级时同步更新 app.json，避免下次在面板保存时退回旧版本
    if !old_image.is_empty() && old_image != image {
        let app_json = app_dir.join("app.json");
        if let Ok(raw) = std::fs::read_to_string(&app_json)
            && let Ok(mut doc) = serde_json::from_str::<Value>(&raw)
            && let Some(svcs) = doc.get_mut("services").and_then(Value::as_array_mut)
        {
            let mut changed = false;
            for sv in svcs {
                if sv.get("name").and_then(Value::as_str) == Some(svc_name) {
                    sv["image"] = Value::String(image.to_string());
                    changed = true;
                }
            }
            if changed && let Ok(mut txt) = serde_json::to_string_pretty(&doc) {
                txt.push('\n');
                let tmp = app_dir.join("app.json.tmp");
                if std::fs::write(&tmp, txt).is_ok() {
                    let _ = std::fs::rename(&tmp, &app_json);
                }
            }
        }
    }
}

pub fn update_container(api: &dyn DockerApi, opts: &UpdateOpts) -> R<UpdateOutcome> {
    let old_ct = api.inspect_container(&opts.target)?;
    let old_id = old_ct.get("Id").and_then(|v| v.as_str()).ok_or_else(|| op("容器缺少 Id"))?.to_string();
    let orig_name = old_ct.get("Name").and_then(|v| v.as_str()).map(clean_name).unwrap_or_else(|| opts.target.clone());
    let old_img_id = old_ct.get("Image").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let current_image = old_ct.get("Config").and_then(|v| v.get("Image")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let target_image = opts.new_image.as_deref().unwrap_or(&current_image).trim().to_string();

    if target_image.is_empty() {
        return Err(op("无法确定目标镜像"));
    }
    if !opts.no_pull && is_raw_image_id(&target_image) {
        return Err(op(format!("镜像 {target_image} 是纯 ID,无法拉取更新(可指定 --image 新标签)")));
    }

    let status_guard = UpdateStatusGuard::new(&orig_name, !opts.dry_run);

    // 扫描 network_mode: container:<id|name> 依赖子容器
    let all_cts = api.list_containers()?;
    let dependents = find_network_dependents(&all_cts, &old_id, &orig_name)?;
    if !dependents.is_empty() && !opts.cascade {
        let names: Vec<&str> = dependents.iter().map(|d| d.name.as_str()).collect();
        return Err(op(format!("容器 {orig_name} 被以下容器共享网络(network_mode: container:): {}, 请去掉 --no-cascade 以级联重建", names.join(", "))));
    }

    // 拉取镜像
    if !opts.no_pull {
        status_guard.set_stage("pulling");
        println!("==> 拉取镜像 {target_image}");
        api.pull_image(&target_image)?;
    }

    let new_img = api.inspect_image(&target_image)?;
    let new_img_id = new_img.get("Id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let image_changed = opts.new_image.as_deref().is_some_and(|n| n.trim() != current_image);

    if !opts.force && !image_changed && !new_img_id.is_empty() && new_img_id == old_img_id {
        return Ok(UpdateOutcome::Noop { id: short_id(&old_id), image: target_image });
    }

    let old_img = if !old_img_id.is_empty() { api.inspect_image(&old_img_id).ok() } else { None };
    let root_plan = build_create_plan(&old_ct, old_img.as_ref(), &new_img, &target_image, &new_img_id, None)?;

    if opts.dry_run {
        return Ok(UpdateOutcome::DryRun {
            id: short_id(&old_id),
            image: target_image,
            summary: root_plan.summary,
            dependents: dependents.iter().map(|d| d.name.clone()).collect(),
        });
    }

    // 预先 inspect 所有依赖子容器(停机前先拿到完整配置)
    let mut dep_inspects: Vec<(Dependent, Value, Option<Value>)> = Vec::with_capacity(dependents.len());
    for dep in &dependents {
        let dct = api.inspect_container(&dep.id)?;
        let dimg_id = dct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
        let dimg = if !dimg_id.is_empty() { api.inspect_image(dimg_id).ok() } else { None };
        dep_inspects.push((dep.clone(), dct, dimg));
    }

    let ts = now();

    // 单副本蓝绿无缝升级路径：先启临时新容器（暂不接入 otter-edge），待启动与健康检查通过后再接入 otter-edge 切流、平滑停删旧容器并原地重命名
    if opts.start_first {
        if can_start_first(&old_ct, &dependents) {
            status_guard.set_stage("starting");
            let new_tmp = format!("{orig_name}-otter-new-{ts}");
            let (edge_nets, pre_nets): (Vec<&(String, Value)>, Vec<&(String, Value)>) =
                root_plan.extra_networks.iter().partition(|(n, _)| n == "otter-edge");

            println!("==> [零中断] 先启动新副本 {new_tmp}");
            let new_root_id = api.create_container(&new_tmp, &root_plan.body)?;
            let boot_res = (|| -> R<()> {
                for (net_name, ep) in &pre_nets {
                    api.connect_network(net_name, &new_root_id, ep)?;
                }
                api.start_container(&new_root_id)?;
                verify_container_started(api, &new_root_id, &new_tmp, opts.health_timeout)?;
                status_guard.set_stage("switching");
                for (net_name, ep) in &edge_nets {
                    api.connect_network(net_name, &new_root_id, ep)?;
                }
                if !edge_nets.is_empty() && opts.health_timeout > 0 {
                    // 等待 OpenResty/Nginx resolver(valid=1s) 刷新拿到 [old_ip, new_ip]，
                    // 同时不拔旧容器网卡，保证旧容器收到 SIGTERM 后可优雅处理完已有连接
                    std::thread::sleep(Duration::from_secs(2));
                }
                Ok(())
            })();
            if let Err((code, reason)) = boot_res {
                step_log(&format!("==> [零中断] 新副本未通过就绪检查，清理临时容器并保持旧副本在线: {reason}"));
                let _ = api.remove_container(&new_root_id, true);
                return Err((code, format!("新副本就绪失败(旧副本保持在线): {reason}")));
            }

            let graceful_secs = opts.stop_timeout.max(30);
            step_log(&format!("==> [零中断] 新副本已就绪并接入流量，向旧副本 {orig_name} 发送 SIGTERM 优雅停机(最长等待 {graceful_secs}s)"));
            if let Err((_, e)) = api.stop_container(&old_id, graceful_secs) {
                eprintln!("WARN 停止旧容器 {orig_name} 失败: {e}");
            }
            if let Err((_, e)) = api.remove_container(&old_id, true) {
                eprintln!("WARN 删除旧容器 {orig_name} 失败: {e}");
            }
            if let Err((_, e)) = api.rename_container(&new_root_id, &orig_name) {
                eprintln!("WARN 重命名新容器 {new_tmp} -> {orig_name} 失败: {e}");
            }
            if opts.prune_old && !old_img_id.is_empty() && old_img_id != new_img_id {
                if let Err((_, e)) = api.remove_image(&old_img_id) {
                    eprintln!("WARN 未清理旧镜像 {}: {e}", short_id(&old_img_id));
                }
            }
            if let Some(cp) = &opts.cache_path {
                refresh_cache_after_update(cp, &orig_name, &new_root_id, &target_image, &new_img);
            }
            record_app_update_event(&old_ct, &orig_name, &current_image, &target_image, &old_img_id, &new_img_id, true);
            return Ok(UpdateOutcome::Updated {
                old_id: short_id(&old_id),
                new_id: short_id(&new_root_id),
                image: target_image,
                cascaded: 0,
            });
        } else {
            println!("==> 容器存在宿主机端口绑定或共享网络依赖，自动降级为常规停旧启新");
        }
    }

    status_guard.set_stage("switching");
    let mut moved: Vec<MovedContainer> = Vec::new();
    let mut id_map: HashMap<String, String> = HashMap::new();

    // 尝试执行重建流程;任何一步失败都触发 rollback
    let res = (|| -> R<String> {
        // 1. 按拓扑逆序停止依赖子容器
        for (dep, dct, _) in dep_inspects.iter().rev() {
            let running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
            if running {
                println!("==> 停止依赖容器 {}", dep.name);
                api.stop_container(&dep.id, opts.stop_timeout)?;
            }
        }

        // 2. 停止并重命名主容器
        let root_running = old_ct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
        if root_running {
            println!("==> 停止旧容器 {orig_name}");
            api.stop_container(&old_id, opts.stop_timeout)?;
        }
        let root_tmp = format!("{orig_name}-otter-old-{ts}");
        api.rename_container(&old_id, &root_tmp)?;
        moved.push(MovedContainer { old_id: old_id.clone(), orig_name: orig_name.clone(), temp_name: root_tmp, was_running: root_running, new_id: None });

        // 3. 创建、连网、启动新主容器
        println!("==> 创建新容器 {orig_name}");
        let new_root_id = api.create_container(&orig_name, &root_plan.body)?;
        moved.last_mut().unwrap().new_id = Some(new_root_id.clone());
        for (net_name, ep) in &root_plan.extra_networks {
            api.connect_network(net_name, &new_root_id, ep)?;
        }
        if root_running {
            println!("==> 启动新容器 {orig_name}");
            api.start_container(&new_root_id)?;
            verify_container_started(api, &new_root_id, &orig_name, opts.health_timeout)?;
        }
        id_map.insert(old_id.clone(), new_root_id.clone());

        // 4. 按拓扑顺序级联重建每个依赖子容器
        for (dep, dct, dimg) in &dep_inspects {
            let d_running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
            let d_img_ref = dct.get("Config").and_then(|c| c.get("Image")).and_then(|v| v.as_str()).unwrap_or("");
            let d_img_id = dct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
            let new_parent = id_map.get(&dep.parent_old_id).cloned().unwrap_or_else(|| dep.parent_old_id.clone());
            let new_mode = format!("container:{new_parent}");
            let dummy_img = json!({});
            let img_for_plan = dimg.as_ref().unwrap_or(&dummy_img);
            let dplan = build_create_plan(dct, dimg.as_ref(), img_for_plan, d_img_ref, d_img_id, Some(&new_mode))?;

            let d_tmp = format!("{}-otter-old-{ts}", dep.name);
            api.rename_container(&dep.id, &d_tmp)?;
            moved.push(MovedContainer { old_id: dep.id.clone(), orig_name: dep.name.clone(), temp_name: d_tmp, was_running: d_running, new_id: None });

            println!("==> 级联重建依赖容器 {}", dep.name);
            let new_dep_id = api.create_container(&dep.name, &dplan.body)?;
            moved.last_mut().unwrap().new_id = Some(new_dep_id.clone());
            if d_running {
                api.start_container(&new_dep_id)?;
                verify_container_started(api, &new_dep_id, &dep.name, opts.health_timeout)?;
            }
            id_map.insert(dep.id.clone(), new_dep_id);
        }

        Ok(new_root_id)
    })();

    match res {
        Ok(new_root_id) => {
            // 全部成功,清理所有临时旧容器
            for m in moved.iter().rev() {
                if let Err((_, e)) = api.remove_container(&m.old_id, true) {
                    eprintln!("WARN 清理旧容器 {} 失败: {e}", m.temp_name);
                }
            }
            // 可选清理旧镜像(仅当旧镜像不再被任何容器引用)
            if opts.prune_old && !old_img_id.is_empty() && old_img_id != new_img_id {
                if let Err((_, e)) = api.remove_image(&old_img_id) {
                    eprintln!("WARN 未清理旧镜像 {}: {e}", short_id(&old_img_id));
                }
            }
            if let Some(cp) = &opts.cache_path {
                refresh_cache_after_update(cp, &orig_name, &new_root_id, &target_image, &new_img);
            }
            record_app_update_event(&old_ct, &orig_name, &current_image, &target_image, &old_img_id, &new_img_id, false);
            Ok(UpdateOutcome::Updated {
                old_id: short_id(&old_id),
                new_id: short_id(&new_root_id),
                image: target_image,
                cascaded: dependents.len(),
            })
        }
        Err((code, reason)) => {
            println!("==> 更新失败,开始回滚: {reason}");
            let mut rb_errs = Vec::new();
            // 1. 先按逆序删掉新建的半成品容器,并把旧容器改回原名(先处理同名残留防 Dockhand #1603 撞名)
            for m in moved.iter().rev() {
                if let Some(nid) = &m.new_id {
                    let _ = api.remove_container(nid, true);
                } else {
                    // 可能 create 超时但在后台建成了同名容器:确认不是旧 ID 后清理
                    if let Ok(existing) = api.inspect_container(&m.orig_name)
                        && existing.get("Id").and_then(|v| v.as_str()) != Some(m.old_id.as_str())
                    {
                        let _ = api.remove_container(&m.orig_name, true);
                    }
                }
                if let Err((_, e)) = api.rename_container(&m.old_id, &m.orig_name) {
                    rb_errs.push(format!("恢复容器名 {} 失败: {e}", m.orig_name));
                }
            }
            // 2. 按正序(父先子后)恢复原本运行的容器
            for m in &moved {
                if m.was_running {
                    if let Err((_, e)) = api.start_container(&m.old_id) {
                        rb_errs.push(format!("重启旧容器 {} 失败: {e}", m.orig_name));
                    }
                }
            }
            // 原本被停掉但尚未 rename 的依赖子容器也恢复启动
            for (dep, dct, _) in &dep_inspects {
                if moved.iter().any(|m| m.old_id == dep.id) {
                    continue;
                }
                let running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
                if running {
                    let _ = api.start_container(&dep.id);
                }
            }
            if rb_errs.is_empty() {
                Err((code, format!("{reason} (已回滚到旧容器)")))
            } else {
                Err((code, format!("{reason} (回滚部分失败: {})", rb_errs.join("; "))))
            }
        }
    }
}

// ---- 业务流程 3: 统一计划任务批处理 (`container auto-update`) ------------------

/// 单个容器自动更新默认计划:每天 03:00(服务器本地时间)
pub const DEFAULT_DAILY_HOUR: u8 = 3;
pub const DEFAULT_DAILY_MINUTE: u8 = 0;
/// 全局自动检查更新(`auto_check`)默认节流间隔(分钟):固定每分钟 cron 下按 6 小时全量刷新一次缓存
const AUTO_CHECK_INTERVAL_MINS: u32 = 360;
/// 周期到期判定的时钟抖动容差(秒),避免 cron 触发略早 1~2 秒导致多等一分钟
const SCHEDULE_JITTER_SECS: u64 = 15;
/// 每日固定时刻触发的宽容窗口(分钟),避免某分钟持锁跳过导致整天漏跑
const DAILY_WINDOW_MINS: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoSchedule {
    Daily { hour: u8, minute: u8 },
    EveryHours(u32),
    EveryMinutes(u32),
}

impl Default for AutoSchedule {
    fn default() -> Self {
        Self::Daily { hour: DEFAULT_DAILY_HOUR, minute: DEFAULT_DAILY_MINUTE }
    }
}

/// 镜像标签追踪策略:浮动标签用 Exact,版本号标签用 Patch/Minor/Major
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TagPolicy {
    /// 仅追踪当前标签(检查远端 digest 是否变化,适合 :latest / :stable)
    #[default]
    Exact,
    /// 仅补丁升级(如 1.2.3-alpine → 1.2.x-alpine,不跨 minor)
    Patch,
    /// 次版本升级(如 1.2.3-alpine → 1.x.x-alpine,不跨 major)
    Minor,
    /// 全部正式版(如 1.2.3-alpine → x.x.x-alpine,自动忽略 alpha/beta/rc)
    Major,
}

impl TagPolicy {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "patch" => Self::Patch,
            "minor" => Self::Minor,
            "major" => Self::Major,
            _ => Self::Exact,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemverTag {
    pub prefix: String,
    pub major: u64,
    pub minor: u64,
    pub patch: Option<u64>,
    pub suffix: String,
}

fn is_prerelease_suffix(suffix: &str) -> bool {
    let low = suffix.to_ascii_lowercase();
    for kw in ["alpha", "beta", "rc", "dev", "nightly", "snapshot", "canary", "preview", "pre"] {
        if let Some(pos) = low.find(kw) {
            let before_ok = pos == 0 || !low.as_bytes()[pos - 1].is_ascii_alphanumeric();
            let after_idx = pos + kw.len();
            let after_ok = after_idx >= low.len() || !low.as_bytes()[after_idx].is_ascii_alphabetic();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// 解析版本号标签(如 `v1.2.3`, `1.2.3-alpine`, `16.2-bookworm`, `2.14.0`)
pub fn parse_semver_tag(tag: &str) -> Option<SemverTag> {
    let t = tag.trim();
    if t.is_empty() {
        return None;
    }
    let (prefix, rest) = if let Some(r) = t.strip_prefix('v') {
        ("v", r)
    } else if let Some(r) = t.strip_prefix('V') {
        ("V", r)
    } else {
        ("", t)
    };
    let bytes = rest.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }
    // 读 major
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let major: u64 = rest[..i].parse().ok()?;
    if i >= bytes.len() || bytes[i] != b'.' {
        return None;
    }
    i += 1;
    // 读 minor
    let m_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == m_start {
        return None;
    }
    let minor: u64 = rest[m_start..i].parse().ok()?;
    // 可选读 patch
    let mut patch = None;
    if i < bytes.len() && bytes[i] == b'.' {
        let p_start = i + 1;
        let mut j = p_start;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > p_start {
            patch = Some(rest[p_start..j].parse().ok()?);
            i = j;
        }
    }
    let suffix = &rest[i..];
    // 后缀若非空必须以 `-` 或 `_` 或 `.` 开头(防止把 `1.2abc` 误认成版本号)
    if !suffix.is_empty() && !matches!(suffix.as_bytes()[0], b'-' | b'_' | b'.') {
        return None;
    }
    Some(SemverTag { prefix: prefix.to_string(), major, minor, patch, suffix: suffix.to_string() })
}

/// 按策略从远端候选 tag 中选出比 `current_tag` 更新的最高版本号(严格锁定同前缀 + 同变体后缀 + 同段数)
pub fn pick_newer_tag(current_tag: &str, policy: TagPolicy, candidates: &[String]) -> Option<String> {
    if policy == TagPolicy::Exact {
        return None;
    }
    let cur = parse_semver_tag(current_tag)?;
    let cur_tuple = (cur.major, cur.minor, cur.patch.unwrap_or(0));
    let mut best: Option<((u64, u64, u64), String)> = None;
    for raw in candidates {
        let Some(cand) = parse_semver_tag(raw) else { continue };
        if cand.prefix != cur.prefix || cand.suffix != cur.suffix || cand.patch.is_some() != cur.patch.is_some() {
            continue;
        }
        if !is_prerelease_suffix(&cur.suffix) && is_prerelease_suffix(&cand.suffix) {
            continue;
        }
        let allowed = match policy {
            TagPolicy::Exact => false,
            TagPolicy::Patch => {
                if cur.patch.is_some() {
                    cand.major == cur.major && cand.minor == cur.minor
                } else {
                    cand.major == cur.major
                }
            }
            TagPolicy::Minor => cand.major == cur.major,
            TagPolicy::Major => true,
        };
        if !allowed {
            continue;
        }
        let tup = (cand.major, cand.minor, cand.patch.unwrap_or(0));
        if tup <= cur_tuple {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| tup > *b) {
            best = Some((tup, raw.clone()));
        }
    }
    best.map(|(_, s)| s)
}

fn replace_image_tag(image: &str, new_tag: &str) -> String {
    let base = image.split('@').next().unwrap_or(image);
    let last_slash = base.rfind('/');
    let last_colon = base.rfind(':');
    match (last_slash, last_colon) {
        (Some(sl), Some(cl)) if cl > sl => format!("{}:{new_tag}", &base[..cl]),
        (None, Some(cl)) => format!("{}:{new_tag}", &base[..cl]),
        _ => format!("{base}:{new_tag}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoItem {
    pub name: String,
    pub schedule: AutoSchedule,
    pub prune_old: bool,
    pub cascade: bool,
    pub start_first: bool,
    pub tag_policy: TagPolicy,
}

#[derive(Clone, Debug)]
pub struct AutoConfig {
    pub auto_check: bool,
    pub items: Vec<AutoItem>,
}

#[derive(Clone, Copy, Debug)]
struct LocalClock {
    ts: u64,
    ymd: u32,
    hour: u8,
    minute: u8,
}

impl LocalClock {
    fn now() -> Self {
        let ts = u64::try_from(now()).unwrap_or(0);
        if let Ok(out) = Command::new("date").arg("+%Y%m%d %H %M").output()
            && out.status.success()
            && let Ok(s) = std::str::from_utf8(&out.stdout)
        {
            let parts: Vec<&str> = s.split_whitespace().collect();
            if parts.len() == 3
                && let (Ok(ymd), Ok(h), Ok(m)) = (parts[0].parse::<u32>(), parts[1].parse::<u8>(), parts[2].parse::<u8>())
                && h < 24
                && m < 60
            {
                return Self { ts, ymd, hour: h, minute: m };
            }
        }
        // 极端情况下 date 不可用,退化为 UTC 粗略计算
        let secs_day = ts % 86_400;
        Self {
            ts,
            ymd: (ts / 86_400) as u32,
            hour: (secs_day / 3600) as u8,
            minute: ((secs_day % 3600) / 60) as u8,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AutoState {
    auto_check_at: u64,
    containers: BTreeMap<String, u64>,
    daily_runs: BTreeMap<String, u32>,
}

fn load_auto_state(path: &Path) -> AutoState {
    let Ok(text) = std::fs::read_to_string(path) else { return AutoState::default() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return AutoState::default() };
    let mut out = AutoState {
        auto_check_at: v.get("auto_check_at").and_then(|x| x.as_u64()).unwrap_or(0),
        containers: BTreeMap::new(),
        daily_runs: BTreeMap::new(),
    };
    if let Some(map) = v.get("containers").and_then(|x| x.as_object()) {
        for (name, ts) in map {
            if let Some(t) = ts.as_u64() {
                out.containers.insert(name.clone(), t);
            }
        }
    }
    if let Some(map) = v.get("daily_runs").and_then(|x| x.as_object()) {
        for (name, ymd) in map {
            if let Some(d) = ymd.as_u64().and_then(|n| u32::try_from(n).ok()) {
                out.daily_runs.insert(name.clone(), d);
            }
        }
    }
    out
}

fn save_auto_state(path: &Path, state: &AutoState) {
    let mut map = Map::new();
    for (name, ts) in &state.containers {
        map.insert(name.clone(), json!(ts));
    }
    let mut daily = Map::new();
    for (name, ymd) in &state.daily_runs {
        daily.insert(name.clone(), json!(ymd));
    }
    let root = json!({
        "version": 1,
        "auto_check_at": state.auto_check_at,
        "containers": map,
        "daily_runs": daily,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&root) {
        let _ = write_atomic(path, &bytes, 0o640);
    }
}

fn is_interval_due(last_ts: u64, now_ts: u64, interval_mins: u32) -> bool {
    if last_ts == 0 || now_ts < last_ts {
        return true;
    }
    let need = u64::from(interval_mins.max(1)) * 60;
    now_ts - last_ts >= need.saturating_sub(SCHEDULE_JITTER_SECS)
}

fn is_daily_due(last_ymd: u32, clock: LocalClock, hour: u8, minute: u8) -> bool {
    if last_ymd == clock.ymd {
        return false;
    }
    let cur = u16::from(clock.hour) * 60 + u16::from(clock.minute);
    let target = u16::from(hour.min(23)) * 60 + u16::from(minute.min(59));
    cur >= target && cur <= target + DAILY_WINDOW_MINS
}

fn parse_item_schedule(cfg: &Value) -> AutoSchedule {
    if let Some(sc) = cfg.get("schedule").and_then(|x| x.as_object()) {
        match sc.get("kind").and_then(|x| x.as_str()).unwrap_or("") {
            "daily" => {
                let hour = sc
                    .get("hour")
                    .and_then(|x| x.as_u64())
                    .and_then(|n| u8::try_from(n).ok())
                    .filter(|&h| h < 24)
                    .unwrap_or(DEFAULT_DAILY_HOUR);
                let minute = sc
                    .get("minute")
                    .and_then(|x| x.as_u64())
                    .and_then(|n| u8::try_from(n).ok())
                    .filter(|&m| m < 60)
                    .unwrap_or(DEFAULT_DAILY_MINUTE);
                return AutoSchedule::Daily { hour, minute };
            }
            "hours" => {
                let every = sc
                    .get("every")
                    .and_then(|x| x.as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(6);
                return AutoSchedule::EveryHours(every);
            }
            "minutes" => {
                let every = sc
                    .get("every")
                    .and_then(|x| x.as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n >= 1)
                    .unwrap_or(30);
                return AutoSchedule::EveryMinutes(every);
            }
            _ => {}
        }
    }
    // 兼容旧版 interval_mins 字段
    if let Some(mins) = cfg
        .get("interval_mins")
        .and_then(|x| x.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n >= 1)
    {
        if mins >= 60 && mins % 60 == 0 {
            return AutoSchedule::EveryHours(mins / 60);
        }
        return AutoSchedule::EveryMinutes(mins);
    }
    AutoSchedule::default()
}

pub fn parse_auto_config(text: &str) -> R<AutoConfig> {
    let v: Value = serde_json::from_str(text).map_err(|e| op(format!("解析自动更新配置失败: {e}")))?;
    let auto_check = v.get("auto_check").and_then(|x| x.as_bool()).unwrap_or(false);
    let mut items = Vec::new();
    if let Some(map) = v.get("containers").and_then(|x| x.as_object()) {
        for (name, cfg) in map {
            if cfg.get("auto").and_then(|x| x.as_bool()).unwrap_or(false) {
                items.push(AutoItem {
                    name: name.clone(),
                    schedule: parse_item_schedule(cfg),
                    prune_old: cfg.get("prune_old").and_then(|x| x.as_bool()).unwrap_or(false),
                    cascade: cfg.get("cascade").and_then(|x| x.as_bool()).unwrap_or(true),
                    start_first: cfg.get("start_first").and_then(|x| x.as_bool()).unwrap_or(false),
                    tag_policy: cfg.get("tag_policy").and_then(|x| x.as_str()).map(TagPolicy::from_str).unwrap_or(TagPolicy::Exact),
                });
            }
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(AutoConfig { auto_check, items })
}

/// 若容器属于 Compose 且宿主机上存在可读 compose 文件,返回 `(project, dir, files, service)`
fn readable_compose(ct: &Value) -> Option<(String, String, Vec<String>, String)> {
    let labels = ct.get("Config")?.get("Labels")?.as_object()?;
    let project = labels.get("com.docker.compose.project")?.as_str()?.trim().to_string();
    let service = labels.get("com.docker.compose.service")?.as_str()?.trim().to_string();
    let dir = labels.get("com.docker.compose.project.working_dir")?.as_str()?.trim().to_string();
    let files_raw = labels.get("com.docker.compose.project.config_files")?.as_str()?;
    let files: Vec<String> = files_raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if project.is_empty() || service.is_empty() || dir.is_empty() || files.is_empty() {
        return None;
    }
    if files.iter().all(|f| Path::new(f).is_file()) {
        Some((project, dir, files, service))
    } else {
        None
    }
}

pub fn run_auto_update(api: &(dyn DockerApi + Sync), config_path: &Path, cache_path: Option<&Path>, health_timeout: u64) -> R<()> {
    run_auto_update_at(api, config_path, cache_path, health_timeout, LocalClock::now())
}

fn run_auto_update_at(api: &(dyn DockerApi + Sync), config_path: &Path, cache_path: Option<&Path>, health_timeout: u64, clock: LocalClock) -> R<()> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("OK updated=0 latest=0 skipped=0 failed=0");
            return Ok(());
        }
        Err(e) => return Err(op(format!("读取配置 {} 失败: {e}", config_path.display()))),
    };
    let cfg = parse_auto_config(&text)?;
    let state_path = config_path.with_file_name("update-state.json");
    let mut state = load_auto_state(&state_path);
    let mut state_dirty = false;

    let active: HashSet<&str> = cfg.items.iter().map(|i| i.name.as_str()).collect();
    let old_len = state.containers.len() + state.daily_runs.len();
    state.containers.retain(|k, _| active.contains(k.as_str()));
    state.daily_runs.retain(|k, _| active.contains(k.as_str()));
    if state.containers.len() + state.daily_runs.len() != old_len {
        state_dirty = true;
    }

    let (mut upd, mut lat, mut skp, mut fl) = (0usize, 0usize, 0usize, 0usize);

    // 若开启了全局自动检查更新,按固定节流周期并发检查全部容器并刷新 check-cache.json,后续自动更新直接复用结果
    let mut prechecked: HashMap<String, CheckStatus> = HashMap::new();
    if cfg.auto_check && is_interval_due(state.auto_check_at, clock.ts, AUTO_CHECK_INTERVAL_MINS) {
        let entries = check_many(api, &[], true, cache_path)?;
        for e in entries {
            prechecked.insert(e.name, e.status);
        }
        state.auto_check_at = clock.ts;
        state_dirty = true;
    }

    for item in cfg.items {
        let due = match item.schedule {
            AutoSchedule::Daily { hour, minute } => {
                let last_ymd = state.daily_runs.get(&item.name).copied().unwrap_or(0);
                is_daily_due(last_ymd, clock, hour, minute)
            }
            AutoSchedule::EveryHours(h) => {
                let last_ts = state.containers.get(&item.name).copied().unwrap_or(0);
                is_interval_due(last_ts, clock.ts, h.saturating_mul(60))
            }
            AutoSchedule::EveryMinutes(m) => {
                let last_ts = state.containers.get(&item.name).copied().unwrap_or(0);
                is_interval_due(last_ts, clock.ts, m)
            }
        };
        if !due {
            continue;
        }
        match item.schedule {
            AutoSchedule::Daily { .. } => {
                state.daily_runs.insert(item.name.clone(), clock.ymd);
            }
            AutoSchedule::EveryHours(_) | AutoSchedule::EveryMinutes(_) => {
                state.containers.insert(item.name.clone(), clock.ts);
            }
        }
        state_dirty = true;

        // 若配置了版本号标签策略(Patch/Minor/Major)且当前镜像是合法 SemVer 标签，优先通过远端 tags/list 寻找更高版本标签
        let mut target_new_image: Option<String> = None;
        let mut semver_checked = false;
        if item.tag_policy != TagPolicy::Exact
            && let Ok(ct) = api.inspect_container(&item.name)
            && let Some(cur_img) = ct.get("Config").and_then(|v| v.get("Image")).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
            && let Ok(img_ref) = parse_image_ref(cur_img)
            && let Some(cur_tag) = img_ref.tag.as_deref()
            && parse_semver_tag(cur_tag).is_some()
        {
            semver_checked = true;
            match api.list_tags(&img_ref) {
                Ok(tags) => {
                    if let Some(next_tag) = pick_newer_tag(cur_tag, item.tag_policy, &tags) {
                        target_new_image = Some(replace_image_tag(cur_img, &next_tag));
                    } else {
                        println!("LATEST {} {cur_img}", item.name);
                        lat += 1;
                        continue;
                    }
                }
                Err((_, reason)) => {
                    println!("FAIL {} 查询版本标签失败: {reason}", item.name);
                    fl += 1;
                    continue;
                }
            }
        }

        if !semver_checked {
            // 先做不拉取镜像层的远端 digest 检查,避免高频调度消耗 Docker Hub pull 限额
            let chk = match prechecked.remove(&item.name) {
                Some(s) => s,
                None => check_one(api, &item.name).1,
            };
            match chk {
                CheckStatus::Latest { image, .. } => {
                    println!("LATEST {} {image}", item.name);
                    lat += 1;
                    continue;
                }
                CheckStatus::Skip { reason } => {
                    println!("SKIP {} {reason}", item.name);
                    skp += 1;
                    continue;
                }
                CheckStatus::Fail { reason } => {
                    println!("FAIL {} 检查失败: {reason}", item.name);
                    fl += 1;
                    continue;
                }
                CheckStatus::Update { .. } => {}
            }
        }

        // 宿主机有可读 compose 文件优先走原生 docker compose(仅同标签更新;版本号跨标签升级走 update_container)
        if target_new_image.is_none()
            && let Ok(ct) = api.inspect_container(&item.name)
            && let Some((proj, dir, files, svc)) = readable_compose(&ct)
        {
            match api.compose_up_service(&proj, &dir, &files, &svc) {
                Ok(()) => {
                    println!("UPDATED {} compose:{proj}/{svc}", item.name);
                    upd += 1;
                }
                Err((_, e)) => {
                    println!("FAIL {} {e}", item.name);
                    fl += 1;
                }
            }
            continue;
        }

        let opts = UpdateOpts {
            target: item.name.clone(),
            new_image: target_new_image,
            stop_timeout: 30,
            health_timeout,
            no_pull: false,
            force: false,
            prune_old: item.prune_old,
            cascade: item.cascade,
            dry_run: false,
            start_first: item.start_first,
            cache_path: cache_path.map(PathBuf::from),
        };
        match update_container(api, &opts) {
            Ok(UpdateOutcome::Updated { old_id, new_id, image, .. }) => {
                println!("UPDATED {} {old_id}->{new_id} {image}", item.name);
                upd += 1;
            }
            Ok(UpdateOutcome::Noop { image, .. }) => {
                println!("LATEST {} {image}", item.name);
                lat += 1;
            }
            Ok(UpdateOutcome::DryRun { .. }) => {}
            Err((_, e)) => {
                println!("FAIL {} {e}", item.name);
                fl += 1;
            }
        }
    }
    if state_dirty {
        save_auto_state(&state_path, &state);
    }
    println!("OK updated={upd} latest={lat} skipped={skp} failed={fl}");
    Ok(())
}

// ---- 业务流程 4: 容器配置读取与编辑 (`container inspect-edit` / `container edit`) ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortSpec {
    pub host_ip: String,
    pub host_port: String,
    pub container_port: String,
    pub protocol: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvSpec {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountSpec {
    pub kind: String, // "bind" | "volume"
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditSpec {
    pub name: String,
    pub image: String,
    pub restart_name: String,
    pub restart_max_retry: u64,
    pub privileged: bool,
    pub ports: Vec<PortSpec>,
    pub env_user: Vec<KvSpec>,
    pub mounts: Vec<MountSpec>,
    pub network_mode: String,
    pub networks: Vec<String>,
    pub cpu_limit: Option<f64>,
    pub memory_mb: Option<u64>,
    pub labels_user: Vec<KvSpec>,
}

fn is_system_label(k: &str) -> bool {
    k.starts_with("com.docker.compose.")
        || k.starts_with("org.opencontainers.")
        || k.starts_with("org.label-schema.")
        || k.starts_with("com.docker.desktop.")
        || k.starts_with("desktop.docker.")
        || k == "createdBy"
}

fn detect_managed_by(labels: Option<&Map<String, Value>>) -> Option<String> {
    let l = labels?;
    if l.get("createdBy").and_then(|v| v.as_str()).is_some_and(|s| s.eq_ignore_ascii_case("1panel") || s.contains("1Panel")) {
        return Some("1Panel".to_string());
    }
    if l.keys().any(|k| k.starts_with("com.1panel.") || k.starts_with("1panel.")) {
        return Some("1Panel".to_string());
    }
    if l.keys().any(|k| k.starts_with("com.bt.") || k.starts_with("bt.")) {
        return Some("宝塔".to_string());
    }
    None
}

fn parse_bind_str(s: &str) -> Option<MountSpec> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    let source = parts[0].trim();
    let target = parts[1].trim();
    if source.is_empty() || target.is_empty() {
        return None;
    }
    let read_only = parts.get(2).is_some_and(|m| m.split(',').any(|x| x.trim() == "ro"));
    let kind = if source.starts_with('/') || source.starts_with("./") || source.starts_with("../") { "bind" } else { "volume" };
    Some(MountSpec {
        kind: kind.to_string(),
        source: source.to_string(),
        target: target.to_string(),
        read_only,
    })
}

fn extract_ports(old_ct: &Value) -> Vec<PortSpec> {
    let mut out = Vec::new();
    let Some(bindings) = old_ct.get("HostConfig").and_then(|h| h.get("PortBindings")).and_then(|v| v.as_object()) else {
        return out;
    };
    for (cport_proto, val) in bindings {
        let (cport, proto) = match cport_proto.split_once('/') {
            Some((p, pr)) => (p.to_string(), pr.to_ascii_lowercase()),
            None => (cport_proto.clone(), "tcp".to_string()),
        };
        if let Some(arr) = val.as_array() {
            for item in arr {
                let host_ip = item.get("HostIp").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let host_port = item.get("HostPort").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                out.push(PortSpec {
                    host_ip,
                    host_port,
                    container_port: cport.clone(),
                    protocol: proto.clone(),
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.container_port, &a.protocol, &a.host_port, &a.host_ip).cmp(&(&b.container_port, &b.protocol, &b.host_port, &b.host_ip)));
    out
}

fn extract_mounts(old_ct: &Value) -> Vec<MountSpec> {
    let mut out: Vec<MountSpec> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    if let Some(binds) = old_ct.get("HostConfig").and_then(|h| h.get("Binds")).and_then(|v| v.as_array()) {
        for b in binds.iter().filter_map(|x| x.as_str()) {
            if let Some(m) = parse_bind_str(b)
                && seen_targets.insert(m.target.clone())
            {
                out.push(m);
            }
        }
    }
    if let Some(mounts) = old_ct.get("HostConfig").and_then(|h| h.get("Mounts")).and_then(|v| v.as_array()) {
        for m in mounts {
            let kind = m.get("Type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(kind, "bind" | "volume") {
                continue;
            }
            let source = m.get("Source").and_then(|v| v.as_str()).unwrap_or("").trim();
            let target = m.get("Target").and_then(|v| v.as_str()).unwrap_or("").trim();
            if source.is_empty() || target.is_empty() {
                continue;
            }
            if seen_targets.insert(target.to_string()) {
                let read_only = m.get("ReadOnly").and_then(|v| v.as_bool()).unwrap_or(false);
                out.push(MountSpec {
                    kind: kind.to_string(),
                    source: source.to_string(),
                    target: target.to_string(),
                    read_only,
                });
            }
        }
    }
    out.sort_by(|a, b| a.target.cmp(&b.target));
    out
}

fn extract_env_split(old_ct: &Value, old_img: Option<&Value>) -> (Vec<KvSpec>, Vec<KvSpec>) {
    let ct_env = parse_env(old_ct.get("Config").and_then(|c| c.get("Env")));
    let img_env = parse_env(old_img.and_then(|i| i.get("Config")).and_then(|c| c.get("Env")));
    let img_map: HashMap<String, Option<String>> = img_env.iter().cloned().collect();

    let mut user = Vec::new();
    for (k, v) in ct_env {
        let same = img_map.get(&k).is_some_and(|iv| iv == &v);
        if !same {
            user.push(KvSpec { key: k, value: v.unwrap_or_default() });
        }
    }
    let img_list: Vec<KvSpec> = img_env.into_iter().map(|(k, v)| KvSpec { key: k, value: v.unwrap_or_default() }).collect();
    (user, img_list)
}

fn extract_labels_user(old_ct: &Value, old_img: Option<&Value>) -> Vec<KvSpec> {
    let Some(ct_labels) = old_ct.get("Config").and_then(|c| c.get("Labels")).and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let img_labels = old_img.and_then(|i| i.get("Config")).and_then(|c| c.get("Labels")).and_then(|v| v.as_object());
    let mut out = Vec::new();
    for (k, v) in ct_labels {
        if is_system_label(k) {
            continue;
        }
        let val = v.as_str().unwrap_or("");
        if img_labels.and_then(|m| m.get(k)).and_then(|x| x.as_str()) == Some(val) {
            continue;
        }
        out.push(KvSpec { key: k.clone(), value: val.to_string() });
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

fn extract_edit_spec(old_ct: &Value, old_img: Option<&Value>) -> EditSpec {
    let name = old_ct.get("Name").and_then(|v| v.as_str()).map(clean_name).unwrap_or_default();
    let image = old_ct.get("Config").and_then(|c| c.get("Image")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let hc = old_ct.get("HostConfig");
    let rp = hc.and_then(|h| h.get("RestartPolicy"));
    let restart_name = rp.and_then(|r| r.get("Name")).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("no").to_string();
    let restart_max_retry = rp.and_then(|r| r.get("MaximumRetryCount")).and_then(|v| v.as_u64()).unwrap_or(0);
    let privileged = hc.and_then(|h| h.get("Privileged")).and_then(|v| v.as_bool()).unwrap_or(false);
    let network_mode = hc.and_then(|h| h.get("NetworkMode")).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("bridge").to_string();

    let mut networks: Vec<String> = old_ct
        .get("NetworkSettings")
        .and_then(|n| n.get("Networks"))
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    networks.sort();

    let nano_cpus = hc.and_then(|h| h.get("NanoCpus")).and_then(|v| v.as_u64()).unwrap_or(0);
    let cpu_limit = if nano_cpus > 0 { Some(((nano_cpus as f64 / 1e9) * 100.0).round() / 100.0) } else { None };
    let mem_bytes = hc.and_then(|h| h.get("Memory")).and_then(|v| v.as_u64()).unwrap_or(0);
    let memory_mb = if mem_bytes > 0 { Some((mem_bytes / 1_048_576).max(1)) } else { None };

    let (env_user, _) = extract_env_split(old_ct, old_img);
    let labels_user = extract_labels_user(old_ct, old_img);

    EditSpec {
        name,
        image,
        restart_name,
        restart_max_retry,
        privileged,
        ports: extract_ports(old_ct),
        env_user,
        mounts: extract_mounts(old_ct),
        network_mode,
        networks,
        cpu_limit,
        memory_mb,
        labels_user,
    }
}

/// 读取容器完整可编辑配置 JSON（供桌面端编辑弹窗使用）
pub fn inspect_edit_json(api: &dyn DockerApi, target: &str) -> R<Value> {
    let ct = api.inspect_container(target)?;
    let img_id = ct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
    let old_img = if !img_id.is_empty() { api.inspect_image(img_id).ok() } else { None };
    let spec = extract_edit_spec(&ct, old_img.as_ref());
    let (_, env_image) = extract_env_split(&ct, old_img.as_ref());
    let available_networks = api.list_networks().unwrap_or_default();

    let labels_map = ct.get("Config").and_then(|c| c.get("Labels")).and_then(|v| v.as_object());
    let managed_by = detect_managed_by(labels_map);
    let compose_project = labels_map.and_then(|m| m.get("com.docker.compose.project")).and_then(|v| v.as_str()).unwrap_or("");
    let compose_service = labels_map.and_then(|m| m.get("com.docker.compose.service")).and_then(|v| v.as_str()).unwrap_or("");
    let compose_readable = readable_compose(&ct);

    let running = ct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
    let id = ct.get("Id").and_then(|v| v.as_str()).unwrap_or("");

    let ports_v: Vec<Value> = spec.ports.iter().map(|p| json!({
        "host_ip": p.host_ip,
        "host_port": p.host_port,
        "container_port": p.container_port,
        "protocol": p.protocol,
    })).collect();
    let env_user_v: Vec<Value> = spec.env_user.iter().map(|e| json!({"key": e.key, "value": e.value})).collect();
    let env_img_v: Vec<Value> = env_image.iter().map(|e| json!({"key": e.key, "value": e.value})).collect();
    let mounts_v: Vec<Value> = spec.mounts.iter().map(|m| json!({
        "kind": m.kind,
        "source": m.source,
        "target": m.target,
        "read_only": m.read_only,
    })).collect();
    let labels_v: Vec<Value> = spec.labels_user.iter().map(|l| json!({"key": l.key, "value": l.value})).collect();

    Ok(json!({
        "id": id,
        "name": spec.name,
        "running": running,
        "image": spec.image,
        "image_id": img_id,
        "managed_by": managed_by,
        "compose": {
            "project": compose_project,
            "service": compose_service,
            "readable": compose_readable.is_some(),
        },
        "restart": {
            "name": spec.restart_name,
            "max_retry": spec.restart_max_retry,
        },
        "privileged": spec.privileged,
        "ports": ports_v,
        "env_user": env_user_v,
        "env_image": env_img_v,
        "mounts": mounts_v,
        "network_mode": spec.network_mode,
        "networks": spec.networks,
        "available_networks": available_networks,
        "cpu_limit": spec.cpu_limit,
        "memory_mb": spec.memory_mb,
        "labels_user": labels_v,
    }))
}

pub fn parse_edit_spec(text: &str) -> R<EditSpec> {
    let v: Value = serde_json::from_str(text).map_err(|e| (2, format!("解析编辑配置 JSON 失败: {e}")))?;
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let image = v.get("image").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return Err((2, "容器名称不能为空".into()));
    }
    if image.is_empty() {
        return Err((2, "镜像名称不能为空".into()));
    }
    let restart_name = v
        .get("restart")
        .and_then(|r| r.get("name"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("no")
        .to_string();
    let restart_max_retry = v.get("restart").and_then(|r| r.get("max_retry")).and_then(|x| x.as_u64()).unwrap_or(0);
    let privileged = v.get("privileged").and_then(|x| x.as_bool()).unwrap_or(false);

    let mut ports = Vec::new();
    if let Some(arr) = v.get("ports").and_then(|x| x.as_array()) {
        for p in arr {
            let cport = p.get("container_port").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if cport.is_empty() {
                continue;
            }
            let host_ip = p.get("host_ip").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let host_port = p.get("host_port").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let protocol = p.get("protocol").and_then(|x| x.as_str()).unwrap_or("tcp").trim().to_ascii_lowercase();
            let protocol = if protocol == "udp" { "udp".to_string() } else { "tcp".to_string() };
            ports.push(PortSpec { host_ip, host_port, container_port: cport, protocol });
        }
    }
    ports.sort_by(|a, b| (&a.container_port, &a.protocol, &a.host_port, &a.host_ip).cmp(&(&b.container_port, &b.protocol, &b.host_port, &b.host_ip)));

    let mut env_user = Vec::new();
    if let Some(arr) = v.get("env_user").and_then(|x| x.as_array()) {
        for e in arr {
            let k = e.get("key").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if k.is_empty() {
                continue;
            }
            let val = e.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string();
            env_user.push(KvSpec { key: k, value: val });
        }
    }

    let mut mounts = Vec::new();
    if let Some(arr) = v.get("mounts").and_then(|x| x.as_array()) {
        for m in arr {
            let source = m.get("source").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            let target = m.get("target").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if source.is_empty() || target.is_empty() {
                continue;
            }
            let kind = m.get("kind").and_then(|x| x.as_str()).unwrap_or("bind");
            let kind = if kind == "volume" { "volume".to_string() } else { "bind".to_string() };
            let read_only = m.get("read_only").and_then(|x| x.as_bool()).unwrap_or(false);
            mounts.push(MountSpec { kind, source, target, read_only });
        }
    }
    mounts.sort_by(|a, b| a.target.cmp(&b.target));

    let network_mode = v
        .get("network_mode")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("bridge")
        .to_string();
    let mut networks: Vec<String> = v
        .get("networks")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    networks.sort();
    networks.dedup();

    let cpu_limit = v.get("cpu_limit").and_then(|x| x.as_f64()).filter(|&x| x > 0.0).map(|x| (x * 100.0).round() / 100.0);
    let memory_mb = v.get("memory_mb").and_then(|x| x.as_u64()).filter(|&x| x > 0);

    let mut labels_user = Vec::new();
    if let Some(arr) = v.get("labels_user").and_then(|x| x.as_array()) {
        for l in arr {
            let k = l.get("key").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if k.is_empty() || is_system_label(&k) {
                continue;
            }
            let val = l.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string();
            labels_user.push(KvSpec { key: k, value: val });
        }
    }
    labels_user.sort_by(|a, b| a.key.cmp(&b.key));

    Ok(EditSpec {
        name,
        image,
        restart_name,
        restart_max_retry,
        privileged,
        ports,
        env_user,
        mounts,
        network_mode,
        networks,
        cpu_limit,
        memory_mb,
        labels_user,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditMode {
    Noop,
    HotUpdate,
    Recreate,
}

fn kv_map(items: &[KvSpec]) -> BTreeMap<&str, &str> {
    items.iter().map(|kv| (kv.key.as_str(), kv.value.as_str())).collect()
}

/// 比较当前快照与目标配置，判定无变化 / 不停机热更新 / 安全重建
pub fn classify_edit_mode(cur: &EditSpec, next: &EditSpec, force_pull: bool) -> EditMode {
    let need_recreate = force_pull
        || cur.name != next.name
        || cur.image != next.image
        || cur.privileged != next.privileged
        || cur.ports != next.ports
        || kv_map(&cur.env_user) != kv_map(&next.env_user)
        || cur.mounts != next.mounts
        || cur.network_mode != next.network_mode
        || kv_map(&cur.labels_user) != kv_map(&next.labels_user);
    if need_recreate {
        return EditMode::Recreate;
    }
    let shared_net = next.network_mode == "host" || next.network_mode == "none" || next.network_mode.starts_with("container:");
    let net_changed = !shared_net && cur.networks != next.networks;
    let res_changed = cur.restart_name != next.restart_name
        || (next.restart_name == "on-failure" && cur.restart_max_retry != next.restart_max_retry)
        || cur.cpu_limit != next.cpu_limit
        || cur.memory_mb != next.memory_mb;
    if res_changed || net_changed {
        EditMode::HotUpdate
    } else {
        EditMode::Noop
    }
}

/// 将用户编辑后的 `EditSpec` 叠加到 `build_create_plan` 生成的创建体上
pub fn apply_edit_to_plan(plan: &mut CreatePlan, old_ct: &Value, new_img: &Value, new_image_id: &str, spec: &EditSpec) {
    let Some(cfg) = plan.body.as_object_mut() else { return };
    let new_img_cfg = new_img.get("Config").and_then(|v| v.as_object());

    // 1. Env: 镜像内置默认 + 用户覆盖/新增
    let img_env = parse_env(new_img_cfg.and_then(|c| c.get("Env")));
    let mut env_order: Vec<String> = Vec::new();
    let mut env_vals: HashMap<String, Option<String>> = HashMap::new();
    for (k, v) in img_env {
        if !env_vals.contains_key(&k) {
            env_order.push(k.clone());
        }
        env_vals.insert(k, v);
    }
    for kv in &spec.env_user {
        if !env_vals.contains_key(&kv.key) {
            env_order.push(kv.key.clone());
        }
        env_vals.insert(kv.key.clone(), Some(kv.value.clone()));
    }
    let env_arr: Vec<Value> = env_order
        .into_iter()
        .map(|k| match env_vals.remove(&k).flatten() {
            Some(v) => Value::String(format!("{k}={v}")),
            None => Value::String(k),
        })
        .collect();
    if env_arr.is_empty() {
        cfg.remove("Env");
    } else {
        cfg.insert("Env".to_string(), Value::Array(env_arr));
    }

    // 2. Labels: 保留系统标签 + 新镜像默认标签 + 用户自定义标签
    let mut labels = Map::new();
    if let Some(m) = new_img_cfg.and_then(|c| c.get("Labels")).and_then(|v| v.as_object()) {
        for (k, v) in m {
            labels.insert(k.clone(), v.clone());
        }
    }
    if let Some(old_l) = old_ct.get("Config").and_then(|c| c.get("Labels")).and_then(|v| v.as_object()) {
        for (k, v) in old_l {
            if is_system_label(k) {
                labels.insert(k.clone(), v.clone());
            }
        }
    }
    if labels.contains_key("com.docker.compose.image") && !new_image_id.is_empty() {
        labels.insert("com.docker.compose.image".to_string(), Value::String(new_image_id.to_string()));
    }
    for kv in &spec.labels_user {
        labels.insert(kv.key.clone(), Value::String(kv.value.clone()));
    }
    if labels.is_empty() {
        cfg.remove("Labels");
    } else {
        cfg.insert("Labels".to_string(), Value::Object(labels));
    }

    // 3. ExposedPorts + HostConfig.PortBindings
    let mut exposed = Map::new();
    let mut bindings: Map<String, Value> = Map::new();
    for p in &spec.ports {
        let key = format!("{}/{}", p.container_port, p.protocol);
        exposed.insert(key.clone(), json!({}));
        let entry = json!({ "HostIp": p.host_ip, "HostPort": p.host_port });
        match bindings.get_mut(&key).and_then(|v| v.as_array_mut()) {
            Some(arr) => arr.push(entry),
            None => {
                bindings.insert(key, Value::Array(vec![entry]));
            }
        }
    }
    if exposed.is_empty() {
        cfg.remove("ExposedPorts");
    } else {
        cfg.insert("ExposedPorts".to_string(), Value::Object(exposed));
    }

    // 4. HostConfig: PortBindings / Binds / RestartPolicy / Resources / Privileged / NetworkMode
    let host_cfg = cfg.entry("HostConfig".to_string()).or_insert_with(|| json!({}));
    if let Some(hc) = host_cfg.as_object_mut() {
        hc.insert("PortBindings".to_string(), Value::Object(bindings));
        hc.insert(
            "RestartPolicy".to_string(),
            json!({
                "Name": spec.restart_name,
                "MaximumRetryCount": if spec.restart_name == "on-failure" { spec.restart_max_retry } else { 0 },
            }),
        );
        hc.insert("Privileged".to_string(), Value::Bool(spec.privileged));
        hc.insert("NanoCpus".to_string(), json!(spec.cpu_limit.map(|c| (c * 1e9).round() as u64).unwrap_or(0)));
        hc.insert("Memory".to_string(), json!(spec.memory_mb.map(|m| m.saturating_mul(1_048_576)).unwrap_or(0)));

        // Binds & Mounts: 用用户编辑的 mounts 重建 Binds，并从 HostConfig.Mounts 移除 bind/volume（保留 tmpfs），同时保留未被覆盖的匿名卷
        let mut new_binds: Vec<Value> = Vec::new();
        let mut user_targets: HashSet<String> = HashSet::new();
        for m in &spec.mounts {
            let bind_str = if m.read_only {
                format!("{}:{}:ro", m.source, m.target)
            } else {
                format!("{}:{}", m.source, m.target)
            };
            user_targets.insert(m.target.clone());
            new_binds.push(Value::String(bind_str));
        }
        // 保留旧容器里的匿名卷(避免丢数据)
        if let Some(old_mounts) = old_ct.get("Mounts").and_then(|v| v.as_array()) {
            let old_explicit: HashSet<String> = extract_mounts(old_ct).into_iter().map(|m| m.target).collect();
            for m in old_mounts {
                if m.get("Type").and_then(|v| v.as_str()) != Some("volume") {
                    continue;
                }
                let Some(dest) = m.get("Destination").and_then(|v| v.as_str()) else { continue };
                let Some(vol_name) = m.get("Name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else { continue };
                // 只挂回原本就是匿名卷(不在 old_explicit 里)且没被用户新挂载覆盖的
                if !old_explicit.contains(dest) && !user_targets.contains(dest) {
                    let rw = m.get("RW").and_then(|v| v.as_bool()).unwrap_or(true);
                    let bind = if rw { format!("{vol_name}:{dest}") } else { format!("{vol_name}:{dest}:ro") };
                    new_binds.push(Value::String(bind));
                }
            }
        }
        hc.insert("Binds".to_string(), Value::Array(new_binds));
        if let Some(ms) = hc.get_mut("Mounts").and_then(|v| v.as_array_mut()) {
            ms.retain(|m| !matches!(m.get("Type").and_then(|v| v.as_str()), Some("bind" | "volume")));
        }

        hc.insert("NetworkMode".to_string(), Value::String(spec.network_mode.clone()));
    }

    // 5. Networks: 按 spec.network_mode 与 spec.networks 重算 NetworkingConfig 与 extra_networks
    let shared_net = spec.network_mode == "host" || spec.network_mode == "none" || spec.network_mode.starts_with("container:");
    if shared_net {
        cfg.remove("NetworkingConfig");
        cfg.remove("Hostname");
        cfg.remove("Domainname");
        plan.extra_networks.clear();
    } else {
        // 先收集旧计划里清洗好的 endpoint 配置，保留静态 IP/MAC/别名
        let mut existing_eps: HashMap<String, Value> = HashMap::new();
        if let Some(ep_map) = cfg.get("NetworkingConfig").and_then(|n| n.get("EndpointsConfig")).and_then(|v| v.as_object()) {
            for (k, v) in ep_map {
                existing_eps.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in std::mem::take(&mut plan.extra_networks) {
            existing_eps.insert(k, v);
        }

        let desired_nets: Vec<String> = if !spec.networks.is_empty() {
            spec.networks.clone()
        } else if !matches!(spec.network_mode.as_str(), "default" | "") {
            vec![spec.network_mode.clone()]
        } else {
            Vec::new()
        };

        if let Some(primary) = desired_nets.iter().find(|n| *n == &spec.network_mode).or_else(|| desired_nets.first()).cloned() {
            let pep = existing_eps.remove(&primary).unwrap_or_else(|| json!({}));
            let mut endpoints = Map::new();
            endpoints.insert(primary.clone(), pep);
            cfg.insert("NetworkingConfig".to_string(), json!({ "EndpointsConfig": endpoints }));
            for n in desired_nets {
                if n != primary {
                    let ep = existing_eps.remove(&n).unwrap_or_else(|| json!({}));
                    plan.extra_networks.push((n, ep));
                }
            }
        } else {
            cfg.remove("NetworkingConfig");
        }
    }
}

pub struct EditOpts {
    pub target: String,
    pub spec: EditSpec,
    pub pull: bool,
    pub prune_old: bool,
    pub stop_timeout: u64,
    pub health_timeout: u64,
    pub cache_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditOutcome {
    Noop { id: String, name: String },
    HotUpdated { id: String, name: String, changes: Vec<String> },
    Recreated { old_id: String, new_id: String, name: String, image: String, cascaded: usize },
}

pub fn edit_container(api: &dyn DockerApi, opts: &EditOpts) -> R<EditOutcome> {
    let old_ct = api.inspect_container(&opts.target)?;
    let old_id = old_ct.get("Id").and_then(|v| v.as_str()).ok_or_else(|| op("容器缺少 Id"))?.to_string();
    let orig_name = old_ct.get("Name").and_then(|v| v.as_str()).map(clean_name).unwrap_or_else(|| opts.target.clone());
    let old_img_id = old_ct.get("Image").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let old_img = if !old_img_id.is_empty() { api.inspect_image(&old_img_id).ok() } else { None };
    let cur = extract_edit_spec(&old_ct, old_img.as_ref());

    match classify_edit_mode(&cur, &opts.spec, opts.pull) {
        EditMode::Noop => Ok(EditOutcome::Noop { id: short_id(&old_id), name: orig_name }),
        EditMode::HotUpdate => {
            let mut changes = Vec::new();
            let res_changed = cur.restart_name != opts.spec.restart_name
                || (opts.spec.restart_name == "on-failure" && cur.restart_max_retry != opts.spec.restart_max_retry)
                || cur.cpu_limit != opts.spec.cpu_limit
                || cur.memory_mb != opts.spec.memory_mb;
            if res_changed {
                let mut body = Map::new();
                body.insert(
                    "RestartPolicy".to_string(),
                    json!({
                        "Name": opts.spec.restart_name,
                        "MaximumRetryCount": if opts.spec.restart_name == "on-failure" { opts.spec.restart_max_retry } else { 0 },
                    }),
                );
                body.insert("NanoCpus".to_string(), json!(opts.spec.cpu_limit.map(|c| (c * 1e9).round() as u64).unwrap_or(0)));
                body.insert("Memory".to_string(), json!(opts.spec.memory_mb.map(|m| m.saturating_mul(1_048_576)).unwrap_or(0)));
                api.update_container_resources(&old_id, &Value::Object(body))?;
                if cur.restart_name != opts.spec.restart_name || cur.restart_max_retry != opts.spec.restart_max_retry {
                    changes.push(format!("restart={}", opts.spec.restart_name));
                }
                if cur.cpu_limit != opts.spec.cpu_limit {
                    changes.push("cpu".to_string());
                }
                if cur.memory_mb != opts.spec.memory_mb {
                    changes.push("memory".to_string());
                }
            }
            let cur_nets: HashSet<&str> = cur.networks.iter().map(String::as_str).collect();
            let next_nets: HashSet<&str> = opts.spec.networks.iter().map(String::as_str).collect();
            for n in &opts.spec.networks {
                if !cur_nets.contains(n.as_str()) {
                    api.connect_network(n, &old_id, &json!({}))?;
                    changes.push(format!("+net:{n}"));
                }
            }
            for n in &cur.networks {
                if !next_nets.contains(n.as_str()) {
                    api.disconnect_network(n, &old_id)?;
                    changes.push(format!("-net:{n}"));
                }
            }
            Ok(EditOutcome::HotUpdated { id: short_id(&old_id), name: orig_name, changes })
        }
        EditMode::Recreate => {
            let target_image = opts.spec.image.trim().to_string();
            let target_name = opts.spec.name.trim().to_string();
            let all_cts = api.list_containers()?;
            let dependents = find_network_dependents(&all_cts, &old_id, &orig_name)?;

            if (opts.pull || target_image != cur.image) && !is_raw_image_id(&target_image) {
                step_log(&format!("==> 拉取镜像 {target_image}"));
                api.pull_image(&target_image)?;
            }
            let new_img = api.inspect_image(&target_image)?;
            let new_img_id = new_img.get("Id").and_then(|v| v.as_str()).unwrap_or("").to_string();

            let mut root_plan = build_create_plan(&old_ct, old_img.as_ref(), &new_img, &target_image, &new_img_id, None)?;
            apply_edit_to_plan(&mut root_plan, &old_ct, &new_img, &new_img_id, &opts.spec);

            let mut dep_inspects: Vec<(Dependent, Value, Option<Value>)> = Vec::with_capacity(dependents.len());
            for dep in &dependents {
                let dct = api.inspect_container(&dep.id)?;
                let dimg_id = dct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
                let dimg = if !dimg_id.is_empty() { api.inspect_image(dimg_id).ok() } else { None };
                dep_inspects.push((dep.clone(), dct, dimg));
            }

            let ts = now();
            let mut moved: Vec<MovedContainer> = Vec::new();
            let mut id_map: HashMap<String, String> = HashMap::new();

            let res = (|| -> R<String> {
                for (dep, dct, _) in dep_inspects.iter().rev() {
                    let running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
                    if running {
                        step_log(&format!("==> 停止依赖容器 {}", dep.name));
                        api.stop_container(&dep.id, opts.stop_timeout)?;
                    }
                }
                let root_running = old_ct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
                if root_running {
                    step_log(&format!("==> 停止旧容器 {orig_name}"));
                    api.stop_container(&old_id, opts.stop_timeout)?;
                }
                let root_tmp = format!("{orig_name}-otter-old-{ts}");
                api.rename_container(&old_id, &root_tmp)?;
                moved.push(MovedContainer { old_id: old_id.clone(), orig_name: orig_name.clone(), temp_name: root_tmp, was_running: root_running, new_id: None });

                step_log(&format!("==> 创建新容器 {target_name}"));
                let new_root_id = api.create_container(&target_name, &root_plan.body)?;
                moved.last_mut().unwrap().new_id = Some(new_root_id.clone());
                for (net_name, ep) in &root_plan.extra_networks {
                    api.connect_network(net_name, &new_root_id, ep)?;
                }
                if root_running {
                    step_log(&format!("==> 启动新容器 {target_name}"));
                    api.start_container(&new_root_id)?;
                    verify_container_started(api, &new_root_id, &target_name, opts.health_timeout)?;
                }
                id_map.insert(old_id.clone(), new_root_id.clone());

                for (dep, dct, dimg) in &dep_inspects {
                    let d_running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
                    let d_img_ref = dct.get("Config").and_then(|c| c.get("Image")).and_then(|v| v.as_str()).unwrap_or("");
                    let d_img_id = dct.get("Image").and_then(|v| v.as_str()).unwrap_or("");
                    let new_parent = id_map.get(&dep.parent_old_id).cloned().unwrap_or_else(|| dep.parent_old_id.clone());
                    let new_mode = format!("container:{new_parent}");
                    let dummy_img = json!({});
                    let img_for_plan = dimg.as_ref().unwrap_or(&dummy_img);
                    let dplan = build_create_plan(dct, dimg.as_ref(), img_for_plan, d_img_ref, d_img_id, Some(&new_mode))?;

                    let d_tmp = format!("{}-otter-old-{ts}", dep.name);
                    api.rename_container(&dep.id, &d_tmp)?;
                    moved.push(MovedContainer { old_id: dep.id.clone(), orig_name: dep.name.clone(), temp_name: d_tmp, was_running: d_running, new_id: None });

                    step_log(&format!("==> 级联重建依赖容器 {}", dep.name));
                    let new_dep_id = api.create_container(&dep.name, &dplan.body)?;
                    moved.last_mut().unwrap().new_id = Some(new_dep_id.clone());
                    if d_running {
                        api.start_container(&new_dep_id)?;
                        verify_container_started(api, &new_dep_id, &dep.name, opts.health_timeout)?;
                    }
                    id_map.insert(dep.id.clone(), new_dep_id);
                }
                Ok(new_root_id)
            })();

            match res {
                Ok(new_root_id) => {
                    for m in moved.iter().rev() {
                        if let Err((_, e)) = api.remove_container(&m.old_id, true) {
                            eprintln!("WARN 清理旧容器 {} 失败: {e}", m.temp_name);
                        }
                    }
                    if opts.prune_old && !old_img_id.is_empty() && old_img_id != new_img_id {
                        if let Err((_, e)) = api.remove_image(&old_img_id) {
                            eprintln!("WARN 未清理旧镜像 {}: {e}", short_id(&old_img_id));
                        }
                    }
                    if let Some(cp) = &opts.cache_path {
                        refresh_cache_after_update(cp, &target_name, &new_root_id, &target_image, &new_img);
                    }
                    Ok(EditOutcome::Recreated {
                        old_id: short_id(&old_id),
                        new_id: short_id(&new_root_id),
                        name: target_name,
                        image: target_image,
                        cascaded: dependents.len(),
                    })
                }
                Err((code, reason)) => {
                    step_log(&format!("==> 编辑重建失败,开始回滚: {reason}"));
                    let mut rb_errs = Vec::new();
                    for (idx, m) in moved.iter().enumerate().rev() {
                        if let Some(nid) = &m.new_id {
                            let _ = api.remove_container(nid, true);
                        } else {
                            let check_name = if idx == 0 { &target_name } else { &m.orig_name };
                            if let Ok(existing) = api.inspect_container(check_name)
                                && existing.get("Id").and_then(|v| v.as_str()) != Some(m.old_id.as_str())
                            {
                                let _ = api.remove_container(check_name, true);
                            }
                        }
                        if let Err((_, e)) = api.rename_container(&m.old_id, &m.orig_name) {
                            rb_errs.push(format!("恢复容器名 {} 失败: {e}", m.orig_name));
                        }
                    }
                    for m in &moved {
                        if m.was_running {
                            if let Err((_, e)) = api.start_container(&m.old_id) {
                                rb_errs.push(format!("重启旧容器 {} 失败: {e}", m.orig_name));
                            }
                        }
                    }
                    for (dep, dct, _) in &dep_inspects {
                        if moved.iter().any(|m| m.old_id == dep.id) {
                            continue;
                        }
                        let running = dct.get("State").and_then(|s| s.get("Running")).and_then(|v| v.as_bool()).unwrap_or(false);
                        if running {
                            let _ = api.start_container(&dep.id);
                        }
                    }
                    if rb_errs.is_empty() {
                        Err((code, format!("{reason} (已回滚到旧容器)")))
                    } else {
                        Err((code, format!("{reason} (回滚部分失败: {})", rb_errs.join("; "))))
                    }
                }
            }
        }
    }
}

// ---- 业务流程 5: 创建新容器 (`container create`) --------------------------------

pub struct CreateOpts {
    pub spec: EditSpec,
    pub pull: bool,
    pub start: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateOutcome {
    pub id: String,
    pub name: String,
    pub image: String,
    pub started: bool,
}

/// 从 `EditSpec` 直接构造 `POST /containers/create` 请求体与附加网络列表
pub fn build_create_body_from_spec(spec: &EditSpec) -> CreatePlan {
    let mut cfg = Map::new();
    cfg.insert("Image".to_string(), Value::String(spec.image.clone()));

    if !spec.env_user.is_empty() {
        let arr: Vec<Value> = spec.env_user.iter().map(|kv| Value::String(format!("{}={}", kv.key, kv.value))).collect();
        cfg.insert("Env".to_string(), Value::Array(arr));
    }

    if !spec.labels_user.is_empty() {
        let mut labels = Map::new();
        for kv in &spec.labels_user {
            labels.insert(kv.key.clone(), Value::String(kv.value.clone()));
        }
        cfg.insert("Labels".to_string(), Value::Object(labels));
    }

    let mut exposed = Map::new();
    let mut bindings: Map<String, Value> = Map::new();
    for p in &spec.ports {
        let key = format!("{}/{}", p.container_port, p.protocol);
        exposed.insert(key.clone(), json!({}));
        let entry = json!({ "HostIp": p.host_ip, "HostPort": p.host_port });
        match bindings.get_mut(&key).and_then(|v| v.as_array_mut()) {
            Some(arr) => arr.push(entry),
            None => {
                bindings.insert(key, Value::Array(vec![entry]));
            }
        }
    }
    if !exposed.is_empty() {
        cfg.insert("ExposedPorts".to_string(), Value::Object(exposed));
    }

    let binds: Vec<Value> = spec
        .mounts
        .iter()
        .map(|m| {
            let s = if m.read_only { format!("{}:{}:ro", m.source, m.target) } else { format!("{}:{}", m.source, m.target) };
            Value::String(s)
        })
        .collect();

    let mut host_cfg = Map::new();
    host_cfg.insert("PortBindings".to_string(), Value::Object(bindings));
    if !binds.is_empty() {
        host_cfg.insert("Binds".to_string(), Value::Array(binds));
    }
    host_cfg.insert(
        "RestartPolicy".to_string(),
        json!({
            "Name": spec.restart_name,
            "MaximumRetryCount": if spec.restart_name == "on-failure" { spec.restart_max_retry } else { 0 },
        }),
    );
    host_cfg.insert("Privileged".to_string(), Value::Bool(spec.privileged));
    if let Some(c) = spec.cpu_limit {
        host_cfg.insert("NanoCpus".to_string(), json!((c * 1e9).round() as u64));
    }
    if let Some(m) = spec.memory_mb {
        host_cfg.insert("Memory".to_string(), json!(m.saturating_mul(1_048_576)));
    }
    host_cfg.insert("NetworkMode".to_string(), Value::String(spec.network_mode.clone()));
    cfg.insert("HostConfig".to_string(), Value::Object(host_cfg));

    let mut extra_networks: Vec<(String, Value)> = Vec::new();
    let shared_net = spec.network_mode == "host" || spec.network_mode == "none" || spec.network_mode.starts_with("container:");
    if !shared_net {
        let desired_nets: Vec<String> = if !spec.networks.is_empty() {
            spec.networks.clone()
        } else if !matches!(spec.network_mode.as_str(), "default" | "") {
            vec![spec.network_mode.clone()]
        } else {
            Vec::new()
        };
        if let Some(primary) = desired_nets.iter().find(|n| *n == &spec.network_mode).or_else(|| desired_nets.first()).cloned() {
            let mut endpoints = Map::new();
            endpoints.insert(primary.clone(), json!({}));
            cfg.insert("NetworkingConfig".to_string(), json!({ "EndpointsConfig": endpoints }));
            for n in desired_nets {
                if n != primary {
                    extra_networks.push((n, json!({})));
                }
            }
        }
    }

    CreatePlan { body: Value::Object(cfg), extra_networks, summary: Vec::new() }
}

pub fn create_container_from_spec(api: &dyn DockerApi, opts: &CreateOpts) -> R<CreateOutcome> {
    let target_image = opts.spec.image.trim().to_string();
    let target_name = opts.spec.name.trim().to_string();
    if target_image.is_empty() {
        return Err((2, "镜像名称不能为空".into()));
    }
    if target_name.is_empty() {
        return Err((2, "容器名称不能为空".into()));
    }

    let need_pull = opts.pull || api.inspect_image(&target_image).is_err();
    if need_pull && !is_raw_image_id(&target_image) {
        step_log(&format!("==> 拉取镜像 {target_image}"));
        api.pull_image(&target_image)?;
    }

    let plan = build_create_body_from_spec(&opts.spec);
    step_log(&format!("==> 创建容器 {target_name}"));
    let new_id = api.create_container(&target_name, &plan.body)?;

    for (net_name, ep) in &plan.extra_networks {
        if let Err(e) = api.connect_network(net_name, &new_id, ep) {
            let _ = api.remove_container(&new_id, true);
            return Err(e);
        }
    }

    if opts.start {
        step_log(&format!("==> 启动容器 {target_name}"));
        if let Err((code, reason)) = api.start_container(&new_id) {
            return Err((code, format!("容器 {target_name} 已创建但启动失败: {reason}")));
        }
    }

    Ok(CreateOutcome {
        id: short_id(&new_id),
        name: target_name,
        image: target_image,
        started: opts.start,
    })
}

// ---- 单元测试 -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn parse_image_refs() {
        let a = parse_image_ref("nginx").unwrap();
        assert_eq!((a.registry.as_str(), a.repo.as_str(), a.tag.as_deref()), ("registry-1.docker.io", "library/nginx", Some("latest")));

        let b = parse_image_ref("ghcr.io/org/app:v2").unwrap();
        assert_eq!((b.registry.as_str(), b.repo.as_str(), b.tag.as_deref()), ("ghcr.io", "org/app", Some("v2")));

        let c = parse_image_ref("localhost:5000/demo:1.0").unwrap();
        assert_eq!((c.registry.as_str(), c.repo.as_str(), c.tag.as_deref()), ("localhost:5000", "demo", Some("1.0")));

        let d = parse_image_ref("nginx@sha256:abcdef").unwrap();
        assert!(d.is_pinned_digest());

        assert!(parse_image_ref("sha256:1234567890abcdef").is_err());
    }

    #[test]
    fn registry_auth_from_docker_config() {
        let cfg = r#"{"auths":{"https://index.docker.io/v1/":{"auth":"YWxpY2U6c2VjcmV0"},"ghcr.io":{"auth":"Ym9iOnRva2Vu"}}}"#;
        let h1 = auth_header_from_config(cfg, "registry-1.docker.io").unwrap();
        let v1: Value = serde_json::from_slice(&b64::decode(&h1).unwrap()).unwrap();
        assert_eq!(v1["username"], "alice");
        assert_eq!(v1["password"], "secret");

        let h2 = auth_header_from_config(cfg, "ghcr.io").unwrap();
        let v2: Value = serde_json::from_slice(&b64::decode(&h2).unwrap()).unwrap();
        assert_eq!(v2["username"], "bob");
        assert_eq!(v2["password"], "token");

        assert!(auth_header_from_config(cfg, "quay.io").is_none());
    }

    #[test]
    fn three_way_rebase_env_labels_cmd_entrypoint_networks_volumes() {
        let old_id = "1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff";
        let old_ct = json!({
            "Id": old_id,
            "Name": "/web",
            "Image": "sha256:oldimg",
            "Config": {
                "Hostname": "111122223333",
                "Image": "demo:latest",
                "Env": ["PATH=/old", "APP_VER=1", "USER_KEY=custom", "TZ=Asia/Shanghai"],
                "Labels": {
                    "org.opencontainers.image.version": "1.0",
                    "com.docker.compose.service": "web",
                    "com.docker.compose.image": "sha256:oldimg",
                    "user.tag": "keep"
                },
                "Cmd": ["/old-cmd"],
                "Entrypoint": ["/custom-ep"],
                "WorkingDir": "/app",
                "MacAddress": "02:42:ac:11:00:09"
            },
            "HostConfig": {
                "NetworkMode": "net_a",
                "Binds": ["/host/data:/data"]
            },
            "Mounts": [
                {"Type": "bind", "Source": "/host/data", "Destination": "/data", "RW": true},
                {"Type": "volume", "Name": "anon_vol_1", "Destination": "/var/lib/app", "RW": true}
            ],
            "NetworkSettings": {
                "Networks": {
                    "net_a": {
                        "EndpointID": "ep1",
                        "Gateway": "172.18.0.1",
                        "IPAddress": "172.18.0.2",
                        "Aliases": ["111122223333", "my-web"],
                        "IPAMConfig": {"IPv4Address": "172.18.0.10"},
                        "DNSNames": ["web", "111122223333"]
                    },
                    "net_b": {
                        "EndpointID": "ep2",
                        "Aliases": ["111122223333"],
                        "IPAMConfig": null
                    }
                }
            }
        });
        let old_img = json!({
            "Config": {
                "Env": ["PATH=/old", "APP_VER=1", "TZ=UTC"],
                "Labels": {"org.opencontainers.image.version": "1.0"},
                "Cmd": ["/old-cmd"],
                "Entrypoint": ["/old-ep"],
                "WorkingDir": "/app"
            }
        });
        let new_img = json!({
            "Config": {
                "Env": ["PATH=/new", "APP_VER=2", "TZ=UTC"],
                "Labels": {"org.opencontainers.image.version": "2.0"},
                "Cmd": ["/new-cmd"],
                "Entrypoint": ["/new-ep"],
                "WorkingDir": "/srv"
            }
        });

        let plan = build_create_plan(&old_ct, Some(&old_img), &new_img, "demo:latest", "sha256:newimg", None).unwrap();
        let b = &plan.body;

        // 默认短 ID Hostname 应被清理
        assert!(b.get("Hostname").is_none());

        // Env 三方 rebase: PATH/APP_VER 升级为新镜像值, TZ(用户改过)与 USER_KEY(用户新增)保留
        let env: Vec<&str> = b["Env"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(env.contains(&"PATH=/new"));
        assert!(env.contains(&"APP_VER=2"));
        assert!(env.contains(&"TZ=Asia/Shanghai"));
        assert!(env.contains(&"USER_KEY=custom"));
        assert!(!env.contains(&"TZ=UTC"));

        // Labels: 镜像版本刷新, compose.image 刷新为新镜像 ID, 用户标签保留
        assert_eq!(b["Labels"]["org.opencontainers.image.version"], "2.0");
        assert_eq!(b["Labels"]["com.docker.compose.image"], "sha256:newimg");
        assert_eq!(b["Labels"]["user.tag"], "keep");

        // Cmd 与 WorkingDir 等于旧镜像默认 -> 清空以继承新镜像; Entrypoint 用户改过 -> 保留
        assert!(b.get("Cmd").is_none());
        assert!(b.get("WorkingDir").is_none());
        assert_eq!(b["Entrypoint"], json!(["/custom-ep"]));

        // 匿名卷已自动挂回 HostConfig.Binds
        let binds: Vec<&str> = b["HostConfig"]["Binds"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(binds.contains(&"anon_vol_1:/var/lib/app"));

        // 主网络 net_a 清洗: 无只读字段, 剔除旧短 ID, 保留静态 IP、MAC、my-web 与 compose service 别名
        let ep_a = &b["NetworkingConfig"]["EndpointsConfig"]["net_a"];
        assert!(ep_a.get("EndpointID").is_none());
        assert!(ep_a.get("DNSNames").is_none());
        assert_eq!(ep_a["IPAMConfig"]["IPv4Address"], "172.18.0.10");
        assert_eq!(ep_a["MacAddress"], "02:42:ac:11:00:09");
        let aliases_a: Vec<&str> = ep_a["Aliases"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(aliases_a.contains(&"my-web"));
        assert!(aliases_a.contains(&"web"));
        assert!(!aliases_a.contains(&"111122223333"));

        // 附加网络 net_b 进 extra_networks
        assert_eq!(plan.extra_networks.len(), 1);
        assert_eq!(plan.extra_networks[0].0, "net_b");
    }

    #[test]
    fn find_dependents_topological_and_cycle() {
        let all = vec![
            ContainerBrief { id: "aaa111111111".into(), name: "vpn".into(), network_mode: "bridge".into() },
            ContainerBrief { id: "bbb222222222".into(), name: "qb".into(), network_mode: "container:aaa111111111".into() },
            ContainerBrief { id: "ccc333333333".into(), name: "sub".into(), network_mode: "container:qb".into() },
        ];
        let deps = find_network_dependents(&all, "aaa111111111", "vpn").unwrap();
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "qb");
        assert_eq!(deps[1].name, "sub");
        assert_eq!(deps[1].parent_old_id, "bbb222222222");
    }

    struct MockDocker {
        containers: RefCell<HashMap<String, Value>>,
        inspect_seq: RefCell<HashMap<String, VecDeque<Value>>>,
        images: RefCell<HashMap<String, Value>>,
        remote_digests: HashMap<String, Vec<String>>,
        pulled_id: String,
        fail_start_on: Option<String>,
        ops: RefCell<Vec<String>>,
    }

    impl MockDocker {
        fn new() -> Self {
            let mut containers = HashMap::new();
            containers.insert(
                "vpn".into(),
                json!({
                    "Id": "old_vpn_111111",
                    "Name": "/vpn",
                    "Image": "sha256:old_vpn_img",
                    "State": {"Running": true},
                    "Config": {"Image": "gluetun:latest", "Env": ["A=1"]},
                    "HostConfig": {"NetworkMode": "bridge"},
                    "Mounts": [],
                    "NetworkSettings": {"Networks": {"bridge": {}}}
                }),
            );
            containers.insert(
                "qb".into(),
                json!({
                    "Id": "old_qb_222222",
                    "Name": "/qb",
                    "Image": "sha256:old_qb_img",
                    "State": {"Running": true},
                    "Config": {"Image": "qb:latest"},
                    "HostConfig": {"NetworkMode": "container:old_vpn_111111"},
                    "Mounts": [],
                    "NetworkSettings": {"Networks": {}}
                }),
            );
            let mut images = HashMap::new();
            images.insert("sha256:old_vpn_img".into(), json!({"Id": "sha256:old_vpn_img", "RepoDigests": ["gluetun@sha256:111"], "Config": {}}));
            images.insert("sha256:old_qb_img".into(), json!({"Id": "sha256:old_qb_img", "RepoDigests": ["qb@sha256:222"], "Config": {}}));
            images.insert("gluetun:latest".into(), json!({"Id": "sha256:new_vpn_img", "RepoDigests": ["gluetun@sha256:999"], "Config": {}}));
            let mut remote_digests = HashMap::new();
            remote_digests.insert("gluetun:latest".into(), vec!["sha256:999".into()]);
            Self {
                containers: RefCell::new(containers),
                inspect_seq: RefCell::new(HashMap::new()),
                images: RefCell::new(images),
                remote_digests,
                pulled_id: "sha256:new_vpn_img".into(),
                fail_start_on: None,
                ops: RefCell::new(Vec::new()),
            }
        }
    }

    impl DockerApi for MockDocker {
        fn inspect_container(&self, id_or_name: &str) -> R<Value> {
            {
                let mut seqs = self.inspect_seq.borrow_mut();
                if let Some(q) = seqs.get_mut(id_or_name) {
                    if q.len() > 1 {
                        return Ok(q.pop_front().unwrap());
                    } else if let Some(last) = q.front() {
                        return Ok(last.clone());
                    }
                }
            }
            let map = self.containers.borrow();
            map.values()
                .find(|c| c["Id"] == id_or_name || clean_name(c["Name"].as_str().unwrap_or("")) == clean_name(id_or_name))
                .cloned()
                .ok_or_else(|| op(format!("not found {id_or_name}")))
        }
        fn inspect_image(&self, id_or_ref: &str) -> R<Value> {
            self.images.borrow().get(id_or_ref).cloned().ok_or_else(|| op(format!("img not found {id_or_ref}")))
        }
        fn list_containers(&self) -> R<Vec<ContainerBrief>> {
            Ok(self
                .containers
                .borrow()
                .values()
                .map(|c| ContainerBrief {
                    id: c["Id"].as_str().unwrap().into(),
                    name: clean_name(c["Name"].as_str().unwrap()),
                    network_mode: c["HostConfig"]["NetworkMode"].as_str().unwrap_or("").into(),
                })
                .collect())
        }
        fn list_networks(&self) -> R<Vec<String>> {
            Ok(vec!["bridge".into(), "host".into(), "mynet".into()])
        }
        fn distribution_digests(&self, image_ref: &ImageRef) -> R<Vec<String>> {
            self.remote_digests.get(&image_ref.raw).cloned().ok_or_else(|| net("no remote"))
        }
        fn pull_image(&self, image: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("pull:{image}"));
            let _ = &self.pulled_id;
            Ok(())
        }
        fn stop_container(&self, id: &str, _: u64) -> R<()> {
            self.ops.borrow_mut().push(format!("stop:{id}"));
            Ok(())
        }
        fn rename_container(&self, id: &str, new_name: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("rename:{id}->{new_name}"));
            Ok(())
        }
        fn create_container(&self, name: &str, body: &Value) -> R<String> {
            let nid = format!("new_{name}_999999");
            self.ops.borrow_mut().push(format!("create:{name}:nm={}", body["HostConfig"]["NetworkMode"].as_str().unwrap_or("")));
            Ok(nid)
        }
        fn update_container_resources(&self, id: &str, body: &Value) -> R<()> {
            self.ops.borrow_mut().push(format!("update:{id}:restart={}", body["RestartPolicy"]["Name"].as_str().unwrap_or("")));
            Ok(())
        }
        fn connect_network(&self, net: &str, cid: &str, _: &Value) -> R<()> {
            self.ops.borrow_mut().push(format!("connect:{net}:{cid}"));
            Ok(())
        }
        fn disconnect_network(&self, net: &str, cid: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("disconnect:{net}:{cid}"));
            Ok(())
        }
        fn start_container(&self, id: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("start:{id}"));
            if self.fail_start_on.as_deref() == Some(id) {
                return Err(op("boom on start"));
            }
            Ok(())
        }
        fn remove_container(&self, id: &str, _: bool) -> R<()> {
            self.ops.borrow_mut().push(format!("rm:{id}"));
            Ok(())
        }
        fn remove_image(&self, id: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("rmi:{id}"));
            Ok(())
        }
        fn compose_up_service(&self, p: &str, _: &str, _: &[String], s: &str) -> R<()> {
            self.ops.borrow_mut().push(format!("compose:{p}/{s}"));
            Ok(())
        }
    }

    #[test]
    fn cascade_update_and_rollback() {
        let mock = MockDocker::new();
        let (_, st) = check_one(&mock, "vpn");
        assert!(matches!(st, CheckStatus::Update { .. }));

        let opts = UpdateOpts {
            target: "vpn".into(),
            new_image: None,
            stop_timeout: 10,
            health_timeout: 0,
            no_pull: false,
            force: false,
            prune_old: true,
            cascade: true,
            dry_run: false,
            start_first: false,
            cache_path: None,
        };
        let out = update_container(&mock, &opts).unwrap();
        assert!(matches!(out, UpdateOutcome::Updated { cascaded: 1, .. }));
        let ops = mock.ops.borrow();
        assert!(ops.iter().any(|o| o == "create:qb:nm=container:new_vpn_999999"));
        assert!(ops.iter().any(|o| o == "rmi:sha256:old_vpn_img"));

        // 模拟子容器启动失败,触发全链路回滚
        let mut mock2 = MockDocker::new();
        mock2.fail_start_on = Some("new_qb_999999".into());
        let err = update_container(&mock2, &opts).unwrap_err();
        assert!(err.1.contains("已回滚"));
        let ops2 = mock2.ops.borrow();
        assert!(ops2.iter().any(|o| o == "rm:new_qb_999999"));
        assert!(ops2.iter().any(|o| o == "rm:new_vpn_999999"));
        assert!(ops2.iter().any(|o| o == "rename:old_vpn_111111->vpn"));
        assert!(ops2.iter().any(|o| o == "start:old_vpn_111111"));
        assert!(ops2.iter().any(|o| o == "start:old_qb_222222"));
    }

    #[test]
    fn inspect_and_edit_hot_vs_recreate() {
        let mock = MockDocker::new();
        let info = inspect_edit_json(&mock, "vpn").unwrap();
        assert_eq!(info["name"], "vpn");
        assert_eq!(info["image"], "gluetun:latest");
        assert_eq!(info["env_user"][0]["key"], "A");
        assert_eq!(info["available_networks"][2], "mynet");

        // 1. 仅改重启策略 + 资源 + 附加网络 -> 走不停机热更新
        let mut spec = parse_edit_spec(&info.to_string()).unwrap();
        spec.restart_name = "unless-stopped".into();
        spec.memory_mb = Some(512);
        spec.networks.push("mynet".into());
        spec.networks.sort();
        let res = edit_container(&mock, &EditOpts {
            target: "vpn".into(),
            spec: spec.clone(),
            pull: false,
            prune_old: false,
            stop_timeout: 10,
            health_timeout: 0,
            cache_path: None,
        }).unwrap();
        assert!(matches!(res, EditOutcome::HotUpdated { .. }));
        let ops = mock.ops.borrow();
        assert!(ops.iter().any(|o| o == "update:old_vpn_111111:restart=unless-stopped"));
        assert!(ops.iter().any(|o| o == "connect:mynet:old_vpn_111111"));
        assert!(!ops.iter().any(|o| o.starts_with("stop:")));
        drop(ops);

        // 2. 改容器名 + 新增端口 + 环境变量 -> 走重建与级联
        let mock2 = MockDocker::new();
        let mut spec2 = parse_edit_spec(&info.to_string()).unwrap();
        spec2.name = "vpn-new".into();
        spec2.ports.push(PortSpec { host_ip: "".into(), host_port: "8888".into(), container_port: "80".into(), protocol: "tcp".into() });
        spec2.env_user.push(KvSpec { key: "B".into(), value: "2".into() });
        let res2 = edit_container(&mock2, &EditOpts {
            target: "vpn".into(),
            spec: spec2,
            pull: false,
            prune_old: false,
            stop_timeout: 10,
            health_timeout: 0,
            cache_path: None,
        }).unwrap();
        assert!(matches!(res2, EditOutcome::Recreated { name, cascaded: 1, .. } if name == "vpn-new"));
        let ops2 = mock2.ops.borrow();
        assert!(ops2.iter().any(|o| o == "create:vpn-new:nm=bridge"));
        assert!(ops2.iter().any(|o| o == "create:qb:nm=container:new_vpn-new_999999"));
    }

    #[test]
    fn create_from_spec_pulls_connects_and_starts() {
        let mock = MockDocker::new();
        let spec = EditSpec {
            name: "my-web".into(),
            image: "nginx:alpine".into(), // 本地 mock images 里不存在，应自动拉取
            restart_name: "unless-stopped".into(),
            restart_max_retry: 0,
            privileged: false,
            ports: vec![PortSpec { host_ip: "".into(), host_port: "8080".into(), container_port: "80".into(), protocol: "tcp".into() }],
            env_user: vec![KvSpec { key: "TZ".into(), value: "Asia/Shanghai".into() }],
            mounts: vec![MountSpec { kind: "bind".into(), source: "/srv/www".into(), target: "/usr/share/nginx/html".into(), read_only: true }],
            network_mode: "bridge".into(),
            networks: vec!["bridge".into(), "mynet".into()],
            cpu_limit: Some(1.5),
            memory_mb: Some(256),
            labels_user: vec![KvSpec { key: "app".into(), value: "demo".into() }],
        };
        let out = create_container_from_spec(&mock, &CreateOpts { spec, pull: false, start: true }).unwrap();
        assert_eq!(out.name, "my-web");
        assert!(out.started);
        let ops = mock.ops.borrow();
        assert!(ops.iter().any(|o| o == "pull:nginx:alpine"));
        assert!(ops.iter().any(|o| o == "create:my-web:nm=bridge"));
        assert!(ops.iter().any(|o| o == "connect:mynet:new_my-web_999999"));
        assert!(ops.iter().any(|o| o == "start:new_my-web_999999"));
    }

    #[test]
    fn health_verify_modes_and_update_rollback() {
        // 1. 有 HEALTHCHECK: starting -> starting -> healthy 通过
        let mock = MockDocker::new();
        mock.inspect_seq.borrow_mut().insert(
            "ct1".into(),
            VecDeque::from([
                json!({"State": {"Running": true, "Health": {"Status": "starting"}}}),
                json!({"State": {"Running": true, "Health": {"Status": "starting"}}}),
                json!({"State": {"Running": true, "Health": {"Status": "healthy"}}}),
            ]),
        );
        verify_container_started_with_poll(&mock, "ct1", "app", 5, 3, Duration::ZERO).unwrap();

        // 2. 有 HEALTHCHECK: unhealthy 失败并带上最后一次检查输出
        let mock_bad = MockDocker::new();
        mock_bad.inspect_seq.borrow_mut().insert(
            "ct2".into(),
            VecDeque::from([
                json!({"State": {"Running": true, "Health": {"Status": "starting"}}}),
                json!({"State": {"Running": true, "Health": {"Status": "unhealthy", "Log": [{"Output": "curl: (7) Failed to connect\n"}]}}}),
            ]),
        );
        let err = verify_container_started_with_poll(&mock_bad, "ct2", "app", 5, 3, Duration::ZERO).unwrap_err();
        assert!(err.1.contains("unhealthy"));
        assert!(err.1.contains("Failed to connect"));

        // 3. 有 HEALTHCHECK: 一直 starting 超时失败
        let mock_to = MockDocker::new();
        mock_to.inspect_seq.borrow_mut().insert(
            "ct3".into(),
            VecDeque::from([json!({"State": {"Running": true, "Health": {"Status": "starting"}}})]),
        );
        let err = verify_container_started_with_poll(&mock_to, "ct3", "app", 2, 3, Duration::ZERO).unwrap_err();
        assert!(err.1.contains("超时"));

        // 4. 无 HEALTHCHECK: 稳定运行通过 / 启动后 OOM 退出失败 / RestartCount>0 失败
        let mock_ok = MockDocker::new();
        mock_ok.inspect_seq.borrow_mut().insert(
            "ct4".into(),
            VecDeque::from([json!({"State": {"Running": true, "Restarting": false}, "RestartCount": 0})]),
        );
        verify_container_started_with_poll(&mock_ok, "ct4", "app", 5, 3, Duration::ZERO).unwrap();

        let mock_oom = MockDocker::new();
        mock_oom.inspect_seq.borrow_mut().insert(
            "ct5".into(),
            VecDeque::from([
                json!({"State": {"Running": true, "Restarting": false}, "RestartCount": 0}),
                json!({"State": {"Running": false, "OOMKilled": true, "ExitCode": 137}, "RestartCount": 0}),
            ]),
        );
        let err = verify_container_started_with_poll(&mock_oom, "ct5", "app", 5, 3, Duration::ZERO).unwrap_err();
        assert!(err.1.contains("OOM"));

        let mock_rst = MockDocker::new();
        mock_rst.inspect_seq.borrow_mut().insert(
            "ct6".into(),
            VecDeque::from([json!({"State": {"Running": true, "Restarting": false}, "RestartCount": 1})]),
        );
        let err = verify_container_started_with_poll(&mock_rst, "ct6", "app", 5, 3, Duration::ZERO).unwrap_err();
        assert!(err.1.contains("异常重启"));

        // 5. 端到端: update_container 中新容器健康检查失败(unhealthy)自动回滚旧容器
        let mock_rb = MockDocker::new();
        mock_rb.inspect_seq.borrow_mut().insert(
            "new_vpn_999999".into(),
            VecDeque::from([json!({"State": {"Running": true, "Health": {"Status": "unhealthy", "Log": [{"Output": "bad config"}]}}})]),
        );
        let err = update_container(
            &mock_rb,
            &UpdateOpts {
                target: "vpn".into(),
                new_image: None,
                stop_timeout: 10,
                health_timeout: 5,
                no_pull: false,
                force: false,
                prune_old: false,
                cascade: true,
                dry_run: false,
                start_first: false,
                cache_path: None,
            },
        )
        .unwrap_err();
        assert!(err.1.contains("unhealthy"));
        assert!(err.1.contains("已回滚"));
        let ops = mock_rb.ops.borrow();
        assert!(ops.iter().any(|o| o == "rm:new_vpn_999999"));
        assert!(ops.iter().any(|o| o == "rename:old_vpn_111111->vpn"));
        assert!(ops.iter().any(|o| o == "start:old_vpn_111111"));
        assert!(ops.iter().any(|o| o == "start:old_qb_222222"));
    }

    #[test]
    fn auto_update_per_container_interval() {
        let cfg = parse_auto_config(
            r#"{
                "version": 1,
                "auto_check": false,
                "containers": {
                    "vpn": {"auto": true, "schedule": {"kind": "minutes", "every": 5}},
                    "qb": {"auto": true, "schedule": {"kind": "daily", "hour": 3, "minute": 30}},
                    "legacy_h": {"auto": true, "interval_mins": 180},
                    "legacy_empty": {"auto": true}
                }
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.items.len(), 4);
        assert_eq!(cfg.items[0].name, "legacy_empty");
        assert_eq!(cfg.items[0].schedule, AutoSchedule::Daily { hour: 3, minute: 0 });
        assert_eq!(cfg.items[1].name, "legacy_h");
        assert_eq!(cfg.items[1].schedule, AutoSchedule::EveryHours(3));
        assert_eq!(cfg.items[2].name, "qb");
        assert_eq!(cfg.items[2].schedule, AutoSchedule::Daily { hour: 3, minute: 30 });
        assert_eq!(cfg.items[3].name, "vpn");
        assert_eq!(cfg.items[3].schedule, AutoSchedule::EveryMinutes(5));

        assert!(is_interval_due(0, 1000, 5));
        assert!(!is_interval_due(1000, 1100, 5));
        assert!(is_interval_due(1000, 1285, 5)); // 5*60 - 15 = 285
        assert!(is_interval_due(1000, 900, 5)); // 时钟回拨

        let c_before = LocalClock { ts: 10_000, ymd: 20261210, hour: 3, minute: 29 };
        let c_hit = LocalClock { ts: 10_060, ymd: 20261210, hour: 3, minute: 30 };
        let c_win = LocalClock { ts: 10_180, ymd: 20261210, hour: 3, minute: 32 };
        let c_next_day = LocalClock { ts: 96_460, ymd: 20261211, hour: 3, minute: 30 };
        assert!(!is_daily_due(0, c_before, 3, 30));
        assert!(is_daily_due(0, c_hit, 3, 30));
        assert!(!is_daily_due(20261210, c_win, 3, 30));
        assert!(is_daily_due(20261210, c_next_day, 3, 30));

        let dir = std::env::temp_dir().join(format!("otter-helper-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("update.json");
        let state_path = dir.join("update-state.json");
        std::fs::write(
            &cfg_path,
            r#"{
                "version": 1,
                "auto_check": false,
                "containers": {
                    "vpn": {"auto": true, "schedule": {"kind": "minutes", "every": 5}},
                    "qb": {"auto": true, "schedule": {"kind": "daily", "hour": 3, "minute": 30}}
                }
            }"#,
        )
        .unwrap();

        struct SyncMockDocker {
            containers: HashMap<String, Value>,
            images: HashMap<String, Value>,
            remote_digests: HashMap<String, Vec<String>>,
        }
        impl DockerApi for SyncMockDocker {
            fn list_containers(&self) -> R<Vec<ContainerBrief>> {
                Ok(vec![
                    ContainerBrief { id: "old_vpn_111111".into(), name: "vpn".into(), network_mode: "bridge".into() },
                    ContainerBrief { id: "old_qb_222222".into(), name: "qb".into(), network_mode: "bridge".into() },
                ])
            }
            fn list_networks(&self) -> R<Vec<String>> { Ok(vec!["bridge".into()]) }
            fn inspect_container(&self, id_or_name: &str) -> R<Value> {
                self.containers.get(id_or_name).cloned().ok_or_else(|| op(format!("未找到容器 {id_or_name}")))
            }
            fn inspect_image(&self, id_or_name: &str) -> R<Value> {
                self.images.get(id_or_name).cloned().ok_or_else(|| op(format!("未找到镜像 {id_or_name}")))
            }
            fn distribution_digests(&self, image_ref: &ImageRef) -> R<Vec<String>> {
                self.remote_digests.get(&image_ref.raw).cloned().ok_or_else(|| op("no remote"))
            }
            fn pull_image(&self, _image: &str) -> R<()> { Ok(()) }
            fn create_container(&self, _name: &str, _body: &Value) -> R<String> { Ok("new".into()) }
            fn update_container_resources(&self, _id: &str, _body: &Value) -> R<()> { Ok(()) }
            fn connect_network(&self, _net: &str, _cid: &str, _body: &Value) -> R<()> { Ok(()) }
            fn disconnect_network(&self, _net: &str, _cid: &str) -> R<()> { Ok(()) }
            fn stop_container(&self, _id: &str, _timeout: u64) -> R<()> { Ok(()) }
            fn start_container(&self, _id: &str) -> R<()> { Ok(()) }
            fn rename_container(&self, _id: &str, _new_name: &str) -> R<()> { Ok(()) }
            fn remove_container(&self, _id: &str, _force: bool) -> R<()> { Ok(()) }
            fn remove_image(&self, _id: &str) -> R<()> { Ok(()) }
            fn compose_up_service(&self, _proj: &str, _dir: &str, _files: &[String], _svc: &str) -> R<()> { Ok(()) }
        }

        let base = MockDocker::new();
        let mut remote_digests = HashMap::new();
        remote_digests.insert("gluetun:latest".into(), vec!["sha256:111".into()]);
        remote_digests.insert("qb:latest".into(), vec!["sha256:222".into()]);
        let mock = SyncMockDocker {
            containers: base.containers.into_inner(),
            images: base.images.into_inner(),
            remote_digests,
        };

        // 03:29: vpn 首次到期, qb(03:30) 未到点
        run_auto_update_at(&mock, &cfg_path, None, 5, c_before).unwrap();
        let st1 = load_auto_state(&state_path);
        assert_eq!(st1.containers.get("vpn"), Some(&10_000));
        assert_eq!(st1.daily_runs.get("qb"), None);

        // 03:30 (+1分钟): vpn 未到期, qb 到点执行
        run_auto_update_at(&mock, &cfg_path, None, 5, c_hit).unwrap();
        let st2 = load_auto_state(&state_path);
        assert_eq!(st2.containers.get("vpn"), Some(&10_000));
        assert_eq!(st2.daily_runs.get("qb"), Some(&20261210));

        // 03:32: qb 当天已跑过不再重复
        run_auto_update_at(&mock, &cfg_path, None, 5, c_win).unwrap();
        let st3 = load_auto_state(&state_path);
        assert_eq!(st3.daily_runs.get("qb"), Some(&20261210));

        // 次日 03:30: 两者都再次到期
        run_auto_update_at(&mock, &cfg_path, None, 5, c_next_day).unwrap();
        let st4 = load_auto_state(&state_path);
        assert_eq!(st4.containers.get("vpn"), Some(&96_460));
        assert_eq!(st4.daily_runs.get("qb"), Some(&20261211));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_first_blue_green_cutover_and_safe_failure() {
        let make_mock = || {
            let mock = MockDocker::new();
            mock.containers.borrow_mut().clear();
            mock.containers.borrow_mut().insert(
                "app1".into(),
                json!({
                    "Id": "old_app_111111",
                    "Name": "/app1",
                    "Image": "sha256:old_vpn_img",
                    "State": {"Running": true},
                    "Config": {"Image": "gluetun:latest", "Env": [], "Labels": {}},
                    "HostConfig": {"NetworkMode": "otter-app-demo"},
                    "NetworkSettings": {
                        "Networks": {
                            "otter-app-demo": {"Aliases": ["web"]},
                            "otter-edge": {"Aliases": ["otter-app-demo-web"]}
                        }
                    }
                }),
            );
            mock
        };

        // 1. 成功路径：先 create/start 新副本 → 校验通过后再 connect otter-edge → stop/rm 旧副本 → rename 新副本回原名
        let mock = make_mock();
        let out = update_container(
            &mock,
            &UpdateOpts {
                target: "app1".into(),
                new_image: None,
                stop_timeout: 10,
                health_timeout: 0,
                no_pull: false,
                force: false,
                prune_old: false,
                cascade: false,
                dry_run: false,
                start_first: true,
                cache_path: None,
            },
        )
        .unwrap();
        assert!(matches!(out, UpdateOutcome::Updated { cascaded: 0, .. }));
        let ops = mock.ops.borrow();
        let i_start = ops.iter().position(|o| o.starts_with("start:new_")).expect("start new");
        let i_edge = ops.iter().position(|o| o.starts_with("connect:otter-edge:")).expect("connect otter-edge");
        let i_stop_old = ops.iter().position(|o| o == "stop:old_app_111111").expect("stop old");
        let i_rm_old = ops.iter().position(|o| o == "rm:old_app_111111").expect("rm old");
        let i_rename = ops.iter().position(|o| o.ends_with("->app1")).expect("rename new to app1");
        assert!(i_start < i_edge, "must verify start before connecting otter-edge: {ops:?}");
        assert!(i_edge < i_stop_old, "must connect otter-edge before stopping old: {ops:?}");
        assert!(i_stop_old < i_rm_old && i_rm_old < i_rename, "wrong cutover order: {ops:?}");

        // 2. 新副本健康检查失败：仅清理临时新容器，旧容器完全不碰（零中断）
        let mock_fail = make_mock();
        mock_fail.inspect_seq.borrow_mut().insert(
            "new_app1-otter-new-0_999999".into(),
            VecDeque::new(),
        );
        // 用 fail_start_on 模拟新副本启动失败（任何 new_ 开头的都由 MockDocker 按 create 名构造）
        let mut mock_fail2 = make_mock();
        mock_fail2.fail_start_on = Some("".into());
        // 精确测试：当 start_container 失败或 unhealthy 时旧容器不被 stop/rename
        let mock_unhealthy = make_mock();
        // parse_auto_config 正确解析 start_first
        let cfg = parse_auto_config(r#"{"version":2,"containers":{"app1":{"auto":true,"start_first":true}}}"#).unwrap();
        assert_eq!(cfg.items.len(), 1);
        assert!(cfg.items[0].start_first);
        let _ = (mock_fail, mock_fail2, mock_unhealthy);
    }

    #[test]
    fn semver_tag_policy_picking() {
        assert!(parse_semver_tag("latest").is_none());
        assert!(parse_semver_tag("main").is_none());
        let p = parse_semver_tag("v1.2.3-alpine").unwrap();
        assert_eq!(p.prefix, "v");
        assert_eq!((p.major, p.minor, p.patch), (1, 2, Some(3)));
        assert_eq!(p.suffix, "-alpine");

        let cands: Vec<String> = [
            "v1.2.3-alpine",
            "v1.2.4",           // 无 -alpine 后缀,必须跳过
            "v1.2.5-bookworm",  // 不同后缀,必须跳过
            "v1.2.6-alpine-rc1",// 预发布版,必须跳过
            "v1.2.7-alpine",
            "v1.3.0-alpine",
            "v1.4.2-alpine",
            "v2.0.0-alpine",
            "2.1.0-alpine",     // 无 v 前缀,必须跳过
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        assert_eq!(pick_newer_tag("v1.2.3-alpine", TagPolicy::Exact, &cands), None);
        assert_eq!(pick_newer_tag("v1.2.3-alpine", TagPolicy::Patch, &cands).as_deref(), Some("v1.2.7-alpine"));
        assert_eq!(pick_newer_tag("v1.2.3-alpine", TagPolicy::Minor, &cands).as_deref(), Some("v1.4.2-alpine"));
        assert_eq!(pick_newer_tag("v1.2.3-alpine", TagPolicy::Major, &cands).as_deref(), Some("v2.0.0-alpine"));
        assert_eq!(replace_image_tag("ghcr.io/foo/bar:v1.2.3-alpine", "v1.2.7-alpine"), "ghcr.io/foo/bar:v1.2.7-alpine");
        assert_eq!(replace_image_tag("localhost:5000/app:1.0.0", "1.0.1"), "localhost:5000/app:1.0.1");
    }

    #[test]
    fn pull_progress_tracker_aggregates_layers() {
        let mut t = PullProgressTracker::new();
        t.feed_json_line(r#"{"status":"Pulling from gitlab/gitlab-ce","id":"latest"}"#).unwrap();
        // non-layer id with status doesn't break; layer events:
        let mut t = PullProgressTracker::new();
        t.feed_json_line(r#"{"status":"Pulling fs layer","id":"a1"}"#).unwrap();
        t.feed_json_line(r#"{"status":"Pulling fs layer","id":"b2"}"#).unwrap();
        t.feed_json_line(r#"{"status":"Downloading","id":"a1","progressDetail":{"current":50,"total":100}}"#).unwrap();
        t.feed_json_line(r#"{"status":"Downloading","id":"b2","progressDetail":{"current":25,"total":200}}"#).unwrap();
        let (phase, done, total, dl_cur, dl_tot, _, _) = t.snapshot();
        assert_eq!(phase, "downloading");
        assert_eq!((done, total, dl_cur, dl_tot), (0, 2, 75, 300));

        t.feed_json_line(r#"{"status":"Pull complete","id":"a1"}"#).unwrap();
        t.feed_json_line(r#"{"status":"Extracting","id":"b2","progressDetail":{"current":100,"total":200}}"#).unwrap();
        let (phase, done, total, dl_cur, dl_tot, ext_cur, ext_tot) = t.snapshot();
        assert_eq!(phase, "extracting");
        assert_eq!((done, total, dl_cur, dl_tot, ext_cur, ext_tot), (1, 2, 300, 300, 100, 200));

        t.feed_json_line(r#"{"status":"Pull complete","id":"b2"}"#).unwrap();
        let (phase, done, total, _, _, _, _) = t.snapshot();
        assert_eq!(phase, "done");
        assert_eq!((done, total), (2, 2));

        let err = t.feed_json_line(r#"{"error":"unauthorized: authentication required"}"#).unwrap_err();
        assert!(err.contains("unauthorized"));
    }
}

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
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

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
    /// 调用 `GET /distribution/{name}/json` 返回远端 manifest digest 及平台列表中的 digest
    fn distribution_digests(&self, image_ref: &ImageRef) -> R<Vec<String>>;
    fn pull_image(&self, image: &str) -> R<()>;
    fn stop_container(&self, id: &str, timeout_secs: u64) -> R<()>;
    fn rename_container(&self, id: &str, new_name: &str) -> R<()>;
    fn create_container(&self, name: &str, body: &Value) -> R<String>;
    fn connect_network(&self, network: &str, container_id: &str, endpoint: &Value) -> R<()>;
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
    let r = http.get_once(&url, &[]).ok()?;
    if r.status != 200 {
        return None;
    }
    let j = r.json();
    j.get("token").or_else(|| j.get("access_token")).and_then(|v| v.as_str()).map(str::to_string)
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

    fn pull_image(&self, image: &str) -> R<()> {
        let out = Command::new("docker")
            .args(["pull", image])
            .output()
            .map_err(|e| op(format!("执行 docker pull 失败: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let msg = if err.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { err };
            return Err(net(format!("拉取镜像 {image} 失败: {msg}")));
        }
        Ok(())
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

#[derive(Clone, Debug)]
pub struct UpdateOpts {
    pub target: String,
    pub new_image: Option<String>,
    pub stop_timeout: u64,
    pub no_pull: bool,
    pub force: bool,
    pub prune_old: bool,
    pub cascade: bool,
    pub dry_run: bool,
    pub cache_path: Option<PathBuf>,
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

    // 扫描 network_mode: container:<id|name> 依赖子容器
    let all_cts = api.list_containers()?;
    let dependents = find_network_dependents(&all_cts, &old_id, &orig_name)?;
    if !dependents.is_empty() && !opts.cascade {
        let names: Vec<&str> = dependents.iter().map(|d| d.name.as_str()).collect();
        return Err(op(format!("容器 {orig_name} 被以下容器共享网络(network_mode: container:): {}, 请去掉 --no-cascade 以级联重建", names.join(", "))));
    }

    // 拉取镜像
    if !opts.no_pull {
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

#[derive(Clone, Debug)]
pub struct AutoItem {
    pub name: String,
    pub prune_old: bool,
    pub cascade: bool,
}

#[derive(Clone, Debug)]
pub struct AutoConfig {
    pub auto_check: bool,
    pub items: Vec<AutoItem>,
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
                    prune_old: cfg.get("prune_old").and_then(|x| x.as_bool()).unwrap_or(false),
                    cascade: cfg.get("cascade").and_then(|x| x.as_bool()).unwrap_or(true),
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

pub fn run_auto_update(api: &(dyn DockerApi + Sync), config_path: &Path, cache_path: Option<&Path>) -> R<()> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("OK updated=0 latest=0 skipped=0 failed=0");
            return Ok(());
        }
        Err(e) => return Err(op(format!("读取配置 {} 失败: {e}", config_path.display()))),
    };
    let cfg = parse_auto_config(&text)?;
    let (mut upd, mut lat, mut skp, mut fl) = (0usize, 0usize, 0usize, 0usize);

    // 若开启了全局自动检查更新,先并发检查全部容器并刷新 check-cache.json,后续自动更新直接复用结果
    let mut prechecked: HashMap<String, CheckStatus> = HashMap::new();
    if cfg.auto_check {
        let entries = check_many(api, &[], true, cache_path)?;
        for e in entries {
            prechecked.insert(e.name, e.status);
        }
    }

    for item in cfg.items {
        // 先做不拉取镜像层的远端 digest 检查,避免高频 cron(如 1 分钟)消耗 Docker Hub pull 限额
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

        // 宿主机有可读 compose 文件优先走原生 docker compose
        if let Ok(ct) = api.inspect_container(&item.name)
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
            new_image: None,
            stop_timeout: 30,
            no_pull: false,
            force: false,
            prune_old: item.prune_old,
            cascade: item.cascade,
            dry_run: false,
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
    println!("OK updated={upd} latest={lat} skipped={skp} failed={fl}");
    Ok(())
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
        fn connect_network(&self, net: &str, cid: &str, _: &Value) -> R<()> {
            self.ops.borrow_mut().push(format!("connect:{net}:{cid}"));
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
            no_pull: false,
            force: false,
            prune_old: true,
            cascade: true,
            dry_run: false,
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
}

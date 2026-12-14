//! 通过 Docker Engine Unix Socket 一次性并发采集容器、镜像、存储卷、版本与空闲堆栈目录快照。
//! 替代客户端每轮 5 路并行 `docker` CLI 子进程调用，显著降低刷新延迟与服务器 CPU 开销。

use crate::docker_sock::DockerSock;
use crate::util::{R, op};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct SnapshotOpts<'a> {
    pub socket: &'a Path,
    pub timeout: Duration,
    pub full: bool,
    pub ver: bool,
    pub compose_dir: &'a Path,
}

fn short_id(raw: &str) -> String {
    let s = raw.strip_prefix("sha256:").unwrap_or(raw).trim();
    s.chars().take(12).collect()
}

fn fmt_size_si(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2}GB", b / GB)
    } else if b >= MB {
        format!("{:.1}MB", b / MB)
    } else if b >= KB {
        format!("{:.1}kB", b / KB)
    } else {
        format!("{bytes}B")
    }
}

fn fmt_created_since(created_unix: i64, now_unix: i64) -> String {
    if created_unix <= 0 {
        return String::new();
    }
    let diff = now_unix.saturating_sub(created_unix);
    if diff < 60 {
        format!("{diff} seconds ago")
    } else if diff < 3600 {
        let m = diff / 60;
        if m == 1 { "About a minute ago".into() } else { format!("{m} minutes ago") }
    } else if diff < 86400 {
        let h = diff / 3600;
        if h == 1 { "About an hour ago".into() } else { format!("{h} hours ago") }
    } else if diff < 86400 * 14 {
        let d = diff / 86400;
        if d == 1 { "24 hours ago".into() } else { format!("{d} days ago") }
    } else if diff < 86400 * 60 {
        let w = diff / (86400 * 7);
        if w <= 1 { "1 week ago".into() } else { format!("{w} weeks ago") }
    } else if diff < 86400 * 365 {
        let mo = diff / (86400 * 30);
        if mo <= 1 { "1 month ago".into() } else { format!("{mo} months ago") }
    } else {
        let y = diff / (86400 * 365);
        if y <= 1 { "1 year ago".into() } else { format!("{y} years ago") }
    }
}

fn parse_containers_api(arr: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(arr.len());
    for c in arr {
        let id = short_id(c.get("Id").and_then(Value::as_str).unwrap_or(""));
        if id.is_empty() {
            continue;
        }
        let name = c
            .get("Names")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        let image = c.get("Image").and_then(Value::as_str).unwrap_or("").to_string();
        let state = c.get("State").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let status = c.get("Status").and_then(Value::as_str).unwrap_or("").to_string();

        let labels = c.get("Labels").and_then(Value::as_object);
        let lbl = |k: &str| -> String {
            labels
                .and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_string()
        };
        let project = lbl("com.docker.compose.project");
        let service = lbl("com.docker.compose.service");
        let created_by = lbl("createdBy");
        let app = lbl("otter.app");

        let mut ports: Vec<String> = Vec::new();
        let mut publish: Vec<Value> = Vec::new();
        let mut seen_pub: Vec<(String, String, String, String)> = Vec::new();
        if let Some(ps) = c.get("Ports").and_then(Value::as_array) {
            for p in ps {
                let priv_port = p.get("PrivatePort").and_then(Value::as_u64).unwrap_or(0);
                if priv_port == 0 {
                    continue;
                }
                let proto = p.get("Type").and_then(Value::as_str).unwrap_or("tcp").to_string();
                let pub_port = p.get("PublicPort").and_then(Value::as_u64).filter(|&n| n > 0);
                if let Some(hp) = pub_port {
                    let short = format!("{hp}->{priv_port}/{proto}");
                    if !ports.iter().any(|x| x == &short) {
                        ports.push(short);
                    }
                    let raw_ip = p.get("IP").and_then(Value::as_str).unwrap_or("0.0.0.0").trim();
                    let ip = if raw_ip.is_empty() || raw_ip == "::" { "0.0.0.0" } else { raw_ip }.to_string();
                    let key = (ip.clone(), hp.to_string(), priv_port.to_string(), proto.clone());
                    if !seen_pub.contains(&key) {
                        seen_pub.push(key);
                        publish.push(json!({
                            "ip": ip,
                            "host": hp.to_string(),
                            "container": priv_port.to_string(),
                            "proto": proto,
                        }));
                    }
                } else {
                    let short = format!("{priv_port}/{proto}");
                    if !ports.iter().any(|x| x == &short) {
                        ports.push(short);
                    }
                }
            }
        }

        let mut mounts: Vec<String> = Vec::new();
        if let Some(ms) = c.get("Mounts").and_then(Value::as_array) {
            for m in ms {
                let val = m
                    .get("Name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| m.get("Source").and_then(Value::as_str).filter(|s| !s.is_empty()));
                if let Some(v) = val {
                    if !mounts.iter().any(|x| x == v) {
                        mounts.push(v.to_string());
                    }
                }
            }
        }

        out.push(json!({
            "id": id,
            "name": name,
            "image": image,
            "state": state,
            "status": status,
            "ports": ports,
            "publish": publish,
            "project": project,
            "service": service,
            "created_by": created_by,
            "mounts": mounts,
            "app": app,
        }));
    }
    out
}

fn split_repo_tag(rt: &str) -> (String, String) {
    // 兼容含端口的仓库名，如 10.0.124.130:8000/caa/app:latest
    if let Some((l, r)) = rt.rsplit_once(':') {
        if !r.contains('/') {
            return (l.to_string(), r.to_string());
        }
    }
    (rt.to_string(), "<none>".to_string())
}

fn parse_images_api(arr: &[Value], now_unix: i64) -> Vec<Value> {
    let mut out = Vec::new();
    for img in arr {
        let id = short_id(img.get("Id").and_then(Value::as_str).unwrap_or(""));
        if id.is_empty() {
            continue;
        }
        let size_bytes = img.get("Size").and_then(Value::as_u64).unwrap_or(0);
        let size = fmt_size_si(size_bytes);
        let created_unix = img.get("Created").and_then(Value::as_i64).unwrap_or(0);
        let created = fmt_created_since(created_unix, now_unix);
        let tags: Vec<String> = img
            .get("RepoTags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        if tags.is_empty() {
            out.push(json!({
                "id": id,
                "repo": "<none>",
                "tag": "<none>",
                "size": size,
                "size_bytes": size_bytes,
                "created": created,
            }));
        } else {
            for rt in tags {
                let (repo, tag) = split_repo_tag(&rt);
                out.push(json!({
                    "id": id,
                    "repo": repo,
                    "tag": tag,
                    "size": size,
                    "size_bytes": size_bytes,
                    "created": created,
                }));
            }
        }
    }
    out
}

fn parse_volumes_api(v: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("Volumes").and_then(Value::as_array) {
        for vol in arr {
            let name = vol.get("Name").and_then(Value::as_str).unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            let driver = vol.get("Driver").and_then(Value::as_str).unwrap_or("local").trim();
            out.push(json!({ "name": name, "driver": driver }));
        }
    }
    out
}

fn scan_compose_dirs(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join("docker-compose.yml").is_file() {
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out
}

fn get_json(sock: &DockerSock, path: &str, timeout: Duration) -> R<Value> {
    let resp = sock.get(path, &[], timeout)?;
    if !(200..300).contains(&resp.status) {
        return Err(op(format!("Docker API {path} 返回 {}: {}", resp.status, resp.error_message())));
    }
    resp.json()
}

pub fn collect(opts: &SnapshotOpts<'_>) -> R<Value> {
    let sock = DockerSock::new(opts.socket);
    let timeout = opts.timeout;
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);

    let (ct_res, img_res, vol_res, ver_res, compose_dirs) = std::thread::scope(|s| {
        let s1 = sock.clone();
        let h_ct = s.spawn(move || get_json(&s1, "/containers/json?all=1", timeout));

        let h_img = opts.full.then(|| {
            let s2 = sock.clone();
            s.spawn(move || get_json(&s2, "/images/json", timeout))
        });
        let h_vol = opts.full.then(|| {
            let s3 = sock.clone();
            s.spawn(move || get_json(&s3, "/volumes", timeout))
        });
        let h_ver = opts.ver.then(|| {
            let s4 = sock.clone();
            s.spawn(move || get_json(&s4, "/version", timeout))
        });
        let dirs = if opts.full { scan_compose_dirs(opts.compose_dir) } else { Vec::new() };

        let ct = h_ct.join().map_err(|_| op("采集容器列表线程异常"))?;
        let img = match h_img {
            Some(h) => Some(h.join().map_err(|_| op("采集镜像列表线程异常"))?),
            None => None,
        };
        let vol = match h_vol {
            Some(h) => Some(h.join().map_err(|_| op("采集存储卷线程异常"))?),
            None => None,
        };
        let ver = match h_ver {
            Some(h) => Some(h.join().map_err(|_| op("采集版本线程异常"))?),
            None => None,
        };
        Ok::<_, (i32, String)>((ct, img, vol, ver, dirs))
    })?;

    let ct_val = ct_res?;
    let containers = parse_containers_api(ct_val.as_array().map(Vec::as_slice).unwrap_or(&[]));

    let mut out = json!({
        "containers": containers,
    });

    if let Some(Ok(v)) = img_res {
        out["images"] = Value::Array(parse_images_api(v.as_array().map(Vec::as_slice).unwrap_or(&[]), now_unix));
    }
    if let Some(Ok(v)) = vol_res {
        out["volumes"] = Value::Array(parse_volumes_api(&v));
    }
    if opts.full {
        out["compose_dirs"] = json!(compose_dirs);
    }
    if let Some(Ok(v)) = ver_res {
        out["version"] = json!(v.get("Version").and_then(Value::as_str).unwrap_or(""));
        out["arch"] = json!(v.get("Arch").and_then(Value::as_str).unwrap_or(""));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_containers_and_images_from_engine_api() {
        let raw_cts = json!([
            {
                "Id": "abcdef0123456789abcdef",
                "Names": ["/web-1"],
                "Image": "10.0.124.130:8000/caa/app:latest",
                "State": "running",
                "Status": "Up 2 hours",
                "Ports": [
                    { "IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp" },
                    { "IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp" },
                    { "PrivatePort": 6379, "Type": "tcp" }
                ],
                "Labels": {
                    "com.docker.compose.project": "demo",
                    "com.docker.compose.service": "web",
                    "otter.app": "demo"
                },
                "Mounts": [
                    { "Type": "volume", "Name": "demo_data", "Source": "/var/lib/docker/volumes/demo_data/_data" },
                    { "Type": "bind", "Source": "/opt/app/conf" }
                ]
            }
        ]);
        let cts = parse_containers_api(raw_cts.as_array().unwrap());
        assert_eq!(cts.len(), 1);
        assert_eq!(cts[0]["id"], "abcdef012345");
        assert_eq!(cts[0]["name"], "web-1");
        assert_eq!(cts[0]["ports"], json!(["8080->80/tcp", "6379/tcp"]));
        assert_eq!(cts[0]["publish"].as_array().unwrap().len(), 1);
        assert_eq!(cts[0]["mounts"], json!(["demo_data", "/opt/app/conf"]));

        let raw_imgs = json!([
            {
                "Id": "sha256:1234567890abcdef",
                "RepoTags": ["10.0.124.130:8000/caa/app:latest"],
                "Size": 52_400_000,
                "Created": 1_700_000_000
            }
        ]);
        let imgs = parse_images_api(raw_imgs.as_array().unwrap(), 1_700_007_200);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0]["id"], "1234567890ab");
        assert_eq!(imgs[0]["repo"], "10.0.124.130:8000/caa/app");
        assert_eq!(imgs[0]["tag"], "latest");
        assert_eq!(imgs[0]["size"], "52.4MB");
        assert_eq!(imgs[0]["created"], "2 hours ago");
    }
}

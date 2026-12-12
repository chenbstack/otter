//! 极简 Docker Unix Socket HTTP/1.1 只读客户端（零额外 HTTP 库依赖）

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountMap {
    pub source: String,
    pub destination: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerTarget {
    pub id: String,
    pub name: String,
    pub app: String,
    pub service: String,
    pub log_path: String,
    pub pid: i64,
    pub mounts: Vec<MountMap>,
}

/// 枚举运行中且属于 Otter 应用（带 `otter.managed=app` 标签）的容器
pub fn discover_app_containers(sock: &Path) -> io::Result<Vec<ContainerTarget>> {
    let body = docker_get(sock, "/containers/json?all=0")?;
    let arr: Vec<serde_json::Value> = serde_json::from_str(&body).map_err(io::Error::other)?;
    let mut out = Vec::new();
    for item in arr {
        let Some(labels) = item.get("Labels").and_then(|x| x.as_object()) else {
            continue;
        };
        if labels.get("otter.managed").and_then(|x| x.as_str()) != Some("app") {
            continue;
        }
        let Some(app) = labels.get("otter.app").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(service) = labels.get("otter.service").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(id) = item.get("Id").and_then(|x| x.as_str()) else {
            continue;
        };
        if let Ok(ct) = inspect_container(sock, id, app, service) {
            out.push(ct);
        }
    }
    Ok(out)
}

fn inspect_container(sock: &Path, id: &str, app: &str, service: &str) -> io::Result<ContainerTarget> {
    let body = docker_get(sock, &format!("/containers/{id}/json"))?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(io::Error::other)?;
    let name = v
        .get("Name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();
    let log_path = v.get("LogPath").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let pid = v
        .get("State")
        .and_then(|s| s.get("Pid"))
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let mounts = v
        .get("Mounts")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let source = m.get("Source")?.as_str()?.to_string();
                    let destination = m.get("Destination")?.as_str()?.to_string();
                    if source.is_empty() || destination.is_empty() {
                        return None;
                    }
                    Some(MountMap { source, destination })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(ContainerTarget {
        id: id.to_string(),
        name,
        app: app.to_string(),
        service: service.to_string(),
        log_path,
        pid,
        mounts,
    })
}

/// 将容器内文件路径解析为宿主机可读路径：
/// 1. 优先命中 `Mounts`（最长前缀匹配），直接换算为宿主机卷路径；
/// 2. 未命中挂载卷且 `pid > 0` 时，映射到 `/proc/<pid>/root/<container_path>`（零侵入直读容器可写层）。
pub fn resolve_container_path(container_path: &str, mounts: &[MountMap], pid: i64) -> Option<String> {
    let norm = container_path.trim();
    if !norm.starts_with('/') {
        return None;
    }
    let mut best: Option<&MountMap> = None;
    for m in mounts {
        let dest = m.destination.trim_end_matches('/');
        let matches = norm == dest || norm.starts_with(&format!("{dest}/"));
        if matches && best.is_none_or(|b| dest.len() > b.destination.trim_end_matches('/').len()) {
            best = Some(m);
        }
    }
    if let Some(m) = best {
        let dest = m.destination.trim_end_matches('/');
        let rel = norm.strip_prefix(dest).unwrap_or("").trim_start_matches('/');
        let src = m.source.trim_end_matches('/');
        return Some(if rel.is_empty() {
            src.to_string()
        } else {
            format!("{src}/{rel}")
        });
    }
    if pid > 0 {
        return Some(format!("/proc/{pid}/root{norm}"));
    }
    None
}

#[cfg(unix)]
fn docker_get(sock: &Path, path: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(sock)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid http response"));
    };
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let body = &raw[split + 4..];
    if head.contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else {
        Ok(String::from_utf8_lossy(body).into_owned())
    }
}

#[cfg(not(unix))]
fn docker_get(_sock: &Path, _path: &str) -> io::Result<String> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "unix socket unsupported on this platform"))
}

#[cfg(unix)]
fn decode_chunked(mut data: &[u8]) -> io::Result<String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz_hex = std::str::from_utf8(&data[..pos]).unwrap_or("0").split(';').next().unwrap_or("0").trim();
        let sz = usize::from_str_radix(sz_hex, 16).unwrap_or(0);
        data = &data[pos + 2..];
        if sz == 0 || data.len() < sz {
            break;
        }
        out.extend_from_slice(&data[..sz]);
        data = &data[sz..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_path_prefers_longest_mount_and_falls_back_to_proc_root() {
        let mounts = vec![
            MountMap {
                source: "/opt/app/data".into(),
                destination: "/data".into(),
            },
            MountMap {
                source: "/opt/app/logs".into(),
                destination: "/data/logs".into(),
            },
        ];
        assert_eq!(
            resolve_container_path("/data/logs/err.log", &mounts, 1234).as_deref(),
            Some("/opt/app/logs/err.log")
        );
        assert_eq!(
            resolve_container_path("/data/other.log", &mounts, 1234).as_deref(),
            Some("/opt/app/data/other.log")
        );
        assert_eq!(
            resolve_container_path("/var/log/nginx/error.log", &mounts, 1234).as_deref(),
            Some("/proc/1234/root/var/log/nginx/error.log")
        );
    }
}

//! 极简 HTTP/1.1 over Unix Domain Socket 客户端,用于直接调用 Docker Engine REST API。
//! 零新增第三方依赖,基于标准库 `UnixStream` + `serde_json`。

use crate::util::{R, net, op};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
/// 单次响应体上限(32 MiB),防止异常 daemon 响应撑爆内存
const BODY_CAP: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct DockerSock {
    path: PathBuf,
}

#[derive(Debug)]
pub struct DockerResp {
    pub status: u16,
    pub body: Vec<u8>,
}

impl DockerResp {
    pub fn json(&self) -> R<Value> {
        serde_json::from_slice(&self.body).map_err(|e| op(format!("Docker API 返回的 JSON 无法解析: {e}")))
    }

    /// 提取 Docker Engine API 的 `{"message": "..."}` 错误信息,解析失败退回原始文本
    pub fn error_message(&self) -> String {
        if let Ok(v) = serde_json::from_slice::<Value>(&self.body)
            && let Some(m) = v.get("message").and_then(|x| x.as_str())
            && !m.trim().is_empty()
        {
            return m.trim().to_string();
        }
        let s = String::from_utf8_lossy(&self.body).trim().to_string();
        if s.is_empty() { format!("HTTP {}", self.status) } else { s }
    }
}

impl DockerSock {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn get(&self, path: &str, headers: &[(&str, &str)], timeout: Duration) -> R<DockerResp> {
        self.request("GET", path, headers, None, timeout)
    }

    pub fn post_json(&self, path: &str, body: &Value, timeout: Duration) -> R<DockerResp> {
        let bytes = serde_json::to_vec(body).map_err(|e| op(format!("序列化请求失败: {e}")))?;
        self.request("POST", path, &[("Content-Type", "application/json")], Some(&bytes), timeout)
    }

    pub fn post_empty(&self, path: &str, timeout: Duration) -> R<DockerResp> {
        self.request("POST", path, &[], None, timeout)
    }

    pub fn delete(&self, path: &str, timeout: Duration) -> R<DockerResp> {
        self.request("DELETE", path, &[], None, timeout)
    }

    pub fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>, timeout: Duration) -> R<DockerResp> {
        let mut stream = UnixStream::connect(&self.path).map_err(|e| net(format!("连不上 Docker socket {}: {e}", self.path.display())))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: otter-helper\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        if let Some(b) = body {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).map_err(|e| net(format!("写入 Docker API 请求失败: {e}")))?;
        if let Some(b) = body {
            stream.write_all(b).map_err(|e| net(format!("写入 Docker API 请求体失败: {e}")))?;
        }
        stream.flush().map_err(|e| net(format!("发送 Docker API 请求失败: {e}")))?;

        read_http_response(stream)
    }

    /// 发送 POST（无请求体）并逐行流式读取响应体（用于 `/images/create` 拉取镜像进度）。
    /// 2xx 响应按行回调 `on_line`；非 2xx 返回 `(status, Some(error_message))`。
    pub fn post_stream_lines<F>(&self, path: &str, headers: &[(&str, &str)], read_timeout: Duration, mut on_line: F) -> R<(u16, Option<String>)>
    where
        F: FnMut(&str) -> R<()>,
    {
        let mut stream = UnixStream::connect(&self.path).map_err(|e| net(format!("连不上 Docker socket {}: {e}", self.path.display())))?;
        let _ = stream.set_read_timeout(Some(read_timeout));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let mut req = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: otter-helper\r\nConnection: close\r\nContent-Length: 0\r\n");
        for (k, v) in headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).map_err(|e| net(format!("写入 Docker API 请求失败: {e}")))?;
        stream.flush().map_err(|e| net(format!("发送 Docker API 请求失败: {e}")))?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        let n = reader.read_line(&mut status_line).map_err(|e| net(format!("读取 Docker API 响应失败: {e}")))?;
        if n == 0 {
            return Err(net("Docker API 返回空响应"));
        }
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| op(format!("无效的 HTTP 状态行: {}", status_line.trim())))?;

        let mut content_length: Option<usize> = None;
        let mut chunked = false;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).map_err(|e| net(format!("读取 Docker API 响应头失败: {e}")))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.parse().ok();
                } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                    chunked = true;
                }
            }
        }

        if !(200..300).contains(&status) {
            let body = if matches!(status, 204 | 304) {
                Vec::new()
            } else if chunked {
                read_chunked(&mut reader)?
            } else if let Some(len) = content_length {
                let cap = len.min(BODY_CAP);
                let mut buf = vec![0u8; cap];
                reader.read_exact(&mut buf).map_err(|e| net(format!("读取 Docker API 错误体失败: {e}")))?;
                buf
            } else {
                let mut buf = Vec::new();
                let _ = reader.take(65536).read_to_end(&mut buf);
                buf
            };
            let resp = DockerResp { status, body };
            return Ok((status, Some(resp.error_message())));
        }

        if chunked {
            let mut line_buf: Vec<u8> = Vec::new();
            let mut chunk_buf: Vec<u8> = Vec::new();
            loop {
                let mut size_line = String::new();
                let n = reader.read_line(&mut size_line).map_err(|e| net(format!("读取 chunk 长度失败: {e}")))?;
                if n == 0 {
                    break;
                }
                let hex_part = size_line.split(';').next().unwrap_or("").trim();
                if hex_part.is_empty() {
                    continue;
                }
                let size = usize::from_str_radix(hex_part, 16).map_err(|_| op(format!("无效的 chunk 长度: {hex_part}")))?;
                if size == 0 {
                    let mut trailer = String::new();
                    while reader.read_line(&mut trailer).unwrap_or(0) > 0 {
                        if trailer == "\r\n" || trailer == "\n" {
                            break;
                        }
                        trailer.clear();
                    }
                    break;
                }
                if size > BODY_CAP {
                    return Err(op("Docker API 单个 chunk 过大"));
                }
                chunk_buf.resize(size, 0);
                reader.read_exact(&mut chunk_buf).map_err(|e| net(format!("读取 chunk 数据失败: {e}")))?;
                let mut crlf = [0u8; 2];
                reader.read_exact(&mut crlf).map_err(|e| net(format!("读取 chunk 结束符失败: {e}")))?;

                line_buf.extend_from_slice(&chunk_buf);
                while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let raw = line_buf.drain(..=pos).collect::<Vec<u8>>();
                    let s = String::from_utf8_lossy(&raw);
                    let trimmed = s.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        on_line(trimmed)?;
                    }
                }
            }
            if !line_buf.is_empty() {
                let s = String::from_utf8_lossy(&line_buf);
                let trimmed = s.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    on_line(trimmed)?;
                }
            }
        } else {
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).map_err(|e| net(format!("读取流式响应失败: {e}")))?;
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    on_line(trimmed)?;
                }
            }
        }
        Ok((status, None))
    }
}

fn read_http_response<RStream: Read>(stream: RStream) -> R<DockerResp> {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).map_err(|e| net(format!("读取 Docker API 响应失败: {e}")))?;
    if n == 0 {
        return Err(net("Docker API 返回空响应"));
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| op(format!("无效的 HTTP 状态行: {}", status_line.trim())))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| net(format!("读取 Docker API 响应头失败: {e}")))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let body = if matches!(status, 204 | 304) {
        Vec::new()
    } else if chunked {
        read_chunked(&mut reader)?
    } else if let Some(len) = content_length {
        if len > BODY_CAP {
            return Err(op(format!("Docker API 响应体过大: {len} 字节")));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).map_err(|e| net(format!("读取 Docker API 响应体失败: {e}")))?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.take((BODY_CAP + 1) as u64).read_to_end(&mut buf).map_err(|e| net(format!("读取 Docker API 响应体失败: {e}")))?;
        if buf.len() > BODY_CAP {
            return Err(op("Docker API 响应体超过上限"));
        }
        buf
    };

    Ok(DockerResp { status, body })
}

fn read_chunked<B: BufRead>(reader: &mut B) -> R<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line).map_err(|e| net(format!("读取 chunk 长度失败: {e}")))?;
        if n == 0 {
            return Err(net("chunked 响应意外结束"));
        }
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() {
            continue;
        }
        let size = usize::from_str_radix(hex_part, 16).map_err(|_| op(format!("无效的 chunk 长度: {hex_part}")))?;
        if size == 0 {
            // 读完可能的 trailer 和末尾空行
            let mut trailer = String::new();
            while reader.read_line(&mut trailer).unwrap_or(0) > 0 {
                if trailer == "\r\n" || trailer == "\n" {
                    break;
                }
                trailer.clear();
            }
            break;
        }
        if out.len().saturating_add(size) > BODY_CAP {
            return Err(op("Docker API chunked 响应超过上限"));
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..]).map_err(|e| net(format!("读取 chunk 数据失败: {e}")))?;
        // 消费 chunk 结尾的 \r\n
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|e| net(format!("读取 chunk 结束符失败: {e}")))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn temp_sock(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("otter-dsock-{name}-{}-{}.sock", std::process::id(), crate::util::random_hex(4)));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn content_length_get_and_error() {
        let path = temp_sock("cl");
        let listener = UnixListener::bind(&path).unwrap();
        let h = thread::spawn(move || {
            for i in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = conn.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if i == 0 {
                    assert!(req.starts_with("GET /containers/demo/json HTTP/1.1\r\n"));
                    assert!(req.contains("X-Registry-Auth: abc\r\n"));
                    let body = r#"{"Id":"123456"}"#;
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                    conn.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = r#"{"message":"No such container: demo"}"#;
                    let resp = format!("HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                    conn.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let sock = DockerSock::new(&path);
        let r = sock.get("/containers/demo/json", &[("X-Registry-Auth", "abc")], Duration::from_secs(5)).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.json().unwrap()["Id"], "123456");

        let r2 = sock.get("/containers/missing/json", &[], Duration::from_secs(5)).unwrap();
        assert_eq!(r2.status, 404);
        assert_eq!(r2.error_message(), "No such container: demo");

        h.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn chunked_and_no_content() {
        let path = temp_sock("chunk");
        let listener = UnixListener::bind(&path).unwrap();
        let h = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = conn.read(&mut buf);
            let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7;ext=1\r\n{\"ok\":t\r\n4\r\nrue}\r\n0\r\n\r\n";
            conn.write_all(resp.as_bytes()).unwrap();

            let (mut conn2, _) = listener.accept().unwrap();
            let _ = conn2.read(&mut buf);
            conn2.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        });

        let sock = DockerSock::new(&path);
        let r = sock.get("/test", &[], Duration::from_secs(5)).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.json().unwrap()["ok"], true);

        let r2 = sock.post_empty("/containers/1/start", Duration::from_secs(5)).unwrap();
        assert_eq!(r2.status, 204);
        assert!(r2.body.is_empty());

        h.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_socket_returns_code_3() {
        let sock = DockerSock::new("/tmp/otter-nonexistent-docker-sock-99999.sock");
        let err = sock.get("/version", &[], Duration::from_secs(2)).unwrap_err();
        assert_eq!(err.0, 3);
    }

    #[test]
    fn post_stream_lines_chunked() {
        let path = temp_sock("stream");
        let listener = UnixListener::bind(&path).unwrap();
        let h = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = conn.read(&mut buf);
            let p1 = "{\"status\":\"Pulling\"}\r\n{\"id\":\"a1\",";
            let p2 = "\"status\":\"Downloading\"}\r\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{p1}\r\n{:x}\r\n{p2}\r\n0\r\n\r\n",
                p1.len(),
                p2.len()
            );
            conn.write_all(resp.as_bytes()).unwrap();
        });

        let sock = DockerSock::new(&path);
        let mut got = Vec::new();
        let (st, err) = sock
            .post_stream_lines("/images/create?fromImage=demo", &[], Duration::from_secs(5), |line| {
                got.push(line.to_string());
                Ok(())
            })
            .unwrap();
        assert_eq!(st, 200);
        assert!(err.is_none());
        assert_eq!(got, vec!["{\"status\":\"Pulling\"}", "{\"id\":\"a1\",\"status\":\"Downloading\"}"]);

        h.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

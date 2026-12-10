//! 访问 CA 和 DNS 服务商接口用的 HTTP 客户端。地址由调用方写死(决策 0017);
//! 4xx/5xx 不当成错误,让调用方读 CA 返回的问题详情。
use crate::util::*;
use std::time::Duration;

pub struct Resp {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Clone)]
pub struct Http {
    agent: ureq::Agent,
}

impl Http {
    /// `ca_file`:测试用,只信任这个 PEM 里的根证书(Pebble)
    pub fn new(ca_file: Option<&str>) -> R<Http> {
        let mut b = ureq::Agent::config_builder().http_status_as_error(false).timeout_connect(Some(Duration::from_secs(15))).timeout_global(Some(Duration::from_secs(60))).user_agent("otter-helper");
        if let Some(f) = ca_file {
            let pem = std::fs::read(f).map_err(|e| cfg(format!("读不了 --ca-file {f}: {e}")))?;
            let cert = ureq::tls::Certificate::from_pem(&pem).map_err(|e| cfg(format!("--ca-file 不是有效的 PEM: {e}")))?;
            b = b.tls_config(ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::new_with_certs(&[cert])).build());
        }
        Ok(Http { agent: b.build().new_agent() })
    }

    /// 短超时客户端(不重试),用于镜像加速 HEAD / token 探测
    pub fn short(secs: u64) -> Http {
        let d = Duration::from_secs(secs);
        let b = ureq::Agent::config_builder().http_status_as_error(false).timeout_connect(Some(d)).timeout_global(Some(d)).user_agent("otter-helper");
        Http { agent: b.build().new_agent() }
    }

    pub fn get_once(&self, url: &str, headers: &[(&str, &str)]) -> R<Resp> {
        let mut b = self.agent.get(url);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let r = b.call().map_err(|e| net(format!("连不上 {}: {e}", url.split('?').next().unwrap_or(url))))?;
        let status = r.status().as_u16();
        let hs = r.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
        let body = r.into_body().read_to_vec().unwrap_or_default();
        Ok(Resp { status, headers: hs, body })
    }

    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> R<Resp> {
        self.send("GET", url, headers, None)
    }

    pub fn head(&self, url: &str) -> R<Resp> {
        self.send("HEAD", url, &[], None)
    }

    /// 单次尝试的 HEAD(不重试 3 次,用于镜像加速探测/manifest 检查)
    pub fn head_with(&self, url: &str, headers: &[(&str, &str)]) -> R<Resp> {
        let mut b = self.agent.head(url);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let r = b.call().map_err(|e| net(format!("连不上 {}: {e}", url.split('?').next().unwrap_or(url))))?;
        let status = r.status().as_u16();
        let hs = r.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
        let body = r.into_body().read_to_vec().unwrap_or_default();
        Ok(Resp { status, headers: hs, body })
    }

    pub fn delete(&self, url: &str, headers: &[(&str, &str)]) -> R<Resp> {
        self.send("DELETE", url, headers, None)
    }

    pub fn post(&self, url: &str, headers: &[(&str, &str)], content_type: &str, body: &[u8]) -> R<Resp> {
        self.send("POST", url, headers, Some((content_type, body)))
    }

    pub fn put(&self, url: &str, headers: &[(&str, &str)], content_type: &str, body: &[u8]) -> R<Resp> {
        self.send("PUT", url, headers, Some((content_type, body)))
    }

    pub fn patch(&self, url: &str, headers: &[(&str, &str)], content_type: &str, body: &[u8]) -> R<Resp> {
        self.send("PATCH", url, headers, Some((content_type, body)))
    }

    fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<(&str, &[u8])>) -> R<Resp> {
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2));
            }
            macro_rules! build {
                ($b:expr) => {{
                    let mut b = $b;
                    for (k, v) in headers {
                        b = b.header(*k, *v);
                    }
                    b
                }};
            }
            let res = match (method, body) {
                ("GET", _) => build!(self.agent.get(url)).call(),
                ("HEAD", _) => build!(self.agent.head(url)).call(),
                ("DELETE", _) => build!(self.agent.delete(url)).call(),
                ("PUT", Some((ct, data))) => build!(self.agent.put(url).header("content-type", ct)).send(data),
                ("PATCH", Some((ct, data))) => build!(self.agent.patch(url).header("content-type", ct)).send(data),
                ("POST", Some((ct, data))) => build!(self.agent.post(url).header("content-type", ct)).send(data),
                _ => return Err(op("内部错误:请求方法不支持")),
            };
            match res {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let hs = r.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
                    let body = r.into_body().read_to_vec().unwrap_or_default();
                    return Ok(Resp { status, headers: hs, body });
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(net(format!("连不上 {}: {last}", url.split('?').next().unwrap_or(url))))
    }
}

/// `application/x-www-form-urlencoded`
pub fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", pct(k), pct(v))).collect::<Vec<_>>().join("&")
}

#[doc(hidden)]
pub fn mock_resp(status: u16, body: &str) -> Resp {
    Resp { status, headers: vec![], body: body.as_bytes().to_vec() }
}

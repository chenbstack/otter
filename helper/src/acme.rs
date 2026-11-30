//! ACME(RFC 8555)客户端:账号(含 ZeroSSL 的 EAB)、下单、HTTP-01/DNS-01、finalize、取证书。
//! 只用 ES256 的账号密钥(决策 0017)。
use crate::http::{Http, Resp};
use crate::keys::Key;
use crate::{b64, util::*};
use serde_json::{Value, json};
use std::time::Duration;

pub const LE: &str = "https://acme-v02.api.letsencrypt.org/directory";
pub const LE_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";
pub const ZEROSSL: &str = "https://acme.zerossl.com/v2/DV90";
const ZEROSSL_EAB: &str = "https://api.zerossl.com/acme/eab-credentials-email";

/// 写死的 CA 目录地址;`staging` 对没有测试环境的 CA 无效(返回 None 的第二项为 false)
pub fn directory_url(ca: &str, staging: bool) -> R<&'static str> {
    match (ca, staging) {
        ("letsencrypt", false) => Ok(LE),
        ("letsencrypt", true) => Ok(LE_STAGING),
        ("zerossl", _) => Ok(ZEROSSL),
        _ => Err((2, format!("不支持的证书颁发机构 {ca}"))),
    }
}

pub fn ca_name(ca: &str) -> &'static str {
    if ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" }
}

/// 一次挑战的落实方式(HTTP:写验证文件;DNS:写 TXT)
pub trait Solver {
    /// "http-01" 或 "dns-01"
    fn kind(&self) -> &'static str;
    /// `domain` 已去掉 `*.`;`token` 和 `key_auth` 见 RFC 8555 §8.1
    fn present(&mut self, domain: &str, token: &str, key_auth: &str) -> R<()>;
    /// 全部挑战都布置好、通知 CA 之前(DNS 在这里等记录生效)
    fn ready(&mut self) {}
    /// 清理,无论成败都会调用;自己吞掉错误
    fn cleanup(&mut self);
}

pub struct Acme {
    http: Http,
    new_nonce: String,
    new_account: String,
    new_order: String,
    key: Key,
    kid: Option<String>,
    nonce: Option<String>,
    poll: Duration,
}

fn problem_text(r: &Resp) -> String {
    let j = r.json();
    let ty = j["type"].as_str().unwrap_or("").rsplit(':').next().unwrap_or("");
    let detail = j["detail"].as_str().map(str::to_string).unwrap_or_else(|| r.text().chars().take(200).collect());
    let head = match ty {
        "rateLimited" => "触发 CA 限流",
        "unauthorized" => "域名验证失败",
        "dns" => "CA 查不到域名的解析",
        "caa" => "域名的 CAA 记录不允许这个 CA 签发",
        "rejectedIdentifier" | "invalidContact" | "unsupportedContact" => "CA 拒绝了请求",
        "externalAccountRequired" => "这个 CA 要求绑定外部账号(EAB)",
        "accountDoesNotExist" => "ACME 账号在 CA 上不存在",
        "" => "CA 返回错误",
        _ => "CA 拒绝",
    };
    format!("{head}(HTTP {} {ty}):{detail}", r.status)
}

impl Acme {
    pub fn connect(http: Http, directory: &str, key: Key, kid: Option<String>) -> R<Acme> {
        let r = http.get(directory, &[])?;
        if r.status != 200 {
            return Err(ca(format!("读不了 CA 目录 {directory}(HTTP {})", r.status)));
        }
        let d = r.json();
        let get = |k: &str| d[k].as_str().map(str::to_string).ok_or_else(|| ca(format!("CA 目录缺少 {k}")));
        Ok(Acme { http, new_nonce: get("newNonce")?, new_account: get("newAccount")?, new_order: get("newOrder")?, key, kid, nonce: None, poll: Duration::from_secs(2) })
    }

    pub fn key(&self) -> &Key {
        &self.key
    }

    fn take_nonce(&mut self) -> R<String> {
        if let Some(n) = self.nonce.take() {
            return Ok(n);
        }
        let r = self.http.head(&self.new_nonce)?;
        r.header("replay-nonce").map(str::to_string).ok_or_else(|| ca("CA 没有返回 Replay-Nonce"))
    }

    fn jws(&mut self, url: &str, payload: Option<&Value>, use_jwk: bool) -> R<String> {
        let nonce = self.take_nonce()?;
        let mut prot = json!({"alg": "ES256", "nonce": nonce, "url": url});
        if use_jwk {
            prot["jwk"] = serde_json::from_str(&self.key.jwk()).unwrap_or(Value::Null);
        } else {
            prot["kid"] = json!(self.kid.as_deref().ok_or_else(|| op("内部错误:还没有账号"))?);
        }
        let p = b64::url(prot.to_string().as_bytes());
        let body = payload.map(|v| b64::url(v.to_string().as_bytes())).unwrap_or_default();
        let sig = self.key.sign(format!("{p}.{body}").as_bytes())?;
        Ok(json!({"protected": p, "payload": body, "signature": b64::url(&sig)}).to_string())
    }

    /// 签名 POST;`payload` 为 None 是 POST-as-GET。badNonce 自动重试;≥400 转成错误
    fn post(&mut self, url: &str, payload: Option<&Value>, use_jwk: bool) -> R<Resp> {
        for _ in 0..4 {
            let body = self.jws(url, payload, use_jwk)?;
            let r = self.http.post(url, &[("accept", "application/pem-certificate-chain, application/json")], "application/jose+json", body.as_bytes())?;
            self.nonce = r.header("replay-nonce").map(str::to_string);
            if r.status >= 400 {
                if r.json()["type"].as_str().is_some_and(|t| t.ends_with(":badNonce")) {
                    continue;
                }
                return Err(if r.status >= 500 { net(problem_text(&r)) } else { ca(problem_text(&r)) });
            }
            return Ok(r);
        }
        Err(ca("CA 一直返回 badNonce"))
    }

    /// 注册账号(已存在则返回已有账号);ZeroSSL 要先取 EAB。返回账号 URL(kid)
    pub fn register(&mut self, email: &str, ca_id: &str) -> R<String> {
        let mut payload = json!({"termsOfServiceAgreed": true, "contact": [format!("mailto:{email}")]});
        if ca_id == "zerossl" {
            let r = self.http.post(ZEROSSL_EAB, &[], "application/x-www-form-urlencoded", crate::http::form(&[("email", email)]).as_bytes())?;
            let j = r.json();
            let (Some(kid), Some(hk)) = (j["eab_kid"].as_str(), j["eab_hmac_key"].as_str()) else {
                let why = j["error"]["type"].as_str().unwrap_or("");
                return Err(ca(format!("向 ZeroSSL 取 EAB 凭据失败(HTTP {} {why}),请检查邮箱", r.status)));
            };
            payload["externalAccountBinding"] = eab(kid, hk, &self.key.jwk(), &self.new_account)?;
        }
        let url = self.new_account.clone();
        let r = self.post(&url, Some(&payload), true)?;
        let kid = r.header("location").ok_or_else(|| ca("CA 没有返回账号地址"))?.to_string();
        self.kid = Some(kid.clone());
        Ok(kid)
    }

    /// 签发证书,返回 PEM 证书链(叶子在前)
    pub fn obtain(&mut self, domains: &[String], csr_der: &[u8], solver: &mut dyn Solver) -> R<String> {
        let res = self.obtain_inner(domains, csr_der, solver);
        solver.cleanup();
        res
    }

    fn obtain_inner(&mut self, domains: &[String], csr_der: &[u8], solver: &mut dyn Solver) -> R<String> {
        let ids: Vec<Value> = domains.iter().map(|d| json!({"type": "dns", "value": d})).collect();
        let url = self.new_order.clone();
        let r = self.post(&url, Some(&json!({"identifiers": ids})), false)?;
        let order_url = r.header("location").ok_or_else(|| ca("CA 没有返回订单地址"))?.to_string();
        let order = r.json();
        let authzs: Vec<String> = order["authorizations"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let finalize = order["finalize"].as_str().ok_or_else(|| ca("订单里没有 finalize 地址"))?.to_string();

        // 1. 取各域名的挑战并布置
        let mut pending: Vec<(String, String, String)> = vec![]; // (authz url, challenge url, 域名)
        for a in &authzs {
            let az = self.post(a, None, false)?.json();
            let domain = az["identifier"]["value"].as_str().unwrap_or("").to_string();
            if az["status"] == "valid" {
                continue;
            }
            let ch = az["challenges"].as_array().and_then(|c| c.iter().find(|c| c["type"] == solver.kind())).ok_or_else(|| ca(format!("CA 没有为 {domain} 提供 {} 挑战", solver.kind())))?;
            let token = ch["token"].as_str().ok_or_else(|| ca("挑战里没有 token"))?;
            let curl = ch["url"].as_str().ok_or_else(|| ca("挑战里没有地址"))?;
            println!("==> 布置 {} 验证:{domain}", if solver.kind() == "dns-01" { "DNS" } else { "HTTP" });
            solver.present(&domain, token, &format!("{token}.{}", self.key.thumbprint()))?;
            pending.push((a.clone(), curl.to_string(), domain));
        }
        // 2. 通知 CA,等结果
        if !pending.is_empty() {
            solver.ready();
            for (_, curl, _) in &pending {
                self.post(curl, Some(&json!({})), false)?;
            }
            println!("==> 等待 CA 验证");
            for (a, _, domain) in &pending {
                self.wait_authz(a, domain, solver.kind())?;
            }
        }
        // 3. 提交 CSR
        println!("==> 提交证书请求");
        let mut o = self.wait_order(&order_url, &["ready", "valid"])?;
        if o["status"] == "ready" {
            self.post(&finalize, Some(&json!({"csr": b64::url(csr_der)})), false)?;
            o = self.wait_order(&order_url, &["valid"])?;
        }
        let cert_url = o["certificate"].as_str().ok_or_else(|| ca("订单完成了但没有证书地址"))?.to_string();
        let r = self.post(&cert_url, None, false)?;
        println!("==> 已取得证书");
        Ok(r.text())
    }

    fn wait_authz(&mut self, url: &str, domain: &str, kind: &str) -> R<()> {
        for _ in 0..90 {
            let az = self.post(url, None, false)?.json();
            match az["status"].as_str().unwrap_or("") {
                "valid" => return Ok(()),
                "invalid" => {
                    let ch = az["challenges"].as_array().and_then(|c| c.iter().find(|c| c["type"] == kind));
                    let why = ch.and_then(|c| c["error"]["detail"].as_str()).unwrap_or("CA 没有给出原因");
                    return Err(ca(format!("域名验证失败:{domain}:{why}")));
                }
                "pending" | "processing" => std::thread::sleep(self.poll),
                s => return Err(ca(format!("{domain} 的验证状态异常:{s}"))),
            }
        }
        Err(ca(format!("等待 {domain} 的验证超时")))
    }

    fn wait_order(&mut self, url: &str, want: &[&str]) -> R<Value> {
        for _ in 0..90 {
            let o = self.post(url, None, false)?.json();
            let s = o["status"].as_str().unwrap_or("");
            if want.contains(&s) {
                return Ok(o);
            }
            if s == "invalid" {
                return Err(ca(format!("订单失败:{}", o["error"]["detail"].as_str().unwrap_or("CA 没有给出原因"))));
            }
            std::thread::sleep(self.poll);
        }
        Err(ca("等待订单完成超时"))
    }
}

/// ZeroSSL 的外部账号绑定:用 EAB 的 HMAC 密钥对账号公钥做 HS256 的 JWS
fn eab(kid: &str, hmac_key: &str, jwk: &str, url: &str) -> R<Value> {
    let key = b64::decode(hmac_key).map_err(|e| ca(format!("EAB 密钥格式不对: {e}")))?;
    let prot = b64::url(json!({"alg": "HS256", "kid": kid, "url": url}).to_string().as_bytes());
    let payload = b64::url(jwk.as_bytes());
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key);
    let sig = ring::hmac::sign(&k, format!("{prot}.{payload}").as_bytes());
    Ok(json!({"protected": prot, "payload": payload, "signature": b64::url(sig.as_ref())}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eab_is_hs256_over_jwk() {
        let key = b64::url(b"secret-key");
        let v = eab("kid1", &key, r#"{"a":1}"#, "https://x/new").unwrap();
        let prot: Value = serde_json::from_slice(&b64::decode(v["protected"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!((prot["alg"].as_str(), prot["kid"].as_str(), prot["url"].as_str()), (Some("HS256"), Some("kid1"), Some("https://x/new")));
        assert_eq!(b64::decode(v["payload"].as_str().unwrap()).unwrap(), br#"{"a":1}"#);
        let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"secret-key");
        let signing = format!("{}.{}", v["protected"].as_str().unwrap(), v["payload"].as_str().unwrap());
        assert!(ring::hmac::verify(&k, signing.as_bytes(), &b64::decode(v["signature"].as_str().unwrap()).unwrap()).is_ok());
    }

    #[test]
    fn problem_messages() {
        let r = |status, body: &str| crate::http::mock_resp(status, body);
        let t = problem_text(&r(429, r#"{"type":"urn:ietf:params:acme:error:rateLimited","detail":"too many"}"#));
        assert!(t.contains("限流") && t.contains("too many"), "{t}");
        let t = problem_text(&r(403, r#"{"type":"urn:ietf:params:acme:error:caa","detail":"CAA says no"}"#));
        assert!(t.contains("CAA"), "{t}");
        assert!(problem_text(&r(500, "oops")).contains("oops"));
    }

    #[test]
    fn directories() {
        assert_eq!(directory_url("letsencrypt", true).unwrap(), LE_STAGING);
        assert_eq!(directory_url("zerossl", true).unwrap(), ZEROSSL);
        assert!(directory_url("x", false).is_err());
    }
}

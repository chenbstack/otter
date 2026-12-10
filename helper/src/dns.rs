//! DNS-01:把验证用的 TXT 记录写到用户选的 DNS 服务商(Cloudflare、阿里云、DNSPod),验证完删掉。
//! 密钥来自 `secrets/dns/<id>.env`;接口地址写死(决策 0017),测试可换 `base`。
use crate::http::{Http, form};
use crate::util::*;
use crate::{b64, util};
use serde_json::{Value, json};
use std::collections::HashMap;

pub trait Provider {
    /// 在 `fqdn`(如 `_acme-challenge.example.com`)下加一条 TXT,返回删除时要用的句柄
    fn add(&mut self, fqdn: &str, value: &str) -> R<String>;
    fn del(&mut self, handle: &str) -> R<()>;
    /// 只读连通性测试:校验密钥和权限,不改动任何 DNS 记录,返回给人看的简短结果
    fn test(&self) -> R<String>;
}

/// `_acme-challenge.a.b.example.com` → 候选 zone:a.b.example.com、b.example.com、example.com(最长优先,至少两段)
pub fn zone_candidates(fqdn: &str) -> Vec<String> {
    let labels: Vec<&str> = fqdn.trim_end_matches('.').split('.').collect();
    (1..labels.len().saturating_sub(1)).map(|i| labels[i..].join(".")).collect()
}

/// fqdn 去掉 zone 后缀得到的相对名
pub fn relative(fqdn: &str, zone: &str) -> String {
    fqdn.trim_end_matches('.').strip_suffix(zone).map(|s| s.trim_end_matches('.').to_string()).unwrap_or_else(|| fqdn.to_string())
}

fn need(env: &HashMap<String, String>, k: &str) -> R<String> {
    env.get(k).filter(|v| !v.is_empty()).cloned().ok_or_else(|| cfg(format!("DNS 密钥文件里缺少 {k}")))
}

/// 按密钥文件里有的变量认出服务商
pub fn detect(env: &HashMap<String, String>) -> R<&'static str> {
    if env.contains_key("CF_Token") {
        return Ok("cloudflare");
    }
    if env.contains_key("CFK_Key") {
        return Ok("cloudflare-key");
    }
    if env.contains_key("Ali_Key") {
        return Ok("aliyun");
    }
    if env.contains_key("DP_Id") {
        return Ok("dnspod");
    }
    if let Some(k) = crate::dns_more::detect(env) {
        return Ok(k);
    }
    #[cfg(feature = "test-dns")]
    if env.contains_key("CHALLTESTSRV") {
        return Ok("challtestsrv");
    }
    Err(cfg("DNS 密钥文件里没有认得的变量(CF_Token / CFK_Email+CFK_Key / Ali_Key+Ali_Secret / DP_Id+DP_Key / TC_Id+TC_Key / GD_Key+GD_Secret / NC_User+NC_Token / NS_Key / HW_Key+HW_Secret / VE_Key+VE_Secret / BD_Key+BD_Secret)"))
}

pub fn provider(env: &HashMap<String, String>, http: Http) -> R<Box<dyn Provider>> {
    Ok(match detect(env)? {
        "cloudflare" => Box::new(Cloudflare { http, base: "https://api.cloudflare.com/client/v4".into(), token: need(env, "CF_Token")?, email: String::new() }),
        "cloudflare-key" => Box::new(Cloudflare { http, base: "https://api.cloudflare.com/client/v4".into(), token: need(env, "CFK_Key")?, email: need(env, "CFK_Email")? }),
        "aliyun" => Box::new(Aliyun { http, base: "https://alidns.aliyuncs.com/".into(), key: need(env, "Ali_Key")?, secret: need(env, "Ali_Secret")? }),
        "dnspod" => Box::new(DnsPod { http, base: "https://dnsapi.cn".into(), token: format!("{},{}", need(env, "DP_Id")?, need(env, "DP_Key")?) }),
        #[cfg(feature = "test-dns")]
        "challtestsrv" => Box::new(ChallTest { http, base: need(env, "CHALLTESTSRV")? }),
        k => crate::dns_more::build(k, env, http)?,
    })
}

/// 用给定的密钥变量测试 DNS 服务商连通性(只读,不改动记录)
pub fn test_env(env: &HashMap<String, String>) -> Result<String, String> {
    let http = Http::new(None).map_err(|(_, m)| m)?;
    let p = provider(env, http).map_err(|(_, m)| m)?;
    p.test().map_err(|(_, m)| m)
}

pub(crate) fn ok_domains(n: Option<u64>) -> String {
    match n {
        Some(n) => format!("连接正常,共 {n} 个域名"),
        None => "连接正常".into(),
    }
}

// ---------------------------------------------------------------- Cloudflare

struct Cloudflare {
    http: Http,
    base: String,
    /// API Token;`email` 非空时是 Global API Key(1Panel 的写法)
    token: String,
    email: String,
}

impl Cloudflare {
    fn call(&self, method: &str, path: &str, body: Option<Value>) -> R<Value> {
        let auth = format!("Bearer {}", self.token);
        let url = format!("{}{path}", self.base);
        let h: Vec<(&str, &str)> = if self.email.is_empty() { vec![("authorization", auth.as_str())] } else { vec![("x-auth-email", self.email.as_str()), ("x-auth-key", self.token.as_str())] };
        let r = match (method, body) {
            ("GET", _) => self.http.get(&url, &h)?,
            ("DELETE", _) => self.http.delete(&url, &h)?,
            (_, b) => self.http.post(&url, &h, "application/json", b.unwrap_or(Value::Null).to_string().as_bytes())?,
        };
        let j = r.json();
        if j["success"].as_bool() == Some(true) {
            return Ok(j);
        }
        let msg = j["errors"][0]["message"].as_str().map(str::to_string).unwrap_or_else(|| format!("HTTP {}", r.status));
        let code = if matches!(r.status, 401 | 403) { 3 } else { 4 };
        Err((code, format!("Cloudflare 接口失败:{msg}")))
    }
}

impl Provider for Cloudflare {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        let mut zone = None;
        for c in zone_candidates(fqdn) {
            let j = self.call("GET", &format!("/zones?name={}&status=active", pct(&c)), None)?;
            if let Some(id) = j["result"][0]["id"].as_str() {
                zone = Some(id.to_string());
                break;
            }
        }
        let zone = zone.ok_or_else(|| op(format!("Cloudflare 账号下找不到 {fqdn} 所属的域名(Token 要有该域名的 Zone:Read 和 DNS:Edit 权限)")))?;
        let j = self.call("POST", &format!("/zones/{zone}/dns_records"), Some(json!({"type": "TXT", "name": fqdn, "content": value, "ttl": 120})))?;
        let id = j["result"]["id"].as_str().ok_or_else(|| op("Cloudflare 没有返回记录 id"))?;
        Ok(format!("{zone}/{id}"))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, id) = h.split_once('/').ok_or_else(|| op("记录句柄不对"))?;
        self.call("DELETE", &format!("/zones/{zone}/dns_records/{id}"), None).map(|_| ())
    }
    fn test(&self) -> R<String> {
        let j = self.call("GET", "/zones?per_page=1", None)?;
        let n = j["result_info"]["total_count"].as_u64().or_else(|| j["result"].as_array().map(|a| a.len() as u64));
        Ok(ok_domains(n))
    }
}

// ---------------------------------------------------------------- DNSPod(老接口 dnsapi.cn)

struct DnsPod {
    http: Http,
    base: String,
    token: String,
}

impl DnsPod {
    fn call(&self, action: &str, args: &[(&str, &str)]) -> R<Value> {
        let mut p = vec![("login_token", self.token.as_str()), ("format", "json")];
        p.extend_from_slice(args);
        let r = self.http.post(&format!("{}/{action}", self.base), &[], "application/x-www-form-urlencoded", form(&p).as_bytes())?;
        let j = r.json();
        if j["status"]["code"].as_str() == Some("1") {
            return Ok(j);
        }
        let code = j["status"]["code"].as_str().unwrap_or("?");
        let msg = j["status"]["message"].as_str().unwrap_or("无响应");
        // -1 登录失败;6 域名不存在(找 zone 时用)
        Err((if code == "-1" { 3 } else { 4 }, format!("DNSPod 接口失败({code}):{msg}")))
    }
}

impl Provider for DnsPod {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            let j = match self.call("Domain.Info", &[("domain", &zone)]) {
                Ok(j) => j,
                Err((3, m)) => return Err((3, m)),
                Err(_) => continue,
            };
            let did = j["domain"]["id"].as_str().map(str::to_string).or_else(|| j["domain"]["id"].as_i64().map(|n| n.to_string())).ok_or_else(|| op("DNSPod 没有返回域名 id"))?;
            let sub = relative(fqdn, &zone);
            let j = self.call("Record.Create", &[("domain_id", &did), ("sub_domain", &sub), ("record_type", "TXT"), ("record_line", "默认"), ("value", value), ("ttl", "600")])?;
            let rid = j["record"]["id"].as_str().map(str::to_string).or_else(|| j["record"]["id"].as_i64().map(|n| n.to_string())).ok_or_else(|| op("DNSPod 没有返回记录 id"))?;
            return Ok(format!("{did}/{rid}"));
        }
        Err(op(format!("DNSPod 账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (did, rid) = h.split_once('/').ok_or_else(|| op("记录句柄不对"))?;
        self.call("Record.Remove", &[("domain_id", did), ("record_id", rid)]).map(|_| ())
    }
    fn test(&self) -> R<String> {
        match self.call("Domain.List", &[("offset", "0"), ("length", "1")]) {
            Ok(j) => {
                let n = j["info"]["domain_total"].as_u64().or_else(|| j["info"]["domain_total"].as_str().and_then(|s| s.parse().ok()));
                Ok(ok_domains(n))
            }
            // code=9 表示账号有效但域名列表为空
            Err((_, m)) if m.contains("(9):") => Ok(ok_domains(Some(0))),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------- 阿里云 DNS(RPC 签名 v1)

struct Aliyun {
    http: Http,
    base: String,
    key: String,
    secret: String,
}

/// 阿里云 RPC 签名:`StringToSign = GET&%2F&` + 编码后的规范查询串,密钥 = Secret + "&",HMAC-SHA1 后 base64
pub fn aliyun_signature(params: &[(String, String)], secret: &str) -> String {
    let mut p: Vec<(String, String)> = params.iter().map(|(k, v)| (pct(k), pct(v))).collect();
    p.sort();
    let canon = p.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let to_sign = format!("GET&%2F&{}", pct(&canon));
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, format!("{secret}&").as_bytes());
    b64::std(ring::hmac::sign(&k, to_sign.as_bytes()).as_ref())
}

impl Aliyun {
    fn call(&self, action: &str, args: &[(&str, &str)]) -> R<Value> {
        let mut p: Vec<(String, String)> = [("Format", "JSON"), ("Version", "2015-01-09"), ("SignatureMethod", "HMAC-SHA1"), ("SignatureVersion", "1.0"), ("Action", action)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        p.push(("AccessKeyId".into(), self.key.clone()));
        p.push(("Timestamp".into(), iso8601(util::now())));
        p.push(("SignatureNonce".into(), random_hex(16)));
        p.extend(args.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let sig = aliyun_signature(&p, &self.secret);
        p.push(("Signature".into(), sig));
        let q = p.iter().map(|(k, v)| format!("{}={}", pct(k), pct(v))).collect::<Vec<_>>().join("&");
        let r = self.http.get(&format!("{}?{q}", self.base), &[])?;
        let j = r.json();
        if r.status == 200 && j["Code"].is_null() {
            return Ok(j);
        }
        let code = j["Code"].as_str().unwrap_or("").to_string();
        let msg = j["Message"].as_str().unwrap_or("无响应");
        let exit = if code.starts_with("InvalidAccessKeyId") || code.starts_with("SignatureDoesNotMatch") || code == "Forbidden.RAM" { 3 } else { 4 };
        Err((exit, format!("阿里云 DNS 接口失败({code}):{msg}")))
    }
}

impl Provider for Aliyun {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            match self.call("DescribeDomainInfo", &[("DomainName", &zone)]) {
                Ok(_) => {}
                Err((3, m)) => return Err((3, m)),
                Err(_) => continue,
            }
            let sub = relative(fqdn, &zone);
            let j = self.call("AddDomainRecord", &[("DomainName", &zone), ("RR", &sub), ("Type", "TXT"), ("Value", value), ("TTL", "600")])?;
            return j["RecordId"].as_str().map(str::to_string).ok_or_else(|| op("阿里云没有返回记录 id"));
        }
        Err(op(format!("阿里云账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        self.call("DeleteDomainRecord", &[("RecordId", h)]).map(|_| ())
    }
    fn test(&self) -> R<String> {
        let j = self.call("DescribeDomains", &[("PageSize", "1")])?;
        Ok(ok_domains(j["TotalCount"].as_u64()))
    }
}

// ---------------------------------------------------------------- 测试专用:Pebble 的 challtestsrv

#[cfg(feature = "test-dns")]
struct ChallTest {
    http: Http,
    base: String,
}

#[cfg(feature = "test-dns")]
impl Provider for ChallTest {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        let host = format!("{fqdn}.");
        let r = self.http.post(&format!("{}/set-txt", self.base), &[], "application/json", json!({"host": host, "value": value}).to_string().as_bytes())?;
        if r.status != 200 {
            return Err(op(format!("challtestsrv set-txt 失败 HTTP {}", r.status)));
        }
        Ok(format!("{host}"))
    }
    fn del(&mut self, h: &str) -> R<()> {
        self.http.post(&format!("{}/clear-txt", self.base), &[], "application/json", json!({"host": h}).to_string().as_bytes()).map(|_| ())
    }
    fn test(&self) -> R<String> {
        Ok("连接正常".into())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// 本地假 HTTP 服务:每个请求交给 `f(请求文本)` 得到 JSON 响应;返回(地址, 记录到的请求)
    pub(crate) fn mock(f: impl Fn(&str) -> String + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        let log = Arc::new(Mutex::new(vec![]));
        let log2 = log.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { break };
                let mut buf = vec![0u8; 16384];
                let mut n = 0;
                loop {
                    let k = s.read(&mut buf[n..]).unwrap_or(0);
                    n += k;
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let cl = text[..h].to_lowercase().split("content-length:").nth(1).and_then(|v| v.lines().next()).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if n >= h + 4 + cl {
                            break;
                        }
                    }
                    if k == 0 {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                log2.lock().unwrap().push(req.clone());
                let body = f(&req);
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            }
        });
        (addr, log)
    }

    #[test]
    fn zones() {
        assert_eq!(zone_candidates("_acme-challenge.a.b.example.com"), vec!["a.b.example.com", "b.example.com", "example.com"]);
        assert_eq!(zone_candidates("_acme-challenge.example.com"), vec!["example.com"]);
        assert_eq!(relative("_acme-challenge.a.example.com", "example.com"), "_acme-challenge.a");
    }

    #[test]
    fn detects_provider() {
        let e = |k: &str| HashMap::from([(k.to_string(), "x".to_string())]);
        assert_eq!(detect(&e("CF_Token")).unwrap(), "cloudflare");
        assert_eq!(detect(&e("Ali_Key")).unwrap(), "aliyun");
        assert_eq!(detect(&e("DP_Id")).unwrap(), "dnspod");
        assert!(detect(&e("Nope")).is_err());
        // 缺另一半密钥
        assert!(provider(&e("Ali_Key"), Http::new(None).unwrap()).is_err());
    }

    #[test]
    fn cloudflare_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.starts_with("GET /zones?name=example.com") {
                r#"{"success":true,"result":[{"id":"z1"}]}"#.into()
            } else if req.starts_with("GET /zones") {
                r#"{"success":true,"result":[]}"#.into()
            } else if req.starts_with("POST /zones/z1/dns_records") {
                r#"{"success":true,"result":{"id":"r9"}}"#.into()
            } else if req.starts_with("DELETE /zones/z1/dns_records/r9") {
                r#"{"success":true,"result":{"id":"r9"}}"#.into()
            } else {
                r#"{"success":false,"errors":[{"message":"unexpected"}]}"#.into()
            }
        });
        let mut c = Cloudflare { http: Http::new(None).unwrap(), base, token: "tok".into(), email: String::new() };
        let h = c.add("_acme-challenge.www.example.com", "VAL").unwrap();
        assert_eq!(h, "z1/r9");
        c.del(&h).unwrap();
        let reqs = log.lock().unwrap().join("\n---\n");
        assert!(reqs.contains("GET /zones?name=www.example.com&status=active"), "{reqs}");
        assert!(reqs.to_lowercase().contains("authorization: bearer tok"));
        assert!(reqs.contains(r#""name":"_acme-challenge.www.example.com""#) && reqs.contains(r#""content":"VAL""#) && reqs.contains(r#""type":"TXT""#));
    }

    #[test]
    fn cloudflare_error_is_readable() {
        let (base, _) = mock(|_| r#"{"success":false,"errors":[{"code":9109,"message":"Invalid access token"}]}"#.into());
        let mut c = Cloudflare { http: Http::new(None).unwrap(), base, token: "bad".into(), email: String::new() };
        let e = c.add("_acme-challenge.example.com", "v").unwrap_err();
        assert!(e.1.contains("Invalid access token"), "{e:?}");
    }

    #[test]
    fn dnspod_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.starts_with("POST /Domain.Info") && req.contains("domain=example.com") {
                r#"{"status":{"code":"1"},"domain":{"id":"77"}}"#.into()
            } else if req.starts_with("POST /Domain.Info") {
                r#"{"status":{"code":"6","message":"域名不存在"}}"#.into()
            } else if req.starts_with("POST /Record.Create") {
                r#"{"status":{"code":"1"},"record":{"id":"555"}}"#.into()
            } else if req.starts_with("POST /Record.Remove") {
                r#"{"status":{"code":"1"}}"#.into()
            } else {
                r#"{"status":{"code":"-1","message":"bad"}}"#.into()
            }
        });
        let mut d = DnsPod { http: Http::new(None).unwrap(), base, token: "1,key".into() };
        let h = d.add("_acme-challenge.a.example.com", "VAL").unwrap();
        assert_eq!(h, "77/555");
        d.del(&h).unwrap();
        let reqs = log.lock().unwrap().join("\n---\n");
        assert!(reqs.contains("login_token=1%2Ckey"), "{reqs}");
        assert!(reqs.contains("sub_domain=_acme-challenge.a") && reqs.contains("record_type=TXT") && reqs.contains("domain_id=77"), "{reqs}");
        assert!(reqs.contains("record_id=555"));
    }

    #[test]
    fn dnspod_bad_login_stops() {
        let (base, _) = mock(|_| r#"{"status":{"code":"-1","message":"Login failed"}}"#.into());
        let mut d = DnsPod { http: Http::new(None).unwrap(), base, token: "1,bad".into() };
        let e = d.add("_acme-challenge.example.com", "v").unwrap_err();
        assert_eq!(e.0, 3);
    }

    /// 向量用 openssl 算出:
    /// printf %s 'GET&%2F&AccessKeyId%3Dtestid%26Action%3DDescribeDomainRecords%26DomainName%3Dexample.com%26Format%3DXML%26SignatureMethod%3DHMAC-SHA1%26SignatureNonce%3Df59ed6a9-83fc-473b-9cc6-99c95df3856e%26SignatureVersion%3D1.0%26Timestamp%3D2016-03-24T16%253A41%253A54Z%26Version%3D2015-01-09' | openssl dgst -sha1 -hmac 'testsecret&' -binary | base64
    #[test]
    fn aliyun_signature_vector() {
        let p: Vec<(String, String)> = [
            ("Timestamp", "2016-03-24T16:41:54Z"),
            ("Format", "XML"),
            ("AccessKeyId", "testid"),
            ("Action", "DescribeDomainRecords"),
            ("SignatureMethod", "HMAC-SHA1"),
            ("DomainName", "example.com"),
            ("SignatureVersion", "1.0"),
            ("Version", "2015-01-09"),
            ("SignatureNonce", "f59ed6a9-83fc-473b-9cc6-99c95df3856e"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(aliyun_signature(&p, "testsecret"), "uRpHwaSEt3J+6KQD//svCh/x+pI=");
    }

    #[test]
    fn aliyun_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.contains("Action=DescribeDomainInfo") && req.contains("DomainName=example.com") {
                r#"{"DomainId":"1","DomainName":"example.com"}"#.into()
            } else if req.contains("Action=DescribeDomainInfo") {
                r#"{"Code":"InvalidDomainName.NoExist","Message":"no"}"#.into()
            } else if req.contains("Action=AddDomainRecord") {
                r#"{"RecordId":"9001"}"#.into()
            } else if req.contains("Action=DeleteDomainRecord") {
                r#"{"RecordId":"9001"}"#.into()
            } else {
                r#"{"Code":"X","Message":"unexpected"}"#.into()
            }
        });
        let mut a = Aliyun { http: Http::new(None).unwrap(), base: format!("{base}/"), key: "k".into(), secret: "s".into() };
        let h = a.add("_acme-challenge.www.example.com", "VAL").unwrap();
        assert_eq!(h, "9001");
        a.del(&h).unwrap();
        let reqs = log.lock().unwrap().join("\n---\n");
        assert!(reqs.contains("RR=_acme-challenge.www") && reqs.contains("Type=TXT") && reqs.contains("Signature="), "{reqs}");
        assert!(reqs.contains("AccessKeyId=k") && reqs.contains("RecordId=9001"));
    }

    #[test]
    fn cloudflare_and_aliyun_test_readonly() {
        let (base, _) = mock(|req| {
            if req.starts_with("GET /zones?per_page=1") {
                r#"{"success":true,"result":[],"result_info":{"total_count":3}}"#.into()
            } else {
                r#"{"success":false,"errors":[{"message":"bad"}]}"#.into()
            }
        });
        let cf = Cloudflare { http: Http::new(None).unwrap(), base, token: "tok".into(), email: String::new() };
        assert_eq!(cf.test().unwrap(), "连接正常,共 3 个域名");

        let (base, _) = mock(|req| {
            if req.contains("Action=DescribeDomains") {
                r#"{"TotalCount":2,"Domains":{"Domain":[]}}"#.into()
            } else {
                r#"{"Code":"Err","Message":"bad"}"#.into()
            }
        });
        let ali = Aliyun { http: Http::new(None).unwrap(), base: format!("{base}/"), key: "k".into(), secret: "s".into() };
        assert_eq!(ali.test().unwrap(), "连接正常,共 2 个域名");
    }
}

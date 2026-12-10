//! 其余 DNS 服务商:腾讯云(TC3 签名)、GoDaddy、Name.com、NameSilo、华为云、火山引擎、百度云。
//! 接口地址写死(决策 0017),测试可换 `base`。接口细节参照 lego 与各家文档;
//! 真实服务商只能由用户账号验证,这里的单测校验签名算法和请求形状。
use crate::dns::{Provider, ok_domains, relative, zone_candidates};
use crate::http::Http;
use crate::sign::{hex, sha256_hex, uri_encode};
use crate::util::*;
use crate::{b64, util};
use serde_json::{Value, json};
use std::collections::HashMap;

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&k, data.as_bytes()).as_ref().to_vec()
}

fn need(env: &HashMap<String, String>, k: &str) -> R<String> {
    env.get(k).filter(|v| !v.is_empty()).cloned().ok_or_else(|| cfg(format!("DNS 密钥文件里缺少 {k}")))
}

/// `https://a.b.com/x` → `a.b.com`
fn host_of(base: &str) -> String {
    base.split("://").nth(1).unwrap_or(base).split('/').next().unwrap_or("").to_string()
}

/// 密钥文件里的变量 → 服务商名
pub fn detect(env: &HashMap<String, String>) -> Option<&'static str> {
    [("TC_Id", "tencent"), ("GD_Key", "godaddy"), ("NC_Token", "namecom"), ("NS_Key", "namesilo"), ("HW_Key", "huawei"), ("VE_Key", "volcengine"), ("BD_Key", "baidu")]
        .iter()
        .find(|(k, _)| env.contains_key(*k))
        .map(|(_, n)| *n)
}

pub fn build(kind: &str, env: &HashMap<String, String>, http: Http) -> R<Box<dyn Provider>> {
    Ok(match kind {
        "tencent" => Box::new(Tencent { http, base: "https://dnspod.tencentcloudapi.com".into(), id: need(env, "TC_Id")?, key: need(env, "TC_Key")? }),
        "godaddy" => Box::new(GoDaddy { http, base: "https://api.godaddy.com".into(), key: need(env, "GD_Key")?, secret: need(env, "GD_Secret")? }),
        "namecom" => Box::new(NameCom { http, base: "https://api.name.com".into(), user: need(env, "NC_User")?, token: need(env, "NC_Token")? }),
        "namesilo" => Box::new(NameSilo { http, base: "https://www.namesilo.com/api".into(), key: need(env, "NS_Key")? }),
        "huawei" => {
            let region = env.get("HW_Region").filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| "cn-north-1".into());
            Box::new(Huawei { http, base: format!("https://dns.{region}.myhuaweicloud.com"), ak: need(env, "HW_Key")?, sk: need(env, "HW_Secret")? })
        }
        "volcengine" => Box::new(Volc { http, base: "https://open.volcengineapi.com".into(), ak: need(env, "VE_Key")?, sk: need(env, "VE_Secret")? }),
        "baidu" => Box::new(Baidu { http, base: "https://dns.baidubce.com".into(), ak: need(env, "BD_Key")?, sk: need(env, "BD_Secret")? }),
        _ => return Err(cfg("DNS 密钥文件里没有认得的变量")),
    })
}

fn pair(h: &str) -> R<(&str, &str)> {
    h.split_once('|').ok_or_else(|| op("记录句柄不对"))
}

// ---------------------------------------------------------------- 腾讯云(DNSPod 新接口,TC3-HMAC-SHA256)

struct Tencent {
    http: Http,
    base: String,
    id: String,
    key: String,
}

/// 返回 Authorization 头。`ts` 为 Unix 秒
pub fn tc3_authorization(id: &str, key: &str, host: &str, action: &str, payload: &str, ts: i64) -> String {
    let date = iso8601(ts)[..10].to_string();
    let signed = "content-type;host;x-tc-action";
    let canon = format!("POST\n/\n\ncontent-type:application/json; charset=utf-8\nhost:{host}\nx-tc-action:{}\n\n{signed}\n{}", action.to_lowercase(), sha256_hex(payload.as_bytes()));
    let scope = format!("{date}/dnspod/tc3_request");
    let to_sign = format!("TC3-HMAC-SHA256\n{ts}\n{scope}\n{}", sha256_hex(canon.as_bytes()));
    let k = hmac(&hmac(&hmac(format!("TC3{key}").as_bytes(), &date), "dnspod"), "tc3_request");
    format!("TC3-HMAC-SHA256 Credential={id}/{scope}, SignedHeaders={signed}, Signature={}", hex(&hmac(&k, &to_sign)))
}

impl Tencent {
    fn call(&self, action: &str, body: Value) -> R<Value> {
        let payload = body.to_string();
        let ts = util::now();
        let auth = tc3_authorization(&self.id, &self.key, &host_of(&self.base), action, &payload, ts);
        let t = ts.to_string();
        let h = [("authorization", auth.as_str()), ("x-tc-action", action), ("x-tc-timestamp", t.as_str()), ("x-tc-version", "2021-03-23")];
        let r = self.http.post(&self.base, &h, "application/json; charset=utf-8", payload.as_bytes())?;
        let j = r.json();
        let e = &j["Response"]["Error"];
        if e.is_null() && !j["Response"].is_null() {
            return Ok(j["Response"].clone());
        }
        let code = e["Code"].as_str().unwrap_or("").to_string();
        let msg = e["Message"].as_str().unwrap_or("无响应");
        let exit = if code.starts_with("AuthFailure") { 3 } else { 4 };
        Err((exit, format!("腾讯云 DNS 接口失败({code}):{msg}")))
    }
}

impl Provider for Tencent {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            match self.call("DescribeDomain", json!({"Domain": zone})) {
                Ok(_) => {}
                Err((3, m)) => return Err((3, m)),
                Err(_) => continue,
            }
            let j = self.call("CreateRecord", json!({"Domain": zone, "SubDomain": relative(fqdn, &zone), "RecordType": "TXT", "RecordLine": "默认", "Value": value, "TTL": 600}))?;
            let id = j["RecordId"].as_i64().map(|n| n.to_string()).ok_or_else(|| op("腾讯云没有返回记录 id"))?;
            return Ok(format!("{zone}|{id}"));
        }
        Err(op(format!("腾讯云账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, id) = pair(h)?;
        let id: i64 = id.parse().map_err(|_| op("记录句柄不对"))?;
        self.call("DeleteRecord", json!({"Domain": zone, "RecordId": id})).map(|_| ())
    }
    fn test(&self) -> R<String> {
        match self.call("DescribeDomainList", json!({"Limit": 1})) {
            Ok(j) => Ok(ok_domains(j["DomainCountInfo"]["DomainTotal"].as_u64())),
            Err((_, m)) if m.contains("ResourceNotFound.NoDataOfDomain") => Ok(ok_domains(Some(0))),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------- GoDaddy

struct GoDaddy {
    http: Http,
    base: String,
    key: String,
    secret: String,
}

impl Provider for GoDaddy {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        let auth = format!("sso-key {}:{}", self.key, self.secret);
        let h = [("authorization", auth.as_str()), ("accept", "application/json")];
        for zone in zone_candidates(fqdn) {
            let r = self.http.get(&format!("{}/v1/domains/{}", self.base, pct(&zone)), &h)?;
            match r.status {
                200 => {}
                401 | 403 => return Err(net(format!("GoDaddy 认证失败(HTTP {}):检查 API Key/Secret 和是否有该域名的权限", r.status))),
                _ => continue,
            }
            let name = relative(fqdn, &zone);
            // PATCH 是追加:通配符和根域名会在同一个名字下各放一条 TXT
            let body = json!([{"type": "TXT", "name": name, "data": value, "ttl": 600}]);
            let r = self.http.patch(&format!("{}/v1/domains/{}/records", self.base, pct(&zone)), &h, "application/json", body.to_string().as_bytes())?;
            if r.status != 200 {
                return Err(op(format!("GoDaddy 加记录失败(HTTP {}):{}", r.status, r.json()["message"].as_str().unwrap_or(""))));
            }
            return Ok(format!("{zone}|{name}"));
        }
        Err(op(format!("GoDaddy 账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, name) = pair(h)?;
        let auth = format!("sso-key {}:{}", self.key, self.secret);
        // 接口只能整组删除同名同类型的记录;第二次对同一名字删除返回 404,当成已删
        let r = self.http.delete(&format!("{}/v1/domains/{}/records/TXT/{}", self.base, pct(zone), pct(name)), &[("authorization", auth.as_str())])?;
        if matches!(r.status, 200 | 204 | 404) { Ok(()) } else { Err(op(format!("GoDaddy 删记录失败(HTTP {})", r.status))) }
    }
    fn test(&self) -> R<String> {
        let auth = format!("sso-key {}:{}", self.key, self.secret);
        let h = [("authorization", auth.as_str()), ("accept", "application/json")];
        let r = self.http.get(&format!("{}/v1/domains?limit=1", self.base), &h)?;
        match r.status {
            200 => Ok("连接正常".into()),
            401 | 403 => Err(net(format!("GoDaddy 认证失败(HTTP {}):检查 API Key/Secret", r.status))),
            s => Err(op(format!("GoDaddy 接口失败(HTTP {s}):{}", r.json()["message"].as_str().unwrap_or("")))),
        }
    }
}

// ---------------------------------------------------------------- Name.com

struct NameCom {
    http: Http,
    base: String,
    user: String,
    token: String,
}

impl Provider for NameCom {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        let auth = format!("Basic {}", b64::std(format!("{}:{}", self.user, self.token).as_bytes()));
        let h = [("authorization", auth.as_str())];
        for zone in zone_candidates(fqdn) {
            let r = self.http.get(&format!("{}/v4/domains/{}", self.base, pct(&zone)), &h)?;
            match r.status {
                200 => {}
                401 | 403 => return Err(net(format!("Name.com 认证失败(HTTP {}):检查用户名和 API Token", r.status))),
                _ => continue,
            }
            let body = json!({"host": relative(fqdn, &zone), "type": "TXT", "answer": value, "ttl": 300});
            let r = self.http.post(&format!("{}/v4/domains/{}/records", self.base, pct(&zone)), &h, "application/json", body.to_string().as_bytes())?;
            let j = r.json();
            let id = j["id"].as_i64().ok_or_else(|| op(format!("Name.com 加记录失败(HTTP {}):{}", r.status, j["message"].as_str().unwrap_or(""))))?;
            return Ok(format!("{zone}|{id}"));
        }
        Err(op(format!("Name.com 账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, id) = pair(h)?;
        let auth = format!("Basic {}", b64::std(format!("{}:{}", self.user, self.token).as_bytes()));
        let r = self.http.delete(&format!("{}/v4/domains/{}/records/{id}", self.base, pct(zone)), &[("authorization", auth.as_str())])?;
        if r.status == 200 { Ok(()) } else { Err(op(format!("Name.com 删记录失败(HTTP {})", r.status))) }
    }
    fn test(&self) -> R<String> {
        let auth = format!("Basic {}", b64::std(format!("{}:{}", self.user, self.token).as_bytes()));
        let r = self.http.get(&format!("{}/v4/domains?perPage=1", self.base), &[("authorization", auth.as_str())])?;
        match r.status {
            200 => Ok("连接正常".into()),
            401 | 403 => Err(net(format!("Name.com 认证失败(HTTP {}):检查用户名和 API Token", r.status))),
            s => Err(op(format!("Name.com 接口失败(HTTP {s}):{}", r.json()["message"].as_str().unwrap_or("")))),
        }
    }
}

// ---------------------------------------------------------------- NameSilo(XML 接口)

struct NameSilo {
    http: Http,
    base: String,
    key: String,
}

/// `<tag>内容</tag>` 里的内容(第一处)
fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let (a, b) = (format!("<{tag}>"), format!("</{tag}>"));
    let i = xml.find(&a)? + a.len();
    let j = xml[i..].find(&b)? + i;
    Some(xml[i..j].trim().to_string())
}

impl NameSilo {
    fn call(&self, op_name: &str, args: &[(&str, &str)]) -> R<String> {
        let mut q = vec![("version", "1"), ("type", "xml"), ("key", self.key.as_str())];
        q.extend_from_slice(args);
        let r = self.http.get(&format!("{}/{op_name}?{}", self.base, crate::http::form(&q)), &[])?;
        let x = r.text();
        let code = xml_tag(&x, "code").unwrap_or_default();
        if code == "300" {
            return Ok(x);
        }
        let detail = xml_tag(&x, "detail").unwrap_or_else(|| "无响应".into());
        let exit = if detail.to_lowercase().contains("api key") { 3 } else { 4 };
        Err((exit, format!("NameSilo 接口失败({code}):{detail}")))
    }
}

impl Provider for NameSilo {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            match self.call("dnsListRecords", &[("domain", &zone)]) {
                Ok(_) => {}
                Err((3, m)) => return Err((3, m)),
                Err(_) => continue,
            }
            let x = self.call("dnsAddRecord", &[("domain", &zone), ("rrtype", "TXT"), ("rrhost", &relative(fqdn, &zone)), ("rrvalue", value), ("rrttl", "3600")])?;
            let id = xml_tag(&x, "record_id").ok_or_else(|| op("NameSilo 没有返回记录 id"))?;
            return Ok(format!("{zone}|{id}"));
        }
        Err(op(format!("NameSilo 账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, id) = pair(h)?;
        self.call("dnsDeleteRecord", &[("domain", zone), ("rrid", id)]).map(|_| ())
    }
    fn test(&self) -> R<String> {
        self.call("listDomains", &[])?;
        Ok("连接正常".into())
    }
}

// ---------------------------------------------------------------- 华为云(SDK-HMAC-SHA256)

struct Huawei {
    http: Http,
    base: String,
    ak: String,
    sk: String,
}

/// 返回(X-Sdk-Date, Authorization)。`query` 已按键排序并编码好
pub fn huawei_sign(ak: &str, sk: &str, method: &str, host: &str, path: &str, query: &str, body: &str, ts: i64) -> (String, String) {
    let t = iso8601(ts);
    let date = format!("{}{}{}T{}{}{}Z", &t[0..4], &t[5..7], &t[8..10], &t[11..13], &t[14..16], &t[17..19]);
    let uri = if path.ends_with('/') { path.to_string() } else { format!("{path}/") };
    let canon = format!("{method}\n{uri}\n{query}\nhost:{host}\nx-sdk-date:{date}\n\nhost;x-sdk-date\n{}", sha256_hex(body.as_bytes()));
    let to_sign = format!("SDK-HMAC-SHA256\n{date}\n{}", sha256_hex(canon.as_bytes()));
    let sig = hex(&hmac(sk.as_bytes(), &to_sign));
    (date, format!("SDK-HMAC-SHA256 Access={ak}, SignedHeaders=host;x-sdk-date, Signature={sig}"))
}

impl Huawei {
    fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: Option<Value>) -> R<Value> {
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
        q.sort();
        let qs = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let payload = body.map(|b| b.to_string()).unwrap_or_default();
        let (date, auth) = huawei_sign(&self.ak, &self.sk, method, &host_of(&self.base), path, &qs, &payload, util::now());
        let url = format!("{}{path}{}", self.base, if qs.is_empty() { String::new() } else { format!("?{qs}") });
        let h = [("authorization", auth.as_str()), ("x-sdk-date", date.as_str())];
        let r = match method {
            "GET" => self.http.get(&url, &h)?,
            "DELETE" => self.http.delete(&url, &h)?,
            "PUT" => self.http.put(&url, &h, "application/json", payload.as_bytes())?,
            _ => self.http.post(&url, &h, "application/json", payload.as_bytes())?,
        };
        let j = r.json();
        if r.status / 100 == 2 {
            return Ok(j);
        }
        let msg = j["message"].as_str().or_else(|| j["error_msg"].as_str()).unwrap_or("无响应");
        let exit = if matches!(r.status, 401 | 403) { 3 } else { 4 };
        Err((exit, format!("华为云 DNS 接口失败(HTTP {}):{msg}", r.status)))
    }

    fn zone_id(&self, zone: &str) -> R<Option<String>> {
        let j = self.call("GET", "/v2/zones", &[("name", zone), ("type", "public")], None)?;
        let want = format!("{zone}.");
        Ok(j["zones"].as_array().and_then(|a| a.iter().find(|z| z["name"].as_str() == Some(want.as_str()))).and_then(|z| z["id"].as_str().map(str::to_string)))
    }
}

impl Provider for Huawei {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            let Some(zid) = self.zone_id(&zone)? else { continue };
            let name = format!("{fqdn}.");
            let quoted = format!("\"{value}\"");
            // 同名 TXT 已存在(通配符 + 根域名):把新值并进去
            let j = self.call("GET", &format!("/v2/zones/{zid}/recordsets"), &[("name", &name), ("type", "TXT"), ("search_mode", "equal")], None)?;
            if let Some(rs) = j["recordsets"].as_array().and_then(|a| a.first()) {
                let rid = rs["id"].as_str().ok_or_else(|| op("华为云没有返回记录集 id"))?;
                let mut recs: Vec<Value> = rs["records"].as_array().cloned().unwrap_or_default();
                recs.push(json!(quoted));
                self.call("PUT", &format!("/v2/zones/{zid}/recordsets/{rid}"), &[], Some(json!({"records": recs, "ttl": 300})))?;
                return Ok(format!("{zid}|{rid}|{quoted}"));
            }
            let j = self.call("POST", &format!("/v2/zones/{zid}/recordsets"), &[], Some(json!({"name": name, "type": "TXT", "ttl": 300, "records": [quoted]})))?;
            let rid = j["id"].as_str().ok_or_else(|| op("华为云没有返回记录集 id"))?;
            return Ok(format!("{zid}|{rid}|{quoted}"));
        }
        Err(op(format!("华为云账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let mut it = h.splitn(3, '|');
        let (Some(zid), Some(rid), Some(val)) = (it.next(), it.next(), it.next()) else { return Err(op("记录句柄不对")) };
        let path = format!("/v2/zones/{zid}/recordsets/{rid}");
        let j = match self.call("GET", &path, &[], None) {
            Ok(j) => j,
            Err((_, m)) if m.contains("404") => return Ok(()),
            Err(e) => return Err(e),
        };
        let left: Vec<Value> = j["records"].as_array().cloned().unwrap_or_default().into_iter().filter(|r| r.as_str() != Some(val)).collect();
        if left.is_empty() {
            self.call("DELETE", &path, &[], None).map(|_| ())
        } else {
            self.call("PUT", &path, &[], Some(json!({"records": left, "ttl": 300}))).map(|_| ())
        }
    }
    fn test(&self) -> R<String> {
        let j = self.call("GET", "/v2/zones", &[("limit", "1"), ("type", "public")], None)?;
        Ok(ok_domains(j["metadata"]["total_count"].as_u64()))
    }
}

// ---------------------------------------------------------------- 火山引擎(HMAC-SHA256 v4)

struct Volc {
    http: Http,
    base: String,
    ak: String,
    sk: String,
}

/// 返回(X-Date, Authorization)。`query` 已排序编码;`body` 的 sha256 同时放进 X-Content-Sha256 头
pub fn volc_sign(ak: &str, sk: &str, host: &str, query: &str, body: &str, ts: i64) -> (String, String) {
    let t = iso8601(ts);
    let date = format!("{}{}{}T{}{}{}Z", &t[0..4], &t[5..7], &t[8..10], &t[11..13], &t[14..16], &t[17..19]);
    let day = &date[..8];
    let bh = sha256_hex(body.as_bytes());
    let signed = "content-type;host;x-content-sha256;x-date";
    let canon = format!("POST\n/\n{query}\ncontent-type:application/json\nhost:{host}\nx-content-sha256:{bh}\nx-date:{date}\n\n{signed}\n{bh}");
    let scope = format!("{day}/cn-north-1/DNS/request");
    let to_sign = format!("HMAC-SHA256\n{date}\n{scope}\n{}", sha256_hex(canon.as_bytes()));
    let k = hmac(&hmac(&hmac(&hmac(sk.as_bytes(), day), "cn-north-1"), "DNS"), "request");
    (date, format!("HMAC-SHA256 Credential={ak}/{scope}, SignedHeaders={signed}, Signature={}", hex(&hmac(&k, &to_sign))))
}

impl Volc {
    fn call(&self, action: &str, body: Value) -> R<Value> {
        let qs = format!("Action={action}&Version=2018-08-01");
        let payload = body.to_string();
        let (date, auth) = volc_sign(&self.ak, &self.sk, &host_of(&self.base), &qs, &payload, util::now());
        let bh = sha256_hex(payload.as_bytes());
        let h = [("authorization", auth.as_str()), ("x-date", date.as_str()), ("x-content-sha256", bh.as_str())];
        let r = self.http.post(&format!("{}/?{qs}", self.base), &h, "application/json", payload.as_bytes())?;
        let j = r.json();
        let e = &j["ResponseMetadata"]["Error"];
        if e.is_null() && r.status / 100 == 2 {
            return Ok(j["Result"].clone());
        }
        let code = e["Code"].as_str().unwrap_or("").to_string();
        let msg = e["Message"].as_str().unwrap_or("无响应");
        let exit = if code.contains("Signature") || code.contains("AccessKey") || code.contains("Forbidden") || r.status == 401 || r.status == 403 { 3 } else { 4 };
        Err((exit, format!("火山引擎 DNS 接口失败({code}):{msg}")))
    }
}

impl Provider for Volc {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            let r = self.call("ListZones", json!({"Key": zone, "SearchMode": "exact"}))?;
            let Some(z) = r["Zones"].as_array().and_then(|a| a.iter().find(|z| z["ZoneName"].as_str() == Some(zone.as_str()))) else { continue };
            let zid = z["ZID"].clone();
            let r = self.call("CreateRecord", json!({"ZID": zid, "Host": relative(fqdn, &zone), "Type": "TXT", "Value": value, "TTL": 600}))?;
            let id = r["RecordID"].as_str().ok_or_else(|| op("火山引擎没有返回记录 id"))?;
            return Ok(id.to_string());
        }
        Err(op(format!("火山引擎账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        self.call("DeleteRecord", json!({"RecordID": h})).map(|_| ())
    }
    fn test(&self) -> R<String> {
        let j = self.call("ListZones", json!({"PageSize": 1}))?;
        Ok(ok_domains(j["Total"].as_u64()))
    }
}

// ---------------------------------------------------------------- 百度云(bce-auth-v1)

struct Baidu {
    http: Http,
    base: String,
    ak: String,
    sk: String,
}

/// 返回 Authorization;签名的头只有 host 和 x-bce-date。`query` 已按键排序并编码
pub fn bce_authorization(ak: &str, sk: &str, method: &str, host: &str, path: &str, query: &str, ts: i64) -> String {
    let stamp = iso8601(ts);
    let prefix = format!("bce-auth-v1/{ak}/{stamp}/1800");
    let signing_key = hex(&hmac(sk.as_bytes(), &prefix));
    let canon = format!("{method}\n{}\n{query}\nhost:{}\nx-bce-date:{}", uri_encode(path, true), uri_encode(host, false), uri_encode(&stamp, false));
    format!("{prefix}/host;x-bce-date/{}", hex(&hmac(signing_key.as_bytes(), &canon)))
}

impl Baidu {
    fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: Option<Value>) -> R<Value> {
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
        q.sort();
        let qs = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let ts = util::now();
        let auth = bce_authorization(&self.ak, &self.sk, method, &host_of(&self.base), path, &qs, ts);
        let date = iso8601(ts);
        let url = format!("{}{path}{}", self.base, if qs.is_empty() { String::new() } else { format!("?{qs}") });
        let h = [("authorization", auth.as_str()), ("x-bce-date", date.as_str())];
        let r = match (method, body) {
            ("GET", _) => self.http.get(&url, &h)?,
            ("DELETE", _) => self.http.delete(&url, &h)?,
            (_, b) => self.http.post(&url, &h, "application/json", b.unwrap_or(Value::Null).to_string().as_bytes())?,
        };
        if r.status / 100 == 2 {
            return Ok(r.json());
        }
        let j = r.json();
        let msg = j["message"].as_str().unwrap_or("无响应");
        let exit = if matches!(r.status, 401 | 403) { 3 } else { 4 };
        Err((exit, format!("百度云 DNS 接口失败(HTTP {}):{msg}", r.status)))
    }
}

impl Provider for Baidu {
    fn add(&mut self, fqdn: &str, value: &str) -> R<String> {
        for zone in zone_candidates(fqdn) {
            let j = self.call("GET", "/v1/dns/zone", &[("name", &zone)], None)?;
            if !j["zones"].as_array().is_some_and(|a| a.iter().any(|z| z["name"].as_str() == Some(zone.as_str()))) {
                continue;
            }
            let token = random_hex(16);
            self.call("POST", &format!("/v1/dns/zone/{zone}/record"), &[("clientToken", &token)], Some(json!({"rr": relative(fqdn, &zone), "type": "TXT", "value": value, "ttl": 300})))?;
            // 创建接口不返回记录 id,按值回查
            let mut marker = String::new();
            loop {
                let q: Vec<(&str, &str)> = if marker.is_empty() { vec![] } else { vec![("marker", marker.as_str())] };
                let j = self.call("GET", &format!("/v1/dns/zone/{zone}/record"), &q, None)?;
                if let Some(id) = j["recordList"].as_array().into_iter().flatten().find(|r| r["type"].as_str() == Some("TXT") && r["value"].as_str() == Some(value)).and_then(|r| r["id"].as_str()) {
                    return Ok(format!("{zone}|{id}"));
                }
                match (j["isTruncated"].as_bool(), j["nextMarker"].as_str()) {
                    (Some(true), Some(m)) if !m.is_empty() => marker = m.to_string(),
                    _ => return Err(op("百度云创建记录后查不到记录 id")),
                }
            }
        }
        Err(op(format!("百度云账号下找不到 {fqdn} 所属的域名")))
    }
    fn del(&mut self, h: &str) -> R<()> {
        let (zone, id) = pair(h)?;
        self.call("DELETE", &format!("/v1/dns/zone/{zone}/record/{id}"), &[], None).map(|_| ())
    }
    fn test(&self) -> R<String> {
        self.call("GET", "/v1/dns/zone", &[("maxKeys", "1")], None)?;
        Ok("连接正常".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns::tests::mock;

    fn http() -> Http {
        Http::new(None).unwrap()
    }

    /// 向量由独立的 Python hmac/hashlib 实现算出
    #[test]
    fn signature_vectors() {
        let a = tc3_authorization("id", "sk", "dnspod.tencentcloudapi.com", "DescribeDomain", r#"{"Domain":"example.com"}"#, 1_700_000_000);
        assert!(a.ends_with("Signature=7ec1e409d9780291b24fb3b0f72e9e5697af4d1d8aca4d44e2ef09f57445e5f7"), "{a}");
        assert!(a.starts_with("TC3-HMAC-SHA256 Credential=id/2023-11-14/dnspod/tc3_request, SignedHeaders=content-type;host;x-tc-action"));
        let (d, a) = huawei_sign("ak", "sk", "POST", "dns.x.com", "/v2/zones/z/recordsets", "name=a", r#"{"a":1}"#, 1_700_000_000);
        assert_eq!(d, "20231114T221320Z");
        assert!(a.ends_with("Signature=0e6f45841b850422d5af020970f8522c8c0afc6886e3209c66db078f8170217f"), "{a}");
        let (d, a) = volc_sign("ak", "sk", "open.x.com", "Action=X&Version=2018-08-01", r#"{"a":1}"#, 1_700_000_000);
        assert_eq!(d, "20231114T221320Z");
        assert!(a.ends_with("Signature=75988456e53818e7061bae1d51e1f265bbfc4e029e034ba289923cea96514438"), "{a}");
        let a = bce_authorization("ak", "sk", "GET", "dns.baidubce.com", "/v1/dns/zone", "name=a.com", 1_700_000_000);
        assert_eq!(a, "bce-auth-v1/ak/2023-11-14T22:13:20Z/1800/host;x-bce-date/3970bbaf5007392f04684e4dbe80e92e16976f40714e5a56bdedcccde4bf8e8a");
    }

    #[test]
    fn tencent_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.contains("x-tc-action: DescribeDomain") && req.contains(r#""Domain":"example.com""#) {
                r#"{"Response":{"DomainInfo":{}}}"#.into()
            } else if req.contains("x-tc-action: DescribeDomain") {
                r#"{"Response":{"Error":{"Code":"ResourceNotFound.NoDataOfDomain","Message":"no"}}}"#.into()
            } else if req.contains("x-tc-action: CreateRecord") {
                r#"{"Response":{"RecordId":4242}}"#.into()
            } else {
                r#"{"Response":{}}"#.into()
            }
        });
        let mut t = Tencent { http: http(), base, id: "i".into(), key: "k".into() };
        let h = t.add("_acme-challenge.a.example.com", "VAL").unwrap();
        assert_eq!(h, "example.com|4242");
        t.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n").to_lowercase();
        assert!(r.contains("authorization: tc3-hmac-sha256 credential=i/") && r.contains("x-tc-version: 2021-03-23"), "{r}");
        assert!(r.contains(r#""subdomain":"_acme-challenge.a""#) && r.contains(r#""recordtype":"txt""#) && r.contains(r#""recordid":4242"#), "{r}");
    }

    #[test]
    fn tencent_auth_failure_stops() {
        let (base, _) = mock(|_| r#"{"Response":{"Error":{"Code":"AuthFailure.SignatureFailure","Message":"bad"}}}"#.into());
        let mut t = Tencent { http: http(), base, id: "i".into(), key: "k".into() };
        assert_eq!(t.add("_acme-challenge.example.com", "v").unwrap_err().0, 3);
    }

    #[test]
    fn godaddy_add_and_delete() {
        // 假服务对所有请求回 200,所以最长优先的 www.example.com 也会"存在"
        let (base, log) = mock(|_| "{}".into());
        let mut g = GoDaddy { http: http(), base, key: "K".into(), secret: "S".into() };
        let h = g.add("_acme-challenge.www.example.com", "VAL").unwrap();
        assert_eq!(h, "www.example.com|_acme-challenge");
        g.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.to_lowercase().contains("authorization: sso-key k:s"), "{r}");
        assert!(r.contains("PATCH /v1/domains/www.example.com/records") && r.contains(r#""data":"VAL""#) && r.contains("DELETE /v1/domains/www.example.com/records/TXT/_acme-challenge"), "{r}");
    }

    #[test]
    fn namecom_add_and_delete() {
        let (base, log) = mock(|req| if req.starts_with("POST /v4/domains/example.com/records") { r#"{"id":99}"#.into() } else { "{}".into() });
        let mut n = NameCom { http: http(), base, user: "u".into(), token: "t".into() };
        let h = n.add("_acme-challenge.example.com", "VAL").unwrap();
        assert_eq!(h, "example.com|99");
        n.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.contains("authorization: Basic dTp0") && r.contains(r#""host":"_acme-challenge""#) && r.contains("DELETE /v4/domains/example.com/records/99"), "{r}");
    }

    #[test]
    fn namesilo_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.contains("dnsAddRecord") {
                "<reply><code>300</code><detail>success</detail><record_id>abc123</record_id></reply>".into()
            } else {
                "<reply><code>300</code><detail>success</detail></reply>".into()
            }
        });
        let mut n = NameSilo { http: http(), base, key: "KEY".into() };
        let h = n.add("_acme-challenge.example.com", "VAL").unwrap();
        assert_eq!(h, "example.com|abc123");
        n.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.contains("rrtype=TXT") && r.contains("rrhost=_acme-challenge") && r.contains("key=KEY") && r.contains("rrid=abc123"), "{r}");
    }

    #[test]
    fn namesilo_bad_key_stops() {
        let (base, _) = mock(|_| "<reply><code>110</code><detail>Invalid API Key</detail></reply>".into());
        let mut n = NameSilo { http: http(), base, key: "x".into() };
        assert_eq!(n.add("_acme-challenge.example.com", "v").unwrap_err().0, 3);
    }

    #[test]
    fn huawei_add_merge_and_delete() {
        // 第一轮:没有同名记录集 → 新建;第二轮:已有 → 合并
        let (base, log) = mock(|req| {
            if req.starts_with("GET /v2/zones?") {
                r#"{"zones":[{"id":"Z1","name":"example.com."}]}"#.into()
            } else if req.starts_with("GET /v2/zones/Z1/recordsets?name=_acme-challenge.example.com.") && req.contains("VAL1") {
                "{}".into()
            } else if req.starts_with("GET /v2/zones/Z1/recordsets?") {
                r#"{"recordsets":[{"id":"R1","records":["\"VAL1\""]}]}"#.into()
            } else if req.starts_with("POST /v2/zones/Z1/recordsets") {
                r#"{"id":"R1"}"#.into()
            } else if req.starts_with("GET /v2/zones/Z1/recordsets/R1") {
                r#"{"id":"R1","records":["\"VAL1\"","\"VAL2\""]}"#.into()
            } else {
                "{}".into()
            }
        });
        let mut h = Huawei { http: http(), base, ak: "a".into(), sk: "s".into() };
        let h2 = h.add("_acme-challenge.example.com", "VAL2").unwrap();
        assert_eq!(h2, "Z1|R1|\"VAL2\"");
        h.del(&h2).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.contains("PUT /v2/zones/Z1/recordsets/R1"), "{r}");
        assert!(r.to_lowercase().contains("authorization: sdk-hmac-sha256 access=a,") && r.to_lowercase().contains("x-sdk-date: "), "{r}");
    }

    #[test]
    fn volcengine_add_and_delete() {
        let (base, log) = mock(|req| {
            if req.contains("Action=ListZones") && req.contains(r#""Key":"example.com""#) {
                r#"{"ResponseMetadata":{},"Result":{"Total":1,"Zones":[{"ZID":777,"ZoneName":"example.com"}]}}"#.into()
            } else if req.contains("Action=ListZones") {
                r#"{"ResponseMetadata":{},"Result":{"Total":0,"Zones":[]}}"#.into()
            } else if req.contains("Action=CreateRecord") {
                r#"{"ResponseMetadata":{},"Result":{"RecordID":"rec1"}}"#.into()
            } else {
                r#"{"ResponseMetadata":{},"Result":{}}"#.into()
            }
        });
        let mut v = Volc { http: http(), base, ak: "a".into(), sk: "s".into() };
        let h = v.add("_acme-challenge.a.example.com", "VAL").unwrap();
        assert_eq!(h, "rec1");
        v.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.contains(r#""ZID":777"#) && r.contains(r#""Host":"_acme-challenge.a""#) && r.contains(r#""RecordID":"rec1""#), "{r}");
        assert!(r.to_lowercase().contains("authorization: hmac-sha256 credential=a/") && r.to_lowercase().contains("x-content-sha256: "), "{r}");
    }

    #[test]
    fn baidu_add_finds_id_and_deletes() {
        let (base, log) = mock(|req| {
            if req.starts_with("GET /v1/dns/zone?name=example.com") {
                r#"{"zones":[{"id":"z","name":"example.com"}]}"#.into()
            } else if req.starts_with("GET /v1/dns/zone?") {
                r#"{"zones":[]}"#.into()
            } else if req.starts_with("GET /v1/dns/zone/example.com/record") {
                r#"{"isTruncated":false,"recordList":[{"id":"other","type":"TXT","value":"x"},{"id":"rid7","type":"TXT","value":"VAL"}]}"#.into()
            } else {
                "{}".into()
            }
        });
        let mut b = Baidu { http: http(), base, ak: "a".into(), sk: "s".into() };
        let h = b.add("_acme-challenge.a.example.com", "VAL").unwrap();
        assert_eq!(h, "example.com|rid7");
        b.del(&h).unwrap();
        let r = log.lock().unwrap().join("\n---\n");
        assert!(r.contains("POST /v1/dns/zone/example.com/record?clientToken=") && r.contains(r#""rr":"_acme-challenge.a""#) && r.contains("DELETE /v1/dns/zone/example.com/record/rid7"), "{r}");
        assert!(r.to_lowercase().contains("authorization: bce-auth-v1/a/"), "{r}");
    }

    #[test]
    fn detects_and_builds() {
        let e = |k: &str, v: &[&str]| {
            let mut m: HashMap<String, String> = v.iter().map(|k| (k.to_string(), "x".to_string())).collect();
            m.insert(k.into(), "x".into());
            m
        };
        for (k, others, want) in [("TC_Id", &["TC_Key"][..], "tencent"), ("GD_Key", &["GD_Secret"], "godaddy"), ("NC_Token", &["NC_User"], "namecom"), ("NS_Key", &[], "namesilo"), ("HW_Key", &["HW_Secret"], "huawei"), ("VE_Key", &["VE_Secret"], "volcengine"), ("BD_Key", &["BD_Secret"], "baidu")] {
            let env = e(k, others);
            assert_eq!(detect(&env), Some(want));
            assert!(build(want, &env, http()).is_ok());
            // 缺另一半就报缺少
            if !others.is_empty() {
                assert!(build(want, &e(k, &[]), http()).is_err(), "{want}");
            }
        }
        assert_eq!(crate::dns::detect(&e("CFK_Key", &["CFK_Email"])).unwrap(), "cloudflare-key");
    }

    #[test]
    fn cloudflare_global_key_headers() {
        let env: HashMap<String, String> = [("CFK_Email", "a@b.c"), ("CFK_Key", "GK")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert!(crate::dns::provider(&env, http()).is_ok());
    }
}

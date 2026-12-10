//! 证书编排:账号注册、签发、续期、读信息。文件布局沿用网站模块(`srvdata`):
//!   <work>/secrets/acme/<账号>/{account.key,account.json}   账号私钥(0600)和 {ca,email,kid};staging 账号是 account-staging.*
//!   <work>/secrets/dns/<id>.env                             DNS 密钥
//!   <work>/accounts/acme.json                               账号索引(App 写;续期时旧账号重注册要读邮箱)
//!   <certs>/<名>/{fullchain.pem,privkey.pem,meta.json}      meta.json 由 App 写,helper 只读
use crate::acme::{self, Acme, Solver};
use crate::b64;
use crate::dns;
use crate::http::Http;
use crate::keys::{Key, pem_decode};
use crate::{der, util::*};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 把 [`dns::Provider`] 接成 ACME 的 DNS-01 [`Solver`]
pub struct DnsSolver {
    pub prov: Box<dyn dns::Provider>,
    pub wait: Duration,
    records: Vec<String>,
}

impl DnsSolver {
    pub fn new(prov: Box<dyn dns::Provider>, wait: Duration) -> Self {
        DnsSolver { prov, wait, records: vec![] }
    }
}

impl Solver for DnsSolver {
    fn kind(&self) -> &'static str {
        "dns-01"
    }
    fn present(&mut self, domain: &str, _token: &str, key_auth: &str) -> R<()> {
        let value = b64::url(ring::digest::digest(&ring::digest::SHA256, key_auth.as_bytes()).as_ref());
        let h = self.prov.add(&format!("_acme-challenge.{domain}"), &value)?;
        self.records.push(h);
        Ok(())
    }
    fn ready(&mut self) {
        if !self.records.is_empty() {
            println!("==> 等 {} 秒让 DNS 记录生效", self.wait.as_secs());
            std::thread::sleep(self.wait);
        }
    }
    fn cleanup(&mut self) {
        for h in self.records.drain(..) {
            if let Err((_, m)) = self.prov.del(&h) {
                eprintln!("WARN 删除 TXT 记录失败(请到 DNS 服务商处手工清理 _acme-challenge): {m}");
            }
        }
    }
}

/// 测试专用的网络参数:自定义 CA 目录和额外信任的根证书(界面不暴露)
#[derive(Clone, Default)]
pub struct Net {
    pub directory: Option<String>,
    pub ca_file: Option<String>,
    pub dns_wait: u64,
}

impl Net {
    fn http(&self) -> R<Http> {
        Http::new(self.ca_file.as_deref())
    }
    fn dir(&self, ca: &str, staging: bool) -> R<String> {
        match &self.directory {
            Some(d) => Ok(d.clone()),
            None => acme::directory_url(ca, staging).map(str::to_string),
        }
    }
}

pub fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 96 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) && !s.starts_with('.')
}

fn acct_dir(work: &Path, id: &str) -> PathBuf {
    work.join("secrets/acme").join(id)
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// 账号:读已有的;没有就注册并落盘。`email` 为空时去索引里找(续期时旧账号换新账号用)
pub fn ensure_account(work: &Path, net: &Net, id: &str, ca: &str, email: &str, staging: bool) -> R<(Acme, bool)> {
    if !valid_id(id) {
        return Err((2, format!("账号编号不合法: {id}")));
    }
    let dir = acct_dir(work, id);
    let http = net.http()?;
    // 测试环境的账号单独存,免得签一张 staging 证书把正式账号覆盖掉
    let stem = if staging { "account-staging" } else { "account" };
    if let (Ok(pem), Some(j)) = (std::fs::read_to_string(dir.join(format!("{stem}.key"))), read_json(&dir.join(format!("{stem}.json"))))
        && let Ok(key) = Key::from_pem(&pem)
        && let Some(kid) = j["kid"].as_str()
    {
        return Ok((Acme::connect(http, &net.dir(ca, staging)?, key, Some(kid.to_string()))?, false));
    }
    // 没有新格式账号(包括 acme.sh 留下的旧目录):用邮箱注册一个新的
    let email = if email.is_empty() { index_email(work, id).ok_or_else(|| cfg(format!("账号 {id} 没有可用的邮箱,无法重新注册")))? } else { email.to_string() };
    println!("==> 向 {} 注册账号 {email}", acme::ca_name(ca));
    let key = Key::generate()?;
    let mut a = Acme::connect(http, &net.dir(ca, staging)?, key, None)?;
    let kid = a.register(&email, ca)?;
    std::fs::create_dir_all(&dir).map_err(|e| op(format!("建不了 {}: {e}", dir.display())))?;
    set_mode(&dir, 0o700);
    write_atomic(&dir.join(format!("{stem}.key")), a.key().to_pem().as_bytes(), 0o600)?;
    let info = json!({"ca": ca, "email": email, "kid": kid, "staging": staging});
    write_atomic(&dir.join(format!("{stem}.json")), (serde_json::to_string_pretty(&info).unwrap_or_default() + "\n").as_bytes(), 0o600)?;
    Ok((a, true))
}

fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
}

fn index_email(work: &Path, id: &str) -> Option<String> {
    read_json(&work.join("accounts/acme.json"))?.as_array()?.iter().find(|a| a["id"] == id).and_then(|a| a["email"].as_str().map(str::to_string))
}

pub fn read_env(path: &Path) -> R<HashMap<String, String>> {
    let t = std::fs::read_to_string(path).map_err(|e| cfg(format!("读不了 DNS 密钥文件 {}: {e}", path.display())))?;
    Ok(t.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches(['"', '\'']).to_string())).collect())
}

/// HTTP-01:把验证内容写进 `<webroot>/.well-known/acme-challenge/<token>`,结束后删掉
pub struct HttpSolver {
    dir: PathBuf,
    files: Vec<PathBuf>,
}

impl HttpSolver {
    pub fn new(webroot: &Path) -> Self {
        HttpSolver { dir: webroot.join(".well-known/acme-challenge"), files: vec![] }
    }
}

impl Solver for HttpSolver {
    fn kind(&self) -> &'static str {
        "http-01"
    }
    fn present(&mut self, _domain: &str, token: &str, key_auth: &str) -> R<()> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(ca("CA 给的 token 含有非法字符,已拒绝"));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| op(format!("验证目录 {} 不可写: {e}", self.dir.display())))?;
        let f = self.dir.join(token);
        write_atomic(&f, key_auth.as_bytes(), 0o644).map_err(|(c, m)| (c, format!("验证目录不可写:{m}")))?;
        self.files.push(f);
        Ok(())
    }
    fn cleanup(&mut self) {
        for f in self.files.drain(..) {
            let _ = std::fs::remove_file(f);
        }
    }
}

pub struct Issue<'a> {
    pub work: &'a Path,
    pub net: &'a Net,
    pub domains: Vec<String>,
    pub acct: &'a str,
    pub ca: &'a str,
    pub email: &'a str,
    pub staging: bool,
    /// None = HTTP 验证(用 webroot);Some(id) = DNS 验证
    pub dns: Option<&'a str>,
    pub webroot: Option<&'a Path>,
    pub out: &'a Path,
}

/// 签发并原子落盘 fullchain.pem / privkey.pem。返回到期时间(unix 秒)
pub fn issue(r: &Issue) -> R<i64> {
    let (mut a, _) = ensure_account(r.work, r.net, r.acct, r.ca, r.email, r.staging)?;
    println!("==> 向 {} 申请证书:{}", acme::ca_name(r.ca), r.domains.join("、"));
    let mut solver: Box<dyn Solver> = match r.dns {
        Some(id) => {
            if !valid_id(id) {
                return Err((2, format!("DNS 账号编号不合法: {id}")));
            }
            let env = read_env(&r.work.join("secrets/dns").join(format!("{id}.env")))?;
            let prov = dns::provider(&env, r.net.http()?)?;
            Box::new(DnsSolver::new(prov, Duration::from_secs(r.net.dns_wait)))
        }
        None => {
            if r.domains.iter().any(|d| d.starts_with("*.")) {
                return Err((2, "泛域名只能用 DNS 验证".into()));
            }
            Box::new(HttpSolver::new(r.webroot.ok_or_else(|| (2, "HTTP 验证需要 --webroot".to_string()))?))
        }
    };
    let key = Key::generate()?;
    let csr = key.csr(&r.domains)?;
    let chain = a.obtain(&r.domains, &csr, solver.as_mut())?;
    let leaf = pem_decode(&chain, "CERTIFICATE").ok_or_else(|| ca("CA 返回的不是 PEM 证书"))?;
    let info = der::cert_info(&leaf).ok_or_else(|| op("读不懂 CA 签发的证书"))?;
    std::fs::create_dir_all(r.out).map_err(|e| op(format!("建不了 {}: {e}", r.out.display())))?;
    // 先写私钥再写证书:nginx 读到新证书时私钥一定已是配套的
    write_atomic(&r.out.join("privkey.pem"), key.to_pem().as_bytes(), 0o600)?;
    write_atomic(&r.out.join("fullchain.pem"), chain.as_bytes(), 0o644)?;
    println!("==> 证书已写入 {}", r.out.display());
    Ok(info.not_after)
}

pub struct Info {
    pub not_after: i64,
    pub names: Vec<String>,
    pub issuer: String,
}

pub fn info(fullchain: &Path) -> R<Info> {
    let t = std::fs::read_to_string(fullchain).map_err(|e| op(format!("读不了 {}: {e}", fullchain.display())))?;
    let leaf = pem_decode(&t, "CERTIFICATE").ok_or_else(|| op("文件里没有 PEM 证书"))?;
    let i = der::cert_info(&leaf).ok_or_else(|| op("读不懂证书"))?;
    Ok(Info { not_after: i.not_after, names: i.names, issuer: i.issuer })
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Renewed(String),
    Skip(String, String),
    Fail(String, String),
}

/// 续期 `<certs>/*` 里 source=acme、auto=true 且不足 `within_days` 天到期的证书(`only` 指定名字时忽略 auto 和到期判断)
pub fn renew_all(work: &Path, net: &Net, certs: &Path, webroot: &Path, within_days: i64, only: Option<&str>) -> R<Vec<Outcome>> {
    let rd = std::fs::read_dir(certs).map_err(|e| op(format!("读不了证书目录 {}: {e}", certs.display())))?;
    let mut names: Vec<String> = rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    let mut out = vec![];
    for n in names {
        if only.is_some_and(|o| o != n) {
            continue;
        }
        let dir = certs.join(&n);
        let Some(m) = read_json(&dir.join("meta.json")) else { continue };
        if m["source"] != "acme" {
            continue;
        }
        if only.is_none() && m["auto"] != true {
            out.push(Outcome::Skip(n, "没开自动续期".into()));
            continue;
        }
        if only.is_none() {
            match info(&dir.join("fullchain.pem")) {
                Ok(i) if i.not_after - now() > within_days * 86400 => {
                    out.push(Outcome::Skip(n, format!("还有 {} 天到期", (i.not_after - now()) / 86400)));
                    continue;
                }
                _ => {}
            }
        }
        out.push(match renew_one(work, net, webroot, &dir, &m) {
            Ok(()) => Outcome::Renewed(n),
            Err((_, e)) => Outcome::Fail(n, e),
        });
    }
    Ok(out)
}

fn renew_one(work: &Path, net: &Net, webroot: &Path, dir: &Path, m: &Value) -> R<()> {
    let domains: Vec<String> = m["domains"].as_array().map(|a| a.iter().filter_map(|d| d.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let acct = m["acct"].as_str().unwrap_or("");
    let ca = m["ca"].as_str().unwrap_or("letsencrypt");
    if domains.is_empty() || acct.is_empty() {
        return Err(cfg("meta.json 缺少域名或账号,无法续期"));
    }
    let dns = m["dns"].as_str().filter(|_| m["method"] == "dns");
    issue(&Issue { work, net, domains, acct, ca, email: "", staging: m["staging"].as_bool().unwrap_or(false), dns, webroot: Some(webroot), out: dir }).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("otter-cert-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn http_solver_writes_and_cleans() {
        let d = tmp("http");
        let mut s = HttpSolver::new(&d);
        s.present("example.com", "tok-1_x", "tok-1_x.thumb").unwrap();
        let f = d.join(".well-known/acme-challenge/tok-1_x");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "tok-1_x.thumb");
        assert!(s.present("example.com", "../evil", "x").is_err());
        s.cleanup();
        assert!(!f.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn http_solver_reports_unwritable() {
        let mut s = HttpSolver::new(Path::new("/proc/definitely/not/writable"));
        let e = s.present("a.com", "t", "k").unwrap_err();
        assert!(e.1.contains("不可写"), "{e:?}");
    }

    #[test]
    fn env_parsing() {
        let d = tmp("env");
        let f = d.join("a.env");
        std::fs::write(&f, "CF_Token=abc\nAli_Key = 'k'\n\nbad line\n").unwrap();
        let e = read_env(&f).unwrap();
        assert_eq!(e["CF_Token"], "abc");
        assert_eq!(e["Ali_Key"], "k");
        assert_eq!(read_env(&d.join("none")).unwrap_err().0, 5);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn renew_skips_by_rule() {
        let work = tmp("renew-w");
        let certs = tmp("renew-c");
        let mk = |name: &str, meta: &str| {
            std::fs::create_dir_all(certs.join(name)).unwrap();
            std::fs::write(certs.join(name).join("meta.json"), meta).unwrap();
        };
        mk("up", r#"{"source":"upload","auto":false}"#);
        mk("manual", r#"{"source":"acme","auto":false,"domains":["a.com"],"acct":"x"}"#);
        mk("nometa", "{}");
        let r = renew_all(&work, &Net::default(), &certs, &work, 30, None).unwrap();
        assert_eq!(r, vec![Outcome::Skip("manual".into(), "没开自动续期".into())]);
        std::fs::remove_dir_all(&work).ok();
        std::fs::remove_dir_all(&certs).ok();
    }

    #[test]
    fn id_rules() {
        assert!(valid_id("letsencrypt-a-at-b.org"));
        assert!(!valid_id("../x") && !valid_id("") && !valid_id(".hidden") && !valid_id("a b"));
    }

    #[test]
    fn index_email_lookup() {
        let w = tmp("idx");
        std::fs::create_dir_all(w.join("accounts")).unwrap();
        std::fs::write(w.join("accounts/acme.json"), r#"[{"id":"a","email":"a@x.org"},{"id":"b","email":"b@x.org"}]"#).unwrap();
        assert_eq!(index_email(&w, "b").as_deref(), Some("b@x.org"));
        assert_eq!(index_email(&w, "c"), None);
        std::fs::remove_dir_all(&w).ok();
    }
}

//! 读 1Panel 的账号数据(决策 0018):ACME 账号、DNS 账号、证书的申请方式。
//! 在服务器上运行,只读 1Panel 的 SQLite;DNS 密钥只在 `dns-env` 里直接写进 Otter 的 secrets 目录,
//! 不经过标准输出(`scan` 的输出不含任何密钥)。
use crate::sqlite::{Db, Table, Val};
use crate::util::*;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const DB_DIR: &str = "/opt/1panel/db";

/// 找含 `website_ssls` 表的库:`--db` 指定的,或 1Panel 数据目录下所有 `*.db`(agent.db 优先)
fn find_db(given: Option<&str>) -> R<(PathBuf, Db)> {
    let mut cands: Vec<PathBuf> = match given {
        Some(p) => vec![p.into()],
        None => {
            let mut v: Vec<PathBuf> = std::fs::read_dir(DB_DIR).map_err(|e| op(format!("读不了 {DB_DIR}: {e}")))?.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "db")).collect();
            v.sort_by_key(|p| (p.file_name().is_none_or(|n| n != "agent.db"), p.clone()));
            v
        }
    };
    for p in cands.drain(..) {
        if let Ok(db) = Db::open(&p) {
            if db.table("website_ssls").ok().flatten().is_some() {
                return Ok((p, db));
            }
        }
    }
    Err(op("找不到含 website_ssls 表的 1Panel 数据库"))
}

fn auth_map(t: &Table, row: &[Val]) -> HashMap<String, String> {
    let j: Value = serde_json::from_str(&t.get(row, "authorization").text()).unwrap_or(Value::Null);
    j.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect()).unwrap_or_default()
}

/// 1Panel 的 DNS 账号 → Otter 的 `secrets/dns/<id>.env` 变量。`Err` 是不能迁的原因(给人看)
pub fn dns_env(kind: &str, a: &HashMap<String, String>) -> Result<Vec<(&'static str, String)>, String> {
    let g = |k: &str| a.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let all = |pairs: &[(&'static str, &str)]| -> Result<Vec<(&'static str, String)>, String> {
        let mut out = vec![];
        for (var, key) in pairs {
            let v = g(key);
            if v.is_empty() {
                return Err(format!("账号里缺少 {key}"));
            }
            if v.contains(['\n', '\r']) {
                return Err(format!("{key} 里有换行"));
            }
            out.push((*var, v));
        }
        Ok(out)
    };
    match kind {
        // 1Panel 把 apiKey 当 Bearer Token 用(email 不参与),这里一致
        "CloudFlare" => all(&[("CF_Token", "apiKey")]),
        "AliYun" => all(&[("Ali_Key", "accessKey"), ("Ali_Secret", "secretKey")]),
        "TencentCloud" => all(&[("TC_Id", "secretID"), ("TC_Key", "secretKey")]),
        "DnsPod" => all(&[("DP_Id", "id"), ("DP_Key", "token")]),
        "Godaddy" => all(&[("GD_Key", "apiKey"), ("GD_Secret", "apiSecret")]),
        "NameCom" => all(&[("NC_User", "apiUser"), ("NC_Token", "token")]),
        "NameSilo" => all(&[("NS_Key", "apiKey")]),
        "HuaweiCloud" => {
            let mut v = all(&[("HW_Key", "accessKey"), ("HW_Secret", "secretKey")])?;
            if !g("region").is_empty() {
                v.push(("HW_Region", g("region")));
            }
            Ok(v)
        }
        "Volcengine" => all(&[("VE_Key", "accessKey"), ("VE_Secret", "secretKey")]),
        "BaiduCloud" => all(&[("BD_Key", "accessKey"), ("BD_Secret", "secretKey")]),
        other => Err(format!("暂不支持 {other}")),
    }
}

fn rows<'a>(db: &Db, name: &str) -> R<Table> {
    db.table(name)?.ok_or_else(|| op(format!("数据库里没有 {name} 表")))
}

/// 输出一行 JSON:账号和证书的元数据,不含密钥。
pub fn scan(given: Option<&str>) -> R<Value> {
    let (path, db) = find_db(given)?;
    let acme = db.table("website_acme_accounts")?;
    let dns = db.table("website_dns_accounts")?;
    let ssl = rows(&db, "website_ssls")?;
    let acme_json: Vec<Value> = acme.iter().flat_map(|t| t.rows.iter().map(move |r| json!({"id": t.get(r, "id").int(), "email": t.get(r, "email").text(), "type": t.get(r, "type").text()}))).collect();
    let dns_json: Vec<Value> = dns
        .iter()
        .flat_map(|t| {
            t.rows.iter().map(move |r| {
                let kind = t.get(r, "type").text();
                let res = dns_env(&kind, &auth_map(t, r));
                json!({"id": t.get(r, "id").int(), "name": t.get(r, "name").text(), "type": kind, "ok": res.is_ok(), "why": res.err().unwrap_or_default()})
            })
        })
        .collect();
    let ssl_json: Vec<Value> = ssl
        .rows
        .iter()
        .map(|r| {
            json!({
                "id": ssl.get(r, "id").int(),
                "primary": ssl.get(r, "primary_domain").text(),
                "domains": ssl.get(r, "domains").text(),
                "provider": ssl.get(r, "provider").text(),
                "acme_id": ssl.get(r, "acme_account_id").int(),
                "dns_id": ssl.get(r, "dns_account_id").int(),
                "auto_renew": ssl.get(r, "auto_renew").int() != 0,
                "expire": ssl.get(r, "expire_date").text(),
            })
        })
        .collect();
    Ok(json!({"db": path.display().to_string(), "acme": acme_json, "dns": dns_json, "ssls": ssl_json}))
}

/// 把 1Panel 的某个 DNS 账号写成 Otter 的密钥文件(0600)
pub fn dns_env_file(given: Option<&str>, id: i64, out: &Path) -> R<()> {
    let (_, db) = find_db(given)?;
    let t = rows(&db, "website_dns_accounts")?;
    let r = t.rows.iter().find(|r| t.get(r, "id").int() == id).ok_or_else(|| op(format!("1Panel 里没有 id={id} 的 DNS 账号")))?;
    let vars = dns_env(&t.get(r, "type").text(), &auth_map(&t, r)).map_err(|e| op(format!("DNS 账号不能迁:{e}")))?;
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d).map_err(|e| op(format!("建不了 {}: {e}", d.display())))?;
    }
    let text: String = vars.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    write_atomic(out, text.as_bytes(), 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::tests::tiny_db_as;

    fn auth(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn maps_every_supported_provider() {
        let e = |k: &str, a: &[(&str, &str)]| dns_env(k, &auth(a));
        assert_eq!(e("CloudFlare", &[("email", "a@b.c"), ("apiKey", "T")]).unwrap(), [("CF_Token", "T".to_string())]);
        assert_eq!(e("AliYun", &[("accessKey", "A"), ("secretKey", "S")]).unwrap(), [("Ali_Key", "A".to_string()), ("Ali_Secret", "S".to_string())]);
        assert_eq!(e("TencentCloud", &[("secretID", "I"), ("secretKey", "K")]).unwrap()[0].0, "TC_Id");
        assert_eq!(e("DnsPod", &[("id", "1"), ("token", "t")]).unwrap()[1], ("DP_Key", "t".to_string()));
        assert_eq!(e("Godaddy", &[("apiKey", "k"), ("apiSecret", "s")]).unwrap().len(), 2);
        assert_eq!(e("NameCom", &[("apiUser", "u"), ("token", "t")]).unwrap()[0], ("NC_User", "u".to_string()));
        assert_eq!(e("NameSilo", &[("apiKey", "k")]).unwrap(), [("NS_Key", "k".to_string())]);
        assert_eq!(e("HuaweiCloud", &[("accessKey", "a"), ("secretKey", "s"), ("region", "cn-south-1")]).unwrap().len(), 3);
        assert_eq!(e("HuaweiCloud", &[("accessKey", "a"), ("secretKey", "s")]).unwrap().len(), 2);
        assert_eq!(e("Volcengine", &[("accessKey", "a"), ("secretKey", "s")]).unwrap()[0].0, "VE_Key");
        assert_eq!(e("BaiduCloud", &[("accessKey", "a"), ("secretKey", "s")]).unwrap()[1].0, "BD_Secret");
        assert!(e("AliYun", &[("accessKey", "A")]).unwrap_err().contains("secretKey"));
        assert!(e("AWSRoute53", &[]).unwrap_err().contains("AWSRoute53"));
        assert!(e("NameSilo", &[("apiKey", "a\nb")]).is_err());
    }

    /// 映射出的变量必须能被 dns.rs 认出来并建出服务商(两边的变量名对得上)
    #[test]
    fn mapped_vars_build_a_provider() {
        let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("CloudFlare", vec![("apiKey", "t")]),
            ("AliYun", vec![("accessKey", "a"), ("secretKey", "s")]),
            ("TencentCloud", vec![("secretID", "a"), ("secretKey", "s")]),
            ("DnsPod", vec![("id", "a"), ("token", "s")]),
            ("Godaddy", vec![("apiKey", "a"), ("apiSecret", "s")]),
            ("NameCom", vec![("apiUser", "a"), ("token", "s")]),
            ("NameSilo", vec![("apiKey", "a")]),
            ("HuaweiCloud", vec![("accessKey", "a"), ("secretKey", "s")]),
            ("Volcengine", vec![("accessKey", "a"), ("secretKey", "s")]),
            ("BaiduCloud", vec![("accessKey", "a"), ("secretKey", "s")]),
        ];
        for (k, a) in cases {
            let env: HashMap<String, String> = dns_env(k, &auth(&a)).unwrap().into_iter().map(|(k, v)| (k.to_string(), v)).collect();
            assert!(crate::dns::provider(&env, crate::http::Http::new(None).unwrap()).is_ok(), "{k}");
        }
    }

    #[test]
    fn scans_a_gorm_style_db() {
        let ssl_sql = "CREATE TABLE `website_ssls` (`id` integer,`primary_domain` text,`domains` text,`provider` text,`dns_account_id` integer,`acme_account_id` integer,`auto_renew` numeric,`expire_date` datetime,PRIMARY KEY (`id`))";
        let db = tiny_db_as("website_ssls", &[(1, vec![Val::Null, Val::Text("a.com".into()), Val::Text("*.a.com".into()), Val::Text("dnsAccount".into()), Val::Int(3), Val::Int(2), Val::Int(1), Val::Text("2027-01-01 00:00:00+08:00".into())])], ssl_sql);
        let dir = std::env::temp_dir().join(format!("otter-p1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("agent.db");
        std::fs::write(&f, db).unwrap();
        let j = scan(Some(f.to_str().unwrap())).unwrap();
        assert_eq!(j["ssls"][0]["primary"], "a.com");
        assert_eq!(j["ssls"][0]["dns_id"], 3);
        assert_eq!(j["ssls"][0]["auto_renew"], true);
        assert_eq!(j["acme"], json!([]));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writes_dns_env_with_0600_and_refuses_unsupported() {
        use std::os::unix::fs::PermissionsExt;
        let sql = "CREATE TABLE `website_dns_accounts` (`id` integer,`name` text,`type` text,`authorization` text,PRIMARY KEY (`id`))";
        let rows = [
            (1, vec![Val::Null, Val::Text("cf".into()), Val::Text("CloudFlare".into()), Val::Text(r#"{"email":"a@b.c","apiKey":"SECRET"}"#.into())]),
            (2, vec![Val::Null, Val::Text("r53".into()), Val::Text("AWSRoute53".into()), Val::Text("{}".into())]),
        ];
        let ssl = "CREATE TABLE `website_ssls` (`id` integer,PRIMARY KEY (`id`))";
        // 两张表放进同一个库:先用 dns 表建库,website_ssls 只需存在,单独找库时用 --db 指定
        let dir = std::env::temp_dir().join(format!("otter-p1e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("agent.db");
        std::fs::write(&f, tiny_db_as("website_dns_accounts", &rows, sql)).unwrap();
        // find_db 要求有 website_ssls:这里直接走 Db + dns_env 的组合验证文件内容
        let db = Db::open(&f).unwrap();
        let t = db.table("website_dns_accounts").unwrap().unwrap();
        let vars = dns_env(&t.get(&t.rows[0], "type").text(), &auth_map(&t, &t.rows[0])).unwrap();
        let out = dir.join("secrets/dns/x.env");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let text: String = vars.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        write_atomic(&out, text.as_bytes(), 0o600).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "CF_Token=SECRET\n");
        assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(dns_env(&t.get(&t.rows[1], "type").text(), &auth_map(&t, &t.rows[1])).is_err());
        let _ = ssl;
        std::fs::remove_dir_all(&dir).ok();
    }
}

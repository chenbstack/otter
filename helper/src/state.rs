//! `state read` / `state write`:按白名单一次读(写)服务器上 `/opt/otter/` 下的配置(决策 0019)。
//!
//! 安全边界:参数只认白名单种类名(不接受路径);不读 `secrets/` 的内容,只报存在与否;
//! 不跟随符号链接(逐级 lstat,打开后核对 inode);单文件、总输出有大小上限;
//! 写入只限白名单里的非秘密文件,写前在 `.lock` 上加锁并核对哈希(乐观并发)。

use crate::util::{R, op, cfg};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const ROOT: &str = "/opt/otter";
pub const CRON: &str = "/etc/cron.d/otter-websites";
pub const DOCKER_CRON: &str = "/etc/cron.d/otter-docker-update";
/// 单个文件返回的文本上限
const FILE_CAP: usize = 30 * 1024;
/// 一次输出所有文本的总上限
const TOTAL_CAP: usize = 200 * 1024;
/// 算哈希时最多读多少(超过就当读不了)
const HASH_CAP: u64 = 4 * 1024 * 1024;
/// 写入内容上限
const WRITE_CAP: usize = 1024 * 1024;

pub struct Env {
    pub root: PathBuf,
    pub cron: PathBuf,
    pub docker_cron: PathBuf,
}

impl Env {
    pub fn real() -> Env {
        Env { root: ROOT.into(), cron: CRON.into(), docker_cron: DOCKER_CRON.into() }
    }
}

/// 和主程序 `srvdata::valid_name` 一致:`[a-z0-9._-]`,不以 `.`、`-` 开头,最长 64
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.starts_with(['.', '-']) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

const KINDS: &[&str] = &["layout", "websites.target", "websites.accounts", "websites.certs", "websites.conf", "websites.cron", "firewall", "databases.dests", "databases.backups", "secrets.storage", "docker.update", "docker.cron"];

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 从 `base` 往下逐级核对 `rel` 的每一级都不是符号链接,返回完整路径
fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut p = base.to_path_buf();
    for c in rel.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            return Err("路径不合法".into());
        }
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return Err("是符号链接".into()),
            Ok(_) => {}
            Err(_) => break, // 不存在:后面交给打开时报
        }
    }
    Ok(p)
}

fn errname(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "EACCES".into(),
        std::io::ErrorKind::NotFound => "ENOENT".into(),
        _ => e.to_string(),
    }
}

/// 打开普通文件(不跟随链接,核对 inode),读到最多 HASH_CAP 字节
fn read_regular(path: &Path) -> Result<Option<(Vec<u8>, std::fs::Metadata)>, String> {
    let lm = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(errname(&e)),
    };
    if lm.file_type().is_symlink() {
        return Err("是符号链接".into());
    }
    if !lm.is_file() {
        return Err("不是普通文件".into());
    }
    let f = std::fs::File::open(path).map_err(|e| errname(&e))?;
    let m = f.metadata().map_err(|e| errname(&e))?;
    if m.ino() != lm.ino() || m.dev() != lm.dev() {
        return Err("文件在读取时被替换".into());
    }
    if m.len() > HASH_CAP {
        return Err("文件太大".into());
    }
    let mut buf = vec![];
    f.take(HASH_CAP + 1).read_to_end(&mut buf).map_err(|e| errname(&e))?;
    Ok(Some((buf, m)))
}

struct Budget(usize);

fn file_json(base: &Path, rel: &str, budget: &mut Budget) -> Result<Option<Value>, String> {
    let p = safe_join(base, rel)?;
    let Some((data, m)) = read_regular(&p)? else { return Ok(None) };
    let mut text = String::from_utf8_lossy(&data).into_owned();
    let cap = FILE_CAP.min(budget.0);
    let truncated = text.len() > cap;
    if truncated {
        let mut n = cap;
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        text.truncate(n);
    }
    budget.0 -= text.len();
    let rel_out = rel.to_string();
    Ok(Some(json!({"path":rel_out,"sha256":hex(&Sha256::digest(&data)),"size":data.len(),"mtime":m.mtime(),"text":text,"truncated":truncated})))
}

/// 目录下的条目名(排序;不存在返回空;链接跳过)
fn list_dir(base: &Path, rel: &str) -> Result<Vec<String>, String> {
    let p = safe_join(base, rel)?;
    let rd = match std::fs::read_dir(&p) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(errname(&e)),
    };
    let mut v: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| !t.is_symlink()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    Ok(v)
}

fn exists_json(base: &Path, rel: &str) -> Value {
    let ok = safe_join(base, rel).ok().map(|p| std::fs::symlink_metadata(p).map(|m| !m.file_type().is_symlink()).unwrap_or(false)).unwrap_or(false);
    json!({"path":rel,"exists":ok})
}

fn read_kind(env: &Env, spec: &str, budget: &mut Budget) -> Value {
    let (kind, arg) = match spec.split_once(':') {
        Some((k, a)) => (k, Some(a)),
        None => (spec, None),
    };
    if !KINDS.contains(&kind) {
        return json!({"err":"unknown kind"});
    }
    if matches!(kind, "databases.dests" | "databases.backups") != arg.is_some() {
        return json!({"err": if arg.is_some() { "kind takes no argument".to_string() } else { format!("需要参数 {kind}:<实例>") }});
    }
    if kind == "databases.backups" {
        return backups(env, arg.unwrap_or(""));
    }
    let b = env.root.as_path();
    let mut files: Vec<Value> = vec![];
    let mut secrets: Vec<Value> = vec![];
    let mut certs: Vec<Value> = vec![];
    let mut err: Option<String> = None;
    let mut add = |rel: &str, budget: &mut Budget, files: &mut Vec<Value>, err: &mut Option<String>| match file_json(b, rel, budget) {
        Ok(Some(v)) => files.push(v),
        Ok(None) => {}
        Err(e) => {
            err.get_or_insert(format!("{rel}: {e}"));
        }
    };
    match kind {
        "layout" => add("otter.json", budget, &mut files, &mut err),
        "websites.target" => add("websites/target.env", budget, &mut files, &mut err),
        "websites.accounts" => {
            add("websites/accounts/acme.json", budget, &mut files, &mut err);
            add("websites/accounts/dns.json", budget, &mut files, &mut err);
            match list_dir(b, "websites/secrets/acme") {
                Ok(v) => secrets.extend(v.iter().filter(|n| valid_name(n)).map(|n| exists_json(b, &format!("websites/secrets/acme/{n}")))),
                Err(e) => err = Some(e),
            }
            match list_dir(b, "websites/secrets/dns") {
                Ok(v) => secrets.extend(v.iter().filter(|n| n.ends_with(".env") && valid_name(n)).map(|n| exists_json(b, &format!("websites/secrets/dns/{n}")))),
                Err(e) => err = Some(e),
            }
        }
        "websites.certs" => match list_dir(b, "websites/certs") {
            Ok(names) => {
                for n in names.iter().filter(|n| valid_name(n)) {
                    add(&format!("websites/certs/{n}/meta.json"), budget, &mut files, &mut err);
                    let full = format!("websites/certs/{n}/fullchain.pem");
                    let mut c = json!({"name":n,"has_key":exists_json(b, &format!("websites/certs/{n}/privkey.pem"))["exists"]});
                    match safe_join(b, &full).map_err(|e| e.to_string()).and_then(|p| read_regular(&p)) {
                        Ok(Some((data, _))) => match crate::keys::pem_decode(&String::from_utf8_lossy(&data), "CERTIFICATE").and_then(|d| crate::der::cert_info(&d)) {
                            Some(i) => {
                                c["not_after"] = json!(i.not_after);
                                c["san"] = json!(i.names);
                                c["issuer"] = json!(i.issuer);
                            }
                            None => c["err"] = json!("读不懂证书"),
                        },
                        Ok(None) => c["err"] = json!("ENOENT"),
                        Err(e) => c["err"] = json!(e),
                    }
                    certs.push(c);
                }
            }
            Err(e) => err = Some(e),
        },
        "websites.conf" => {
            add("websites/conf/nginx.conf", budget, &mut files, &mut err);
            match list_dir(b, "websites/conf/conf.d") {
                Ok(v) => {
                    for n in v.iter().filter(|n| conf_name(n)) {
                        add(&format!("websites/conf/conf.d/{n}"), budget, &mut files, &mut err);
                    }
                }
                Err(e) => err = Some(e),
            }
        }
        "websites.cron" => match read_regular(&env.cron) {
            Ok(Some((data, m))) => {
                let mut text = String::from_utf8_lossy(&data).into_owned();
                text.truncate({
                    let mut n = FILE_CAP.min(text.len());
                    while !text.is_char_boundary(n) {
                        n -= 1;
                    }
                    n
                });
                budget.0 = budget.0.saturating_sub(text.len());
                files.push(json!({"path":"/etc/cron.d/otter-websites","sha256":hex(&Sha256::digest(&data)),"size":data.len(),"mtime":m.mtime(),"text":text,"truncated":data.len()>FILE_CAP}));
            }
            Ok(None) => {}
            Err(e) => err = Some(e),
        },
        "firewall" => {
            match list_dir(b, "firewall") {
                Ok(v) => {
                    for n in v.iter().filter(|n| fw_name(n)) {
                        add(&format!("firewall/{n}"), budget, &mut files, &mut err);
                    }
                }
                Err(e) => err = Some(e),
            }
        }
        "databases.dests" => {
            let inst = arg.unwrap_or("");
            if !valid_inst(inst) {
                return json!({"err":"实例名不合法"});
            }
            let dir = format!("databases/backups/{inst}");
            match list_dir(b, &dir) {
                Ok(v) => {
                    for n in v.iter().filter(|n| dest_name(n)) {
                        add(&format!("{dir}/{n}"), budget, &mut files, &mut err);
                    }
                }
                Err(e) => err = Some(e),
            }
        }
        "secrets.storage" => match list_dir(b, "secrets") {
            Ok(v) => secrets.extend(v.iter().filter(|n| n.starts_with("storage-") && n.ends_with(".env") && valid_name(n)).map(|n| exists_json(b, &format!("secrets/{n}")))),
            Err(e) => err = Some(e),
        },
        "docker.update" => add("docker/update.json", budget, &mut files, &mut err),
        "docker.cron" => match read_regular(&env.docker_cron) {
            Ok(Some((data, m))) => {
                let mut text = String::from_utf8_lossy(&data).into_owned();
                text.truncate({
                    let mut n = FILE_CAP.min(text.len());
                    while !text.is_char_boundary(n) {
                        n -= 1;
                    }
                    n
                });
                budget.0 = budget.0.saturating_sub(text.len());
                files.push(json!({"path":DOCKER_CRON,"sha256":hex(&Sha256::digest(&data)),"size":data.len(),"mtime":m.mtime(),"text":text,"truncated":data.len()>FILE_CAP}));
            }
            Ok(None) => {}
            Err(e) => err = Some(e),
        },
        _ => unreachable!(),
    }
    let mut o = json!({"files":files});
    if !secrets.is_empty() {
        o["secrets"] = json!(secrets);
    }
    if kind == "websites.certs" {
        o["certs"] = json!(certs);
    }
    if let Some(e) = err {
        o["err"] = json!(e);
    }
    o
}

/// 一个数据库实例的备份目录清单(取代 App 里每个文件几次 stat/tail 的 shell 循环)。
/// 只列这个目录下的普通文件(不跟随链接),不读备份内容;`.dest-*` 归 `databases.dests`。
/// 条目 `k`:F 备份文件(size、mtime)、P 进行中的 `.part`(size)、E 失败记录 `.fail`(text 为最后一行)、
/// R 恢复状态 `.restore-<库>`、U 上传状态 `.upload-<文件>`(text 为第一行)
fn backups(env: &Env, inst: &str) -> Value {
    const MAX_ENTRIES: usize = 5000;
    if !valid_inst(inst) {
        return json!({"err":"实例名不合法"});
    }
    let dir = format!("databases/backups/{inst}");
    let names = match list_dir(&env.root, &dir) {
        Ok(v) => v,
        Err(e) => return json!({"err":e}),
    };
    let text_of = |n: &str, last: bool| -> String {
        let Ok(Some((data, _))) = read_regular(&env.root.join(&dir).join(n)) else { return String::new() };
        let t = String::from_utf8_lossy(&data);
        let line = if last { t.trim_end_matches('\n').rsplit('\n').next().unwrap_or("") } else { t.lines().next().unwrap_or("") };
        line.chars().take(200).map(|c| if c.is_control() { ' ' } else { c }).collect()
    };
    let mut entries = vec![];
    let mut truncated = false;
    for n in &names {
        if n.chars().any(|c| c.is_control()) {
            continue;
        }
        if entries.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        if let Some(r) = n.strip_prefix(".restore-") {
            entries.push(json!({"k":"R","n":r,"text":text_of(n, false)}));
        } else if let Some(r) = n.strip_prefix(".upload-") {
            entries.push(json!({"k":"U","n":r,"text":text_of(n, false)}));
        } else if n.starts_with('.') || n.ends_with(".err") || n.ends_with(".rc") {
            continue;
        } else {
            let Ok(m) = std::fs::symlink_metadata(env.root.join(&dir).join(n)) else { continue };
            if !m.is_file() {
                continue;
            }
            if n.ends_with(".part") {
                entries.push(json!({"k":"P","n":n,"size":m.len()}));
            } else if n.ends_with(".fail") {
                entries.push(json!({"k":"E","n":n,"text":text_of(n, true)}));
            } else {
                entries.push(json!({"k":"F","n":n,"size":m.len(),"mtime":m.mtime()}));
            }
        }
    }
    json!({"entries":entries,"truncated":truncated})
}

fn conf_name(n: &str) -> bool {
    (n.ends_with(".conf") || n.ends_with(".conf.off")) && valid_name(n)
}
fn fw_name(n: &str) -> bool {
    (n.ends_with(".conf") || n == "docker-backend") && valid_name(n)
}
/// 数据库容器名(可以有大写,和主程序 `dbinst::valid_container` 一致):字母数字开头,`[A-Za-z0-9._-]`,最长 128
fn valid_inst(s: &str) -> bool {
    s.len() <= 128 && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}
/// 备份目的地文件 `.dest-<库名>`:库名同样只允许 `[A-Za-z0-9._-]`
fn dest_name(n: &str) -> bool {
    n.strip_prefix(".dest-").is_some_and(|d| !d.is_empty() && d.len() <= 128 && d.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
}

/// `state read` 的输出(JSON 文本)
pub fn read(env: &Env, api: u32, kinds: &[&str]) -> String {
    let t0 = std::time::Instant::now();
    let mut budget = Budget(TOTAL_CAP);
    let mut items = serde_json::Map::new();
    for k in kinds {
        items.insert((*k).to_string(), read_kind(env, k, &mut budget));
    }
    json!({"api":api,"elapsed_us":t0.elapsed().as_micros() as u64,"items":items}).to_string()
}

/// 把 `<种类> <文件>` 解析成(完整路径, 新建时的权限)。文件名相对 `/opt/otter`(cron 用绝对路径)
fn writable(env: &Env, kind: &str, file: &str) -> Result<(PathBuf, u32), String> {
    let (k, arg) = match kind.split_once(':') {
        Some((k, a)) => (k, Some(a)),
        None => (kind, None),
    };
    let segs: Vec<&str> = file.split('/').collect();
    let ok = match (k, segs.as_slice()) {
        ("websites.target", ["websites", "target.env"]) => Some(0o640),
        ("websites.accounts", ["websites", "accounts", f]) if *f == "acme.json" || *f == "dns.json" => Some(0o640),
        ("websites.certs", ["websites", "certs", n, "meta.json"]) if valid_name(n) => Some(0o640),
        ("websites.conf", ["websites", "conf", "nginx.conf"]) => Some(0o640),
        ("websites.conf", ["websites", "conf", "conf.d", f]) if conf_name(f) => Some(0o640),
        ("firewall", ["firewall", f]) if fw_name(f) => Some(0o640),
        ("databases.dests", ["databases", "backups", i, f]) if valid_inst(i) && dest_name(f) && arg == Some(*i) => Some(0o600),
        ("docker.update", ["docker", "update.json"]) => Some(0o640),
        _ => None,
    };
    if let Some(m) = ok {
        return Ok((safe_join(&env.root, file)?, m));
    }
    if k == "websites.cron" && file == CRON {
        return Ok((env.cron.clone(), 0o644));
    }
    if k == "docker.cron" && file == DOCKER_CRON {
        return Ok((env.docker_cron.clone(), 0o644));
    }
    Err(format!("不允许写 {k} 的 {file}"))
}

/// `state hash`:白名单内某个文件现在的 sha256,不存在是 `none`。给 App 脚本的写前校验用(和 `state read` 的哈希同口径)。
/// 路径可以写成 `/opt/otter/...` 的绝对路径或相对 `/opt/otter` 的路径;只认 [`writable`] 允许写的那些文件
pub fn hash(env: &Env, file: &str) -> R<String> {
    let rel = file.strip_prefix(&format!("{}/", env.root.display())).unwrap_or(file);
    let segs: Vec<&str> = rel.split('/').collect();
    let kind = match segs.as_slice() {
        ["websites", "target.env"] => "websites.target".to_string(),
        ["websites", "accounts", _] => "websites.accounts".into(),
        ["websites", "certs", _, _] => "websites.certs".into(),
        ["websites", "conf", ..] => "websites.conf".into(),
        ["firewall", _] => "firewall".into(),
        ["databases", "backups", i, _] => format!("databases.dests:{i}"),
        ["docker", "update.json"] => "docker.update".into(),
        _ if file == env.cron.to_string_lossy() => "websites.cron".into(),
        _ if file == env.docker_cron.to_string_lossy() => "docker.cron".into(),
        _ => return Err((2, format!("不允许读 {file} 的哈希"))),
    };
    let key = if kind == "websites.cron" || kind == "docker.cron" { file } else { rel };
    let (path, _) = writable(env, &kind, key).map_err(|e| (2, e))?;
    match read_regular(&path).map_err(|e| op(format!("{file}: {e}")))? {
        Some((d, _)) => Ok(hex(&Sha256::digest(&d))),
        None => Ok("none".into()),
    }
}

/// `state write`:`expect` 是读到时的 sha256,或 `none`(要求文件还不存在)。成功返回新哈希
pub fn write(env: &Env, kind: &str, file: &str, expect: &str, data: &[u8]) -> R<String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if data.len() > WRITE_CAP {
        return Err((2, "内容太大".into()));
    }
    let (path, mode) = writable(env, kind, file).map_err(|e| (2, e))?;
    if expect != "none" && !(expect.len() == 64 && expect.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err((2, "--expect 要是 sha256 或 none".into()));
    }
    let lock = std::fs::OpenOptions::new().create(true).append(true).open(env.root.join(".lock")).map_err(|e| cfg(format!("打不开锁文件: {e}")))?;
    lock.lock().map_err(|e| op(format!("加锁失败: {e}")))?;
    let cur = read_regular(&path).map_err(|e| op(format!("{file}: {e}")))?;
    let cur_hash = cur.as_ref().map(|(d, _)| hex(&Sha256::digest(d)));
    let ok = match (&cur_hash, expect) {
        (None, "none") => true,
        (Some(h), e) => h == &e.to_ascii_lowercase(),
        _ => false,
    };
    if !ok {
        return Err((7, format!("{file} 已被修改,当前哈希 {}", cur_hash.as_deref().unwrap_or("none"))));
    }
    let mode = cur.as_ref().map(|(_, m)| m.mode() & 0o777).unwrap_or(mode);
    let dir = path.parent().ok_or_else(|| op("没有上级目录"))?;
    if !dir.is_dir() {
        return Err(op(format!("目录不存在: {}", dir.display())));
    }
    let tmp = dir.join(format!(".otter-tmp-{}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(op(format!("写不了 {file}: {e}")));
    }
    Ok(hex(&Sha256::digest(data)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn env() -> (Env, PathBuf) {
        let d = std::env::temp_dir().join(format!("otter-state-{}-{}", std::process::id(), crate::util::random_hex(4)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("websites/accounts")).unwrap();
        std::fs::create_dir_all(d.join("websites/secrets/dns")).unwrap();
        std::fs::create_dir_all(d.join("websites/secrets/acme/le1")).unwrap();
        std::fs::create_dir_all(d.join("websites/certs/a.com")).unwrap();
        std::fs::create_dir_all(d.join("websites/conf/conf.d")).unwrap();
        std::fs::create_dir_all(d.join("firewall")).unwrap();
        std::fs::create_dir_all(d.join("databases/backups/db1")).unwrap();
        std::fs::create_dir_all(d.join("secrets")).unwrap();
        std::fs::create_dir_all(d.join("docker")).unwrap();
        (Env { cron: d.join("cron-otter"), docker_cron: d.join("cron-docker-update"), root: d.clone() }, d)
    }

    fn items(s: &str) -> Value {
        serde_json::from_str::<Value>(s).unwrap()["items"].clone()
    }

    #[test]
    fn reads_files_with_hash() {
        let (e, d) = env();
        std::fs::write(d.join("websites/accounts/acme.json"), "[1]").unwrap();
        let v = items(&read(&e, 4, &["websites.accounts"]));
        let f = &v["websites.accounts"]["files"][0];
        assert_eq!(f["path"], "websites/accounts/acme.json");
        assert_eq!(f["text"], "[1]");
        assert_eq!(f["sha256"], hex(&Sha256::digest(b"[1]")));
        assert_eq!(v["websites.accounts"]["files"].as_array().unwrap().len(), 1, "不存在的文件不出现");
    }

    #[test]
    fn secrets_only_exist_never_content() {
        let (e, d) = env();
        std::fs::write(d.join("websites/secrets/dns/cf1.env"), "TOKEN=hunter2").unwrap();
        std::fs::write(d.join("secrets/storage-1.env"), "SECRET=hunter2").unwrap();
        let out = read(&e, 4, &["websites.accounts", "secrets.storage"]);
        assert!(!out.contains("hunter2"), "{out}");
        let v = items(&out);
        assert_eq!(v["websites.accounts"]["secrets"][1]["path"], "websites/secrets/dns/cf1.env");
        assert_eq!(v["secrets.storage"]["secrets"][0]["exists"], true);
    }

    #[test]
    fn rejects_unknown_kind_and_bad_names() {
        let (e, _) = env();
        let v = items(&read(&e, 4, &["../etc", "databases.dests:../x", "databases.dests", "layout:x", "websites.certs"]));
        assert!(v["../etc"]["err"].is_string());
        assert!(v["databases.dests:../x"]["err"].is_string());
        assert!(v["databases.dests"]["err"].is_string());
        assert!(v["layout:x"]["err"].is_string());
        assert!(v["websites.certs"]["err"].is_null());
    }

    #[test]
    fn symlinks_not_followed() {
        let (e, d) = env();
        std::fs::write(d.join("outside.txt"), "SECRET-OUT").unwrap();
        symlink(d.join("outside.txt"), d.join("websites/certs/a.com/meta.json")).unwrap();
        symlink(d.join("outside.txt"), d.join("websites/conf/nginx.conf")).unwrap();
        symlink(d.join("outside.txt"), d.join("websites/conf/conf.d/x.conf")).unwrap();
        std::fs::remove_dir_all(d.join("firewall")).unwrap();
        std::fs::create_dir_all(d.join("outdir")).unwrap();
        std::fs::write(d.join("outdir/a.conf"), "SECRET-DIR").unwrap();
        symlink(d.join("outdir"), d.join("firewall")).unwrap();
        let out = read(&e, 4, &["websites.certs", "websites.conf", "firewall"]);
        assert!(!out.contains("SECRET-OUT") && !out.contains("SECRET-DIR"), "{out}");
    }

    #[test]
    fn caps_size_and_flags_truncated() {
        let (e, d) = env();
        std::fs::write(d.join("otter.json"), "x".repeat(FILE_CAP + 500)).unwrap();
        let v = items(&read(&e, 4, &["layout"]));
        let f = &v["layout"]["files"][0];
        assert_eq!(f["text"].as_str().unwrap().len(), FILE_CAP);
        assert_eq!(f["truncated"], true);
        assert_eq!(f["size"], FILE_CAP + 500);
    }

    #[test]
    fn backups_listing() {
        let (e, root) = env();
        let d = root.join("databases/backups/db1");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("shop_20260101-101010.dump"), "x".repeat(10)).unwrap();
        std::fs::write(d.join("shop_20260102-101010.dump.part"), "xx").unwrap();
        std::fs::write(d.join("shop_20260103-101010.dump.fail"), "a\nlast\terr\n").unwrap();
        std::fs::write(d.join("shop_20260103-101010.dump.err"), "e").unwrap();
        std::fs::write(d.join(".restore-shop"), "running\nmore").unwrap();
        std::fs::write(d.join(".upload-shop_1.dump"), "s3:1:2\n").unwrap();
        std::fs::write(d.join(".dest-shop"), "none\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("shop_link.dump")).unwrap();
        let v = items(&read(&e, 5, &["databases.backups:db1"]));
        let en = v["databases.backups:db1"]["entries"].as_array().unwrap();
        let find = |k: &str| en.iter().find(|x| x["k"] == k).unwrap();
        assert_eq!(find("F")["n"], "shop_20260101-101010.dump");
        assert_eq!(find("F")["size"], 10);
        assert_eq!(find("P")["size"], 2);
        assert_eq!(find("E")["text"], "last err");
        assert_eq!(find("R")["n"], "shop");
        assert_eq!(find("R")["text"], "running");
        assert_eq!(find("U")["n"], "shop_1.dump");
        // 链接、.err、.dest-* 不列
        assert_eq!(en.len(), 5, "{en:?}");
        // 目录不存在是空;名字不合法报错;不带参数报错
        assert_eq!(items(&read(&e, 5, &["databases.backups:nope"]))["databases.backups:nope"]["entries"].as_array().unwrap().len(), 0);
        assert!(items(&read(&e, 5, &["databases.backups:../x"]))["databases.backups:../x"]["err"].is_string());
        assert!(items(&read(&e, 5, &["databases.backups"]))["databases.backups"]["err"].is_string());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn conf_and_firewall_and_dests_filters() {
        let (e, d) = env();
        let c = d.join("websites/conf/conf.d");
        for (n, t) in [("a.conf", "1"), ("b.conf.off", "2"), ("c.txt", "3"), ("D.conf", "4")] {
            std::fs::write(c.join(n), t).unwrap();
        }
        std::fs::write(d.join("firewall/nft.conf"), "n").unwrap();
        std::fs::write(d.join("firewall/docker-backend"), "nft").unwrap();
        std::fs::write(d.join("firewall/other"), "o").unwrap();
        std::fs::write(d.join("databases/backups/db1/.dest-s3"), "d").unwrap();
        std::fs::write(d.join("databases/backups/db1/dump.sql"), "SQL").unwrap();
        std::fs::create_dir_all(d.join("databases/backups/MyDB-1")).unwrap();
        std::fs::write(d.join("databases/backups/MyDB-1/.dest-App_Db"), "3").unwrap();
        assert_eq!(items(&read(&e, 4, &["databases.dests:MyDB-1"]))["databases.dests:MyDB-1"]["files"][0]["text"], "3");
        assert!(items(&read(&e, 4, &["databases.dests:../x"]))["databases.dests:../x"]["err"].is_string());
        let out = read(&e, 4, &["websites.conf", "firewall", "databases.dests:db1"]);
        let v = items(&out);
        assert_eq!(v["websites.conf"]["files"].as_array().unwrap().len(), 2);
        assert_eq!(v["firewall"]["files"].as_array().unwrap().len(), 2);
        assert_eq!(v["databases.dests:db1"]["files"].as_array().unwrap().len(), 1);
        assert!(!out.contains("SQL"));
    }

    #[test]
    fn hash_whitelist_and_values() {
        let (e, d) = env();
        let p = d.join("websites/conf/conf.d/a.conf");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "one").unwrap();
        let want = hex(&Sha256::digest(b"one"));
        assert_eq!(hash(&e, "websites/conf/conf.d/a.conf").unwrap(), want);
        assert_eq!(hash(&e, &format!("{}/websites/conf/conf.d/a.conf", d.display())).unwrap(), want);
        assert_eq!(hash(&e, "websites/conf/conf.d/none.conf").unwrap(), "none");
        // 白名单外、秘密文件、路径穿越都拒绝
        for bad in ["websites/secrets/dns/cf.env", "/etc/passwd", "websites/conf/conf.d/../../secrets/x", "websites/conf/conf.d/evil.sh", "secrets/storage-1.env"] {
            assert_eq!(hash(&e, bad).unwrap_err().0, 2, "{bad}");
        }
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn write_expect_conflict() {
        let (e, d) = env();
        let p = d.join("websites/conf/conf.d/a.conf");
        // 新建
        let h1 = write(&e, "websites.conf", "websites/conf/conf.d/a.conf", "none", b"one").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one");
        // 再次 none 冲突
        assert_eq!(write(&e, "websites.conf", "websites/conf/conf.d/a.conf", "none", b"x").unwrap_err().0, 7);
        // 错哈希冲突,文件不变
        let bad = "0".repeat(64);
        let err = write(&e, "websites.conf", "websites/conf/conf.d/a.conf", &bad, b"x").unwrap_err();
        assert_eq!(err.0, 7);
        assert!(err.1.contains(&h1));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one");
        // 正确哈希成功
        let h2 = write(&e, "websites.conf", "websites/conf/conf.d/a.conf", &h1, b"two").unwrap();
        assert_eq!(h2, hex(&Sha256::digest(b"two")));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");
        // 不留临时文件
        assert!(std::fs::read_dir(d.join("websites/conf/conf.d")).unwrap().all(|f| !f.unwrap().file_name().to_string_lossy().starts_with(".otter-tmp")));
    }

    #[test]
    fn write_whitelist_only() {
        let (e, d) = env();
        for (k, f) in [
            ("websites.accounts", "websites/secrets/dns/cf.env"),
            ("websites.certs", "websites/certs/a.com/privkey.pem"),
            ("websites.conf", "websites/conf/conf.d/../../secrets/x.conf"),
            ("layout", "/etc/passwd"),
            ("secrets.storage", "secrets/storage-1.env"),
            ("firewall", "firewall/evil"),
            ("databases.dests:db2", "databases/backups/db1/.dest-s3"),
            ("websites.cron", "/etc/passwd"),
        ] {
            assert_eq!(write(&e, k, f, "none", b"x").unwrap_err().0, 2, "{k} {f}");
        }
        assert!(!d.join("secrets/storage-1.env").exists());
    }

    #[test]
    fn write_refuses_symlink_target() {
        let (e, d) = env();
        std::fs::write(d.join("outside.txt"), "orig").unwrap();
        symlink(d.join("outside.txt"), d.join("websites/conf/nginx.conf")).unwrap();
        assert!(write(&e, "websites.conf", "websites/conf/nginx.conf", "none", b"x").is_err());
        assert_eq!(std::fs::read_to_string(d.join("outside.txt")).unwrap(), "orig");
    }

    #[test]
    fn write_keeps_existing_mode_and_new_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (e, d) = env();
        write(&e, "firewall", "firewall/a.conf", "none", b"1").unwrap();
        let m = std::fs::metadata(d.join("firewall/a.conf")).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o640);
        std::fs::set_permissions(d.join("firewall/a.conf"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let h = hex(&Sha256::digest(b"1"));
        write(&e, "firewall", "firewall/a.conf", &h, b"2").unwrap();
        assert_eq!(std::fs::metadata(d.join("firewall/a.conf")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn cron_read_write() {
        let (e, _) = env();
        write(&e, "websites.cron", "/etc/cron.d/otter-websites", "none", b"0 3 * * * root x\n").unwrap();
        let v = items(&read(&e, 4, &["websites.cron"]));
        assert_eq!(v["websites.cron"]["files"][0]["text"], "0 3 * * * root x\n");
    }
}

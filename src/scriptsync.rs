//! 把服务器上过时的定时任务脚本换成当前版本的纯逻辑:扫描脚本、解析、判定、替换脚本。
//! 只处理 `renew.sh`、`backup-*.sh`、`prune-*.sh`;只换脚本文件,`/etc/cron.d` 里的行一律不改。
//! 由 `helper_sync` 在 helper 同步之后调用;设计见 `docs/modules/crontasks.md`。
//!
//! 中断安全:每个脚本先写同目录临时文件,`sh -n` 通过后 `mv`,任何时刻断开都只会是旧版或新版;
//! 不存进度,下次连接按版本号接着换。

use crate::backupstore::Remote;
use crate::crontasks::{self, PRUNE_LAYOUT, PRUNE_MARK, UPDATE_LAYOUT, UPDATE_SH};
use crate::dbinst::{self, DbKind, SCHED_LAYOUT, SCHED_MARK};
use crate::srvdata;
use crate::sysops::quote;
use crate::web::{RENEW_LAYOUT, RENEW_SH, renew_sh};

/// 服务器上的一个任务脚本
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    pub path: String,
    /// 对应的 cron.d 文件和任务行;续期脚本没有(内容和任务行无关)
    pub cron_file: String,
    pub cron_line: String,
    pub sha: String,
    pub cron_sha: String,
    pub body: String,
}

#[derive(Debug, PartialEq)]
pub struct Update {
    pub found: Found,
    pub body: String,
    pub mode: &'static str,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub updates: Vec<Update>,
    /// 过时但这次不换的,带原因(写日志)
    pub skipped: Vec<String>,
}

/// 只读扫描(root):每个脚本输出 `@@F 脚本\tcron文件\t脚本哈希\tcron哈希`、`C 任务行`、正文(每行前加 `|`)
pub fn scan_script() -> String {
    format!(
        r#"h() {{ sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }}
one() {{ [ -f "$1" ] || return 0; printf '@@F %s\t%s\t%s\t%s\n' "$1" "$2" "$(h "$1")" "$([ -n "$2" ] && h "$2")"; [ -n "$3" ] && printf 'C %s\n' "$3"; sed 's/^/|/' "$1"; echo; }}
one {RENEW_SH} '' ''
one {UPDATE_SH} '' ''
for f in {backup}* {prune}*; do
  [ -f "$f" ] || continue
  case "${{f##*/}}" in *.*) continue;; esac
  l=$(grep -m1 -e '{SCHED_MARK}' -e '{PRUNE_MARK}' "$f") || continue
  p=$(printf '%s\n' "$l" | sed -n 's/.* root \(\/opt\/otter\/[^ ]*\.sh\) .*/\1/p')
  [ -n "$p" ] && one "$p" "$f" "$l"
done
true
"#,
        backup = dbinst::SCHED_CROND,
        prune = crontasks::PRUNE_CROND
    )
}

pub fn parse_scan(out: &str) -> Vec<Found> {
    let mut v: Vec<Found> = Vec::new();
    for l in out.lines() {
        if let Some(h) = l.strip_prefix("@@F ") {
            let mut f = h.split('\t').map(str::to_string);
            let mut next = || f.next().unwrap_or_default();
            v.push(Found { path: next(), cron_file: next(), sha: next(), cron_sha: next(), ..Default::default() });
        } else if let Some(cur) = v.last_mut() {
            if let Some(c) = l.strip_prefix("C ") {
                cur.cron_line = c.to_string();
            } else if let Some(b) = l.strip_prefix('|') {
                cur.body.push_str(b);
                cur.body.push('\n');
            }
        }
    }
    v
}

/// 脚本里写的版本号;没写的是第 1 版
fn layout_of(body: &str) -> u32 {
    body.lines()
        .find_map(|l| l.strip_prefix("# otter:script layout ").or_else(|| l.strip_prefix("# managed by otter (layout ")))
        .and_then(|r| r.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok())
        .unwrap_or(1)
}

fn token<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace().find_map(|t| t.strip_prefix(key))
}

/// 按任务行和旧脚本重新生成备份脚本;任何一项读不准都返回原因,不猜
fn rebuild_backup(f: &Found, helper_ok: bool) -> Result<String, String> {
    let at = f.cron_line.find("/opt/otter/").ok_or("任务行里没有脚本路径")?;
    let t = dbinst::parse_sched(&f.cron_line[at..]).ok_or("任务行解析不了")?;
    let dbs = token(&f.cron_line, "dbs=").ok_or("任务行里没有库名")?;
    if t.script != f.path || dbs != t.dbs.join(",") || token(&f.cron_line, "keep=") != Some(t.keep.to_string().as_str()) {
        return Err("任务行和脚本对不上".into());
    }
    if token(&f.cron_line, "store=") != t.store.map(|s| s.to_string()).as_deref() {
        return Err("任务行里的备份存储编号读不出".into());
    }
    // MySQL 和 MariaDB 的导出命令可能一样(生成的脚本也一样),有上传时靠旧路径里的类型目录区分
    let kinds: Vec<DbKind> = [DbKind::Postgres, DbKind::Mysql, DbKind::Mariadb].into_iter().filter(|k| f.body.contains(&dbinst::sq(k.dump_script()))).collect();
    let mut kind = *kinds.first().ok_or("认不出数据库类型")?;
    let remote = match (t.store, f.body.split_once("upload --store ")) {
        (None, None) => None,
        (Some(id), Some((_, rest))) => {
            if !helper_ok {
                return Err("otter-helper 不可用".into());
            }
            let base = rest
                .strip_prefix(&format!("{id} \"$D/$1\" "))
                .and_then(|r| r.split_once("/\"${1%_*}\""))
                .map(|(b, _)| b.trim_matches('\'').to_string())
                .filter(|b| b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/')))
                .ok_or("旧脚本里的上传路径读不出")?;
            kind = *kinds.iter().find(|k| base.ends_with(&format!("/database/{}/{}", k.remote_dir(), t.ctr))).ok_or("旧脚本里的上传路径和任务对不上")?;
            Some(Remote { id, base })
        }
        _ => return Err("任务行和脚本的备份存储对不上".into()),
    };
    let su = f.body.split_once("&& SUDO_USER=\"").and_then(|(_, r)| r.split_once('"')).map(|(u, _)| u).ok_or("读不出备份文件的属主")?;
    if !su.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '$')) {
        return Err("备份文件的属主名不认识".into());
    }
    Ok(kind.sched_script(&t.ctr, &t.id, &t.dbs, t.keep, remote.as_ref())?.replace("@@SU@@", su))
}

fn rebuild_prune(f: &Found) -> Result<String, String> {
    let at = f.cron_line.find("/opt/otter/").ok_or("任务行里没有脚本路径")?;
    let t = crontasks::parse_prune(&f.cron_line[at..]).ok_or("任务行解析不了")?;
    // 解析出来的选项再写回去要和原来一字不差,否则说明有这个版本不认识的内容
    if !f.cron_line.ends_with(&crontasks::prune_cmd(crontasks::BIN, &t.id, &t.opts)) || t.script != f.path {
        return Err("任务行里有认不出的选项".into());
    }
    crontasks::prune_script(&t.opts)
}

/// 哪些要换:只换版本比内嵌的低的(不降级)
pub fn plan(found: &[Found], helper_ok: bool) -> Plan {
    let mut p = Plan::default();
    for f in found {
        let name = f.path.rsplit('/').next().unwrap_or_default();
        let (latest, header, mode) = if f.path == RENEW_SH {
            (RENEW_LAYOUT, "# managed by otter", "755")
        } else if f.path == UPDATE_SH {
            (UPDATE_LAYOUT, "# Otter 定时更新容器", "700")
        } else if f.path.starts_with(&format!("{}/bin/backup-", srvdata::DB)) {
            (SCHED_LAYOUT, "# Otter 定时备份", "700")
        } else if f.path.starts_with(&format!("{}/prune-", crontasks::BIN)) {
            (PRUNE_LAYOUT, "# Otter 定时清理", "700")
        } else {
            continue;
        };
        if !f.body.contains(header) || layout_of(&f.body) >= latest {
            continue;
        }
        let body = match mode {
            "755" if !helper_ok => Err("otter-helper 不可用".to_string()),
            "755" => Ok(renew_sh()),
            _ if f.path == UPDATE_SH && !helper_ok => Err("otter-helper 不可用".to_string()),
            _ if f.path == UPDATE_SH => Ok(crontasks::update_script()),
            _ if name.starts_with("backup-") => rebuild_backup(f, helper_ok),
            _ => rebuild_prune(f),
        };
        match body {
            Ok(body) => p.updates.push(Update { found: Found { path: f.path.clone(), cron_file: f.cron_file.clone(), cron_line: f.cron_line.clone(), sha: f.sha.clone(), cron_sha: f.cron_sha.clone(), body: String::new() }, body, mode }),
            Err(e) => p.skipped.push(format!("{name} 保持原样:{e}")),
        }
    }
    p
}

/// 替换脚本:持锁,逐个核对旧脚本和任务文件还和扫描时一样(没被删、没被改),再原子替换
pub fn apply_script(updates: &[Update]) -> Option<String> {
    if updates.is_empty() {
        return None;
    }
    let mut s = format!("{}\nh() {{ sha256sum \"$1\" 2>/dev/null | cut -d' ' -f1; }}\n", srvdata::lock_or_fail());
    for u in updates {
        let f = &u.found;
        let path = quote(&f.path);
        let tmp = quote(&format!("{}.tmp", f.path));
        let mut same = format!("[ \"$(h {path})\" = {} ]", quote(&f.sha));
        if !f.cron_file.is_empty() {
            same += &format!(" && [ \"$(h {})\" = {} ]", quote(&f.cron_file), quote(&f.cron_sha));
        }
        let name = f.path.rsplit('/').next().unwrap_or_default();
        s += &format!(
            "if {same}; then\n  if printf %s {b} | base64 -d >{tmp} && sh -n {tmp} && chmod {mode} {tmp} && mv -f {tmp} {path}; then echo {ok}; else rm -f {tmp}; echo {fail}; fi\nelse echo {changed}; fi\n",
            b = quote(&srvdata::b64(u.body.as_bytes())),
            mode = u.mode,
            ok = quote(&format!("已更新 {name}")),
            fail = quote(&format!("更新 {name} 失败,保持原样")),
            changed = quote(&format!("{name} 刚被改过或删除,这次不动")),
        );
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crontasks::PruneOpts;

    /// 模拟第 1 版:没有版本行
    fn v1(body: &str) -> String {
        body.lines().filter(|l| !l.starts_with("# otter:script layout")).map(|l| format!("{l}\n")).collect()
    }

    fn backup(kind: DbKind, store: Option<Remote>) -> Found {
        let dbs = vec!["shop".to_string(), "blog".to_string()];
        let body = v1(&kind.sched_script("pg.main", "ab12cd", &dbs, 5, store.as_ref()).unwrap().replace("@@SU@@", "deploy"));
        let bin = format!("{}/bin", srvdata::DB);
        Found {
            path: format!("{bin}/backup-pg.main-ab12cd.sh"),
            cron_file: dbinst::sched_crond_file("pg.main", "ab12cd"),
            cron_line: format!("0 3 * * * root {}", dbinst::sched_cmd(&bin, "pg.main", "ab12cd", &dbs, 5, store.map(|s| s.id))),
            sha: "s".into(),
            cron_sha: "c".into(),
            body,
        }
    }

    #[test]
    fn backup_keeps_every_setting() {
        for kind in [DbKind::Postgres, DbKind::Mysql, DbKind::Mariadb] {
            for store in [None, Some(Remote { id: 3, base: format!("old.host/database/{}/pg.main", kind.remote_dir()) })] {
                let f = backup(kind, store);
                let p = plan(std::slice::from_ref(&f), true);
                assert!(p.skipped.is_empty(), "{:?}", p.skipped);
                // 除了版本行,新脚本和原来的一字不差(上传路径、属主、库、份数都没变)
                assert_eq!(v1(&p.updates[0].body), f.body);
                assert_eq!(layout_of(&p.updates[0].body), SCHED_LAYOUT);
            }
        }
    }

    #[test]
    fn unclear_or_newer_is_left_alone() {
        let mut f = backup(DbKind::Postgres, None);
        f.cron_line = f.cron_line.replace("dbs=shop,blog", "dbs=shop,bad;name");
        let p = plan(&[f], true);
        assert!(p.updates.is_empty() && p.skipped.len() == 1);
        let f = backup(DbKind::Postgres, Some(Remote { id: 3, base: "h/database/postgres/pg.main".into() }));
        assert!(plan(&[f], false).updates.is_empty());
        let newer = Found { path: RENEW_SH.into(), body: format!("#!/bin/sh\n# managed by otter (layout {}) x\n", RENEW_LAYOUT + 1), ..Default::default() };
        let p = plan(&[newer], true);
        assert!(p.updates.is_empty() && p.skipped.is_empty());
    }

    #[test]
    fn prune_and_scan_round_trip() {
        let o = PruneOpts { containers: true, days: 3, ..Default::default() };
        let body = v1(&crontasks::prune_script(&o).unwrap());
        let line = format!("0 4 * * 0 root {}", crontasks::prune_cmd(crontasks::BIN, "ab12cd", &o));
        let path = format!("{}/prune-ab12cd.sh", crontasks::BIN);
        let out = format!("@@F {path}\t/etc/cron.d/x\taa\tbb\nC {line}\n{}\n", body.lines().map(|l| format!("|{l}")).collect::<Vec<_>>().join("\n"));
        let found = parse_scan(&out);
        assert_eq!((found[0].body.as_str(), found[0].cron_line.as_str()), (body.as_str(), line.as_str()));
        let p = plan(&found, false);
        assert_eq!(v1(&p.updates[0].body), body);
        let s = apply_script(&p.updates).unwrap();
        assert!(s.contains("flock") && s.contains("sh -n") && s.contains("mv -f") && s.contains("= 'bb'"), "{s}");
        for script in [s, scan_script()] {
            let ok = std::process::Command::new("sh").args(["-n", "-c", &script]).status().unwrap().success();
            assert!(ok, "{script}");
        }
    }

    /// 脚本内容变了却没加版本号,服务器上的旧脚本就永远不会被换掉
    #[test]
    fn content_change_needs_new_layout() {
        let dbs = vec!["a".to_string()];
        let r = Remote { id: 1, base: "h/database/postgres/c".into() };
        let got = [
            (RENEW_LAYOUT, hash(&renew_sh())),
            (SCHED_LAYOUT, hash(&DbKind::Postgres.sched_script("c", "ab12cd", &dbs, 7, Some(&r)).unwrap())),
            (PRUNE_LAYOUT, hash(&crontasks::prune_script(&PruneOpts::default()).unwrap())),
        ];
        assert_eq!(got, PINNED, "脚本内容变了:把对应的 *_LAYOUT 加一,再更新 PINNED");
    }

    const PINNED: [(u32, u64); 3] = [(3, 13195908530690465132), (2, 2818054519632401209), (2, 9032172149469608761)];

    fn hash(s: &str) -> u64 {
        s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
    }
}

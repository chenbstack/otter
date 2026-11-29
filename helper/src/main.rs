//! otter-helper:Otter 放在服务器上的一次性命令行小工具(决策 0016)。
//! 只被 cron 或 SSH 调用,跑完即退出;不常驻、不监听、不联网找事做。
//! 退出码:0 成功,2 参数错,3 连不上存储或认证失败,4 操作失败,5 存储配置缺失或不全。

use otter_helper::{config, s3};
use std::path::Path;

/// 命令行接口版本。子命令只增不改;不兼容变更才加 1
const API: u32 = 1;

const USAGE: &str = "用法:
  otter-helper version
  otter-helper check    --store ID
  otter-helper upload   --store ID <本地文件> <远端键>
  otter-helper download --store ID <远端键> <本地文件>
  otter-helper buckets  --store ID
  otter-helper list     --store ID [前缀]
  otter-helper prune    --store ID --prefix 前缀 --keep N [--contains 文本]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(()) => 0,
        Err((code, msg)) => {
            eprintln!("ERR {msg}");
            if code == 2 {
                eprintln!("{USAGE}");
            }
            code
        }
    };
    std::process::exit(code);
}

type R = Result<(), (i32, String)>;

fn usage(msg: impl Into<String>) -> (i32, String) {
    (2, msg.into())
}

/// 拆出 `--名 值` 选项,返回(选项, 位置参数)
fn split_args<'a>(args: &'a [String], known: &[&str]) -> Result<(Vec<(&'a str, &'a str)>, Vec<&'a str>), (i32, String)> {
    let (mut opts, mut pos) = (vec![], vec![]);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(name) = a.strip_prefix("--") {
            if !known.contains(&name) {
                return Err(usage(format!("不认识的选项 {a}")));
            }
            let v = args.get(i + 1).ok_or_else(|| usage(format!("{a} 缺少值")))?;
            opts.push((name, v.as_str()));
            i += 2;
        } else {
            pos.push(a);
            i += 1;
        }
    }
    Ok((opts, pos))
}

fn opt<'a>(opts: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    opts.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

fn client(opts: &[(&str, &str)]) -> Result<s3::Client, (i32, String)> {
    let id = opt(opts, "store").ok_or_else(|| usage("缺少 --store"))?;
    Ok(s3::Client::new(config::load(id).map_err(|e| (5, e))?))
}

fn run(args: &[String]) -> R {
    let Some(cmd) = args.first() else { return Err(usage("缺少子命令")) };
    let rest = &args[1..];
    match cmd.as_str() {
        "version" => {
            println!("otter-helper {} api={API}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "check" => {
            let (o, p) = split_args(rest, &["store"])?;
            if !p.is_empty() {
                return Err(usage("check 不需要位置参数"));
            }
            check(&client(&o)?)
        }
        "upload" => {
            let (o, p) = split_args(rest, &["store"])?;
            let [file, key] = p[..] else { return Err(usage("upload 需要 <本地文件> <远端键>")) };
            let c = client(&o)?;
            let n = c.upload(key, Path::new(file))?;
            println!("OK {n} {}", c.full_key(key)?);
            Ok(())
        }
        "download" => {
            let (o, p) = split_args(rest, &["store"])?;
            let [key, file] = p[..] else { return Err(usage("download 需要 <远端键> <本地文件>")) };
            let n = client(&o)?.download(key, Path::new(file))?;
            println!("OK {n} {file}");
            Ok(())
        }
        "buckets" => {
            let (o, p) = split_args(rest, &["store"])?;
            if !p.is_empty() {
                return Err(usage("buckets 不需要位置参数"));
            }
            let id = opt(&o, "store").ok_or_else(|| usage("缺少 --store"))?;
            let c = s3::Client::new(config::load_service(id).map_err(|e| (5, e))?);
            let v = c.list_buckets()?;
            for b in &v {
                println!("BUCKET {b}");
            }
            println!("OK {}", v.len());
            Ok(())
        }
        "list" => {
            let (o, p) = split_args(rest, &["store"])?;
            if p.len() > 1 {
                return Err(usage("list 最多一个前缀"));
            }
            let mut v = client(&o)?.list(p.first().copied().unwrap_or(""))?;
            v.sort_by(|a, b| a.key.cmp(&b.key));
            for x in &v {
                println!("{}\t{}\t{}", x.size, x.modified, x.key);
            }
            println!("OK {}", v.len());
            Ok(())
        }
        "prune" => {
            let (o, p) = split_args(rest, &["store", "prefix", "keep", "contains"])?;
            if !p.is_empty() {
                return Err(usage("prune 不需要位置参数"));
            }
            let prefix = opt(&o, "prefix").ok_or_else(|| usage("缺少 --prefix"))?;
            if prefix.trim_matches('/').is_empty() {
                return Err(usage("--prefix 不能为空(不允许清理整个存储)"));
            }
            let keep: usize = opt(&o, "keep").and_then(|k| k.parse().ok()).ok_or_else(|| usage("--keep 要是数字"))?;
            if keep == 0 {
                return Err(usage("--keep 至少为 1(不允许清空)"));
            }
            prune(&client(&o)?, prefix, keep, opt(&o, "contains"))
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(usage(format!("不认识的子命令 {other}"))),
    }
}

/// 测连通和权限:列出、写一个小对象、读大小、删除
fn check(c: &s3::Client) -> R {
    c.check()?;
    println!("OK list=ok put=ok head=ok delete=ok");
    Ok(())
}

/// 前缀下的对象按修改时间从新到旧排,留前 `keep` 个,其余删除。`contains` 非空时只考虑键里含它的对象
fn prune(c: &s3::Client, prefix: &str, keep: usize, contains: Option<&str>) -> R {
    let v = c.list(prefix)?;
    let del = pick_prune(v, keep, contains);
    let mut deleted = 0;
    for k in &del.1 {
        c.delete(k)?;
        println!("DEL {k}");
        deleted += 1;
    }
    println!("OK deleted={deleted} kept={}", del.0);
    Ok(())
}

/// 返回(保留数, 要删的键)
fn pick_prune(mut v: Vec<s3::Object>, keep: usize, contains: Option<&str>) -> (usize, Vec<String>) {
    v.retain(|o| contains.is_none_or(|c| o.key.contains(c)) && !o.key.ends_with('/'));
    // 时间相同按键名倒序,结果稳定
    v.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| b.key.cmp(&a.key)));
    let kept = v.len().min(keep);
    (kept, v.into_iter().skip(keep).map(|o| o.key).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(key: &str, t: &str) -> s3::Object {
        s3::Object { key: key.into(), size: 1, modified: t.into() }
    }

    #[test]
    fn prune_keeps_newest() {
        let v = vec![obj("a/1", "2026-01-01"), obj("a/3", "2026-01-03"), obj("a/2", "2026-01-02"), obj("a/4", "2026-01-04")];
        let (kept, del) = pick_prune(v, 2, None);
        assert_eq!(kept, 2);
        assert_eq!(del, vec!["a/2", "a/1"]);
    }

    #[test]
    fn prune_filters_by_contains_and_skips_dirs() {
        let v = vec![obj("a/x-7.gz", "2026-01-01"), obj("a/x-8.gz", "2026-01-02"), obj("a/y-7.gz", "2026-01-03"), obj("a/", "2026-01-04"), obj("a/x-7b.gz", "2026-01-05")];
        let (kept, del) = pick_prune(v, 1, Some("-7."));
        assert_eq!((kept, del), (1, vec!["a/x-7.gz".to_string()]));
    }

    #[test]
    fn prune_with_fewer_than_keep() {
        assert_eq!(pick_prune(vec![obj("a/1", "t")], 5, None), (1, vec![]));
    }

    #[test]
    fn parses_args() {
        let a: Vec<String> = ["--store", "x", "f", "k"].iter().map(|s| s.to_string()).collect();
        let (o, p) = split_args(&a, &["store"]).unwrap();
        assert_eq!(opt(&o, "store"), Some("x"));
        assert_eq!(p, vec!["f", "k"]);
        assert!(split_args(&["--bad".to_string(), "1".to_string()], &["store"]).is_err());
        assert!(split_args(&["--store".to_string()], &["store"]).is_err());
    }

    #[test]
    fn rejects_dangerous_prune() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(run(&a(&["prune", "--store", "x", "--prefix", "/", "--keep", "3"])).unwrap_err().0, 2);
        assert_eq!(run(&a(&["prune", "--store", "x", "--prefix", "p", "--keep", "0"])).unwrap_err().0, 2);
    }
}

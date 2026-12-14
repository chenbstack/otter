//! otter-helper:Otter 放在服务器上的一次性命令行小工具(决策 0016)。
//! 只被 cron 或 SSH 调用,跑完即退出;不常驻、不监听、不联网找事做。
//! 退出码:0 成功,2 参数错,3 连不上存储/CA/DNS 或认证失败,4 操作失败,5 配置缺失或不全,6 CA 拒绝(限流、验证失败等)。

mod acme;
mod app_migrate;
mod cert;
mod container;
mod der;
mod diagnose;
mod docker_snap;
mod docker_sock;
mod keys;
mod md5crypt;
mod panel1;
mod sample;
mod sqlite;
mod state;
mod topo;
mod x509;

use otter_helper::{b64, config, dns, http, s3, util};
use std::path::Path;

/// 命令行接口版本。子命令只增不改;不兼容变更才加 1
const API: u32 = 11;

const USAGE: &str = "用法:
  otter-helper version
  otter-helper check    --store ID
  otter-helper upload   --store ID <本地文件> <远端键>
  otter-helper download --store ID <远端键> <本地文件>
  otter-helper buckets  --store ID
  otter-helper list     --store ID [前缀]
  otter-helper prune    --store ID --prefix 前缀 --keep N [--contains 文本]
  otter-helper acme register --acct ID --ca letsencrypt|zerossl --email 邮箱 [--staging] [--work 目录]
  otter-helper cert issue --acct ID --ca CA --email 邮箱 --domains a.com,*.a.com --out 目录
                          (--dns DNS账号 | --webroot 目录) [--staging] [--work 目录] [--dns-wait 秒]
  otter-helper cert renew --certs 目录 --webroot 目录 [--within 天数] [--only 名字] [--work 目录]
  otter-helper cert info  <fullchain.pem>
  otter-helper cert check --cert 文件 [--key 文件]           检查证书能否解析、是否过期、和私钥是否配对(不依赖 openssl)
  otter-helper cert dump                                      标准输入读 PEM,输出 notAfterUnix/issuerName/san 三行
  otter-helper cert selfsign --domains a.com,b.com --days N --out 目录   生成 P-256 自签证书
  otter-helper sample [--procs] [--host] [--temp]            读 /proc 输出监控采样的分段文本(--procs 加进程两段,--host 主机信息,--temp 温度)
  otter-helper htpasswd                                      从标准输入读密码,输出 apr1 哈希(nginx 基本认证用)
  otter-helper panel1 scan [--db 文件]                      读 1Panel 的账号和证书元数据(JSON,不含密钥)
  otter-helper panel1 dns-env --id N --out 文件 [--db 文件]  把 1Panel 的 DNS 账号写成 Otter 的密钥文件(0600)
  otter-helper state read 种类...                            按白名单读 /opt/otter 下的配置(JSON,秘密只报存在)
  otter-helper state hash 文件                              白名单内文件的 sha256(不存在输出 none),写前校验用
  otter-helper state write 种类 文件 --expect 哈希|none       从标准输入写白名单里的文件,哈希不符退出码 7
  otter-helper container check [容器...] [--all] [--cache 文件] [--socket 路径] [--timeout 秒]   检查容器镜像远端是否有新版本(不拉取镜像层)
  otter-helper container networks [--socket 路径] [--timeout 秒]                                  列出宿主机可用 Docker 网络名
  otter-helper container create --spec 文件|- [--pull] [--no-start] [--socket 路径] [--timeout 秒] 创建并启动新容器
  otter-helper container inspect-edit <容器> [--socket 路径] [--timeout 秒]                       读取容器可编辑配置(JSON)
  otter-helper container edit <容器> --spec 文件|- [--pull] [--prune-old] [--cache 文件] [--socket 路径] [--timeout 秒]  热更新或安全重建容器
  otter-helper container update <容器> [--image 新镜像] [--cache 文件] [--socket 路径] [--timeout 秒] [--no-pull] [--force] [--prune-old] [--no-cascade] [--dry-run]
  otter-helper container auto-update --config 文件 [--cache 文件] [--socket 路径] [--timeout 秒]  按配置批量检查并更新容器
  otter-helper topo [--socket 路径] [--timeout 秒] [--traffic-only]                              一次性只读采集服务器容器与连接拓扑(JSON)
  otter-helper diagnose [--socket 路径] [--timeout 秒]                                           一次性只读采集服务器巡检诊断事实(JSON)
  otter-helper app migrate --plan <文件|->                                                       将现有单容器迁入 Otter 应用（纯 Rust 编排与回滚）
  (测试用:--directory URL 换 CA 目录,--ca-file PEM 换信任的根证书)";

/// 不带值的选项
const FLAGS: &[&str] = &["staging", "procs", "host", "temp", "all", "no-pull", "pull", "no-start", "force", "prune-old", "no-cascade", "dry-run", "traffic-only", "full", "ver", "stream", "stream-check"];
/// 网站模块的数据目录(账号、DNS 密钥、索引都在它下面)
const WORK: &str = "/opt/otter/websites";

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
            if FLAGS.contains(&name) {
                opts.push((name, "1"));
                i += 1;
                continue;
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
        "acme" => acme_cmd(rest),
        "cert" => cert_cmd(rest),
        "app" => app_cmd(rest),
        "container" => container_cmd(rest),
        "panel1" => panel1_cmd(rest),
        "state" => state_cmd(rest),
        "topo" => {
            let (o, p) = split_args(rest, &["socket", "timeout", "traffic-only"])?;
            if !p.is_empty() {
                return Err(usage("topo 不需要位置参数"));
            }
            let sock = opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET);
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(15);
            topo::run(sock, timeout, opt(&o, "traffic-only").is_some())
        }
        "diagnose" => {
            let (o, p) = split_args(rest, &["socket", "timeout"])?;
            if !p.is_empty() {
                return Err(usage("diagnose 不需要位置参数"));
            }
            let sock = opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET);
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(15);
            diagnose::run(sock, timeout)
        }
        "sample" => {
            let (o, p) = split_args(rest, &known(&["procs", "host", "temp", "stream", "stream-check"]))?;
            if !p.is_empty() {
                return Err(usage("sample 不需要位置参数"));
            }
            if opt(&o, "stream-check").is_some() {
                return Ok(());
            }
            if opt(&o, "stream").is_some() {
                sample::stream_loop();
                return Ok(());
            }
            let x = sample::Extra { host: opt(&o, "host").is_some(), temp: opt(&o, "temp").is_some(), sys: Path::new("/sys"), os_release: Path::new("/etc/os-release") };
            print!("{}", sample::sample_with(Path::new("/proc"), Path::new("/etc/passwd"), opt(&o, "procs").is_some(), Some(&x)));
            Ok(())
        }
        "htpasswd" => {
            let mut pw = vec![];
            std::io::Read::read_to_end(&mut std::io::Read::take(std::io::stdin().lock(), 4096), &mut pw).map_err(|e| (4, format!("读标准输入失败: {e}")))?;
            if pw.last() == Some(&b'\n') {
                pw.pop();
            }
            println!("{}", md5crypt::apr1(&pw, &md5crypt::random_salt()));
            Ok(())
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(usage(format!("不认识的子命令 {other}"))),
    }
}

fn net_opts(o: &[(&str, &str)]) -> cert::Net {
    cert::Net { directory: opt(o, "directory").map(str::to_string), ca_file: opt(o, "ca-file").map(str::to_string), dns_wait: opt(o, "dns-wait").and_then(|v| v.parse().ok()).unwrap_or(30) }
}

const NET_OPTS: &[&str] = &["work", "directory", "ca-file", "dns-wait"];

fn need<'a>(o: &[(&str, &'a str)], name: &str) -> Result<&'a str, (i32, String)> {
    opt(o, name).ok_or_else(|| usage(format!("缺少 --{name}")))
}

fn known(extra: &[&'static str]) -> Vec<&'static str> {
    NET_OPTS.iter().chain(extra).copied().collect()
}

fn check_ca(ca: &str) -> R {
    acme::directory_url(ca, false).map(|_| ())
}

fn app_cmd(args: &[String]) -> R {
    let Some(sub) = args.first() else { return Err(usage("app 缺少子命令(migrate)")) };
    let rest = &args[1..];
    match sub.as_str() {
        "migrate" => {
            let (o, p) = split_args(rest, &["plan"])?;
            if !p.is_empty() {
                return Err(usage("app migrate 不需要位置参数"));
            }
            let plan = need(&o, "plan")?;
            app_migrate::run(plan)
        }
        other => Err(usage(format!("app 不认识的子命令 {other}"))),
    }
}

fn container_cmd(args: &[String]) -> R {
    let Some(sub) = args.first() else { return Err(usage("container 缺少子命令(check、update、auto-update)")) };
    let rest = &args[1..];
    match sub.as_str() {
        "check" => {
            let (o, p) = split_args(rest, &["all", "cache", "socket", "timeout"])?;
            let all = opt(&o, "all").is_some();
            if !all && p.is_empty() {
                return Err(usage("container check 需要至少一个容器名,或指定 --all"));
            }
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let api = container::RealDocker::new(sock, timeout);
            let names: Vec<String> = p.into_iter().map(String::from).collect();
            container::run_check(&api, &names, all, opt(&o, "cache").map(Path::new))
        }
        "update" => {
            let (o, p) = split_args(rest, &["image", "cache", "socket", "timeout", "health-timeout", "no-pull", "force", "prune-old", "no-cascade", "dry-run", "start-first"])?;
            let [target] = p[..] else { return Err(usage("container update 需要 <容器名或ID>")) };
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let health_timeout: u64 = opt(&o, "health-timeout")
                .map(|v| v.parse().map_err(|_| usage("--health-timeout 要是秒数")))
                .transpose()?
                .unwrap_or(container::DEFAULT_HEALTH_TIMEOUT);
            let api = container::RealDocker::new(sock, timeout);
            let opts = container::UpdateOpts {
                target: target.to_string(),
                new_image: opt(&o, "image").map(String::from),
                stop_timeout: timeout,
                health_timeout,
                no_pull: opt(&o, "no-pull").is_some(),
                force: opt(&o, "force").is_some(),
                prune_old: opt(&o, "prune-old").is_some(),
                cascade: opt(&o, "no-cascade").is_none(),
                dry_run: opt(&o, "dry-run").is_some(),
                start_first: opt(&o, "start-first").is_some(),
                cache_path: opt(&o, "cache").map(std::path::PathBuf::from),
            };
            match container::update_container(&api, &opts)? {
                container::UpdateOutcome::Updated { old_id, new_id, image, cascaded } => {
                    if cascaded > 0 {
                        println!("OK updated {old_id} {new_id} {image} cascaded={cascaded}");
                    } else {
                        println!("OK updated {old_id} {new_id} {image}");
                    }
                }
                container::UpdateOutcome::Noop { id, image } => {
                    println!("OK noop {id} {image}");
                }
                container::UpdateOutcome::DryRun { id, image, summary, dependents } => {
                    for line in summary {
                        println!("PLAN {line}");
                    }
                    if !dependents.is_empty() {
                        println!("CASCADE {}", dependents.join(","));
                    }
                    println!("OK dry-run {id} {image}");
                }
            }
            Ok(())
        }
        "snapshot" => {
            let (o, p) = split_args(rest, &["full", "ver", "compose-dir", "socket", "timeout"])?;
            if !p.is_empty() {
                return Err(usage("container snapshot 不需要位置参数"));
            }
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let compose_dir = Path::new(opt(&o, "compose-dir").unwrap_or("/opt/otter/compose"));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(15);
            let opts = docker_snap::SnapshotOpts {
                socket: sock,
                timeout: std::time::Duration::from_secs(timeout),
                full: opt(&o, "full").is_some(),
                ver: opt(&o, "ver").is_some(),
                compose_dir,
            };
            let v = docker_snap::collect(&opts)?;
            println!("{v}");
            Ok(())
        }
        "networks" => {
            let (o, p) = split_args(rest, &["socket", "timeout"])?;
            if !p.is_empty() {
                return Err(usage("container networks 不需要位置参数"));
            }
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(15);
            let api = container::RealDocker::new(sock, timeout);
            for n in container::DockerApi::list_networks(&api)? {
                println!("{n}");
            }
            Ok(())
        }
        "create" => {
            let (o, p) = split_args(rest, &["spec", "pull", "no-start", "socket", "timeout"])?;
            if !p.is_empty() {
                return Err(usage("container create 不需要位置参数"));
            }
            let spec_src = need(&o, "spec")?;
            let raw = if spec_src == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::Read::take(std::io::stdin().lock(), 4 << 20), &mut s)
                    .map_err(|e| (4, format!("读标准输入失败: {e}")))?;
                s
            } else {
                std::fs::read_to_string(spec_src).map_err(|e| (4, format!("读配置文件 {spec_src} 失败: {e}")))?
            };
            let spec = container::parse_edit_spec(&raw)?;
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let api = container::RealDocker::new(sock, timeout);
            let out = container::create_container_from_spec(
                &api,
                &container::CreateOpts {
                    spec,
                    pull: opt(&o, "pull").is_some(),
                    start: opt(&o, "no-start").is_none(),
                },
            )?;
            println!("OK created {} {} {} started={}", out.id, out.name, out.image, if out.started { 1 } else { 0 });
            Ok(())
        }
        "inspect-edit" => {
            let (o, p) = split_args(rest, &["socket", "timeout"])?;
            let [target] = p[..] else { return Err(usage("container inspect-edit 需要 <容器名或ID>")) };
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let api = container::RealDocker::new(sock, timeout);
            let v = container::inspect_edit_json(&api, target)?;
            println!("{v}");
            Ok(())
        }
        "edit" => {
            let (o, p) = split_args(rest, &["spec", "pull", "prune-old", "cache", "socket", "timeout", "health-timeout"])?;
            let [target] = p[..] else { return Err(usage("container edit 需要 <容器名或ID>")) };
            let spec_src = need(&o, "spec")?;
            let raw = if spec_src == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::Read::take(std::io::stdin().lock(), 4 << 20), &mut s)
                    .map_err(|e| (4, format!("读标准输入失败: {e}")))?;
                s
            } else {
                std::fs::read_to_string(spec_src).map_err(|e| (4, format!("读配置文件 {spec_src} 失败: {e}")))?
            };
            let spec = container::parse_edit_spec(&raw)?;
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let health_timeout: u64 = opt(&o, "health-timeout")
                .map(|v| v.parse().map_err(|_| usage("--health-timeout 要是秒数")))
                .transpose()?
                .unwrap_or(container::DEFAULT_HEALTH_TIMEOUT);
            let api = container::RealDocker::new(sock, timeout);
            let opts = container::EditOpts {
                target: target.to_string(),
                spec,
                pull: opt(&o, "pull").is_some(),
                prune_old: opt(&o, "prune-old").is_some(),
                stop_timeout: timeout,
                health_timeout,
                cache_path: opt(&o, "cache").map(std::path::PathBuf::from),
            };
            match container::edit_container(&api, &opts)? {
                container::EditOutcome::Noop { id, name } => {
                    println!("OK noop {id} {name}");
                }
                container::EditOutcome::HotUpdated { id, name, changes } => {
                    println!("OK hot-updated {id} {name} {}", changes.join(","));
                }
                container::EditOutcome::Recreated { old_id, new_id, name, image, cascaded } => {
                    if cascaded > 0 {
                        println!("OK recreated {old_id} {new_id} {name} {image} cascaded={cascaded}");
                    } else {
                        println!("OK recreated {old_id} {new_id} {name} {image}");
                    }
                }
            }
            Ok(())
        }
        "auto-update" => {
            let (o, p) = split_args(rest, &["config", "cache", "socket", "timeout", "health-timeout"])?;
            if !p.is_empty() {
                return Err(usage("auto-update 不需要位置参数"));
            }
            let cfg = Path::new(need(&o, "config")?);
            let sock = Path::new(opt(&o, "socket").unwrap_or(docker_sock::DEFAULT_SOCKET));
            let timeout: u64 = opt(&o, "timeout").map(|v| v.parse().map_err(|_| usage("--timeout 要是秒数"))).transpose()?.unwrap_or(30);
            let health_timeout: u64 = opt(&o, "health-timeout")
                .map(|v| v.parse().map_err(|_| usage("--health-timeout 要是秒数")))
                .transpose()?
                .unwrap_or(container::DEFAULT_HEALTH_TIMEOUT);
            let api = container::RealDocker::new(sock, timeout);
            container::run_auto_update(&api, cfg, opt(&o, "cache").map(Path::new), health_timeout)
        }
        other => Err(usage(format!("不认识的 container 子命令 {other}"))),
    }
}

fn state_cmd(args: &[String]) -> R {
    let Some(sub) = args.first() else { return Err(usage("state 需要 read 或 write")) };
    let rest = &args[1..];
    let env = state::Env::real();
    match sub.as_str() {
        "read" => {
            let (_, p) = split_args(rest, &[])?;
            if p.is_empty() {
                return Err(usage("state read 需要至少一个种类"));
            }
            println!("{}", state::read(&env, API, &p));
            Ok(())
        }
        "hash" => {
            let (_, p) = split_args(rest, &[])?;
            let [file] = p[..] else { return Err(usage("state hash 需要 <文件>")) };
            println!("{}", state::hash(&env, file)?);
            Ok(())
        }
        "write" => {
            let (o, p) = split_args(rest, &["expect"])?;
            let [kind, file] = p[..] else { return Err(usage("state write 需要 <种类> <文件>")) };
            let mut data = vec![];
            std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut data).map_err(|e| (4, format!("读标准输入失败: {e}")))?;
            let h = state::write(&env, kind, file, need(&o, "expect")?, &data)?;
            println!("OK {h}");
            Ok(())
        }
        other => Err(usage(format!("不认识的 state 子命令 {other}"))),
    }
}

fn panel1_cmd(args: &[String]) -> R {
    let sub = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or(&[]);
    match sub {
        Some("scan") => {
            let (o, p) = split_args(rest, &["db"])?;
            if !p.is_empty() {
                return Err(usage("scan 不需要位置参数"));
            }
            println!("{}", panel1::scan(opt(&o, "db"))?);
            Ok(())
        }
        Some("dns-env") => {
            let (o, p) = split_args(rest, &["db", "id", "out"])?;
            if !p.is_empty() {
                return Err(usage("dns-env 不需要位置参数"));
            }
            let id: i64 = need(&o, "id")?.parse().map_err(|_| usage("--id 要是数字"))?;
            panel1::dns_env_file(opt(&o, "db"), id, Path::new(need(&o, "out")?))?;
            println!("OK");
            Ok(())
        }
        _ => Err(usage("panel1 只有 scan、dns-env 子命令")),
    }
}

fn acme_cmd(args: &[String]) -> R {
    let sub = args.first().map(String::as_str);
    if sub != Some("register") {
        return Err(usage("acme 只有 register 子命令"));
    }
    let (o, p) = split_args(&args[1..], &known(&["acct", "ca", "email", "staging"]))?;
    if !p.is_empty() {
        return Err(usage("register 不需要位置参数"));
    }
    let (acct, ca, email) = (need(&o, "acct")?, need(&o, "ca")?, need(&o, "email")?);
    check_ca(ca)?;
    let work = Path::new(opt(&o, "work").unwrap_or(WORK));
    let (_, created) = cert::ensure_account(work, &net_opts(&o), acct, ca, email, opt(&o, "staging").is_some())?;
    println!("OK {acct} {}", if created { "created" } else { "exists" });
    Ok(())
}

fn cert_cmd(args: &[String]) -> R {
    let Some(sub) = args.first() else { return Err(usage("cert 缺少子命令(issue、renew、info)")) };
    let rest = &args[1..];
    match sub.as_str() {
        "issue" => {
            let (o, p) = split_args(rest, &known(&["acct", "ca", "email", "domains", "out", "dns", "webroot", "staging"]))?;
            if !p.is_empty() {
                return Err(usage("issue 不需要位置参数"));
            }
            let domains: Vec<String> = need(&o, "domains")?.split(',').map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty()).collect();
            if domains.is_empty() || domains.iter().any(|d| !valid_domain(d)) {
                return Err(usage("--domains 里有不合法的域名"));
            }
            let ca = need(&o, "ca")?;
            check_ca(ca)?;
            let dns = opt(&o, "dns");
            if dns.is_some() == opt(&o, "webroot").is_some() {
                return Err(usage("--dns 和 --webroot 要二选一"));
            }
            let work = Path::new(opt(&o, "work").unwrap_or(WORK));
            let out = Path::new(need(&o, "out")?);
            let n = net_opts(&o);
            let not_after = cert::issue(&cert::Issue { work, net: &n, domains, acct: need(&o, "acct")?, ca, email: need(&o, "email")?, staging: opt(&o, "staging").is_some(), dns, webroot: opt(&o, "webroot").map(Path::new), out })?;
            println!("OK {} {}", util::iso8601(not_after), out.join("fullchain.pem").display());
            Ok(())
        }
        "renew" => {
            let (o, p) = split_args(rest, &known(&["certs", "webroot", "within", "only"]))?;
            if !p.is_empty() {
                return Err(usage("renew 不需要位置参数"));
            }
            let within: i64 = opt(&o, "within").map(|v| v.parse().map_err(|_| usage("--within 要是天数"))).transpose()?.unwrap_or(30);
            let work = Path::new(opt(&o, "work").unwrap_or(WORK));
            let res = cert::renew_all(work, &net_opts(&o), Path::new(need(&o, "certs")?), Path::new(need(&o, "webroot")?), within, opt(&o, "only"))?;
            let (mut ok, mut bad, mut skip) = (0, 0, 0);
            for r in &res {
                match r {
                    cert::Outcome::Renewed(n) => {
                        ok += 1;
                        println!("RENEWED {n}");
                    }
                    cert::Outcome::Skip(n, why) => {
                        skip += 1;
                        println!("SKIP {n} {why}");
                    }
                    cert::Outcome::Fail(n, why) => {
                        bad += 1;
                        println!("FAIL {n} {}", why.replace('\n', " "));
                    }
                }
            }
            println!("OK renewed={ok} failed={bad} skipped={skip}");
            Ok(())
        }
        "check" => {
            let (o, p) = split_args(rest, &["cert", "key"])?;
            if !p.is_empty() {
                return Err(usage("check 不需要位置参数"));
            }
            let r = x509::check_files(Path::new(need(&o, "cert")?), opt(&o, "key").map(Path::new))?;
            let paired = match r.paired {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            };
            let expired = if r.not_after <= util::now() { "yes" } else { "no" };
            println!("OK {} {paired} {expired} {}", r.not_after, r.names.join(","));
            Ok(())
        }
        "dump" => {
            // 标准输入读 PEM,按 App 解析证书用的行格式输出(扫描容器里的外部证书用,不依赖 openssl)
            let mut t = String::new();
            std::io::Read::read_to_string(&mut std::io::Read::take(std::io::stdin().lock(), 1 << 20), &mut t).map_err(|e| (4, format!("读标准输入失败: {e}")))?;
            let i = x509::check(&t, None)?;
            let issuer = keys::pem_decode(&t, "CERTIFICATE").and_then(|d| der::cert_info(&d)).map(|c| c.issuer).unwrap_or_default();
            println!("notAfterUnix={}\nissuerName={issuer}\nsan={}", i.not_after, i.names.join(","));
            Ok(())
        }
        "selfsign" => {
            let (o, p) = split_args(rest, &["domains", "days", "out"])?;
            if !p.is_empty() {
                return Err(usage("selfsign 不需要位置参数"));
            }
            let domains: Vec<String> = need(&o, "domains")?.split(',').map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty()).collect();
            if domains.is_empty() || domains.iter().any(|d| !valid_domain(d) && d != "localhost") {
                return Err(usage("--domains 里有不合法的域名"));
            }
            let days: i64 = opt(&o, "days").map(|v| v.parse().map_err(|_| usage("--days 要是天数"))).transpose()?.unwrap_or(365);
            let out = Path::new(need(&o, "out")?);
            let na = x509::selfsign(&domains, days, out)?;
            println!("OK {} {}", util::iso8601(na), out.join("fullchain.pem").display());
            Ok(())
        }
        "info" => {
            let (_, p) = split_args(rest, &[])?;
            let [f] = p[..] else { return Err(usage("info 需要 <fullchain.pem>")) };
            let i = cert::info(Path::new(f))?;
            println!("OK {} {}", util::iso8601(i.not_after), i.names.join(","));
            Ok(())
        }
        other => Err(usage(format!("不认识的 cert 子命令 {other}"))),
    }
}

/// 域名:小写字母数字和短横线分段,可有一个开头的 `*.`
fn valid_domain(d: &str) -> bool {
    let d = d.strip_prefix("*.").unwrap_or(d);
    d.len() <= 253 && d.contains('.') && d.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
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
    fn domain_rules() {
        for d in ["example.com", "*.example.com", "a-b.c.example.co.uk", "xn--fiq228c.com"] {
            assert!(valid_domain(d), "{d}");
        }
        for d in ["localhost", "-a.com", "a..com", "a.com/x", "a b.com", "*.*.com", "a.com;rm"] {
            assert!(!valid_domain(d), "{d}");
        }
    }

    #[test]
    fn flags_take_no_value() {
        let a: Vec<String> = ["--staging", "--acct", "x"].iter().map(|s| s.to_string()).collect();
        let (o, p) = split_args(&a, &["staging", "acct"]).unwrap();
        assert_eq!((opt(&o, "staging"), opt(&o, "acct"), p.len()), (Some("1"), Some("x"), 0));
    }

    #[test]
    fn issue_needs_exactly_one_method() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let base = ["issue", "--acct", "a", "--ca", "letsencrypt", "--email", "e@x.org", "--domains", "a.com", "--out", "/tmp/x"];
        assert_eq!(cert_cmd(&a(&base)).unwrap_err().0, 2);
        let mut both = base.to_vec();
        both.extend(["--dns", "d", "--webroot", "/w"]);
        assert_eq!(cert_cmd(&a(&both)).unwrap_err().0, 2);
        let bad: Vec<&str> = base.iter().map(|x| if *x == "letsencrypt" { "evilca" } else { x }).chain(["--webroot", "/w"]).collect();
        assert_eq!(cert_cmd(&a(&bad)).unwrap_err().0, 2);
    }

    #[test]
    fn rejects_dangerous_prune() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(run(&a(&["prune", "--store", "x", "--prefix", "/", "--keep", "3"])).unwrap_err().0, 2);
        assert_eq!(run(&a(&["prune", "--store", "x", "--prefix", "p", "--keep", "0"])).unwrap_err().0, 2);
    }
}

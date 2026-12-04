//! 计划任务的真机用例:Docker 清理任务装到 `/etc/cron.d`、脚本真的清理、读取脚本能认出并解析回来、删除干净;
//! 证书续期任务的安装/改时间/删除;cron 守护进程真的在跑(慢用例:等一分钟看它真的触发)。

use super::harness::{Distro, Vm};
use crate::crontasks::*;
use crate::sysops::{parse_cron, CRON_SCRIPT};

const RESET: &str = r#"
rm -f /etc/cron.d/otter-* /tmp/orbtest-cron-*
rm -rf /opt/otter/docker/bin /opt/otter/docker/logs /opt/otter/websites/bin /opt/otter/websites/logs
docker rm -f orbtest-dead orbtest-keep >/dev/null 2>&1; docker network rm orbtest-net >/dev/null 2>&1; docker volume rm orbtest-vol >/dev/null 2>&1
true
"#;

fn vm(d: Distro) -> super::Lease {
    Vm::shared(d, "otter", RESET)
}

fn prune(d: Distro) {
    let vm = vm(d);
    let id = "ab12cd";
    let o = PruneOpts { dangling: true, containers: true, networks: true, builder: false, all_images: false, days: 0 };
    let sched = "0 4 * * 0";
    let body = prune_script(&o).unwrap();
    let ins = install(&format!("prune-{id}.sh"), &body, &prune_crond(id), sched, &prune_cmd("@@BIN@@", id, &o)).unwrap();
    vm.exec("安装清理任务", &ins);
    assert_eq!(vm.sh(&format!("stat -c %a /etc/cron.d/otter-docker-prune-{id} {BIN}/prune-{id}.sh")).trim().replace('\n', ","), "644,700");

    // 读回:列表能认出这条 root 任务,标记能还原成同样的选项
    let info = parse_cron(&vm.sh(CRON_SCRIPT));
    let job = info.jobs.iter().find(|j| j.source == prune_crond(id)).unwrap_or_else(|| panic!("计划任务读取里没有它:{:?}", info.jobs));
    assert_eq!((job.schedule.as_str(), job.user.as_str()), (sched, "root"));
    let t = parse_prune(&job.cmd).expect("标记解析失败");
    assert_eq!((t.id.as_str(), t.opts), (id, o));
    assert_eq!(t.script, format!("{BIN}/prune-{id}.sh"));

    // 真的执行一次:造一个已停止的容器 + 一个没用的网络,脚本跑完它们都没了,日志有记录
    vm.exec("造垃圾", "docker create --name orbtest-dead openresty/openresty:alpine >/dev/null && docker network create orbtest-net >/dev/null && docker create --name orbtest-keep openresty/openresty:alpine >/dev/null && docker rm orbtest-keep >/dev/null");
    assert!(vm.sh("docker ps -a --format '{{.Names}}'").contains("orbtest-dead"));
    vm.exec("执行清理脚本", &t.script);
    let left = vm.sh("docker ps -a --format '{{.Names}}'; docker network ls --format '{{.Name}}'");
    assert!(!left.contains("orbtest-dead") && !left.contains("orbtest-net"), "没清掉:{left}");
    let log = vm.sh(&format!("cat {LOGS}/prune.log"));
    assert!(log.contains("已停止的容器") && log.contains("未使用的网络") && !log.contains("失败"), "{log}");
    // 存储卷不清理
    vm.exec("造存储卷", "docker volume create orbtest-vol >/dev/null");
    vm.exec("再执行", &t.script);
    assert!(vm.sh("docker volume ls --format '{{.Name}}'").contains("orbtest-vol"), "存储卷不应被清理");
    vm.exec("清理存储卷", "docker volume rm orbtest-vol");

    // 日志只留最后 200 行
    vm.exec("灌日志", &format!("for i in $(seq 1 400); do echo line$i; done >> {LOGS}/prune.log"));
    vm.exec("再执行", &t.script);
    assert!(vm.sh(&format!("wc -l < {LOGS}/prune.log")).trim().parse::<u32>().unwrap() <= 205);

    // 删除:cron 文件没了,读取里也没了
    vm.exec("删除任务", &format!("rm -f {} {BIN}/prune-{id}.sh", prune_crond(id)));
    assert!(!parse_cron(&vm.sh(CRON_SCRIPT)).jobs.iter().any(|j| j.source == prune_crond(id)));
}
per_distro!(docker_prune, prune);

fn cert_renew(d: Distro) {
    let vm = vm(d);
    vm.exec("装续期任务", &crate::web::cron_script(17, 3));
    let info = parse_cron(&vm.sh(CRON_SCRIPT));
    let job = info.jobs.iter().find(|j| is_cert_renew(&j.source, &j.cmd)).unwrap_or_else(|| panic!("认不出续期任务:{:?}", info.jobs));
    assert_eq!((job.schedule.as_str(), job.user.as_str()), ("17 3 * * *", "root"));
    assert_eq!(vm.sh(&format!("stat -c %a {}", crate::web::RENEW_SH)).trim(), "755");
    vm.exec("改时间", &crate::web::cron_script(5, 22));
    let job = parse_cron(&vm.sh(CRON_SCRIPT)).jobs.into_iter().find(|j| is_cert_renew(&j.source, &j.cmd)).unwrap();
    assert_eq!(job.schedule, "5 22 * * *");
    vm.exec("删除", &crate::web::cron_remove_script());
    assert!(!parse_cron(&vm.sh(CRON_SCRIPT)).jobs.iter().any(|j| is_cert_renew(&j.source, &j.cmd)));
}
per_distro!(cert_renew_task, cert_renew);

/// 别的软件写在 /etc/cron.d 里的任务:改一行、删一行(整行定位,只动那一行)、行变了报错不写;以那一行的用户立即运行
fn sys_edit(d: Distro) {
    let vm = vm(d);
    let file = "/etc/cron.d/orbtest-cron-foreign";
    vm.exec("造文件", &format!("printf '# 别人的\\nSHELL=/bin/sh\\n0 1 * * * root echo a\\\\%% b >/dev/null\\n30 2 * * * nobody id -un > /tmp/orbtest-cron-who\\n' > {file}; chmod 644 {file}"));
    let jobs = parse_cron(&vm.sh(CRON_SCRIPT)).jobs;
    let a = jobs.iter().find(|j| j.source == file && j.user == "root").unwrap_or_else(|| panic!("{jobs:?}")).clone();
    let b = jobs.iter().find(|j| j.source == file && j.user == "nobody").unwrap().clone();
    // 以 job 的方式执行:脚本写文件,输入走标准输入(和界面里 Job 的执行方式一致)
    let run = |j: &crate::sysops::Job| -> (i32, String) {
        let inp = j.input.clone().unwrap_or_default();
        vm.run(&format!("cat > /tmp/orbtest-cron-job.sh <<'OTTER_EOF'\n{}\nOTTER_EOF\ncat > /tmp/orbtest-cron-in <<'OTTER_EOF'\n{}OTTER_EOF\nsh /tmp/orbtest-cron-job.sh < /tmp/orbtest-cron-in", j.script, inp))
    };
    // 改:第一行的时间,用户字段保留,别的行不动
    let j = crate::sysops::cron_file_replace_job("修改任务", file, &a.raw, &format!("5 6 * * * {} {}", a.user, a.cmd)).unwrap();
    assert_eq!(run(&j).0, 0);
    let text = vm.sh(&format!("cat {file}"));
    assert!(text.contains("5 6 * * * root echo a\\% b") && text.contains("# 别人的") && text.contains("SHELL=/bin/sh") && text.contains("30 2 * * * nobody"), "{text}");
    assert_eq!(vm.sh(&format!("stat -c %a {file}")).trim(), "644");
    // 旧行已经不在:再按旧内容改要报错,文件不变
    let before = vm.sh(&format!("cat {file}"));
    let (c, o) = run(&j);
    assert_ne!(c, 0, "{o}");
    assert_eq!(vm.sh(&format!("cat {file}")), before);
    // 立即运行:以 nobody 身份
    let r = crate::sysops::cron_run_job(&b.cmd, true, Some(&b.user));
    let (c, o) = run(&r);
    assert_eq!(c, 0, "{o}");
    assert_eq!(vm.sh("cat /tmp/orbtest-cron-who").trim(), "nobody");
    // 删:只少一行
    let a2 = parse_cron(&vm.sh(CRON_SCRIPT)).jobs.into_iter().find(|j| j.source == file && j.user == "root").unwrap();
    let j = crate::sysops::cron_file_replace_job("删除任务", file, &a2.raw, "").unwrap();
    assert_eq!(run(&j).0, 0);
    let left = parse_cron(&vm.sh(CRON_SCRIPT)).jobs.into_iter().filter(|j| j.source == file).collect::<Vec<_>>();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].user, "nobody");
    vm.exec("清理", &format!("rm -f {file} /tmp/orbtest-cron-*"));
}
per_distro!(system_cron_edit, sys_edit);

/// cron 守护进程真的在跑、真的会执行 /etc/cron.d 里的文件(等一分钟,慢用例)
fn cron_fires(d: Distro) {
    let vm = vm(d);
    let ins = install("fire.sh", "#!/bin/sh\ndate +%s > /tmp/orbtest-cron-fired\n", "/etc/cron.d/otter-orbtest-fire", "* * * * *", "@@BIN@@/fire.sh").unwrap();
    vm.exec("装每分钟任务", &ins);
    let svc = vm.sh("systemctl is-active cron crond 2>/dev/null | grep -c '^active$'");
    assert_eq!(svc.trim(), "1", "cron 守护进程没在跑");
    let t = std::time::Instant::now();
    loop {
        if vm.sh("cat /tmp/orbtest-cron-fired 2>/dev/null").trim().parse::<u64>().is_ok() {
            break;
        }
        assert!(t.elapsed().as_secs() < 100, "100 秒内 cron 没有触发");
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    vm.exec("清理", "rm -f /etc/cron.d/otter-orbtest-fire");
}

distros!(fires, cron_fires, gate_slow, ALL);

/// 后台脚本同步:旧版脚本换成新版,任务行不变;扫描后任务被改/删就不动;上次中断留下的半截临时文件不碍事
fn script_sync(d: Distro) {
    use crate::dbinst::{self, DbKind};
    use crate::scriptsync as ss;
    let vm = vm(d);
    let old = |s: &str| s.lines().filter(|l| !l.starts_with("# otter:script layout")).map(|l| format!("{l}\n")).collect::<String>();
    let o = PruneOpts { containers: true, days: 3, ..Default::default() };
    let prune_path = format!("{BIN}/prune-ab12cd.sh");
    vm.exec("装旧版清理任务", &install("prune-ab12cd.sh", &old(&prune_script(&o).unwrap()), &prune_crond("ab12cd"), "0 4 * * 0", &prune_cmd("@@BIN@@", "ab12cd", &o)).unwrap());
    let dbs = vec!["shop".to_string()];
    let bin = format!("{}/bin", crate::srvdata::DB);
    let body = old(&DbKind::Mariadb.sched_script("my.db", "ef34ab", &dbs, 5, None).unwrap());
    vm.exec("装旧版备份任务", &dbinst::sched_install_root("my.db", "ef34ab", &body, "30 2 * * *", &dbinst::sched_cmd("@@BIN@@", "my.db", "ef34ab", &dbs, 5, None)).unwrap());
    vm.exec("装旧版续期脚本", &format!("mkdir -p /opt/otter/websites/bin; printf '#!/bin/sh\\n# managed by otter (layout 2)\\n' >{r}; chmod 755 {r}; echo half >{r}.tmp", r = crate::web::RENEW_SH));
    let crons = "cat /etc/cron.d/otter-docker-prune-* /etc/cron.d/otter-db-backup-*";
    let before = vm.sh(crons);

    let plan = ss::plan(&ss::parse_scan(&vm.sh(&ss::scan_script())), true);
    assert_eq!((plan.updates.len(), plan.skipped.len()), (3, 0), "{:?}", plan.skipped);
    let apply = ss::apply_script(&plan.updates).unwrap();

    // 扫描之后清理脚本被改、备份任务被删:这两个不能动
    vm.exec("扫描后改动", &format!("echo '# edited' >>{prune_path}; rm -f /etc/cron.d/otter-db-backup-my-db-ef34ab {bin}/backup-my.db-ef34ab.sh"));
    let out = vm.exec("应用", &apply);
    assert_eq!(out.matches("这次不动").count(), 2, "{out}");
    assert!(out.contains("已更新 renew.sh"), "{out}");
    assert!(vm.sh(&format!("cat {prune_path}")).contains("# edited"));
    assert_eq!(vm.sh(&format!("ls {bin}/backup-my.db-ef34ab.sh 2>/dev/null; true")).trim(), "", "删掉的任务不能被写回来");

    // 下次连接接着换
    let plan = ss::plan(&ss::parse_scan(&vm.sh(&ss::scan_script())), true);
    assert_eq!(plan.updates.len(), 1, "{:?}", plan.skipped);
    vm.exec("再应用", &ss::apply_script(&plan.updates).unwrap());
    let s = vm.sh(&format!("cat {prune_path}; stat -c %a {prune_path} {r}; ls {BIN} /opt/otter/websites/bin", r = crate::web::RENEW_SH));
    assert!(s.contains("# otter:script layout") && s.contains("700\n755") && !s.contains(".tmp"), "{s}");
    assert!(before.contains(vm.sh("cat /etc/cron.d/otter-docker-prune-*").trim()), "任务行不能变");
    assert!(ss::plan(&ss::parse_scan(&vm.sh(&ss::scan_script())), true).updates.is_empty(), "换完不该再换");
}
per_distro!(script_sync_task, script_sync);

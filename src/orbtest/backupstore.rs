//! 备份存储的真机用例:把内嵌的 otter-helper 推到虚拟机、写凭据、对宿主机上的 S3 兼容服务(rustfs 容器 `otter-s3`,
//! 端口 19000,AK testak / SK testsecret123)做检测;PostgreSQL 手动备份 + 定时备份上传、失败重试、远端清理只动自己任务的文件。
//! 需要先在宿主机起:`docker run -d --name otter-s3 -p 19000:9000 -e RUSTFS_ACCESS_KEY=testak -e RUSTFS_SECRET_KEY=testsecret123 rustfs/rustfs`。

use super::harness::{Distro, Vm};
use crate::backupstore::*;
use crate::dbinst::*;
use crate::store::BackupStoreRow;

const AK: &str = "testak";
const SK: &str = "testsecret123";
const BUCKET: &str = "otter-orbtest";
const CTR: &str = "orbtest-pg";
const SID: i64 = 7;

/// 带 stdin 的脚本:像 App 的 `host_run_in` 一样把 stdin 喂给脚本
fn with_stdin(script: &str, input: &str) -> String {
    format!("(\n{script}\n) <<'OTTER_STDIN'\n{input}\nOTTER_STDIN\n")
}

fn wait<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let t = std::time::Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed().as_secs() < secs, "等不到:{what}");
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn row(endpoint: &str, prefix: &str) -> BackupStoreRow {
    BackupStoreRow { id: SID, name: "orbtest".into(), endpoint: endpoint.into(), region: "us-east-1".into(), bucket: BUCKET.into(), prefix: prefix.into(), path_style: true, access_key: AK.into(), provider: "custom".into() }
}

fn backups(vm: &Vm) -> Backups {
    parse_backups(&vm.sh(&backup_list_script(CTR).unwrap()), "shop")
}

fn flow(d: Distro) {
    let vm = Vm::shared(d, "otter", "docker rm -f orbtest-pg >/dev/null 2>&1; rm -rf /opt/otter /etc/cron.d/otter-db-backup-*; true");
    let ip = vm.sh("getent ahostsv4 host.orb.internal | awk 'NR==1{print $1}'").trim().to_string();
    assert!(!ip.is_empty(), "虚拟机里解析不到 host.orb.internal");
    let endpoint = format!("http://{ip}:19000");
    // 建桶(已存在也行)
    vm.sh(&format!("curl -s -o /dev/null --aws-sigv4 aws:amz:us-east-1:s3 --user {AK}:{SK} -X PUT {endpoint}/{BUCKET}"));
    let st = row(&endpoint, d.key);

    // 目录、helper:没装 → 部署 → 版本对得上
    vm.exec("初始化目录", &crate::srvdata::init_script());
    let (arch, os, ver) = parse_probe(&vm.exec("探测", &probe_script()));
    assert_eq!(os, "Linux");
    assert!(!version_ok(&ver), "还没装就不该对得上:{ver}");
    let gz = helper_gz(&arch).unwrap_or_else(|| panic!("内嵌的 helper 没有 {arch}:先跑 scripts/build-helper.sh 再构建"));
    vm.exec("部署 helper", &with_stdin(&deploy_script(), &crate::srvdata::b64(gz)));
    let (_, _, ver) = parse_probe(&vm.sh(&probe_script()));
    assert!(version_ok(&ver), "{ver}");
    let perm = vm.sh(&format!("stat -c '%a %U' {} {}", crate::srvdata::HELPER, crate::srvdata::SECRETS));
    assert!(perm.starts_with("755 root"), "{perm}");

    // 写凭据 + 检测;文件 600,目录 700;命令行和脚本里没有密钥
    let o = vm.exec("写凭据并检测", &with_stdin(&write_env_script(SID, true), &env_content(&st, SK)));
    assert!(o.contains("OK"), "{o}");
    let perm = vm.sh(&format!("stat -c '%a' {} {}", crate::srvdata::SECRETS, crate::srvdata::storage_env(&SID.to_string())));
    assert_eq!(perm.split_whitespace().collect::<Vec<_>>(), ["700", "600"], "{perm}");
    assert!(!write_env_script(SID, true).contains(SK));

    // 数据库
    vm.pull("postgres:16-alpine");
    vm.exec("起容器", &format!("docker run -d --name {CTR} -e POSTGRES_PASSWORD=Orbtest-pw-1 postgres:16-alpine 2>&1 | tail -1"));
    let k = DbKind::Postgres;
    let rem = Remote::database(SID, "10.9.8.7", k.remote_dir(), CTR).unwrap();
    let sql = |q: &str| vm.run(&format!("docker exec -i {CTR} sh -c {} <<'OTSQL'\n{q}\nOTSQL\n", crate::sysops::quote(k.client_script())));
    wait("数据库就绪", 120, || (sql("select 1;").0 == 0).then_some(()));
    assert_eq!(sql(&k.create_db_sql("shop", "").unwrap()).0, 0);
    assert_eq!(sql("\\c shop\ncreate table t(id int); insert into t values (1),(2);").0, 0);

    // 手动备份 + 上传
    let o = vm.exec("备份并上传", &k.backup_script(CTR, "shop", Some(&rem)).unwrap());
    assert!(o.contains("started"), "{o}");
    let b = wait("上传完成", 90, || Some(backups(&vm)).filter(|b| b.running.is_empty() && b.files.first().is_some_and(|f| matches!(f.up, Some(UpState::Ok(_) | UpState::Fail(_))))));
    let f = b.files[0].clone();
    assert!(matches!(f.up, Some(UpState::Ok(n)) if n == f.size), "上传状态应是成功且大小一致:{f:?}");
    let remote = vm.sh(&format!("{} list --store {SID} {}/shop/", crate::srvdata::HELPER, rem.base));
    assert!(remote.contains(&f.name) && remote.contains("OK 1"), "{remote}");
    // 取回来内容一致
    let o = vm.exec("下载校验", &format!("H={}; $H download --store {SID} {}/shop/{} /tmp/dl.dump && cmp /tmp/dl.dump /opt/otter/databases/backups/{CTR}/{} && echo SAME", crate::srvdata::HELPER, rem.base, f.name, f.name));
    assert!(o.contains("SAME"), "{o}");

    // 凭据坏了 → 失败有原因、本地文件还在;修好后重试成功
    let bad = env_content(&st, "wrong-secret");
    vm.exec("写坏凭据", &with_stdin(&write_env_script(SID, false), &bad));
    vm.exec("重传", &upload_one_script(&rem, CTR, &f.name).unwrap());
    let b = wait("失败状态", 60, || Some(backups(&vm)).filter(|b| b.files.first().is_some_and(|f| matches!(f.up, Some(UpState::Fail(_))))));
    assert!(matches!(&b.files[0].up, Some(UpState::Fail(m)) if !m.is_empty()), "{:?}", b.files[0]);
    assert!(b.files[0].size > 0);
    vm.exec("写好凭据", &with_stdin(&write_env_script(SID, false), &env_content(&st, SK)));
    vm.exec("重试上传", &upload_one_script(&rem, CTR, &f.name).unwrap());
    wait("重试成功", 60, || Some(backups(&vm)).filter(|b| matches!(b.files.first().and_then(|f| f.up.clone()), Some(UpState::Ok(_)))));
    assert!(upload_one_script(&rem, CTR, "../x").is_err());

    // 定时备份:保留 1 份,跑三次(间隔 2 秒让修改时间不同),远端只剩 1 份定时 + 手动那份
    let id = "ab12cd";
    let dbs = vec!["shop".to_string()];
    let body = k.sched_script(CTR, id, &dbs, 1, Some(&rem)).unwrap();
    let cmd = sched_cmd("@@BIN@@", CTR, id, &dbs, 1, Some(SID));
    vm.exec("装任务", &sched_install_root(CTR, id, &body, "0 3 * * *", &cmd).unwrap());
    let script = format!("{}/bin/{}", crate::srvdata::DB, sched_script_name(CTR, id));
    for _ in 0..3 {
        vm.exec("跑定时备份", &format!("sh {script}"));
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let remote = vm.sh(&format!("{} list --store {SID} {}/shop/", crate::srvdata::HELPER, rem.base));
    let auto = remote.lines().filter(|l| l.contains(&format!("-{id}."))).count();
    assert_eq!(auto, 1, "远端应只留 1 份定时备份:\n{remote}");
    assert!(remote.contains(&f.name), "手动备份不该被清理:\n{remote}");
    let log = vm.sh(&format!("cat {}/backups/{CTR}/.schedule.log", crate::srvdata::DB));
    assert!(log.contains("已上传到备份存储") && !log.contains("上传失败"), "{log}");

    // 删凭据后定时备份仍能备份本地,只是上传失败并记日志
    vm.exec("删凭据", &remove_env_script(SID));
    let (code, _) = vm.run(&format!("sh {script}"));
    assert_ne!(code, 0, "上传失败时脚本应返回非 0");
    assert!(vm.sh(&format!("cat {}/backups/{CTR}/.schedule.log", crate::srvdata::DB)).contains("上传失败"));

    vm.exec("清理", &format!("docker rm -f {CTR}; {} prune --store {SID} --prefix {}/ --keep 1 >/dev/null 2>&1; true", crate::srvdata::HELPER, rem.base.split('/').next().unwrap()));
}

per_distro!(backup_store_flow, flow);

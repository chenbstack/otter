//! otter-helper `state read` / `state write` 和写前哈希校验的真机用例(决策 0019):白名单、秘密只报存在、
//! 符号链接不跟随、普通用户读不到收紧后的目录、没有 openssl 也能读证书、`--expect` 冲突、脚本里的写前校验、权限修复。
//! 用测试版 helper(同 acme 用例):先 `HELPER_TEST=1 scripts/build-helper.sh`。

use super::harness::{Distro, Vm};

const H: &str = "/opt/otter/bin/otter-helper";
const W: &str = "/opt/otter/websites";

const RESET: &str = "rm -rf /opt/otter /tmp/statetest; true";

fn flow(d: Distro) {
    let vm = Vm::shared(d, "state", RESET);
    let arch = vm.sh("uname -m").trim().to_string();
    let gz = crate::srvdata::b64(&super::acme::helper_binary(&arch));
    vm.exec("推送 helper", &format!("mkdir -p /opt/otter/bin && printf %s '{gz}' | base64 -d | gunzip > {H} && chmod 755 {H} && {H} version"));
    let v = vm.sh(&format!("{H} version"));
    assert!(v.contains("api=6"), "{v}");

    // 铺数据:账号索引、秘密、证书(真 openssl 生成)、站点配置、防火墙配置
    vm.exec(
        "铺数据",
        &format!(
            r#"set -e
mkdir -p {W}/accounts {W}/secrets/dns {W}/secrets/acme/le1 {W}/certs/a.test {W}/conf/conf.d /opt/otter/firewall /opt/otter/secrets
echo '[{{"id":"le1","ca":"letsencrypt","email":"me@x.org"}}]' > {W}/accounts/acme.json
echo 'TOKEN=hunter2-secret' > {W}/secrets/dns/cf.env
echo 'KEY=hunter2-secret' > {W}/secrets/acme/le1/account.key
echo 'S3=hunter2-secret' > /opt/otter/secrets/storage-1.env
echo '{{"source":"upload","main":"a.test","domains":["a.test"]}}' > {W}/certs/a.test/meta.json
openssl req -x509 -newkey rsa:2048 -nodes -keyout {W}/certs/a.test/privkey.pem -out {W}/certs/a.test/fullchain.pem -days 30 -subj '/CN=a.test' -addext 'subjectAltName=DNS:a.test,DNS:*.b.test' 2>/dev/null
echo 'server {{ listen 80; }}' > {W}/conf/conf.d/a.conf
echo 'x' > {W}/conf/conf.d/b.conf.off
echo 'nft' > /opt/otter/firewall/nftables.conf
ln -s /etc/shadow {W}/conf/conf.d/evil.conf
chmod 755 {W}/accounts {W}/certs /opt/otter/firewall; chmod 644 {W}/accounts/acme.json
"#
        ),
    );

    // 1. root 读:有哈希、有内容;秘密只报存在;符号链接不跟随
    let o = vm.exec("root 读", &format!("{H} state read websites.accounts websites.certs websites.conf firewall secrets.storage layout"));
    assert!(o.contains("\"sha256\"") && o.contains("me@x.org"), "{o}");
    assert!(!o.contains("hunter2"), "秘密内容不能出现:{o}");
    assert!(o.contains("secrets/dns/cf.env") && o.contains("\"exists\":true"), "{o}");
    assert!(o.contains("storage-1.env"), "{o}");
    assert!(!o.contains("root:") && !o.contains("evil.conf\",\"sha256"), "不能读到符号链接指向的文件:{o}");
    assert!(!o.contains("PRIVATE KEY"), "{o}");

    // 2. 没有 openssl 也能读证书(到期、SAN、颁发者由 helper 自己解析)
    let o = vm.sh(&format!("mv $(command -v openssl) /tmp/openssl.bak; {H} state read websites.certs; mv /tmp/openssl.bak $(dirname $(command -v openssl 2>/dev/null || echo /usr/bin/x))/openssl 2>/dev/null; true"));
    assert!(o.contains("\"not_after\":") && o.contains("a.test") && o.contains("*.b.test") && o.contains("\"issuer\":\"a.test\""), "{o}");
    vm.sh("command -v openssl >/dev/null || mv /tmp/openssl.bak /usr/bin/openssl; true");

    // 3. 白名单:不认识的种类、带路径的种类都拒绝;参数名过校验
    let o = vm.sh(&format!("{H} state read ../etc/passwd websites.certs:x 'databases.dests:../x' databases.dests"));
    assert_eq!(o.matches("\"err\"").count(), 4, "{o}");

    // 4. 普通用户:收紧后的目录读不到(EACCES),读不到秘密
    vm.exec("收紧", &crate::srvdata::fix_index_perms());
    let modes = vm.sh(&format!("stat -c %a {W}/accounts {W}/certs /opt/otter/firewall {W}/accounts/acme.json {W}/certs/a.test/meta.json"));
    assert_eq!(modes.split_whitespace().collect::<Vec<_>>(), ["750", "750", "750", "640", "640"], "{modes}");
    let o = vm.sh(&format!("su -s /bin/sh nobody -c '{H} state read websites.accounts websites.certs firewall' 2>&1"));
    assert!(o.contains("EACCES") && !o.contains("me@x.org") && !o.contains("hunter2"), "{o}");
    // 体检不再报索引权限
    let o = vm.sh(&crate::srvdata::index_perm_check());
    assert!(!o.contains("index "), "{o}");

    // App 的扫描脚本:经 helper 读到(via_helper),站点、证书(不靠 openssl)、账号都解析得出来;防火墙同理
    let st = crate::web::parse_state(&vm.exec("网站扫描", &crate::web::state_script()));
    assert!(st.via_helper && st.hashes.contains_key("websites/accounts/acme.json"), "{:?}", st.hashes);
    assert_eq!(st.acme.len(), 1);
    assert!(st.sites.iter().any(|s| s.file == "a.conf" && s.sha256.is_some()), "{:?}", st.sites.iter().map(|s| &s.file).collect::<Vec<_>>());
    assert!(!st.sites.iter().any(|s| s.file == "evil.conf"), "符号链接的站点不能读");
    assert_eq!(st.certs.len(), 1);
    assert!(st.certs[0].domains.contains(&"*.b.test".to_string()) && st.certs[0].not_after.is_some(), "{:?}", st.certs[0]);
    let fw = crate::firewall::parse(&vm.exec("防火墙读取", crate::firewall::READ_SCRIPT));
    assert!(fw.via_helper && fw.hashes.contains_key("firewall/nftables.conf"), "{:?}", fw.hashes);

    // 5. state write:新建 none、冲突 7、正确哈希成功、白名单外 2、写秘密 2
    let (c, o) = vm.run(&format!("printf 'one' | {H} state write websites.conf websites/conf/conf.d/n.conf --expect none"));
    assert_eq!(c, 0, "{o}");
    let h1 = o.trim().strip_prefix("OK ").unwrap_or("").to_string();
    let (c, o) = vm.run(&format!("printf 'x' | {H} state write websites.conf websites/conf/conf.d/n.conf --expect none 2>&1"));
    assert_eq!(c, 7, "{o}");
    assert!(o.contains(&h1), "冲突要带当前哈希:{o}");
    let (c, _) = vm.run(&format!("printf 'two' | {H} state write websites.conf websites/conf/conf.d/n.conf --expect {h1}"));
    assert_eq!(c, 0);
    assert_eq!(vm.sh(&format!("cat {W}/conf/conf.d/n.conf")), "two");
    let (c, _) = vm.run(&format!("printf 'x' | {H} state write websites.accounts websites/secrets/dns/cf.env --expect none 2>&1"));
    assert_eq!(c, 2);
    let (c, _) = vm.run(&format!("printf 'x' | {H} state write layout /etc/passwd --expect none 2>&1"));
    assert_eq!(c, 2);
    assert_eq!(vm.sh(&format!("grep -c hunter2 {W}/secrets/dns/cf.env")).trim(), "1");

    // 6. 脚本里的写前校验(App 的站点保存用):哈希对得上放行,文件被改后输出 ERR:CONFLICT
    let h = vm.sh(&format!("sha256sum {W}/conf/conf.d/a.conf | cut -d' ' -f1")).trim().to_string();
    let guard = |hash: &str| crate::srvdata::with_guards("echo first\necho OK\n".into(), &[(format!("{W}/conf/conf.d/a.conf"), hash.to_string())]);
    let o = vm.sh(&guard(&h));
    assert!(o.contains("OK"), "{o}");
    vm.sh(&format!("echo changed >> {W}/conf/conf.d/a.conf"));
    let o = vm.sh(&guard(&h));
    assert!(o.contains("ERR:CONFLICT:a.conf") && !o.contains("first"), "{o}");

    vm.exec("清理", RESET);
    // 同一台虚拟机、同一个 /opt/otter,不能并行,所以接在后面跑
    tools(&vm);
}

/// 证书检查、自签、htpasswd、备份清单(决策 0020):对照服务器上真实的 openssl,以及 App 的脚本在服务器上跑
fn tools(vm: &Vm) {
    let arch = vm.sh("uname -m").trim().to_string();
    let gz = crate::srvdata::b64(&super::acme::helper_binary(&arch));
    vm.exec("推送 helper", &format!("mkdir -p /opt/otter/bin && printf %s '{gz}' | base64 -d | gunzip > {H} && chmod 755 {H}"));
    vm.exec("准备", "mkdir -p /tmp/statetest && cd /tmp/statetest && openssl req -x509 -newkey rsa:2048 -nodes -keyout rsa.key -out rsa.crt -days 30 -subj /CN=r.test 2>/dev/null && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout ec.key -out ec.crt -days 30 -subj /CN=e.test 2>/dev/null && openssl req -x509 -newkey rsa:2048 -nodes -keyout old.key -out old.crt -days 1 -subj /CN=o.test 2>/dev/null && openssl pkey -in rsa.key -traditional -out rsa1.key && openssl pkey -in ec.key -traditional -out ec1.key");

    // 1. 配对:PKCS#8、传统 PKCS#1、SEC1 都认;换一把不配
    for (c, k) in [("rsa.crt", "rsa.key"), ("rsa.crt", "rsa1.key"), ("ec.crt", "ec.key"), ("ec.crt", "ec1.key")] {
        let o = vm.sh(&format!("cd /tmp/statetest && {H} cert check --cert {c} --key {k}"));
        assert!(o.starts_with("OK ") && o.contains(" yes no"), "{c} {k}: {o}");
    }
    let o = vm.sh(&format!("cd /tmp/statetest && {H} cert check --cert rsa.crt --key ec.key; {H} cert check --cert ec.crt --key rsa1.key"));
    assert_eq!(o.matches(" no no").count(), 2, "{o}");
    let (c, o) = vm.run(&format!("echo hello > /tmp/statetest/bad.pem; {H} cert check --cert /tmp/statetest/bad.pem 2>&1"));
    assert_eq!(c, 4, "{o}");

    // 2. 自签证书:openssl 能解析、SAN 和 CN 对、未过期;和私钥配对
    vm.exec("自签", &format!("rm -rf /tmp/statetest/ss && mkdir /tmp/statetest/ss && {H} cert selfsign --domains a.test,*.a.test --days 30 --out /tmp/statetest/ss"));
    let o = vm.sh("cd /tmp/statetest/ss && openssl x509 -in fullchain.pem -noout -text -checkend 0; stat -c %a privkey.pem fullchain.pem");
    assert!(o.contains("DNS:a.test") && o.contains("DNS:*.a.test") && o.contains("CN") && o.contains("will not expire"), "{o}");
    assert!(o.contains("600") && o.contains("644"), "{o}");
    assert!(vm.sh(&format!("{H} cert check --cert /tmp/statetest/ss/fullchain.pem --key /tmp/statetest/ss/privkey.pem")).contains(" yes no a.test,*.a.test"));
    let o = vm.sh("cd /tmp/statetest/ss && openssl verify -CAfile fullchain.pem fullchain.pem 2>&1");
    assert!(o.contains("OK"), "{o}");

    // 3. htpasswd:openssl 能校验 helper 生成的哈希
    let h = vm.sh(&format!("printf %s 'p@ss wörd' | {H} htpasswd")).trim().to_string();
    assert!(h.starts_with("$apr1$"), "{h}");
    let salt = h.split('$').nth(2).unwrap();
    let want = vm.sh(&format!("printf %s 'p@ss wörd' | openssl passwd -apr1 -salt '{salt}' -stdin")).trim().to_string();
    assert_eq!(h, want);

    // 4. App 的上传脚本:有 helper 时不用 openssl(把 openssl 藏起来也能过),好证书落盘、不配/过期/损坏被拒
    let run_upload = |name: &str, cert: &str, key: &str| -> String {
        let cert_pem = vm.sh(&format!("cat /tmp/statetest/{cert}"));
        let key_pem = vm.sh(&format!("cat /tmp/statetest/{key}"));
        let sc = crate::web::cert_upload_script(name, &cert_pem, &key_pem, true).unwrap();
        vm.sh(&format!("mkdir -p /opt/otter/websites/certs /opt/otter/websites/conf/conf.d; {}", sc))
    };
    vm.sh("mv $(command -v openssl) /tmp/openssl.bak");
    let ok = run_upload("up1", "rsa.crt", "rsa1.key");
    let mismatch = run_upload("up2", "rsa.crt", "ec.key");
    let ec = run_upload("up3", "ec.crt", "ec.key");
    vm.sh("command -v openssl >/dev/null || mv /tmp/openssl.bak /usr/bin/openssl; true");
    assert!(ok.contains("OK") || !ok.contains("ERR:"), "{ok}");
    assert!(mismatch.contains("ERR:私钥和证书不匹配"), "{mismatch}");
    assert!(ec.contains("OK") || !ec.contains("ERR:"), "{ec}");
    assert!(vm.sh("ls /opt/otter/websites/certs").contains("up1"));
    assert!(!vm.sh("ls /opt/otter/websites/certs").contains("up2"));

    // 4b. state hash:和 sha256sum 同值,不存在是 none,白名单外退出码 2
    vm.exec("铺文件", &format!("mkdir -p {W}/conf/conf.d; echo hi > {W}/conf/conf.d/h.conf"));
    let a = vm.sh(&format!("{H} state hash {W}/conf/conf.d/h.conf")).trim().to_string();
    assert_eq!(a, vm.sh(&format!("sha256sum {W}/conf/conf.d/h.conf | cut -d' ' -f1")).trim());
    assert_eq!(vm.sh(&format!("{H} state hash {W}/conf/conf.d/nope.conf")).trim(), "none");
    let (c, _) = vm.run(&format!("{H} state hash /etc/passwd 2>&1"));
    assert_eq!(c, 2);

    // 5. 备份清单:和 shell 循环列出的内容一致
    vm.exec("备份目录", "D=/opt/otter/databases/backups/db1; mkdir -p $D && cd $D && echo xx > shop_20260101-101010.dump && echo y > shop_20260102-101010.dump.part && printf 'a\\nboom\\n' > shop_20260103-101010.dump.fail && echo running > .restore-shop && echo s3:1:2 > .upload-shop_20260101-101010.dump && echo none > .dest-shop");
    let sc = crate::dbinst::backup_list_script("db1").unwrap();
    let via_helper = crate::dbinst::parse_backups(&vm.sh(&sc), "shop");
    vm.sh(&format!("mv {H} {H}.off"));
    let via_shell = crate::dbinst::parse_backups(&vm.sh(&sc), "shop");
    vm.sh(&format!("mv {H}.off {H}"));
    assert!(via_helper.via_helper && !via_shell.via_helper);
    assert_eq!(via_helper.files.len(), 1);
    assert_eq!(via_helper.files[0].name, via_shell.files[0].name);
    assert_eq!(via_helper.files[0].size, via_shell.files[0].size);
    assert_eq!(via_helper.running, via_shell.running);
    assert_eq!(via_helper.failed, via_shell.failed);
    assert_eq!(via_helper.restore, via_shell.restore);
    assert_eq!(via_helper.dest, via_shell.dest);

    vm.exec("清理", "rm -rf /opt/otter /tmp/statetest /tmp/openssl.bak; true");
}

per_distro!(state_flow, flow);


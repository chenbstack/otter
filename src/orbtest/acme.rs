//! 证书申请与续期(otter-helper 的 `acme` / `cert` 子命令)的真机用例:在虚拟机里起 Pebble(测试用 ACME CA)和
//! challtestsrv(假 DNS),HTTP-01、泛域名 DNS-01、续期、旧格式账号自动换新、失败路径。
//! 需要测试版 helper(带 `test-dns` 特性,不会编进 App):先 `HELPER_TEST=1 scripts/build-helper.sh`。
//! 镜像 `ghcr.io/letsencrypt/pebble`、`pebble-challtestsrv`、`busybox` 由宿主机的 Docker 拉取(虚拟机里 `docker pull`)。

use super::harness::{Distro, Vm};

const H: &str = "/opt/otter/bin/otter-helper";
const T: &str = "/tmp/acmetest";
const WORK: &str = "/opt/otter/websites";
/// 每个命令都带:Pebble 的目录、它的根证书、DNS 只等 1 秒、数据目录
const NET: &str = "--directory https://localhost:14000/dir --ca-file /tmp/acmetest/pebble.pem --work /opt/otter/websites --dns-wait 1";

const RESET: &str = r#"
docker rm -f otter-pebble otter-challtest otter-webroot >/dev/null 2>&1
rm -rf /opt/otter /tmp/acmetest
true
"#;

pub(super) fn helper_binary(arch: &str) -> Vec<u8> {
    use std::io::Write;
    let a = if arch == "x86_64" { "x86_64" } else { "aarch64" };
    let p = format!("{}/target/helper-test/{a}/otter-helper", env!("CARGO_MANIFEST_DIR"));
    let bin = std::fs::read(&p).unwrap_or_else(|_| panic!("没有测试版 helper {p}:先跑 HELPER_TEST=1 scripts/build-helper.sh"));
    let mut e = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    e.write_all(&bin).unwrap();
    e.finish().unwrap()
}

fn setup(vm: &Vm) {
    for i in ["ghcr.io/letsencrypt/pebble:latest", "ghcr.io/letsencrypt/pebble-challtestsrv:latest", "busybox:stable"] {
        vm.pull(i);
    }
    let arch = vm.sh("uname -m").trim().to_string();
    let gz = crate::srvdata::b64(&helper_binary(&arch));
    vm.exec("推送 helper", &format!("mkdir -p /opt/otter/bin {T}/web {T}/other {WORK}/secrets/dns {WORK}/accounts && printf %s '{gz}' | base64 -d | gunzip > {H} && chmod 755 {H} && {H} version"));
    vm.exec(
        "起 Pebble 和假 DNS",
        &format!(
            r#"docker run -d --name otter-challtest --net host ghcr.io/letsencrypt/pebble-challtestsrv:latest -http01 "" -https01 "" -tlsalpn01 "" -management :8055 >/dev/null
docker run -d --name otter-pebble --net host -e PEBBLE_VA_NOSLEEP=1 ghcr.io/letsencrypt/pebble:latest -config /test/config/pebble-config.json -dnsserver 127.0.0.1:8053 >/dev/null
docker run -d --name otter-webroot --net host -v {T}/web:/web busybox:stable httpd -f -p 5002 -h /web >/dev/null
docker cp otter-pebble:/test/certs/pebble.minica.pem {T}/pebble.pem
for i in $(seq 1 30); do curl -sk https://localhost:14000/dir >/dev/null && break; sleep 1; done
curl -sk https://localhost:14000/dir | head -c 80; echo
echo CHALLTESTSRV=http://127.0.0.1:8055 > {WORK}/secrets/dns/test.env; chmod 600 {WORK}/secrets/dns/test.env
"#
        ),
    );
}

fn pubkey_match(vm: &Vm, dir: &str) -> bool {
    let o = vm.sh(&format!("a=$(openssl x509 -in {dir}/fullchain.pem -noout -pubkey | md5sum); b=$(openssl pkey -in {dir}/privkey.pem -pubout | md5sum); [ \"$a\" = \"$b\" ] && echo MATCH"));
    o.contains("MATCH")
}

fn flow(d: Distro) {
    let vm = Vm::shared(d, "acme", RESET);
    setup(&vm);

    // 1. HTTP-01:单域名;验证文件事后清理;文件权限;账号 700/600
    let o = vm.exec("HTTP-01 签发", &format!("{H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains site.test --webroot {T}/web --out {T}/certs/site 2>&1"));
    assert!(o.contains("OK ") && o.contains("fullchain.pem"), "{o}");
    assert!(pubkey_match(&vm, &format!("{T}/certs/site")), "证书和私钥不配套");
    let modes = vm.sh(&format!("stat -c '%a' {T}/certs/site/privkey.pem {T}/certs/site/fullchain.pem {WORK}/secrets/acme/le-a {WORK}/secrets/acme/le-a/account.key"));
    assert_eq!(modes.split_whitespace().collect::<Vec<_>>(), ["600", "644", "700", "600"], "{modes}");
    assert_eq!(vm.sh(&format!("ls -A {T}/web/.well-known/acme-challenge 2>/dev/null | wc -l")).trim(), "0", "验证文件应已清理");
    let info = vm.sh(&format!("{H} cert info {T}/certs/site/fullchain.pem"));
    assert!(info.starts_with("OK 20") && info.contains("site.test"), "{info}");

    // 2. 泛域名 + 根域名,DNS-01(假 DNS),复用已有账号
    let o = vm.exec("DNS-01 泛域名", &format!("{H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains 'shop.test,*.shop.test' --dns test --out {T}/certs/shop 2>&1"));
    assert!(o.contains("OK "), "{o}");
    assert!(!o.contains("注册账号"), "已有账号不该重新注册:{o}");
    let info = vm.sh(&format!("{H} cert info {T}/certs/shop/fullchain.pem"));
    assert!(info.contains("shop.test,*.shop.test"), "{info}");
    assert!(pubkey_match(&vm, &format!("{T}/certs/shop")));

    // 3. 续期:只续「acme + auto + 快到期」的;Pebble 证书只有几天有效期,--within 100 算快到期
    let meta = |name: &str, doms: &str, auto: bool, method: &str, dns: &str| {
        format!("mkdir -p {T}/certs/{name}; cat > {T}/certs/{name}/meta.json <<'EOF'\n{{\"source\":\"acme\",\"main\":\"x\",\"domains\":[{doms}],\"acct\":\"le-a\",\"ca\":\"letsencrypt\",\"method\":\"{method}\",\"dns\":{dns},\"auto\":{auto}}}\nEOF\n")
    };
    vm.exec(
        "写 meta",
        &format!(
            "{}{}mkdir -p {T}/certs/up && echo '{{\"source\":\"upload\",\"auto\":false}}' > {T}/certs/up/meta.json\n",
            meta("site", "\"site.test\"", true, "http", "null"),
            meta("shop", "\"shop.test\",\"*.shop.test\"", true, "dns", "\"test\"")
        ),
    );
    let before = vm.sh(&format!("md5sum {T}/certs/site/fullchain.pem {T}/certs/shop/fullchain.pem"));
    let o = vm.exec("续期:都还早", &format!("{H} cert renew {NET} --certs {T}/certs --webroot {T}/web --within 1 2>&1"));
    assert!(o.contains("SKIP site") && o.contains("SKIP shop") && o.contains("OK renewed=0 failed=0"), "{o}");
    let o = vm.exec("续期:到期", &format!("{H} cert renew {NET} --certs {T}/certs --webroot {T}/web --within 100 2>&1"));
    assert!(o.contains("RENEWED site") && o.contains("RENEWED shop") && o.contains("OK renewed=2 failed=0"), "{o}");
    assert!(!o.contains("RENEWED up"), "{o}");
    let after = vm.sh(&format!("md5sum {T}/certs/site/fullchain.pem {T}/certs/shop/fullchain.pem"));
    assert_ne!(before, after, "证书文件应该换了");
    assert!(pubkey_match(&vm, &format!("{T}/certs/site")) && pubkey_match(&vm, &format!("{T}/certs/shop")));
    // auto=false 的不碰,--only 强制续
    vm.exec("改成不自动", &meta("site", "\"site.test\"", false, "http", "null"));
    let o = vm.exec("续期:不自动", &format!("{H} cert renew {NET} --certs {T}/certs --webroot {T}/web --within 100 2>&1"));
    assert!(o.contains("SKIP site 没开自动续期"), "{o}");
    let o = vm.exec("续期:--only", &format!("{H} cert renew {NET} --certs {T}/certs --webroot {T}/web --only site 2>&1"));
    assert!(o.contains("RENEWED site") && !o.contains("shop"), "{o}");

    // 4. 旧格式账号(acme.sh 留下的目录,没有 account.key):续期时按索引里的邮箱自动注册新账号
    vm.exec(
        "造旧账号",
        &format!("rm -f {WORK}/secrets/acme/le-a/account.*; mkdir -p {WORK}/secrets/acme/le-a/ca; echo 'ACCOUNT_EMAIL=old@example.org' > {WORK}/secrets/acme/le-a/account.conf\necho '[{{\"id\":\"le-a\",\"ca\":\"letsencrypt\",\"email\":\"a@example.org\"}}]' > {WORK}/accounts/acme.json\n{}", meta("site", "\"site.test\"", true, "http", "null")),
    );
    let o = vm.exec("续期:旧账号", &format!("{H} cert renew {NET} --certs {T}/certs --webroot {T}/web --only site 2>&1"));
    assert!(o.contains("注册账号 a@example.org") && o.contains("RENEWED site"), "{o}");
    assert!(vm.sh(&format!("cat {WORK}/secrets/acme/le-a/account.json")).contains("a@example.org"));
    assert!(vm.sh(&format!("ls {WORK}/secrets/acme/le-a")).contains("account.conf"), "旧文件不删");

    // 5. 失败路径:要有人话原因和对的退出码
    let (c, o) = vm.run(&format!("echo hi > {T}/afile; {H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains bad1.test --webroot {T}/afile --out {T}/certs/bad1 2>&1"));
    assert_eq!(c, 4, "{o}");
    assert!(o.contains("验证目录") && o.contains("不可写"), "{o}");
    assert!(vm.sh(&format!("ls {T}/certs/bad1 2>&1")).contains("No such file"), "失败不该留下证书文件");
    // 验证目录不是 80 端口实际提供的目录 → CA 验证失败(6)
    let (c, o) = vm.run(&format!("{H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains bad2.test --webroot {T}/other --out {T}/certs/bad2 2>&1"));
    assert_eq!(c, 6, "{o}");
    assert!(o.contains("域名验证失败") && o.contains("bad2.test"), "{o}");
    assert_eq!(vm.sh(&format!("ls -A {T}/other/.well-known/acme-challenge | wc -l")).trim(), "0", "失败后验证文件也要清理");
    // DNS 密钥文件缺失 → 5;DNS 服务连不上 → 3
    let (c, o) = vm.run(&format!("{H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains bad3.test --dns nope --out {T}/certs/bad3 2>&1"));
    assert_eq!(c, 5, "{o}");
    let (c, o) = vm.run(&format!("echo CHALLTESTSRV=http://127.0.0.1:1 > {WORK}/secrets/dns/down.env; {H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains bad4.test --dns down --out {T}/certs/bad4 2>&1"));
    assert_eq!(c, 3, "{o}");
    // 泛域名不能用 HTTP;不认识的 CA 在联网前就拒绝
    let (c, _) = vm.run(&format!("{H} cert issue {NET} --acct le-a --ca letsencrypt --email a@example.org --domains '*.x.test' --webroot {T}/web --out {T}/certs/bad5 2>&1"));
    assert_eq!(c, 2);
    let (c, _) = vm.run(&format!("{H} acme register {NET} --acct x --ca nope --email a@example.org 2>&1"));
    assert_eq!(c, 2);

    // 6. 单独注册账号
    let o = vm.exec("注册账号", &format!("{H} acme register {NET} --acct le-b --ca letsencrypt --email b@example.org 2>&1"));
    assert!(o.contains("OK le-b created"), "{o}");
    let o = vm.exec("再注册=已存在", &format!("{H} acme register {NET} --acct le-b --ca letsencrypt --email b@example.org 2>&1"));
    assert!(o.contains("OK le-b exists"), "{o}");

    // 7. 密钥不出现在进程命令行(DNS 密钥只在文件里)
    assert!(!vm.sh(&format!("grep -rl 'CHALLTEST[S]RV' /proc/*/cmdline 2>/dev/null | head -1")).contains("cmdline"));
    vm.exec("清理", RESET);
}

per_distro!(acme_flow, flow);

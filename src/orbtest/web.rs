//! 网站(OpenResty)的真机用例:安装长任务、读状态、静态站点和反向代理站点保存后真的能从宿主机访问、
//! 自签证书的 HTTPS、停用/启用、保存出错时事务回滚、卸载。端口用 18090/18443,不占 80/443。

use super::harness::{curl, Distro, Vm};
use crate::web::*;

const HTTP: u16 = 18090;
const HTTPS: u16 = 18443;

const RESET: &str = r#"
docker rm -f otter-openresty >/dev/null 2>&1
rm -rf /opt/otter /etc/cron.d/otter-websites
true
"#;

fn spec() -> InstallSpec {
    InstallSpec { http: HTTP, https: HTTPS, ..Default::default() }
}

fn listener(domain: &str, port: u16, cert: Option<&str>) -> Listener {
    Listener { domains: vec![domain.into()], port, cert: cert.map(String::from), force_https: false }
}

fn site(name: &str, kind: SiteKind, listeners: Vec<Listener>) -> SiteSpec {
    SiteSpec { name: name.into(), kind, listeners, ipv6: false, hsts: false, adv: Advanced::default() }
}

/// 带 Host 头访问(返回 "状态码\n正文");刚 reload 完连不上就重试几次
fn get(vm: &Vm, scheme: &str, port: u16, host: &str, path: &str) -> String {
    let mut r = String::new();
    for _ in 0..8 {
        r = vm.sh(&format!("rm -f /tmp/orbtest-body; curl -sk -m 5 -o /tmp/orbtest-body -w '%{{http_code}}' --resolve {host}:{port}:127.0.0.1 {scheme}://{host}:{port}{path}; echo; cat /tmp/orbtest-body 2>/dev/null"));
        if !r.starts_with("000") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    r
}

/// reload 是异步的(旧 worker 还会服务一小会儿):最多等 8 秒,直到访问结果满足条件
fn eventually(vm: &Vm, host: &str, want_backend: bool, why: &str) {
    for _ in 0..8 {
        if get(vm, "http", HTTP, host, "/").contains("Welcome to OpenResty") == want_backend {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    panic!("{why}");
}

fn install(vm: &Vm) {
    let body = install_job_script(&spec());
    let o = vm.exec("启动安装任务", &job_start_script(&body));
    assert!(parse_op(&o).is_ok(), "{o}");
    let t = std::time::Instant::now();
    loop {
        let p = parse_job_poll(&vm.sh(&job_poll_script(0)));
        if let Some(st) = p.status {
            assert_eq!(st, 0, "安装失败:\n{}", p.log);
            assert!(p.log.contains("OpenResty 已启动"), "{}", p.log);
            break;
        }
        assert!(t.elapsed().as_secs() < 240, "安装超时:\n{}", p.log);
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    vm.exec("清任务", &job_clear_script());
}

fn web(d: Distro) {
    let vm = Vm::shared(d, "otter", RESET);
    let t = spec().target();

    // 安装前:状态是未安装
    let st = parse_state(&vm.sh(&state_script()));
    assert!(!st.installed() && st.docker == "ok", "{:?}", st.docker);

    install(&vm);
    let st = parse_state(&vm.sh(&state_script()));
    assert!(st.running() && st.layout.is_some(), "安装后状态不对:{:?} {:?}", st.container, st.layout);
    assert_eq!(st.target.ports, (HTTP, HTTPS));
    assert!(st.default_conf.is_some() && st.nginx_conf.is_some());
    // 默认站点:没有匹配的域名时返回 404/444,而不是别的站点的内容
    let dflt = vm.sh(&format!("curl -s -m 5 -o /dev/null -w '%{{http_code}}' http://127.0.0.1:{HTTP}/"));
    assert!(matches!(dflt.trim(), "404" | "000" | "403"), "默认站点响应 {dflt}");

    // 静态站点:保存 → 宿主机真的访问到
    let s1 = site("a.test", SiteKind::Static { spa: false, index: false }, vec![listener("a.test", HTTP, None)]);
    let o = vm.exec("保存静态站点", &site_save_script(&s1, true, &t).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let r = get(&vm, "http", HTTP, "a.test", "/");
    assert!(r.starts_with("200") && r.contains("<h1>a.test</h1>"), "{r}");
    let ip = vm.ip();
    let c = curl(&ip, HTTP);
    assert!(matches!(c.as_str(), "000" | "404" | "403"), "从宿主机直接按 IP 访问应落到默认站点(拒绝),实际 {c}");

    // 反向代理站点:后端是另一个容器
    vm.exec("起后端", "docker rm -f orbtest-backend >/dev/null 2>&1; docker run -d --name orbtest-backend -p 127.0.0.1:18095:80 openresty/openresty:alpine >/dev/null; sleep 2");
    let s2 = site("b.test", SiteKind::Proxy { locations: vec![Location::new("/", Backend::Url("http://127.0.0.1:18095".into()))], upstreams: vec![] }, vec![listener("b.test", HTTP, None)]);
    let o = vm.exec("保存代理站点", &site_save_script(&s2, true, &t).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let r = get(&vm, "http", HTTP, "b.test", "/");
    assert!(r.starts_with("200") && r.contains("Welcome to OpenResty"), "代理没通:{r}");

    // 读回:两个站点都在,表单数据能还原
    let st = parse_state(&vm.sh(&state_script()));
    for (n, want) in [("a.test", &s1), ("b.test", &s2)] {
        let e = st.sites.iter().find(|e| e.file == format!("{n}.conf")).unwrap_or_else(|| panic!("读不到 {n}"));
        let raw = vm.sh(&format!("cat /opt/otter/websites/conf/conf.d/{n}.conf"));
        println!("[{n}] 直接 cat 读回 modified={:?};状态里 modified={}", parse_site(&raw).map(|p| p.1), e.modified);
        assert!(e.enabled && !e.modified, "{n}: enabled={} modified={} lost={:?}\n{}", e.enabled, e.modified, e.lost, e.text);
        assert_eq!(e.spec.as_ref().unwrap().kind, want.kind, "{n} 读回的类型不一致");
    }

    // 自签证书 + HTTPS
    let o = vm.exec("自签证书", &cert_self_script("a.test", &["a.test".to_string()], 30).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let st = parse_state(&vm.sh(&state_script()));
    let c = st.certs.iter().find(|c| c.name == "a.test").expect("没读到证书");
    assert!(c.covers("a.test") && c.days_left(now()).unwrap_or(0) >= 29, "{c:?}");
    let s1s = site("a.test", SiteKind::Static { spa: false, index: false }, vec![listener("a.test", HTTP, None), listener("a.test", HTTPS, Some("a.test"))]);
    let o = vm.exec("保存 HTTPS", &site_save_script(&s1s, true, &t).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let r = get(&vm, "https", HTTPS, "a.test", "/");
    assert!(r.starts_with("200") && r.contains("a.test"), "HTTPS 不通:{r}");

    // 编辑证书:重命名后站点配置同步、HTTPS 仍通;被占用的名字拒绝;替换文件(不配对的拒绝,配对的生效)
    let st = parse_state(&vm.sh(&state_script()));
    let o = vm.exec("改名撞名", &cert_self_script("other.test", &["other.test".to_string()], 30).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let o = vm.exec("重命名到已有名字", &cert_rename_script("a.test", "other.test", &st.sites, &t).unwrap());
    assert!(parse_op(&o).unwrap_err().contains("已经有"), "{o}");
    let o = vm.exec("重命名证书", &cert_rename_script("a.test", "a-cert.test", &st.sites, &t).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let r = get(&vm, "https", HTTPS, "a.test", "/");
    assert!(r.starts_with("200"), "改名后 HTTPS 不通:{r}");
    let st = parse_state(&vm.sh(&state_script()));
    assert!(st.certs.iter().all(|c| c.name != "a.test") && st.certs.iter().any(|c| c.name == "a-cert.test"));
    let e = st.sites.iter().find(|e| e.file == "a.test.conf").unwrap();
    assert!(!e.modified && e.spec.as_ref().unwrap().uses_cert("a-cert.test"), "改名后站点应仍是 Otter 生成的并指向新名字");
    let cert = vm.sh("cat /opt/otter/websites/certs/a-cert.test/fullchain.pem");
    let key = vm.sh("cat /opt/otter/websites/certs/a-cert.test/privkey.pem");
    let bad_key = vm.sh("openssl genrsa 2048 2>/dev/null");
    let o = vm.exec("替换成不配对的私钥", &cert_upload_script("a-cert.test", &cert, &bad_key, true).unwrap());
    assert!(parse_op(&o).unwrap_err().contains("不匹配"), "{o}");
    let o = vm.exec("替换文件", &cert_upload_script("a-cert.test", &cert, &key, true).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    assert!(get(&vm, "https", HTTPS, "a.test", "/").starts_with("200"), "替换文件后 HTTPS 不通");

    // 停用 → 访问不到;启用 → 恢复
    let o = vm.exec("停用", &site_toggle_script("b.test.conf", false).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    eventually(&vm, "b.test", false, "停用后不该再到后端");
    let o = vm.exec("启用", &site_toggle_script("b.test.conf.off", true).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    eventually(&vm, "b.test", true, "启用后应恢复到后端");

    // 事务:写进坏配置时 nginx -t 失败,整个回滚,原站点还能访问
    let (c, o) = vm.run(&site_raw_script("a.test.conf", "server { this is not valid }\n").unwrap());
    assert_eq!(c, 0);
    assert!(parse_op(&o).is_err(), "坏配置居然成功了:{o}");
    assert!(get(&vm, "http", HTTP, "a.test", "/").starts_with("200"), "回滚后站点应仍可访问");

    // 删除站点
    let o = vm.exec("删站点", &site_delete_script("b.test.conf").unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    eventually(&vm, "b.test", false, "删除后不该再到后端");

    // 续期 cron
    // 续期脚本靠服务器上的 helper,先装上测试版
    let arch = vm.sh("uname -m").trim().to_string();
    let gz = crate::srvdata::b64(&super::acme::helper_binary(&arch));
    vm.exec("推送 helper", &format!("mkdir -p /opt/otter/bin && printf %s '{gz}' | base64 -d | gunzip > {h} && chmod 755 {h}", h = crate::srvdata::HELPER));
    vm.exec("装续期", &cron_script(9, 4));
    assert_eq!(parse_state(&vm.sh(&state_script())).cron.as_deref(), Some("9 4 * * *"));
    let o = vm.exec("立即续期", &renew_now_script());
    assert!(parse_op(&o).is_ok(), "{o}");
    assert!(o.contains("检查完成"), "没有要续期的证书也该记一行:{o}");

    // 控制:重启、卸载(配置和站点保留)
    for a in ["reload", "restart"] {
        let o = vm.exec(a, &ctl_script(a, &t).unwrap());
        assert!(parse_op(&o).is_ok(), "{o}");
    }
    let o = vm.exec("卸载", &ctl_script("remove", &t).unwrap());
    assert!(parse_op(&o).is_ok(), "{o}");
    let st = parse_state(&vm.sh(&state_script()));
    assert!(!st.running() && st.sites.iter().any(|e| e.file == "a.test.conf"), "卸载后站点配置应保留");
    vm.exec("清理后端", "docker rm -f orbtest-backend >/dev/null");
}
per_distro!(lifecycle, web);

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

// ---------------------------------------------------------------- 从 1Panel 迁入

/// 仿 1Panel 的布局:`/opt/1panel/www`(站点、证书)挂成容器里的 `/www`,host 网络、restart always,
/// 一个静态站(带自签证书、HTTP 跳 HTTPS)和一个反向代理站。
const FAKE_1PANEL: &str = r#"
docker rm -f otter-openresty 1Panel-openresty-test orbtest-mig-be >/dev/null 2>&1
rm -rf /opt/otter /opt/1panel /etc/cron.d/otter-websites
W=/opt/1panel/www
mkdir -p $W/conf.d $W/sites/static.test/index $W/sites/static.test/ssl $W/sites/proxy.test/proxy
echo '<h1>static-from-1panel</h1>' > $W/sites/static.test/index/index.html
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=static.test -addext subjectAltName=DNS:static.test -keyout $W/sites/static.test/ssl/privkey.pem -out $W/sites/static.test/ssl/fullchain.pem 2>/dev/null
chmod 644 $W/sites/static.test/ssl/*.pem
cat > $W/conf.d/static.test.conf <<'EOF'
server {
    listen 80;
    listen 443 ssl;
    http2 on;
    server_name static.test;
    index index.php index.html index.htm default.php default.htm default.html;
    root /www/sites/static.test/index;
    ssl_certificate /www/sites/static.test/ssl/fullchain.pem;
    ssl_certificate_key /www/sites/static.test/ssl/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;
    if ($scheme = http) {
        return 301 https://$host$request_uri;
    }
    location ~ ^/(\.user.ini|\.htaccess|\.git|\.env|\.svn|\.project|LICENSE|README.md) {
        return 404;
    }
    location ^~ /.well-known/acme-challenge {
        allow all;
        root /usr/share/nginx/html;
    }
}
EOF
cat > $W/conf.d/proxy.test.conf <<'EOF'
server {
    listen 80;
    server_name proxy.test;
    index index.html;
    include /www/sites/proxy.test/proxy/*.conf;
}
EOF
cat > $W/sites/proxy.test/proxy/root.conf <<'EOF'
location ^~ / {
    proxy_pass http://127.0.0.1:18096;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $http_connection;
}
location ~* \\.(css|png)$ {
    proxy_pass http://127.0.0.1:18096;
    proxy_cache panelc;
    proxy_cache_key $host$uri;
    proxy_cache_valid 200 404 1m;
    expires 10m;
}
EOF
docker run -d --name orbtest-mig-be -p 127.0.0.1:18096:80 openresty/openresty:alpine >/dev/null
cat > $W/nginx.conf <<'EOF'
worker_processes 1;
events { worker_connections 64; }
http { proxy_cache_path /tmp/panelc keys_zone=panelc:10m; include /etc/nginx/conf.d/*.conf; }
EOF
docker run -d --name 1Panel-openresty-test --network host --restart always -v $W:/www -v $W/conf.d:/etc/nginx/conf.d -v $W/nginx.conf:/usr/local/openresty/nginx/conf/nginx.conf openresty/openresty:alpine >/dev/null
sleep 2
true
"#;

fn run_job(vm: &Vm, body: &str) -> (i32, String) {
    let o = vm.exec("启动迁入任务", &job_start_script(body));
    assert!(parse_op(&o).is_ok(), "{o}");
    let t = std::time::Instant::now();
    loop {
        let p = parse_job_poll(&vm.sh(&job_poll_script(0)));
        if let Some(st) = p.status {
            vm.exec("清任务", &job_clear_script());
            return (st, p.log);
        }
        assert!(t.elapsed().as_secs() < 240, "迁入超时:\n{}", p.log);
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn plan_of(vm: &Vm) -> crate::web::migrate::MigPlan {
    let out = parse_op(&vm.exec("扫描", &crate::web::migrate::scan_script("1Panel-openresty-test").unwrap())).unwrap();
    let sc = crate::web::migrate::parse_scan("1Panel-openresty-test", &out);
    crate::web::migrate::plan(&sc).unwrap_or_else(|e| panic!("预检不通过:{e:?}\n{out}"))
}

fn migrate(d: Distro) {
    let vm = Vm::acquire(d);
    vm.exec("布置假 1Panel", FAKE_1PANEL);

    // 扫描只读:前后对比旧目录和旧容器
    let before = vm.sh("find /opt/1panel -type f -exec md5sum {} + | sort; docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test");
    let p = plan_of(&vm);
    assert_eq!(p.sites.len(), 2);
    let after = vm.sh("find /opt/1panel -type f -exec md5sum {} + | sort; docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test");
    assert_eq!(before, after, "扫描不该改任何东西");
    assert!(get(&vm, "http", 80, "proxy.test", "/").contains("Welcome to OpenResty"), "迁入前代理站应能访问");

    // 切换前被拒绝:容器名被别的容器占着,旧容器一动不动
    vm.exec("占名字", "docker run -d --name otter-openresty --label x=1 openresty/openresty:alpine sleep 600 >/dev/null");
    let (code, log) = run_job(&vm, &crate::web::migrate::job_script(&p).unwrap());
    assert_ne!(code, 0, "{log}");
    assert!(log.contains("已被别的容器占用"), "{log}");
    assert_eq!(vm.sh("docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test").trim(), "true always", "预检失败旧容器不能动");
    vm.exec("放掉名字", "docker rm -f otter-openresty >/dev/null");

    // 切换后失败自动回滚:把新容器里的 nginx -t 注入成失败,旧容器要恢复运行和原来的 restart 策略
    let inject = crate::web::migrate::job_script(&p).unwrap().replace("docker exec $N nginx -t >/dev/null 2>&1 ||", "false ||");
    assert!(inject.contains("false ||"));
    let (code, log) = run_job(&vm, &inject);
    assert_ne!(code, 0, "{log}");
    assert!(log.contains("已回滚"), "{log}");
    assert_eq!(vm.sh("docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test").trim(), "true always", "回滚后旧容器要恢复");
    assert!(vm.sh("docker ps -a --format '{{.Names}}'").lines().all(|n| n != "otter-openresty"), "回滚后不该留下新容器");
    assert!(get(&vm, "http", 80, "proxy.test", "/").contains("Welcome to OpenResty"), "回滚后代理站应能访问");

    // 成功路径
    let (code, log) = run_job(&vm, &crate::web::migrate::job_script(&p).unwrap());
    assert_eq!(code, 0, "{log}");
    assert!(log.contains("迁入完成"), "{log}");
    assert_eq!(vm.sh("docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test").trim(), "false no");
    let st = parse_state(&vm.sh(&state_script()));
    assert!(st.running(), "{:?}", st.container);
    assert!(get(&vm, "http", 80, "proxy.test", "/").contains("Welcome to OpenResty"), "迁入后代理站应能访问");
    // 缓存 location 按 Otter 的写法迁入并真的生效:请求过的 .css 落进缓存目录
    get(&vm, "http", 80, "proxy.test", "/x.css");
    assert!(vm.sh("grep -c 'location ~\\* .*css|png' /opt/otter/websites/conf/conf.d/proxy.test.conf; docker exec otter-openresty sh -c 'find /var/cache -path '*otter_*' -type f | wc -l'").trim().lines().all(|l| l.trim() != "0"), "缓存没生效");
    let r = get(&vm, "https", 443, "static.test", "/");
    assert!(r.starts_with("200") && r.contains("static-from-1panel"), "{r}");
    let r = get(&vm, "http", 80, "static.test", "/");
    assert!(r.starts_with("301"), "HTTP 应跳 HTTPS:{r}");
    // 证书登记成 Otter 的上传证书;1Panel 的文件一个字节没变
    assert!(st.certs.iter().any(|c| c.name == "static.test"), "{:?}", st.certs.iter().map(|c| &c.name).collect::<Vec<_>>());
    let now = vm.sh("find /opt/1panel -type f -exec md5sum {} + | sort; docker inspect -f '{{.State.Running}} {{.HostConfig.RestartPolicy.Name}}' 1Panel-openresty-test");
    assert_eq!(before.lines().filter(|l| l.contains("/opt/1panel")).collect::<Vec<_>>(), now.lines().filter(|l| l.contains("/opt/1panel")).collect::<Vec<_>>(), "1Panel 的文件被改了");
    assert!(vm.sh("ls /opt/1panel/www/sites/static.test/ssl/").contains("privkey.pem"));
    // 重复迁入被拒绝(已经是 Otter 自己的)
    let (code, log) = run_job(&vm, &crate::web::migrate::job_script(&p).unwrap());
    assert_ne!(code, 0, "{log}");
    vm.exec("清理", "docker rm -f otter-openresty 1Panel-openresty-test orbtest-mig-be >/dev/null 2>&1; rm -rf /opt/otter /opt/1panel");
}
distros!(migrate_1panel, migrate, gate, UFW);

/// 假 1Panel 的账号库:gorm 风格建表。ACME 账号 + Cloudflare DNS 账号 + 一张用 DNS 验证、勾了自动续期的证书
const FAKE_1PANEL_DB: &str = r#"
mkdir -p /opt/1panel/db
command -v python3 >/dev/null || { apt-get update -qq && apt-get install -y -qq python3 >/dev/null; }
python3 - <<'PY'
import sqlite3
c = sqlite3.connect('/opt/1panel/db/agent.db')
c.executescript("""
CREATE TABLE `website_acme_accounts` (`id` integer,`created_at` datetime,`email` text NOT NULL,`url` text NOT NULL,`private_key` text NOT NULL,`type` text NOT NULL DEFAULT 'letsencrypt',`eab_kid` text,`eab_hmac_key` text,`key_type` text NOT NULL DEFAULT 'RSA2048',PRIMARY KEY (`id`));
CREATE TABLE `website_dns_accounts` (`id` integer,`created_at` datetime,`name` text NOT NULL,`type` text NOT NULL,`authorization` text NOT NULL,PRIMARY KEY (`id`));
CREATE TABLE `website_ssls` (`id` integer,`primary_domain` text,`domains` text,`provider` text,`dns_account_id` integer,`acme_account_id` integer,`auto_renew` numeric,`expire_date` datetime,`private_key` text,`pem` text,PRIMARY KEY (`id`));
""")
c.execute("insert into website_acme_accounts(email,url,private_key,type) values('me@example.com','https://x/acct/1','PRIVATE-KEY-OF-1PANEL','letsencrypt')")
c.execute("""insert into website_dns_accounts(name,type,authorization) values('cf','CloudFlare','{"email":"a@b.c","apiKey":"CFSECRET123"}')""")
c.execute("insert into website_dns_accounts(name,type,authorization) values('aws','AWSRoute53','{}')")
c.execute("insert into website_ssls(primary_domain,domains,provider,dns_account_id,acme_account_id,auto_renew,expire_date) values('static.test','','dnsAccount',1,1,1,'2027-01-01 00:00:00+00:00')")
c.commit()
PY
true
"#;

fn migrate_accounts(d: Distro) {
    let vm = Vm::acquire(d);
    vm.exec("布置假 1Panel", FAKE_1PANEL);
    vm.exec("假 1Panel 账号库", FAKE_1PANEL_DB);
    let arch = vm.sh("uname -m").trim().to_string();
    let gz = crate::srvdata::b64(&super::acme::helper_binary(&arch));
    vm.exec("推送 helper", &format!("mkdir -p /opt/otter/bin && printf %s '{gz}' | base64 -d | gunzip > /opt/otter/bin/otter-helper && chmod 755 /opt/otter/bin/otter-helper && /opt/otter/bin/otter-helper version"));
    let before = vm.sh("find /opt/1panel -type f -exec md5sum {} + | sort");

    let out = parse_op(&vm.exec("扫描", &crate::web::migrate::scan_script("1Panel-openresty-test").unwrap())).unwrap();
    assert!(!out.contains("CFSECRET123") && !out.contains("PRIVATE-KEY-OF-1PANEL"), "扫描输出里不能有密钥");
    let sc = crate::web::migrate::parse_scan("1Panel-openresty-test", &out);
    assert!(sc.p1_err.is_none(), "{:?}\n{out}", sc.p1_err);
    let p1 = sc.p1.as_ref().expect("应读到账号数据");
    assert_eq!((p1.acme.len(), p1.dns.len(), p1.ssls.len()), (1, 2, 1), "{p1:?}");
    assert!(p1.dns.iter().any(|d| d.kind == "CloudFlare" && d.ok) && p1.dns.iter().any(|d| d.kind == "AWSRoute53" && !d.ok));
    let p = crate::web::migrate::plan(&sc).unwrap_or_else(|e| panic!("预检不通过:{e:?}"));
    let st = p.sites.iter().find(|s| s.spec.name == "static.test").unwrap();
    let crate::web::migrate::CertPlan::Acme(a) = &st.renew else { panic!("应迁成 ACME 证书:{:?}", st.renew) };
    let dns_id = a.dns.as_ref().unwrap().id.clone();

    // 注册账号要连真正的 Let's Encrypt,测试里换成空操作(注册流程在 acme 用例里用 Pebble 测过)
    let script = crate::web::migrate::job_script(&p).unwrap().replace("/opt/otter/bin/otter-helper acme register", "/opt/otter/bin/otter-helper version; echo");
    let (code, log) = run_job(&vm, &script);
    assert_eq!(code, 0, "{log}");
    assert!(log.contains("注册 ACME 账号、安装续期任务") && log.contains("迁入完成"), "{log}");
    assert!(!log.contains("CFSECRET123"), "密钥不能进任务日志:{log}");

    let meta = vm.sh("cat /opt/otter/websites/certs/static.test/meta.json");
    let m: serde_json::Value = serde_json::from_str(&meta).unwrap_or_else(|e| panic!("{e}: {meta}"));
    assert_eq!((m["source"].as_str(), m["method"].as_str(), m["auto"].as_bool(), m["main"].as_str()), (Some("acme"), Some("dns"), Some(true), Some("static.test")), "{meta}");
    assert_eq!((m["acct"].as_str(), m["ca"].as_str(), m["dns"].as_str()), (Some("letsencrypt-me-at-example.com"), Some("letsencrypt"), Some(dns_id.as_str())), "{meta}");
    let env = vm.sh(&format!("stat -c %a /opt/otter/websites/secrets/dns/{dns_id}.env; cat /opt/otter/websites/secrets/dns/{dns_id}.env"));
    assert_eq!(env.trim(), "600\nCF_Token=CFSECRET123", "DNS 密钥文件");
    assert!(!vm.sh("ls /opt/otter/websites/secrets/dns").contains("aws"), "不支持的 DNS 账号不该迁");
    assert!(vm.sh("cat /opt/otter/websites/accounts/acme.json").contains("me@example.com"));
    assert!(vm.sh("cat /opt/otter/websites/accounts/dns.json").contains(&dns_id));
    assert!(vm.sh("grep -l otter:cert-renew /etc/cron.d/* 2>/dev/null").contains("cron.d"), "续期定时任务没装");
    // 状态页能读出来:证书是 ACME 来源、自动续期
    let state = parse_state(&vm.sh(&state_script()));
    let c = state.certs.iter().find(|c| c.name == "static.test").unwrap();
    assert!(c.meta.source == "acme" && c.meta.auto && c.meta.dns.as_deref() == Some(dns_id.as_str()), "{c:?}");
    assert!(state.acme.iter().any(|a| a.email == "me@example.com") && state.dns.iter().any(|d| d.id == dns_id && d.provider == "cloudflare"));
    // 1Panel 的库和文件一个字节没变
    let after = vm.sh("find /opt/1panel -type f -exec md5sum {} + | sort");
    assert_eq!(before, after, "1Panel 的文件被改了");
    vm.exec("清理", "docker rm -f otter-openresty 1Panel-openresty-test orbtest-mig-be >/dev/null 2>&1; rm -rf /opt/otter /opt/1panel");
}
distros!(migrate_1panel_accounts, migrate_accounts, gate, UFW);

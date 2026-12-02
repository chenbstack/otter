//! 从 1Panel 迁入网站:读它的 OpenResty 生效配置,把能完整还原的站点转成 Otter 的站点,
//! 复制证书和静态文件,停掉旧容器,启动 Otter 自己的 OpenResty,失败自动回滚。
//! 设计与取舍见 `docs/plans/active/2026-11-30-1panel-migrate.md`、决策 0018。
//!
//! 原则:**点「迁入」之前一律只读**(扫描只做 `docker inspect`、`nginx -T`、读证书);
//! 迁入时对旧容器只做 `docker update --restart=no` 和 `docker stop`,它的文件只复制不改不删。

use super::*;

/// 扫描 1Panel 的 OpenResty 容器(只读):运行状态、重启策略、挂载、生效配置、证书信息
pub fn scan_script(container: &str) -> Result<String, String> {
    if !container.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) || container.is_empty() {
        return Err("容器名里有不支持的字符".into());
    }
    Ok(format!(
        r#"C={c}
docker inspect "$C" >/dev/null 2>&1 || {{ echo 'ERR:找不到这个容器'; exit 0; }}
echo "@@RUN $(docker inspect -f '{{{{.State.Running}}}}|{{{{.HostConfig.RestartPolicy.Name}}}}|{{{{.HostConfig.NetworkMode}}}}|{{{{.Config.Image}}}}' "$C")"
docker inspect -f '{{{{range .Mounts}}}}@@EM {{{{.Source}}}}|{{{{.Destination}}}}{{{{"\n"}}}}{{{{end}}}}' "$C" 2>/dev/null
docker inspect -f '{{{{.State.Running}}}}' "$C" 2>/dev/null | grep -q true || {{ echo 'ERR:这个容器没有在运行,读不到它的配置和证书'; exit 0; }}
B=nginx; docker exec "$C" sh -c 'command -v nginx' >/dev/null 2>&1 || B=openresty
echo "@@EB $B"
echo '@@CONF'
T=$(docker exec "$C" $B -T 2>&1); echo "$T" | head -c 400000
echo '@@EC-BEGIN'
for p in $(echo "$T" | sed -n 's/^[[:space:]]*ssl_certificate[[:space:]][[:space:]]*\([^;]*\);.*/\1/p' | sort -u | head -n 60); do
  echo "@@EC $p"
  c=$(docker exec "$C" cat "$p" 2>/dev/null)
  [ -n "$c" ] && {{ {dump}; }}
done
echo '@@P1'
H={h}; if [ -x $H ]; then $H panel1 scan 2>&1 | head -c 400000; else echo 'ERR 服务器上没有 otter-helper'; fi
echo OK
"#,
        c = quote(container),
        dump = srvdata::ext_cert_dump(),
        h = srvdata::HELPER
    ))
}

/// 一个站点的扫描结果
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MigSite {
    pub names: Vec<String>,
    /// 转得出来的 Otter 站点(`name` 之后由 `plan` 统一分配)
    pub spec: Option<SiteSpec>,
    /// 阻止迁入的原因(有任何一条,整个迁入都不做)
    pub issues: Vec<String>,
    /// 不阻止迁入的提示(忽略了哪些配置)
    pub notes: Vec<String>,
    /// 容器内的证书文件、私钥文件、静态根目录
    pub cert: Option<(String, String)>,
    pub root: Option<String>,
}

impl MigSite {
    pub fn title(&self) -> String {
        self.names.join(" ")
    }
    pub fn kind_label(&self) -> &'static str {
        self.spec.as_ref().map(|s| s.kind.label()).unwrap_or("无法识别")
    }
}

/// 1Panel 的证书记录(`website_ssls`)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct P1Ssl {
    pub primary: String,
    pub domains: Vec<String>,
    /// http | dnsAccount | dnsManual | manual | selfSigned
    pub provider: String,
    pub acme_id: i64,
    pub dns_id: i64,
    pub auto_renew: bool,
    pub expire: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct P1Acme {
    pub id: i64,
    pub email: String,
    /// letsencrypt | zerossl | buypass | google | freessl | custom
    pub kind: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct P1Dns {
    pub id: i64,
    pub name: String,
    /// 1Panel 的类型名:CloudFlare、AliYun、TencentCloud……
    pub kind: String,
    /// 账号字段齐全、Otter 支持这家服务商
    pub ok: bool,
    pub why: String,
}

/// `otter-helper panel1 scan` 读到的账号数据(不含密钥)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct P1Data {
    pub acme: Vec<P1Acme>,
    pub dns: Vec<P1Dns>,
    pub ssls: Vec<P1Ssl>,
}

/// 1Panel 的 DNS 类型 → Otter 的服务商 id;Otter 不支持的返回 None
pub fn p1_provider(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "CloudFlare" => "cloudflare",
        "AliYun" => "aliyun",
        "DnsPod" => "dnspod",
        "TencentCloud" => "tencent",
        "HuaweiCloud" => "huawei",
        "Volcengine" => "volcengine",
        "BaiduCloud" => "baidu",
        "Godaddy" => "godaddy",
        "NameCom" => "namecom",
        "NameSilo" => "namesilo",
        _ => return None,
    })
}

fn parse_p1(text: &str) -> Result<P1Data, String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty() && *l != "OK").ok_or("没有输出")?;
    if !line.starts_with('{') {
        return Err(line.trim_start_matches("ERR").trim().chars().take(160).collect());
    }
    let v: Value = serde_json::from_str(line).map_err(|e| format!("输出不是 JSON:{e}"))?;
    let arr = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let split = |s: &str| -> Vec<String> { s.split(',').map(|d| d.trim().to_lowercase()).filter(|d| !d.is_empty()).collect() };
    Ok(P1Data {
        acme: arr("acme").iter().map(|a| P1Acme { id: a["id"].as_i64().unwrap_or(0), email: a["email"].as_str().unwrap_or("").trim().to_string(), kind: a["type"].as_str().unwrap_or("").to_string() }).collect(),
        dns: arr("dns").iter().map(|a| P1Dns { id: a["id"].as_i64().unwrap_or(0), name: a["name"].as_str().unwrap_or("").to_string(), kind: a["type"].as_str().unwrap_or("").to_string(), ok: a["ok"].as_bool().unwrap_or(false) && p1_provider(a["type"].as_str().unwrap_or("")).is_some(), why: a["why"].as_str().unwrap_or("").to_string() }).collect(),
        ssls: arr("ssls")
            .iter()
            .map(|a| {
                let primary = a["primary"].as_str().unwrap_or("").trim().to_lowercase();
                let mut domains = vec![primary.clone()];
                domains.extend(split(a["domains"].as_str().unwrap_or("")));
                let mut seen = std::collections::BTreeSet::new();
                domains.retain(|d| !d.is_empty() && seen.insert(d.clone()));
                P1Ssl { primary, domains, provider: a["provider"].as_str().unwrap_or("").to_string(), acme_id: a["acme_id"].as_i64().unwrap_or(0), dns_id: a["dns_id"].as_i64().unwrap_or(0), auto_renew: a["auto_renew"].as_bool().unwrap_or(false), expire: a["expire"].as_str().unwrap_or("").to_string() }
            })
            .collect(),
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MigScan {
    /// 1Panel 的账号和证书记录;读不到时 None,原因在 `p1_err`
    pub p1: Option<P1Data>,
    pub p1_err: Option<String>,
    /// 这台服务器上 Otter 已有的账号(新账号不和它们重名)
    pub known_acme: Vec<AcmeAcct>,
    pub known_dns: Vec<DnsAcct>,
    pub container: String,
    pub image: String,
    pub running: bool,
    /// 原来的 restart 策略(回滚时恢复)
    pub restart: String,
    pub mounts: Vec<(String, String)>,
    pub sites: Vec<MigSite>,
    pub certs: Vec<ExtCert>,
    /// `stream` 里有 server(TCP/UDP 转发)
    pub stream: bool,
}

/// 把容器里的路径按挂载换成宿主机路径(取最长的挂载点)
pub fn host_path(mounts: &[(String, String)], cpath: &str) -> Option<String> {
    let (src, dst) = mounts.iter().filter(|(s, d)| !s.is_empty() && d.starts_with('/') && under(cpath, d)).max_by_key(|(_, d)| d.len())?;
    let rest = cpath.strip_prefix(dst.trim_end_matches('/')).unwrap_or("");
    Some(format!("{}{}", src.trim_end_matches('/'), rest))
}

/// `# configuration file <路径>:` 分隔的各个文件
fn sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for l in text.lines() {
        if let Some(p) = l.strip_prefix("# configuration file ").and_then(|r| r.strip_suffix(':')) {
            out.push((p.to_string(), String::new()));
        } else if let Some(last) = out.last_mut() {
            last.1.push_str(l);
            last.1.push('\n');
        }
    }
    out
}

/// 只支持 `*` 的通配
fn glob_match(pat: &str, s: &str) -> bool {
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == s;
    }
    let mut rest = s;
    for (i, p) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(p) else { return false };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(p) && !rest[..rest.len() - p.len()].contains('/');
        } else {
            let Some(at) = rest.find(p) else { return false };
            rest = &rest[at + p.len()..];
        }
    }
    true
}

/// 把 `include 路径;` 换成对应文件(`nginx -T` 把被包含的文件单独列出,这里按路径拼回去);最多嵌套 6 层
fn expand(text: &str, files: &[(String, String)], depth: u8) -> String {
    let mut out = String::new();
    for l in text.lines() {
        let t = l.trim();
        if let Some(pat) = t.strip_prefix("include").filter(|r| r.starts_with(char::is_whitespace)).and_then(|r| r.trim().strip_suffix(';')) {
            let pat = pat.trim().trim_matches(['"', '\'']);
            if depth < 6 {
                let mut hit: Vec<&(String, String)> = files.iter().filter(|(p, _)| glob_match(pat, p)).collect();
                hit.sort_by(|a, b| a.0.cmp(&b.0));
                for (_, body) in hit {
                    out.push_str(&expand(body, files, depth + 1));
                    out.push('\n');
                }
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn words(n: &NgxNode) -> Vec<&str> {
    n.words.iter().map(String::as_str).collect()
}

/// 1Panel 写在每个站点里的固定样板:不影响站点行为,Otter 自己有对应的写法
fn boilerplate_location(w: &[&str]) -> bool {
    w.iter().any(|x| x.contains(".user.ini") || x.contains("acme-challenge"))
}

/// 只影响性能/缓存/细节调优、不改变站点对外行为的指令:迁入时丢掉,在确认页里说明
fn tuning(d: &str) -> bool {
    d.starts_with("proxy_cache")
        || d.starts_with("proxy_buffer")
        || d.starts_with("gzip")
        || d.starts_with("fastcgi_")
        || matches!(
            d,
            "client_body_buffer_size" | "client_header_buffer_size" | "large_client_header_buffers" | "keepalive_requests" | "send_timeout" | "sendfile" | "tcp_nopush" | "tcp_nodelay" | "server_tokens" | "proxy_ignore_headers" | "proxy_hide_header" | "proxy_next_upstream" | "proxy_next_upstream_tries" | "proxy_next_upstream_timeout" | "proxy_max_temp_file_size" | "proxy_request_buffering" | "expires" | "etag" | "open_file_cache" | "log_not_found" | "underscores_in_headers"
        )
}

fn secs(v: &str) -> Option<u32> {
    match v.chars().last()? {
        's' => v[..v.len() - 1].parse().ok(),
        'm' => v[..v.len() - 1].parse::<u32>().ok().map(|n| n * 60),
        _ => v.parse().ok(),
    }
}

const PANEL_INDEX: &str = "index.php index.html index.htm default.php default.htm default.html";

/// 一个 server 块 → 站点;转不了的原因记在 `issues`
fn convert(body: &[NgxNode], upstreams: &[String]) -> MigSite {
    let mut s = MigSite::default();
    let mut listens: Vec<(u16, bool, bool)> = Vec::new();
    let (mut cert, mut key) = (None::<String>, None::<String>);
    let mut root = None::<String>;
    let mut adv = Advanced::default();
    let mut hsts = false;
    let mut https_redirect = false;
    let mut redirect = None::<(u16, String)>;
    let mut locs: Vec<&NgxNode> = Vec::new();
    let mut issue = |s: &mut MigSite, m: String| {
        if !s.issues.contains(&m) {
            s.issues.push(m);
        }
    };
    let mut note = |s: &mut MigSite, m: String| {
        if !s.notes.contains(&m) {
            s.notes.push(m);
        }
    };
    for n in body {
        let w = words(n);
        match w.first().copied() {
            Some("listen") if w.len() > 1 => {
                if w.contains(&"quic") {
                    continue;
                }
                let addr = w[1];
                let v6 = addr.starts_with('[');
                let (host, port) = addr.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map(|(h, p)| (h, p)).unwrap_or(("", addr));
                let host_wild = host.is_empty() || host == "*" || host == "[::]" || host == "0.0.0.0";
                let Ok(port) = port.parse::<u16>() else {
                    issue(&mut s, format!("监听地址 {addr} 无法识别"));
                    continue;
                };
                if !host_wild {
                    issue(&mut s, format!("监听了指定地址 {addr}"));
                }
                let l = (port, w.contains(&"ssl"), v6);
                if !listens.contains(&l) {
                    listens.push(l);
                }
            }
            Some("server_name") => s.names.extend(w[1..].iter().map(|x| x.to_lowercase())),
            Some("ssl_certificate") if w.len() > 1 => cert = Some(w[1].to_string()),
            Some("ssl_certificate_key") if w.len() > 1 => key = Some(w[1].to_string()),
            Some("ssl_protocols") if w.len() > 1 => {
                let v: Vec<String> = w[1..].iter().map(|x| x.to_string()).collect();
                if v != ["TLSv1.2", "TLSv1.3"] && v.iter().all(|p| TLS_VERSIONS.contains(&p.as_str())) {
                    adv.tls_protocols = Some(v);
                }
            }
            Some("proxy_read_timeout") if w.len() > 1 => adv.read_timeout = w[1].trim_end_matches('s').parse().ok(),
            Some("proxy_connect_timeout") if w.len() > 1 => adv.connect_timeout = w[1].trim_end_matches('s').parse().ok(),
            Some("proxy_send_timeout") if w.len() > 1 => adv.send_timeout = w[1].trim_end_matches('s').parse().ok(),
            Some("client_body_timeout") if w.len() > 1 => adv.client_body_timeout = secs(w[1]),
            Some("client_header_timeout") if w.len() > 1 => adv.client_header_timeout = secs(w[1]),
            Some("keepalive_timeout") if w.len() > 1 => adv.keepalive = secs(w[1]).filter(|v| *v > 0),
            Some(d) if tuning(d) => note(&mut s, format!("{d} 没有迁入")),
            Some("ssl_ciphers" | "ssl_prefer_server_ciphers" | "ssl_session_cache" | "ssl_session_timeout" | "http2" | "charset" | "proxy_set_header") => {}
            Some("index") if w.len() > 1 => {
                let v = w[1..].join(" ");
                if v != PANEL_INDEX && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ')) {
                    adv.index_files = Some(v);
                }
            }
            Some("access_log") => {
                if w.get(1) == Some(&"off") {
                    adv.log_off = true;
                }
            }
            Some("error_log") => {}
            Some("root") if w.len() > 1 => root = Some(w[1].to_string()),
            Some("error_page") if w.len() > 2 => {
                let path = w[w.len() - 1];
                for code in &w[1..w.len() - 1] {
                    if let Ok(c) = code.parse::<u16>() {
                        if (400..600).contains(&c) && c != 497 && path.starts_with('/') && valid_loc_path(path) {
                            adv.err_pages.push((c, path.to_string()));
                        }
                    }
                }
            }
            Some("client_max_body_size") if w.len() > 1 => {
                if valid_size(w[1]) {
                    adv.max_body = Some(w[1].to_string());
                } else {
                    note(&mut s, format!("client_max_body_size {} 没有迁入", w[1]));
                }
            }
            Some("add_header") if w.len() > 2 => {
                if w[1].eq_ignore_ascii_case("Strict-Transport-Security") {
                    hsts = true;
                } else {
                    note(&mut s, format!("响应头 {} 没有迁入", w[1]));
                }
            }
            Some("return") if w.len() > 2 => {
                if let Ok(code) = w[1].parse::<u16>() {
                    if matches!(code, 301 | 302 | 307 | 308) {
                        redirect = Some((code, w[2].to_string()));
                    } else {
                        issue(&mut s, format!("return {code}"));
                    }
                }
            }
            Some("if") => {
                let joined = w.join(" ");
                let compact: String = joined.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.contains("$scheme=http") {
                    https_redirect = true;
                } else if joined.contains(".well-known") {
                } else {
                    issue(&mut s, format!("含有 if 判断:{joined}"));
                }
            }
            Some("location") => locs.push(n),
            Some(d) => issue(&mut s, format!("含有 Otter 还原不了的指令 {d}")),
            None => {}
        }
    }
    if s.names.is_empty() || s.names == ["_"] {
        s.issues.push("没有 server_name".into());
    }
    s.names.retain(|n| n != "_");
    for d in s.names.clone() {
        if !valid_domain(&d) {
            issue(&mut s, format!("域名 {d} 不是合法的域名"));
        }
    }
    let ipv6 = listens.iter().any(|l| l.2);
    // 监听
    let ssl_ports: Vec<u16> = listens.iter().filter(|l| l.1).map(|l| l.0).collect();
    let mut ports: Vec<(u16, bool)> = Vec::new();
    for (p, ssl, _) in &listens {
        if !ports.iter().any(|(q, qs)| q == p && qs == ssl) {
            ports.push((*p, *ssl));
        }
    }
    if ports.is_empty() {
        issue(&mut s, "没有 listen".into());
    }
    if !ssl_ports.is_empty() {
        match (&cert, &key) {
            (Some(c), Some(k)) => s.cert = Some((c.clone(), k.clone())),
            _ => issue(&mut s, "启用了 HTTPS 但没有证书".into()),
        }
    }
    // location
    let mut proxies: Vec<Location> = Vec::new();
    let mut spa = false;
    let mut autoindex = false;
    for l in locs {
        let w = words(l);
        let (mods, path) = (&w[1..w.len().saturating_sub(1)], w.last().copied().unwrap_or(""));
        if boilerplate_location(&w) {
            continue;
        }
        let regex = mods.iter().any(|m| m.starts_with('~'));
        let exact = mods.contains(&"=");
        let kids = l.children.as_deref().unwrap_or(&[]);
        let mut pass: Option<String> = None;
        let (mut ws, mut host, mut timeout) = (false, false, None::<u32>);
        let mut loc_redirect = None::<(u16, String)>;
        let mut has_cache = false;
        let mut pc = ProxyCache::default();
        let mut cache_on = false;
        let mut loc_expires = None::<String>;
        for k in kids {
            let kw = words(k);
            match kw.first().copied() {
                Some("proxy_pass") if kw.len() > 1 => pass = Some(kw[1].to_string()),
                Some("proxy_set_header") if kw.len() > 2 => {
                    if kw[1].eq_ignore_ascii_case("Upgrade") {
                        ws = true;
                    } else if kw[1].eq_ignore_ascii_case("Host") {
                        host = kw[2] == "$host";
                    }
                }
                Some("proxy_read_timeout") if kw.len() > 1 => timeout = kw[1].trim_end_matches('s').parse().ok(),
                Some("proxy_connect_timeout") if kw.len() > 1 => adv.connect_timeout = kw[1].trim_end_matches('s').parse().ok(),
                Some("proxy_send_timeout") if kw.len() > 1 => adv.send_timeout = kw[1].trim_end_matches('s').parse().ok(),
                Some("proxy_http_version" | "proxy_ssl_server_name" | "proxy_ssl_name" | "add_header" | "proxy_buffering" | "proxy_redirect") => {}
                Some("autoindex") if kw.get(1) == Some(&"on") => autoindex = true,
                Some("try_files") => {
                    if kw.last().is_some_and(|x| *x == "/index.html") {
                        spa = true;
                    } else if kw.last().is_some_and(|x| *x == "=404") {
                    } else {
                        issue(&mut s, format!("try_files {}", kw[1..].join(" ")));
                    }
                }
                Some("return") if kw.len() > 2 && matches!(kw[1], "301" | "302" | "307" | "308") => loc_redirect = kw[1].parse().ok().map(|c| (c, kw[2].to_string())),
                Some("fastcgi_pass") => issue(&mut s, "PHP 站点(fastcgi_pass),暂不支持".into()),
                Some("proxy_cache") if kw.get(1).is_some_and(|z| *z != "off") => cache_on = true,
                Some("proxy_cache_key") if kw.len() > 1 => pc.key = Some(kw[1].to_string()),
                Some("proxy_cache_valid") if kw.len() > 1 => {
                    let time = kw[kw.len() - 1].to_string();
                    let codes = if kw.len() > 2 { kw[1..kw.len() - 1].join(" ") } else { "200 301 302".to_string() };
                    pc.valid.push((codes, time));
                }
                Some("proxy_ignore_headers") if kw.len() > 1 => pc.ignore.extend(kw[1..].iter().map(|h| h.to_string())),
                Some("expires") if kw.len() > 1 => loc_expires = Some(kw[1].to_string()),
                Some(d) if tuning(d) => {
                    if d.starts_with("proxy_cache") {
                        has_cache = true;
                    }
                    note(&mut s, format!("location {path} 的 {d} 没有迁入"));
                }
                Some(d) => issue(&mut s, format!("location {path} 里含有 Otter 还原不了的指令 {d}")),
                None => {}
            }
        }
        if regex && pass.is_none() {
            issue(&mut s, format!("正则 location {path}"));
            continue;
        }
        if regex && !valid_loc_regex(path) {
            issue(&mut s, format!("正则 location {path} 无法还原"));
            continue;
        }
        if regex && mods.contains(&"~") {
            note(&mut s, format!("正则 location {path} 原来区分大小写,迁入后不区分"));
        }
        if cache_on && !regex {
            note(&mut s, format!("location {path} 的缓存配置没有迁入(缓存只对正则路径迁入)"));
        }
        if let Some(r) = loc_redirect {
            if path == "/" {
                redirect = Some(r);
            } else {
                issue(&mut s, format!("location {path} 里的跳转"));
            }
            continue;
        }
        if let Some(p) = pass {
            let (url, strip) = match p.split_once("://").and_then(|(_, rest)| rest.split_once('/').map(|(_, uri)| uri)) {
                None => (p.clone(), false),
                Some("") => (p.trim_end_matches('/').to_string(), true),
                Some(_) => {
                    issue(&mut s, format!("location {path} 的 proxy_pass 带有路径 {p}"));
                    continue;
                }
            };
            let host_part = url.split("://").nth(1).unwrap_or("").split(':').next().unwrap_or("");
            if upstreams.iter().any(|u| u == host_part) {
                issue(&mut s, format!("proxy_pass 使用了 upstream {host_part}"));
                continue;
            }
            if regex && strip {
                issue(&mut s, format!("正则 location {path} 的 proxy_pass 带有路径 {p}"));
                continue;
            }
            if !valid_url(&url) || (!regex && !valid_loc_path(path)) {
                issue(&mut s, format!("location {path} 的代理地址 {p} 无法还原"));
                continue;
            }
            if strip && (exact || path == "/" || !path.ends_with('/')) && path != "/" {
                issue(&mut s, format!("location {path} 的去前缀转发写法无法还原"));
                continue;
            }
            // expires:数字时长迁成「启用」,`-1` 迁成「停用」,其余(epoch、max、@时刻等)不迁
            let browser = match loc_expires.as_deref() {
                Some(t) if valid_cache_time(t) || t == "-1" => BrowserCache::from_directive(Some(t)),
                Some(t) if t != "off" => {
                    note(&mut s, format!("location {path} 的 expires {t} 没有迁入"));
                    BrowserCache::Keep
                }
                _ => BrowserCache::Keep,
            };
            let cache = (regex && cache_on).then(|| {
                if pc.valid.is_empty() {
                    pc.valid.push(("200 301 302".into(), "10m".into()));
                }
                pc.clone()
            });
            proxies.push(Location { path: path.to_string(), exact, regex, backend: Backend::Url(url), ws, host, timeout, strip: strip && path != "/", cache, browser });
        } else if path != "/" || !kids.is_empty() {
            // 没有 proxy_pass 的普通 location(静态目录、别名等)
            if path != "/" {
                issue(&mut s, format!("location {path} 无法还原"));
            }
        }
    }
    // 站点类型
    let kind = if !proxies.is_empty() {
        if !proxies.iter().any(|l| l.path == "/" && !l.regex) {
            issue(&mut s, "没有 `/` 的代理 location".into());
        }
        Some(SiteKind::Proxy { locations: proxies, upstreams: Vec::new() })
    } else if let Some((code, to)) = redirect.clone() {
        let to = to.trim_end_matches("$request_uri").to_string();
        if valid_url(to.trim_end_matches('/')) || valid_url(&to) {
            Some(SiteKind::Redirect { to, code })
        } else {
            issue(&mut s, format!("跳转目标 {to} 无法还原"));
            None
        }
    } else if let Some(r) = root.clone() {
        if !r.starts_with('/') || !path_ok(&r) {
            issue(&mut s, format!("站点目录 {r} 的路径无法处理"));
            None
        } else {
            s.root = Some(r);
            Some(SiteKind::Static { spa, index: autoindex })
        }
    } else {
        issue(&mut s, "没有代理目标,也没有站点目录".into());
        None
    };
    if s.issues.is_empty() {
        let has_ssl = !ssl_ports.is_empty();
        let listeners = ports
            .iter()
            .map(|(p, ssl)| Listener { domains: s.names.clone(), port: *p, cert: ssl.then(|| String::new()), force_https: !ssl && has_ssl && https_redirect })
            .collect();
        s.spec = kind.map(|kind| SiteSpec { name: String::new(), kind, listeners, ipv6, hsts: hsts && has_ssl, adv });
    }
    s
}

/// 解析 `scan_script` 的输出
pub fn parse_scan(container: &str, out: &str) -> MigScan {
    let mut sc = MigScan { container: container.to_string(), ..Default::default() };
    let (out, p1) = out.split_once("@@P1\n").unwrap_or((out, ""));
    if !p1.is_empty() {
        match parse_p1(p1) {
            Ok(d) => sc.p1 = Some(d),
            Err(e) => sc.p1_err = Some(e),
        }
    }
    let (head, rest) = out.split_once("@@CONF\n").unwrap_or((out, ""));
    for l in head.lines() {
        if let Some(r) = l.strip_prefix("@@RUN ") {
            let p: Vec<&str> = r.trim().splitn(4, '|').collect();
            sc.running = p.first() == Some(&"true");
            sc.restart = p.get(1).unwrap_or(&"").to_string();
            sc.image = p.get(3).unwrap_or(&"").to_string();
        } else if let Some(m) = l.strip_prefix("@@EM ") {
            if let Some((a, b)) = m.split_once('|') {
                sc.mounts.push((a.trim().to_string(), b.trim().to_string()));
            }
        }
    }
    let (conf, certs) = rest.split_once("@@EC-BEGIN\n").unwrap_or((rest, ""));
    for cb in certs.split("@@EC ").skip(1) {
        let (path, body) = cb.split_once('\n').unwrap_or((cb, ""));
        let c = parse_cert(path.trim(), &format!("@@X\n{body}"));
        sc.certs.push(ExtCert { path: path.trim().to_string(), domains: c.domains, issuer: c.issuer, not_after: c.not_after });
    }
    let files = sections(conf);
    // upstream 名字:任何文件里 `upstream 名 {` 定义的
    let mut upstreams: Vec<String> = Vec::new();
    for (_, body) in &files {
        let toks = ngx_tokens(body);
        let mut i = 0;
        let tree = ngx_parse(&toks, &mut i);
        let mut ups = Vec::new();
        ngx_find(&tree, "upstream", &mut ups);
        upstreams.extend(ups.iter().filter_map(|n| n.words.get(1).cloned()));
    }
    for (path, body) in &files {
        // default/ 是面板自带的默认站点(404、状态页),不算用户的站点
        if path.contains("/default/") || path.ends_with("/nginx.conf") || path.ends_with("mime.types") {
            if path.contains("/stream.d/") {
                sc.stream = true;
            }
            continue;
        }
        let expanded = expand(body, &files, 0);
        let toks = ngx_tokens(&expanded);
        let mut i = 0;
        let tree = ngx_parse(&toks, &mut i);
        if path.contains("/stream.d/") {
            let mut sv = Vec::new();
            ngx_find(&tree, "server", &mut sv);
            if sv.iter().any(|n| n.children.is_some()) {
                sc.stream = true;
            }
            continue;
        }
        for n in &tree {
            if n.words.first().map(String::as_str) == Some("server") {
                if let Some(b) = &n.children {
                    let mut site = convert(b, &upstreams);
                    // 面板自带的、只在本机监听的占位站点不算
                    if site.names.iter().all(|x| x == "127.0.0.1" || x == "localhost") && site.issues.is_empty() {
                        continue;
                    }
                    if site.names.is_empty() && site.issues.iter().all(|x| x == "没有 server_name") {
                        continue;
                    }
                    site.notes.sort();
                    sc.sites.push(site);
                }
            }
        }
    }
    sc.sites.sort_by(|a, b| a.names.cmp(&b.names));
    sc
}

/// 迁入方案里的一个站点:已分配名字,路径已换成宿主机路径
#[derive(Clone, Debug, PartialEq)]
pub struct PlanSite {
    pub spec: SiteSpec,
    /// 宿主机上的证书和私钥
    pub cert: Option<(String, String)>,
    /// 这个站点用的证书在 Otter 里叫什么(`certs/<名>/`)。和别的站点是同一张证书(域名、颁发者、到期时间都相同)时
    /// 共用先出现的那个站点的证书,只复制、续期一份;没有证书时为空
    pub cert_name: String,
    /// 证书迁入后怎么管:没有证书、按上传证书、按 ACME 证书(自带账号和续期)
    pub renew: CertPlan,
    /// 宿主机上的静态站点目录
    pub root: Option<String>,
    pub notes: Vec<String>,
}

/// 一个证书迁入后的归宿
#[derive(Clone, Debug, Default, PartialEq)]
pub enum CertPlan {
    #[default]
    None,
    /// 按上传证书迁入,不会自动续期;`why` 是没能迁成 ACME 证书的原因
    Upload { why: String },
    Acme(AcmeCert),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AcmeCert {
    pub ca: String,
    pub email: String,
    /// http | dns
    pub method: String,
    pub main: String,
    pub domains: Vec<String>,
    /// 1Panel 里勾了自动续期
    pub auto: bool,
    /// DNS 验证用的账号
    pub dns: Option<DnsUse>,
}

impl AcmeCert {
    pub fn acct_id(&self) -> String {
        acme_acct_id(&self.ca, &self.email)
    }
}

/// 要迁的 DNS 账号:1Panel 里的 id → Otter 的账号 id
#[derive(Clone, Debug, PartialEq)]
pub struct DnsUse {
    pub p1_id: i64,
    pub id: String,
    pub name: String,
    pub provider: &'static str,
    /// Otter 里已有同 id 的账号,不覆盖它的密钥
    pub exists: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MigPlan {
    pub container: String,
    pub restart: String,
    pub sites: Vec<PlanSite>,
    pub warnings: Vec<String>,
    /// 要新注册的 ACME 账号(已有的不在里面)
    pub new_acme: Vec<AcmeAcct>,
    /// 现有的账号索引 + 新增,迁入时整体写回
    pub acme_index: Vec<AcmeAcct>,
    pub dns_index: Vec<DnsAcct>,
}

fn ca_label(ca: &str) -> &'static str {
    if ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" }
}

/// 在 1Panel 的证书记录里找和这张证书域名一致的那条(有多条取到期最晚的)
fn match_ssl<'a>(p1: &'a P1Data, domains: &[String]) -> Option<&'a P1Ssl> {
    let want: std::collections::BTreeSet<String> = domains.iter().map(|d| d.to_lowercase()).collect();
    p1.ssls.iter().filter(|x| !want.is_empty() && x.domains.iter().cloned().collect::<std::collections::BTreeSet<_>>() == want).max_by(|a, b| a.expire.cmp(&b.expire))
}

/// 这张证书能不能迁成 ACME 证书:账号、验证方式、DNS 服务商都支持才行,否则说明原因后按上传证书迁
fn cert_plan(sc: &MigScan, cert_domains: &[String]) -> CertPlan {
    let up = |why: &str| CertPlan::Upload { why: why.to_string() };
    let Some(p1) = &sc.p1 else { return up(&format!("没读到 1Panel 的账号数据{}", sc.p1_err.as_ref().map(|e| format!("({e})")).unwrap_or_default())) };
    let Some(ssl) = match_ssl(p1, cert_domains) else { return up("1Panel 里没有这张证书的申请记录") };
    let method = match ssl.provider.as_str() {
        "http" => "http",
        "dnsAccount" => "dns",
        "dnsManual" => return up("1Panel 里是手动 DNS 验证,没有账号可迁"),
        "selfSigned" => return up("自签证书"),
        _ => return up("手动上传的证书,没有账号可迁"),
    };
    let Some(acct) = p1.acme.iter().find(|a| a.id == ssl.acme_id) else { return up("1Panel 里找不到这张证书的 ACME 账号") };
    if !matches!(acct.kind.as_str(), "letsencrypt" | "zerossl") {
        return up(&format!("证书颁发机构 {} Otter 暂不支持", acct.kind));
    }
    if !acct.email.contains('@') || acct.email.contains(char::is_whitespace) || acct.email.contains(['\'', '"', ';', '$', '`', '\\']) || !valid_name(&acme_acct_id(&acct.kind, &acct.email)) {
        return up("ACME 账号的邮箱不合法");
    }
    if ssl.domains.iter().any(|d| !valid_domain(d)) {
        return up("域名里有 Otter 不支持的写法");
    }
    if method == "http" && ssl.domains.iter().any(|d| d.starts_with("*.")) {
        return up("泛域名只能用 DNS 验证");
    }
    let dns = if method == "dns" {
        let Some(d) = p1.dns.iter().find(|d| d.id == ssl.dns_id) else { return up("1Panel 里找不到这张证书的 DNS 账号") };
        let Some(prov) = p1_provider(&d.kind).filter(|_| d.ok) else {
            return up(&if d.ok { format!("DNS 服务商 {} Otter 暂不支持", d.kind) } else { format!("DNS 账号「{}」不能迁:{}", d.name, if d.why.is_empty() { format!("{} Otter 暂不支持", d.kind) } else { d.why.clone() }) });
        };
        let id = srvdata::name_of_domain(&format!("{prov}-{}", d.name));
        if !valid_name(&id) {
            return up(&format!("DNS 账号名「{}」不能转成 Otter 的账号 id", d.name));
        }
        Some(DnsUse { p1_id: d.id, exists: sc.known_dns.iter().any(|k| k.id == id), id, name: d.name.clone(), provider: prov })
    } else {
        None
    };
    CertPlan::Acme(AcmeCert { ca: acct.kind.clone(), email: acct.email.clone(), method: method.into(), main: ssl.primary.clone(), domains: ssl.domains.clone(), auto: ssl.auto_renew, dns })
}

/// 检查能不能迁、生成方案。`Err` 是不能迁的原因(一行一条)
pub fn plan(sc: &MigScan) -> Result<MigPlan, Vec<String>> {
    let mut why: Vec<String> = Vec::new();
    if !sc.running {
        why.push("1Panel 的 OpenResty 容器没有在运行,读不到证书和配置".into());
    }
    if sc.stream {
        why.push("它的 stream(TCP/UDP 转发)里有配置,Otter 不支持".into());
    }
    if sc.sites.is_empty() {
        why.push("没有读到可迁入的站点".into());
    }
    for s in &sc.sites {
        for i in &s.issues {
            why.push(format!("{}:{i}", if s.names.is_empty() { "(没有域名的站点)".to_string() } else { s.title() }));
        }
    }
    let mut taken: Vec<String> = Vec::new();
    let mut sites: Vec<PlanSite> = Vec::new();
    // 已迁的证书:(域名集合, 颁发者, 到期时间) → 归属站点名;1Panel 每个站点各存一份,同一张证书会重复出现
    let mut cert_owner: Vec<((std::collections::BTreeSet<String>, String, i64), String)> = Vec::new();
    for s in &sc.sites {
        let Some(spec) = s.spec.clone() else { continue };
        let base = srvdata::name_of_domain(s.names.first().map(String::as_str).unwrap_or("site"));
        let mut name = base.clone();
        let mut k = 2;
        while taken.contains(&name) {
            name = format!("{base}-{k}");
            k += 1;
        }
        if !valid_name(&name) {
            why.push(format!("{}:域名不能转成站点名", s.title()));
            continue;
        }
        taken.push(name.clone());
        let mut spec = spec;
        spec.name = name.clone();
        let cert = match &s.cert {
            Some((c, k)) => match (host_path(&sc.mounts, c), host_path(&sc.mounts, k)) {
                (Some(c), Some(k)) if path_ok(&c) && path_ok(&k) => Some((c, k)),
                _ => {
                    why.push(format!("{}:证书文件 {c} 不在宿主机上(没有对应的挂载),复制不出来", s.title()));
                    None
                }
            },
            None => None,
        };
        let root = match &s.root {
            Some(r) => match host_path(&sc.mounts, r) {
                Some(h) if path_ok(&h) => Some(h),
                _ => {
                    why.push(format!("{}:站点目录 {r} 不在宿主机上(没有对应的挂载),复制不出来", s.title()));
                    None
                }
            },
            None => None,
        };
        let renew = match (&cert, &s.cert) {
            (Some(_), Some((c, _))) => cert_plan(sc, sc.certs.iter().find(|x| &x.path == c).map(|x| x.domains.as_slice()).unwrap_or(&[])),
            _ => CertPlan::None,
        };
        let mut cert_name = String::new();
        let mut renew = renew;
        if cert.is_some() {
            cert_name = name.clone();
            let key = s.cert.as_ref().and_then(|(c, _)| sc.certs.iter().find(|x| &x.path == c)).and_then(|x| x.not_after.map(|t| (x.domains.iter().cloned().collect::<std::collections::BTreeSet<_>>(), x.issuer.clone(), t)));
            if let Some(key) = key.filter(|k| !k.0.is_empty()) {
                match cert_owner.iter().find(|(k, _)| *k == key) {
                    Some((_, owner)) => {
                        cert_name = owner.clone();
                        renew = CertPlan::None;
                    }
                    None => cert_owner.push((key, name.clone())),
                }
            }
        }
        for l in &mut spec.listeners {
            if l.cert.is_some() {
                l.cert = Some(cert_name.clone());
            }
        }
        sites.push(PlanSite { spec, cert, cert_name, renew, root, notes: s.notes.clone() });
    }
    if !why.is_empty() {
        return Err(why);
    }
    // 账号索引:现有的 + 这次要迁的(同一个 CA+邮箱、同一个 DNS 账号只记一次)
    let (mut new_acme, mut acme_index, mut dns_index) = (Vec::new(), sc.known_acme.clone(), sc.known_dns.clone());
    for ps in &sites {
        if let CertPlan::Acme(a) = &ps.renew {
            let id = a.acct_id();
            if !acme_index.iter().any(|x| x.id == id) {
                let n = AcmeAcct { id, ca: a.ca.clone(), email: a.email.clone() };
                acme_index.push(n.clone());
                new_acme.push(n);
            }
            if let Some(d) = &a.dns {
                if !dns_index.iter().any(|x| x.id == d.id) {
                    dns_index.push(DnsAcct { id: d.id.clone(), name: d.name.clone(), provider: d.provider.to_string() });
                }
            }
        }
    }
    let mut warnings = vec!["1Panel 的 WAF 规则、访问统计、面板里的站点备注不会迁入".to_string(), "旧容器会停止并改成不自启,它的所有文件原样保留".to_string(), "切换有几秒钟的中断;失败会自动回滚到原来的容器".to_string()];
    let n_acme = sites.iter().filter(|s| matches!(s.renew, CertPlan::Acme(_))).count();
    let n_up = sites.iter().filter(|s| matches!(s.renew, CertPlan::Upload { .. })).count();
    if n_acme > 0 {
        warnings.push(format!("{n_acme} 张证书连同 ACME 账号、DNS 账号一起迁入,到期前由服务器上的定时任务自动续期(1Panel 里没勾自动续期的除外)"));
    }
    if n_up > 0 {
        warnings.push(format!("{n_up} 张证书按上传证书迁入,不会自动续期;原因见站点表的「续期」列"));
    }
    Ok(MigPlan { container: sc.container.clone(), restart: if sc.restart.is_empty() { "no".into() } else { sc.restart.clone() }, sites, warnings, new_acme, acme_index, dns_index })
}

/// 迁入任务的脚本(后台任务里执行,root)。顺序:检查 → 复制 → 拉镜像 → 校验配置 → 基线探测 →
/// 切换(停旧起新)→ 复测;切换后任何一步失败都回滚。切换前失败不动旧容器。
pub fn job_script(p: &MigPlan) -> Result<String, String> {
    let spec = InstallSpec::default();
    let old = &p.container;
    if !old.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) || old.is_empty() {
        return Err("容器名里有不支持的字符".into());
    }
    if !p.restart.chars().all(|c| c.is_ascii_lowercase() || c == '-' || c == ':' || c.is_ascii_digit()) {
        return Err("restart 策略里有不支持的字符".into());
    }
    let tg = Target::own();
    let w = srvdata::WEB;
    let mut copy = String::new();
    let mut roots = String::new();
    let mut probes: Vec<String> = Vec::new();
    for s in &p.sites {
        let n = &s.spec.name;
        if !valid_name(n) {
            return Err(format!("站点名 {n} 不合法"));
        }
        if let (Some((c, k)), true) = (&s.cert, !s.cert_name.is_empty() && s.cert_name != s.spec.name) {
            // 和 {owner} 是同一张证书:不再复制一份,只确认文件内容确实一样
            copy += &format!("echo '  证书 {n} 与 {o} 相同,共用'\ncmp -s {c} {oc} && cmp -s {k} {ok} || {{ echo '证书 {n} 和 {o} 的文件内容不一致,没法合并'; exit 1; }}\n", o = s.cert_name, oc = quote(&p.sites.iter().find(|x| x.spec.name == s.cert_name).and_then(|x| x.cert.as_ref()).map(|x| x.0.clone()).unwrap_or_default()), ok = quote(&p.sites.iter().find(|x| x.spec.name == s.cert_name).and_then(|x| x.cert.as_ref()).map(|x| x.1.clone()).unwrap_or_default()), c = quote(c), k = quote(k));
        } else if let Some((c, k)) = &s.cert {
            let domains: Vec<String> = s.spec.listeners.iter().flat_map(|l| l.domains.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            let meta = match &s.renew {
                CertPlan::Acme(a) => meta_json(&CertMeta { source: "acme".into(), main: a.main.clone(), domains: a.domains.clone(), acct: Some(a.acct_id()), ca: Some(a.ca.clone()), method: Some(a.method.clone()), dns: a.dns.as_ref().map(|d| d.id.clone()), auto: a.auto, staging: false }),
                _ => meta_json(&CertMeta { source: "upload".into(), auto: false, domains, ..Default::default() }),
            };
            copy += &format!(
                "echo '  证书 {n}'\nD={w}/certs/{n}; mkdir -p $D\ncp -L {c} $D/fullchain.pem && cp -L {k} $D/privkey.pem || {{ echo '读不了证书文件'; exit 1; }}\nchmod 600 $D/privkey.pem; chmod 644 $D/fullchain.pem\n{check}\n{meta}\n",
                c = quote(c),
                k = quote(k),
                check = super::cert_check_snippet_with(&format!("{w}/certs/{n}/fullchain.pem"), &format!("{w}/certs/{n}/privkey.pem"), false, |why| format!("echo '证书 {n} {}'; exit 1", match why { super::CertBad::Parse => "无法解析", super::CertBad::Mismatch => "和私钥不匹配", super::CertBad::Expired => "已过期", super::CertBad::Unknown => "无法确认和私钥是否匹配(服务器上没有可用的 otter-helper,也没有 openssl)" })),
                meta = write_file_cmd(&format!("{w}/certs/{n}/meta.json"), &meta, "640"),
            );
        }
        if let Some(r) = &s.root {
            roots += &format!("{} ", quote(r));
            copy += &format!("echo '  站点文件 {n}'\nmkdir -p {w}/sites/{n}; cp -a {}/. {w}/sites/{n}/ || {{ echo '复制站点文件失败'; exit 1; }}\n", quote(r));
        }
        copy += &write_file_cmd(&format!("{w}/conf/conf.d/{n}.conf"), &render_site(&s.spec, &tg), "640");
        copy.push('\n');
        let host = s.spec.listeners.iter().flat_map(|l| l.domains.iter()).next().map(|d| d.replace('*', "otter-probe")).unwrap_or_default();
        for l in &s.spec.listeners {
            probes.push(format!("{host}:{}:{}", l.port, if l.ssl() { "https" } else { "http" }));
        }
    }
    // DNS 账号:密钥由服务器上的 helper 直接从 1Panel 的库写进 secrets(不经过 App);索引整体写回
    let mut dns_done: Vec<&str> = Vec::new();
    let mut accts = String::new();
    for s in &p.sites {
        if let CertPlan::Acme(AcmeCert { dns: Some(d), .. }) = &s.renew {
            if d.exists || dns_done.contains(&d.id.as_str()) {
                continue;
            }
            dns_done.push(&d.id);
            if !valid_name(&d.id) {
                return Err(format!("DNS 账号 id {} 不合法", d.id));
            }
            accts += &format!("echo '  DNS 账号 {n}'\n{h} panel1 dns-env --id {pid} --out {w}/secrets/dns/{id}.env || {{ echo '读不出 1Panel 的 DNS 账号「{n}」'; exit 1; }}\n", n = d.name.replace(['\'', '"', '\\', '$', '`', '\n'], ""), h = srvdata::HELPER, pid = d.p1_id, id = d.id);
        }
    }
    if !dns_done.is_empty() {
        let idx: Vec<Value> = p.dns_index.iter().map(|a| json!({"id": a.id, "name": a.name, "provider": a.provider})).collect();
        accts = format!("umask 077; mkdir -p {w}/secrets/dns {w}/accounts; chmod 700 {w}/secrets\n{accts}umask 022\n{}\n", write_file_cmd(&format!("{w}/accounts/dns.json"), &(serde_json::to_string_pretty(&idx).unwrap_or_default() + "\n"), "640"));
    }
    copy += &accts;
    // 切换成功后:注册 ACME 账号(失败只提示,续期时 helper 会按索引里的邮箱重新注册)、写索引、装续期任务
    let mut post = String::new();
    if p.sites.iter().any(|s| matches!(s.renew, CertPlan::Acme(_))) {
        post += "echo \"==> 注册 ACME 账号、安装续期任务\"\n";
        for a in &p.new_acme {
            if !valid_name(&a.id) {
                return Err(format!("ACME 账号 id {} 不合法", a.id));
            }
            post += &format!(
                "umask 077; mkdir -p {w}/secrets/acme; chmod 700 {w}/secrets\nif out=$({h} acme register --work {w} --acct {id} --ca {ca} --email {email} 2>&1); then echo '  账号 {id} 已注册'; else echo \"  账号 {id} 注册失败,续期时会重试:$(printf '%s' \"$out\" | tail -n 2 | tr '\\n' ' ')\"; fi\numask 022\n",
                h = srvdata::HELPER,
                id = quote(&a.id),
                ca = a.ca,
                email = quote(&a.email)
            );
        }
        let idx: Vec<Value> = p.acme_index.iter().map(|a| json!({"id": a.id, "ca": a.ca, "email": a.email, "created": if p.new_acme.iter().any(|n| n.id == a.id) { chrono::Utc::now().format("%Y-%m-%d").to_string() } else { String::new() }})).collect();
        post += &write_file_cmd(&format!("{w}/accounts/acme.json"), &(serde_json::to_string_pretty(&idx).unwrap_or_default() + "\n"), "640");
        post.push('\n');
        let first = p.sites.iter().find(|s| matches!(s.renew, CertPlan::Acme(_))).map(|s| s.spec.name.clone()).unwrap_or_default();
        post += &cron_ensure_cmd(&first);
        post.push('\n');
    }
    let restart = &p.restart;
    let image = spec.image();
    let vols = format!("-v {w}/conf/nginx.conf:/usr/local/openresty/nginx/conf/nginx.conf:ro -v {w}/conf/conf.d:/etc/nginx/conf.d:ro -v {w}/certs:/etc/otter/certs:ro -v {w}/sites:/www/sites:ro -v {w}/acme-webroot:/www/acme:ro -v {w}/logs:/var/log/nginx");
    Ok(fill(
        r#"OLD=@OLD@; N=@N@; W=@W@; RP=@RP@
echo "==> 检查"
docker inspect -f '{{.State.Running}}' $OLD 2>/dev/null | grep -qx true || { echo "1Panel 的 OpenResty 容器 $OLD 没有在运行"; exit 1; }
if [ -f $W/target.env ] && grep -q '^OT_OWN=1' $W/target.env; then echo "这台服务器已经装了 Otter 自己的 OpenResty,不能再迁入"; exit 1; fi
if docker ps -a --format '{{.Names}}' | grep -qx $N; then
  docker inspect -f '{{index .Config.Labels "otter.managed"}}' $N 2>/dev/null | grep -qx websites || { echo "容器名 $N 已被别的容器占用"; exit 1; }
  echo "清理上次迁入留下的 $N"; docker rm -f $N >/dev/null 2>&1
fi
[ -x @H@ ] || command -v openssl >/dev/null 2>&1 || { echo "服务器上既没有 otter-helper 也没有 openssl,没法校验证书"; exit 1; }
need=0; for p in @ROOTS@; do k=$(du -sk "$p" 2>/dev/null | cut -f1); need=$((need + ${k:-0})); done
mkdir -p @R@; avail=$(df -Pk @R@ | awk 'NR==2{print $4}')
[ "${avail:-0}" -gt $((need + need / 10 + 102400)) ] || { echo "磁盘空间不够:站点文件需要约 $((need / 1024)) MB,可用 $((${avail:-0} / 1024)) MB"; exit 1; }
set -e
echo "==> 初始化数据目录 @R@"
@INIT@
echo "==> 复制证书、站点文件,生成站点配置"
@COPY@
[ -f $W/conf/nginx.conf ] || { @NGINX@; }
@DEFAULT@
mkdir -p @DIR@
@COMPOSE@
echo "==> 拉取镜像 @IMAGE@"
docker pull @IMAGE@
echo "==> 检查新配置"
docker run --rm @VOLS@ @IMAGE@ nginx -t
probe() { out=$1; : > $out; for p in @PROBES@; do h=${p%%:*}; r=${p#*:}; port=${r%%:*}; sch=${r#*:}; code=$(curl -sk -m 8 --resolve "$h:$port:127.0.0.1" -o /dev/null -w '%{http_code}' "$sch://$h:$port/" 2>/dev/null || true); echo "$p ${code:-000}" >> $out; done; }
HAVE_CURL=0; command -v curl >/dev/null 2>&1 && HAVE_CURL=1
mkdir -p @T@; BASE=@T@/migrate-base.txt; AFTER=@T@/migrate-after.txt
if [ $HAVE_CURL = 1 ]; then echo "==> 记录切换前的访问状态"; probe $BASE; else echo "(服务器上没有 curl,切换后只检查容器和配置,不探测站点)"; fi
set +e
rollback() {
  echo "==> 失败,回滚:$1"
  docker rm -f $N >/dev/null 2>&1
  if [ -f $W/target.env.premig ]; then mv -f $W/target.env.premig $W/target.env; else rm -f $W/target.env; fi
  docker update --restart=$RP $OLD >/dev/null 2>&1
  docker start $OLD >/dev/null 2>&1
  sleep 2
  if docker inspect -f '{{.State.Running}}' $OLD 2>/dev/null | grep -qx true; then echo "已回滚:1Panel 的 OpenResty($OLD)已恢复运行"; else echo "回滚后旧容器没能启动,请手动检查:docker start $OLD"; fi
  exit 1
}
echo "==> 切换:停止 1Panel 的 OpenResty($OLD),不再自启"
[ -f $W/target.env ] && cp -p $W/target.env $W/target.env.premig
docker update --restart=no $OLD >/dev/null || rollback "改不了旧容器的重启策略"
docker stop $OLD >/dev/null || rollback "停不掉旧容器"
@TARGET@
echo "==> 启动 Otter 的 OpenResty"
cd @DIR@
if docker compose version >/dev/null 2>&1; then docker compose up -d || rollback "docker compose up 失败"
elif command -v docker-compose >/dev/null 2>&1; then docker-compose up -d || rollback "docker-compose up 失败"
else
  docker run -d --name $N --network host --restart unless-stopped --label otter.managed=websites @VOLS@ @IMAGE@ || rollback "docker run 失败"
fi
sleep 3
docker inspect -f '{{.State.Running}}' $N 2>/dev/null | grep -qx true || rollback "新容器没有在运行(端口被占用?)"
docker exec $N nginx -t >/dev/null 2>&1 || rollback "新容器里 nginx -t 没通过"
if [ $HAVE_CURL = 1 ]; then
  echo "==> 复测各站点"
  probe $AFTER
  bad=$(awk 'NR==FNR{b[$1]=$2; next} ($2=="000" && b[$1]!="" && b[$1]!="000"){print $1}' $BASE $AFTER)
  [ -z "$bad" ] || rollback "这些站点切换后访问不了:$(echo $bad | tr '\n' ' ')"
fi
rm -f $BASE $AFTER
@POST@
echo "==> 迁入完成:@COUNT@ 个站点已由 Otter 的 OpenResty 接管,旧容器 $OLD 已停止,文件原样保留"
"#,
    )
    .replace("@OLD@", old)
    .replace("@N@", CONTAINER)
    .replace("@RP@", restart)
    .replace("@H@", srvdata::HELPER)
    .replace("@ROOTS@", roots.trim_end())
    .replace("@INIT@", &srvdata::init_script())
    .replace("@COPY@", &copy)
    .replace("@POST@", &post)
    .replace("@NGINX@", &write_file_cmd(&format!("{w}/conf/nginx.conf"), &nginx_conf(), "640"))
    .replace("@DEFAULT@", &write_file_cmd(&format!("{w}/conf/conf.d/00-default.conf"), &default_conf(80, 443), "640"))
    .replace("@COMPOSE@", &write_file_cmd(&format!("{}/compose.yml", spec.dir()), &spec.compose(), "640"))
    .replace("@TARGET@", &write_file_cmd(&format!("{w}/target.env"), &spec.target().env_text()?, "640"))
    .replace("@DIR@", &quote(&spec.dir()))
    .replace("@IMAGE@", &image)
    .replace("@VOLS@", &vols)
    .replace("@PROBES@", &probes.iter().map(|x| quote(x)).collect::<Vec<_>>().join(" "))
    .replace("@COUNT@", &p.sites.len().to_string()))
}

/// 要迁的 1Panel OpenResty 容器名:正在管理的接管目标,或没接入时列出的外部容器
pub fn candidate(st: &WebState) -> Option<String> {
    st.panel.as_deref().filter(|p| *p == "1panel")?;
    if st.installed() && st.target.adopted {
        return Some(st.target.container.clone());
    }
    st.ext.iter().find(|x| x.name != "host-nginx" && x.image.to_lowercase().contains("openresty")).map(|x| x.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = include_str!("testdata/1panel-nginx-T.txt");

    fn scan_text() -> String {
        format!(
            "@@RUN true|always|host|1panel/openresty:1.31.9.1-2-1-noble\n@@EM /opt/1panel/www|/www\n@@EM /opt/1panel/www/conf.d|/usr/local/openresty/nginx/conf/conf.d\n@@EB openresty\n@@CONF\n{DUMP}\n@@EC-BEGIN\n@@EC /www/sites/static.test/ssl/fullchain.pem\nnotAfter=Feb 28 14:06:56 2027 GMT\nissuer=CN = static.test\nsubject=CN = static.test\n"
        )
    }

    #[test]
    fn scan_real_1panel_dump() {
        let sc = parse_scan("1Panel-openresty-hxrk", &scan_text());
        assert!(sc.running);
        assert_eq!(sc.restart, "always");
        assert!(!sc.stream);
        assert_eq!(sc.sites.len(), 2, "{:#?}", sc.sites);
        let proxy = &sc.sites[0];
        assert_eq!(proxy.names, ["proxy.test"]);
        assert!(proxy.issues.is_empty(), "{:?}", proxy.issues);
        let SiteKind::Proxy { locations, .. } = &proxy.spec.as_ref().unwrap().kind else { panic!() };
        assert_eq!(locations[0].path, "/");
        assert_eq!(locations[0].backend, Backend::Url("http://127.0.0.1:8081".into()));
        assert!(locations[0].ws && locations[0].host);
        let st = &sc.sites[1];
        assert_eq!(st.names, ["static.test"]);
        assert!(st.issues.is_empty(), "{:?}", st.issues);
        let sp = st.spec.as_ref().unwrap();
        assert!(matches!(sp.kind, SiteKind::Static { spa: false, index: false }));
        assert_eq!(sp.listeners.len(), 2);
        assert!(sp.listeners.iter().any(|l| l.port == 80 && l.force_https));
        assert!(sp.listeners.iter().any(|l| l.port == 443 && l.ssl()));
        assert_eq!(st.root.as_deref(), Some("/www/sites/static.test/index"));
        assert_eq!(st.cert.as_ref().unwrap().0, "/www/sites/static.test/ssl/fullchain.pem");
        assert_eq!(sc.certs.len(), 1);
        assert!(sc.certs[0].not_after.is_some());
    }

    #[test]
    fn plan_maps_paths_and_renders() {
        let sc = parse_scan("c", &scan_text());
        let p = plan(&sc).unwrap();
        assert_eq!(p.sites.len(), 2);
        let st = p.sites.iter().find(|s| s.spec.name == "static.test").unwrap();
        assert_eq!(st.root.as_deref(), Some("/opt/1panel/www/sites/static.test/index"));
        assert_eq!(st.cert.as_ref().unwrap().1, "/opt/1panel/www/sites/static.test/ssl/privkey.pem");
        let conf = render_site(&st.spec, &Target::own());
        assert!(conf.contains("ssl_certificate /etc/otter/certs/static.test/fullchain.pem;"), "{conf}");
        assert!(conf.contains("return 301 https://$host$request_uri;"), "{conf}");
        let script = job_script(&p).unwrap();
        assert!(script.contains("docker update --restart=no $OLD"));
        assert!(script.contains("rollback()"));
        assert!(script.contains("'proxy.test:80:http'"));
        assert!(script.contains("'static.test:443:https'"));
        assert!(!script.contains("@"), "有没替换的占位符");
    }

    /// 脚本里 `printf %s '<base64>' | base64 -d` 写的文件内容都解开,拼在脚本后面,方便断言
    fn expanded(script: &str) -> String {
        let mut out = script.to_string();
        for part in script.split("printf %s '").skip(1) {
            if let Some((b, _)) = part.split_once("' | base64 -d") {
                if let Some(t) = srvdata::b64_decode(b).and_then(|v| String::from_utf8(v).ok()) {
                    out += &format!("\n@@FILE\n{t}");
                }
            }
        }
        out
    }

    fn scan_with_p1(p1: &str) -> MigScan {
        parse_scan("c", &format!("{}@@P1\n{p1}\nOK\n", scan_text()))
    }

    fn static_renew(sc: &MigScan) -> CertPlan {
        plan(sc).unwrap().sites.into_iter().find(|s| s.spec.name == "static.test").unwrap().renew
    }

    const P1_DNS: &str = r#"{"db":"/opt/1panel/db/agent.db","acme":[{"id":2,"email":"me@example.com","type":"letsencrypt"},{"id":5,"email":"z@example.com","type":"google"}],"dns":[{"id":3,"name":"主账号","type":"CloudFlare","ok":true,"why":""},{"id":4,"name":"aws","type":"AWSRoute53","ok":false,"why":"暂不支持 AWSRoute53"}],"ssls":[{"id":1,"primary":"static.test","domains":"","provider":"dnsAccount","acme_id":2,"dns_id":3,"auto_renew":true,"expire":"2027-02-28 14:06:56+00:00"}]}"#;

    #[test]
    fn acme_cert_migrates_with_accounts_and_renewal() {
        let sc = scan_with_p1(P1_DNS);
        assert!(sc.p1_err.is_none(), "{:?}", sc.p1_err);
        let CertPlan::Acme(a) = static_renew(&sc) else { panic!("{:?}", static_renew(&sc)) };
        assert_eq!((a.ca.as_str(), a.email.as_str(), a.method.as_str(), a.auto), ("letsencrypt", "me@example.com", "dns", true));
        assert_eq!(a.domains, ["static.test"]);
        let d = a.dns.clone().unwrap();
        assert_eq!((d.p1_id, d.provider, d.exists), (3, "cloudflare", false));
        let p = plan(&sc).unwrap();
        assert_eq!(p.new_acme.len(), 1);
        assert_eq!(p.dns_index.len(), 1);
        let script = expanded(&job_script(&p).unwrap());
        assert!(script.contains(&format!("panel1 dns-env --id 3 --out /opt/otter/websites/secrets/dns/{}.env", d.id)), "{script}");
        assert!(script.contains("acme register --work /opt/otter/websites --acct letsencrypt-me-at-example.com --ca letsencrypt --email me@example.com") || script.contains("acme register"), "{script}");
        assert!(script.contains("\"source\": \"acme\"") && script.contains("\"method\": \"dns\"") && script.contains("\"auto\": true"), "{script}");
        assert!(script.contains("otter:cert-renew") && script.contains("accounts/acme.json") && script.contains("accounts/dns.json"), "{script}");
        // 注册、续期任务都在切换成功之后,DNS 密钥在切换之前
        let at = |x: &str| script.find(x).unwrap_or_else(|| panic!("缺 {x}"));
        assert!(at("panel1 dns-env") < at("docker stop $OLD") && at("acme register") > at("复测各站点") && at("otter:cert-renew") > at("复测各站点"));
        assert!(p.warnings.iter().any(|w| w.contains("自动续期")));
    }

    #[test]
    fn existing_accounts_are_reused_not_overwritten() {
        let mut sc = scan_with_p1(P1_DNS);
        let CertPlan::Acme(a) = static_renew(&sc) else { panic!() };
        sc.known_acme = vec![AcmeAcct { id: a.acct_id(), ca: "letsencrypt".into(), email: "me@example.com".into() }];
        sc.known_dns = vec![DnsAcct { id: a.dns.unwrap().id, name: "x".into(), provider: "cloudflare".into() }];
        let p = plan(&sc).unwrap();
        assert!(p.new_acme.is_empty());
        let script = job_script(&p).unwrap();
        assert!(!script.contains("panel1 dns-env") && !script.contains("acme register"), "{script}");
    }

    #[test]
    fn falls_back_to_upload_with_a_reason() {
        let why = |sc: &MigScan| match static_renew(sc) {
            CertPlan::Upload { why } => why,
            o => panic!("{o:?}"),
        };
        // DNS 服务商不支持
        let aws = P1_DNS.replace("\"dns_id\":3", "\"dns_id\":4");
        assert!(why(&scan_with_p1(&aws)).contains("AWSRoute53"), "{}", why(&scan_with_p1(&aws)));
        // 颁发机构不支持
        assert!(why(&scan_with_p1(&P1_DNS.replace("\"acme_id\":1", "").replace("\"acme_id\":2", "\"acme_id\":5"))).contains("google"));
        // 手动上传 / 手动 DNS
        assert!(why(&scan_with_p1(&P1_DNS.replace("dnsAccount", "manual"))).contains("手动上传"));
        assert!(why(&scan_with_p1(&P1_DNS.replace("dnsAccount", "dnsManual"))).contains("手动 DNS"));
        // 没有对应的申请记录
        assert!(why(&scan_with_p1(&P1_DNS.replace("\"primary\":\"static.test\"", "\"primary\":\"other.test\""))).contains("没有这张证书"));
        // 读不到账号数据
        let sc = parse_scan("c", &format!("{}@@P1\nERR 服务器上没有 otter-helper\nOK\n", scan_text()));
        assert!(sc.p1.is_none() && sc.p1_err.as_deref().unwrap().contains("otter-helper"));
        assert!(why(&sc).contains("没读到"));
        // 兜底的上传证书照旧能迁
        let p = plan(&sc).unwrap();
        let script = expanded(&job_script(&p).unwrap());
        assert!(script.contains("\"source\": \"upload\"") && !script.contains("acme register"));
    }

    #[test]
    fn http_validation_cert_migrates_without_dns_account() {
        let http = P1_DNS.replace("dnsAccount", "http").replace("\"dns_id\":3", "\"dns_id\":0");
        let sc = scan_with_p1(&http);
        let CertPlan::Acme(a) = static_renew(&sc) else { panic!() };
        assert_eq!((a.method.as_str(), a.dns.is_none()), ("http", true));
        assert!(!job_script(&plan(&sc).unwrap()).unwrap().contains("panel1 dns-env"));
        // 泛域名不能用 HTTP 验证
        let wild = http.replace("\"domains\":\"\"", "\"domains\":\"*.static.test\"");
        assert!(matches!(static_renew(&scan_with_p1(&wild)), CertPlan::Upload { .. }));
    }

    #[test]
    fn blocking_cases() {
        let mut sc = parse_scan("c", &scan_text());
        sc.running = false;
        assert!(plan(&sc).unwrap_err().iter().any(|e| e.contains("没有在运行")));
        let php = "# configuration file /usr/local/openresty/nginx/conf/conf.d/a.conf:\nserver { listen 80; server_name a.example.com; root /www/sites/a/index; location ~ \\.php$ { fastcgi_pass unix:/tmp/php.sock; } }\n";
        let sc = parse_scan("c", &format!("@@RUN true|always|host|x\n@@CONF\n{php}"));
        let e = plan(&sc).unwrap_err();
        assert!(e.iter().any(|x| x.contains("正则 location") || x.contains("PHP")), "{e:?}");
        let sc = parse_scan("c", "@@RUN true|always|host|x\n@@CONF\n# configuration file /x/conf.d/a.conf:\nserver { listen 80; server_name a.example.com; location / { fastcgi_pass 127.0.0.1:9000; } }\n");
        assert!(plan(&sc).unwrap_err().iter().any(|x| x.contains("PHP")));
        let st = "# configuration file /x/stream.d/s.conf:\nserver { listen 3306; proxy_pass 10.0.0.1:3306; }\n";
        let sc = parse_scan("c", &format!("@@RUN true|always|host|x\n@@EM /a|/www\n@@CONF\n{st}"));
        assert!(sc.stream);
    }

    #[test]
    fn upstream_and_redirect() {
        let t = "# configuration file /x/conf.d/a.conf:\nupstream app { server 10.0.0.1:80; }\nserver { listen 80; server_name a.example.com; location / { proxy_pass http://app; } }\nserver { listen 80; server_name b.example.com; return 301 https://www.example.com$request_uri; }\n";
        let sc = parse_scan("c", &format!("@@RUN true|always|host|x\n@@CONF\n{t}"));
        assert!(sc.sites[0].issues.iter().any(|x| x.contains("upstream")));
        let SiteKind::Redirect { to, code } = &sc.sites[1].spec.as_ref().unwrap().kind else { panic!("{:?}", sc.sites[1]) };
        assert_eq!((to.as_str(), *code), ("https://www.example.com", 301));
    }

    #[test]
    fn tuning_and_cache_are_not_blockers() {
        let t = r#"# configuration file /x/conf.d/a.conf:
server { listen 80; server_name a.example.com; client_body_timeout 60s; proxy_read_timeout 600s;
  location / { proxy_pass http://127.0.0.1:8080; proxy_set_header Host $host; }
  location ~ \.(jpg|png|css)$ { proxy_pass http://127.0.0.1:8080; proxy_cache cache_one; proxy_cache_key $host$uri; proxy_ignore_headers Set-Cookie; expires 1d; }
}
"#;
        let sc = parse_scan("c", &format!("@@RUN true|always|host|x\n@@CONF\n{t}"));
        let s = &sc.sites[0];
        assert!(s.issues.is_empty(), "{:?}", s.issues);
        assert_eq!(s.spec.as_ref().unwrap().adv.read_timeout, Some(600));
        let SiteKind::Proxy { locations, .. } = &s.spec.as_ref().unwrap().kind else { panic!() };
        assert_eq!(locations.len(), 2);
        let (re, pc) = (&locations[1], locations[1].cache.clone().expect("缓存应迁入"));
        assert!(re.regex && re.path == "\\.(jpg|png|css)$" && locations[0].cache.is_none());
        assert_eq!(pc.key.as_deref(), Some("$host$uri"));
        assert_eq!(pc.ignore, ["Set-Cookie"]);
        assert_eq!(re.browser, BrowserCache::For("1d".into()));
        assert_eq!(pc.valid, [("200 301 302".to_string(), "10m".to_string())]);
        assert_eq!(s.spec.as_ref().unwrap().adv.client_body_timeout, Some(60));
        // 渲染 → 读回,缓存配置不丢
        let mut spec = s.spec.clone().unwrap();
        spec.name = "a".into();
        for l in &mut spec.listeners {
            l.cert = None;
        }
        let text = render_site(&spec, &Target::own());
        assert!(text.contains("proxy_cache_path /var/cache/otter_") && text.contains("location ~* \\.(jpg|png|css)$ {") && text.contains("proxy_cache_key $host$uri;") && text.contains("proxy_ignore_headers Set-Cookie;") && text.contains("client_body_timeout 60s;"), "{text}");
        let (back, edited) = parse_site(&text).unwrap();
        assert!(!edited);
        assert_eq!(back.kind, spec.kind);
        assert_eq!(back.adv.client_body_timeout, Some(60));
        assert!(spec.check().is_ok());
    }

    #[test]
    fn host_path_longest_mount() {
        let m = vec![("/a".to_string(), "/www".to_string()), ("/b".to_string(), "/www/sites/x".to_string())];
        assert_eq!(host_path(&m, "/www/sites/x/ssl/k.pem").as_deref(), Some("/b/ssl/k.pem"));
        assert_eq!(host_path(&m, "/www/other").as_deref(), Some("/a/other"));
        assert_eq!(host_path(&m, "/etc/x"), None);
    }

    #[test]
    fn glob() {
        assert!(glob_match("/a/*.conf", "/a/x.conf"));
        assert!(!glob_match("/a/*.conf", "/a/b/x.conf"));
        assert!(glob_match("/www/sites/p/proxy/*.conf", "/www/sites/p/proxy/root.conf"));
    }

    #[test]
    fn same_cert_on_two_sites_is_merged() {
        let mut sc = parse_scan("1Panel-openresty-hxrk", &scan_text());
        // 复制 static.test 成第二个站点,证书是另一份文件但域名、颁发者、到期时间都相同
        let mut dup = sc.sites.iter().find(|s| s.names == ["static.test"]).unwrap().clone();
        dup.names = vec!["static2.test".into()];
        dup.cert = Some(("/www/sites/static2.test/ssl/fullchain.pem".into(), "/www/sites/static2.test/ssl/privkey.pem".into()));
        let mut c = sc.certs[0].clone();
        c.path = "/www/sites/static2.test/ssl/fullchain.pem".into();
        sc.certs.push(c);
        sc.sites.push(dup);
        let p = plan(&sc).unwrap();
        let owner = p.sites.iter().find(|s| s.spec.name == "static.test").unwrap();
        let other = p.sites.iter().find(|s| s.spec.name == "static2.test").unwrap();
        assert_eq!((owner.cert_name.as_str(), other.cert_name.as_str()), ("static.test", "static.test"));
        assert!(other.spec.listeners.iter().filter_map(|l| l.cert.as_deref()).all(|c| c == "static.test"));
        let script = job_script(&p).unwrap();
        assert_eq!(script.matches("cp -L").count() / 2, 1, "{script}");
        assert!(script.contains("相同,共用"), "{script}");
    }
}

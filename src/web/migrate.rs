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
  [ -n "$c" ] && {{ echo "$c" | openssl x509 -noout -enddate -issuer -subject -ext subjectAltName 2>/dev/null || echo "$c" | openssl x509 -noout -enddate -issuer -subject 2>/dev/null || true; }}
done
echo OK
"#,
        c = quote(container)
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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MigScan {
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

/// `\.(jpg|png)$` 这种按扩展名匹配的正则 → `jpg png`
fn cache_exts(path: &str) -> Option<String> {
    let inner = path.strip_prefix(".*").unwrap_or(path).strip_prefix("\\.(")?.strip_suffix(")$")?;
    let v: Vec<&str> = inner.split('|').collect();
    (!v.is_empty() && v.iter().all(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))).then(|| v.join(" "))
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
    let mut cache_loc: Option<(ProxyCache, String)> = None;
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
                Some("expires") if kw.len() > 1 => pc.expires = Some(kw[1].to_string()),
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
        if regex && cache_on && pass.is_some() {
            if let (Some(exts), None) = (cache_exts(path), &cache_loc) {
                if pc.valid.is_empty() {
                    pc.valid.push(("200 301 302".into(), "10m".into()));
                }
                pc.exts = exts;
                // 这条 location 里 tuning 记的缓存类提示作废:已经按缓存迁入
                s.notes.retain(|n| !n.starts_with(&format!("location {path} 的")));
                cache_loc = Some((pc, pass.clone().unwrap_or_default()));
                continue;
            }
        }
        if regex && (has_cache || cache_on) && pass.is_some() {
            // 静态资源缓存用的正则 location:丢掉后请求走 `/` 的代理,内容一样,只是不再缓存
            note(&mut s, format!("缓存 location {path} 没有迁入(请求仍转发到后端,只是不缓存)"));
            continue;
        }
        if regex {
            issue(&mut s, format!("正则 location {path}"));
            continue;
        }
        if cache_on && !regex {
            note(&mut s, format!("location {path} 的缓存配置没有迁入"));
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
            if !valid_url(&url) || !valid_loc_path(path) {
                issue(&mut s, format!("location {path} 的代理地址 {p} 无法还原"));
                continue;
            }
            if strip && (exact || path == "/" || !path.ends_with('/')) && path != "/" {
                issue(&mut s, format!("location {path} 的去前缀转发写法无法还原"));
                continue;
            }
            proxies.push(Location { path: path.to_string(), exact, backend: Backend::Url(url), ws, host, timeout, strip: strip && path != "/" });
        } else if path != "/" || !kids.is_empty() {
            // 没有 proxy_pass 的普通 location(静态目录、别名等)
            if path != "/" {
                issue(&mut s, format!("location {path} 无法还原"));
            }
        }
    }
    // 站点类型
    let kind = if !proxies.is_empty() {
        if !proxies.iter().any(|l| l.path == "/") {
            issue(&mut s, "没有 `/` 的代理 location".into());
        }
        if let Some((pc, pass)) = cache_loc.take() {
            if proxies.iter().any(|l| l.path == "/" && l.backend == Backend::Url(pass.clone())) {
                adv.proxy_cache = Some(pc);
            } else {
                issue(&mut s, format!("缓存 location 的后端 {pass} 和 `/` 的不一样"));
            }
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
    /// 宿主机上的静态站点目录
    pub root: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MigPlan {
    pub container: String,
    pub restart: String,
    pub sites: Vec<PlanSite>,
    pub warnings: Vec<String>,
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
    let mut sites = Vec::new();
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
        for l in &mut spec.listeners {
            if l.cert.is_some() {
                l.cert = Some(name.clone());
            }
        }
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
        sites.push(PlanSite { spec, cert, root, notes: s.notes.clone() });
    }
    if !why.is_empty() {
        return Err(why);
    }
    let mut warnings = vec!["1Panel 的 WAF 规则、访问统计、面板里的站点备注不会迁入".to_string(), "旧容器会停止并改成不自启,它的所有文件原样保留".to_string(), "切换有几秒钟的中断;失败会自动回滚到原来的容器".to_string()];
    if sites.iter().any(|s| s.cert.is_some()) {
        warnings.push("证书按上传的证书迁入,不会自动续期;Let's Encrypt/ZeroSSL 签发的,迁入后到「证书」页用 Otter 重新申请即可获得自动续期".into());
    }
    Ok(MigPlan { container: sc.container.clone(), restart: if sc.restart.is_empty() { "no".into() } else { sc.restart.clone() }, sites, warnings })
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
        if let Some((c, k)) = &s.cert {
            let meta = meta_json(&CertMeta { source: "upload".into(), auto: false, domains: s.spec.listeners.iter().flat_map(|l| l.domains.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect(), ..Default::default() });
            copy += &format!(
                "echo '  证书 {n}'\nD={w}/certs/{n}; mkdir -p $D\ncp -L {c} $D/fullchain.pem && cp -L {k} $D/privkey.pem || {{ echo '读不了证书文件'; exit 1; }}\nchmod 600 $D/privkey.pem; chmod 644 $D/fullchain.pem\nopenssl x509 -in $D/fullchain.pem -noout 2>/dev/null || {{ echo '证书 {n} 无法解析'; exit 1; }}\na=$(openssl x509 -in $D/fullchain.pem -noout -pubkey 2>/dev/null | openssl sha256 2>/dev/null); b=$(openssl pkey -in $D/privkey.pem -pubout 2>/dev/null | openssl sha256 2>/dev/null)\n[ -n \"$a\" ] && [ \"$a\" = \"$b\" ] || {{ echo '证书 {n} 和私钥不匹配'; exit 1; }}\n{meta}\n",
                c = quote(c),
                k = quote(k),
                meta = write_file_cmd(&format!("{w}/certs/{n}/meta.json"), &meta, "644"),
            );
        }
        if let Some(r) = &s.root {
            roots += &format!("{} ", quote(r));
            copy += &format!("echo '  站点文件 {n}'\nmkdir -p {w}/sites/{n}; cp -a {}/. {w}/sites/{n}/ || {{ echo '复制站点文件失败'; exit 1; }}\n", quote(r));
        }
        copy += &write_file_cmd(&format!("{w}/conf/conf.d/{n}.conf"), &render_site(&s.spec, &tg), "644");
        copy.push('\n');
        let host = s.spec.listeners.iter().flat_map(|l| l.domains.iter()).next().map(|d| d.replace('*', "otter-probe")).unwrap_or_default();
        for l in &s.spec.listeners {
            probes.push(format!("{host}:{}:{}", l.port, if l.ssl() { "https" } else { "http" }));
        }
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
command -v openssl >/dev/null 2>&1 || { echo "服务器上没有 openssl"; exit 1; }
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
echo "==> 迁入完成:@COUNT@ 个站点已由 Otter 的 OpenResty 接管,旧容器 $OLD 已停止,文件原样保留"
"#,
    )
    .replace("@OLD@", old)
    .replace("@N@", CONTAINER)
    .replace("@RP@", restart)
    .replace("@ROOTS@", roots.trim_end())
    .replace("@INIT@", &srvdata::init_script())
    .replace("@COPY@", &copy)
    .replace("@NGINX@", &write_file_cmd(&format!("{w}/conf/nginx.conf"), &nginx_conf(), "644"))
    .replace("@DEFAULT@", &write_file_cmd(&format!("{w}/conf/conf.d/00-default.conf"), &default_conf(80, 443), "644"))
    .replace("@COMPOSE@", &write_file_cmd(&format!("{}/compose.yml", spec.dir()), &spec.compose(), "644"))
    .replace("@TARGET@", &write_file_cmd(&format!("{w}/target.env"), &spec.target().env_text()?, "644"))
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
        let pc = s.spec.as_ref().unwrap().adv.proxy_cache.clone().expect("缓存应迁入");
        assert_eq!(pc.exts, "jpg png css");
        assert_eq!(pc.key.as_deref(), Some("$host$uri"));
        assert_eq!(pc.ignore, ["Set-Cookie"]);
        assert_eq!(pc.expires.as_deref(), Some("1d"));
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
        assert_eq!(back.adv.proxy_cache, spec.adv.proxy_cache);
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
}

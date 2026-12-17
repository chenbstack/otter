//! 站点管理抽屉:左侧菜单(域名设置 / 反向代理 / 负载均衡 / HTTPS / 高级),右侧是当前菜单的内容。
//! 只用于编辑已有的(Otter 生成的)站点;新建仍是 `web_dlg_site` 的简单弹窗。
//! 表单状态在 `SiteDrawer`,保存时 `to_spec` 转成 `SiteSpec`,经 `web::site_save_script` 走和弹窗一样的事务。
//! 设计见 `docs/plans/active/2026-11-26-site-drawer.md`。

use super::*;
use crate::i18n::{is_en, tr};
use gpui_kit::component::input::{Editor, EditorState};

mod cache;
mod extra;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Menu {
    Domains,
    Proxy,
    Balance,
    Content,
    Https,
    Advanced,
    Limits,
    /// 没有 Otter 头部的外部配置:只能改原文
    Raw,
}

pub(super) struct SiteDrawer {
    file: String,
    name: String,
    enabled: bool,
    /// 打开时配置正文已被手工改过:保存会按表单重新生成,覆盖手工改动
    modified: bool,
    /// 表单读自手改过的正文;`lost` 是保存后会丢失的内容(Otter 不管理的指令、注释)
    from_conf: bool,
    lost: Vec<String>,
    /// 手改过且读得懂的正文:保存时就地修改它
    old_text: Option<String>,
    /// 外部配置的原文编辑框(有值时抽屉只有「配置原文」一个菜单)
    raw: Option<Entity<EditorState>>,
    /// Otter 站点的原文编辑框(「配置原文」菜单,和表单并存;保存时只存当前菜单对应的那一边)
    rawed: Option<Entity<EditorState>>,
    menu: Menu,
    /// 0 反向代理 1 静态 2 跳转
    kind: u8,
    ls: Vec<LForm>,
    ipv6: bool,
    hsts: bool,
    /// 站点级 HTTPS:开关、证书、HTTP 访问方式(0 跳转 1 直接访问 2 禁止)、TLS 版本(对应 `web::TLS_VERSIONS`)、加密套件(0..3 预设,3 自定义)
    cert: Option<String>,
    https_port: Entity<InputState>,
    h2: bool,
    h3: bool,
    ocsp: bool,
    hsts_age: u32,
    hsts_sub: bool,
    hsts_pre: bool,
    http_mode: u8,
    tls: [bool; 4],
    cipher_mode: usize,
    ciphers: Entity<TextareaState>,
    /// 打开时各组监听的 HTTPS 设置不一致,保存会统一成站点级设置
    warn: Option<String>,
    max_body: Entity<InputState>,
    timeout: Entity<InputState>,
    connect_timeout: Entity<InputState>,
    send_timeout: Entity<InputState>,
    locs: Vec<LocForm>,
    ups: Vec<UpForm>,
    spa: bool,
    index: bool,
    to: Entity<InputState>,
    to_https: bool,
    code: u16,
    /// 后加的高级项(压缩/访问控制/响应头/…/流量限制)
    x: extra::Extra,
    /// 正在编辑的列表项(编辑窗口)
    ed: Option<SdEdit>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum EdKind {
    Listener,
    Loc,
    Up,
    Header,
    ErrPage,
    Rewrite,
    User,
}

enum Draft {
    L(LForm),
    Loc(LocForm),
    Up(UpForm),
    Kv(extra::KvForm),
}

/// 编辑窗口的草稿:点「确定」才写回列表(`slot` 为 None 是新增)
struct SdEdit {
    kind: EdKind,
    slot: Option<usize>,
    draft: Draft,
    err: Option<String>,
    /// 编辑路径窗口的标签:0 基本,1 缓存
    tab: u8,
}

/// 表格操作列宽(两个图标按钮)
const COL_ACT: f32 = 56.0;

struct LocForm {
    path: Entity<InputState>,
    exact: bool,
    /// 后端组(`ups` 的下标);None 是直接填地址
    group: Option<usize>,
    addr: Entity<InputState>,
    https: bool,
    ws: bool,
    host: bool,
    strip: bool,
    timeout: Entity<InputState>,
    /// 正则匹配(`location ~* 正则`):路径框里写正则
    regex: bool,
    /// 这条路径自己的缓存(各条路径独立配置)
    cache: bool,
    pc: cache::CacheForm,
    /// 展开着的下拉(0 都没展开,1 匹配方式,2 转发目标,3 协议)
    open: u8,
}

struct UpForm {
    name: Entity<InputState>,
    policy: web::Policy,
    servers: Vec<SrvForm>,
    max_fails: Entity<InputState>,
    fail_timeout: Entity<InputState>,
}

struct SrvForm {
    addr: Entity<InputState>,
    weight: Entity<InputState>,
    backup: bool,
}

fn mk_in(ph: &str, v: &str, window: &mut Window, cx: &mut Context<Home>) -> Entity<InputState> {
    let e = cx.new(|cx| InputState::new(window, cx).placeholder(ph.to_string()));
    if !v.is_empty() {
        e.update(cx, |s, cx| s.set_value(v, window, cx));
    }
    cx.observe(&e, |_, _, cx| cx.notify()).detach();
    e
}

fn val(e: &Entity<InputState>, cx: &App) -> String {
    e.read(cx).value().trim().to_string()
}

fn opt_num(e: &Entity<InputState>, what: &str, cx: &App) -> Result<Option<u32>, String> {
    let v = val(e, cx);
    if v.is_empty() { Ok(None) } else { v.parse::<u32>().map(Some).map_err(|_| if is_en() { format!("{what} must be an integer") } else { format!("{what}要填整数") }) }
}

fn new_loc(path: &str, group: Option<usize>, https: bool, addr: &str, window: &mut Window, cx: &mut Context<Home>) -> LocForm {
    LocForm {
        path: mk_in(tr("/ 或 /api/;正则如 \\.(js|css)$", "/ or /api/; regex e.g. \\.(js|css)$"), path, window, cx),
        exact: false,
        group,
        addr: mk_in("127.0.0.1:8080", addr, window, cx),
        https,
        ws: true,
        host: true,
        strip: false,
        timeout: mk_in(tr("秒", "sec"), "", window, cx),
        regex: false,
        cache: false,
        pc: cache::CacheForm::new(window, cx),
        open: 0,
    }
}

/// 把缓存设置填进表单
fn set_loc_cache(f: &mut LocForm, c: &web::ProxyCache, window: &mut Window, cx: &mut Context<Home>) {
    f.cache = true;
    f.pc = cache::CacheForm::from(c, window, cx);
}

/// 表单 → 缓存设置;没开缓存是 None
fn read_loc_cache(l: &LocForm, cx: &App) -> Result<Option<web::ProxyCache>, String> {
    if !l.cache {
        return Ok(None);
    }
    l.pc.read(cx).map(Some).map_err(|e| format!("{}:{e}", val(&l.path, cx)))
}

fn new_srv(addr: &str, weight: u32, backup: bool, window: &mut Window, cx: &mut Context<Home>) -> SrvForm {
    SrvForm { addr: mk_in("10.0.0.1:8080", addr, window, cx), weight: mk_in("1", &weight.to_string(), window, cx), backup }
}

fn new_up(name: &str, window: &mut Window, cx: &mut Context<Home>) -> UpForm {
    UpForm { name: mk_in(tr("名称,如 api", "Name, e.g. api"), name, window, cx), policy: web::Policy::RoundRobin, servers: vec![new_srv("", 1, false, window, cx)], max_fails: mk_in(tr("默认 1", "Default 1"), "", window, cx), fail_timeout: mk_in(tr("默认 10", "Default 10"), "", window, cx) }
}

fn dup_l(f: &LForm, window: &mut Window, cx: &mut Context<Home>) -> LForm {
    LForm { domains: mk_in("", &val(&f.domains, cx), window, cx), port: mk_in("", &val(&f.port, cx), window, cx), ssl: f.ssl, cert: f.cert.clone(), force: f.force }
}

fn dup_loc(l: &LocForm, window: &mut Window, cx: &mut Context<Home>) -> LocForm {
    let mut f = new_loc(&val(&l.path, cx), l.group, l.https, &val(&l.addr, cx), window, cx);
    (f.exact, f.ws, f.host, f.strip, f.regex) = (l.exact, l.ws, l.host, l.strip, l.regex);
    f.timeout = mk_in(tr("秒", "sec"), &val(&l.timeout, cx), window, cx);
    f.cache = l.cache;
    f.pc = l.pc.duplicate(window, cx);
    f
}

fn dup_up(u: &UpForm, window: &mut Window, cx: &mut Context<Home>) -> UpForm {
    UpForm {
        name: mk_in(tr("名称,如 api", "Name, e.g. api"), &val(&u.name, cx), window, cx),
        policy: u.policy,
        servers: u.servers.iter().map(|s| SrvForm { addr: mk_in("10.0.0.1:8080", &val(&s.addr, cx), window, cx), weight: mk_in("1", &val(&s.weight, cx), window, cx), backup: s.backup }).collect(),
        max_fails: mk_in(tr("默认 1", "Default 1"), &val(&u.max_fails, cx), window, cx),
        fail_timeout: mk_in(tr("默认 10", "Default 10"), &val(&u.fail_timeout, cx), window, cx),
    }
}

/// 表格操作列:点击不冒泡到整行(整行点击 = 打开编辑窗口)
fn act_box(id: &'static str, i: usize) -> Stateful<Div> {
    div().id((id, i)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0)).on_click(|_, _, cx| cx.stop_propagation())
}

impl SiteDrawer {
    /// 任何一组监听开了 HTTPS 就算站点启用了 HTTPS
    fn https(&self) -> bool {
        self.ls.iter().any(|f| f.ssl)
    }

    fn from_spec(file: &str, enabled: bool, s: &SiteSpec, window: &mut Window, cx: &mut Context<Home>, ports: (u16, u16), new_listener: &dyn Fn(&str, u16, &mut Window, &mut Context<Home>) -> LForm) -> SiteDrawer {
        // 站点级 HTTPS:同一组域名的明文监听 = 一行(HTTP 端口);SSL 监听折叠成开关 + 证书
        let mut groups: Vec<(Vec<String>, Option<u16>)> = Vec::new();
        for l in &s.listeners {
            let at = match groups.iter().position(|g| g.0 == l.domains) {
                Some(i) => i,
                None => {
                    groups.push((l.domains.clone(), None));
                    groups.len() - 1
                }
            };
            if !l.ssl() && groups[at].1.is_none() {
                groups[at].1 = Some(l.port);
            }
        }
        let ssl_ls: Vec<&web::Listener> = s.listeners.iter().filter(|l| l.ssl()).collect();
        let plain: Vec<&web::Listener> = s.listeners.iter().filter(|l| !l.ssl()).collect();
        let https = !ssl_ls.is_empty();
        let cert = ssl_ls.first().and_then(|l| l.cert.clone());
        let http_mode = if !https || plain.iter().any(|l| l.force_https) { 0 } else if plain.is_empty() { 2 } else { 1 };
        let mixed = https && (ssl_ls.iter().any(|l| l.cert != cert || l.port != ssl_ls[0].port));
        let warn = mixed.then(|| tr("各组监听原来用了不同的证书或 HTTPS 端口,保存后会统一成「HTTPS」里的证书和 HTTPS 端口", "Listener groups previously used different certificates or HTTPS ports; saving will unify them to the certificate and HTTPS port in HTTPS settings").to_string());
        let mut ls: Vec<LForm> = groups.iter().map(|g| new_listener(&g.0.join(" "), g.1.unwrap_or(ports.0), window, cx)).collect();
        for (f, g) in ls.iter_mut().zip(&groups) {
            f.ssl = ssl_ls.iter().any(|l| l.domains == g.0);
        }
        let tls = {
            let mut t = [false, false, true, true];
            if let Some(p) = &s.adv.tls_protocols {
                t = web::TLS_VERSIONS.map(|v| p.iter().any(|x| x == v));
            }
            t
        };
        let cur = s.adv.ciphers.clone().unwrap_or_default();
        let cipher_mode = web::CIPHER_PRESETS.iter().position(|(_, v)| *v == cur).unwrap_or(3);
        let https_port = mk_in("443", &ssl_ls.first().map(|l| l.port).unwrap_or(ports.1).to_string(), window, cx);
        let ciphers = cx.new(|cx| TextareaState::new(window, cx).rows(4));
        if cipher_mode == 3 {
            ciphers.update(cx, |s, cx| s.set_value(cur.as_str(), window, cx));
        }
        cx.observe(&ciphers, |_, _, cx| cx.notify()).detach();
        let (mut kind, mut locs, mut ups, mut spa, mut index, mut to, mut to_https, mut code) = (0u8, Vec::new(), Vec::new(), true, false, String::new(), false, 301u16);
        match &s.kind {
            SiteKind::Proxy { locations, upstreams } => {
                for u in upstreams {
                    let mut f = new_up(&u.name, window, cx);
                    f.policy = u.policy;
                    f.servers = u.servers.iter().map(|v| new_srv(&v.addr, v.weight, v.backup, window, cx)).collect();
                    if let Some(m) = u.max_fails {
                        f.max_fails = mk_in(tr("默认 1", "Default 1"), &m.to_string(), window, cx);
                    }
                    if let Some(m) = u.fail_timeout {
                        f.fail_timeout = mk_in(tr("默认 10", "Default 10"), &m.to_string(), window, cx);
                    }
                    ups.push(f);
                }
                for l in locations {
                    let (group, https, addr) = match &l.backend {
                        web::Backend::Url(u) => {
                            let (sch, a) = split_scheme(u);
                            (None, sch == 1, a)
                        }
                        web::Backend::Group { https, name } => (upstreams.iter().position(|u| &u.name == name), *https, String::new()),
                    };
                    let mut f = new_loc(&l.path, group, https, &addr, window, cx);
                    (f.exact, f.ws, f.host, f.strip, f.regex) = (l.exact, l.ws, l.host, l.strip, l.regex);
                    if let Some(c) = &l.cache {
                        set_loc_cache(&mut f, c, window, cx);
                    }
                    f.pc.set_browser(&l.browser, window, cx);
                    if let Some(t) = l.timeout {
                        f.timeout = mk_in(tr("秒", "sec"), &t.to_string(), window, cx);
                    }
                    locs.push(f);
                }
            }
            SiteKind::Static { spa: a, index: b } => (kind, spa, index) = (1, *a, *b),
            SiteKind::Redirect { to: t, code: c } => {
                kind = 2;
                let (sch, a) = split_scheme(t);
                (to, to_https, code) = (a, sch == 1, *c);
            }
        }
        SiteDrawer {
            file: file.to_string(),
            name: s.name.clone(),
            enabled,
            modified: false,
            from_conf: false,
            lost: Vec::new(),
            old_text: None,
            raw: None,
            rawed: None,
            menu: Menu::Domains,
            ed: None,
            kind,
            ls,
            ipv6: s.ipv6,
            hsts: s.hsts,
            cert,
            https_port,
            h2: !s.adv.no_http2,
            h3: s.adv.http3,
            ocsp: s.adv.ocsp,
            hsts_age: s.adv.hsts_age.unwrap_or(31536000),
            hsts_sub: s.adv.hsts_sub,
            hsts_pre: s.adv.hsts_preload,
            http_mode,
            tls,
            cipher_mode,
            ciphers,
            warn,
            max_body: mk_in(tr("如 100m,留空沿用全局设置", "e.g. 100m, leave empty for global default"), s.adv.max_body.as_deref().unwrap_or(""), window, cx),
            timeout: mk_in(tr("沿用全局", "Global default"), &s.adv.read_timeout.map(|t| t.to_string()).unwrap_or_default(), window, cx),
            connect_timeout: mk_in(tr("沿用全局", "Global default"), &s.adv.connect_timeout.map(|t| t.to_string()).unwrap_or_default(), window, cx),
            send_timeout: mk_in(tr("沿用全局", "Global default"), &s.adv.send_timeout.map(|t| t.to_string()).unwrap_or_default(), window, cx),
            locs,
            ups,
            spa,
            index,
            to: mk_in("example.com", &to, window, cx),
            to_https,
            code,
            x: extra::Extra::new(&s.adv, window, cx),
        }
    }

    /// 表单 → 站点模型(并检查)
    fn to_spec(&self, cx: &App) -> Result<SiteSpec, String> {
        let mut listeners = Vec::new();
        if self.https() && self.cert.is_none() {
            return Err(tr("开启 HTTPS 还没选证书", "Select a certificate before enabling HTTPS").into());
        }
        let https_port: u16 = if self.https() { val(&self.https_port, cx).parse().map_err(|_| tr("HTTPS 端口要填 1–65535 的数字", "HTTPS port must be a number between 1 and 65535").to_string())? } else { 443 };
        for (i, f) in self.ls.iter().enumerate() {
            let port: u16 = val(&f.port, cx).parse().map_err(|_| if is_en() { format!("HTTP port for domain group {} must be a number between 1 and 65535", i + 1) } else { format!("第 {} 组域名的 HTTP 端口要填 1–65535 的数字", i + 1) })?;
            let domains = web::split_domains(&f.domains.read(cx).value());
            // 这组开了 HTTPS:按「HTTP 访问」决定明文监听是跳转、直接访问还是不监听
            if !(f.ssl && self.http_mode == 2) {
                listeners.push(web::Listener { domains: domains.clone(), port, cert: None, force_https: f.ssl && self.http_mode == 0 });
            }
            if f.ssl {
                listeners.push(web::Listener { domains, port: https_port, cert: self.cert.clone(), force_https: false });
            }
        }
        let kind = match self.kind {
            0 => {
                let mut upstreams = Vec::new();
                for u in &self.ups {
                    let mut servers = Vec::new();
                    for s in &u.servers {
                        let w = val(&s.weight, cx);
                        servers.push(web::UServer { addr: val(&s.addr, cx), weight: if w.is_empty() { 1 } else { w.parse().map_err(|_| tr("权重要填 1–100 的整数", "Weight must be an integer between 1 and 100").to_string())? }, backup: s.backup });
                    }
                    upstreams.push(web::Upstream { name: val(&u.name, cx), policy: u.policy, servers, max_fails: opt_num(&u.max_fails, tr("失败次数", "Max fails"), cx)?, fail_timeout: opt_num(&u.fail_timeout, tr("摘除时间", "Fail timeout"), cx)? });
                }
                let mut locations = Vec::new();
                for l in &self.locs {
                    let backend = match l.group {
                        Some(g) => web::Backend::Group { https: l.https, name: upstreams.get(g).map(|u| u.name.clone()).unwrap_or_default() },
                        None => {
                            let a = val(&l.addr, cx);
                            web::Backend::Url(if a.contains("://") { a } else { format!("{}://{a}", if l.https { "https" } else { "http" }) })
                        }
                    };
                    locations.push(web::Location { path: val(&l.path, cx), exact: l.exact, regex: l.regex, backend, ws: l.ws, host: l.host, timeout: opt_num(&l.timeout, tr("读取超时", "Read timeout"), cx)?, strip: l.strip, cache: read_loc_cache(l, cx)?, browser: l.pc.read_browser(cx).map_err(|e| format!("{}:{e}", val(&l.path, cx)))? });
                }
                SiteKind::Proxy { locations, upstreams }
            }
            1 => SiteKind::Static { spa: self.spa, index: self.index },
            _ => {
                let a = val(&self.to, cx);
                SiteKind::Redirect { to: if a.contains("://") { a } else { format!("{}://{a}", if self.to_https { "https" } else { "http" }) }, code: self.code }
            }
        };
        let tls_protocols = (self.tls != [false, false, true, true]).then(|| web::TLS_VERSIONS.iter().zip(self.tls).filter(|(_, on)| *on).map(|(v, _)| v.to_string()).collect::<Vec<_>>());
        let ciphers = if self.cipher_mode < 3 { Some(web::CIPHER_PRESETS[self.cipher_mode].1.to_string()) } else { Some(self.ciphers.read(cx).value().split_whitespace().collect::<String>()) }.filter(|v| !v.is_empty());
        let adv = web::Advanced { max_body: Some(val(&self.max_body, cx)).filter(|v| !v.is_empty()), read_timeout: opt_num(&self.timeout, tr("读取超时", "Read timeout"), cx)?, connect_timeout: opt_num(&self.connect_timeout, tr("连接超时", "Connect timeout"), cx)?, send_timeout: opt_num(&self.send_timeout, tr("发送超时", "Send timeout"), cx)?, tls_protocols, ciphers, no_http2: !self.h2, http3: self.h3, ocsp: self.ocsp, hsts_age: (self.hsts_age != 31536000).then_some(self.hsts_age), hsts_sub: self.hsts_sub, hsts_preload: self.hsts_pre, ..Default::default() };
        let adv = self.x.fill(adv, self.kind == 1, self.kind == 0, cx)?;
        let spec = SiteSpec { name: self.name.clone(), kind, hsts: self.hsts && self.https(), listeners, ipv6: self.ipv6, adv };
        spec.check()?;
        Ok(spec)
    }

    /// 编辑窗口开着就关掉它,返回是否关了
    pub(super) fn close_edit(&mut self) -> bool {
        self.ed.take().is_some()
    }

    pub(super) fn set_menu(&mut self, m: Menu) {
        self.menu = m;
    }

    fn menus(&self) -> Vec<(Menu, IconName, &'static str)> {
        if self.raw.is_some() {
            return vec![(Menu::Raw, IconName::FileText, tr("配置原文", "Raw Config"))];
        }
        let mut v = vec![(Menu::Domains, IconName::Globe, tr("域名设置", "Domains"))];
        match self.kind {
            0 => {
                v.push((Menu::Proxy, IconName::ArrowRightLeft, tr("反向代理", "Reverse Proxy")));
                v.push((Menu::Balance, IconName::Network, tr("负载均衡", "Load Balancing")));
            }
            1 => v.push((Menu::Content, IconName::Folder, tr("站点内容", "Site Content"))),
            _ => v.push((Menu::Content, IconName::Route, tr("跳转", "Redirect"))),
        }
        v.push((Menu::Https, IconName::Lock, "HTTPS"));
        v.push((Menu::Limits, IconName::Gauge, tr("流量限制", "Rate Limits")));
        v.push((Menu::Advanced, IconName::SlidersHorizontal, tr("高级", "Advanced")));
        if self.rawed.is_some() {
            v.push((Menu::Raw, IconName::FileText, tr("配置原文", "Raw Config")));
        }
        v
    }
}

/// 出错时跳到相关菜单
fn menu_for_error(e: &str) -> Option<Menu> {
    let lo = e.to_ascii_lowercase();
    if e.starts_with("代理缓存") || lo.starts_with("proxy cache") {
        Some(Menu::Proxy)
    } else if e.contains("后端组") || e.contains("成员") || e.contains("权重") || e.contains("摘除") || lo.contains("upstream") || lo.contains("member") || lo.contains("weight") || lo.contains("fail") {
        Some(Menu::Balance)
    } else if e.contains("location") || e.contains("后端地址") || e.contains("路径") || e.contains("去掉前缀") || lo.contains("backend") || lo.contains("path") || lo.contains("strip") {
        Some(Menu::Proxy)
    } else if e.contains("证书") || e.contains("HTTPS") || lo.contains("certificate") || lo.contains("https") {
        Some(Menu::Https)
    } else if e.contains("域名") || e.contains("监听") || e.contains("端口") || e.contains("重复") || lo.contains("domain") || lo.contains("listen") || lo.contains("port") || lo.contains("duplicate") {
        Some(Menu::Domains)
    } else if e.contains("请求速率") || e.contains("并发连接") || e.contains("限速") || e.contains("不限制的 IP") || lo.contains("request rate") || lo.contains("concurrent") || lo.contains("burst") || lo.contains("speed") {
        Some(Menu::Limits)
    } else if e.contains("缓存") || e.contains("防盗链") || e.contains("首页") || lo.contains("cache") || lo.contains("hotlink") || lo.contains("index") {
        Some(Menu::Content)
    } else if e.contains("上传") || e.contains("超时") || e.contains("压缩") || e.contains("IP") || e.contains("认证") || e.contains("响应头") || e.contains("日志") || e.contains("错误页") || e.contains("重写") || e.contains("代理") || lo.contains("timeout") || lo.contains("compress") || lo.contains("gzip") || lo.contains("auth") || lo.contains("header") || lo.contains("log") || lo.contains("error page") || lo.contains("rewrite") {
        Some(Menu::Advanced)
    } else {
        None
    }
}

pub(super) fn caption(s: impl Into<SharedString>) -> Div {
    div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(s.into())
}

fn sub_card() -> Div {
    div().flex_shrink_0().flex().flex_col().gap(px(10.0)).p(px(12.0)).rounded(px(t::RADIUS_MD)).border_1().border_color(c::field_border())
}

fn add_btn(id: &'static str, text: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .flex_shrink_0()
        .w_full()
        .h(px(34.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .rounded(px(t::RADIUS_MD))
        .border_1()
        .border_dashed()
        .border_color(c::field_border())
        .text_size(px(t::TYPE_CONTROL))
        .text_color(c::secondary())
        .cursor_pointer()
        .hover(|s| s.bg(c::field_hover()).text_color(c::text()))
        .child(icon(IconName::Plus, 13.0, c::secondary()))
        .child(text)
}

fn section(title: &'static str, sub: &'static str) -> Div {
    div().flex_shrink_0().flex().flex_col().gap(px(3.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(title)).child(caption(sub))
}

impl Home {
    fn sdm(&mut self) -> Option<&mut SiteDrawer> {
        self.web_mut().sd.as_deref_mut()
    }

    fn sd(&self) -> Option<&SiteDrawer> {
        self.web_ui().sd.as_deref()
    }

    /// 供网站页打开站点抽屉：若该站点是应用生成的老版裸 conf（`spec.is_none()`），自动按应用模型升级为结构化 `SiteSpec` 打开可视化抽屉
    pub(super) fn web_open_drawer_or_upgrade(
        &mut self,
        e: &SiteEntry,
        owner: Option<&(String, String, Option<String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if e.spec.is_none()
            && let Some((aid, sname, host_opt)) = owner
            && let Some((app_spec, svc)) = self
                .dock
                .apps
                .snap
                .apps
                .iter()
                .filter_map(|r| r.spec.as_ref())
                .find(|sp| sp.id == *aid)
                .and_then(|sp| sp.services.iter().find(|sv| sv.name == *sname).map(|sv| (sp.clone(), sv.clone())))
        {
            let (hp, hsp) = self.web_target().ports;
            let upgraded = if let Some(h) = host_opt
                && let Some(dom) = svc.domains.iter().find(|d| d.host.trim().eq_ignore_ascii_case(h))
            {
                crate::apps::build_domain_site_spec(&app_spec, &svc, dom, hp, hsp, None)
            } else {
                crate::apps::build_site_spec(&app_spec, &svc, hp, hsp, None)
            };
            let mut target = self.web_target();
            target.ports = (hp, hsp);
            let text = if e.text.trim().is_empty() {
                web::render_site(&upgraded, &target)
            } else {
                e.text.clone()
            };
            let synthetic = SiteEntry {
                file: e.file.clone(),
                enabled: e.enabled,
                spec: Some(upgraded),
                modified: false,
                from_conf: false,
                lost: Vec::new(),
                text,
                sha256: e.sha256.clone(),
            };
            self.web_open_drawer(&synthetic, window, cx);
            return;
        }
        self.web_open_drawer(e, window, cx);
    }

    /// 供应用页按单个域名原地弹出独立网站配置抽屉（不跳转到网站页）：
    /// - 每个域名独立对应 `app-<id>-<svc>-<host>.conf`，证书/限流/路径/日志互不干扰；
    /// - 若服务器已有该域名的结构化 `SiteSpec` 则直接打开；否则基于应用域名模型构造（若存在旧版服务级合并配置则继承其高级规则）。
    pub(crate) fn web_open_app_domain_site_drawer(
        &mut self,
        spec: &crate::apps::AppSpec,
        svc: &crate::apps::AppService,
        domain: &crate::apps::AppDomain,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.web_ensure_loaded();
        let sname = crate::apps::domain_site_name(&spec.id, &svc.name, &domain.host);
        let file_on = format!("{sname}.conf");
        let file_off = format!("{sname}.conf.off");
        let existing = self
            .web_state()
            .and_then(|st| st.sites.iter().find(|e| e.file == file_on || e.file == file_off))
            .cloned();
        if let Some(entry) = existing
            && entry.spec.is_some()
        {
            self.web_open_drawer(&entry, window, cx);
            return;
        }
        let legacy_file = format!("{}.conf", crate::apps::site_name(&spec.id, &svc.name));
        let legacy_spec = self
            .web_state()
            .and_then(|st| st.sites.iter().find(|e| e.file == legacy_file))
            .and_then(|e| e.spec.clone());
        let (hp, hsp) = match &self.dock.apps.snap.edge {
            crate::apps::EdgeStatus::Ready { http_port, https_port, .. } => (*http_port, *https_port),
            _ => self.web_target().ports,
        };
        let site_spec = crate::apps::build_domain_site_spec(spec, svc, domain, hp, hsp, legacy_spec.as_ref());
        let mut target = self.web_target();
        target.ports = (hp, hsp);
        let text = web::render_site(&site_spec, &target);
        let synthetic = SiteEntry {
            file: file_on,
            enabled: true,
            spec: Some(site_spec),
            modified: false,
            from_conf: false,
            lost: Vec::new(),
            text,
            sha256: None,
        };
        self.web_open_drawer(&synthetic, window, cx);
    }

    pub(super) fn web_open_drawer(&mut self, e: &SiteEntry, window: &mut Window, cx: &mut Context<Self>) {
        // 没有 Otter 头部的外部配置:抽屉里只放原文编辑
        let dummy;
        let spec = match &e.spec {
            Some(s) => s,
            None => {
                dummy = SiteSpec { name: e.file.trim_end_matches(".off").trim_end_matches(".conf").to_string(), kind: SiteKind::Static { spa: false, index: false }, listeners: Vec::new(), ipv6: false, hsts: false, adv: web::Advanced::default() };
                &dummy
            }
        };
        let sd = SiteDrawer::from_spec(&e.file, e.enabled, spec, window, cx, self.web_target().ports, &|d, p, w, cx| {
            let mk = |v: &str, w: &mut Window, cx: &mut Context<Home>| mk_in("", v, w, cx);
            LForm { domains: mk(d, w, cx), port: mk(&p.to_string(), w, cx), ssl: false, cert: None, force: false }
        });
        let mut sd = sd;
        sd.modified = e.modified;
        sd.from_conf = e.from_conf;
        sd.lost = e.lost.clone();
        sd.old_text = (e.modified && e.from_conf).then(|| e.text.clone());
        if e.spec.is_none() {
            let text = e.text.clone();
            let area = cx.new(|cx| EditorState::new(window, cx).language("bash").line_number(true));
            area.update(cx, |s, cx| s.set_value(text.as_str(), window, cx));
            cx.observe(&area, |_, _, cx| cx.notify()).detach();
            sd.raw = Some(area);
            sd.menu = Menu::Raw;
        } else {
            let text = e.text.clone();
            let area = cx.new(|cx| EditorState::new(window, cx).language("bash").line_number(true));
            area.update(cx, |s, cx| s.set_value(text.as_str(), window, cx));
            cx.observe(&area, |_, _, cx| cx.notify()).detach();
            sd.rawed = Some(area);
        }
        let w = self.web_mut();
        w.sd = Some(Box::new(sd));
        w.err = None;
        w.ins.clear();
        w.area.clear();
        w.stack.clear();
        w.dlg = Some(Dlg::Drawer);
        cx.notify();
    }

    pub(super) fn web_sd_save(&mut self, cx: &mut Context<Self>) {
        let tg = self.web_target();
        let Some(sd) = self.sd() else { return };
        let enabled = sd.enabled;
        let raw_box = sd.raw.as_ref().or(sd.rawed.as_ref().filter(|_| sd.menu == Menu::Raw));
        if let Some(raw) = raw_box {
            let (file, text) = (sd.file.clone(), raw.read(cx).value().to_string());
            match web::site_raw_script(&file, &text) {
                Ok(script) => {
                    let script = self.web_state().map(|st| st.guard(script.clone(), &[web::site_path(&file)])).unwrap_or(script);
                    self.web_mut().err = None;
                    self.web_run(tr("保存配置", "Save Config"), script, OpTag::Save, cx);
                }
                Err(e) => self.web_mut().err = Some(e),
            }
            cx.notify();
            return;
        }
        let saved_spec = std::cell::RefCell::new(None::<SiteSpec>);
        match sd.to_spec(cx).and_then(|s| {
            *saved_spec.borrow_mut() = Some(s.clone());
            web::site_save_script_from(&s, enabled, &tg, sd.old_text.as_deref())
        }) {
            Ok(mut script) => {
                let sp = saved_spec.into_inner();
                let n = sp.as_ref().map(|s| s.name.clone()).unwrap_or_default();
                // 若首次从旧版服务合并配置升级为按域名独立站点：一并把同服务其余域名拆出并清理旧合并文件，避免 duplicate server_name
                if let Some((aid, sname, Some(cur_host))) = crate::apps::parse_app_site_name(&n, &self.dock.apps.snap.apps) {
                    let legacy_file = format!("{}.conf", crate::apps::site_name(&aid, &sname));
                    let has_legacy = self.web_state().is_some_and(|st| st.sites.iter().any(|e| e.file == legacy_file));
                    if has_legacy
                        && let Some((app_spec, svc)) = self
                            .dock
                            .apps
                            .snap
                            .apps
                            .iter()
                            .filter_map(|r| r.spec.as_ref())
                            .find(|a| a.id == aid)
                            .and_then(|a| a.services.iter().find(|sv| sv.name == sname).map(|sv| (a.clone(), sv.clone())))
                    {
                        let (hp, hsp) = tg.ports;
                        let mut prep = format!("rm -f '{w}/conf/conf.d/{legacy_file}'\n", w = crate::srvdata::WEB);
                        for d in svc.domains.iter().filter(|d| !d.host.trim().is_empty() && !d.host.trim().eq_ignore_ascii_case(&cur_host)) {
                            let other_name = crate::apps::domain_site_name(&aid, &sname, &d.host);
                            let other_spec = crate::apps::build_domain_site_spec(&app_spec, &svc, d, hp, hsp, None);
                            let other_conf = web::render_site(&other_spec, &tg);
                            prep += &format!(
                                "if [ ! -f '{w}/conf/conf.d/{other_name}.conf' ]; then\ncat >'{w}/conf/conf.d/{other_name}.conf' <<'OTTER_MIG_EOF'\n{other_conf}OTTER_MIG_EOF\nchmod 640 '{w}/conf/conf.d/{other_name}.conf'\nfi\n",
                                w = crate::srvdata::WEB
                            );
                        }
                        script = format!("{prep}{script}");
                    }
                }
                let paths = [web::site_path(&format!("{n}.conf")), web::site_path(&format!("{n}.conf.off"))];
                let script = self.web_state().map(|st| st.guard(script.clone(), &paths)).unwrap_or(script);
                self.web_mut().pending_saved_site = sp;
                self.web_mut().err = None;
                self.web_run(tr("保存站点", "Save Site"), script, OpTag::Save, cx);
            }
            Err(e) => {
                if let (Some(m), Some(sd)) = (menu_for_error(&e), self.sdm()) {
                    sd.menu = m;
                }
                self.web_mut().err = Some(e);
            }
        }
        cx.notify();
    }

    pub(super) fn web_sd_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(sd) = self.sd() else { return Vec::new() };
        let menu = sd.menu;
        let kind_label = if sd.raw.is_some() { tr("外部配置", "External Config") } else { [tr("反向代理", "Reverse Proxy"), tr("静态站点", "Static Site"), tr("跳转", "Redirect")][sd.kind.min(2) as usize] };
        let app_owner = crate::apps::parse_app_site_name(&sd.name, &self.dock.apps.snap.apps);
        let head = div()
            .h(px(52.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(16.0))
            .border_b_1()
            .border_color(c::border())
            .child(icon(IconName::Globe, 16.0, c::secondary()))
            .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(SharedString::from(if is_en() { format!("Site Settings · {}", sd.name) } else { format!("站点设置 · {}", sd.name) })))
            .child(pill(kind_label, c::secondary(), c::idle_soft()))
            .when_some(app_owner, |d, (aid, sname, _)| d.child(pill(if is_en() { format!("App · {aid}/{sname}") } else { format!("应用 · {aid}/{sname}") }, c::accent(), c::accent_soft())))
            .child(div().flex_1())
            .child(tip(icon_btn(("web-sd-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.web_close(cx))), tr("关闭", "Close")));
        let mut nav = div().w(px(176.0)).flex_shrink_0().h_full().flex().flex_col().gap(px(2.0)).p(px(8.0)).border_r_1().border_color(c::border());
        for (i, (m, ic, label)) in sd.menus().into_iter().enumerate() {
            let badge = match m {
                Menu::Proxy => Some(sd.locs.len()),
                Menu::Balance => Some(sd.ups.len()),
                _ => None,
            }
            .filter(|n| *n > 0);
            let on = m == menu;
            nav = nav.child(
                div()
                    .id(("web-sd-menu", i))
                    .h(px(34.0))
                    .px(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .rounded(px(t::RADIUS_MD))
                    .cursor_pointer()
                    .text_size(px(t::TYPE_CONTROL))
                    .when(on, |d| d.bg(c::accent_soft()).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                    .when(!on, |d| d.text_color(c::muted()).hover(|s| s.bg(c::field_hover()).text_color(c::text())))
                    .child(icon(ic, 14.0, if on { c::text() } else { c::muted() }))
                    .child(div().flex_1().child(label))
                    .children(badge.map(|n| pill(n.to_string(), c::muted(), c::idle_soft())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(sd) = this.sdm() {
                            sd.menu = m;
                        }
                        cx.notify();
                    })),
            );
        }
        let content = match menu {
            Menu::Domains => self.sd_domains(cx),
            Menu::Proxy => self.sd_proxy(cx),
            Menu::Balance => self.sd_balance(cx),
            Menu::Content => self.sd_content(cx),
            Menu::Https => self.sd_https(cx),
            Menu::Advanced => self.sd_advanced(cx),
            Menu::Limits => self.sd_limits(cx),
            Menu::Raw => self.sd_raw(cx),
        };
        let body = div().flex_1().min_h_0().flex().flex_row().child(nav).child(div().id("web-sd-body").flex_1().min_w_0().h_full().overflow_y_scroll().p(px(if menu == Menu::Raw { 0.0 } else { 20.0 })).flex().flex_col().gap(px(14.0)).child(content));
        let warn = self
            .sd()
            .and_then(|sd| match (sd.modified, sd.from_conf) {
                (true, true) if sd.lost.is_empty() => sd.warn.clone(),
                (true, true) => {
                    let shown: Vec<String> = sd.lost.iter().take(3).cloned().collect();
                    Some(if is_en() {
                        format!("Config contains {} items not managed by Otter (preserved on save): {}{}", sd.lost.len(), shown.join("; "), if sd.lost.len() > 3 { " …" } else { "" })
                    } else {
                        format!("配置里有 {} 项 Otter 不管理的内容,保存时会原样保留:{}{}", sd.lost.len(), shown.join(";"), if sd.lost.len() > 3 { " …" } else { "" })
                    })
                }
                (true, false) => Some(tr("配置被手工改过,且有 Otter 读不懂的结构:保存会按表单重新生成,手工改动会被覆盖", "Config was manually edited with structures Otter cannot parse: saving will regenerate from the form and overwrite manual edits").to_string()),
                _ => sd.warn.clone(),
            })
            .map(|w| (w, c::warn()));
        let err = self.web_ui().err.clone().map(|e| (e, c::danger())).or(warn);
        let foot = self.web_footer(err, tr("保存", "Save"), true, cx);
        let mut v = vec![crate::ui::drawer("web-sd", 860.0, false, |_, _, _| {}, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element()];
        v.extend(self.sd_edit_dialog(window, cx));
        v
    }

    // ---------------------------------------------------------------- 表格与编辑窗口的公用部件

    pub(super) fn web_sd_edit(&mut self, kind: EdKind, slot: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let (hp, _) = self.web_target().ports;
        let Some(sd) = self.sd() else { return };
        let draft = match (kind, slot) {
            (EdKind::Listener, Some(i)) => sd.ls.get(i).map(|f| Draft::L(dup_l(f, window, cx))),
            (EdKind::Listener, None) => {
                Some(Draft::L(LForm { domains: mk_in(tr("example.com,多个用空格分隔", "example.com, separate multiple with spaces"), "", window, cx), port: mk_in("", &hp.to_string(), window, cx), ssl: false, cert: None, force: false }))
            }
            (EdKind::Loc, Some(i)) => sd.locs.get(i).map(|l| Draft::Loc(dup_loc(l, window, cx))),
            (EdKind::Loc, None) => {
                let used: Vec<String> = sd.locs.iter().map(|l| val(&l.path, cx)).collect();
                let path = ["/api/", "/static/", "/admin/", "/ws/"].into_iter().find(|p| !used.iter().any(|u| u == p)).unwrap_or("/new/");
                Some(Draft::Loc(new_loc(path, None, false, "", window, cx)))
            }
            (EdKind::Up, Some(i)) => sd.ups.get(i).map(|u| Draft::Up(dup_up(u, window, cx))),
            (EdKind::Up, None) => Some(Draft::Up(new_up(&format!("group{}", sd.ups.len() + 1), window, cx))),
            (EdKind::Header | EdKind::ErrPage | EdKind::Rewrite | EdKind::User, _) => extra::open_draft(sd, kind, slot, window, cx),
            _ => None,
        };
        if let (Some(draft), Some(sd)) = (draft, self.sdm()) {
            sd.ed = Some(SdEdit { kind, slot, draft, err: None, tab: 0 });
        }
        cx.notify();
    }

    /// 编辑窗口点「确定」:校验草稿,通过就写回列表
    fn web_sd_edit_ok(&mut self, cx: &mut Context<Self>) {
        let certs: Vec<CertEntry> = self.web_state().map(|s| s.certs.clone()).unwrap_or_default();
        let Some(sd) = self.sdm() else { return };
        let Some(mut ed) = sd.ed.take() else { return };
        let check: Result<(), String> = match (&ed.kind, &ed.draft) {
            (EdKind::Listener, Draft::L(f)) => {
                if web::split_domains(&f.domains.read(cx).value()).is_empty() {
                    Err(tr("域名不能为空", "Domains cannot be empty").into())
                } else if val(&f.port, cx).parse::<u16>().is_err() {
                    Err(tr("HTTP 端口要填 1–65535 的数字", "HTTP port must be a number between 1 and 65535").into())
                } else {
                    Ok(())
                }
            }
            (_, Draft::Loc(l)) => {
                if !val(&l.path, cx).starts_with('/') {
                    Err(tr("路径要以 / 开头", "Path must start with /").into())
                } else if l.group.is_none() && val(&l.addr, cx).is_empty() {
                    Err(tr("后端地址不能为空", "Backend address cannot be empty").into())
                } else {
                    opt_num(&l.timeout, tr("读取超时", "Read timeout"), cx).map(|_| ())
                }
            }
            (_, Draft::Up(u)) => {
                if val(&u.name, cx).is_empty() {
                    Err(tr("名称不能为空", "Name cannot be empty").into())
                } else if u.servers.is_empty() || u.servers.iter().any(|s| val(&s.addr, cx).is_empty()) {
                    Err(tr("成员地址不能为空,至少要有一个成员", "Member address cannot be empty; at least one member is required").into())
                } else {
                    Ok(())
                }
            }
            (_, Draft::Kv(f)) => extra::commit(sd, ed.kind, ed.slot, f, cx),
            _ => Ok(()),
        };
        if let Err(e) = check {
            ed.err = Some(e);
            sd.ed = Some(ed);
            cx.notify();
            return;
        }
        // 第一次给站点开 HTTPS:顺手选一张覆盖这些域名的证书
        if let Draft::L(f) = &ed.draft {
            if f.ssl && sd.cert.is_none() {
                let doms = web::split_domains(&f.domains.read(cx).value());
                sd.cert = certs.iter().find(|c| !doms.is_empty() && doms.iter().all(|d| c.covers(d))).map(|c| c.name.clone());
            }
        }
        match ed.draft {
            Draft::L(f) => match ed.slot {
                Some(i) => {
                    if let Some(x) = sd.ls.get_mut(i) {
                        *x = f;
                    }
                }
                None => sd.ls.push(f),
            },
            Draft::Loc(f) => match ed.slot {
                Some(i) => {
                    if let Some(x) = sd.locs.get_mut(i) {
                        *x = f;
                    }
                }
                None => sd.locs.push(f),
            },
            Draft::Up(f) => match ed.slot {
                Some(i) => {
                    if let Some(x) = sd.ups.get_mut(i) {
                        *x = f;
                    }
                }
                None => sd.ups.push(f),
            },
            Draft::Kv(_) => {}
        }
        cx.notify();
    }

    fn ed_l(&mut self) -> Option<&mut LForm> {
        match &mut self.sdm()?.ed.as_mut()?.draft {
            Draft::L(f) => Some(f),
            _ => None,
        }
    }

    fn ed_loc(&mut self) -> Option<&mut LocForm> {
        match &mut self.sdm()?.ed.as_mut()?.draft {
            Draft::Loc(f) => Some(f),
            _ => None,
        }
    }

    fn ed_up(&mut self) -> Option<&mut UpForm> {
        match &mut self.sdm()?.ed.as_mut()?.draft {
            Draft::Up(f) => Some(f),
            _ => None,
        }
    }

    /// 编辑路径窗口里的下拉:按钮显示当前项,点开一个固定宽度的面板(带说明);`which` 是它在 `LocForm.open` 里的编号
    fn loc_sel(&self, id: &'static str, menu_w: f32, items: Vec<crate::ui::MenuItem>, cur: usize, which: u8, open: u8, pick: impl Fn(&mut LocForm, usize) + 'static, cx: &mut Context<Self>) -> Div {
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let label = items.get(cur).map(|m| m.label.clone()).unwrap_or_default();
        let on = open == which;
        let mut d = div().relative().flex_shrink_0().child(
            div()
                .id(id)
                .h(px(crate::ui::FIELD_H))
                .px(px(14.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(if on { c::accent().opacity(0.65) } else { c::field_border() })
                .bg(c::field())
                .text_size(px(t::TYPE_BODY))
                .text_color(c::text())
                .cursor_pointer()
                .hover(|s| s.bg(c::field_hover()))
                .child(label)
                .child(icon(IconName::ChevronDown, 14.0, c::ghost()))
                .on_click(move |_, _, cx| {
                    e1.update(cx, |h, cx| {
                        if let Some(l) = h.ed_loc() {
                            l.open = if l.open == which { 0 } else { which };
                        }
                        cx.notify();
                    })
                }),
        );
        if on {
            d = d.child(div().absolute().top(px(crate::ui::FIELD_H + 4.0)).left_0().w(px(menu_w)).h(px(0.0)).child(crate::ui::dropdown_menu(
                id,
                items,
                Some(cur),
                crate::ui::MenuSide::Below,
                0.0,
                move |i, _, cx| {
                    e2.update(cx, |h, cx| {
                        if let Some(l) = h.ed_loc() {
                            pick(l, i);
                            l.open = 0;
                        }
                        cx.notify();
                    })
                },
                move |_, cx| {
                    e3.update(cx, |h, cx| {
                        if let Some(l) = h.ed_loc() {
                            l.open = 0;
                        }
                        cx.notify();
                    })
                },
            )));
        }
        d
    }

    /// 编辑窗口(盖在抽屉上):内容按 `SdEdit.kind` 不同
    fn sd_edit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sd = self.sd()?;
        let ed = sd.ed.as_ref()?;
        let new = ed.slot.is_none();
        let (title, sub): (&'static str, &'static str) = match ed.kind {
            EdKind::Listener => (if new { tr("添加域名", "Add Domain") } else { tr("编辑域名", "Edit Domain") }, tr("一组域名 + HTTP 端口,可同时开启 HTTPS", "A group of domains + HTTP port, with optional HTTPS")),
            EdKind::Loc => (if new { tr("添加路径", "Add Path") } else { tr("编辑路径", "Edit Path") }, tr("按路径把请求转发到后端;最长的路径优先匹配", "Forward requests to backends by path; longest path matches first")),
            EdKind::Up => (if new { tr("添加后端组", "Add Upstream Group") } else { tr("编辑后端组", "Edit Upstream Group") }, tr("把一组后端定义成 upstream,多条路径可以共用", "Define a group of backends as an upstream shared by multiple paths")),
            k => extra::dialog_title(k, new),
        };
        let mut body = div().flex().flex_col().gap(px(20.0));
        match &ed.draft {
            Draft::L(f) => {
                let sp = val(&sd.https_port, cx);
                let mode = [tr("跳转到 HTTPS", "Redirect to HTTPS"), tr("可直接访问", "Allow Direct"), tr("禁止访问", "Disabled")][sd.http_mode.min(2) as usize];
                let summary = if f.ssl {
                    let cert_name = sd.cert.as_deref().unwrap_or(tr("(确定后自动选择)", "(auto-selected on confirm)"));
                    if is_en() {
                        format!("Port {sp} · Cert {cert_name} · HTTP {mode}")
                    } else {
                        format!("端口 {sp} · 证书 {cert_name} · HTTP {mode}")
                    }
                } else {
                    tr("关闭:只提供 HTTP 访问", "Off: HTTP only").to_string()
                };
                let ssl = f.ssl;
                let ssl_desc: SharedString = if ssl { summary.into() } else { tr("证书、HTTP 访问方式、TLS 版本在「HTTPS」菜单里设置,对整个站点生效", "Certificate, HTTP access mode, and TLS versions are configured in the HTTPS tab for the entire site").into() };
                let https = crate::ui::form_check("web-sd-ed-ssl", ssl, tr("同时开启 HTTPS", "Enable HTTPS"), ssl_desc).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(m) = this.ed_l() {
                        m.ssl = !m.ssl;
                    }
                    cx.notify();
                }));
                body = body
                    .child(crate::ui::form_field(tr("域名", "Domains")).required().hint(tr("多个用空格分隔", "Separate multiple with spaces")).child(crate::ui::text_field(&f.domains)))
                    .child(crate::ui::form_field(tr("HTTP 端口", "HTTP Port")).hint(tr("明文访问的端口", "Port for plain HTTP access")).child(div().w(px(160.0)).child(crate::ui::text_field(&f.port))))
                    .child(https);
            }
            Draft::Loc(l) => {
                let groups: Vec<String> = sd.ups.iter().map(|u| val(&u.name, cx)).collect();
                let (exact, regex, cache, ws, host, strip) = (l.exact, l.regex, l.cache, l.ws, l.host, l.strip);
                let tab = ed.tab;
                // 标签:基本 / 缓存(开了缓存的标签上带个点)
                let mut tabs = div().flex().flex_row().items_center().gap(px(4.0)).pb(px(2.0));
                for (k, (name, ic)) in [(tr("基本", "Basic"), IconName::ArrowRightLeft), (tr("缓存", "Cache"), IconName::Database)].into_iter().enumerate() {
                    let active = tab == k as u8;
                    tabs = tabs.child(
                        div()
                            .id(("web-sd-ed-tab", k))
                            .h(px(30.0))
                            .px(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .text_size(px(t::TYPE_CONTROL))
                            .when(active, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                            .when(!active, |d| d.rounded(px(t::RADIUS_MD)).border_1().border_color(gpui_kit::transparent_black()).text_color(c::muted()).hover(|s| s.bg(c::field_hover()).text_color(c::secondary())))
                            .child(icon(ic, 14.0, if active { c::accent() } else { c::ghost() }))
                            .child(name)
                            .when(k == 1 && cache, |d| d.child(div().size(px(6.0)).rounded_full().bg(c::online())))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(e) = this.sdm().and_then(|sd| sd.ed.as_mut()) {
                                    e.tab = k as u8;
                                }
                                cx.notify();
                            })),
                    );
                }
                body = body.child(tabs);
                if tab == 0 {
                    let open = l.open;
                    let https = l.https;
                    let mut be_items = vec![crate::ui::MenuItem::new(tr("地址", "Address")).sub(tr("直接填一个后端地址", "Enter a single backend address"))];
                    for (gi, g) in groups.iter().enumerate() {
                        let glabel = if g.is_empty() {
                            if is_en() { format!("Upstream {}", gi + 1) } else { format!("后端组 {}", gi + 1) }
                        } else if is_en() {
                            format!("Upstream {g}")
                        } else {
                            format!("后端组 {g}")
                        };
                        be_items.push(crate::ui::MenuItem::new(glabel).sub(tr("负载均衡里的后端组", "Upstream group from Load Balancing")));
                    }
                    let be = self.loc_sel("web-sd-ed-be", 240.0, be_items, l.group.map_or(0, |g| g + 1), 2, open, |l, i| l.group = i.checked_sub(1), cx);
                    let proto = self.loc_sel("web-sd-ed-sch", 120.0, vec![crate::ui::MenuItem::new("http"), crate::ui::MenuItem::new("https")], https as usize, 3, open, |l, i| l.https = i == 1, cx);
                    let mode_cur = if regex { 2 } else if exact { 1 } else { 0 };
                    let modes = self.loc_sel(
                        "web-sd-ed-m",
                        280.0,
                        vec![
                            crate::ui::MenuItem::new(tr("前缀", "Prefix")).sub(tr("这个路径下的所有请求,最长的前缀优先", "All requests under this path; longest prefix wins")),
                            crate::ui::MenuItem::new(tr("精确", "Exact")).sub(tr("只匹配这一个地址", "Matches only this exact path")),
                            crate::ui::MenuItem::new(tr("正则", "Regex")).sub(tr("不区分大小写,优先于前缀,常用来给静态资源单独设缓存", "Case-insensitive, takes priority over prefix; great for static asset caching")),
                        ],
                        mode_cur,
                        1,
                        open,
                        |l, i| {
                            l.exact = i == 1;
                            l.regex = i == 2;
                            if i != 0 {
                                l.strip = false;
                            }
                        },
                        cx,
                    );
                    let (mode_hint, path_hint) = if regex {
                        (tr("正则:不区分大小写,优先于前缀匹配,常用来给静态资源单独设缓存", "Regex: case-insensitive, takes priority over prefix; ideal for static asset caching"), tr("如 \\.(js|css|png)$", "e.g. \\.(js|css|png)$"))
                    } else if exact {
                        (tr("精确:只匹配这一个地址", "Exact: matches only this exact path"), tr("以 / 开头,如 /health", "starts with /, e.g. /health"))
                    } else {
                        (tr("前缀:这个路径下的所有请求,最长的前缀优先", "Prefix: all requests under this path; longest prefix wins"), tr("以 / 开头,如 /、/api/", "starts with /, e.g. / or /api/"))
                    };
                    let row = || div().flex().flex_row().items_center().gap(px(8.0));
                    let match_hint = if is_en() { format!("{mode_hint}; path {path_hint}") } else { format!("{mode_hint};路径{path_hint}") };
                    body = body.child(crate::ui::form_field(tr("匹配", "Match")).required().hint(match_hint).child(row().child(modes).child(div().flex_1().min_w_0().child(crate::ui::text_field(&l.path).mono(true)))));
                    let fwd = if l.group.is_none() {
                        crate::ui::form_field(tr("转发到", "Forward To")).required().hint(tr("不写协议时用左边选的;也可以直接写 http://主机:端口", "Uses the selected scheme if omitted, or enter http://host:port directly")).child(row().child(be).child(proto).child(div().flex_1().min_w_0().child(crate::ui::text_field(&l.addr))))
                    } else {
                        crate::ui::form_field(tr("转发到", "Forward To")).required().hint(tr("转发给后端组成员用的协议;成员在「负载均衡」里设置", "Protocol for forwarding to upstream members; manage members in Load Balancing")).child(row().child(be).child(proto))
                    };
                    body = body.child(fwd);
                    let chk = |k: usize, on: bool, title: &'static str, desc: &'static str, f: fn(&mut LocForm)| {
                        crate::ui::form_check(("web-sd-ed-f", k), on, title, desc).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(l) = this.ed_loc() {
                                f(l);
                            }
                            cx.notify();
                        }))
                    };
                    let prefix = !exact && !regex;
                    body = body.child(
                        crate::ui::form_field(tr("转发选项", "Forward Options")).child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(14.0))
                                .child(chk(0, ws, "WebSocket", tr("转发 Upgrade 头,实时推送、聊天等长连接需要", "Forward Upgrade headers for real-time push, chat, and persistent connections"), |l| l.ws = !l.ws))
                                .child(chk(1, host, tr("透传 Host", "Pass Host Header"), tr("把访客请求的域名原样传给后端", "Forward the visitor's requested hostname as-is to the backend"), |l| l.host = !l.host))
                                .child(chk(2, strip, tr("去掉路径前缀", "Strip Path Prefix"), if prefix { tr("如 /api/users 转发成 /users", "e.g. /api/users forwards as /users") } else { tr("只对前缀匹配有效", "Only applies to prefix matching") }, |l| {
                                    if !l.exact && !l.regex {
                                        l.strip = !l.strip
                                    }
                                }).when(!prefix, |d| d.opacity(0.5))),
                        ),
                    );
                    body = body.child(crate::ui::form_field(tr("读取超时", "Read Timeout")).note(tr("秒", "sec")).hint(tr("留空沿用站点默认", "Leave empty to use site default")).child(div().w(px(160.0)).child(crate::ui::text_field(&l.timeout))));
                } else {
                    // 缓存标签:服务器缓存、浏览器缓存各一个「启用 / 停用」
                    for el in self.loc_cache_fields(cx) {
                        body = body.child(el);
                    }
                }
            }
            Draft::Up(u) => {
                let pol = u.policy;
                let policy = crate::ui::option_cards([
                    (web::Policy::RoundRobin, IconName::Repeat, tr("按权重轮流分配", "Distribute in turn by weight")),
                    (web::Policy::LeastConn, IconName::Gauge, tr("优先给连接少的成员", "Prefer members with fewer active connections")),
                    (web::Policy::IpHash, IconName::Hash, tr("同一访客固定到同一成员", "Pin each visitor to the same member")),
                ].into_iter().enumerate().map(|(k, (p, ic, d))| {
                    crate::ui::option_card(("web-sd-ed-pol", k), ic, p.label(), d, pol == p).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(u) = this.ed_up() {
                            u.policy = p;
                        }
                        cx.notify();
                    }))
                }));
                let many = u.servers.len() > 1;
                let mut srvs = div().flex().flex_col().gap(px(8.0));
                srvs = srvs.child(div().flex().flex_row().gap(px(8.0)).child(caption(tr("主机:端口", "Host:Port")).flex_1()).child(caption(tr("权重", "Weight")).w(px(72.0))).child(div().w(px(if many { 64.0 + 36.0 } else { 64.0 }))));
                for (si, s) in u.servers.iter().enumerate() {
                    let bk = crate::ui::form_check(("web-sd-ed-bk", si), s.backup, tr("备用", "Backup"), "").w(px(64.0)).flex_none().on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.ed_up().and_then(|u| u.servers.get_mut(si)) {
                            s.backup = !s.backup;
                        }
                        cx.notify();
                    }));
                    srvs = srvs.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().min_w_0().child(crate::ui::text_field(&s.addr)))
                            .child(div().w(px(72.0)).flex_none().child(crate::ui::text_field(&s.weight)))
                            .child(bk)
                            .when(many, |d| {
                                d.child(tip(
                                    icon_btn(("web-sd-ed-srv-rm", si), IconName::X, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(u) = this.ed_up() {
                                            if si < u.servers.len() {
                                                u.servers.remove(si);
                                            }
                                        }
                                        cx.notify();
                                    })),
                                    tr("删除这个成员", "Remove this member"),
                                ))
                            }),
                    );
                }
                let add = crate::ui::form_link("web-sd-ed-srv-add", Some(IconName::Plus), tr("添加成员", "Add Member")).on_click(cx.listener(|this, _, window, cx| {
                    let s = new_srv("", 1, false, window, cx);
                    if let Some(u) = this.ed_up() {
                        u.servers.push(s);
                    }
                    cx.notify();
                }));
                body = body
                    .child(crate::ui::form_field(tr("名称", "Name")).required().hint(tr("字母、数字、- 和 _,在「反向代理」里按这个名字选", "Letters, digits, -, and _; selected by this name in Reverse Proxy")).child(crate::ui::text_field(&u.name)))
                    .child(crate::ui::form_field(tr("负载策略", "Load Balancing Policy")).child(policy))
                    .child(crate::ui::form_field(tr("成员", "Members")).required().action(add).hint(tr("权重越大分到的请求越多;备用成员只在其它成员都不可用时才用", "Higher weight receives more traffic; backup members are used only when others are unavailable")).child(srvs))
                    .child(crate::ui::form_pair(
                        crate::ui::form_field(tr("失败几次后摘除", "Max Fails")).note(tr("被动健康检查", "Passive health check")).hint(tr("留空为 1 次", "Default 1")).child(crate::ui::text_field(&u.max_fails)),
                        crate::ui::form_field(tr("摘除多久", "Fail Timeout")).note(tr("秒", "sec")).hint(tr("留空为 10 秒", "Default 10s")).child(crate::ui::text_field(&u.fail_timeout)),
                    ));
            }
            Draft::Kv(f) => body = extra::dialog_body(ed.kind, f, window, cx),
        }
        let err = ed.err.clone();
        let cancel = crate::node_form::ctl_btn("web-sd-ed-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.ed = None;
            }
            cx.notify();
        }));
        let ok = crate::ui::pri_btn("web-sd-ed-ok", if new { tr("添加", "Add") } else { tr("确定", "OK") }, true, None).on_click(cx.listener(|this, _, _, cx| this.web_sd_edit_ok(cx)));
        let foot = crate::ui::form_foot(err.map(|e| (SharedString::from(e), c::danger())), [cancel.into_any_element(), ok.into_any_element()]);
        let scroll = div().id("web-sd-ed-body").max_h(px(560.0)).overflow_y_scroll().px(px(24.0)).pt(px(20.0)).pb(px(24.0)).child(body);
        let head = crate::ui::form_head(title, sub, cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.ed = None;
            }
            cx.notify();
        }));
        let m = crate::ui::modal(
            "web-sd-edit",
            if matches!(ed.kind, EdKind::Loc) { DLG_W_LOC } else { DLG_W_SITE },
            cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    if let Some(sd) = this.sdm() {
                        sd.ed = None;
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" => {
                    this.web_sd_edit_ok(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [head.into_any_element(), scroll.into_any_element(), foot.into_any_element()],
        );
        Some(m.into_any_element())
    }

    // ---------------------------------------------------------------- 域名设置

    fn sd_domains(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let many = sd.ls.len() > 1;
        let header = div().child(head(tr("域名", "Domains")).flex_1().min_w_0()).child(head(tr("HTTP 端口", "HTTP Port")).w(px(90.0))).child(head("HTTPS").w(px(70.0))).child(div().w(px(COL_ACT)));
        let mut rows = Vec::new();
        for (i, f) in sd.ls.iter().enumerate() {
            let doms = web::split_domains(&f.domains.read(cx).value());
            let text = if doms.is_empty() { tr("(没填域名)", "(no domains)").to_string() } else { doms.join(" ") };
            let act = act_box("web-sd-l-act", i)
                .w(px(COL_ACT))
                .child(tip(
                    icon_btn(("web-sd-l-ed", i), IconName::Pencil, c::secondary()).on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Listener, Some(i), window, cx))),
                    tr("编辑", "Edit"),
                ))
                .when(many, |d| {
                    d.child(tip(
                        icon_btn(("web-sd-l-rm", i), IconName::Trash, c::danger()).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(sd) = this.sdm() {
                                if i < sd.ls.len() {
                                    sd.ls.remove(i);
                                }
                            }
                            cx.notify();
                        })),
                        tr("删除这组域名", "Delete this domain group"),
                    ))
                });
            rows.push(
                row(("web-sd-l-row", i))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Listener, Some(i), window, cx)))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).child(SharedString::from(text)))
                    .child(div().w(px(90.0)).text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(val(&f.port, cx)))
                    .child(div().w(px(70.0)).text_size(px(t::TYPE_CONTROL)).text_color(if f.ssl { c::online() } else { c::ghost() }).child(if f.ssl { tr("开", "On") } else { "—" }))
                    .child(act),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(section(tr("域名设置", "Domains"), tr("每组 = 一组域名 + 一个 HTTP 端口;HTTPS 在「HTTPS」里按组开启", "Each group = domains + HTTP port; enable HTTPS per group in HTTPS settings")))
            .child(table_flow(header, rows, true))
            .child(add_btn("web-sd-l-add", tr("添加域名", "Add Domain")).on_click(cx.listener(|this, _, window, cx| this.web_sd_edit(EdKind::Listener, None, window, cx))))
            .into_any_element()
    }

    // ---------------------------------------------------------------- 反向代理

    /// 清空这个站点在服务器上的代理缓存
    fn web_sd_clear_cache(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.sd().map(|sd| sd.name.clone()) else { return };
        match web::cache_clear_script(&name) {
            Ok(script) => {
                crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:清理站点 {name} 的代理缓存"));
                self.web_run(tr("清理缓存", "Clear Cache"), script, OpTag::Plain, cx);
            }
            Err(e) => self.web_notice(e, cx),
        }
    }

    fn sd_proxy(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let many = sd.locs.len() > 1;
        let header = div().child(head(tr("路径", "Path")).w(px(170.0))).child(head(tr("后端", "Backend")).flex_1().min_w_0()).child(head(tr("选项", "Options")).w(px(170.0))).child(div().w(px(COL_ACT)));
        let mut rows = Vec::new();
        for (i, l) in sd.locs.iter().enumerate() {
            let path = format!("{}{}", if l.exact { "= " } else if l.regex { "~* " } else { "" }, val(&l.path, cx));
            let be = match l.group {
                Some(g) => {
                    let uname = sd.ups.get(g).map(|u| val(&u.name, cx)).unwrap_or_default();
                    if is_en() { format!("Upstream {uname}") } else { format!("后端组 {uname}") }
                }
                None => {
                    let a = val(&l.addr, cx);
                    if a.contains("://") { a } else { format!("{}://{a}", if l.https { "https" } else { "http" }) }
                }
            };
            let mut opts: Vec<String> = Vec::new();
            if l.ws {
                opts.push("WebSocket".into());
            }
            if l.host {
                opts.push(tr("透传 Host", "Pass Host").into());
            }
            if l.strip {
                opts.push(tr("去前缀", "Strip Prefix").into());
            }
            let to = val(&l.timeout, cx);
            if !to.is_empty() {
                opts.push(if is_en() { format!("Timeout {to}s") } else { format!("超时 {to}s") });
            }
            opts.extend(l.pc.summary(l.cache, cx));
            let act = act_box("web-sd-loc-act", i)
                .w(px(COL_ACT))
                .child(tip(
                    icon_btn(("web-sd-loc-ed", i), IconName::Pencil, c::secondary()).on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Loc, Some(i), window, cx))),
                    tr("编辑", "Edit"),
                ))
                .when(many, |d| {
                    d.child(tip(
                        icon_btn(("web-sd-loc-rm", i), IconName::Trash, c::danger()).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(sd) = this.sdm() {
                                if i < sd.locs.len() {
                                    sd.locs.remove(i);
                                }
                            }
                            cx.notify();
                        })),
                        tr("删除这条路径", "Delete this path"),
                    ))
                });
            rows.push(
                row(("web-sd-loc-row", i))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Loc, Some(i), window, cx)))
                    .child(div().w(px(170.0)).flex_none().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(path)))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(SharedString::from(be)))
                    .child(div().w(px(170.0)).flex_none().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(if opts.is_empty() { "—".to_string() } else { opts.join(" · ") })))
                    .child(act),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .child(section(tr("反向代理", "Reverse Proxy"), tr("按路径把请求转发到不同的后端;最长的路径优先匹配", "Forward requests to backends by path; longest path matches first")))
                    .child(crate::ui::button("web-sd-cache-clear", IconName::Eraser, tr("清理缓存", "Clear Cache")).on_click(cx.listener(|this, _, _, cx| this.web_sd_clear_cache(cx)))),
            )
            .child(table_flow(header, rows, true))
            .child(add_btn("web-sd-loc-add", tr("添加路径", "Add Path")).on_click(cx.listener(|this, _, window, cx| this.web_sd_edit(EdKind::Loc, None, window, cx))))
            .into_any_element()
    }

    // ---------------------------------------------------------------- 负载均衡

    fn sd_balance(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let header = div().child(head(tr("名称", "Name")).w(px(130.0))).child(head(tr("策略", "Policy")).w(px(80.0))).child(head(tr("成员", "Members")).flex_1().min_w_0()).child(head(tr("使用", "Usage")).w(px(90.0))).child(div().w(px(COL_ACT)));
        let mut rows = Vec::new();
        for (ui, u) in sd.ups.iter().enumerate() {
            let used = sd.locs.iter().filter(|l| l.group == Some(ui)).count();
            let members: Vec<String> = u.servers.iter().map(|s| val(&s.addr, cx)).filter(|a| !a.is_empty()).collect();
            let act = act_box("web-sd-up-act", ui)
                .w(px(COL_ACT))
                .child(tip(
                    icon_btn(("web-sd-up-ed", ui), IconName::Pencil, c::secondary()).on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Up, Some(ui), window, cx))),
                    tr("编辑", "Edit"),
                ))
                .child(tip(
                    icon_btn(("web-sd-up-rm", ui), IconName::Trash, c::danger()).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(sd) = this.sdm() {
                            if ui < sd.ups.len() {
                                sd.ups.remove(ui);
                                // 用它的路径改回直接填地址;更靠后的组下标前移
                                for l in sd.locs.iter_mut() {
                                    l.group = match l.group {
                                        Some(g) if g == ui => None,
                                        Some(g) if g > ui => Some(g - 1),
                                        o => o,
                                    };
                                }
                            }
                        }
                        cx.notify();
                    })),
                    tr("删除这个后端组", "Delete this upstream group"),
                ));
            let usage = if used > 0 {
                if is_en() { format!("{used} paths") } else { format!("{used} 条路径") }
            } else {
                tr("未使用", "Unused").to_string()
            };
            rows.push(
                row(("web-sd-up-row", ui))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(EdKind::Up, Some(ui), window, cx)))
                    .child(div().w(px(130.0)).flex_none().truncate().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(val(&u.name, cx)))
                    .child(div().w(px(80.0)).flex_none().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(u.policy.label()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(SharedString::from(members.join(", "))))
                    .child(div().w(px(90.0)).flex_none().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(usage)))
                    .child(act),
            );
        }
        let empty = sd.ups.is_empty();
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(section(tr("负载均衡", "Load Balancing"), tr("把一组后端定义成 upstream,多条路径可以共用;在「反向代理」里让某条路径选它", "Define a group of backends as an upstream shared by multiple paths; select it in Reverse Proxy")))
            .children((!empty).then(|| table_flow(header, rows, true)))
            .children(empty.then(|| caption(tr("还没有后端组", "No upstream groups yet"))))
            .child(add_btn("web-sd-up-add", tr("添加后端组", "Add Upstream Group")).on_click(cx.listener(|this, _, window, cx| this.web_sd_edit(EdKind::Up, None, window, cx))))
            .into_any_element()
    }

    // ---------------------------------------------------------------- 站点内容(静态 / 跳转)

    fn sd_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        if sd.kind == 1 {
            let more = self.sd_static_more(cx);
            let Some(sd) = self.sd() else { return div().into_any_element() };
            let dir_caption = if is_en() { format!("Directory: /opt/otter/websites/sites/{}", sd.name) } else { format!("目录:/opt/otter/websites/sites/{}", sd.name) };
            return div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(section(tr("站点内容", "Site Content"), tr("静态文件放在服务器的站点目录里,可用文件页上传", "Static files are stored in the site directory on the server; upload them via Files")))
                .child(caption(dir_caption))
                .child(toggle("web-sd-spa", tr("单页应用", "Single Page App (SPA)"), tr("找不到的路径回落到 index.html", "Fall back unknown paths to index.html"), sd.spa).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(sd) = this.sdm() {
                        sd.spa = !sd.spa;
                    }
                    cx.notify();
                })))
                .child(toggle("web-sd-index", tr("目录浏览", "Directory Listing"), tr("没有 index.html 时列出目录内容", "List directory contents when index.html is absent"), sd.index).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(sd) = this.sdm() {
                        sd.index = !sd.index;
                    }
                    cx.notify();
                })))
                .children(more)
                .into_any_element();
        }
        let https = sd.to_https;
        let proto = div().flex().flex_row().gap(px(4.0)).children([(false, "http"), (true, "https")].into_iter().enumerate().map(|(k, (v, text))| {
            opt_chip(("web-sd-to-sch", k), text, https == v).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.to_https = v;
                }
                cx.notify();
            }))
        }));
        let code = sd.code;
        let codes = div().flex().flex_row().gap(px(4.0)).children([301u16, 302, 307, 308].into_iter().map(|cd| {
            opt_chip(("web-sd-code", cd as usize), cd.to_string(), code == cd).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.code = cd;
                }
                cx.notify();
            }))
        }));
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(section(tr("跳转", "Redirect"), tr("把所有请求跳转到另一个地址,保留原来的路径和参数", "Redirect all requests to another URL while preserving path and query parameters")))
            .child(labeled(tr("目标地址", "Target URL"), "", div().flex().flex_row().items_center().gap(px(6.0)).child(proto).child(div().flex_1().min_w_0().child(crate::ui::text_field(&sd.to)))))
            .child(labeled(tr("状态码", "Status Code"), tr("301/308 永久跳转,302/307 临时跳转", "301/308 permanent redirect, 302/307 temporary redirect"), codes))
            .into_any_element()
    }

    // ---------------------------------------------------------------- HTTPS(站点级)

    fn sd_https(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let certs: Vec<CertEntry> = self.web_state().map(|s| s.certs.clone()).unwrap_or_default();
        let mut all_doms: Vec<String> = Vec::new();
        for f in sd.ls.iter().filter(|f| f.ssl) {
            for d in web::split_domains(&f.domains.read(cx).value()) {
                if !all_doms.contains(&d) {
                    all_doms.push(d);
                }
            }
        }
        let mut v = div().flex().flex_col().gap(px(14.0)).child(section("HTTPS", tr("这个站点的 HTTPS 设置,对站点的所有域名生效", "HTTPS settings for this site; applies to all domains")));
        v = v.child(toggle("web-sd-https", tr("启用 HTTPS", "Enable HTTPS"), tr("所有域名组同时提供 HTTPS,需要一张覆盖这些域名的证书;也可以在「域名设置」里按组开启", "Serve HTTPS for all domain groups with a covering certificate; or toggle per group in Domains"), sd.https()).on_click(cx.listener(|this, _, _, cx| {
            let certs: Vec<CertEntry> = this.web_state().map(|s| s.certs.clone()).unwrap_or_default();
            let Some(sd) = this.sd() else { return };
            let mut doms: Vec<String> = Vec::new();
            for f in &sd.ls {
                doms.extend(web::split_domains(&f.domains.read(cx).value()));
            }
            let pick = certs.iter().find(|c| !doms.is_empty() && doms.iter().all(|d| c.covers(d))).map(|c| c.name.clone());
            if let Some(sd) = this.sdm() {
                let on = !sd.https();
                for f in sd.ls.iter_mut() {
                    f.ssl = on;
                }
                if on && sd.cert.is_none() {
                    sd.cert = pick;
                }
            }
            cx.notify();
        })));
        if !sd.https() {
            return v.into_any_element();
        }
        v = v.child(labeled(tr("HTTPS 端口", "HTTPS Port"), tr("默认 443;改成别的端口时,HTTP 跳转也会带上这个端口", "Default 443; HTTP redirects will include custom ports automatically"), div().w(px(140.0)).child(crate::ui::text_field(&sd.https_port))));
        // 证书:所有已有证书都允许手动选择(覆盖全部域名的排在前面);域名覆盖规则仅用于自动选择与提示
        let now = now_secs();
        let mut chips = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
        let mut ordered_certs: Vec<_> = certs
            .iter()
            .enumerate()
            .map(|(ci, ce)| {
                let missing: Vec<&String> = all_doms.iter().filter(|d| !ce.covers(d)).collect();
                (ci, ce, missing)
            })
            .collect();
        ordered_certs.sort_by_key(|(ci, _, missing)| (!missing.is_empty(), *ci));
        let any_full_match = ordered_certs.iter().any(|(_, _, m)| m.is_empty());

        for (ci, ce, _) in &ordered_certs {
            let n = ce.name.clone();
            chips = chips.child(
                opt_chip(("web-sd-cert", *ci), crate::srvdata::display_name(&ce.name), sd.cert.as_deref() == Some(&ce.name)).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if let Some(sd) = this.sdm() {
                            sd.cert = Some(n.clone());
                        }
                        cx.notify();
                    }),
                ),
            );
        }
        if ordered_certs.is_empty() {
            chips = chips.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(tr("还没有证书,点击下方申请或到「证书」页上传", "No certificates yet; issue one below or upload in the Certificates tab")));
        }
        let doms_text = all_doms.join(" ");
        let apply = div().id("web-sd-cert-apply").h(px(28.0)).flex().flex_row().items_center().gap(px(6.0)).cursor_pointer().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).hover(|s| s.text_color(c::text())).child(icon(IconName::Plus, 13.0, c::secondary())).child(tr("申请证书", "Issue Certificate")).on_click(cx.listener(move |this, _, window, cx| this.web_open_issue_over(&doms_text, window, cx)));
        let mut cert_col = div().flex().flex_col().gap(px(6.0)).child(chips);
        if let Some(ce) = sd.cert.as_ref().and_then(|n| certs.iter().find(|c| &c.name == n)) {
            let (txt, col) = match ce.days_left(now) {
                Some(d) => (fmt_days(d), days_color(d)),
                None => (tr("到期时间未知", "Unknown expiry").to_string(), c::ghost()),
            };
            let src = match ce.meta.source.as_str() {
                "acme" => if ce.meta.auto { tr("自动续期", "Auto-renew") } else { tr("手动续期", "Manual renew") },
                "self" => tr("自签", "Self-signed"),
                _ => tr("上传的证书,到期要手动更换", "Uploaded certificate; renew manually before expiry"),
            };
            cert_col = cert_col.child(div().flex().flex_row().gap(px(8.0)).text_size(px(t::TYPE_CAPTION)).child(div().text_color(col).child(SharedString::from(txt))).child(div().text_color(c::ghost()).child(format!("{} · {src}", ce.issuer))));
            let missing: Vec<&String> = all_doms.iter().filter(|d| !ce.covers(d)).collect();
            if !missing.is_empty() {
                let miss_txt = missing.iter().take(3).map(|d| d.as_str()).collect::<Vec<_>>().join(tr("、", ", "));
                cert_col = cert_col.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::warn())
                        .child(SharedString::from(if is_en() {
                            format!("Note: selected certificate does not cover {miss_txt}; clients may warn of certificate mismatch")
                        } else {
                            format!("提示:所选证书未覆盖 {miss_txt},客户端可能提示证书不匹配")
                        })),
                );
            }
        } else if !ordered_certs.is_empty() && !any_full_match {
            cert_col = cert_col.child(
                div()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child(tr("没有自动匹配全部域名的证书,可直接手动选择上方证书或新申请", "No certificate automatically covers all domains; select one above or issue a new one")),
            );
        }
        cert_col = cert_col.child(apply);
        v = v.child(labeled(tr("证书", "Certificate"), "", cert_col));
        // HTTP 访问方式
        let mode = sd.http_mode;
        let mut modes = div().flex().flex_row().gap(px(4.0));
        for (k, l) in [tr("跳转到 HTTPS", "Redirect to HTTPS"), tr("可直接访问", "Allow Direct"), tr("禁止访问", "Disable HTTP")].into_iter().enumerate() {
            modes = modes.child(opt_chip(("web-sd-mode", k), l, mode as usize == k).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.http_mode = k as u8;
                }
                cx.notify();
            })));
        }
        v = v.child(labeled(tr("HTTP 访问", "HTTP Access"), tr("跳转:访问 http 自动 301 到 https;可直接访问:http 和 https 都能用;禁止:不监听 HTTP 端口(也就不能用 HTTP 验证申请证书)", "Redirect: 301 HTTP to HTTPS; Direct: allow both; Disable: stop listening on HTTP (disables HTTP-01 ACME verification)"), modes));
        // HSTS
        v = v.child(toggle("web-sd-hsts", "HSTS", tr("告诉浏览器在有效期内只用 HTTPS 访问(只写在 HTTPS 里)", "Tell browsers to use HTTPS only for the max-age period (HTTPS only)"), sd.hsts).on_click(cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.hsts = !sd.hsts;
            }
            cx.notify();
        })));
        if sd.hsts {
            let age = sd.hsts_age;
            let mut ages = div().flex().flex_row().gap(px(4.0));
            for (k, (secs, l)) in [(15768000u32, tr("6 个月", "6 Months")), (31536000, tr("1 年", "1 Year")), (63072000, tr("2 年", "2 Years"))].into_iter().enumerate() {
                ages = ages.child(opt_chip(("web-sd-hsts-age", k), l, age == secs).on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(sd) = this.sdm() {
                        sd.hsts_age = secs;
                        if secs < 31536000 {
                            sd.hsts_pre = false;
                        }
                    }
                    cx.notify();
                })));
            }
            let (sub, pre) = (sd.hsts_sub, sd.hsts_pre);
            let opts = div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(opt_chip(("web-sd-hsts-opt", 0), tr("包含子域名", "Include Subdomains"), sub).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(sd) = this.sdm() {
                        sd.hsts_sub = !sd.hsts_sub;
                        if !sd.hsts_sub {
                            sd.hsts_pre = false;
                        }
                    }
                    cx.notify();
                })))
                .child(opt_chip(("web-sd-hsts-opt", 1), "preload", pre).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(sd) = this.sdm() {
                        // preload 要求包含子域名且有效期至少一年
                        sd.hsts_pre = !sd.hsts_pre;
                        if sd.hsts_pre {
                            sd.hsts_sub = true;
                            sd.hsts_age = sd.hsts_age.max(31536000);
                        }
                    }
                    cx.notify();
                })));
            v = v.child(labeled(tr("HSTS 有效期", "HSTS Max-Age"), "", ages)).child(labeled(tr("HSTS 选项", "HSTS Options"), "", opts));
            if pre {
                v = v.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(tr("preload 只是声明;提交到浏览器预加载名单后很难撤销,整个域名及子域名都必须长期支持 HTTPS", "preload is a declaration only; once submitted to browser preload lists it is hard to undo, and the domain and all subdomains must support HTTPS long-term")));
            }
        }
        // TLS 版本
        let mut vers = div().flex().flex_row().gap(px(4.0));
        for (k, name) in ["TLS 1.0", "TLS 1.1", "TLS 1.2", "TLS 1.3"].into_iter().enumerate() {
            vers = vers.child(opt_chip(("web-sd-tls", k), name, sd.tls[k]).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.tls[k] = !sd.tls[k];
                }
                cx.notify();
            })));
        }
        v = v.child(labeled(tr("TLS 协议版本", "TLS Protocols"), tr("默认只开 1.2 和 1.3;1.0 / 1.1 已不安全,只在必须兼容老客户端时才开", "1.2 and 1.3 enabled by default; 1.0/1.1 are insecure—enable only if legacy clients require them"), vers));
        // 加密套件
        let cm = sd.cipher_mode;
        let mut cs = div().flex().flex_row().gap(px(4.0));
        for (k, name) in [tr("默认", "Default"), tr("现代", "Modern"), tr("兼容", "Compatible"), tr("自定义", "Custom")].into_iter().enumerate() {
            cs = cs.child(opt_chip(("web-sd-cipher", k), name, cm == k).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.cipher_mode = k;
                }
                cx.notify();
            })));
        }
        let hint = match cm {
            0 => tr("用 nginx 默认套件;只影响 TLS 1.2 及以下,TLS 1.3 的套件由 nginx 自动选择", "Use nginx default ciphers; affects TLS 1.2 and below (TLS 1.3 ciphers are chosen automatically)"),
            1 => tr("只留 ECDHE + AES-GCM / ChaCha20,更安全,老设备可能连不上;只影响 TLS 1.2 及以下", "ECDHE + AES-GCM / ChaCha20 only; stronger security, may break older devices (TLS 1.2 and below)"),
            2 => tr("HIGH:!aNULL:!MD5:!RC4,兼容性更好;只影响 TLS 1.2 及以下", "HIGH:!aNULL:!MD5:!RC4 for broader compatibility (TLS 1.2 and below)"),
            _ => tr("OpenSSL 套件串,用冒号分隔;只影响 TLS 1.2 及以下", "Colon-separated OpenSSL cipher string (TLS 1.2 and below)"),
        };
        v = v.child(labeled(tr("加密套件", "Cipher Suites"), hint, cs));
        if cm == 3 {
            v = v.child(area_field(tr("套件串", "Cipher String"), tr("OpenSSL 格式,用冒号分隔;可以换行,保存时会去掉空白", "Colon-separated OpenSSL format; line breaks are stripped on save"), Some(&sd.ciphers), 96.0));
        }
        // 其它
        v = v.child(toggle("web-sd-h2", "HTTP/2", tr("浏览器用同一个连接并行加载,默认开启", "Multiplex requests over a single connection; enabled by default"), sd.h2).on_click(cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.h2 = !sd.h2;
            }
            cx.notify();
        })));
        v = v.child(toggle("web-sd-h3", "HTTP/3 (QUIC)", tr("额外监听 UDP 的 HTTPS 端口,浏览器首次访问后自动升级;要在防火墙/安全组放行 UDP。OpenResty 官方镜像支持,接管的其它 nginx 不一定带 http_v3_module(保存时 nginx -t 会检查,不通过自动还原)", "Also listen on UDP for the HTTPS port so browsers auto-upgrade; allow UDP in firewall/security group. Supported by OpenResty; nginx -t validates and rolls back if unsupported"), sd.h3).on_click(cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.h3 = !sd.h3;
            }
            cx.notify();
        })));
        v = v.child(toggle("web-sd-ocsp", "OCSP Stapling", tr("服务器代客户端查询证书吊销状态,加快握手;证书里没有 OCSP 地址时(如 Let's Encrypt 已逐步取消)不会生效,nginx 只记一条警告", "Server fetches certificate revocation status for faster handshakes; ignored with a warning if the cert has no OCSP URL (e.g. newer Let's Encrypt certs)"), sd.ocsp).on_click(cx.listener(|this, _, _, cx| {
            if let Some(sd) = this.sdm() {
                sd.ocsp = !sd.ocsp;
            }
            cx.notify();
        })));
        v.into_any_element()
    }

    // ---------------------------------------------------------------- 配置原文(外部配置)

    fn sd_raw(&mut self, _cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        // 编辑器撑满整个内容区:不放标题和内边距(用途在保存时的提示和文档里说明)
        div().flex_1().min_h_0().bg(c::field()).overflow_hidden().children(sd.raw.as_ref().or(sd.rawed.as_ref()).map(|e| Editor::new(e).appearance(false).h_full())).into_any_element()
    }

    // ---------------------------------------------------------------- 高级

    fn sd_advanced(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let more = self.sd_advanced_more(cx);
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let ipv6 = sd.ipv6;
        let is_proxy = sd.kind == 0;
        let pb = sd.x.a.proxy_buffering;
        let pb_box = is_proxy.then(|| {
            let opt = |val: u8, label: &'static str| {
                let on = pb == val;
                div()
                    .id(("web-sd-pb", val as usize))
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(if on { c::accent_soft() } else { c::field() })
                    .border_1()
                    .border_color(if on { c::accent().opacity(0.55) } else { c::border() })
                    .cursor_pointer()
                    .hover(|s| if on { s } else { s.bg(c::hover()) })
                    .flex()
                    .items_center()
                    .text_size(px(t::TYPE_CAPTION))
                    .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if on { c::text() } else { c::secondary() })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(sd) = this.sdm() {
                            sd.x.a.proxy_buffering = val;
                        }
                        cx.notify();
                    }))
            };
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(tr("上游响应缓冲", "Upstream Response Buffering")))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(opt(0, tr("沿用默认", "Default")))
                        .child(opt(1, tr("大内存缓冲 (2MB · 不落盘)", "Large Memory Buffer (2MB · No Disk)")))
                        .child(opt(2, tr("关闭缓冲 (流式直通)", "Disable Buffering (Streaming)"))),
                )
                .child(
                    div()
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::ghost())
                        .child(tr("反代图片/较大响应频繁报 buffered to a temporary file 时，选「大内存缓冲」或「关闭缓冲」即可消除磁盘临时文件。", "If proxying images or large responses triggers 'buffered to a temporary file', choose Large Memory Buffer or Disable Buffering to avoid disk temp files.")),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(section(tr("高级", "Advanced"), tr("不填就用全局默认", "Leave empty to use global defaults")))
            .child(field(tr("上传大小上限", "Max Upload Size"), tr("如 100m、2g,0 表示不限;留空沿用全局设置", "e.g. 100m, 2g; 0 for unlimited; leave empty for global default"), &sd.max_body))
            .child(field(tr("读取超时(秒)", "Read Timeout (s)"), tr("等后端响应的最长时间;每条路径可以单独设置。留空沿用全局默认(网站页「性能调整」)", "Max wait for backend response; can be overridden per path. Leave empty for global default (Performance Tuning)"), &sd.timeout))
            .child(field(tr("连接后端超时(秒)", "Connect Timeout (s)"), tr("与后端建立连接的超时;留空沿用全局默认", "Timeout for connecting to backend; leave empty for global default"), &sd.connect_timeout))
            .child(field(tr("发送超时(秒)", "Send Timeout (s)"), tr("向后端发送请求的超时;留空沿用全局默认", "Timeout for sending request to backend; leave empty for global default"), &sd.send_timeout))
            .children(pb_box)
            .child(toggle("web-sd-ipv6", tr("监听 IPv6", "Listen on IPv6"), tr("每个端口同时写 listen [::]:端口", "Also emit listen [::]:port for each port"), ipv6).on_click(cx.listener(|this, _, _, cx| {
                if let Some(sd) = this.sdm() {
                    sd.ipv6 = !sd.ipv6;
                }
                cx.notify();
            })))
            .children(more)
            .into_any_element()
    }
}

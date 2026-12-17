//! 网站页:安装 OpenResty、站点(反向代理/静态/跳转)、证书(申请/上传/自签)、自动续期、DNS 账号。
//! 纯逻辑和脚本在 `crate::web`,服务器目录在 `crate::srvdata`,设计见 `docs/modules/websites.md`。
//! 所有操作以 root 身份在服务器上执行(`Kind::Web*`);界面从不读回 DNS 密钥,只显示「已保存」。

use std::time::{Duration, Instant};

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};

mod sitedrawer;

use super::daemonpage::{field, labeled, switch};
use super::super::*;
use super::logpane::{drawer_close, drawer_head, drawer_width, LogPane};
use super::dockerpages::{head, icon_btn, row, small, table_flow};
use super::syspages::tip;
use crate::confirm::{Confirm, ConfirmKind};
use crate::i18n::{is_en, tr};
use crate::sysops::Kind;
use crate::web::{self, CertEntry, DnsAcct, IssueReq, SiteEntry, SiteKind, SiteSpec, WebState};

// 尺寸 token(见 docs/design/tokens.md「网站页」)
const DLG_W_DNS: f32 = 540.0;
const DLG_W_SITE: f32 = 560.0;
const DLG_W_SITE_FORM: f32 = 540.0;
const DLG_W_LOC: f32 = 700.0;
const DLG_W_ISSUE: f32 = 580.0;
const DLG_W_MIGRATE: f32 = 820.0;
const COL_MIG_KIND: f32 = 90.0;
const COL_MIG_CERT: f32 = 130.0;
const MIG_STATE_H: f32 = 160.0;
const COL_SITE_DOMAIN: f32 = 280.0;
const COL_SITE_KIND: f32 = 280.0;
const COL_SITE_ACT: f32 = 130.0;
const COL_CERT_NAME: f32 = 210.0;
const COL_CERT_SRC: f32 = 150.0;
const COL_CERT_EXP: f32 = 150.0;
const COL_CERT_USE: f32 = 70.0;
const COL_CERT_ACT: f32 = 92.0;

/// 后台任务的轮询间隔
const POLL_EVERY: Duration = Duration::from_secs(2);

#[derive(Clone, PartialEq)]
pub(crate) enum Dlg {
    /// 新建(None)或编辑(Some(配置文件名))站点
    Site(Option<String>),
    CertUpload,
    /// 编辑证书(名字是编辑前的名字):重命名、ACME 续期设置、替换上传证书的文件
    CertEdit(String),
    Issue,
    Dns,
    Acme,
    /// 账号列表(true = DNS 账号,false = 证书账号)
    Accounts(bool),
    Logs,
    /// 后台任务(申请证书、安装)的进度和日志,状态在 `WebUi.job`
    /// 站点管理抽屉(编辑已有站点),状态在 `WebUi.sd`
    Drawer,
    /// 整体配置(nginx.conf)抽屉,编辑器在 `WebUi.conf_ed`
    Conf,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum OpTag {
    #[default]
    Plain,
    /// 站点/证书/账号保存:成功后关掉弹窗
    Save,
    Preflight,
    /// 启动后台任务
    JobStart,
    /// 读取 1Panel 的 OpenResty 配置(只读),结果用来出迁入方案
    MigScan,
    /// 编辑 DNS 账号:读回服务器上保存的密钥填进输入框
    DnsSecret,
}

/// 确认服务器上的 otter-helper 就绪之后要做的事
enum Then {
    Run { label: &'static str, script: String, tag: OpTag },
    Job { title: &'static str, body: String, cert: Option<String> },
}

/// 正在确认/安装 otter-helper(探测架构和版本 → 需要就推送 → 继续 `then`)
struct HelperEns {
    tag: String,
    deploying: bool,
    then: Then,
}

static HELPER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq)]
enum ConfAct {
    Uninstall,
    Stop,
    RemoveCron,
    FixPerms,
}

enum Pending {
    Act(ConfAct),
    DeleteSite(String),
    DeleteCert(String),
    DeleteDns(String),
    DeleteAcme(String),
    Adopt(web::Target),
    /// 从 1Panel 迁入(方案已核对过)
    Migrate(Box<web::migrate::MigPlan>),
    /// 只有提示,确认键什么都不做
    Dismiss,
}

struct WebConfirm {
    title: &'static str,
    name: String,
    detail: String,
    points: Vec<(IconName, Rgba, String)>,
    label: &'static str,
    danger: bool,
    act: Pending,
}

/// 后台任务(安装、申请证书)的进度
pub(crate) struct JobView {
    title: String,
    offset: usize,
    log: String,
    last: Instant,
    started: Instant,
    /// 退出码;None 是还在跑
    done: Option<i32>,
    /// 证书申请任务的证书名(成功后提示去站点里启用)
    cert: Option<String>,
}

/// 任务日志窗口保留的行数
const JOB_KEEP: usize = 100;

/// 站点表单里的一组监听
#[derive(Clone)]
struct LForm {
    domains: Entity<InputState>,
    port: Entity<InputState>,
    ssl: bool,
    cert: Option<String>,
    force: bool,
}

#[derive(Default)]
pub(crate) struct WebUi {
    tab: u8,
    st: Option<Result<WebState, String>>,
    /// 上一次在前台渲染网站页的时间:隔了一会儿再回来就重读一次状态
    seen: Option<Instant>,
    /// 窗口当前是否在前台(只有前台才自动重读)
    active: bool,
    /// 窗口失去过焦点:重新获得焦点时重读一次
    blurred: bool,
    busy: Option<&'static str>,
    tag: OpTag,
    /// 正在读取的 1Panel OpenResty 容器名
    mig_c: String,
    /// 等用户确认的 1Panel 迁入方案
    mig: Option<Box<web::migrate::MigPlan>>,
    /// 迁入窗口开着(扫描、确认、进度、结果都在这个窗口里)
    mig_open: bool,
    /// 预检不通过的原因
    mig_why: Option<Vec<String>>,
    /// 扫描本身失败(连不上、读不了)
    mig_err: Option<String>,
    /// 已在窗口里点了「开始迁入」
    mig_started: bool,
    err: Option<String>,
    dlg: Option<Dlg>,
    ins: Vec<Entity<InputState>>,
    area: Vec<Entity<TextareaState>>,
    /// 站点管理抽屉的表单
    sd: Option<Box<sitedrawer::SiteDrawer>>,
    /// 刚刚从 SiteDrawer 提交保存的站点（保存成功后若属于应用，同步回写 app.json）
    pending_saved_site: Option<web::SiteSpec>,
    // 站点表单
    s_kind: u8,
    s_ws: bool,
    s_host: bool,
    s_spa: bool,
    s_index: bool,
    s_code: u16,
    s_ls: Vec<LForm>,
    s_ipv6: bool,
    s_hsts: bool,
    /// 后端地址/跳转地址的协议:0 http,1 https
    s_scheme: u8,
    s_scheme_open: bool,
    /// 新建站点:第几组监听的 HTTP/HTTPS 下拉展开着
    s_ssl_open: Option<usize>,
    /// 高级区是否展开
    s_adv: bool,
    s_enabled: bool,
    // 申请证书表单
    i_zero: bool,
    /// 弹窗栈:从一个弹窗里打开另一个时,把下层的弹窗和输入框压在这里,上层关掉后恢复(支持多层)
    stack: Vec<(Dlg, Vec<Entity<InputState>>, Vec<Entity<TextareaState>>)>,
    /// 申请证书选中的证书账号(ACME 账号 id)
    i_ca: Option<String>,
    i_dns: bool,
    i_acct: Option<String>,
    i_staging: bool,
    /// 编辑证书:自动续期
    c_auto: bool,
    /// 申请证书里证书账号 / DNS 账号下拉是否展开
    i_ca_open: bool,
    i_acct_open: bool,
    /// 全局设置里「压缩」:None 不写(沿用 nginx 默认),Some(开/关)
    g_gzip: Option<bool>,
    /// 性能页的输入框(和 `web::global::ITEMS` 一一对应)
    perf: Vec<Entity<InputState>>,
    /// 整体配置抽屉的编辑器
    conf_ed: Option<Entity<gpui_kit::component::input::EditorState>>,
    i_warn: Option<Vec<String>>,
    helper: Option<HelperEns>,
    // DNS 账号表单
    d_prov: usize,
    d_prov_open: bool,
    /// 正在编辑的 DNS 账号 id(None = 添加)
    d_edit: Option<String>,
    /// 密钥输入框是否明文显示(眼睛按钮)
    d_show: bool,
    /// 刚从服务器读回的密钥(`KEY=值` 文本),下次渲染时填进输入框
    d_secret: Option<String>,
    /// 正在从服务器读取密钥(眼睛转圈)
    d_loading: bool,
    /// 正在本机直连测试 DNS 账号
    d_testing: bool,
    /// 测试请求编号(关窗/切换服务商后旧结果丢弃)
    d_test_req: u64,
    /// 最近一次测试结果
    d_test_res: Option<Result<String, String>>,
    // 日志抽屉
    logs: LogPane,
    /// 发出去还没回来的读取是哪份日志 (站点, 错误日志):切换后旧结果要丢掉
    log_pending: Option<(Option<String>, bool)>,
    log_site: Option<String>,
    log_err: bool,
    job: Option<JobView>,
    job_checked: bool,
    confirm: Option<WebConfirm>,
    demo_filled: bool,
}

impl WebUi {
    pub(crate) fn state(&self) -> Option<&WebState> {
        self.st.as_ref().and_then(|r| r.as_ref().ok())
    }
}

/// `https://x:1` → (1, `x:1`);没有协议当 http
fn split_scheme(url: &str) -> (u8, String) {
    match url.strip_prefix("https://") {
        Some(r) => (1, r.to_string()),
        None => (0, url.strip_prefix("http://").unwrap_or(url).to_string()),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn opt_chip(id: (&'static str, usize), label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(28.0))
        .px(px(11.0))
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(px(t::TYPE_CONTROL))
        .when(active, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
        .when(!active, |d| d.rounded(px(t::RADIUS_MD)).border_1().border_color(c::field_border()).text_color(c::muted()).hover(|s| s.bg(c::field_hover()).text_color(c::secondary())))
        .child(label.into())
}

fn pill(text: impl Into<SharedString>, fg: Rgba, bg: Rgba) -> Div {
    div().h(px(20.0)).px(px(7.0)).flex().items_center().rounded(px(t::RADIUS_XS)).bg(bg).text_size(px(t::TYPE_MICRO)).text_color(fg).child(text.into())
}

fn card(title: &'static str, sub: impl Into<SharedString>, right: Option<AnyElement>, body: impl IntoElement) -> Div {
    div()
        .flex_shrink_0()
        .rounded(px(t::RADIUS_XL))
        .when(c::is_light(), |d| d.bg(c::field()))
        .border_1()
        .border_color(c::dialog_border())
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(sub.into()))
                .children(right),
        )
        .child(body)
}

/// 站点表里「目标」列:一个 location 显示后端地址,多个显示「首个后端 等 N 条路径」
fn proxy_summary(ls: &[web::Location]) -> String {
    let show = |l: &web::Location| match &l.backend {
        web::Backend::Url(u) => u.clone(),
        web::Backend::Group { name, .. } => if is_en() { format!("Upstream {name}") } else { format!("后端组 {name}") },
    };
    match ls {
        [] => String::new(),
        [one] => show(one),
        [first, rest @ ..] => if is_en() { format!("{} ({} paths)", show(first), rest.len() + 1) } else { format!("{} 等 {} 条路径", show(first), rest.len() + 1) },
    }
}

/// 演示站点:三条路径 + 一个后端组
fn demo_proxy_kind() -> SiteKind {
    let mut api = web::Location::new("/api/", web::Backend::Group { https: false, name: "api".into() });
    api.strip = true;
    api.timeout = Some(60);
    let ups = vec![web::Upstream {
        name: "api".into(),
        policy: web::Policy::LeastConn,
        servers: vec![web::UServer { addr: "10.0.0.11:8080".into(), weight: 3, backup: false }, web::UServer { addr: "10.0.0.12:8080".into(), weight: 1, backup: false }, web::UServer { addr: "10.0.0.13:8080".into(), weight: 1, backup: true }],
        max_fails: Some(3),
        fail_timeout: Some(20),
    }];
    SiteKind::Proxy { locations: vec![web::Location::new("/", web::Backend::Url("http://127.0.0.1:3000".into())), api, web::Location::new("/ws", web::Backend::Url("http://127.0.0.1:3001".into()))], upstreams: ups }
}

fn area_field(label: &'static str, hint: &'static str, e: Option<&Entity<TextareaState>>, h: f32) -> Div {
    labeled(
        label,
        hint,
        div()
            .h(px(h))
            .rounded(px(t::RADIUS_MD))
            .bg(c::field())
            .border_1()
            .border_color(c::field_border())
            .font_family(MONO)
            .text_size(px(t::TYPE_CONTROL))
            .children(e.map(|e| Textarea::new(e).appearance(false).with_size(px(12.0 / 0.875)).h_full())),
    )
}

fn toggle(id: &'static str, label: &'static str, hint: &'static str, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .cursor_pointer()
        .child(switch(id, on))
        .child(div().flex().flex_col().child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(label)).child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(hint)))
}

fn days_color(d: i64) -> Rgba {
    if d < 7 {
        c::danger()
    } else if d < 30 {
        c::warn()
    } else {
        c::online()
    }
}


fn fmt_days(d: i64) -> String {
    if d < 0 {
        if is_en() { format!("Expired {}d ago", -d) } else { format!("已过期 {} 天", -d) }
    } else if d == 0 {
        tr("今天到期", "Expires today").into()
    } else if is_en() {
        format!("Expires in {d}d")
    } else {
        format!("{d} 天后到期")
    }
}

impl Home {
    pub(super) fn web_installed(&self) -> bool {
        matches!(&self.web_ui().st, Some(Ok(s)) if s.installed())
    }

    fn web_ui(&self) -> &WebUi {
        &self.dock.sys.web
    }

    fn web_mut(&mut self) -> &mut WebUi {
        &mut self.dock.sys.web
    }

    fn web_target(&self) -> web::Target {
        self.web_state().map(|s| s.target.clone()).unwrap_or_default()
    }

    pub(super) fn web_state_ref(&self) -> Option<&WebState> {
        self.web_state()
    }

    pub(super) fn web_state(&self) -> Option<&WebState> {
        match &self.dock.sys.web.st {
            Some(Ok(s)) => Some(s),
            _ => None,
        }
    }

    fn web_notice(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.dock.notice = Some((msg.into(), Instant::now()));
        cx.notify();
    }

    // ---------------------------------------------------------------- 数据流

    pub(super) fn web_loaded(&mut self, res: Result<String, String>, cx: &mut Context<Self>) {
        let w = self.web_mut();
        w.st = Some(res.map(|t| web::parse_state(&t)));
        // 第一次读到状态:看服务器上有没有没做完(或没关掉)的后台任务
        if !w.job_checked && matches!(w.st, Some(Ok(_))) {
            w.job_checked = true;
            self.sys_ask_poll(0);
        }
        cx.notify();
    }

    fn sys_ask_poll(&mut self, offset: usize) {
        self.sys_ask(Kind::WebPoll, &web::job_poll_script(offset), true);
    }

    /// 要读取一次状态
    fn web_refresh(&mut self) {
        self.dock.sys.asked.remove(&Kind::Web);
    }

    /// 供应用页预热网站状态（站点配置 + 证书列表），已有缓存或正在请求时不做重复拉取
    pub(crate) fn web_ensure_loaded(&mut self) {
        if self.demo || self.web_ui().st.is_some() || self.dock.sys.inflight.contains(&Kind::Web) {
            return;
        }
        self.sys_ask(Kind::Web, &web::state_script(), true);
    }

    fn web_run(&mut self, label: &'static str, script: String, tag: OpTag, cx: &mut Context<Self>) {
        if self.demo {
            return self.web_notice(tr("演示数据,不会真的执行", "Demo data, action not executed"), cx);
        }
        if self.web_ui().busy.is_some() {
            return;
        }
        let w = self.web_mut();
        w.busy = Some(label);
        w.tag = tag;
        w.err = None;
        self.sys_ask(Kind::WebOp, &script, true);
        cx.notify();
    }

    pub(super) fn web_op_done(&mut self, res: Result<String, String>, cx: &mut Context<Self>) {
        let label = self.web_ui().busy.unwrap_or_else(|| tr("操作", "Operation"));
        let tag = self.web_ui().tag;
        self.web_mut().busy = None;
        if tag == OpTag::DnsSecret {
            self.web_mut().d_loading = false;
        }
        let parsed = res.and_then(|t| web::parse_op(&t));
        match parsed {
            Err(e) if tag == OpTag::MigScan => {
                crate::logs::push(crate::logs::Level::Warn, "网站", format!("读取 1Panel 配置失败:{e}"));
                self.web_mut().mig_err = Some(e);
            }
            Err(e) => {
                if e.contains("已被他人修改") {
                    self.web_refresh();
                }
                if tag == OpTag::JobStart {
                    self.web_mut().job = None;
                    self.web_mut().mig_started = false;
                }
                if self.web_ui().dlg.is_some() {
                    self.web_mut().err = Some(e);
                } else {
                    self.web_notice(if is_en() { format!("{label} failed: {e}") } else { format!("{label}失败:{e}") }, cx);
                }
                // 申请前的预检失败不影响继续
                if tag == OpTag::Preflight {
                    self.web_mut().err = None;
                    self.web_mut().i_warn = Some(Vec::new());
                }
            }
            Ok(out) => match tag {
                OpTag::Preflight => {
                    let running = self.web_state().is_some_and(WebState::running);
                    let warns = web::preflight_warnings(&out, running);
                    if warns.is_empty() {
                        self.web_mut().i_warn = Some(Vec::new());
                        self.web_issue_start(cx);
                    } else {
                        self.web_mut().i_warn = Some(warns);
                    }
                }
                OpTag::MigScan => self.web_migrate_review(&out, cx),
                OpTag::DnsSecret => self.web_mut().d_secret = Some(out),
                OpTag::JobStart => {
                    // 启动后直接打开日志抽屉(关掉后页面上的任务卡片里可再打开)
                    self.web_close(cx);
                    self.web_mut().job.get_or_insert_with(|| JobView { title: label.into(), offset: 0, log: String::new(), last: Instant::now() - POLL_EVERY, started: Instant::now(), done: None, cert: None });
                    self.output_open(super::logpane::Output::Web, cx);
                }
                OpTag::Save | OpTag::Plain => {
                    let saved_site = self.web_mut().pending_saved_site.take();
                    if tag == OpTag::Save {
                        self.web_leave();
                    }
                    if let Some(sp) = saved_site {
                        self.apps_sync_from_site_spec(&sp, cx);
                    }
                    let msg = if out.is_empty() {
                        if is_en() { format!("Done: {label}") } else { format!("已完成:{label}") }
                    } else {
                        format!("{label}: {}", out.lines().next().unwrap_or(""))
                    };
                    self.web_notice(msg, cx);
                    self.web_refresh();
                    if self.page == Page::Apps {
                        self.sys_ask(Kind::Web, &web::state_script(), true);
                    }
                }
            },
        }
        cx.notify();
    }

    pub(super) fn web_polled(&mut self, res: Result<String, String>, cx: &mut Context<Self>) {
        let Ok(raw) = res else { return };
        let p = web::parse_job_poll(&raw);
        let w = self.web_mut();
        if w.job.is_none() {
            // 刚连上就发现服务器上留着任务(没跑完,或跑完了没关)
            if !p.has {
                return;
            }
            w.job = Some(JobView { title: tr("后台任务", "Background task").into(), offset: 0, log: String::new(), last: Instant::now() - POLL_EVERY, started: Instant::now(), done: None, cert: None });
        }
        let Some(j) = w.job.as_mut() else { return };
        j.offset += p.log.len();
        j.log.push_str(&p.log);
        let n = j.log.lines().count();
        if n > JOB_KEEP {
            j.log = j.log.lines().skip(n - JOB_KEEP).collect::<Vec<_>>().join("\n") + "\n";
        }
        j.last = Instant::now();
        if let Some(code) = p.status {
            j.done = Some(code);
        } else if !p.alive && j.started.elapsed() > Duration::from_secs(10) {
            // 进程没了又没有退出码:被中断(服务器重启、被杀)
            j.done = Some(-1);
        }
        if j.done.is_some() {
            self.web_refresh();
        }
        cx.notify();
    }

    /// 页面前台时要不要重绘:后台任务到了该轮询的时间
    pub(crate) fn web_due(&self) -> bool {
        self.page == Page::Websites && !self.demo && (self.web_job_due() || self.web_reload_due() || (matches!(self.web_ui().dlg, Some(Dlg::Logs)) && self.web_ui().logs.wants_redraw()))
    }

    fn web_job_due(&self) -> bool {
        self.web_ui().job.as_ref().is_some_and(|j| j.done.is_none() && j.last.elapsed() >= POLL_EVERY) && !self.dock.sys.inflight.contains(&Kind::WebPoll)
    }

    /// 自动重读状态:页面在前台、没在操作(没有抽屉、弹窗、任务、进行中的读取),距上次读取超过 `RELOAD_EVERY`
    pub(crate) fn web_reload_due(&self) -> bool {
        let w = self.web_ui();
        w.active && w.sd.is_none() && w.dlg.is_none() && w.job.is_none() && !w.mig_open && w.busy.is_none() && !self.dock.sys.inflight.contains(&Kind::Web) && self.dock.sys.asked.get(&Kind::Web).is_some_and(|t| t.elapsed() >= Duration::from_secs(crate::prefs::page_secs()))
    }

    /// 离开网站页:下次进来要重读一次
    pub(super) fn web_page_left(&mut self) {
        self.web_mut().seen = None;
    }

    /// 连接重建:清掉旧连接上挂起未返回的忙态
    pub(super) fn web_reconnected(&mut self) {
        let w = self.web_mut();
        w.busy = None;
        w.d_loading = false;
        w.helper = None;
    }

    /// 每次渲染前(`sys_sync` 调用):窗口在后台不读;重新获得焦点、或进入网站页、窗口重新获得焦点时,马上重读一次(类似 SWR 的 revalidate on focus)
    pub(crate) fn web_entered(&mut self, active: bool) {
        let back = self.web_ui().seen.is_none();
        let w = self.web_mut();
        w.active = active;
        if !active {
            w.blurred = true;
            return;
        }
        let refocus = std::mem::take(&mut w.blurred);
        w.seen = Some(Instant::now());
        if (back || refocus) && !self.demo {
            self.web_refresh();
        }
    }

    /// 先确认服务器上有这个版本的 otter-helper(没有就推送),再做 `then`
    fn web_with_helper(&mut self, then: Then, cx: &mut Context<Self>) {
        if self.demo {
            return self.web_helper_go(then, cx);
        }
        if self.web_ui().busy.is_some() || self.web_ui().helper.is_some() {
            return;
        }
        let tag = format!("webhelper:{}", HELPER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let Some(d) = self.sys_docker() else { return self.web_helper_fail(tr("先连接一台服务器", "Connect to a server first").into(), cx) };
        d.host_run(&tag, crate::backupstore::probe_script(), 20);
        let w = self.web_mut();
        w.busy = Some(tr("准备 otter-helper", "Preparing otter-helper"));
        w.err = None;
        w.helper = Some(HelperEns { tag, deploying: false, then });
        cx.notify();
    }

    fn web_helper_go(&mut self, then: Then, cx: &mut Context<Self>) {
        self.web_mut().busy = None;
        match then {
            Then::Run { label, script, tag } => self.web_run(label, script, tag, cx),
            Then::Job { title, body, cert } => self.web_job_start(title, body, cert, cx),
        }
    }

    fn web_helper_fail(&mut self, msg: String, cx: &mut Context<Self>) {
        self.web_mut().busy = None;
        if self.web_ui().mig_open && !self.web_ui().mig_started && self.web_ui().mig.is_none() {
            self.web_mut().mig_err = Some(msg);
            return cx.notify();
        }
        if self.web_ui().dlg.is_some() {
            self.web_mut().err = Some(msg);
        } else {
            self.web_notice(msg, cx);
        }
        cx.notify();
    }

    /// 每次渲染前(`bs_pump` 调用):推进「确认 helper」
    pub(crate) fn web_helper_pump(&mut self, cx: &mut Context<Self>) {
        use crate::backupstore as bs;
        if self.demo {
            return;
        }
        let Some(mut e) = self.web_mut().helper.take() else { return };
        let Some(r) = self.sys_docker().and_then(|d| d.db_take(&e.tag)) else {
            self.web_mut().helper = Some(e);
            return;
        };
        let out = match r {
            Ok(o) => o,
            Err(m) => {
                let msg = if e.deploying {
                    if is_en() { format!("Failed to install otter-helper: {m}") } else { format!("安装 otter-helper 失败:{m}") }
                } else if is_en() {
                    format!("Cannot connect to server: {m}")
                } else {
                    format!("连不上服务器:{m}")
                };
                return self.web_helper_fail(msg, cx);
            }
        };
        if e.deploying {
            return self.web_helper_go(e.then, cx);
        }
        let (arch, os, ver) = bs::parse_probe(&out);
        if os != "Linux" {
            let msg = if is_en() {
                format!("Unsupported OS ({})", if os.is_empty() { "unknown" } else { &os })
            } else {
                format!("暂不支持这个系统({})", if os.is_empty() { "未知" } else { &os })
            };
            return self.web_helper_fail(msg, cx);
        }
        if bs::version_ok(&ver) {
            return self.web_helper_go(e.then, cx);
        }
        let Some(gz) = bs::helper_gz(&arch) else {
            let msg = if is_en() {
                format!("This Otter build does not include otter-helper for {arch}")
            } else {
                format!("这个版本的 Otter 没有带 {arch} 架构的 otter-helper")
            };
            return self.web_helper_fail(msg, cx);
        };
        if let Some(d) = self.sys_docker() {
            d.host_run_in(&e.tag, bs::deploy_script(), crate::srvdata::b64(gz), 120);
        }
        e.deploying = true;
        self.web_mut().helper = Some(e);
    }

    /// 每次渲染前:到时间就去轮询后台任务
    pub(super) fn web_pump(&mut self) {
        if self.demo {
            return;
        }
        let due = self.web_ui().job.as_ref().filter(|j| j.done.is_none() && j.last.elapsed() >= POLL_EVERY).map(|j| j.offset);
        if let Some(off) = due {
            if !self.dock.sys.inflight.contains(&Kind::WebPoll) {
                self.sys_ask_poll(off);
            }
        }
    }

    pub(super) fn web_job_start(&mut self, title: &'static str, body: String, cert: Option<String>, cx: &mut Context<Self>) {
        self.web_mut().job = None;
        self.web_run(title, web::job_start_script(&body), OpTag::JobStart, cx);
        // 先放一个任务视图,启动失败时 `web_op_done` 会提示
        if self.web_ui().busy.is_some() {
            self.web_mut().job = Some(JobView { title: title.into(), offset: 0, log: String::new(), last: Instant::now(), started: Instant::now(), done: None, cert });
        }
    }

    fn web_job_close(&mut self, cx: &mut Context<Self>) {
        self.web_mut().job = None;
        self.web_mut().job_checked = true;
        if !self.demo {
            self.web_run(tr("清理任务", "Clear task"), web::job_clear_script(), OpTag::Plain, cx);
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- 表单打开

    fn web_inputs(&mut self, hints: &[&str], masked: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        let v: Vec<Entity<InputState>> = hints
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let m = masked.contains(&i);
                let e = cx.new(|cx| {
                    let s = InputState::new(window, cx).placeholder(*h);
                    if m { s.masked(true) } else { s }
                });
                cx.observe(&e, |_, _, cx| cx.notify()).detach();
                e
            })
            .collect();
        self.web_mut().ins = v;
        self.web_mut().area.clear();
        self.web_mut().err = None;
    }

    fn web_areas(&mut self, rows: &[(usize, &'static str)], window: &mut Window, cx: &mut Context<Self>) {
        let v: Vec<Entity<TextareaState>> = rows
            .iter()
            .map(|(r, ph)| {
                let e = cx.new(|cx| TextareaState::new(window, cx).placeholder(*ph).rows(*r));
                cx.observe(&e, |_, _, cx| cx.notify()).detach();
                e
            })
            .collect();
        self.web_mut().area = v;
    }

    fn web_set(&self, i: usize, v: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.web_ui().ins.get(i) {
            e.update(cx, |s, cx| s.set_value(v, window, cx));
        }
    }

    fn web_val(&self, i: usize, cx: &App) -> String {
        self.web_ui().ins.get(i).map(|e| e.read(cx).value().trim().to_string()).unwrap_or_default()
    }

    fn web_area_val(&self, i: usize, cx: &App) -> String {
        self.web_ui().area.get(i).map(|e| e.read(cx).value().to_string()).unwrap_or_default()
    }

    fn web_new_listener(&self, domains: &str, port: u16, ssl: bool, cert: Option<String>, force: bool, window: &mut Window, cx: &mut Context<Self>) -> LForm {
        let mk = |ph: &str, v: &str, window: &mut Window, cx: &mut Context<Self>| {
            let e = cx.new(|cx| InputState::new(window, cx).placeholder(ph.to_string()));
            e.update(cx, |s, cx| s.set_value(v, window, cx));
            cx.observe(&e, |_, _, cx| cx.notify()).detach();
            e
        };
        LForm { domains: mk("", domains, window, cx), port: mk("", &port.to_string(), window, cx), ssl, cert, force }
    }

    fn web_open_site(&mut self, edit: Option<SiteEntry>, window: &mut Window, cx: &mut Context<Self>) {
        self.web_inputs(&[tr("留空则用第一个域名", "Defaults to first domain"), "127.0.0.1:8080", tr("如 100m,留空沿用全局设置", "e.g. 100m, leave blank for global default"), tr("默认 300", "Default 300")], &[], window, cx);
        let w = self.web_mut();
        (w.s_kind, w.s_ws, w.s_host, w.s_spa, w.s_index, w.s_code, w.s_ipv6, w.s_hsts, w.s_enabled, w.s_scheme, w.s_scheme_open, w.s_adv) = (0, true, true, true, false, 301, false, false, true, 0, false, false);
        w.s_ssl_open = None;
        let mut forms: Vec<LForm> = Vec::new();
        if let Some(e) = &edit {
            if let Some(s) = &e.spec {
                self.web_mut().s_enabled = e.enabled;
                self.web_mut().s_ipv6 = s.ipv6;
                self.web_mut().s_hsts = s.hsts;
                let w = self.web_mut();
                let target = match &s.kind {
                    SiteKind::Proxy { locations, .. } => {
                        let l = locations.first();
                        (w.s_kind, w.s_ws, w.s_host) = (0, l.is_none_or(|l| l.ws), l.is_none_or(|l| l.host));
                        match l.map(|l| &l.backend) {
                            Some(web::Backend::Url(u)) => u.clone(),
                            _ => String::new(),
                        }
                    }
                    SiteKind::Static { spa, index } => {
                        (w.s_kind, w.s_spa, w.s_index) = (1, *spa, *index);
                        String::new()
                    }
                    SiteKind::Redirect { to, code } => {
                        (w.s_kind, w.s_code) = (2, *code);
                        to.clone()
                    }
                };
                let (scheme, addr) = split_scheme(&target);
                self.web_mut().s_scheme = scheme;
                let name = s.name.clone();
                self.web_set(0, &name, window, cx);
                self.web_set(1, &addr, window, cx);
                self.web_set(2, s.adv.max_body.as_deref().unwrap_or(""), window, cx);
                self.web_set(3, &s.adv.read_timeout.map(|t| t.to_string()).unwrap_or_default(), window, cx);
                // 有改过的高级项就默认展开
                let non_default = s.ipv6 || s.hsts || s.adv != web::Advanced::default();
                self.web_mut().s_adv = non_default;
                for l in &s.listeners {
                    forms.push(self.web_new_listener(&l.domains.join(" "), l.port, l.ssl(), l.cert.clone(), l.force_https, window, cx));
                }
            }
        }
        if forms.is_empty() {
            forms.push(self.web_new_listener("", self.web_target().ports.0, false, None, false, window, cx));
        }
        self.web_mut().s_ls = forms;
        self.web_mut().dlg = Some(Dlg::Site(edit.map(|e| e.file)));
        cx.notify();
    }

    fn web_open_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_inputs(&[tr("证书名,如 example.com", "Cert name, e.g. example.com")], &[], window, cx);
        self.web_areas(&[(6, "-----BEGIN CERTIFICATE-----"), (6, "-----BEGIN PRIVATE KEY-----")], window, cx);
        self.web_mut().dlg = Some(Dlg::CertUpload);
        cx.notify();
    }

    /// 打开证书编辑:名字都能改;ACME 证书带续期设置;上传证书带替换文件的两个文本框(留空不替换)
    fn web_open_cert_edit(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ce) = self.web_state().and_then(|s| s.certs.iter().find(|c| c.name == name).cloned()) else { return };
        self.web_inputs(&[tr("证书名", "Certificate name")], &[], window, cx);
        if let Some(e) = self.web_ui().ins.first().cloned() {
            e.update(cx, |s, cx| s.set_value(name, window, cx));
        }
        if ce.meta.source == "upload" {
            self.web_areas(&[(6, tr("留空表示不替换", "Leave blank to keep current")), (6, tr("留空表示不替换", "Leave blank to keep current"))], window, cx);
        }
        let w = self.web_mut();
        (w.c_auto, w.i_dns, w.i_ca, w.i_acct, w.i_ca_open, w.i_acct_open) = (ce.meta.auto, ce.meta.method.as_deref() == Some("dns"), ce.meta.acct.clone(), ce.meta.dns.clone(), false, false);
        w.stack.clear();
        w.dlg = Some(Dlg::CertEdit(name.to_string()));
        cx.notify();
    }

    /// 保存证书编辑:改名和别的改动不同时做(改名要重写站点配置,单独一个事务)
    fn web_cert_edit_script(&mut self, old: &str, cx: &mut Context<Self>) -> Result<(&'static str, String), String> {
        let (st, tg) = (self.web_state().ok_or_else(|| tr("还没有读到服务器状态", "Server state not loaded yet"))?.clone(), self.web_target());
        let ce = st.certs.iter().find(|c| c.name == old).cloned().ok_or_else(|| tr("证书已经不存在", "Certificate no longer exists"))?;
        let new = self.web_val(0, cx);
        let (cert, key) = (self.web_area_val(0, cx), self.web_area_val(1, cx));
        let replace = !cert.trim().is_empty() || !key.trim().is_empty();
        let mut meta = ce.meta.clone();
        if ce.meta.source == "acme" {
            let w = self.web_ui();
            meta.auto = w.c_auto;
            meta.method = Some(if w.i_dns { "dns" } else { "http" }.into());
            meta.dns = if w.i_dns { w.i_acct.clone() } else { None };
            if let Some(a) = w.i_ca.as_ref().and_then(|id| st.acme.iter().find(|a| &a.id == id)) {
                meta.acct = Some(a.id.clone());
                meta.ca = Some(a.ca.clone());
            }
        }
        let meta_changed = meta != ce.meta;
        if new != old {
            if meta_changed || replace {
                return Err(tr("改名和其他改动请分开保存:先改名保存,再改其他的", "Save rename separately from other changes: rename first, then edit the rest").into());
            }
            crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:证书重命名 {old} → {new}"));
            return web::cert_rename_script(old, &new, &st.sites, &tg).map(|s| (tr("重命名证书", "Rename certificate"), s));
        }
        if replace {
            if ce.meta.source != "upload" {
                return Err(tr("只有上传的证书能替换文件", "Only uploaded certificates can replace files").into());
            }
            crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:替换证书文件 {old}"));
            return web::cert_upload_script(old, &cert, &key, true).map(|s| (tr("替换证书文件", "Replace certificate files"), s));
        }
        if meta_changed {
            crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:修改证书续期设置 {old}"));
            return web::cert_meta_script(old, &meta).map(|s| (tr("保存续期设置", "Save renewal settings"), s));
        }
        Err(tr("没有改动", "No changes").into())
    }

    /// 拖入的证书/私钥文件:按内容分辨后填进两个文本框;证书名为空时用文件名(去扩展名)
    fn web_drop_certs(&mut self, paths: &[std::path::PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let (mut cert, mut key, mut stem) = (None, None, None);
        for p in paths.iter().take(4) {
            match std::fs::metadata(p) {
                Ok(m) if m.len() <= 256 * 1024 => {}
                _ => continue,
            }
            let Ok(text) = std::fs::read_to_string(p) else { continue };
            if text.contains("PRIVATE KEY-----") {
                key = Some(text);
            } else if text.contains("BEGIN CERTIFICATE-----") {
                cert = Some(text);
                stem = p.file_stem().map(|s| s.to_string_lossy().to_string());
            }
        }
        if cert.is_none() && key.is_none() {
            self.web_mut().err = Some(tr("没有识别到证书或私钥(要 PEM 文本格式)", "No certificate or private key recognized (PEM text format required)").into());
            cx.notify();
            return;
        }
        self.web_mut().err = None;
        for (i, v) in [(0, cert), (1, key)] {
            if let (Some(v), Some(e)) = (v, self.web_ui().area.get(i).cloned()) {
                e.update(cx, |s, cx| s.set_value(v, window, cx));
            }
        }
        if let Some(st) = stem.filter(|_| self.web_val(0, cx).is_empty()) {
            self.web_set(0, &crate::srvdata::name_of_domain(&st), window, cx);
        }
        cx.notify();
    }

    fn web_open_issue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_inputs(&["example.com *.example.com", "example.com"], &[], window, cx);
        let w = self.web_mut();
        w.stack.clear();
        (w.i_zero, w.i_dns, w.i_acct, w.i_staging, w.i_warn) = (false, true, None, false, None);
        // 默认选第一个已有的 DNS 账号
        let first = self.web_state().and_then(|s| s.dns.first().map(|d| d.id.clone()));
        self.web_mut().i_acct = first;
        let ca = self.web_state().and_then(|s| s.acme.first().map(|a| a.id.clone()));
        self.web_mut().i_ca = ca;
        self.web_mut().dlg = Some(Dlg::Issue);
        cx.notify();
    }

    /// 在抽屉之上打开「申请证书」(预填域名),关掉后回到抽屉
    pub(super) fn web_open_issue_over(&mut self, domains: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.web_push();
        self.web_inputs(&["example.com *.example.com", "example.com"], &[], window, cx);
        let w = self.web_mut();
        (w.i_zero, w.i_dns, w.i_acct, w.i_staging, w.i_warn) = (false, true, None, false, None);
        let first = self.web_state().and_then(|s| s.dns.first().map(|d| d.id.clone()));
        self.web_mut().i_acct = first;
        let ca = self.web_state().and_then(|s| s.acme.first().map(|a| a.id.clone()));
        self.web_mut().i_ca = ca;
        if let Some(e) = self.web_ui().ins.first().cloned() {
            e.update(cx, |s, cx| s.set_value(domains, window, cx));
        }
        self.web_mut().dlg = Some(Dlg::Issue);
        cx.notify();
    }

    /// 关掉当前弹窗;若是从别的弹窗里打开的,回到下一层(表单内容保留)
    fn web_leave(&mut self) {
        let w = self.web_mut();
        w.dlg = None;
        if let Some((d, ins, area)) = w.stack.pop() {
            (w.dlg, w.ins, w.area, w.err) = (Some(d), ins, area, None);
        }
    }

    /// 在当前弹窗之上再开一层:先把当前这层压栈
    fn web_push(&mut self) {
        let w = self.web_mut();
        if let Some(d) = w.dlg.clone() {
            w.stack.push((d, w.ins.clone(), w.area.clone()));
        }
    }

    fn web_open_dns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_push();
        self.web_inputs(&[tr("如 主域名", "e.g. Primary domain"), "", ""], &[1, 2], window, cx);
        let w = self.web_mut();
        w.d_prov = 0;
        w.d_edit = None;
        w.d_show = false;
        w.d_testing = false;
        w.d_test_res = None;
        w.d_test_req = w.d_test_req.wrapping_add(1);
        w.dlg = Some(Dlg::Dns);
        cx.notify();
    }

    /// 编辑已有 DNS 账号:服务商不能改,账号名可改,密钥留空 = 保持原来的
    fn web_open_dns_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(a) = self.web_state().and_then(|s| s.dns.iter().find(|d| d.id == id).cloned()) else { return };
        self.web_push();
        self.web_inputs(&[tr("如 主域名", "e.g. Primary domain"), "", ""], &[1, 2], window, cx);
        let name = a.name.clone();
        if let Some(e) = self.web_ui().ins.first().cloned() {
            e.update(cx, |s, cx| s.set_value(name.as_str(), window, cx));
        }
        let w = self.web_mut();
        w.d_prov = web::dns_providers().iter().position(|p| p.0 == a.provider).unwrap_or(0);
        w.d_edit = Some(a.id.clone());
        w.d_show = false;
        w.d_testing = false;
        w.d_test_res = None;
        w.d_test_req = w.d_test_req.wrapping_add(1);
        w.dlg = Some(Dlg::Dns);
        crate::logs::push(crate::logs::Level::Info, "网站", format!("编辑 DNS 账号 {},读取已保存的密钥", a.id));
        // 先显示窗口,密钥在后台读;读完前眼睛转圈
        if self.web_ui().busy.is_none() && !self.demo {
            self.web_mut().d_loading = true;
            self.web_run(tr("读取密钥", "Load credentials"), web::dns_secret_script(&a.id), OpTag::DnsSecret, cx);
        }
        cx.notify();
    }

    /// 本机直连测试当前表单里的 DNS 账号密钥(只读查询,不改动任何 DNS 记录)
    fn web_test_dns(&mut self, cx: &mut Context<Self>) {
        let w = self.web_ui();
        if w.d_testing || w.d_loading || w.busy.is_some() {
            return;
        }
        if self.demo {
            let w = self.web_mut();
            w.err = None;
            w.d_test_res = Some(Ok(tr("演示模式,未真实请求", "Demo mode, no real request sent").into()));
            cx.notify();
            return;
        }
        let provs = web::dns_providers();
        let prov = provs[w.d_prov.min(provs.len() - 1)];
        let vals = [self.web_val(1, cx), self.web_val(2, cx)];
        let mut env = std::collections::HashMap::new();
        for (k, v) in prov.2.iter().zip(vals.iter()) {
            if k.is_empty() {
                continue;
            }
            let v = v.trim();
            if v.is_empty() || v.contains(['\n', '\r', '\'', '"', ' ']) {
                let w = self.web_mut();
                w.err = Some(tr("密钥不能为空,也不能含空格、引号或换行", "Credentials cannot be empty or contain spaces, quotes, or newlines").into());
                w.d_test_res = None;
                cx.notify();
                return;
            }
            env.insert((*k).to_string(), v.to_string());
        }
        let w = self.web_mut();
        w.d_test_req = w.d_test_req.wrapping_add(1);
        let req = w.d_test_req;
        w.d_testing = true;
        w.d_test_res = None;
        w.err = None;
        Self::net_spawn(cx, move || otter_helper::dns::test_env(&env), move |h, r, cx| {
            let w = h.web_mut();
            if w.d_test_req != req || !matches!(w.dlg, Some(Dlg::Dns)) {
                return;
            }
            w.d_testing = false;
            w.d_test_res = Some(r);
            cx.notify();
        });
        cx.notify();
    }

    fn web_open_accounts(&mut self, dns: bool, cx: &mut Context<Self>) {
        self.web_push();
        let w = self.web_mut();
        w.err = None;
        w.dlg = Some(Dlg::Accounts(dns));
        cx.notify();
    }

    /// 性能页:输入框预填 nginx.conf 里现在写着的值(没写的留空,占位符是 nginx 默认值)
    fn web_perf_init(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conf) = self.web_state().and_then(|s| s.nginx_conf.clone()) else { return };
        let cur = web::global::parse(&conf);
        let ins: Vec<Entity<InputState>> = web::global::ITEMS
            .iter()
            .zip(&cur)
            .map(|(it, v)| {
                let ph = if is_en() { format!("Default {}", it.default) } else { format!("默认 {}", it.default) };
                let e = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
                if let Some(v) = v {
                    e.update(cx, |s, cx| s.set_value(v.as_str(), window, cx));
                }
                cx.observe(&e, |_, _, cx| cx.notify()).detach();
                e
            })
            .collect();
        let w = self.web_mut();
        w.perf = ins;
        w.g_gzip = web::global::ITEMS.iter().position(|i| i.name == "gzip").and_then(|k| cur[k].as_deref().map(|v| v == "on"));
        cx.notify();
    }

    /// 性能页:输入框 → 值数组(空 = 不写,用 nginx 默认)
    fn web_perf_vals(&self, cx: &App) -> web::global::Vals {
        web::global::ITEMS
            .iter()
            .enumerate()
            .map(|(i, it)| {
                if it.name == "gzip" {
                    self.web_ui().g_gzip.map(|b| if b { "on" } else { "off" }.to_string())
                } else {
                    self.web_ui().perf.get(i).map(|e| e.read(cx).value().trim().to_string()).filter(|v| !v.is_empty())
                }
            })
            .collect()
    }

    fn web_open_acme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.web_push();
        self.web_inputs(&["you@example.com"], &[], window, cx);
        self.web_mut().i_zero = false;
        self.web_mut().dlg = Some(Dlg::Acme);
        cx.notify();
    }

    fn web_open_logs(&mut self, site: Option<String>, err: bool, cx: &mut Context<Self>) {
        crate::logs::push(crate::logs::Level::Info, "网站", format!("查看{}的{}", site.as_deref().unwrap_or("OpenResty "), if err { "错误日志" } else { "访问日志" }));
        let w = self.web_mut();
        w.log_site = site;
        w.log_err = err;
        w.logs.reset();
        w.dlg = Some(Dlg::Logs);
        cx.notify();
    }

    /// 日志抽屉开着、该读下一次了(一次只发一个请求)
    fn web_log_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let w = self.web_ui();
        let key = (w.log_site.clone(), w.log_err);
        if self.demo {
            if w.logs.lines.is_none() {
                let demo = (0..40).map(|i| format!("172.18.0.1 - - [24/Nov/2026:09:{:02}:00 +0000] \"GET /api/health HTTP/1.1\" 200 {} \"-\" \"curl/8.4.0\"", i, 100 + i * 13)).collect();
                self.web_mut().logs.got(Ok(demo));
            }
        } else if w.logs.due() {
            match web::log_script(key.0.as_deref(), key.1, self.web_ui().logs.tail() as u32) {
                Ok(s) => {
                    self.web_mut().logs.sent();
                    self.web_mut().log_pending = Some(key);
                    self.sys_ask(Kind::WebLog, &s, true);
                }
                Err(e) => self.web_mut().logs.got(Err(e)),
            }
        }
        self.web_mut().logs.sync(window, cx);
    }

    pub(super) fn web_log_loaded(&mut self, res: Result<String, String>) {
        let w = self.web_mut();
        if w.log_pending.take() != Some((w.log_site.clone(), w.log_err)) {
            // 切换过日志:丢掉旧结果,马上读现在这份
            w.logs.reset();
            return;
        }
        w.logs.got(res.and_then(|t| web::parse_op(&t)).map(|t| t.lines().map(String::from).collect()));
    }

    fn web_close(&mut self, cx: &mut Context<Self>) {
        // 抽屉里的编辑窗口开着时,先只关它
        if let Some(sd) = self.web_mut().sd.as_deref_mut() {
            if sd.close_edit() {
                cx.notify();
                return;
            }
        }
        let w = self.web_mut();
        if w.busy.is_some() && !matches!(w.dlg, Some(Dlg::Logs)) {
            return;
        }
        self.web_leave();
        self.web_mut().err = None;
        cx.notify();
    }

    // ---------------------------------------------------------------- 提交

    fn web_site_spec(&self, cx: &App) -> Result<(SiteSpec, bool), String> {
        let w = self.web_ui();
        let mut listeners: Vec<web::Listener> = Vec::new();
        for (i, f) in w.s_ls.iter().enumerate() {
            let domains = web::split_domains(&f.domains.read(cx).value());
            let port: u16 = f.port.read(cx).value().trim().parse().map_err(|_| {
                if is_en() { format!("Listener {} port must be a number between 1 and 65535", i + 1) } else { format!("第 {} 组的端口要填 1–65535 的数字", i + 1) }
            })?;
            if f.ssl && f.cert.is_none() {
                return Err(if is_en() { format!("Listener {} has HTTPS enabled but no certificate selected", i + 1) } else { format!("第 {} 组选了 HTTPS,还没选证书", i + 1) });
            }
            listeners.push(web::Listener { domains, port, cert: f.cert.clone().filter(|_| f.ssl), force_https: f.force && !f.ssl });
        }
        let first_domain = listeners.iter().find_map(|l| l.domains.first().cloned());
        let name = match &w.dlg {
            Some(Dlg::Site(Some(file))) => file.trim_end_matches(".off").trim_end_matches(".conf").to_string(),
            _ => {
                let n = self.web_val(0, cx);
                if n.is_empty() { first_domain.map(|d| crate::srvdata::name_of_domain(&d)).unwrap_or_default() } else { n }
            }
        };
        let addr = self.web_val(1, cx);
        let target = if addr.contains("://") { addr } else { format!("{}://{addr}", if w.s_scheme == 1 { "https" } else { "http" }) };
        let kind = match w.s_kind {
            0 => SiteKind::proxy(&target, w.s_ws, w.s_host),
            1 => SiteKind::Static { spa: w.s_spa, index: w.s_index },
            _ => SiteKind::Redirect { to: target, code: w.s_code },
        };
        let timeout = self.web_val(3, cx);
        let read_timeout = if timeout.is_empty() { None } else { Some(timeout.parse::<u32>().map_err(|_| tr("读取超时要填秒数", "Read timeout must be in seconds").to_string())?) };
        let adv = web::Advanced { max_body: Some(self.web_val(2, cx)).filter(|v| !v.is_empty()), read_timeout, ..Default::default() };
        let spec = SiteSpec { name, kind, listeners, ipv6: w.s_ipv6, hsts: w.s_hsts && w.s_ls.iter().any(|f| f.ssl), adv };
        spec.check()?;
        // 新建时不能和现有站点重名
        if matches!(w.dlg, Some(Dlg::Site(None))) && self.web_state().is_some_and(|s| s.sites.iter().any(|e| e.file.trim_end_matches(".off").trim_end_matches(".conf") == spec.name)) {
            return Err(if is_en() { format!("A site named {} already exists", spec.name) } else { format!("已经有叫 {} 的站点", spec.name) });
        }
        Ok((spec, w.s_enabled))
    }

    fn web_submit(&mut self, cx: &mut Context<Self>) {
        if self.web_ui().busy.is_some() {
            return;
        }
        let Some(dlg) = self.web_ui().dlg.clone() else { return };
        let tg = self.web_target();
        let res: Result<(&'static str, String), String> = match &dlg {
            Dlg::Drawer => return self.web_sd_save(cx),
            Dlg::Conf => {
                let text = self.web_ui().conf_ed.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                if self.web_target().adopted {
                    Err(tr("接管的 nginx 不在这里改全局配置", "Global config cannot be edited here for adopted nginx").into())
                } else if !text.contains("http") {
                    Err(tr("nginx.conf 里至少要有 http 块", "nginx.conf must contain at least an http block").into())
                } else {
                    let text = if text.ends_with('\n') { text } else { text + "\n" };
                    Ok((tr("保存全局配置", "Save global config"), web::global::write_script(&text)))
                }
            }
            Dlg::Site(_) => self.web_site_spec(cx).and_then(|(s, en)| {
                web::site_save_script(&s, en, &tg).map(|sc| {
                    let paths: Vec<String> = [true, false].iter().map(|e| web::site_path(&if *e { format!("{}.conf", s.name) } else { format!("{}.conf.off", s.name) })).collect();
                    (tr("保存站点", "Save site"), self.web_state().map(|st| st.guard(sc.clone(), &paths)).unwrap_or(sc))
                })
            }),
            Dlg::CertUpload => {
                let (n, cert, key) = (self.web_val(0, cx), self.web_area_val(0, cx), self.web_area_val(1, cx));
                web::cert_upload_script(&n, &cert, &key, false).map(|s| (tr("上传证书", "Upload certificate"), s))
            }
            Dlg::Dns => {
                let (name, k1, k2) = (self.web_val(0, cx), self.web_val(1, cx), self.web_val(2, cx));
                let all = self.web_state().map(|s| s.dns.clone()).unwrap_or_default();
                if name.is_empty() {
                    Err(tr("给账号起个名字", "Enter a name for the account").into())
                } else if let Some(id) = self.web_ui().d_edit.clone() {
                    let Some(cur) = all.iter().find(|a| a.id == id) else { return };
                    if k1.is_empty() && k2.is_empty() {
                        web::dns_account_rename_script(&id, &name, &all).map(|s| (tr("保存 DNS 账号", "Save DNS account"), self.web_state().map(|st| st.guard(s.clone(), &[web::DNS_INDEX.to_string()])).unwrap_or(s)))
                    } else {
                        web::dns_account_script(&id, &cur.provider.clone(), &name, [&k1, &k2], &all).map(|s| (tr("保存 DNS 账号", "Save DNS account"), self.web_state().map(|st| st.guard(s.clone(), &[web::DNS_INDEX.to_string()])).unwrap_or(s)))
                    }
                } else {
                    let prov = web::dns_providers()[self.web_ui().d_prov.min(9)];
                    let id = web::dns_acct_id(prov.0, &name, &all);
                    self.web_mut().i_acct = Some(id.clone());
                    web::dns_account_script(&id, prov.0, &name, [&k1, &k2], &all).map(|s| (tr("保存 DNS 账号", "Save DNS account"), self.web_state().map(|st| st.guard(s.clone(), &[web::DNS_INDEX.to_string()])).unwrap_or(s)))
                }
            }
            Dlg::Acme => {
                let ca = if self.web_ui().i_zero { "zerossl" } else { "letsencrypt" };
                let all = self.web_state().map(|s| s.acme.clone()).unwrap_or_default();
                let email = self.web_val(0, cx);
                self.web_mut().i_ca = Some(web::acme_acct_id(ca, &email));
                web::acme_account_script(ca, &email, &all).map(|s| (tr("注册证书账号", "Register ACME account"), self.web_state().map(|st| st.guard(s.clone(), &[web::ACME_INDEX.to_string()])).unwrap_or(s)))
            }
            Dlg::CertEdit(old) => self.web_cert_edit_script(&old, cx),
            Dlg::Issue => return self.web_issue(cx),
            Dlg::Accounts(_) | Dlg::Logs => return,
        };
        match res {
            // 注册 ACME 账号要用服务器上的 otter-helper:先确认装好、版本对得上
            Ok((label, script)) if matches!(dlg, Dlg::Acme) => self.web_with_helper(Then::Run { label, script, tag: OpTag::Save }, cx),
            Ok((label, script)) => self.web_run(label, script, OpTag::Save, cx),
            Err(e) => {
                self.web_mut().err = Some(e);
                cx.notify();
            }
        }
    }

    fn web_issue_req(&self, cx: &App) -> Result<IssueReq, String> {
        let w = self.web_ui();
        let domains = web::split_domains(&self.web_val(0, cx));
        let name = Some(self.web_val(1, cx)).filter(|n| !n.is_empty()).or_else(|| domains.first().map(|d| crate::srvdata::name_of_domain(d))).unwrap_or_default();
        let dns = w.i_acct.as_ref().and_then(|id| self.web_state().and_then(|s| s.dns.iter().find(|d| &d.id == id).cloned()));
        let Some(acct) = w.i_ca.as_ref().and_then(|id| self.web_state().and_then(|s| s.acme.iter().find(|a| &a.id == id).cloned())) else { return Err(tr("先选择或添加一个证书账号", "Select or add a certificate account first").into()) };
        let req = IssueReq {
            name,
            domains,
            ca: acct.ca.clone(),
            email: acct.email.clone(),
            method: if w.i_dns { "dns" } else { "http" }.into(),
            dns: if w.i_dns { dns } else { None },
            staging: w.i_staging,
            auto: true,
        };
        req.check()?;
        if self.web_state().is_some_and(|s| s.certs.iter().any(|c| c.name == req.name)) {
            return Err(if is_en() { format!("A certificate named {} already exists", req.name) } else { format!("已经有叫 {} 的证书", req.name) });
        }
        Ok(req)
    }

    /// 点「申请」:HTTP 验证先预检(解析、80 端口),有问题提示一次再确认;DNS 验证直接开始
    fn web_issue(&mut self, cx: &mut Context<Self>) {
        let req = match self.web_issue_req(cx) {
            Ok(r) => r,
            Err(e) => {
                self.web_mut().err = Some(e);
                cx.notify();
                return;
            }
        };
        if req.method == "http" && self.web_ui().i_warn.is_none() {
            return self.web_run(tr("检查域名解析", "Check domain DNS"), web::preflight_script(&req.domains), OpTag::Preflight, cx);
        }
        self.web_issue_start(cx);
    }

    fn web_issue_start(&mut self, cx: &mut Context<Self>) {
        let req = match self.web_issue_req(cx) {
            Ok(r) => r,
            Err(e) => {
                self.web_mut().err = Some(e);
                return;
            }
        };
        let accts = self.web_state().map(|s| s.acme.clone()).unwrap_or_default();
        match web::issue_job_script(&req, &accts) {
            Ok(body) => {
                let name = req.name.clone();
                self.web_mut().busy = None;
                self.web_with_helper(Then::Job { title: tr("申请证书", "Issue certificate"), body, cert: Some(name) }, cx);
            }
            Err(e) => self.web_mut().err = Some(e),
        }
    }

    fn web_ctl(&mut self, label: &'static str, action: &str, cx: &mut Context<Self>) {
        match web::ctl_script(action, &self.web_target()) {
            Ok(s) => self.web_run(label, s, OpTag::Plain, cx),
            Err(e) => self.web_notice(e, cx),
        }
    }

    /// 点「迁入」:先只读地扫描 1Panel 的 OpenResty
    fn web_migrate_start(&mut self, container: String, cx: &mut Context<Self>) {
        match web::migrate::scan_script(&container) {
            Ok(script) => {
                crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:扫描 1Panel 的 OpenResty(只读) 容器={container}"));
                let w = self.web_mut();
                (w.mig_c, w.mig_open, w.mig, w.mig_why, w.mig_err, w.mig_started) = (container, true, None, None, None, false);
                // 先确认 otter-helper 装好:账号和证书元数据由它在服务器上读 1Panel 的库
                self.web_with_helper(Then::Run { label: tr("读取 1Panel 配置", "Read 1Panel config"), script, tag: OpTag::MigScan }, cx);
            }
            Err(e) => self.web_notice(e, cx),
        }
    }

    /// 扫描结果出来:能迁就列出要做的事让用户确认,不能迁就说清楚原因
    fn web_migrate_review(&mut self, out: &str, cx: &mut Context<Self>) {
        let container = std::mem::take(&mut self.web_mut().mig_c);
        let mut sc = web::migrate::parse_scan(&container, out);
        if let Some(st) = self.web_state() {
            (sc.known_acme, sc.known_dns) = (st.acme.clone(), st.dns.clone());
        }
        if let Some(e) = &sc.p1_err {
            crate::logs::push(crate::logs::Level::Warn, "网站", format!("1Panel 迁入:读不到账号数据,证书按上传证书迁入:{e}"));
        }
        match web::migrate::plan(&sc) {
            Err(why) => {
                crate::logs::push(crate::logs::Level::Warn, "网站", format!("1Panel 迁入预检不通过:{}", why.join(";")));
                self.web_mut().mig_why = Some(why);
                cx.notify();
            }
            Ok(p) => {
                for ps in &p.sites {
                    match &ps.renew {
                        web::migrate::CertPlan::Acme(a) => crate::logs::push(crate::logs::Level::Info, "网站", format!("1Panel 迁入 {} 的证书按 ACME 证书迁入:{} {} 验证 {}", ps.spec.name, a.ca, a.method, if a.auto { "自动续期" } else { "手动续期" })),
                        web::migrate::CertPlan::Upload { why } => crate::logs::push(crate::logs::Level::Info, "网站", format!("1Panel 迁入 {} 的证书按上传证书迁入:{why}", ps.spec.name)),
                        web::migrate::CertPlan::None => {}
                    }
                    if !ps.notes.is_empty() {
                        crate::logs::push(crate::logs::Level::Info, "网站", format!("1Panel 迁入 {} 没有迁入的配置:{}", ps.spec.name, ps.notes.join(";")));
                    }
                }
                self.web_mut().mig = Some(Box::new(p));
                cx.notify();
            }
        }
    }

    /// 迁入确认窗点「迁入」
    fn web_migrate_go(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.web_ui().mig.clone() else { return };
        if self.web_ui().busy.is_some() {
            return;
        }
        self.web_mut().mig_started = true;
        match web::migrate::job_script(&p) {
            Ok(body) => {
                crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:从 1Panel 迁入 容器={} 站点={}", p.container, p.sites.iter().map(|s| s.spec.name.as_str()).collect::<Vec<_>>().join(",")));
                self.web_with_helper(Then::Job { title: tr("从 1Panel 迁入", "Migrate from 1Panel"), body, cert: None }, cx);
            }
            Err(e) => self.web_notice(e, cx),
        }
        cx.notify();
    }

    fn web_migrate_close(&mut self, cx: &mut Context<Self>) {
        let finished = self.web_ui().mig_started && self.web_ui().job.as_ref().is_some_and(|j| j.done.is_some());
        let w = self.web_mut();
        w.mig_open = false;
        if !w.mig_started || finished {
            w.mig = None;
            w.mig_why = None;
            w.mig_err = None;
            w.mig_started = false;
        }
        if finished {
            self.web_job_close(cx);
        }
        cx.notify();
    }

    /// 迁入窗口:点「迁入」就开,依次是 读取配置 → 确认方案 → 迁入进度 → 结果,都在这一个窗口里
    fn web_migrate_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let w = self.web_ui();
        if !w.mig_open {
            return None;
        }
        let job = w.job.as_ref().filter(|_| w.mig_started);
        let close_btn = |label: &'static str| crate::node_form::ctl_btn("wmig-close", None, label, 34.0).on_click(cx.listener(|this, _, _, cx| this.web_migrate_close(cx)));
        let center = |ic: IconName, color: Rgba, title: String, sub: String| {
            div()
                .flex_shrink_0()
                .h(px(MIG_STATE_H))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(icon(ic, 28.0, color))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title)))
                .child(div().max_w(px(DLG_W_MIGRATE - 120.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(sub)))
        };
        let mut foot_left = String::new();
        let mut foot_btns: Vec<AnyElement> = Vec::new();
        let sub: String;
        let body: Div;
        if let Some(j) = job {
            // ---- 进度 / 结果 ----
            let running = j.done.is_none();
            let steps: Vec<String> = j.log.lines().filter(|l| l.starts_with("==>")).map(|l| l.trim_start_matches("==>").trim().to_string()).collect();
            let rolled = j.log.contains("已回滚");
            let (ic, color, head_text) = match j.done {
                None => (IconName::Clock, c::accent(), if is_en() { format!("Migrating, elapsed {}s", j.started.elapsed().as_secs()) } else { format!("正在迁入,已运行 {} 秒", j.started.elapsed().as_secs()) }),
                Some(0) => (IconName::Check, c::online(), tr("迁入完成:站点已由 Otter 的 OpenResty 接管,旧容器已停止,文件原样保留", "Migration complete: sites are now managed by Otter's OpenResty, old container stopped, original files preserved").to_string()),
                Some(-1) => (IconName::TriangleAlert, c::danger(), tr("任务被中断(服务器重启或被结束),请检查两边容器的状态", "Task interrupted (server restarted or killed); check the status of both containers").to_string()),
                Some(code) => (
                    IconName::TriangleAlert,
                    c::danger(),
                    if is_en() {
                        format!("Migration failed (exit code {code}){}", if rolled { ", rolled back to 1Panel's OpenResty" } else { ", failed before switch, 1Panel container untouched" })
                    } else {
                        format!("迁入失败(退出码 {code}){}", if rolled { ",已自动回滚到 1Panel 的 OpenResty" } else { ",切换前失败,1Panel 的容器没有被动过" })
                    },
                ),
            };
            let mut list = div().flex_shrink_0().flex().flex_col().gap(px(6.0));
            for (i, st) in steps.iter().enumerate() {
                let last = i + 1 == steps.len();
                let (mark, col): (AnyElement, Rgba) = if last && running {
                    (crate::ui::dot_spinner(("wmig-spin", i), c::accent()).into_any_element(), c::text())
                } else if last && j.done.is_some_and(|c| c != 0) {
                    (icon(IconName::TriangleAlert, 14.0, c::danger()).into_any_element(), c::danger())
                } else {
                    (icon(IconName::Check, 14.0, c::online()).into_any_element(), c::secondary())
                };
                list = list.child(div().flex().flex_row().items_center().gap(px(8.0)).child(div().w(px(16.0)).flex().justify_center().child(mark)).child(div().text_size(px(t::TYPE_CONTROL)).text_color(col).child(SharedString::from(st.clone()))));
            }
            if steps.is_empty() {
                list = list.child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("正在启动…", "Starting…")));
            }
            let status = div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).p(px(12.0)).rounded(px(t::RADIUS_MD)).bg(color.opacity(0.08)).border_1().border_color(color.opacity(0.3)).child(if running { crate::ui::dot_spinner(("wmig-head-spin", 0), color).into_any_element() } else { icon(ic, 15.0, color).into_any_element() }).child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(head_text)));
            let mut b = self.web_body().child(status).child(list);
            if !j.log.trim().is_empty() {
                foot_btns.push(crate::node_form::ctl_btn("wmig-log", None, tr("查看日志", "View logs"), 34.0).on_click(cx.listener(|this, _, _, cx| this.output_open(super::logpane::Output::Web, cx))).into_any_element());
            }
            body = b;
            sub = tr("迁入在服务器后台执行,关掉窗口或 Otter 都不会中断", "Migration runs in the background on the server; closing this window or Otter won't interrupt it").into();
            if running {
                foot_btns.push(close_btn(tr("隐藏窗口", "Hide window")).into_any_element());
            } else {
                foot_btns.push(close_btn(tr("完成", "Done")).into_any_element());
            }
        } else if let Some(e) = &w.mig_err {
            sub = tr("没能读到 1Panel 的配置", "Failed to read 1Panel configuration").into();
            body = self.web_body().child(center(IconName::TriangleAlert, c::danger(), tr("读取失败", "Read failed").into(), e.clone()));
            foot_btns.push(close_btn(tr("关闭", "Close")).into_any_element());
        } else if let Some(why) = &w.mig_why {
            sub = tr("预检没通过,什么都没改", "Preflight check failed, nothing was modified").into();
            let mut list = div().flex_shrink_0().flex().flex_col().gap(px(6.0));
            for (i, x) in why.iter().take(20).enumerate() {
                list = list.child(div().id(("wmig-why", i)).flex().flex_row().items_start().gap(px(8.0)).px(px(12.0)).py(px(8.0)).rounded(px(t::RADIUS_MD)).border_1().border_color(c::line()).child(div().pt(px(2.0)).child(icon(IconName::TriangleAlert, 13.0, c::warn()))).child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(x.clone()))));
            }
            body = self.web_body().child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("迁入要把全部站点一次接过来,下面这些 Otter 还原不了,所以不会动手。1Panel 的容器、站点、证书原样在运行。", "Migration transfers all sites at once. Otter cannot reproduce the items below, so no changes were made. 1Panel's container, sites, and certificates remain running untouched."))).child(list);
            foot_btns.push(close_btn(tr("知道了", "Got it")).into_any_element());
        } else if let Some(p) = &w.mig {
            // ---- 确认方案 ----
            sub = if is_en() { format!("{} · {} sites, preflight passed", p.container, p.sites.len()) } else { format!("{} · {} 个站点,预检通过", p.container, p.sites.len()) };
            let header = div().child(head(tr("域名", "Domain")).w(px(COL_SITE_DOMAIN))).child(head(tr("类型", "Type")).w(px(COL_MIG_KIND))).child(head(tr("证书 / 续期", "Cert / Renewal")).w(px(COL_MIG_CERT))).child(head(tr("不迁移的配置", "Skipped config")).flex_1().min_w_0());
            let rows: Vec<_> = p
                .sites
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let domains = s.spec.listeners.iter().flat_map(|l| l.domains.iter().cloned()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(" ");
                    let kept = if matches!(&s.spec.kind, web::SiteKind::Proxy { locations, .. } if locations.iter().any(|l| l.cache.is_some())) { tr("缓存已迁入", "Cache migrated") } else { tr("无", "None") };
                    let skipped = if s.notes.is_empty() {
                        kept.to_string()
                    } else if is_en() {
                        format!("{kept}; {} tuning items skipped", s.notes.len())
                    } else {
                        format!("{};另有 {} 项调优配置不迁", kept, s.notes.len())
                    };
                    row(("wmig-row", i))
                        .child(div().w(px(COL_SITE_DOMAIN)).flex_shrink_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(SharedString::from(domains)))
                        .child(div().w(px(COL_MIG_KIND)).flex_shrink_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(s.spec.kind.label()))
                        .child(div().w(px(COL_MIG_CERT)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(match &s.renew { web::migrate::CertPlan::Acme(a) if a.auto => c::online(), web::migrate::CertPlan::Acme(_) => c::secondary(), web::migrate::CertPlan::Upload { .. } => c::warn(), web::migrate::CertPlan::None => c::ghost() }).child(match &s.renew { web::migrate::CertPlan::Acme(a) if a.auto => tr("自动续期", "Auto-renew").to_string(), web::migrate::CertPlan::Acme(_) => tr("ACME · 手动续期", "ACME · Manual").to_string(), web::migrate::CertPlan::Upload { .. } => tr("上传证书 · 不续期", "Uploaded · No renew").to_string(), web::migrate::CertPlan::None if !s.cert_name.is_empty() && s.cert_name != s.spec.name => if is_en() { format!("Shared {}", s.cert_name) } else { format!("共用 {}", s.cert_name) }, web::migrate::CertPlan::None => tr("无", "None").to_string() }))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(if s.notes.is_empty() { c::ghost() } else { c::warn() }).child(SharedString::from(skipped)))
                })
                .collect();
            let step = |ic: IconName, color: Rgba, title: &'static str, desc: String| {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(12.0))
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_color(c::line())
                    .child(div().flex().flex_row().items_center().gap(px(6.0)).child(icon(ic, 14.0, color)).child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).child(title)))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(desc)))
            };
            let steps = div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .child(step(IconName::Copy, c::accent(), tr("1 复制", "1 Copy"), tr("站点、证书、静态文件复制到 Otter 的目录,1Panel 的文件原样保留", "Copy sites, certificates, and static files to Otter's directory; 1Panel files stay intact").into()))
                .child(step(IconName::CirclePause, c::warn(), tr("2 切换", "2 Switch"), if is_en() { format!("Stop {} and disable auto-start, then start Otter's OpenResty (a few seconds downtime)", p.container) } else { format!("停止 {} 并改成不自启,启动 Otter 的 OpenResty,约几秒中断", p.container) }))
                .child(step(IconName::ShieldCheck, c::online(), tr("3 校验 / 回滚", "3 Verify / Rollback"), tr("逐站点复测;任何一步失败,自动停掉新的并恢复旧容器", "Verify each site; if any step fails, stop the new container and restore the old one").into()));
            let note = |text: String| div().flex().flex_row().items_start().gap(px(8.0)).child(div().pt(px(2.0)).child(icon(IconName::Info, 12.0, c::muted()))).child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(text)));
            let mut notes = div().flex_shrink_0().flex().flex_col().gap(px(6.0)).child(note(tr("不迁移:WAF 规则、访问统计、面板里的站点备注。静态资源缓存、代理超时、客户端超时会按 Otter 的写法迁入", "Not migrated: WAF rules, access analytics, panel site notes. Static asset caching, proxy timeouts, and client timeouts will be migrated in Otter's format").into()));
            let n_acme = p.sites.iter().filter(|s| matches!(s.renew, web::migrate::CertPlan::Acme(_))).count();
            if n_acme > 0 {
                let accts: Vec<String> = p.sites.iter().filter_map(|s| match &s.renew { web::migrate::CertPlan::Acme(a) => a.dns.as_ref().map(|d| d.name.clone()), _ => None }).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
                let msg = if is_en() {
                    let dns_text = if accts.is_empty() { String::new() } else { format!(", DNS account \"{}\" credentials are read directly from 1Panel's database on the server without passing through this machine", accts.join("\", \"")) };
                    format!("{n_acme} certificate(s) migrated as ACME: ACME account re-registered in Otter with the same email{dns_text}, auto-renewed by server cron before expiry")
                } else {
                    let dns_text = if accts.is_empty() { String::new() } else { format!(",DNS 账号「{}」的密钥由服务器直接从 1Panel 的库读取,不经过本机", accts.join("」「")) };
                    format!("{n_acme} 张证书按 ACME 证书迁入:ACME 账号用同一邮箱在 Otter 重新注册{dns_text},到期前由服务器上的定时任务自动续期")
                };
                notes = notes.child(note(msg));
            }
            for (i, s) in p.sites.iter().enumerate() {
                if let web::migrate::CertPlan::Upload { why } = &s.renew {
                    if i < 6 {
                        let dom = s.spec.listeners.iter().flat_map(|l| l.domains.iter()).next().cloned().unwrap_or_else(|| s.spec.name.clone());
                        notes = notes.child(note(if is_en() {
                            format!("Certificate for {dom} migrated as uploaded (no auto-renewal): {why}")
                        } else {
                            format!("{dom} 的证书按上传证书迁入,不会自动续期:{why}")
                        }));
                    }
                }
            }
            body = self.web_body().child(table_flow(header, rows, true)).child(steps).child(notes);
            let busy = w.busy.is_some();
            let ok = div()
                .id("wmig-ok")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(34.0))
                .px(px(16.0))
                .rounded(px(t::RADIUS_MD))
                .text_size(px(t::TYPE_CONTROL))
                .font_weight(FontWeight::SEMIBOLD)
                .when(!busy, |d| d.bg(c::accent()).text_color(c::on_accent()).cursor_pointer().hover(|s| s.opacity(0.88)))
                .when(busy, |d| d.bg(c::field()).border_1().border_color(c::field_border()).text_color(c::ghost()).child(crate::ui::dot_spinner(("wmig-ok-spin", 0), c::muted())))
                .child(if busy { tr("准备中", "Preparing") } else { tr("开始迁入", "Start migration") })
                .on_click(cx.listener(|this, _, _, cx| this.web_migrate_go(cx)));
            foot_left = tr("点「开始迁入」后,进度和结果在这个窗口里显示", "Click \"Start migration\" to view progress and results in this window").into();
            foot_btns.push(close_btn(tr("取消", "Cancel")).into_any_element());
            foot_btns.push(ok.into_any_element());
        } else {
            sub = tr("只读扫描,不会改动 1Panel 的任何东西", "Read-only scan; nothing in 1Panel will be modified").into();
            body = self.web_body().child(center(IconName::Search, c::accent(), tr("正在读取 1Panel 的 OpenResty 配置…", "Reading 1Panel OpenResty configuration…").into(), tr("读取站点、证书和挂载,检查能不能完整迁入", "Reading sites, certificates, and mounts to check migration compatibility").into()));
            foot_btns.push(close_btn(tr("取消", "Cancel")).into_any_element());
        }
        let started = w.mig_started;
        let title = crate::ui::form_head(tr("从 1Panel 迁入", "Migrate from 1Panel"), SharedString::from(sub), cx.listener(move |this, _, _, cx| {
            if !started || this.web_ui().job.as_ref().is_some_and(|j| j.done.is_some()) {
                this.web_migrate_close(cx);
            }
        }));
        let foot = crate::ui::form_foot(Some((SharedString::from(foot_left), c::ghost())), foot_btns);
        Some(crate::ui::modal(
            "web-dlg-mig",
            DLG_W_MIGRATE,
            cx.listener(|this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" && !this.web_ui().mig_started {
                    this.web_migrate_close(cx);
                    cx.stop_propagation();
                }
            }),
            [title.into_any_element(), body.into_any_element(), foot.into_any_element()],
        ))
    }

    fn web_ask(&mut self, c: WebConfirm, cx: &mut Context<Self>) {
        self.web_mut().confirm = Some(c);
        cx.notify();
    }

    fn web_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(c) = self.web_mut().confirm.take() else { return };
        match c.act {
            Pending::Act(ConfAct::Uninstall) => self.web_ctl(tr("卸载 OpenResty", "Uninstall OpenResty"), "remove", cx),
            Pending::Act(ConfAct::Stop) => self.web_ctl(tr("停止 OpenResty", "Stop OpenResty"), "stop", cx),
            Pending::Act(ConfAct::RemoveCron) => self.web_run(tr("移除自动续期", "Remove auto-renewal"), web::cron_remove_script(), OpTag::Plain, cx),
            Pending::Act(ConfAct::FixPerms) => self.web_run(tr("修复权限", "Fix permissions"), web::fix_perms_script(), OpTag::Plain, cx),
            Pending::DeleteSite(file) => match web::site_delete_script(&file) {
                Ok(s) => self.web_run(tr("删除站点", "Delete site"), s, OpTag::Plain, cx),
                Err(e) => self.web_notice(e, cx),
            },
            Pending::DeleteCert(n) => match web::cert_delete_script(&n) {
                Ok(s) => self.web_run(tr("删除证书", "Delete certificate"), s, OpTag::Plain, cx),
                Err(e) => self.web_notice(e, cx),
            },
            Pending::Dismiss => {}
            Pending::Migrate(p) => match web::migrate::job_script(&p) {
                Ok(body) => {
                    crate::logs::push(crate::logs::Level::Info, "网站", format!("用户操作:从 1Panel 迁入 容器={} 站点={}", p.container, p.sites.iter().map(|s| s.spec.name.as_str()).collect::<Vec<_>>().join(",")));
                    self.web_with_helper(Then::Job { title: tr("从 1Panel 迁入", "Migrate from 1Panel"), body, cert: None }, cx);
                }
                Err(e) => self.web_notice(e, cx),
            },
            Pending::Adopt(t) => match web::adopt_script(&t) {
                Ok(s) => self.web_run(tr("接管 OpenResty", "Adopt OpenResty"), s, OpTag::Plain, cx),
                Err(e) => self.web_notice(e, cx),
            },
            Pending::DeleteAcme(id) => {
                let (all, certs) = self.web_state().map(|s| (s.acme.clone(), s.certs.clone())).unwrap_or_default();
                match web::acme_account_delete_script(&id, &all, &certs) {
                    Ok(s) => self.web_run(tr("删除证书账号", "Delete certificate account"), s, OpTag::Plain, cx),
                    Err(e) => self.web_notice(e, cx),
                }
            }
            Pending::DeleteDns(id) => {
                let all = self.web_state().map(|s| s.dns.clone()).unwrap_or_default();
                match web::dns_account_delete_script(&id, &all) {
                    Ok(s) => self.web_run(tr("删除 DNS 账号", "Delete DNS account"), s, OpTag::Plain, cx),
                    Err(e) => self.web_notice(e, cx),
                }
            }
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- 演示数据

    pub(super) fn web_demo(&mut self) {
        if self.dock.sys.web.demo_filled {
            return;
        }
        let w = &mut self.dock.sys.web;
        w.demo_filled = true;
        w.job_checked = true;
        let ds = |v: &[&str]| v.iter().map(|d| d.to_string()).collect::<Vec<String>>();
        let ls = |d: &[&str], port: u16, cert: Option<&str>, force: bool| web::Listener { domains: ds(d), port, cert: cert.map(str::to_string), force_https: force };
        let proxy = SiteSpec { name: "app.example.com".into(), kind: demo_proxy_kind(), listeners: vec![ls(&["app.example.com"], 80, None, true), ls(&["app.example.com"], 443, Some("app.example.com"), false), ls(&["app.example.com"], 8443, Some("app.example.com"), false)], ipv6: true, hsts: true, adv: Default::default() };
        let blog = SiteSpec { name: "blog".into(), kind: SiteKind::Static { spa: false, index: false }, listeners: vec![ls(&["blog.example.com", "www.example.com"], 80, None, true), ls(&["blog.example.com", "www.example.com"], 443, Some("example.com"), false)], ipv6: false, hsts: false, adv: Default::default() };
        let old = SiteSpec { name: "old".into(), kind: SiteKind::Redirect { to: "https://app.example.com".into(), code: 301 }, listeners: vec![ls(&["old.example.com"], 80, None, false)], ipv6: false, hsts: false, adv: Default::default() };
        let t = now_secs();
        let notafter = |days: i64| {
            let s = t + days * 86400;
            chrono::DateTime::from_timestamp(s, 0).map(|d| d.format("%b %e %H:%M:%S %Y GMT").to_string()).unwrap_or_default()
        };
        let demo_dns_name = tr("主域名", "Primary domain");
        let demo_renew_log = tr("2026-11-24 03:17:02 example.com 续期成功\n2026-11-24 03:17:09 已重载 OpenResty", "2026-11-24 03:17:02 example.com renewed\n2026-11-24 03:17:09 OpenResty reloaded");
        let out = format!(
            "@@DOCKER\nok\n@@LAYOUT\n{{\"layout\":1}}\n@@PORTS\n@@PANEL\n@@CONTAINER\nrunning openresty/openresty:alpine\n@@VERSION\nnginx version: openresty/1.27.1.1\n@@SITES\n@@F app.example.com.conf\n{}@@F blog.conf\n{}@@F old.conf.off\n{}@@F legacy.conf\nserver {{ listen 8081; location / {{ return 200 'ok'; }} }}\n@@CERTS\n@@C app.example.com\n{{\"source\":\"acme\",\"main\":\"app.example.com\",\"acct\":\"letsencrypt-me\",\"auto\":true}}\n@@X\nnotAfter={}\nissuer=C = US, O = Let's Encrypt, CN = R11\nsubject=CN = app.example.com\nX509v3 Subject Alternative Name: \n    DNS:app.example.com\n@@C example.com\n{{\"source\":\"acme\",\"main\":\"example.com\",\"acct\":\"letsencrypt-me\",\"method\":\"dns\",\"dns\":\"cloudflare-main\",\"auto\":true}}\n@@X\nnotAfter={}\nissuer=C = US, O = Let's Encrypt, CN = R11\nsubject=CN = example.com\nX509v3 Subject Alternative Name: \n    DNS:example.com, DNS:*.example.com\n@@C internal\n{{\"source\":\"self\"}}\n@@X\nnotAfter={}\nissuer=CN = internal.lan\nsubject=CN = internal.lan\n@@ACME\n[{{\"id\":\"letsencrypt-me\",\"ca\":\"letsencrypt\",\"email\":\"me@example.com\"}}]\n@@DNS\n[{{\"id\":\"cloudflare-main\",\"name\":\"{}\",\"provider\":\"cloudflare\"}}]\n@@CRON\n17 3 * * * root /opt/otter/websites/bin/renew.sh\n@@RENEW\n{}\n@@HEALTH\n@@END\n",
            web::render_site(&proxy, &web::Target::own()),
            web::render_site(&blog, &web::Target::own()),
            web::render_site(&old, &web::Target::own()),
            notafter(61),
            notafter(12),
            notafter(300),
            demo_dns_name,
            demo_renew_log
        );
        w.st = Some(Ok(web::parse_state(&out)));
        // 调试:OTTER_WEB=install|certs|settings|site|issue|job|log
        let mode = std::env::var("OTTER_WEB").unwrap_or_default();
        match mode.as_str() {
            "install" => {
                let st = web::WebState { docker: "ok".into(), ..Default::default() };
                w.st = Some(Ok(st));
            }
            "ext" => {
                let ex = |p: &str, d: i64| web::ExtCert { path: p.into(), domains: vec![], issuer: "Let's Encrypt".into(), not_after: Some(now_secs() + d * 86400) };
                let site = |n: &str, k: &str, t: &str, cert: Option<&str>| web::ExtSite { names: vec![n.into()], listen: if cert.is_some() { vec!["443 ssl".into()] } else { vec!["80".into()] }, cert: cert.map(Into::into), target: t.into(), kind: k.into() };
                let x = web::ExtNginx { name: "fp-openresty-8703d5-openresty-1".into(), image: "openresty/openresty:1.27.1.1-alpine".into(), adopt: Ok(web::Target { container: "fp-openresty-8703d5-openresty-1".into(), bin: "openresty".into(), conf: "/opt/fleet-agent/openresty/conf.d".into(), certs: Some(("/opt/fleet-agent/acme/certs".into(), "/etc/openresty/certs".into())), acme: Some(("/opt/fleet-agent/acme/webroot".into(), "/var/www/acme".into())), sites: Some(("/opt/fleet-agent/openresty/www".into(), "/var/www/sites".into())), adopted: true, ports: (80, 443) }), sites: vec![site("blog.example.com", tr("静态站点", "Static site"), "/var/www/blog", Some("/c/blog.pem")), site("api.example.com", tr("反向代理", "Reverse proxy"), "http://127.0.0.1:8080", Some("/c/api.pem")), site("_", tr("其他", "Other"), "", None)], certs: vec![ex("/c/blog.pem", 70), ex("/c/api.pem", 9)], ports: vec![(80, 80), (443, 443)], host_net: false, ports_known: true };
                w.st = Some(Ok(web::WebState { docker: "ok".into(), ext: vec![x], ..Default::default() }));
            }
            "panel" => w.st = Some(Ok(web::WebState { docker: "ok".into(), panel: Some("1panel".into()), ..Default::default() })),
            "certs" => w.tab = 1,
            "settings" => w.tab = 2,
            "perf" => w.tab = 3,
            "job" => {
                w.job = Some(JobView {
                    title: tr("安装 OpenResty", "Install OpenResty").into(),
                    offset: 0,
                    log: tr(
                        "==> 初始化数据目录 /opt/otter\n==> 写入配置\n==> 拉取镜像 openresty/openresty:alpine\nalpine: Pulling from openresty/openresty\n5d3e392a13a0: Pull complete\nc0a1e1f4b3d2: Downloading [=====>      ] 4.2MB/12MB\n",
                        "==> Initialize data directory /opt/otter\n==> Write configuration\n==> Pull image openresty/openresty:alpine\nalpine: Pulling from openresty/openresty\n5d3e392a13a0: Pull complete\nc0a1e1f4b3d2: Downloading [=====>      ] 4.2MB/12MB\n",
                    ).into(),
                    last: Instant::now(),
                    started: Instant::now(),
                    done: None,
                    cert: None,
                })
            }
            _ => {}
        }
    }

    pub(super) fn web_demo_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match std::env::var("OTTER_WEB").unwrap_or_default().as_str() {
            "site" if self.web_ui().dlg.is_none() => self.web_open_site(None, window, cx),
            "log" if self.web_ui().dlg.is_none() => self.web_open_logs(Some("blog.example.com".into()), false, cx),
            "siteadv" if self.web_ui().dlg.is_none() => {
                self.web_open_site(None, window, cx);
                self.web_mut().s_adv = true;
            }
            m if m.starts_with("drawer") && self.web_ui().dlg.is_none() => {
                let entry = self.web_state().and_then(|st| st.sites.iter().find(|e| e.spec.is_some()).cloned());
                if let Some(e) = entry {
                    self.web_open_drawer(&e, window, cx);
                    let menu = match m.strip_prefix("drawer:").unwrap_or("").split(':').next().unwrap_or("") {
                        "proxy" => Some(sitedrawer::Menu::Proxy),
                        "balance" => Some(sitedrawer::Menu::Balance),
                        "https" => Some(sitedrawer::Menu::Https),
                        "adv" => Some(sitedrawer::Menu::Advanced),
                        "limits" => Some(sitedrawer::Menu::Limits),
                        "content" => Some(sitedrawer::Menu::Content),
                        _ => None,
                    };
                    if let (Some(menu), Some(sd)) = (menu, self.web_mut().sd.as_deref_mut()) {
                        sd.set_menu(menu);
                    }
                    if m.ends_with(":edit") {
                        let kind = match menu {
                            Some(sitedrawer::Menu::Proxy) => Some(sitedrawer::EdKind::Loc),
                            Some(sitedrawer::Menu::Balance) => Some(sitedrawer::EdKind::Up),
                            Some(sitedrawer::Menu::Domains) | None => Some(sitedrawer::EdKind::Listener),
                            _ => None,
                        };
                        if let Some(k) = kind {
                            self.web_sd_edit(k, Some(0), window, cx);
                        }
                    }
                }
            }
            "install" => {
                if !self.dock.api.is_open() {
                    self.api_open("openresty", window, cx);
                }
            }
            "issue" if self.web_ui().dlg.is_none() => self.web_open_issue(window, cx),
            "dns" if self.web_ui().dlg.is_none() => self.web_open_dns(window, cx),
            "upload" if self.web_ui().dlg.is_none() => self.web_open_upload(window, cx),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- 页头

    /// 页头右侧:引擎控制按钮,所有页签都显示
    pub(crate) fn web_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if !self.web_installed() {
            return Vec::new();
        }
        match &self.web_ui().st {
            Some(Ok(st)) => {
                let st = st.clone();
                self.web_ctl_buttons(&st, cx)
            }
            _ => Vec::new(),
        }
    }

    /// 页签行右侧:当前页签的主要操作(新建站点、证书操作)
    fn web_tab_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v: Vec<AnyElement> = Vec::new();
        match self.web_ui().tab {
            0 => {
                let nid = self.sel;
                v.push(
                    button("web-tun-r", IconName::ArrowRightLeft, tr("本地联调 (-R)", "Local dev (-R)"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.tunnel_open_remote_preset(nid, tr("本地联调 Webhook", "Local dev Webhook").into(), 3000, 18080, window, cx);
                        }))
                        .into_any_element(),
                );
                v.push(button("web-site-add", IconName::Plus, tr("新建站点", "New site")).on_click(cx.listener(|this, _, window, cx| this.web_open_site(None, window, cx))).into_any_element());
            }
            1 => {
                v.push(button("web-acct-dns", IconName::Cloud, tr("DNS 账号", "DNS accounts")).on_click(cx.listener(|this, _, _, cx| this.web_open_accounts(true, cx))).into_any_element());
                v.push(button("web-acct-acme", IconName::Mail, tr("证书账号", "Cert accounts")).on_click(cx.listener(|this, _, _, cx| this.web_open_accounts(false, cx))).into_any_element());
                v.push(button("web-cert-up", IconName::Upload, tr("上传", "Upload")).on_click(cx.listener(|this, _, window, cx| this.web_open_upload(window, cx))).into_any_element());
                v.push(button("web-cert-issue", IconName::ShieldCheck, tr("申请证书", "Issue cert")).on_click(cx.listener(|this, _, window, cx| this.web_open_issue(window, cx))).into_any_element());
            }
            _ => {}
        }
        v
    }

    /// 站点 / 证书 / 设置页签:版式和数据库页的页签一致,挂在页头下面
    pub(crate) fn web_tabs(&self, cx: &mut Context<Self>) -> Div {
        let tabs = [tr("站点", "Sites"), tr("证书", "Certificates"), tr("设置", "Settings"), tr("性能调整", "Performance")].into_iter().enumerate().map(|(i, name)| {
            crate::ui::page_tab(("web-tab", i), name, None, self.web_ui().tab == i as u8).on_click(cx.listener(move |this, _, window, cx| {
                this.web_mut().tab = i as u8;
                if i == 3 && this.web_ui().perf.is_empty() {
                    this.web_perf_init(window, cx);
                }
                cx.notify();
            }))
        });
        let mut row = crate::ui::page_tabs_row(tabs.collect::<Vec<_>>());
        if self.web_installed() {
            row = row.child(div().flex_1()).child(div().flex().flex_row().items_center().gap(px(8.0)).children(self.web_tab_actions(cx)));
        }
        row
    }

    /// 页头副标题:版本、运行状态(带颜色)、镜像;没装或还没读到时返回 None,用普通说明文字
    pub(crate) fn web_header_info(&self) -> Option<Div> {
        let Some(Ok(st)) = &self.web_ui().st else { return None };
        if !st.installed() {
            return None;
        }
        let (state, color) = match st.container.as_ref().map(|c| c.0.as_str()) {
            Some("running") => (tr("运行中", "Running"), c::online()),
            Some("exited") | Some("created") => (tr("已停止", "Stopped"), c::warn()),
            Some(_) => (tr("异常", "Error"), c::danger()),
            None => (tr("未安装", "Not installed"), c::ghost()),
        };
        let image = st.container.as_ref().map(|c| c.1.clone()).unwrap_or_default();
        let dot = || div().text_color(c::ghost()).child("·");
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .text_size(px(t::TYPE_CONTROL))
                .text_color(c::muted())
                .child(SharedString::from(format!("OpenResty {}", st.version)))
                .child(dot())
                .child(div().flex().flex_row().items_center().gap(px(5.0)).text_color(color).child(div().size(px(6.0)).rounded_full().bg(color)).child(state))
                .child(dot())
                .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).child(SharedString::from(image))),
        )
    }

    pub(crate) fn web_subtitle(&self) -> String {
        // 装好后显示版本和运行状态;没装或还没读到时显示页面说明
        if let Some(Ok(st)) = &self.web_ui().st {
            if st.installed() {
                let state = match st.container.as_ref().map(|c| c.0.as_str()) {
                    Some("running") => tr("运行中", "Running"),
                    Some("exited") | Some("created") => tr("已停止", "Stopped"),
                    Some(_) => tr("异常", "Error"),
                    None => tr("未安装", "Not installed"),
                };
                let image = st.container.as_ref().map(|c| c.1.clone()).unwrap_or_default();
                return format!("OpenResty {} · {} · {}", st.version, state, image);
            }
        }
        if is_en() {
            format!("OpenResty sites, certificates, and auto-renewal on {}", self.node().name)
        } else {
            format!("{} 上的 OpenResty 站点、证书和自动续期", self.node().name)
        }
    }

    // ---------------------------------------------------------------- 页面

    pub(crate) fn web_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let st = match &self.web_ui().st {
            None => return crate::ui::loading(tr("正在读取网站信息…", "Loading website info…")).into_any_element(),
            Some(Err(e)) => {
                return div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(empty_state(IconName::TriangleAlert, tr("读取不了网站信息", "Failed to load website info"), tr("要 root 权限(免密 sudo,或在节点里保存密码)。处理后点「重试」", "Requires root privileges (passwordless sudo or saved password on the node). Click \"Retry\" once resolved")))
                    .child(div().px(px(24.0)).pb(px(16.0)).flex().justify_center().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(SharedString::from(e.clone())))
                    .child(div().pb(px(60.0)).flex().justify_center().child(button("web-retry", IconName::RefreshCw, tr("重试", "Retry")).on_click(cx.listener(|this, _, _, cx| {
                        this.web_refresh();
                        cx.notify();
                    }))))
                    .into_any_element();
            }
            Some(Ok(s)) => s.clone(),
        };
        let mut col = div().flex_grow(1.0).flex_shrink_0().pb(px(14.0)).flex().flex_col().gap(px(14.0));
        if let Some(j) = self.web_job_panel(cx).filter(|_| !(self.web_ui().mig_open && self.web_ui().mig_started)) {
            col = col.child(j);
        }
        if !st.installed() {
            if st.ext_blocks() {
                return col.child(self.web_external(&st, cx)).into_any_element();
            }
            return col.child(self.web_install_card(&st, cx)).into_any_element();
        }
        if st.target.adopted {
            // 接管的 OpenResty 只出一条提示:标题说是谁的,灰字说限制和配置目录;细节(迁入怎么做、失败回滚)在迁入窗口里讲
            let mut missing = Vec::new();
            if st.target.certs.is_none() {
                missing.push(tr("证书目录", "certificates directory"));
            }
            if st.target.acme.is_none() {
                missing.push(tr("HTTP 验证目录", "HTTP verification directory"));
            }
            if st.target.sites.is_none() {
                missing.push(tr("静态站点目录", "static sites directory"));
            }
            if st.panel.is_some() {
                let name = st.target.container.clone();
                let busy = self.web_ui().busy.is_some();
                let sub = if is_en() {
                    format!("Only raw site configs can be edited here; manage certificates and renewals in 1Panel. Config dir {}, changes here may be overwritten when 1Panel rewrites it", st.target.conf)
                } else {
                    format!("只能改站点配置原文,证书和续期在 1Panel 里操作。配置目录 {},1Panel 重写它时会覆盖这里的改动", st.target.conf)
                };
                col = col.child(
                    self.web_callout(IconName::Link, c::accent(), tr("这台服务器的网站由 1Panel 管理", "Websites on this server are managed by 1Panel"), &sub)
                        .child(super::syspages::tip(button("web-migrate", IconName::Download, tr("迁入 Otter 管理", "Migrate to Otter")), tr("复制站点和证书到 Otter 的 OpenResty,停掉 1Panel 的容器(文件保留),失败自动回滚", "Copy sites and certificates to Otter's OpenResty, stop the 1Panel container (files preserved), auto-rollback on failure")).when(busy, |d| d.opacity(0.5)).on_click(cx.listener(move |this, _, _, cx| this.web_migrate_start(name.clone(), cx)))),
                );
            } else {
                let mut sub = if is_en() {
                    format!("Site configs are edited directly in {}; changes may be overwritten if the original tool rewrites this directory", st.target.conf)
                } else {
                    format!("站点配置直接改 {};原来的程序重写这个目录时会覆盖这里的改动", st.target.conf)
                };
                if !missing.is_empty() {
                    if is_en() {
                        sub.push_str(&format!(". {} not mounted, related features are unavailable", missing.join(", ")));
                    } else {
                        sub.push_str(&format!("。没有挂载{},对应功能不可用", missing.join("、")));
                    }
                }
                let title = if is_en() { format!("Managing existing {}", st.target.container) } else { format!("正在管理已有的 {}", st.target.container) };
                col = col.child(self.web_callout(IconName::Link, c::accent(), &title, &sub));
            }
        }
        if st.too_new() {
            col = col.child(self.web_banner(IconName::Lock, c::warn(), tr("服务器上的数据目录比这个版本的 Otter 新,为避免破坏数据,网站管理暂时只读。请升级 Otter。", "The server data directory is newer than this version of Otter. Website management is read-only to prevent data loss. Please upgrade Otter.")));
        }
        if !st.running() {
            col = col.child(self.web_banner(IconName::TriangleAlert, c::danger(), tr("OpenResty 没有在运行,站点暂时访问不了。到「设置」里启动它。", "OpenResty is not running; sites are currently unreachable. Start it in Settings.")));
        }
        for h in &st.health {
            let msg = if is_en() { format!("{h}; fix permissions with one click in Settings") } else { format!("{h};到「设置」里一键修复权限") };
            col = col.child(self.web_banner(IconName::ShieldAlert, c::warn(), &msg));
        }
        match self.web_ui().tab {
            0 => col.child(self.web_sites(&st, cx)),
            1 => col.child(self.web_certs(&st, cx)),
            3 => col.child(self.web_perf(&st, cx)),
            _ => col.child(self.web_settings(&st, cx)),
        }
        .into_any_element()
    }

    fn web_banner(&self, ic: IconName, color: Rgba, text: &str) -> Div {
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(9.0))
            .rounded(px(t::RADIUS_LG))
            .border_1()
            .border_color(color.opacity(0.3))
            .bg(color.opacity(0.08))
            .child(icon(ic, 14.0, color))
            .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(text.to_string())))
    }

    /// 两行提示:标题一行 + 灰色说明一行,颜色只在图标上;右侧可以再 `.child(按钮)`
    fn web_callout(&self, ic: IconName, color: Rgba, title: &str, sub: &str) -> Div {
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(t::RADIUS_LG))
            .border_1()
            .border_color(c::dialog_border())
            .child(icon(ic, 16.0, color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(SharedString::from(title.to_string())))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(sub.to_string()))),
            )
    }

    // ---- 已有的 nginx/OpenResty(只读) ----

    fn web_external(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        let now = now_secs();
        let mut out = div().flex_shrink_0().flex().flex_col().gap(px(16.0));
        out = out.child(self.web_banner(IconName::Lock, c::accent(), tr("这台服务器上已经有网站服务占用着 80/443,Otter 不会再装第二个 OpenResty。能接管的点「接管它」后用 Otter 管理;不能接管的只读查看。", "Another web service is already using ports 80/443 on this server, so Otter will not install a second OpenResty. Click \"Adopt\" to manage compatible ones, or view others read-only.")));
        for (xi, x) in st.ext.iter().enumerate() {
            let busy = self.web_ui().busy.is_some();
            let port_desc = if x.host_net {
                tr("host 网络", "Host network").to_string()
            } else if !x.ports_known {
                String::new()
            } else if x.ports.is_empty() {
                tr("没有发布端口", "No published ports").to_string()
            } else {
                let sep = if is_en() { ", " } else { "、" };
                let list = x.ports.iter().map(|(h, c)| if h == c { h.to_string() } else { format!("{h}→{c}") }).collect::<Vec<_>>().join(sep);
                if is_en() { format!("Host ports {list}") } else { format!("宿主机端口 {list}") }
            };
            let mut head_row = div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(icon(IconName::Server, 16.0, c::muted()))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(x.name.clone())))
                .child(div().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(x.image.clone())))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(port_desc)))
                .children((x.ports_known && !x.occupies()).then(|| div().px(px(8.0)).py(px(2.0)).rounded(px(t::RADIUS_SM)).bg(c::field()).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("不占 80/443", "Not using 80/443"))))
                .child(div().flex_1().min_w_0());
            let mut note: Option<(IconName, Rgba, String)> = None;
            if st.panel.as_deref() == Some("1panel") && x.image.to_lowercase().contains("openresty") {
                let name = x.name.clone();
                head_row = head_row.child(button("web-migrate-ext", IconName::Download, tr("从 1Panel 迁入", "Migrate from 1Panel")).when(busy, |d| d.opacity(0.5)).on_click(cx.listener(move |this, _, _, cx| this.web_migrate_start(name.clone(), cx))));
            }
            match &x.adopt {
                Ok(t) => {
                    let mut t = t.clone();
                    if st.panel.is_some() {
                        // 面板环境:只管站点配置,证书和 HTTP 验证目录不碰
                        t.certs = None;
                        t.acme = None;
                    }
                    let mut notes: Vec<String> = vec![if is_en() { format!("Site configs written to {}", t.conf) } else { format!("站点配置写进 {}", t.conf) }];
                    notes.push(match &t.certs {
                        Some((h, _)) => if is_en() { format!("Certificates dir {h}") } else { format!("证书目录 {h}") },
                        None => tr("没有证书目录挂载:不能管证书、配不了 HTTPS", "No certificates mount: cannot manage certificates or HTTPS").into(),
                    });
                    notes.push(match &t.acme {
                        Some((h, _)) => if is_en() { format!("HTTP verification dir {h}") } else { format!("HTTP 验证目录 {h}") },
                        None => tr("没有验证目录挂载:申请证书只能用 DNS 验证", "No ACME webroot mount: DNS verification only").into(),
                    });
                    notes.push(match &t.sites {
                        Some((h, _)) => if is_en() { format!("Static sites root {h}") } else { format!("静态站点根目录 {h}") },
                        None => tr("没有静态站点目录挂载:建不了静态站点", "No static sites mount: cannot create static sites").into(),
                    });
                    let name = t.container.clone();
                    let points: Vec<(IconName, Rgba, String)> = notes
                        .into_iter()
                        .map(|n| (IconName::Folder, c::muted(), n))
                        .chain([
                            (IconName::TriangleAlert, c::warn(), tr("原来创建它的面板如果会重写 conf.d,可能覆盖 Otter 的改动", "If the original panel rewrites conf.d, it may overwrite Otter's changes").to_string()),
                            (IconName::Check, c::online(), tr("容器不会被重建或重启,随时可以取消接管", "The container will not be recreated or restarted; you can un-adopt anytime").to_string()),
                        ])
                        .collect();
                    head_row = head_row.child(button("web-adopt", IconName::Link, tr("接管它", "Adopt")).when(busy, |d| d.opacity(0.5)).on_click(cx.listener(move |this, _, _, cx| {
                        this.web_ask(WebConfirm { title: tr("接管 OpenResty", "Adopt OpenResty"), name: name.clone(), detail: tr("已有的 nginx/OpenResty 容器", "Existing nginx/OpenResty container").into(), points: points.clone(), label: tr("接管", "Adopt"), danger: false, act: Pending::Adopt(t.clone()) }, cx);
                    })));
                }
                Err(why) => {
                    head_row = head_row.child(div().px(px(8.0)).py(px(2.0)).rounded(px(t::RADIUS_SM)).bg(c::warn().opacity(0.12)).text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(tr("只读", "Read-only")));
                    note = Some((IconName::Info, c::muted(), if is_en() { format!("Cannot adopt: {why}") } else { format!("不能接管:{why}") }));
                }
            }
            let mut sec = div().flex_shrink_0().flex().flex_col().gap(px(8.0)).child(head_row);
            if let Some((ic, color, text)) = note {
                sec = sec.child(div().flex().flex_row().items_start().gap(px(6.0)).child(div().pt(px(2.0)).child(icon(ic, 12.0, color))).child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(text))));
            }
            let header = div().child(head(tr("域名", "Domain")).w(px(COL_SITE_DOMAIN))).child(head(tr("类型", "Type")).w(px(COL_SITE_KIND))).child(head(tr("监听 / 证书", "Listen / Cert")).flex_1().min_w_0());
            let mut rows = Vec::new();
            for (i, sv) in x.sites.iter().enumerate() {
                let names = if sv.names.is_empty() { tr("(未写 server_name)", "(no server_name)").to_string() } else { sv.names.join(" ") };
                let cert = sv.cert.as_ref().and_then(|p| x.certs.iter().find(|c| &c.path == p));
                let (cert_text, cert_color) = match (&sv.cert, cert) {
                    (None, _) => (listen_summary(&sv.listen), c::muted()),
                    (Some(_), Some(ce)) => match ce.not_after.map(|t| (t - now).div_euclid(86400)) {
                        Some(d) => (format!("{} · {}", listen_summary(&sv.listen), fmt_days(d)), days_color(d)),
                        None => (listen_summary(&sv.listen), c::muted()),
                    },
                    (Some(_), None) => (if is_en() { format!("{} · Unreadable cert", listen_summary(&sv.listen)) } else { format!("{} · 证书读取不了", listen_summary(&sv.listen)) }, c::warn()),
                };
                rows.push(
                    row(("wx-row", xi * 1000 + i))
                        .child(div().w(px(COL_SITE_DOMAIN)).flex_shrink_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(SharedString::from(names)))
                        .child(div().w(px(COL_SITE_KIND)).flex_shrink_0().flex().flex_col().child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(sv.kind.clone()))).child(div().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(sv.target.clone()))))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(cert_color).child(SharedString::from(cert_text))),
                );
            }
            sec = sec.child(if rows.is_empty() { empty_state(IconName::Globe, tr("没有读到站点", "No sites found"), tr("它的配置里没有 server 块", "No server blocks found in its configuration")).into_any_element() } else { table_flow(header, rows, true).into_any_element() });
            out = out.child(sec);
        }
        out.into_any_element()
    }

    fn web_install_card(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        if let Some(e) = self.api_job_empty(IconName::Globe, |id| id == "openresty", cx) {
            return e;
        }
        let blocker = st.install_blocker();
        let busy = self.web_ui().busy.is_some() || self.web_ui().job.is_some();
        let (desc, warn) = match (&blocker, st.panel.is_some()) {
            (Some(b), _) => (b.clone(), true),
            (None, true) => (tr("这台服务器上的网站由面板管理,Otter 只读不改,避免和面板互相覆盖配置", "Websites on this server are managed by a panel; Otter stays read-only to avoid overwriting its config").to_string(), false),
            (None, false) => (tr("用 Docker 运行 OpenResty,站点直接监听 80/443;配置和证书放在 /opt/otter/websites/,证书续期交给服务器自己的 cron", "Runs OpenResty in Docker listening on ports 80/443; configs and certificates are stored in /opt/otter/websites/, renewed by server cron").to_string(), false),
        };
        let mut e = empty(IconName::Globe, tr("这台服务器还没有网站服务", "No web server on this server")).desc(desc);
        if warn {
            e = e.warn();
        }
        if blocker.is_none() {
            e = e.action(
                button("web-install", IconName::Plus, tr("安装 OpenResty", "Install OpenResty")).when(busy, |d| d.opacity(0.5)).on_click(cx.listener(move |this, _, window, cx| {
                    if !busy {
                        this.api_open("openresty", window, cx);
                    }
                })),
            );
        }
        div().flex_1().flex().flex_col().child(e).into_any_element()
    }

    // ---- 后台任务面板 ----

    pub(super) fn web_job_output(&self) -> Option<(String, String, Vec<String>)> {
        let j = self.web_ui().job.as_ref()?;
        let status = match j.done {
            None => j.log.lines().rev().find(|l| l.starts_with("==>")).map_or_else(|| tr("正在启动…", "Starting…").into(), |l| l.trim_start_matches("==>").trim().to_string()),
            Some(0) => tr("已完成", "Completed").into(),
            Some(-1) => tr("任务被中断(服务器重启或被结束)", "Task interrupted (server restarted or killed)").into(),
            Some(c) => {
                let extra = web::explain(&j.log).map(|e| format!(": {e}")).unwrap_or_default();
                if is_en() { format!("Failed (exit code {c}){extra}") } else { format!("失败(退出码 {c}){extra}") }
            }
        };
        let sub = if is_en() { format!("{status} · Keeping last {JOB_KEEP} lines") } else { format!("{status} · 保留最近 {JOB_KEEP} 行") };
        Some((j.title.to_string(), sub, j.log.lines().map(String::from).collect()))
    }

    fn web_job_panel(&self, cx: &mut Context<Self>) -> Option<Div> {
        let j = self.web_ui().job.as_ref()?;
        let running = j.done.is_none();
        let (ic, color) = match j.done {
            None => (IconName::Clock, c::accent()),
            Some(0) => (IconName::Check, c::online()),
            Some(_) => (IconName::TriangleAlert, c::danger()),
        };
        let step = j.log.lines().rev().find(|l| l.starts_with("==>")).map(|l| l.trim_start_matches("==>").trim().to_string());
        let status = match j.done {
            None => step.clone().unwrap_or_else(|| tr("正在启动…", "Starting…").into()),
            Some(0) => tr("已完成", "Completed").into(),
            Some(-1) => tr("任务被中断(服务器重启或被结束)", "Task interrupted (server restarted or killed)").into(),
            Some(c) => {
                let extra = web::explain(&j.log).map(|e| format!(": {e}")).unwrap_or_default();
                if is_en() { format!("Failed (exit code {c}){extra}") } else { format!("失败(退出码 {c}){extra}") }
            }
        };
        let mut right = div().flex().flex_row().gap(px(6.0));
        right = right.child(crate::node_form::ctl_btn("web-job-view", None, tr("查看日志", "View logs"), 28.0).on_click(cx.listener(|this, _, _, cx| {
            this.output_open(super::logpane::Output::Web, cx);
        })));
        if running {
            right = right.child(crate::node_form::ctl_btn("web-job-cancel", None, tr("取消", "Cancel"), 28.0).on_click(cx.listener(|this, _, _, cx| {
                this.web_run(tr("取消任务", "Cancel task"), web::job_cancel_script(), OpTag::Plain, cx);
            })));
        } else {
            right = right.child(crate::node_form::ctl_btn("web-job-close", None, tr("关闭", "Close"), 28.0).on_click(cx.listener(|this, _, _, cx| this.web_job_close(cx))));
        }
        let hint = match (j.done, &j.cert) {
            (Some(0), Some(n)) => if is_en() {
                format!("Certificate \"{n}\" issued. Edit a site in Sites and select it to enable HTTPS")
            } else {
                format!("证书「{n}」已签发,到「站点」里编辑站点并选择它即可启用 HTTPS")
            },
            (None, _) => if is_en() {
                format!("Elapsed {}s; task runs independently on the server and won't stop if Otter is closed", j.started.elapsed().as_secs())
            } else {
                format!("已运行 {} 秒;任务在服务器上独立运行,关掉 Otter 也不会中断", j.started.elapsed().as_secs())
            },
            _ => String::new(),
        };
        Some(
            div()
                .flex_shrink_0()
                .rounded(px(t::RADIUS_XL))
                .border_1()
                .border_color(color.opacity(0.35))
                .p(px(14.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(if running { crate::ui::dot_spinner(("web-job-spin", 0), color).into_any_element() } else { icon(ic, 15.0, color).into_any_element() })
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(j.title.clone())))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(if j.done.is_some_and(|c| c != 0) { c::danger() } else { c::muted() }).child(SharedString::from(status)))
                        .child(right),
                )
                .when(!hint.is_empty(), |d| d.child(small(hint, c::ghost()))),
        )
    }

    // ---- 站点 ----

    fn web_sites(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        if st.sites.is_empty() {
            return empty_state(IconName::Globe, tr("还没有站点", "No sites yet"), tr("点右上角「新建站点」,添加反向代理、静态站点或跳转", "Click \"New site\" in the top right to add a reverse proxy, static site, or redirect")).into_any_element();
        }
        let now = now_secs();
        let narrow = self.dock.view_w < 980.0;
        let mut header = div().child(head(tr("域名", "Domain")).w(px(COL_SITE_DOMAIN))).child(head(tr("类型", "Type")).w(px(COL_SITE_KIND)));
        if !narrow {
            header = header.child(head("HTTPS").flex_1().min_w_0());
        }
        header = header.child(div().w(px(COL_SITE_ACT)));
        let busy = self.web_ui().busy.is_some();
        let mut rows = Vec::new();
        for (i, s) in st.sites.iter().enumerate() {
            let (kind_text, target) = match &s.spec {
                Some(sp) => match &sp.kind {
                    SiteKind::Proxy { locations, .. } => (sp.kind.label().to_string(), proxy_summary(locations)),
                    SiteKind::Static { spa, index } => (
                        match (spa, index) {
                            (true, _) => format!("{} · SPA", sp.kind.label()),
                            (false, true) => format!("{} · {}", sp.kind.label(), tr("目录列表", "Directory listing")),
                            _ => sp.kind.label().to_string(),
                        },
                        format!("/opt/otter/websites/sites/{}", sp.name),
                    ),
                    SiteKind::Redirect { to, code } => (format!("{}({code})", sp.kind.label()), to.clone()),
                },
                None => (tr("外部配置", "External config").to_string(), s.file.clone()),
            };
            let (https, https_color) = match s.spec.as_ref().filter(|sp| !sp.certs().is_empty()) {
                None => (tr("仅 HTTP", "HTTP only").to_string(), c::ghost()),
                Some(sp) => {
                    let mut missing: Option<&str> = None;
                    let mut uncovered = false;
                    let mut min_days: Option<i64> = None;
                    for l in sp.listeners.iter().filter(|l| l.ssl()) {
                        let name = l.cert.as_deref().unwrap_or_default();
                        match st.certs.iter().find(|c| c.name == name) {
                            None => missing = missing.or(Some(name)),
                            Some(ce) => {
                                uncovered |= l.domains.iter().any(|d| !ce.covers(d));
                                if let Some(d) = ce.days_left(now) {
                                    min_days = Some(min_days.map_or(d, |m| m.min(d)));
                                }
                            }
                        }
                    }
                    let certs = sp.certs();
                    let label = if certs.len() == 1 {
                        crate::srvdata::display_name(certs[0])
                    } else if is_en() {
                        format!("{} certs", certs.len())
                    } else {
                        format!("{} 张证书", certs.len())
                    };
                    match (missing, min_days) {
                        (Some(m), _) => (if is_en() { format!("Certificate \"{}\" not found", crate::srvdata::display_name(m)) } else { format!("证书「{}」不存在", crate::srvdata::display_name(m)) }, c::danger()),
                        (None, Some(d)) if uncovered => (if is_en() { format!("Cert doesn't cover all domains · {}", fmt_days(d)) } else { format!("证书不覆盖全部域名 · {}", fmt_days(d)) }, c::warn()),
                        (None, Some(d)) => (format!("{label} · {}", fmt_days(d)), days_color(d)),
                        (None, None) => (label, c::muted()),
                    }
                }
            };
            let all_domains = s.spec.as_ref().map(SiteSpec::domains).unwrap_or_default();
            let domains = match &s.spec {
                Some(_) if all_domains.len() > 1 => if is_en() { format!("{} (+{})", all_domains[0], all_domains.len() - 1) } else { format!("{} 等 {} 个", all_domains[0], all_domains.len()) },
                _ => s.title(),
            };
            // 不是只有默认 HTTP/HTTPS 端口时,在域名下面列出监听端口
            let tp = st.target.ports;
            let ports: Option<String> = s.spec.as_ref().filter(|sp| sp.listeners.iter().any(|l| l.port != tp.0 && l.port != tp.1)).map(|sp| {
                let mut v: Vec<u16> = sp.listeners.iter().map(|l| l.port).collect();
                v.sort_unstable();
                v.dedup();
                v.iter().map(u16::to_string).collect::<Vec<_>>().join(" · ")
            });
            // 状态小标签:默认站点、强制跳 HTTPS、HTTP/3、已限流
            let mut tags: Vec<&'static str> = Vec::new();
            if let Some(sp) = &s.spec {
                if sp.adv.default_server {
                    tags.push(tr("默认站点", "Default site"));
                }
                if sp.listeners.iter().any(|l| l.force_https) {
                    tags.push(tr("强制 HTTPS", "Force HTTPS"));
                }
                if sp.adv.http3 {
                    tags.push("HTTP/3");
                }
                if sp.adv.limits.active() {
                    tags.push(tr("已限流", "Rate limited"));
                }
            }
            // 操作按钮区的点击不要冒泡到整行(整行点击 = 打开抽屉)
            let mut act = div().id(("ws-act", i)).w(px(COL_SITE_ACT)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0)).on_click(|_, _, cx| cx.stop_propagation());
            let file = s.file.clone();
            let enabled = s.enabled;
            act = act.child(tip(icon_btn(("ws-pw", i), IconName::Power, if enabled { c::online() } else { c::ghost() }), if enabled { tr("停用", "Disable") } else { tr("启用", "Enable") }).on_click(cx.listener(move |this, _, _, cx| {
                if let Ok(sc) = web::site_toggle_script(&file, !enabled) {
                    this.web_run(if enabled { tr("停用站点", "Disable site") } else { tr("启用站点", "Enable site") }, sc, OpTag::Plain, cx);
                }
            })));
            let app_owner = crate::apps::parse_app_site_name(&s.file, &self.dock.apps.snap.apps);
            let entry = s.clone();
            let entry_row = s.clone();
            let owner_btn = app_owner.clone();
            let owner_row = app_owner.clone();
            act = act.child(tip(icon_btn(("ws-ed", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| {
                this.web_open_drawer_or_upgrade(&entry, owner_btn.as_ref(), window, cx)
            })));
            if let Some(sp) = &s.spec {
                let name = sp.name.clone();
                act = act.child(tip(icon_btn(("ws-lg", i), IconName::ScrollText, c::secondary()), tr("访问日志", "Access log")).on_click(cx.listener(move |this, _, _, cx| this.web_open_logs(Some(name.clone()), false, cx))));
            }
            let (f2, t2) = (s.file.clone(), s.title());
            act = act.child(tip(icon_btn(("ws-dl", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                this.web_ask(
                    WebConfirm {
                        title: tr("删除站点", "Delete site"),
                        name: t2.clone(),
                        detail: tr("OpenResty 站点", "OpenResty site").into(),
                        points: vec![
                            (IconName::Trash, c::danger(), tr("删除站点配置,域名将不再由这台服务器响应", "Delete site config; domains will no longer be served by this server").into()),
                            (IconName::Check, c::online(), tr("证书和静态站点目录里的文件不会删除", "Certificates and files in the static site directory will not be deleted").into()),
                            (IconName::FileText, c::muted(), tr("配置会先备份到 websites/conf/backup/", "Config will be backed up to websites/conf/backup/ first").into()),
                        ],
                        label: tr("删除站点", "Delete site"),
                        danger: true,
                        act: Pending::DeleteSite(f2.clone()),
                    },
                    cx,
                );
            })));
            let mut r = row(("ws-row", i))
                .h_auto()
                .min_h(px(44.0))
                .py(px(6.0))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| this.web_open_drawer_or_upgrade(&entry_row, owner_row.as_ref(), window, cx)))
                .child(
                    div()
                        .w(px(COL_SITE_DOMAIN))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(t::TYPE_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if enabled { c::text() } else { c::ghost() })
                                .child(SharedString::from(domains)),
                        )
                        .when_some(ports, |d, p| d.child(div().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(if is_en() { format!("Port {p}") } else { format!("端口 {p}") }))))
                        .when(app_owner.is_some() || !tags.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(4.0))
                                    .mt(px(3.0))
                                    .when_some(app_owner, |r, (aid, sname, _)| {
                                        let lbl = if aid == sname { format!("{} · {aid}", tr("应用", "App")) } else { format!("{} · {aid}/{sname}", tr("应用", "App")) };
                                        r.child(pill(lbl, c::accent(), c::accent_soft()))
                                    })
                                    .children(tags.iter().map(|t| pill(*t, c::secondary(), c::idle_soft()))),
                            )
                        })
                        .when(!enabled, |d| d.child(small(tr("已停用", "Disabled"), c::warn())))
                        .when(s.modified && !s.from_conf, |d| d.child(small(tr("配置被手工改过,Otter 读不懂", "Config was manually edited and cannot be parsed by Otter"), c::warn())))
                        .when(s.modified && s.from_conf && !s.lost.is_empty(), |d| d.child(small(if is_en() { format!("Contains {} unmanaged items", s.lost.len()) } else { format!("含 {} 项 Otter 不管理的内容", s.lost.len()) }, c::ghost()))),
                )
                .child(div().w(px(COL_SITE_KIND)).flex_shrink_0().flex().flex_col().child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(kind_text))).child(div().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(target))));
            if !narrow {
                r = r.child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(https_color).child(SharedString::from(https)));
            }
            rows.push(r.child(act));
        }
        let _ = busy;
        div().flex_shrink_0().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 证书 ----

    fn web_certs(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        if st.certs.is_empty() {
            return empty_state(IconName::ShieldCheck, tr("还没有证书", "No certificates yet"), tr("点右上角「申请证书」向 Let's Encrypt 免费申请,或上传/自签", "Click \"Issue cert\" in the top right to request a free Let's Encrypt cert, or upload/self-sign")).into_any_element();
        }
        let now = now_secs();
        let header = div().child(head(tr("证书", "Certificate")).w(px(COL_CERT_NAME))).child(head(tr("域名", "Domains")).flex_1().min_w_0()).child(head(tr("来源", "Source")).w(px(COL_CERT_SRC))).child(head(tr("到期", "Expires")).w(px(COL_CERT_EXP))).child(head(tr("使用", "Used by")).w(px(COL_CERT_USE))).child(div().w(px(COL_CERT_ACT)));
        let mut rows = Vec::new();
        for (i, ce) in st.certs.iter().enumerate() {
            let src = match ce.meta.source.as_str() {
                "acme" => format!("{}{}", ce.issuer, if ce.meta.auto { tr(" · 自动续期", " · Auto-renew") } else { tr(" · 手动", " · Manual") }),
                "self" => tr("自签", "Self-signed").to_string(),
                "upload" => format!("{} · {}", tr("上传", "Uploaded"), ce.issuer),
                _ => ce.issuer.clone(),
            };
            let (exp, color) = match ce.days_left(now) {
                Some(d) => (fmt_days(d), days_color(d)),
                None => (tr("读取不了", "Unreadable").into(), c::muted()),
            };
            let users = st.cert_users(&ce.name);
            let name = ce.name.clone();
            let mut act = div().w(px(COL_CERT_ACT)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
            if ce.meta.source == "acme" && ce.meta.auto {
                act = act.child(tip(icon_btn(("wc-rn", i), IconName::RefreshCw, c::secondary()), tr("立即检查续期", "Check renewal now")).on_click(cx.listener(|this, _, _, cx| this.web_run(tr("检查续期", "Check renewal"), web::renew_now_script(), OpTag::Plain, cx))));
            }
            let n_edit = ce.name.clone();
            act = act.child(tip(icon_btn(("wc-ed", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| this.web_open_cert_edit(&n_edit, window, cx))));
            let (n2, u2) = (ce.name.clone(), users.clone());
            act = act.child(tip(icon_btn(("wc-dl", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                if !u2.is_empty() {
                    let msg = if is_en() { format!("Still used by sites: {}", u2.join(", ")) } else { format!("还有站点在用这个证书:{}", u2.join("、")) };
                    return this.web_notice(msg, cx);
                }
                this.web_ask(
                    WebConfirm {
                        title: tr("删除证书", "Delete certificate"),
                        name: n2.clone(),
                        detail: tr("证书", "Certificate").into(),
                        points: vec![
                            (IconName::Trash, c::danger(), tr("删除证书和私钥文件,无法恢复", "Delete certificate and private key files permanently").into()),
                            (IconName::Info, c::muted(), tr("ACME 证书之后需要重新申请(受 Let's Encrypt 频率限制)", "ACME certificates must be re-issued later (subject to Let's Encrypt rate limits)").into()),
                        ],
                        label: tr("删除证书", "Delete certificate"),
                        danger: true,
                        act: Pending::DeleteCert(n2.clone()),
                    },
                    cx,
                );
            })));
            let _ = name;
            rows.push(
                row(("wc-row", i))
                    .child(div().w(px(COL_CERT_NAME)).flex_shrink_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(SharedString::from(crate::srvdata::display_name(&ce.name))))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(SharedString::from(ce.domains.join("  "))))
                    .child(div().w(px(COL_CERT_SRC)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(src)))
                    .child(div().w(px(COL_CERT_EXP)).flex_shrink_0().text_size(px(t::TYPE_CONTROL)).text_color(color).child(SharedString::from(exp)))
                    .child(div().w(px(COL_CERT_USE)).flex_shrink_0().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(if users.is_empty() { tr("未使用", "Unused").to_string() } else if is_en() { format!("{} sites", users.len()) } else { format!("{} 个站点", users.len()) })))
                    .child(act),
            );
        }
        div().flex_shrink_0().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 设置 ----

    /// 引擎控制按钮(重启、停止/启动、错误日志、卸载):放在设置页签的页头右侧
    fn web_ctl_buttons(&self, st: &WebState, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let busy = self.web_ui().busy.is_some();
        // 页头上的图标按钮,文字放在悬停提示里;卸载是红色纯文字按钮(和数据库页的卸载一样,悬停才有底色)
        let btn = |id: &'static str, ic: IconName, label: &'static str| {
            let b = if id == "web-uninstall" {
                div().id(id).h(px(30.0)).px(px(12.0)).flex().items_center().rounded(px(t::RADIUS_MD)).cursor_pointer().text_size(px(t::TYPE_CONTROL)).text_color(c::danger()).hover(|s| s.bg(c::field_hover())).child(label)
            } else {
                super::syspages::tip(super::dockerpages::icon_btn((id, 0), ic, c::muted()).size(px(30.0)), label)
            };
            if busy { b.opacity(0.5) } else { b }
        };
        let running = st.running();
        let mut ctl: Vec<AnyElement> = Vec::new();
        ctl.push(btn("web-restart", IconName::RotateCcw, tr("重启", "Restart")).on_click(cx.listener(|this, _, _, cx| this.web_ctl(tr("重启 OpenResty", "Restart OpenResty"), "restart", cx))).into_any_element());
        if running {
            ctl.push(btn("web-stop", IconName::Square, tr("停止", "Stop")).on_click(cx.listener(|this, _, _, cx| {
                this.web_ask(
                    WebConfirm {
                        title: tr("停止 OpenResty", "Stop OpenResty"),
                        name: this.web_target().container,
                        detail: tr("容器", "Container").into(),
                        points: vec![
                            (IconName::TriangleAlert, c::danger(), tr("所有站点会立刻无法访问", "All sites will immediately become unreachable").into()),
                            (IconName::Check, c::online(), tr("配置、站点和证书都保留,可以随时启动", "Configs, sites, and certificates are preserved; you can start it anytime").into()),
                        ],
                        label: tr("停止", "Stop"),
                        danger: true,
                        act: Pending::Act(ConfAct::Stop),
                    },
                    cx,
                );
            }))
            .into_any_element());
        } else {
            ctl.push(btn("web-start", IconName::Play, tr("启动", "Start")).on_click(cx.listener(|this, _, _, cx| this.web_ctl(tr("启动 OpenResty", "Start OpenResty"), "start", cx))).into_any_element());
        }
        ctl.push(btn("web-log-err", IconName::ScrollText, tr("错误日志", "Error log")).on_click(cx.listener(|this, _, _, cx| this.web_open_logs(None, true, cx))).into_any_element());
        if st.target.adopted {
            ctl.push(btn("web-uninstall", IconName::Trash, tr("卸载", "Uninstall")).on_click(cx.listener(|this, _, _, cx| {
                this.web_ask(
                    WebConfirm {
                        title: tr("卸载 OpenResty", "Uninstall OpenResty"),
                        name: this.web_target().container,
                        detail: tr("面板创建的容器", "Panel-created container").into(),
                        points: vec![
                            (IconName::Trash, c::danger(), tr("删除这个容器,它上面的所有站点会立刻无法访问", "Delete this container; all sites on it will immediately become unreachable").into()),
                            (IconName::TriangleAlert, c::warn(), tr("面板里这个应用会显示异常;面板里的站点、证书、配置文件都不会删除", "This app will show as abnormal in the panel; panel sites, certificates, and config files will not be deleted").into()),
                            (IconName::Check, c::online(), tr("卸载后可以用 Otter 重新安装,再在 Otter 里新建站点,完整管理", "After uninstalling, you can reinstall with Otter and recreate sites for full management").into()),
                        ],
                        label: tr("卸载", "Uninstall"),
                        danger: true,
                        act: Pending::Act(ConfAct::Uninstall),
                    },
                    cx,
                );
            }))
            .into_any_element());
        } else {
            ctl.push(btn("web-uninstall", IconName::Trash, tr("卸载", "Uninstall")).on_click(cx.listener(|this, _, _, cx| {
                this.web_ask(
                    WebConfirm {
                        title: tr("卸载 OpenResty", "Uninstall OpenResty"),
                        name: "otter-openresty".into(),
                        detail: tr("容器", "Container").into(),
                        points: vec![
                            (IconName::Trash, c::danger(), tr("删除容器,站点停止服务", "Delete the container; sites will stop serving").into()),
                            (IconName::Check, c::online(), tr("/opt/otter/websites/ 里的配置、站点文件和证书不会删除,重新安装后恢复", "Configs, site files, and certificates in /opt/otter/websites/ will not be deleted and will be restored on reinstall").into()),
                        ],
                        label: tr("卸载", "Uninstall"),
                        danger: true,
                        act: Pending::Act(ConfAct::Uninstall),
                    },
                    cx,
                );
            }))
            .into_any_element());
        }
        // 卸载只在「设置」页签里出现,别的页签不放这么危险的按钮
        if self.web_ui().tab != 2 {
            ctl.pop();
        }
        ctl
    }


    /// 性能调整页:OpenResty 全局默认值(nginx.conf 的 http 块),站点里可以单独覆盖
    fn web_perf(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        let note = |t: &'static str| div().flex_shrink_0().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(t);
        if st.target.adopted || st.nginx_conf.is_none() {
            return card(tr("性能调整", "Performance"), tr("全局默认值", "Global defaults"), None, note(tr("只能调整 Otter 自己安装的 OpenResty;接管的 nginx 请直接改它的配置。", "Only OpenResty installed by Otter can be tuned here; edit the config directly for adopted nginx."))).into_any_element();
        }
        let w = self.web_ui();
        if w.perf.is_empty() {
            return card(tr("性能调整", "Performance"), tr("全局默认值", "Global defaults"), None, note(tr("正在读取…", "Loading…"))).into_any_element();
        }
        let mut cells: Vec<AnyElement> = Vec::new();
        for (i, it) in web::global::ITEMS.iter().enumerate() {
            if it.name == "gzip" {
                let mut ch = div().flex().flex_row().gap(px(4.0));
                // 没写这条指令时 nginx 实际是关;选「关」不写任何东西,保持原样
                for (k, (v, l)) in [(Some(true), tr("开", "On")), (Some(false), tr("关", "Off"))].into_iter().enumerate() {
                    let on = w.g_gzip.unwrap_or(false) == v.unwrap_or(false);
                    ch = ch.child(opt_chip(("wg-gz", k), l, on).on_click(cx.listener(move |this, _, _, cx| {
                        let was_none = this.web_ui().g_gzip.is_none();
                        if v == Some(false) && was_none {
                            return cx.notify();
                        }
                        this.web_mut().g_gzip = v;
                        cx.notify();
                    })));
                }
                cells.push(labeled(it.label, it.desc, ch).into_any_element());
            } else {
                cells.push(field(it.label, it.desc, &w.perf[i]).into_any_element());
            }
        }
        let mut grid = div().flex().flex_col().gap(px(14.0));
        let mut it = cells.into_iter();
        while let Some(a) = it.next() {
            grid = grid.child(div().flex().flex_row().items_start().gap(px(16.0)).child(div().flex_1().min_w_0().child(a)).child(div().flex_1().min_w_0().children(it.next())));
        }
        let vals = self.web_perf_vals(cx);
        let bad = web::global::ITEMS.iter().zip(&vals).find_map(|(it, v)| v.as_deref().and_then(|v| web::global::check_value(it, v).err()));
        let busy = w.busy.is_some();
        let conf = st.nginx_conf.clone().unwrap_or_default();
        let save = button("web-perf-save", IconName::Check, tr("保存并重载", "Save & reload")).on_click(cx.listener(move |this, _, _, cx| {
            let vals = this.web_perf_vals(cx);
            let tg = this.web_target();
            match web::global::save_script(&conf, &vals, &tg) {
                Ok(sc) => this.web_run(tr("保存性能设置", "Save performance settings"), sc, OpTag::Plain, cx),
                Err(e) => this.web_notice(&e, cx),
            }
        }));
        let mut foot = div().flex().flex_row().items_center().gap(px(12.0));
        match &bad {
            Some(e) => foot = foot.child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(SharedString::from(e.clone()))),
            None => foot = foot.child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("留空 = 不写这一条,用 nginx 自己的默认值;改完先用 nginx -t 检查,不通过自动还原", "Leave blank to omit and use nginx default; validated with nginx -t before reload, auto-reverted on failure"))),
        }
        if bad.is_none() && !busy {
            foot = foot.child(save);
        }
        card(tr("性能调整", "Performance"), tr("所有站点的默认值,写在服务器 nginx.conf 的 http 块里;站点设置里可以单独覆盖", "Global defaults written to the http block in nginx.conf; can be overridden per site"), None, div().flex().flex_col().gap(px(16.0)).child(grid).child(foot)).into_any_element()
    }

    /// 默认站点与 HTTPS 安全:HTTPS 防窜站、拒绝默认 SSL 握手(只对 Otter 装的 OpenResty)
    fn web_security(&self, st: &WebState, cx: &mut Context<Self>) -> Option<Div> {
        if st.target.adopted || !st.running() {
            return None;
        }
        let dc = st.default_conf.clone()?;
        let (http, https) = st.target.ports;
        let (guard, reject) = web::default_state(&dc, https);
        let covered = web::default_covered(&st.sites);
        let https_default = covered.contains(&https);
        let apply = move |this: &mut Self, g: bool, r: bool, label: &'static str, cx: &mut Context<Self>| match web::default_conf_script(http, https, g, r, &covered, &this.web_target()) {
            Ok(sc) => this.web_run(label, sc, OpTag::Plain, cx),
            Err(e) => this.web_notice(&e, cx),
        };
        let a2 = apply.clone();
        let mut body = div().flex().flex_col().gap(px(14.0)).child(
            toggle("web-guard", tr("HTTPS 防窜站", "HTTPS anti-cross-site"), tr("给默认站点加一个 HTTPS 兜底:用没绑定的域名或 IP 访问 HTTPS 时断开连接,不会落到别的站点上看到它的内容", "Add an HTTPS fallback to the default server: drop HTTPS connections for unbound domains or IPs instead of falling through to another site"), guard).on_click(cx.listener(move |this, _, _, cx| {
                apply(this, !guard, reject, if guard { tr("关闭防窜站", "Disable HTTPS guard") } else { tr("开启防窜站", "Enable HTTPS guard") }, cx)
            })),
        );
        let (rej_hint, rej_on) = if !guard {
            (tr("需要先开启 HTTPS 防窜站", "Requires HTTPS anti-cross-site to be enabled first"), false)
        } else if https_default {
            (tr("已经设置了默认站点,这个设置不生效;取消默认站点后可用", "Inactive while a default site is set; clear the default site to enable"), reject)
        } else {
            (tr("防窜站的 HTTPS 兜底直接拒绝握手,不暴露任何证书;关闭后用一张自签证书接住再断开", "Reject the TLS handshake directly without exposing any certificate; when off, uses a self-signed cert before closing"), reject)
        };
        let t = toggle("web-reject", tr("拒绝默认 SSL 握手", "Reject default SSL handshake"), rej_hint, rej_on);
        body = body.child(if guard && !https_default {
            t.on_click(cx.listener(move |this, _, _, cx| a2(this, guard, !reject, if reject { tr("关闭拒绝默认握手", "Disable reject default handshake") } else { tr("开启拒绝默认握手", "Enable reject default handshake") }, cx)))
        } else {
            t.opacity(0.5)
        });
        // 默认站点:没匹配到域名的请求交给哪个站点
        let cur = web::default_site(&st.sites).and_then(|e| e.spec.as_ref()).map(|s| s.name.clone());
        let mut ch = div().flex().flex_row().flex_wrap().gap(px(8.0));
        let mut opts: Vec<(Option<String>, String)> = vec![(None, tr("无", "None").into())];
        for e in st.sites.iter().filter(|e| e.enabled) {
            if let Some(sp) = &e.spec {
                opts.push((Some(sp.name.clone()), sp.name.clone()));
            }
        }
        for (k, (val, label)) in opts.into_iter().enumerate() {
            let on = val == cur;
            ch = ch.child(opt_chip(("web-defsite", k), label, on).on_click(cx.listener(move |this, _, _, cx| {
                if on {
                    return;
                }
                let Some(st) = this.web_state() else { return };
                match web::default_site_script(&st.sites, val.as_deref(), http, https, guard, reject, &this.web_target()) {
                    Ok(sc) => this.web_run(if val.is_some() { tr("设置默认站点", "Set default site") } else { tr("取消默认站点", "Clear default site") }, sc, OpTag::Plain, cx),
                    Err(e) => this.web_notice(&e, cx),
                }
            })));
        }
        body = body.child(labeled(tr("默认站点", "Default site"), tr("没匹配到域名的请求交给它,不设置就由兜底配置断开连接", "Handles requests with unmatched domains; if unset, the fallback closes the connection"), ch));
        Some(card(tr("默认站点与 HTTPS 安全", "Default site & HTTPS security"), tr("没匹配到域名的请求怎么处理;只对 Otter 安装的 OpenResty 生效", "How to handle requests with unmatched domains; applies only to Otter-installed OpenResty"), None, body))
    }

    fn web_settings(&self, st: &WebState, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.web_ui().busy.is_some();
        let btn = |id: &'static str, ic: IconName, label: &'static str| {
            let b = button(id, ic, label);
            if busy { b.opacity(0.5) } else { b }
        };
        let (state_text, state_color) = match st.container.as_ref().map(|c| c.0.as_str()) {
            Some("running") => (tr("运行中", "Running"), c::online()),
            Some(s) if s == "exited" || s == "created" => (tr("已停止", "Stopped"), c::warn()),
            Some(_) => (tr("异常", "Error"), c::danger()),
            None => (tr("未安装", "Not installed"), c::ghost()),
        };
        let engine = card(
            "OpenResty",
            format!("{} · {}", st.version, st.container.as_ref().map(|c| c.1.clone()).unwrap_or_default()),
            Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .children((!st.target.adopted && st.nginx_conf.is_some()).then(|| btn("web-conf-edit", IconName::FileText, tr("配置修改", "Edit config")).on_click(cx.listener(|this, _, window, cx| this.web_conf_open(window, cx)))))
                    .child(pill(state_text, state_color, state_color.opacity(0.14)))
                    .into_any_element(),
            ),
            div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(SharedString::from(if is_en() { format!("Site config dir {}", st.target.conf) } else { format!("站点配置目录 {}", st.target.conf) })),
        );

        // DNS 账号
        let mut dns = div().flex().flex_col().gap(px(8.0));
        if st.dns.is_empty() {
            dns = dns.child(small(tr("还没有 DNS 账号。申请泛域名证书(*.example.com)需要它", "No DNS accounts yet. Required for wildcard certificates (*.example.com)"), c::ghost()));
        }
        for (i, d) in st.dns.iter().enumerate() {
            let (id, nm) = (d.id.clone(), d.name.clone());
            let prov = web::dns_providers().into_iter().find(|p| p.0 == d.provider).map(|p| p.1).unwrap_or_else(|| tr("未知", "Unknown"));
            dns = dns.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .h(px(34.0))
                    .child(icon(IconName::Key, 14.0, c::ghost()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(SharedString::from(d.name.clone())))
                    .child(pill(prov, c::secondary(), c::idle_soft()))
                    .child(div().flex_1().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("密钥已保存在服务器上", "Credentials saved on server")))
                    .child(tip(icon_btn(("wd-del", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                        this.web_ask(
                            WebConfirm {
                                title: tr("删除 DNS 账号", "Delete DNS account"),
                                name: nm.clone(),
                                detail: tr("DNS 账号", "DNS account").into(),
                                points: vec![
                                    (IconName::Trash, c::danger(), tr("从服务器删除保存的 API 密钥", "Delete saved API credentials from the server").into()),
                                    (IconName::TriangleAlert, c::warn(), tr("用到它的泛域名证书之后无法自动续期", "Wildcard certificates using it will no longer auto-renew").into()),
                                ],
                                label: tr("删除账号", "Delete account"),
                                danger: true,
                                act: Pending::DeleteDns(id.clone()),
                            },
                            cx,
                        );
                    }))),
            );
        }
        let dns_card = card(
            tr("DNS 账号", "DNS accounts"),
            tr("用于 DNS 验证和泛域名证书", "For DNS verification and wildcard certificates"),
            Some(btn("web-dns-add", IconName::Plus, tr("添加", "Add")).on_click(cx.listener(|this, _, window, cx| this.web_open_dns(window, cx))).into_any_element()),
            dns,
        );

        // ACME 账号
        let mut ac = div().flex().flex_col().gap(px(6.0));
        if st.acme.is_empty() {
            ac = ac.child(small(tr("第一次申请证书时自动创建", "Created automatically on first certificate issuance"), c::ghost()));
        }
        for (i, a) in st.acme.iter().enumerate() {
            let (id, em) = (a.id.clone(), a.email.clone());
            ac = ac.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .items_center()
                    .h(px(34.0))
                    .child(icon(IconName::ShieldCheck, 14.0, c::ghost()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(SharedString::from(a.email.clone())))
                    .child(pill(if a.ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" }, c::secondary(), c::idle_soft()))
                    .child(div().flex_1())
                    .child(tip(icon_btn(("wa-del", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                        this.web_ask(
                            WebConfirm {
                                title: tr("删除证书账号", "Delete certificate account"),
                                name: em.clone(),
                                detail: tr("证书账号", "Certificate account").into(),
                                points: vec![
                                    (IconName::Trash, c::danger(), tr("从服务器删除账号私钥", "Delete account private key from the server").into()),
                                    (IconName::TriangleAlert, c::warn(), tr("还有证书在用它时不能删除;删除后再申请要重新注册", "Cannot delete while certificates use it; must re-register to issue again after deletion").into()),
                                ],
                                label: tr("删除账号", "Delete account"),
                                danger: true,
                                act: Pending::DeleteAcme(id.clone()),
                            },
                            cx,
                        );
                    }))),
            );
        }
        let acme = card(
            tr("证书账号", "Certificate accounts"),
            tr("ACME 账号,私钥在服务器 secrets/ 里(权限 700)", "ACME accounts; private keys stored in server secrets/ (mode 700)"),
            Some(btn("web-acme-add", IconName::Plus, tr("添加", "Add")).on_click(cx.listener(|this, _, window, cx| this.web_open_acme(window, cx))).into_any_element()),
            ac,
        );

        // 数据目录:标题一行(检查结果/修复按钮在右上角),路径一行;有问题时问题列在路径下面
        let mut dir = div().flex().flex_col().gap(px(8.0)).child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(crate::srvdata::WEB));
        let status: AnyElement = if st.health.is_empty() {
            small(tr("权限检查通过", "Permissions OK"), c::online()).into_any_element()
        } else {
            for h in &st.health {
                dir = dir.child(small(h.clone(), c::warn()));
            }
            btn("web-fix", IconName::ShieldCheck, tr("修复权限", "Fix permissions"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.web_ask(
                        WebConfirm {
                            title: tr("修复权限", "Fix permissions"),
                            name: tr("websites/secrets、私钥", "websites/secrets, private keys").into(),
                            detail: tr("权限", "Permissions").into(),
                            points: vec![(IconName::Lock, c::online(), tr("密钥目录改为 700,私钥和密钥文件改为 600", "Set secrets directory to 700, private keys and credential files to 600").into())],
                            label: tr("修复", "Fix"),
                            danger: false,
                            act: Pending::Act(ConfAct::FixPerms),
                        },
                        cx,
                    );
                }))
                .into_any_element()
        };
        let data = card(tr("数据目录", "Data directory"), tr("配置、证书、账号都在这里;整目录可以打包迁到另一台服务器", "Configs, certificates, and accounts live here; archive this directory to migrate to another server"), Some(status), dir);
        let security = self.web_security(st, cx);
        // 并排放得下就并排(卡片最小宽度见 card.set.min-w),放不下自动换行
        let cell = |d: Div| d.flex_1().min_w(px(crate::ui::SET_CARD_MIN_W));
        let wrap = || div().flex().flex_row().flex_wrap().gap(px(14.0));
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(wrap().child(cell(engine)).child(cell(data)))
            .children(security)
            .child(wrap().child(cell(dns_card)).child(cell(acme)))
            .into_any_element()
    }

    // ---------------------------------------------------------------- 弹窗

    /// 取消 + 主按钮(忙时主按钮转圈)
    fn web_btns(&self, ok_label: &'static str, can: bool, cx: &mut Context<Self>) -> (Stateful<Div>, Stateful<Div>) {
        let busy = self.web_ui().busy;
        let cancel = crate::node_form::ctl_btn("wd-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| this.web_close(cx)));
        let ok = crate::ui::pri_btn("wd-ok", ok_label, can, busy.map(SharedString::from)).on_click(cx.listener(|this, _, _, cx| this.web_submit(cx)));
        (cancel, ok)
    }

    /// 弹窗底栏(方案 B):上分隔线,左提示/错误,右取消和主按钮
    fn web_footer(&self, left: Option<(String, Rgba)>, ok_label: &'static str, can: bool, cx: &mut Context<Self>) -> Div {
        let (cancel, ok) = self.web_btns(ok_label, can, cx);
        crate::ui::form_foot(left.map(|(t, c)| (SharedString::from(t), c)), [cancel.into_any_element(), ok.into_any_element()])
    }

    /// 弹窗头部(方案 B):标题 + 副标题 + 关闭(关掉当前这层弹窗)
    fn web_title(&self, title: &'static str, sub: impl Into<SharedString>, cx: &mut Context<Self>) -> Div {
        crate::ui::form_head(title, sub, cx.listener(|this, _, _, cx| this.web_close(cx)))
    }

    fn web_body(&self) -> Div {
        crate::ui::form_body()
    }

    fn web_modal(&self, id: &'static str, w: f32, parts: [AnyElement; 3], cx: &mut Context<Self>) -> Stateful<Div> {
        crate::ui::modal(
            id,
            w,
            cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    this.web_close(cx);
                    cx.stop_propagation();
                }
                "enter" if !e.keystroke.modifiers.shift && !matches!(this.web_ui().dlg, Some(Dlg::CertUpload) | Some(Dlg::CertEdit(_)) | Some(Dlg::Logs) | Some(Dlg::Accounts(_))) => {
                    this.web_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            parts,
        )
    }

    /// 当前打开的弹窗;确认框、任务面板不在这里
    pub(crate) fn web_overlays(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v: Vec<AnyElement> = Vec::new();
        if self.page != Page::Websites && !(self.page == Page::Apps && self.web_ui().dlg.is_some()) {
            return v;
        }
        if self.demo {
            self.web_demo_dialog(window, cx);
        }
        if matches!(self.web_ui().dlg, Some(Dlg::Logs)) {
            self.web_log_sync(window, cx);
        }
        if let Some(txt) = self.web_mut().d_secret.take() {
            let prov = web::dns_providers()[self.web_ui().d_prov.min(9)];
            for (slot, key) in prov.2.iter().enumerate() {
                let val = txt.lines().find_map(|l| l.strip_prefix(&format!("{key}="))).filter(|_| !key.is_empty());
                if let (Some(val), Some(e)) = (val, self.web_ui().ins.get(1 + slot).cloned()) {
                    e.update(cx, |s, cx| s.set_value(val.trim(), window, cx));
                }
            }
        }
        // 从抽屉里打开的弹窗(申请证书等)盖在抽屉上
        let over_drawer = self.web_ui().stack.iter().any(|(d, _, _)| matches!(d, Dlg::Drawer));
        if matches!(self.web_ui().dlg, Some(Dlg::Drawer)) || over_drawer {
            v.extend(self.web_sd_overlay(window, cx));
        }
        if matches!(self.web_ui().dlg, Some(Dlg::Drawer)) {
        } else if matches!(self.web_ui().dlg, Some(Dlg::Conf)) {
            v.push(self.web_dlg_conf(cx));
        } else if let Some(d) = self.web_ui().dlg.clone() {
            let m = match d {
                Dlg::Drawer => unreachable!(),
                Dlg::Conf => unreachable!(),
                Dlg::Site(edit) => self.web_dlg_site(edit.is_some(), window, cx),
                Dlg::CertUpload => self.web_dlg_upload(window, cx),
                Dlg::CertEdit(n) => self.web_dlg_cert_edit(&n, window, cx),
                Dlg::Issue => self.web_dlg_issue(window, cx),
                Dlg::Dns => self.web_dlg_dns(window, cx),
                Dlg::Acme => self.web_dlg_acme(window, cx),
                Dlg::Accounts(dns) => self.web_dlg_accounts(dns, cx),
                Dlg::Logs => self.web_log_drawer(window, cx),
            };
            v.push(m.into_any_element());
        }
        if let Some(m) = self.web_migrate_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.web_confirm_dialog(cx) {
            v.push(m.into_any_element());
        }
        v
    }

    fn web_confirm_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let w = self.web_ui().confirm.as_ref()?;
        let spec = Confirm {
            ids: ["web-cf-cancel", "web-cf-ok"],
            title: w.title,
            tile: Self::icon_tile(if w.danger { IconName::Trash } else { IconName::ShieldCheck }, if w.danger { c::danger() } else { c::accent() }, c::idle_soft()).into_any_element(),
            name: w.name.clone().into(),
            detail: w.detail.clone().into(),
            points: w.points.iter().map(|(i, col, s)| (*i, *col, s.clone().into())).collect(),
            ok_label: w.label,
            kind: if w.danger { ConfirmKind::Danger } else { ConfirmKind::Action },
            extra: None,
        };
        Some(self.delete_confirm(
            "web-confirm",
            spec,
            |this| this.web_mut().confirm = None,
            |this, cx| this.web_confirmed(cx),
            cx,
        ))
    }

    /// 新建/编辑站点:版式跟数据库页的弹窗一致(窄、粗标题、小字段标题 + 34 高输入框、分段选择、右下角按钮)
    /// 新建站点:第 i 组监听切换 HTTP/HTTPS
    fn web_set_ls_ssl(&mut self, i: usize, ssl: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.web_mut().s_ssl_open = None;
        let certs: Vec<CertEntry> = self.web_state().map(|s| s.certs.clone()).unwrap_or_default();
        let Some(f) = self.web_ui().s_ls.get(i).cloned() else { return };
        let doms = web::split_domains(&f.domains.read(cx).value());
        let port = f.port.read(cx).value().trim().to_string();
        // 开 HTTPS:自动选第一张覆盖这些域名的证书;端口还是默认的 80 就顺手改成 443,关掉时反过来
        let pick = if ssl { certs.iter().find(|c| !doms.is_empty() && doms.iter().all(|d| c.covers(d))).map(|c| c.name.clone()) } else { None };
        let (hp, sp) = self.web_target().ports;
        if ssl && port == hp.to_string() {
            f.port.update(cx, |s, cx| s.set_value(&sp.to_string(), window, cx));
        } else if !ssl && port == sp.to_string() {
            f.port.update(cx, |s, cx| s.set_value(&hp.to_string(), window, cx));
        }
        if let Some(m) = self.web_mut().s_ls.get_mut(i) {
            m.ssl = ssl;
            m.cert = pick;
            if ssl {
                m.force = false;
            }
        }
        cx.notify();
    }

    fn web_dlg_site(&self, editing: bool, _window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        let Some(ins) = (w.ins.len() >= 2).then(|| w.ins.clone()) else { return div().id("web-dlg-empty") };
        let kind = w.s_kind;
        // 类型:三张选项卡片
        let mut types: Vec<Stateful<Div>> = Vec::new();
        for (i, (ic, l, d)) in [
            (IconName::ArrowRightLeft, tr("反向代理", "Reverse proxy"), tr("把请求转发到后端服务", "Forward requests to a backend service")),
            (IconName::FileText, tr("静态站点", "Static site"), tr("托管服务器上的网站文件", "Serve static website files from the server")),
            (IconName::CornerUpRight, tr("跳转", "Redirect"), tr("把访问跳到另一个地址", "Redirect visitors to another URL")),
        ].into_iter().enumerate() {
            types.push(crate::ui::option_card(("ws-kind", i), ic, l, d, kind == i as u8).on_click(cx.listener(move |this, _, _, cx| {
                this.web_mut().s_kind = i as u8;
                cx.notify();
            })));
        }

        // ---- 监听列表:每组 = 域名 + 端口 + HTTP/HTTPS(+ 证书)
        let certs: Vec<CertEntry> = self.web_state().map(|s| s.certs.clone()).unwrap_or_default();
        let many = w.s_ls.len() > 1;
        let port_of = |f: &LForm| f.port.read(cx).value().trim().parse::<u16>().ok();
        let https_p = self.web_target().ports.1;
        let has_443_ssl = w.s_ls.iter().any(|f| f.ssl && port_of(f) == Some(https_p));
        let any_ssl = w.s_ls.iter().any(|f| f.ssl);
        let mut lcards = div().flex().flex_col().gap(px(8.0));
        let mut all_ok = !w.s_ls.is_empty();
        for (i, f) in w.s_ls.iter().enumerate() {
            let doms = web::split_domains(&f.domains.read(cx).value());
            all_ok &= !doms.is_empty() && port_of(f).is_some();
            let open = w.s_ssl_open == Some(i);
            let (e1, e2) = (cx.entity(), cx.entity());
            let menu = open.then(|| {
                crate::ui::dropdown_menu(
                    "ws-l-ssl-menu",
                    vec![crate::ui::MenuItem::new("HTTP"), crate::ui::MenuItem::new("HTTPS")],
                    Some(f.ssl as usize),
                    crate::ui::MenuSide::Below,
                    crate::ui::FIELD_H + 4.0,
                    move |k, window, cx| e1.update(cx, |h, cx| h.web_set_ls_ssl(i, k == 1, window, cx)),
                    move |_, cx| {
                        e2.update(cx, |h, cx| {
                            h.web_mut().s_ssl_open = None;
                            cx.notify();
                        })
                    },
                )
            });
            let ssl_btn = div()
                .id(("ws-l-ssl", i))
                .h(px(crate::ui::FIELD_H))
                .w_full()
                .px(px(14.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(if open { c::accent() } else { c::field_border() })
                .cursor_pointer()
                .text_size(px(t::TYPE_BODY))
                .child(if f.ssl { "HTTPS" } else { "HTTP" })
                .child(icon(IconName::ChevronDown, 14.0, c::ghost()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let w = this.web_mut();
                    w.s_ssl_open = if w.s_ssl_open == Some(i) { None } else { Some(i) };
                    cx.notify();
                }));
            let ssl_seg = div().relative().w(px(112.0)).flex_none().child(ssl_btn).children(menu);
            let mut line1 = div().flex().flex_row().items_center().gap(px(8.0)).child(div().flex_1().min_w_0().child(crate::ui::text_field(&f.domains))).child(div().w(px(84.0)).flex_none().child(crate::ui::text_field(&f.port)));
            line1 = line1.child(ssl_seg);
            if many {
                line1 = line1.child(tip(icon_btn(("ws-l-rm", i), IconName::X, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                    let w = this.web_mut();
                    if i < w.s_ls.len() {
                        w.s_ls.remove(i);
                    }
                    cx.notify();
                })), tr("删除这组监听", "Remove this listener")));
            }
            let mut line2 = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
            let mut has2 = false;
            if f.ssl {
                has2 = true;
                let mut ordered: Vec<_> = certs
                    .iter()
                    .enumerate()
                    .map(|(ci, ce)| {
                        let fits = !doms.is_empty() && doms.iter().all(|d| ce.covers(d));
                        (ci, ce, fits)
                    })
                    .collect();
                ordered.sort_by_key(|(ci, _, fits)| (!*fits, *ci));
                for (ci, ce, _) in &ordered {
                    let n = ce.name.clone();
                    line2 = line2.child(opt_chip(("ws-l-cert", i * 100 + *ci), crate::srvdata::display_name(&ce.name), f.cert.as_deref() == Some(&ce.name)).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(m) = this.web_mut().s_ls.get_mut(i) {
                            m.cert = Some(n.clone());
                        }
                        cx.notify();
                    })));
                }
                if ordered.is_empty() {
                    line2 = line2.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(tr("还没有证书,先到「证书」页申请或上传", "No certificates yet; issue or upload one in the Certificates tab")));
                } else if let Some(sel) = f.cert.as_deref().and_then(|n| certs.iter().find(|c| c.name == n)) {
                    let missing: Vec<&str> = doms.iter().filter(|d| !sel.covers(d)).map(String::as_str).collect();
                    if !missing.is_empty() {
                        let sep = if is_en() { ", " } else { "、" };
                        let joined = missing.into_iter().take(3).collect::<Vec<_>>().join(sep);
                        line2 = line2.child(
                            div()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::warn())
                                .child(SharedString::from(if is_en() { format!("Not covered: {joined}") } else { format!("未覆盖 {joined}") })),
                        );
                    }
                }
            } else if has_443_ssl {
                has2 = true;
                let on = f.force;
                line2 = line2.child(
                    opt_chip(("ws-l-force", i), tr("跳转到 HTTPS", "Redirect to HTTPS"), on).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(m) = this.web_mut().s_ls.get_mut(i) {
                            m.force = !m.force;
                        }
                        cx.notify();
                    })),
                );
            }
            lcards = lcards.child(div().flex().flex_col().gap(px(8.0)).child(line1).when(has2, |d| d.child(line2)));
        }
        let add_ls = crate::ui::form_link("ws-l-add", Some(IconName::Plus), tr("添加监听", "Add listener"))
            .on_click(cx.listener(|this, _, window, cx| {
                let used: Vec<u16> = this.web_ui().s_ls.iter().filter_map(|f| f.port.read(cx).value().trim().parse().ok()).collect();
                let (hp, sp) = this.web_target().ports;
                let port = [hp, sp, 8080, 8443, 8000, 3000].into_iter().find(|p| !used.contains(p)).unwrap_or(8081);
                let f = this.web_new_listener("", port, port == sp || port == 8443, None, false, window, cx);
                this.web_mut().s_ls.push(f);
                cx.notify();
            }));

        // ---- 后端地址 / 跳转地址:协议下拉 + 地址
        let scheme_menu = w.s_scheme_open.then(|| {
            let (t1, t2) = (cx.entity(), cx.entity());
            crate::ui::dropdown_menu(
                "ws-scheme-menu",
                vec![crate::ui::MenuItem::new("http"), crate::ui::MenuItem::new("https")],
                Some(w.s_scheme as usize),
                crate::ui::MenuSide::Below,
                crate::ui::FIELD_H + 4.0,
                move |i, _, cx| {
                    t1.update(cx, |h, cx| {
                        h.web_mut().s_scheme = i as u8;
                        h.web_mut().s_scheme_open = false;
                        cx.notify();
                    })
                },
                move |_, cx| {
                    t2.update(cx, |h, cx| {
                        h.web_mut().s_scheme_open = false;
                        cx.notify();
                    })
                },
            )
        });
        let scheme_btn = div()
            .id("ws-scheme")
            .h(px(crate::ui::FIELD_H))
            .w_full()
            .px(px(14.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .rounded(px(t::RADIUS_MD))
            .bg(c::field())
            .border_1()
            .border_color(c::field_border())
            .cursor_pointer()
            .text_size(px(t::TYPE_BODY))
            .child(if w.s_scheme == 1 { "https" } else { "http" })
            .child(icon(IconName::ChevronDown, 14.0, c::ghost()))
            .on_click(cx.listener(|this, _, _, cx| {
                let v = &mut this.web_mut().s_scheme_open;
                *v = !*v;
                cx.notify();
            }));
        let url_row = |label: &'static str, hint: &'static str| {
            crate::ui::form_field(label).required().hint(hint).child(div().flex().flex_row().gap(px(8.0)).child(div().relative().w(px(96.0)).flex_none().child(scheme_btn).children(scheme_menu)).child(div().flex_1().min_w_0().child(crate::ui::text_field(&ins[1]))))
        };
        let check = |id: &'static str, on: bool, title: &'static str, desc: &'static str| crate::ui::form_check(id, on, title, desc);

        let mut form = crate::ui::form_body();
        form = form.child(crate::ui::form_field(tr("类型", "Type")).child(crate::ui::option_cards(types)));
        form = form.child(crate::ui::form_field(tr("监听", "Listeners")).required().action(add_ls).hint(tr("域名和端口;同一组里的域名共用一张证书", "Domains and port; domains in the same group share one certificate")).child(lcards));
        if !editing {
            form = form.child(crate::ui::form_field(tr("站点名", "Site name")).note(tr("可不填", "Optional")).hint(tr("只用于配置文件名,默认用第一个域名", "Used only for the config filename; defaults to the first domain")).child(crate::ui::text_field(&ins[0])));
        }
        match kind {
            0 => {
                let nid = self.sel;
                let remote_tuns: Vec<_> = self
                    .tunnels
                    .list
                    .iter()
                    .filter(|t| t.node_id == nid && t.kind == crate::store::TunnelKind::Remote)
                    .cloned()
                    .collect();
                let cur_up = ins[1].read(cx).value().trim().to_string();
                let mut rchips = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
                for (ri, rt) in remote_tuns.iter().enumerate() {
                    let target_addr = format!("127.0.0.1:{}", rt.remote_port);
                    let running = self.tunnels.mgr.snapshot(rt.id).state.is_running();
                    let selected = cur_up == target_addr;
                    let tid = rt.id;
                    let up_in = ins[1].clone();
                    let label = if is_en() {
                        format!("{} (127.0.0.1:{} ← local:{})", rt.name, rt.remote_port, rt.local_port)
                    } else {
                        format!("{} (127.0.0.1:{} ← 本机:{})", rt.name, rt.remote_port, rt.local_port)
                    };
                    rchips = rchips.child(
                        div()
                            .id(("ws-rtun", ri))
                            .h(px(24.0))
                            .px(px(8.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(if selected { c::accent().opacity(0.55) } else { c::border() })
                            .bg(if selected { c::accent_soft() } else { c::field() })
                            .cursor_pointer()
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(if selected { c::accent() } else { c::secondary() })
                            .hover(|s| s.bg(c::field_hover()))
                            .child(div().size(px(5.0)).rounded_full().bg(if running { c::online() } else { c::ghost() }))
                            .child(SharedString::from(label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.web_mut().s_scheme = 0;
                                up_in.update(cx, |s, cx| s.set_value(target_addr.clone(), window, cx));
                                if !this.tunnels.mgr.snapshot(tid).state.is_active() {
                                    this.tunnel_start_id(tid, cx);
                                }
                                cx.notify();
                            })),
                    );
                }
                rchips = rchips.child(
                    div()
                        .id("ws-rtun-new")
                        .h(px(24.0))
                        .px(px(8.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::accent_soft())
                        .border_1()
                        .border_color(c::accent().opacity(0.35))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_MICRO))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c::accent())
                        .hover(|s| s.bg(c::accent()).text_color(c::on_accent()))
                        .child(icon(IconName::ArrowRightLeft, 11.0, c::accent()))
                        .child(tr("新建远程转发 (-R)", "New remote forward (-R)"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.tunnel_open_remote_preset(nid, tr("本地联调 Webhook", "Local dev Webhook").into(), 3000, 18080, window, cx);
                        })),
                );
                form = form.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(url_row(tr("后端地址", "Backend address"), tr("例:127.0.0.1:8080 或内网地址;也可直接选用下方远程转发(-R)联调本机服务", "e.g. 127.0.0.1:8080 or LAN address; or pick a remote forward (-R) below to test a local service")))
                        .child(rchips),
                );
            }
            1 => {
                form = form.child(
                    crate::ui::form_field(tr("网站文件", "Site files"))
                        .hint(tr("放在服务器的 /opt/otter/websites/sites/<站点名>/,新建时会放一个占位首页", "Stored in /opt/otter/websites/sites/<site>/ on the server; a placeholder index page is created initially"))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(check("ws-spa", w.s_spa, tr("单页应用", "Single-page app (SPA)"), tr("找不到的路径回到首页", "Fallback unmatched paths to index")).on_click(cx.listener(|this, _, _, cx| {
                                    let v = &mut this.web_mut().s_spa;
                                    *v = !*v;
                                    cx.notify();
                                })))
                                .child(check("ws-idx", w.s_index, tr("目录列表", "Directory listing"), tr("没有首页时列出文件", "List files when no index file exists")).on_click(cx.listener(|this, _, _, cx| {
                                    let v = &mut this.web_mut().s_index;
                                    *v = !*v;
                                    cx.notify();
                                }))),
                        ),
                );
            }
            _ => {
                form = form.child(url_row(tr("跳转到", "Redirect to"), tr("例:new.example.com(保留原路径)", "e.g. new.example.com (preserves path)")));
                let mut codes: Vec<Stateful<Div>> = Vec::new();
                for (i, (code, l, d)) in [
                    (301u16, tr("301 永久", "301 Permanent"), tr("浏览器和搜索引擎会记住新地址", "Browsers and search engines cache the new URL")),
                    (302, tr("302 临时", "302 Temporary"), tr("以后可能换回来,不会被缓存", "Not cached; easy to revert later")),
                ].into_iter().enumerate() {
                    codes.push(crate::ui::option_card(("ws-code", i), IconName::CornerUpRight, l, d, w.s_code == code).on_click(cx.listener(move |this, _, _, cx| {
                        this.web_mut().s_code = code;
                        cx.notify();
                    })));
                }
                form = form.child(crate::ui::form_field(tr("跳转方式", "Redirect type")).child(crate::ui::option_cards(codes)));
            }
        }
        // ---- 高级(默认收起)
        form = form.child(crate::ui::form_more("ws-adv", w.s_adv, tr("高级选项", "Advanced options")).on_click(cx.listener(|this, _, _, cx| {
            let v = &mut this.web_mut().s_adv;
            *v = !*v;
            cx.notify();
        })));
        if w.s_adv {
            let mut checks = div().flex().flex_col().gap(px(12.0));
            if kind == 0 {
                checks = checks.child(check("ws-ws", w.s_ws, "WebSocket", tr("转发升级请求", "Forward WebSocket upgrade headers")).on_click(cx.listener(|this, _, _, cx| {
                    let v = &mut this.web_mut().s_ws;
                    *v = !*v;
                    cx.notify();
                })));
            }
            checks = checks.child(check("ws-ipv6", w.s_ipv6, tr("监听 IPv6", "Listen on IPv6"), tr("每个端口同时监听 [::]", "Also listen on [::] for each port")).on_click(cx.listener(|this, _, _, cx| {
                let v = &mut this.web_mut().s_ipv6;
                *v = !*v;
                cx.notify();
            })));
            if any_ssl {
                checks = checks.child(check("ws-hsts", w.s_hsts, "HSTS", tr("浏览器长期只走 HTTPS", "Instruct browsers to always use HTTPS")).on_click(cx.listener(|this, _, _, cx| {
                    let v = &mut this.web_mut().s_hsts;
                    *v = !*v;
                    cx.notify();
                })));
            }
            form = form.child(checks);
            let size = crate::ui::form_field(tr("上传大小上限", "Max upload size")).hint(tr("如 100m,留空沿用全局", "e.g. 100m, leave blank for global default")).child(crate::ui::text_field(&ins[2]));
            if kind == 0 {
                form = form.child(crate::ui::form_pair(size, crate::ui::form_field(tr("读取超时(秒)", "Read timeout (s)")).hint(tr("留空沿用全局", "Leave blank for global default")).child(crate::ui::text_field(&ins[3]))));
            } else {
                form = form.child(size);
            }
        }
        let scroll = div().id("ws-site-scroll").flex_1().min_h_0().max_h(px(600.0)).overflow_y_scroll().child(form);
        let err = w.err.clone().map(|e| (e, c::danger()));
        let foot = self.web_footer(err.or(Some((tr("保存前会用 nginx -t 检查,不通过自动还原", "Validated with nginx -t before saving; auto-reverted on failure").into(), c::ghost()))), tr("保存", "Save"), all_ok, cx);
        let head = self.web_title(if editing { tr("编辑站点", "Edit site") } else { tr("新建站点", "New site") }, tr("反向代理、静态站点或跳转;更多设置在站点管理里", "Reverse proxy, static site, or redirect; more options in site settings"), cx);
        crate::ui::modal(
            "web-dlg-site",
            DLG_W_SITE_FORM,
            cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    this.web_close(cx);
                    cx.stop_propagation();
                }
                "enter" if !e.keystroke.modifiers.shift => {
                    this.web_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [head.into_any_element(), scroll.into_any_element(), foot.into_any_element()],
        )
    }

    /// 表单输入框(方案 B):第 i 个输入框,带聚焦/出错描边
    fn web_in(&self, i: usize, err: bool, mono: bool) -> AnyElement {
        match self.web_ui().ins.get(i) {
            Some(e) => crate::ui::text_field(e).error(err).mono(mono).into_any_element(),
            None => div().into_any_element(),
        }
    }

    /// 还没有可选对象时代替下拉框的灰框
    fn web_empty_pick(ic: IconName, text: &'static str) -> Div {
        crate::ui::field_h_opt(crate::ui::FIELD_H, Some(ic), false, false, div().flex_1().text_size(px(t::TYPE_BODY)).text_color(c::ghost()).child(text))
    }

    fn web_dlg_upload(&self, _window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        if w.ins.is_empty() {
            return div().id("web-dlg-empty");
        }
        let area = |e: Option<&Entity<TextareaState>>, h: f32| {
            div()
                .h(px(h))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .px(px(4.0))
                .py(px(4.0))
                .font_family(MONO)
                .text_size(px(t::TYPE_CONTROL))
                .children(e.map(|e| Textarea::new(e).appearance(false).with_size(px(12.0 / 0.875)).h_full()))
        };
        let body = self
            .web_body()
            .child(
                div()
                    .id("web-up-drop")
                    .flex_shrink_0()
                    .h(px(84.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_dashed()
                    .border_color(c::field_border())
                    .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(c::accent_soft()).border_color(c::accent()))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.web_drop_certs(paths.paths(), window, cx)))
                    .child(icon(IconName::FileUp, 22.0, c::muted()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(tr("把证书和私钥文件拖到这里", "Drop certificate and private key files here")))
                    .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr(".pem / .crt / .cer / .key,会按内容自动分辨;也可以直接粘贴到下面", ".pem / .crt / .cer / .key, auto-detected by content; or paste below"))),
            )
            .child(crate::ui::form_field(tr("证书名", "Certificate name")).required().hint(tr("小写字母、数字、点和短横线", "Lowercase letters, digits, dots, and hyphens")).child(self.web_in(0, false, true)))
            .child(crate::ui::form_field(tr("证书", "Certificate")).note(tr("含中间证书链", "Include intermediate chain")).child(area(w.area.first(), 120.0)))
            .child(crate::ui::form_field(tr("私钥", "Private key")).hint(tr("上传后不再显示", "Not shown again after upload")).child(area(w.area.get(1), 120.0)));
        let err = w.err.clone().map(|e| (e, c::danger()));
        let foot = self.web_footer(err.or(Some((tr("会检查证书格式、私钥是否匹配、是否过期", "Validates certificate format, key match, and expiration").into(), c::ghost()))), tr("上传", "Upload"), !self.web_val(0, cx).is_empty(), cx);
        self.web_modal("web-dlg-up", DLG_W_SITE, [self.web_title(tr("上传证书", "Upload certificate"), tr("已有的证书文件", "Existing certificate files"), cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    fn web_dlg_cert_edit(&self, old: &str, _window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        let Some(ce) = self.web_state().and_then(|s| s.certs.iter().find(|c| c.name == old).cloned()) else { return div().id("web-dlg-empty") };
        if w.ins.is_empty() {
            return div().id("web-dlg-empty");
        }
        let new_name = self.web_val(0, cx);
        let renamed = new_name != old;
        let name_err = (!new_name.is_empty() && !crate::srvdata::valid_name(&new_name)).then_some(tr("只能用小写字母、数字、点、下划线和短横线", "Only lowercase letters, digits, dots, underscores, and hyphens are allowed"));
        let users = self.web_state().map(|s| s.cert_users(old)).unwrap_or_default();
        let mut name_field = crate::ui::form_field(tr("证书名", "Certificate name")).required().err(name_err).child(self.web_in(0, name_err.is_some(), true));
        name_field = name_field.hint(if users.is_empty() {
            tr("没有站点在用它", "Not used by any site").to_string()
        } else if is_en() {
            format!("{} will be updated to the new name", users.join(", "))
        } else {
            format!("{} 会同步改成新名字", users.join("、"))
        });
        let mut body = self.web_body().child(name_field);
        let area = |e: Option<&Entity<TextareaState>>, h: f32| {
            div()
                .h(px(h))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .px(px(4.0))
                .py(px(4.0))
                .font_family(MONO)
                .text_size(px(t::TYPE_CONTROL))
                .children(e.map(|e| Textarea::new(e).appearance(false).with_size(px(12.0 / 0.875)).h_full()))
        };
        match ce.meta.source.as_str() {
            "acme" => {
                let dns_list: Vec<DnsAcct> = self.web_state().map(|s| s.dns.clone()).unwrap_or_default();
                let acme_list: Vec<web::AcmeAcct> = self.web_state().map(|s| s.acme.clone()).unwrap_or_default();
                let cards = |ids: [&'static str; 2], items: [(IconName, &'static str, &'static str, bool); 2], on: [bool; 2], set: fn(&mut WebUi, bool)| {
                    let v: Vec<Stateful<Div>> = items
                        .into_iter()
                        .enumerate()
                        .map(|(i, (ic, title, desc, val))| {
                            crate::ui::option_card(ids[i], ic, title, desc, on[i]).on_click(cx.listener(move |this, _, _, cx| {
                                set(this.web_mut(), val);
                                cx.notify();
                            }))
                        })
                        .collect();
                    crate::ui::option_cards(v)
                };
                let auto = cards(["wce-a0", "wce-a1"], [(IconName::RefreshCw, tr("自动续期", "Auto-renew"), tr("到期前由服务器上的定时任务续期", "Renewed automatically by server cron before expiry"), true), (IconName::Hand, tr("手动续期", "Manual renewal"), tr("只在你点续期时更新", "Renew only when triggered manually"), false)], [w.c_auto, !w.c_auto], |w, v| w.c_auto = v);
                let method = cards(["wce-m0", "wce-m1"], [(IconName::Globe, tr("HTTP 验证", "HTTP verification"), tr("80 端口能从外网访问", "Port 80 reachable from the internet"), false), (IconName::Server, tr("DNS 验证", "DNS verification"), tr("在 DNS 里加临时记录,泛域名必须用它", "Add a temporary DNS record; required for wildcards"), true)], [!w.i_dns, w.i_dns], |w, v| w.i_dns = v);
                body = body.child(crate::ui::form_field(tr("续期", "Renewal")).child(auto)).child(crate::ui::form_field(tr("验证方式", "Verification method")).child(method));
                let ca_pick: AnyElement = if acme_list.is_empty() {
                    Self::web_empty_pick(IconName::Mail, tr("还没有证书账号", "No certificate accounts yet")).into_any_element()
                } else {
                    let items: Vec<crate::ui::MenuItem> = acme_list.iter().map(|a| crate::ui::MenuItem::new(a.email.clone()).sub(if a.ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" })).collect();
                    let sel = w.i_ca.as_ref().and_then(|id| acme_list.iter().position(|a| &a.id == id)).unwrap_or(0);
                    let ids: Vec<String> = acme_list.iter().map(|a| a.id.clone()).collect();
                    let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                    crate::ui::select_sized(
                        crate::ui::FIELD_H,
                        "wce-ca",
                        IconName::Mail,
                        items,
                        sel,
                        w.i_ca_open,
                        move |_, cx| e1.update(cx, |h, cx| {
                            let v = &mut h.web_mut().i_ca_open;
                            *v = !*v;
                            cx.notify();
                        }),
                        move |i, _, cx| e2.update(cx, |h, cx| {
                            let w = h.web_mut();
                            w.i_ca = ids.get(i).cloned();
                            w.i_ca_open = false;
                            cx.notify();
                        }),
                        move |_, cx| e3.update(cx, |h, cx| {
                            h.web_mut().i_ca_open = false;
                            cx.notify();
                        }),
                        None,
                    )
                    .into_any_element()
                };
                body = body.child(crate::ui::form_field(tr("证书账号", "Certificate account")).hint(tr("在哪个颁发机构、用哪个邮箱续期", "CA and email used for renewal")).child(ca_pick));
                if w.i_dns {
                    let pick: AnyElement = if dns_list.is_empty() {
                        Self::web_empty_pick(IconName::Cloud, tr("还没有 DNS 账号", "No DNS accounts yet")).into_any_element()
                    } else {
                        let provs = web::dns_providers();
                        let items: Vec<crate::ui::MenuItem> = dns_list.iter().map(|d| crate::ui::MenuItem::new(d.name.clone()).sub(provs.iter().find(|p| p.0 == d.provider).map_or(d.provider.clone(), |p| p.1.to_string()))).collect();
                        let sel = w.i_acct.as_ref().and_then(|id| dns_list.iter().position(|d| &d.id == id)).unwrap_or(0);
                        let ids: Vec<String> = dns_list.iter().map(|d| d.id.clone()).collect();
                        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                        crate::ui::select_sized(
                            crate::ui::FIELD_H,
                            "wce-d",
                            IconName::Cloud,
                            items,
                            sel,
                            w.i_acct_open,
                            move |_, cx| e1.update(cx, |h, cx| {
                                let v = &mut h.web_mut().i_acct_open;
                                *v = !*v;
                                cx.notify();
                            }),
                            move |i, _, cx| e2.update(cx, |h, cx| {
                                let w = h.web_mut();
                                w.i_acct = ids.get(i).cloned();
                                w.i_acct_open = false;
                                cx.notify();
                            }),
                            move |_, cx| e3.update(cx, |h, cx| {
                                h.web_mut().i_acct_open = false;
                                cx.notify();
                            }),
                            None,
                        )
                        .into_any_element()
                    };
                    body = body.child(crate::ui::form_field(tr("DNS 账号", "DNS account")).hint(tr("在哪个 DNS 服务商里添加验证记录", "DNS provider for verification records")).child(pick));
                }
            }
            "upload" => {
                body = body
                    .child(crate::ui::form_field(tr("替换证书", "Replace certificate")).note(tr("含中间证书链;不换就留空", "Include intermediate chain; leave blank to keep")).child(area(w.area.first(), 120.0)))
                    .child(crate::ui::form_field(tr("替换私钥", "Replace private key")).hint(tr("上传后不再显示", "Not shown again after upload")).child(area(w.area.get(1), 120.0)));
            }
            _ => {}
        }
        let replacing = !self.web_area_val(0, cx).trim().is_empty() || !self.web_area_val(1, cx).trim().is_empty();
        let hint = if renamed {
            tr("改名会同步改站点配置,nginx -t 不通过自动还原;请单独保存", "Renaming updates site configs and auto-reverts if nginx -t fails; save rename separately").to_string()
        } else if replacing {
            tr("会检查证书格式、私钥是否匹配、是否过期", "Validates certificate format, key match, and expiration").to_string()
        } else {
            tr("改完点保存", "Click Save when done").to_string()
        };
        let left = match &w.err {
            Some(e) => Some((e.clone(), c::danger())),
            None => Some((hint, c::ghost())),
        };
        let foot = self.web_footer(left, tr("保存", "Save"), !new_name.is_empty() && name_err.is_none(), cx);
        self.web_modal("web-dlg-cert-edit", DLG_W_SITE, [self.web_title(tr("编辑证书", "Edit certificate"), SharedString::from(format!("{} · {}", crate::srvdata::display_name(old), ce.domains.join(" "))), cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    fn web_dlg_issue(&self, _window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        if w.ins.len() < 2 {
            return div().id("web-dlg-empty");
        }
        let dns_list: Vec<DnsAcct> = self.web_state().map(|s| s.dns.clone()).unwrap_or_default();
        let acme_list: Vec<web::AcmeAcct> = self.web_state().map(|s| s.acme.clone()).unwrap_or_default();
        let wild = self.web_val(0, cx).contains('*');
        let wild_err = wild && !w.i_dns;

        // ---- 验证方式:两张选项卡片
        let mut methods: Vec<Stateful<Div>> = Vec::new();
        for (i, (d, ic, title, desc)) in [
            (false, IconName::Globe, tr("HTTP 验证", "HTTP verification"), tr("域名已解析到这台服务器,80 端口能从外网访问", "Domain points to this server and port 80 is publicly reachable")),
            (true, IconName::Server, tr("DNS 验证", "DNS verification"), tr("在 DNS 里加一条临时记录,可申请泛域名", "Add a temporary DNS record; supports wildcard domains")),
        ].into_iter().enumerate() {
            methods.push(crate::ui::option_card(("wi-m", i), ic, title, desc, w.i_dns == d).on_click(cx.listener(move |this, _, _, cx| {
                let w = this.web_mut();
                w.i_dns = d;
                w.i_warn = None;
                cx.notify();
            })));
        }

        // ---- 证书账号:下拉
        let add_ca = crate::ui::form_link("wi-ca-add", Some(IconName::Plus), tr("添加账号", "Add account")).on_click(cx.listener(|this, _, window, cx| this.web_open_acme(window, cx)));
        let ca_pick: AnyElement = if acme_list.is_empty() {
            Self::web_empty_pick(IconName::Mail, tr("还没有证书账号,先添加一个", "No certificate accounts yet; add one first")).into_any_element()
        } else {
            let items: Vec<crate::ui::MenuItem> = acme_list.iter().map(|a| crate::ui::MenuItem::new(a.email.clone()).sub(if a.ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" })).collect();
            let sel = w.i_ca.as_ref().and_then(|id| acme_list.iter().position(|a| &a.id == id)).unwrap_or(0);
            let ids: Vec<String> = acme_list.iter().map(|a| a.id.clone()).collect();
            let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
            crate::ui::select_sized(
                crate::ui::FIELD_H,
                "wi-ca",
                IconName::Mail,
                items,
                sel,
                w.i_ca_open,
                move |_, cx| {
                    e1.update(cx, |h, cx| {
                        let v = &mut h.web_mut().i_ca_open;
                        *v = !*v;
                        cx.notify();
                    })
                },
                move |i, _, cx| {
                    e2.update(cx, |h, cx| {
                        let w = h.web_mut();
                        w.i_ca = ids.get(i).cloned();
                        w.i_ca_open = false;
                        cx.notify();
                    })
                },
                move |_, cx| {
                    e3.update(cx, |h, cx| {
                        h.web_mut().i_ca_open = false;
                        cx.notify();
                    })
                },
                None,
            )
            .into_any_element()
        };

        let mut body = self
            .web_body()
            .child(
                crate::ui::form_field(tr("域名", "Domains"))
                    .required()
                    .hint(tr("多个域名用空格分隔;泛域名写 *.example.com,只能用 DNS 验证", "Separate multiple domains with spaces; wildcards (*.example.com) require DNS verification"))
                    .err(wild_err.then_some(tr("泛域名只能用 DNS 验证,请把验证方式换成 DNS", "Wildcard domains require DNS verification; switch method to DNS")))
                    .child(self.web_in(0, wild_err, true)),
            )
            .child(crate::ui::form_field(tr("证书名", "Certificate name")).note(tr("可不填,默认用第一个域名", "Optional; defaults to the first domain")).child(self.web_in(1, false, true)))
            .child(crate::ui::form_field(tr("验证方式", "Verification method")).child(crate::ui::option_cards(methods)))
            .child(crate::ui::form_field(tr("证书账号", "Certificate account")).action(add_ca).hint(tr("在哪个颁发机构、用哪个邮箱申请;邮箱用于接收到期通知", "CA and email for issuance; email receives expiry notices")).child(ca_pick));

        // ---- DNS 账号(DNS 验证时)
        if w.i_dns {
            let add_dns = crate::ui::form_link("wi-d-add", Some(IconName::Plus), tr("添加账号", "Add account")).on_click(cx.listener(|this, _, window, cx| this.web_open_dns(window, cx)));
            let pick: AnyElement = if dns_list.is_empty() {
                Self::web_empty_pick(IconName::Cloud, tr("还没有 DNS 账号,先添加一个", "No DNS accounts yet; add one first")).into_any_element()
            } else {
                let provs = web::dns_providers();
                let items: Vec<crate::ui::MenuItem> = dns_list.iter().map(|d| crate::ui::MenuItem::new(d.name.clone()).sub(provs.iter().find(|p| p.0 == d.provider).map_or(d.provider.clone(), |p| p.1.to_string()))).collect();
                let sel = w.i_acct.as_ref().and_then(|id| dns_list.iter().position(|d| &d.id == id)).unwrap_or(0);
                let ids: Vec<String> = dns_list.iter().map(|d| d.id.clone()).collect();
                let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                crate::ui::select_sized(
                    crate::ui::FIELD_H,
                    "wi-d",
                    IconName::Cloud,
                    items,
                    sel,
                    w.i_acct_open,
                    move |_, cx| {
                        e1.update(cx, |h, cx| {
                            let v = &mut h.web_mut().i_acct_open;
                            *v = !*v;
                            cx.notify();
                        })
                    },
                    move |i, _, cx| {
                        e2.update(cx, |h, cx| {
                            let w = h.web_mut();
                            w.i_acct = ids.get(i).cloned();
                            w.i_acct_open = false;
                            cx.notify();
                        })
                    },
                    move |_, cx| {
                        e3.update(cx, |h, cx| {
                            h.web_mut().i_acct_open = false;
                            cx.notify();
                        })
                    },
                    None,
                )
                .into_any_element()
            };
            body = body.child(crate::ui::form_field(tr("DNS 账号", "DNS account")).action(add_dns).hint(tr("在哪个 DNS 服务商里添加验证记录", "DNS provider for verification records")).child(pick));
        }

        // ---- 预检提醒(HTTP 验证)
        if let Some(ws) = w.i_warn.as_ref().filter(|v| !v.is_empty()) {
            let mut b = div().flex().flex_col().gap(px(6.0)).px(px(14.0)).py(px(12.0)).rounded(px(t::RADIUS_MD)).border_1().border_color(c::warn().opacity(0.35)).bg(c::warn().opacity(0.08));
            for m in ws {
                b = b.child(div().flex().flex_row().gap(px(8.0)).child(div().pt(px(1.0)).child(icon(IconName::TriangleAlert, 13.0, c::warn()))).child(div().flex_1().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(SharedString::from(m.clone()))));
            }
            body = body.child(b);
        }
        let warned = w.i_warn.as_ref().is_some_and(|v| !v.is_empty());
        let can = !self.web_val(0, cx).is_empty() && w.i_ca.is_some() && !wild_err;
        let left = match &w.err {
            Some(e) => Some((e.clone(), c::danger())),
            None if self.web_val(0, cx).is_empty() => Some((tr("填好域名就可以申请", "Enter domains to issue").to_string(), c::ghost())),
            None => Some((tr("成功后自动装上续期任务", "Auto-renewal task is installed automatically on success").to_string(), c::ghost())),
        };
        let foot = self.web_footer(left, if warned { tr("仍然申请", "Issue anyway") } else { tr("申请", "Issue") }, can, cx);
        self.web_modal("web-dlg-issue", DLG_W_ISSUE, [self.web_title(tr("申请证书", "Issue certificate"), tr("免费证书,由服务器上的 otter-helper 直接向证书颁发机构申请", "Free certificate issued directly from the CA by otter-helper on the server"), cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    fn web_dlg_dns(&self, _window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        if w.ins.len() < 3 {
            return div().id("web-dlg-empty");
        }
        let provs = web::dns_providers();
        let cur = w.d_prov.min(provs.len() - 1);
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let editing = w.d_edit.is_some();
        let prov = crate::ui::select_sized(
            crate::ui::FIELD_H,
            "wn-p",
            IconName::Cloud,
            provs.iter().map(|p| crate::ui::MenuItem::new(p.1)).collect(),
            cur,
            w.d_prov_open,
            move |_, cx| {
                e1.update(cx, |h, cx| {
                    let v = &mut h.web_mut().d_prov_open;
                    *v = !*v;
                    cx.notify();
                })
            },
            move |i, _, cx| {
                e2.update(cx, |h, cx| {
                    let w = h.web_mut();
                    w.d_prov = i;
                    w.d_prov_open = false;
                    w.d_testing = false;
                    w.d_test_res = None;
                    w.d_test_req = w.d_test_req.wrapping_add(1);
                    w.err = None;
                    cx.notify();
                })
            },
            move |_, cx| {
                e3.update(cx, |h, cx| {
                    h.web_mut().d_prov_open = false;
                    cx.notify();
                })
            },
            None,
        );
        let (keys, hints) = (provs[cur].2, provs[cur].3);
        // 密钥输入框:默认隐藏,尾部小眼睛切换明文
        let show = w.d_show;
        let loading = w.d_loading;
        let ent = cx.entity();
        let secret_in = |i: usize| -> AnyElement {
            let Some(e) = w.ins.get(i) else { return div().into_any_element() };
            let ent = ent.clone();
            if loading {
                let spin = div().size(px(28.0)).flex_shrink_0().flex().items_center().justify_center().child(crate::ui::dot_spinner(("wd-eye-spin", i), c::muted()));
                return crate::ui::text_field(e).mono(true).suffix(spin).into_any_element();
            }
            let eye = crate::ui::pri_eye(("wd-eye", i), show).on_click(move |_, window, cx| {
                ent.update(cx, |h, cx| {
                    let masked = h.web_ui().d_show;
                    h.web_mut().d_show = !masked;
                    for e in h.web_ui().ins.iter().skip(1).cloned().collect::<Vec<_>>() {
                        e.update(cx, |s, cx| s.set_masked(masked, window, cx));
                    }
                    cx.notify();
                })
            });
            crate::ui::text_field(e).mono(true).suffix(eye).into_any_element()
        };
        let mut body = self
            .web_body()
            .child(crate::ui::form_field(tr("服务商", "Provider")).child(if editing { div().h(px(crate::ui::FIELD_H)).flex().items_center().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(provs[cur].1).into_any_element() } else { prov.into_any_element() }))
            .child(crate::ui::form_field(tr("账号名", "Account name")).required().hint(tr("申请证书时用它区分账号", "Used to identify this account when issuing certificates")).child(self.web_in(0, false, false)))
            .child(crate::ui::form_field(keys[0]).required().hint(hints[0]).child(secret_in(1)));
        if !keys[1].is_empty() {
            body = body.child(crate::ui::form_field(keys[1]).required().hint(hints[1]).child(secret_in(2)));
        }
        let hint = if editing { tr("密钥默认隐藏,点右侧的眼睛查看;改了就会整体重写", "Credentials are hidden by default; click the eye icon to reveal. Any change overwrites the file") } else { tr("密钥存在服务器上(权限 600),之后不再显示", "Credentials are saved on the server (mode 600) and won't be shown again") };
        let left: (SharedString, Rgba) = match (&w.err, &w.d_test_res, w.d_testing) {
            (Some(e), _, _) => (e.clone().into(), c::danger()),
            (_, _, true) => (tr("正在本机直连测试…", "Testing connection from this machine…").into(), c::muted()),
            (_, Some(Ok(msg)), _) => (msg.clone().into(), c::online()),
            (_, Some(Err(e)), _) => (e.clone().into(), c::danger()),
            _ => (hint.into(), c::ghost()),
        };
        let can_test = !w.d_testing && !w.d_loading && w.busy.is_none() && !self.web_val(1, cx).is_empty() && (keys[1].is_empty() || !self.web_val(2, cx).is_empty());
        let test = crate::node_form::ctl_btn("wd-test", Some(IconName::Zap), if w.d_testing { tr("测试中…", "Testing…") } else { tr("测试连接", "Test connection") }, 34.0)
            .when(!can_test, |d| d.opacity(0.45))
            .when(can_test, |d| d.on_click(cx.listener(|this, _, _, cx| this.web_test_dns(cx))));
        let can_save = !self.web_val(0, cx).is_empty() && (editing || !self.web_val(1, cx).is_empty());
        let (cancel, ok) = self.web_btns(tr("保存", "Save"), can_save, cx);
        let foot = crate::ui::form_foot(Some(left), [test.into_any_element(), cancel.into_any_element(), ok.into_any_element()]);
        self.web_modal("web-dlg-dns", DLG_W_DNS, [self.web_title(if editing { tr("编辑 DNS 账号", "Edit DNS account") } else { tr("添加 DNS 账号", "Add DNS account") }, tr("用于 DNS 验证和泛域名证书。密钥保存在服务器 /opt/otter/websites/secrets/dns/,Otter 不开着服务器也能自动续期", "For DNS verification and wildcard certs. Credentials are stored in /opt/otter/websites/secrets/dns/ on the server so auto-renewal works even when Otter is closed"), cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    /// 账号列表窗口(只读内容版式:只换头尾):DNS 账号可编辑、删除,证书账号可删除;标签行右侧「添加账号」
    fn web_dlg_accounts(&self, dns: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let st = self.web_state();
        // 表格:名称列撑满,说明列和操作列定宽(规范 5.7)
        let cell = |name: String, meta: String, i: usize| {
            row(("wa-row", i))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(SharedString::from(name)))
                .child(div().w(px(110.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(meta)))
        };
        let act_w = if dns { 54.0 } else { 28.0 };
        let act = || div().w(px(act_w)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
        let header = |first: &'static str, second: &'static str| div().child(head(first).flex_1().min_w_0()).child(head(second).w(px(110.0))).child(div().w(px(act_w)));
        let mut rows = Vec::new();
        let mut empty: Option<Div> = None;
        let count;
        if dns {
            let items = st.map(|s| s.dns.clone()).unwrap_or_default();
            count = items.len();
            if items.is_empty() {
                empty = Some(Self::web_empty_pick(IconName::Cloud, tr("还没有 DNS 账号", "No DNS accounts yet")));
            }
            for (i, d) in items.iter().enumerate() {
                let (id, id2, nm) = (d.id.clone(), d.id.clone(), d.name.clone());
                let prov = web::dns_providers().into_iter().find(|p| p.0 == d.provider).map(|p| p.1).unwrap_or_else(|| tr("未知", "Unknown"));
                rows.push(
                    cell(d.name.clone(), prov.to_string(), i).child(
                        act()
                        .child(tip(icon_btn(("wad-ed", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| this.web_open_dns_edit(&id2, window, cx))))
                        .child(tip(icon_btn(("wad-del", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                            this.web_ask(
                                WebConfirm {
                                    title: tr("删除 DNS 账号", "Delete DNS account"),
                                    name: nm.clone(),
                                    detail: tr("DNS 账号", "DNS account").into(),
                                    points: vec![
                                        (IconName::Trash, c::danger(), tr("从服务器删除保存的 API 密钥", "Delete saved API credentials from the server").into()),
                                        (IconName::TriangleAlert, c::warn(), tr("用到它的泛域名证书之后无法自动续期", "Wildcard certificates using it will no longer auto-renew").into()),
                                    ],
                                    label: tr("删除账号", "Delete account"),
                                    danger: true,
                                    act: Pending::DeleteDns(id.clone()),
                                },
                                cx,
                            );
                        }))),
                    ),
                );
            }
        } else {
            let items = st.map(|s| s.acme.clone()).unwrap_or_default();
            count = items.len();
            if items.is_empty() {
                empty = Some(Self::web_empty_pick(IconName::Mail, tr("还没有证书账号", "No certificate accounts yet")));
            }
            for (i, a) in items.iter().enumerate() {
                let (id, em) = (a.id.clone(), a.email.clone());
                rows.push(
                    cell(a.email.clone(), (if a.ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" }).to_string(), i).child(act().child(tip(icon_btn(("waa-del", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                        this.web_ask(
                            WebConfirm {
                                title: tr("删除证书账号", "Delete certificate account"),
                                name: em.clone(),
                                detail: tr("证书账号", "Certificate account").into(),
                                points: vec![
                                    (IconName::Trash, c::danger(), tr("从服务器删除账号私钥", "Delete account private key from the server").into()),
                                    (IconName::TriangleAlert, c::warn(), tr("还有证书在用它时不能删除;删除后再申请要重新注册", "Cannot delete while certificates use it; must re-register to issue again after deletion").into()),
                                ],
                                label: tr("删除账号", "Delete account"),
                                danger: true,
                                act: Pending::DeleteAcme(id.clone()),
                            },
                            cx,
                        );
                    })))),
                );
            }
        }
        let list = match empty {
            Some(e) => e,
            None => table_flow(header(if dns { tr("账号名", "Account") } else { tr("邮箱", "Email") }, if dns { tr("服务商", "Provider") } else { tr("颁发机构", "CA") }), rows, true),
        };
        let add = crate::ui::form_link("wa-add", Some(IconName::Plus), tr("添加账号", "Add account")).on_click(cx.listener(move |this, _, window, cx| if dns { this.web_open_dns(window, cx) } else { this.web_open_acme(window, cx) }));
        let count_note = if is_en() { format!("{count}") } else { format!("{count} 个") };
        let body = self.web_body().child(crate::ui::form_field(tr("已有账号", "Existing accounts")).note(count_note).action(add).child(list));
        let close = crate::node_form::ctl_btn("wa-close", None, tr("关闭", "Close"), 34.0).on_click(cx.listener(|this, _, _, cx| this.web_close(cx)));
        let (title, sub, hint) = if dns {
            (tr("DNS 账号", "DNS accounts"), tr("DNS 验证和泛域名证书用的服务商账号", "DNS provider accounts for DNS verification and wildcard certificates"), tr("密钥保存在服务器上,不回显;编辑时留空就保持原密钥", "Credentials are stored on the server; leave blank when editing to keep existing keys"))
        } else {
            (tr("证书账号", "Certificate accounts"), tr("向证书颁发机构注册的 ACME 账号", "ACME accounts registered with a certificate authority"), tr("邮箱和颁发机构注册后不能改,要换就删掉重新添加", "Email and CA cannot be changed after registration; delete and re-add to change"))
        };
        let foot = crate::ui::form_foot(Some((hint.into(), c::ghost())), [close.into_any_element()]);
        self.web_modal("web-dlg-accounts", DLG_W_DNS, [self.web_title(title, sub, cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    fn web_dlg_acme(&self, _window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        if w.ins.is_empty() {
            return div().id("web-dlg-empty");
        }
        let mut cas: Vec<Stateful<Div>> = Vec::new();
        for (i, (z, l, d)) in [(false, "Let's Encrypt", tr("免费,最常用", "Free, most popular")), (true, "ZeroSSL", tr("免费,备选的颁发机构", "Free alternative CA"))].into_iter().enumerate() {
            cas.push(crate::ui::option_card(("wa-ca", i), IconName::ShieldCheck, l, d, w.i_zero == z).on_click(cx.listener(move |this, _, _, cx| {
                this.web_mut().i_zero = z;
                cx.notify();
            })));
        }
        let email = self.web_val(0, cx);
        let bad = !email.is_empty() && !email.contains('@');
        let body = self
            .web_body()
            .child(crate::ui::form_field(tr("颁发机构", "Certificate authority")).child(crate::ui::option_cards(cas)))
            .child(crate::ui::form_field(tr("邮箱", "Email")).required().hint(tr("颁发机构用它发送到期提醒;申请证书时选同一个邮箱就复用这个账号", "Used by the CA for expiry reminders; select the same email to reuse this account")).err(bad.then_some(tr("邮箱格式不对", "Invalid email format"))).child(self.web_in(0, bad, true)));
        let err = w.err.clone().map(|e| (e, c::danger()));
        let foot = self.web_footer(err.or(Some((tr("账号私钥保存在服务器上,只有 root 能读", "Account private key is stored on the server, readable only by root").into(), c::ghost()))), tr("注册", "Register"), email.contains('@'), cx);
        self.web_modal("web-dlg-acme", DLG_W_DNS, [self.web_title(tr("添加证书账号", "Add certificate account"), tr("在服务器上向颁发机构注册 ACME 账号,申请证书时使用", "Register an ACME account with the CA on the server for issuing certificates"), cx).into_any_element(), body.into_any_element(), foot.into_any_element()], cx)
    }

    /// 整体配置抽屉:直接编辑 nginx.conf,保存走「原地写入 → nginx -t → reload,失败还原」
    fn web_dlg_conf(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
            .child(icon(IconName::FileText, 16.0, c::secondary()))
            .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(tr("配置修改 · nginx.conf", "Edit config · nginx.conf")))
            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("保存前会用 nginx -t 检查,不通过自动还原", "Validated with nginx -t before saving; auto-reverted on failure")))
            .child(tip(icon_btn(("web-conf-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.web_close(cx))), tr("关闭", "Close")));
        let ed = self.web_ui().conf_ed.clone();
        let body = div().flex_1().min_h_0().overflow_hidden().children(ed.map(|e| gpui_kit::component::input::Editor::new(&e).appearance(false).h_full()));
        let err = self.web_ui().err.clone().map(|e| (e, c::danger()));
        let foot = self.web_footer(err, tr("保存", "Save"), true, cx);
        crate::ui::drawer("web-conf", 860.0, false, |_, _, _| {}, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element()
    }

    /// 打开整体配置抽屉:编辑器预填服务器上现在的 nginx.conf
    fn web_conf_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.web_state().and_then(|s| s.nginx_conf.clone()) else { return };
        let ed = cx.new(|cx| gpui_kit::component::input::EditorState::new(window, cx).language("bash").line_number(true));
        ed.update(cx, |s, cx| s.set_value(text.as_str(), window, cx));
        cx.observe(&ed, |_, _, cx| cx.notify()).detach();
        let w = self.web_mut();
        w.conf_ed = Some(ed);
        w.err = None;
        w.dlg = Some(Dlg::Conf);
        cx.notify();
    }

    /// 日志抽屉:和容器日志同一套(`logpane`),页签切换访问日志 / 错误日志
    fn web_log_drawer(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let w = self.web_ui();
        let name = w.log_site.clone().unwrap_or_else(|| "OpenResty".to_string());
        let sub = div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if w.log_site.is_some() { tr("站点日志", "Site log") } else { tr("全局日志", "Global log") });
        let tabs = [(tr("访问日志", "Access log"), false), (tr("错误日志", "Error log"), true)].map(|(label, err)| {
            crate::ui::page_tab(("web-log-tab", err as usize), label, None, w.log_err == err)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.web_ui().log_err != err {
                        let site = this.web_ui().log_site.clone();
                        this.web_open_logs(site, err, cx);
                    }
                }))
                .into_any_element()
        });
        let close = drawer_close("web-log-close").on_click(cx.listener(|this, _, _, cx| this.web_close(cx)));
        let head = drawer_head(IconName::ScrollText, name, sub, tabs, close);
        let body = self.log_pane("web-log", &w.logs, |h| &mut h.web_mut().logs, tr("这份日志是空的", "This log is empty"), cx);
        crate::ui::drawer("web-log-drawer", drawer_width(window), true, cx.listener(|this, _, _, cx| this.web_close(cx)), [head.into_any_element(), body]).on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.web_close(cx);
                cx.stop_propagation();
            }
        }))
    }
}

/// 把 nginx 的 listen 指令收成简短的端口列表:去掉地址、IPv6 重复和 default_server 之类的修饰,只留端口和 ssl / quic
/// (`80 default_server`、`[::]:80 default_server`、`443 ssl default_server` → `80 · 443 ssl`)
fn listen_summary(listen: &[String]) -> String {
    let mut seen: Vec<String> = Vec::new();
    for l in listen {
        let mut it = l.split_whitespace();
        let Some(addr) = it.next() else { continue };
        let port = addr.rsplit(':').next().unwrap_or(addr);
        let flags: Vec<&str> = it.filter(|f| matches!(*f, "ssl" | "quic")).collect();
        let item = if flags.is_empty() { port.to_string() } else { format!("{port} {}", flags.join(" ")) };
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen.join(" · ")
}

#[cfg(test)]
mod listen_summary_tests {
    use super::listen_summary;

    #[test]
    fn collapses_ipv6_and_modifiers() {
        let l: Vec<String> = ["80 default_server", "[::]:80 default_server", "443 ssl default_server", "[::]:443 ssl default_server", "443 quic reuseport"].iter().map(|x| x.to_string()).collect();
        assert_eq!(listen_summary(&l), "80 · 443 ssl · 443 quic");
        assert_eq!(listen_summary(&["127.0.0.1:8080".to_string()]), "8080");
        assert_eq!(listen_summary(&[]), "");
    }
}

//! 服务器运维页:进程、服务、存储、计划任务。
//!
//! 数据来自 SSH 命令的输出(脚本和解析在 `crate::sysops`),和 Docker 互不依赖:没装 Docker 的服务器也能用。
//! 读取类命令不需要 root;结束进程、启停服务这类操作走 sudo(免密,或用节点保存的密码)。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::component::input::InputState;

use super::super::*;
use super::dockerpages::{DockAsk, head, icon_btn, icon_btn_busy, row, small, table_flow};
use crate::docker::Action;
use crate::i18n::{is_en, tr};
use crate::sysops::{self, CronInfo, Job, Kind, Mount, Proc, Service};
use super::spacelens::LensStore;

/// 进程列表的刷新间隔
fn proc_every() -> Duration {
    Duration::from_secs(crate::prefs::proc_secs())
}
/// 发出结束后等多久,进程还在就提供强制结束
const FORCE_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) enum ProcSort {
    #[default]
    Cpu,
    Mem,
    Pid,
}

#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) enum SvcFilter {
    #[default]
    All,
    Running,
    Stopped,
    Failed,
}

#[derive(Default)]
pub(crate) struct SysUi {
    search: Option<Entity<InputState>>,
    /// 上次同步时在哪一页(换页时清掉搜索、重新读取)
    shown: Option<Page>,
    procs: Option<Result<Vec<Proc>, String>>,
    services: Option<Result<Vec<Service>, String>>,
    pub(super) storage: Option<Result<Vec<Mount>, String>>,
    pub(super) cron: Option<Result<CronInfo, String>>,
    /// 防火墙页的状态和新增规则表单
    pub(super) fw: Option<Result<crate::firewall::FwInfo, String>>,
    pub(super) fwf: super::firewallpage::FwForm,
    /// 工具箱页的状态
    pub(super) tool: super::toolboxpage::ToolUi,
    /// 存储页的空间透镜(点开的挂载点和扫描结果)
    pub(super) lens: Option<LensStore>,
    /// 透镜扫描的编号,每次扫描加一
    pub(super) lens_seq: u64,
    pub(super) asked: HashMap<Kind, Instant>,
    pub(super) inflight: HashSet<Kind>,
    /// 网站页的状态和表单
    pub(super) web: super::websites::WebUi,
    sort: ProcSort,
    filter: SvcFilter,
    /// 计划任务的新增/编辑表单:None 是没打开,Some(None) 是新增,Some(Some(行号)) 是编辑 crontab 里的那一行
    pub(super) cron_form: Option<Option<usize>>,
    /// 运行日志抽屉:打开的是 (任务名, 日志文件)
    pub(super) cron_log: Option<(String, String)>,
    pub(super) cron_logs: super::logpane::LogPane,
    /// 发出去还没回来的读取是哪个文件:换了任务后旧结果要丢掉
    pub(super) cron_log_pending: Option<String>,
    /// 保存定时备份前,正在把备份存储配到服务器上:(进度, 要装的任务, 要迁移的旧 crontab 文本)
    pub(super) cron_ens: Option<(crate::backupstore_ui::Ensure, Job, Option<String>)>,
    /// 存储页的挂载表单
    pub(super) mt: super::mountform::MountUi,
    /// 计划、命令两个输入框
    pub(super) cron_inputs: Option<Vec<Entity<InputState>>>,
    /// 自定义命令的多行输入框
    pub(super) cron_cmd: Option<Entity<gpui_kit::component::input::TextareaState>>,
    /// 表单里输入框以外的状态(任务类型、运行时间、备份的实例和库)
    pub(super) cf: super::cronform::CronUi,
    demo_filled: bool,
    /// 窗口当前是否在前台、是否失去过焦点(只有前台才自动读;重新获得焦点时读一次)
    active: bool,
    blurred: bool,
    /// 已经发出「结束」的进程和发出的时间;过 1 秒还在,就把「结束」换成「强制结束」
    killed: HashMap<u32, Instant>,
    /// 刚点删除的计划任务所在行(crontab 行号),让转圈出现在这一行
    pub(super) cron_row: Option<usize>,
    /// 空间透镜里悬停的子目录下标(圆环高亮对应的一段)
    pub(super) lens_hover: Option<String>,
    /// 透镜里已经展开的块(完整路径)
    pub(super) lens_open: HashSet<String>,
    /// 双击放大的目录栈,最后一个当顶层;空是整个挂载点
    pub(super) lens_zoom: Vec<String>,
    /// 扫描前等确认的大存储:(挂载点, 已用 KiB, 是不是网络存储)
    pub(super) lens_ask: Option<(String, u64, bool)>,
    /// 正在做访问检查的挂载点:(路径, 已用 KiB, 是不是网络存储)
    pub(super) lens_probe: Option<(String, u64, bool)>,
    /// 并行的两路访问检查结果:登录用户、root;`lens_pr_asked` 表示 root 那路已经发出
    pub(super) lens_pl: Option<Result<String, String>>,
    pub(super) lens_pr: Option<Result<String, String>>,
    pub(super) lens_pr_asked: bool,
    /// 透镜画布的实际大小(像素,canvas 量出来的),色块按它排版
    pub(super) lens_size: std::rc::Rc<std::cell::Cell<(f32, f32)>>,
    /// 右键菜单:(块的完整路径, 点击位置)
    pub(super) lens_menu: Option<(String, Point<Pixels>)>,
    /// 正在走删除流程的块
    pub(super) lens_del: Option<super::spacelens::LensDel>,
}

fn spec(p: Page) -> Option<(Kind, &'static str)> {
    match p {
        Page::Processes => Some((Kind::Procs, sysops::PROCS_SCRIPT)),
        Page::Services => Some((Kind::Services, sysops::SERVICES_SCRIPT)),
        Page::Storage => Some((Kind::Storage, sysops::STORAGE_SCRIPT)),
        Page::Cron => Some((Kind::Cron, sysops::CRON_SCRIPT)),
        Page::Firewall => Some((Kind::Firewall, crate::firewall::READ_SCRIPT)),
        // 网站页和拓扑页的脚本是动态生成的(见 `sys_sync`)
        Page::Websites => Some((Kind::Web, "")),
        _ => None,
    }
}

/// 新结果替换旧的;新结果是错误而旧的是好数据时保留旧的(重读失败不清掉已经显示的内容)
fn keep_old<T>(slot: &mut Option<Result<T, String>>, new: Result<T, String>) {
    if new.is_err() && matches!(slot, Some(Ok(_))) {
        return;
    }
    *slot = Some(new);
}

/// 页面停留时自动重读的间隔(进程页另有自己的间隔;网站页见 `web_reload_due`)
fn reload_every(k: Kind) -> Option<Duration> {
    match k {
        Kind::Services | Kind::Cron | Kind::Firewall => Some(Duration::from_secs(crate::prefs::page_secs())),
        Kind::Storage => Some(Duration::from_secs(crate::prefs::page_secs())),
        _ => None,
    }
}

pub(crate) fn chip(id: (&'static str, usize), label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    let label: SharedString = label.into();
    let probe = crate::ui_ctl::is_recording().then(|| crate::ui_ctl::UiProbe::new("tab", label.to_string()).selected(active));
    div()
        .id(id)
        .relative()
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(px(t::TYPE_CONTROL))
        .when(active, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
        .when(!active, |d| d.rounded(px(t::RADIUS_MD)).border_1().border_color(gpui_kit::transparent_black()).text_color(c::muted()).hover(|s| s.bg(c::field_hover()).text_color(c::secondary())))
        .child(label)
        .children(probe)
}

pub(crate) fn tip(b: Stateful<Div>, text: &'static str) -> Stateful<Div> {
    b.relative()
        .children(crate::ui_ctl::probe("button", text))
        .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(text.into())).into())
}

fn cell(w: f32, s: impl Into<SharedString>) -> Div {
    div().w(px(w)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(s.into())
}

fn mono_cell(w: f32, s: impl Into<SharedString>, color: Rgba) -> Div {
    div().w(px(w)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(color).child(s.into())
}

pub(super) fn message(icon_name: IconName, title: &'static str, detail: String) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .child(empty_state(icon_name, title, tr("处理后点右上角「刷新」重试", "Click Refresh in the top-right to retry after resolving")))
        .child(div().pb(px(60.0)).px(px(24.0)).flex().justify_center().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(SharedString::from(detail)))
        .into_any_element()
}

pub(super) fn reading(what: &'static str) -> AnyElement {
    let msg = if is_en() { format!("{what}…") } else { format!("正在{what}…") };
    crate::ui::loading(msg).into_any_element()
}

fn job(label: &str, target: &str, script: String, reload: (Kind, &str)) -> Job {
    Job { label: label.into(), target: target.into(), script, root: true, input: None, reload: Some((reload.0, reload.1.to_string(), false)), guard: None, secs: 0, calm: false }
}

fn svc_ask(title: &'static str, body: &'static str, verb: &'static str, cmd: &str, ic: IconName, name: String) -> DockAsk {
    let j = job(verb, &name, sysops::svc_cmd(cmd, &name), (Kind::Services, sysops::SERVICES_SCRIPT));
    DockAsk { title, tile: ic, name, detail: tr("服务", "Service"), body, label: verb, action: Action::Sys(j), list: Vec::new() }
}

fn usage_color(pct: u8) -> Rgba {
    if pct >= 90 {
        c::danger()
    } else if pct >= 80 {
        c::warn()
    } else {
        c::online()
    }
}

fn bar(frac: f32, w: f32, color: Rgba) -> Div {
    div().w(px(w)).h(px(6.0)).flex_shrink_0().rounded_full().bg(c::idle_soft()).overflow_hidden().child(div().h_full().w(px((w * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { 2.0 } else { 0.0 }))).rounded_full().bg(color))
}

impl Home {
    pub(super) fn sys_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref())
    }

    /// 刷新按钮:当前页的数据重新读
    /// 换了标签/节点:整个运维页状态回到初始(数据和表单都是上一台服务器的)
    pub(crate) fn sys_clear(&mut self) {
        self.dock.sys = SysUi::default();
    }

    pub(crate) fn sys_reset(&mut self) {
        self.dock.sys.asked.clear();
        self.dock.sys.inflight.clear();
        // 透镜重新扫一遍挂载点
        let root = self.dock.sys.lens.as_ref().filter(|l| !l.is_demo() && !l.probing).map(|l| (l.root.clone(), l.total, l.as_root));
        if let Some((path, total, as_root)) = root {
            self.lens_begin_as(&path, total, as_root);
        }
    }

    /// Docker/SSH 连接被替换或重建:旧连接上尚未返回的运维页请求永远不会再回调,清掉在途标记与挂起的忙态
    pub(crate) fn sys_reconnected(&mut self) {
        self.dock.sys.asked.clear();
        self.dock.sys.inflight.clear();
        self.web_reconnected();
    }

    /// 进程页在前台、上一次读取已经返回且过了刷新间隔:需要重绘来触发下一次读取
    pub(crate) fn sys_due(&self) -> bool {
        // 刚过了 1 秒的「结束」:重绘一次,把按钮换成强制结束
        let force_now = self.page == Page::Processes && self.dock.sys.killed.values().any(|t| t.elapsed() >= FORCE_AFTER && t.elapsed() < FORCE_AFTER + Duration::from_millis(900));
        force_now || self.cron_log_due() || self.web_due() || self.api_due() || (self.page == Page::Processes && self.dock.sys.active && !self.demo && !self.dock.sys.inflight.contains(&Kind::Procs) && self.dock.sys.asked.get(&Kind::Procs).is_some_and(|t| t.elapsed() >= proc_every())) || spec(self.page).is_some_and(|(k, _)| self.sys_reload_due(k))
    }

    /// 服务、存储、计划任务页:窗口在前台、没有在编辑、上次读取已返回且过了间隔,该重读了
    fn sys_reload_due(&self, kind: Kind) -> bool {
        let Some(every) = reload_every(kind) else { return false };
        let s = &self.dock.sys;
        s.active && !self.demo && spec(self.page).is_some_and(|(k, _)| k == kind) && s.cron_form.is_none() && !s.inflight.contains(&kind) && s.asked.get(&kind).is_some_and(|t| t.elapsed() >= every)
    }

    /// 记下刚发出的结束操作(`dock_act` 调用)
    pub(crate) fn sys_note(&mut self, j: &Job) {
        if j.label.ends_with("结束进程") || j.label.ends_with("process") {
            if let Ok(pid) = j.target.parse::<u32>() {
                self.dock.sys.killed.insert(pid, Instant::now());
            }
        }
    }

    pub(super) fn sys_ask(&mut self, kind: Kind, script: &str, root: bool) {
        self.dock.sys.asked.insert(kind, Instant::now());
        self.dock.sys.inflight.insert(kind);
        if let Some(d) = self.sys_docker() {
            d.sys_load(kind, script, root);
        }
    }

    pub(super) fn sys_run(&mut self, job: Job, cx: &mut Context<Self>) {
        self.dock_act(Action::Sys(job), cx);
    }

    pub(super) fn sys_store(&mut self, kind: Kind, res: Result<String, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.sys.inflight.remove(&kind);
        let s = &mut self.dock.sys;
        match kind {
            Kind::Procs => {
                keep_old(&mut s.procs, res.and_then(|t| sysops::parse_procs(&t)));
                // 已经结束的进程不用再记
                if let Some(Ok(l)) = &s.procs {
                    s.killed.retain(|pid, _| l.iter().any(|p| p.pid == *pid));
                }
            }
            Kind::Services => keep_old(&mut s.services, res.and_then(|t| sysops::parse_services(&t))),
            Kind::Storage => keep_old(&mut s.storage, res.and_then(|t| sysops::parse_storage(&t))),
            Kind::Cron => keep_old(&mut s.cron, res.map(|t| sysops::parse_cron(&t))),
            Kind::CronLog => self.cron_log_loaded(res),
            Kind::Firewall => keep_old(&mut s.fw, res.map(|t| crate::firewall::parse(&t))),
            Kind::ToolPorts | Kind::ToolNet | Kind::ToolTime | Kind::ToolSwap | Kind::ToolHost | Kind::ToolSysctl | Kind::ToolSsh | Kind::ToolUsers | Kind::ToolF2b => self.tool_loaded(kind, res),
            Kind::Web => self.web_loaded(res, cx),
            Kind::WebOp => self.web_op_done(res, cx),
            Kind::WebPoll => self.web_polled(res, cx),
            Kind::WebLog => self.web_log_loaded(res),
            Kind::ComposeFile | Kind::ComposeEnv => {}
            Kind::Probe => self.lens_probed(false, res, cx),
            Kind::ProbeRoot => self.lens_probed(true, res, cx),
            Kind::Remove => self.lens_removed(res, cx),
        }
        let _ = (window, cx);
    }

    /// 每次渲染前调用(运维页在前台时):建搜索框、收新数据、按需要发起读取
    pub(crate) fn sys_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.page;
        if page != Page::Websites {
            self.web_page_left();
        }
        if page == Page::Toolbox {
            self.toolbox_sync(window, cx);
            return;
        }
        let Some((kind, script)) = spec(page) else {
            // 应用页支持原地弹出网站抽屉，需持续消费 Kind::Web / WebOp 等返回结果
            if page == Page::Apps && !self.demo {
                if let Some(d) = self.sys_docker() {
                    let got: Vec<(Kind, Result<String, String>)> = [Kind::Web, Kind::WebOp, Kind::WebPoll, Kind::WebLog]
                        .into_iter()
                        .filter_map(|k| d.sys_take(k).map(|r| (k, r)))
                        .collect();
                    self.web_pump();
                    for (k, r) in got {
                        self.sys_store(k, r, window, cx);
                    }
                }
            }
            return;
        };
        if self.dock.sys.search.is_none() {
            let s = cx.new(|cx| InputState::new(window, cx).placeholder(tr("搜索", "Search")));
            cx.observe(&s, |_, _, cx| cx.notify()).detach();
            self.dock.sys.search = Some(s);
        }
        if self.dock.sys.shown != Some(page) {
            self.dock.sys.shown = Some(page);
            self.dock.sys.asked.remove(&kind);
            self.dock.sys.cron_form = None;
            self.dock.sys.cron_log = None;
            self.dock.sys.mt.form = None;
            self.lens_close();
            if let Some(s) = self.dock.sys.search.clone() {
                s.update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        if self.demo {
            self.sys_demo();
            if page == Page::Websites {
                self.web_demo();
            }
            if page == Page::Firewall {
                self.fw_debug_tab();
            }
            if page == Page::Firewall && !self.dock.sys.fwf.open && self.dock.sys.fwf.inputs.is_none() && std::env::var_os("OTTER_FW_FORM").is_some() {
                self.fw_open(window, cx);
            }
            // 调试:截图时直接打开挂载表单(OTTER_MOUNT_FORM=new|edit|cifs)
            if page == Page::Storage && self.dock.sys.mt.form.is_none() && std::env::var_os("OTTER_MOUNT_FORM").is_some() {
                let nas = match &self.dock.sys.storage {
                    Some(Ok(l)) => l.iter().position(|m| m.mount == "/mnt/nas"),
                    _ => None,
                };
                match std::env::var("OTTER_MOUNT_FORM").as_deref() {
                    Ok("edit") => self.mount_open(nas, window, cx),
                    Ok("cifs") => {
                        self.mount_open(None, window, cx);
                        self.mount_set_kind(crate::mounts::MountKind::Cifs, window, cx);
                    }
                    _ => self.mount_open(None, window, cx),
                }
                if std::env::var_os("OTTER_MOUNT_ADV").is_some() {
                    self.dock.sys.mt.adv = true;
                }
            }
            // 调试:截图时直接打开编辑表单
            if page == Page::Cron && self.dock.sys.cron_form.is_none() && self.dock.sys.cron_inputs.is_none() && std::env::var_os("OTTER_CRON_FORM").is_some() {
                match std::env::var("OTTER_CRON_FORM").as_deref() {
                    Ok("log") => self.cron_log_open("备份数据库", "/opt/otter/databases/logs/backup-pg-main.log"),
                    Ok("new") => self.cron_open(None, "", "", window, cx),
                    Ok("prune") => self.cron_open_file("/etc/cron.d/otter-docker-prune-a1b2c3", "0 4 * * 0", "/opt/otter/docker/bin/prune-a1b2c3.sh # otter:docker-prune id=a1b2c3 opts=dangling,containers days=7", window, cx),
                    Ok("cert") => self.cron_open_file("/etc/cron.d/otter-websites", "17 3 * * *", "/opt/otter/websites/bin/renew.sh", window, cx),
                    Ok("backup") => self.cron_open(Some(2), "30 2 * * *", "/opt/otter/databases/bin/backup-pg-main.sh # otter:db-backup dbs=shop,blog keep=7", window, cx),
                    _ => self.cron_open(Some(1), "0 3 * * *", "/usr/local/bin/backup.sh --full", window, cx),
                }
            }
            return;
        }
        let got: Vec<(Kind, Result<String, String>)> = match self.sys_docker() {
            Some(d) => [kind, Kind::CronLog, Kind::Probe, Kind::ProbeRoot, Kind::Remove, Kind::WebOp, Kind::WebPoll, Kind::WebLog].into_iter().filter_map(|k| d.sys_take(k).map(|r| (k, r))).collect(),
            None => return,
        };
        self.lens_pump();
        self.web_pump();
        self.cron_pump();
        for (k, r) in got {
            self.sys_store(k, r, window, cx);
        }
        if kind == Kind::Web && page == Page::Websites {
            self.web_entered(window.is_window_active());
        }
        // 窗口在后台不读;重新获得焦点时重读一次(类似 SWR 的 revalidate on focus)
        let active = window.is_window_active();
        let refocus = active && self.dock.sys.blurred;
        self.dock.sys.active = active;
        self.dock.sys.blurred = !active;
        if refocus && kind != Kind::Web {
            self.dock.sys.asked.remove(&kind);
        }
        let idle = !self.dock.sys.inflight.contains(&kind);
        let due = match self.dock.sys.asked.get(&kind) {
            None => true,
            Some(t) => active && ((kind == Kind::Procs && t.elapsed() >= proc_every()) || (kind == Kind::Web && self.web_reload_due()) || self.sys_reload_due(kind)),
        };
        if idle && due {
            if kind == Kind::Web {
                self.sys_ask(kind, &crate::web::state_script(), true);
            } else {
                self.sys_ask(kind, script, kind == Kind::Firewall);
            }
        }
    }

    fn sys_demo(&mut self) {
        if self.dock.sys.demo_filled {
            return;
        }
        self.dock.sys.demo_filled = true;
        let s = &mut self.dock.sys;
        s.procs = Some(sysops::parse_procs(DEMO_PROCS));
        s.services = Some(sysops::parse_services(DEMO_SERVICES));
        s.storage = Some(sysops::parse_storage(DEMO_STORAGE));
        s.cron = Some(Ok(sysops::parse_cron(DEMO_CRON)));
        s.fw = Some(Ok(crate::firewall::parse(super::firewallpage::demo_fw())));
        if std::env::var_os("OTTER_SYS_TOP").is_some() {
            s.lens = Some(LensStore::mock("/"));
            // 截图用:OTTER_LENS_HOVER=/var/lib  OTTER_LENS_OPEN="/var/lib;/usr"
            s.lens_hover = std::env::var("OTTER_LENS_HOVER").ok();
            s.lens_open = std::env::var("OTTER_LENS_OPEN").map(|v| v.split(';').filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default();
        }
    }

    fn sys_query(&self, cx: &App) -> String {
        self.dock.sys.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default()
    }

    // ---- 页头 ----

    pub(crate) fn sys_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v: Vec<AnyElement> = Vec::new();
        let search = |s: Entity<InputState>| crate::ui::text_field(&s).bar().w(px(220.0)).icon(IconName::Search).into_any_element();
        match self.page {
            Page::Processes => {
                let mut row = div().flex().flex_row().items_center().gap(px(2.0));
                for (i, (label, k)) in [("CPU", ProcSort::Cpu), (tr("内存", "Memory"), ProcSort::Mem), ("PID", ProcSort::Pid)].into_iter().enumerate() {
                    row = row.child(chip(("ps-sort", i), label, self.dock.sys.sort == k).on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.sys.sort = k;
                        cx.notify();
                    })));
                }
                v.push(small(tr("排序", "Sort"), c::ghost()).into_any_element());
                v.push(row.into_any_element());
                v.extend(self.dock.sys.search.clone().map(search));
            }
            Page::Services => {
                let mut row = div().flex().flex_row().items_center().gap(px(2.0));
                for (i, (label, k)) in [(tr("全部", "All"), SvcFilter::All), (tr("运行中", "Running"), SvcFilter::Running), (tr("已停止", "Stopped"), SvcFilter::Stopped), (tr("失败", "Failed"), SvcFilter::Failed)].into_iter().enumerate() {
                    row = row.child(chip(("sv-filter", i), label, self.dock.sys.filter == k).on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.sys.filter = k;
                        cx.notify();
                    })));
                }
                v.push(row.into_any_element());
                v.extend(self.dock.sys.search.clone().map(search));
            }
            Page::Websites => v.extend(self.web_header_actions(cx)),
            Page::Firewall => v.extend(self.fw_header_actions(cx)),
            Page::Storage => {
                if matches!(self.dock.sys.storage, Some(Ok(_))) {
                    v.push(button("mt-add", IconName::Plus, tr("挂载", "Mount")).on_click(cx.listener(|this, _, window, cx| this.mount_open(None, window, cx))).into_any_element());
                }
            }
            Page::Cron => {
                if matches!(self.dock.sys.cron, Some(Ok(_))) {
                    v.push(button("cron-add", IconName::Plus, tr("新增任务", "New Job")).on_click(cx.listener(|this, _, window, cx| this.cron_open(None, "", "", window, cx))).into_any_element());
                }
            }
            _ => {}
        }
        v
    }

    pub(crate) fn sys_subtitle(&self) -> Option<String> {
        let n = &self.node().name;
        match self.page {
            Page::Processes => Some(match &self.dock.sys.procs {
                Some(Ok(l)) => {
                    let s = crate::prefs::proc_secs();
                    if is_en() { format!("{} processes on {n}, refreshes every {s}s", l.len()) } else { format!("{n} 上 {} 个进程,每 {s} 秒刷新", l.len()) }
                }
                _ => {
                    let s = crate::prefs::proc_secs();
                    if is_en() { format!("Running processes on {n}, refreshes every {s}s") } else { format!("{n} 上正在运行的进程,每 {s} 秒刷新") }
                }
            }),
            Page::Services => Some(match &self.dock.sys.services {
                Some(Ok(l)) => {
                    let failed = l.iter().filter(|s| s.failed()).count();
                    let run = l.iter().filter(|s| s.running()).count();
                    if is_en() {
                        format!("{} services on {n}, {run} running{}", l.len(), if failed > 0 { format!(", {failed} failed") } else { String::new() })
                    } else {
                        format!("{n} 上 {} 个服务,{run} 个运行中{}", l.len(), if failed > 0 { format!(",{failed} 个失败") } else { String::new() })
                    }
                }
                _ => if is_en() { format!("Services on {n}") } else { format!("{n} 上的服务") },
            }),
            Page::Storage => Some(if is_en() { format!("Disks & mounts on {n}; click a row to inspect largest directories") } else { format!("{n} 的磁盘和挂载点,点一行看里面最大的目录") }),
            Page::Websites => Some(self.web_subtitle()),
            Page::Cron => Some(match &self.dock.sys.cron {
                Some(Ok(i)) => if is_en() {
                    format!("{} cron jobs & {} systemd timers on {n}; only your own crontab is editable", i.jobs.len(), i.timers.len())
                } else {
                    format!("{n} 上 {} 个计划任务、{} 个 systemd 定时器;只能改自己的 crontab", i.jobs.len(), i.timers.len())
                },
                _ => if is_en() {
                    format!("Crontab & systemd timers on {n}; only your own crontab is editable")
                } else {
                    format!("{n} 上的 crontab 和 systemd 定时器;只能改自己的 crontab")
                },
            }),
            Page::Firewall => Some(self.fw_subtitle()),
            Page::Toolbox => Some(if is_en() { format!("Security, network diagnostics, and system tuning tools on {n}") } else { format!("{n} 上的安全防护、网络诊断与系统调优常用工具") }),
            _ => None,
        }
    }

    pub(crate) fn sys_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Processes => self.procs_page(cx),
            Page::Services => self.services_page(cx),
            Page::Storage => self.storage_page(cx),
            Page::Websites => self.web_page(cx),
            Page::Firewall => self.firewall_page(cx),
            Page::Toolbox => self.toolbox_page(cx),
            _ => self.cron_page(cx),
        }
    }

    // ---- 进程 ----

    fn cron_jobs_header() -> Div {
        div().child(head(tr("来源", "Source")).w(px(170.0))).child(head(tr("计划", "Schedule")).w(px(190.0))).child(head(tr("用户", "User")).w(px(72.0))).child(head(tr("命令", "Command")).flex_1().min_w_0()).child(div().w(px(68.0)))
    }

    fn cron_timers_header() -> Div {
        div().child(head(tr("定时器", "Timer")).w(px(280.0))).child(head(tr("触发", "Activates")).flex_1().min_w_0()).child(head(tr("下次运行", "Next Run")).w(px(220.0)))
    }

    /// 计划任务页有两张表:滚到第二张的表头碰到吸顶条时,吸顶的表头换成第二张的。
    /// 表头位置按固定行高估算(卡片标题 + 间距 30,外框 2,表头 34,行 44,空表 56,卡片间隔 18)
    fn cron_list_header(&self) -> Option<Div> {
        let Some(Ok(info)) = &self.dock.sys.cron else { return None };
        let body = |n: usize| if n == 0 { 56.0 } else { n as f32 * 44.0 };
        let card1 = 30.0 + 2.0 + 34.0 + body(info.jobs.len());
        let timers_head_top = crate::ui::DOCK_HEAD_H + card1 + 18.0 + 30.0 + 1.0;
        let off = (-f32::from(self.page_scroll.offset().y)).min(f32::from(self.page_scroll.max_offset().y));
        // 吸顶条里表头槽的顶边离视口顶 10 + 32 + 8
        let slot = 10.0 + crate::ui::SEARCH_H + crate::ui::TABS_GAP;
        let second = !info.timers.is_empty() && timers_head_top - off <= slot;
        if second {
            Some(Self::cron_timers_header())
        } else if info.jobs.is_empty() {
            None
        } else {
            Some(Self::cron_jobs_header())
        }
    }

    /// 进程、服务页吸顶用的表头(列表读到了才有)
    pub(crate) fn sys_list_header(&self) -> Option<Div> {
        let narrow = self.dock.view_w < 900.0;
        match self.page {
            Page::Processes if matches!(self.dock.sys.procs, Some(Ok(_))) => Some(Self::procs_header(narrow)),
            Page::Services if matches!(self.dock.sys.services, Some(Ok(_))) => Some(Self::services_header(narrow)),
            Page::Cron => self.cron_list_header(),
            _ => None,
        }
    }

    pub(crate) fn procs_header(narrow: bool) -> Div {
        let mut header = div().child(head("PID").w(px(64.0))).child(head(tr("程序", "Process")).w(px(120.0))).child(head(tr("命令", "Command")).flex_1().min_w_0()).child(head(tr("用户", "User")).w(px(80.0))).child(head(tr("内存", "Memory")).w(px(72.0)).text_right()).child(head("CPU").w(px(56.0)).text_right());
        if !narrow {
            header = header.child(head(tr("运行时长", "Elapsed")).w(px(88.0)).text_right());
        }
        header = header.child(div().w(px(40.0)));
        header
    }

    fn procs_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.dock.sys.procs {
            None => return reading(tr("读取服务器上的进程", "Loading processes")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了进程列表", "Failed to load processes"), e.clone()),
            Some(Ok(l)) => l,
        };
        let q = self.sys_query(cx);
        let mut v: Vec<&Proc> = list.iter().filter(|p| q.is_empty() || p.cmd.to_lowercase().contains(&q) || p.user.to_lowercase().contains(&q) || p.pid.to_string().contains(&q)).collect();
        match self.dock.sys.sort {
            ProcSort::Cpu => v.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(a.pid.cmp(&b.pid))),
            ProcSort::Mem => v.sort_by(|a, b| b.rss_kb.cmp(&a.rss_kb).then(a.pid.cmp(&b.pid))),
            ProcSort::Pid => v.sort_by_key(|p| p.pid),
        }
        let total = v.len();
        v.truncate(200);
        let narrow = self.dock.view_w < 900.0;
        // 列:PID | 程序 | 命令(撑满) | 用户 | 内存 | CPU | 运行时长 | 操作;行内一条淡色占比条表示当前排序依据(CPU 或内存)的相对大小
        let header = Self::procs_header(narrow);
        let by_mem = self.dock.sys.sort == ProcSort::Mem;
        let max_cpu = v.iter().map(|p| p.cpu).fold(1.0_f32, f32::max);
        let max_rss = v.iter().map(|p| p.rss_kb).max().unwrap_or(1).max(1) as f32;
        let mut rows = Vec::new();
        for (i, p) in v.iter().enumerate() {
            let name = p.cmd.split_whitespace().next().map(|s| s.rsplit('/').next().unwrap_or(s).trim_end_matches(':')).unwrap_or(tr("进程", "process")).to_string();
            let target = p.pid.to_string();
            let mut act = div().w(px(40.0)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
            let pending = self.dock.sys.killed.get(&p.pid).map(|t| t.elapsed());
            if self.op_busy(&target).is_some() || pending.is_some_and(|e| e < FORCE_AFTER) {
                act = act.child(tip(icon_btn_busy(("pk", i), IconName::Square, c::danger(), true), tr("结束中", "Terminating")));
            } else if pending.is_some() {
                // 发出结束 1 秒后进程还在:换成强制结束
                let (pid, n2) = (p.pid, name.clone());
                act = act.child(tip(icon_btn(("pf", i), IconName::Zap, c::warn()), tr("强制结束", "Force Kill")).on_click(cx.listener(move |this, _, _, cx| {
                    let j = job(tr("强制结束进程", "Force kill process"), &pid.to_string(), format!("kill -KILL {pid}"), (Kind::Procs, sysops::PROCS_SCRIPT));
                    this.ask(DockAsk { title: tr("强制结束进程", "Force Kill Process"), tile: IconName::Zap, name: format!("{n2} · PID {pid}"), detail: tr("进程", "Process"), body: tr("发送 SIGKILL,进程会被立刻杀死,来不及保存数据", "Sends SIGKILL to terminate immediately without saving data"), label: tr("强制结束", "Force Kill"), action: Action::Sys(j), list: Vec::new() }, cx);
                })));
            } else {
                let (pid, n1) = (p.pid, name.clone());
                act = act.child(self.row_more(format!("ps:{pid}"), "ps-more", i, vec![crate::ui::MenuItem::new(tr("结束进程", "Terminate Process")).icon(IconName::Square).danger()], false, move |_, this, cx| {
                    let j = job(tr("结束进程", "Terminate process"), &pid.to_string(), format!("kill -TERM {pid}"), (Kind::Procs, sysops::PROCS_SCRIPT));
                    this.ask(DockAsk { title: tr("结束进程", "Terminate Process"), tile: IconName::Cpu, name: format!("{n1} · PID {pid}"), detail: tr("进程", "Process"), body: tr("向进程发送 SIGTERM,让它正常退出", "Sends SIGTERM so the process can exit gracefully"), label: tr("结束进程", "Terminate"), action: Action::Sys(j), list: Vec::new() }, cx);
                }, cx));
            }
            let cpu_color = if p.cpu >= 80.0 { c::danger() } else if p.cpu >= 40.0 { c::warn() } else { c::text() };
            let idle = p.cpu < 0.05;
            let dim = |col: Rgba| if idle { col.opacity(0.55) } else { col };
            let frac = if by_mem { p.rss_kb as f32 / max_rss } else { p.cpu / max_cpu };
            let user_color = if p.user == "root" { c::warn().opacity(0.8) } else { c::secondary() };
            let mut r = row(("pr", i))
                .relative()
                .h(px(36.0))
                .child(div().absolute().left_0().top_0().bottom_0().w(relative(frac.clamp(0.0, 1.0))).bg(c::accent().opacity(0.10)))
                .child(mono_cell(64.0, target, c::ghost()))
                .child(div().w(px(120.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(dim(c::text())).child(name.clone()))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(dim(c::muted())).child(p.cmd.clone()))
                .child(div().w(px(80.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(dim(user_color)).child(p.user.clone()))
                .child(mono_cell(72.0, sysops::fmt_kb(p.rss_kb), dim(c::secondary())).text_right())
                .child(mono_cell(56.0, format!("{:.1}", p.cpu), dim(cpu_color)).text_right());
            if !narrow {
                r = r.child(mono_cell(88.0, p.etime.clone(), c::muted()).text_right());
            }
            rows.push(r.child(act));
        }
        if rows.is_empty() {
            return empty_state(IconName::Search, tr("没有匹配的进程", "No matching processes"), tr("换个关键字试试", "Try a different search term")).into_any_element();
        }
        let _ = total;
        div().flex_shrink_0().pb(px(14.0)).flex().flex_col().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 服务 ----

    pub(crate) fn services_header(narrow: bool) -> Div {
        let mut header = div().child(head(tr("名称", "Name")).w(px(230.0))).child(head(tr("状态", "Status")).w(px(80.0))).child(head(tr("开机自启", "Boot")).w(px(72.0)));
        if !narrow {
            header = header.child(head(tr("描述", "Description")).flex_1().min_w_0());
        } else {
            header = header.child(div().flex_1());
        }
        header = header.child(div().w(px(68.0)));
        header
    }

    fn services_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.dock.sys.services {
            None => return reading(tr("读取服务器上的服务", "Loading services")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了服务列表", "Failed to load services"), e.clone()),
            Some(Ok(l)) => l,
        };
        let q = self.sys_query(cx);
        let filter = self.dock.sys.filter;
        let v: Vec<&Service> = list
            .iter()
            .filter(|s| match filter {
                SvcFilter::All => true,
                SvcFilter::Running => s.running(),
                SvcFilter::Stopped => !s.running() && !s.failed(),
                SvcFilter::Failed => s.failed(),
            })
            .filter(|s| q.is_empty() || s.name.to_lowercase().contains(&q) || s.desc.to_lowercase().contains(&q))
            .take(400)
            .collect();
        if v.is_empty() {
            return empty_state(IconName::Search, tr("没有匹配的服务", "No matching services"), tr("换个关键字或筛选条件试试", "Try a different keyword or filter")).into_any_element();
        }
        let narrow = self.dock.view_w < 900.0;
        let header = Self::services_header(narrow);
        let reload = (Kind::Services, sysops::SERVICES_SCRIPT);
        let mut rows = Vec::new();
        for (i, s) in v.iter().enumerate() {
            let unit = format!("{}.service", s.name);
            // 状态是纯文字,只有异常才上色(规范 5.7)
            let (label, fg) = if s.running() {
                (tr("运行中", "Running"), c::text())
            } else if s.failed() {
                (tr("失败", "Failed"), c::danger())
            } else if s.active == "activating" {
                (tr("启动中", "Starting"), c::warn())
            } else if s.active == "active" {
                (tr("已完成", "Exited"), c::muted())
            } else {
                (tr("已停止", "Stopped"), c::muted())
            };
            let (en_text, en_color) = match s.enabled.as_str() {
                "enabled" | "enabled-runtime" => (tr("已启用", "Enabled"), c::text()),
                "disabled" => (tr("未启用", "Disabled"), c::muted()),
                "static" => (tr("静态", "Static"), c::ghost()),
                "masked" | "masked-runtime" => (tr("已屏蔽", "Masked"), c::warn()),
                "" => ("—", c::ghost()),
                _ => (tr("其他", "Other"), c::ghost()),
            };
            // 常用的「启动 / 重启」直接摆出来;开关自启、停止进 ⋯(规范 5.8)
            let mut act = div().w(px(68.0)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
            if sysops::safe_unit(&unit) {
                let name = s.name.clone();
                let busy = self.op_busy(&name).unwrap_or_default();
                let live = s.running() || s.active == "activating";
                if live {
                    let n = name.clone();
                    let spin = busy == tr("重启服务", "Restart service");
                    let b = tip(icon_btn_busy(("sv-rs", i), IconName::RotateCw, c::secondary(), spin), tr("重启", "Restart"));
                    act = act.child(if spin { b } else { b.on_click(cx.listener(move |this, _, _, cx| {
                        this.ask(svc_ask(tr("重启服务", "Restart Service"), tr("服务会短暂中断,正在处理的请求可能失败", "The service will briefly interrupt; in-flight requests may fail"), tr("重启服务", "Restart service"), "restart", IconName::RotateCw, n.clone()), cx);
                    })) });
                } else {
                    let n = name.clone();
                    let spin = busy == tr("启动服务", "Start service");
                    let b = tip(icon_btn_busy(("sv-go", i), IconName::Play, c::secondary(), spin), tr("启动", "Start"));
                    act = act.child(if spin { b } else { b.on_click(cx.listener(move |this, _, _, cx| {
                        let j = job(tr("启动服务", "Start service"), &n, sysops::svc_cmd("start", &n), reload);
                        this.sys_run(j, cx);
                    })) });
                }
                let mut items: Vec<crate::ui::MenuItem> = Vec::new();
                let mut kinds: Vec<&'static str> = Vec::new();
                match s.enabled.as_str() {
                    "enabled" => {
                        items.push(crate::ui::MenuItem::new(tr("关闭开机自启", "Disable on Boot")).icon(IconName::Power));
                        kinds.push("disable");
                    }
                    "disabled" => {
                        items.push(crate::ui::MenuItem::new(tr("设为开机自启", "Enable on Boot")).icon(IconName::Power));
                        kinds.push("enable");
                    }
                    _ => {}
                }
                if live {
                    items.push(crate::ui::MenuItem::new(tr("停止服务", "Stop Service")).icon(IconName::Square).danger());
                    kinds.push("stop");
                }
                if !items.is_empty() {
                    let n = name.clone();
                    act = act.child(self.row_more(format!("sv:{name}"), "sv-more", i, items, false, move |k, this, cx| match kinds[k] {
                        "disable" => this.ask(svc_ask(tr("关闭开机自启", "Disable on Boot"), tr("服务当前的运行状态不变,下次开机时不再自动启动", "Service stays running now but will not start automatically on next boot"), tr("关闭自启", "Disable"), "disable", IconName::Power, n.clone()), cx),
                        "enable" => {
                            let j = job(tr("启用自启", "Enable on boot"), &n, sysops::svc_cmd("enable", &n), reload);
                            this.sys_run(j, cx);
                        }
                        _ => this.ask(svc_ask(tr("停止服务", "Stop Service"), tr("服务会停止运行,依赖它的程序可能受影响", "Stops the service; dependent programs may be affected"), tr("停止服务", "Stop"), "stop", IconName::Square, n.clone()), cx),
                    }, cx));
                }
            }
            let mut r = row(("sv", i)).child(div().w(px(230.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(s.name.clone())).child(cell(80.0, label).text_color(fg)).child(cell(72.0, en_text).text_color(en_color));
            r = if narrow { r.child(div().flex_1()) } else { r.child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(s.desc.clone())) };
            rows.push(r.child(act));
        }
        div().flex_shrink_0().pb(px(14.0)).flex().flex_col().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 存储 ----

    fn storage_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = match &self.dock.sys.storage {
            None => return reading(tr("读取服务器的磁盘信息", "Loading storage info")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了磁盘信息", "Failed to load storage info"), e.clone()),
            Some(Ok(l)) => l,
        };
        let picked = self.dock.sys.lens.as_ref().map(|l| l.root.clone());
        let header = div().child(head(tr("挂载点", "Mount")).flex_1().min_w_0()).child(head(tr("设备", "Device")).w(px(260.0))).child(head(tr("类型", "Type")).w(px(64.0))).child(head(tr("用量", "Usage")).w(px(190.0))).child(head(tr("已用 / 总量", "Used / Total")).w(px(150.0))).child(head(tr("使用率", "Use%")).w(px(56.0))).child(head("inode").w(px(52.0))).child(div().w(px(60.0)));
        let mut rows = Vec::new();
        for (i, m) in list.iter().enumerate() {
            let mut act = div().w(px(60.0)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
            if m.managed {
                if self.op_busy(&m.mount).is_some() {
                    act = act.child(icon_btn_busy(("st-del", i), IconName::Unplug, c::danger(), true));
                } else {
                    act = act
                        .child(tip(icon_btn(("st-edit", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.mount_open(Some(i), window, cx);
                        })))
                        .child(tip(icon_btn(("st-del", i), IconName::Unplug, c::danger()), tr("卸载", "Unmount")).on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let m = match &this.dock.sys.storage {
                                Some(Ok(l)) => l.get(i).cloned(),
                                _ => None,
                            };
                            if let Some(m) = m {
                                this.mount_ask_remove(&m, cx);
                            }
                        })));
                }
            }
            let sel = picked.as_deref() == Some(m.mount.as_str());
            let path = m.mount.clone();
            let used_kb = m.used_kb;
            let inode = m.inode_pct.map(|p| format!("{p}%")).unwrap_or_else(|| "—".into());
            let inode_color = m.inode_pct.map_or(c::ghost(), |p| if p >= 90 { c::danger() } else { c::muted() });
            rows.push(
                row(("st", i))
                    .cursor_pointer()
                    .when(sel, |d| d.bg(c::field_hover()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(m.mount.clone()))
                    .child(mono_cell(260.0, m.dev.clone(), c::muted()))
                    .child(cell(64.0, m.fstype.clone()))
                    .child(div().w(px(190.0)).flex_shrink_0().child(bar(m.pct as f32 / 100.0, 170.0, usage_color(m.pct))))
                    .child(mono_cell(150.0, format!("{} / {}", sysops::fmt_kb(m.used_kb), sysops::fmt_kb(m.total_kb)), c::secondary()))
                    .child(mono_cell(56.0, format!("{}%", m.pct), usage_color(m.pct)))
                    .child(mono_cell(52.0, inode, inode_color))
                    .child(act)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.lens_request(&path, used_kb, cx);
                    })),
            );
        }
        let mut col = div().flex_grow(1.0).flex_shrink_0().pb(px(14.0)).flex().flex_col().gap(px(12.0)).child(table_flow(header, rows, true));
        if self.dock.sys.lens.is_some() {
            col = col.child(self.lens_panel(cx));
        }
        col.into_any_element()
    }

    // ---- 计划任务(新增/编辑窗口见 `cronform.rs`) ----

    fn cron_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.cron {
            None => return reading(tr("读取服务器上的计划任务", "Loading cron jobs")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了计划任务", "Failed to load cron jobs"), e.clone()),
            Some(Ok(i)) => i,
        };
        let card = |id: &'static str, title: &'static str, n: usize, header: Div, rows: Vec<Stateful<Div>>, empty: &'static str| {
            let body: AnyElement = if rows.is_empty() { div().h(px(56.0)).flex().items_center().justify_center().text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(empty).into_any_element() } else { div().id(id).children(rows).into_any_element() };
            div()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(title)).child(small(n.to_string(), c::ghost())))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .rounded(px(t::RADIUS_LG))
                        .when(c::is_light(), |d| d.bg(c::field()))
                        .border_1()
                        .border_color(c::dialog_border())
                        .overflow_hidden()
                        .child(header.h(px(34.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).border_b_1().border_color(c::border()))
                        .child(body),
                )
        };
        let jobs_header = Self::cron_jobs_header();
        let busy = self.op_busy("crontab").is_some();
        let busy_row = self.dock.sys.cron_row;
        // 排序:Otter 建的(定时备份、Docker 清理、容器更新、证书续期)在最上面,然后是我的 crontab,最后是系统里别人写的;同组保持原顺序
        let rank = |j: &sysops::CronJob| -> u8 {
            let ours = j.line.is_none()
                && (crate::dbinst::parse_sched(&j.cmd).is_some() && j.source.starts_with(crate::dbinst::SCHED_CROND)
                    || crate::crontasks::parse_prune(&j.cmd).is_some() && j.source.starts_with(crate::crontasks::PRUNE_CROND)
                    || crate::crontasks::is_container_update(&j.source, &j.cmd)
                    || crate::crontasks::is_cert_renew(&j.source, &j.cmd));
            if ours { 0 } else if j.line.is_some() { 1 } else { 2 }
        };
        let mut ordered: Vec<&sysops::CronJob> = info.jobs.iter().collect();
        ordered.sort_by_key(|j| rank(j));
        let job_rows: Vec<Stateful<Div>> = ordered
            .into_iter()
            .enumerate()
            .map(|(i, j)| {
                let mut act = div().w(px(68.0)).flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0));
                // 这一行正在「立即运行一次」:只显示转圈,运行完恢复
                let running = self.op_busy(&sysops::cron_run_target(&j.cmd)).is_some();
                if running {
                    act = act.child(icon_btn_busy(("cj-run", i), IconName::Play, c::muted(), true));
                }
                if running {
                } else if let Some(line) = j.line {
                    if busy {
                        if busy_row == Some(line) {
                            act = act.child(icon_btn_busy(("cj-del", i), IconName::Trash, c::danger(), true));
                        }
                    } else {
                        let (sc, cm) = (j.schedule.clone(), j.cmd.clone());
                        act = act.child(tip(icon_btn(("cj-edit", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| this.cron_open(Some(line), &sc, &cm, window, cx))));
                        let cm = j.cmd.clone();
                        act = act.child(self.row_more(format!("cj:{i}"), "cj-more", i, vec![crate::ui::MenuItem::new(tr("立即运行一次", "Run Now")).icon(IconName::Play), crate::ui::MenuItem::new(tr("删除任务", "Delete Job")).icon(IconName::Trash).danger()], false, move |k, this, cx| {
                            if k == 0 {
                                this.ask(DockAsk { title: tr("立即运行", "Run Now"), tile: IconName::Play, name: cm.chars().take(40).collect(), detail: tr("我的 crontab", "My crontab"), body: tr("现在按计划任务的方式执行一遍这条命令,不影响之后的定时执行", "Runs this command once immediately without affecting its schedule"), label: tr("立即运行", "Run Now"), action: Action::Sys(sysops::cron_run_job(&cm, false, None)), list: Vec::new() }, cx);
                                return;
                            }
                            let Some(Ok(info)) = &this.dock.sys.cron else { return };
                            this.dock.sys.cron_row = Some(line);
                            let text = sysops::crontab_replace(&info.user_text, Some(line), None);
                            let j = Job { label: tr("删除任务", "Delete job").into(), target: "crontab".into(), script: "crontab -".into(), root: false, input: Some(text), reload: Some((Kind::Cron, sysops::CRON_SCRIPT.to_string(), false)), guard: None, secs: 0, calm: false };
                            this.ask(DockAsk { title: tr("删除计划任务", "Delete Cron Job"), tile: IconName::CalendarClock, name: cm.chars().take(40).collect(), detail: tr("我的 crontab", "My crontab"), body: tr("从 crontab 里删除这一行,之后不会再自动执行", "Removes this entry from crontab so it will no longer run on schedule"), label: tr("删除任务", "Delete"), action: Action::Sys(j), list: Vec::new() }, cx);
                        }, cx));
                    }
                }
                // root 装的任务(/etc/cron.d 里 Otter 生成的):定时备份、Docker 清理、容器更新、网站证书续期;
                // 其中容器更新调度固定每分钟一次(不可编辑),各容器频率在容器编辑里单独控制
                let task = crate::dbinst::parse_sched(&j.cmd);
                let ptask = crate::crontasks::parse_prune(&j.cmd);
                let upd = crate::crontasks::is_container_update(&j.source, &j.cmd);
                let cert = crate::crontasks::is_cert_renew(&j.source, &j.cmd);
                let managed = j.line.is_none() && (task.is_some() && j.source.starts_with(crate::dbinst::SCHED_CROND) || ptask.is_some() && j.source.starts_with(crate::crontasks::PRUNE_CROND) || upd || cert);
                if managed && !running {
                    if !upd {
                        let (file, sc, cm) = (j.source.clone(), j.schedule.clone(), j.cmd.clone());
                        act = act.child(tip(icon_btn(("cj-edit", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| this.cron_open_file(&file, &sc, &cm, window, cx))));
                    }
                    let file = j.source.clone();
                    // 运行日志的位置:备份在备份目录的 .schedule.log,清理在 prune.log,容器更新在 update.log,证书续期在 renew.log
                    let log_target: Option<(String, String)> = if let Some(tk) = &task {
                        crate::dbinst::valid_container(&tk.ctr).then(|| (if is_en() { format!("Scheduled Backup · {}", tk.ctr) } else { format!("定时备份 · {}", tk.ctr) }, format!("{}/backups/{}/.schedule.log", crate::srvdata::DB, tk.ctr)))
                    } else if ptask.is_some() {
                        Some((tr("Docker 清理", "Docker Prune").to_string(), format!("{}/prune.log", crate::crontasks::LOGS)))
                    } else if upd {
                        Some((tr("容器更新", "Container Updates").to_string(), crate::crontasks::UPDATE_LOG.to_string()))
                    } else {
                        Some((tr("证书续期", "Cert Renewal").to_string(), format!("{}/logs/renew.log", crate::srvdata::WEB)))
                    };
                    let (script, title, name, body) = if let Some(tk) = &task {
                        (Some(tk.script.clone()), tr("删除定时备份", "Delete Scheduled Backup"), tk.ctr.clone(), tr("删除这个定时备份任务和它的脚本,之后不会再自动备份;已有的备份文件保留", "Deletes this scheduled backup job and script; existing backup files are kept"))
                    } else if let Some(tk) = &ptask {
                        (Some(tk.script.clone()), tr("删除 Docker 清理", "Delete Docker Prune"), tr("Docker 清理", "Docker Prune").to_string(), tr("删除这个清理任务和它的脚本,之后不会再自动清理", "Deletes this prune job and its script; automatic pruning will stop"))
                    } else if upd {
                        (None, tr("删除容器更新", "Delete Container Updates"), tr("容器更新", "Container Updates").to_string(), tr("删除后已开启自动更新的容器将不再定时更新;再次在容器详情里开启自动更新时会重新装上", "Disables scheduled auto-updates for containers; re-enabling auto-update in container details will reinstall it"))
                    } else {
                        (None, tr("删除证书续期", "Delete Cert Renewal"), tr("证书续期", "Cert Renewal").to_string(), tr("删除后已签发的证书不再自动续期,到期前要手动续期;网站里再申请证书时会重新装上", "Issued certificates will no longer auto-renew; issuing a cert in Websites will reinstall it"))
                    };
                    let run_cmd = j.cmd.clone();
                    act = act.child(self.row_more(format!("cj:{i}"), "cj-more", i, vec![crate::ui::MenuItem::new(tr("立即运行一次", "Run Now")).icon(IconName::Play), crate::ui::MenuItem::new(tr("查看运行日志", "View Run Log")).icon(IconName::FileText), crate::ui::MenuItem::new(tr("删除任务", "Delete Job")).icon(IconName::Trash).danger()], false, move |k, this, cx| {
                        if k == 0 {
                            this.ask(DockAsk { title: tr("立即运行", "Run Now"), tile: IconName::Play, name: run_cmd.chars().take(40).collect(), detail: "/etc/cron.d", body: tr("现在以 root 按计划任务的方式执行一遍,不影响之后的定时执行", "Runs once now as root without affecting its schedule"), label: tr("立即运行", "Run Now"), action: Action::Sys(sysops::cron_run_job(&run_cmd, true, None)), list: Vec::new() }, cx);
                            return;
                        }
                        if k == 1 {
                            if let Some((name, path)) = &log_target {
                                this.cron_log_open(name, path);
                            }
                            return;
                        }
                        let rm = match &script {
                            Some(sc) if sc.starts_with(crate::crontasks::BIN) || sc.starts_with(crate::srvdata::DB) => {
                                if sc.contains(['\'', '\n']) || file.contains(['\'', '\n']) {
                                    return;
                                }
                                format!("{}\nrm -f '{file}' '{sc}'", crate::srvdata::lock_or_fail())
                            }
                            Some(_) => return,
                            None if upd => crate::crontasks::update_cron_remove(),
                            None => crate::web::cron_remove_script(),
                        };
                        let j = Job { label: tr("删除任务", "Delete job").into(), target: "crontab".into(), script: rm, root: true, input: None, reload: Some((Kind::Cron, sysops::CRON_SCRIPT.to_string(), false)), guard: None, secs: 0, calm: false };
                        this.ask(DockAsk { title, tile: IconName::CalendarClock, name: name.clone(), detail: "/etc/cron.d", body, label: tr("删除任务", "Delete"), action: Action::Sys(j), list: Vec::new() }, cx);
                    }, cx));
                }
                // 其他软件写在 /etc/crontab、/etc/cron.d 里的任务:也能运行一次;不是面板建的就能编辑、删除(按整行定位,改之前文件变了会报错不写)
                if !managed && j.line.is_none() && !running && sysops::cron_sys_file_ok(&j.source) {
                    let (file, raw, user, sc, cm) = (j.source.clone(), j.raw.clone(), j.user.clone(), j.schedule.clone(), j.cmd.clone());
                    let editable = !sysops::cron_panel_owned(&j.cmd);
                    if editable {
                        let (f2, r2, u2, s2, c2) = (file.clone(), raw.clone(), user.clone(), sc.clone(), cm.clone());
                        act = act.child(tip(icon_btn(("cj-edit", i), IconName::Pencil, c::secondary()), tr("编辑", "Edit")).on_click(cx.listener(move |this, _, window, cx| this.cron_open_sys(&f2, &r2, &u2, &s2, &c2, window, cx))));
                    }
                    let mut items = vec![crate::ui::MenuItem::new(tr("立即运行一次", "Run Now")).icon(IconName::Play)];
                    if editable {
                        items.push(crate::ui::MenuItem::new(tr("删除任务", "Delete Job")).icon(IconName::Trash).danger());
                    }
                    act = act.child(self.row_more(format!("cj:{i}"), "cj-more", i, items, false, move |k, this, cx| {
                        if k == 0 {
                            this.ask(DockAsk { title: tr("立即运行", "Run Now"), tile: IconName::Play, name: cm.chars().take(40).collect(), detail: tr("系统计划任务", "System cron job"), body: tr("现在以 root 身份、按这行里写的用户跑一遍,不影响之后的定时执行", "Runs once now as root under the configured user without affecting its schedule"), label: tr("立即运行", "Run Now"), action: Action::Sys(sysops::cron_run_job(&cm, true, Some(&user))), list: Vec::new() }, cx);
                            return;
                        }
                        let Some(j) = sysops::cron_file_replace_job(tr("删除任务", "Delete job"), &file, &raw, "") else { return };
                        this.ask(DockAsk { title: tr("删除计划任务", "Delete Cron Job"), tile: IconName::CalendarClock, name: cm.chars().take(40).collect(), detail: tr("系统计划任务", "System cron job"), body: tr("从这个文件里删掉这一行,之后不会再自动执行。这个任务不是 Otter 建的,删除后无法自动恢复", "Removes this line from the file. Not created by Otter — cannot be automatically restored."), label: tr("删除任务", "Delete"), action: Action::Sys(j), list: Vec::new() }, cx);
                    }, cx));
                }
                let tag = |label: &'static str, bg: Rgba, fg: Rgba| div().flex_shrink_0().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(bg).text_size(px(t::TYPE_CAPTION)).text_color(fg).child(label);
                let two = |tg: Div, name: String, sub: String| div().flex_1().min_w_0().flex().flex_col().child(div().flex().flex_row().items_center().gap(px(8.0)).child(tg).child(div().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).child(SharedString::from(name)))).child(div().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(SharedString::from(sub)));
                let cmd_cell = if let Some(tk) = &task {
                    let sub = if is_en() { format!("{} · Keep {}", tk.dbs.join(", "), tk.keep) } else { format!("{} · 保留 {} 份", tk.dbs.join("、"), tk.keep) };
                    two(tag(tr("备份数据库", "DB Backup"), c::accent_soft(), c::accent()), tk.ctr.clone(), sub)
                } else if let Some(tk) = &ptask {
                    two(tag(tr("Docker 清理", "Docker Prune"), c::warn_soft(), c::warn()), tk.opts.describe(), tr("日志 /opt/otter/docker/logs/prune.log", "Log /opt/otter/docker/logs/prune.log").into())
                } else if upd {
                    let log_s = if is_en() { format!("Log {}", crate::crontasks::UPDATE_LOG) } else { format!("日志 {}", crate::crontasks::UPDATE_LOG) };
                    two(tag(tr("容器更新", "Container Updates"), c::online_soft(), c::online()), tr("检查已开启自动更新的容器镜像,有新版自动重建", "Checks auto-update containers for newer images and recreates them").into(), log_s)
                } else if cert {
                    let log_s = if is_en() { format!("Log {}", crate::crontasks::renew_log()) } else { format!("日志 {}", crate::crontasks::renew_log()) };
                    two(tag(tr("证书续期", "Cert Renewal"), c::idle_soft(), c::secondary()), tr("检查网站证书,快到期的自动续期", "Checks site certificates and auto-renews expiring ones").into(), log_s)
                } else {
                    div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(j.cmd.clone())
                };
                row(("cj", i))
                    .child(div().w(px(170.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(j.source.clone()))
                    .child(div().w(px(190.0)).flex_shrink_0().flex().flex_col().child(div().text_size(px(t::TYPE_CONTROL)).child(sysops::describe(&j.schedule))).child(div().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(j.schedule.clone())))
                    .child(cell(72.0, j.user.clone()))
                    .child(cmd_cell)
                    .child(act)
            })
            .collect();
        let timer_header = Self::cron_timers_header();
        let timer_rows: Vec<Stateful<Div>> = info
            .timers
            .iter()
            .enumerate()
            .map(|(i, tm)| {
                row(("tm", i))
                    .child(mono_cell(280.0, tm.unit.clone(), c::text()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tm.activates.clone()))
                    .child(mono_cell(220.0, if tm.next.is_empty() { "—".to_string() } else { tm.next.clone() }, c::secondary()))
            })
            .collect();
        div()
            .flex_shrink_0()
            .pb(px(14.0))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(card("cj-list", tr("计划任务", "Cron Jobs"), info.jobs.len(), jobs_header, job_rows, tr("没有找到 cron 任务", "No cron jobs found")))
            .child(card("tm-list", tr("systemd 定时器", "systemd Timers"), info.timers.len(), timer_header, timer_rows, tr("没有 systemd 定时器", "No systemd timers")))
            .into_any_element()
    }
}

const DEMO_PROCS: &str = "\
 2210 www-data              42.5  3.4 204800       12:30 nginx: worker process\n\
  911 postgres              18.2  8.1 665544    3-04:12:09 postgres: main: checkpointer\n\
 3377 chen                  12.0  2.2 143360       05:41 node /srv/app/server.js --port 3000\n\
 1822 root                   6.3  1.0  66560    9-12:03:44 /usr/bin/dockerd -H fd://\n\
 4120 redis                  1.2  0.6  40960    9-12:03:40 redis-server *:6379\n\
    1 root                   0.0  0.1  11852   12-05:12:01 /sbin/init splash\n\
  622 root                   0.0  0.2  23552   12-05:11:58 /usr/sbin/sshd -D\n\
 5011 chen                   0.0  0.1   9216       00:03 -zsh\n";

const DEMO_SERVICES: &str = "\
  nginx.service loaded active running A high performance web server\n\
  docker.service loaded active running Docker Application Container Engine\n\
  ssh.service loaded active running OpenBSD Secure Shell server\n\
  postgresql@16-main.service loaded active running PostgreSQL Cluster 16-main\n\
  cron.service loaded active running Regular background program processing daemon\n\
● backup.service loaded failed failed Nightly backup job\n\
  ufw.service loaded active exited Uncomplicated firewall\n\
  redis-server.service loaded inactive dead Advanced key-value store\n\
@@FILES\n\
nginx.service enabled enabled\n\
docker.service enabled enabled\n\
ssh.service enabled enabled\n\
postgresql@16-main.service enabled enabled\n\
cron.service enabled enabled\n\
backup.service static -\n\
ufw.service enabled enabled\n\
redis-server.service disabled enabled\n";

const DEMO_STORAGE: &str = "\
Filesystem     Type 1024-blocks      Used Available Capacity Mounted on\n\
/dev/vda1      ext4    103081248  84651200  18430048      83% /\n\
/dev/vdb1      xfs     515396075  98304000 417092075      20% /data\n\
/dev/vdc1      ext4     20511312  19700000    811312      97% /backup\n\
10.0.0.5:/export/media nfs4 1048576000 314572800 734003200 30% /mnt/nas\n\
@@INODES\n\
Filesystem      Inodes   IUsed    IFree IUse% Mounted on\n\
/dev/vda1      6553600  845678  5707922   13% /\n\
/dev/vdb1     51539607   12011 51527596    1% /data\n\
/dev/vdc1      1310720 1250000    60720   96% /backup\n\
@@FSTAB\n\
# /etc/fstab\n\
UUID=1a2b-3c4d / ext4 defaults 0 1\n\
/dev/vdb1 /data xfs defaults,nofail 0 2\n\
10.0.0.5:/export/media /mnt/nas nfs4 defaults,_netdev,nofail 0 0 # otter\n";

const DEMO_CRON: &str = "\
@@USER\n\
MAILTO=ops@example.com\n\
*/5 * * * * /usr/local/bin/health-check.sh\n\
0 3 * * * /usr/local/bin/backup.sh --full\n\
30 2 * * * /opt/otter/databases/bin/backup-pg-main.sh # otter:db-backup dbs=shop,blog keep=7\n\
@reboot /opt/app/start.sh\n\
@@FILE /etc/crontab\n\
17 * * * * root cd / && run-parts --report /etc/cron.hourly\n\
25 6 * * * root test -x /usr/sbin/anacron || run-parts --report /etc/cron.daily\n\
@@FILE /etc/cron.d/otter-docker-prune-a1b2c3\n\
0 4 * * 0 root /opt/otter/docker/bin/prune-a1b2c3.sh # otter:docker-prune id=a1b2c3 opts=dangling,containers days=7\n\
@@FILE /etc/cron.d/otter-websites\n\
# otter:cert-renew 由 Otter 管理\n\
17 3 * * * root /opt/otter/websites/bin/renew.sh\n\
@@FILE /etc/cron.d/certbot\n\
0 */12 * * * root certbot -q renew\n\
@@TIMERS\n\
Tue 2026-11-24 10:00:00 CST 12min left Tue 2026-11-24 09:00:01 CST 47min ago apt-daily.timer apt-daily.service\n\
Wed 2026-11-25 00:00:00 CST 14h left Tue 2026-11-24 00:00:00 CST 9h ago logrotate.timer logrotate.service\n";

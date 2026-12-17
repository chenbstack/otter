//! 容器模式的真实数据页:概览、容器、镜像、存储卷,以及它们和堆栈页共用的状态同步、连接/错误页、确认框。
//!
//! 数据来自 `crate::docker`(挂在节点标签上的 `Tab.docker`);`--demo` / `--shot` 没有真实连接,
//! 用 `docker::demo_snapshot` 把 mock 堆栈拼成同样的快照,界面只读 `Snapshot`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::InputState;

use super::super::*;
use crate::docker::{self, Action, Container, Docker, Problem, Snapshot};
use crate::i18n::{is_en, tr};
use crate::terminal::connecting::ConnTarget;

fn docker_step_labels() -> [&'static str; 3] {
    [tr("连接服务器", "Connect to server"), tr("身份认证", "Authenticate"), tr("检测 Docker", "Check Docker")]
}
const NOTICE_SECS: u64 = 4;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum SortKey {
    Name,
    State,
    Cpu,
    Mem,
}

/// 等用户确认的危险操作(弹窗用删除确认框 `Home::delete_confirm` 渲染)
/// 清理窗口(清理镜像 / 存储卷)的尺寸:宽取「内容」档 760;表格行高 36、大小列 90、表格最高 360 后在里面滚动
const PRUNE_DLG_W: f32 = 760.0;
const PRUNE_ROW_H: f32 = 36.0;
const PRUNE_SIZE_W: f32 = 90.0;
const PRUNE_TABLE_MAX: f32 = 360.0;

pub(crate) struct DockAsk {
    pub(super) title: &'static str,
    pub(super) tile: IconName,
    pub(super) name: String,
    pub(super) detail: &'static str,
    pub(super) body: &'static str,
    pub(super) label: &'static str,
    pub(super) action: Action,
    /// 会被影响的对象清单(清理镜像时列出未使用的镜像),为空就不列
    pub(super) list: Vec<String>,
}

pub(crate) struct ImgLoadModal {
    path: Option<std::path::PathBuf>,
    size: u64,
    probing: bool,
    probe_seq: u64,
    detected_tags: Vec<String>,
    tag_in: Entity<InputState>,
    err: Option<String>,
}

pub(crate) struct DockUi {
    /// 当前页读的快照(真实或 demo)
    pub snap: Arc<Snapshot>,
    /// 窗口当前是否在前台、是否失去过焦点:只有前台才轮询服务器,重新获得焦点时刷新一次
    win_active: bool,
    win_blurred: bool,
    /// 本帧的状态页是「连接中 / 连接失败」:盖住整个标签内容区(含左侧菜单和页头)
    pub(crate) gate_full: std::cell::Cell<bool>,
    /// 调试:截图时等数据库实例出现后再打开的弹层(见 `debug_dbm`)
    pub dbm_dbg: Option<String>,
    search: Option<Entity<InputState>>,
    pull: Option<Entity<InputState>>,
    pub(super) pull_open: bool,
    /// 一键安装 Docker 时手动选的安装源(None 是自动);下拉是否展开
    inst_src: Option<crate::docker_install::Source>,
    inst_src_open: bool,
    /// 安装确认框里「配置镜像加速」的勾选;打开确认框时按 Docker Hub 实测速度给默认值
    inst_accel: bool,
    /// 后台任务的日志抽屉
    pub(super) out: super::logpane::OutputDrawer,
    /// 拉取时选的仓库地址(None 是不选,走默认的 Docker Hub)
    pull_reg: Option<String>,
    pull_reg_open: bool,
    pub conf: super::daemonpage::ConfUi,
    pub reg: super::registrypage::RegUi,
    pub sys: super::syspages::SysUi,
    pub ct: super::ctpanel::CtUi,
    pub(super) edit: super::ctedit::CtEditUi,
    pub(super) apps: super::appspage::AppsUi,
    pub(super) diag: super::diagnosepage::DiagUi,
    pub(super) topo: super::topopage::TopoUi,
    sort: (SortKey, bool),
    /// 容器行「⋯」菜单开着的容器名
    ct_menu: Option<String>,
    confirm: Option<DockAsk>,
    pub(super) comp: super::composeedit::CompUi,
    pub(super) api: super::installui::AppUi,
    pub(super) dbm: super::dbmanage::DbMgr,
    pub(super) notice: Option<(SharedString, Instant)>,
    /// 正在上传并导入的镜像包: (文件名, fetch/db tag)
    img_up: Option<(String, String)>,
    img_up_seq: u64,
    img_up_queue: Vec<(std::path::PathBuf, Option<String>)>,
    img_modal: Option<ImgLoadModal>,
    /// 刚点下的容器操作(容器名 → 动词, 点击时刻):后台标记「进行中」前先让按钮转起来
    pub(super) pending: Vec<(String, String, Instant)>,
    polling: bool,
    /// 上次读到的 `Docker::version`
    seen: u64,
    /// 当前同步的标签,变了就清空快照
    key: Option<(usize, NodeId)>,
    /// 概览页的整机监控读数、不能监控的原因、进程是否按内存排
    pub mon: Option<Arc<crate::monitor::MonSnapshot>>,
    pub mon_err: Option<SharedString>,
    pub proc_by_mem: bool,
    /// 内容区宽度(进程表窄了就收掉次要的列)
    pub view_w: f32,
}

/// 容器表操作列宽:5 个 24 的按钮 + 间距
const ACTS_W: f32 = 132.0;
/// 只有一个 `⋯` 菜单的行的操作列宽
const ACTS_W_ONE: f32 = 40.0;
const PENDING_MIN_MS: u64 = 200;
const PENDING_MAX_SECS: u64 = 60;

impl DockUi {
    pub fn new() -> Self {
        Self { snap: Arc::new(Snapshot::default()), win_active: false, win_blurred: false, gate_full: Default::default(), dbm_dbg: None, search: None, pull: None, pull_open: false, pull_reg: None, pull_reg_open: false, inst_src: None, inst_src_open: false, inst_accel: false, out: Default::default(), conf: Default::default(), reg: Default::default(), sys: Default::default(), ct: Default::default(), edit: Default::default(), apps: Default::default(), diag: Default::default(), topo: Default::default(), comp: Default::default(), api: Default::default(), dbm: Default::default(), sort: (SortKey::Name, true), ct_menu: None, confirm: None, notice: None, img_up: None, img_up_seq: 0, img_up_queue: Vec::new(), img_modal: None, pending: Vec::new(), polling: false, seen: 0, key: None, mon: None, mon_err: None, proc_by_mem: false, view_w: 1200.0 }
    }
}

pub(super) fn small(s: impl Into<SharedString>, color: Rgba) -> Div {
    div().text_size(px(t::TYPE_CAPTION)).text_color(color).child(s.into())
}

pub(crate) fn head(label: &'static str) -> Div {
    div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::ghost()).child(label)
}

/// 表格最后一行的下圆角跟外框一致(框内半径 = 外圆角 - 边框 1)。GPUI 的 `overflow_hidden` 只做矩形裁剪,
/// 不处理的话最后一行悬浮时的底色会伸出圆角
fn round_last(mut rows: Vec<Stateful<Div>>) -> Vec<Stateful<Div>> {
    if let Some(last) = rows.pop() {
        rows.push(last.rounded_b(px(t::RADIUS_LG - 1.0)));
    }
    rows
}

/// 表格容器:表头 + 可滚动的行
pub(crate) fn table(id: &'static str, header: Div, rows: Vec<Stateful<Div>>) -> Div {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .rounded(px(t::RADIUS_LG))
        .when(c::is_light(), |d| d.bg(c::field()))
        .border_1()
        .border_color(c::dialog_border())
        .overflow_hidden()
        .child(header.h(px(34.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).border_b_1().border_color(c::border()))
        .child(div().id(id).flex_1().min_h_0().overflow_y_scroll().children(round_last(rows)))
}

/// 整页一起滚动时的表格:自己不滚,有多少行就多高(外层页面负责滚动)。
/// `bordered`:是否画外框。页面里只有这一张主列表时传 false(表头直接接在页签线下面,行之间只留分隔线);
/// 表格只是页面或抽屉里的一块、要和其它内容分开时传 true
/// 吸顶条里的表头:和表格里的表头同列宽同内边距,自带上半截外框(下面接着滚动的表格)
pub(crate) fn sticky_table_head(header: Div) -> Div {
    div().px(px(CONTENT_PAD)).child(header.h(px(34.0)).flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).when(c::is_light(), |d| d.bg(c::field())).border_1().border_color(c::dialog_border()).rounded_t(px(t::RADIUS_LG)))
}

pub(crate) fn table_flow(header: Div, rows: Vec<Stateful<Div>>, bordered: bool) -> Div {
    let header = header.h(px(34.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).border_b_1().border_color(c::border());
    if !bordered {
        // 分隔线和悬停底色向两侧各伸出 LIST_BLEED,行内边距同值:文字和标题、页签对齐,两边仍留一点空
        return div().mx(px(-LIST_BLEED)).flex_shrink_0().flex().flex_col().child(header.px(px(LIST_BLEED))).children(rows.into_iter().map(|r| r.px(px(LIST_BLEED))));
    }
    div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(px(t::RADIUS_LG))
        .when(c::is_light(), |d| d.bg(c::field()))
        .border_1()
        .border_color(c::dialog_border())
        .overflow_hidden()
        .child(header)
        .children(round_last(rows))
}

pub(crate) fn row(id: (&'static str, usize)) -> Stateful<Div> {
    div().id(id).h(px(44.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).border_b_1().border_color(c::border()).hover(|s| s.bg(c::field_hover()))
}

/// 列表操作列用的窄按钮(24px 正方形,和卡片上的按钮一致)
pub(crate) fn icon_btn_c(id: (&'static str, usize), ic: IconName, color: Rgba) -> Stateful<Div> {
    icon_btn(id, ic, color).size(px(24.0))
}

/// `busy` 时把图标换成加载动画(这时不要再挂点击)
pub(crate) fn icon_btn_busy(id: (&'static str, usize), ic: IconName, color: Rgba, busy: bool) -> Stateful<Div> {
    if busy {
        div().id(id).size(px(26.0)).flex().items_center().justify_center().child(dot_spinner(id, color))
    } else {
        icon_btn(id, ic, color)
    }
}

pub(crate) fn icon_btn(id: (&'static str, usize), ic: IconName, color: Rgba) -> Stateful<Div> {
    div().id(id).size(px(26.0)).flex().items_center().justify_center().rounded(px(t::RADIUS_XS)).cursor_pointer().hover(|s| s.bg(c::raised())).child(icon(ic, 14.0, color))
}

/// 列表里显示的镜像名:去掉仓库域名(含 `.`、`:` 或 localhost 的第一段)和 `library/`,tag 单独返回
pub(super) fn short_image(img: &str) -> (String, String) {
    let img = img.split('@').next().unwrap_or(img);
    let (repo, tag) = match img.rsplit_once(':') {
        Some((r, t)) if !t.contains('/') => (r, t),
        _ => (img, ""),
    };
    let repo = match repo.split_once('/') {
        Some((h, rest)) if h.contains('.') || h.contains(':') || h == "localhost" => rest,
        _ => repo,
    };
    (repo.strip_prefix("library/").unwrap_or(repo).to_string(), tag.to_string())
}

pub(super) fn state_color(c0: &Container) -> (Rgba, Rgba) {
    match c0.state.as_str() {
        "running" if c0.status.contains("(unhealthy)") => (c::warn(), c::warn_soft()),
        "running" => (c::online(), c::online_soft()),
        "restarting" | "paused" => (c::warn(), c::warn_soft()),
        "dead" => (c::danger(), c::danger().opacity(0.17)),
        "exited" if !c0.status.starts_with("Exited (0)") => (c::danger(), c::danger().opacity(0.17)),
        _ => (c::muted(), c::idle_soft()),
    }
}

/// 判断容器是否符合「迁入应用」快捷入口条件：
/// 必须运行中、非外部面板只读、非 Otter 受管（app/websites/db）且非基础设施/数据库容器。
pub(super) fn can_import_container(ct: &Container) -> bool {
    ct.running()
        && ct.panel.is_none()
        && crate::apps::is_importable_container(&ct.name, &ct.image, "")
}

impl Home {
    pub(crate) fn dock_visible(&self) -> bool {
        self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).is_some_and(|t| matches!(t.kind, workspace::TabKind::Node(_)) && t.mode == workspace::NodeMode::Containers)
    }

    /// 每次渲染前调用:建立 / 复用连接、收新数据、起定时刷新、创建输入框。
    pub(crate) fn sync_docker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_visible() {
            return;
        }
        let Some(a) = self.workspace.active else { return };
        if self.dock.search.is_none() {
            let s = cx.new(|cx| InputState::new(window, cx).placeholder(tr("搜索容器", "Search containers")));
            cx.observe(&s, |_, _, cx| cx.notify()).detach();
            self.dock.search = Some(s);
            let p = cx.new(|cx| InputState::new(window, cx).placeholder(tr("镜像名,如 nginx:alpine", "Image name, e.g. nginx:alpine")));
            cx.observe(&p, |_, _, cx| cx.notify()).detach();
            self.dock.pull = Some(p);
        }
        if !self.dock.polling {
            self.dock.polling = true;
            // 事件驱动即时唤醒：后台任何状态/数据变更（Shared::bump）毫秒级直达 UI，不干等轮询周期
            let mut wake_rx = crate::docker::subscribe_wake();
            cx.spawn(async move |this, cx| {
                while wake_rx.changed().await.is_ok() {
                    if this.update(cx, |this, cx| this.dock_tick(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
            // 兜底低频心跳：驱动定时自动刷新、提示条过期和 pending 超时清理
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    if this.update(cx, |this, cx| this.dock_tick(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
            // 概览页 LIVE 点的呼吸:不用逐帧动画(整页每帧重绘,占 20% CPU),只在概览页可见且窗口在前台时低频重绘
            cx.spawn(async move |this, cx| {
                loop {
                    // 整窗每重绘一次约占 1% CPU:数值滑动时 20fps,平时只为呼吸灯 4fps
                    cx.background_executor().timer(Duration::from_millis(if super::monitorpage::tw_active() { 50 } else { 250 })).await;
                    if this.update(cx, |this, cx| if (this.page == Page::Overview && this.dock_visible() && this.dock.win_active && this.dock.mon.is_some() && (super::monitorpage::LIVE_BREATH || super::monitorpage::tw_active())) || this.dock.comp.applying { cx.notify() }).is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
        let Some(id) = self.workspace.tabs[a].node() else { return };
        if self.dock.key != Some((a, id)) {
            self.dock.key = Some((a, id));
            self.dock.snap = Arc::new(Snapshot::default());
            self.dock.mon = None;
            self.dock.mon_err = None;
            self.dock.seen = 0;
            super::monitorpage::tw_reset();
            // 运维页(进程、服务、存储、计划任务、网站)的数据属于某一台服务器,换标签要清掉,否则会显示上一台的
            self.sys_clear();
            self.ct_reset_node();
            self.apps_reset();
            self.diag_reset();
            self.topo_reset();
            self.dock.img_up = None;
            self.dock.img_up_queue.clear();
            self.dock.img_modal = None;
        }
        if self.demo {
            self.dock.snap = Arc::new(docker::demo_snapshot(&self.node().stacks));
            self.dock.mon = Some(Arc::new(crate::monitor::demo_snapshot()));
            self.conf_sync(window, cx);
            self.reg_sync(window, cx);
            self.sys_sync(window, cx);
            self.ct_sync(window, cx);
            self.apps_sync(window, cx);
            self.diag_sync(window, cx);
            self.topo_sync(window, cx);
            self.comp_sync(window, cx);
            if self.dock.dbm_dbg.is_some() && self.dbm_current().is_some() {
                if let Some(k) = self.dock.dbm_dbg.take() {
                    self.debug_dbm(&k, window, cx);
                }
            }
            return;
        }
        // 这个标签的终端已连上就复用它的连接;没连上等它(连接页显示终端的进度);没有终端才自己连。
        let term = self.workspace.tabs[a].term.as_ref().map(|t| (t.handle.ever_connected(), t.handle.session(), t.handle.generation()));
        let stale = self.workspace.tabs[a].docker.as_ref().and_then(|d| d.epoch()).zip(term.as_ref().map(|t| t.2)).is_some_and(|(e, g)| e != g) || self.workspace.tabs[a].docker.as_ref().is_some_and(|d| d.is_dead());
        if stale {
            self.workspace.tabs[a].docker = None;
            self.sys_reconnected();
        }
        if self.workspace.tabs[a].docker.is_none() {
            let shared = match term {
                Some((false, _, _)) | Some((true, None, _)) => return,
                Some((true, Some(sess), epoch)) => Some((sess, epoch)),
                None => None,
            };
            let conn = self.conn_for(id);
            self.workspace.tabs[a].docker = Some(Docker::connect(conn, shared));
            self.sys_reconnected();
        }
        let want_sizes = self.page == Page::Volumes;
        let Some(d) = self.workspace.tabs[a].docker.as_ref() else { return };
        let active = window.is_window_active();
        let refocus = active && self.dock.win_blurred;
        self.dock.win_active = active;
        self.dock.win_blurred = !active;
        if active {
            d.touch();
        }
        if refocus {
            d.refresh();
        }
        d.want_volume_sizes(want_sizes);
        d.want_full(self.page.is_docker());
        d.want_stats(matches!(self.page, Page::Containers | Page::Stacks | Page::Topology));
        self.dock.mon = d.monitor();
        self.dock.mon_err = d.monitor_error().map(Into::into);
        let notice = d.take_notice();
        let ver = d.version();
        let snap = (ver != self.dock.seen).then(|| d.snapshot()).flatten();
        self.dock.seen = ver;
        if let Some(n) = notice {
            self.comp_applied(&n, window, cx);
            self.dock.notice = Some((n.into(), Instant::now()));
        }
        if let Some(s) = snap {
            let ex = self.node().stacks.iter().map(|s| (s.name.clone(), s.expanded)).collect();
            let stacks = docker::to_stacks(&s, &ex);
            self.node_mut().stacks = stacks;
            self.dock.snap = s;
        }
        self.conf_sync(window, cx);
        self.reg_sync(window, cx);
        self.sys_sync(window, cx);
        if self.page == Page::Database {
            self.dbm_entered(window.is_window_active());
        } else {
            self.dbm_leave();
        }
        self.ct_sync(window, cx);
            self.apps_sync(window, cx);
            self.diag_sync(window, cx);
            self.topo_sync(window, cx);
        self.comp_sync(window, cx);
        self.img_sync(cx);
    }

    /// 定时器:后台有新数据、连接状态在变、提示过期时重绘
    fn dock_tick(&mut self, cx: &mut Context<Self>) {
        if !self.dock_visible() {
            return;
        }
        let mut redraw = self.sys_due() || self.tool_clock_due() || self.ct_due() || self.apps_log_due() || self.topo_due() || (self.page == Page::Database && self.dbm_retry_due());
        // 点击后至少转 PENDING_MIN_MS,之后后台不再「进行中」就撤掉;兜底 PENDING_MAX_SECS
        if !self.dock.pending.is_empty() {
            let d = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref());
            self.dock.pending.retain(|(n, v, t)| t.elapsed() < Duration::from_secs(PENDING_MAX_SECS) && (t.elapsed() < Duration::from_millis(PENDING_MIN_MS) || d.is_some_and(|d| d.is_busy_verb(v, n))));
            redraw = true;
        }
        if let Some(a) = self.workspace.active {
            if let Some(d) = self.workspace.tabs[a].docker.as_ref() {
                if self.dock.win_active {
                    d.touch();
                }
                redraw |= d.version() != self.dock.seen || !matches!(d.status(), docker::Status::Ready | docker::Status::Failed(_));
            }
        }
        if self.dock.notice.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(NOTICE_SECS)) {
            self.dock.notice = None;
            redraw = true;
        }
        // Docker 装好了:丢掉旧连接重新检测,直接进入 Docker 页面
        if let Some(t) = self.workspace.active.and_then(|a| self.workspace.tabs.get_mut(a)) {
            // 连上之后 Docker 被卸载了:刷新读到「没有 docker」,旧快照还在。重新连接一次,走和首次连接相同的检测和安装流程
            let gone = t.docker.as_ref().is_some_and(|d| d.snapshot().is_some() && d.problem() == Some(Problem::NoDocker));
            if gone || t.docker.as_ref().is_some_and(|d| d.install_view().phase == docker::InstallPhase::Done) {
                t.docker = None;
                self.dock.seen = 0;
                redraw = true;
            }
        }
        if redraw {
            cx.notify();
        }
    }

    pub(crate) fn dock_refresh(&mut self, cx: &mut Context<Self>) {
        if self.page == Page::Config {
            self.conf_reload();
        }
        if self.page == Page::Registry {
            self.reg_reload();
        }
        self.sys_reset();
        if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            d.refresh();
        }
        cx.notify();
    }

    pub(crate) fn dock_act(&mut self, a: Action, cx: &mut Context<Self>) {
        if let Action::Sys(j) = &a {
            self.sys_note(j);
        }
        if self.demo {
            self.dock.notice = Some((tr("演示数据,不会真的执行", "Demo data — action not executed").into(), Instant::now()));
        } else if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
            if matches!(a, Action::ComposeUp { .. }) {
                self.dock.comp.applying = true;
                self.dock.comp.applying_since = Some(Instant::now());
            }
            if matches!(a, Action::Start(_) | Action::Stop(_) | Action::Restart(_) | Action::Remove(_) | Action::RemoveImage(_) | Action::RemoveVolume(_) | Action::Logout(_) | Action::Pull(_) | Action::PruneImages | Action::PruneVolumes) {
                self.dock.pending.retain(|p| p.0 != a.target());
                self.dock.pending.push((a.target().to_string(), a.verb().to_string(), Instant::now()));
            }
            if let Action::Sys(j) = &a {
                self.dock.pending.retain(|p| p.0 != j.target);
                self.dock.pending.push((j.target.clone(), j.label.clone(), Instant::now()));
            }
            d.act(a);
        }
        cx.notify();
    }

    /// 连接中 / 失败 / 没装 Docker / 权限不足 / 读取中:返回整页的状态页;可以正常显示数据时返回 None。
    pub(crate) fn docker_gate(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dock.gate_full.set(false);
        if self.demo {
            return None;
        }
        let a = self.workspace.active?;
        let tab = &self.workspace.tabs[a];
        if let Some(t) = tab.term.as_ref().filter(|t| !t.handle.ever_connected()) {
            self.dock.gate_full.set(true);
            return Some(self.connecting_page(ConnTarget::Terminal(a), t.handle.steps(), t.handle.host_prompt(), crate::terminal::ssh::STEP_LABELS, cx).into_any_element());
        }
        let Some(d) = tab.docker.as_ref() else { return Some(loading(tr("正在连接…", "Connecting…")).into_any_element()) };
        match d.status() {
            docker::Status::HostPrompt(p) => {
                self.dock.gate_full.set(true);
                Some(self.connecting_page(ConnTarget::Docker, d.steps(), Some(p), docker_step_labels(), cx).into_any_element())
            }
            docker::Status::Failed(_) => {
                self.dock.gate_full.set(true);
                Some(self.connecting_page(ConnTarget::Docker, d.steps(), None, docker_step_labels(), cx).into_any_element())
            }
            docker::Status::Connecting if d.epoch().is_none() => {
                self.dock.gate_full.set(true);
                Some(self.connecting_page(ConnTarget::Docker, d.steps(), None, docker_step_labels(), cx).into_any_element())
            }
            docker::Status::Connecting => Some(loading(tr("正在检测 Docker…", "Checking Docker…")).into_any_element()),
            docker::Status::Ready => {
                // 运维页读的是 SSH 命令的输出,Docker 有没有装都能用
                if self.page.is_sys() {
                    return None;
                }
                // 概览页是整机监控,不依赖 Docker:读到系统数据(或确定读不了)就能显示
                if self.page == Page::Overview {
                    return (d.monitor().is_none() && d.monitor_error().is_none()).then(|| loading(tr("正在读取系统信息…", "Loading system info…")).into_any_element());
                }
                // 有旧数据时继续显示(偶发的读取失败不该清空页面);Docker 停了、没权限了则要告诉用户
                if d.snapshot().is_some() && !matches!(d.problem(), Some(Problem::DaemonDown(_) | Problem::NoPermission(_))) {
                    return None;
                }
                match d.problem() {
                    Some(p) if self.page == Page::Database => Some(self.db_problem_page(p, cx).into_any_element()),
                    Some(p) => {
                        if p == Problem::NoDocker {
                            d.install_probe();
                        }
                        Some(self.problem_page(p, cx).into_any_element())
                    }
                    None => Some(loading(tr("正在读取容器…", "Loading containers…")).into_any_element()),
                }
            }
        }
    }

    pub(super) fn docker_install_output(&self) -> Option<(String, String, Vec<String>)> {
        let d = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref())?;
        let log = d.install_view().log;
        (!log.is_empty()).then(|| (tr("安装 Docker", "Install Docker").to_string(), crate::docker_install::progress(&log).1.to_string(), log))
    }

    /// 「没有安装 Docker」页上的一键安装:探测结果、安装源选择、按钮、安装日志
    fn install_section(&self, cx: &mut Context<Self>) -> Div {
        use crate::docker_install::Source;
        let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) else { return div() };
        let v = d.install_view();
        let note = |text: String, color: Rgba| div().max_w(px(520.0)).text_size(px(t::TYPE_CONTROL)).text_color(color).child(text);
        // 有日志才给入口
        let log_part = |cx: &mut Context<Self>| -> Div {
            if v.log.is_empty() {
                return div();
            }
            div().child(button("inst-log", IconName::ScrollText, tr("查看日志", "View Logs")).on_click(cx.listener(|this, _, _, cx| this.output_open(super::logpane::Output::Docker, cx))))
        };
        let col = div().mt(px(8.0)).flex().flex_col().items_center().gap(px(14.0));
        match v.phase {
            docker::InstallPhase::Idle | docker::InstallPhase::Probing => col.child(
                div().flex().flex_row().items_center().gap(px(8.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(dot_spinner(("inst-probe", 0), c::muted())).child(tr("正在检测系统和网络…", "Detecting system and network…")),
            ),
            docker::InstallPhase::Done => col.child(note(tr("Docker 安装完成,正在重新检测…", "Docker installed. Re-checking…").into(), c::online())),
            docker::InstallPhase::Running if v.cancelling => col
                .child(div().flex().flex_row().items_center().gap(px(8.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(dot_spinner(("inst-run", 0), c::muted())).child(tr("正在取消安装…", "Cancelling installation…")))
                .child(note(tr("正在结束服务器上的安装进程。apt 正在配置软件包时会等它处理完当前这个包,避免损坏系统,可能要几十秒", "Stopping the installer on the server. If apt is configuring a package, it will finish the current one safely, which may take a moment.").into(), c::ghost()))
                .child(log_part(cx)),
            docker::InstallPhase::Cancelled => col
                .child(div().flex().flex_row().items_center().gap(px(8.0)).child(icon(IconName::CircleX, 18.0, c::muted())).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(tr("安装已取消", "Installation Cancelled"))))
                .child(note(tr("服务器上的安装进程已停止,临时文件已清理。可以随时重新开始。", "The server installation process has stopped and temporary files were cleaned up. You can restart anytime.").into(), c::ghost()))
                .child(log_part(cx))
                .child(button("inst-restart", IconName::RefreshCw, tr("重新开始", "Start Over")).mt(px(2.0)).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(t) = this.workspace.active.and_then(|a| this.workspace.tabs.get_mut(a)) {
                        t.docker = None;
                    }
                    this.dock.seen = 0;
                    cx.notify();
                }))),
            docker::InstallPhase::Running => {
                let stalled = v.last_output.is_some_and(|t| t.elapsed().as_secs() >= 180);
                let (frac, step) = crate::docker_install::progress(&v.log);
                let mut col = col
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(4.0))
                            .child(div().flex().flex_row().items_center().gap(px(8.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(dot_spinner(("inst-run", 0), c::muted())).child(if v.cancelling { tr("正在取消…", "Cancelling…") } else { tr("正在安装 Docker", "Installing Docker") }))
                            .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if v.cancelling { tr("正在取消", "Cancelling").to_string() } else if is_en() { format!("Step: {step}") } else { format!("当前:{step}") })),
                    )
                    .child(
                        div()
                            .w(px(520.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .child(div().flex_1().h(px(4.0)).rounded(px(2.0)).bg(c::sunken()).overflow_hidden().child(div().h_full().w(relative(frac)).rounded(px(2.0)).bg(c::accent())))
                            .child(div().w(px(56.0)).text_right().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).child(if is_en() { format!("~{}%", (frac * 100.0).round() as u32) } else { format!("约 {}%", (frac * 100.0).round() as u32) })),
                    )
                    .child(log_part(cx))
                    .child(note(tr("安装在服务器上独立运行,断网、休眠或关掉 Otter 都不会中断", "Installation runs independently on the server — disconnecting, sleeping, or closing Otter won't interrupt it.").into(), c::ghost()));
                if stalled && !v.cancelling {
                    col = col.child(note(tr("已经 3 分钟没有新输出,可能网络卡住了。可以继续等,也可以取消后重试。", "No new output for 3 minutes — the network may be stalled. You can wait or cancel and retry.").into(), c::warn()));
                }
                if !v.cancelling {
                    col = col.child(button("inst-cancel", IconName::X, tr("取消安装", "Cancel Install")).mt(px(2.0)).on_click(cx.listener(|this, _, _, cx| {
                        if let Some(d) = this.workspace.active.and_then(|a| this.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
                            d.install_cancel();
                        }
                        cx.notify();
                    })));
                }
                col
            }
            docker::InstallPhase::Lost => col
                .child(log_part(cx))
                .child(note(tr("与服务器的连接断了。安装仍在服务器上继续,重新连接后可以接着看进度。", "Disconnected from the server. Installation continues on the server; reconnect to resume tracking progress.").into(), c::warn()))
                .child(button("inst-reconnect", IconName::RefreshCw, tr("重新检测", "Re-check")).on_click(cx.listener(|this, _, _, cx| {
                    // 重建连接:新连接探测到进行中的安装会自动接上
                    if let Some(t) = this.workspace.active.and_then(|a| this.workspace.tabs.get_mut(a)) {
                        t.docker = None;
                    }
                    this.dock.seen = 0;
                    cx.notify();
                }))),
            docker::InstallPhase::Failed(e) => {
                col.child(note(e, c::danger())).child(log_part(cx)).child(button("inst-again", IconName::RefreshCw, tr("重新检测", "Re-check")).on_click(cx.listener(|this, _, _, cx| {
                    // 重建连接再检测:失败常因为连接已断,复用旧连接会一直失败
                    if let Some(t) = this.workspace.active.and_then(|a| this.workspace.tabs.get_mut(a)) {
                        t.docker = None;
                    }
                    this.dock.seen = 0;
                    cx.notify();
                })))
            }
            docker::InstallPhase::Ready => {
                let Some(probe) = v.probe else { return col };
                if let Some(reason) = probe.blocked() {
                    return col.child(note(if is_en() { format!("One-click install unavailable: {reason}") } else { format!("不能一键安装:{reason}") }, c::ghost()));
                }
                let auto = probe.pick();
                let spd = |s: Source| probe.speed_of(s).map_or(tr("不通", "Unreachable").to_string(), crate::docker_install::fmt_speed);
                let mut items = vec![crate::ui::MenuItem::new(if is_en() {
                    format!("Auto (Recommended): {}", auto.map_or("None".into(), |s| format!("{} · {}", s.label(), spd(s))))
                } else {
                    format!("自动(推荐):{}", auto.map_or("无".into(), |s| format!("{} · {}", s.label(), spd(s))))
                })];
                items.extend(Source::ALL.iter().map(|s| crate::ui::MenuItem::new(format!("{} · {}", s.label(), spd(*s)))));
                let selected = self.dock.inst_src.and_then(|s| Source::ALL.iter().position(|x| *x == s)).map_or(0, |i| i + 1);
                let (t1, t2, t3) = (cx.entity(), cx.entity(), cx.entity());
                let chosen = self.dock.inst_src.or(auto);
                let accel = probe.hub_slow();
                let name = probe.os_name.clone();
                let select = div().w(px(240.0)).child(crate::ui::select_sized(
                        30.0,
                        "inst-src",
                        IconName::Package,
                        items,
                        selected,
                        self.dock.inst_src_open,
                        move |_, cx| t1.update(cx, |h, cx| {
                            h.dock.inst_src_open = !h.dock.inst_src_open;
                            cx.notify();
                        }),
                        move |i, _, cx| t2.update(cx, |h, cx| {
                            h.dock.inst_src = i.checked_sub(1).and_then(|k| Source::ALL.get(k).copied());
                            h.dock.inst_src_open = false;
                            cx.notify();
                        }),
                        move |_, cx| t3.update(cx, |h, cx| {
                            h.dock.inst_src_open = false;
                            cx.notify();
                        }),
                        None,
                    ));
                let go = button("inst-go", IconName::Download, tr("一键安装 Docker", "Install Docker")).on_click(cx.listener(move |this, _, _, cx| {
                    let Some(source) = chosen else { return };
                    this.dock.inst_accel = accel;
                    this.ask(DockAsk { title: tr("安装 Docker", "Install Docker"), tile: IconName::Container, name: name.clone(), detail: tr("这台服务器", "This server"), body: "", label: tr("开始安装", "Start Install"), action: Action::InstallDocker { source, accel }, list: Vec::new() }, cx);
                }));
                // 系统信息 / 安装源 + 安装按钮同一行
                col.child(note(format!("{} · {}", probe.os_name, probe.arch), c::ghost())).child(div().flex().flex_row().items_center().gap(px(8.0)).child(select).child(go))
            }
        }
    }

    fn problem_page(&self, p: Problem, cx: &mut Context<Self>) -> Div {
        let (ic, title, sub) = problem_text(&p);
        // 没装 Docker 时有自己的「重新检测」和安装流程,「重试」只在不能安装、用户去处理后才需要
        let show_retry = p != Problem::NoDocker
            || self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).is_some_and(|d| {
                let v = d.install_view();
                v.phase == docker::InstallPhase::Ready && v.probe.is_some_and(|p| p.blocked().is_some())
            });
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pb(px(72.0)) // 视觉重心上提:内容整体偏上一点才不显得沉
            .gap(px(10.0))
            .child(icon(ic, 34.0, c::ghost()))
            .child(div().mt(px(4.0)).text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(title))
            .children((!sub.is_empty()).then(|| div().max_w(px(520.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(sub)))
            .children((p == Problem::NoDocker).then(|| self.install_section(cx)))
            .children(show_retry.then(|| button("dock-retry", IconName::RefreshCw, tr("重试", "Retry")).mt(px(6.0)).on_click(cx.listener(|this, _, _, cx| {
                if let Some(t) = this.workspace.active.and_then(|a| this.workspace.tabs.get_mut(a)) {
                    t.docker = None;
                }
                this.dock.seen = 0;
                cx.notify();
            }))))
    }

    /// 页头右侧的按钮(各页不同)
    /// 容器页的搜索框:放在页签行右侧,工具栏档输入框
    pub(crate) fn dock_search(&self) -> Option<crate::ui::TextField> {
        let s = self.dock.search.as_ref()?;
        Some(crate::ui::text_field(s).bar().w(px(240.0)).icon(IconName::Search))
    }

    pub(crate) fn dock_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v: Vec<AnyElement> = self.sys_header_actions(cx);
        if self.page == Page::Database {
            match self.dbm_current() {
                // 已经装过:换成卸载(面板管理的只读,不给卸载)
                Some(inst) => {
                    if inst.container.panel.is_none() && self.dbm_in_settings() {
                        let name = inst.container.name.clone();
                        v.push(
                            div()
                                .id("db-uninstall")
                                .h(px(30.0))
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .rounded(px(t::RADIUS_MD))
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CONTROL))
                                .text_color(c::danger())
                                .hover(|s| s.bg(c::field_hover()))
                                .child(tr("卸载", "Uninstall"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.ask(DockAsk { title: tr("卸载数据库", "Uninstall Database"), tile: IconName::Database, name: name.clone(), detail: tr("数据库容器", "Database container"), body: tr("会停止并删除这个容器。数据存储卷和 compose 文件、.env 会保留在服务器上,需要时可以到「存储卷」页或服务器上手动删除", "Stops and removes this container. Data volumes, compose files, and .env are kept on the server and can be deleted manually from Volumes or via SSH."), label: tr("卸载", "Uninstall"), action: Action::Remove(name.clone()), list: Vec::new() }, cx);
                                }))
                                .into_any_element(),
                        );
                    }
                }
                // 没有实例时,「安装数据库」放在页面中间的空状态里(见 `database_page`)
                None => {}
            }
        }
        if self.page == Page::Apps {
            v.extend(self.apps_header_actions(cx));
        }
        if self.page == Page::Diagnose {
            v.extend(self.diag_header_actions(cx));
        }
        if self.page == Page::Topology {
            v.extend(self.topo_header_actions(cx));
        }
        if self.page == Page::Tunnels {
            v.extend(self.tunnel_header_actions(cx));
        }
        if self.page == Page::Containers {
            let checking = self.dock.ct.checking.is_some();
            let auto_on = self.dock.ct.cfg.as_ref().is_some_and(|c| c.auto_check);
            let menu_open = self.dock.ct.check_menu;
            let split_h = crate::ui::SEARCH_H;
            let main_btn = div()
                .id("dock-check-upd")
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .pl(px(10.0))
                .pr(px(8.0))
                .rounded_l(px(t::RADIUS_MD))
                .text_color(c::secondary())
                .text_size(px(t::TYPE_CONTROL))
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).text_color(c::text()))
                .child(if checking { dot_spinner(("dock-check-spin", 0), c::muted()).into_any_element() } else { icon(IconName::RefreshCw, 13.0, c::muted()).into_any_element() })
                .child(tr("检查更新", "Check Updates"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.ct.check_menu = false;
                    this.ct_check_all(cx);
                }));
            let more_btn = div()
                .id("dock-check-more")
                .h_full()
                .w(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_r(px(t::RADIUS_MD))
                .border_l_1()
                .border_color(c::border())
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()))
                .child(icon(if menu_open { IconName::ChevronUp } else { IconName::ChevronDown }, 13.0, c::muted()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.ct.check_menu = !this.dock.ct.check_menu;
                    cx.notify();
                }));
            let (t1, t2) = (cx.entity(), cx.entity());
            let split = div()
                .relative()
                .h(px(split_h))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .glass(t::RADIUS_MD, GlassStyle::CONTROL)
                .child(main_btn)
                .child(more_btn)
                .when(menu_open, |d| {
                    let toggle_item = if auto_on {
                        crate::ui::MenuItem::new(tr("关闭自动检查更新", "Disable Auto-Check")).icon(IconName::Check)
                    } else {
                        crate::ui::MenuItem::new(tr("开启自动检查更新", "Enable Auto-Check")).icon(IconName::Clock)
                    };
                    d.child(
                        div()
                            .absolute()
                            .top(px(split_h + 4.0))
                            .right_0()
                            .w(px(164.0))
                            .h(px(0.0))
                            .child(crate::ui::dropdown_menu_compact(
                                "dock-check-menu",
                                vec![toggle_item],
                                None,
                                crate::ui::MenuSide::Below,
                                0.0,
                                move |i, _, cx| {
                                    t1.update(cx, |this, cx| {
                                        this.dock.ct.check_menu = false;
                                        if i == 0 {
                                            this.ct_toggle_auto_check(cx);
                                        }
                                    })
                                },
                                move |_, cx| {
                                    t2.update(cx, |this, cx| {
                                        this.dock.ct.check_menu = false;
                                        cx.notify();
                                    })
                                },
                            )),
                    )
                });
            v.push(split.into_any_element());
            v.push(
                button("ct-create", IconName::Plus, tr("新建容器", "New Container"))
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, window, cx| this.ct_create_open(None, window, cx)))
                    .into_any_element(),
            );
        }
        if self.page == Page::Stacks {
            v.push(
                button("stack-create", IconName::Plus, tr("创建堆栈", "New Stack"))
                    .on_click(cx.listener(|this, _, window, cx| this.create_open(window, cx)))
                    .into_any_element(),
            );
        }
        if self.page == Page::Images {
            v.push(
                button_busy("dock-pull", IconName::Download, tr("拉取镜像", "Pull Image"), self.verb_busy("拉取"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.pull_open = !this.dock.pull_open;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            v.push(
                button_busy("dock-load-img", IconName::Upload, tr("上传镜像", "Upload Image"), self.dock.img_up.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.img_load_open(None, window, cx)))
                    .into_any_element(),
            );
            v.push(
                button_busy("dock-prune-images", IconName::Trash, tr("清理镜像", "Prune Images"), self.verb_busy("清理镜像"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        // 没被任何容器用到的镜像(和 docker image prune -a 的范围一致)
                        let snap = this.dock.snap.clone();
                        let unused: Vec<&docker::Image> = snap.images.iter().filter(|i| !snap.containers.iter().any(|ct| i.matches(&ct.image))).collect();
                        if unused.is_empty() {
                            this.dock.notice = Some((tr("没有未使用的镜像可清理", "No unused images to prune").into(), Instant::now()));
                            cx.notify();
                            return;
                        }
                        let list = unused.iter().map(|i| format!("{}:{}  ·  {}", i.repo, i.tag, i.size)).collect();
                        let nm = if is_en() { format!("{} unused images", unused.len()) } else { format!("{} 个未使用的镜像", unused.len()) };
                        this.ask(DockAsk { title: tr("清理镜像", "Prune Images"), tile: IconName::Image, name: nm, detail: tr("Docker 镜像", "Docker images"), body: tr("删除下面这些没有被任何容器使用的镜像,需要时可以重新拉取", "Remove the unused images listed below. They can be pulled again later."), label: tr("清理镜像", "Prune Images"), action: Action::PruneImages, list }, cx);
                    }))
                    .into_any_element(),
            );
        }
        if self.page == Page::Images {
            v.push(
                button_busy("dock-prune-cache", IconName::Trash, tr("清理构建缓存", "Prune Build Cache"), self.verb_busy("清理构建缓存"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ask(DockAsk { title: tr("清理构建缓存", "Prune Build Cache"), tile: IconName::Trash, name: tr("构建缓存", "Build Cache").into(), detail: tr("Docker 构建缓存", "Docker build cache"), body: tr("删除 docker build 留下的全部构建缓存,下次构建会从头开始;不影响镜像和容器", "Remove all docker build cache. Future builds will start fresh; images and containers are unaffected."), label: tr("清理构建缓存", "Prune Build Cache"), action: Action::PruneBuildCache, list: Vec::new() }, cx);
                    }))
                    .into_any_element(),
            );
        }
        if self.page == Page::Registry {
            v.push(
                button("reg-add", IconName::Plus, tr("添加仓库", "Add Registry"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.reg.open = !this.dock.reg.open;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        if self.page == Page::Volumes {
            v.push(
                button_busy("dock-prune-volumes", IconName::Trash, tr("清理存储卷", "Prune Volumes"), self.verb_busy("清理存储卷"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        // 没被任何容器挂载的存储卷(含已停止的容器,和 docker volume prune 一致)
                        let snap = this.dock.snap.clone();
                        let unused: Vec<&docker::Volume> = snap.volumes.iter().filter(|v| snap.volume_users(v).is_empty()).collect();
                        if unused.is_empty() {
                            this.dock.notice = Some((tr("没有未使用的存储卷可清理", "No unused volumes to prune").into(), Instant::now()));
                            cx.notify();
                            return;
                        }
                        let list = unused.iter().map(|v| match &v.size { Some(sz) => format!("{}  ·  {}", v.name, sz), None => format!("{}  ·  …", v.name) }).collect();
                        let nm = if is_en() { format!("{} unused volumes", unused.len()) } else { format!("{} 个未使用的存储卷", unused.len()) };
                        this.ask(DockAsk { title: tr("清理存储卷", "Prune Volumes"), tile: IconName::HardDrive, name: nm, detail: tr("Docker 存储卷", "Docker volumes"), body: tr("删除下面这些没有被任何容器使用的存储卷,里面的数据无法恢复", "Remove the unused volumes listed below. Data inside cannot be recovered."), label: tr("清理存储卷", "Prune Volumes"), action: Action::PruneVolumes, list }, cx);
                    }))
                    .into_any_element(),
            );
        }
        // 配置、镜像仓库是编辑页,保留手动刷新(自动重读会冲掉正在改的内容);其余页面都自动重读(进入页面、重新获得焦点、停留时定时),不需要手动刷新
        if !matches!(self.page, Page::Config | Page::Registry) {
            return v;
        }
        v.push(div().id("dock-refresh").size(px(30.0)).flex().items_center().justify_center().cursor_pointer().child(icon(IconName::RefreshCw, 15.0, c::muted())).hover(|s| s.opacity(0.7)).on_click(cx.listener(|this, _, _, cx| {
            if this.page == Page::Database {
                this.dbm_invalidate();
            }
            if this.page == Page::Store {
                this.store_refresh(cx);
            }
            this.dock_refresh(cx)
        })).into_any_element());
        v
    }

    /// Docker 相关页面固定的副标题:引擎版本、架构、容器数
    /// 副标题:镜像页说镜像数量和有几个没被容器用
    fn images_info_line(&self) -> String {
        let s = &self.dock.snap;
        let unused = s.images.iter().filter(|i| s.image_users(i) == 0).count();
        let mut parts = self.docker_ver_arch();
        parts.push(if is_en() {
            if s.images.len() == 1 { "1 image".into() } else { format!("{} images", s.images.len()) }
        } else {
            format!("{} 个镜像", s.images.len())
        });
        if unused > 0 {
            parts.push(if is_en() { format!("{unused} unused") } else { format!("{unused} 个未使用") });
        }
        parts.join(" · ")
    }

    /// 副标题:存储卷页说卷的数量和有几个没被容器挂载
    fn volumes_info_line(&self) -> String {
        let s = &self.dock.snap;
        let unused = s.volumes.iter().filter(|v| s.volume_users(v).is_empty()).count();
        let mut parts = self.docker_ver_arch();
        parts.push(if is_en() {
            if s.volumes.len() == 1 { "1 volume".into() } else { format!("{} volumes", s.volumes.len()) }
        } else {
            format!("{} 个存储卷", s.volumes.len())
        });
        if unused > 0 {
            parts.push(if is_en() { format!("{unused} unmounted") } else { format!("{unused} 个未挂载") });
        }
        parts.join(" · ")
    }

    /// 副标题开头:Docker 版本和架构(容器相关各页共用)
    pub(super) fn docker_ver_arch(&self) -> Vec<String> {
        let s = &self.dock.snap;
        let mut parts = vec![if s.version.is_empty() { tr("版本未知", "Unknown version").to_string() } else { s.version.clone() }];
        if !s.arch.is_empty() {
            parts.push(s.arch.clone());
        }
        parts
    }

    fn docker_info_line(&self) -> String {
        let s = &self.dock.snap;
        let mut parts = self.docker_ver_arch();
        parts.push(if is_en() {
            format!("{} containers, {} running", s.containers.len(), s.running())
        } else {
            format!("{} 个容器,{} 个运行中", s.containers.len(), s.running())
        });
        let sick = s.containers.iter().filter(|c| c.status.contains("(unhealthy)")).count();
        if sick > 0 {
            parts.push(if is_en() { format!("{sick} unhealthy") } else { format!("{sick} 个不健康") });
        }
        parts.join(" · ")
    }

    pub(crate) fn dock_subtitle(&self) -> String {
        let n = &self.node().name;
        match self.page {
            Page::Overview => if is_en() { format!("System resources on {n}") } else { format!("{n} 的系统资源") },
            Page::Diagnose => self.diag_subtitle(),
            Page::Apps => if is_en() { format!("Multi-replica container apps & domain routing on {n}") } else { format!("{n} 上的多副本容器应用与域名路由") },
            Page::Topology => self.topo_subtitle(),
            Page::Containers => self.docker_info_line(),
            Page::Database => if is_en() { format!("Database containers on {n}") } else { format!("{n} 上的数据库容器") },
            Page::Store => tr("一键安装常用应用;列表来自 GitHub 上的应用目录", "One-click install for popular apps from the GitHub catalog").to_string(),
            Page::Tunnels => if is_en() { format!("SSH port-forwarding tunnels on {n} (Local -L / Remote -R)") } else { format!("{n} 的 SSH 端口转发隧道(本地转发 -L / 远程转发 -R)") },
            Page::Stacks => self.docker_info_line(),
            Page::Images => self.images_info_line(),
            Page::Volumes => self.volumes_info_line(),
            Page::Registry => self.reg_info_line(),
            Page::Config => self.docker_info_line(),
            Page::Processes | Page::Services | Page::Firewall | Page::Storage | Page::Cron | Page::Websites | Page::Toolbox => self.sys_subtitle().unwrap_or_default(),
        }
    }

    pub(crate) fn docker_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Overview => self.overview_page(cx),
            Page::Diagnose => self.diagnose_page(cx),
            Page::Apps => self.apps_page(cx),
            Page::Topology => self.topo_page(cx),
            Page::Containers => self.containers_page(cx),
            Page::Database => self.database_page(cx),
            Page::Store => self.store_page(cx),
            Page::Tunnels => self.tunnel_panel_page(cx),
            Page::Images => self.images_page(cx),
            Page::Volumes => self.volumes_page(cx),
            Page::Registry => self.registry_page(cx),
            Page::Config => self.config_page(cx),
            Page::Stacks => div().into_any_element(),
            Page::Processes | Page::Services | Page::Firewall | Page::Storage | Page::Cron | Page::Websites | Page::Toolbox => self.sys_page(cx),
        }
    }

    /// 页面最上层的覆盖物:确认框、操作结果提示
    pub(crate) fn dock_overlays(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v: Vec<AnyElement> = Vec::new();
        v.extend(self.ct_drawer(window, cx));
        if let Some(m) = self.cron_log_drawer(window, cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.mount_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.fw_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.fw_du_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.lens_confirm_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.lens_delete_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.img_load_dialog(cx) {
            v.push(m.into_any_element());
        }
        v.extend(self.lens_menu_view(cx));
        v.extend(self.web_overlays(window, cx));
        if let Some(m) = self.create_drawer(window, cx) {
            v.push(m.into_any_element());
        }
        self.dbm_prepare(window, cx);
        self.api_prepare(window, cx);
        v.extend(self.api_overlays(window, cx));
        // 盖在弹窗和安装抽屉上面
        if let Some(m) = self.output_drawer(window, cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.comp_dialog(window, cx) {
            v.push(m.into_any_element());
        }
        if let Some(m) = self.ct_edit_dialog(cx) {
            v.push(m.into_any_element());
        }
        v.extend(self.apps_dialog(window, cx));
        if let Some(m) = self.cron_dialog(cx) {
            v.push(m.into_any_element());
        }
        if let Some(cf) = self.dock.confirm.as_ref().filter(|c| matches!(c.action, Action::PruneImages | Action::PruneVolumes)) {
            v.push(self.dock_prune_dialog(cf.action.clone(), cf.list.clone(), cx).into_any_element());
        } else if let Some(cf) = &self.dock.confirm {
            let mut action = cf.action.clone();
            let install = matches!(action, Action::InstallDocker { .. });
            let calm = matches!(&action, Action::Sys(j) if j.calm);
            if let Action::InstallDocker { accel, .. } = &mut action {
                *accel = self.dock.inst_accel;
            }
            let spec = crate::confirm::Confirm {
                ids: ["dock-cancel", "dock-ok"],
                title: cf.title,
                tile: Self::icon_tile(cf.tile, c::accent(), c::accent_soft()).into_any_element(),
                name: cf.name.clone().into(),
                detail: cf.detail.into(),
                points: if let Action::InstallDocker { source, .. } = &cf.action {
                    let spd = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).and_then(|d| d.install_view().probe).and_then(|p| p.speed_of(*source));
                    vec![
                        (IconName::Download, c::accent(), tr("经 SSH 在服务器上以 root 执行 Docker 官方安装脚本,装完设为开机自启", "Runs the official Docker install script as root over SSH and enables it on boot").into()),
                        (IconName::Globe, c::muted(), if is_en() {
                            format!("Mirror: {}{}, falls back automatically on failure", source.label(), spd.map_or(String::new(), |x| format!(" ({})", crate::docker_install::fmt_speed(x))))
                        } else {
                            format!("安装源:{}{},失败会自动换用其他源", source.label(), spd.map_or(String::new(), |x| format!("(测速 {})", crate::docker_install::fmt_speed(x))))
                        }.into()),
                    ]
                } else if cf.body.is_empty() && !cf.list.is_empty() {
                    let first_icon = if calm { (IconName::Check, c::accent()) } else { (IconName::Trash, c::danger()) };
                    std::iter::once((first_icon.0, first_icon.1, cf.list[0].clone().into()))
                        .chain(cf.list.iter().skip(1).take(7).map(|x| (cf.tile, c::muted(), x.clone().into())))
                        .chain((cf.list.len() > 8).then(|| (cf.tile, c::ghost(), if is_en() { format!("…and {} more", cf.list.len() - 8) } else { format!("…还有 {} 个", cf.list.len() - 8) }.into())))
                        .collect()
                } else {
                    (!cf.body.is_empty())
                        .then(|| if calm { (IconName::Check, c::accent(), cf.body.into()) } else { (IconName::Trash, c::danger(), cf.body.into()) })
                        .into_iter()
                        .chain(cf.list.iter().take(8).map(|x| (cf.tile, c::muted(), x.clone().into())))
                        .chain((cf.list.len() > 8).then(|| (cf.tile, c::ghost(), if is_en() { format!("…and {} more", cf.list.len() - 8) } else { format!("…还有 {} 个", cf.list.len() - 8) }.into())))
                        .collect()
                },
                ok_label: cf.label,
                kind: if install || calm { crate::confirm::ConfirmKind::Action } else { crate::confirm::ConfirmKind::Danger },
                extra: install.then(|| self.accel_check(cx).into_any_element()),
            };
            v.push(self.delete_confirm("dock-confirm", spec, |this| {
                // 取消 HTTP 仓库的确认时,后台暂存的登录凭据一并丢掉
                if matches!(this.dock.confirm.as_ref().map(|c| &c.action), Some(Action::ConfirmInsecure(_))) {
                    this.reg_drop_pending();
                }
                this.dock.confirm = None;
            }, move |this, cx| {
                this.dock.confirm = None;
                this.dock_act(action.clone(), cx);
            }, cx).into_any_element());
        }
        if let Some((msg, _)) = &self.dock.notice {
            v.push(
                div()
                    .absolute()
                    .bottom(px(20.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(div().max_w(px(560.0)).px(px(14.0)).py(px(8.0)).rounded(px(t::RADIUS_MD)).bg(c::dialog()).border_1().border_color(c::dialog_border()).text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(msg.clone()))
                    .into_any_element(),
            );
        }
        v
    }

    /// 清理镜像 / 清理存储卷的确认窗口(新窗口版式):头部 + 可滚动的表格(名称 / 大小)+ 底栏(左侧红字提醒,右侧取消和红色确认)。
    /// 清单每项是「名称  ·  大小」,没有大小的卷只有名称
    fn dock_prune_dialog(&self, action: Action, list: Vec<String>, cx: &mut Context<Self>) -> Stateful<Div> {
        let images = matches!(action, Action::PruneImages);
        let (title, sub, first, label) = if images {
            (
                if is_en() { format!("Prune Images · {}", list.len()) } else { format!("清理镜像 · {} 个", list.len()) },
                tr("删除没有被任何容器使用的镜像,需要时可以重新拉取", "Remove images not used by any container. They can be pulled again later."),
                tr("镜像", "Image"),
                tr("清理镜像", "Prune Images"),
            )
        } else {
            (
                if is_en() { format!("Prune Volumes · {}", list.len()) } else { format!("清理存储卷 · {} 个", list.len()) },
                tr("删除没有被任何容器使用的存储卷,里面的数据无法恢复", "Remove volumes not used by any container. Data inside cannot be recovered."),
                tr("存储卷", "Volume"),
                tr("清理存储卷", "Prune Volumes"),
            )
        };
        let rows: Vec<Stateful<Div>> = list
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let (name, size) = x.rsplit_once("  ·  ").unwrap_or((x.as_str(), ""));
                div()
                    .id(("dock-prune-row", i))
                    .h(px(PRUNE_ROW_H))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .px(px(16.0))
                    .border_b_1()
                    .border_color(c::border())
                    .hover(|s| s.bg(c::field_hover()))
                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(SharedString::from(name.to_string())))
                    .child(div().w(px(PRUNE_SIZE_W)).flex_shrink_0().flex().justify_end().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(size.to_string())))
            })
            .collect();
        let header = div().child(head(first).flex_1().min_w_0()).child(div().w(px(PRUNE_SIZE_W)).flex().justify_end().child(head(tr("大小", "Size"))));
        // 行数少时表格随内容,多了封顶 PRUNE_TABLE_MAX 在里面滚动
        let h = (34.0 + PRUNE_ROW_H * list.len() as f32 + 2.0).min(PRUNE_TABLE_MAX);
        let body = crate::ui::form_body().child(div().h(px(h)).flex().flex_col().child(table("dock-prune-table", header, rows)));
        let cancel = crate::node_form::ctl_btn("dock-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
            this.dock.confirm = None;
            cx.notify();
        }));
        let ok = crate::ui::alert_solid_btn("dock-ok", Some(IconName::Trash), label, None, c::danger()).h(px(34.0)).px(px(16.0)).w_auto().on_click(cx.listener(move |this, _, _, cx| {
            this.dock.confirm = None;
            this.dock_act(action.clone(), cx);
        }));
        let head_el = crate::ui::form_head(title, sub, cx.listener(|this, _, _, cx| {
            this.dock.confirm = None;
            cx.notify();
        }));
        let foot = crate::ui::form_foot(Some((tr("此操作无法撤销", "This action cannot be undone").into(), c::danger())), [cancel.into_any_element(), ok.into_any_element()]);
        crate::ui::modal(
            "dock-confirm",
            PRUNE_DLG_W,
            cx.listener(|this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    this.dock.confirm = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }),
            [head_el.into_any_element(), body.into_any_element(), foot.into_any_element()],
        )
    }

    /// 安装确认框里的「配置镜像加速」勾选项:默认值取决于 Docker Hub 实测是否慢
    fn accel_check(&self, cx: &mut Context<Self>) -> Div {
        let on = self.dock.inst_accel;
        let slow = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).and_then(|d| d.install_view().probe).is_some_and(|p| p.hub_slow());
        let hint = if slow { tr("检测到 Docker Hub 访问较慢,建议开启", "Slow Docker Hub access detected — recommended") } else { tr("Docker Hub 访问正常,一般不需要", "Docker Hub access is normal — usually not needed") };
        div().w_full().flex().flex_row().items_start().gap(px(10.0)).px(px(2.0)).child(
            div()
                .id("inst-accel")
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .cursor_pointer()
                .child(
                    div()
                        .mt(px(1.0))
                        .size(px(16.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .border_1()
                        .when(on, |d| d.bg(c::accent()).border_color(c::accent()))
                        .when(!on, |d| d.border_color(c::field_border()))
                        .children(on.then(|| icon(IconName::Check, 12.0, c::on_accent()))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(tr("配置 Docker Hub 镜像加速", "Configure Docker Hub Registry Mirror")))
                        .child(div().text_size(px(t::TYPE_MICRO + 1.0)).text_color(c::ghost()).child(hint)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.inst_accel = !this.dock.inst_accel;
                    cx.notify();
                })),
        )
    }

    pub(super) fn ask(&mut self, ask: DockAsk, cx: &mut Context<Self>) {
        self.dock.confirm = Some(ask);
        cx.notify();
    }

    pub(super) fn is_busy(&self, target: &str) -> bool {
        self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).is_some_and(|d| d.is_busy(target))
    }

    /// 行尾的 `⋯` 菜单(规范 5.8):只有低频或破坏性操作的行用它。`key` 区分是哪一行的菜单在展开;
    /// `busy` 时 `⋯` 换成转圈;选了第 k 项调 `on_pick(k, this, cx)`
    pub(super) fn row_more(&self, key: String, id: &'static str, i: usize, items: Vec<crate::ui::MenuItem>, busy: bool, on_pick: impl Fn(usize, &mut Home, &mut Context<Home>) + 'static, cx: &mut Context<Self>) -> Div {
        let open = self.dock.ct_menu.as_deref() == Some(key.as_str());
        let k1 = key.clone();
        let more = if busy {
            div().id((id, i)).size(px(24.0)).flex().items_center().justify_center().child(dot_spinner((id, i), c::muted()))
        } else {
            icon_btn_c((id, i), IconName::Ellipsis, c::muted()).when(open, |d| d.bg(c::raised())).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.ct_menu = if this.dock.ct_menu.as_deref() == Some(k1.as_str()) { None } else { Some(k1.clone()) };
                cx.notify();
            }))
        };
        let mut wrap = div().relative().child(more);
        if open && !busy {
            let (t1, t2) = (cx.entity(), cx.entity());
            wrap = wrap.child(div().absolute().top(px(28.0)).right_0().w(px(crate::ui::DROPDOWN_COMPACT_W)).h(px(0.0)).child(crate::ui::dropdown_menu_compact(
                "row-more-menu",
                items,
                None,
                crate::ui::MenuSide::Below,
                0.0,
                move |k, _, cx| {
                    t1.update(cx, |this, cx| {
                        this.dock.ct_menu = None;
                        on_pick(k, this, cx);
                        cx.notify();
                    })
                },
                move |_, cx| {
                    t2.update(cx, |this, cx| {
                        this.dock.ct_menu = None;
                        cx.notify();
                    })
                },
            )));
        }
        wrap
    }

    /// 吸顶时跟页签一起钉在顶部的表头;当前页没有表格(或表格是空的)时为 None
    pub(crate) fn list_header(&self, cx: &mut Context<Self>) -> Option<Div> {
        let snap = &self.dock.snap;
        match self.page {
            Page::Containers if !snap.containers.is_empty() => {
                let q = self.dock.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default();
                let any = q.is_empty() || snap.containers.iter().any(|c| c.name.to_lowercase().contains(&q) || c.image.to_lowercase().contains(&q) || c.project.as_deref().is_some_and(|p| p.to_lowercase().contains(&q)));
                any.then(|| self.ct_header(cx))
            }
            Page::Images if !snap.images.is_empty() => Some(Self::img_header()),
            Page::Volumes if !snap.volumes.is_empty() => Some(Self::vol_header()),
            Page::Registry => self.reg_header(),
            Page::Processes | Page::Services | Page::Cron => self.sys_list_header(),
            _ => None,
        }
    }

    // ---- 容器 ----

    /// 容器表的表头(表格和吸顶条各画一份)
    pub(crate) fn ct_header(&self, cx: &mut Context<Self>) -> Div {
        let sorter = |id: &'static str, label: &'static str, k: SortKey, cx: &mut Context<Self>| {
            let on = self.dock.sort.0 == k;
            let arrow = if !on { None } else if self.dock.sort.1 { Some(IconName::ArrowUp) } else { Some(IconName::ArrowDown) };
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .cursor_pointer()
                .text_color(if on { c::secondary() } else { c::ghost() })
                .child(head(label).text_color(if on { c::secondary() } else { c::ghost() }))
                .children(arrow.map(|a| icon(a, 11.0, c::muted())))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dock.sort = if this.dock.sort.0 == k { (k, !this.dock.sort.1) } else { (k, k == SortKey::Name || k == SortKey::State) };
                    cx.notify();
                }))
        };
        div()
            .child(sorter("h-name", tr("名称", "Name"), SortKey::Name, cx).w(px(200.0)).flex_shrink_0())
            .child(head(tr("堆栈", "Stack")).w(px(96.0)).flex_shrink_0())
            .child(head(tr("镜像", "Image")).flex_1().min_w_0())
            .child(sorter("h-state", tr("状态", "Status"), SortKey::State, cx).w(px(78.0)).flex_shrink_0())
            .child(sorter("h-cpu", "CPU", SortKey::Cpu, cx).w(px(54.0)).flex_shrink_0().justify_end())
            .child(sorter("h-mem", tr("内存", "Memory"), SortKey::Mem, cx).w(px(70.0)).flex_shrink_0().justify_end())
            .child(head(tr("端口", "Ports")).w(px(136.0)).flex_shrink_0())
            .child(div().w(px(ACTS_W)).flex_shrink_0())
    }


    fn containers_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let snap = self.dock.snap.clone();
        if snap.containers.is_empty() {
            return empty_state(IconName::Container, tr("还没有容器", "No containers yet"), tr("这台服务器上没有任何容器", "No containers found on this server")).into_any_element();
        }
        let q = self.dock.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default();
        let mut list: Vec<&Container> = snap.containers.iter().filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.image.to_lowercase().contains(&q) || c.project.as_deref().is_some_and(|p| p.to_lowercase().contains(&q))).collect();
        let (key, asc) = self.dock.sort;
        let stat = |c: &Container| snap.stats.get(&c.id).copied().unwrap_or_default();
        list.sort_by(|a, b| {
            let o = match key {
                SortKey::Name => a.name.cmp(&b.name),
                SortKey::State => b.running().cmp(&a.running()).then(a.name.cmp(&b.name)),
                SortKey::Cpu => stat(a).cpu.partial_cmp(&stat(b).cpu).unwrap_or(std::cmp::Ordering::Equal),
                SortKey::Mem => stat(a).mem.cmp(&stat(b).mem),
            };
            if asc { o } else { o.reverse() }
        });

        let header = self.ct_header(cx);

        let mut rows: Vec<Stateful<Div>> = Vec::new();
        for (i, ct) in list.iter().enumerate() {
            let st = stat(ct);
            let up = ct.running();
            let (fg, _) = state_color(ct);
            let busy = self.ct_busy_name(&ct.name);
            let name = ct.name.clone();
            // 顺序:停止/启动、文件、日志、终端、⋯;悬停这一行才出现前两个,日志、终端、⋯常驻;重启和删除在 ⋯ 菜单里
            // 点操作列不触发整行的「打开详情」
            let mut acts = div().id(("ct-acts", i)).w(px(ACTS_W)).flex().flex_row().justify_end().items_center().gap(px(2.0)).on_click(|_, _, cx| cx.stop_propagation());
            if ct.panel.is_none() {
                let hov = |b: Stateful<Div>, keep: bool| if keep { b } else { b.opacity(0.0).group_hover("ct-row", |s| s.opacity(1.0)) };
                // 正在执行的那个按钮换成加载动画,其余照常
                let slot = |id: &'static str, ic: IconName, color: Rgba, verb: &'static str| {
                    if busy == Some(verb) {
                        div().id((id, i)).size(px(24.0)).flex().items_center().justify_center().child(dot_spinner((id, i), color))
                    } else {
                        icon_btn_c((id, i), ic, color)
                    }
                };
                let n = name.clone();
                let power = if up {
                    let b = slot("stop", IconName::Square, c::muted(), "停止");
                    if busy == Some("停止") { b } else { b.on_click(cx.listener(move |this, _, _, cx| this.dock_act(Action::Stop(n.clone()), cx))) }
                } else {
                    let b = slot("start", IconName::Play, c::online(), "启动");
                    if busy == Some("启动") { b } else { b.on_click(cx.listener(move |this, _, _, cx| this.dock_act(Action::Start(n.clone()), cx))) }
                };
                acts = acts.child(hov(power, busy.is_some()));
                let n = name.clone();
                acts = acts.child(hov(
                    icon_btn_c(("ct-files", i), IconName::FolderOpen, c::muted()).on_click(cx.listener(move |this, _, window, cx| this.ct_open(n.clone(), up, super::ctpanel::CtTab::Files, window, cx))),
                    false,
                ));
                let n = name.clone();
                acts = acts.child(icon_btn_c(("ct-logs", i), IconName::ScrollText, c::muted()).on_click(cx.listener(move |this, _, window, cx| this.ct_open(n.clone(), up, super::ctpanel::CtTab::Logs, window, cx))));
                let n = name.clone();
                acts = acts.child(icon_btn_c(("ct-term", i), IconName::SquareTerminal, c::muted()).on_click(cx.listener(move |this, _, window, cx| this.ct_open(n.clone(), up, super::ctpanel::CtTab::Term, window, cx))));
                // ⋯ 菜单:重启(运行中才有)、删除
                let open = self.dock.ct_menu.as_deref() == Some(name.as_str());
                let n = name.clone();
                let more = if matches!(busy, Some("重启") | Some("删除")) {
                    div().id(("ct-more", i)).size(px(24.0)).flex().items_center().justify_center().child(dot_spinner(("ct-more", i), c::muted()))
                } else {
                    icon_btn_c(("ct-more", i), IconName::Ellipsis, c::muted()).when(open, |d| d.bg(c::raised())).on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.ct_menu = if this.dock.ct_menu.as_deref() == Some(n.as_str()) { None } else { Some(n.clone()) };
                        cx.notify();
                    }))
                };
                let mut wrap = div().relative().child(more);
                if open {
                    #[derive(Clone, Copy)]
                    enum CtMenuAct {
                        Restart,
                        Edit,
                        Clone,
                        Import,
                        Remove,
                    }
                    let mut items = Vec::new();
                    let mut acts_map = Vec::new();
                    if up {
                        items.push(crate::ui::MenuItem::new(tr("重启", "Restart")).icon(IconName::RotateCw));
                        acts_map.push(CtMenuAct::Restart);
                    }
                    items.push(crate::ui::MenuItem::new(tr("编辑容器", "Edit Container")).icon(IconName::Pencil));
                    acts_map.push(CtMenuAct::Edit);
                    items.push(crate::ui::MenuItem::new(tr("复制容器", "Clone Container")).icon(IconName::Copy));
                    acts_map.push(CtMenuAct::Clone);
                    if can_import_container(ct) {
                        items.push(crate::ui::MenuItem::new(tr("迁入应用", "Migrate to App")).icon(IconName::Layers));
                        acts_map.push(CtMenuAct::Import);
                    }
                    items.push(crate::ui::MenuItem::new(tr("删除容器", "Delete Container")).icon(IconName::Trash).danger());
                    acts_map.push(CtMenuAct::Remove);
                    let (t1, t2, n) = (cx.entity(), cx.entity(), name.clone());
                    wrap = wrap.child(div().absolute().top(px(28.0)).right_0().w(px(crate::ui::DROPDOWN_COMPACT_W)).h(px(0.0)).child(crate::ui::dropdown_menu_compact(
                        "ct-more-menu",
                        items,
                        None,
                        crate::ui::MenuSide::Below,
                        0.0,
                        move |k, window, cx| {
                            let n = n.clone();
                            let act = acts_map.get(k).copied();
                            t1.update(cx, |this, cx| {
                                this.dock.ct_menu = None;
                                match act {
                                    Some(CtMenuAct::Restart) => this.dock_act(Action::Restart(n), cx),
                                    Some(CtMenuAct::Edit) => this.ct_edit_open(n, super::ctedit::CtEditTab::Image, window, cx),
                                    Some(CtMenuAct::Clone) => this.ct_clone_open(n, window, cx),
                                    Some(CtMenuAct::Import) => this.apps_open_import_for(Some(n), cx),
                                    Some(CtMenuAct::Remove) => {
                                        this.ask(DockAsk { title: tr("删除容器", "Delete Container"), tile: IconName::Box, name: n.clone(), detail: tr("Docker 容器", "Docker container"), body: tr("强制删除,容器内未保存到存储卷的数据会丢失", "Force remove. Data inside the container not saved to a volume will be lost."), label: tr("删除容器", "Delete Container"), action: Action::Remove(n), list: Vec::new() }, cx);
                                    }
                                    None => {}
                                }
                                cx.notify();
                            })
                        },
                        move |_, cx| {
                            t2.update(cx, |this, cx| {
                                this.dock.ct_menu = None;
                                cx.notify();
                            })
                        },
                    )));
                }
                acts = acts.child(wrap);
            }
            // 状态:正常运行只写时长(普通文字),异常才上色
            let unhealthy = ct.status.contains("(unhealthy)");
            let (st_text, st_color) = if up && !unhealthy {
                (if is_en() { format!("Up {}", docker::uptime_text(ct)) } else { format!("运行 {}", docker::uptime_text(ct)) }, c::muted())
            } else if unhealthy {
                (if is_en() { format!("Unhealthy · {}", docker::uptime_text(ct)) } else { format!("不健康 · {}", docker::uptime_text(ct)) }, c::warn())
            } else {
                (docker::uptime_text(ct), if fg == c::muted() { c::ghost() } else { fg })
            };
            let (img_name, img_tag) = short_image(&ct.image);
            let host_ports: Vec<&String> = ct.ports.iter().filter(|p| p.contains("->")).collect();
            let ports = host_ports
                .iter()
                .take(2)
                .enumerate()
                .map(|(pi, p)| {
                    if let Some(hp) = super::tunnelpage::parse_host_port(p) {
                        self.tunnel_port_pill(("ct-port-tun", i * 10 + pi), (*p).clone(), ct.name.clone(), hp, false, cx)
                    } else {
                        tag((*p).clone()).into_any_element()
                    }
                })
                .collect::<Vec<_>>();
            let more = host_ports.len().saturating_sub(2);
            rows.push(
                row(("ct", i))
                    .group("ct-row")
                    .cursor_pointer()
                    .on_click({
                        let (n, up) = (name.clone(), up);
                        cx.listener(move |this, _, window, cx| this.ct_open(n.clone(), up, super::ctpanel::CtTab::Overview, window, cx))
                    })
                    .child(
                        div()
                            .w(px(200.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(fg))
                            .child(div().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(ct.name.clone()))
                            // 面板管理的容器只放一把锁,原因放悬停提示里
                            .children(ct.panel.map(|p| {
                                let why = if is_en() { format!("Managed by {p} (read-only): Otter does not modify it to avoid conflicts") } else { format!("由 {p} 管理,只读:Otter 不修改它,避免和面板互相覆盖") };
                                div().id(("ct-ro", i)).flex_shrink_0().size(px(18.0)).flex().items_center().justify_center().rounded(px(t::RADIUS_XS)).bg(c::idle_soft()).child(icon(IconName::Lock, 10.0, c::muted())).tooltip(move |_, cx| cx.new(|_| crate::files::Tip(why.clone())).into())
                            })),
                    )
                    .child(div().w(px(96.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(ct.project.clone().unwrap_or_else(|| "—".into())))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .overflow_hidden()
                                    .text_size(px(t::TYPE_CONTROL))
                                    .font_family(MONO)
                                    .child(div().min_w_0().truncate().text_color(c::secondary()).child(img_name))
                                    .when(!img_tag.is_empty(), |d| d.child(div().flex_shrink_0().text_color(c::ghost()).child(format!(":{img_tag}")))),
                            )
                            .when_some(self.dock.ct.cfg.as_ref().map(|c| c.get(&ct.name)).filter(|it| it.auto), |d, it| {
                                let n_a = name.clone();
                                let tip_txt = if is_en() { format!("Auto-update: {}", it.schedule.describe()) } else { format!("自动更新：{}", it.schedule.describe()) };
                                d.child(
                                    div()
                                        .id(("ct-auto-upd", i))
                                        .flex_shrink_0()
                                        .size(px(18.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(t::RADIUS_XS))
                                        .bg(c::accent_soft())
                                        .cursor_pointer()
                                        .child(icon(IconName::RefreshCw, 10.0, c::accent()))
                                        .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(tip_txt.clone())).into())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.ct_edit_open(n_a.clone(), super::ctedit::CtEditTab::Image, window, cx);
                                        })),
                                )
                            })
                            .when(self.dock.ct.checks.get(&ct.name).is_some_and(|r| matches!(r.info, super::ctpanel::CheckInfo::Update { .. })), |d| {
                                let n_u = name.clone();
                                d.child(
                                    div()
                                        .id(("ct-has-upd", i))
                                        .flex_shrink_0()
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded(px(t::RADIUS_XS))
                                        .bg(c::accent_soft())
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::accent())
                                        .cursor_pointer()
                                        .child(tr("可更新", "Update"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.ct_edit_open(n_u.clone(), super::ctedit::CtEditTab::Image, window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(div().w(px(78.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(st_color).child(st_text))
                    .child(div().w(px(54.0)).flex_shrink_0().flex().justify_end().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(if up { format!("{:.1}%", st.cpu) } else { "—".into() }))
                    .child(div().w(px(70.0)).flex_shrink_0().flex().justify_end().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(if up { docker::fmt_bytes(st.mem) } else { "—".into() }))
                    .child(div().w(px(136.0)).flex_shrink_0().flex().flex_row().gap(px(4.0)).overflow_hidden().children(ports).children((more > 0).then(|| small(format!("+{more}"), c::ghost()))))
                    .child(acts),
            );
        }
        if rows.is_empty() {
            return empty_state(IconName::Search, tr("没有匹配的容器", "No matching containers"), tr("换个关键字试试", "Try a different keyword")).into_any_element();
        }
        div().flex_shrink_0().pb(px(14.0)).flex().flex_col().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 镜像 ----

    fn is_image_archive(path: &std::path::Path) -> bool {
        if !path.is_file() {
            return false;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        [".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tar.zst", ".tzst", ".gz", ".xz", ".bz2", ".zst"]
            .iter()
            .any(|ext| name.ends_with(ext))
    }

    pub(crate) fn img_load_open(&mut self, initial: Option<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.img_modal.is_none() {
            let tag_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 myapp:v1.0.0（留空保持包内原标签）", "e.g. myapp:v1.0.0 (leave empty to keep archive tag)")));
            cx.observe(&tag_in, |_, _, cx| cx.notify()).detach();
            self.dock.img_modal = Some(ImgLoadModal {
                path: None,
                size: 0,
                probing: false,
                probe_seq: 0,
                detected_tags: Vec::new(),
                tag_in,
                err: None,
            });
        }
        if let Some(p) = initial {
            self.img_load_set_file(p, window, cx);
        } else {
            cx.notify();
        }
    }

    fn img_load_pick_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("选择 Docker 镜像包 (.tar / .tar.gz / .tgz)", "Select Docker image archive (.tar / .tar.gz / .tgz)").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            if let Some(p) = paths.into_iter().next() {
                let _ = this.update_in(cx, |this, window, cx| this.img_load_set_file(p, window, cx));
            }
        })
        .detach();
    }

    fn img_load_set_file(&mut self, path: std::path::PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !Self::is_image_archive(&path) {
            if let Some(m) = self.dock.img_modal.as_mut() {
                m.err = Some(tr("仅支持 Docker 镜像包（.tar / .tar.gz / .tgz / .tar.xz / .tar.bz2 / .tar.zst）", "Only Docker image archives are supported (.tar / .tar.gz / .tgz / .tar.xz / .tar.bz2 / .tar.zst)").into());
            }
            cx.notify();
            return;
        }
        let size = std::fs::metadata(&path).map(|x| x.len()).unwrap_or(0);
        let Some(m) = self.dock.img_modal.as_mut() else { return };
        m.probe_seq = m.probe_seq.wrapping_add(1);
        let seq = m.probe_seq;
        m.path = Some(path.clone());
        m.size = size;
        m.probing = true;
        m.detected_tags.clear();
        m.err = None;
        let tag_in = m.tag_in.clone();
        tag_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();

        let path_bg = path;
        cx.spawn_in(window, async move |this, cx| {
            let res = cx.background_executor().spawn(async move { docker::inspect_image_archive_tags(&path_bg) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(m) = this.dock.img_modal.as_mut() else { return };
                if m.probe_seq != seq {
                    return;
                }
                m.probing = false;
                match res {
                    Ok(tags) => {
                        if tags.len() == 1 {
                            let t = tags[0].clone();
                            m.tag_in.update(cx, |s, cx| s.set_value(&t, window, cx));
                        }
                        m.detected_tags = tags;
                    }
                    Err(e) => {
                        m.err = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn img_load_submit(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.img_modal = None;
            self.dock.notice = Some((tr("演示数据，未真正上传镜像包", "Demo data — archive not uploaded").into(), Instant::now()));
            cx.notify();
            return;
        }
        let Some(m) = self.dock.img_modal.as_ref() else { return };
        if m.probing {
            return;
        }
        let Some(path) = m.path.clone() else {
            if let Some(m) = self.dock.img_modal.as_mut() {
                m.err = Some(tr("请先选择或拖入镜像包文件", "Please select or drop an image archive first").into());
            }
            cx.notify();
            return;
        };
        let multi = m.detected_tags.len() > 1;
        let raw_tag = m.tag_in.read(cx).value().trim().to_string();
        let retag = if multi || raw_tag.is_empty() {
            None
        } else {
            if !docker::safe_name(&raw_tag) {
                if let Some(m) = self.dock.img_modal.as_mut() {
                    m.err = Some(tr("镜像标签只能包含字母、数字和 _ . : / @ - +", "Image tag may only contain letters, digits, and _ . : / @ - +").into());
                }
                cx.notify();
                return;
            }
            if m.detected_tags.first().map(String::as_str) == Some(raw_tag.as_str()) {
                None
            } else {
                Some(raw_tag)
            }
        };
        self.dock.img_modal = None;
        self.dock.img_up_queue.push((path, retag));
        if self.dock.img_up.is_none() {
            self.img_upload_next(cx);
        } else {
            let n = self.dock.img_up_queue.len();
            self.dock.notice = Some((if is_en() { format!("Added to import queue ({n} remaining)") } else { format!("已加入导入队列（还有 {n} 个待导入）") }.into(), Instant::now()));
            cx.notify();
        }
    }

    fn img_load_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let m = self.dock.img_modal.as_ref()?;
        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.dock.img_modal = None;
            cx.notify();
        };
        let head = crate::ui::form_head(tr("上传镜像包", "Upload Image Archive"), tr("导入本地 Docker / OCI 镜像归档到当前服务器", "Import a local Docker / OCI image archive to this server"), cx.listener(move |this, _, _, cx| close(this, cx)));

        let multi = m.detected_tags.len() > 1;
        let orig_tag = (m.detected_tags.len() == 1).then(|| m.detected_tags[0].clone());
        let cur_tag = m.tag_in.read(cx).value().trim().to_string();
        let renamed = orig_tag.as_deref().is_some_and(|o| !cur_tag.is_empty() && cur_tag != o);

        let content: Stateful<Div> = if let Some(path) = &m.path {
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("image.tar").to_string();
            let sz_txt = crate::tunnel::fmt_bytes(m.size);
            let status_pill: AnyElement = if m.probing {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::accent())
                    .child(crate::ui::dot_spinner(("im-probe-spin", 0), c::accent()))
                    .child(tr("识别标签中…", "Detecting tags…"))
                    .into_any_element()
            } else if !m.detected_tags.is_empty() {
                div()
                    .px(px(6.0))
                    .py(px(1.5))
                    .rounded_full()
                    .bg(c::online_soft())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::online())
                    .child(div().size(px(5.0)).rounded_full().bg(c::online()))
                    .child(if multi {
                        if is_en() { format!("{} images", m.detected_tags.len()) } else { format!("含 {} 个镜像", m.detected_tags.len()) }
                    } else {
                        tr("已识别标签", "Tag detected").into()
                    })
                    .into_any_element()
            } else {
                div()
                    .px(px(6.0))
                    .py(px(1.5))
                    .rounded_full()
                    .bg(c::idle_soft())
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::muted())
                    .child(tr("未含标签", "No tag"))
                    .into_any_element()
            };

            let top_row = div()
                .px(px(14.0))
                .py(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .size(px(36.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(t::RADIUS_MD))
                                .bg(c::accent_soft())
                                .child(icon(IconName::Package, 17.0, c::accent())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(SharedString::from(fname)))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(SharedString::from(sz_txt)))
                                        .child(status_pill),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("img-load-reselect")
                        .h(px(26.0))
                        .px(px(9.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .rounded(px(t::RADIUS_SM))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::secondary())
                        .hover(|s| s.bg(c::field_hover()).text_color(c::text()))
                        .child(icon(IconName::RefreshCw, 11.5, c::muted()))
                        .child(tr("更换", "Replace"))
                        .on_click(cx.listener(|this, _, window, cx| this.img_load_pick_file(window, cx))),
                );

            let bottom_section: Div = if multi {
                div()
                    .px(px(14.0))
                    .py(px(12.0))
                    .bg(c::sunken().opacity(0.6))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(tr("包内镜像（将按各自原标签导入）", "Images in archive (imported with original tags)")))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(6.0))
                            .children(m.detected_tags.iter().map(|t| {
                                div()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(c::field())
                                    .border_1()
                                    .border_color(c::border())
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::text())
                                    .child(SharedString::from(t.clone()))
                            })),
                    )
            } else {
                let right_meta: AnyElement = if renamed {
                    let orig_c = orig_tag.clone().unwrap_or_default();
                    let tag_ent = m.tag_in.clone();
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child(tr("导入后自动重打标签", "Will re-tag after import")))
                        .child(
                            div()
                                .id("img-load-reset-tag")
                                .cursor_pointer()
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .hover(|s| s.text_color(c::text()))
                                .child(tr("恢复原标签", "Reset tag"))
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    tag_ent.update(cx, |s, cx| s.set_value(&orig_c, window, cx));
                                })),
                        )
                        .into_any_element()
                } else if orig_tag.is_some() {
                    div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("可直接修改，导入后自动重打标签", "Edit to automatically re-tag after import")).into_any_element()
                } else {
                    div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("留空按原样导入", "Leave empty to import as-is")).into_any_element()
                };
                div()
                    .px(px(14.0))
                    .py(px(12.0))
                    .bg(c::sunken().opacity(0.6))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(tr("镜像标签", "Image Tag")))
                            .child(right_meta),
                    )
                    .child(crate::ui::text_field(&m.tag_in).icon(IconName::Tag).mono(true))
            };

            div()
                .id("img-load-drop")
                .rounded(px(t::RADIUS_XL))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .overflow_hidden()
                .drag_over::<ExternalPaths>(|s, _, _, _| s.border_color(c::accent()).bg(c::accent_soft().opacity(0.35)))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    if let Some(p) = paths.paths().first().cloned() {
                        this.img_load_set_file(p, window, cx);
                    }
                }))
                .flex()
                .flex_col()
                .child(top_row)
                .child(bottom_section)
        } else {
            div()
                .id("img-load-drop")
                .py(px(34.0))
                .px(px(20.0))
                .rounded(px(t::RADIUS_XL))
                .border_2()
                .border_dashed()
                .border_color(c::border_strong())
                .bg(c::field())
                .cursor_pointer()
                .hover(|s| s.bg(c::field_hover()).border_color(c::accent().opacity(0.6)))
                .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(c::accent_soft()).border_color(c::accent()))
                .on_click(cx.listener(|this, _, window, cx| this.img_load_pick_file(window, cx)))
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    if let Some(p) = paths.paths().first().cloned() {
                        this.img_load_set_file(p, window, cx);
                    }
                }))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .child(
                    div()
                        .size(px(44.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(t::RADIUS_LG))
                        .bg(c::accent_soft())
                        .child(icon(IconName::Upload, 20.0, c::accent())),
                )
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("拖入镜像包，或点击选择文件", "Drop image archive here, or click to browse")))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(5.0))
                        .children([".tar", ".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar.zst"].into_iter().map(|ext| {
                            div()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(t::RADIUS_XS))
                                .bg(c::sunken())
                                .border_1()
                                .border_color(c::line())
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child(ext)
                        })),
                )
        };

        let body = div().p(px(14.0)).flex().flex_col().child(content);
        let can_submit = m.path.is_some() && !m.probing;
        let cancel = crate::node_form::ctl_btn("img-load-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
        let go = crate::ui::pri_btn("img-load-go", tr("开始上传", "Upload"), can_submit, None).on_click(cx.listener(|this, _, _, cx| this.img_load_submit(cx)));
        let foot_left = match &m.err {
            Some(e) => Some((SharedString::from(e.clone()), c::danger())),
            None => Some((SharedString::from(tr("流式直达 docker load · 不留临时文件", "Streams directly to docker load · no temp files")), c::ghost())),
        };
        let foot = crate::ui::form_foot(foot_left, [cancel.into_any_element(), go.into_any_element()]);
        let esc = cx.listener(move |this: &mut Self, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                close(this, cx);
                cx.stop_propagation();
            }
        });
        Some(crate::ui::modal("img-load-modal", 480.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]))
    }

    fn img_upload_next(&mut self, cx: &mut Context<Self>) {
        if self.dock.img_up_queue.is_empty() {
            return;
        }
        let has_dock = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).is_some_and(|t| t.docker.is_some());
        if !has_dock {
            self.dock.img_up_queue.clear();
            self.dock.notice = Some((tr("当前未连接到服务器 Docker", "Not connected to server Docker").into(), Instant::now()));
            cx.notify();
            return;
        }
        let (path, retag) = self.dock.img_up_queue.remove(0);
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("image.tar").to_string();
        self.dock.img_up_seq = self.dock.img_up_seq.wrapping_add(1);
        let tag = format!("img:load:{}", self.dock.img_up_seq);
        if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            d.load_image(&tag, path, retag);
            self.dock.img_up = Some((fname, tag));
        }
        cx.notify();
    }

    fn img_sync(&mut self, cx: &mut Context<Self>) {
        let Some((fname, tag)) = self.dock.img_up.clone() else { return };
        let res = self
            .workspace
            .active
            .and_then(|a| self.workspace.tabs.get(a))
            .and_then(|t| t.docker.as_ref())
            .and_then(|d| d.db_take(&tag));
        if let Some(res) = res {
            self.dock.img_up = None;
            match res {
                Ok(loaded) => {
                    self.dock.notice = Some((if is_en() { format!("Imported image: {loaded}") } else { format!("已导入镜像：{loaded}") }.into(), Instant::now()));
                    if !self.dock.img_up_queue.is_empty() {
                        self.img_upload_next(cx);
                    }
                }
                Err(e) => {
                    self.dock.img_up_queue.clear();
                    self.dock.notice = Some((if is_en() { format!("Failed to import {fname}: {e}") } else { format!("导入 {fname} 失败：{e}") }.into(), Instant::now()));
                }
            }
        }
    }

    fn img_header() -> Div {
        div()
            .child(head(tr("镜像", "Image")).flex_1().min_w_0())
            .child(head("ID").w(px(110.0)))
            .child(head(tr("大小", "Size")).w(px(90.0)).flex().justify_end())
            .child(head(tr("创建", "Created")).w(px(110.0)))
            .child(head(tr("使用", "In Use")).w(px(90.0)))
            .child(div().w(px(64.0)))
    }

    fn images_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let snap = self.dock.snap.clone();
        let mut col = div().flex_shrink_0().pb(px(14.0)).flex().flex_col().gap(px(10.0));
        let hosts = self.reg_hosts();
        if self.dock.pull_open {
            if let Some(p) = self.dock.pull.clone() {
                col = col.child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .children((!hosts.is_empty()).then(|| {
                            let (t1, t2, t3) = (cx.entity(), cx.entity(), cx.entity());
                            let mut items = vec![crate::ui::MenuItem::new(tr("不选仓库", "No registry"))];
                            items.extend(hosts.iter().map(|h| crate::ui::MenuItem::new(h.clone())));
                            let selected = self.dock.pull_reg.as_ref().and_then(|r| hosts.iter().position(|h| h == r)).map_or(0, |i| i + 1);
                            let hs = hosts.clone();
                            div().w(px(220.0)).flex_shrink_0().child(crate::ui::select_sized(
                                crate::ui::SEARCH_H,
                                "pull-reg",
                                IconName::Package,
                                items,
                                selected,
                                self.dock.pull_reg_open,
                                move |_, cx| t1.update(cx, |h, cx| {
                                    h.dock.pull_reg_open = !h.dock.pull_reg_open;
                                    cx.notify();
                                }),
                                move |i, _, cx| t2.update(cx, |h, cx| {
                                    h.dock.pull_reg = i.checked_sub(1).and_then(|k| hs.get(k).cloned());
                                    h.dock.pull_reg_open = false;
                                    cx.notify();
                                }),
                                move |_, cx| t3.update(cx, |h, cx| {
                                    h.dock.pull_reg_open = false;
                                    cx.notify();
                                }),
                                None,
                            ))
                        }))
                        .child(crate::ui::text_field(&p).bar().flex_1().icon(IconName::Download).mono(true))
                        .child(button("do-pull", IconName::Download, tr("拉取", "Pull")).on_click(cx.listener(|this, _, window, cx| {
                            let Some(p) = this.dock.pull.clone() else { return };
                            let mut name = p.read(cx).value().trim().to_string();
                            if let Some(reg) = this.dock.pull_reg.clone().filter(|r| !name.is_empty() && !name.starts_with(&format!("{r}/"))) {
                                name = format!("{reg}/{name}");
                            }
                            if !docker::safe_name(&name) {
                                this.dock.notice = Some((tr("镜像名只能包含字母、数字和 _ . : / @ - +", "Image name may only contain letters, digits, and _ . : / @ - +").into(), Instant::now()));
                            } else {
                                p.update(cx, |s, cx| s.set_value("", window, cx));
                                this.dock.pull_open = false;
                                this.dock.notice = Some((if is_en() { format!("Pulling {name}…") } else { format!("正在拉取 {name}…") }.into(), Instant::now()));
                                this.dock_act(Action::Pull(name), cx);
                            }
                            cx.notify();
                        }))),
                );
            }
        }
        if let Some((fname, tag)) = self.dock.img_up.as_ref() {
            let prog = self
                .workspace
                .active
                .and_then(|a| self.workspace.tabs.get(a))
                .and_then(|t| t.docker.as_ref())
                .and_then(|d| d.fetch_progress(tag));
            let (done, total) = prog.unwrap_or((0, 0));
            let loading_stage = total > 0 && done >= total;
            let pct = if total > 0 { ((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32 } else { 0.0 };
            let queued = self.dock.img_up_queue.len();
            let title = if loading_stage {
                if is_en() { format!("Upload complete, loading image: {fname}…") } else { format!("上传完成，正在导入镜像：{fname}…") }
            } else {
                if is_en() { format!("Uploading image archive: {fname}") } else { format!("正在上传镜像包：{fname}") }
            };
            let right_txt = if loading_stage {
                tr("docker load 解压中…", "Running docker load…").to_string()
            } else if total > 0 {
                format!("{:.0}% · {} / {}", pct, crate::tunnel::fmt_bytes(done), crate::tunnel::fmt_bytes(total))
            } else {
                tr("准备上传…", "Preparing upload…").to_string()
            };
            col = col.child(
                div()
                    .flex_shrink_0()
                    .px(px(14.0))
                    .py(px(12.0))
                    .rounded(px(t::RADIUS_LG))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::accent().opacity(0.4))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(crate::ui::dot_spinner(("im-up-spin", 0), c::accent()))
                                    .child(div().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(SharedString::from(title)))
                                    .when(queued > 0, |d| d.child(small(if is_en() { format!("Queue +{queued}") } else { format!("队列 +{queued}") }, c::muted()))),
                            )
                            .child(div().flex_shrink_0().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).child(SharedString::from(right_txt))),
                    )
                    .child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded_full()
                            .bg(c::idle_soft())
                            .overflow_hidden()
                            .child(div().h_full().rounded_full().bg(if loading_stage { c::online() } else { c::accent() }).w(relative(if loading_stage { 1.0 } else { (pct / 100.0).max(0.02) }))),
                    ),
            );
        }
        if snap.images.is_empty() {
            return col.child(empty_state(IconName::Package, tr("还没有镜像", "No images yet"), tr("点右上角「拉取镜像」「上传镜像」，或直接拖入 .tar / .tar.gz 镜像包", "Click Pull or Upload Image in the top right, or drop a .tar / .tar.gz archive here"))).into_any_element();
        }
        let header = Self::img_header();
        let mut rows = Vec::new();
        for (i, im) in snap.images.iter().enumerate() {
            let users = snap.image_users(im);
            let name = if im.repo == "<none>" { "<none>".to_string() } else { format!("{}:{}", im.repo, im.tag) };
            let target = if im.repo == "<none>" || im.tag == "<none>" { im.id.clone() } else { name.clone() };
            let busy = self.op_busy(&target).is_some();
            let mut act = div().w(px(64.0)).flex().flex_row().items_center().justify_end().gap(px(4.0));
            if im.repo != "<none>" && im.tag != "<none>" {
                let run_img = name.clone();
                act = act.child(super::syspages::tip(
                    icon_btn_c(("im-run", i), IconName::Play, c::muted()).on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_create_open(Some(run_img.clone()), window, cx);
                    })),
                    tr("以此镜像创建容器", "Create container from this image"),
                ));
            }
            if users == 0 || busy {
                let (tg, nm) = (target.clone(), name.clone());
                act = act.child(self.row_more(
                    format!("im:{target}"),
                    "im-more",
                    i,
                    vec![crate::ui::MenuItem::new(tr("删除镜像", "Delete Image")).icon(IconName::Trash).danger()],
                    busy,
                    move |_, this, cx| {
                        this.ask(DockAsk { title: tr("删除镜像", "Delete Image"), tile: IconName::Image, name: nm.clone(), detail: tr("Docker 镜像", "Docker image"), body: tr("只删除本地副本,需要时可以重新拉取", "Deletes only the local copy. You can pull it again anytime."), label: tr("删除镜像", "Delete Image"), action: Action::RemoveImage(tg.clone()), list: Vec::new() }, cx);
                    },
                    cx,
                ));
            }
            let (img_name, img_tag) = if im.repo == "<none>" { ("<none>".to_string(), String::new()) } else { short_image(&name) };
            rows.push(
                row(("im", i))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .overflow_hidden()
                            .text_size(px(t::TYPE_BODY))
                            .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).text_color(if im.repo == "<none>" { c::ghost() } else { c::text() }).child(img_name))
                            .when(!img_tag.is_empty() && img_tag != "<none>", |d| d.child(div().flex_shrink_0().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(format!(":{img_tag}")))),
                    )
                    .child(div().w(px(110.0)).text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(im.id.clone()))
                    .child(div().w(px(90.0)).flex().justify_end().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(im.size.clone()))
                    .child(div().w(px(110.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(im.created.clone()))
                    .child(div().w(px(90.0)).text_size(px(t::TYPE_CONTROL)).text_color(if users > 0 { c::muted() } else { c::ghost() }).child(if users > 0 {
                        if is_en() {
                            if users == 1 { "1 container".into() } else { format!("{users} containers") }
                        } else {
                            format!("{users} 个容器")
                        }
                    } else {
                        tr("未使用", "Unused").to_string()
                    }))
                    .child(act),
            );
        }
        col.child(table_flow(header, rows, true))
            .child(
                div()
                    .flex_shrink_0()
                    .pt(px(2.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child(icon(IconName::Upload, 12.0, c::ghost()))
                    .child(tr("支持直接拖拽 .tar / .tar.gz / .tgz / .tar.xz / .tar.bz2 / .tar.zst 镜像包到本页导入", "Drop .tar / .tar.gz / .tgz / .tar.xz / .tar.bz2 / .tar.zst image archives onto this page to import")),
            )
            .into_any_element()
    }

    // ---- 存储卷 ----

    fn vol_header() -> Div {
        div().child(head(tr("名称", "Name")).flex_1().min_w_0()).child(head(tr("驱动", "Driver")).w(px(80.0))).child(head(tr("大小", "Size")).w(px(90.0)).flex().justify_end()).child(head(tr("挂载到", "Mounted By")).w(px(260.0))).child(div().w(px(ACTS_W_ONE)))
    }

    fn volumes_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let snap = self.dock.snap.clone();
        if snap.volumes.is_empty() {
            return empty_state(IconName::HardDrive, tr("没有存储卷", "No volumes"), tr("这台服务器上没有 Docker 命名卷", "No named Docker volumes found on this server")).into_any_element();
        }
        let header = Self::vol_header();
        let mut rows = Vec::new();
        for (i, v) in snap.volumes.iter().enumerate() {
            let users = snap.volume_users(v);
            let busy = self.op_busy(&v.name).is_some();
            let mut act = div().w(px(ACTS_W_ONE)).flex().justify_end();
            if users.is_empty() || busy {
                let n = v.name.clone();
                act = act.child(self.row_more(
                    format!("vl:{}", v.name),
                    "vl-more",
                    i,
                    vec![crate::ui::MenuItem::new(tr("删除存储卷", "Delete Volume")).icon(IconName::Trash).danger()],
                    busy,
                    move |_, this, cx| {
                        this.ask(DockAsk { title: tr("删除存储卷", "Delete Volume"), tile: IconName::HardDrive, name: n.clone(), detail: tr("Docker 存储卷", "Docker volume"), body: tr("卷里的数据会永久丢失", "All data in this volume will be permanently lost."), label: tr("删除存储卷", "Delete Volume"), action: Action::RemoveVolume(n.clone()), list: Vec::new() }, cx);
                    },
                    cx,
                ));
            }
            let mounted: Vec<crate::ui::Tag> = users.iter().take(3).map(|c| tag(c.name.clone())).collect();
            rows.push(
                row(("vl", i))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(v.name.clone()))
                    .child(div().w(px(80.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(v.driver.clone()))
                    .child(div().w(px(90.0)).flex().justify_end().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(v.size.clone().unwrap_or_else(|| "…".into())))
                    .child(
                        div()
                            .w(px(260.0))
                            .flex()
                            .flex_row()
                            .gap(px(4.0))
                            .overflow_hidden()
                            .children(mounted)
                            .children((users.len() > 3).then(|| small(format!("+{}", users.len() - 3), c::ghost())))
                            .children(users.is_empty().then(|| small(tr("未使用", "Unused"), c::ghost()))),
                    )
                    .child(act),
            );
        }
        div().flex_shrink_0().pb(px(14.0)).flex().flex_col().child(table_flow(header, rows, true)).into_any_element()
    }

    // ---- 概览 ----
}

/// 各种 Docker 问题的图标、标题和说明(容器页和数据库页共用)
pub(super) fn problem_text(p: &Problem) -> (IconName, &'static str, String) {
    match p {
        Problem::NoDocker => (IconName::Container, tr("这台服务器没有安装 Docker", "Docker is not installed on this server"), String::new()),
        Problem::DaemonDown(m) => (IconName::CircleAlert, tr("Docker 没有在运行", "Docker daemon is not running"), m.clone()),
        Problem::NoPermission(m) => (IconName::Lock, tr("没有权限运行 docker", "No permission to run docker"), m.clone()),
        Problem::Other(m) => (IconName::TriangleAlert, tr("读取 Docker 失败", "Failed to read Docker state"), m.clone()),
    }
}

pub(super) fn loading(msg: &'static str) -> Div {
    crate::ui::loading(msg)
}

#[cfg(test)]
mod image_tests {
    use super::short_image;

    #[test]
    fn short_image_drops_registry() {
        assert_eq!(short_image("stash.chenz.cc:5080/velum/velum:latest"), ("velum/velum".into(), "latest".into()));
        assert_eq!(short_image("postgres:18.7-alpine"), ("postgres".into(), "18.7-alpine".into()));
        assert_eq!(short_image("localhost:5000/app"), ("app".into(), "".into()));
        assert_eq!(short_image("docker.io/library/nginx:alpine"), ("nginx".into(), "alpine".into()));
        assert_eq!(short_image("1panel/openresty:1.31.1.1"), ("1panel/openresty".into(), "1.31.1.1".into()));
        assert_eq!(short_image("redis@sha256:abc"), ("redis".into(), "".into()));
    }
}

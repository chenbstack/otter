//! 容器日志:从容器列表右侧滑出的抽屉,不占标签页。文件管理用的是和 SFTP 同一套文件界面(见 `files.rs`)。
//!
//! 日志来自 `docker logs`(抽屉开着时每 2 秒刷新),数据由后台 SSH 任务读取(`crate::docker` 的 `Cmd::Ct`),这里只负责界面。

use std::time::{Duration, Instant};

use gpui_kit::component::scroll::{Scrollbar, ScrollbarAxis};
use gpui_kit::component::input::InputState;

use super::super::*;
use super::dockerpages::{icon_btn, loading, small};
use super::syspages::tip;
use crate::ctfiles::{self, CtKind, Level, LogLine};
use crate::files::Target;

/// 日志刷新间隔
fn log_every() -> Duration {
    Duration::from_secs(crate::prefs::ctlog_secs())
}

#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) enum CtTab {
    #[default]
    Logs,
    Files,
    Term,
}

#[derive(Default)]
pub(crate) struct CtUi {
    tab: CtTab,
    /// 打开的容器:名字、是否在运行
    open: Option<(String, bool)>,
    lines: Option<Result<Vec<LogLine>, String>>,
    /// 不再跟随最新日志
    paused: bool,
    search: Option<Entity<InputState>>,
    log_view: Option<crate::logview::LogView>,
    /// 上一次显示日志时的搜索词(变了要重设文本)
    log_q: String,
    log_asked: Option<Instant>,
    log_inflight: bool,
    demo_opened: bool,
    /// 终端页的会话:(容器名, 会话)。关抽屉、换容器、离开 Docker 页即丢弃(断开连接)
    term: Option<(String, crate::terminal::TermSession)>,
}

impl Home {
    /// 抽屉里终端会话的视图(没开则为空)
    pub(crate) fn ct_term_view(&self) -> Option<Entity<gpui_xterm::TerminalView>> {
        self.dock.ct.term.as_ref().map(|(_, t)| t.view.clone())
    }

    fn ct_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref())
    }

    pub(crate) fn ct_open(&mut self, name: String, running: bool, tab: CtTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.ct.open.as_ref().is_none_or(|(n, _)| *n != name) {
            let ct = &mut self.dock.ct;
            ct.lines = None;
            ct.paused = false;
            ct.log_asked = None;
            ct.log_inflight = false;
            ct.term = None;
        }
        self.dock.ct.open = Some((name.clone(), running));
        self.dock.ct.tab = tab;
        if tab == CtTab::Files {
            self.open_files(Target::Container { stack: String::new(), svc: name.clone() }, window, cx);
        }
        if tab == CtTab::Term {
            self.ct_start_term(&name, running, window, cx);
        }
        if self.dock.ct.search.is_none() {
            let s = cx.new(|cx| InputState::new(window, cx).placeholder("搜索日志"));
            cx.observe(&s, |_, _, cx| cx.notify()).detach();
            self.dock.ct.search = Some(s);
        }
        cx.notify();
    }

    /// 终端页:没有会话、或上一个会话已经结束时,新开一条 `docker exec -it`。容器没运行、Docker 还没就绪就不开
    fn ct_start_term(&mut self, name: &str, running: bool, window: &mut Window, cx: &mut Context<Self>) {
        let alive = self.dock.ct.term.as_ref().is_some_and(|(n, t)| n == name && !matches!(t.handle.status(), crate::terminal::ssh::Status::Closed(_)));
        if alive {
            return;
        }
        self.dock.ct.term = None;
        if !running {
            return;
        }
        let Some(node) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.node()) else { return };
        let base = self.conn_for(node);
        let Some(conn) = self.ct_docker().and_then(|d| d.exec_conn(base, name)) else { return };
        let session = self.start_session(conn, window, cx);
        self.dock.ct.term = Some((name.to_string(), session));
    }

    /// 堆栈卡片上的服务对应哪个真实容器:(容器名, 是否在运行, 是否面板管理的只读容器)
    pub(crate) fn ct_lookup(&self, stack: &str, svc: &str) -> Option<(String, bool, bool)> {
        let cs = &self.dock.snap.containers;
        cs.iter().find(|c| c.project.as_deref() == Some(stack) && c.service.as_deref() == Some(svc)).or_else(|| cs.iter().find(|c| c.name == svc)).map(|c| (c.name.clone(), c.running(), c.panel.is_some()))
    }

    /// 容器上正在进行的操作动词(启动/停止/重启/删除),卡片按钮据此显示加载动画
    pub(crate) fn ct_busy(&self, stack: &str, svc: &str) -> Option<&'static str> {
        let (n, _, _) = self.ct_lookup(stack, svc)?;
        self.ct_busy_name(&n)
    }

    /// 目标上正在进行的操作动词:刚点下的(界面记的)优先,否则看后台
    pub(crate) fn op_busy(&self, target: &str) -> Option<String> {
        if let Some(p) = self.dock.pending.iter().find(|p| p.0 == target) {
            return Some(p.1.clone());
        }
        self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref())?.busy_label(target)
    }

    /// 是否有任何目标在执行这个动词(拉取、清理镜像……):刚点下的优先,否则看后台
    pub(crate) fn verb_busy(&self, verb: &str) -> bool {
        self.dock.pending.iter().any(|p| p.1 == verb) || self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).is_some_and(|d| d.any_busy_verb(verb))
    }

    /// 同上,按容器名查(容器列表用),只认启动/停止/重启/删除
    pub(crate) fn ct_busy_name(&self, n: &str) -> Option<&'static str> {
        let v = self.op_busy(n)?;
        ["启动", "停止", "重启", "删除"].into_iter().find(|x| *x == v)
    }

    /// 堆栈卡片上的「文件」「终端」:找到对应的容器,在抽屉的对应页打开
    pub(crate) fn ct_open_stack(&mut self, stack: &str, svc: &str, target: &Target, tab: CtTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.ct_lookup(stack, svc) {
            Some((n, up, _)) => self.ct_open(n, up, tab, window, cx),
            None if tab == CtTab::Files => self.open_files(target.clone(), window, cx),
            None => {}
        }
    }

    fn ct_close(&mut self, cx: &mut Context<Self>) {
        self.dock.ct.open = None;
        self.dock.ct.term = None;
        self.files.open = false;
        cx.notify();
    }

    /// 每次渲染前调用:收后台读到的日志,按需要发起读取
    pub(crate) fn ct_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 调试:截图时直接打开抽屉
        if self.demo && self.dock.ct.open.is_none() && !self.dock.ct.demo_opened && std::env::var_os("OTTER_CT").is_some() {
            self.dock.ct.demo_opened = true;
            if let Some(ct) = self.dock.snap.containers.first().cloned() {
                let tab = if std::env::var("OTTER_CT").is_ok_and(|v| v == "files") { CtTab::Files } else { CtTab::Logs };
                self.ct_open(ct.name.clone(), ct.running(), tab, window, cx);
            }
        }
        let Some((name, _)) = self.dock.ct.open.clone() else { return };
        if !self.page.is_docker() {
            self.dock.ct.term = None;
            return;
        }
        let up = self.dock.snap.containers.iter().find(|c| c.name == name).map(|c| c.running());
        if let (Some(up), Some(o)) = (up, self.dock.ct.open.as_mut()) {
            o.1 = up;
        }
        if self.dock.ct.tab != CtTab::Logs {
            return;
        }
        if self.demo {
            if self.dock.ct.lines.is_none() {
                self.dock.ct.lines = Some(Ok(ctfiles::parse_logs(&demo_logs())));
            }
            self.ct_sync_text(window, cx);
            return;
        }
        let got = self.ct_docker().and_then(|d| d.ct_take(CtKind::Logs));
        if let Some((tag, res)) = got {
            self.dock.ct.log_inflight = false;
            if tag == name {
                self.dock.ct.lines = Some(res.map(|t| ctfiles::parse_logs(&t)));
            }
        }
        if !self.dock.ct.log_inflight && self.dock.ct.log_asked.is_none_or(|t| t.elapsed() >= log_every()) {
            self.dock.ct.log_asked = Some(Instant::now());
            self.dock.ct.log_inflight = true;
            let args = ["logs", "--tail", "500", "-t", &name].into_iter().map(String::from).collect();
            if let Some(d) = self.ct_docker() {
                d.ct_load(CtKind::Logs, &name, args, true);
            }
        }
        self.ct_sync_text(window, cx);
    }

    /// 把(按搜索词过滤后的)日志放进只读文本区,这样才能用鼠标选中复制。
    /// 暂停时文本冻结,正在选的内容不会被刷新冲掉;搜索词变了、还没显示过时照常更新
    fn ct_sync_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.ct.log_view.is_none() {
            self.dock.ct.log_view = Some(crate::logview::LogView::new(window, cx));
        }
        let q = self.dock.ct.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default();
        let typing = self.dock.ct.search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window));
        let ct = &mut self.dock.ct;
        let Some(Ok(lines)) = &ct.lines else { return };
        if ct.paused && q == ct.log_q && ct.log_view.as_ref().is_some_and(|v| !v.is_empty()) {
            return;
        }
        let text = lines.iter().filter(|l| q.is_empty() || l.msg.to_lowercase().contains(&q)).map(|l| l.msg.as_str()).collect::<Vec<_>>().join("\n");
        ct.log_q = q;
        let follow = !ct.paused && !typing;
        if let Some(v) = ct.log_view.as_mut() {
            v.set(&text, follow, window, cx);
        }
    }

    /// 日志抽屉在前台、过了刷新间隔:需要重绘来触发下一次读取
    pub(crate) fn ct_due(&self) -> bool {
        self.dock.ct.open.is_some() && self.dock.ct.tab == CtTab::Logs && !self.demo && !self.dock.ct.log_inflight && self.dock.ct.log_asked.is_some_and(|t| t.elapsed() >= log_every())
    }

    /// 抽屉本体(只在容器、堆栈这些 Docker 页上显示),遮罩铺满整个窗口(含标题栏),点遮罩关闭
    pub(crate) fn ct_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (name, _) = self.dock.ct.open.clone()?;
        if !self.page.is_docker() {
            return None;
        }
        let tab = self.dock.ct.tab;
        let w = (f32::from(window.viewport_size().width) * 0.62).clamp(520.0, 820.0);
        // 抽屉头一行:容器名(下面一行小字 状态 · 镜像)+ 下划线页签(线贴着头部底边)+ 关闭
        let ct = self.dock.snap.containers.iter().find(|x| x.name == name);
        let (state, state_color) = match ct.map(|x| x.state.as_str()) {
            Some("running") => ("运行中", c::muted()),
            Some("exited") | Some("created") => ("已停止", c::muted()),
            Some("paused") => ("已暂停", c::warn()),
            Some("restarting") => ("重启中", c::warn()),
            Some("dead") => ("异常", c::danger()),
            _ => ("", c::muted()),
        };
        let image = ct.map(|x| x.image.clone()).unwrap_or_default();
        let title = div()
            .flex_shrink(1.0)
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(icon(IconName::Container, 16.0, c::secondary()))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(name.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(t::TYPE_CAPTION))
                            .when(!state.is_empty(), |d| d.child(div().flex_shrink_0().text_color(state_color).child(state)))
                            .when(!state.is_empty() && !image.is_empty(), |d| d.child(div().text_color(c::ghost()).child("·")))
                            .child(div().min_w_0().truncate().font_family(MONO).text_color(c::ghost()).child(image)),
                    ),
            );
        let tabs = div()
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .gap(px(20.0))
            .child(crate::ui::page_tab(("ct-tab", 0usize), "日志", None, tab == CtTab::Logs).on_click(cx.listener(|this, _, _, cx| {
                this.dock.ct.tab = CtTab::Logs;
                cx.notify();
            })))
            .child(crate::ui::page_tab(("ct-tab", 1usize), "文件", None, tab == CtTab::Files).on_click(cx.listener(|this, _, window, cx| {
                if let Some((n, up)) = this.dock.ct.open.clone() {
                    this.ct_open(n, up, CtTab::Files, window, cx);
                }
            })))
            .child(crate::ui::page_tab(("ct-tab", 2usize), "终端", None, tab == CtTab::Term).on_click(cx.listener(|this, _, window, cx| {
                if let Some((n, up)) = this.dock.ct.open.clone() {
                    this.ct_open(n, up, CtTab::Term, window, cx);
                }
            })));
        let header = div()
            .h(px(48.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(28.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(c::border())
            .child(title)
            .child(tabs)
            .child(div().flex_1())
            .child(tip(icon_btn(("ct-close", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.ct_close(cx))), "关闭"));
        let body = match tab {
            CtTab::Logs => self.ct_logs(cx),
            CtTab::Files => self.files_embedded(window, cx, w),
            CtTab::Term => self.ct_term(cx),
        };
        Some(crate::ui::drawer("ct-drawer", w, true, cx.listener(|this, _, _, cx| this.ct_close(cx)), [header.into_any_element(), body]).into_any_element())
    }

    fn ct_term(&self, cx: &mut Context<Self>) -> AnyElement {
        use crate::terminal::ssh::Status;
        let running = self.dock.ct.open.as_ref().is_some_and(|o| o.1);
        if !running {
            return ct_note_view(IconName::SquareTerminal, "容器没有运行", "先启动容器,再打开终端");
        }
        let Some((_, t)) = self.dock.ct.term.as_ref() else {
            return ct_note_view(IconName::SquareTerminal, "暂时不能打开终端", "Docker 还没有就绪,稍后再点「终端」重试");
        };
        let status = t.handle.status();
        if !t.handle.ever_connected() && status != Status::Waiting {
            return match status {
                Status::Closed(Some(e)) => ct_note_view(IconName::SquareTerminal, "终端连接失败", e),
                Status::Closed(None) => ct_note_view(IconName::SquareTerminal, "终端已关闭", "点上方的「终端」重新打开"),
                _ => ct_note_view(IconName::SquareTerminal, "正在连接…", "新开一条 SSH 连接并进入容器"),
            };
        }
        div().flex_1().min_h_0().flex().flex_col().child(self.term_canvas(t, false, cx)).into_any_element()
    }

    fn ct_logs(&self, cx: &mut Context<Self>) -> AnyElement {
        let ct = &self.dock.ct;
        let q = ct.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default();
        let follow = !ct.paused;
        // 行数:只读最近 500 行;搜索时显示 匹配 / 总数
        let count = match &ct.lines {
            Some(Ok(l)) if !q.is_empty() => format!("{} / {} 行", l.iter().filter(|x| x.msg.to_lowercase().contains(&q)).count(), l.len()),
            Some(Ok(l)) if l.len() >= 500 => "最近 500 行".to_string(),
            Some(Ok(l)) => format!("{} 行", l.len()),
            _ => String::new(),
        };
        let toolbar = div()
            .h(px(48.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(20.0))
            .children(ct.search.clone().map(|s| crate::ui::text_field(&s).bar().flex_1().icon(IconName::Search)))
            .child(small(count, c::ghost()))
            .child(tip(
                icon_btn(("ct-follow", 0), IconName::ChevronsDown, if follow { c::accent() } else { c::muted() }).when(follow, |d| d.bg(c::accent_soft())).on_click(cx.listener(|this, _, _, cx| {
                    this.dock.ct.paused = !this.dock.ct.paused;
                    cx.notify();
                })),
                if follow { "正在跟随最新,点一下暂停" } else { "跟随最新" },
            ))
            .child(tip(
                icon_btn(("ct-log-refresh", 0), IconName::RefreshCw, c::muted()).on_click(cx.listener(|this, _, _, cx| {
                    this.dock.ct.log_asked = None;
                    this.dock.ct.paused = false;
                    cx.notify();
                })),
                "刷新",
            ));
        let content: AnyElement = match &ct.lines {
            None => loading("正在读取日志…").into_any_element(),
            Some(Err(e)) => ct_note_view(IconName::TriangleAlert, "读不到日志", e.clone()),
            Some(Ok(lines)) => {
                let shown: Vec<&LogLine> = lines.iter().filter(|l| q.is_empty() || l.msg.to_lowercase().contains(&q)).collect();
                if shown.is_empty() {
                    ct_note_view(IconName::ScrollText, if lines.is_empty() { "还没有日志" } else { "没有匹配的日志" }, if lines.is_empty() { "容器没有输出任何内容" } else { "换个关键字试试" })
                } else {
                    // 日志区是一块下沉的「控制台」,和上面的工具栏分开;里面是只读文本区(可选中复制),
                    // 点一下或滚动就暂停跟随,免得刷新冲掉选区
                    div()
                        .id("ct-log-box")
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .bg(c::sunken().opacity(0.5))
                        .border_t_1()
                        .border_color(c::border())
                        .px(px(12.0))
                        .py(px(6.0))
                        .font_family(MONO)
                        .text_size(px(t::TYPE_CAPTION))
                        .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                            this.dock.ct.paused = true;
                            cx.notify();
                        }))
                        .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                            this.dock.ct.paused = true;
                            cx.notify();
                        }))
                        .children(ct.log_view.as_ref().map(|v| v.view()))
                        .into_any_element()
                }
            }
        };
        div().flex_1().min_h_0().flex().flex_col().child(toolbar).child(content).into_any_element()
    }
}

/// 抽屉里居中的说明(没有内容、出错、容器没运行)
fn ct_note_view(ic: IconName, title: impl Into<SharedString>, text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .px(px(32.0))
        .child(icon(ic, 26.0, c::ghost()))
        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(title.into()))
        .child(div().max_w(px(380.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(text.into()))
        .into_any_element()
}

// ---- 演示数据 ----

/// 演示日志:几百行,有访问记录、警告和错误,用来看滚动和行数
fn demo_logs() -> String {
    let paths = ["/", "/api/health", "/static/app.js", "/favicon.ico", "/api/users?page=2", "/login", "/metrics"];
    let mut out = String::new();
    let mut sec = 9 * 3600 + 12 * 60;
    for i in 0..420u32 {
        sec += 1 + (i * 7 % 5);
        let (h, m, s) = (sec / 3600 % 24, sec / 60 % 60, sec % 60);
        let ts = format!("2026-11-24T{h:02}:{m:02}:{s:02}.{:03}Z", i * 37 % 1000);
        let path = paths[(i as usize * 3) % paths.len()];
        let line = match i % 23 {
            7 => format!("2026/11/24 {h:02}:{m:02}:{s:02} [warn] 29#29: *{i} upstream server temporarily disabled while connecting to upstream"),
            15 => format!("2026/11/24 {h:02}:{m:02}:{s:02} [error] 29#29: *{i} connect() failed (111: Connection refused) while connecting to upstream, request: \"GET {path} HTTP/1.1\""),
            _ => {
                let code = if i % 23 == 16 { 502 } else if path == "/favicon.ico" { 404 } else { 200 };
                format!("172.18.0.1 - - [24/Nov/2026:{h:02}:{m:02}:{s:02} +0000] \"GET {path} HTTP/1.1\" {code} {} \"-\" \"curl/8.4.0\"", 100 + i * 13 % 900)
            }
        };
        out.push_str(&format!("{ts} {line}\n"));
    }
    out
}


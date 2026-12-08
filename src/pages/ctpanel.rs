//! 容器日志:从容器列表右侧滑出的抽屉,不占标签页。文件管理用的是和 SFTP 同一套文件界面(见 `files.rs`)。
//!
//! 日志来自 `docker logs`(抽屉开着时每 2 秒刷新),数据由后台 SSH 任务读取(`crate::docker` 的 `Cmd::Ct`),这里只负责界面。


use std::collections::HashMap;
use std::time::Instant;

use super::super::*;
use super::logpane::{drawer_close, drawer_head, drawer_note as ct_note_view, drawer_width, LogPane};
use crate::crontasks::{self, UpdateCfg, UpdateItem};
use crate::ctfiles::{self, CtKind};
use crate::files::Target;
use crate::sysops::quote;

#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) enum CtTab {
    #[default]
    Logs,
    Files,
    Term,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckInfo {
    Update { local: String, remote: String },
    Latest(String),
    Skip(String),
    Fail(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckRecord {
    pub(crate) info: CheckInfo,
    pub(crate) container_id: String,
    pub(crate) image: String,
}

#[derive(Default)]
pub(crate) struct CtUi {
    tab: CtTab,
    /// 打开的容器:名字、是否在运行
    open: Option<(String, bool)>,
    logs: LogPane,
    demo_opened: bool,
    /// 终端页的会话:(容器名, 会话)。关抽屉、换容器、离开 Docker 页即丢弃(断开连接)
    term: Option<(String, crate::terminal::TermSession)>,
    /// 远端更新检测结果缓存(按容器名逐条存储,持久化于服务器 check-cache.json)
    pub(crate) checks: HashMap<String, CheckRecord>,
    /// 正在检测更新("all" 或单个容器名)
    pub(crate) checking: Option<String>,
    /// 静默自动重查(容器 ID/镜像变化触发,不弹通知打扰)
    checking_quiet: bool,
    /// 服务器 `/opt/otter/docker/update.json` 缓存
    pub(crate) cfg: Option<UpdateCfg>,
    cfg_loaded: bool,
    cfg_loading: bool,
    pub(crate) cfg_saving: bool,
    /// `/etc/cron.d/otter-docker-update` 里的 cron 计划表达式
    pub(crate) cron_sched: Option<String>,
    /// 容器页「检查更新 | ⌄」拆分按钮的下拉菜单展开态
    pub(crate) check_menu: bool,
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
        let changed = self.dock.ct.open.as_ref().is_none_or(|(n, _)| *n != name);
        if changed {
            let ct = &mut self.dock.ct;
            ct.logs.reset();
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
        cx.notify();
    }

    pub(crate) fn ct_reset_node(&mut self) {
        self.dock.ct.checks.clear();
        self.dock.ct.checking = None;
        self.dock.ct.checking_quiet = false;
        self.dock.ct.cfg = None;
        self.dock.ct.cfg_loaded = false;
        self.dock.ct.cfg_loading = false;
        self.dock.ct.cfg_saving = false;
        self.dock.ct.cron_sched = None;
        self.dock.ct.check_menu = false;
        self.dock.edit = super::ctedit::CtEditUi::default();
    }

    /// 批量检查当前节点所有容器的远端镜像更新(不拉取镜像层,结果持久化到服务器 check-cache.json)
    pub(crate) fn ct_check_all(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据,不会真的检查远端镜像".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.ct.checking.is_some() {
            return;
        }
        let Some(d) = self.ct_docker() else { return };
        let cmd = format!(
            "if [ -x {h} ]; then {h} container check --all --cache {cache}; else echo 'ERR 未安装 otter-helper,请重新进入容器页自动推送' >&2; exit 1; fi",
            h = crate::srvdata::HELPER,
            cache = crate::srvdata::DOCKER_CHECK_CACHE
        );
        d.root_run("ct:upd:check", cmd, 90);
        self.dock.ct.checking = Some("all".into());
        self.dock.ct.checking_quiet = false;
        cx.notify();
    }

    /// 检查单个容器的远端镜像更新(只更新该容器在服务器缓存里的那一条)
    pub(crate) fn ct_check_one(&mut self, name: &str, cx: &mut Context<Self>) {
        self.ct_check_one_inner(name, false, cx);
    }

    fn ct_check_one_inner(&mut self, name: &str, quiet: bool, cx: &mut Context<Self>) {
        if self.demo {
            if !quiet {
                self.dock.notice = Some(("演示数据,不会真的检查远端镜像".into(), Instant::now()));
                cx.notify();
            }
            return;
        }
        if self.dock.ct.checking.is_some() || !crate::docker::safe_name(name) {
            return;
        }
        let Some(d) = self.ct_docker() else { return };
        let cmd = format!(
            "if [ -x {h} ]; then {h} container check {n} --cache {cache}; else echo 'ERR 未安装 otter-helper' >&2; exit 1; fi",
            h = crate::srvdata::HELPER,
            n = quote(name),
            cache = crate::srvdata::DOCKER_CHECK_CACHE
        );
        d.root_run("ct:upd:check", cmd, 45);
        self.dock.ct.checking = Some(name.to_string());
        self.dock.ct.checking_quiet = quiet;
        cx.notify();
    }

    pub(crate) fn ct_load_upd_cfg(&mut self) {
        if self.demo || self.dock.ct.cfg_loading {
            return;
        }
        let Some(d) = self.ct_docker() else { return };
        let script = format!(
            "printf '@@CFG\\n'; cat {cfg} 2>/dev/null || true; printf '\\n@@CRON\\n'; cat {cron} 2>/dev/null || true; printf '\\n@@CACHE\\n'; cat {cache} 2>/dev/null || true",
            cfg = crate::srvdata::DOCKER_UPDATE_JSON,
            cron = crontasks::UPDATE_CROND,
            cache = crate::srvdata::DOCKER_CHECK_CACHE
        );
        d.root_run("ct:upd:cfg", script, 20);
        self.dock.ct.cfg_loading = true;
    }

    pub(crate) fn ct_save_upd_item(&mut self, name: &str, item: UpdateItem, cx: &mut Context<Self>) {
        let mut cfg = self.dock.ct.cfg.clone().unwrap_or_default();
        cfg.set(name, item);
        self.ct_save_upd_cfg(cfg, cx);
    }

    pub(crate) fn ct_toggle_auto_check(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.dock.ct.cfg.clone().unwrap_or_default();
        cfg.auto_check = !cfg.auto_check;
        self.ct_save_upd_cfg(cfg, cx);
    }

    pub(crate) fn ct_open_update_cron(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sched = self.dock.ct.cron_sched.as_deref().unwrap_or(crontasks::UPDATE_DEFAULT_SCHED).to_string();
        self.dock.ct.check_menu = false;
        self.cron_open_file(crontasks::UPDATE_CROND, &sched, &format!("{} {}", crontasks::UPDATE_SH, crontasks::UPDATE_MARK), window, cx);
    }

    fn ct_save_upd_cfg(&mut self, cfg: UpdateCfg, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据,不会写入服务器".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.ct.cfg_saving {
            return;
        }
        let script = match crontasks::save_update_cfg_script(&cfg) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                cx.notify();
                return;
            }
        };
        let Some(d) = self.ct_docker() else { return };
        d.root_run("ct:upd:save", script, 25);
        self.dock.ct.cfg = Some(cfg);
        self.dock.ct.cfg_saving = true;
        cx.notify();
    }

    /// 每次渲染前泵取容器更新检测、配置读写的后台结果
    pub(crate) fn ct_upd_pump(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        // 进入容器页时自动加载一次服务器持久化缓存与自动更新配置(毫秒级,不连外网)
        if self.page == Page::Containers && !self.dock.ct.cfg_loaded && !self.dock.ct.cfg_loading && self.ct_docker().is_some_and(|d| d.status() == crate::sftp::Status::Ready) {
            self.ct_load_upd_cfg();
        }
        let (check_res, cfg_res, save_res) = {
            let Some(d) = self.ct_docker() else { return };
            (d.db_take("ct:upd:check"), d.db_take("ct:upd:cfg"), d.db_take("ct:upd:save"))
        };
        if let Some(res) = check_res {
            let who = self.dock.ct.checking.take().unwrap_or_default();
            let quiet = std::mem::take(&mut self.dock.ct.checking_quiet);
            match res {
                Ok(out) => {
                    let parsed = parse_check_output(&out, &self.dock.snap.containers);
                    if who == "all" {
                        self.dock.ct.checks = parsed;
                        if !quiet {
                            let n_upd = self.dock.ct.checks.values().filter(|v| matches!(v.info, CheckInfo::Update { .. })).count();
                            let n_fail = self.dock.ct.checks.values().filter(|v| matches!(v.info, CheckInfo::Fail(_))).count();
                            let msg = match (n_upd, n_fail) {
                                (u, 0) if u > 0 => format!("发现 {u} 个容器有新版本"),
                                (0, 0) => "所有可检查的容器均已是最新".into(),
                                (u, f) if u > 0 => format!("发现 {u} 个新版本,{f} 个检查失败"),
                                (0, f) => format!("检查完成,{f} 个容器查询远端失败(点容器详情查看原因)"),
                                _ => "检查完成".into(),
                            };
                            self.dock.notice = Some((msg.into(), Instant::now()));
                        }
                    } else {
                        for (k, v) in parsed {
                            self.dock.ct.checks.insert(k, v);
                        }
                    }
                }
                Err(e) => {
                    if !quiet {
                        self.dock.notice = Some((format!("检查更新失败:{e}").into(), Instant::now()));
                    }
                }
            }
            cx.notify();
        }
        if let Some(res) = cfg_res {
            self.dock.ct.cfg_loading = false;
            self.dock.ct.cfg_loaded = true;
            if let Ok(out) = res {
                let (before_cache, cache_txt) = out.split_once("@@CACHE\n").unwrap_or((&out, ""));
                let (cfg_txt, cron_txt) = before_cache.split_once("@@CRON\n").unwrap_or((before_cache, ""));
                let cfg_txt = cfg_txt.strip_prefix("@@CFG\n").unwrap_or(cfg_txt);
                self.dock.ct.cfg = Some(UpdateCfg::parse(cfg_txt));
                self.dock.ct.cron_sched = parse_cron_sched(cron_txt);
                let cached = parse_check_cache_json(cache_txt);
                if !cached.is_empty() && self.dock.ct.checking.is_none() {
                    self.dock.ct.checks = cached;
                }
            }
            cx.notify();
        }
        if let Some(res) = save_res {
            self.dock.ct.cfg_saving = false;
            match res {
                Ok(_) => {
                    self.ct_load_upd_cfg();
                    self.dock.notice = Some(("自动更新设置已保存".into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some((format!("保存自动更新设置失败:{e}").into(), Instant::now()));
                    self.ct_load_upd_cfg();
                }
            }
            cx.notify();
        }
        // 逐容器比对:如果某个容器在外部被手动重建(container_id 或 image 与缓存不一致),只使该容器失效并静默重查那一个容器
        if self.dock.ct.checking.is_none() && self.dock.edit.open.is_none() && !self.dock.ct.checks.is_empty() {
            let stale: Option<String> = self.dock.snap.containers.iter().find_map(|ct| {
                let rec = self.dock.ct.checks.get(&ct.name)?;
                let id_changed = !rec.container_id.is_empty() && !ct.id.is_empty() && rec.container_id != ct.id;
                let img_changed = !rec.image.is_empty() && !ct.image.is_empty() && rec.image != ct.image;
                (id_changed || img_changed).then(|| ct.name.clone())
            });
            if let Some(name) = stale {
                self.dock.ct.checks.remove(&name);
                self.ct_check_one_inner(&name, true, cx);
            }
        }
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
        self.ct_upd_pump(cx);
        self.ct_edit_pump(window, cx);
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
        // 日志只留正文
        let parse = |t: String| ctfiles::parse_logs(&t).into_iter().map(|l| l.msg).collect::<Vec<_>>();
        if self.demo {
            if self.dock.ct.logs.lines.is_none() {
                self.dock.ct.logs.got(Ok(parse(demo_logs())));
            }
            self.dock.ct.logs.sync(window, cx);
            return;
        }
        let got = self.ct_docker().and_then(|d| d.ct_take(CtKind::Logs));
        if let Some((tag, res)) = got {
            if tag == name {
                self.dock.ct.logs.got(res.map(parse));
            }
        }
        if self.dock.ct.logs.due() {
            self.dock.ct.logs.sent();
            let args = ["logs", "--tail", &self.dock.ct.logs.tail().to_string(), "-t", &name].into_iter().map(String::from).collect();
            if let Some(d) = self.ct_docker() {
                d.ct_load(CtKind::Logs, &name, args, true);
            }
        }
        self.dock.ct.logs.sync(window, cx);
    }

    /// 日志抽屉在前台、过了刷新间隔:需要重绘来触发下一次读取
    pub(crate) fn ct_due(&self) -> bool {
        self.dock.ct.open.is_some() && self.dock.ct.tab == CtTab::Logs && !self.demo && self.dock.ct.logs.wants_redraw()
    }

    /// 抽屉本体(只在容器、堆栈这些 Docker 页上显示),遮罩铺满整个窗口(含标题栏),点遮罩关闭
    pub(crate) fn ct_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (name, _) = self.dock.ct.open.clone()?;
        if !self.page.is_docker() {
            return None;
        }
        let tab = self.dock.ct.tab;
        let w = drawer_width(window);
        // 抽屉头:容器名,下面一行小字 状态 · 镜像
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
        let sub = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .text_size(px(t::TYPE_CAPTION))
            .when(!state.is_empty(), |d| d.child(div().flex_shrink_0().text_color(state_color).child(state)))
            .when(!state.is_empty() && !image.is_empty(), |d| d.child(div().text_color(c::ghost()).child("·")))
            .child(div().min_w_0().truncate().font_family(MONO).text_color(c::ghost()).child(image));
        let n_edit = name.clone();
        let tabs = [
            crate::ui::page_tab(("ct-tab", 0usize), "日志", None, tab == CtTab::Logs).on_click(cx.listener(|this, _, _, cx| {
                this.dock.ct.tab = CtTab::Logs;
                cx.notify();
            })).into_any_element(),
            crate::ui::page_tab(("ct-tab", 1usize), "文件", None, tab == CtTab::Files).on_click(cx.listener(|this, _, window, cx| {
                if let Some((n, up)) = this.dock.ct.open.clone() {
                    this.ct_open(n, up, CtTab::Files, window, cx);
                }
            })).into_any_element(),
            crate::ui::page_tab(("ct-tab", 2usize), "终端", None, tab == CtTab::Term).on_click(cx.listener(|this, _, window, cx| {
                if let Some((n, up)) = this.dock.ct.open.clone() {
                    this.ct_open(n, up, CtTab::Term, window, cx);
                }
            })).into_any_element(),
            crate::ui::form_link("ct-drawer-edit", Some(IconName::Pencil), "编辑")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.ct_edit_open(n_edit.clone(), super::ctedit::CtEditTab::Image, window, cx);
                }))
                .into_any_element(),
        ];
        let close = drawer_close("ct-close").on_click(cx.listener(|this, _, _, cx| this.ct_close(cx)));
        let header = drawer_head(IconName::Container, name.clone(), sub, tabs, close);
        let body = match tab {
            CtTab::Logs => self.log_pane("ct-log", &self.dock.ct.logs, |h| &mut h.dock.ct.logs, "容器没有输出任何内容", cx),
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
}

pub(crate) fn parse_check_output(out: &str, containers: &[crate::docker::Container]) -> HashMap<String, CheckRecord> {
    let mut map = HashMap::new();
    for line in out.lines() {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        let Some(name) = it.next() else { continue };
        let ct = containers.iter().find(|c| c.name == name);
        let container_id = ct.map(|c| c.id.clone()).unwrap_or_default();
        let image = ct.map(|c| c.image.clone()).unwrap_or_default();
        let info = match kind {
            "UPDATE" => {
                let _img = it.next().unwrap_or("");
                let local = it.next().unwrap_or("").to_string();
                let remote = it.next().unwrap_or("").to_string();
                CheckInfo::Update { local, remote }
            }
            "LATEST" => {
                let _img = it.next().unwrap_or("");
                let digest = it.next().unwrap_or("").to_string();
                CheckInfo::Latest(digest)
            }
            "SKIP" => CheckInfo::Skip(it.collect::<Vec<_>>().join(" ")),
            "FAIL" => CheckInfo::Fail(it.collect::<Vec<_>>().join(" ")),
            _ => continue,
        };
        map.insert(name.to_string(), CheckRecord { info, container_id, image });
    }
    map
}

fn parse_check_cache_json(text: &str) -> HashMap<String, CheckRecord> {
    let mut map = HashMap::new();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return map };
    let Some(obj) = v.get("containers").and_then(|x| x.as_object()) else { return map };
    for (name, rec) in obj {
        let container_id = rec.get("container_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let image = rec.get("image").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let info = match rec.get("status").and_then(|x| x.as_str()).unwrap_or("") {
            "update" => CheckInfo::Update {
                local: rec.get("local").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                remote: rec.get("remote").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            },
            "latest" => CheckInfo::Latest(rec.get("local").and_then(|x| x.as_str()).unwrap_or("").to_string()),
            "skip" => CheckInfo::Skip(rec.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string()),
            "fail" => CheckInfo::Fail(rec.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string()),
            _ => continue,
        };
        map.insert(name.clone(), CheckRecord { info, container_id, image });
    }
    map
}

fn parse_cron_sched(cron_text: &str) -> Option<String> {
    for line in cron_text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = l.split_whitespace().collect();
        if parts.len() >= 6 && parts[5] == "root" {
            return Some(parts[..5].join(" "));
        }
        if parts.len() >= 2 && parts[0].starts_with('@') {
            return Some(parts[0].to_string());
        }
    }
    None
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


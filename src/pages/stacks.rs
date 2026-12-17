//! 节点菜单、堆栈页、汇总与容器卡片。

use super::super::*;
use crate::i18n::tr;

pub(crate) fn menu_count(node: &Node, snap: &crate::docker::Snapshot, page: Page) -> Option<usize> {
    match page {
        Page::Overview | Page::Diagnose | Page::Apps | Page::Topology | Page::Registry | Page::Config | Page::Processes | Page::Services | Page::Firewall | Page::Storage | Page::Cron | Page::Websites | Page::Store | Page::Tunnels | Page::Toolbox => None,
        Page::Containers => Some(snap.containers.len()),
        Page::Database => Some(crate::dbinst::detect(&snap.containers).len()),
        Page::Stacks => Some(node.stacks.len()),
        Page::Images => Some(snap.images.len()),
        Page::Volumes => Some(snap.volumes.len()),
    }
}

/// 若干服务的合计:CPU 求和、内存求和、两条曲线取均值。
pub(crate) struct Agg {
    cpu: f32,
    mem_mb: f32,
    cpu_s: [f32; SPARK_N],
    mem_s: [f32; SPARK_N],
}

impl Agg {
    pub(crate) fn cpu(&self) -> f32 {
        self.cpu
    }
    pub(crate) fn mem_mb(&self) -> f32 {
        self.mem_mb
    }
    pub(crate) fn cpu_s(&self) -> [f32; SPARK_N] {
        self.cpu_s
    }
    pub(crate) fn mem_s(&self) -> [f32; SPARK_N] {
        self.mem_s
    }
}

pub(crate) fn aggregate<'a>(svcs: impl Iterator<Item = &'a Service>) -> Agg {
    let mut a = Agg { cpu: 0.0, mem_mb: 0.0, cpu_s: [0.0; SPARK_N], mem_s: [0.0; SPARK_N] };
    let mut n = 0.0;
    for s in svcs {
        n += 1.0;
        a.cpu += s.cpu_v;
        a.mem_mb += s.mem_mb;
        for i in 0..SPARK_N {
            a.cpu_s[i] += s.cpu_s[i];
            a.mem_s[i] += s.mem_s[i];
        }
    }
    if n > 0.0 {
        for i in 0..SPARK_N {
            a.cpu_s[i] /= n;
            a.mem_s[i] /= n;
        }
    }
    a
}

pub(crate) fn status_of(up: usize, total: usize) -> (&'static str, Rgba, Rgba) {
    if up == total {
        (tr("运行中", "Running"), c::online(), c::online_soft())
    } else if up == 0 {
        (tr("已停止", "Stopped"), c::muted(), c::idle_soft())
    } else {
        (tr("部分运行", "Partial"), c::warn(), c::warn_soft())
    }
}

impl Home {
    pub(crate) fn menu(&self, cx: &mut Context<Self>) -> Div {
        let node = self.node();
        let groups: [(&'static str, &[Page]); 4] = [
            (tr("总览", "Overview"), &[Page::Overview, Page::Diagnose, Page::Apps, Page::Topology]),
            (tr("运行时", "Runtime"), &[Page::Containers, Page::Websites, Page::Database]),
            (tr("主机", "Host"), &[Page::Processes, Page::Services, Page::Firewall, Page::Storage, Page::Cron]),
            (tr("工具", "Tools"), &[Page::Store, Page::Tunnels, Page::Toolbox]),
        ];
        let mut list = div().id("menu-scroll").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(2.0));
        let mut idx = 0usize;
        for (gi, (title, pages)) in groups.iter().enumerate() {
            list = list.child(
                div()
                    .px(px(10.0))
                    .pt(px(if gi == 0 { 4.0 } else { 14.0 }))
                    .pb(px(4.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c::ghost())
                    .child(*title),
            );
            for &p in *pages {
                let i = idx;
                idx += 1;
                let active = if p == Page::Containers { self.page.is_docker() } else { self.page == p };
                let count = if p == Page::Tunnels {
                    let n = self.tunnels.list.iter().filter(|t| t.node_id == self.sel).count();
                    (n > 0).then_some(n)
                } else {
                    menu_count(node, &self.dock.snap, p)
                };
                let tun_running = p == Page::Tunnels && self.tunnel_running_for_node(self.sel) > 0;
                list = list.child(
                    div()
                        .id(("m", i))
                        .relative()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .h(px(32.0))
                        .px(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_BODY))
                        .when(active, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                        .when(!active, |d| {
                            d.border_1()
                                .border_color(gpui_kit::transparent_black())
                                .text_color(c::muted())
                                .hover(|s| s.bg(c::hover()).text_color(c::secondary()))
                        })
                        .child(icon(p.icon(), 15.0, if active { c::accent() } else { c::ghost() }))
                        .child(div().flex_1().child(p.label()))
                        .children(crate::ui_ctl::is_recording().then(|| crate::ui_ctl::UiProbe::new("nav", p.label()).selected(active)))
                        .when_some(count.filter(|n| *n > 0), |d, n| {
                            d.child(
                                div()
                                    .min_w(px(20.0))
                                    .h(px(18.0))
                                    .px(px(5.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(if tun_running { c::online_soft() } else if active { c::accent_soft() } else { c::idle_soft() })
                                    .text_size(px(t::TYPE_MICRO))
                                    .font_family(MONO)
                                    .text_color(if tun_running { c::online() } else if active { c::accent() } else { c::muted() })
                                    .child(n.to_string()),
                            )
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.page = p;
                            cx.notify();
                        })),
                );
            }
        }
        div()
            .w(px(MENU_W))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .p(px(12.0))
            .bg(c::chrome())
            .border_l_1()
            .border_r_1()
            .border_color(c::border())
            .child(list)
    }

    pub(crate) fn content(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let key = self.workspace.active.map(|a| (self.workspace.tabs[a].id, self.page));
        if self.page_scroll_key != key {
            self.page_scroll_key = key;
            self.page_scroll.set_offset(point(px(0.0), px(0.0)));
        }
        // 菜单会在连接页时隐藏,但宽度只影响列数,连接页用不上,照常算
        let width = f32::from(window.viewport_size().width) - MENU_W - CONTENT_PAD * 2.0;
        let inner = width - 2.0 - STACK_BODY_PAD * 2.0;
        self.cols = (((inner + SVC_GAP) / (SVC_MIN_W + SVC_GAP)).floor() as usize).max(1);
        self.svc_w = ((inner - SVC_GAP * (self.cols - 1) as f32) / self.cols as f32).floor();

        self.dock.view_w = width;
        let gate = self.docker_gate(cx);
        let gated = gate.is_some();
        let body: AnyElement = if let Some(g) = gate {
            g
        } else if self.page != Page::Stacks {
            self.docker_page(cx)
        } else if self.node().stacks.is_empty() {
            empty_state(IconName::Layers, tr("还没有堆栈", "No stacks yet"), tr("这个节点上没有发现 Compose 项目", "No Compose projects found on this node")).into_any_element()
        } else {
            // 页头和页签是列表的第 0 项,跟着一起滚;其余项下标减一
            let sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                std::iter::once(size(px(800.0), px(STACK_HEAD_H)))
                    .chain(self.node().stacks.iter().map(|s| size(px(800.0), px(self.stack_height(s)))))
                    .collect(),
            );
            let view = cx.entity();
            // 列表放进绝对定位的满尺寸容器:给它一个确定的高度,
            // 否则 Infer 尺寸在上方有汇总行时会按内容高度撑开,首项被顶出视口。
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
                .child(div().absolute().inset_0().child(
                    v_virtual_list(view, "stacks", sizes, |this, range, _w, cx| {
                        range.map(|ix| if ix == 0 { this.dock_head_block(_w, cx) } else { this.stack_card(ix - 1, cx) }).collect::<Vec<_>>()
                    })
                    .track_scroll(&self.scroll),
                ))
                .into_any_element()
        };

        let full = self.dock.gate_full.get();
        let header = self.dock_head(gated, cx);
        let head_in_list = (self.page == Page::Stacks && !gated && !self.node().stacks.is_empty())
            || (!gated && self.apps_detail_fills_height());
        let scroll_header = !gated && (self.page == Page::Overview || self.page.scrolls_whole() || self.conf_scrolls_whole());
        let hide_app_detail_head = !gated && self.apps_in_detail();

        let tabs = (self.has_page_tabs() && !gated).then(|| self.docker_tabs_slot(window, cx).into_any_element());
        let sticky = (!gated && !hide_app_detail_head && self.dock_stuck()).then(|| self.dock_sticky_bar(window, cx));
        let inner: Vec<AnyElement> = if head_in_list {
            vec![body]
        } else if scroll_header {
            // 配置页表单模式:保存栏钉在滚动区下面
            let pinned = if self.page == Page::Config { self.dock.conf.bar.take() } else { None };
            let mut sc = div()
                .id("overview-scroll")
                .flex_1()
                .min_h_0()
                .mx(px(-CONTENT_PAD))
                .px(px(CONTENT_PAD))
                .overflow_y_scroll()
                .track_scroll(&self.page_scroll)
                .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
                .when(self.page == Page::Images && !gated, |d| {
                    d.drag_over::<ExternalPaths>(|s, _, _, _| {
                        s.bg(c::accent_soft().opacity(0.45))
                            .border_2()
                            .border_dashed()
                            .border_color(c::accent())
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.img_load_open(paths.paths().first().cloned(), window, cx);
                    }))
                })
                .flex()
                .flex_col();
            if !hide_app_detail_head {
                sc = sc.child(header);
            }
            let mut v = vec![sc.children(tabs).child(body).into_any_element()];
            v.extend(pinned);
            v
        } else {
            if full { vec![body] } else { vec![header.into_any_element(), tabs.unwrap_or_else(|| div().into_any_element()), body] }
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .px(px(CONTENT_PAD))
            .relative()
            // 页头跟着内容一起滚动(列表页整页滚;堆栈页页头是虚拟列表的第一项)
            .children(inner)
            .children(sticky)
    }

    /// 页头:图标、标题、副标题和右侧的操作按钮。`gated` 为真(没连上、没权限等)时不显示操作
    fn dock_head(&self, gated: bool, cx: &mut Context<Self>) -> Div {
        // 吸顶时按钮已经移到顶部那一条里,这里不再画(同一个按钮只画一份)
        let gated = gated || self.dock_stuck();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .pt(px(18.0))
            .pb(px(if self.has_page_tabs() { DOCK_HEAD_PB_TABS } else { 14.0 }))
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(t::TYPE_TITLE_LG)).font_weight(FontWeight::BOLD).child(if self.page.is_docker() { "Docker" } else { self.page.label() }))
                    // 副标题行定高:数据库页这里是带标签的实例信息,比纯文字高,不定高的话切页签时页头会跳
                    .child(
                        div().h(px(24.0)).flex().items_center().child(match (self.page == Page::Database && !gated).then(|| self.dbm_header_info()).flatten().or_else(|| (self.page == Page::Websites && !gated).then(|| self.web_header_info()).flatten()).or_else(|| (self.page == Page::Apps && !gated).then(|| self.apps_header_info()).flatten()).or_else(|| (self.page == Page::Overview && !gated).then(|| self.overview_header_info(cx)).flatten()) {
                            Some(info) => info.into_any_element(),
                            None => div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(self.dock_subtitle()).into_any_element(),
                        }),
                    ),
            )
            .child(div().flex_1())
            // 容器相关页的操作在页签行右侧,页头不画
            .when(!gated && !self.page.is_docker(), |d| {
                d.gap(px(8.0))
                    .children(self.dock_header_actions(cx))
            })
    }

    /// 页头和页签一起,堆栈页放在虚拟列表的第一项里跟着滚动
    fn dock_head_block(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        div().w_full().h(px(STACK_HEAD_H)).flex().flex_col().child(self.dock_head(false, cx)).child(self.docker_tabs_slot(window, cx))
    }

    /// 页签在页头下面的位置:吸顶时真正的页签画在顶部,这里留一个同样高的空位,内容不跳
    fn docker_tabs_slot(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        // 页签线和无边框表格的分隔线一样,向两侧各伸出 LIST_BLEED
        if self.dock_stuck() { div().h(px(DOCK_TABS_H)).flex_shrink_0() } else { self.docker_tabs(window, cx).mx(px(-LIST_BLEED)).px(px(LIST_BLEED)) }
    }

    /// 页头(图标、标题、副标题)已经滚出去、页签/按钮该吸在顶部了吗。整页滚动的容器、镜像、存储卷、仓库、进程、服务、存储、定时任务页和堆栈页有
    pub(crate) fn dock_stuck(&self) -> bool {
        if !(self.page.is_docker() || self.page == Page::Apps || self.page == Page::Database || self.page == Page::Store || self.page.is_sys()) || (self.page == Page::Config && !self.conf_scrolls_whole()) {
            return false;
        }
        let h = if self.page == Page::Stacks { self.scroll.base_handle() } else { &self.page_scroll };
        // 内容没超出高度时滚轮也会把偏移改成负数,实际没有滚动;偏移不能超过可滚动的最大值
        let off = (-f32::from(h.offset().y)).min(f32::from(h.max_offset().y));
        off > if self.has_page_tabs() { DOCK_HEAD_H - (14.0 - DOCK_HEAD_PB_TABS) } else { DOCK_HEAD_H }
    }

    /// 吸顶条:页签 + 页头右侧的按钮/搜索,底是窗口底(底色 + 按窗口坐标对齐的点阵)
    fn dock_sticky_bar(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .overflow_hidden()
            .bg(c::bg())
            // 吸顶条盖在列表上:点击、悬停不能透到下面的行(滚轮还要能滚动页面)
            .block_mouse_except_scroll()
            .child(backdrop())
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(CONTENT_PAD))
                    .pt(px(10.0))
                    .child(if self.has_page_tabs() {
                        div().flex_1().min_w_0().flex().child(self.docker_tabs(window, cx).w_full())
                    } else {
                        // 没有页签的页面(进程、服务等):吸顶条左边放页面图标和名字
                        div().h(px(crate::ui::SEARCH_H)).flex().flex_row().items_center().gap(px(8.0)).child(icon(self.page.icon(), 14.0, c::secondary())).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(self.page.label()))
                    })
                    // 有页签时左边那块自己 flex_1,再放一个 flex_1 会把它挤成一半宽,右侧的搜索、按钮就跑到中间
                    .children((!self.has_page_tabs()).then(|| div().flex_1()))
                    .children((!self.page.is_docker()).then(|| self.dock_header_actions(cx)).into_iter().flatten()),
            )
            .children(self.list_header(cx).map(|h| div().relative().mt(px(crate::ui::TABS_GAP)).child(crate::pages::dockerpages::sticky_table_head(h))))
    }

    /// 容器相关四个页面的页签:容器 / 堆栈 / 镜像 / 存储卷
    /// 页头下面有页签的页面:容器相关页、数据库页、装好了的网站页
    fn has_page_tabs(&self) -> bool {
        self.page.is_docker() || self.page == Page::Database || (self.page == Page::Websites && self.web_installed())
    }

    fn docker_tabs(&self, _window: &Window, cx: &mut Context<Self>) -> Div {
        if self.page == Page::Database {
            return self.db_tabs(cx);
        }
        if self.page == Page::Websites {
            return self.web_tabs(cx);
        }
        let node = self.node();
        let tabs = [Page::Containers, Page::Stacks, Page::Images, Page::Volumes, Page::Registry, Page::Config].into_iter().enumerate().map(|(i, p)| {
            let count = menu_count(node, &self.dock.snap, p).filter(|n| *n > 0);
            crate::ui::page_tab(("dtab", i), p.label(), count, self.page == p).on_click(cx.listener(move |this, _, _, cx| {
                this.page = p;
                cx.notify();
            }))
        });
        let mut row = crate::ui::page_tabs_row(tabs.collect::<Vec<_>>());
        // 右侧:作用于当前页签的工具(和网站页一致)——容器页是搜索框,其余页是新建/拉取/清理等按钮
        row = row.child(div().flex_1());
        if self.page == Page::Containers {
            row = row.child(div().flex().flex_row().items_center().gap(px(8.0)).children(self.dock_search()).children(self.dock_header_actions(cx)));
        } else {
            row = row.child(div().flex().flex_row().items_center().gap(px(8.0)).children(self.dock_header_actions(cx)));
        }
        row
    }

    /// 查找堆栈中某服务对应的可迁入真实容器名（运行中、非受管、非基础设施）
    fn importable_container_of(&self, stack: &str, svc: &str) -> Option<String> {
        let cs = &self.dock.snap.containers;
        let ct = cs
            .iter()
            .find(|c| c.project.as_deref() == Some(stack) && c.service.as_deref() == Some(svc))
            .or_else(|| cs.iter().find(|c| c.name == svc))?;
        super::dockerpages::can_import_container(ct).then(|| ct.name.clone())
    }

    pub(crate) fn stack_card(&self, ix: usize, cx: &mut Context<Self>) -> Div {
        let s = &self.node().stacks[ix];
        let importable: Vec<String> = s
            .services
            .iter()
            .filter_map(|svc| self.importable_container_of(&s.name, &svc.name))
            .collect();
        let up = s.running();
        let total = s.services.len();
        let (label, fg, bg) = if total == 0 { (tr("未启动", "Not started"), c::muted(), c::idle_soft()) } else { status_of(up, total) };
        let agg = aggregate(s.services.iter());
        let hide = self.hide_charts;
        let image = if total == 0 {
            tr("没有容器:启动失败或还没启动,可以编辑 compose 后重新部署", "No containers: failed to start or not started yet. Edit compose and redeploy.").to_string()
        } else if total > 1 {
            let first = &s.services[0];
            format!("{} +{}", first.image, total - 1)
        } else {
            s.services[0].image.clone()
        };

        // 每个服务一个小方块,一眼看出几个在跑
        let pips = div().flex().flex_row().gap(px(3.0)).children(s.services.iter().map(|svc| {
            div()
                .size(px(7.0))
                .rounded(px(2.0))
                .bg(if svc.state == Running::Up { c::online() } else { c::border_strong() })
        }));

        let header = div()
            .id(("sh", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            // 减去卡片上下边框,保证实际高度 == stack_height()
            .h(px(STACK_HEADER_H - 2.0))
            .pl(px(8.0))
            .pr(px(10.0))
            .cursor_pointer()
            .when(s.expanded, |d| d.rounded_t(px(t::RADIUS_XL - 1.0)))
            .when(!s.expanded, |d| d.rounded(px(t::RADIUS_XL - 1.0)))
            .hover(|st| st.bg(c::field_hover()))
            .child(icon(
                if s.expanded { IconName::ChevronDown } else { IconName::ChevronRight },
                14.0,
                c::ghost(),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::BOLD).child(if s.name == "独立容器" { tr("独立容器", "Standalone").to_string() } else { s.name.clone() }))
                            .child(pips),
                    )
                    .child(
                        div()
                            .text_size(px(t::TYPE_CAPTION))
                            .font_family(MONO)
                            .text_color(c::ghost())
                            .truncate()
                            .child(image),
                    ),
            )
            .child(metric_col("CPU", format!("{:.1}%", agg.cpu), &agg.cpu_s, c::cpu(), hide))
            .child(metric_col(tr("内存", "Memory"), mock::fmt_mem(agg.mem_mb), &agg.mem_s, c::mem(), hide))
            .child(div().w(px(92.0)).flex().justify_end().child(pill(label, fg, bg)))
            .children((s.name != "独立容器" && importable.len() == 1).then(|| {
                let cname = importable[0].clone();
                super::syspages::tip(super::dockerpages::icon_btn(("stack-import", ix), IconName::Layers, c::accent()), tr("迁入应用", "Migrate to App")).on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.apps_open_import_for(Some(cname.clone()), cx);
                }))
            }))
            .children((s.name != "独立容器").then(|| {
                let name = s.name.clone();
                super::syspages::tip(super::dockerpages::icon_btn(("stack-edit", ix), IconName::Pencil, c::muted()), tr("编辑 compose 文件", "Edit compose file")).on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.comp_open(&name, window, cx);
                }))
            }))
            .children((s.name != "独立容器").then(|| {
                let name = s.name.clone();
                let list: Vec<String> = s.services.iter().map(|x| x.name.clone()).collect();
                let idle = list.is_empty();
                super::syspages::tip(super::dockerpages::icon_btn(("stack-del", ix), IconName::Trash, c::danger().opacity(0.85)), tr("删除堆栈", "Delete stack")).on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if idle {
                        this.ask(super::dockerpages::DockAsk { title: tr("删除堆栈", "Delete Stack"), tile: IconName::Layers, name: name.clone(), detail: tr("没有容器的 Compose 堆栈", "Empty Compose stack"), body: tr("把这个堆栈的目录(compose 文件和 .env)挪到服务器的 /opt/otter/trash,需要时可以从那里找回", "Move this stack directory (compose file and .env) to /opt/otter/trash on the server so it can be recovered if needed."), label: tr("删除堆栈", "Delete Stack"), action: crate::docker::Action::DropStack(name.clone()), list: Vec::new() }, cx);
                        return;
                    }
                    this.ask(super::dockerpages::DockAsk { title: tr("删除堆栈", "Delete Stack"), tile: IconName::Layers, name: name.clone(), detail: tr("Compose 堆栈", "Compose stack"), body: tr("停止并删除堆栈里的所有容器和网络。数据卷和 compose 文件会保留,以后可以重新部署", "Stop and remove all containers and networks in this stack. Volumes and compose files are kept for future redeployment."), label: tr("删除堆栈", "Delete Stack"), action: crate::docker::Action::ComposeDown(name.clone()), list: list.clone() }, cx);
                }))
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                let st = &mut this.node_mut().stacks[ix];
                if st.services.is_empty() {
                    return;
                }
                st.expanded = !st.expanded;
                cx.notify();
            }));

        let mut card = div()
            .w_full()
            .rounded(px(t::RADIUS_XL))
            .when(c::is_light(), |d| d.bg(c::field()))
            .border_1()
            .border_color(c::dialog_border())
            .overflow_hidden()
            .child(header);

        if s.expanded {
            let svc_h = if hide { SVC_H_PLAIN } else { SVC_H_CHART };
            let mut grid = div()
                .flex()
                .flex_col()
                .gap(px(SVC_GAP))
                .p(px(STACK_BODY_PAD))
                .pt(px(STACK_BODY_PAD - 1.0)) // 让出 border_t 的 1px
                .bg(c::sunken().opacity(0.5))
                .border_t_1()
                .border_color(c::border());
            for (ri, row) in s.services.chunks(self.cols).enumerate() {
                let mut r = div().flex().flex_row().gap(px(SVC_GAP));
                for (ci, svc) in row.iter().enumerate() {
                    let target = files::Target::Container { stack: s.name.clone(), svc: svc.name.clone() };
                    let (fst, fsv) = (s.name.clone(), svc.name.clone());
                    let on_files = cx.listener(move |this, _, window, cx| this.ct_open_stack(&fst, &fsv, &target, super::ctpanel::CtTab::Files, window, cx));
                    let (st, sv, tg) = (s.name.clone(), svc.name.clone(), files::Target::Container { stack: s.name.clone(), svc: svc.name.clone() });
                    let tg_logs = tg.clone();
                    let on_term = cx.listener(move |this, _, window, cx| this.ct_open_stack(&st, &sv, &tg, super::ctpanel::CtTab::Term, window, cx));
                    let (st, sv) = (s.name.clone(), svc.name.clone());
                    let on_logs = cx.listener(move |this, _, window, cx| this.ct_open_stack(&st, &sv, &tg_logs, super::ctpanel::CtTab::Logs, window, cx));
                    let (st, sv) = (s.name.clone(), svc.name.clone());
                    let on_toggle = cx.listener(move |this, _, _, cx| {
                        if let Some((n, up, false)) = this.ct_lookup(&st, &sv) {
                            this.dock_act(if up { crate::docker::Action::Stop(n) } else { crate::docker::Action::Start(n) }, cx);
                        }
                    });
                    let (st, sv) = (s.name.clone(), svc.name.clone());
                    let on_restart = cx.listener(move |this, _, _, cx| {
                        if let Some((n, _, false)) = this.ct_lookup(&st, &sv) {
                            this.dock_act(crate::docker::Action::Restart(n), cx);
                        }
                    });
                    let (st, sv) = (s.name.clone(), svc.name.clone());
                    let on_remove = cx.listener(move |this, _, _, cx| {
                        if let Some((n, _, false)) = this.ct_lookup(&st, &sv) {
                            this.ask(super::dockerpages::DockAsk { title: tr("删除容器", "Delete Container"), tile: IconName::Box, name: n.clone(), detail: tr("Docker 容器", "Docker container"), body: tr("强制删除,容器内未保存到存储卷的数据会丢失", "Force remove. Data inside the container not saved to a volume will be lost."), label: tr("删除容器", "Delete Container"), action: crate::docker::Action::Remove(n), list: Vec::new() }, cx);
                        }
                    });
                    let on_import: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>> =
                        self.importable_container_of(&s.name, &svc.name).map(|cname| {
                            Box::new(cx.listener(move |this, _, _, cx| {
                                this.apps_open_import_for(Some(cname.clone()), cx);
                            })) as Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>
                        });
                    let busy = self.ct_busy(&s.name, &svc.name);
                    let card_key = ix * 1000 + ri * 10 + ci;
                    let host_ports: Vec<String> = svc.ports.iter().filter(|p| p.contains("->")).cloned().collect();
                    let port_pills: Vec<AnyElement> = host_ports
                        .iter()
                        .enumerate()
                        .map(|(pi, p)| {
                            if let Some(hp) = super::tunnelpage::parse_host_port(p) {
                                self.tunnel_port_pill(("svc-port-tun", card_key * 10 + pi), p.clone(), svc.name.clone(), hp, true, cx)
                            } else {
                                tag(p.clone()).mono().small().into_any_element()
                            }
                        })
                        .collect();
                    r = r.child(service_card(card_key, svc, svc_h, self.svc_w, hide, busy, port_pills, on_files, on_term, on_logs, on_import, on_toggle, on_restart, on_remove));
                }
                for _ in row.len()..self.cols {
                    r = r.child(div().flex_1());
                }
                grid = grid.child(r);
            }
            card = card.child(grid);
        }

        div().w_full().h(px(self.stack_height(s))).pb(px(STACK_GAP)).child(card)
    }
}

/// 堆栈头部的定宽指标列:上面标签+数值,下面迷你图。定宽保证各行上下对齐。
pub(crate) fn metric_col(label: &'static str, value: String, s: &[f32; SPARK_N], color: Rgba, hide: bool) -> Div {
    div()
        .w(px(110.0))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(label))
                .child(
                    div()
                        .text_size(px(t::TYPE_CONTROL))
                        .font_family(MONO)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c::secondary())
                        .child(value),
                ),
        )
        .when(!hide, |d| d.child(spark(s, color, 12.0, 1.5)))
}

pub(crate) fn service_card(
    key: usize,
    svc: &Service,
    h: f32,
    w: f32,
    hide_charts: bool,
    busy: Option<&'static str>,
    mut port_pills: Vec<AnyElement>,
    on_files: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_term: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_logs: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_import: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_restart: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_remove: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let up = svc.state == Running::Up;
    let metric = |label: &'static str, value: &str, s: &[f32; SPARK_N], color: Rgba| {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::ghost())
                    .child(div().size(px(6.0)).rounded(px(1.5)).bg(color))
                    .child(label),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(t::TYPE_CONTROL))
                    .font_family(MONO)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c::secondary())
                    .child(value.to_string()),
            )
            .when(!hide_charts, |d| d.child(div().mt(px(2.0)).child(spark(s, if up { color } else { c::ghost() }, 20.0, 1.5))))
    };

    let head = div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(10.0))
        .child(
            div()
                .size(px(26.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(t::RADIUS_MD))
                .bg(if up { c::online_soft() } else { c::idle_soft() })
                .child(icon(IconName::Box, 14.0, if up { c::online() } else { c::ghost() })),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(div().truncate().text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::BOLD).child(svc.name.clone()))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child(div().flex_1().min_w_0().truncate().font_family(MONO).child(svc.image.clone()))
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(px(t::TYPE_MICRO))
                                .child(icon(IconName::Clock, 11.0, c::ghost()))
                                .child(svc.uptime.clone()),
                        ),
                ),
        )
        .child(if up {
            pill(tr("运行中", "Running"), c::online(), c::online_soft())
        } else {
            pill(tr("已停止", "Stopped"), c::muted(), c::idle_soft())
        });

    // 端口能放几个:只显示真正映射到宿主机的端口(含 `->`),过滤镜像自带未映射的 EXPOSE 端口
    let host_ports: Vec<String> = svc.ports.iter().filter(|p| p.contains("->")).cloned().collect();
    let port_w = |p: &str| 14.0 + p.chars().count() as f32 * PORT_CHAR_W + 5.0;
    let actions_w = ACTIONS_W + if on_import.is_some() { 26.0 } else { 0.0 };
    let mut room = w - 24.0 - actions_w - 17.0;
    let mut shown = 0;
    for (i, p) in host_ports.iter().enumerate() {
        let need = port_w(p) + if i + 1 < host_ports.len() { PORT_MORE_W } else { 0.0 };
        if need > room && shown > 0 {
            break;
        }
        room -= port_w(p);
        shown += 1;
    }
    let shown_pills: Vec<AnyElement> = port_pills.drain(..shown.min(port_pills.len())).collect();
    let ports = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(22.0))
        .overflow_hidden()
        .child(icon(IconName::Plug, 12.0, c::ghost()))
        .children(shown_pills)
        .when(shown < host_ports.len(), |d| {
            let all = host_ports.clone();
            d.child(
                tag(format!("+{}", host_ports.len() - shown)).mono().small().color(c::muted()).decorate(move |pill| {
                    pill.id(("more-ports", key))
                        .cursor_default()
                        .hover(|s| s.bg(c::selected()).text_color(c::text()))
                        .tooltip(move |_, cx| cx.new(|_| node_form::PortsTip(all.clone())).into())
                        .into_any_element()
                }),
            )
        });

    let action = |id: usize, ic: IconName, color: Rgba, tip: &'static str, verb: &'static str| {
        div()
            .id(("act", key * 10 + id))
            .h(px(24.0))
            .w(px(24.0))
            .justify_center()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .rounded(px(t::RADIUS_SM))
            .cursor_pointer()
            .text_size(px(t::TYPE_CAPTION))
            .text_color(c::muted())
            .hover(|s| s.bg(c::hover()).text_color(c::text()))
            .child(if busy == Some(verb) { dot_spinner(("act-spin", key * 10 + id), color).into_any_element() } else { icon(ic, 14.0, color).into_any_element() })
            .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(tip.into())).into())
    };

    let actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .pt(px(6.0))
        .border_t_1()
        .border_color(c::border())
        .child(ports)
        .child(action(0, IconName::SquareTerminal, c::muted(), tr("终端", "Terminal"), "").on_click(on_term))
        .child(action(1, IconName::ScrollText, c::muted(), tr("日志", "Logs"), "").on_click(on_logs))
        .child(action(6, IconName::FolderOpen, c::muted(), tr("文件", "Files"), "").on_click(on_files))
        .when_some(on_import, |d, cb| {
            d.child(action(7, IconName::Layers, c::accent(), tr("迁入应用", "Migrate to App"), "").on_click(move |ev, w, cx| cb(ev, w, cx)))
        })
        .child(div().w(px(1.0)).h(px(14.0)).mx(px(4.0)).bg(c::border()))
        .child(action(3, if up { IconName::Square } else { IconName::Play }, c::muted(), if up { tr("停止", "Stop") } else { tr("启动", "Start") }, if up { tr("停止", "Stop") } else { tr("启动", "Start") }).on_click(on_toggle))
        .child(action(4, IconName::RefreshCw, c::muted(), tr("重启", "Restart"), tr("重启", "Restart")).on_click(on_restart))
        .child(action(5, IconName::Trash, c::danger().opacity(0.85), tr("删除", "Delete"), tr("删除", "Delete")).on_click(on_remove));

    div()
        .flex_1()
        .min_w_0()
        .h(px(h))
        .flex()
        .flex_col()
        .justify_between()
        .p(px(12.0))
        .rounded(px(t::RADIUS_LG))
        .border_1()
        .border_color(c::border())
        .bg(if c::is_light() { c::field() } else { c::sunken() })
        .overflow_hidden()
        .child(head)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(12.0))
                .child(metric("CPU", &svc.cpu, &svc.cpu_s, c::cpu()))
                .child(metric(tr("内存", "Memory"), &svc.mem, &svc.mem_s, c::mem()))
                .child(metric(tr("网络", "Network"), &svc.net, &svc.net_s, c::net()))
                .child(metric(tr("磁盘", "Disk"), &svc.disk, &svc.disk_s, c::disk())),
        )
        .child(actions)
}

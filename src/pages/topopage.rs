//! 全新 Zeabur 风格横向 4 泳道因果拓扑页面（`Page::Topology`）。
//!
//! 视觉与交互原则：
//! - 克制、清晰的工程画布：深墨点阵底 + 4 条虚线泳道框（`Web → Internal → Worker → Data`）+ 紧凑统一的服务卡片与底部存储卷挂件；
//! - 诚实的连线置信度：实线（已配置反代 / 显式网络 / 同栈声明）vs 虚线（环境变量引用 / 共享桥接网络推断），悬停连线弹出依据气泡；
//! - 聚焦高亮：悬停或选中任意节点时，无关节点与连线自动柔化淡出，上下游链路一目了然；
//! - 按需 `QuickLook` 抽屉：平时保持 100% 画布视野，点击卡片右侧滑出 380px 面板查看副本、上下游与直达操作（应用详情 / 日志 / 终端 / 文件 / 重启）。

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::gpui::{Bounds, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point, ScrollDelta, ScrollEvent, point, size};

use super::super::*;
use crate::docker::Action;
use crate::pages::ctpanel::CtTab;
use crate::topo::{
    self, CARD_H, FRAME_HEAD, LaidEdge, LaidNode, LaneFrame, Pt, TopoEdgeKind, TopoFilter, TopoHealth, TopoKind, TopoLane, TopoLayout, TopoNode, TopoProbe, VOL_H,
};

const QUICKLOOK_W: f32 = 380.0;
const PROBE_TTL: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug)]
struct DragState {
    start_mx: f32,
    start_my: f32,
    start_pan_x: f32,
    start_pan_y: f32,
    moved: bool,
}

pub(crate) struct TopoUi {
    pub probe: TopoProbe,
    pub probing: bool,
    pub probe_started_at: Option<Instant>,
    pub probed_at: Option<Instant>,
    /// 直达拓扑页且尚未访问过「网站」页时，由拓扑页按需拉取的站点缓存
    pub web_cache: Option<crate::web::WebState>,
    pub web_loading: bool,
    pub web_started_at: Option<Instant>,
    pub filter: TopoFilter,
    pub show_infra: bool,
    pub selected: Option<String>,
    pub hover_node: Option<String>,
    pub hover_edge: Option<String>,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub fitted: bool,
    /// 用户是否手动平移/缩放过（未手动移动时，异步探针/网站到位导致布局变化会自动重新 Fit）
    pub user_moved: bool,
    fit_scheduled: Rc<Cell<bool>>,
    drag: Option<DragState>,
    /// 最近一次渲染得到的画布视口位置与尺寸（用于拟合居中与鼠标坐标换算）
    viewport: Rc<Cell<Bounds<Pixels>>>,
    /// 当前帧布局缓存（用于鼠标命中测试与 Fit/聚焦计算）
    layout: Arc<TopoLayout>,
    hidden_infra: usize,
}

impl Default for TopoUi {
    fn default() -> Self {
        Self {
            probe: TopoProbe::default(),
            probing: false,
            probe_started_at: None,
            probed_at: None,
            web_cache: None,
            web_loading: false,
            web_started_at: None,
            filter: TopoFilter::All,
            show_infra: false,
            selected: None,
            hover_node: None,
            hover_edge: None,
            pan_x: 72.0,
            pan_y: 36.0,
            zoom: 1.0,
            fitted: false,
            user_moved: false,
            fit_scheduled: Rc::new(Cell::new(false)),
            drag: None,
            viewport: Rc::new(Cell::new(Bounds::default())),
            layout: Arc::new(TopoLayout::default()),
            hidden_infra: 0,
        }
    }
}

impl Home {
    pub(crate) fn topo_reset(&mut self) {
        let vp = self.dock.topo.viewport.clone();
        self.dock.topo = TopoUi { viewport: vp, ..Default::default() };
    }

    /// 触发一次只读深度探针（同时按需补齐应用与网站数据，确保直达拓扑页也有完整关系）
    pub(crate) fn topo_refresh(&mut self) {
        if self.demo {
            self.dock.topo.probe.loaded = true;
            self.dock.topo.probing = false;
            self.dock.topo.probe_started_at = None;
            self.dock.topo.probed_at = Some(Instant::now());
            return;
        }
        let ready = self
            .workspace
            .active
            .and_then(|a| self.workspace.tabs.get(a))
            .and_then(|t| t.docker.as_ref())
            .is_some_and(|d| d.status() == docker::Status::Ready);
        // Docker 连接尚未就绪时不发探针，避免 `probing` 空转；就绪后 `topo_sync` 会自动触发
        if !ready {
            return;
        }
        if !self.dock.apps.loaded && !self.dock.apps.loading {
            self.apps_load();
        }
        let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) else {
            return;
        };
        if !self.dock.topo.probing {
            self.dock.topo.probing = true;
            self.dock.topo.probe_started_at = Some(Instant::now());
            d.root_run("topo-probe", topo::probe_script(), 20);
        }
        // 直达拓扑页时 `sys.web` 往往为空：补拉一次站点配置以识别域名反代与 Web 入口
        if self.dock.sys.web.state().is_none() && !self.dock.topo.web_loading {
            self.dock.topo.web_loading = true;
            self.dock.topo.web_started_at = Some(Instant::now());
            d.root_run("topo-web", crate::web::state_script(), 20);
        }
    }

    pub(crate) fn topo_sync(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        if self.page != Page::Topology {
            return;
        }
        // 超时兜底，防止偶发 SSH 中断导致刷新图标一直旋转
        if self.dock.topo.probing && self.dock.topo.probe_started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.topo.probing = false;
            self.dock.topo.probe_started_at = None;
        }
        if self.dock.topo.web_loading && self.dock.topo.web_started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.topo.web_loading = false;
            self.dock.topo.web_started_at = None;
        }
        // 拉取探针与按需网站结果
        let ready = if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            if let Some(res) = d.db_take("topo-probe") {
                self.dock.topo.probing = false;
                self.dock.topo.probe_started_at = None;
                self.dock.topo.probed_at = Some(Instant::now());
                if let Ok(out) = res {
                    self.dock.topo.probe = topo::parse_probe(&out);
                }
            }
            if let Some(res) = d.db_take("topo-web") {
                self.dock.topo.web_loading = false;
                self.dock.topo.web_started_at = None;
                if let Ok(out) = res {
                    self.dock.topo.web_cache = Some(crate::web::parse_state(&out));
                }
            }
            d.status() == docker::Status::Ready
        } else {
            false
        };
        // 首次进入或超过 TTL 时自动刷新一次只读探针（需等连接 Ready）
        let due = (self.demo || ready) && !self.dock.topo.probing && self.dock.topo.probed_at.is_none_or(|t| t.elapsed() >= PROBE_TTL);
        if due {
            self.topo_refresh();
        }
        // 同步重建布局
        self.topo_rebuild_layout();
    }

    fn topo_rebuild_layout(&mut self) {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let g = topo::build_graph(
            &self.dock.snap,
            &self.dock.apps.snap,
            web,
            &self.dock.topo.probe,
            self.dock.topo.filter,
            self.dock.topo.show_infra,
        );
        self.dock.topo.hidden_infra = g.hidden_infra;
        // 如果已选节点不在当前过滤结果里，清除选中
        if let Some(ref sel) = self.dock.topo.selected {
            if !g.nodes.iter().any(|n| &n.id == sel) {
                self.dock.topo.selected = None;
            }
        }
        let prev_sig = (
            self.dock.topo.layout.frames.len(),
            self.dock.topo.layout.nodes.len(),
            self.dock.topo.layout.width().round() as i32,
            self.dock.topo.layout.height().round() as i32,
        );
        let layout = topo::layout_graph(&g);
        let next_sig = (layout.frames.len(), layout.nodes.len(), layout.width().round() as i32, layout.height().round() as i32);
        let was_empty = self.dock.topo.layout.nodes.is_empty();
        let now_non_empty = !layout.nodes.is_empty();
        let geom_changed = prev_sig != next_sig;
        self.dock.topo.layout = Arc::new(layout);
        if now_non_empty && (!self.dock.topo.fitted || was_empty || (geom_changed && !self.dock.topo.user_moved)) {
            let b = self.dock.topo.viewport.get();
            if f32::from(b.size.width) > 120.0 && f32::from(b.size.height) > 120.0 {
                self.topo_fit();
            } else {
                self.dock.topo.fitted = false;
            }
        }
    }

    pub(crate) fn topo_fit(&mut self) {
        let b = self.dock.topo.viewport.get();
        let raw_w = f32::from(b.size.width);
        let h = f32::from(b.size.height);
        if raw_w <= 120.0 || h <= 120.0 || self.dock.topo.layout.nodes.is_empty() {
            return;
        }
        let w = if self.dock.topo.selected.is_some() { (raw_w - QUICKLOOK_W).max(260.0) } else { raw_w };
        let l = &self.dock.topo.layout;
        let k = l.fitted_zoom(w, h);
        // 安全区与 TopoLayout::fitted_zoom 保持严格一致：左侧避开缩放控件，底部避开图例条
        let left_pad = 68.0;
        let right_pad = 36.0;
        let top_pad = 28.0;
        let bottom_pad = 58.0;
        let avail_w = (w - left_pad - right_pad).max(160.0);
        let avail_h = (h - top_pad - bottom_pad).max(160.0);
        self.dock.topo.zoom = k;
        self.dock.topo.pan_x = left_pad + (avail_w - l.width() * k) * 0.5 - l.min_x * k;
        self.dock.topo.pan_y = top_pad + (avail_h - l.height() * k) * 0.5 - l.min_y * k;
        self.dock.topo.fitted = true;
    }

    fn topo_zoom_by(&mut self, factor: f32, anchor_screen: Option<(f32, f32)>) {
        let b = self.dock.topo.viewport.get();
        let w = f32::from(b.size.width);
        let h = f32::from(b.size.height);
        let (ax, ay) = anchor_screen.unwrap_or((w * 0.5, h * 0.5));
        let old_k = self.dock.topo.zoom;
        let new_k = (old_k * factor).clamp(0.35, 2.0);
        if (new_k - old_k).abs() < 1e-4 {
            return;
        }
        self.dock.topo.pan_x = ax - ((ax - self.dock.topo.pan_x) * new_k) / old_k;
        self.dock.topo.pan_y = ay - ((ay - self.dock.topo.pan_y) * new_k) / old_k;
        self.dock.topo.zoom = new_k;
        self.dock.topo.fitted = true;
        self.dock.topo.user_moved = true;
    }

    /// 选中节点后确保其处于左侧可见画布内（不被右侧 QuickLook 与左上角缩放栏遮挡）
    fn topo_ensure_in_view(&mut self, node_id: &str) {
        let b = self.dock.topo.viewport.get();
        let vw = f32::from(b.size.width);
        let vh = f32::from(b.size.height);
        if vw <= 120.0 || vh <= 120.0 {
            return;
        }
        let Some(ln) = self.dock.topo.layout.nodes.iter().find(|n| n.node.id == node_id) else {
            return;
        };
        let left_margin = 72.0;
        let top_margin = 28.0;
        let right = (vw - QUICKLOOK_W - 28.0).max(left_margin + 120.0);
        let bottom = vh - 62.0;
        let k = self.dock.topo.zoom;
        let sx = self.dock.topo.pan_x + ln.x * k;
        let sy = self.dock.topo.pan_y + ln.y * k;
        let sw = ln.w * k;
        let sh = ln.h * k;
        if sx < left_margin {
            self.dock.topo.pan_x += left_margin - sx;
        } else if sx + sw > right {
            self.dock.topo.pan_x -= (sx + sw) - right;
        }
        if sy < top_margin {
            self.dock.topo.pan_y += top_margin - sy;
        } else if sy + sh > bottom {
            self.dock.topo.pan_y -= (sy + sh) - bottom;
        }
    }

    pub(crate) fn topo_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let split_h = crate::ui::SEARCH_H;
        let cur = self.dock.topo.filter;
        let show_infra = self.dock.topo.show_infra;
        let hidden_infra = self.dock.topo.hidden_infra;
        let probing = self.dock.topo.probing;

        let filter_pill = |id: &'static str, f: TopoFilter, label: &'static str| {
            let on = cur == f;
            div()
                .id(id)
                .h(px(split_h - 4.0))
                .px(px(10.0))
                .rounded(px(t::RADIUS_SM))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(t::TYPE_CAPTION))
                .when(on, |d| d.bg(c::accent_soft()).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                .when(!on, |d| d.text_color(c::muted()).hover(|s| s.bg(c::hover()).text_color(c::secondary())))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dock.topo.filter = f;
                    this.dock.topo.fitted = false;
                    this.dock.topo.user_moved = false;
                    this.topo_rebuild_layout();
                    this.topo_fit();
                    cx.notify();
                }))
        };

        let seg = div()
            .h(px(split_h))
            .px(px(2.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .glass(t::RADIUS_MD, GlassStyle::CONTROL)
            .child(filter_pill("topo-f-all", TopoFilter::All, "全部"))
            .child(filter_pill("topo-f-apps", TopoFilter::AppsOnly, "仅应用"))
            .child(filter_pill("topo-f-issues", TopoFilter::IssuesOnly, "仅异常"));

        let infra_label = if show_infra {
            "隐藏基础设施".to_string()
        } else if hidden_infra > 0 {
            format!("基础设施 (+{hidden_infra})")
        } else {
            "基础设施".to_string()
        };
        let infra_btn = div()
            .id("topo-infra-toggle")
            .h(px(split_h))
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .rounded(px(t::RADIUS_MD))
            .cursor_pointer()
            .text_size(px(t::TYPE_CAPTION))
            .when(show_infra, |d| d.border_1().border_color(c::accent().opacity(0.45)).bg(c::accent_soft()).text_color(c::text()))
            .when(!show_infra, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::muted()).hover(|s| s.text_color(c::text())))
            .child(icon(IconName::Server, 13.0, if show_infra { c::accent() } else { c::muted() }))
            .child(infra_label)
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.topo.show_infra = !this.dock.topo.show_infra;
                this.dock.topo.fitted = false;
                this.dock.topo.user_moved = false;
                this.topo_rebuild_layout();
                this.topo_fit();
                cx.notify();
            }));

        let refresh_btn = button_busy("topo-refresh", IconName::RefreshCw, "刷新", probing)
            .h(px(split_h))
            .on_click(cx.listener(|this, _, _, cx| {
                this.topo_refresh();
                cx.notify();
            }));

        vec![seg.into_any_element(), infra_btn.into_any_element(), refresh_btn.into_any_element()]
    }

    pub(crate) fn topo_subtitle(&self) -> String {
        let l = &self.dock.topo.layout;
        let nodes = l.nodes.len();
        let edges = l.edges.len();
        let issues = l.nodes.iter().filter(|n| n.node.health != TopoHealth::Ok).count();
        let mut parts = vec![format!("{nodes} 个服务"), format!("{edges} 条依赖")];
        if issues > 0 {
            parts.push(format!("{issues} 个需关注"));
        } else if nodes > 0 {
            parts.push("全部健康".into());
        }
        parts.join(" · ")
    }

    pub(crate) fn topo_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock.topo.layout.nodes.is_empty() {
            self.topo_rebuild_layout();
        }
        let layout = self.dock.topo.layout.clone();
        let pan_x = self.dock.topo.pan_x;
        let pan_y = self.dock.topo.pan_y;
        let zoom = self.dock.topo.zoom;
        let selected = self.dock.topo.selected.clone();
        let hover_node = self.dock.topo.hover_node.clone();
        let hover_edge = self.dock.topo.hover_edge.clone();
        let dragging = self.dock.topo.drag.is_some();
        let active_id = hover_node.as_deref().or(selected.as_deref());

        // 空状态
        if layout.nodes.is_empty() {
            let (title, hint) = match self.dock.topo.filter {
                TopoFilter::IssuesOnly => ("当前没有异常服务", "服务器上的服务均处于健康运行状态，切换到「全部」可查看完整架构拓扑"),
                TopoFilter::AppsOnly => ("还没有单机应用", "前往左侧「应用」页面创建单机应用后，这里会自动呈现多副本服务与依赖链路"),
                TopoFilter::All => ("暂无容器或服务", "服务器上还没有运行中的 Docker 容器或单机应用"),
            };
            return div()
                .flex_1()
                .min_h_0()
                .mx(px(-CONTENT_PAD))
                .border_t_1()
                .border_color(c::border())
                .bg(rgb(0x0D0C14))
                .flex()
                .items_center()
                .justify_center()
                .child(empty_state(IconName::Network, title, hint))
                .into_any_element();
        }

        // 1. 背景 Canvas：点阵底纹 + 虚线泳道外框 + 三次贝塞尔连线与箭头
        let vp_cell = self.dock.topo.viewport.clone();
        let fit_sched_cell = self.dock.topo.fit_scheduled.clone();
        let home_ent = cx.entity();
        let canvas_layout = layout.clone();
        let active_owned = active_id.map(str::to_string);
        let hover_edge_owned = hover_edge.clone();
        let need_initial_fit = !self.dock.topo.fitted;
        let user_moved = self.dock.topo.user_moved;

        let bg_canvas = gpui::canvas(
            |_, _, _| (),
            move |b, _, window, cx| {
                let prev = vp_cell.get();
                let resized = (f32::from(b.size.width) - f32::from(prev.size.width)).abs() > 1.0
                    || (f32::from(b.size.height) - f32::from(prev.size.height)).abs() > 1.0
                    || (f32::from(b.origin.x) - f32::from(prev.origin.x)).abs() > 1.0
                    || (f32::from(b.origin.y) - f32::from(prev.origin.y)).abs() > 1.0;
                if resized {
                    vp_cell.set(b);
                }
                let want_fit = (need_initial_fit || (resized && !user_moved))
                    && f32::from(b.size.width) > 120.0
                    && f32::from(b.size.height) > 120.0;
                if want_fit && !fit_sched_cell.get() {
                    fit_sched_cell.set(true);
                    let ent = home_ent.clone();
                    let sched = fit_sched_cell.clone();
                    window.defer(cx, move |_, cx| {
                        sched.set(false);
                        ent.update(cx, |this, cx| {
                            if !this.dock.topo.fitted || !this.dock.topo.user_moved {
                                this.topo_fit();
                                cx.notify();
                            }
                        });
                    });
                }

                let ox = f32::from(b.origin.x);
                let oy = f32::from(b.origin.y);
                let vw = f32::from(b.size.width);
                let vh = f32::from(b.size.height);

                // (a) 点阵底纹（随平移缩放同步移动，步距自动防过密；校验有限值防异常缩放死循环）
                if zoom.is_finite() && zoom > 0.05 && pan_x.is_finite() && pan_y.is_finite() && vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 && vw < 16384.0 && vh < 16384.0 {
                    let mut step = (24.0 * zoom).max(1.0);
                    while step < 14.0 {
                        step *= 2.0;
                    }
                    let start_x = pan_x.rem_euclid(step);
                    let start_y = pan_y.rem_euclid(step);
                    if start_x.is_finite() && start_y.is_finite() {
                        let dot_color = rgba(0x9A94E022);
                        let dot_sz = (1.6 * zoom.clamp(0.75, 1.2)).clamp(1.2, 2.0);
                        let mut y = start_y;
                        while y < vh {
                            let mut x = start_x;
                            while x < vw {
                                window.paint_quad(::gpui::fill(
                                    Bounds::new(point(px(ox + x), px(oy + y)), size(px(dot_sz), px(dot_sz))),
                                    dot_color,
                                ));
                                x += step;
                            }
                            y += step;
                        }
                    }
                }

                // (b) 泳道虚线外框
                for frame in &canvas_layout.frames {
                    paint_lane_frame(window, ox, oy, pan_x, pan_y, zoom, frame);
                }

                // (c) 三次贝塞尔依赖连线 + 填充箭头
                for le in &canvas_layout.edges {
                    let is_hovered = hover_edge_owned.as_deref() == Some(le.edge.id.as_str());
                    let is_related = match active_owned.as_deref() {
                        None => true,
                        Some(aid) => le.edge.from == aid || le.edge.to == aid,
                    };
                    paint_edge(window, ox, oy, pan_x, pan_y, zoom, le, is_hovered, is_related);
                }
            },
        )
        .absolute()
        .inset_0();

        // 2. 泳道顶栏（帧标题 + 健康圆点 + ready/total）
        let frame_headers: Vec<AnyElement> = layout
            .frames
            .iter()
            .map(|f| render_lane_header(f, pan_x, pan_y, zoom))
            .collect();

        // 3. 服务卡片 + 底部存储卷挂件
        let cards: Vec<AnyElement> = layout
            .nodes
            .iter()
            .enumerate()
            .map(|(i, ln)| {
                let is_sel = selected.as_deref() == Some(ln.node.id.as_str());
                let faded = match active_id {
                    None => false,
                    Some(aid) => {
                        aid != ln.node.id
                            && !layout
                                .edges
                                .iter()
                                .any(|e| (e.edge.from == aid && e.edge.to == ln.node.id) || (e.edge.to == aid && e.edge.from == ln.node.id))
                    }
                };
                self.render_service_card(i, ln, pan_x, pan_y, zoom, is_sel, faded, cx)
            })
            .collect();

        // 4. 悬停连线时的依据浮标
        let edge_tip: Option<AnyElement> = hover_edge
            .as_deref()
            .and_then(|eid| layout.edges.iter().find(|e| e.edge.id == eid))
            .map(|le| {
                let sx = pan_x + le.mid.x * zoom;
                let sy = pan_y + le.mid.y * zoom - 28.0;
                let tag = match le.edge.kind {
                    TopoEdgeKind::Declared => "已配置",
                    TopoEdgeKind::Inferred => "推断",
                };
                div()
                    .absolute()
                    .left(px((sx - 80.0).max(12.0)))
                    .top(px(sy.max(10.0)))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(c::dialog())
                    .border_1()
                    .border_color(c::border_strong())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(t::TYPE_MICRO))
                    .child(div().text_color(c::muted()).child(tag))
                    .child(div().text_color(c::text()).font_weight(FontWeight::MEDIUM).child(le.edge.evidence.clone()))
                    .into_any_element()
            });

        // 5. 左上角缩放控件 (+ / - / Fit)
        let zoom_ctrl = div()
            .absolute()
            .top(px(14.0))
            .left(px(14.0))
            .flex()
            .flex_col()
            .rounded(px(9.0))
            .overflow_hidden()
            .bg(c::dialog())
            .border_1()
            .border_color(c::dialog_border())
            .child(
                div()
                    .id("topo-zoom-in")
                    .size(px(30.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()))
                    .child(icon(IconName::Plus, 14.0, c::secondary()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.topo_zoom_by(1.2, None);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("topo-zoom-out")
                    .size(px(30.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()))
                    .child(icon(IconName::Minus, 14.0, c::secondary()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.topo_zoom_by(1.0 / 1.2, None);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("topo-zoom-fit")
                    .size(px(30.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()))
                    .child(icon(IconName::LayoutGrid, 13.0, c::secondary()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.topo.user_moved = false;
                        this.topo_fit();
                        cx.notify();
                    })),
            );

        // 6. 左下角紧凑图例条（实线 已配置 · 虚线 推断 · 缩放比例）
        let legend = div()
            .absolute()
            .bottom(px(14.0))
            .left(px(14.0))
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(9.0))
            .bg(c::dialog())
            .border_1()
            .border_color(c::dialog_border())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(14.0))
            .text_size(px(t::TYPE_MICRO))
            .text_color(c::muted())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().w(px(18.0)).h(px(1.5)).bg(c::secondary().opacity(0.75)))
                    .child("已配置"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0))
                            .child(div().w(px(5.0)).h(px(1.5)).bg(c::muted().opacity(0.8)))
                            .child(div().w(px(5.0)).h(px(1.5)).bg(c::muted().opacity(0.8)))
                            .child(div().w(px(4.0)).h(px(1.5)).bg(c::muted().opacity(0.8))),
                    )
                    .child("活跃连接 / 配置推断"),
            )
            .child(div().w(px(1.0)).h(px(12.0)).bg(c::line()))
            .child(div().text_color(c::secondary()).child(format!("{}%", (zoom * 100.0).round() as i32)));

        // 7. 右侧按需滑出 QuickLook 面板
        let quick_look: Option<AnyElement> = selected
            .as_deref()
            .and_then(|sid| layout.nodes.iter().find(|n| n.node.id == sid))
            .map(|ln| self.render_quick_look(&ln.node, &layout, cx));

        // 8. 装配交互式画布视口
        let canvas_view = div()
            .id("topo-viewport")
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .bg(rgb(0x0D0C14))
            .when(dragging, |d| d.cursor_grabbing())
            .when(!dragging, |d| d.cursor_grab())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.dock.topo.drag = Some(DragState {
                        start_mx: f32::from(ev.position.x),
                        start_my: f32::from(ev.position.y),
                        start_pan_x: this.dock.topo.pan_x,
                        start_pan_y: this.dock.topo.pan_y,
                        moved: false,
                    });
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                let mx = f32::from(ev.position.x);
                let my = f32::from(ev.position.y);
                if let Some(mut d) = this.dock.topo.drag {
                    let dx = mx - d.start_mx;
                    let dy = my - d.start_my;
                    if dx.abs() > 3.0 || dy.abs() > 3.0 {
                        d.moved = true;
                    }
                    this.dock.topo.pan_x = d.start_pan_x + dx;
                    this.dock.topo.pan_y = d.start_pan_y + dy;
                    this.dock.topo.drag = Some(d);
                    this.dock.topo.fitted = true;
                    if d.moved {
                        this.dock.topo.user_moved = true;
                    }
                    cx.notify();
                    return;
                }
                // 未拖拽且未悬停卡片时，做连线命中测试
                if this.dock.topo.hover_node.is_some() {
                    if this.dock.topo.hover_edge.take().is_some() {
                        cx.notify();
                    }
                    return;
                }
                let b = this.dock.topo.viewport.get();
                let lx = mx - f32::from(b.origin.x);
                let ly = my - f32::from(b.origin.y);
                let k = this.dock.topo.zoom.max(0.1);
                let gx = (lx - this.dock.topo.pan_x) / k;
                let gy = (ly - this.dock.topo.pan_y) / k;
                let hit = this.dock.topo.layout.hit_test_edge(gx, gy, 10.0 / k);
                if hit != this.dock.topo.hover_edge {
                    this.dock.topo.hover_edge = hit;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if let Some(d) = this.dock.topo.drag.take() {
                        if !d.moved && this.dock.topo.selected.is_some() {
                            this.dock.topo.selected = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.dock.topo.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Pixels(p) => f32::from(p.y),
                    ScrollDelta::Lines(l) => l.y * 28.0,
                };
                if dy.abs() < 0.01 {
                    return;
                }
                let b = this.dock.topo.viewport.get();
                let lx = f32::from(ev.position.x) - f32::from(b.origin.x);
                let ly = f32::from(ev.position.y) - f32::from(b.origin.y);
                let factor = (dy * 0.0022).exp();
                this.topo_zoom_by(factor, Some((lx, ly)));
                cx.notify();
            }))
            .child(bg_canvas)
            .children(frame_headers)
            .children(cards)
            .children(edge_tip)
            .child(zoom_ctrl)
            .child(legend);

        div()
            .flex_1()
            .min_h_0()
            .mx(px(-CONTENT_PAD))
            .relative()
            .border_t_1()
            .border_color(c::border())
            .flex()
            .flex_row()
            .child(canvas_view)
            .children(quick_look)
            .into_any_element()
    }

    // ---- 服务卡片 + 底部存储卷挂件 ----------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn render_service_card(
        &self,
        idx: usize,
        ln: &LaidNode,
        pan_x: f32,
        pan_y: f32,
        k: f32,
        selected: bool,
        faded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let n = &ln.node;
        let sx = pan_x + ln.x * k;
        let sy = pan_y + ln.y * k;
        let sw = ln.w * k;
        let card_h = CARD_H * k;
        let compact = k < 0.62;

        let (dot_col, status_col) = health_colors(n.health);
        let (tile_ic, tile_fg, tile_bg) = node_icon_style(n);

        let border_col = if selected {
            c::accent()
        } else if n.health == TopoHealth::Fail {
            c::danger().opacity(0.55)
        } else if n.health == TopoHealth::Warn {
            c::warn().opacity(0.45)
        } else {
            c::dialog_border()
        };

        let nid_hover = n.id.clone();
        let nid_click = n.id.clone();

        let main_card = div()
            .id(("topo-card", idx))
            .relative()
            .w(px(sw))
            .h(px(card_h))
            .p(px((9.0 * k).clamp(5.0, 11.0)))
            .rounded(px((9.0 * k).clamp(6.0, 11.0)))
            .bg(if selected { rgb(0x1C1A2D) } else { rgb(0x151420) })
            .border_1()
            .border_color(border_col)
            .cursor_pointer()
            .when(!selected, |d| d.hover(|s| s.bg(rgb(0x1B1929)).border_color(c::border_strong())))
            .flex()
            .flex_col()
            .justify_between()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(move |this, hovering, _, cx| {
                let target = if *hovering { Some(nid_hover.clone()) } else if this.dock.topo.hover_node.as_deref() == Some(nid_hover.as_str()) { None } else { return };
                if this.dock.topo.hover_node != target {
                    this.dock.topo.hover_node = target;
                    if this.dock.topo.hover_node.is_some() {
                        this.dock.topo.hover_edge = None;
                    }
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.dock.topo.selected.as_deref() == Some(nid_click.as_str()) {
                    this.dock.topo.selected = None;
                } else {
                    this.dock.topo.selected = Some(nid_click.clone());
                    this.topo_ensure_in_view(&nid_click);
                }
                cx.notify();
            }))
            // 顶部：图标 + 名称 / 域名或镜像 + 来源标签
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px((8.0 * k).clamp(5.0, 10.0)))
                    .child(
                        div()
                            .size(px((26.0 * k).clamp(18.0, 30.0)))
                            .flex_shrink_0()
                            .rounded(px((7.0 * k).clamp(4.0, 9.0)))
                            .bg(tile_bg)
                            .border_1()
                            .border_color(tile_fg.opacity(0.24))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(tile_ic, (13.5 * k).clamp(10.0, 15.0), tile_fg)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.5 * k))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0 * k))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px((13.0 * k).clamp(9.5, 15.0)))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c::text())
                                            .child(n.name.clone()),
                                    )
                                    .when(!compact, |d| {
                                        d.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(5.0 * k))
                                                .py(px(1.0 * k))
                                                .rounded(px(4.0 * k))
                                                .bg(c::idle_soft())
                                                .text_size(px((9.5 * k).clamp(8.0, 11.0)))
                                                .text_color(c::muted())
                                                .child(n.kind.tag()),
                                        )
                                    }),
                            )
                            .when(!compact && !n.subtitle.is_empty(), |d| {
                                d.child(
                                    div()
                                        .truncate()
                                        .text_size(px((10.5 * k).clamp(8.0, 12.0)))
                                        .text_color(c::muted())
                                        .child(n.subtitle.clone()),
                                )
                            }),
                    ),
            )
            // 中部（按需）：简洁异常原因徽标
            .when_some((!compact).then_some(n.issue.as_ref()).flatten(), |d, issue| {
                let is_fail = n.health == TopoHealth::Fail;
                let col = if is_fail { c::danger() } else { c::warn() };
                d.child(
                    div()
                        .mt(px(2.0 * k))
                        .px(px(6.0 * k))
                        .py(px(2.0 * k))
                        .rounded(px(5.0 * k))
                        .bg(col.opacity(0.14))
                        .border_1()
                        .border_color(col.opacity(0.28))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0 * k))
                        .child(icon(IconName::TriangleAlert, (10.5 * k).clamp(8.5, 12.0), col))
                        .child(div().flex_1().min_w_0().truncate().text_size(px((10.0 * k).clamp(8.0, 11.5))).text_color(col).child(issue.clone())),
                )
            })
            // 底部：状态圆点 + 状态文案 + 副本比 ready/desired
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0 * k))
                    .child(div().size(px((6.5 * k).clamp(5.0, 8.0))).rounded_full().bg(dot_col))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px((11.0 * k).clamp(8.5, 13.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(status_col)
                            .child(n.status_word.clone()),
                    )
                    .when(n.desired > 0, |d| {
                        d.child(
                            div()
                                .text_size(px((11.0 * k).clamp(8.5, 13.0)))
                                .text_color(c::muted())
                                .child(format!("{}/{}", n.ready, n.desired)),
                        )
                    }),
            );

        // 底部存储卷挂件（紧贴在主卡片下方，向内缩进 8px，呈现抽屉抽条层次感）
        let vol_chips: Vec<AnyElement> = if compact {
            Vec::new()
        } else {
            n.volumes
                .iter()
                .map(|v| {
                    let right_txt = v.size.clone().unwrap_or_else(|| v.target.clone());
                    div()
                        .mx(px(8.0 * k))
                        .h(px(VOL_H * k))
                        .px(px(8.0 * k))
                        .rounded_b(px((8.0 * k).clamp(5.0, 10.0)))
                        .bg(rgb(0x11101B))
                        .border_1()
                        .border_t_0()
                        .border_color(c::dialog_border())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0 * k))
                        .child(icon(IconName::HardDrive, (11.0 * k).clamp(9.0, 13.0), c::ghost()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px((10.0 * k).clamp(8.0, 11.5)))
                                .text_color(c::muted())
                                .child(v.name.clone()),
                        )
                        .child(
                            div()
                                .max_w(px(74.0 * k))
                                .truncate()
                                .text_size(px((9.5 * k).clamp(8.0, 11.0)))
                                .text_color(c::ghost())
                                .child(right_txt),
                        )
                        .into_any_element()
                })
                .collect()
        };

        div()
            .absolute()
            .left(px(sx))
            .top(px(sy))
            .w(px(sw))
            .flex()
            .flex_col()
            .when(faded, |d| d.opacity(0.42))
            .child(main_card)
            .children(vol_chips)
            .into_any_element()
    }

    // ---- 右侧按需滑出 QuickLook 面板 --------------------------------------------

    fn render_quick_look(&self, node: &TopoNode, layout: &TopoLayout, cx: &mut Context<Self>) -> AnyElement {
        let (dot_col, status_col) = health_colors(node.health);
        let (tile_ic, tile_fg, tile_bg) = node_icon_style(node);
        let first_ct = node.replicas.first().cloned();

        // 计算上游与下游连接
        let mut upstream: Vec<(&LaidEdge, Option<&TopoNode>)> = Vec::new();
        let mut downstream: Vec<(&LaidEdge, Option<&TopoNode>)> = Vec::new();
        for le in &layout.edges {
            if le.edge.to == node.id {
                let other = layout.nodes.iter().find(|n| n.node.id == le.edge.from).map(|n| &n.node);
                upstream.push((le, other));
            } else if le.edge.from == node.id {
                let other = layout.nodes.iter().find(|n| n.node.id == le.edge.to).map(|n| &n.node);
                downstream.push((le, other));
            }
        }

        // 主操作按钮组
        let mut action_row = div().flex().flex_row().items_center().gap(px(8.0));
        match &node.kind {
            TopoKind::AppService { app_id, svc_name } => {
                let aid = app_id.clone();
                let sn = svc_name.clone();
                action_row = action_row.child(
                    div()
                        .id("topo-ql-open-app")
                        .flex_1()
                        .h(px(32.0))
                        .px(px(12.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::accent())
                        .hover(|s| s.opacity(0.9))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .text_size(px(t::TYPE_CONTROL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c::on_accent())
                        .child(icon(IconName::ExternalLink, 13.0, c::on_accent()))
                        .child("在「应用」中管理")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apps_open_by_id(&aid, Some(&sn), window, cx);
                        })),
                );
            }
            TopoKind::Database { .. } => {
                action_row = action_row.child(
                    div()
                        .id("topo-ql-open-db")
                        .flex_1()
                        .h(px(32.0))
                        .px(px(12.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::accent())
                        .hover(|s| s.opacity(0.9))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .text_size(px(t::TYPE_CONTROL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c::on_accent())
                        .child(icon(IconName::Database, 13.0, c::on_accent()))
                        .child("打开「数据库」")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Database;
                            cx.notify();
                        })),
                );
            }
            _ => {
                if let Some(ref ct) = first_ct {
                    let cn = ct.name.clone();
                    let run = ct.running();
                    action_row = action_row.child(
                        div()
                            .id("topo-ql-logs")
                            .flex_1()
                            .h(px(32.0))
                            .px(px(12.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::accent())
                            .hover(|s| s.opacity(0.9))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .text_size(px(t::TYPE_CONTROL))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c::on_accent())
                            .child(icon(IconName::ScrollText, 13.0, c::on_accent()))
                            .child("查看日志")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ct_open(cn.clone(), run, CtTab::Logs, window, cx);
                            })),
                    );
                }
            }
        }
        if let Some(ref ct) = first_ct {
            let cn_term = ct.name.clone();
            let run_term = ct.running();
            let cn_rst = ct.name.clone();
            action_row = action_row
                .child(
                    div()
                        .id("topo-ql-term")
                        .size(px(32.0))
                        .rounded(px(t::RADIUS_MD))
                        .glass(t::RADIUS_MD, GlassStyle::CONTROL)
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::SquareTerminal, 14.0, c::secondary()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.ct_open(cn_term.clone(), run_term, CtTab::Term, window, cx);
                        })),
                )
                .child(
                    div()
                        .id("topo-ql-restart")
                        .size(px(32.0))
                        .rounded(px(t::RADIUS_MD))
                        .glass(t::RADIUS_MD, GlassStyle::CONTROL)
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::RotateCw, 14.0, c::secondary()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dock_act(Action::Restart(cn_rst.clone()), cx);
                        })),
                );
        }

        // 区块工具
        let sec_title = |title: &'static str, count: Option<usize>| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .mb(px(8.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::muted()).child(title))
                .when_some(count, |d, n| {
                    d.child(div().px(px(5.0)).py(px(0.5)).rounded_full().bg(c::idle_soft()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(n.to_string()))
                })
        };

        // 副本列表
        let replica_rows: Vec<AnyElement> = node
            .replicas
            .iter()
            .enumerate()
            .map(|(i, rep)| {
                let r_dot = if !rep.running() {
                    c::ghost()
                } else if rep.oom_killed || rep.health == "unhealthy" {
                    c::danger()
                } else {
                    c::online()
                };
                let cn_l = rep.name.clone();
                let cn_t = rep.name.clone();
                let cn_f = rep.name.clone();
                let run = rep.running();
                let mini_btn = |id: (&'static str, usize), ic: IconName| {
                    div()
                        .id(id)
                        .size(px(24.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .child(icon(ic, 12.5, c::muted()))
                };
                div()
                    .py(px(6.0))
                    .px(px(8.0))
                    .rounded(px(7.0))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(div().size(px(6.0)).rounded_full().bg(r_dot))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(rep.name.clone()))
                            .when(rep.restarts > 0, |d| {
                                d.child(div().text_size(px(t::TYPE_MICRO)).text_color(if rep.restarts >= 5 { c::warn() } else { c::muted() }).child(format!("↻ {}", rep.restarts)))
                            })
                            .child(mini_btn(("topo-rep-log", i), IconName::ScrollText).on_click(cx.listener(move |this, _, window, cx| this.ct_open(cn_l.clone(), run, CtTab::Logs, window, cx))))
                            .child(mini_btn(("topo-rep-term", i), IconName::SquareTerminal).on_click(cx.listener(move |this, _, window, cx| this.ct_open(cn_t.clone(), run, CtTab::Term, window, cx))))
                            .child(mini_btn(("topo-rep-file", i), IconName::FolderOpen).on_click(cx.listener(move |this, _, window, cx| this.ct_open(cn_f.clone(), run, CtTab::Files, window, cx)))),
                    )
                    .child(
                        div()
                            .pl(px(13.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::muted())
                            .child(div().flex_1().min_w_0().truncate().child(rep.status.clone()))
                            .when_some(rep.cpu, |d, cpu| d.child(format!("{cpu:.1}%")))
                            .when_some(rep.mem.filter(|m| *m > 0), |d, mem| d.child(format!("{} MB", mem / (1024 * 1024)))),
                    )
                    .into_any_element()
            })
            .collect();

        // 依赖关系行渲染器（点击直接跳转到目标节点）
        let render_dep_rows = |items: Vec<(&LaidEdge, Option<&TopoNode>)>, outgoing: bool, id_prefix: &'static str, cx: &mut Context<Self>| -> Vec<AnyElement> {
            items
                .into_iter()
                .enumerate()
                .map(|(i, (le, other))| {
                    let arrow = if outgoing { IconName::ArrowRight } else { IconName::ArrowLeft };
                    let (target_name, target_id, target_dot) = match other {
                        Some(o) => (o.name.clone(), Some(o.id.clone()), health_colors(o.health).0),
                        None => (if outgoing { le.edge.to.clone() } else { le.edge.from.clone() }, None, c::ghost()),
                    };
                    let inferred = le.edge.kind == TopoEdgeKind::Inferred;
                    div()
                        .id((id_prefix, i))
                        .py(px(6.0))
                        .px(px(8.0))
                        .rounded(px(7.0))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::line())
                        .when(target_id.is_some(), |d| d.cursor_pointer().hover(|s| s.bg(c::field_hover()).border_color(c::border_strong())))
                        .when_some(target_id, |d, tid| {
                            d.on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.topo.selected = Some(tid.clone());
                                this.topo_ensure_in_view(&tid);
                                cx.notify();
                            }))
                        })
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon(arrow, 12.0, c::muted()))
                                .child(div().size(px(6.0)).rounded_full().bg(target_dot))
                                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(target_name))
                                .when(inferred, |d| {
                                    d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(4.0)).bg(c::idle_soft()).text_size(px(9.5)).text_color(c::muted()).child("推断"))
                                }),
                        )
                        .child(div().pl(px(18.0)).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).truncate().child(le.edge.evidence.clone()))
                        .into_any_element()
                })
                .collect()
        };

        let up_rows = render_dep_rows(upstream, false, "topo-up", cx);
        let down_rows = render_dep_rows(downstream, true, "topo-down", cx);

        div()
            .id("topo-quicklook")
            .w(px(QUICKLOOK_W))
            .flex_shrink_0()
            .h_full()
            .bg(c::drawer())
            .border_l_1()
            .border_color(c::dialog_border())
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // 抽屉顶栏
            .child(
                div()
                    .p(px(16.0))
                    .border_b_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .size(px(36.0))
                                    .flex_shrink_0()
                                    .rounded(px(9.0))
                                    .bg(tile_bg)
                                    .border_1()
                                    .border_color(tile_fg.opacity(0.28))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(tile_ic, 18.0, tile_fg)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(div().truncate().text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::BOLD).text_color(c::text()).child(node.name.clone()))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .child(div().size(px(6.5)).rounded_full().bg(dot_col))
                                                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(status_col).child(format!("{} ({}/{})", node.status_word, node.ready, node.desired))),
                                            )
                                            .child(div().px(px(6.0)).py(px(1.0)).rounded(px(4.0)).bg(c::idle_soft()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(node.lane.label()))
                                            .child(div().px(px(6.0)).py(px(1.0)).rounded(px(4.0)).bg(c::idle_soft()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(node.kind.tag())),
                                    ),
                            )
                            .child(
                                div()
                                    .id("topo-ql-close")
                                    .size(px(26.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c::hover()))
                                    .child(icon(IconName::X, 14.0, c::muted()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.topo.selected = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(!node.image.is_empty(), |d| {
                        d.child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).truncate().child(format!("镜像：{}", node.image)))
                    })
                    .when_some(node.issue.as_ref(), |d, issue| {
                        let col = if node.health == TopoHealth::Fail { c::danger() } else { c::warn() };
                        d.child(
                            div()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(col.opacity(0.12))
                                .border_1()
                                .border_color(col.opacity(0.32))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(icon(IconName::TriangleAlert, 14.0, col))
                                .child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(col).child(issue.clone())),
                        )
                    })
                    .child(action_row),
            )
            // 可滚动内容体
            .child(
                div()
                    .id("topo-ql-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    // 副本 / 容器列表
                    .child(
                        div()
                            .p(px(16.0))
                            .border_b_1()
                            .border_color(c::line())
                            .flex()
                            .flex_col()
                            .child(sec_title("运行实例 / 副本", Some(node.replicas.len())))
                            .when(replica_rows.is_empty(), |d| d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("暂无容器实例")))
                            .when(!replica_rows.is_empty(), |d| d.child(div().flex().flex_col().gap(px(6.0)).children(replica_rows))),
                    )
                    // 域名与端口
                    .when(!node.domains.is_empty() || !node.host_ports.is_empty(), |d| {
                        d.child(
                            div()
                                .p(px(16.0))
                                .border_b_1()
                                .border_color(c::line())
                                .flex()
                                .flex_col()
                                .child(sec_title("访问入口", None))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .children(node.domains.iter().map(|dom| {
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.0))
                                                .text_size(px(t::TYPE_CAPTION))
                                                .text_color(c::text())
                                                .child(icon(IconName::Globe, 12.5, c::accent()))
                                                .child(dom.clone())
                                        }))
                                        .children(node.host_ports.iter().map(|hp| {
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.0))
                                                .text_size(px(t::TYPE_CAPTION))
                                                .text_color(c::secondary())
                                                .child(icon(IconName::Network, 12.5, c::muted()))
                                                .child(format!("宿主机端口 {hp}"))
                                        })),
                                ),
                        )
                    })
                    // 上游调用
                    .child(
                        div()
                            .p(px(16.0))
                            .border_b_1()
                            .border_color(c::line())
                            .flex()
                            .flex_col()
                            .child(sec_title("上游来源", Some(up_rows.len())))
                            .when(up_rows.is_empty(), |d| d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("无上游调用方")))
                            .when(!up_rows.is_empty(), |d| d.child(div().flex().flex_col().gap(px(6.0)).children(up_rows))),
                    )
                    // 下游依赖
                    .child(
                        div()
                            .p(px(16.0))
                            .border_b_1()
                            .border_color(c::line())
                            .flex()
                            .flex_col()
                            .child(sec_title("下游依赖", Some(down_rows.len())))
                            .when(down_rows.is_empty(), |d| d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("未检测到下游依赖")))
                            .when(!down_rows.is_empty(), |d| d.child(div().flex().flex_col().gap(px(6.0)).children(down_rows))),
                    )
                    // 挂载卷与网络
                    .when(!node.volumes.is_empty() || !node.networks.is_empty(), |d| {
                        d.child(
                            div()
                                .p(px(16.0))
                                .flex()
                                .flex_col()
                                .gap(px(10.0))
                                .when(!node.volumes.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(sec_title("持久化挂载", Some(node.volumes.len())))
                                            .child(div().flex().flex_col().gap(px(5.0)).children(node.volumes.iter().map(|v| {
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .text_size(px(t::TYPE_MICRO))
                                                    .child(icon(IconName::HardDrive, 12.0, c::muted()))
                                                    .child(div().text_color(c::text()).child(v.name.clone()))
                                                    .child(div().flex_1().min_w_0().truncate().text_color(c::ghost()).child(format!("→ {}", v.target)))
                                                    .when_some(v.size.as_ref(), |d, sz| d.child(div().text_color(c::secondary()).child(sz.clone())))
                                            }))),
                                    )
                                })
                                .when(!node.networks.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(sec_title("所属网络", Some(node.networks.len())))
                                            .child(div().flex().flex_row().flex_wrap().gap(px(6.0)).children(node.networks.iter().map(|net| {
                                                div()
                                                    .px(px(7.0))
                                                    .py(px(2.5))
                                                    .rounded(px(5.0))
                                                    .bg(c::field())
                                                    .border_1()
                                                    .border_color(c::line())
                                                    .text_size(px(t::TYPE_MICRO))
                                                    .text_color(c::secondary())
                                                    .child(net.clone())
                                            }))),
                                    )
                                }),
                        )
                    }),
            )
            .into_any_element()
    }
}

// ---- 泳道顶栏 & Canvas 绘制函数 -----------------------------------------------

fn render_lane_header(f: &LaneFrame, pan_x: f32, pan_y: f32, k: f32) -> AnyElement {
    let sx = pan_x + f.x * k;
    let sy = pan_y + f.y * k;
    let sw = f.w * k;
    let sh = FRAME_HEAD * k;
    let (dot_col, _) = health_colors(f.health);
    div()
        .absolute()
        .left(px(sx))
        .top(px(sy))
        .w(px(sw))
        .h(px(sh))
        .px(px((12.0 * k).clamp(6.0, 14.0)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0 * k))
        .child(
            div()
                .text_size(px((11.5 * k).clamp(8.5, 13.0)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c::muted())
                .child(f.lane.label()),
        )
        .when(k >= 0.65, |d| {
            d.child(
                div()
                    .text_size(px((10.0 * k).clamp(8.0, 11.5)))
                    .text_color(c::ghost())
                    .child(f.lane.sub_en()),
            )
        })
        .child(div().flex_1())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0 * k))
                .child(div().size(px((6.0 * k).clamp(4.5, 7.5))).rounded_full().bg(dot_col))
                .child(
                    div()
                        .text_size(px((10.5 * k).clamp(8.0, 12.0)))
                        .text_color(c::muted())
                        .child(format!("{}/{}", f.ready, f.total)),
                ),
        )
        .into_any_element()
}

fn health_colors(h: TopoHealth) -> (Rgba, Rgba) {
    match h {
        TopoHealth::Ok => (c::online(), c::secondary()),
        TopoHealth::Warn => (c::warn(), c::warn()),
        TopoHealth::Fail => (c::danger(), c::danger()),
        TopoHealth::Stopped => (c::ghost(), c::muted()),
    }
}

fn node_icon_style(n: &TopoNode) -> (IconName, Rgba, Rgba) {
    match &n.kind {
        TopoKind::Database { .. } => (IconName::Database, c::net(), c::net().opacity(0.14)),
        TopoKind::AppService { .. } => match n.lane {
            TopoLane::Web => (IconName::Globe, c::accent(), c::accent_soft()),
            TopoLane::Data => (IconName::Database, c::net(), c::net().opacity(0.14)),
            _ => (IconName::Layers, c::accent(), c::accent_soft()),
        },
        _ => match n.lane {
            TopoLane::Web => (IconName::Globe, c::accent(), c::accent_soft()),
            TopoLane::Internal => (IconName::Box, c::cpu(), c::cpu().opacity(0.14)),
            TopoLane::Worker => (IconName::Cpu, c::mem(), c::mem().opacity(0.14)),
            TopoLane::Data => (IconName::Database, c::net(), c::net().opacity(0.14)),
        },
    }
}

/// 在画布上绘制圆角虚线泳道外框
fn paint_lane_frame(window: &mut Window, ox: f32, oy: f32, pan_x: f32, pan_y: f32, k: f32, f: &LaneFrame) {
    let x = ox + pan_x + f.x * k;
    let y = oy + pan_y + f.y * k;
    let w = f.w * k;
    let h = f.h * k;
    let r = (14.0 * k).clamp(6.0, 18.0).min(w * 0.5).min(h * 0.5);

    // 淡底色面板
    window.paint_quad(
        ::gpui::fill(Bounds::new(point(px(x), px(y)), size(px(w), px(h))), rgba(0x16152452))
            .corner_radii(::gpui::Corners::all(px(r))),
    );

    // 采样圆角矩形周长并绘制克制虚线边框
    let pts = sample_rounded_rect(x, y, w, h, r);
    paint_dashed_polyline(window, &pts, 1.0, (5.5 * k).clamp(3.0, 7.0), (4.5 * k).clamp(2.5, 6.0), rgba(0x9A94E030));
}

fn sample_rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<Point<Pixels>> {
    let mut pts = Vec::with_capacity(48);
    let arc_steps = 5;
    let push_arc = |pts: &mut Vec<Point<Pixels>>, cx: f32, cy: f32, a0: f32, a1: f32| {
        for i in 0..=arc_steps {
            let a = a0 + (a1 - a0) * (i as f32 / arc_steps as f32);
            pts.push(point(px(cx + r * a.cos()), px(cy + r * a.sin())));
        }
    };
    let pi = std::f32::consts::PI;
    push_arc(&mut pts, x + w - r, y + r, -pi * 0.5, 0.0);
    push_arc(&mut pts, x + w - r, y + h - r, 0.0, pi * 0.5);
    push_arc(&mut pts, x + r, y + h - r, pi * 0.5, pi);
    push_arc(&mut pts, x + r, y + r, pi, pi * 1.5);
    if let Some(&first) = pts.first() {
        pts.push(first);
    }
    pts
}

/// 绘制单条三次贝塞尔依赖连线与终点填充箭头
fn paint_edge(
    window: &mut Window,
    ox: f32,
    oy: f32,
    pan_x: f32,
    pan_y: f32,
    k: f32,
    le: &LaidEdge,
    hovered: bool,
    related: bool,
) {
    let raw_pts = topo::sample_segs(&le.segs, 22);
    if raw_pts.len() < 2 {
        return;
    }
    let to_screen = |p: Pt| point(px(ox + pan_x + p.x * k), px(oy + pan_y + p.y * k));
    let pts: Vec<Point<Pixels>> = raw_pts.into_iter().map(to_screen).collect();

    let alpha = if hovered {
        1.0
    } else if related {
        0.72
    } else {
        0.16
    };
    let color = if hovered {
        c::accent().opacity(alpha)
    } else if le.edge.kind == TopoEdgeKind::Declared {
        c::secondary().opacity(alpha * 0.85)
    } else {
        c::muted().opacity(alpha * 0.85)
    };
    let stroke_w = if hovered { (2.2 * k).clamp(1.6, 2.8) } else { (1.45 * k).clamp(1.0, 2.0) };

    match le.edge.kind {
        TopoEdgeKind::Declared => {
            let mut pb = PathBuilder::stroke(px(stroke_w));
            pb.move_to(pts[0]);
            for &p in &pts[1..] {
                pb.line_to(p);
            }
            if let Ok(path) = pb.build() {
                window.paint_path(path, color);
            }
        }
        TopoEdgeKind::Inferred => {
            paint_dashed_polyline(window, &pts, stroke_w, (5.5 * k).clamp(3.0, 7.0), (4.5 * k).clamp(2.5, 6.0), color);
        }
    }

    // 终点三角形填充箭头
    let tip = to_screen(le.end);
    let (dx, dy) = le.end_dir;
    let len = (6.5 * k).clamp(4.0, 8.5);
    let half_w = (3.4 * k).clamp(2.2, 4.6);
    let bx = f32::from(tip.x) - dx * len;
    let by = f32::from(tip.y) - dy * len;
    let nx = -dy;
    let ny = dx;
    let mut arrow = PathBuilder::fill();
    arrow.move_to(tip);
    arrow.line_to(point(px(bx + nx * half_w), px(by + ny * half_w)));
    arrow.line_to(point(px(bx - nx * half_w), px(by - ny * half_w)));
    arrow.close();
    if let Ok(path) = arrow.build() {
        window.paint_path(path, color);
    }
}

/// 将折线按真实弧长拆分为若干实线子段（供绘制与单测复用）。
/// 采用显式状态机 (`drawing`, `rem`)，彻底避免 `f32` `dist % period` 在 ULP 边界处
/// 产生 `step < ULP(dist)` 导致的死循环与 `PathBuilder` 无限内存增长。
fn build_dashed_runs(pts: &[(f32, f32)], dash: f32, gap: f32) -> Vec<Vec<(f32, f32)>> {
    const MAX_STEPS: usize = 16_384;
    if pts.len() < 2 || !dash.is_finite() || !gap.is_finite() || dash < 0.5 || gap < 0.5 {
        return Vec::new();
    }
    let mut runs: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let mut drawing = true;
    let mut rem = dash;
    let mut steps = 0usize;

    for seg in pts.windows(2) {
        let (x0, y0) = seg[0];
        let (x1, y1) = seg[1];
        if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
            continue;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let seg_len = (dx * dx + dy * dy).sqrt();
        if !seg_len.is_finite() || seg_len <= 1e-3 || seg_len > 1_000_000.0 {
            continue;
        }

        let mut t = 0.0f32;
        while t < seg_len && steps < MAX_STEPS {
            steps += 1;
            let left = seg_len - t;
            if rem <= left {
                let next_t = t + rem;
                if drawing {
                    let f0 = t / seg_len;
                    let f1 = (next_t / seg_len).min(1.0);
                    if cur.is_empty() {
                        cur.push((x0 + dx * f0, y0 + dy * f0));
                    }
                    cur.push((x0 + dx * f1, y0 + dy * f1));
                    if cur.len() >= 2 {
                        runs.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                if next_t <= t {
                    break;
                }
                t = next_t;
                drawing = !drawing;
                rem = if drawing { dash } else { gap };
            } else {
                if drawing {
                    let f0 = t / seg_len;
                    if cur.is_empty() {
                        cur.push((x0 + dx * f0, y0 + dy * f0));
                    }
                    cur.push((x1, y1));
                }
                rem -= left;
                break;
            }
        }
        if steps >= MAX_STEPS {
            break;
        }
    }
    if cur.len() >= 2 {
        runs.push(cur);
    }
    runs
}

/// 沿折线按真实弧长步进绘制平滑虚线
fn paint_dashed_polyline(window: &mut Window, pts: &[Point<Pixels>], stroke_w: f32, dash: f32, gap: f32, color: Rgba) {
    if pts.len() < 2 || !stroke_w.is_finite() || stroke_w <= 0.0 {
        return;
    }
    let raw: Vec<(f32, f32)> = pts.iter().map(|p| (f32::from(p.x), f32::from(p.y))).collect();
    for run in build_dashed_runs(&raw, dash, gap) {
        if run.len() < 2 {
            continue;
        }
        let mut pb = PathBuilder::stroke(px(stroke_w));
        pb.move_to(point(px(run[0].0), px(run[0].1)));
        for &(x, y) in &run[1..] {
            pb.line_to(point(px(x), px(y)));
        }
        if let Ok(path) = pb.build() {
            window.paint_path(path, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_dashed_runs, sample_rounded_rect};

    #[test]
    fn dashed_runs_never_infinite_loop_on_f32_ulp_boundaries() {
        // 复现此前 dist % period 在 f32 ULP 边界卡死的真实圆角矩形泳道框尺寸与多种缩放比例
        for k in [0.45f32, 0.73, 0.87, 0.9999, 1.0, 1.05, 1.37] {
            let pts: Vec<(f32, f32)> = sample_rounded_rect(120.0, 80.0, 520.0 * k, 640.0 * k, (14.0 * k).clamp(6.0, 18.0))
                .into_iter()
                .map(|p| (f32::from(p.x), f32::from(p.y)))
                .collect();
            let dash = (5.5 * k).clamp(3.0, 7.0);
            let gap = (4.5 * k).clamp(2.5, 6.0);
            let runs = build_dashed_runs(&pts, dash, gap);
            assert!(!runs.is_empty());
            assert!(runs.len() < 1000, "unexpected dash count {} at k={}", runs.len(), k);
        }
        // 极端退化输入（NaN / Inf / 极小步长）必须安全返回
        assert!(build_dashed_runs(&[(0.0, 0.0), (f32::NAN, 10.0)], 5.5, 4.5).is_empty());
        assert!(build_dashed_runs(&[(0.0, 0.0), (f32::INFINITY, 0.0)], 5.5, 4.5).is_empty());
        assert!(build_dashed_runs(&[(0.0, 0.0), (100.0, 0.0)], 0.0, 4.5).is_empty());
    }
}

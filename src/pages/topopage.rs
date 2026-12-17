//! 全新 Zeabur 风格横向 4 泳道因果拓扑页面（`Page::Topology`）。
//!
//! 视觉与交互原则：
//! - 克制、清晰的工程画布：深墨点阵底 + 4 条虚线泳道框（`Web → Internal → Worker → Data`）+ 紧凑统一的服务卡片与底部存储卷挂件；
//! - 诚实的连线置信度：实线（已配置反代 / 显式网络 / 同栈声明）vs 虚线（环境变量引用 / 共享桥接网络推断），悬停连线弹出依据气泡；
//! - 聚焦高亮：悬停或选中任意节点时，无关节点与连线自动柔化淡出，上下游链路一目了然；
//! - 按需 `QuickLook` 抽屉：平时保持 100% 画布视野，点击卡片右侧滑出 380px 面板查看副本、上下游与直达操作（应用详情 / 日志 / 终端 / 文件 / 重启）。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::gpui::{Bounds, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point, ScrollDelta, ScrollEvent, point, size};

use super::super::*;
use crate::i18n::{is_en, tr};
use crate::pages::ctpanel::CtTab;
use crate::topo::{
    self, FRAME_HEAD, LaidEdge, LaidNode, LaneFrame, Pt, TopoEdgeKind, TopoFilter, TopoHealth, TopoKind, TopoLane, TopoLayout, TopoNode, TopoProbe, VOL_H,
};

const PROBE_TTL: Duration = Duration::from_secs(6);
const HOVER_PROBE_TTL: Duration = Duration::from_secs(1);
const TRAFFIC_HISTORY_LEN: usize = 20;

#[derive(Clone, Copy, Debug)]
struct DragState {
    start_mx: f32,
    start_my: f32,
    start_pan_x: f32,
    start_pan_y: f32,
    moved: bool,
}

#[derive(Clone, Copy, Debug)]
struct EdgeAnimState {
    /// 经过快升慢降低通缓冲后的视觉流量强度 `[0.0, 1.0]`
    intensity: f32,
    /// 单调累积的流光相位（避免流速随流量变化时产生光斑跳变或倒流）
    phase: f32,
}

pub(crate) struct TopoUi {
    pub probe: TopoProbe,
    pub probing: bool,
    pub probe_started_at: Option<Instant>,
    pub probed_at: Option<Instant>,
    /// 悬停连线时的 1 秒高频轻量流量探针状态
    pub traffic_probing: bool,
    pub traffic_probe_started_at: Option<Instant>,
    pub traffic_probed_at: Option<Instant>,
    /// 直达拓扑页且尚未访问过「网站」页时，由拓扑页按需拉取的站点缓存
    pub web_cache: Option<crate::web::WebState>,
    pub web_loading: bool,
    pub web_started_at: Option<Instant>,
    pub filter: TopoFilter,
    /// 是否显示已停止的容器/服务节点（默认 false，隐藏已停止节点保持画布清爽）
    pub show_stopped: bool,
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
    /// 连线流动动画起始时间
    anim_epoch: Instant,
    /// 录屏序列模式下的固定帧时间(秒,None = 实时时钟)
    pub(crate) anim_override: Option<f32>,
    /// 上一次采样时各边的累计字节 `(total, tx, rx)`（用于计算两次探针之间的真实字节吞吐速率）
    prev_edge_bytes: HashMap<(String, String), (u64, u64, u64)>,
    prev_probe_ts: Option<Instant>,
    prev_helper_ts_ms: u64,
    /// 平滑后的各边实时速率（总/上行/下行 bytes/sec）
    live_rates: HashMap<(String, String), topo::EdgeRateSnapshot>,
    /// 各边最近 `TRAFFIC_HISTORY_LEN` 次采样的总吞吐速率（供悬浮卡片实时趋势柱状图使用）
    edge_history: HashMap<(String, String), VecDeque<f64>>,
    /// 每条边的逐帧视觉缓冲状态（平滑强度 + 连续相位积分器）
    edge_anim: Rc<RefCell<HashMap<(String, String), EdgeAnimState>>>,
    /// 上一帧绘制时间戳（用于计算帧间隔 dt）
    last_frame_at: Rc<Cell<Instant>>,
}

impl TopoUi {
    pub(crate) fn layout(&self) -> &Arc<TopoLayout> {
        &self.layout
    }
}

impl Default for TopoUi {
    fn default() -> Self {
        Self {
            probe: TopoProbe::default(),
            probing: false,
            probe_started_at: None,
            probed_at: None,
            traffic_probing: false,
            traffic_probe_started_at: None,
            traffic_probed_at: None,
            web_cache: None,
            web_loading: false,
            web_started_at: None,
            filter: TopoFilter::All,
            show_stopped: false,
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
            anim_epoch: Instant::now(),
            anim_override: None,
            prev_edge_bytes: HashMap::new(),
            prev_probe_ts: None,
            prev_helper_ts_ms: 0,
            live_rates: HashMap::new(),
            edge_history: HashMap::new(),
            edge_anim: Rc::new(RefCell::new(HashMap::new())),
            last_frame_at: Rc::new(Cell::new(Instant::now())),
        }
    }
}

impl Home {
    pub(crate) fn topo_reset(&mut self) {
        let vp = self.dock.topo.viewport.clone();
        self.dock.topo = TopoUi { viewport: vp, ..Default::default() };
    }

    /// 触发一次只读深度探针（同时按需补齐应用与网站数据，确保直达拓扑页也有完整关系）
    pub(crate) fn topo_set_anim_override(&mut self, t: Option<f32>) {
        self.dock.topo.anim_override = t;
    }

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

    pub(crate) fn topo_due(&self) -> bool {
        if self.page != Page::Topology {
            return false;
        }
        if self.dock.topo.hover_edge.is_some()
            && self.dock.topo.probe.loaded
            && !self.dock.topo.traffic_probing
            && self.dock.topo.traffic_probed_at.is_none_or(|t| t.elapsed() >= HOVER_PROBE_TTL)
        {
            return true;
        }
        !self.dock.topo.probing && self.dock.topo.probed_at.is_none_or(|t| t.elapsed() >= PROBE_TTL)
    }

    pub(crate) fn topo_sync(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        if self.page != Page::Topology {
            return;
        }
        // 超时兜底，防止偶发 SSH 中断导致刷新图标一直旋转或轻量探针卡死
        if self.dock.topo.probing && self.dock.topo.probe_started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.topo.probing = false;
            self.dock.topo.probe_started_at = None;
        }
        if self.dock.topo.web_loading && self.dock.topo.web_started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.topo.web_loading = false;
            self.dock.topo.web_started_at = None;
        }
        if self.dock.topo.traffic_probing && self.dock.topo.traffic_probe_started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(10)) {
            self.dock.topo.traffic_probing = false;
            self.dock.topo.traffic_probe_started_at = None;
        }
        // 拉取探针、按需网站与轻量流量探针结果
        let mut probe_updated = false;
        let mut web_updated = false;
        let mut traffic_updated = false;
        let ready = if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            if let Some(res) = d.db_take("topo-probe") {
                self.dock.topo.probing = false;
                self.dock.topo.probe_started_at = None;
                self.dock.topo.probed_at = Some(Instant::now());
                if let Ok(out) = res {
                    self.dock.topo.probe = topo::parse_probe(&out);
                    probe_updated = true;
                }
            }
            if let Some(res) = d.db_take("topo-web") {
                self.dock.topo.web_loading = false;
                self.dock.topo.web_started_at = None;
                if let Ok(out) = res {
                    self.dock.topo.web_cache = Some(crate::web::parse_state(&out));
                    web_updated = true;
                }
            }
            if let Some(res) = d.db_take("topo-traffic") {
                self.dock.topo.traffic_probing = false;
                self.dock.topo.traffic_probe_started_at = None;
                self.dock.topo.traffic_probed_at = Some(Instant::now());
                if let Ok(out) = res {
                    if topo::merge_traffic_probe(&mut self.dock.topo.probe, &out) {
                        traffic_updated = true;
                    }
                }
            }
            d.status() == docker::Status::Ready
        } else {
            false
        };
        if probe_updated || traffic_updated {
            self.topo_update_live_rates();
        }
        // 首次进入或超过 TTL 时自动刷新一次只读探针（需等连接 Ready）
        let due = (self.demo || ready) && !self.dock.topo.probing && self.dock.topo.probed_at.is_none_or(|t| t.elapsed() >= PROBE_TTL);
        if due {
            self.topo_refresh();
        }
        // 悬停连线时按 1s 频率发起静默轻量流量采样（或演示模式自然波动）
        let hover_traffic_due = self.dock.topo.hover_edge.is_some()
            && self.dock.topo.probe.loaded
            && !self.dock.topo.traffic_probing
            && !self.dock.topo.probing
            && self.dock.topo.traffic_probed_at.is_none_or(|t| t.elapsed() >= HOVER_PROBE_TTL);
        if hover_traffic_due {
            if self.demo {
                self.topo_demo_tick_hover_traffic();
                traffic_updated = true;
            } else if ready {
                if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
                    self.dock.topo.traffic_probing = true;
                    self.dock.topo.traffic_probe_started_at = Some(Instant::now());
                    d.root_run_quiet("topo-traffic", topo::traffic_probe_script(), 8);
                }
            }
        }
        // 仅流量更新时原地刷新连线流量，跳过布局重算以避免画面与卡片抖动
        if traffic_updated && !probe_updated && !web_updated && !self.dock.topo.layout.nodes.is_empty() {
            self.topo_refresh_layout_traffic();
        } else {
            self.topo_rebuild_layout();
        }
    }

    fn push_edge_history(history: &mut HashMap<(String, String), VecDeque<f64>>, key: (String, String), bps: f64) {
        let q = history.entry(key).or_insert_with(|| VecDeque::with_capacity(TRAFFIC_HISTORY_LEN));
        if q.len() >= TRAFFIC_HISTORY_LEN {
            q.pop_front();
        }
        q.push_back(if bps.is_finite() && bps > 0.0 { bps } else { 0.0 });
    }

    fn smooth_rate(cur: u64, prev: u64, old_bps: f64, dt_secs: f64) -> f64 {
        if cur > prev {
            let inst_bps = (cur - prev) as f64 / dt_secs;
            if old_bps > 1.0 {
                inst_bps * 0.45 + old_bps * 0.55
            } else {
                inst_bps
            }
        } else if old_bps > 1.0 {
            let decayed = old_bps * 0.72;
            if decayed >= 1.0 { decayed } else { 0.0 }
        } else {
            0.0
        }
    }

    /// 结合上次探针的累计字节快照，计算本次采样窗口内每条边的真实实时吞吐速率（总/上行/下行 bytes/sec）
    fn topo_update_live_rates(&mut self) {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let g = topo::build_graph(
            &self.dock.snap,
            &self.dock.apps.snap,
            web,
            &self.dock.topo.probe,
            TopoFilter::All,
        );
        let now = Instant::now();
        let cur_ts_ms = self.dock.topo.probe.ts_ms;
        let dt_secs = if cur_ts_ms > self.dock.topo.prev_helper_ts_ms && self.dock.topo.prev_helper_ts_ms > 0 {
            ((cur_ts_ms - self.dock.topo.prev_helper_ts_ms) as f64 / 1000.0).clamp(0.5, 120.0)
        } else if let Some(prev_t) = self.dock.topo.prev_probe_ts {
            prev_t.elapsed().as_secs_f64().clamp(0.5, 120.0)
        } else {
            0.0
        };

        let mut next_bytes: HashMap<(String, String), (u64, u64, u64)> = HashMap::new();
        for e in &g.edges {
            let key = (e.from.clone(), e.to.clone());
            let cur_total = e.traffic.total_bytes;
            let cur_tx = e.traffic.tx_bytes;
            let cur_rx = e.traffic.rx_bytes;
            if dt_secs > 0.0 {
                if let Some(&(prev_total, prev_tx, prev_rx)) = self.dock.topo.prev_edge_bytes.get(&key) {
                    let old = self.dock.topo.live_rates.get(&key).copied().unwrap_or_default();
                    let total_bps = Self::smooth_rate(cur_total, prev_total, old.total_bps, dt_secs);
                    let tx_bps = Self::smooth_rate(cur_tx, prev_tx, old.tx_bps, dt_secs);
                    let rx_bps = Self::smooth_rate(cur_rx, prev_rx, old.rx_bps, dt_secs);
                    if total_bps >= 1.0 || tx_bps >= 1.0 || rx_bps >= 1.0 {
                        self.dock.topo.live_rates.insert(
                            key.clone(),
                            topo::EdgeRateSnapshot {
                                total_bps,
                                tx_bps,
                                rx_bps,
                            },
                        );
                    } else {
                        self.dock.topo.live_rates.remove(&key);
                    }
                }
            }
            let live_total = self.dock.topo.live_rates.get(&key).map(|r| r.total_bps).unwrap_or(0.0);
            let final_bps = live_total.max(e.traffic.bytes_per_sec);
            Self::push_edge_history(&mut self.dock.topo.edge_history, key.clone(), final_bps);
            if cur_total > 0 || cur_tx > 0 || cur_rx > 0 {
                next_bytes.insert(key, (cur_total, cur_tx, cur_rx));
            }
        }
        self.dock.topo.prev_edge_bytes = next_bytes;
        self.dock.topo.prev_probe_ts = Some(now);
        self.dock.topo.prev_helper_ts_ms = cur_ts_ms;
    }

    fn topo_apply_demo_traffic(&self, g: &mut topo::TopoGraph) {
        // 演示模式注入典型多档真实感流量，便于预览束状光纤的疏密层次与悬浮实时速度卡片
        for (idx, e) in g.edges.iter_mut().enumerate() {
            let key = (e.from.clone(), e.to.clone());
            if e.kind == TopoEdgeKind::Declared && !e.traffic.has_signal() {
                match idx % 4 {
                    0 => {
                        e.traffic.reqs_per_min = 340;
                        e.traffic.bytes_per_sec = 2.4 * 1024.0 * 1024.0;
                        e.traffic.tx_bytes_per_sec = 0.8 * 1024.0 * 1024.0;
                        e.traffic.rx_bytes_per_sec = 1.6 * 1024.0 * 1024.0;
                        e.traffic.total_bytes = 486 * 1024 * 1024;
                        e.traffic.active_conns = 12;
                        e.traffic.rtt_ms = Some(1.4);
                    }
                    1 => {
                        e.traffic.reqs_per_min = 68;
                        e.traffic.bytes_per_sec = 320.0 * 1024.0;
                        e.traffic.tx_bytes_per_sec = 110.0 * 1024.0;
                        e.traffic.rx_bytes_per_sec = 210.0 * 1024.0;
                        e.traffic.total_bytes = 64 * 1024 * 1024;
                        e.traffic.active_conns = 6;
                        e.traffic.rtt_ms = Some(0.8);
                    }
                    2 => {
                        e.traffic.bytes_per_sec = 42.0 * 1024.0;
                        e.traffic.tx_bytes_per_sec = 16.0 * 1024.0;
                        e.traffic.rx_bytes_per_sec = 26.0 * 1024.0;
                        e.traffic.total_bytes = 12 * 1024 * 1024;
                        e.traffic.active_conns = 3;
                        e.traffic.rtt_ms = Some(0.4);
                    }
                    _ => {
                        e.traffic.bytes_per_sec = 6.4 * 1024.0;
                        e.traffic.tx_bytes_per_sec = 2.4 * 1024.0;
                        e.traffic.rx_bytes_per_sec = 4.0 * 1024.0;
                        e.traffic.total_bytes = 2 * 1024 * 1024;
                        e.traffic.active_conns = 1;
                        e.traffic.rtt_ms = Some(0.3);
                    }
                }
            }
            if let Some(rate) = self.dock.topo.live_rates.get(&key) {
                if rate.total_bps.is_finite() && rate.total_bps > 0.0 {
                    e.traffic.bytes_per_sec = rate.total_bps;
                }
                if rate.tx_bps.is_finite() && rate.tx_bps > 0.0 {
                    e.traffic.tx_bytes_per_sec = rate.tx_bps;
                }
                if rate.rx_bps.is_finite() && rate.rx_bps > 0.0 {
                    e.traffic.rx_bytes_per_sec = rate.rx_bps;
                }
            }
            e.traffic.recompute_intensity();
        }
    }

    /// 演示模式下的 1s 悬浮流量自然波动更新
    fn topo_demo_tick_hover_traffic(&mut self) {
        self.dock.topo.traffic_probed_at = Some(Instant::now());
        let Some(eid) = self.dock.topo.hover_edge.as_deref() else {
            return;
        };
        let Some((idx, le)) = self
            .dock
            .topo
            .layout
            .edges
            .iter()
            .enumerate()
            .find(|(_, e)| e.edge.id == eid)
        else {
            return;
        };
        let key = (le.edge.from.clone(), le.edge.to.clone());
        let base_bps = match idx % 4 {
            0 => 2.4 * 1024.0 * 1024.0,
            1 => 320.0 * 1024.0,
            2 => 42.0 * 1024.0,
            _ => 6.4 * 1024.0,
        };
        let t = self.dock.topo.anim_epoch.elapsed().as_secs_f64();
        let phase = idx as f64 * 1.13;
        let factor = (1.0 + 0.16 * (t * 0.85 + phase).sin() + 0.08 * (t * 2.1 + phase * 0.7).cos()).clamp(0.65, 1.35);
        let total_bps = (base_bps * factor).max(256.0);
        let tx_ratio = (0.34 + 0.07 * (t * 0.65 + phase).cos()).clamp(0.2, 0.5);
        let tx_bps = total_bps * tx_ratio;
        let rx_bps = (total_bps - tx_bps).max(0.0);
        self.dock.topo.live_rates.insert(
            key.clone(),
            topo::EdgeRateSnapshot {
                total_bps,
                tx_bps,
                rx_bps,
            },
        );
        Self::push_edge_history(&mut self.dock.topo.edge_history, key, total_bps);
    }

    /// 原地刷新已有布局中每条连线的 `traffic`，不重跑 `layout_graph()` 以避免画面与卡片抖动
    fn topo_refresh_layout_traffic(&mut self) {
        if self.dock.topo.layout.edges.is_empty() {
            return;
        }
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let mut g = if self.demo {
            topo::demo_graph(self.dock.topo.filter)
        } else {
            topo::build_graph(
                &self.dock.snap,
                &self.dock.apps.snap,
                web,
                &self.dock.topo.probe,
                self.dock.topo.filter,
            )
        };
        if !self.dock.topo.show_stopped {
            g.nodes.retain(|n| n.health != TopoHealth::Stopped);
            let keep: std::collections::HashSet<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
            g.edges.retain(|e| keep.contains(e.from.as_str()) && keep.contains(e.to.as_str()));
        }
        topo::apply_edge_rates(&mut g, &self.dock.topo.live_rates);
        if self.demo {
            self.topo_apply_demo_traffic(&mut g);
        }
        let traffic_by_key: HashMap<(String, String), topo::EdgeTraffic> = g
            .edges
            .into_iter()
            .map(|e| ((e.from, e.to), e.traffic))
            .collect();
        let mut next = (*self.dock.topo.layout).clone();
        for le in &mut next.edges {
            let key = (le.edge.from.clone(), le.edge.to.clone());
            if let Some(tr) = traffic_by_key.get(&key) {
                le.edge.traffic = tr.clone();
            }
        }
        self.dock.topo.layout = Arc::new(next);
    }

    fn topo_rebuild_layout(&mut self) {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let mut g = if self.demo {
            topo::demo_graph(self.dock.topo.filter)
        } else {
            topo::build_graph(
                &self.dock.snap,
                &self.dock.apps.snap,
                web,
                &self.dock.topo.probe,
                self.dock.topo.filter,
            )
        };
        if !self.dock.topo.show_stopped {
            g.nodes.retain(|n| n.health != TopoHealth::Stopped);
            let keep: std::collections::HashSet<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
            g.edges.retain(|e| keep.contains(e.from.as_str()) && keep.contains(e.to.as_str()));
        }
        topo::apply_edge_rates(&mut g, &self.dock.topo.live_rates);
        if self.demo {
            self.topo_apply_demo_traffic(&mut g);
        }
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
        let w = f32::from(b.size.width);
        let h = f32::from(b.size.height);
        if w <= 120.0 || h <= 120.0 || self.dock.topo.layout.nodes.is_empty() {
            return;
        }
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

    pub(crate) fn topo_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let split_h = crate::ui::SEARCH_H;
        let cur = self.dock.topo.filter;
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
                .when(on, |d| d.bg(c::seg_active()).border_1().border_color(c::border()).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                .when(!on, |d| d.border_1().border_color(gpui_kit::transparent_black()).text_color(c::muted()).hover(|s| s.bg(c::hover()).text_color(c::secondary())))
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
            .child(filter_pill("topo-f-all", TopoFilter::All, tr("全部", "All")))
            .child(filter_pill("topo-f-apps", TopoFilter::AppsOnly, tr("仅应用", "Apps")))
            .child(filter_pill("topo-f-issues", TopoFilter::IssuesOnly, tr("仅异常", "Issues")));

        let show_stopped = self.dock.topo.show_stopped;
        let stopped_btn = div()
            .id("topo-show-stopped")
            .h(px(split_h))
            .px(px(10.0))
            .glass(t::RADIUS_MD, GlassStyle::CONTROL)
            .when(show_stopped, |d| d.border_color(c::accent().opacity(0.6)).bg(c::accent_soft()))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .cursor_pointer()
            .hover(|s| if show_stopped { s } else { s.bg(c::hover()) })
            .text_size(px(t::TYPE_CAPTION))
            .text_color(if show_stopped { c::text() } else { c::muted() })
            .child(div().size(px(5.5)).rounded_full().bg(if show_stopped { c::accent() } else { c::ghost() }))
            .child(tr("显示已停止", "Show stopped"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.topo.show_stopped = !this.dock.topo.show_stopped;
                this.dock.topo.user_moved = false;
                this.topo_rebuild_layout();
                this.topo_fit();
                cx.notify();
            }));

        let refresh_btn = button_busy("topo-refresh", IconName::RefreshCw, tr("刷新", "Refresh"), probing)
            .h(px(split_h))
            .on_click(cx.listener(|this, _, _, cx| {
                this.topo_refresh();
                cx.notify();
            }));

        vec![seg.into_any_element(), stopped_btn.into_any_element(), refresh_btn.into_any_element()]
    }

    pub(crate) fn topo_subtitle(&self) -> String {
        let l = &self.dock.topo.layout;
        let nodes = l.nodes.len();
        let edges = l.edges.len();
        let issues = l.nodes.iter().filter(|n| n.node.health != TopoHealth::Ok).count();
        let mut parts = if is_en() {
            vec![
                if nodes == 1 { "1 service".into() } else { format!("{nodes} services") },
                if edges == 1 { "1 dependency".into() } else { format!("{edges} dependencies") },
            ]
        } else {
            vec![format!("{nodes} 个服务"), format!("{edges} 条依赖")]
        };
        if issues > 0 {
            parts.push(if is_en() {
                if issues == 1 { "1 issue".into() } else { format!("{issues} issues") }
            } else {
                format!("{issues} 个需关注")
            });
        } else if nodes > 0 {
            parts.push(tr("全部健康", "All healthy").into());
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
                TopoFilter::IssuesOnly => (
                    tr("当前没有异常服务", "No unhealthy services"),
                    tr("服务器上的服务均处于健康运行状态，切换到「全部」可查看完整架构拓扑", "All services on this server are running normally. Switch to \"All\" to view the full topology."),
                ),
                TopoFilter::AppsOnly => (
                    tr("还没有单机应用", "No apps yet"),
                    tr("前往左侧「应用」页面创建单机应用后，这里会自动呈现多副本服务与依赖链路", "Create an app in the Apps page to see multi-replica services and dependencies here."),
                ),
                TopoFilter::All => (
                    tr("暂无容器或服务", "No containers or services"),
                    tr("服务器上还没有运行中的 Docker 容器或单机应用", "There are no running Docker containers or apps on this server."),
                ),
            };
            return div()
                .flex_1()
                .min_h_0()
                .mx(px(-CONTENT_PAD))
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
        let anim_epoch = self.dock.topo.anim_epoch;
        let anim_override = self.dock.topo.anim_override;
        let edge_anim_cell = self.dock.topo.edge_anim.clone();
        let last_frame_cell = self.dock.topo.last_frame_at.clone();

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
                let now = Instant::now();
                let dt = if anim_override.is_some() {
                    1.0 / 30.0
                } else {
                    now.saturating_duration_since(last_frame_cell.get()).as_secs_f32().clamp(0.0, 0.08)
                };
                last_frame_cell.set(now);
                let elapsed_s = anim_override.unwrap_or_else(|| anim_epoch.elapsed().as_secs_f32());

                // (a) 泳道虚线外框（背景直接透出全局点阵 backdrop，与页头无缝衔接）
                for frame in &canvas_layout.frames {
                    paint_lane_frame(window, ox, oy, pan_x, pan_y, zoom, frame);
                }

                // (b) 三次贝塞尔科技感束状光纤连线（快升慢降视觉缓冲 + 连续相位积分 + 无阶跃丝滑分叉/收拢）
                let edge_count = canvas_layout.edges.len();
                let mut anim_map = edge_anim_cell.borrow_mut();
                for (ei, le) in canvas_layout.edges.iter().enumerate() {
                    let is_hovered = hover_edge_owned.as_deref() == Some(le.edge.id.as_str());
                    let is_related = match active_owned.as_deref() {
                        None => true,
                        Some(aid) => le.edge.from == aid || le.edge.to == aid,
                    };
                    let key = (le.edge.from.clone(), le.edge.to.clone());
                    let target_intensity = le.edge.traffic.intensity.clamp(0.0, 1.0);
                    let st = anim_map.entry(key).or_insert_with(|| EdgeAnimState {
                        intensity: target_intensity,
                        phase: (ei as f32 * 0.31).fract(),
                    });
                    // 快升慢降指数低通滤波：上涨 1.6s 平滑撑开，回落 6.0s 从容余温衰减
                    let tau = if target_intensity > st.intensity { 1.6 } else { 6.0 };
                    let blend = if dt > 0.0 { 1.0 - (-dt / tau).exp() } else { 0.0 };
                    st.intensity = (st.intensity + (target_intensity - st.intensity) * blend).clamp(0.0, 1.0);
                    // 按实际字节吞吐量分档映射流速，拉大 1 KB/s 与 MB/s 级流量的体感差距：
                    // 空闲(<512B/s): 0.07 | 1KB/s: ~0.12 | 10KB/s: ~0.18 | 100KB/s: ~0.28 | 1MB/s: ~0.46 | 10MB/s+: ~0.78
                    let bps = le.edge.traffic.bytes_per_sec;
                    let rate_speed = if bps < 512.0 {
                        0.07 + st.intensity * 0.04
                    } else if bps < 10.0 * 1024.0 {
                        let t = ((bps - 512.0) / (10.0 * 1024.0 - 512.0)) as f32;
                        0.11 + t * 0.07
                    } else if bps < 512.0 * 1024.0 {
                        let t = ((bps.log10() - 4.0) / (5.71 - 4.0)).clamp(0.0, 1.0) as f32;
                        0.18 + t * 0.20
                    } else if bps < 10.0 * 1024.0 * 1024.0 {
                        let t = ((bps.log10() - 5.71) / (7.0 - 5.71)).clamp(0.0, 1.0) as f32;
                        0.38 + t * 0.28
                    } else {
                        let t = ((bps.log10() - 7.0) / 1.5).clamp(0.0, 1.0) as f32;
                        0.66 + t * 0.24
                    };
                    let hover_boost = if is_hovered { 1.25 } else { 1.0 };
                    let speed = rate_speed * hover_boost;
                    st.phase = (st.phase + dt * speed).rem_euclid(10_000.0);
                    let vis_intensity = st.intensity;
                    let base_phase = st.phase;

                    let src = canvas_layout.nodes.iter().find(|n| n.node.id == le.edge.from).map(|n| &n.node);
                    let dst = canvas_layout.nodes.iter().find(|n| n.node.id == le.edge.to).map(|n| &n.node);
                    let fiber_col = edge_fiber_color(src, dst, le.edge.traffic.err_5xx > 0, is_hovered);
                    paint_edge(
                        window,
                        ox,
                        oy,
                        pan_x,
                        pan_y,
                        zoom,
                        le,
                        ei,
                        edge_count,
                        elapsed_s,
                        vis_intensity,
                        base_phase,
                        fiber_col,
                        is_hovered,
                        is_related,
                    );
                }
                drop(anim_map);

                // 拓扑页有连线时持续驱动平滑帧动画（窗口失焦也保持流动，切页即停止）
                if !canvas_layout.edges.is_empty() {
                    window.request_animation_frame();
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

        // 4. 悬停连线时的实时速度卡片（含视口边界避让 + 20 点迷你趋势柱状图）
        let vp_bounds = self.dock.topo.viewport.get();
        let vp_w = f32::from(vp_bounds.size.width);
        let vp_h = f32::from(vp_bounds.size.height);
        let edge_tip: Option<AnyElement> = hover_edge
            .as_deref()
            .and_then(|eid| layout.edges.iter().find(|e| e.edge.id == eid))
            .map(|le| {
                const TIP_W: f32 = 372.0;
                const TIP_EST_H: f32 = 196.0;
                let sx = pan_x + le.mid.x * zoom;
                let sy = pan_y + le.mid.y * zoom;
                let tip_x = if vp_w > TIP_W + 24.0 {
                    (sx - TIP_W * 0.5).clamp(12.0, vp_w - TIP_W - 12.0)
                } else {
                    12.0
                };
                let above_y = sy - TIP_EST_H - 16.0;
                let raw_y = if above_y >= 12.0 { above_y } else { sy + 16.0 };
                let tip_y = if vp_h > TIP_EST_H + 24.0 {
                    raw_y.clamp(12.0, vp_h - TIP_EST_H - 12.0)
                } else {
                    12.0
                };

                let from_name = layout
                    .nodes
                    .iter()
                    .find(|n| n.node.id == le.edge.from)
                    .map(|n| n.node.name.as_str())
                    .unwrap_or(le.edge.from.as_str());
                let to_name = layout
                    .nodes
                    .iter()
                    .find(|n| n.node.id == le.edge.to)
                    .map(|n| n.node.name.as_str())
                    .unwrap_or(le.edge.to.as_str());
                let title = format!("{from_name} → {to_name}");
                let tag = match le.edge.kind {
                    TopoEdgeKind::Declared => tr("已配置", "Configured"),
                    TopoEdgeKind::Inferred => tr("推断", "Inferred"),
                };
                let traffic = &le.edge.traffic;
                let has_err = traffic.err_5xx > 0;
                let status_col = if has_err { c::warn() } else { c::online() };

                let main_speed = if traffic.bytes_per_sec >= 1.0 {
                    topo::format_bps(traffic.bytes_per_sec)
                } else {
                    "0 B/s".to_string()
                };
                let dir_speed = if traffic.tx_bytes_per_sec > 0.0 || traffic.rx_bytes_per_sec > 0.0 {
                    format!(
                        "↑ {} · ↓ {}",
                        topo::format_bps(traffic.tx_bytes_per_sec),
                        topo::format_bps(traffic.rx_bytes_per_sec)
                    )
                } else {
                    "↑ 0 B/s · ↓ 0 B/s".to_string()
                };

                // 准备 20 根实时趋势柱（不足 20 个左侧补 0）
                let key = (le.edge.from.clone(), le.edge.to.clone());
                let mut samples = [0.0f64; TRAFFIC_HISTORY_LEN];
                if let Some(hist) = self.dock.topo.edge_history.get(&key) {
                    let take = hist.len().min(TRAFFIC_HISTORY_LEN);
                    let start = TRAFFIC_HISTORY_LEN - take;
                    for (offset, &v) in hist.iter().rev().take(take).rev().enumerate() {
                        samples[start + offset] = v;
                    }
                } else if traffic.bytes_per_sec > 0.0 {
                    samples[TRAFFIC_HISTORY_LEN - 1] = traffic.bytes_per_sec;
                }
                let peak = samples.iter().copied().fold(0.0f64, f64::max).max(1024.0);
                let bar_base_col = if has_err { c::warn() } else { rgb(0x9E95FF) };
                let spark_bars: Vec<AnyElement> = samples
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let ratio = (v / peak).clamp(0.0, 1.0) as f32;
                        let h = (ratio * 34.0).clamp(2.0, 34.0);
                        let alpha = 0.30 + (i as f32 / (TRAFFIC_HISTORY_LEN - 1) as f32) * 0.65;
                        div()
                            .flex_1()
                            .h(px(h))
                            .rounded_t(px(1.5))
                            .bg(bar_base_col.opacity(alpha))
                            .into_any_element()
                    })
                    .collect();

                // 关键指标行（始终显示当前活跃连接数，避免 0 连接时整行隐藏）
                let mut metrics: Vec<AnyElement> = Vec::new();
                metrics.push(
                    div()
                        .text_color(if traffic.active_conns > 0 { c::text() } else { c::muted() })
                        .child(if is_en() {
                            if traffic.active_conns == 1 { "1 conn".to_string() } else { format!("{} conns", traffic.active_conns) }
                        } else {
                            format!("{} 条连接", traffic.active_conns)
                        })
                        .into_any_element(),
                );
                if let Some(ms) = traffic.rtt_ms {
                    metrics.push(div().child(format!("RTT {}", topo::format_rtt_ms(ms))).into_any_element());
                }
                if traffic.total_bytes > 0 {
                    let short = topo::format_bytes_short(traffic.total_bytes);
                    metrics.push(div().child(if is_en() { format!("Total {short}") } else { format!("累计 {short}") }).into_any_element());
                }
                if traffic.reqs_per_min > 0 {
                    metrics.push(div().child(format!("{} req/min", traffic.reqs_per_min)).into_any_element());
                }
                if traffic.err_5xx > 0 {
                    metrics.push(
                        div()
                            .text_color(c::warn())
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("{}×5xx", traffic.err_5xx))
                            .into_any_element(),
                    );
                }

                div()
                    .absolute()
                    .left(px(tip_x))
                    .top(px(tip_y))
                    .w(px(TIP_W))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(c::dialog())
                    .border_1()
                    .border_color(if has_err { c::warn().opacity(0.6) } else { c::border_strong() })
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    // 第 1 行：头部（源 → 目标 + 置信度标签 + 实时状态点）
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(t::TYPE_CONTROL))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c::text())
                                    .child(title),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(c::idle_soft())
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::muted())
                                            .child(tag),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(div().size(px(6.0)).rounded_full().bg(status_col))
                                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(status_col).child(tr("实时", "Live"))),
                                    ),
                            ),
                    )
                    // 第 2 行：主速度 + 20 根实时趋势柱状图
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_end()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(t::TYPE_TITLE))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c::text())
                                            .child(main_speed),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::muted())
                                            .child(dir_speed),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(104.0))
                                    .h(px(34.0))
                                    .flex()
                                    .flex_row()
                                    .items_end()
                                    .gap(px(2.0))
                                    .flex_shrink_0()
                                    .children(spark_bars),
                            ),
                    )
                    // 第 3 行：细分隔线 + 关键指标行
                    .child(div().h(px(1.0)).bg(c::line()))
                    .when(!metrics.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(8.0))
                                .gap_y(px(3.0))
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::secondary())
                                .children(metrics),
                        )
                    })
                    // 第 3.5 行：Nginx → 应用 HTTP 延迟分布（Avg / P50 / P95）、状态码分布（2xx/3xx/4xx/5xx + 均包）与慢请求
                    .children({
                        let mut http_rows: Vec<AnyElement> = Vec::new();
                        if traffic.avg_ms.is_some() || traffic.p50_ms.is_some() || traffic.p95_ms.is_some() {
                            let p95_col = match traffic.p95_ms {
                                Some(v) if v >= 1500 => c::danger(),
                                Some(v) if v >= 500 => c::warn(),
                                _ => c::text(),
                            };
                            let mut row = div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(t::TYPE_MICRO))
                                .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(tr("延迟", "Lat")));
                            if let Some(v) = traffic.avg_ms {
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .text_color(c::secondary())
                                        .child(format!("Avg {}", topo::format_latency_ms(v))),
                                );
                            }
                            if let Some(v) = traffic.p50_ms {
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .text_color(c::secondary())
                                        .child(format!("P50 {}", topo::format_latency_ms(v))),
                                );
                            }
                            if let Some(v) = traffic.p95_ms {
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p95_col)
                                        .child(format!("P95 {}", topo::format_latency_ms(v))),
                                );
                            }
                            http_rows.push(row.into_any_element());
                        }
                        let total_http = traffic.s2xx + traffic.s3xx + traffic.s4xx + traffic.err_5xx;
                        if total_http > 0 {
                            let mut row = div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(8.0))
                                .gap_y(px(2.0))
                                .text_size(px(t::TYPE_MICRO))
                                .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(tr("状态", "Status")));
                            if traffic.s2xx > 0 {
                                row = row.child(div().font_family(MONO).text_color(c::online()).child(format!("2xx {}", traffic.s2xx)));
                            }
                            if traffic.s3xx > 0 {
                                row = row.child(div().font_family(MONO).text_color(c::muted()).child(format!("3xx {}", traffic.s3xx)));
                            }
                            if traffic.s4xx > 0 {
                                row = row.child(div().font_family(MONO).text_color(c::warn()).child(format!("4xx {}", traffic.s4xx)));
                            }
                            if traffic.err_5xx > 0 {
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c::danger())
                                        .child(format!("5xx {}", traffic.err_5xx)),
                                );
                            }
                            if traffic.total_bytes > 0 {
                                let avg_bytes = traffic.total_bytes / (total_http as u64).max(1);
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .text_color(c::ghost())
                                        .child(if is_en() { format!("Avg {}", topo::format_bytes_short(avg_bytes)) } else { format!("均包 {}", topo::format_bytes_short(avg_bytes)) }),
                                );
                            }
                            if traffic.long_reqs > 0 {
                                row = row.child(
                                    div()
                                        .font_family(MONO)
                                        .text_color(c::ghost())
                                        .child(if is_en() { format!("{} long-poll", traffic.long_reqs) } else { format!("含 {} 长轮询", traffic.long_reqs) }),
                                );
                            }
                            http_rows.push(row.into_any_element());
                        }
                        if let (Some(max_ms), Some(slow)) = (traffic.max_ms.filter(|&m| m >= 300), traffic.slow_req.as_ref()) {
                            let slow_col = if max_ms >= 1500 { c::danger() } else { c::warn() };
                            http_rows.push(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .text_size(px(t::TYPE_MICRO))
                                    .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(tr("最慢", "Slow")))
                                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_color(c::secondary()).child(slow.clone()))
                                    .child(div().flex_shrink_0().font_family(MONO).text_color(slow_col).child(topo::format_latency_ms(max_ms)))
                                    .into_any_element(),
                            );
                        }
                        // 数据库 / TCP 链路细项（仅在非 HTTP 反代链路或存在 DB 指标时展示）
                        let is_db_edge = traffic.db_name.is_some()
                            || traffic.db_active.is_some()
                            || traffic.db_pool_max > 0
                            || traffic.db_hit_permille.is_some();
                        if is_db_edge || (total_http == 0 && (traffic.tx_bytes > 0 || traffic.rx_bytes > 0)) {
                            let mut io_row = div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(8.0))
                                .gap_y(px(2.0))
                                .text_size(px(t::TYPE_MICRO))
                                .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(if is_db_edge { tr("数据", "Data") } else { tr("流量", "Traffic") }));
                            let mut has_io_item = false;
                            if let Some(ref dbn) = traffic.db_name {
                                io_row = io_row.child(div().font_family(MONO).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(if is_en() { format!("DB {dbn}") } else { format!("库 {dbn}") }));
                                has_io_item = true;
                            }
                            if traffic.tx_bytes > 0 || traffic.rx_bytes > 0 {
                                io_row = io_row
                                    .child(div().font_family(MONO).text_color(c::secondary()).child(if is_en() { format!("TX {}", topo::format_bytes_short(traffic.tx_bytes)) } else { format!("发 {}", topo::format_bytes_short(traffic.tx_bytes)) }))
                                    .child(div().font_family(MONO).text_color(c::secondary()).child(if is_en() { format!("RX {}", topo::format_bytes_short(traffic.rx_bytes)) } else { format!("收 {}", topo::format_bytes_short(traffic.rx_bytes)) }));
                                has_io_item = true;
                            }
                            if let Some(hp) = traffic.db_hit_permille {
                                let pct = hp as f32 / 10.0;
                                let hcol = if hp >= 950 { c::online() } else { c::warn() };
                                io_row = io_row.child(div().font_family(MONO).text_color(hcol).child(if is_en() { format!("Hit {pct:.1}%") } else { format!("命中 {pct:.1}%") }));
                                has_io_item = true;
                            }
                            if has_io_item {
                                http_rows.push(io_row.into_any_element());
                            }
                        }
                        let db_peer_total = traffic
                            .db_active
                            .unwrap_or(0)
                            .saturating_add(traffic.db_idle.unwrap_or(0))
                            .saturating_add(traffic.db_idle_tx);
                        let svc_db_conns = if db_peer_total > 0 { db_peer_total } else { traffic.active_conns };
                        let show_svc_pool = traffic.db_pool_max > 0 && svc_db_conns > 0;
                        let has_conn_detail = show_svc_pool
                            || traffic.db_active.is_some()
                            || traffic.db_idle_tx > 0
                            || traffic.db_lock_wait > 0
                            || traffic.time_wait >= 5
                            || traffic.retrans > 0;
                        if has_conn_detail {
                            let mut conn_row = div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(8.0))
                                .gap_y(px(2.0))
                                .text_size(px(t::TYPE_MICRO))
                                .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(tr("连接", "Conn")));
                            if show_svc_pool {
                                let ratio = svc_db_conns as f32 / traffic.db_pool_max as f32;
                                let pcol = if ratio >= 0.85 { c::danger() } else if ratio >= 0.70 { c::warn() } else { c::secondary() };
                                conn_row = conn_row.child(div().font_family(MONO).text_color(pcol).child(if is_en() { format!("Pool {svc_db_conns}/{}", traffic.db_pool_max) } else { format!("占用 {svc_db_conns}/{}", traffic.db_pool_max) }));
                            }
                            if let (Some(act), Some(idle)) = (traffic.db_active, traffic.db_idle) {
                                conn_row = conn_row
                                    .child(div().font_family(MONO).text_color(if act > 0 { c::online() } else { c::secondary() }).child(if is_en() { format!("Active {act}") } else { format!("活跃 {act}") }))
                                    .child(div().font_family(MONO).text_color(c::muted()).child(if is_en() { format!("Idle {idle}") } else { format!("空闲 {idle}") }));
                            }
                            if traffic.db_idle_tx > 0 {
                                conn_row = conn_row.child(div().font_family(MONO).text_color(c::warn()).child(if is_en() { format!("Idle-in-tx {}", traffic.db_idle_tx) } else { format!("事务空闲 {}", traffic.db_idle_tx) }));
                            }
                            if traffic.db_lock_wait > 0 {
                                conn_row = conn_row.child(div().font_family(MONO).font_weight(FontWeight::MEDIUM).text_color(c::danger()).child(if is_en() { format!("Lock wait {}", traffic.db_lock_wait) } else { format!("锁等待 {}", traffic.db_lock_wait) }));
                            }
                            if traffic.time_wait >= 5 {
                                conn_row = conn_row.child(div().font_family(MONO).text_color(c::warn()).child(format!("TIME_WAIT {}", traffic.time_wait)));
                            }
                            if traffic.retrans > 0 {
                                conn_row = conn_row.child(div().font_family(MONO).text_color(c::warn()).child(if is_en() { format!("Retrans {}", traffic.retrans) } else { format!("重传 {}", traffic.retrans) }));
                            }
                            http_rows.push(conn_row.into_any_element());
                        }
                        if let (Some(slow_ms), Some(slow_sql)) = (traffic.db_slow_ms.filter(|&m| m >= 1000), traffic.db_slow_sql.as_ref()) {
                            let scol = if slow_ms >= 5000 { c::danger() } else { c::warn() };
                            http_rows.push(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .text_size(px(t::TYPE_MICRO))
                                    .child(div().w(px(if is_en() { 42.0 } else { 28.0 })).flex_shrink_0().text_color(c::ghost()).child(tr("慢查", "Slow")))
                                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_color(c::secondary()).child(slow_sql.clone()))
                                    .child(div().flex_shrink_0().font_family(MONO).text_color(scol).child(topo::format_latency_ms(slow_ms)))
                                    .into_any_element(),
                            );
                        }
                        http_rows
                    })
                    // 第 4 行：底部连接依据（多域名指向同一目标时，左侧按行展示域名，右侧垂直居中只显示一次 → 目标）
                    .child({
                        let parsed_proxy: Option<(Vec<String>, String)> = {
                            let mut doms = Vec::new();
                            let mut common_dst: Option<String> = None;
                            let mut ok = true;
                            for line in le.edge.evidence.lines() {
                                if let Some(rest) = line.strip_prefix("反代 ").or_else(|| line.strip_prefix("Proxy "))
                                    && let Some((dom, dst_raw)) = rest.split_once(" → ")
                                {
                                    // 去掉末尾可能由实时 TCP 探测追加的「 · 实时连接 :port」后缀，避免破坏同目标聚合
                                    let dst_s = dst_raw.split(" · ").next().unwrap_or(dst_raw).trim().to_string();
                                    if let Some(prev) = &common_dst {
                                        if prev != &dst_s {
                                            ok = false;
                                            break;
                                        }
                                    } else {
                                        common_dst = Some(dst_s);
                                    }
                                    doms.push(dom.trim().to_string());
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok && doms.len() >= 2 { common_dst.map(|dst| (doms, dst)) } else { None }
                        };
                        if let Some((doms, dst)) = parsed_proxy {
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child(div().flex_shrink_0().child(tr("反代", "Proxy")))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .children(doms.into_iter().map(|d| div().truncate().text_color(c::secondary()).child(d))),
                                )
                                .child(div().flex_shrink_0().truncate().max_w(px(176.0)).child(format!("→ {dst}")))
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .children(le.edge.evidence.lines().map(|line| {
                                    div()
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::muted())
                                        .child(line.to_string())
                                }))
                                .into_any_element()
                        }
                    })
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
                    .child(tr("已配置", "Configured")),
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
                    .child(tr("活跃连接 / 配置推断", "Active / Inferred")),
            )
            .child(div().w(px(1.0)).h(px(12.0)).bg(c::line()))
            .child(div().text_color(c::muted()).child(tr("光束密度 = 实时流量", "Beam density = live traffic")))
            .child(div().w(px(1.0)).h(px(12.0)).bg(c::line()))
            .child(div().text_color(c::secondary()).child(format!("{}%", (zoom * 100.0).round() as i32)));

        // 7. 装配交互式画布视口（点击节点卡片直接滑出全局容器抽屉「概览」页签）
        let canvas_view = div()
            .id("topo-viewport")
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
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
                    if hit.is_some()
                        && this
                            .dock
                            .topo
                            .traffic_probed_at
                            .is_some_and(|t| t.elapsed() >= Duration::from_millis(500))
                    {
                        this.dock.topo.traffic_probed_at = None;
                    }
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
            .flex()
            .flex_row()
            .child(canvas_view)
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
        let card_h = ln.card_h * k;
        let compact = k < 0.62;

        let is_updating = n.updating.is_some();
        let updating_short = n.updating.as_deref().map(|s| match s {
            "pulling" => tr("拉取镜像", "Pulling image"),
            "starting" => tr("启动新副本", "Starting replica"),
            "switching" => tr("切换副本", "Switching replica"),
            _ => tr("镜像更新中", "Updating image"),
        });
        let (dot_col, status_col) = if is_updating {
            (c::accent(), c::accent())
        } else {
            health_colors(n.health)
        };
        let (tile_ic, tile_fg, tile_bg) = node_icon_style(n);

        let border_col = if selected {
            c::accent()
        } else if is_updating {
            c::accent().opacity(0.60)
        } else if n.health == TopoHealth::Fail {
            c::danger().opacity(0.55)
        } else if n.health == TopoHealth::Warn {
            c::warn().opacity(0.45)
        } else {
            c::dialog_border()
        };

        let nid_hover = n.id.clone();
        let nid_click = n.id.clone();
        let first_rep = n.replicas.first().map(|r| (r.name.clone(), r.running()));
        let app_jump = match &n.kind {
            TopoKind::AppService { app_id, svc_name } => Some((app_id.clone(), svc_name.clone())),
            _ => None,
        };

        // 所有容器节点汇总实时 CPU 与内存占用（直接复用 dock.snap.stats，零额外开销）
        let mut node_cpu = 0.0f32;
        let mut node_mem = 0u64;
        let mut node_has_stats = false;
        for r in &n.replicas {
            if let Some(st) = self.dock.snap.stats.get(&r.id) {
                node_cpu += st.cpu;
                node_mem = node_mem.saturating_add(st.mem);
                node_has_stats = true;
            }
        }
        let node_res_txt = (node_has_stats && (node_mem > 0 || node_cpu > 0.0)).then(|| {
            let cpu_col = if node_cpu >= 150.0 {
                c::danger()
            } else if node_cpu >= 80.0 {
                c::warn()
            } else {
                c::ghost()
            };
            (format!("{:.1}% · {}", node_cpu, topo::format_bytes_short(node_mem)), cpu_col)
        });

        // 数据库节点实时运行指标（来自 helper db_metrics，零额外开销）
        let db_card_info = (n.lane == TopoLane::Data).then(|| {
            let dbm = self
                .dock
                .topo
                .probe
                .db_metrics
                .iter()
                .find(|m| n.replicas.iter().any(|r| r.name == m.container));
            if let Some(m) = dbm {
                let lw: u32 = m.peers.iter().map(|p| p.lock_wait).sum();
                let itx: u32 = m.peers.iter().map(|p| p.idle_tx).sum();
                (m.total_conns, m.max_conns, m.hit_permille, lw, itx)
            } else {
                (0, 0, None, 0, 0)
            }
        });

        let db_meta_line: Option<AnyElement> = (!compact)
            .then(|| {
                let mut items: Vec<AnyElement> = Vec::new();
                let fs = (10.0 * k).clamp(7.5, 11.5);
                if let Some(ref port_line) = n.listen_line {
                    items.push(
                        div()
                            .flex_shrink_0()
                            .font_family(MONO)
                            .text_size(px(fs))
                            .text_color(c::secondary())
                            .child(port_line.clone())
                            .into_any_element(),
                    );
                }
                if let Some((used, max, hit, _, _)) = db_card_info {
                    if max > 0 {
                        let ratio = used as f32 / max as f32;
                        let col = if ratio >= 0.85 {
                            c::danger()
                        } else if ratio >= 0.70 {
                            c::warn()
                        } else {
                            c::secondary()
                        };
                        items.push(
                            div()
                                .flex_shrink_0()
                                .font_family(MONO)
                                .text_size(px(fs))
                                .text_color(col)
                                .child(if is_en() { format!("Conn {used}/{max}") } else { format!("连接 {used}/{max}") })
                                .into_any_element(),
                        );
                    }
                    if let Some(hp) = hit {
                        let pct = hp as f32 / 10.0;
                        let hcol = if hp >= 950 { c::online().opacity(0.9) } else { c::warn() };
                        items.push(
                            div()
                                .flex_shrink_0()
                                .font_family(MONO)
                                .text_size(px(fs))
                                .text_color(hcol)
                                .child(if is_en() { format!("Hit {pct:.1}%") } else { format!("命中 {pct:.1}%") })
                                .into_any_element(),
                        );
                    }
                }
                if items.is_empty() {
                    None
                } else {
                    Some(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0 * k))
                            .overflow_hidden()
                            .children(items)
                            .into_any_element(),
                    )
                }
            })
            .flatten();

        let db_alert = match db_card_info {
            Some((_, _, _, lw, itx)) => {
                if lw > 0 {
                    Some((if is_en() { format!("Lock {lw}") } else { format!("锁等待 {lw}") }, c::danger()))
                } else if itx > 0 {
                    Some((if is_en() { format!("Idle-tx {itx}") } else { format!("事务空闲 {itx}") }, c::warn()))
                } else {
                    None
                }
            }
            None => None,
        };

        let main_card = div()
            .id(("topo-card", idx))
            .relative()
            .children(crate::ui_ctl::is_recording().then(|| crate::ui_ctl::UiProbe::new("card", n.name.clone()).selected(selected)))
            .w(px(sw))
            .h(px(card_h))
            .p(px((9.0 * k).clamp(5.0, 11.0)))
            .rounded(px((9.0 * k).clamp(6.0, 11.0)))
            .bg(if c::is_light() {
                if selected { rgb(0xF2F1FF) } else { rgb(0xFFFFFF) }
            } else if selected {
                rgb(0x212028)
            } else {
                rgb(0x161519)
            })
            .border_1()
            .border_color(border_col)
            .cursor_pointer()
            .when(!selected, |d| d.hover(|s| s.bg(if c::is_light() { rgb(0xF8F8FC) } else { rgb(0x1E1D23) }).border_color(c::border_strong())))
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
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some((cn, run)) = first_rep.clone() {
                    this.dock.topo.selected = Some(nid_click.clone());
                    this.ct_open(cn, run, CtTab::Overview, window, cx);
                } else if let Some((aid, sn)) = app_jump.clone() {
                    this.apps_open_by_id(&aid, Some(&sn), window, cx);
                } else {
                    this.dock.topo.selected = Some(nid_click.clone());
                    cx.notify();
                }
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
                                        if is_updating {
                                            d.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px(px(5.5 * k))
                                                    .py(px(1.0 * k))
                                                    .rounded(px(4.0 * k))
                                                    .bg(c::accent_soft())
                                                    .border_1()
                                                    .border_color(c::accent().opacity(0.35))
                                                    .text_size(px((9.5 * k).clamp(8.0, 11.0)))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(c::accent())
                                                    .child(tr("更新中", "Updating")),
                                            )
                                        } else {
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
                                        }
                                    }),
                            )
                            .when(!compact && !n.subtitle.is_empty(), |d| {
                                if !matches!(n.kind, TopoKind::Database { .. }) && n.domains.len() > 1 {
                                    let shown = n.domains.len().min(3);
                                    let extra = n.domains.len().saturating_sub(shown);
                                    let mut lines: Vec<String> = n.domains.iter().take(shown).cloned().collect();
                                    if extra > 0
                                        && let Some(last) = lines.last_mut()
                                    {
                                        *last = format!("{last} (+{extra})");
                                    }
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.5 * k))
                                            .children(lines.into_iter().map(|dom| {
                                                div()
                                                    .truncate()
                                                    .text_size(px((10.5 * k).clamp(8.0, 12.0)))
                                                    .text_color(c::muted())
                                                    .child(dom)
                                            })),
                                    )
                                } else {
                                    d.child(
                                        div()
                                            .truncate()
                                            .text_size(px((10.5 * k).clamp(8.0, 12.0)))
                                            .text_color(c::muted())
                                            .child(n.subtitle.clone()),
                                    )
                                }
                            })
                            .when_some(db_meta_line, |d, line| d.child(line)),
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
                            .child(updating_short.map(str::to_string).unwrap_or_else(|| n.status_word.clone())),
                    )
                    .when_some((!compact).then_some(db_alert).flatten(), |d, (txt, col)| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .px(px(4.5 * k))
                                .py(px(0.5 * k))
                                .rounded(px(4.0 * k))
                                .bg(col.opacity(0.14))
                                .font_family(MONO)
                                .text_size(px((9.5 * k).clamp(7.5, 11.0)))
                                .text_color(col)
                                .child(txt),
                        )
                    })
                    .when_some((!compact).then_some(node_res_txt).flatten(), |d, (res_txt, res_col)| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .font_family(MONO)
                                .text_size(px((10.0 * k).clamp(8.0, 11.5)))
                                .text_color(res_col)
                                .child(res_txt),
                        )
                    })
                    .when(n.desired > 0, |d| {
                        let shown_ready = n.ready;
                        d.child(
                            div()
                                .text_size(px((11.0 * k).clamp(8.5, 13.0)))
                                .text_color(c::muted())
                                .child(format!("{}/{}", shown_ready, n.desired)),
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
                        .bg(c::drawer())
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
        .when(k >= 0.65 && !is_en(), |d| {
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

    // 淡中性碳灰面板（对齐方案 1 中性碳灰表面）
    window.paint_quad(
        ::gpui::fill(Bounds::new(point(px(x), px(y)), size(px(w), px(h))), if c::is_light() { rgba(0x18172608) } else { rgba(0x14131858) })
            .corner_radii(::gpui::Corners::all(px(r))),
    );

    // 采样圆角矩形周长并绘制克制中性虚线边框
    let pts = sample_rounded_rect(x, y, w, h, r);
    paint_dashed_polyline(window, &pts, 1.0, (5.5 * k).clamp(3.0, 7.0), (4.5 * k).clamp(2.5, 6.0), 0.0, if c::is_light() { rgba(0x18172622) } else { rgba(0xFFFFFF1A) });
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

/// 按上下游语义为每条光纤赋予标志性霓虹色：
/// - 异常/告警或 5xx 链路 → 炽琥珀金 `#FFB85C`
/// - 指向数据存储 → 荧光青绿 `#4EE8B8`
/// - 来自对外入口 → 电光靛紫 `#9C8CFF`
/// - 其余内部链路 → 冰川电蓝 `#63B3FF`
fn edge_fiber_color(src: Option<&TopoNode>, dst: Option<&TopoNode>, has_5xx: bool, hovered: bool) -> Rgba {
    if hovered {
        return rgb(0xB8B0FF);
    }
    let warn = has_5xx
        || src.is_some_and(|n| matches!(n.health, TopoHealth::Fail | TopoHealth::Warn))
        || dst.is_some_and(|n| matches!(n.health, TopoHealth::Fail | TopoHealth::Warn));
    if warn {
        rgb(0xFFB85C)
    } else if dst.is_some_and(|n| n.lane == TopoLane::Data) {
        rgb(0x4EE8B8)
    } else if src.is_some_and(|n| n.lane == TopoLane::Web) {
        rgb(0x9C8CFF)
    } else {
        rgb(0x63B3FF)
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

struct FiberStrand {
    pts: Vec<(f32, f32)>,
    /// 距离中心线的归一化距离 `[0.0, 1.0]`
    dist: f32,
    /// 该股光纤的连续可见度权重 `[0.0, 1.0]`（由低通缓冲强度平滑淡入/淡出）
    presence: f32,
    /// 固定槽位编号（用于稳定相位错峰，不因其它股淡入淡出而跳变）
    slot: usize,
}

/// 将中心折线按连续平滑强度展开为 1～7 股光纤束：
/// 每对侧丝按固定阈值区间通过 `smoothstep` 连续淡入并从主线丝滑舒展，回落时平滑收拢淡隐，彻底消除股数阶跃跳变。
fn build_smooth_fiber_strands(center: &[(f32, f32)], intensity: f32, k: f32, edge_idx: usize, max_strands: usize) -> Vec<FiberStrand> {
    if center.len() < 2 {
        return Vec::new();
    }
    // 7 个固定槽位：(slot_id, 归一化法向位置, 萌生起点, 完全展开点)
    const SLOTS: [(usize, f32, f32, f32); 7] = [
        (0, 0.00, 0.00, 0.00),  // 中心主光纤（常驻，单线承载双向对流）
        (1, -0.34, 0.06, 0.28), // 内侧左丝
        (2, 0.34, 0.06, 0.28),  // 内侧右丝
        (3, -0.68, 0.30, 0.56), // 中侧左丝
        (4, 0.68, 0.30, 0.56),  // 中侧右丝
        (5, -1.00, 0.58, 0.86), // 外缘左丝
        (6, 1.00, 0.58, 0.86),  // 外缘右丝
    ];

    let max_spread = ((3.5 + intensity * 12.5) * k).clamp(0.0, 22.0);
    let n = center.len();
    let mut cum = Vec::with_capacity(n);
    cum.push(0.0f32);
    let mut total = 0.0f32;
    for w in center.windows(2) {
        let d = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        if d.is_finite() && d > 0.0 {
            total += d;
        }
        cum.push(total);
    }
    if !total.is_finite() || total < 12.0 || intensity <= 0.04 {
        return vec![FiberStrand { pts: center.to_vec(), dist: 0.0, presence: 1.0, slot: 0 }];
    }

    let mut normals: Vec<(f32, f32)> = Vec::with_capacity(n);
    for i in 0..n {
        let (ax, ay) = if i == 0 { center[0] } else { center[i - 1] };
        let (bx, by) = if i + 1 == n { center[n - 1] } else { center[i + 1] };
        let tx = bx - ax;
        let ty = by - ay;
        let len = (tx * tx + ty * ty).sqrt();
        if len > 1e-3 {
            normals.push((-ty / len, tx / len));
        } else {
            normals.push((0.0, -1.0));
        }
    }

    let pi = std::f32::consts::PI;
    let slot_cap = max_strands.clamp(1, SLOTS.len());
    let mut out = Vec::with_capacity(slot_cap);
    for &(slot, lane, lo, hi) in &SLOTS[..slot_cap] {
        let presence = if slot == 0 { 1.0 } else { smoothstep(lo, hi, intensity) };
        if presence <= 0.015 {
            continue;
        }
        if slot == 0 {
            out.push(FiberStrand { pts: center.to_vec(), dist: 0.0, presence: 1.0, slot: 0 });
            continue;
        }
        // 刚萌生时贴近主线轻轻浮出，随 presence 增加平滑舒展到最终宽度
        let eff_spread = max_spread * lane * (0.20 + 0.80 * presence);
        let wave_phase = ((edge_idx * 7 + slot * 13) % 19) as f32 * 0.33;
        let mut pts = Vec::with_capacity(n);
        for i in 0..n {
            let t = (cum[i] / total).clamp(0.0, 1.0);
            let env = (pi * t).sin().max(0.0).powf(0.88);
            let organic = 1.0 + 0.14 * (2.0 * pi * t + wave_phase).sin();
            let off = eff_spread * env * organic;
            let (cx, cy) = center[i];
            let (nx, ny) = normals[i];
            pts.push((cx + nx * off, cy + ny * off));
        }
        out.push(FiberStrand { pts, dist: lane.abs(), presence, slot });
    }
    out
}

/// 绘制单条（或流量驱动的多股束状）三次贝塞尔科技感光纤连线
#[allow(clippy::too_many_arguments)]
fn paint_edge(
    window: &mut Window,
    ox: f32,
    oy: f32,
    pan_x: f32,
    pan_y: f32,
    k: f32,
    le: &LaidEdge,
    edge_idx: usize,
    edge_count: usize,
    elapsed_s: f32,
    vis_intensity: f32,
    base_phase: f32,
    fiber_col: Rgba,
    hovered: bool,
    related: bool,
) {
    // 按边数自适应采样密度与最大股数，避免多边拓扑 Lyon 路径三角化导致掉帧
    let samples_per_seg = if edge_count > 10 { 12 } else if edge_count > 5 { 16 } else { 20 };
    let max_strands = if hovered {
        5
    } else if edge_count > 10 {
        3
    } else if edge_count > 5 {
        5
    } else {
        7
    };
    let raw_pts = topo::sample_segs(&le.segs, samples_per_seg);
    if raw_pts.len() < 2 {
        return;
    }
    let to_screen_f = |p: Pt| (ox + pan_x + p.x * k, oy + pan_y + p.y * k);
    let center_coords: Vec<(f32, f32)> = raw_pts.into_iter().map(to_screen_f).collect();
    let pts: Vec<Point<Pixels>> = center_coords.iter().map(|&(x, y)| point(px(x), px(y))).collect();

    let alpha = if hovered {
        1.0
    } else if related {
        0.90
    } else {
        0.14
    };
    let intensity = vis_intensity.clamp(0.0, 1.0);
    let stroke_w = if hovered { (2.0 * k).clamp(1.4, 2.7) } else { (1.3 * k).clamp(0.95, 1.85) };

    match le.edge.kind {
        TopoEdgeKind::Declared => {
            let strands = build_smooth_fiber_strands(&center_coords, intensity, k, edge_idx, max_strands);

            // 宽幅暗光纤外鞘（随缓冲强度平滑亮起，无骤变）
            let sheath_vis = if hovered { 0.20 } else { 0.04 + intensity * 0.11 };
            let sheath_w = (stroke_w * (2.4 + intensity * 4.0)).clamp(2.2, 12.0);
            let mut sheath = PathBuilder::stroke(px(sheath_w));
            sheath.move_to(pts[0]);
            for &p in &pts[1..] {
                sheath.line_to(p);
            }
            if let Ok(path) = sheath.build() {
                window.paint_path(path, fiber_col.opacity(alpha * sheath_vis));
            }

            // 同一条光纤上双向对流：正向（src→dst）用主色并由上行 tx 速率控制，反向（dst→src）按主色配高对比互补回流色并由下行 rx 速率控制
            // - 青绿数据线 (#4EE8B8) → 暖金琥珀 (#FBBF24)
            // - 靛紫网关线 (#9C8CFF) → 极光亮青 (#22D3EE)
            // - 暖橙告警线 (#FFB85C) → 珊瑚玫红 (#FB7185)
            // - 冰蓝内部线 (#63B3FF) → 暖金琥珀 (#F59E0B)
            let return_col = if fiber_col.g > 0.78 && fiber_col.r < 0.50 {
                rgb(0xFBBF24)
            } else if fiber_col.r > 0.85 && fiber_col.g > 0.60 && fiber_col.b < 0.50 {
                rgb(0xFB7185)
            } else if fiber_col.r > 0.50 && fiber_col.b > 0.85 {
                rgb(0x22D3EE)
            } else {
                rgb(0xF59E0B)
            };
            let tx_bps = le.edge.traffic.tx_bytes_per_sec;
            let rx_bps = le.edge.traffic.rx_bytes_per_sec;
            let has_dir_split = tx_bps > 0.5 || rx_bps > 0.5;
            let bps_to_int = |bps: f64| -> f32 {
                if bps < 1.0 {
                    0.0
                } else if bps < 10.0 * 1024.0 {
                    // 1 B/s ~ 10 KB/s：低强度微流（0.08 ~ 0.20）
                    let t = (bps / (10.0 * 1024.0)).clamp(0.0, 1.0) as f32;
                    0.08 + t * 0.12
                } else if bps < 512.0 * 1024.0 {
                    // 10 KB/s ~ 512 KB/s：中等流量（0.20 ~ 0.55）
                    let t = ((bps.log10() - 4.0) / (5.71 - 4.0)).clamp(0.0, 1.0) as f32;
                    0.20 + t * 0.35
                } else if bps < 10.0 * 1024.0 * 1024.0 {
                    // 512 KB/s ~ 10 MB/s：高流量（0.55 ~ 0.85）
                    let t = ((bps.log10() - 5.71) / (7.0 - 5.71)).clamp(0.0, 1.0) as f32;
                    0.55 + t * 0.30
                } else {
                    // 10 MB/s+：满载冲刺（0.85 ~ 1.0）
                    let t = ((bps.log10() - 7.0) / 1.5).clamp(0.0, 1.0) as f32;
                    0.85 + t * 0.15
                }
            };
            let (tx_int, rx_int) = if has_dir_split {
                (bps_to_int(tx_bps), bps_to_int(rx_bps))
            } else {
                // 仅有站点日志总吞吐（无单向拆分）时，双向均衡共享总强度
                (intensity, intensity)
            };

            for strand in strands.iter().rev() {
                let dist = strand.dist;
                let pres = strand.presence;
                let is_center = strand.slot == 0;
                let w = if is_center {
                    stroke_w
                } else {
                    (stroke_w * (1.02 - dist * 0.40)).clamp(0.75, 2.1)
                };
                let rail_op = if hovered {
                    (0.70 - dist * 0.30) * pres
                } else if is_center {
                    0.34 + intensity * 0.14
                } else {
                    (0.24 + intensity * 0.22) * (1.0 - dist * 0.45) * pres
                };

                let mut rail = PathBuilder::stroke(px(w));
                rail.move_to(point(px(strand.pts[0].0), px(strand.pts[0].1)));
                for &(x, y) in &strand.pts[1..] {
                    rail.line_to(point(px(x), px(y)));
                }
                if let Ok(path) = rail.build() {
                    window.paint_path(path, fiber_col.opacity(alpha * rail_op));
                }

                // 同一股轨道上绘制双向流光：上行（主色 src→dst）与下行（冰蓝 dst→src）各自按速率驱动强度与速度
                if related {
                    let speed_scale = 1.0 - dist * 0.22;
                    let rich_core = dist <= 0.36;
                    if tx_int > 0.01 || !has_dir_split {
                        let tx_phase = base_phase * speed_scale * (0.75 + 0.55 * tx_int) + strand.slot as f32 * 0.237;
                        let tx_alpha = alpha * pres * (1.0 - dist * 0.30) * (0.68 + tx_int * 0.32);
                        paint_fiber_beam(
                            window,
                            &strand.pts,
                            w,
                            k,
                            tx_phase,
                            fiber_col,
                            tx_alpha,
                            tx_int,
                            rich_core,
                            is_center,
                            false,
                        );
                    }
                    // 外缘细丝仅在低密度边下绘制双向回流，高密度边集中在主股上，兼顾观感通透与 60fps 帧率
                    if (is_center || edge_count <= 6) && (rx_int > 0.01 || (!has_dir_split && intensity > 0.01)) {
                        let rev_pts: Vec<(f32, f32)> = strand.pts.iter().rev().copied().collect();
                        let rx_phase = base_phase * speed_scale * (0.75 + 0.55 * rx_int) + strand.slot as f32 * 0.237 + 0.5;
                        let rx_alpha = alpha * pres * (1.0 - dist * 0.30) * (0.68 + rx_int * 0.32);
                        paint_fiber_beam(
                            window,
                            &rev_pts,
                            w,
                            k,
                            rx_phase,
                            return_col,
                            rx_alpha,
                            rx_int,
                            rich_core,
                            is_center,
                            false,
                        );
                    }
                }
            }

            // 高流量束状光纤在收束端点叠加平滑汇聚辉光
            let port_glow = smoothstep(0.16, 0.78, intensity) * 0.46 * alpha;
            if related && port_glow > 0.015 {
                for &pt in &[center_coords[0], *center_coords.last().unwrap()] {
                    let r_out = (8.5 * k * (0.7 + intensity * 0.65)).clamp(5.0, 15.0);
                    let r_in = (2.8 * k * (0.8 + intensity * 0.4)).clamp(1.8, 4.8);
                    window.paint_quad(
                        ::gpui::fill(
                            Bounds::new(point(px(pt.0 - r_out), px(pt.1 - r_out)), size(px(r_out * 2.0), px(r_out * 2.0))),
                            fiber_col.opacity(port_glow * 0.48),
                        )
                        .corner_radii(::gpui::Corners::all(px(r_out))),
                    );
                    window.paint_quad(
                        ::gpui::fill(
                            Bounds::new(point(px(pt.0 - r_in), px(pt.1 - r_in)), size(px(r_in * 2.0), px(r_in * 2.0))),
                            rgb(0xFFFFFF).opacity(port_glow * 0.95),
                        )
                        .corner_radii(::gpui::Corners::all(px(r_in))),
                    );
                }
            }
        }
        TopoEdgeKind::Inferred => {
            let dash = (5.5 * k).clamp(3.0, 7.0);
            let gap = (4.5 * k).clamp(2.5, 6.0);
            let phase = if related { (elapsed_s * 20.0 * k.clamp(0.6, 1.5)).rem_euclid(dash + gap) } else { 0.0 };
            paint_dashed_polyline(window, &pts, stroke_w, dash, gap, phase, fiber_col.opacity(alpha * 0.45));
            if related {
                paint_fiber_beam(
                    window,
                    &center_coords,
                    stroke_w * 0.85,
                    k,
                    base_phase * 0.8,
                    fiber_col,
                    alpha * 0.72,
                    0.0,
                    false,
                    true,
                    true,
                );
            }
        }
    }

    // 起点与终点对称微光针脚（流光方向已表达流向，不再绘制突兀的三角箭头）
    let pin_r = (2.2 * k).clamp(1.5, 3.0);
    for pt in [pts[0], *pts.last().unwrap_or(&pts[0])] {
        window.paint_quad(
            ::gpui::fill(
                Bounds::new(point(px(f32::from(pt.x) - pin_r), px(f32::from(pt.y) - pin_r)), size(px(pin_r * 2.0), px(pin_r * 2.0))),
                fiber_col.opacity(alpha * if hovered { 0.85 } else { 0.60 }),
            )
            .corner_radii(::gpui::Corners::all(px(pin_r))),
        );
    }
}

/// 科技感光纤光束：按股级别分层绘制渐亮彗尾（使用连续累积相位，彻底避免流速变化引起的跳变）
#[allow(clippy::too_many_arguments)]
fn paint_fiber_beam(
    window: &mut Window,
    coords: &[(f32, f32)],
    stroke_w: f32,
    k: f32,
    strand_phase: f32,
    fiber_col: Rgba,
    alpha: f32,
    intensity: f32,
    rich_core: bool,
    emit_flares: bool,
    subtle: bool,
) {
    if coords.len() < 2 || !strand_phase.is_finite() || alpha <= 0.015 {
        return;
    }
    let mut cum = Vec::with_capacity(coords.len());
    cum.push(0.0f32);
    let mut total = 0.0f32;
    for w in coords.windows(2) {
        let d = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        if d.is_finite() && d > 0.0 {
            total += d;
        }
        cum.push(total);
    }
    if !total.is_finite() || total < 16.0 {
        return;
    }

    let pulse_ratio = if subtle {
        0.16
    } else {
        0.24 + intensity * 0.14
    };
    let pulse_len = (total * pulse_ratio).clamp(32.0 * k.clamp(0.7, 1.3), 132.0 * k.clamp(0.7, 1.3));

    // 第二波光束同样使用平滑淡入权重，外缘细丝保持单波以降低每帧三角化次数
    let wave2_vis = if subtle || !rich_core {
        0.0
    } else if total > 340.0 * k.clamp(0.7, 1.3) {
        1.0
    } else {
        smoothstep(0.40, 0.65, intensity)
    };
    let waves: [(f32, f32); 2] = [(0.0, 1.0), (0.5, wave2_vis)];
    let mut src_flare = 0.0f32;
    let mut dst_flare = 0.0f32;

    for &(wave_off, wave_weight) in &waves {
        if wave_weight <= 0.02 {
            continue;
        }
        let u = (strand_phase + wave_off).rem_euclid(1.0);
        let head_d = u * (total + pulse_len);
        let tail_d = (head_d - pulse_len).max(0.0);
        let head_clamped = head_d.min(total);
        if head_clamped - tail_d < 2.0 {
            continue;
        }

        if emit_flares {
            if head_d < pulse_len * 0.65 {
                src_flare = src_flare.max((1.0 - (head_d / (pulse_len * 0.65)).clamp(0.0, 1.0)) * wave_weight);
            }
            let dist_end = (head_d - total).abs();
            if dist_end < pulse_len * 0.55 {
                dst_flare = dst_flare.max((1.0 - (dist_end / (pulse_len * 0.55)).clamp(0.0, 1.0)) * wave_weight);
            }
        }

        let fade_in = (head_d / (pulse_len * 0.35)).clamp(0.0, 1.0);
        let fade_out = ((total + pulse_len - head_d) / (pulse_len * 0.6)).clamp(0.0, 1.0);
        let vis = fade_in * fade_out * alpha * wave_weight;
        if vis <= 0.02 {
            continue;
        }

        let slices: usize = if rich_core { 3 } else { 2 };
        let span = head_clamped - tail_d;
        for si in 0..slices {
            let t0 = si as f32 / slices as f32;
            let t1 = (si + 1) as f32 / slices as f32;
            let d0 = tail_d + span * t0;
            let d1 = tail_d + span * t1;
            let sub = slice_polyline_by_arc(coords, &cum, d0, d1);
            if sub.len() < 2 {
                continue;
            }
            let grad = t1 * t1;

            let paint_stroke = |w: f32, col: Rgba, win: &mut Window| {
                let mut pb = PathBuilder::stroke(px(w));
                pb.move_to(point(px(sub[0].0), px(sub[0].1)));
                for &(x, y) in &sub[1..] {
                    pb.line_to(point(px(x), px(y)));
                }
                if let Ok(path) = pb.build() {
                    win.paint_path(path, col);
                }
            };

            if rich_core {
                // Layer 1: 柔光辉晕
                paint_stroke((stroke_w * (3.2 + intensity * 0.9)).clamp(2.8, 7.2), fiber_col.opacity(vis * (0.22 + intensity * 0.10) * grad), window);
                // Layer 2: 高饱和主光束
                paint_stroke((stroke_w * 1.3).clamp(1.2, 2.7), fiber_col.opacity(vis * 0.90 * (0.35 + 0.65 * grad)), window);
            } else {
                // 外缘细丝：单层轻盈流光，既丝丝分明又大幅降低三角化开销
                paint_stroke((stroke_w * 1.25).clamp(0.95, 2.2), fiber_col.opacity(vis * 0.78 * (0.35 + 0.65 * grad)), window);
            }
        }

        // 光束头部双层炽白光斑（核心股更醒目，外缘股细巧点缀）
        if head_d <= total + 2.0 {
            let head_sub = slice_polyline_by_arc(coords, &cum, (head_clamped - 2.0).max(0.0), head_clamped);
            if let Some(&(hx, hy)) = head_sub.last() {
                let scale = if rich_core { 1.0 + intensity * 0.22 } else { 0.65 };
                let r_outer = (5.0 * k * scale).clamp(2.8, 8.2);
                let r_core = (2.0 * k * scale).clamp(1.2, 3.4);
                window.paint_quad(
                    ::gpui::fill(
                        Bounds::new(point(px(hx - r_outer), px(hy - r_outer)), size(px(r_outer * 2.0), px(r_outer * 2.0))),
                        fiber_col.opacity(vis * 0.34),
                    )
                    .corner_radii(::gpui::Corners::all(px(r_outer))),
                );
                window.paint_quad(
                    ::gpui::fill(
                        Bounds::new(point(px(hx - r_core), px(hy - r_core)), size(px(r_core * 2.0), px(r_core * 2.0))),
                        rgb(0xFFFFFF).opacity(vis * if rich_core { 0.96 } else { 0.78 }),
                    )
                    .corner_radii(::gpui::Corners::all(px(r_core))),
                );
            }
        }
    }

    if emit_flares {
        let paint_flare = |pt: (f32, f32), strength: f32, win: &mut Window| {
            if strength <= 0.05 {
                return;
            }
            let r1 = (7.5 * k * (0.7 + 0.45 * strength + intensity * 0.25)).clamp(4.5, 12.5);
            let r2 = (3.0 * k).clamp(2.0, 4.4);
            win.paint_quad(
                ::gpui::fill(
                    Bounds::new(point(px(pt.0 - r1), px(pt.1 - r1)), size(px(r1 * 2.0), px(r1 * 2.0))),
                    fiber_col.opacity(alpha * strength * 0.30),
                )
                .corner_radii(::gpui::Corners::all(px(r1))),
            );
            win.paint_quad(
                ::gpui::fill(
                    Bounds::new(point(px(pt.0 - r2), px(pt.1 - r2)), size(px(r2 * 2.0), px(r2 * 2.0))),
                    rgb(0xFFFFFF).opacity(alpha * strength * 0.85),
                )
                .corner_radii(::gpui::Corners::all(px(r2))),
            );
        };
        if let Some(&p0) = coords.first() {
            paint_flare(p0, src_flare, window);
        }
        if let Some(&p1) = coords.last() {
            paint_flare(p1, dst_flare, window);
        }
    }
}

/// 按弧长区间 `[d0, d1]` 从折线截出子折线（单次线性扫描）
fn slice_polyline_by_arc(coords: &[(f32, f32)], cum: &[f32], d0: f32, d1: f32) -> Vec<(f32, f32)> {
    let mut out = Vec::new();
    if coords.len() < 2 || cum.len() != coords.len() || d1 <= d0 {
        return out;
    }
    for i in 0..coords.len() - 1 {
        let s0 = cum[i];
        let s1 = cum[i + 1];
        if s1 < d0 || s0 > d1 || s1 <= s0 + 1e-4 {
            continue;
        }
        let (x0, y0) = coords[i];
        let (x1, y1) = coords[i + 1];
        let seg_len = s1 - s0;
        let a = ((d0 - s0) / seg_len).clamp(0.0, 1.0);
        let b = ((d1 - s0) / seg_len).clamp(0.0, 1.0);
        if out.is_empty() {
            out.push((x0 + (x1 - x0) * a, y0 + (y1 - y0) * a));
        }
        out.push((x0 + (x1 - x0) * b, y0 + (y1 - y0) * b));
    }
    out
}

/// 将折线按真实弧长拆分为若干实线子段（供绘制与单测复用，支持相位偏移实现行进虚线）。
/// 采用显式状态机 (`drawing`, `rem`)，彻底避免 `f32` `dist % period` 在 ULP 边界处
/// 产生 `step < ULP(dist)` 导致的死循环与 `PathBuilder` 无限内存增长。
#[cfg(test)]
fn build_dashed_runs(pts: &[(f32, f32)], dash: f32, gap: f32) -> Vec<Vec<(f32, f32)>> {
    build_dashed_runs_phased(pts, dash, gap, 0.0)
}

fn build_dashed_runs_phased(pts: &[(f32, f32)], dash: f32, gap: f32, phase: f32) -> Vec<Vec<(f32, f32)>> {
    const MAX_STEPS: usize = 16_384;
    if pts.len() < 2 || !dash.is_finite() || !gap.is_finite() || !phase.is_finite() || dash < 0.5 || gap < 0.5 {
        return Vec::new();
    }
    let period = dash + gap;
    let off = phase.rem_euclid(period);
    // 相位正向推进（from -> to）：起点落在一个周期内的 (period - off) % period 处
    let p0 = if off > 0.0 { (period - off).rem_euclid(period) } else { 0.0 };
    let mut runs: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let (mut drawing, mut rem) = if p0 < dash { (true, (dash - p0).max(0.01)) } else { (false, (period - p0).max(0.01)) };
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

/// 沿折线按真实弧长步进绘制平滑虚线（支持 `phase` 相位偏移）
fn paint_dashed_polyline(window: &mut Window, pts: &[Point<Pixels>], stroke_w: f32, dash: f32, gap: f32, phase: f32, color: Rgba) {
    if pts.len() < 2 || !stroke_w.is_finite() || stroke_w <= 0.0 {
        return;
    }
    let raw: Vec<(f32, f32)> = pts.iter().map(|p| (f32::from(p.x), f32::from(p.y))).collect();
    for run in build_dashed_runs_phased(&raw, dash, gap, phase) {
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

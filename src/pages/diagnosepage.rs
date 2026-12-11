//! 服务器巡检与根因诊断独立页面（`Page::Diagnose`，参考拓扑页深墨工程控制台视觉语言）。
//!
//! 视觉与交互设计：
//! - 顶部 Hero 健康仪表盘：双层微光健康评分徽章 + 节点事实胶囊 + 三列 KPI 玻璃数字卡（严重 / 告警 / 优化提示）；
//! - 6 维度巡检矩阵：一排 6 张带图标与状态指示灯的玻璃卡片，0 问题时全部亮绿灯通过，点击可快速筛选某根因层；
//! - 诊断卡片：深色玻璃层 + 左侧 3px 状态发光竖条 + 根因图标徽章 + 结构化「原因 / 建议」内嵌面板 + 终端风脱敏证据块 + 一键复制诊断与直达修复。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::super::*;
use crate::diagnose::{self, DeepDiagProbe, DiagItem, DiagReport, FixAction, RootLayer, Severity};
use crate::pages::ctpanel::CtTab;
use crate::ui::{Glass as _, GlassStyle};

const TAG_DIAG: &str = "diag:probe";
const DIAG_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct DiagUi {
    pub probe: DeepDiagProbe,
    pub probing: bool,
    pub started_at: Option<Instant>,
    pub probed_at: Option<Instant>,
    /// 当前筛选的根因层（None = 全部）
    pub filter: Option<RootLayer>,
    /// 已展开查看证据的诊断项 id
    pub expanded: HashSet<String>,
}

fn layer_icon(layer: RootLayer) -> IconName {
    match layer {
        RootLayer::Host => IconName::Cpu,
        RootLayer::Component => IconName::Server,
        RootLayer::App => IconName::Box,
        RootLayer::Config => IconName::Shield,
        RootLayer::Upstream => IconName::Clock,
        RootLayer::Notice => IconName::HardDrive,
    }
}

fn layer_accent(layer: RootLayer) -> Rgba {
    match layer {
        RootLayer::Host => rgb(0x7C9BFF),
        RootLayer::Component => rgb(0xA78BFA),
        RootLayer::App => rgb(0x60A5FA),
        RootLayer::Config => rgb(0xF59E0B),
        RootLayer::Upstream => rgb(0x34D399),
        RootLayer::Notice => rgb(0x94A3B8),
    }
}

fn health_score(report: &DiagReport) -> u32 {
    let penalty = report.critical_count.saturating_mul(25)
        + report.warn_count.saturating_mul(10)
        + report.info_count.saturating_mul(2);
    100u32.saturating_sub(penalty.min(95) as u32)
}

impl Home {
    pub(crate) fn diag_reset(&mut self) {
        self.dock.diag = DiagUi::default();
    }

    pub(crate) fn diag_refresh(&mut self) {
        if self.demo {
            self.dock.diag.probe.loaded = true;
            self.dock.diag.probing = false;
            self.dock.diag.started_at = None;
            self.dock.diag.probed_at = Some(Instant::now());
            return;
        }
        let ready = self
            .workspace
            .active
            .and_then(|a| self.workspace.tabs.get(a))
            .and_then(|t| t.docker.as_ref())
            .is_some_and(|d| d.status() == docker::Status::Ready);
        if !ready {
            return;
        }
        if !self.dock.apps.loaded && !self.dock.apps.loading {
            self.apps_load();
        }
        let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) else {
            return;
        };
        if !self.dock.diag.probing {
            self.dock.diag.probing = true;
            self.dock.diag.started_at = Some(Instant::now());
            d.root_run(TAG_DIAG, diagnose::probe_script(), 20);
        }
    }

    pub(crate) fn diag_sync(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        if self.page != Page::Diagnose {
            return;
        }
        if self.dock.diag.probing && self.dock.diag.started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.diag.probing = false;
            self.dock.diag.started_at = None;
        }
        let ready = if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            if let Some(res) = d.db_take(TAG_DIAG) {
                self.dock.diag.probing = false;
                self.dock.diag.started_at = None;
                self.dock.diag.probed_at = Some(Instant::now());
                if let Ok(out) = res {
                    if let Some(p) = diagnose::parse_deep_probe(&out) {
                        self.dock.diag.probe = p;
                    }
                }
            }
            d.status() == docker::Status::Ready
        } else {
            false
        };
        let due = (self.demo || ready) && !self.dock.diag.probing && self.dock.diag.probed_at.is_none_or(|t| t.elapsed() >= DIAG_TTL);
        if due {
            self.diag_refresh();
        }
    }

    pub(crate) fn diag_report(&self) -> DiagReport {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        diagnose::evaluate(
            self.dock.mon.as_deref(),
            &self.dock.snap,
            &self.dock.apps.snap,
            web,
            &self.dock.diag.probe,
        )
    }

    pub(crate) fn diag_subtitle(&self) -> String {
        let r = self.diag_report();
        let score = health_score(&r);
        if r.items.is_empty() {
            format!("{} · 健康分 {score} · 6 维度全部通过", self.node().name)
        } else {
            format!(
                "{} · 健康分 {score} · {} 严重 · {} 告警 · {} 提示",
                self.node().name, r.critical_count, r.warn_count, r.info_count
            )
        }
    }

    pub(crate) fn diag_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let split_h = crate::ui::SEARCH_H;
        let probing = self.dock.diag.probing;
        vec![
            button("diag-copy-all", IconName::Copy, "复制诊断")
                .h(px(split_h))
                .on_click(cx.listener(|this, _, _, cx| {
                    let report = this.diag_report();
                    let host = this.node().name.clone();
                    let md = diagnose::format_server_markdown(&host, &report, this.dock.mon.as_deref(), &this.dock.snap);
                    cx.write_to_clipboard(ClipboardItem::new_string(md));
                    this.dock.notice = Some(("已复制脱敏服务器诊断报告（Markdown）".into(), Instant::now()));
                    cx.notify();
                }))
                .into_any_element(),
            crate::ui::button_busy("diag-refresh", IconName::RefreshCw, if probing { "巡检中…" } else { "重新巡检" }, probing)
                .h(px(split_h))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.diag_refresh();
                    cx.notify();
                }))
                .into_any_element(),
        ]
    }

    fn diag_run_action(&mut self, action: FixAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            FixAction::OpenContainerLogs(name) => {
                let up = self.dock.snap.containers.iter().find(|c| c.name == name).is_some_and(|c| c.running());
                self.ct_open(name, up, CtTab::Logs, window, cx);
            }
            FixAction::OpenContainer(name) => {
                let up = self.dock.snap.containers.iter().find(|c| c.name == name).is_some_and(|c| c.running());
                self.ct_open(name, up, CtTab::Overview, window, cx);
            }
            FixAction::OpenApp(app_id) => {
                self.apps_open_by_id(&app_id, None, window, cx);
            }
            FixAction::OpenWebsites => {
                self.page = Page::Websites;
                cx.notify();
            }
            FixAction::OpenFirewall => {
                self.page = Page::Firewall;
                cx.notify();
            }
            FixAction::OpenServices => {
                self.page = Page::Services;
                cx.notify();
            }
            FixAction::OpenStorage => {
                self.page = Page::Storage;
                cx.notify();
            }
            FixAction::OpenImages => {
                self.page = Page::Images;
                cx.notify();
            }
            FixAction::OpenConfig => {
                self.page = Page::Config;
                cx.notify();
            }
            FixAction::OpenDatabase => {
                self.page = Page::Database;
                cx.notify();
            }
            FixAction::OpenToolbox => {
                self.page = Page::Toolbox;
                cx.notify();
            }
            FixAction::OpenContainers => {
                self.page = Page::Containers;
                cx.notify();
            }
            FixAction::OpenTopology => {
                self.page = Page::Topology;
                cx.notify();
            }
        }
    }

    pub(crate) fn diagnose_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let report = self.diag_report();
        let score = health_score(&report);
        let running_cts = self.dock.snap.containers.iter().filter(|c| c.running()).count();
        let total_cts = self.dock.snap.containers.len();
        let filter = self.dock.diag.filter;

        let (status_color, headline) = if report.critical_count > 0 {
            (c::danger(), format!("发现 {} 个严重问题需要优先处理", report.critical_count))
        } else if report.warn_count > 0 {
            (c::warn(), format!("发现 {} 项告警建议关注", report.warn_count))
        } else if report.info_count > 0 {
            (c::online(), format!("核心运行健康，有 {} 条优化建议", report.info_count))
        } else {
            (c::online(), "服务器状态健康，全部 6 个维度正常".to_string())
        };

        // 1. 一体化实心顶部摘要条（左评分与单行节点事实 + 右侧极细竖分 3 格严重度统计，无胶囊堆叠、无零散卡片）
        let mut fact_items: Vec<(String, Rgba)> = Vec::new();
        if let Some(m) = &self.dock.mon {
            if !m.now.host.os.is_empty() {
                fact_items.push((m.now.host.os.clone(), c::muted()));
            }
            fact_items.push((format!("CPU {:.0}%", m.now.cpu), c::muted()));
            if m.now.mem_total > 0 {
                let pct = (m.now.mem_used as f64 / m.now.mem_total as f64) * 100.0;
                fact_items.push((format!("内存 {:.0}%", pct), c::muted()));
            }
        }
        fact_items.push((format!("容器 {running_cts}/{total_cts}"), c::muted()));
        if self.dock.diag.probe.firewall.checked {
            let fw_on = self.dock.diag.probe.firewall.active;
            let fw_label = if fw_on {
                format!("防火墙 {}", self.dock.diag.probe.firewall.backends.join("/"))
            } else {
                "防火墙未启用".to_string()
            };
            fact_items.push((fw_label, if fw_on { c::online() } else { c::warn() }));
        }
        if report.deep_loaded {
            let brute = self.dock.diag.probe.ssh_brute.failed_24h;
            if brute >= 50 {
                fact_items.push((
                    format!("SSH 爆破 {brute} 次/24h"),
                    if brute >= 500 { c::danger() } else { c::warn() },
                ));
            }
            fact_items.push(("完整巡检".to_string(), c::online()));
        } else {
            fact_items.push(("基础巡检".to_string(), c::ghost()));
        }

        let mut facts_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .font_family(MONO)
            .text_size(px(t::TYPE_MICRO));
        for (fi, (txt, col)) in fact_items.into_iter().enumerate() {
            if fi > 0 {
                facts_row = facts_row.child(div().text_color(c::ghost()).child("·"));
            }
            facts_row = facts_row.child(div().text_color(col).child(txt));
        }

        let score_badge = div()
            .size(px(48.0))
            .rounded_full()
            .bg(status_color.opacity(0.12))
            .border_1()
            .border_color(status_color.opacity(0.4))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(
                div()
                    .font_family(MONO)
                    .text_size(px(17.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(status_color)
                    .child(score.to_string()),
            );

        let stat_cell = |label: &'static str, count: usize, col: Rgba, first: bool| {
            let lit = count > 0;
            div()
                .w(px(88.0))
                .px(px(14.0))
                .py(px(12.0))
                .when(!first, |d| d.border_l_1().border_color(c::line()))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(3.0))
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(20.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if lit { col } else { c::ghost() })
                        .child(count.to_string()),
                )
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(label))
        };

        let hero = div()
            .glass(t::RADIUS_LG, GlassStyle::CARD)
            .overflow_hidden()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_stretch()
            .child(
                div()
                    .flex_1()
                    .min_w(px(360.0))
                    .px(px(18.0))
                    .py(px(14.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .child(score_badge)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(div().text_size(px(15.5)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(headline))
                            .child(facts_row),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(c::line())
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .child(stat_cell("严重", report.critical_count, c::danger(), true))
                    .child(stat_cell("告警", report.warn_count, c::warn(), false))
                    .child(stat_cell("提示", report.info_count, c::secondary(), false)),
            );

        // 2. 单行极简维度筛选条（告别 6 块厚重截断卡片）
        let total_n = report.items.len();
        let all_active = filter.is_none();
        let mut filter_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("diag-dim-all")
                    .h(px(30.0))
                    .px(px(11.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(if all_active { c::seg_active() } else { c::bg().opacity(0.0) })
                    .border_1()
                    .border_color(if all_active { c::border_strong().opacity(0.55) } else { c::bg().opacity(0.0) })
                    .cursor_pointer()
                    .hover(|s| if all_active { s } else { s.bg(c::hover()) })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.diag.filter = None;
                        cx.notify();
                    }))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if all_active { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(if all_active { c::text() } else { c::muted() }).child("全部"))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(if all_active { c::secondary() } else { c::ghost() }).child(total_n.to_string())),
            );

        for (idx, layer) in RootLayer::ALL.iter().enumerate() {
            let l = *layer;
            let count = report.items.iter().filter(|i| i.layer == l).count();
            let has_crit = report.items.iter().any(|i| i.layer == l && i.severity == Severity::Critical);
            let has_warn = report.items.iter().any(|i| i.layer == l && i.severity == Severity::Warn);
            let active = filter == Some(l);
            let dot_col = if has_crit {
                c::danger()
            } else if has_warn {
                c::warn()
            } else if count > 0 {
                c::secondary()
            } else {
                c::online()
            };

            filter_bar = filter_bar.child(
                div()
                    .id(("diag-dim", idx))
                    .h(px(30.0))
                    .px(px(11.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(if active { c::seg_active() } else { c::bg().opacity(0.0) })
                    .border_1()
                    .border_color(if active { c::border_strong().opacity(0.55) } else { c::bg().opacity(0.0) })
                    .cursor_pointer()
                    .hover(|s| if active { s } else { s.bg(c::hover()) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.diag.filter = if this.dock.diag.filter == Some(l) { None } else { Some(l) };
                        cx.notify();
                    }))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().size(px(5.5)).rounded_full().bg(dot_col))
                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(if active { c::text() } else { c::muted() }).child(l.label()))
                    .when(count > 0, |d| {
                        d.child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(dot_col).child(count.to_string()))
                    }),
            );
        }

        let mut root = div().flex().flex_col().gap(px(14.0)).pb(px(32.0)).child(hero).child(filter_bar);

        // 3. 空状态（全部健康或当前维度正常）
        let visible_items: Vec<&DiagItem> = report
            .items
            .iter()
            .filter(|i| filter.is_none_or(|f| i.layer == f))
            .collect();

        if visible_items.is_empty() {
            let (title_txt, desc_txt) = if report.items.is_empty() {
                ("所有 6 个巡检维度均通过", "宿主机资源、核心组件、应用容器、证书配置与后台任务均无异常。")
            } else {
                ("该维度状态正常", "当前筛选的根因维度未发现异常，可切换其他维度或查看全部。")
            };
            root = root.child(
                div()
                    .p(px(36.0))
                    .glass(t::RADIUS_LG, GlassStyle::CARD)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(44.0))
                            .rounded_full()
                            .bg(c::online().opacity(0.12))
                            .border_1()
                            .border_color(c::online().opacity(0.35))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::ShieldCheck, 20.0, c::online())),
                    )
                    .child(div().text_size(px(15.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title_txt))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(desc_txt))
                    .child(
                        div().pt(px(6.0)).child(
                            button("diag-go-topo", IconName::Network, "前往服务拓扑").on_click(cx.listener(|this, _, _, cx| {
                                this.page = Page::Topology;
                                cx.notify();
                            })),
                        ),
                    ),
            );
            return root.into_any_element();
        }

        // 4. 按根因层分组：每组一张通透玻璃列表卡，条目紧凑平铺、原因与建议左右并排以充分利用横向空间
        let mut flat_idx = 0usize;
        for layer in RootLayer::ALL {
            if filter.is_some_and(|f| f != layer) {
                continue;
            }
            let group: Vec<&DiagItem> = visible_items.iter().copied().filter(|i| i.layer == layer).collect();
            if group.is_empty() {
                continue;
            }
            let group_len = group.len();
            let mut list_card = div()
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .overflow_hidden()
                .flex()
                .flex_col();
            for (idx, item) in group.into_iter().enumerate() {
                let row = self.render_diag_card(item, flat_idx, cx);
                flat_idx += 1;
                list_card = list_card.child(if idx + 1 < group_len {
                    row.border_b_1().border_color(c::line())
                } else {
                    row
                });
            }

            let section = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .pt(px(2.0))
                        .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(layer.label()))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("· {group_len}"))),
                )
                .child(list_card);
            root = root.child(section);
        }

        root.into_any_element()
    }

    fn render_diag_card(&self, item: &DiagItem, idx: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let sev_col = match item.severity {
            Severity::Critical => c::danger(),
            Severity::Warn => c::warn(),
            Severity::Info => c::secondary(),
        };
        let is_open = self.dock.diag.expanded.contains(&item.id);
        let item_id_toggle = item.id.clone();
        let item_id_row = item.id.clone();
        let ev_lines: Vec<&str> = item.evidence.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        let has_ev = !ev_lines.is_empty();
        let action_opt = item.action.clone();
        let copy_item = item.clone();
        let host_label = self.node().name.clone();

        let mut header_right = div().flex().flex_row().items_center().gap(px(4.0)).flex_shrink_0();
        if has_ev {
            header_right = header_right.child(
                div()
                    .id(("diag-ev-btn", idx))
                    .h(px(24.0))
                    .px(px(7.0))
                    .rounded(px(t::RADIUS_XS))
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()).text_color(c::text()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::muted())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if !this.dock.diag.expanded.remove(&item_id_toggle) {
                            this.dock.diag.expanded.insert(item_id_toggle.clone());
                        }
                        cx.notify();
                    }))
                    .child(if is_open { "收起" } else { "详情" })
                    .child(icon(if is_open { IconName::ChevronUp } else { IconName::ChevronDown }, 11.0, c::muted())),
            );
        }
        header_right = header_right.child(
            div()
                .id(("diag-copy-one", idx))
                .h(px(24.0))
                .px(px(7.0))
                .rounded(px(t::RADIUS_XS))
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).text_color(c::text()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .text_size(px(t::TYPE_MICRO))
                .text_color(c::muted())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let env_keys = this
                        .dock
                        .diag
                        .probe
                        .containers
                        .iter()
                        .find(|c| c.name == copy_item.target)
                        .map(|c| c.env_keys.clone())
                        .unwrap_or_default();
                    let img = this
                        .dock
                        .snap
                        .containers
                        .iter()
                        .find(|c| c.name == copy_item.target)
                        .map(|c| c.image.clone())
                        .unwrap_or_else(|| "—".to_string());
                    let md = diagnose::format_service_markdown(
                        &host_label,
                        &copy_item.target,
                        &img,
                        "—",
                        &[&copy_item],
                        &env_keys,
                        "",
                    );
                    cx.write_to_clipboard(ClipboardItem::new_string(md));
                    this.dock.notice = Some(("已复制该项脱敏诊断（Markdown）".into(), Instant::now()));
                    cx.notify();
                }))
                .child(icon(IconName::Copy, 11.0, c::muted()))
                .child("复制"),
        );
        if let Some(act) = action_opt {
            let label = act.label();
            header_right = header_right.child(
                div()
                    .id(("diag-act", idx))
                    .ml(px(4.0))
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded(px(t::RADIUS_XS))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .text_size(px(t::TYPE_MICRO))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c::text())
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()).border_color(c::border_strong()))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.diag_run_action(act.clone(), window, cx);
                    }))
                    .child(format!("{label} →")),
            );
        }

        let mut body = div()
            .flex_1()
            .min_w_0()
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                // 第一行：严重度 + 标题 + 目标 + 操作
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .px(px(5.5))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(sev_col.opacity(0.14))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(sev_col)
                                    .flex_shrink_0()
                                    .child(item.severity.label()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(t::TYPE_CONTROL))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c::text())
                                    .child(item.title.clone()),
                            )
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::ghost())
                                    .child(format!("· {}", item.target)),
                            )
                            .when(item.impact_count > 0, |d| {
                                d.child(
                                    div()
                                        .px(px(5.5))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(c::warn().opacity(0.14))
                                        .text_size(px(10.5))
                                        .text_color(c::warn())
                                        .flex_shrink_0()
                                        .child(format!("归并 {} 项", item.impact_count)),
                                )
                            }),
                    )
                    .child(header_right),
            )
            .child(
                // 第二行：原因与建议左右并排，充分利用横向空间
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(16.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(7.0))
                            .child(div().flex_shrink_0().text_color(c::ghost()).child("原因"))
                            .child(div().flex_1().min_w_0().text_color(c::secondary()).child(item.why.clone())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pl(px(14.0))
                            .border_l_1()
                            .border_color(c::line())
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(7.0))
                            .child(div().flex_shrink_0().text_color(c::ghost()).child("建议"))
                            .child(div().flex_1().min_w_0().text_color(c::muted()).child(item.fix.clone())),
                    ),
            );

        if is_open && has_ev {
            let mut ev_box = div()
                .mt(px(2.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(t::RADIUS_SM))
                .bg(c::sunken().opacity(0.65))
                .border_1()
                .border_color(c::line())
                .flex()
                .flex_col()
                .gap(px(3.5))
                .child(div().text_size(px(10.0)).text_color(c::ghost()).child("诊断详情 · 已脱敏"));
            for line in &ev_lines {
                ev_box = ev_box.child(
                    div()
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::secondary())
                        .child((*line).to_string()),
                );
            }
            body = body.child(ev_box);
        }

        // 条目行：通透悬停 + 左侧 2.5px 语义竖条（有详情时整行可点击展开/收起）
        div()
            .id(("diag-row", idx))
            .when(has_ev, |d| {
                d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                    if !this.dock.diag.expanded.remove(&item_id_row) {
                        this.dock.diag.expanded.insert(item_id_row.clone());
                    }
                    cx.notify();
                }))
            })
            .hover(|s| s.bg(c::hover().opacity(0.28)))
            .flex()
            .flex_row()
            .child(div().w(px(2.5)).bg(sev_col).flex_shrink_0())
            .child(body)
    }
}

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

        // 1. 顶部 Hero 仪表盘：左健康评分卡 + 右三列 KPI 数字卡
        let mut fact_pills = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
        if let Some(m) = &self.dock.mon {
            if !m.now.host.os.is_empty() {
                fact_pills = fact_pills.child(fact_chip(IconName::Server, m.now.host.os.clone()));
            }
            fact_pills = fact_pills.child(fact_chip(IconName::Cpu, format!("CPU {:.0}%", m.now.cpu)));
            if m.now.mem_total > 0 {
                let pct = (m.now.mem_used as f64 / m.now.mem_total as f64) * 100.0;
                fact_pills = fact_pills.child(fact_chip(IconName::HardDrive, format!("内存 {:.0}%", pct)));
            }
        }
        fact_pills = fact_pills.child(fact_chip(IconName::Box, format!("容器 {running_cts}/{total_cts}")));
        if self.dock.diag.probe.firewall.checked {
            let fw_on = self.dock.diag.probe.firewall.active;
            let fw_label = if fw_on {
                format!("防火墙 {}", self.dock.diag.probe.firewall.backends.join("/"))
            } else {
                "防火墙 未启用".to_string()
            };
            fact_pills = fact_pills.child(status_chip(
                IconName::Shield,
                fw_label,
                if fw_on { c::online() } else { c::warn() },
            ));
        }
        if report.deep_loaded {
            let brute = self.dock.diag.probe.ssh_brute.failed_24h;
            let (b_txt, b_col) = if brute == 0 {
                ("SSH 24h 无爆破".to_string(), c::online())
            } else if brute >= 500 {
                (format!("SSH 爆破 {brute} 次/24h"), c::danger())
            } else if brute >= 50 {
                (format!("SSH 爆破 {brute} 次/24h"), c::warn())
            } else {
                (format!("SSH 失败 {brute} 次/24h"), c::secondary())
            };
            fact_pills = fact_pills.child(status_chip(IconName::ShieldAlert, b_txt, b_col));
        }
        fact_pills = fact_pills.child(
            div()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(if report.deep_loaded { c::online().opacity(0.10) } else { c::bg() })
                .border_1()
                .border_color(if report.deep_loaded { c::online().opacity(0.28) } else { c::line() })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .text_size(px(t::TYPE_MICRO))
                .text_color(if report.deep_loaded { c::online() } else { c::muted() })
                .child(div().size(px(5.0)).rounded_full().bg(if report.deep_loaded { c::online() } else { c::muted() }))
                .child(if report.deep_loaded { "完整巡检" } else { "仅基础检查" }),
        );

        // 左侧双层微光评分徽章
        let score_badge = div()
            .size(px(60.0))
            .rounded_full()
            .bg(status_color.opacity(0.10))
            .border_1()
            .border_color(status_color.opacity(0.32))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(
                div()
                    .size(px(46.0))
                    .rounded_full()
                    .bg(status_color.opacity(0.16))
                    .border_1()
                    .border_color(status_color.opacity(0.45))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(px(17.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(status_color)
                            .child(score.to_string()),
                    ),
            );

        let hero_left = div()
            .flex_1()
            .min_w(px(360.0))
            .p(px(16.0))
            .glass(t::RADIUS_LG, GlassStyle::CARD)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(16.0))
            .child(score_badge)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().text_size(px(16.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(headline)),
                    )
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(report.summary_line()))
                    .child(div().pt(px(2.0)).child(fact_pills)),
            );

        let hero_kpis = div()
            .flex()
            .flex_row()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(kpi_card("严重问题", report.critical_count, c::danger(), "需立即排查"))
            .child(kpi_card("告警项", report.warn_count, c::warn(), "建议尽快处理"))
            .child(kpi_card("优化提示", report.info_count, rgb(0x9E95FF), "资源与清理"));

        let hero = div().flex().flex_row().flex_wrap().items_stretch().gap(px(12.0)).child(hero_left).child(hero_kpis);

        // 2. 6 维度巡检矩阵（类似拓扑 4 泳道的秩序感，点击筛选对应层）
        let mut matrix = div().flex().flex_row().flex_wrap().gap(px(8.0));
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
                rgb(0x9E95FF)
            } else {
                c::online()
            };
            let status_txt = if count == 0 {
                "正常".to_string()
            } else {
                format!("{count} 项")
            };
            let accent = layer_accent(l);

            matrix = matrix.child(
                div()
                    .id(("diag-dim", idx))
                    .flex_1()
                    .min_w(px(140.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(if active { c::accent_soft() } else { rgb(0x15151A) })
                    .border_1()
                    .border_color(if active {
                        c::accent().opacity(0.75)
                    } else if has_crit {
                        c::danger().opacity(0.35)
                    } else {
                        c::border()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x1C1B23)).border_color(c::border_strong()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.diag.filter = if this.dock.diag.filter == Some(l) { None } else { Some(l) };
                        cx.notify();
                    }))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .size(px(22.0))
                                            .rounded(px(6.0))
                                            .bg(accent.opacity(0.14))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(layer_icon(l), 12.0, accent)),
                                    )
                                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(l.label())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(div().size(px(6.0)).rounded_full().bg(dot_col))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(dot_col).child(status_txt)),
                            ),
                    )
                    .child(div().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(l.subtitle())),
            );
        }

        let mut root = div().flex().flex_col().gap(px(16.0)).pb(px(32.0)).child(hero).child(matrix);

        // 当前有筛选时显示清晰的筛选提示条
        if let Some(f) = filter {
            root = root.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::accent_soft().opacity(0.65))
                    .border_1()
                    .border_color(c::accent().opacity(0.35))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(format!("当前仅显示「{}」维度诊断", f.label())))
                    .child(
                        div()
                            .id("diag-clear-flt")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(c::bg().opacity(0.6))
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::secondary())
                            .cursor_pointer()
                            .hover(|s| s.text_color(c::text()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.diag.filter = None;
                                cx.notify();
                            }))
                            .child("显示全部"),
                    ),
            );
        }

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
                ("该维度状态正常", "当前筛选的根因维度未发现异常，可点击上方卡片切换其他维度或查看全部。")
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
                            .size(px(48.0))
                            .rounded_full()
                            .bg(c::online().opacity(0.12))
                            .border_1()
                            .border_color(c::online().opacity(0.35))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::ShieldCheck, 22.0, c::online())),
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

        // 4. 按根因层分组展示诊断卡片
        for layer in RootLayer::ALL {
            if filter.is_some_and(|f| f != layer) {
                continue;
            }
            let group: Vec<&DiagItem> = visible_items.iter().copied().filter(|i| i.layer == layer).collect();
            if group.is_empty() {
                continue;
            }
            let l_accent = layer_accent(layer);
            let mut section = div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .pt(px(2.0))
                        .child(div().size(px(7.0)).rounded_full().bg(l_accent))
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(layer.label()))
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded(px(10.0))
                                .bg(c::idle_soft())
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child(group.len().to_string()),
                        )
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(layer.subtitle())),
                );

            for (idx, item) in group.into_iter().enumerate() {
                section = section.child(self.render_diag_card(item, idx, cx));
            }
            root = root.child(section);
        }

        root.into_any_element()
    }

    fn render_diag_card(&self, item: &DiagItem, idx: usize, cx: &mut Context<Self>) -> Div {
        let sev_col = match item.severity {
            Severity::Critical => c::danger(),
            Severity::Warn => c::warn(),
            Severity::Info => rgb(0x9E95FF),
        };
        let is_open = self.dock.diag.expanded.contains(&item.id);
        let item_id_toggle = item.id.clone();
        let has_ev = !item.evidence.is_empty();
        let action_opt = item.action.clone();
        let copy_item = item.clone();
        let host_label = self.node().name.clone();
        let l_icon = layer_icon(item.layer);

        let mut header_right = div().flex().flex_row().items_center().gap(px(6.0)).flex_shrink_0();
        if has_ev {
            header_right = header_right.child(
                div()
                    .id(("diag-ev-btn", idx))
                    .px(px(9.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(rgb(0x1C1C22))
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::secondary())
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()).text_color(c::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.dock.diag.expanded.remove(&item_id_toggle) {
                            this.dock.diag.expanded.insert(item_id_toggle.clone());
                        }
                        cx.notify();
                    }))
                    .child(if is_open { "收起证据" } else { "证据" })
                    .child(icon(if is_open { IconName::ChevronUp } else { IconName::ChevronDown }, 11.0, c::muted())),
            );
        }
        header_right = header_right.child(
            div()
                .id(("diag-copy-one", idx))
                .px(px(9.0))
                .py(px(5.0))
                .rounded(px(t::RADIUS_SM))
                .bg(rgb(0x1C1C22))
                .border_1()
                .border_color(c::border())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .text_size(px(t::TYPE_MICRO))
                .text_color(c::secondary())
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).text_color(c::text()))
                .on_click(cx.listener(move |this, _, _, cx| {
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
                .child("复制诊断"),
        );
        if let Some(act) = action_opt {
            let label = act.label();
            header_right = header_right.child(
                div()
                    .id(("diag-act", idx))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::accent_soft())
                    .border_1()
                    .border_color(c::accent().opacity(0.45))
                    .text_size(px(t::TYPE_MICRO))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(0xDDD8FF))
                    .cursor_pointer()
                    .hover(|s| s.bg(c::accent().opacity(0.32)).text_color(c::text()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.diag_run_action(act.clone(), window, cx);
                    }))
                    .child(format!("{label} →")),
            );
        }

        // 内嵌结构化「原因 / 建议」信息面板
        let detail_panel = div()
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(t::RADIUS_SM))
            .bg(rgb(0x111116))
            .border_1()
            .border_color(c::line())
            .flex()
            .flex_col()
            .gap(px(5.0))
            .text_size(px(t::TYPE_CAPTION))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .child(div().w(px(34.0)).flex_shrink_0().text_color(c::muted()).child("原因"))
                    .child(div().flex_1().text_color(c::text()).child(item.why.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .child(div().w(px(34.0)).flex_shrink_0().text_color(c::muted()).child("建议"))
                    .child(div().flex_1().text_color(c::secondary()).child(item.fix.clone())),
            );

        let mut body = div()
            .flex_1()
            .min_w_0()
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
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
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .bg(sev_col.opacity(0.14))
                                    .border_1()
                                    .border_color(sev_col.opacity(0.32))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .child(icon(l_icon, 14.0, sev_col)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(7.0))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(t::TYPE_BODY))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(c::text())
                                                    .child(item.title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(sev_col.opacity(0.16))
                                                    .text_size(px(t::TYPE_MICRO))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(sev_col)
                                                    .flex_shrink_0()
                                                    .child(item.severity.label()),
                                            )
                                            .when(item.impact_count > 0, |d| {
                                                d.child(
                                                    div()
                                                        .px(px(6.0))
                                                        .py(px(1.5))
                                                        .rounded(px(4.0))
                                                        .bg(c::warn().opacity(0.16))
                                                        .text_size(px(t::TYPE_MICRO))
                                                        .text_color(c::warn())
                                                        .flex_shrink_0()
                                                        .child(format!("归并 {} 项受影响站点", item.impact_count)),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::muted())
                                            .child(format!("目标：{}", item.target)),
                                    ),
                            ),
                    )
                    .child(header_right),
            )
            .child(detail_panel);

        if is_open && has_ev {
            let mut ev_box = div()
                .p(px(10.0))
                .rounded(px(t::RADIUS_SM))
                .bg(rgb(0x0B0B0F))
                .border_1()
                .border_color(c::line())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(c::ghost())
                        .child("诊断证据 · 已脱敏"),
                );
            for line in &item.evidence {
                ev_box = ev_box.child(
                    div()
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::secondary())
                        .child(line.clone()),
                );
            }
            body = body.child(ev_box);
        }

        // 外框：深色玻璃卡 + 左侧 3px 状态发光竖条
        div()
            .rounded(px(t::RADIUS_LG))
            .overflow_hidden()
            .bg(rgb(0x16161C))
            .border_1()
            .border_color(if item.severity == Severity::Critical {
                c::danger().opacity(0.38)
            } else if item.severity == Severity::Warn {
                c::warn().opacity(0.28)
            } else {
                c::border()
            })
            .flex()
            .flex_row()
            .child(div().w(px(3.5)).bg(sev_col).flex_shrink_0())
            .child(body)
    }
}

fn fact_chip(ic: IconName, text: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(6.0))
        .bg(rgb(0x121217))
        .border_1()
        .border_color(c::line())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .text_size(px(t::TYPE_MICRO))
        .text_color(c::secondary())
        .child(icon(ic, 11.0, c::muted()))
        .child(text.into())
}

fn status_chip(ic: IconName, text: impl Into<SharedString>, color: Rgba) -> Div {
    div()
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(6.0))
        .bg(color.opacity(0.10))
        .border_1()
        .border_color(color.opacity(0.28))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .text_size(px(t::TYPE_MICRO))
        .text_color(color)
        .child(icon(ic, 11.0, color))
        .child(text.into())
}

fn kpi_card(label: &'static str, count: usize, color: Rgba, sub: &'static str) -> Div {
    let active = count > 0;
    div()
        .w(px(116.0))
        .p(px(12.0))
        .glass(t::RADIUS_LG, GlassStyle::CARD)
        .flex()
        .flex_col()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(label))
                .child(div().size(px(6.0)).rounded_full().bg(if active { color } else { c::ghost() })),
        )
        .child(
            div()
                .font_family(MONO)
                .text_size(px(24.0))
                .font_weight(FontWeight::BOLD)
                .text_color(if active { color } else { c::muted() })
                .child(count.to_string()),
        )
        .child(div().text_size(px(10.0)).text_color(c::ghost()).child(sub))
}

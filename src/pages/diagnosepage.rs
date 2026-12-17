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
use crate::i18n::{is_en, tr};
use crate::pages::ctpanel::CtTab;
use crate::ui::{Glass as _, GlassStyle};

const TAG_DIAG: &str = "diag:probe";
const DIAG_TTL: Duration = Duration::from_secs(60);
const VULN_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Default)]
pub(crate) struct DiagUi {
    pub probe: DeepDiagProbe,
    pub probing: bool,
    pub started_at: Option<Instant>,
    pub probed_at: Option<Instant>,
    /// 桌面端在线漏洞扫描结果与异步状态（OSV.dev + CISA KEV）
    pub vuln: crate::vuln::VulnScanResult,
    pub vuln_scanning: bool,
    pub vuln_rx: Option<std::sync::mpsc::Receiver<crate::vuln::VulnScanResult>>,
    pub vuln_checked_at: Option<Instant>,
    pub vuln_force_next: bool,
    /// 当前筛选的根因层（None = 全部）
    pub filter: Option<RootLayer>,
    /// 已展开查看详情的诊断项 id
    pub expanded: HashSet<String>,
}

fn layer_icon(layer: RootLayer) -> IconName {
    match layer {
        RootLayer::Host => IconName::Cpu,
        RootLayer::Component => IconName::Server,
        RootLayer::App => IconName::Box,
        RootLayer::Config => IconName::Shield,
        RootLayer::Vuln => IconName::ShieldAlert,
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
        RootLayer::Vuln => rgb(0xFF7A45),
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

    fn diag_start_vuln_scan(&mut self, force: bool) {
        if self.demo || self.dock.diag.vuln_scanning {
            return;
        }
        let inv = self.dock.diag.probe.software.clone();
        let ct_sw = self.dock.diag.probe.container_software.clone();
        if (inv.ecosystem.is_empty() || inv.packages.is_empty()) && ct_sw.is_empty() {
            return;
        }
        if !force && self.dock.diag.vuln_checked_at.is_some_and(|t| t.elapsed() < VULN_TTL) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.dock.diag.vuln_scanning = true;
        self.dock.diag.vuln_rx = Some(rx);
        std::thread::spawn(move || {
            let res = crate::vuln::scan_all(&inv, &ct_sw);
            let _ = tx.send(res);
        });
    }

    pub(crate) fn diag_sync(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Diagnose {
            return;
        }
        if let Some(rx) = &self.dock.diag.vuln_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.dock.diag.vuln = res;
                    self.dock.diag.vuln_scanning = false;
                    self.dock.diag.vuln_rx = None;
                    self.dock.diag.vuln_checked_at = Some(Instant::now());
                    cx.notify();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.dock.diag.vuln_scanning = false;
                    self.dock.diag.vuln_rx = None;
                    cx.notify();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.dock.diag.probing && self.dock.diag.started_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(25)) {
            self.dock.diag.probing = false;
            self.dock.diag.started_at = None;
        }
        let mut start_vuln: Option<bool> = None;
        let ready = if let Some(d) = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()) {
            if let Some(res) = d.db_take(TAG_DIAG) {
                self.dock.diag.probing = false;
                self.dock.diag.started_at = None;
                self.dock.diag.probed_at = Some(Instant::now());
                if let Ok(out) = res {
                    if let Some(p) = diagnose::parse_deep_probe(&out) {
                        self.dock.diag.probe = p;
                        start_vuln = Some(std::mem::take(&mut self.dock.diag.vuln_force_next));
                    }
                }
            }
            d.status() == docker::Status::Ready
        } else {
            false
        };
        if let Some(force) = start_vuln {
            self.diag_start_vuln_scan(force);
        }
        let due = (self.demo || ready) && !self.dock.diag.probing && self.dock.diag.probed_at.is_none_or(|t| t.elapsed() >= DIAG_TTL);
        if due {
            self.diag_refresh();
        }
    }

    pub(crate) fn diag_report(&self) -> DiagReport {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let mut r = diagnose::evaluate(
            self.dock.mon.as_deref(),
            &self.dock.snap,
            &self.dock.apps.snap,
            web,
            &self.dock.diag.probe,
        );
        diagnose::append_vuln_items(&mut r, &self.dock.diag.vuln, &self.dock.diag.probe.software.os_id);
        r
    }

    pub(crate) fn diag_subtitle(&self) -> String {
        let r = self.diag_report();
        let score = health_score(&r);
        if r.items.is_empty() {
            if is_en() {
                format!("{} · Score {score} · All 6 checks passed", self.node().name)
            } else {
                format!("{} · 健康分 {score} · 6 维度全部通过", self.node().name)
            }
        } else if is_en() {
            format!(
                "{} · Score {score} · {} critical · {} warnings · {} info",
                self.node().name, r.critical_count, r.warn_count, r.info_count
            )
        } else {
            format!(
                "{} · 健康分 {score} · {} 严重 · {} 告警 · {} 提示",
                self.node().name, r.critical_count, r.warn_count, r.info_count
            )
        }
    }

    pub(crate) fn diag_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let split_h = crate::ui::SEARCH_H;
        let busy = self.dock.diag.probing || self.dock.diag.vuln_scanning;
        let busy_lbl = if self.dock.diag.probing {
            tr("巡检中…", "Checking…")
        } else if self.dock.diag.vuln_scanning {
            tr("查漏洞中…", "Scanning CVEs…")
        } else {
            tr("重新巡检", "Re-check")
        };
        vec![
            button("diag-copy-all", IconName::Copy, tr("复制诊断", "Copy Report"))
                .h(px(split_h))
                .on_click(cx.listener(|this, _, _, cx| {
                    let report = this.diag_report();
                    let host = this.node().name.clone();
                    let md = diagnose::format_server_markdown(&host, &report, this.dock.mon.as_deref(), &this.dock.snap);
                    cx.write_to_clipboard(ClipboardItem::new_string(md));
                    this.dock.notice = Some((tr("已复制脱敏服务器诊断报告（Markdown）", "Copied redacted server diagnostics report (Markdown)").into(), Instant::now()));
                    cx.notify();
                }))
                .into_any_element(),
            crate::ui::button_busy("diag-refresh", IconName::RefreshCw, busy_lbl, busy)
                .h(px(split_h))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.diag.vuln_force_next = true;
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
            (
                c::danger(),
                if is_en() {
                    format!("Found {} critical issue(s) requiring attention", report.critical_count)
                } else {
                    format!("发现 {} 个严重问题需要优先处理", report.critical_count)
                },
            )
        } else if report.warn_count > 0 {
            (
                c::warn(),
                if is_en() {
                    format!("Found {} warning(s) to review", report.warn_count)
                } else {
                    format!("发现 {} 项告警建议关注", report.warn_count)
                },
            )
        } else if report.info_count > 0 {
            (
                c::online(),
                if is_en() {
                    format!("Core systems healthy, with {} optimization tip(s)", report.info_count)
                } else {
                    format!("核心运行健康，有 {} 条优化建议", report.info_count)
                },
            )
        } else {
            (c::online(), tr("服务器状态健康，全部 6 个维度正常", "Server is healthy — all 6 dimensions passed").to_string())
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
                fact_items.push((if is_en() { format!("RAM {:.0}%", pct) } else { format!("内存 {:.0}%", pct) }, c::muted()));
            }
        }
        fact_items.push((if is_en() { format!("Containers {running_cts}/{total_cts}") } else { format!("容器 {running_cts}/{total_cts}") }, c::muted()));
        if self.dock.diag.probe.firewall.checked {
            let fw_on = self.dock.diag.probe.firewall.active;
            let fw_label = if fw_on {
                let backends = self.dock.diag.probe.firewall.backends.join("/");
                if is_en() { format!("Firewall {backends}") } else { format!("防火墙 {backends}") }
            } else {
                tr("防火墙未启用", "Firewall disabled").to_string()
            };
            fact_items.push((fw_label, if fw_on { c::online() } else { c::warn() }));
        }
        if report.deep_loaded {
            let brute = self.dock.diag.probe.ssh_brute.failed_24h;
            if brute >= 50 {
                fact_items.push((
                    if is_en() { format!("SSH brute force {brute}/24h") } else { format!("SSH 爆破 {brute} 次/24h") },
                    if brute >= 500 { c::danger() } else { c::warn() },
                ));
            }
            fact_items.push((tr("完整巡检", "Deep check").to_string(), c::online()));
        } else {
            fact_items.push((tr("基础巡检", "Basic check").to_string(), c::ghost()));
        }
        if self.dock.diag.vuln_scanning {
            fact_items.push((tr("漏洞比对中…", "Checking CVEs…").to_string(), c::accent()));
        } else if self.dock.diag.vuln.checked
            && (self.dock.diag.vuln.checked_packages > 0 || self.dock.diag.vuln.checked_containers > 0)
        {
            let hit_n = self.dock.diag.vuln.items.len() + self.dock.diag.vuln.eol_items.len();
            if self.dock.diag.vuln.error.is_some() && hit_n == 0 {
                fact_items.push((tr("漏洞库离线", "CVE DB offline").to_string(), c::ghost()));
            } else if hit_n == 0 {
                let lbl = if self.dock.diag.vuln.checked_containers > 0 {
                    if is_en() {
                        format!("0 CVEs ({} pkgs / {} containers)", self.dock.diag.vuln.checked_packages, self.dock.diag.vuln.checked_containers)
                    } else {
                        format!(
                            "漏洞 0 命中（{} 组件 / {} 容器）",
                            self.dock.diag.vuln.checked_packages, self.dock.diag.vuln.checked_containers
                        )
                    }
                } else if is_en() {
                    format!("0 CVEs ({} pkgs)", self.dock.diag.vuln.checked_packages)
                } else {
                    format!("漏洞 0 命中（{} 组件）", self.dock.diag.vuln.checked_packages)
                };
                fact_items.push((lbl, c::online()));
            } else {
                let any_crit = self
                    .dock
                    .diag
                    .vuln
                    .items
                    .iter()
                    .any(|p| p.findings.iter().any(|f| f.in_kev || f.severity.eq_ignore_ascii_case("CRITICAL")))
                    || self
                        .dock
                        .diag
                        .vuln
                        .eol_items
                        .iter()
                        .any(|e| e.severity.eq_ignore_ascii_case("CRITICAL"));
                fact_items.push((
                    if is_en() { format!("{hit_n} CVE(s) found") } else { format!("漏洞命中 {hit_n} 项") },
                    if any_crit { c::danger() } else { c::warn() },
                ));
            }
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
                    .child(stat_cell(tr("严重", "Critical"), report.critical_count, c::danger(), true))
                    .child(stat_cell(tr("告警", "Warning"), report.warn_count, c::warn(), false))
                    .child(stat_cell(tr("提示", "Info"), report.info_count, c::secondary(), false)),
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
                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if all_active { FontWeight::MEDIUM } else { FontWeight::NORMAL }).text_color(if all_active { c::text() } else { c::muted() }).child(tr("全部", "All")))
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

        let mut root = div().flex().flex_col().gap(px(14.0)).pb(px(32.0)).child(hero);

        // 1b. 三段式渐进加载进度提示条（服务端采集 / 桌面端在线漏洞比对）
        if self.dock.diag.probing || self.dock.diag.vuln_scanning {
            let probing = self.dock.diag.probing;
            let pkg_n = self.dock.diag.probe.software.packages.len();
            let ct_n = self.dock.diag.probe.container_software.len();
            let msg = if probing {
                tr("正在深度采集服务器配置、日志、核心组件与容器运行时版本…", "Collecting server config, logs, core packages, and container runtime versions…").to_string()
            } else if ct_n > 0 {
                if is_en() {
                    format!("Checking OSV.dev + CISA KEV ({pkg_n} host packages / {ct_n} containers)…")
                } else {
                    format!("正在联网比对 OSV.dev + CISA KEV 漏洞库（已采集 {pkg_n} 个宿主机组件 / {ct_n} 个容器）…")
                }
            } else if is_en() {
                format!("Checking OSV.dev + CISA KEV ({pkg_n} core packages)…")
            } else {
                format!("正在联网比对 OSV.dev + CISA KEV 漏洞库（已采集 {pkg_n} 个核心组件）…")
            };
            let step1_txt = if probing { tr("1/2 服务端采集", "1/2 Server probe") } else { tr("✓ 服务端采集", "✓ Server probe") };
            let step1_col = if probing { c::text() } else { c::online() };
            let step2_col = if probing { c::ghost() } else { c::text() };
            root = root.child(
                div()
                    .px(px(14.0))
                    .py(px(10.0))
                    .glass(t::RADIUS_MD, GlassStyle::CARD)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(9.0))
                            .child(crate::ui::dot_spinner(("diag-load-spin", 0), c::accent()))
                            .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(msg)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .font_family(MONO)
                            .text_size(px(t::TYPE_MICRO))
                            .child(div().text_color(step1_col).child(step1_txt))
                            .child(div().text_color(c::ghost()).child("→"))
                            .child(div().text_color(step2_col).child(tr("2/2 在线漏洞比对", "2/2 Online CVE check"))),
                    ),
            );
        }

        root = root.child(filter_bar);

        // 3. 空状态（全部健康或当前维度正常）
        let visible_items: Vec<&DiagItem> = report
            .items
            .iter()
            .filter(|i| filter.is_none_or(|f| i.layer == f))
            .collect();

        if visible_items.is_empty() {
            let (title_txt, desc_txt) = if report.items.is_empty() {
                (tr("所有 6 个巡检维度均通过", "All 6 inspection dimensions passed"), tr("宿主机资源、核心组件、应用容器、证书配置与后台任务均无异常。", "Host resources, core components, containers, certificates, and background tasks are all healthy."))
            } else {
                (tr("该维度状态正常", "No issues in this dimension"), tr("当前筛选的根因维度未发现异常，可切换其他维度或查看全部。", "No issues found for the selected filter. Switch dimensions or view all."))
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
                            button("diag-go-topo", IconName::Network, tr("前往服务拓扑", "Open Topology")).on_click(cx.listener(|this, _, _, cx| {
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
        let (sev_lbl, sev_col) = if item.layer == RootLayer::Vuln {
            if item.title.contains("严重漏洞") || item.title.contains("在野利用") || item.title.contains("严重风险") || item.title.contains("Critical") || item.title.contains("KEV") {
                (tr("严重", "Critical"), c::danger())
            } else if item.title.contains("高危漏洞") || item.title.contains("高危风险") || item.title.contains("High") {
                (tr("高危", "High"), rgb(0xFF7A45))
            } else if item.title.contains("中危漏洞") || item.title.contains("Medium") {
                (tr("中危", "Medium"), c::warn())
            } else {
                (tr("低危", "Low"), c::muted())
            }
        } else {
            let col = match item.severity {
                Severity::Critical => c::danger(),
                Severity::Warn => c::warn(),
                Severity::Info => c::secondary(),
            };
            (item.severity.label(), col)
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
                    .child(if is_open { tr("收起", "Collapse") } else { tr("详情", "Details") })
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
                    this.dock.notice = Some((tr("已复制该项脱敏诊断（Markdown）", "Copied redacted item diagnostics (Markdown)").into(), Instant::now()));
                    cx.notify();
                }))
                .child(icon(IconName::Copy, 11.0, c::muted()))
                .child(tr("复制", "Copy")),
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
                                    .child(sev_lbl),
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
                                        .child(if is_en() { format!("{} grouped", item.impact_count) } else { format!("归并 {} 项", item.impact_count) }),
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
                            .child(div().flex_shrink_0().text_color(c::ghost()).child(tr("原因", "Cause")))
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
                            .child(div().flex_shrink_0().text_color(c::ghost()).child(tr("建议", "Fix")))
                            .child({
                                if let Some((pfx, cmd_raw)) = item.fix.split_once("建议执行：").or_else(|| item.fix.split_once("Run: ")) {
                                    let cmd = cmd_raw.trim().to_string();
                                    let cmd_copy = cmd.clone();
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(div().text_color(c::muted()).child(if is_en() { format!("{pfx}Run:") } else { format!("{pfx}建议执行：") }))
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(3.5))
                                                .bg(c::field())
                                                .font_family(MONO)
                                                .text_size(px(t::TYPE_MICRO))
                                                .text_color(c::text())
                                                .child(cmd),
                                        )
                                        .child(
                                            div()
                                                .id(("diag-copy-cmd", idx))
                                                .h(px(20.0))
                                                .px(px(6.0))
                                                .rounded(px(3.5))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(c::hover()).text_color(c::text()))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(3.0))
                                                .text_size(px(10.5))
                                                .text_color(c::muted())
                                                .child(icon(IconName::Copy, 10.5, c::muted()))
                                                .child(tr("复制", "Copy"))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    cx.write_to_clipboard(ClipboardItem::new_string(cmd_copy.clone()));
                                                    this.dock.notice = Some((tr("已复制修复命令", "Copied fix command").into(), Instant::now()));
                                                    cx.notify();
                                                })),
                                        )
                                        .into_any_element()
                                } else {
                                    div().flex_1().min_w_0().text_color(c::muted()).child(item.fix.clone()).into_any_element()
                                }
                            }),
                    ),
            );

        if is_open && has_ev {
            let mut ev_box = div()
                .w_full()
                .min_w_0()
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
                .child(div().text_size(px(10.0)).text_color(c::ghost()).child(tr("诊断详情 · 已脱敏", "Diagnostic Details · Redacted")));
            for (ei, line) in ev_lines.iter().enumerate() {
                let lvl_parsed = [
                    ("[严重] ", tr("严重", "Critical"), c::danger()),
                    ("[高危] ", tr("高危", "High"), rgb(0xFF7A45)),
                    ("[中危] ", tr("中危", "Medium"), c::warn()),
                    ("[低危] ", tr("低危", "Low"), c::muted()),
                ]
                .into_iter()
                .find_map(|(pfx, lbl, col)| line.strip_prefix(pfx).map(|rest| (lbl, col, rest)));

                if let Some((lvl_lbl, lvl_col, rest)) = lvl_parsed {
                    let (is_kev, rest) = match rest.strip_prefix("[在野利用] ") {
                        Some(r) => (true, r),
                        None => (false, rest),
                    };
                    let (head_part, desc_part) = match rest.split_once(" — ") {
                        Some((h, d)) => (h, d.trim()),
                        None => (rest, ""),
                    };
                    let (cve_tok, meta_rest) = head_part
                        .split_once(" · ")
                        .map(|(a, b)| (a.trim(), b.trim()))
                        .unwrap_or((head_part.trim(), ""));
                    let cve_url = if cve_tok.starts_with("CVE-") {
                        Some(format!("https://nvd.nist.gov/vuln/detail/{cve_tok}"))
                    } else if cve_tok.starts_with("DSA-") || cve_tok.starts_with("DLA-") || cve_tok.starts_with("GHSA-") {
                        Some(format!("https://osv.dev/vulnerability/{cve_tok}"))
                    } else {
                        None
                    };
                    let cve_el: AnyElement = if let Some(url) = cve_url {
                        div()
                            .id(("diag-cve-lnk", idx * 100 + ei))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(lvl_col)
                            .child(cve_tok.to_string())
                            .child(div().text_size(px(10.0)).text_color(c::muted()).child("↗"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                cx.open_url(&url);
                            }))
                            .into_any_element()
                    } else {
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(lvl_col)
                            .child(cve_tok.to_string())
                            .into_any_element()
                    };
                    let mut head_row = div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(3.5))
                                .bg(lvl_col.opacity(0.16))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(lvl_col)
                                .child(lvl_lbl),
                        )
                        .when(is_kev, |d| {
                            d.child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(3.5))
                                    .bg(c::danger().opacity(0.18))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c::danger())
                                    .child(tr("在野利用", "KEV")),
                            )
                        })
                        .child(cve_el);

                    if !meta_rest.is_empty() {
                        for seg in meta_rest.split(" · ").map(str::trim).filter(|s| !s.is_empty()) {
                            if let Some(ease_val) = seg.strip_prefix("利用难度 ") {
                                let ease_col = if ease_val.starts_with("极易") {
                                    c::danger()
                                } else if ease_val.starts_with("较易") {
                                    rgb(0xFF7A45)
                                } else if ease_val.starts_with("中等") {
                                    c::warn()
                                } else {
                                    c::muted()
                                };
                                head_row = head_row.child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .rounded(px(3.5))
                                        .bg(ease_col.opacity(0.14))
                                        .border_1()
                                        .border_color(ease_col.opacity(0.35))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ease_col)
                                        .child(if is_en() { format!("Exploitability: {ease_val}") } else { format!("利用难度: {ease_val}") }),
                                );
                            } else if seg.starts_with("修复版本 ") {
                                head_row = head_row
                                    .child(div().text_color(c::ghost()).child("·"))
                                    .child(div().text_color(c::online().opacity(0.9)).child(seg.to_string()));
                            } else {
                                head_row = head_row
                                    .child(div().text_color(c::ghost()).child("·"))
                                    .child(div().text_color(c::muted()).child(seg.to_string()));
                            }
                        }
                    }

                    ev_box = ev_box.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .py(px(3.5))
                            .flex()
                            .flex_col()
                            .gap(px(3.5))
                            .child(head_row)
                            .when(!desc_part.is_empty(), |d| {
                                d.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .pl(px(2.0))
                                        .text_size(px(t::TYPE_MICRO))
                                        .line_height(px(16.0))
                                        .text_color(c::secondary())
                                        .child(desc_part.to_string()),
                                )
                            }),
                    );
                } else {
                    ev_box = ev_box.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .font_family(MONO)
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::secondary())
                            .child((*line).to_string()),
                    );
                }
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

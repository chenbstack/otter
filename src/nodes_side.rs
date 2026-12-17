//! 节点页侧栏和它的四个视图:主机、钥匙串、已知主机、日志。
//! 「主机」视图在 `nodes.rs`;这里是侧栏外壳和其余三个视图。

use super::*;
use crate::i18n::{is_en, tr};
use crate::nodes::NodesView;

impl Home {
    /// 节点页:左侧栏 + 右侧当前视图
    pub(crate) fn nodes_page(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let body = match self.nodes_view {
            NodesView::Hosts => self.hosts_view(window, cx),
            NodesView::Tunnels => self.tunnels_view(cx),
            NodesView::Keychain => self.keychain_view(cx),
            NodesView::BackupStores => self.backup_stores_view(cx),
            NodesView::KnownHosts => self.known_hosts_view(cx),
            NodesView::Logs => self.logs_page(cx),
            NodesView::Settings => self.settings_page(window, cx),
        };
        div().flex_1().min_h_0().flex().flex_row().child(self.nodes_side(cx)).child(body)
    }

    fn view_count(&self, v: NodesView) -> usize {
        match v {
            NodesView::Hosts => self.groups.iter().map(|g| g.nodes.len()).sum(),
            NodesView::Tunnels => {
                let running = self.tunnels.mgr.running_count();
                if running > 0 { running } else { self.tunnels.list.len() }
            }
            NodesView::Keychain => self.keys.len(),
            NodesView::BackupStores => self.bstores.len(),
            NodesView::KnownHosts => self.known_hosts.len() + self.grants.len(),
            // 日志条数没有参考意义,不显示
            NodesView::Logs | NodesView::Settings => 0,
        }
    }

    pub(crate) fn set_nodes_view(&mut self, v: NodesView, cx: &mut Context<Self>) {
        self.nodes_view = v;
        if v == NodesView::KnownHosts {
            self.known_hosts = crate::known_hosts::load();
            self.reload_grants();
        }
        if v == NodesView::Settings {
            self.load_mono_fonts(cx);
        }
        cx.notify();
    }

    fn nodes_side(&self, cx: &mut Context<Self>) -> Div {
        let mut col = div().w(px(NODES_SIDE_W)).flex_shrink_0().h_full().flex().flex_col().gap(px(6.0)).px(px(12.0)).pt(px(16.0)).pb(px(12.0)).bg(c::chrome()).border_r_1().border_color(c::border());
        for (i, v) in NodesView::ALL.into_iter().enumerate() {
            let active = self.nodes_view == v;
            let n = self.view_count(v);
            // 「设置」固定在侧栏最底部
            if v == NodesView::Settings {
                col = col.child(div().flex_1());
            }
            col = col.child(
                div()
                    .id(("nodes-side", i))
                    .relative()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .h(px(34.0))
                    .px(px(12.0))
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
                    .child(icon(v.icon(), 15.0, if active { c::accent() } else { c::ghost() }))
                    .child(div().flex_1().child(v.label()))
                    .children(crate::ui_ctl::is_recording().then(|| crate::ui_ctl::UiProbe::new("nav", v.label()).selected(active)))
                    .when(v == NodesView::Settings, |d| d.child(div().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(if cfg!(target_os = "macos") { "⌘," } else { "Ctrl+," })))
                    .when(n > 0, |d| {
                        d.child(
                            div()
                                .min_w(px(20.0))
                                .h(px(18.0))
                                .px(px(5.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(if active { c::accent_soft() } else { c::idle_soft() })
                                .text_size(px(t::TYPE_MICRO))
                                .font_family(MONO)
                                .text_color(if active { c::accent() } else { c::muted() })
                                .child(n.to_string()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.set_nodes_view(v, cx))),
            );
        }
        col
    }

    /// 非主机视图的外壳:标题、副标题、右侧操作,下面是内容
    pub(crate) fn side_view(title: &'static str, sub: &'static str, action: Option<Stateful<Div>>, body: AnyElement) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(10.0))
                    .px(px(CONTENT_PAD))
                    .pt(px(16.0))
                    .pb(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title))
                            .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(sub)),
                    )
                    .children(action),
            )
            .child(body)
    }

    /// 玻璃质感的行容器(与节点卡片同一套底色和描边)
    pub(crate) fn glass_row(id: impl Into<ElementId>) -> Stateful<Div> {
        div().id(id).glass(t::RADIUS_LG, GlassStyle::CARD).flex().flex_row().items_center().gap(px(12.0)).px(px(14.0)).min_h(px(46.0))
    }

    /// 列表卡片(和容器页同一套):圆角描边的外框,表头 + 行;自己撑满并滚动
    pub(crate) fn list_table(id: &'static str, header: Div, rows: Vec<Stateful<Div>>) -> Div {
        div().flex_1().min_h_0().flex().flex_col().px(px(CONTENT_PAD)).pb(px(CONTENT_PAD)).child(crate::pages::dockerpages::table(id, header, rows))
    }

    /// 同上,但不滚动、高度随内容(信任页里要叠两张)
    fn list_block(header: Div, rows: Vec<Stateful<Div>>) -> Div {
        div().mx(px(CONTENT_PAD)).flex().flex_col().flex_shrink_0().rounded(px(t::RADIUS_XL)).border_1().border_color(c::dialog_border()).overflow_hidden().child(
            header.h(px(34.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(12.0)).px(px(16.0)).border_b_1().border_color(c::border()),
        ).children(rows)
    }

    pub(crate) fn rows_scroll(id: &'static str, rows: Vec<Stateful<Div>>) -> Stateful<Div> {
        div().id(id).flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(6.0)).px(px(CONTENT_PAD)).pb(px(CONTENT_PAD)).children(rows)
    }

    // ---- 信任:已知主机 + Agent 授权 ----

    fn reload_grants(&mut self) {
        self.grants = self.store.as_ref().and_then(|s| s.list_grants().ok()).unwrap_or_default();
    }

    /// 撤销一条授权;这个 Agent 正在接管该节点的话,接管立刻结束
    fn revoke_grant(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(g) = self.grants.get(i).cloned() else { return };
        if let Some(s) = &self.store {
            if let Err(e) = s.grant_remove(&g.client_name, &g.parent_exe, g.node_id) {
                crate::logs::push(crate::logs::Level::Error, "Agent", format!("撤销授权失败: {e}"));
                return;
            }
        }
        let node = self.node_name(Some(g.node_id));
        crate::logs::push(crate::logs::Level::Info, "Agent", format!("已撤销 {} 对 {} 的接管授权", g.client_name, node));
        let live: Vec<u64> = self
            .workspace
            .tabs
            .iter()
            .filter(|t| t.node() == Some(g.node_id) && t.takeover.as_ref().is_some_and(|k| k.client_name == g.client_name))
            .map(|t| t.id)
            .collect();
        for id in live {
            self.end_takeover(id, Some("user_stopped"), window, cx);
        }
        self.reload_grants();
        cx.notify();
    }

    fn section_title(text: &'static str, n: usize) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(CONTENT_PAD))
            .pt(px(8.0))
            .pb(px(2.0))
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(text))
            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(n.to_string()))
    }

    fn section_empty(text: &'static str) -> Div {
        div().px(px(CONTENT_PAD)).py(px(10.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(text)
    }

    fn known_hosts_view(&self, cx: &mut Context<Self>) -> Div {
        use crate::pages::dockerpages::{head, row};
        let host_rows: Vec<Stateful<Div>> = self
            .known_hosts
            .iter()
            .enumerate()
            .map(|(i, h)| {
                row(("kh", i))
                    .group(format!("kh-{i}"))
                    .child(
                        div()
                            .w(px(220.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon(IconName::ShieldCheck, 15.0, c::online()))
                            .child(div().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(h.host.clone())),
                    )
                    .child(div().w(px(120.0)).flex_shrink_0().child(tag(h.algo.clone())))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(h.fingerprint.clone()))
                    .child(
                        div().w(px(40.0)).flex_shrink_0().flex().justify_end().child(
                            crate::pages::dockerpages::icon_btn(("kh-del", i), IconName::Trash, c::danger())
                                .opacity(0.0)
                                .group_hover(format!("kh-{i}"), |s| s.opacity(1.0))
                                .tooltip(|_, cx| cx.new(|_| crate::files::Tip(tr("删除记录", "Delete record").into())).into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(h) = this.known_hosts.get(i) {
                                        if crate::known_hosts::remove(h) {
                                            crate::logs::push(crate::logs::Level::Info, &h.host, "已删除已知主机记录");
                                        }
                                    }
                                    this.known_hosts = crate::known_hosts::load();
                                    cx.notify();
                                })),
                        ),
                    )
            })
            .collect();
        let hosts = Self::list_block(
            div()
                .child(head(tr("主机", "Host")).w(px(220.0)).flex_shrink_0())
                .child(head(tr("算法", "Algorithm")).w(px(120.0)).flex_shrink_0())
                .child(head(tr("指纹", "Fingerprint")).flex_1())
                .child(div().w(px(40.0)).flex_shrink_0()),
            host_rows,
        );
        let grant_rows: Vec<Stateful<Div>> = self
            .grants
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let when = chrono::DateTime::from_timestamp(g.created_at, 0)
                    .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                row(("grant", i))
                    .h(px(52.0))
                    .child(
                        div()
                            .w(px(220.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon(IconName::Bot, 15.0, c::accent()))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(g.client_name.clone()))
                                    .child(div().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(self.node_name(Some(g.node_id)))),
                            ),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(g.parent_exe.clone()))
                    .child(div().w(px(130.0)).flex_shrink_0().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(if g.expires_at > 0 {
                        let left = (g.expires_at - crate::store::now_secs()).max(0);
                        if is_en() {
                            format!("{}h {}m left", left / 3600, left % 3600 / 60)
                        } else {
                            format!("剩余 {} 小时 {} 分", left / 3600, left % 3600 / 60)
                        }
                    } else {
                        when
                    }))
                    .child(div().w(px(84.0)).flex_shrink_0().flex().justify_end().child(button("grant-revoke", IconName::Trash, tr("撤销", "Revoke")).id(("grant-revoke", i)).on_click(cx.listener(move |this, _, window, cx| this.revoke_grant(i, window, cx)))))
            })
            .collect();
        let grants = Self::list_block(
            div()
                .child(head("Agent").w(px(220.0)).flex_shrink_0())
                .child(head(tr("调用程序", "Caller")).flex_1())
                .child(head(tr("有效期 / 授权时间", "Expires / Granted")).w(px(130.0)).flex_shrink_0())
                .child(div().w(px(84.0)).flex_shrink_0()),
            grant_rows,
        );
        let body = div()
            .id("trust-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pb(px(CONTENT_PAD))
            .child(Self::section_title(tr("Agent 授权", "Agent Grants"), self.grants.len()))
            .child(if self.grants.is_empty() {
                Self::section_empty(tr("没有长期授权,Agent 每次接管都会先询问你", "No standing grants — agents will ask before every takeover")).into_any_element()
            } else {
                grants.into_any_element()
            })
            .child(Self::section_title(tr("已知主机", "Known Hosts"), self.known_hosts.len()))
            .child(if self.known_hosts.is_empty() {
                Self::section_empty(tr("还没有已知主机,首次连接并确认指纹后会记录在这里", "No known hosts yet — fingerprints are saved here on first connection")).into_any_element()
            } else {
                hosts.into_any_element()
            });
        Self::side_view(
            tr("信任", "Trust"),
            tr(
                "已信任的服务器指纹,以及被你「总是允许」接管的 Agent。服务器重装后指纹会变,可删除旧记录再重新连接",
                "Trusted server fingerprints and agents you've set to Always Allow. If a server is reinstalled, delete its old record and reconnect.",
            ),
            None,
            body.into_any_element(),
        )
    }

    // ---- 日志 ----

    /// 清空日志的确认框:内存和本地库里的一起清,Agent 审计也在其中
    pub(crate) fn logs_clear_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if !self.logs_clear_ask {
            return None;
        }
        let spec = crate::confirm::Confirm {
            ids: ["lc-cancel", "lc-ok"],
            title: tr("清空日志", "Clear Logs"),
            tile: Self::icon_tile(IconName::ScrollText, c::danger(), c::danger().opacity(0.18)).into_any_element(),
            name: tr("全部日志", "All Logs").into(),
            detail: if is_en() { format!("{} entries", crate::logs::len()) } else { format!("{} 条", crate::logs::len()) }.into(),
            points: vec![
                (IconName::ScrollText, c::danger(), tr("连接、认证、主机密钥记录一并清除", "Connection, authentication, and host key records will be cleared").into()),
                (IconName::ShieldCheck, c::danger(), tr("包括 Agent 的授权、接管和 sudo 审计记录", "Includes agent authorization, takeover, and sudo audit records").into()),
                (IconName::Trash, c::danger(), tr("已保存到本地库的也会删除,无法恢复", "Records saved in the local database will also be permanently deleted").into()),
            ],
            ok_label: tr("清空日志", "Clear Logs"),
            kind: crate::confirm::ConfirmKind::Danger,
            extra: None,
        };
        Some(self.delete_confirm("logs-clear-dialog", spec, |this| this.logs_clear_ask = false, |this, cx| {
            this.logs_clear_ask = false;
            crate::logs::clear();
            cx.notify();
        }, cx))
    }

    fn logs_page(&self, cx: &mut Context<Self>) -> Div {
        let verbose = self.logs_verbose;
        let entries: Vec<_> = crate::logs::snapshot().into_iter().filter(|e| verbose || e.level != crate::logs::Level::Debug).collect();
        let clear = button("logs-clear", IconName::Trash, tr("清空", "Clear")).on_click(cx.listener(|this, _, _, cx| {
            this.logs_clear_ask = true;
            cx.notify();
        }));
        let toggle = button("logs-verbose", if verbose { IconName::EyeOff } else { IconName::Eye }, if verbose { tr("隐藏详情", "Hide Details") } else { tr("显示详情", "Show Details") }).on_click(cx.listener(|this, _, _, cx| {
            this.logs_verbose = !this.logs_verbose;
            cx.notify();
        }));
        // 文件日志:在访达里选中它(含每条 ssh 命令的记录,排查问题先看它)
        let file = button("logs-file", IconName::FolderOpen, tr("日志文件", "Log File")).on_click(|_, _, _| {
            let p = crate::logs::file_path();
            let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
        });
        let actions = div().id("logs-actions").flex().flex_row().gap(px(8.0)).child(file).child(toggle).child(clear);
        let body = if entries.is_empty() {
            empty_state(IconName::ScrollText, tr("暂无日志", "No Logs"), tr("连接、认证、主机密钥等事件会记录在这里,保留 30 天", "Connection, authentication, and host key events are recorded here for 30 days")).into_any_element()
        } else {
            use crate::pages::dockerpages::{head, row};
            let rows: Vec<_> = entries
                .into_iter()
                .enumerate()
                .map(|(i, e)| {
                    let (ic, col) = match e.level {
                        crate::logs::Level::Debug => (IconName::Circle, c::ghost()),
                        crate::logs::Level::Info => (IconName::CircleCheck, c::online()),
                        crate::logs::Level::Warn => (IconName::TriangleAlert, c::warn()),
                        crate::logs::Level::Error => (IconName::CircleX, c::danger()),
                    };
                    row(("log", i))
                        .h(px(36.0))
                        .child(div().w(px(14.0)).flex_shrink_0().child(icon(ic, 14.0, col)))
                        .child(div().w(px(88.0)).flex_shrink_0().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(e.time))
                        .child(div().w(px(200.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::muted()).child(e.host))
                        .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(e.msg))
                })
                .collect();
            let header = div()
                .child(div().w(px(14.0)).flex_shrink_0())
                .child(head(tr("时间", "Time")).w(px(88.0)).flex_shrink_0())
                .child(head(tr("主机", "Host")).w(px(200.0)).flex_shrink_0())
                .child(head(tr("事件", "Event")).flex_1());
            Self::list_table("logs-scroll", header, rows).into_any_element()
        };
        Self::side_view(tr("日志", "Logs"), tr("每次连接一条汇总,分步细节点「显示详情」;最新的在上面", "One summary per connection — click Show Details for step-by-step logs; newest first"), Some(actions), body)
    }
}

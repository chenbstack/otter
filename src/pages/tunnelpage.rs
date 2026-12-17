//! SSH 端口转发隧道管理页(节点页侧栏「隧道」视图)与新建/编辑弹窗。
//! 仅支持精确单端口的本地转发(-L)和远程转发(-R),两端默认绑定 127.0.0.1。

use gpui_kit::component::input::InputState;

use super::super::*;
use crate::i18n::{is_en, tr};
use crate::store::{TunnelKind, TunnelRow};
use crate::tunnel::{TunnelManager, TunnelState, fmt_bytes};
use crate::ui::{MenuItem, select_search};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TunnelFilter {
    #[default]
    All,
    Local,
    Remote,
}

pub(crate) struct TunnelModal {
    /// None = 新建, Some(id) = 编辑
    pub edit_id: Option<i64>,
    pub kind: TunnelKind,
    pub node_id: Option<NodeId>,
    pub node_open: bool,
    pub node_q: Entity<InputState>,
    pub name: Entity<InputState>,
    pub local_host: Entity<InputState>,
    pub local_port: Entity<InputState>,
    pub remote_host: Entity<InputState>,
    pub remote_port: Entity<InputState>,
    pub auto_reconnect: bool,
    pub err: Option<String>,
}

#[derive(Default)]
pub(crate) struct TunnelUi {
    pub list: Vec<TunnelRow>,
    pub mgr: TunnelManager,
    pub filter: TunnelFilter,
    pub modal: Option<TunnelModal>,
    pub del: Option<TunnelRow>,
    pub polling: bool,
    pub copied_id: Option<(i64, std::time::Instant)>,
}

/// 从 Docker 端口映射字符串(如 `127.0.0.1:5432->5432/tcp`、`0.0.0.0:8080->80/tcp`、`443->443/tcp`)解析宿主机端口
pub(crate) fn parse_host_port(spec: &str) -> Option<u16> {
    let host_side = spec.split("->").next()?.trim();
    let port_part = host_side.rsplit(':').next().unwrap_or(host_side);
    let first = port_part.split('-').next().unwrap_or(port_part).trim();
    first.parse::<u16>().ok().filter(|&p| p > 0)
}

impl Home {
    pub(crate) fn reload_tunnels(&mut self) {
        self.tunnels.list = self.store.as_ref().and_then(|s| s.list_tunnels().ok()).unwrap_or_default();
    }

    pub(crate) fn tunnel_ensure_poll(&mut self, cx: &mut Context<Self>) {
        if self.tunnels.polling || !self.tunnels.mgr.any_active() {
            return;
        }
        self.tunnels.polling = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
                let keep = this
                    .update(cx, |h, cx| {
                        let active = h.tunnels.mgr.any_active();
                        cx.notify();
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
            let _ = this.update(cx, |h, _| h.tunnels.polling = false);
        })
        .detach();
    }

    pub(crate) fn tunnel_toggle(&mut self, id: i64, cx: &mut Context<Self>) {
        let snap = self.tunnels.mgr.snapshot(id);
        if snap.state.is_active() {
            self.tunnels.mgr.stop(id);
            cx.notify();
            return;
        }
        let Some(row) = self.tunnels.list.iter().find(|t| t.id == id).cloned() else { return };
        let conn = self.conn_for(row.node_id);
        self.tunnels.mgr.start(row, conn);
        self.tunnel_ensure_poll(cx);
        cx.notify();
    }

    /// 打开新建或编辑隧道弹窗
    pub(crate) fn tunnel_open_modal(&mut self, edit: Option<TunnelRow>, window: &mut Window, cx: &mut Context<Self>) {
        let first_node = self.groups.iter().flat_map(|g| g.nodes.iter()).next().map(|n| n.id);
        let mk = |ph: &str, val: &str, window: &mut Window, cx: &mut Context<Self>| {
            let ph = ph.to_string();
            let val = val.to_string();
            let e = cx.new(|cx| InputState::new(window, cx).placeholder(ph).default_value(val));
            cx.observe(&e, |_, _, cx| cx.notify()).detach();
            e
        };
        let (edit_id, kind, node_id, name_v, lh_v, lp_v, rh_v, rp_v, auto_reconnect) = match edit {
            Some(r) => (
                Some(r.id),
                r.kind,
                Some(r.node_id),
                r.name,
                r.local_host,
                r.local_port.to_string(),
                r.remote_host,
                r.remote_port.to_string(),
                r.auto_reconnect,
            ),
            None => (None, TunnelKind::Local, first_node, String::new(), "127.0.0.1".into(), String::new(), "127.0.0.1".into(), String::new(), true),
        };
        self.tunnels.modal = Some(TunnelModal {
            edit_id,
            kind,
            node_id,
            node_open: false,
            node_q: mk(tr("搜索主机名或地址…", "Search host or address…"), "", window, cx),
            name: mk(tr("如 PostgreSQL 隧道(可留空自动生成)", "e.g. PostgreSQL tunnel (auto-generated if blank)"), &name_v, window, cx),
            local_host: mk("127.0.0.1", &lh_v, window, cx),
            local_port: mk(tr("如 15432", "e.g. 15432"), &lp_v, window, cx),
            remote_host: mk("127.0.0.1", &rh_v, window, cx),
            remote_port: mk(tr("如 5432", "e.g. 5432"), &rp_v, window, cx),
            auto_reconnect,
            err: None,
        });
        cx.notify();
    }

    pub(crate) fn tunnel_find_local(&self, node_id: NodeId, remote_port: u16) -> Option<(TunnelRow, crate::tunnel::TunnelSnapshot)> {
        let mut fallback = None;
        for row in self.tunnels.list.iter().filter(|t| t.node_id == node_id && t.kind == TunnelKind::Local && t.remote_port == remote_port) {
            let snap = self.tunnels.mgr.snapshot(row.id);
            if snap.state.is_running() {
                return Some((row.clone(), snap));
            }
            if fallback.is_none() {
                fallback = Some((row.clone(), snap));
            }
        }
        fallback
    }

    pub(crate) fn tunnel_running_for_node(&self, node_id: NodeId) -> usize {
        self.tunnels
            .list
            .iter()
            .filter(|t| t.node_id == node_id && self.tunnels.mgr.snapshot(t.id).state.is_active())
            .count()
    }

    pub(crate) fn tunnel_start_id(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.tunnels.mgr.snapshot(id).state.is_active() {
            return;
        }
        let Some(row) = self.tunnels.list.iter().find(|t| t.id == id).cloned() else { return };
        let conn = self.conn_for(row.node_id);
        self.tunnels.mgr.start(row, conn);
        self.tunnel_ensure_poll(cx);
        cx.notify();
    }

    pub(crate) fn tunnel_stop_id(&mut self, id: i64, cx: &mut Context<Self>) {
        self.tunnels.mgr.stop(id);
        cx.notify();
    }

    pub(crate) fn tunnel_delete_id(&mut self, id: i64, cx: &mut Context<Self>) {
        self.tunnels.mgr.stop(id);
        if let Some(st) = self.store.as_ref() {
            let _ = st.delete_tunnel(id);
            self.reload_tunnels();
        } else {
            self.tunnels.list.retain(|x| x.id != id);
        }
        cx.notify();
    }

    pub(crate) fn tunnel_open_modal_for_node(&mut self, node_id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        self.tunnel_open_modal(None, window, cx);
        if let Some(m) = self.tunnels.modal.as_mut() {
            m.node_id = Some(node_id);
        }
        cx.notify();
    }

    /// 挑选一个本机真正空闲的监听端口:同时避开已有本地转发隧道与本机其他进程占用的端口
    pub(crate) fn pick_free_local_port(&self, preferred: u16) -> u16 {
        let mut port = if preferred < 1024 { preferred.saturating_add(10000) } else { preferred };
        for _ in 0..200 {
            let used_by_tunnel = self.tunnels.list.iter().any(|t| t.kind == TunnelKind::Local && t.local_port == port);
            if !used_by_tunnel && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return port;
            }
            port = if port == u16::MAX { 10000 } else { port + 1 };
            if port < 1024 {
                port = 10000;
            }
        }
        port
    }

    /// 供数据库/容器/防火墙等场景一键预填新建本地转发隧道(留在当前页直接弹窗)
    pub(crate) fn tunnel_open_preset(&mut self, node_id: NodeId, name: String, remote_port: u16, window: &mut Window, cx: &mut Context<Self>) {
        self.tunnel_open_preset_to(node_id, name, "127.0.0.1".into(), remote_port, window, cx);
    }

    /// 同 `tunnel_open_preset`,但可指定远端目标地址(如未映射宿主机端口的容器内网 IP)
    pub(crate) fn tunnel_open_preset_to(&mut self, node_id: NodeId, name: String, remote_host: String, remote_port: u16, window: &mut Window, cx: &mut Context<Self>) {
        let local_port = self.pick_free_local_port(remote_port);
        let preset = TunnelRow {
            id: 0,
            name,
            node_id,
            kind: TunnelKind::Local,
            local_host: "127.0.0.1".into(),
            local_port,
            remote_host,
            remote_port,
            auto_reconnect: true,
        };
        self.tunnel_open_modal(Some(preset), window, cx);
        if let Some(m) = self.tunnels.modal.as_mut() {
            m.edit_id = None;
        }
        cx.notify();
    }

    /// 供网站页等场景一键预填新建远程转发(-R)隧道
    pub(crate) fn tunnel_open_remote_preset(&mut self, node_id: NodeId, name: String, local_port: u16, remote_port: u16, window: &mut Window, cx: &mut Context<Self>) {
        let preset = TunnelRow {
            id: 0,
            name,
            node_id,
            kind: TunnelKind::Remote,
            local_host: "127.0.0.1".into(),
            local_port,
            remote_host: "127.0.0.1".into(),
            remote_port,
            auto_reconnect: true,
        };
        self.tunnel_open_modal(Some(preset), window, cx);
        if let Some(m) = self.tunnels.modal.as_mut() {
            m.edit_id = None;
        }
        cx.notify();
    }

    /// 一键创建并立即启动本地转发隧道(用于数据库「连接信息」弹窗内免跳转直开)
    pub(crate) fn tunnel_quick_create_local(&mut self, node_id: NodeId, name: String, remote_port: u16, cx: &mut Context<Self>) {
        self.tunnel_quick_create_local_to(node_id, name, "127.0.0.1".into(), remote_port, cx);
    }

    /// 同 `tunnel_quick_create_local`,支持指定远端目标地址(如容器内网 IP)
    pub(crate) fn tunnel_quick_create_local_to(&mut self, node_id: NodeId, name: String, remote_host: String, remote_port: u16, cx: &mut Context<Self>) {
        if let Some((row, snap)) = self.tunnel_find_local(node_id, remote_port) {
            if !snap.state.is_active() {
                self.tunnel_start_id(row.id, cx);
            }
            return;
        }
        let local_port = self.pick_free_local_port(remote_port);
        let mut row = TunnelRow {
            id: 0,
            name,
            node_id,
            kind: TunnelKind::Local,
            local_host: "127.0.0.1".into(),
            local_port,
            remote_host,
            remote_port,
            auto_reconnect: true,
        };
        let saved_id = if let Some(st) = self.store.as_ref() {
            st.add_tunnel(&row)
        } else {
            let nid = self.tunnels.list.iter().map(|x| x.id).max().unwrap_or(0) + 1;
            row.id = nid;
            self.tunnels.list.insert(0, row.clone());
            Ok(nid)
        };
        if let Ok(id) = saved_id {
            row.id = id;
            if self.store.is_some() {
                self.reload_tunnels();
            }
            let conn = self.conn_for(row.node_id);
            self.tunnels.mgr.start(row, conn);
            self.tunnel_ensure_poll(cx);
            cx.notify();
        }
    }

    /// 一键将已有隧道的远端地址更新为指定地址(如容器内网 IP)并立即重启生效
    pub(crate) fn tunnel_update_remote_host(&mut self, id: i64, remote_host: String, cx: &mut Context<Self>) {
        let Some(mut row) = self.tunnels.list.iter().find(|t| t.id == id).cloned() else { return };
        row.remote_host = remote_host;
        if let Some(st) = self.store.as_ref() {
            let _ = st.update_tunnel(&row);
            self.reload_tunnels();
        } else if let Some(slot) = self.tunnels.list.iter_mut().find(|x| x.id == id) {
            *slot = row.clone();
        }
        let conn = self.conn_for(row.node_id);
        self.tunnels.mgr.start(row, conn);
        self.tunnel_ensure_poll(cx);
        cx.notify();
    }

    /// 容器/防火墙端口一键通过本地隧道访问:已有则直接启动/打开,没有则弹出预填表单
    pub(crate) fn tunnel_quick_local(&mut self, node_id: NodeId, name: String, remote_port: u16, open_browser: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((row, snap)) = self.tunnel_find_local(node_id, remote_port) {
            let url = format!("http://127.0.0.1:{}", row.local_port);
            if snap.state.is_running() {
                if open_browser {
                    crate::update::open_page(&url);
                } else {
                    self.dock.notice = Some((if is_en() { format!("Tunnel \"{}\" running: 127.0.0.1:{}", row.name, row.local_port) } else { format!("隧道「{}」运行中:127.0.0.1:{}", row.name, row.local_port) }.into(), std::time::Instant::now()));
                    cx.notify();
                }
                return;
            }
            let tid = row.id;
            let lp = row.local_port;
            let rname = row.name.clone();
            self.tunnel_start_id(tid, cx);
            self.dock.notice = Some((if is_en() { format!("Started tunnel \"{rname}\" (127.0.0.1:{lp})") } else { format!("已启动隧道「{rname}」(127.0.0.1:{lp})") }.into(), std::time::Instant::now()));
            cx.notify();
            if open_browser {
                cx.spawn(async move |this, cx| {
                    for _ in 0..25 {
                        cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                        let ready = this
                            .update(cx, |h, _| h.tunnels.mgr.snapshot(tid).state.is_running())
                            .unwrap_or(false);
                        if ready {
                            crate::update::open_page(&url);
                            break;
                        }
                    }
                })
                .detach();
            }
            return;
        }
        self.tunnel_open_preset(node_id, name, remote_port, window, cx);
    }

    /// 可点击的端口胶囊:点一下通过 SSH 本地隧道访问(运行中绿标高亮,悬停有明确提示)
    pub(crate) fn tunnel_port_pill(&self, id: (&'static str, usize), label: String, ct_name: String, port: u16, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let nid = self.sel;
        let existing = self.tunnel_find_local(nid, port);
        let running_lp = existing.as_ref().and_then(|(r, s)| s.state.is_running().then_some(r.local_port));
        let stopped_lp = existing.as_ref().and_then(|(r, s)| (!s.state.is_running()).then_some(r.local_port));
        let tip_text = if let Some(lp) = running_lp {
            if is_en() { format!("SSH tunnel running (127.0.0.1:{lp}) · Click to open in browser") } else { format!("SSH 隧道运行中 (127.0.0.1:{lp}) · 点击在浏览器打开") }
        } else if let Some(lp) = stopped_lp {
            if is_en() { format!("Click to start SSH tunnel (127.0.0.1:{lp}) and open") } else { format!("点击启动已有 SSH 隧道 (127.0.0.1:{lp}) 并打开") }
        } else {
            if is_en() { format!("Click to create SSH local tunnel for {ct_name}:{port}") } else { format!("点击为 {ct_name}:{port} 建立 SSH 本地转发隧道") }
        };
        let tun_name = format!("{ct_name} :{port}");
        let mut pill = div()
            .id(id)
            .h(px(if compact { 20.0 } else { 22.0 }))
            .px(px(if compact { 6.0 } else { 7.0 }))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .rounded(px(t::RADIUS_SM))
            .font_family(MONO)
            .text_size(px(if compact { t::TYPE_MICRO } else { t::TYPE_CAPTION }))
            .cursor_pointer()
            .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(tip_text.clone())).into())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.tunnel_quick_local(nid, tun_name.clone(), port, true, window, cx);
            }));
        if running_lp.is_some() {
            pill = pill
                .bg(c::online_soft())
                .border_1()
                .border_color(c::online().opacity(0.35))
                .text_color(c::online())
                .hover(|s| s.bg(c::online().opacity(0.22)))
                .child(div().size(px(5.0)).rounded_full().bg(c::online()));
        } else if stopped_lp.is_some() {
            pill = pill
                .bg(c::accent_soft())
                .text_color(c::accent())
                .hover(|s| s.bg(c::accent().opacity(0.22)));
        } else {
            pill = pill
                .bg(c::idle_soft())
                .text_color(c::secondary())
                .hover(|s| s.bg(c::accent_soft()).text_color(c::accent()));
        }
        pill.child(SharedString::from(label)).into_any_element()
    }

    fn tunnel_save(&mut self, start_after: bool, cx: &mut Context<Self>) {
        let Some(m) = self.tunnels.modal.as_ref() else { return };
        let Some(node_id) = m.node_id else {
            if let Some(m) = self.tunnels.modal.as_mut() {
                m.err = Some(tr("请先选择一个主机", "Select a host first").into());
            }
            cx.notify();
            return;
        };
        let lh = m.local_host.read(cx).value().trim().to_string();
        let rh = m.remote_host.read(cx).value().trim().to_string();
        let lp = m.local_port.read(cx).value().trim().parse::<u16>().ok().filter(|&p| p > 0);
        let rp = m.remote_port.read(cx).value().trim().parse::<u16>().ok().filter(|&p| p > 0);
        let (Some(local_port), Some(remote_port)) = (lp, rp) else {
            if let Some(m) = self.tunnels.modal.as_mut() {
                m.err = Some(tr("请填写合法的端口号(1-65535)", "Enter a valid port number (1-65535)").into());
            }
            cx.notify();
            return;
        };
        let local_host = if lh.is_empty() { "127.0.0.1".into() } else { lh };
        let remote_host = if rh.is_empty() { "127.0.0.1".into() } else { rh };
        let raw_name = m.name.read(cx).value().trim().to_string();
        let name = if raw_name.is_empty() {
            match m.kind {
                TunnelKind::Local => if is_en() { format!("Local :{local_port} ← :{remote_port}") } else { format!("本地 :{local_port} ← :{remote_port}") },
                TunnelKind::Remote => if is_en() { format!("Remote :{remote_port} ← :{local_port}") } else { format!("远程 :{remote_port} ← :{local_port}") },
            }
        } else {
            raw_name
        };
        let mut row = TunnelRow {
            id: m.edit_id.unwrap_or(0),
            name,
            node_id,
            kind: m.kind,
            local_host,
            local_port,
            remote_host,
            remote_port,
            auto_reconnect: m.auto_reconnect,
        };
        let edit_id = m.edit_id;
        let saved_id = if let Some(st) = self.store.as_ref() {
            match edit_id {
                Some(id) => match st.update_tunnel(&row) {
                    Ok(()) => Ok(id),
                    Err(e) => Err(e),
                },
                None => st.add_tunnel(&row),
            }
        } else {
            // demo 模式仅内存
            if let Some(id) = edit_id {
                if let Some(slot) = self.tunnels.list.iter_mut().find(|x| x.id == id) {
                    *slot = row.clone();
                }
                Ok(id)
            } else {
                let nid = self.tunnels.list.iter().map(|x| x.id).max().unwrap_or(0) + 1;
                row.id = nid;
                self.tunnels.list.insert(0, row.clone());
                Ok(nid)
            }
        };
        match saved_id {
            Ok(id) => {
                row.id = id;
                if self.store.is_some() {
                    self.reload_tunnels();
                }
                self.tunnels.modal = None;
                let was_active = self.tunnels.mgr.snapshot(id).state.is_active();
                if was_active || start_after {
                    let conn = self.conn_for(row.node_id);
                    self.tunnels.mgr.start(row, conn);
                    self.tunnel_ensure_poll(cx);
                }
                cx.notify();
            }
            Err(e) => {
                if let Some(m) = self.tunnels.modal.as_mut() {
                    m.err = Some(e);
                }
                cx.notify();
            }
        }
    }

    pub(crate) fn tunnel_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cur_nid = self.sel;
        let all_btn = crate::node_form::ctl_btn("tun-all-btn", Some(IconName::ArrowRightLeft), tr("全部主机隧道", "All Host Tunnels"), crate::ui::SEARCH_H).on_click(cx.listener(|this, _, _, cx| {
            this.workspace.active = None;
            this.nodes_view = crate::nodes::NodesView::Tunnels;
            cx.notify();
        }));
        let new_btn = div()
            .id("tun-panel-new")
            .h(px(crate::ui::SEARCH_H))
            .px(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .rounded(px(t::RADIUS_MD))
            .bg(c::accent())
            .text_size(px(t::TYPE_CONTROL))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c::on_accent())
            .cursor_pointer()
            .hover(|s| s.opacity(0.9))
            .child(icon(IconName::Plus, 13.0, c::on_accent()))
            .child(tr("新建隧道", "New Tunnel"))
            .on_click(cx.listener(move |this, _, window, cx| this.tunnel_open_modal_for_node(cur_nid, window, cx)));
        vec![all_btn.into_any_element(), new_btn.into_any_element()]
    }

    pub(crate) fn tunnel_panel_page(&self, cx: &mut Context<Self>) -> AnyElement {
        self.tunnels_content(Some(self.sel), false, cx)
    }

    pub(crate) fn tunnels_view(&self, cx: &mut Context<Self>) -> Div {
        let new_btn = div()
            .id("tun-new")
            .h(px(30.0))
            .px(px(12.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .rounded(px(t::RADIUS_MD))
            .bg(c::accent())
            .text_size(px(t::TYPE_CONTROL))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c::on_accent())
            .cursor_pointer()
            .hover(|s| s.opacity(0.9))
            .child(icon(IconName::Plus, 13.0, c::on_accent()))
            .child(tr("新建隧道", "New Tunnel"))
            .on_click(cx.listener(|this, _, window, cx| this.tunnel_open_modal(None, window, cx)));

        let content = self.tunnels_content(None, true, cx);
        Self::side_view(tr("隧道", "Tunnels"), tr("精确单端口 SSH 转发(本地转发 -L / 远程转发 -R),默认仅绑定 127.0.0.1", "Single-port SSH forwarding (Local -L / Remote -R), bound to 127.0.0.1 by default"), Some(new_btn), content)
    }

    fn tunnels_content(&self, node_filter: Option<NodeId>, with_pad: bool, cx: &mut Context<Self>) -> AnyElement {
        let scoped: Vec<&TunnelRow> = self
            .tunnels
            .list
            .iter()
            .filter(|t| node_filter.is_none_or(|nid| t.node_id == nid))
            .collect();
        let all_n = scoped.len();
        let local_n = scoped.iter().filter(|t| t.kind == TunnelKind::Local).count();
        let remote_n = scoped.iter().filter(|t| t.kind == TunnelKind::Remote).count();
        let running_n = scoped.iter().filter(|t| self.tunnels.mgr.snapshot(t.id).state.is_running()).count();

        let filter_chip = |id: &'static str, label: String, f: TunnelFilter| {
            let on = self.tunnels.filter == f;
            super::syspages::chip((id, 0usize), label, on).on_click(cx.listener(move |this, _, _, cx| {
                this.tunnels.filter = f;
                cx.notify();
            }))
        };

        let bar = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(filter_chip("tun-f-all", format!("{} {all_n}", tr("全部", "All")), TunnelFilter::All))
                    .child(filter_chip("tun-f-loc", format!("{} {local_n}", tr("本地转发", "Local (-L)")), TunnelFilter::Local))
                    .child(filter_chip("tun-f-rem", format!("{} {remote_n}", tr("远程转发", "Remote (-R)")), TunnelFilter::Remote)),
            )
            .when(running_n > 0, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::online())
                        .child(div().size(px(6.0)).rounded_full().bg(c::online()))
                        .child(SharedString::from(format!("{} {running_n}", tr("运行中", "Running")))),
                )
            });

        let filtered: Vec<&TunnelRow> = scoped
            .into_iter()
            .filter(|t| match self.tunnels.filter {
                TunnelFilter::All => true,
                TunnelFilter::Local => t.kind == TunnelKind::Local,
                TunnelFilter::Remote => t.kind == TunnelKind::Remote,
            })
            .collect();

        let body: AnyElement = if filtered.is_empty() {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .py(px(60.0))
                .child(div().size(px(44.0)).flex().items_center().justify_center().rounded(px(t::RADIUS_LG)).bg(c::field()).border_1().border_color(c::border()).child(icon(IconName::ArrowRightLeft, 20.0, c::muted())))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(if all_n == 0 {
                    if node_filter.is_some() { tr("这台主机还没有 SSH 隧道", "No SSH tunnels on this host") } else { tr("还没有 SSH 隧道", "No SSH tunnels yet") }
                } else {
                    tr("当前筛选下没有隧道", "No tunnels match this filter")
                }))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("通过精确单端口转发安全访问远程 127.0.0.1 数据库与内网服务", "Securely access remote 127.0.0.1 databases and internal services via single-port SSH forwarding")))
                .into_any_element()
        } else {
            let show_host = node_filter.is_none();
            let th = |label: &'static str| div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(c::ghost()).child(label);
            let header = div()
                .h(px(34.0))
                .px(px(14.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .bg(if c::is_light() { c::sunken() } else { c::sunken().opacity(0.45) })
                .border_b_1()
                .border_color(c::line())
                .child(th(tr("隧道", "Tunnel")).w(px(275.0)).flex_shrink_0())
                .child(th(tr("转发链路", "Forwarding Route")).flex_1().min_w(px(320.0)))
                .child(th(tr("状态 / 流量", "Status / Traffic")).w(px(140.0)).flex_shrink_0())
                .child(th(tr("操作", "Actions")).w(px(148.0)).flex_shrink_0().flex().justify_end());
            let rows: Vec<Div> = filtered.iter().enumerate().map(|(i, row)| self.tunnel_row(row, i, show_host, i + 1 == filtered.len(), cx)).collect();
            let table = div()
                .w_full()
                .rounded(px(t::RADIUS_LG))
                .when(c::is_light(), |d| d.bg(c::field()))
                .border_1()
                .border_color(c::dialog_border())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(header)
                .children(rows);
            if with_pad {
                div().id("tun-scroll").flex_1().min_h_0().overflow_y_scroll().pb(px(20.0)).child(table).into_any_element()
            } else {
                div().pb(px(20.0)).child(table).into_any_element()
            }
        };

        div()
            .flex_1()
            .min_h_0()
            .when(with_pad, |d| d.px(px(CONTENT_PAD)))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(bar)
            .child(body)
            .into_any_element()
    }

    fn tunnel_row(&self, row: &TunnelRow, idx: usize, show_host: bool, is_last: bool, cx: &mut Context<Self>) -> Div {
        let snap = self.tunnels.mgr.snapshot(row.id);
        let active = snap.state.is_active();
        let is_local = row.kind == TunnelKind::Local;
        let node = self.node_by_id(row.node_id);
        let node_name = node.map(|n| n.name.clone()).unwrap_or_else(|| format!("{} #{}", tr("主机", "Host"), row.node_id.0));
        let node_addr = node.map(|n| n.user_host.clone()).unwrap_or_default();

        let (st_text, st_color, st_bg) = match &snap.state {
            TunnelState::Running => (tr("运行中", "Running").to_string(), c::online(), c::online_soft()),
            TunnelState::Connecting => (tr("连接中…", "Connecting…").to_string(), c::accent(), c::accent_soft()),
            TunnelState::Reconnecting(n) => (if is_en() { format!("Reconnecting #{n}") } else { format!("重连中 #{n}") }, c::warn(), c::warn_soft()),
            TunnelState::Error(_) => (tr("异常", "Error").to_string(), c::danger(), c::danger().opacity(0.12)),
            TunnelState::Stopped => (tr("已停止", "Stopped").to_string(), c::muted(), c::idle_soft()),
        };

        let (kind_tag, kind_fg, kind_bg) = if is_local {
            ("-L", c::net(), c::net().opacity(0.12))
        } else {
            ("-R", c::disk(), c::disk().opacity(0.12))
        };

        let tid = row.id;
        let row_edit = row.clone();
        let row_del = row.clone();
        let local_addr = format!("{}:{}", row.local_host, row.local_port);
        let remote_addr = format!("{}:{}", row.remote_host, row.remote_port);
        let copied = self.tunnels.copied_id.is_some_and(|(id, at)| id == row.id && at.elapsed() < std::time::Duration::from_secs(2));
        let copy_addr = local_addr.clone();
        let copy_addr_inline = local_addr.clone();
        let open_url = format!("http://{}:{}", if row.local_host == "0.0.0.0" { "127.0.0.1" } else { &row.local_host }, row.local_port);

        let err_text = match &snap.state {
            TunnelState::Error(msg) => Some(msg.clone()),
            _ => snap.last_err.clone(),
        };

        let name_col = div()
            .w(px(275.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(if snap.state.is_running() {
                c::online()
            } else if matches!(snap.state, TunnelState::Error(_)) {
                c::danger()
            } else if active {
                c::warn()
            } else {
                c::ghost().opacity(0.45)
            }))
            .child(div().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(SharedString::from(row.name.clone())))
            .child(
                div()
                    .h(px(17.0))
                    .px(px(5.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .rounded(px(4.0))
                    .bg(kind_bg)
                    .font_family(MONO)
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(kind_fg)
                    .child(kind_tag),
            );

        let arrow = || icon(if is_local { IconName::ArrowLeft } else { IconName::ArrowRight }, 12.0, kind_fg);
        let docker_cname = crate::tunnel::docker_target(&row.remote_host).map(str::to_string);
        let tip_data = TunnelFlowTip {
            is_local,
            local_addr: local_addr.clone(),
            remote_host: row.remote_host.clone(),
            remote_port: row.remote_port,
            resolved_remote: snap.resolved_remote.clone(),
            node_name: node_name.clone(),
            node_addr,
            auto_reconnect: row.auto_reconnect,
        };
        let remote_el: AnyElement = if let Some(cname) = docker_cname {
            div()
                .h(px(20.0))
                .px(px(7.0))
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .rounded(px(t::RADIUS_SM))
                .bg(c::accent_soft())
                .text_size(px(t::TYPE_MICRO))
                .text_color(c::accent())
                .child(icon(IconName::Container, 11.0, c::accent()))
                .child(div().min_w_0().truncate().font_family(MONO).child(SharedString::from(format!("{cname}:{}", row.remote_port))))
                .into_any_element()
        } else {
            div()
                .min_w_0()
                .truncate()
                .font_family(MONO)
                .text_color(if is_local { c::muted() } else { c::text() })
                .when(!is_local, |d| d.font_weight(FontWeight::MEDIUM))
                .child(SharedString::from(remote_addr))
                .into_any_element()
        };
        let flow_col = div()
            .id(("tun-flow", idx))
            .flex_1()
            .min_w(px(320.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.0))
            .text_size(px(t::TYPE_CAPTION))
            .child(
                div()
                    .id(("tun-addr", idx))
                    .flex_shrink_0()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(if c::is_light() { c::sunken() } else { c::sunken().opacity(0.55) })
                    .cursor_pointer()
                    .hover(|s| s.bg(c::field_hover()))
                    .font_family(MONO)
                    .text_color(if is_local { c::text() } else { c::muted() })
                    .when(is_local, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(SharedString::from(local_addr))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_addr_inline.clone()));
                        this.tunnels.copied_id = Some((tid, std::time::Instant::now()));
                        cx.notify();
                    })),
            )
            .child(arrow())
            .when(show_host, |d| {
                d.child(
                    div()
                        .h(px(20.0))
                        .px(px(7.0))
                        .flex_shrink_0()
                        .max_w(px(180.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::idle_soft())
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::secondary())
                        .child(icon(IconName::Server, 10.0, c::muted()))
                        .child(div().min_w_0().truncate().child(SharedString::from(node_name.clone()))),
                )
                .child(arrow())
            })
            .child(remote_el)
            .tooltip(move |_, cx| {
                let d = tip_data.clone();
                cx.new(|_| d).into()
            });

        let status_col: AnyElement = if snap.state.is_running() {
            div()
                .w(px(140.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(c::online()).child(tr("运行中", "Running")))
                        .child(div().font_family(MONO).text_size(px(10.0)).text_color(c::ghost()).child(SharedString::from(if is_en() { format!("{} conn", snap.active_conns) } else { format!("{} 连接", snap.active_conns) }))),
                )
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(10.0))
                        .text_color(c::muted())
                        .child(SharedString::from(format!("↑{}  ↓{}", fmt_bytes(snap.bytes_up), fmt_bytes(snap.bytes_down)))),
                )
                .into_any_element()
        } else {
            div()
                .w(px(140.0))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .h(px(20.0))
                        .px(px(7.0))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .rounded_full()
                        .bg(st_bg)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(st_color)
                        .child(div().size(px(5.0)).rounded_full().bg(st_color))
                        .child(SharedString::from(st_text)),
                )
                .into_any_element()
        };

        let mut acts = div()
            .w(px(148.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(2.0));
        if is_local {
            acts = acts.child(
                super::syspages::tip(
                    super::dockerpages::icon_btn(("tun-cp", idx), if copied { IconName::Check } else { IconName::Copy }, if copied { c::online() } else { c::muted() }),
                    if copied { tr("已复制", "Copied") } else { tr("复制本地地址", "Copy local address") },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_addr.clone()));
                    this.tunnels.copied_id = Some((tid, std::time::Instant::now()));
                    cx.notify();
                })),
            );
            if snap.state.is_running() {
                acts = acts.child(
                    super::syspages::tip(super::dockerpages::icon_btn(("tun-open", idx), IconName::ExternalLink, c::muted()), tr("浏览器访问", "Open in browser"))
                        .on_click(move |_, _, _| crate::update::open_page(&open_url)),
                );
            }
        }
        acts = acts
            .child(
                super::syspages::tip(super::dockerpages::icon_btn(("tun-edit", idx), IconName::Pencil, c::muted()), tr("编辑隧道", "Edit tunnel"))
                    .on_click(cx.listener(move |this, _, window, cx| this.tunnel_open_modal(Some(row_edit.clone()), window, cx))),
            )
            .child(
                super::syspages::tip(super::dockerpages::icon_btn(("tun-del", idx), IconName::Trash, c::danger()), tr("删除隧道", "Delete tunnel")).on_click(cx.listener(move |this, _, _, cx| {
                    this.tunnels.del = Some(row_del.clone());
                    cx.notify();
                })),
            )
            .child(
                div()
                    .pl(px(6.0))
                    .child(
                        Self::pill_switch("tun-sw", active)
                            .id(("tun-sw", idx))
                            .on_click(cx.listener(move |this, _, _, cx| this.tunnel_toggle(tid, cx))),
                    ),
            );

        div()
            .when(!is_last, |d| d.border_b_1().border_color(c::line()))
            .flex()
            .flex_col()
            .hover(|s| s.bg(c::hover()))
            .child(
                div()
                    .min_h(px(52.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(16.0))
                    .child(name_col)
                    .child(flow_col)
                    .child(status_col)
                    .child(acts),
            )
            .when_some(err_text, |d, msg| {
                d.child(
                    div()
                        .mx(px(14.0))
                        .mb(px(10.0))
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::danger().opacity(0.08))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon(IconName::TriangleAlert, 12.0, c::danger()))
                        .child(div().flex_1().min_w_0().text_size(px(t::TYPE_MICRO)).text_color(c::danger()).child(SharedString::from(msg))),
                )
            })
    }

    pub(crate) fn tunnel_modal_view(&self, _window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        // 删除确认弹窗
        if let Some(d) = self.tunnels.del.clone() {
            let id = d.id;
            let close = |this: &mut Self, cx: &mut Context<Self>| {
                this.tunnels.del = None;
                cx.notify();
            };
            let head = crate::ui::form_head(
                if is_en() { format!("Delete Tunnel \"{}\"", d.name) } else { format!("删除隧道「{}」", d.name) },
                tr("若隧道正在运行将先停止转发并释放端口", "Active tunnels will be stopped and their ports released."),
                cx.listener(move |this, _, _, cx| close(this, cx)),
            );
            let cancel = crate::node_form::ctl_btn("tun-del-c", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
            let go = crate::confirm::danger_btn("tun-del-ok", tr("删除", "Delete"), crate::confirm::ConfirmKind::Danger).on_click(cx.listener(move |this, _, _, cx| {
                this.tunnels.mgr.stop(id);
                if let Some(st) = this.store.as_ref() {
                    let _ = st.delete_tunnel(id);
                    this.reload_tunnels();
                } else {
                    this.tunnels.list.retain(|x| x.id != id);
                }
                this.tunnels.del = None;
                cx.notify();
            }));
            let foot = crate::ui::form_foot(None, [cancel.into_any_element(), go.into_any_element()]);
            let esc = cx.listener(move |this: &mut Self, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    close(this, cx);
                    cx.stop_propagation();
                }
            });
            return Some(crate::ui::modal("tun-del-dlg", 440.0, esc, [head.into_any_element(), foot.into_any_element()]));
        }

        let m = self.tunnels.modal.as_ref()?;
        let is_edit = m.edit_id.is_some();
        let is_local = m.kind == TunnelKind::Local;
        let nodes: Vec<(NodeId, String, String)> = self.groups.iter().flat_map(|g| g.nodes.iter()).map(|n| (n.id, n.name.clone(), n.user_host.clone())).collect();
        let sel_idx = m.node_id.and_then(|nid| nodes.iter().position(|(id, _, _)| *id == nid)).unwrap_or(0);
        let items: Vec<MenuItem> = if nodes.is_empty() {
            vec![MenuItem::new(tr("请先在「主机」页添加服务器", "Add a server on the Hosts page first"))]
        } else {
            nodes.iter().map(|(_, name, addr)| MenuItem::new(format!("{name} ({addr})"))).collect()
        };
        let node_ids: Vec<NodeId> = nodes.iter().map(|(id, _, _)| *id).collect();
        let node_q_ent = m.node_q.clone();
        let node_q_val = m.node_q.read(cx).value().to_string();
        let node_q_toggle = m.node_q.clone();
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let node_sel = select_search(
            crate::ui::FIELD_H,
            "tun-node-sel",
            IconName::Server,
            items,
            sel_idx,
            m.node_open && !nodes.is_empty(),
            (node_q_ent, node_q_val),
            move |window, cx| {
                let opening = e1.update(cx, |h, cx| {
                    let open = h.tunnels.modal.as_mut().map(|m| {
                        m.node_open = !m.node_open;
                        m.node_open
                    }).unwrap_or(false);
                    cx.notify();
                    open
                });
                if opening {
                    node_q_toggle.update(cx, |s, cx| {
                        s.set_value("", window, cx);
                        s.focus(window, cx);
                    });
                }
            },
            move |i, _, cx| {
                let picked = node_ids.get(i).copied();
                e2.update(cx, |h, cx| {
                    if let Some(m) = h.tunnels.modal.as_mut() {
                        m.node_open = false;
                        m.node_id = picked;
                    }
                    cx.notify();
                })
            },
            move |_, cx| {
                e3.update(cx, |h, cx| {
                    if let Some(m) = h.tunnels.modal.as_mut() {
                        m.node_open = false;
                    }
                    cx.notify();
                })
            },
            None,
        );

        let seg = |id: &'static str, title: &'static str, sub: &'static str, k: TunnelKind| {
            let on = m.kind == k;
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .cursor_pointer()
                .when(on, |d| d.bg(c::accent_soft()).border_color(c::accent().opacity(0.55)))
                .when(!on, |d| d.bg(c::field()).border_color(c::border()).hover(|s| s.bg(c::field_hover())))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(if on { c::accent() } else { c::text() }).child(title))
                .child(div().w_full().min_w_0().text_size(px(t::TYPE_MICRO)).line_height(px(16.0)).text_color(c::secondary()).child(sub))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(m) = this.tunnels.modal.as_mut() {
                        m.kind = k;
                    }
                    cx.notify();
                }))
        };

        let lh_val = m.local_host.read(cx).value().trim().to_string();
        let rh_val = m.remote_host.read(cx).value().trim().to_string();
        let public_listen = (is_local && (lh_val == "0.0.0.0" || lh_val == "*" || lh_val == "::"))
            || (!is_local && (rh_val == "0.0.0.0" || rh_val == "*" || rh_val == "::"));

        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.tunnels.modal = None;
            cx.notify();
        };
        let head = crate::ui::form_head(
            if is_edit { tr("编辑 SSH 隧道", "Edit SSH Tunnel") } else { tr("新建 SSH 隧道", "New SSH Tunnel") },
            tr("精确单端口转发,复用主机已保存的 SSH 认证、密钥与前置敲门", "Single-port forwarding reusing the host's saved SSH auth, keys, and port knocking."),
            cx.listener(move |this, _, _, cx| close(this, cx)),
        );

        let body = div()
            .id("tun-modal-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(seg("tun-k-loc", tr("本地转发 (-L)", "Local Forward (-L)"), tr("本机访问远程：把服务器端口映射到本地，适合连数据库、内网面板", "Local to remote: map a server port locally for databases and private panels"), TunnelKind::Local))
                    .child(seg("tun-k-rem", tr("远程转发 (-R)", "Remote Forward (-R)"), tr("远程访问本机：把本地服务暴露到服务器端口，适合联调、接 Webhook", "Remote to local: expose a local service on the server for webhooks or testing"), TunnelKind::Remote)),
            )
            .child(crate::ui::form_field(tr("SSH 主机", "SSH Host")).required().child(node_sel))
            .child(crate::ui::form_field(tr("规则名称", "Tunnel Name")).child(crate::ui::text_field(&m.name)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .child(div().flex_1().min_w_0().child(crate::ui::form_field(if is_local { tr("本机监听地址", "Local Bind Address") } else { tr("本机目标地址", "Local Target Address") }).child(crate::ui::text_field(&m.local_host).mono(true))))
                    .child(div().w(px(130.0)).flex_shrink_0().child(crate::ui::form_field(if is_local { tr("本机监听端口", "Local Bind Port") } else { tr("本机目标端口", "Local Target Port") }).required().child(crate::ui::text_field(&m.local_port).mono(true)))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .child(
                        div().flex_1().min_w_0().child(
                            crate::ui::form_field(if is_local { tr("远程目标地址", "Remote Target Address") } else { tr("远程监听地址", "Remote Bind Address") })
                                .when(is_local, |f| f.hint(tr("支持 127.0.0.1 或 docker:<容器名>（动态解析容器内网 IP）", "Supports 127.0.0.1 or docker:<container> (dynamically resolves container IP)")))
                                .child(crate::ui::text_field(&m.remote_host).mono(true)),
                        ),
                    )
                    .child(div().w(px(130.0)).flex_shrink_0().child(crate::ui::form_field(if is_local { tr("远程目标端口", "Remote Target Port") } else { tr("远程监听端口", "Remote Bind Port") }).required().child(crate::ui::text_field(&m.remote_port).mono(true)))),
            )
            .children(public_listen.then(|| {
                div()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::warn_soft())
                    .border_1()
                    .border_color(c::warn().opacity(0.35))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::warn())
                    .child(tr("监听 0.0.0.0 会把转发端口暴露给局域网/公网(远程转发还需 sshd 开启 GatewayPorts),请确认防火墙与鉴权安全", "Binding 0.0.0.0 exposes this port to LAN/internet (remote forwarding also requires GatewayPorts in sshd). Verify firewall and auth."))
            }))
            .child(
                crate::ui::form_check("tun-auto-reconn", m.auto_reconnect, tr("断线自动重连", "Auto-reconnect"), tr("SSH 网络波动断开后自动按指数退避重连", "Automatically reconnect with exponential backoff if SSH drops")).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(m) = this.tunnels.modal.as_mut() {
                        m.auto_reconnect = !m.auto_reconnect;
                    }
                    cx.notify();
                })),
            );

        let cancel = crate::node_form::ctl_btn("tun-m-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
        let save_only = (!is_edit).then(|| {
            crate::node_form::ctl_btn("tun-m-save", None, tr("仅保存", "Save Only"), 34.0).on_click(cx.listener(|this, _, _, cx| this.tunnel_save(false, cx))).into_any_element()
        });
        let primary = crate::ui::pri_btn("tun-m-go", if is_edit { tr("保存", "Save") } else { tr("保存并启动", "Save & Start") }, !nodes.is_empty(), None).on_click(cx.listener(move |this, _, _, cx| {
            this.tunnel_save(!is_edit, cx);
        }));
        let mut btns: Vec<AnyElement> = vec![cancel.into_any_element()];
        if let Some(s) = save_only {
            btns.push(s);
        }
        btns.push(primary.into_any_element());
        let foot = crate::ui::form_foot(m.err.clone().map(|e| (SharedString::from(e), c::danger())), btns);

        let esc = cx.listener(move |this: &mut Self, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                close(this, cx);
                cx.stop_propagation();
            }
        });
        Some(crate::ui::modal("tun-modal", 520.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]))
    }
}

#[derive(Clone)]
struct TunnelFlowTip {
    is_local: bool,
    local_addr: String,
    remote_host: String,
    remote_port: u16,
    resolved_remote: Option<String>,
    node_name: String,
    node_addr: String,
    auto_reconnect: bool,
}

impl Render for TunnelFlowTip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let kind_label = if self.is_local { tr("本地转发 (-L)", "Local Forward (-L)") } else { tr("远程转发 (-R)", "Remote Forward (-R)") };
        let kind_color = if self.is_local { c::net() } else { c::disk() };
        let row = |k: &'static str, v: String, mono: bool| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(if is_en() { 48.0 } else { 34.0 })).flex_shrink_0().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(k))
                .child(div().text_size(px(t::TYPE_CAPTION)).when(mono, |d| d.font_family(MONO)).text_color(c::text()).child(SharedString::from(v)))
        };
        let host_line = if self.node_addr.is_empty() {
            self.node_name.clone()
        } else {
            format!("{} ({})", self.node_name, self.node_addr)
        };
        let docker_cname = crate::tunnel::docker_target(&self.remote_host).map(str::to_string);
        let remote_line = match &docker_cname {
            Some(cname) => if is_en() { format!("Container {cname}:{}", self.remote_port) } else { format!("容器 {cname}:{}", self.remote_port) },
            None => format!("{}:{}", self.remote_host, self.remote_port),
        };
        let dynamic_ip_line = docker_cname.as_ref().map(|_| match &self.resolved_remote {
            Some(ip) => if is_en() { format!("{ip} (dynamic)") } else { format!("{ip} (动态解析)") },
            None => tr("启动时自动解析", "Resolved on start").to_string(),
        });
        div().pt(px(crate::ui::TIP_OFFSET_Y)).child(
            div()
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::dialog())
                .border_1()
                .border_color(c::dialog_border())
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .pb(px(4.0))
                        .border_b_1()
                        .border_color(c::line())
                        .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::SEMIBOLD).text_color(kind_color).child(kind_label))
                        .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if self.auto_reconnect { tr("自动重连", "Auto-reconnect") } else { tr("不自动重连", "Manual") })),
                )
                .child(row(tr("本机", "Local"), self.local_addr.clone(), true))
                .child(row(tr("主机", "Host"), host_line, false))
                .child(row(tr("远端", "Remote"), remote_line, docker_cname.is_none()))
                .when_some(dynamic_ip_line, |d, line| d.child(row(tr("内网", "IP"), line, true)))
                .child(div().pt(px(2.0)).text_size(px(10.0)).text_color(c::ghost()).child(tr("点击本机地址可直接复制", "Click local address to copy"))),
        )
    }
}

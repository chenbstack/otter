//! 防火墙页:状态(ufw / firewalld)、规则列表、新增规则窗口;其余没有 ufw/firewalld 生效时显示 nftables/iptables 的只读规则。
//!
//! 逻辑(读取、解析、写入脚本、防锁死)在 `crate::firewall`;设计见 `docs/modules/firewall.md`。所有操作以 root 执行,
//! 启用前先放行 SSH 端口,删除放行 SSH 端口的规则会被挡住。

use std::time::Instant;

use gpui_kit::component::input::InputState;

use super::super::*;
use super::dockerpages::{DockAsk, head, icon_btn, row};
use super::syspages::{chip, message, reading, tip};
use crate::docker::Action as DockAction;
use crate::firewall::{self, Action, FwInfo, Front, NewRule, PortMode, Proto, Rule};
use crate::i18n::{is_en, tr};
use crate::sysops::{Job, Kind};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FwTab {
    #[default]
    Host,
    Docker,
    Settings,
}

/// 新增规则窗口的状态(输入框之外的部分)
#[derive(Default)]
pub(crate) struct FwForm {
    pub(super) open: bool,
    tab: FwTab,
    action: Option<Action>,
    proto: Option<Proto>,
    /// 协议下拉开着
    pick: bool,
    /// 端口、来源
    pub(super) inputs: Option<Vec<Entity<InputState>>>,
    /// 「限制来源」窗口:(协议, 端口, 容器名);None 表示没打开
    du: Option<(String, u16, String)>,
    du_input: Option<Entity<InputState>>,
    /// 展开了明细的封禁组(所在链名)
    ext_open: std::collections::HashSet<String>,
}

impl FwForm {
    fn action(&self) -> Action {
        self.action.unwrap_or(Action::Allow)
    }

    fn proto(&self) -> Proto {
        self.proto.unwrap_or(Proto::Tcp)
    }
}

fn act_color(a: Action) -> (Rgba, Rgba) {
    match a {
        Action::Allow => (c::online(), c::online_soft()),
        Action::Deny | Action::Reject => (c::danger(), c::danger().opacity(0.17)),
        Action::Limit => (c::warn(), c::warn_soft()),
    }
}

fn rule_text(r: &Rule) -> String {
    let zone = if r.zone.is_empty() { String::new() } else { format!("[{}] ", r.zone) };
    if is_en() {
        format!("{zone}{} {}, from {}", r.action.label(), r.to, r.from)
    } else {
        format!("{zone}{} {},来自 {}", r.action.label(), r.to, r.from)
    }
}

impl Home {
    fn fw_info(&self) -> Option<&FwInfo> {
        self.dock.sys.fw.as_ref()?.as_ref().ok()
    }

    /// 要防住的 SSH 端口:服务器上 sshd 监听的,加上当前连接用的端口
    fn fw_ssh(&self, info: &FwInfo) -> Vec<u16> {
        let mut v = info.ssh_ports.clone();
        let p = crate::ctl::split_user_host(&self.node().user_host).2;
        if !v.contains(&p) {
            v.push(p);
        }
        v
    }

    /// 有防火墙操作在服务器上执行(从读到的阶段进度判断)
    pub(crate) fn fw_progress(&self) -> Option<String> {
        // 调试:OTTER_FW_PROGRESS=阶段文字 截图时显示标题下的进度
        if let Ok(v) = std::env::var("OTTER_FW_PROGRESS") {
            return Some(v);
        }
        self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref()).and_then(|d| d.progress())
    }

    fn fw_busy(&self) -> bool {
        self.fw_progress().is_some() || self.op_busy("防火墙").is_some()
    }

    fn fw_job(&self, label: &str, target: &str, script: String) -> Job {
        let script = self.fw_info().map(|i| i.guard(script.clone())).unwrap_or(script);
        let prog = if is_en() { format!("Running: {label}") } else { format!("正在{label}") };
        let script = firewall::with_progress(&prog, &script);
        Job { label: label.into(), target: target.into(), script, root: true, input: None, reload: Some((Kind::Firewall, firewall::READ_SCRIPT.to_string(), true)), guard: None, secs: 0, calm: false }
    }

    fn fw_notice(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.dock.notice = Some((msg.into(), Instant::now()));
        cx.notify();
    }

    /// 状态:(标题, 说明, 颜色)。标题里有「已启用 / 未启用」,页面副标题和提示卡都用它
    fn fw_status(&self, info: &FwInfo) -> (String, String, Rgba) {
        let ssh = self.fw_ssh(info);
        let front = info.manage();
        if info.conflict() {
            (
                tr("ufw 和 firewalld 同时在运行", "Both ufw and firewalld are running").into(),
                tr("两个同时启用会互相覆盖规则,请到终端里停掉其中一个;Otter 暂不改规则", "Running both causes rule conflicts; stop one in the terminal. Otter will not modify rules until resolved.").into(),
                c::warn(),
            )
        } else if let Some(f) = front {
            let ssh_txt = ssh.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(if is_en() { ", " } else { "、" });
            let policy = match f {
                Front::Ufw => {
                    let p = match info.default_in.as_str() {
                        "deny" => tr("拒绝", "Deny"),
                        "allow" => tr("允许", "Allow"),
                        "reject" => tr("拒绝(返回错误)", "Reject"),
                        _ => tr("未知", "Unknown"),
                    };
                    if is_en() { format!("Default inbound: {p}") } else { format!("默认入站:{p}") }
                }
                Front::Firewalld => {
                    let z = if info.default_zone.is_empty() { "—" } else { &info.default_zone };
                    if is_en() { format!("Default zone: {z}") } else { format!("默认区域:{z}") }
                }
                Front::Iptables => {
                    let p = match info.input_policy.as_str() {
                        "DROP" => tr("丢弃", "DROP"),
                        "ACCEPT" => tr("放行", "ACCEPT"),
                        "" => tr("未知", "Unknown"),
                        p => p,
                    };
                    if is_en() { format!("INPUT policy: {p}") } else { format!("INPUT 链默认:{p}") }
                }
                Front::Nftables => tr("表 inet otter 默认:放行", "Table inet otter default: accept").to_string(),
            };
            if f == Front::Nftables {
                let mine = info.rules.iter().filter(|r| r.kind == firewall::RuleKind::Nft).count();
                let otter = if info.nft_live {
                    if mine == 0 {
                        tr("Otter 还没有写规则", "No Otter rules yet").to_string()
                    } else if is_en() {
                        format!("{mine} Otter rule(s) in table inet otter (other tables untouched)")
                    } else {
                        format!("Otter 的 {mine} 条规则放在 inet otter 表,不改其他表")
                    }
                } else if is_en() {
                    format!("Table inet otter not bound yet; {mine} rule(s) inactive — click Bind")
                } else {
                    format!("Otter 的 inet otter 表还没建立,{mine} 条规则不生效,点右上角「绑定」")
                };
                let (title, color) = if info.nft_live { (tr("nftables · 已绑定", "nftables · Bound"), c::online()) } else { (tr("nftables · 未绑定", "nftables · Unbound"), c::warn()) };
                let desc = if is_en() { format!("{policy} · SSH port {ssh_txt} · {otter}") } else { format!("{policy} · SSH 端口 {ssh_txt} · {otter}") };
                (title.into(), desc, color)
            } else if f == Front::Iptables {
                // iptables 和 1Panel 一样用「绑定」:Otter 的规则链挂进 INPUT 才生效,解绑后链和规则保留
                let mine = info.rules.iter().filter(|r| r.kind == firewall::RuleKind::Ipt).count();
                let ext = info.ext_rules.len() + info.ext_other;
                let otter = if info.ipt_live {
                    if mine == 0 {
                        tr("Otter 还没有写规则", "No Otter rules yet").to_string()
                    } else if is_en() {
                        format!("{mine} Otter rule(s) in chain OTTER-INPUT (other rules untouched)")
                    } else {
                        format!("Otter 的 {mine} 条规则放在 OTTER-INPUT 链,不改其他规则")
                    }
                } else if is_en() {
                    format!("OTTER-INPUT not hooked into INPUT; {mine} rule(s) inactive — click Bind")
                } else {
                    format!("Otter 的规则链还没挂进 INPUT 链,{mine} 条规则不生效,点右上角开关绑定")
                };
                let others = if ext > 0 {
                    if is_en() { format!(" · {ext} other rule(s) on server (read-only below)") } else { format!(" · 服务器上另有 {ext} 条规则(下方只读列表)") }
                } else {
                    String::new()
                };
                let (title, color) = if info.ipt_live { (tr("iptables · 已绑定", "iptables · Bound"), c::online()) } else { (tr("iptables · 未绑定", "iptables · Unbound"), c::warn()) };
                let desc = if is_en() { format!("{policy} · SSH port {ssh_txt} · {otter}{others}") } else { format!("{policy} · SSH 端口 {ssh_txt} · {otter}{others}") };
                (title.into(), desc, color)
            } else if info.active().is_some() {
                (
                    if is_en() { format!("{} · Enabled", f.label()) } else { format!("{} · 已启用", f.label()) },
                    if is_en() { format!("{policy} · SSH port {ssh_txt}") } else { format!("{policy} · SSH 端口 {ssh_txt}") },
                    c::online(),
                )
            } else {
                (
                    if is_en() { format!("{} · Disabled", f.label()) } else { format!("{} · 未启用", f.label()) },
                    if is_en() { format!("Installed but inactive; server is currently unprotected · SSH port {ssh_txt}") } else { format!("已安装但没有生效,服务器目前没有防火墙保护 · SSH 端口 {ssh_txt}") },
                    c::warn(),
                )
            }
        } else {
            (
                tr("没有检测到 ufw、firewalld 或 iptables", "No ufw, firewalld, or iptables detected").into(),
                if info.low_level {
                    tr("Otter 管理 ufw、firewalld、iptables;这台只有 nftables,下面的规则只读", "Otter manages ufw, firewalld, and iptables; only nftables was found (rules shown read-only below)").into()
                } else {
                    tr("服务器上没有装防火墙", "No firewall installed on this server").into()
                },
                c::muted(),
            )
        }
    }

    /// 右上角的开关:ufw / firewalld 的启用与停用;iptables 是绑定与解绑
    pub(crate) fn fw_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(info) = self.fw_info() else { return Vec::new() };
        let (Some(f), false) = (info.manage(), info.conflict()) else { return Vec::new() };
        let binds = matches!(f, Front::Iptables | Front::Nftables);
        let on = match f {
            Front::Iptables => info.ipt_live,
            Front::Nftables => info.nft_live,
            _ => info.active().is_some(),
        };
        let (ssh2, name) = (self.fw_ssh(info), f.label().to_string());
        let sw = if binds {
            let busy = self.fw_busy();
            let (ic, label) = if on { (IconName::Unlink, tr("解绑", "Unbind")) } else { (IconName::Link, tr("绑定", "Bind")) };
            // 纯文字按钮,不要外层胶囊
            div()
                .id("fw-switch")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(30.0))
                .px(px(6.0))
                .text_size(px(t::TYPE_CONTROL))
                .text_color(c::secondary())
                .hover(|s| s.text_color(c::text()))
                .child(if busy { crate::ui::dot_spinner(("fw-switch", 0), c::muted()).into_any_element() } else { icon(ic, 13.0, c::muted()).into_any_element() })
                .child(label)
        } else {
            tip(super::daemonpage::switch("fw-switch", on), if on { tr("停用防火墙", "Disable firewall") } else { tr("启用防火墙", "Enable firewall") })
        };
        vec![sw
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.fw_busy() {
                    return;
                }
                let rules = this.fw_info().map(|i| i.rules.clone()).unwrap_or_default();
                if on {
                    let script = Ok(match f {
                        Front::Ufw => firewall::ufw_disable(),
                        Front::Firewalld => firewall::fwd_disable(),
                        Front::Iptables => firewall::ipt_disable(),
                        Front::Nftables => firewall::nft_disable(),
                    });
                    let body = match f {
                        Front::Iptables => tr("解绑后 Otter 的规则链不再挂在 INPUT 链上,规则不再生效(链和规则保留,重新绑定即可恢复),不影响服务器上别的规则", "Detaches Otter's chain from INPUT so rules become inactive (chain and rules are kept and can be re-bound); other server rules are unaffected"),
                        Front::Nftables => tr("解绑后 Otter 的 inet otter 表被删掉,规则不再生效(规则保留,重新绑定即可恢复),不影响服务器上别的表", "Removes table inet otter so rules become inactive (rules are kept and can be re-bound); other tables are unaffected"),
                        _ => tr("停用后服务器的所有端口不再受它保护", "Disabling leaves all server ports unprotected by this firewall"),
                    };
                    let act = if binds { tr("解绑", "Unbind") } else { tr("停用防火墙", "Disable Firewall") };
                    this.fw_ask(act, body, act, name.clone(), script, cx);
                } else {
                    let script = match f {
                        Front::Ufw => firewall::ufw_enable(&ssh2),
                        Front::Firewalld => firewall::fwd_enable(&ssh2),
                        Front::Iptables => Ok(firewall::ipt_enable(&rules)),
                        Front::Nftables => Ok(firewall::nft_enable(&rules)),
                    };
                    let body = if f == Front::Iptables {
                        tr("把 Otter 的规则链挂到 INPUT 链第一位,并设为开机自动绑定,不改服务器上别的规则", "Hooks Otter's chain at the top of INPUT and enables auto-bind on boot; other server rules are untouched")
                    } else if f == Front::Nftables {
                        tr("建立 Otter 的 inet otter 表并套用规则,设为开机自动绑定,不改服务器上别的表", "Creates table inet otter, applies rules, and enables auto-bind on boot; other tables are untouched")
                    } else {
                        tr("启用前会检查有没有规则挡住 SSH 端口,并先放行它;启用后如果连不上服务器,2 分钟后服务器会自动关掉防火墙。其他没放行的入站端口会被挡住", "Checks and allows SSH ports before enabling; auto-disables after 2 minutes if SSH becomes unreachable. Other inbound ports not explicitly allowed will be blocked.")
                    };
                    let act = if binds { tr("绑定", "Bind") } else { tr("启用防火墙", "Enable Firewall") };
                    this.fw_ask(act, body, act, f.label().to_string(), script, cx);
                }
            }))
            .into_any_element()]
    }

    /// 页面副标题:当前防火墙和状态
    pub(crate) fn fw_subtitle(&self) -> String {
        if let Some(p) = self.fw_progress() {
            return format!("{p}…");
        }
        match self.fw_info() {
            Some(i) => {
                let (title, sub, _) = self.fw_status(i);
                // 没有可管理的防火墙或冲突时,说明放在下面的提示卡里,副标题不重复
                if i.manage().is_none() || i.conflict() { title } else { format!("{title} · {sub}") }
            }
            None => if is_en() { format!("Firewall on {} (ufw, firewalld, iptables)", self.node().name) } else { format!("{} 上的防火墙(ufw、firewalld、iptables)", self.node().name) },
        }
    }

    pub(super) fn fw_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.sys.fwf.inputs.is_none() {
            let v = [tr("80 或 8000-8100", "80 or 8000-8100"), tr("留空表示任意地址;可填 IP 或网段", "Leave blank for any; enter IP or CIDR")]
                .iter()
                .map(|ph| {
                    let e = cx.new(|cx| InputState::new(window, cx).placeholder(*ph));
                    cx.observe(&e, |_, _, cx| cx.notify()).detach();
                    e
                })
                .collect();
            self.dock.sys.fwf.inputs = Some(v);
        }
        let f = &mut self.dock.sys.fwf;
        f.action = None;
        f.proto = None;
        f.open = true;
        if let Some(ins) = &f.inputs {
            for i in ins {
                i.update(cx, |s, cx| s.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    /// 表单里填的规则
    fn fw_new_rules(&self, cx: &App) -> Option<Vec<NewRule>> {
        let ins = self.dock.sys.fwf.inputs.as_ref()?;
        let f = &self.dock.sys.fwf;
        let from = ins[1].read(cx).value().trim().to_string();
        let mut ports = fw_ports(ins[0].read(cx).value().as_ref());
        if ports.is_empty() {
            ports.push(String::new());
        }
        Some(ports.into_iter().map(|port| NewRule { action: f.action(), port, proto: f.proto(), from: from.clone() }).collect())
    }

    fn fw_submit(&mut self, cx: &mut Context<Self>) {
        let Some(ns) = self.fw_new_rules(cx) else { return };
        let Some(info) = self.fw_info().cloned() else { return };
        let Some(front) = info.manage() else { return };
        for n in &ns {
            if let Err(e) = n.validate() {
                return self.fw_notice(e, cx);
            }
            if firewall::blocks_ssh(n, &self.fw_ssh(&info)) {
                return self.fw_notice(tr("这条规则会挡住 SSH 端口,保存后可能连不上服务器", "This rule would block the SSH port and may lock you out"), cx);
            }
        }
        let zone = if info.default_zone.is_empty() { "public" } else { &info.default_zone };
        let each = |f: &dyn Fn(&NewRule) -> Result<String, String>| -> Result<String, String> { ns.iter().map(f).collect::<Result<Vec<_>, _>>().map(|v| v.concat()) };
        let script = match front {
            Front::Ufw => each(&firewall::ufw_add),
            Front::Firewalld if !info.firewalld_active => Err(tr("firewalld 没有运行,先启用防火墙再加规则", "firewalld is not running; enable the firewall before adding rules").to_string()),
            Front::Firewalld => each(&|n| firewall::fwd_add(zone, n)),
            Front::Iptables => firewall::ipt_add_many(&ns, &info.rules),
            Front::Nftables => firewall::nft_add_many(&ns, &info.rules),
        };
        match script {
            Ok(s) => {
                self.dock.sys.fwf.open = false;
                self.sys_run(self.fw_job(tr("添加规则", "Add rule"), &fw_describe(&ns), s), cx);
            }
            Err(e) => self.fw_notice(e, cx),
        }
    }

    fn fw_ask(&mut self, title: &'static str, body: &'static str, verb: &'static str, name: String, script: Result<String, String>, cx: &mut Context<Self>) {
        self.fw_ask_list(title, body, verb, name, script, Vec::new(), cx)
    }

    fn fw_ask_list(&mut self, title: &'static str, body: &'static str, verb: &'static str, name: String, script: Result<String, String>, list: Vec<String>, cx: &mut Context<Self>) {
        match script {
            Ok(s) => {
                let mut job = self.fw_job(verb, &name, s);
                // 脚本里排了定时回滚:做完后由本机检查新连接,连得上才取消回滚
                if job.script.contains(firewall::GUARD_MARK) {
                    let (_, host, port) = crate::ctl::split_user_host(&self.node().user_host);
                    job.guard = Some(crate::sysops::Guard { host, port, secs: firewall::GUARD_SECS, cancel: firewall::guard_cancel(), what: tr("防火墙", "Firewall").into() });
                }
                self.ask(DockAsk { title, tile: IconName::Shield, name: name.clone(), detail: tr("防火墙", "Firewall"), body, label: verb, action: DockAction::Sys(job), list }, cx)
            }
            Err(e) => self.fw_notice(e, cx),
        }
    }


    /// 打开「限制来源」窗口
    fn fw_du_open(&mut self, proto: String, port: u16, who: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.sys.fwf.du_input.is_none() {
            let e = cx.new(|cx| InputState::new(window, cx).placeholder(tr("如 203.0.113.5、10.0.0.0/8,多个用逗号隔开", "e.g. 203.0.113.5, 10.0.0.0/8 (comma-separated)")));
            cx.observe(&e, |_, _, cx| cx.notify()).detach();
            self.dock.sys.fwf.du_input = Some(e);
        }
        if let Some(e) = &self.dock.sys.fwf.du_input {
            e.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.dock.sys.fwf.du = Some((proto, port, who));
        cx.notify();
    }

    /// 窗口里填的来源
    fn fw_du_sources(&self, cx: &App) -> Vec<String> {
        let Some(e) = &self.dock.sys.fwf.du_input else { return Vec::new() };
        e.read(cx).value().split([',', ' ', ';', '\n']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()
    }

    /// 设置或取消一个端口的限制:先弹确认框,框里列出会写进 DOCKER-USER 的规则
    fn fw_du_ask(&mut self, proto: &str, port: u16, who: &str, mode: Option<PortMode>, cx: &mut Context<Self>) {
        let Some(info) = self.fw_info().cloned() else { return };
        let script = firewall::du_set(proto, port, mode.as_ref(), &info.du, &self.fw_ssh(&info), info.du_nft);
        let (title, body, label, list) = match &mode {
            None => (tr("取消端口限制", "Remove Port Restriction"), tr("取消后这个端口恢复 Docker 默认的对外开放", "Restores Docker's default public exposure for this port"), tr("取消限制", "Remove Restriction"), Vec::new()),
            Some(m) => (
                tr("禁止外部访问端口", "Block External Access"),
                tr("外部(公网和局域网)访问不到宿主机的这个端口;本机和 Docker 内部网络不受影响。规则写进 iptables 的 DOCKER-USER 链(容器端口防护选了 nftables 时写进 inet otter_docker 表),重启后自动恢复", "Blocks external (public/LAN) access to this host port; localhost and Docker internal networks are unaffected. Rules are written to iptables DOCKER-USER (or nftables inet otter_docker) and restored on boot."),
                tr("写入规则", "Apply Rule"),
                firewall::du_preview(proto, port, m, info.du_nft),
            ),
        };
        let name = format!("{who} · {port}/{proto}");
        match script {
            Ok(s) => self.ask(DockAsk { title, tile: IconName::Shield, name: name.clone(), detail: tr("防火墙", "Firewall"), body, label, action: DockAction::Sys(self.fw_job(label, &name, s)), list }, cx),
            Err(e) => self.fw_notice(e, cx),
        }
    }

    fn fw_du_submit(&mut self, cx: &mut Context<Self>) {
        let Some((proto, port, who)) = self.dock.sys.fwf.du.clone() else { return };
        let src = self.fw_du_sources(cx);
        let Some(info) = self.fw_info().cloned() else { return };
        match firewall::du_set(&proto, port, Some(&PortMode::Only(src.clone())), &info.du, &self.fw_ssh(&info), info.du_nft) {
            Ok(s) => {
                self.dock.sys.fwf.du = None;
                self.sys_run(self.fw_job(tr("限制来源", "Restrict source"), &format!("{who} · {port}/{proto}"), s), cx);
            }
            Err(e) => self.fw_notice(e, cx),
        }
    }

    /// 「容器暴露端口」:每个发布到宿主机的端口现在谁能访问,并给出限制操作
    fn fw_exposed(&self, info: &FwInfo, busy: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        struct Item {
            who: String,
            p: crate::docker::Publish,
        }
        let mut items: Vec<Item> = Vec::new();
        for ct in self.dock.snap.containers.iter().filter(|c| c.running()) {
            for p in &ct.publish {
                items.push(Item { who: ct.name.clone(), p: p.clone() });
            }
        }
        if items.is_empty() {
            return None;
        }
        items.sort_by(|a, b| (a.p.host.parse::<u32>().unwrap_or(u32::MAX), &a.who).cmp(&(b.p.host.parse::<u32>().unwrap_or(u32::MAX), &b.who)));
        let front = info.manage().map(|f| f.label()).unwrap_or(tr("防火墙", "firewall"));
        let header = div().child(head(tr("容器", "Container")).w(px(160.0))).child(head(tr("端口", "Port")).w(px(140.0))).child(head(tr("绑定", "Bind")).w(px(110.0))).child(head(tr("现在谁能访问", "Current Access")).flex_1().min_w_0()).child(div().w(px(300.0)));
        let rows: Vec<Stateful<Div>> = items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let p = &it.p;
                let port: Option<u16> = p.host.parse().ok();
                let limit = port.and_then(|n| info.du.iter().find(|l| l.proto == p.proto && l.port == n));
                let (text, fg): (String, Rgba) = if p.loopback() {
                    (tr("仅本机", "Localhost only").into(), c::muted())
                } else if !p.wildcard() {
                    (if is_en() { format!("Only {} interface", p.ip) } else { format!("仅 {} 的网卡", p.ip) }, c::muted())
                } else {
                    match limit.map(|l| (&l.mode, l.live)) {
                        Some((PortMode::Deny, true)) => (tr("已禁止外部访问", "External access blocked").into(), c::online()),
                        Some((PortMode::Only(s), true)) => (if is_en() { format!("Only {}", s.join(", ")) } else { format!("只允许 {}", s.join("、")) }, c::online()),
                        Some((_, false)) => (tr("已设置限制,但还没套用到 iptables", "Restriction configured, not yet active in iptables").into(), c::warn()),
                        None if matches!(info.manage(), Some(Front::Iptables | Front::Nftables)) => (tr("任何人(不受上面的入站规则约束)", "Anyone (bypasses host inbound rules)").into(), c::warn()),
                        None => (if is_en() { format!("Anyone (bypasses {front} rules)") } else { format!("任何人(不受 {front} 规则约束)") }, c::warn()),
                    }
                };
                let mut act = div().w(px(300.0)).flex_shrink_0().flex().flex_row().justify_end().items_center().gap(px(6.0));
                if let (Some(n), "tcp") = (port, p.proto.as_str()) {
                    let nid = self.sel;
                    let who_t = it.who.clone();
                    let running_lp = self.tunnel_find_local(nid, n).and_then(|(r, s)| s.state.is_running().then_some(r.local_port));
                    let lbl = if let Some(lp) = running_lp {
                        if is_en() { format!("Tunnel :{lp}") } else { format!("隧道 :{lp}") }
                    } else {
                        tr("SSH 隧道", "SSH Tunnel").to_string()
                    };
                    act = act.child(chip(("fw-tun", i), lbl, running_lp.is_some()).on_click(cx.listener(move |this, _, window, cx| {
                        this.tunnel_quick_local(nid, format!("{who_t} :{n}"), n, true, window, cx);
                    })));
                }
                if let (Some(n), true, false, true) = (port, p.wildcard(), busy, info.du_ok()) {
                    let (proto, who) = (p.proto.clone(), it.who.clone());
                    if limit.is_some() {
                        let (pr, w) = (proto.clone(), who.clone());
                        act = act.child(chip(("fw-du-off", i), tr("取消限制", "Unrestrict"), false).on_click(cx.listener(move |this, _, _, cx| this.fw_du_ask(&pr, n, &w, None, cx))));
                    }
                    let (pr, w) = (proto.clone(), who.clone());
                    act = act.child(chip(("fw-du-src", i), tr("限制来源", "Allowlist"), false).on_click(cx.listener(move |this, _, window, cx| this.fw_du_open(pr.clone(), n, w.clone(), window, cx))));
                    act = act.child(chip(("fw-du-deny", i), tr("禁止外部", "Block External"), false).on_click(cx.listener(move |this, _, _, cx| this.fw_du_ask(&proto, n, &who, Some(PortMode::Deny), cx))));
                }
                row(("fw-x", i))
                    .child(div().w(px(160.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).child(SharedString::from(it.who.clone())))
                    .child(div().w(px(140.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(format!("{}/{} → {}", p.host, p.proto, p.container))))
                    .child(div().w(px(110.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(SharedString::from(if p.wildcard() { "0.0.0.0".to_string() } else { p.ip.clone() })))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(fg).child(SharedString::from(text)))
                    .child(act)
            })
            .collect();
        let hint = if !info.du_ok() {
            (if info.du_nft {
                tr("容器端口防护选的是 nftables,但服务器上没有 nft 命令,这里只能查看,没法限制", "Container port protection is set to nftables, but nft is not installed; view-only")
            } else {
                tr("服务器上没有 iptables 命令,这里只能查看,没法限制", "iptables is not installed on this server; view-only")
            })
            .to_string()
        } else if is_en() {
            let where_ = if info.du_nft { "Rules are written to Otter's inet otter_docker table (forward hook, before Docker's chains)" } else { "Rules are written to iptables DOCKER-USER chain" };
            let warn = if info.docker_nft && !info.du_nft { ". Note: Docker uses the nftables backend, so iptables rules won't take effect — switch to nftables in Settings" } else { "" };
            let base = if matches!(info.manage(), Some(Front::Iptables | Front::Nftables)) { "Docker-published ports bypass the host inbound rules" } else { "Docker-published ports bypass ufw / firewalld rules" };
            format!("{base} and must be restricted here; {where_}. Simpler alternative: bind container ports to 127.0.0.1 and expose via reverse proxy{warn}")
        } else {
            let where_ = if info.du_nft { "规则写进 Otter 的 inet otter_docker 表(forward 钩子,在 Docker 的链之前)" } else { "规则写进 iptables 的 DOCKER-USER 链" };
            let warn = if info.docker_nft && !info.du_nft { "。注意:Docker 现在用 nftables 后端,iptables 方式不会生效,请到「设置」里改成 nftables" } else { "" };
            let base = if matches!(info.manage(), Some(Front::Iptables | Front::Nftables)) { "Docker 发布的端口不经过上面的入站规则" } else { "Docker 发布的端口不经过 ufw / firewalld 的规则" };
            format!("{base},要在这里限制;{where_}。更简单的做法:容器端口只绑定 127.0.0.1,再用网站反代对外{warn}")
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("容器暴露端口", "Exposed Container Ports"))).child(small_n(items.len())))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(hint))
                .child(super::dockerpages::table_flow(header, rows, true))
                .into_any_element(),
        )
    }

    /// 「限制来源」窗口(没打开时是 None)
    pub(crate) fn fw_du_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let (proto, port, who) = self.dock.sys.fwf.du.clone().filter(|_| self.page == Page::Firewall)?;
        let input = self.dock.sys.fwf.du_input.clone()?;
        let info = self.fw_info()?;
        let src = self.fw_du_sources(cx);
        let mode = PortMode::Only(src.clone());
        let check = firewall::du_set(&proto, port, Some(&mode), &info.du, &self.fw_ssh(info), info.du_nft);
        let (can, summary) = match &check {
            Ok(_) => (
                true,
                if is_en() {
                    format!("Only allow {} to access {port}/{proto}; other external traffic will be dropped", src.join(", "))
                } else {
                    format!("只允许 {} 访问 {port}/{proto},其他外部来源会被丢弃", src.join("、"))
                },
            ),
            Err(e) if src.is_empty() => (false, e.clone()),
            Err(e) => (false, e.clone()),
        };
        let preview = firewall::du_preview(&proto, port, &mode, self.fw_info().is_some_and(|i| i.du_nft)).join("\n");
        let close = |this: &mut Home, cx: &mut Context<Home>| {
            this.dock.sys.fwf.du = None;
            cx.notify();
        };
        let sub = if is_en() {
            format!("{who} publishes {port}/{proto}: only listed sources can access externally; localhost and Docker networks are unaffected")
        } else {
            format!("{who} 发布的 {port}/{proto}:只有下面的来源能从外部访问,本机和 Docker 内部网络不受影响")
        };
        let title = crate::ui::form_head(tr("限制访问来源", "Restrict Allowed Sources"), sub, cx.listener(move |this, _, _, cx| close(this, cx)));
        let body = crate::ui::form_body()
            .child(crate::ui::form_field(tr("允许的来源", "Allowed Sources")).required().hint(tr("IPv4 地址或网段,多个用逗号隔开", "IPv4 addresses or CIDRs, comma-separated")).child(crate::ui::text_field(&input).mono(true)))
            .child(crate::ui::form_field(tr("将写入的规则", "Rules to Apply")).child(div().p(px(12.0)).rounded(px(t::RADIUS_MD)).bg(c::field()).text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::muted()).child(SharedString::from(preview))));
        let cancel = crate::node_form::ctl_btn("fw-du-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
        let submit = crate::ui::pri_btn("fw-du-ok", tr("写入规则", "Apply Rules"), can, None).on_click(cx.listener(|this, _, _, cx| this.fw_du_submit(cx)));
        let footer = crate::ui::form_foot(Some((summary.into(), if can { c::ghost() } else { c::danger() })), [cancel.into_any_element(), submit.into_any_element()]);
        Some(crate::ui::modal(
            "fw-du-dialog",
            560.0,
            cx.listener(move |this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    close(this, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    this.fw_du_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [title.into_any_element(), body.into_any_element(), footer.into_any_element()],
        ))
    }

    /// 一键安装 ufw / firewalld（仅安装，不自动启用）
    fn fw_install_ask(&mut self, to: Front, cx: &mut Context<Self>) {
        match firewall::install_script(to) {
            Ok(s) => {
                let mut job = self.fw_job(tr("安装", "Install"), to.label(), s);
                job.secs = 180;
                let (title, body) = match to {
                    Front::Ufw => (
                        tr("安装 ufw", "Install ufw"),
                        tr("通过系统包管理器安装 ufw（RHEL/CentOS 系会自动尝试启用 EPEL 源）。仅安装软件包，不会自动启用防火墙，也不影响现有规则和 SSH 连接；装好后可在此切换并启用", "Installs ufw via system package manager (enables EPEL on RHEL/CentOS). Only installs the package without enabling the firewall or affecting existing rules/SSH."),
                    ),
                    Front::Firewalld => (
                        tr("安装 firewalld", "Install firewalld"),
                        tr("通过系统包管理器安装 firewalld。仅安装软件包，不会自动启用防火墙，也不影响现有规则和 SSH 连接；装好后可在此切换并启用", "Installs firewalld via system package manager. Only installs the package without enabling the firewall or affecting existing rules/SSH."),
                    ),
                    _ => return,
                };
                self.ask(
                    DockAsk {
                        title,
                        tile: IconName::Shield,
                        name: to.label().to_string(),
                        detail: tr("防火墙", "Firewall"),
                        body,
                        label: tr("安装", "Install"),
                        action: DockAction::Sys(job),
                        list: Vec::new(),
                    },
                    cx,
                );
            }
            Err(e) => self.fw_notice(e, cx),
        }
    }

    /// 选好要切到哪个之后:列出会带走和不会带走的规则,等用户确认
    fn fw_switch_ask(&mut self, to: Front, cx: &mut Context<Self>) {
        let Some(info) = self.fw_info().cloned() else { return };
        let ssh = self.fw_ssh(&info);
        let front = info.manage();
        let (moved, skipped) = firewall::migrate_rules(&info.rules, &ssh, to);
        let mut list: Vec<String> = moved.iter().map(|n| if is_en() { format!("Migrate: {}", n.describe()) } else { format!("带走:{}", n.describe()) }).collect();
        list.extend(skipped.iter().map(|x| if is_en() { format!("Skip: {x}") } else { format!("不带走:{x}") }));
        let have = match to {
            Front::Ufw => info.ufw_installed,
            Front::Firewalld => info.firewalld_installed,
            Front::Iptables => info.iptables,
            Front::Nftables => info.nft,
        };
        if !have {
            let msg = if is_en() { format!("{} is not installed on this server; please install it first", to.label()) } else { format!("服务器上没有安装 {},Otter 不代装,请先自己装好", to.label()) };
            return self.fw_notice(msg, cx);
        }
        let script = firewall::switch_script(front, to, &info.rules, &ssh);
        let (title, body) = match to {
            Front::Iptables => (tr("切换到 iptables", "Switch to iptables"), tr("会先放行 SSH 端口,停掉现在的防火墙,把简单的端口规则写进 Otter 的 iptables 规则链再启用。连不上服务器时 2 分钟后自动恢复", "Allows SSH first, stops current firewall, migrates simple port rules to Otter's iptables chain, and enables it. Auto-reverts after 2 minutes if SSH fails.")),
            Front::Nftables => (tr("切换到 nftables", "Switch to nftables"), tr("会先放行 SSH 端口,停掉现在的防火墙,把简单的端口规则写进 Otter 的 inet otter 表再启用。连不上服务器时 2 分钟后自动恢复", "Allows SSH first, stops current firewall, migrates simple port rules to table inet otter, and enables it. Auto-reverts after 2 minutes if SSH fails.")),
            Front::Ufw => (tr("切换到 ufw", "Switch to ufw"), tr("会先放行 SSH 端口,停掉现在的防火墙,把简单的端口规则带过去再启用 ufw。连不上服务器时 2 分钟后自动恢复", "Allows SSH first, stops current firewall, migrates simple port rules, and enables ufw. Auto-reverts after 2 minutes if SSH fails.")),
            Front::Firewalld => (tr("切换到 firewalld", "Switch to firewalld"), tr("会先放行 SSH 端口,停掉现在的防火墙,把简单的端口规则带过去再启用 firewalld。连不上服务器时 2 分钟后自动恢复", "Allows SSH first, stops current firewall, migrates simple port rules, and enables firewalld. Auto-reverts after 2 minutes if SSH fails.")),
        };
        self.fw_ask_list(title, body, tr("切换防火墙", "Switch Firewall"), to.label().to_string(), script, list, cx);
    }

    /// 换容器端口防护的后端:确认框里写明现有的限制会搬过去
    fn fw_du_backend_ask(&mut self, nft: bool, cx: &mut Context<Self>) {
        let Some(info) = self.fw_info().cloned() else { return };
        let (title, body) = if nft {
            (tr("容器端口防护改用 nftables", "Switch Container Port Protection to nftables"), tr("现有的端口限制会搬到 nftables 的 inet otter_docker 表(forward 钩子,在 Docker 的链之前),并清掉 iptables DOCKER-USER 链里 Otter 写的规则。适用于 Docker 29 起的 nftables 后端(实验性)", "Migrates existing port restrictions to nftables table inet otter_docker (forward hook) and cleans Otter rules from iptables DOCKER-USER. For Docker 29+ nftables backend."))
        } else {
            (tr("容器端口防护改用 iptables", "Switch Container Port Protection to iptables"), tr("现有的端口限制会搬到 iptables 的 DOCKER-USER 链,并删掉 nftables 里 Otter 的 inet otter_docker 表", "Migrates existing port restrictions to iptables DOCKER-USER chain and removes Otter's nftables inet otter_docker table."))
        };
        let list: Vec<String> = info.du.iter().map(|l| if is_en() { format!("Migrate: {}/{}", l.port, l.proto) } else { format!("搬过去:{}/{}", l.port, l.proto) }).collect();
        let script = firewall::du_backend(nft, &info.du);
        self.fw_ask_list(title, body, tr("切换", "Switch"), if nft { "nftables" } else { "iptables" }.to_string(), script, list, cx);
    }

    /// 「设置」标签:每项一行,左边名称,右边一组选项,下面一行小字说明
    fn fw_settings(&self, info: &FwInfo, cx: &mut Context<Self>) -> AnyElement {
        let cur = info.manage();
        let section = |title: &'static str, chips: Vec<AnyElement>, note: String| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(24.0))
                .px(px(16.0))
                .py(px(14.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(note)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .gap(px(2.0))
                        .children(chips),
                )
        };
        let mut hosts = [(Front::Ufw, "ufw", info.ufw_installed), (Front::Firewalld, "firewalld", info.firewalld_installed), (Front::Iptables, "iptables", info.iptables), (Front::Nftables, "nftables", info.nft)];
        hosts.sort_by_key(|o| !o.2);
        let host_chips: Vec<AnyElement> = hosts
            .into_iter()
            .enumerate()
            .map(|(i, (f, name, usable))| {
                let current = cur == Some(f);
                let can_install = !usable && matches!(f, Front::Ufw | Front::Firewalld);
                let label = if usable {
                    name.to_string()
                } else if can_install {
                    if is_en() { format!("Install {name}") } else { format!("安装 {name}") }
                } else if is_en() {
                    format!("{name} not installed")
                } else {
                    format!("{name} 未安装")
                };
                let ch = chip(("fw-set-host", i), label, current);
                if current {
                    ch.into_any_element()
                } else if usable {
                    ch.on_click(cx.listener(move |this, _, _, cx| if !this.fw_busy() { this.fw_switch_ask(f, cx) })).into_any_element()
                } else if can_install {
                    let hint = if f == Front::Ufw {
                        tr("一键安装 ufw（仅安装不自动启用）", "One-click install ufw (install only, won't auto-enable)")
                    } else {
                        tr("一键安装 firewalld（仅安装不自动启用）", "One-click install firewalld (install only, won't auto-enable)")
                    };
                    super::syspages::tip(
                        ch.text_color(c::accent())
                            .on_click(cx.listener(move |this, _, _, cx| if !this.fw_busy() { this.fw_install_ask(f, cx) })),
                        hint,
                    )
                    .into_any_element()
                } else {
                    ch.opacity(0.45).cursor_default().into_any_element()
                }
            })
            .collect();
        let docker_note = if info.docker_nft {
            tr("Docker 现在用的是 nftables 后端(没有 DOCKER-USER 链),要选 nftables 才有用", "Docker uses the nftables backend (no DOCKER-USER chain); select nftables for protection to take effect")
        } else {
            tr("Docker 发布的端口不经过主防火墙的规则;iptables 写进 DOCKER-USER 链,nftables 用于 Docker ≥ 29 的 nftables 后端(实验性)", "Docker-published ports bypass the host firewall; iptables writes to DOCKER-USER, nftables is for Docker ≥ 29 nftables backend (experimental)")
        };
        let du_chips: Vec<AnyElement> = [(false, "iptables", info.iptables), (true, "nftables", info.nft)]
            .into_iter()
            .enumerate()
            .map(|(i, (nft, name, usable))| {
                let current = info.du_nft == nft;
                let label = if usable { name.to_string() } else if is_en() { format!("{name} not installed") } else { format!("{name} 未安装") };
                let ch = chip(("fw-set-du", i), label, current);
                if current {
                    ch.into_any_element()
                } else if usable {
                    ch.on_click(cx.listener(move |this, _, _, cx| if !this.fw_busy() { this.fw_du_backend_ask(nft, cx) })).into_any_element()
                } else {
                    ch.opacity(0.45).cursor_default().into_any_element()
                }
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .rounded(px(t::RADIUS_LG))
            .border_1()
            .border_color(c::field_border())
            .child(section(tr("主防火墙", "Host Firewall"), host_chips, tr("同一时间只用一个；未安装的 ufw / firewalld 可点击一键安装（仅安装不自动启用）；切换会带走简单的端口规则，确认前会列出哪些会丢", "Only one active at a time; uninstalled ufw/firewalld can be installed with one click (without auto-enabling). Switching migrates simple port rules and previews any skipped rules.").to_string()))
            .child(div().h(px(1.0)).bg(c::field_border()))
            .child(section(tr("容器端口防护", "Container Port Protection"), du_chips, docker_note.to_string()))
            .into_any_element()
    }

    pub(crate) fn fw_debug_tab(&mut self) {
        if std::env::var_os("OTTER_FW_TAB").is_some() {
            self.dock.sys.fwf.tab = FwTab::Docker;
        }
        if std::env::var_os("OTTER_FW_PICK").is_some() {
            self.dock.sys.fwf.tab = FwTab::Settings;
        }
    }

    pub(crate) fn firewall_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.fw {
            None => return reading(tr("读取服务器上的防火墙", "Loading firewall status")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了防火墙状态", "Failed to read firewall status"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let ssh = self.fw_ssh(&info);
        let front = info.manage();
        let busy = self.fw_busy();

        // ---- 状态:没有可管理的防火墙或冲突时才用提示卡,其余状态显示在页面副标题 ----
        let (title, sub, color) = self.fw_status(&info);
        let mut actions = div().flex().flex_row().items_center().gap(px(8.0));
        if front.is_some() && !info.conflict() && self.dock.sys.fwf.tab == FwTab::Host {
            actions = actions.child(button("fw-add", IconName::Plus, tr("新增规则", "Add Rule")).on_click(cx.listener(|this, _, window, cx| {
                if !this.fw_busy() {
                    this.fw_open(window, cx);
                }
            })));
        }
        let status = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(14.0))
            .p(px(16.0))
            .rounded(px(t::RADIUS_LG))
            .when(c::is_light(), |d| d.bg(c::field()))
            .border_1()
            .border_color(c::dialog_border())
            .child(div().size(px(36.0)).flex_shrink_0().flex().items_center().justify_center().rounded(px(t::RADIUS_MD)).bg(color.opacity(0.17)).child(icon(IconName::Shield, 18.0, color)))
            .child(div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(title))).child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(sub))))
            ;

        let tab = self.dock.sys.fwf.tab;
        let n_ports: usize = self.dock.snap.containers.iter().filter(|c| c.running()).map(|c| c.publish.len()).sum();
        let tab_chips = div().flex().flex_row().gap(px(6.0)).children([(tr("主机防火墙", "Host Firewall"), FwTab::Host), (tr("容器端口防护", "Container Ports"), FwTab::Docker), (tr("设置", "Settings"), FwTab::Settings)].into_iter().enumerate().map(|(i, (l, tb))| {
            let label = if tb == FwTab::Docker && n_ports > 0 { format!("{l} {n_ports}") } else { l.to_string() };
            chip(("fw-tab", i), label, tab == tb).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.sys.fwf.tab = tb;
                cx.notify();
            }))
        }));
        let actions = actions.when(busy, |d| d.opacity(0.45));
        let tabs = div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).child(tab_chips).child(div().flex_1()).child(actions);
        let mut col = div().flex_grow(1.0).flex_shrink_0().pb(px(14.0)).flex().flex_col().gap(px(12.0));
        col = col.child(tabs);
        if tab == FwTab::Settings {
            return col.child(self.fw_settings(&info, cx)).into_any_element();
        }
        if front.is_none() || info.conflict() {
            col = col.child(status);
        }

        // ---- 规则 ----
        if tab == FwTab::Host && front.is_some() && !info.conflict() {
            let firewalld = front == Some(Front::Firewalld);
            let mut header = div().child(head(tr("目标", "Target")).w(px(200.0))).child(head(tr("动作", "Action")).w(px(70.0))).child(head(tr("来源", "Source")).flex_1().min_w_0());
            if firewalld {
                header = header.child(head(tr("区域", "Zone")).w(px(100.0)));
            }
            header = header.child(div().w(px(36.0)));
            let rows: Vec<Stateful<Div>> = info
                .rules
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let (fg, bg) = act_color(r.action);
                    let guarded = firewall::is_ssh_rule(r, &ssh);
                    let mut act = div().w(px(36.0)).flex_shrink_0().flex().flex_row().justify_end();
                    if !busy {
                        let (rule, ssh, front, rules_now) = (r.clone(), ssh.clone(), front, info.rules.clone());
                        act = act.child(tip(icon_btn(("fw-del", i), IconName::Trash, if guarded { c::ghost() } else { c::danger() }), if guarded { tr("放行 SSH 端口的规则,不能在这里删", "Rule allows SSH port and cannot be deleted here") } else { tr("删除", "Delete") }).on_click(cx.listener(move |this, _, _, cx| {
                            if firewall::is_ssh_rule(&rule, &ssh) {
                                return this.fw_notice(tr("这条规则放行了 SSH 端口,删除后可能连不上服务器,请在终端里处理", "This rule allows SSH; deleting it may lock you out — handle it in the terminal"), cx);
                            }
                            let script = match front {
                                Some(Front::Ufw) => match rule.kind { firewall::RuleKind::Ufw(n) => firewall::ufw_delete(n, &rule.key), _ => Err(tr("不是 ufw 规则", "Not a ufw rule").into()) },
                                Some(Front::Iptables) => firewall::ipt_delete(&rule, &rules_now),
                                Some(Front::Nftables) => firewall::nft_delete(&rule, &rules_now),
                                _ => firewall::fwd_delete(&rule),
                            };
                            this.fw_ask(tr("删除防火墙规则", "Delete Firewall Rule"), tr("删除后这条规则立即失效", "This rule will take effect immediately upon deletion"), tr("删除规则", "Delete Rule"), rule_text(&rule), script, cx);
                        })));
                    }
                    let mut rw = row(("fw-r", i))
                        .child(div().w(px(200.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(6.0)).child(div().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(r.to.clone()))).children(r.v6.then(|| crate::ui::tag("v6").mono().small())))
                        .child(div().w(px(70.0)).flex_shrink_0().child(crate::ui::tag(r.action.label()).color(fg).bg(bg)))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(if r.from == "Anywhere" { tr("任意地址", "Anywhere").to_string() } else { r.from.clone() })));
                    if firewalld {
                        rw = rw.child(div().w(px(100.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(r.zone.clone())));
                    }
                    rw.child(act)
                })
                .collect();
            col = col.child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("规则", "Rules"))).child(small_n(info.rules.len())));
            if rows.is_empty() {
                let msg = if info.active().is_some() || matches!(front, Some(Front::Iptables | Front::Nftables)) { tr("还没有规则", "No rules yet") } else { tr("防火墙没启用时读不到规则,启用后这里会列出", "Rules are hidden while firewall is disabled; enable it to list rules") };
                col = col.child(div().flex_shrink_0().py(px(28.0)).flex().justify_center().text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(msg));
            } else {
                col = col.child(super::dockerpages::table_flow(header, rows, true));
            }
        }

        // ---- 服务器上已有的 iptables 规则(面板等写的),只读 ----
        if tab == FwTab::Host && front == Some(Front::Iptables) && !info.conflict() && (!info.ext_rules.is_empty() || info.ext_other > 0) {
            let header = div().child(head(tr("目标", "Target")).w(px(200.0))).child(head(tr("动作", "Action")).w(px(70.0))).child(head(tr("来源", "Source")).flex_1().min_w_0()).child(head(tr("所在链", "Chain")).w(px(160.0)));
            let (normal, groups) = firewall::group_live(&info.ext_rules);
            let xrow = |id: (&'static str, usize), r: &firewall::LiveRule, indent: bool| {
                let (fg, bg) = act_color(r.action);
                row(id)
                    .child(div().w(px(200.0)).flex_shrink_0().truncate().pl(px(if indent { 18.0 } else { 0.0 })).text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(format!("{}/{}", r.port, r.proto))))
                    .child(div().w(px(70.0)).flex_shrink_0().child(crate::ui::tag(r.action.label()).color(fg).bg(bg)))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(if r.from.is_empty() { tr("任意地址", "Anywhere").to_string() } else { r.from.clone() })))
                    .child(div().w(px(160.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(r.chain.clone())))
            };
            let mut rows: Vec<Stateful<Div>> = normal.iter().enumerate().map(|(i, r)| xrow(("fw-x", i), r, false)).collect();
            for (gi, g) in groups.iter().enumerate() {
                let open = self.dock.sys.fwf.ext_open.contains(&g.chain);
                let chain = g.chain.clone();
                rows.push(
                    row(("fw-xg", gi))
                        .cursor_pointer()
                        .child(div().w(px(200.0)).flex_shrink_0().flex().flex_row().items_center().gap(px(6.0)).child(icon(if open { IconName::ChevronDown } else { IconName::ChevronRight }, 14.0, c::muted())).child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(tr("封禁", "Banned"))))
                        .child(div().w(px(70.0)).flex_shrink_0().child(crate::ui::tag(tr("拒绝", "Deny")).color(c::danger()).bg(c::danger().opacity(0.17))))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(SharedString::from(g.summary())))
                        .child(div().w(px(160.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(g.chain.clone())))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let set = &mut this.dock.sys.fwf.ext_open;
                            if !set.remove(&chain) {
                                set.insert(chain.clone());
                            }
                            cx.notify();
                        })),
                );
                if open {
                    for (ri, r) in g.rules.iter().enumerate() {
                        rows.push(xrow(("fw-xb", gi * 10000 + ri), r, true));
                    }
                }
            }
            let shown = normal.len() + groups.iter().map(|g| g.rules.len()).sum::<usize>();
            col = col
                .child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("服务器上已有的规则(只读)", "Existing Server Rules (Read-Only)"))).child(small_n(shown)))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("别的程序(如面板)写在 iptables 里的规则,Otter 不修改;它们和上面 Otter 的规则同时生效", "Rules added by other tools (e.g. panels) are untouched by Otter and remain active alongside Otter's rules")));
            if !rows.is_empty() {
                col = col.child(super::dockerpages::table_flow(header, rows, true));
            }
            if info.ext_other > 0 {
                let extra_msg = if is_en() {
                    format!("{} other non-port rules (established connections, loopback, etc.) not listed here", info.ext_other)
                } else {
                    format!("另有 {} 条不含端口的放行/丢弃规则(已建立连接、本机回环等),这里不列出", info.ext_other)
                };
                col = col.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(extra_msg)));
            }
        }

        // ---- 容器暴露端口 ----
        if tab == FwTab::Docker {
            col = match self.fw_exposed(&info, busy, cx) {
                Some(x) => col.child(x),
                None => col.child(div().flex_shrink_0().py(px(28.0)).flex().justify_center().text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("没有容器发布端口到宿主机", "No containers publish ports to the host"))),
            };
        }

        // ---- 只读:nftables / iptables ----
        if tab == FwTab::Host && front.is_none() && !info.raw.trim().is_empty() {
            col = col.child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("当前规则(nftables,只读)", "Current Rules (nftables, Read-Only)"))).child(
                div()
                    .flex_shrink_0()
                    .p(px(14.0))
                    .rounded(px(t::RADIUS_LG))
                    .when(c::is_light(), |d| d.bg(c::field()))
                    .border_1()
                    .border_color(c::dialog_border())
                    .text_size(px(t::TYPE_CAPTION))
                    .font_family(MONO)
                    .text_color(c::muted())
                    .child(SharedString::from(info.raw.clone())),
            );
        }
        col.into_any_element()
    }

    /// 新增规则的窗口(没打开时是 None)
    pub(crate) fn fw_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.page != Page::Firewall || !self.dock.sys.fwf.open {
            return None;
        }
        let ins = self.dock.sys.fwf.inputs.clone()?;
        let info = self.fw_info()?;
        let f = &self.dock.sys.fwf;
        let rules = self.fw_new_rules(cx)?;
        let ssh = self.fw_ssh(info);
        let (can, summary) = match rules.iter().find_map(|r| r.validate().err()) {
            Some(e) => (false, e),
            None if rules.iter().any(|r| firewall::blocks_ssh(r, &ssh)) => (false, tr("这条规则会挡住 SSH 端口,保存后可能连不上服务器", "This rule would block the SSH port and may lock you out").to_string()),
            None => (true, fw_describe(&rules)),
        };
        use crate::ui::{form_field, form_pair, option_card, option_cards, text_field};
        let acts = option_cards([(Action::Allow, IconName::ShieldCheck, tr("放行", "Allow"), tr("允许访问这些端口", "Permit access to these ports")), (Action::Deny, IconName::ShieldBan, tr("丢弃", "Drop"), tr("直接不回应", "Silently drop packets")), (Action::Reject, IconName::ShieldX, tr("拒绝", "Reject"), tr("回复对方端口不可用", "Reply with port unreachable"))].into_iter().enumerate().map(|(i, (a, ic, title, desc))| {
            option_card(("fw-act", i), ic, title, desc, f.action() == a).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.sys.fwf.action = Some(a);
                cx.notify();
            }))
        }));
        let protos_list: [(&str, Proto); 3] = [("TCP", Proto::Tcp), ("UDP", Proto::Udp), (tr("TCP 和 UDP", "TCP & UDP"), Proto::Both)];
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let protos = crate::ui::select_sized(
            crate::ui::FIELD_H,
            "fw-proto",
            IconName::Network,
            protos_list.iter().map(|(l, _)| crate::ui::MenuItem::new(*l)).collect(),
            protos_list.iter().position(|(_, p)| *p == f.proto()).unwrap_or(0),
            f.pick,
            move |_, cx| {
                e1.update(cx, |h, cx| {
                    h.dock.sys.fwf.pick = !h.dock.sys.fwf.pick;
                    cx.notify();
                })
            },
            move |i, _, cx| {
                let p = [Proto::Tcp, Proto::Udp, Proto::Both][i];
                e2.update(cx, |h, cx| {
                    h.dock.sys.fwf.pick = false;
                    h.dock.sys.fwf.proto = Some(p);
                    cx.notify();
                })
            },
            move |_, cx| {
                e3.update(cx, |h, cx| {
                    h.dock.sys.fwf.pick = false;
                    cx.notify();
                })
            },
            None,
        );
        // 常用端口预设:点一下填入端口并选 TCP
        let port_in = ins[0].clone();
        let picked = fw_ports(ins[0].read(cx).value().as_ref());
        let presets = div().flex().flex_row().flex_wrap().gap(px(6.0)).children([("SSH 22", "22"), ("HTTP 80", "80"), ("HTTPS 443", "443"), ("FTP 21", "21"), ("SMTP 25", "25"), ("DNS 53", "53"), ("MySQL 3306", "3306"), ("PostgreSQL 5432", "5432"), ("Redis 6379", "6379"), ("MongoDB 27017", "27017")].into_iter().enumerate().map(|(i, (l, port))| {
            let port_in = port_in.clone();
            let on = picked.iter().any(|p| p == port);
            crate::ui::fill_tag(("fw-preset", i), l, on)
                .on_click(cx.listener(move |this, _, window, cx| {
                // 再点一次取消;可以连续点多个
                let mut v = fw_ports(port_in.read(cx).value().as_ref());
                match v.iter().position(|p| p == port) {
                    Some(k) => {
                        v.remove(k);
                    }
                    None => v.push(port.to_string()),
                }
                port_in.update(cx, |s, cx| s.set_value(v.join(","), window, cx));
                if this.dock.sys.fwf.proto.is_none() {
                    this.dock.sys.fwf.proto = Some(Proto::Tcp);
                }
                cx.notify();
            }))
        }));
        let close = |this: &mut Home, cx: &mut Context<Home>| {
            this.dock.sys.fwf.open = false;
            this.dock.sys.fwf.pick = false;
            cx.notify();
        };
        let first_tcp_port = picked.first().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p > 0);
        let nid = self.sel;
        let tun_tip = (f.action() == Action::Allow).then(|| {
            div()
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::border())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::muted())
                        .child(icon(IconName::ArrowRightLeft, 13.0, c::accent()))
                        .child(tr("只需要自己临时访问？改用 SSH 隧道，不用向公网放行防火墙端口", "Only need temporary personal access? Use an SSH tunnel instead of exposing ports publicly")),
                )
                .child(
                    div()
                        .id("fw-use-tun")
                        .h(px(24.0))
                        .px(px(9.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::accent_soft())
                        .border_1()
                        .border_color(c::accent().opacity(0.35))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_MICRO))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c::accent())
                        .hover(|s| s.bg(c::accent()).text_color(c::on_accent()))
                        .child(tr("改建 SSH 隧道", "Use SSH Tunnel"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            close(this, cx);
                            if let Some(p) = first_tcp_port {
                                this.tunnel_open_preset(nid, if is_en() { format!("Port :{p}") } else { format!("端口 :{p}") }, p, window, cx);
                            } else {
                                this.tunnel_open_modal_for_node(nid, window, cx);
                            }
                        })),
                )
        });
        let title = crate::ui::form_head(tr("新增防火墙规则", "Add Firewall Rule"), tr("保存后立即生效", "Takes effect immediately upon saving"), cx.listener(move |this, _, _, cx| close(this, cx)));
        let body = crate::ui::form_body()
            .child(form_field(tr("动作", "Action")).child(acts))
            .child(form_field(tr("端口", "Port")).required().hint(tr("单个端口或一段,如 80、8000-8100;多个用逗号隔开。点下面的常用端口可直接填入", "Single port or range (e.g. 80, 8000-8100); comma-separated. Click presets below to fill.")).child(text_field(&ins[0]).mono(true)).child(presets))
            .child(form_pair(form_field(tr("协议", "Protocol")).child(protos), form_field(tr("来源", "Source")).note(tr("可不填", "Optional")).hint(tr("留空表示任意地址", "Leave blank for any address")).child(text_field(&ins[1]).mono(true))))
            .children(tun_tip);
        let cancel = crate::node_form::ctl_btn("fw-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
        let submit = crate::ui::pri_btn("fw-ok", tr("保存", "Save"), can, None).on_click(cx.listener(|this, _, _, cx| this.fw_submit(cx)));
        let footer = crate::ui::form_foot(Some((summary.into(), if can { c::ghost() } else { c::danger() })), [cancel.into_any_element(), submit.into_any_element()]);
        Some(crate::ui::modal(
            "fw-dialog",
            560.0,
            cx.listener(move |this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    close(this, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    this.fw_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [title.into_any_element(), body.into_any_element(), footer.into_any_element()],
        ))
    }
}

fn small_n(n: usize) -> Div {
    div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(n.to_string())
}

/// 截图用的示例数据:`OTTER_FW_DEMO=firewalld|off|none` 换场景
pub(crate) fn demo_fw() -> &'static str {
    match std::env::var("OTTER_FW_DEMO").as_deref() {
        Ok("firewalld") => "@@HAS firewall-cmd nft\n@@ON firewalld\n@@SSH 22\n@@FWD public\n@@ZONE public\npublic (active)\n  target: default\n  interfaces: eth0\n  sources: 10.8.0.0/24\n  services: cockpit ssh\n  ports: 80/tcp 443/tcp 8000-8100/udp\n  rich rules: \n\trule family=\"ipv4\" source address=\"203.0.113.5\" port port=\"3306\" protocol=\"tcp\" accept\n\trule port port=\"6379\" protocol=\"tcp\" drop\n",
        Ok("off") => "@@HAS ufw nft\n@@ON\n@@SSH 22\n@@UFW\nStatus: inactive\n@@UFWN\nStatus: inactive\n@@RAW\n",
        Ok("ipt") => "@@HAS iptables nft\n@@ON\n@@SSH 22\n@@RAW\n-P INPUT ACCEPT\n-A INPUT -j OTTER-INPUT\n@@IPTX\n-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT\n-A INPUT -j 1PANEL-INPUT\n-A INPUT -j YJ-FIREWALL-INPUT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 22 -j ACCEPT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 28000 -j ACCEPT\n-A 1PANEL-INPUT -p udp -m udp --dport 443 -j ACCEPT\n-A 1PANEL-INPUT -p tcp -m tcp --dport 443 -j ACCEPT\n-A YJ-FIREWALL-INPUT -s 117.137.24.4/32 -p tcp -m tcp --dport 22 -j REJECT\n-A YJ-FIREWALL-INPUT -s 117.137.24.4/32 -p udp -m udp --dport 22 -j REJECT\n-A YJ-FIREWALL-INPUT -s 134.175.47.14/32 -p tcp -m tcp --dport 22 -j REJECT\n-A YJ-FIREWALL-INPUT -s 134.175.47.14/32 -p udp -m udp --dport 22 -j REJECT\n@@IPT\nallow tcp 80 -\nallow tcp 443 -\ndrop tcp 3306 -\nallow tcp 5432 203.0.113.0/24\n@@POL ACCEPT\n@@IPTON\n@@DU\ntcp 8097 deny\n@@DUL\n-A DOCKER-USER -p tcp -m conntrack --ctorigdstport 8097 --ctdir ORIGINAL ! -i docker0 ! -i br-+ -m comment --comment otter:dp -j DROP\n",
        Ok("nft") => "@@HAS ufw nft\n@@ON\n@@SSH 22\n@@NFTON\n@@NFT\nallow tcp 80 -\nallow tcp 443 -\ndrop tcp 3306 -\nallow tcp 5432 2001:db8::/32\n@@DU\n@@DUL\n",
        Ok("none") => "@@HAS nft\n@@ON\n@@SSH 22\n@@RAW\ntable inet filter {\n\tchain input {\n\t\ttype filter hook input priority filter; policy accept;\n\t\ttcp dport 22 accept\n\t}\n}\n",
        _ => "@@HAS ufw iptables nft\n@@ON ufw\n@@SSH 22\n@@UFW\nStatus: active\nLogging: on (low)\nDefault: deny (incoming), allow (outgoing), disabled (routed)\n@@UFWN\nStatus: active\n\n     To                         Action      From\n     --                         ------      ----\n[ 1] 22/tcp                     ALLOW IN    Anywhere\n[ 2] 80/tcp                     ALLOW IN    Anywhere\n[ 3] 443/tcp                    ALLOW IN    Anywhere\n[ 4] 3306/tcp                   ALLOW IN    203.0.113.0/24\n[ 5] 6379                       DENY IN     Anywhere\n[ 6] 22/tcp (v6)                ALLOW IN    Anywhere (v6)\n[ 7] 80/tcp (v6)                ALLOW IN    Anywhere (v6)\n@@DU\ntcp 8097 deny\n@@DUL\n-A DOCKER-USER -p tcp -m conntrack --ctorigdstport 8097 --ctdir ORIGINAL ! -i docker0 ! -i br-+ -m comment --comment otter:dp -j DROP\n",
    }
}

/// 端口框里的内容拆成一个个端口(逗号、空格、顿号隔开)
fn fw_ports(s: &str) -> Vec<String> {
    s.split([',', ',', '、', ' ', ';']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect()
}

/// 一次添加多个端口时的一句话摘要
fn fw_describe(ns: &[NewRule]) -> String {
    match ns {
        [one] => one.describe(),
        [first, ..] => NewRule { port: ns.iter().map(|n| n.port.as_str()).collect::<Vec<_>>().join("、"), ..first.clone() }.describe(),
        [] => String::new(),
    }
}

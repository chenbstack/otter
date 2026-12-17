//! 工具箱新增的六个工具页:主机名与 hosts/DNS、内核参数、SSH 公钥、SSH 安全设置、用户与 sudo、fail2ban。
//!
//! 逻辑(脚本、解析、防锁死检查)在 `crate::toolbox::{host,sysctl,ssh,users,fail2ban}`,这里只管界面和确认框。
//! 要改服务器的操作都先弹确认框(`DockAsk` + `Action::Sys`),完成后重读该工具的状态。设计见 `docs/modules/toolbox.md`。

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};

use super::super::*;
use super::daemonpage::{labeled, switch};
use super::dockerpages::{DockAsk, head, row, small, table_flow};
use super::syspages::{chip, message, reading};
use super::toolboxpage::{Tool, card, mono_text, section};
use crate::docker::Action as DockAction;
use crate::guard::{self, GuardConfig, GuardStatus};
use crate::i18n::{is_en, tr};
use crate::sysops::{Guard, Job, Kind};
use crate::toolbox::fail2ban::{self as f2b, F2bInfo};
use crate::toolbox::host::{self, DnsMode, HostEntry, HostInfo};
use crate::toolbox::ssh::{self, AuthKey, SshInfo};
use crate::toolbox::sysctl::{self, Control, SysctlInfo};
use crate::toolbox::users::{self, Op, Pw, UsersInfo};

// 输入框编号
const I_HOSTNAME: usize = 0;
const I_HIP: usize = 1;
const I_HNAMES: usize = 2;
const I_HNOTE: usize = 3;
const I_DNS1: usize = 4;
const I_DNS2: usize = 5;
const I_SSHPORT: usize = 6;
const I_USER: usize = 7;
const I_UPW: usize = 8;
const I_PWNEW: usize = 9;
const I_IGN: usize = 10;
const I_BAN_IP: usize = 11;
const I_PROBE_PATH: usize = 12;
const I_WEB_LOG_DIR: usize = 13;
const INPUTS: [(&str, &str); 14] = [
    ("新主机名,如 web-01", "New hostname, e.g. web-01"),
    ("IP,如 10.0.0.5", "IP, e.g. 10.0.0.5"),
    ("域名,多个用空格分开", "Hostnames, space-separated"),
    ("备注(可选)", "Comment (optional)"),
    ("主 DNS,如 1.1.1.1", "Primary DNS, e.g. 1.1.1.1"),
    ("备用 DNS(可选)", "Secondary DNS (optional)"),
    ("新端口,如 2222", "New port, e.g. 2222"),
    ("用户名,如 deploy", "Username, e.g. deploy"),
    ("密码(可留空,用公钥登录)", "Password (optional if using SSH key)"),
    ("新密码", "New password"),
    ("IP 或网段,如 10.0.0.0/8", "IP or CIDR, e.g. 10.0.0.0/8"),
    ("手动封禁 IP,如 198.51.100.7", "IP to ban, e.g. 198.51.100.7"),
    ("自定义敏感路径,如 /admin 或 /swagger", "Custom path, e.g. /admin or /swagger"),
    ("Nginx/OpenResty 日志目录或文件,如 /var/log/nginx", "Nginx/OpenResty log dir or file, e.g. /var/log/nginx"),
];
// 多行输入编号
const A_KEY: usize = 0;
const A_UKEY: usize = 1;

#[derive(Default)]
pub(crate) struct MoreUi {
    pub(super) host: Option<Result<HostInfo, String>>,
    pub(super) sysctl: Option<Result<SysctlInfo, String>>,
    pub(super) ssh: Option<Result<SshInfo, String>>,
    pub(super) users: Option<Result<UsersInfo, String>>,
    pub(super) f2b: Option<Result<F2bInfo, String>>,
    pub(super) guard: Option<Result<GuardStatus, String>>,
    guard_legacy_tab: bool,
    /// 入侵防护子页签：0=封禁与记录, 1=SSH 防护, 2=网站防护, 3=白名单
    guard_tab: u8,
    /// 手动封禁时长档位索引（对应 guard::MANUAL_BANTIMES，默认 1 = 1 天）
    guard_manual_dur_idx: Option<usize>,
    /// 鼠标是否悬浮在 otter-guard 资源占用指标上
    guard_res_hover: bool,
    inputs: Vec<Entity<InputState>>,
    areas: Vec<Entity<TextareaState>>,
    /// 正在编辑的 hosts 记录:(行号, 原文)
    host_edit: Option<(usize, String)>,
    /// 公钥页选中的用户
    key_user: String,
    new_sudo: bool,
    del_home: bool,
    /// 正在改密码的用户
    pw_target: Option<String>,
}

impl Tool {
    /// 读取这个工具状态的脚本和是否要 root
    pub(super) fn read_script(self) -> Option<(String, bool)> {
        Some(match self {
            Tool::Host => (host::HOST_SCRIPT.to_string(), false),
            Tool::Sysctl => (sysctl::read_script(), false),
            Tool::Ssh | Tool::Keys => (ssh::SSH_SCRIPT.to_string(), true),
            Tool::Users => (users::USERS_SCRIPT.to_string(), true),
            Tool::Fail2ban => (
                format!(
                    "echo '@@OTTER_GUARD_BEGIN'\n{}\necho '@@OTTER_GUARD_END'\n{}",
                    guard::status_script(),
                    f2b::F2B_SCRIPT
                ),
                true,
            ),
            _ => return None,
        })
    }
}

fn srow(title: &'static str, desc: impl Into<SharedString>, ctl: impl IntoElement) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(c::border())
        .child(div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(title)).child(small(desc, c::ghost())))
        .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(6.0)).child(ctl))
}

fn input_box(e: &Entity<InputState>) -> crate::ui::TextField {
    crate::ui::text_field(e).bar().flex_1().min_w_0()
}

fn area_box(e: &Entity<TextareaState>, h: f32) -> Div {
    div().h(px(h)).rounded(px(t::RADIUS_MD)).bg(c::field()).border_1().border_color(c::field_border()).text_size(px(t::TYPE_CONTROL)).child(Textarea::new(e).appearance(false).with_size(px(12.0 / 0.875)).h_full())
}

impl Home {
    fn more_make(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock.sys.tool.more.inputs.is_empty() {
            return;
        }
        let inputs: Vec<Entity<InputState>> = INPUTS
            .iter()
            .enumerate()
            .map(|(i, (zh, en))| {
                let masked = i == I_UPW || i == I_PWNEW;
                let ph = tr(zh, en);
                let e = cx.new(|cx| InputState::new(window, cx).placeholder(ph).masked(masked));
                cx.observe(&e, |_, _, cx| cx.notify()).detach();
                e
            })
            .collect();
        let areas: Vec<Entity<TextareaState>> = [
            tr("粘贴公钥(一行,通常是 id_ed25519.pub 的内容)", "Paste public key (single line, e.g. id_ed25519.pub)"),
            tr("公钥(可选,一行)", "Public key (optional, single line)"),
        ]
            .iter()
            .map(|ph| {
                let e = cx.new(|cx| TextareaState::new(window, cx).placeholder(*ph).rows(3));
                cx.observe(&e, |_, _, cx| cx.notify()).detach();
                e
            })
            .collect();
        let m = &mut self.dock.sys.tool.more;
        m.inputs = inputs;
        m.areas = areas;
    }

    pub(super) fn more_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.more_make(window, cx);
    }

    fn mi(&self, i: usize) -> Option<&Entity<InputState>> {
        self.dock.sys.tool.more.inputs.get(i)
    }

    fn mtext(&self, i: usize, cx: &App) -> String {
        self.mi(i).map(|e| e.read(cx).value().trim().to_string()).unwrap_or_default()
    }

    fn mset(&self, i: usize, v: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.mi(i).cloned() {
            e.update(cx, |s, cx| s.set_value(v, window, cx));
        }
    }

    fn atext(&self, i: usize, cx: &App) -> String {
        self.dock.sys.tool.more.areas.get(i).map(|e| e.read(cx).value().trim().to_string()).unwrap_or_default()
    }

    fn aclear(&self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.dock.sys.tool.more.areas.get(i).cloned() {
            e.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    fn login_user(&self) -> String {
        crate::ctl::split_user_host(&self.node().user_host).0
    }

    pub(super) fn more_loaded(&mut self, kind: Kind, res: Result<String, String>) {
        let m = &mut self.dock.sys.tool.more;
        fn keep<T>(slot: &mut Option<Result<T, String>>, r: Result<T, String>) {
            if r.is_ok() || !matches!(slot, Some(Ok(_))) {
                *slot = Some(r);
            }
        }
        match kind {
            Kind::ToolHost => keep(&mut m.host, res.and_then(|s| host::parse_host(&s))),
            Kind::ToolSysctl => keep(&mut m.sysctl, res.and_then(|s| sysctl::parse_sysctl(&s))),
            Kind::ToolSsh => keep(&mut m.ssh, res.and_then(|s| ssh::parse_ssh(&s))),
            Kind::ToolUsers => keep(&mut m.users, res.and_then(|s| users::parse_users(&s))),
            Kind::ToolF2b => match res {
                Ok(raw) => {
                    if let (Some(s), Some(e)) = (raw.find("@@OTTER_GUARD_BEGIN"), raw.find("@@OTTER_GUARD_END"))
                        && e > s
                    {
                        let g_raw = &raw[s + "@@OTTER_GUARD_BEGIN".len()..e];
                        let f_raw = &raw[e + "@@OTTER_GUARD_END".len()..];
                        let g_st = guard::parse_status(g_raw);
                        // 将远端生效的 SSH 敲门端口顺序自动同步到本地 Otter 节点配置
                        let sync_ports: Vec<u16> = if g_st.active && g_st.config.knock.enabled && g_st.config.knock.ports.len() >= 2 {
                            g_st.config.knock.ports.clone()
                        } else {
                            Vec::new()
                        };
                        keep(&mut m.guard, Ok(g_st));
                        keep(&mut m.f2b, f2b::parse_f2b(f_raw));
                        let nid = self.node().id;
                        if let Some(store) = self.store.as_mut() {
                            let _ = store.save_knock_ports(nid, &sync_ports);
                        }
                    } else {
                        keep(&mut m.f2b, f2b::parse_f2b(&raw));
                    }
                }
                Err(e) => {
                    keep(&mut m.guard, Err(e.clone()));
                    keep(&mut m.f2b, Err(e));
                }
            },
            _ => {}
        }
    }

    pub(super) fn more_reset_forms(&mut self) {
        let m = &mut self.dock.sys.tool.more;
        m.host_edit = None;
        m.pw_target = None;
    }

    /// 要在服务器上改东西:先弹确认框;`input` 经 stdin 交给脚本(密码、公钥不进命令行)
    #[allow(clippy::too_many_arguments)]
    fn more_ask(&mut self, tool: Tool, title: &'static str, body: String, verb: &'static str, name: String, script: Result<String, String>, input: Option<String>, calm: bool, secs: u64, guard: Option<Guard>, list: Vec<String>, cx: &mut Context<Self>) {
        let script = match script {
            Ok(s) => s,
            Err(e) => return self.tool_notice_pub(e, cx),
        };
        let reload = tool.read_script().map(|(s, root)| (tool.kind(), s, root));
        let job = Job { label: verb.into(), target: name.clone(), script, root: true, input, reload, guard, secs, calm };
        let mut l = vec![body];
        l.extend(list);
        self.ask(DockAsk { title, tile: tool.icon(), name, detail: tool.title(), body: "", label: verb, action: DockAction::Sys(job), list: l }, cx);
    }

    // ================= 主机名与 hosts/DNS =================

    fn host_submit_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (ip, names, note) = (self.mtext(I_HIP, cx), self.mtext(I_HNAMES, cx), self.mtext(I_HNOTE, cx));
        let line = match host::hosts_line(&ip, &names, &note) {
            Ok(l) => l,
            Err(e) => return self.tool_notice_pub(e, cx),
        };
        match self.dock.sys.tool.more.host_edit.clone() {
            Some((n, old)) => {
                if line == old {
                    return self.tool_notice_pub(tr("没有改动", "No changes"), cx);
                }
                let body = if is_en() { format!("Replace line in /etc/hosts: {old}") } else { format!("把 /etc/hosts 的这一行:{old}") };
                let to_s = if is_en() { format!("With: {line}") } else { format!("改成:{line}") };
                self.more_ask(Tool::Host, tr("修改 hosts 记录", "Edit Hosts Entry"), body, tr("修改记录", "Update Entry"), ip.clone(), Ok(host::hosts_edit_script(n, &old, &line)), None, true, 0, None, vec![to_s, tr("改之前备份为 /etc/hosts.otter-bak", "Backs up /etc/hosts to /etc/hosts.otter-bak first").into()], cx);
            }
            None => {
                let body = if is_en() { format!("Append to /etc/hosts: {line}") } else { format!("在 /etc/hosts 末尾添加:{line}") };
                self.more_ask(Tool::Host, tr("添加 hosts 记录", "Add Hosts Entry"), body, tr("添加记录", "Add Entry"), ip.clone(), Ok(host::hosts_add_script(&line)), None, true, 0, None, vec![tr("改之前备份为 /etc/hosts.otter-bak", "Backs up /etc/hosts to /etc/hosts.otter-bak first").into()], cx);
            }
        }
        self.host_form_reset(window, cx);
    }

    fn host_form_reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.sys.tool.more.host_edit = None;
        for i in [I_HIP, I_HNAMES, I_HNOTE] {
            self.mset(i, "", window, cx);
        }
        cx.notify();
    }

    fn host_entry_row(&self, i: usize, e: &HostEntry, cx: &mut Context<Self>) -> Stateful<Div> {
        let editing = self.dock.sys.tool.more.host_edit.as_ref().is_some_and(|(n, _)| *n == e.line);
        let e1 = e.clone();
        let e2 = e.clone();
        let acts = div()
            .w(px(130.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .justify_end()
            .gap(px(2.0))
            .child(chip(("hs-edit", i), tr("编辑", "Edit"), editing).on_click(cx.listener(move |this, _, window, cx| {
                this.dock.sys.tool.more.host_edit = Some((e1.line, e1.raw.clone()));
                this.mset(I_HIP, &e1.ip, window, cx);
                this.mset(I_HNAMES, &e1.names.join(" "), window, cx);
                this.mset(I_HNOTE, &e1.comment, window, cx);
                cx.notify();
            })))
            .child(chip(("hs-del", i), tr("删除", "Delete"), false).on_click(cx.listener(move |this, _, _, cx| {
                let sys = e2.names.iter().any(|n| n == "localhost") || e2.ip.starts_with("127.") || e2.ip == "::1";
                let mut list = vec![tr("删除前备份为 /etc/hosts.otter-bak", "Backs up /etc/hosts to /etc/hosts.otter-bak first").to_string()];
                if sys {
                    list.push(tr("这是本机回环地址的记录,很多程序依赖它,删掉可能让本机服务连不上自己", "Loopback entry required by many services; deleting it may break local connections").into());
                }
                let body = if is_en() { format!("Delete line from /etc/hosts: {}", e2.raw.trim()) } else { format!("删除 /etc/hosts 里的这一行:{}", e2.raw.trim()) };
                this.more_ask(Tool::Host, tr("删除 hosts 记录", "Delete Hosts Entry"), body, tr("删除记录", "Delete Entry"), e2.ip.clone(), Ok(host::hosts_delete_script(e2.line, &e2.raw)), None, !sys, 0, None, list, cx);
            })));
        row(("hs-r", i))
            .child(div().w(px(150.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(e.ip.clone())))
            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::secondary()).child(SharedString::from(e.names.join(" "))))
            .child(div().w(px(200.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(e.comment.clone())))
            .child(acts)
    }

    pub(crate) fn host_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.host {
            None => return reading(tr("读取主机名和 hosts", "Loading hostname & hosts")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了主机信息", "Failed to load host info"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let (Some(name_in), Some(dns1), Some(dns2), Some(ip_in), Some(names_in), Some(note_in)) = (self.mi(I_HOSTNAME).cloned(), self.mi(I_DNS1).cloned(), self.mi(I_DNS2).cloned(), self.mi(I_HIP).cloned(), self.mi(I_HNAMES).cloned(), self.mi(I_HNOTE).cloned()) else { return reading(tr("准备", "Preparing")) };
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 主机名
        let cur = info.hostname.clone();
        col = col.child(
            card()
                .child(section(tr("主机名", "Hostname")))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_end()
                        .gap(px(12.0))
                        .child(labeled(tr("当前", "Current"), "", div().h(px(32.0)).flex().items_center().child(mono_text(if cur.is_empty() { "—".to_string() } else { cur.clone() }))))
                        .child(div().flex_1().min_w_0().child(labeled(tr("改成", "Change To"), "", input_box(&name_in))))
                        .child(button("hn-set", IconName::Check, tr("修改", "Update")).on_click(cx.listener(move |this, _, _, cx| {
                            let n = this.mtext(I_HOSTNAME, cx);
                            if n == cur {
                                return this.tool_notice_pub(tr("和现在的主机名一样", "Same as current hostname"), cx);
                            }
                            let body = if is_en() {
                                format!("Change hostname to {n} immediately (persists after reboot) and update 127.0.1.1 in /etc/hosts")
                            } else {
                                format!("主机名改成 {n},立即生效、重启后保留;/etc/hosts 里的 127.0.1.1 行同步改")
                            };
                            this.more_ask(Tool::Host, tr("修改主机名", "Change Hostname"), body, tr("修改主机名", "Change Hostname"), n.clone(), host::set_hostname_script(&n), None, true, 0, None, vec![tr("已经打开的终端里提示符要重新登录才会变", "Open terminal prompts will update after re-login").into()], cx);
                        }))),
                )
                .child(small(tr("小写字母、数字和 -,可以用 . 分隔成域名形式", "Lowercase letters, digits, hyphens, and dots (FQDN)"), c::ghost())),
        );

        // DNS
        let dns_now = if info.dns.is_empty() { "—".to_string() } else { info.dns.join("  ") };
        let mut dns = card().child(section(tr("DNS 服务器", "DNS Servers"))).child(div().flex().flex_row().items_baseline().gap(px(10.0)).child(small(tr("当前生效", "Active"), c::ghost())).child(mono_text(dns_now)));
        match &info.mode {
            DnsMode::Readonly(why) => {
                let msg = if is_en() { format!("Read-only: {why}") } else { format!("这里不能改:{why}") };
                dns = dns.child(small(msg, c::warn()));
            }
            mode => {
                let mode_c = mode.clone();
                let nm_c = if let DnsMode::NetworkManager { name, .. } = mode { Some(name.clone()) } else { None };
                let resolved = *mode == DnsMode::Resolved;
                let nm_name = if let DnsMode::NetworkManager { name, .. } = mode { Some(name.clone()) } else { None };
                let managed = resolved || nm_name.is_some();
                let mut form = div().flex().flex_row().items_end().gap(px(12.0)).child(div().flex_1().min_w_0().child(labeled(tr("主 DNS", "Primary DNS"), "", input_box(&dns1)))).child(div().flex_1().min_w_0().child(labeled(tr("备用 DNS", "Secondary DNS"), "", input_box(&dns2)))).child(button("dns-set", IconName::Check, tr("应用", "Apply")).on_click(cx.listener(move |this, _, _, cx| {
                    let list: Vec<String> = [this.mtext(I_DNS1, cx), this.mtext(I_DNS2, cx)].into_iter().filter(|s| !s.is_empty()).collect();
                    let body = if is_en() { format!("Set DNS servers to {}", list.join(", ")) } else { format!("DNS 服务器改成 {}", list.join("、")) };
                    let note = if resolved {
                        tr("写入 /etc/systemd/resolved.conf.d/99-otter.conf 并重启 systemd-resolved;和 DHCP 下发的 DNS 并存", "Writes /etc/systemd/resolved.conf.d/99-otter.conf and restarts systemd-resolved; coexists with DHCP DNS").to_string()
                    } else if let Some(n) = &nm_c {
                        if is_en() { format!("Updates DNS on NetworkManager connection \"{n}\" immediately without dropping the network; coexists with DHCP DNS") } else { format!("改 NetworkManager 连接「{n}」的 DNS 并立即应用(不断网);和 DHCP 下发的 DNS 并存") }
                    } else {
                        tr("改写 /etc/resolv.conf 的 nameserver 行(原文件备份为 resolv.conf.otter-bak);网络服务重启后可能被还原", "Updates nameserver lines in /etc/resolv.conf (backed up as resolv.conf.otter-bak); may be reset on network restart").to_string()
                    };
                    this.more_ask(Tool::Host, tr("修改 DNS", "Update DNS"), body, tr("修改 DNS", "Update DNS"), list.join(" "), host::dns_set_script(&mode_c, &list), None, true, 0, None, vec![note, tr("改完会读回确认生效,没生效自动还原", "Verifies changes after applying and rolls back automatically if ineffective").into()], cx);
                })));
                if managed && !info.dns_otter.is_empty() {
                    let mode_r = mode.clone();
                    form = form.child(button("dns-reset", IconName::RefreshCw, tr("恢复默认", "Reset")).on_click(cx.listener(move |this, _, _, cx| {
                        this.more_ask(Tool::Host, tr("恢复默认 DNS", "Reset DNS to Default"), tr("删除手动设置的 DNS,恢复成网络下发的默认值", "Removes custom DNS settings and restores network defaults").into(), tr("恢复默认 DNS", "Reset DNS"), "DNS".into(), Ok(host::dns_reset_script(&mode_r)), None, true, 0, None, Vec::new(), cx);
                    })));
                }
                let mgmt = if resolved {
                    tr("由 systemd-resolved 管理", "Managed by systemd-resolved").to_string()
                } else if let Some(n) = &nm_name {
                    if is_en() { format!("Managed by NetworkManager (connection \"{n}\")") } else { format!("由 NetworkManager 管理,改的是连接「{n}」") }
                } else {
                    tr("直接改 /etc/resolv.conf", "Edits /etc/resolv.conf directly").to_string()
                };
                dns = dns.child(form).child(small(mgmt, c::ghost()));
            }
        }
        col = col.child(dns);

        // hosts
        let editing = self.dock.sys.tool.more.host_edit.is_some();
        let cnt_s = if is_en() { format!("{} entries", info.entries.len()) } else { format!("{} 条", info.entries.len()) };
        col = col.child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("hosts 记录", "Hosts Entries"))).child(small(cnt_s, c::ghost())));
        let header = div().child(head("IP").w(px(150.0))).child(head(tr("域名", "Hostnames")).flex_1().min_w_0()).child(head(tr("备注", "Comment")).w(px(200.0))).child(div().w(px(130.0)));
        let rows: Vec<Stateful<Div>> = info.entries.iter().enumerate().map(|(i, e)| self.host_entry_row(i, e, cx)).collect();
        col = col.child(table_flow(header, rows, true));
        let form = div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(12.0))
            .child(div().w(px(200.0)).child(labeled("IP", "", input_box(&ip_in))))
            .child(div().flex_1().min_w_0().child(labeled(tr("域名", "Hostnames"), "", input_box(&names_in))))
            .child(div().w(px(200.0)).child(labeled(tr("备注", "Comment"), "", input_box(&note_in))))
            .child(button("hs-submit", IconName::Check, if editing { tr("保存", "Save") } else { tr("添加", "Add") }).on_click(cx.listener(|this, _, window, cx| this.host_submit_entry(window, cx))))
            .children(editing.then(|| button("hs-cancel", IconName::X, tr("取消", "Cancel")).on_click(cx.listener(|this, _, window, cx| this.host_form_reset(window, cx)))));
        col = col.child(card().child(section(if editing { tr("编辑记录", "Edit Entry") } else { tr("添加记录", "Add Entry") })).child(form).child(small(tr("每一行都能改,包括系统自带的 localhost;改之前先核对原文,文件在你打开之后被别人改过会拒绝", "All lines are editable including localhost; verifies original line before writing to avoid overwriting external changes"), c::ghost())));
        col.into_any_element()
    }

    // ================= 内核参数 =================

    pub(crate) fn sysctl_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.sysctl {
            None => return reading(tr("读取内核参数", "Loading kernel parameters")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了内核参数", "Failed to load kernel parameters"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let mut c1 = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("常用内核参数", "Common Kernel Parameters"))));
        for (i, it) in sysctl::ITEMS.iter().enumerate() {
            let cur = info.value(it.key).to_string();
            let saved = info.saved(it.key).is_some() || (it.control == Control::Bbr && info.saved("net.core.default_qdisc").is_some());
            let mut ctl = div().flex().flex_row().items_center().gap(px(8.0));
            match it.control {
                Control::Switch { on, off } => {
                    let is_on = cur == on;
                    let mut sw = div().id(("sy-sw", i)).flex_shrink_0().child(switch("sy-s", is_on)).cursor_pointer();
                    let (key, target) = (it.key, if is_on { off } else { on });
                    sw = sw.on_click(cx.listener(move |this, _, _, cx| this.sysctl_apply(key, target, cx)));
                    ctl = ctl.child(sw);
                }
                Control::Presets(list) => {
                    for (j, v) in list.iter().enumerate() {
                        let (key, v) = (it.key, *v);
                        ctl = ctl.child(chip(("sy-p", i * 10 + j), v, cur == v).on_click(cx.listener(move |this, _, _, cx| {
                            if this.dock.sys.tool.more.sysctl.as_ref().and_then(|r| r.as_ref().ok()).map(|i| i.value(key) == v).unwrap_or(false) {
                                return;
                            }
                            this.sysctl_apply(key, v, cx)
                        })));
                    }
                }
                Control::Bbr => {
                    let is_on = cur == "bbr";
                    let mut sw = div().id(("sy-sw", i)).flex_shrink_0().child(switch("sy-s", is_on));
                    if info.bbr || is_on {
                        let target = if is_on { "cubic" } else { "bbr" };
                        sw = sw.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.sysctl_apply("net.ipv4.tcp_congestion_control", target, cx)));
                    } else {
                        sw = sw.opacity(0.45);
                    }
                    ctl = ctl.child(small(if cur.is_empty() { "—".to_string() } else { cur.clone() }, c::ghost())).child(sw);
                }
            }
            if saved {
                let key = it.key;
                ctl = ctl.child(chip(("sy-rs", i), tr("恢复默认", "Reset"), false).on_click(cx.listener(move |this, _, _, cx| {
                    let body = if is_en() { format!("Remove {key} from /etc/sysctl.d/99-otter.conf") } else { format!("删除 Otter 在 /etc/sysctl.d/99-otter.conf 里写的 {key}") };
                    this.more_ask(Tool::Sysctl, tr("恢复默认", "Reset to Default"), body, tr("恢复默认", "Reset"), key.to_string(), sysctl::reset_script(key), None, true, 0, None, vec![tr("当前运行值不变,重启后恢复系统默认", "Runtime value stays until reboot, when system default is restored").into()], cx);
                })));
            }
            let mut desc = it.desc.to_string();
            if it.control == Control::Bbr && !info.bbr {
                desc.push_str(tr("(这台服务器的内核不支持)", " (not supported by this kernel)"));
            }
            let mut r = srow(it.title, desc, ctl);
            if saved {
                r = r.child(div().flex_shrink_0().child(crate::ui::tag(tr("Otter 设置", "Otter")).color(c::accent())));
            }
            c1 = c1.child(r);
        }
        div().flex().flex_col().gap(px(12.0)).child(c1).child(small(tr("改动立即生效,并写进 /etc/sysctl.d/99-otter.conf,重启后保留。swappiness 在 Swap 工具里设置", "Changes apply immediately and persist in /etc/sysctl.d/99-otter.conf. Configure swappiness in the Swap tool."), c::ghost())).into_any_element()
    }

    fn sysctl_apply(&mut self, key: &'static str, val: &'static str, cx: &mut Context<Self>) {
        let Some(it) = sysctl::item(key) else { return };
        let mut list = vec![tr("立即生效,写进 /etc/sysctl.d/99-otter.conf,重启后保留", "Applies immediately and persists in /etc/sysctl.d/99-otter.conf").to_string()];
        if !it.warn.is_empty() {
            list.push(it.warn.to_string());
        }
        let shown = if it.control == Control::Bbr {
            if is_en() { format!("{key} = {val} (also sets net.core.default_qdisc = fq)") } else { format!("{} = {val}(同时设置 net.core.default_qdisc = fq)", key) }
        } else {
            format!("{key} = {val}")
        };
        self.more_ask(Tool::Sysctl, tr("修改内核参数", "Update Kernel Parameter"), shown, tr("修改内核参数", "Update Parameter"), it.title.to_string(), sysctl::set_script(key, val), None, it.warn.is_empty(), 0, None, list, cx);
    }

    // ================= SSH 设置 =================

    fn ssh_apply(&mut self, key: &'static str, val: String, title: &'static str, desc: String, cx: &mut Context<Self>) {
        let Some(Ok(info)) = self.dock.sys.tool.more.ssh.clone() else { return };
        let login = self.login_user();
        if let Err(e) = ssh::check_change(&info, &login, key, &val) {
            return self.tool_notice_pub(e, cx);
        }
        let script = ssh::set_script(key, &val);
        let (_, host, port) = crate::ctl::split_user_host(&self.node().user_host);
        // 改端口后,要连新端口才算成功
        let gport = if key == "Port" { val.parse().unwrap_or(port) } else { port };
        let guard = Some(Guard { host, port: gport, secs: ssh::GUARD_SECS, cancel: ssh::guard_cancel(), what: tr("SSH 设置", "SSH config").into() });
        let mut list = vec![
            if is_en() {
                format!("Server waits {}s after applying: kept if a new SSH connection succeeds, otherwise rolled back automatically", ssh::GUARD_SECS)
            } else {
                format!("改完后服务器会等 {} 秒:本机能新建 SSH 连接就保留;连不上会自动还原,不会把你锁在外面", ssh::GUARD_SECS)
            },
            tr("已经打开的连接不受影响", "Existing open connections are unaffected").to_string(),
        ];
        if key == "Port" {
            list.push(if is_en() {
                format!("Ensure firewall and cloud security groups allow TCP {val}, and update the port in connection settings")
            } else {
                format!("请先确认防火墙和云厂商安全组已放行 TCP {val};连接设置里的端口也要改成新的")
            });
        }
        self.more_ask(Tool::Ssh, title, desc, tr("修改 SSH 设置", "Update SSH Config"), key.to_string(), script, None, false, 120, guard, list, cx);
    }

    pub(crate) fn ssh_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.ssh {
            None => return reading(tr("读取 SSH 设置", "Loading SSH settings")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了 SSH 设置", "Failed to load SSH settings"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let Some(port_in) = self.mi(I_SSHPORT).cloned() else { return reading(tr("准备", "Preparing")) };
        let mark = |k: &str| info.otter_value(k).is_some();
        let tag_if = |r: Div, k: &str| if mark(k) { r.child(div().flex_shrink_0().child(crate::ui::tag(tr("Otter 设置", "Otter")).color(c::accent()))) } else { r };
        let mut c1 = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("SSH 登录安全", "SSH Login Security"))));

        // 端口
        let cur_port = info.ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(if is_en() { ", " } else { "、" });
        let ctl = div().flex().flex_row().items_center().gap(px(8.0)).child(mono_text(cur_port.clone())).child(div().w(px(130.0)).child(input_box(&port_in))).child(chip(("ssh-port", 0), tr("修改", "Update"), false).on_click(cx.listener(|this, _, _, cx| {
            let v = this.mtext(I_SSHPORT, cx);
            let desc = if is_en() { format!("Change sshd listen port to {v}") } else { format!("sshd 的监听端口改成 {v}") };
            this.ssh_apply("Port", v.clone(), tr("修改 SSH 端口", "Change SSH Port"), desc, cx);
        })));
        c1 = c1.child(tag_if(srow(tr("端口", "Port"), tr("改掉默认的 22 能挡掉大部分自动扫描", "Changing default port 22 avoids most automated scans"), ctl), "Port"));

        // root 登录
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (v, label)) in [("yes", tr("允许", "Allow")), ("prohibit-password", tr("仅密钥", "Key Only")), ("no", tr("禁止", "Deny"))].into_iter().enumerate() {
            ctl = ctl.child(chip(("ssh-root", i), label, info.root_login == v).on_click(cx.listener(move |this, _, _, cx| {
                if this.dock.sys.tool.more.ssh.as_ref().and_then(|r| r.as_ref().ok()).is_some_and(|i| i.root_login == v) {
                    return;
                }
                let desc = if is_en() { format!("Set root login policy to \"{label}\"") } else { format!("root 登录方式改成「{label}」") };
                this.ssh_apply("PermitRootLogin", v.to_string(), tr("修改 root 登录", "Change Root Login"), desc, cx);
            })));
        }
        c1 = c1.child(tag_if(srow(tr("root 登录", "Root Login"), tr("允许 = 密码或密钥;仅密钥 = 只能用公钥;禁止 = 不能直接登录 root", "Allow = password or key; Key Only = SSH key only; Deny = disallow direct root login"), ctl), "PermitRootLogin"));

        // 密码 / 公钥登录开关
        for (id, key, title, desc, on) in [
            ("ssh-pw", "PasswordAuthentication", tr("密码登录", "Password Login"), tr("关掉后只能用公钥登录,能挡住暴力破解。关之前要先有公钥", "Disabling enforces key-only auth and blocks brute force; ensure a key is added first"), info.password),
            ("ssh-pk", "PubkeyAuthentication", tr("公钥登录", "Public Key Login"), tr("一般不要关", "Generally keep enabled"), info.pubkey),
        ] {
            let sw = div().id(id).flex_shrink_0().cursor_pointer().child(switch(id, on)).on_click(cx.listener(move |this, _, _, cx| {
                let target = if on { "no" } else { "yes" };
                let heading = if key == "PasswordAuthentication" { tr("修改密码登录", "Toggle Password Login") } else { tr("修改公钥登录", "Toggle Public Key Login") };
                let d = if is_en() {
                    format!("{} {title}", if on { "Disable" } else { "Enable" })
                } else {
                    format!("{title}{}", if on { "关闭" } else { "开启" })
                };
                this.ssh_apply(key, target.to_string(), heading, d, cx);
            }));
            c1 = c1.child(tag_if(srow(title, desc, sw), key));
        }

        // 数值项
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in [3u32, 4, 6, 10].into_iter().enumerate() {
            ctl = ctl.child(chip(("ssh-try", i), n.to_string(), info.max_tries == Some(n)).on_click(cx.listener(move |this, _, _, cx| {
                let desc = if is_en() { format!("Allow at most {n} auth attempts per connection") } else { format!("单次连接最多尝试 {n} 次认证") };
                this.ssh_apply("MaxAuthTries", n.to_string(), tr("修改最大尝试次数", "Change Max Auth Tries"), desc, cx);
            })));
        }
        c1 = c1.child(tag_if(srow(tr("最多尝试次数", "Max Auth Tries"), tr("单次连接里认证失败几次就断开", "Disconnect after this many failed auth attempts per connection"), ctl), "MaxAuthTries"));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (n, label)) in [(0u32, tr("关闭", "Off")), (30, tr("30 秒", "30s")), (60, tr("60 秒", "60s")), (120, tr("120 秒", "120s"))].into_iter().enumerate() {
            ctl = ctl.child(chip(("ssh-alive", i), label, info.alive_interval == Some(n)).on_click(cx.listener(move |this, _, _, cx| {
                let desc = if n == 0 {
                    tr("关闭服务器端的保活探测", "Disable server-side keepalive probes").to_string()
                } else if is_en() {
                    format!("Send keepalive probe every {n}s and disconnect unreachable clients")
                } else {
                    format!("每 {n} 秒向客户端发一次保活探测,连不上会断开")
                };
                this.ssh_apply("ClientAliveInterval", n.to_string(), tr("修改保活间隔", "Change Keepalive Interval"), desc, cx);
            })));
        }
        c1 = c1.child(tag_if(srow(tr("保活探测", "Keepalive Probe"), tr("服务器隔多久探测一次空闲连接,防止被 NAT 悄悄丢掉", "Interval for probing idle connections to prevent NAT timeouts"), ctl), "ClientAliveInterval"));

        let how = if info.include {
            tr("设置写进 /etc/ssh/sshd_config.d/00-otter.conf(排在其它配置前面才会生效)", "Written to /etc/ssh/sshd_config.d/00-otter.conf (loaded before other configs)").to_string()
        } else {
            tr("这台服务器的 sshd_config 没有引入 sshd_config.d,设置写在主配置开头,行尾带 # otter", "sshd_config has no sshd_config.d include; settings are added at top of sshd_config tagged # otter").to_string()
        };
        let socket = if info.socket { tr("。这台用 ssh.socket 监听,改端口会同时更新 socket 单元", ". Uses ssh.socket; changing port also updates the socket unit") } else { "" };
        let footer_note = if is_en() {
            format!("{how}{socket}. Validates with sshd -t and backs up before applying; schedules a {}s auto-rollback cancelled once a new connection succeeds.", ssh::GUARD_SECS)
        } else {
            format!("{how}{socket}。每次修改前先校验配置(sshd -t)并备份;改完服务器排一个 {} 秒的自动回滚,本机确认能新建连接才取消", ssh::GUARD_SECS)
        };
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(c1)
            .child(small(footer_note, c::ghost()))
            .into_any_element()
    }

    // ================= SSH 公钥 =================

    fn key_row(&self, i: usize, k: &AuthKey, cx: &mut Context<Self>) -> Stateful<Div> {
        let key = k.clone();
        row(("key-r", i))
            .child(div().w(px(90.0)).flex_shrink_0().child(crate::ui::tag(k.alg.trim_matches(|c| c == '(' || c == ')').to_string()).color(c::muted())))
            .child(div().w(px(180.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).child(SharedString::from(if k.comment.is_empty() { tr("(无备注)", "(no comment)").to_string() } else { k.comment.clone() })))
            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(k.fp.clone())))
            .children(k.options.then(|| div().flex_shrink_0().child(crate::ui::tag(tr("带限制", "Restricted")).color(c::warn()))))
            .child(div().w(px(70.0)).flex_shrink_0().flex().justify_end().child(chip(("key-del", i), tr("删除", "Delete"), false).on_click(cx.listener(move |this, _, _, cx| {
                let Some(Ok(info)) = this.dock.sys.tool.more.ssh.clone() else { return };
                let login = this.login_user();
                if let Err(e) = ssh::check_delete_key(&info, &login, &key) {
                    return this.tool_notice_pub(e, cx);
                }
                let mut list = vec![
                    if is_en() { format!("Removes this line from {}'s authorized_keys", key.user) } else { format!("从 {} 的 authorized_keys 里删掉这一行", key.user) },
                    tr("删除前备份为 authorized_keys.otter-bak", "Backs up to authorized_keys.otter-bak before deleting").to_string(),
                ];
                if info.password {
                    list.push(tr("密码登录是开着的,删公钥后仍可用密码登录", "Password login is enabled; password auth will still work").into());
                }
                let name = if key.comment.is_empty() { key.fp.clone() } else { key.comment.clone() };
                let body = if is_en() {
                    format!("Delete public key \"{name}\" for {}; holders of the private key can no longer log in", key.user)
                } else {
                    format!("删除 {} 的公钥「{name}」,拿着这把私钥的人不能再登录", key.user)
                };
                this.more_ask(Tool::Keys, tr("删除公钥", "Delete Public Key"), body, tr("删除公钥", "Delete Key"), name, ssh::delete_key_script(&key.user, &key.raw), None, false, 0, None, list, cx);
            }))))
    }

    pub(crate) fn keys_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.ssh {
            None => return reading(tr("读取 SSH 公钥", "Loading SSH keys")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了 SSH 公钥", "Failed to load SSH keys"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let login = self.login_user();
        let sel = {
            let cur = &self.dock.sys.tool.more.key_user;
            if info.user(cur).is_some() { cur.clone() } else if info.user(&login).is_some() { login.clone() } else { info.users.first().map(|u| u.name.clone()).unwrap_or_default() }
        };
        let Some(user) = info.user(&sel).cloned() else { return message(IconName::TriangleAlert, tr("没有可登录的用户", "No login users found"), tr("服务器上找不到 root 或普通登录用户", "Could not find root or regular login users on the server").into()) };
        let Some(area) = self.dock.sys.tool.more.areas.get(A_KEY).cloned() else { return reading(tr("准备", "Preparing")) };
        let mut chips = div().flex().flex_row().flex_wrap().gap(px(4.0));
        for (i, u) in info.users.iter().enumerate() {
            let n = u.name.clone();
            chips = chips.child(chip(("key-user", i), format!("{}({})", u.name, u.keys.len()), u.name == sel).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.sys.tool.more.key_user = n.clone();
                cx.notify();
            })));
        }
        let mut col = div().flex().flex_col().gap(px(12.0)).child(div().flex().flex_row().items_center().gap(px(10.0)).child(small(tr("用户", "User"), c::ghost())).child(chips));
        let keys_sub = if is_en() { format!("{} key(s) · {}/.ssh/authorized_keys", user.keys.len(), user.home) } else { format!("{} 把 · {}/.ssh/authorized_keys", user.keys.len(), user.home) };
        col = col.child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("授权的公钥", "Authorized Keys"))).child(small(keys_sub, c::ghost())));
        if user.keys.is_empty() {
            let empty_t = if is_en() { format!("No authorized keys for {}", user.name) } else { format!("{} 还没有授权任何公钥", user.name) };
            col = col.child(card().items_center().py(px(24.0)).gap(px(6.0)).child(icon(IconName::KeyRound, 22.0, c::ghost())).child(div().text_size(px(t::TYPE_BODY)).child(empty_t)).child(small(tr("在下面粘贴公钥添加后,就能用对应的私钥免密登录", "Paste a public key below to enable passwordless login with its private key"), c::ghost())));
        } else {
            let header = div().child(head(tr("类型", "Type")).w(px(90.0))).child(head(tr("备注", "Comment")).w(px(180.0))).child(head(tr("指纹", "Fingerprint")).flex_1().min_w_0()).child(div().w(px(70.0)));
            let rows: Vec<Stateful<Div>> = user.keys.iter().enumerate().map(|(i, k)| self.key_row(i, k, cx)).collect();
            col = col.child(table_flow(header, rows, true));
        }
        if !info.password {
            col = col.child(small(tr("密码登录已关闭:删除当前登录用户的最后一把公钥会被拒绝", "Password login is disabled: removing the last key for the current user is blocked"), c::ghost()));
        }
        let uname = user.name.clone();
        let add_hint = if is_en() { format!("Add to {}. Supports ssh-ed25519, ssh-rsa, ecdsa (one key at a time)", user.name) } else { format!("添加到 {}。支持 ssh-ed25519、ssh-rsa、ecdsa 等,一次一把", user.name) };
        col = col.child(
            card()
                .child(section(tr("添加公钥", "Add Public Key")))
                .child(area_box(&area, 76.0))
                .child(div().flex().flex_row().items_center().justify_between().child(small(add_hint, c::ghost())).child(button("key-add", IconName::Plus, tr("添加", "Add")).on_click(cx.listener(move |this, _, window, cx| {
                    let text = this.atext(A_KEY, cx);
                    let key = match ssh::check_pubkey(&text) {
                        Ok(k) => k,
                        Err(e) => return this.tool_notice_pub(e, cx),
                    };
                    let comment = key.split_whitespace().nth(2).unwrap_or(tr("(无备注)", "(no comment)")).to_string();
                    let body = if is_en() {
                        format!("Add public key \"{comment}\" to {uname}; holders of the private key can log in without a password")
                    } else {
                        format!("给 {uname} 添加公钥「{comment}」,持有对应私钥的人可以免密登录")
                    };
                    this.more_ask(Tool::Keys, tr("添加公钥", "Add Public Key"), body, tr("添加公钥", "Add Key"), comment, ssh::add_key_script(&uname), Some(format!("{key}\n")), true, 0, None, vec![tr("目录 ~/.ssh 权限 700,authorized_keys 权限 600", "Sets ~/.ssh mode 700 and authorized_keys mode 600").into()], cx);
                    this.aclear(A_KEY, window, cx);
                })))),
        );
        col.into_any_element()
    }

    // ================= 用户与 sudo =================

    fn user_op(&mut self, name: String, op: Op, cx: &mut Context<Self>) {
        let Some(Ok(info)) = self.dock.sys.tool.more.users.clone() else { return };
        let login = self.login_user();
        if let Err(e) = users::check_op(&info, &login, &name, op) {
            return self.tool_notice_pub(e, cx);
        }
        let group = info.admin_group.clone().unwrap_or_default();
        let del_home = self.dock.sys.tool.more.del_home;
        let (title, body, verb, script, calm, list): (&'static str, String, &'static str, Result<String, String>, bool, Vec<String>) = match op {
            Op::Lock => (
                tr("锁定用户", "Lock User"),
                if is_en() { format!("Lock {name}: disables password & key login and terminates active sessions") } else { format!("锁定 {name}:密码和公钥都不能再登录,正在登录的会被踢下线") },
                tr("锁定用户", "Lock User"),
                users::lock_script(&name),
                true,
                vec![tr("之后可以解锁", "Can be unlocked later").into()],
            ),
            Op::Unlock => (
                tr("解锁用户", "Unlock User"),
                if is_en() { format!("Unlock {name} and restore login access") } else { format!("解锁 {name},恢复登录") },
                tr("解锁用户", "Unlock User"),
                users::unlock_script(&name),
                true,
                Vec::new(),
            ),
            Op::SudoOn => (
                tr("加入管理员组", "Grant Admin Access"),
                if is_en() { format!("Add {name} to group {group} to allow sudo commands") } else { format!("把 {name} 加入 {group} 组,可以用 sudo 执行管理员命令") },
                tr("加入管理员组", "Grant Admin"),
                users::sudo_script(&name, &group, true),
                false,
                vec![tr("管理员可以改动整台服务器,请只给信任的人", "Admins have full server access; grant only to trusted users").into()],
            ),
            Op::SudoOff => (
                tr("移出管理员组", "Revoke Admin Access"),
                if is_en() { format!("Remove {name} from group {group} (revokes sudo)") } else { format!("把 {name} 从 {group} 组移出,不能再用 sudo") },
                tr("移出管理员组", "Revoke Admin"),
                users::sudo_script(&name, &group, false),
                true,
                Vec::new(),
            ),
            Op::Delete => (
                tr("删除用户", "Delete User"),
                if is_en() { format!("Delete user {name} and terminate all their processes") } else { format!("删除用户 {name},结束它所有的进程") },
                tr("删除用户", "Delete User"),
                users::delete_script(&name, del_home),
                false,
                vec![if del_home {
                    tr("同时删除家目录,里面的文件无法恢复", "Also permanently deletes home directory and its files").to_string()
                } else {
                    tr("保留家目录和里面的文件", "Keeps home directory and its files").to_string()
                }],
            ),
            Op::Password => return,
        };
        self.more_ask(Tool::Users, title, body, verb, name, script, None, calm, 0, None, list, cx);
    }

    fn user_row(&self, i: usize, u: &users::UserRow, info: &UsersInfo, login: &str, cx: &mut Context<Self>) -> Stateful<Div> {
        let admin = info.is_admin(u);
        let mut tags = div().flex_1().min_w_0().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
        if admin {
            tags = tags.child(crate::ui::tag(if u.uid == 0 { "root" } else { tr("管理员", "Admin") }).color(c::accent()));
        }
        if u.name == login {
            tags = tags.child(crate::ui::tag(tr("当前连接", "Current")).color(c::online()));
        }
        if u.locked() {
            tags = tags.child(crate::ui::tag(tr("已锁定", "Locked")).color(c::danger()));
        }
        match u.pw {
            Pw::Empty => tags = tags.child(crate::ui::tag(tr("空密码", "Empty PW")).color(c::danger())),
            Pw::None => tags = tags.child(crate::ui::tag(tr("仅公钥", "Key Only")).color(c::muted())),
            _ => {}
        }
        if !u.has_shell() {
            tags = tags.child(crate::ui::tag(tr("不能登录", "No Login")).color(c::ghost()));
        }
        let name = u.name.clone();
        let (n1, n2, n3, n4) = (name.clone(), name.clone(), name.clone(), name.clone());
        let locked = u.locked();
        let is_root = u.uid == 0;
        let mut acts = div().flex_shrink_0().flex().flex_row().justify_end().gap(px(2.0)).child(chip(("us-pw", i), tr("改密码", "Password"), false).on_click(cx.listener(move |this, _, window, cx| {
            this.dock.sys.tool.more.pw_target = Some(n1.clone());
            this.mset(I_PWNEW, "", window, cx);
            cx.notify();
        })));
        if !is_root {
            acts = acts
                .child(chip(("us-lock", i), if locked { tr("解锁", "Unlock") } else { tr("锁定", "Lock") }, false).on_click(cx.listener(move |this, _, _, cx| this.user_op(n2.clone(), if locked { Op::Unlock } else { Op::Lock }, cx))))
                .child(chip(("us-sudo", i), if admin { tr("移出管理员", "Revoke Admin") } else { tr("设为管理员", "Make Admin") }, false).on_click(cx.listener(move |this, _, _, cx| this.user_op(n3.clone(), if admin { Op::SudoOff } else { Op::SudoOn }, cx))))
                .child(chip(("us-del", i), tr("删除", "Delete"), false).on_click(cx.listener(move |this, _, _, cx| this.user_op(n4.clone(), Op::Delete, cx))));
        }
        row(("us-r", i))
            .child(div().w(px(130.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(u.name.clone())))
            .child(div().w(px(60.0)).flex_shrink_0().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(u.uid.to_string()))
            .child(div().w(px(150.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).child(SharedString::from(u.home.clone())))
            .child(tags)
            .child(acts)
    }

    pub(crate) fn users_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.users {
            None => return reading(tr("读取用户列表", "Loading users")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了用户列表", "Failed to load users"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let (Some(name_in), Some(pw_in), Some(area), Some(pwnew)) = (self.mi(I_USER).cloned(), self.mi(I_UPW).cloned(), self.dock.sys.tool.more.areas.get(A_UKEY).cloned(), self.mi(I_PWNEW).cloned()) else { return reading(tr("准备", "Preparing")) };
        let login = self.login_user();
        let (new_sudo, del_home) = (self.dock.sys.tool.more.new_sudo, self.dock.sys.tool.more.del_home);
        let mut col = div().flex().flex_col().gap(px(12.0));
        let user_sub = if is_en() {
            format!("{} users · Admin group: {}", info.users.len(), info.admin_group.as_deref().unwrap_or("none"))
        } else {
            format!("{} 个 · 管理员组 {}", info.users.len(), info.admin_group.as_deref().unwrap_or("无"))
        };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("用户", "Users"))).child(small(user_sub, c::ghost())))
                .child(chip(("us-delhome", 0), if del_home { tr("删除用户时同时删家目录:开", "Delete home dir on remove: ON") } else { tr("删除用户时同时删家目录:关", "Delete home dir on remove: OFF") }, del_home).on_click(cx.listener(|this, _, _, cx| {
                    let m = &mut this.dock.sys.tool.more;
                    m.del_home = !m.del_home;
                    cx.notify();
                }))),
        );
        let header = div().child(head(tr("用户名", "Username")).w(px(130.0))).child(head("UID").w(px(60.0))).child(head(tr("家目录", "Home Dir")).w(px(150.0))).child(head(tr("状态", "Status")).flex_1().min_w_0()).child(div().w(px(300.0)));
        let rows: Vec<Stateful<Div>> = info.users.iter().enumerate().map(|(i, u)| self.user_row(i, u, &info, &login, cx)).collect();
        col = col.child(table_flow(header, rows, true));

        // 改密码
        if let Some(target) = self.dock.sys.tool.more.pw_target.clone() {
            let t2 = target.clone();
            col = col.child(
                card().child(section(tr("修改密码", "Change Password"))).child(
                    div()
                        .flex()
                        .flex_row()
                        .items_end()
                        .gap(px(12.0))
                        .child(labeled(tr("用户", "User"), "", div().h(px(32.0)).flex().items_center().child(mono_text(target.clone()))))
                        .child(div().flex_1().min_w_0().child(labeled(tr("新密码", "New Password"), "", input_box(&pwnew))))
                        .child(button("us-pw-ok", IconName::Check, tr("修改", "Update")).on_click(cx.listener(move |this, _, window, cx| {
                            let pw = this.mi(I_PWNEW).map(|e| e.read(cx).value().to_string()).unwrap_or_default();
                            match users::password_script(&t2, &pw) {
                                Ok((script, input)) => {
                                    let body = if is_en() { format!("Change login password for {t2}") } else { format!("修改 {t2} 的登录密码") };
                                    this.more_ask(Tool::Users, tr("修改密码", "Change Password"), body, tr("修改密码", "Change Password"), t2.clone(), Ok(script), Some(input), true, 0, None, vec![tr("密码经加密通道传给 chpasswd,不会出现在命令行和日志里", "Password is passed to chpasswd over stdin and never appears in command lines or logs").into()], cx);
                                    this.dock.sys.tool.more.pw_target = None;
                                    this.mset(I_PWNEW, "", window, cx);
                                }
                                Err(e) => this.tool_notice_pub(e, cx),
                            }
                        })))
                        .child(button("us-pw-cancel", IconName::X, tr("取消", "Cancel")).on_click(cx.listener(|this, _, _, cx| {
                            this.dock.sys.tool.more.pw_target = None;
                            cx.notify();
                        }))),
                ),
            );
        }

        // 新建
        let group = info.admin_group.clone();
        col = col.child(
            card()
                .child(section(tr("新建用户", "Create User")))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_end()
                        .gap(px(12.0))
                        .child(div().w(px(220.0)).child(labeled(tr("用户名", "Username"), "", input_box(&name_in))))
                        .child(div().flex_1().min_w_0().child(labeled(tr("密码", "Password"), "", input_box(&pw_in))))
                        .child(chip(("us-newsudo", 0), tr("加入管理员组", "Add to Admin Group"), new_sudo).on_click(cx.listener(|this, _, _, cx| {
                            let m = &mut this.dock.sys.tool.more;
                            m.new_sudo = !m.new_sudo;
                            cx.notify();
                        }))),
                )
                .child(labeled(tr("公钥", "Public Key"), "", area_box(&area, 60.0)))
                .child(div().flex().flex_row().items_center().justify_between().child(small(tr("密码和公钥至少填一个。家目录 /home/用户名,shell 用 bash", "Provide at least a password or public key. Home: /home/<user>, shell: bash"), c::ghost())).child(button("us-create", IconName::UserPlus, tr("创建", "Create")).on_click(cx.listener(move |this, _, window, cx| {
                    let (name, pw, key) = (this.mtext(I_USER, cx), this.mi(I_UPW).map(|e| e.read(cx).value().to_string()).unwrap_or_default(), this.atext(A_UKEY, cx));
                    let sudo = this.dock.sys.tool.more.new_sudo;
                    if sudo && group.is_none() {
                        return this.tool_notice_pub(tr("这台服务器上没有 sudo、wheel 或 admin 组", "No sudo, wheel, or admin group found on this server"), cx);
                    }
                    if info.users.iter().any(|u| u.name == name) {
                        let msg = if is_en() { format!("User {name} already exists") } else { format!("用户 {name} 已经存在") };
                        return this.tool_notice_pub(msg, cx);
                    }
                    match users::create_script(&name, sudo.then(|| group.as_deref().unwrap_or("")), &pw, &key) {
                        Ok((script, input)) => {
                            let mut list = vec![if pw.is_empty() { tr("没有设密码,只能用公钥登录", "No password set; SSH key login only").to_string() } else { tr("密码经加密通道传给 chpasswd", "Password passed securely to chpasswd via stdin").to_string() }];
                            if !key.is_empty() {
                                list.push(tr("公钥写进 ~/.ssh/authorized_keys", "Public key added to ~/.ssh/authorized_keys").into());
                            }
                            let body = if is_en() {
                                format!("Create user {name}{}", if sudo { " and add to admin group" } else { "" })
                            } else {
                                format!("新建用户 {name}{}", if sudo { ",并加入管理员组" } else { "" })
                            };
                            this.more_ask(Tool::Users, tr("新建用户", "Create User"), body, tr("新建用户", "Create User"), name.clone(), Ok(script), Some(input), true, 0, None, list, cx);
                            this.mset(I_USER, "", window, cx);
                            this.mset(I_UPW, "", window, cx);
                            this.aclear(A_UKEY, window, cx);
                        }
                        Err(e) => this.tool_notice_pub(e, cx),
                    }
                })))),
        );
        col.into_any_element()
    }

    // ================= fail2ban =================

    /// 写配置前的底稿:Otter 还没写过时,先把回环和本次连接来源放进白名单(否则会覆盖系统默认的白名单)
    fn f2b_conf(info: &F2bInfo) -> f2b::Conf {
        let mut c = info.conf.clone();
        if c.get("ignoreip").is_none() {
            c.set_ignore(&f2b::initial_conf(&info.client).ignore());
        }
        c
    }

    fn f2b_save(&mut self, conf: f2b::Conf, title: &'static str, body: String, cx: &mut Context<Self>) {
        match f2b::save_conf_script(&conf) {
            Ok((s, input)) => {
                let w = if is_en() { format!("Write {}", f2b::CONF_FILE) } else { format!("写入 {}", f2b::CONF_FILE) };
                self.more_ask(Tool::Fail2ban, title, body, tr("保存 fail2ban 配置", "Save fail2ban Config"), "otter.local".into(), Ok(s), Some(input), true, 0, None, vec![w, tr("先用 fail2ban-client -t 检查,没通过就还原;通过后重启服务", "Validates with fail2ban-client -t first (reverts on failure), then restarts service").into()], cx);
            }
            Err(e) => self.tool_notice_pub(e, cx),
        }
    }

    fn guard_save(&mut self, cfg: GuardConfig, title: &'static str, body: String, cx: &mut Context<Self>) {
        match guard::save_config_script(&cfg) {
            Ok((s, input)) => {
                let w = if is_en() {
                    format!("Write {}/config.json (hot-reloads within 10s without interruption)", guard::GUARD_DIR)
                } else {
                    format!("写入 {}/config.json（10 秒内自动热生效，不中断防护）", guard::GUARD_DIR)
                };
                self.more_ask(
                    Tool::Fail2ban,
                    title,
                    body,
                    tr("保存防护配置", "Save Guard Config"),
                    "config.json".into(),
                    Ok(s),
                    Some(input),
                    true,
                    0,
                    None,
                    vec![w],
                    cx,
                );
            }
            Err(e) => self.tool_notice_pub(e, cx),
        }
    }

    pub(crate) fn f2b_tool(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let legacy = self.dock.sys.tool.more.guard_legacy_tab;
        let g_active = matches!(&self.dock.sys.tool.more.guard, Some(Ok(g)) if g.active);
        let f_active = matches!(&self.dock.sys.tool.more.f2b, Some(Ok(f)) if f.active);

        let res_hover = self.dock.sys.tool.more.guard_res_hover;
        let right_info = if legacy {
            small(tr("发行版软件包 fail2ban（Python 实现，保留兼容）", "Distro fail2ban package (Python, legacy compatibility)"), c::ghost()).into_any_element()
        } else if let Some(Ok(g)) = &self.dock.sys.tool.more.guard
            && g.active
            && (g.cpu_pct.is_some() || g.rss_kb.is_some())
        {
            let fmt_kb = |kb: Option<u64>| match kb {
                Some(k) if k >= 1024 => format!("{:.1} MB", k as f64 / 1024.0),
                Some(k) => format!("{k} KB"),
                None => "-".into(),
            };
            let cpu_txt = g.cpu_pct.as_deref().unwrap_or("0.0").to_string();
            let peak_cpu_txt = g.peak_cpu_pct.as_deref().unwrap_or(&cpu_txt).to_string();
            let mem_txt = fmt_kb(g.rss_kb);
            let peak_mem_txt = fmt_kb(g.peak_rss_kb.or(g.rss_kb));
            let uptime_txt = if g.uptime_secs > 0 {
                guard::fmt_remaining(g.uptime_secs, 0)
            } else {
                String::new()
            };
            let tip = res_hover.then(|| {
                let row_item = |dot: gpui_kit::Rgba, label: &'static str, cur: String, peak: String| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(14.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().size(px(5.0)).rounded_full().bg(dot))
                                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(label)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .font_family(MONO)
                                .text_size(px(t::TYPE_CAPTION))
                                .child(div().text_color(c::text()).child(cur))
                                .child(div().text_color(c::ghost()).child(if is_en() { format!("Peak {peak}") } else { format!("峰值 {peak}") })),
                        )
                };
                deferred(
                    div()
                        .absolute()
                        .right_0()
                        .top(px(26.0))
                        .w(px(236.0))
                        .p(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::dialog())
                        .border_1()
                        .border_color(c::dialog_border())
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(tr("otter-guard 进程资源占用", "otter-guard Resource Usage")))
                        .child(row_item(c::cpu(), "CPU", format!("{cpu_txt}%"), format!("{peak_cpu_txt}%")))
                        .child(row_item(c::mem(), tr("内存", "RAM"), mem_txt.clone(), peak_mem_txt))
                        .children((!uptime_txt.is_empty()).then(|| {
                            div()
                                .pt(px(4.0))
                                .border_t_1()
                                .border_color(c::border())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("连续运行", "Uptime")))
                                .child(div().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::muted()).child(uptime_txt))
                        })),
                )
                .with_priority(3)
            });
            div()
                .id("guard-res-pill")
                .relative()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(t::RADIUS_MD))
                .cursor_default()
                .hover(|s| s.bg(c::hover()))
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    if this.dock.sys.tool.more.guard_res_hover != *hovered {
                        this.dock.sys.tool.more.guard_res_hover = *hovered;
                        cx.notify();
                    }
                }))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(div().size(px(5.0)).rounded_full().bg(c::cpu()))
                        .child(div().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::secondary()).child(format!("CPU {cpu_txt}%"))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(div().size(px(5.0)).rounded_full().bg(c::mem()))
                        .child(div().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::secondary()).child(if is_en() { format!("RAM {mem_txt}") } else { format!("内存 {mem_txt}") })),
                )
                .children(tip)
                .into_any_element()
        } else {
            small(tr("Rust 独立轻量守护进程 · 支持 SSH 与 OpenResty 网站防护", "Standalone lightweight Rust daemon · SSH & OpenResty protection"), c::ghost()).into_any_element()
        };
        let switcher = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .h(px(30.0))
                    .p(px(2.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::sunken())
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("guard-tab-otter")
                            .h_full()
                            .px(px(12.0))
                            .rounded(px(t::RADIUS_SM))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .when(!legacy, |d| d.bg(c::seg_active()).text_color(c::text()).font_weight(FontWeight::MEDIUM))
                            .when(legacy, |d| d.text_color(c::ghost()).hover(|s| s.text_color(c::text())))
                            .text_size(px(t::TYPE_CONTROL))
                            .children(g_active.then(|| div().size(px(6.0)).rounded_full().bg(c::online())))
                            .child(tr("Otter 防护", "Otter Guard"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.sys.tool.more.guard_legacy_tab = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("guard-tab-f2b")
                            .h_full()
                            .px(px(12.0))
                            .rounded(px(t::RADIUS_SM))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .when(legacy, |d| d.bg(c::seg_active()).text_color(c::text()).font_weight(FontWeight::MEDIUM))
                            .when(!legacy, |d| d.text_color(c::ghost()).hover(|s| s.text_color(c::text())))
                            .text_size(px(t::TYPE_CONTROL))
                            .children(f_active.then(|| div().size(px(6.0)).rounded_full().bg(c::online())))
                            .child(tr("系统 fail2ban", "System fail2ban"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.sys.tool.more.guard_legacy_tab = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(right_info);

        let both_active = g_active && f_active;
        let conflict_bar = both_active.then(|| {
            card()
                .flex_row()
                .items_center()
                .justify_between()
                .py(px(10.0))
                .bg(c::warn_soft())
                .border_color(c::warn().opacity(0.35))
                .child(small(
                    tr("检测到 Otter 防护与系统 fail2ban 同时运行，可能导致解封与白名单不同步并重复占用内存，建议仅保留一个", "Both Otter Guard and system fail2ban are running, which may desync unbans/allowlists and duplicate memory usage. Keep only one."),
                    c::warn(),
                ))
                .child(if legacy {
                    button("guard-stop-conflict", IconName::Square, tr("停用 Otter 防护", "Stop Otter Guard")).on_click(cx.listener(|this, _, _, cx| {
                        this.more_ask(Tool::Fail2ban, tr("停用 Otter 防护", "Stop Otter Guard"), tr("停止 otter-guard 并清空其防火墙表/链，仅保留系统 fail2ban", "Stops otter-guard and clears its firewall tables/chains, keeping system fail2ban").into(), tr("停用", "Stop"), "otter-guard".into(), Ok(guard::service_script(false)), None, true, 0, None, Vec::new(), cx);
                    }))
                } else {
                    button("f2b-stop-conflict", IconName::Square, tr("停用系统 fail2ban", "Stop System fail2ban")).on_click(cx.listener(|this, _, _, cx| {
                        this.more_ask(Tool::Fail2ban, tr("停用系统 fail2ban", "Stop System fail2ban"), tr("停止并禁用系统 fail2ban，仅保留 Otter 防护", "Stops and disables system fail2ban, keeping Otter Guard").into(), tr("停用", "Stop"), "fail2ban".into(), Ok(f2b::service_script(false)), None, true, 0, None, Vec::new(), cx);
                    }))
                })
        });

        let body = if legacy {
            self.f2b_legacy_panel(cx)
        } else {
            self.otter_guard_panel(cx)
        };

        div().flex().flex_col().gap(px(12.0)).child(switcher).children(conflict_bar).child(body).into_any_element()
    }

    fn otter_guard_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let st = match &self.dock.sys.tool.more.guard {
            None => return reading(tr("读取 Otter 入侵防护状态", "Loading Otter Guard status")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了入侵防护状态", "Failed to load intrusion guard status"), e.clone()),
            Some(Ok(g)) => g.clone(),
        };
        let Some(ign_in) = self.mi(I_IGN).cloned() else { return reading(tr("准备", "Preparing")) };
        let Some(ban_in) = self.mi(I_BAN_IP).cloned() else { return reading(tr("准备", "Preparing")) };
        let guard_busy = self.is_busy("otter-guard");
        let f2b_active = matches!(&self.dock.sys.tool.more.f2b, Some(Ok(f)) if f.active);
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 未部署
        if !st.installed {
            let arch = st.arch.clone();
            let init_cfg = GuardConfig::initial(&st.client);
            let has_bin = guard::guard_gz(&arch).is_some();
            let mut c1 = card()
                .items_center()
                .py(px(28.0))
                .gap(px(8.0))
                .child(icon(IconName::Shield, 24.0, c::accent()))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("尚未部署 Otter 入侵防护（otter-guard）", "Otter Guard (otter-guard) Not Deployed")))
                .child(small(tr("纯 Rust 单二进制守护进程（常驻仅 2–5 MB，systemd 限额 32 MB），同时保护 SSH 与 OpenResty 网站，nftables 原生 O(1) 封禁且兼容 Docker 端口", "Single-binary Rust daemon (2–5 MB RAM, 32 MB systemd limit) protecting SSH & OpenResty sites with O(1) nftables bans and Docker port support"), c::ghost()));
            if !has_bin {
                let msg = if is_en() { format!("This build does not embed an otter-guard binary for {arch}") } else { format!("当前版本未内嵌 {arch} 架构的 otter-guard 二进制") };
                c1 = c1.child(small(msg, c::warn()));
            } else if guard_busy {
                let msg = if is_en() { format!("Deploying and starting otter-guard v{}…", guard::GUARD_VERSION) } else { format!("正在下发并启动 otter-guard v{}…", guard::GUARD_VERSION) };
                c1 = c1.child(
                    div()
                        .mt(px(4.0))
                        .h(px(32.0))
                        .px(px(14.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::accent_soft())
                        .border_1()
                        .border_color(c::accent().opacity(0.35))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(crate::ui::dot_spinner(("guard-inst-spin", 0), c::accent()))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::accent()).child(msg)),
                );
            } else {
                let wl_preview = init_cfg.whitelist.join(" ");
                let client_s = if st.client.is_empty() { tr("自动检测", "auto-detect") } else { &st.client };
                let wl_hint = if is_en() {
                    format!("Auto-allowlists loopback, LAN, and your current IP ({client_s})")
                } else {
                    format!("部署后将自动把本机回环、内网与本次连接来源（{client_s}）加入白名单")
                };
                c1 = c1
                    .child(small(wl_hint, c::ghost()))
                    .child(button("guard-install", IconName::Download, tr("一键部署并启用", "Deploy & Enable")).on_click(cx.listener(move |this, _, _, cx| {
                        match guard::install_script(&arch, &init_cfg) {
                            Ok((mut s, input)) => {
                                let mut notes = vec![
                                    if is_en() { format!("Allowlist: {wl_preview}") } else { format!("白名单：{wl_preview}") },
                                    tr("默认开启 SSH 防爆破；网站防护默认不选中站点，可在「网站防护」中按需勾选", "SSH protection enabled by default; select websites individually under Web Protection").into(),
                                    tr("防火墙规则写入独立表/链，停用时一键清空，不污染原有规则", "Rules live in a dedicated table/chain and clean up cleanly when stopped").into(),
                                ];
                                if f2b_active {
                                    s.push_str("\nsystemctl disable --now fail2ban 2>/dev/null || true\n");
                                    notes.insert(0, tr("检测到系统 fail2ban 正在运行，启用 Otter 防护将自动停用它以避免冲突", "System fail2ban is running and will be stopped automatically to avoid conflicts").into());
                                }
                                let body = if is_en() {
                                    format!("Deploy otter-guard v{} ({arch}) managed by systemd", guard::GUARD_VERSION)
                                } else {
                                    format!("下发 otter-guard v{}（{arch}）并启用 systemd 托管", guard::GUARD_VERSION)
                                };
                                this.more_ask(
                                    Tool::Fail2ban,
                                    tr("部署 Otter 入侵防护", "Deploy Otter Guard"),
                                    body,
                                    tr("部署并启用", "Deploy & Enable"),
                                    "otter-guard".into(),
                                    Ok(s),
                                    Some(input),
                                    true,
                                    120,
                                    None,
                                    notes,
                                    cx,
                                );
                            }
                            Err(e) => this.tool_notice_pub(e, cx),
                        }
                    })));
            }
            return col.child(c1).into_any_element();
        }

        // 已安装但未运行
        if !st.active {
            let act_el = if guard_busy {
                div()
                    .h(px(32.0))
                    .px(px(14.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::accent_soft())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(crate::ui::dot_spinner(("guard-start-spin", 0), c::accent()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::accent()).child(tr("正在启动 otter-guard…", "Starting otter-guard…")))
                    .into_any_element()
            } else {
                button("guard-start", IconName::Play, tr("启动并设为开机自启", "Start & Enable on Boot"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut s = guard::service_script(true);
                        let mut notes = Vec::new();
                        if f2b_active {
                            s = format!("systemctl disable --now fail2ban 2>/dev/null || true\n{s}");
                            notes.push(tr("检测到系统 fail2ban 正在运行，启动 Otter 防护将自动停用它以避免冲突", "System fail2ban is running and will be stopped automatically to avoid conflicts").into());
                        }
                        this.more_ask(Tool::Fail2ban, tr("启动 Otter 入侵防护", "Start Otter Guard"), tr("启动 otter-guard 并设为开机自启", "Start otter-guard and enable on boot").into(), tr("启动", "Start"), "otter-guard".into(), Ok(s), None, true, 0, None, notes, cx);
                    }))
                    .into_any_element()
            };
            let stopped_t = if is_en() { format!("otter-guard v{} is installed but stopped", st.version) } else { format!("otter-guard v{} 已部署，但未运行", st.version) };
            return col
                .child(
                    card()
                        .items_center()
                        .py(px(28.0))
                        .gap(px(8.0))
                        .child(icon(IconName::Shield, 24.0, c::warn()))
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(stopped_t))
                        .child(act_el),
                )
                .into_any_element();
        }

        // 版本升级提示
        if st.needs_upgrade() && guard::guard_gz(&st.arch).is_some() {
            let arch = st.arch.clone();
            let cfg = st.config.clone();
            let upg_el = if guard_busy {
                let msg = if is_en() { format!("Upgrading to v{}…", guard::GUARD_VERSION) } else { format!("正在升级至 v{}…", guard::GUARD_VERSION) };
                div()
                    .h(px(30.0))
                    .px(px(12.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::accent_soft())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(crate::ui::dot_spinner(("guard-upg-spin", 0), c::accent()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::accent()).child(msg))
                    .into_any_element()
            } else {
                button("guard-upgrade", IconName::Download, tr("立即升级", "Upgrade Now"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match guard::install_script(&arch, &cfg) {
                            Ok((s, input)) => {
                                let body = if is_en() { format!("Upgrade to v{}", guard::GUARD_VERSION) } else { format!("升级至 v{}", guard::GUARD_VERSION) };
                                this.more_ask(Tool::Fail2ban, tr("升级 otter-guard", "Upgrade otter-guard"), body, tr("升级", "Upgrade"), "otter-guard".into(), Ok(s), Some(input), true, 120, None, vec![tr("保留 /opt/otter/guard/config.json 与封禁状态", "Preserves /opt/otter/guard/config.json and active bans").into()], cx);
                            }
                            Err(e) => this.tool_notice_pub(e, cx),
                        }
                    }))
                    .into_any_element()
            };
            let upg_msg = if is_en() {
                format!("New otter-guard v{} available (current v{}); upgrade preserves config and bans", guard::GUARD_VERSION, st.version)
            } else {
                format!("发现新版本 otter-guard v{}（当前 v{}），升级将保留现有配置与封禁记录", guard::GUARD_VERSION, st.version)
            };
            col = col.child(
                card()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py(px(10.0))
                    .child(small(upg_msg, c::accent()))
                    .child(upg_el),
            );
        }

        let Some(probe_in) = self.mi(I_PROBE_PATH).cloned() else { return reading(tr("准备", "Preparing")) };
        let Some(wdir_in) = self.mi(I_WEB_LOG_DIR).cloned() else { return reading(tr("准备", "Preparing")) };

        // 顶部紧凑状态概览条
        let mut enabled_rules = Vec::new();
        if st.config.ssh.enabled { enabled_rules.push("SSH"); }
        if st.config.web_probe.enabled { enabled_rules.push(tr("探测", "Probe")); }
        if st.config.web_scan.enabled { enabled_rules.push(tr("扫描", "Scan")); }
        if st.config.web_cc.enabled { enabled_rules.push(tr("防刷", "Rate-Limit")); }

        let metric = |label: &'static str, val: String, val_color: gpui_kit::Rgba, sub: String| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(label))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap(px(6.0))
                        .child(div().text_size(px(t::TYPE_TITLE)).font_weight(FontWeight::SEMIBOLD).text_color(val_color).child(SharedString::from(val)))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).overflow_hidden().whitespace_nowrap().text_ellipsis().child(SharedString::from(sub))),
                )
        };
        let vdiv = || div().w(px(1.0)).h(px(28.0)).bg(c::border()).flex_shrink_0();
        let backend_txt = if st.backend.is_empty() { tr("未知", "Unknown").into() } else { st.backend.clone() };
        col = col.child(
            card()
                .flex_row()
                .items_center()
                .gap(px(16.0))
                .py(px(12.0))
                .px(px(16.0))
                .child(metric(
                    tr("当前被封 IP", "Banned IPs"),
                    st.active_bans.len().to_string(),
                    if st.active_bans.is_empty() { c::text() } else { c::warn() },
                    if st.failing_now > 0 {
                        if is_en() { format!("Total {} · {} watching", st.total_bans, st.failing_now) } else { format!("累计 {} · {} 个观察中", st.total_bans, st.failing_now) }
                    } else if is_en() {
                        format!("Total {} blocked", st.total_bans)
                    } else {
                        format!("累计拦截 {} 次", st.total_bans)
                    },
                ))
                .child(vdiv())
                .child(metric(
                    tr("实时巡检", "Live Inspection"),
                    if is_en() { format!("{} lines", st.ssh_lines + st.web_lines) } else { format!("{} 行", st.ssh_lines + st.web_lines) },
                    c::text(),
                    if is_en() {
                        format!("SSH {} (hits {}) · Web {} (hits {})", st.ssh_lines, st.ssh_hits, st.web_lines, st.web_hits)
                    } else {
                        format!("SSH {} (异常 {}) · 网站 {} (异常 {})", st.ssh_lines, st.ssh_hits, st.web_lines, st.web_hits)
                    },
                ))
                .child(vdiv())
                .child(metric(
                    tr("防火墙引擎", "Firewall Engine"),
                    backend_txt,
                    c::online(),
                    format!("v{} · {}", st.version, st.arch),
                ))
                .child(vdiv())
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(button("guard-stop", IconName::Square, tr("停止防护", "Stop Guard")).on_click(cx.listener(|this, _, _, cx| {
                            this.more_ask(
                                Tool::Fail2ban,
                                tr("停止 Otter 入侵防护", "Stop Otter Guard"),
                                tr("停止 otter-guard 并清空其防火墙表/链，所有当前封禁会被解除", "Stops otter-guard and clears its firewall tables/chains; all active bans will be lifted").into(),
                                tr("停止防护", "Stop Guard"),
                                "otter-guard".into(),
                                Ok(guard::service_script(false)),
                                None,
                                false,
                                0,
                                None,
                                vec![tr("停止期间不会自动拦截 SSH 爆破与网站扫描", "SSH brute force and web scanners will not be blocked while stopped").into()],
                                cx,
                            );
                        }))),
                ),
        );

        // 4 个子页签栏
        let active_tab = self.dock.sys.tool.more.guard_tab;
        let tabs: [(u8, &'static str, Option<String>); 4] = [
            (0, tr("封禁与记录", "Bans & Events"), (!st.active_bans.is_empty()).then(|| st.active_bans.len().to_string())),
            (1, tr("SSH 防护", "SSH Protection"), Some(if st.config.ssh.enabled { tr("开", "ON").into() } else { tr("关", "OFF").into() })),
            (2, tr("网站防护", "Web Protection"), Some(if is_en() { format!("{} sites", st.config.web_sites.len()) } else { format!("{} 站", st.config.web_sites.len()) })),
            (3, tr("白名单", "Allowlist"), Some(st.config.whitelist.len().to_string())),
        ];
        let mut tab_bar = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .border_b_1()
            .border_color(c::border());
        for (idx, label, badge) in tabs {
            let on = active_tab == idx;
            tab_bar = tab_bar.child(
                div()
                    .id(("guard-subtab", idx as usize))
                    .h(px(34.0))
                    .px(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .border_b_2()
                    .border_color(if on { c::accent() } else { gpui_kit::rgba(0x00000000) })
                    .text_size(px(t::TYPE_CONTROL))
                    .text_color(if on { c::text() } else { c::ghost() })
                    .when(on, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .hover(|s| s.text_color(c::text()))
                    .child(label)
                    .children(badge.map(|b| {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(t::RADIUS_XS))
                            .bg(if on { c::accent_soft() } else { c::idle_soft() })
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(if on { c::accent() } else { c::ghost() })
                            .child(b)
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.sys.tool.more.guard_tab = idx;
                        cx.notify();
                    })),
            );
        }
        col = col.child(tab_bar);

        // 按当前子页签渲染主体
        let tab_body = match active_tab {
            1 => self.guard_tab_ssh(&st, cx),
            2 => self.guard_tab_web(&st, &probe_in, &wdir_in, cx),
            3 => self.guard_tab_whitelist(&st, &ign_in, cx),
            _ => self.guard_tab_bans(&st, &ban_in, cx),
        };
        col = col.child(tab_body);
        col.into_any_element()
    }

    /// 子页签 0：封禁与记录
    fn guard_tab_bans(&mut self, st: &GuardStatus, ban_in: &Entity<InputState>, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap(px(14.0));
        let dur_idx = self.dock.sys.tool.more.guard_manual_dur_idx.unwrap_or(1).min(guard::MANUAL_BANTIMES.len() - 1);
        let (manual_secs, manual_label) = guard::MANUAL_BANTIMES[dur_idx];

        // 手动封禁操作条
        let mut dur_chips = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (_, lbl)) in guard::MANUAL_BANTIMES.into_iter().enumerate() {
            dur_chips = dur_chips.child(chip(("guard-mdur", i), lbl, i == dur_idx).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.sys.tool.more.guard_manual_dur_idx = Some(i);
                cx.notify();
            })));
        }
        col = col.child(
            card()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .py(px(10.0))
                .px(px(14.0))
                .child(div().flex_1().min_w_0().child(input_box(ban_in)))
                .child(dur_chips)
                .child(button("guard-ban-add", IconName::Ban, tr("手动封禁", "Ban IP")).on_click(cx.listener(move |this, _, window, cx| {
                    let ip = this.mtext(I_BAN_IP, cx);
                    match guard::ban_script(&ip, manual_secs, tr("手动封禁", "Manual ban")) {
                        Ok(s) => {
                            let body = if is_en() { format!("Immediately ban {ip} (duration: {manual_label})") } else { format!("立即封禁 {ip}（时长：{manual_label}）") };
                            this.more_ask(
                                Tool::Fail2ban,
                                tr("手动封禁 IP", "Ban IP Manually"),
                                body,
                                tr("封禁", "Ban"),
                                ip,
                                Ok(s),
                                None,
                                false,
                                0,
                                None,
                                Vec::new(),
                                cx,
                            );
                            this.mset(I_BAN_IP, "", window, cx);
                        }
                        Err(e) => this.tool_notice_pub(e, cx),
                    }
                }))),
        );

        // 当前被封 IP
        let ban_count = st.active_bans.len();
        let ban_cnt_s = if is_en() { format!("{ban_count}") } else { format!("{ban_count} 个") };
        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("当前被封的 IP", "Currently Banned IPs"))).child(small(ban_cnt_s, c::ghost())))
                .children((ban_count > 0).then(|| {
                    chip(("guard-unban-all", 0), tr("一键清理", "Unban All"), false).on_click(cx.listener(move |this, _, _, cx| {
                        let body = if is_en() {
                            format!("Immediately unban all {ban_count} currently banned IP(s) and clear the firewall blocklist")
                        } else {
                            format!("立即解封全部 {ban_count} 个当前被封的 IP 并清空防火墙黑名单集合")
                        };
                        let name = if is_en() { format!("{ban_count} IP(s)") } else { format!("{ban_count} 个 IP") };
                        this.more_ask(
                            Tool::Fail2ban,
                            tr("一键清理封禁列表", "Unban All IPs"),
                            body,
                            tr("一键清理", "Unban All"),
                            name,
                            Ok(guard::unban_all_script()),
                            None,
                            true,
                            0,
                            None,
                            vec![tr("仅清空当前封禁 IP，不影响防护规则、白名单与 SSH 敲门配置", "Only clears active bans; rules, allowlist, and SSH knocking are unaffected").into()],
                            cx,
                        );
                    }))
                })),
        );
        if st.active_bans.is_empty() {
            col = col.child(card().py(px(18.0)).items_center().child(small(tr("当前没有被封禁的 IP，所有防护规则正在后台实时巡检中", "No IPs currently banned; all protection rules are actively monitoring"), c::ghost())));
        } else {
            let now = st.now;
            let rows: Vec<Stateful<Div>> = st
                .active_bans
                .iter()
                .enumerate()
                .map(|(idx, b)| {
                    let ip2 = b.ip.clone();
                    let rem = guard::fmt_remaining(b.expires_at, now);
                    let badge = if b.offenses > 1 {
                        if is_en() { format!("{} · #{}", guard::rule_label(&b.rule), b.offenses) } else { format!("{} · 第{}次", guard::rule_label(&b.rule), b.offenses) }
                    } else {
                        guard::rule_label(&b.rule).to_string()
                    };
                    row(("guard-ip", idx))
                        .child(div().w(px(148.0)).flex_shrink_0().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(b.ip.clone())))
                        .child(div().w(px(136.0)).flex_shrink_0().child(small(badge, c::accent())))
                        .child(div().flex_1().min_w_0().overflow_hidden().child(small(if b.sample.is_empty() { b.reason.clone() } else { b.sample.clone() }, c::ghost())))
                        .child(div().w(px(84.0)).flex_shrink_0().child(small(rem, c::ghost())))
                        .child(chip(("guard-unban", idx), tr("解封", "Unban"), false).on_click(cx.listener(move |this, _, _, cx| {
                            let body = if is_en() { format!("Immediately unban {ip2} and remove from firewall") } else { format!("立即解封 {ip2} 并从防火墙移除") };
                            this.more_ask(Tool::Fail2ban, tr("解封 IP", "Unban IP"), body, tr("解封", "Unban"), ip2.clone(), guard::unban_script(&ip2), None, true, 0, None, Vec::new(), cx);
                        })))
                })
                .collect();
            col = col.child(table_flow(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().w(px(148.0)).child(head("IP")))
                    .child(div().w(px(136.0)).child(head(tr("规则", "Rule"))))
                    .child(div().flex_1().child(head(tr("触发证据", "Evidence"))))
                    .child(div().w(px(84.0)).child(head(tr("剩余", "Remaining")))),
                rows,
                true,
            ));
        }

        // 最近拦截记录
        let ev_cnt_s = if is_en() { format!("{} events", st.recent_events.len()) } else { format!("{} 条", st.recent_events.len()) };
        col = col.child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("最近拦截记录", "Recent Events"))).child(small(ev_cnt_s, c::ghost())));
        if st.recent_events.is_empty() {
            col = col.child(card().py(px(16.0)).items_center().child(small(tr("暂无历史拦截事件", "No historical events yet"), c::ghost())));
        } else {
            let ev_rows: Vec<Stateful<Div>> = st
                .recent_events
                .iter()
                .rev()
                .take(20)
                .enumerate()
                .map(|(i, ev)| {
                    let act = match ev.action.as_str() {
                        "unban" => (tr("解封", "Unban"), c::online()),
                        "unban_all" => (tr("全部解封", "Unban All"), c::online()),
                        "knock_allow" => (tr("敲门放行", "Knock OK"), c::online()),
                        "manual_ban" => (tr("手动封禁", "Manual Ban"), c::warn()),
                        _ => (tr("自动封禁", "Auto Ban"), c::danger()),
                    };
                    row(("guard-ev", i))
                        .child(div().w(px(74.0)).flex_shrink_0().child(small(act.0, act.1)))
                        .child(div().w(px(144.0)).flex_shrink_0().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(ev.ip.clone())))
                        .child(div().w(px(116.0)).flex_shrink_0().child(small(guard::rule_label(&ev.rule), c::ghost())))
                        .child(div().flex_1().min_w_0().overflow_hidden().child(small(if ev.sample.is_empty() { ev.reason.clone() } else { ev.sample.clone() }, c::ghost())))
                        .child(div().w(px(72.0)).flex_shrink_0().child(small(if ev.action == "unban" { "-".into() } else { guard::fmt_secs(ev.duration_secs) }, c::ghost())))
                })
                .collect();
            col = col.child(table_flow(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().w(px(74.0)).child(head(tr("动作", "Action"))))
                    .child(div().w(px(144.0)).child(head("IP")))
                    .child(div().w(px(116.0)).child(head(tr("规则", "Rule"))))
                    .child(div().flex_1().child(head(tr("触发日志 / 原因", "Log / Reason"))))
                    .child(div().w(px(72.0)).child(head(tr("时长", "Duration")))),
                ev_rows,
                true,
            ));
        }
        col.into_any_element()
    }

    /// 子页签 1：SSH 防护
    fn guard_tab_ssh(&mut self, st: &GuardStatus, cx: &mut Context<Self>) -> AnyElement {
        let mut c1 = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("SSH 防爆破策略", "SSH Brute-Force Policy"))));
        let ssh_on = st.config.ssh.enabled;
        let cfg_s = st.config.clone();
        c1 = c1.child(srow(
            tr("启用 SSH 防爆破", "Enable SSH Brute-Force Protection"),
            tr("实时监听 journald（降级兼容 /var/log/auth.log 与 /var/log/secure），拦截密码爆破与非法用户扫描", "Monitors journald (or /var/log/auth.log, /var/log/secure) in real time to block brute-force and invalid-user scans"),
            div().id("guard-ssh-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-ssh-sw", ssh_on)).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg_s.clone();
                c.ssh.enabled = !ssh_on;
                this.guard_save(c, tr("SSH 防爆破", "SSH Protection"), if ssh_on { tr("关闭 SSH 防爆破规则", "Disable SSH brute-force rule").into() } else { tr("开启 SSH 防爆破规则", "Enable SSH brute-force rule").into() }, cx);
            })),
        ));

        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::BANTIMES.into_iter().enumerate() {
            let on = st.config.ssh.bantime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-bt", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.ssh.bantime = secs;
                let body = if is_en() { format!("Set SSH ban duration to {}", guard::fmt_secs(secs)) } else { format!("SSH 触发封禁时长设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("修改 SSH 封禁时长", "Update SSH Ban Duration"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("封禁时长", "Ban Duration"), tr("首次触发 SSH 封禁后的拦截时长", "Block duration on first SSH offense"), ctl));

        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::FINDTIMES.into_iter().enumerate() {
            let on = st.config.ssh.findtime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-ft", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.ssh.findtime = secs;
                let body = if is_en() { format!("Set SSH failure window to {}", guard::fmt_secs(secs)) } else { format!("SSH 失败统计窗口设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("修改统计窗口", "Update Time Window"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("统计窗口", "Time Window"), tr("在此时间窗口内累计登录失败次数", "Time window for counting failed login attempts"), ctl));

        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in guard::MAXRETRIES.into_iter().enumerate() {
            let on = st.config.ssh.maxretry == n;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-mr", i), if is_en() { format!("{n}x") } else { format!("{n} 次") }, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.ssh.maxretry = n;
                let body = if is_en() { format!("Ban after {n} failed attempts within the window") } else { format!("统计窗口内失败 {n} 次即封禁") };
                this.guard_save(c, tr("修改触发阈值", "Update Max Retries"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("失败阈值", "Max Retries"), tr("统计窗口内失败达到此次数立即封禁", "Ban immediately after this many failures in the window"), ctl));

        let esc_on = st.config.escalate;
        let cfg_e = st.config.clone();
        c1 = c1.child(srow(
            tr("累犯封禁翻倍（全局）", "Escalate Repeat Offenders (Global)"),
            tr("24 小时内重复触发任意规则的 IP 自动按 2× 延长封禁时长（最高 30 天）", "Doubles ban duration (2×, up to 30d) for IPs triggering any rule repeatedly within 24h"),
            div().id("guard-esc-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-esc-sw", esc_on)).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg_e.clone();
                c.escalate = !esc_on;
                this.guard_save(c, tr("累犯封禁翻倍", "Repeat Offender Escalation"), if esc_on { tr("关闭累犯时长翻倍", "Disable ban duration escalation").into() } else { tr("开启累犯时长翻倍", "Enable ban duration escalation").into() }, cx);
            })),
        ));

        // SSH 前置敲门（Port Knocking，可选）
        let node_conn = crate::terminal::ssh::Conn::parse(&self.node().user_host);
        let node_ssh_port = node_conn.port;
        let node_host = node_conn.host.clone();
        let local_knock_ports = self
            .store
            .as_ref()
            .map(|s| s.load_knock_ports(self.node().id))
            .unwrap_or_default();
        let knock_on = st.config.knock.enabled;
        let knock_ports = st.config.knock.ports.clone();
        let cfg_k = st.config.clone();

        let mut c2 = card().gap(px(0.0)).child(
            div()
                .pb(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(section(tr("SSH 前置敲门（Port Knocking，可选）", "SSH Port Knocking (Optional)")))
                .children((knock_on && !local_knock_ports.is_empty()).then(|| {
                    small(tr("已自动同步至当前 Otter 节点配置", "Synced to this Otter node"), c::online())
                })),
        );

        let kport = if st.config.knock.ssh_port > 0 { st.config.knock.ssh_port } else { node_ssh_port };
        let knock_desc = if is_en() {
            format!("Hides SSH port {kport} externally (drops unknocked packets); Otter knocks automatically before connecting; active sessions stay open")
        } else {
            format!("对外隐藏 SSH {kport} 端口（未敲门连接直接丢弃），Otter 连接前自动静默敲门；已建立会话不断开")
        };
        c2 = c2.child(srow(
            tr("启用 SSH 前置敲门", "Enable SSH Port Knocking"),
            knock_desc,
            div().id("guard-knock-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-knock-sw", knock_on)).on_click(cx.listener(move |this, _, _, cx| {
                if !knock_on {
                    // 首次开启且尚无端口序列时，自动在远端安全挑选 3 个高位空闲端口
                    if cfg_k.knock.ports.len() < 2 {
                        match guard::rotate_knock_ports_script(&cfg_k, true, node_ssh_port) {
                            Ok((s, input)) => {
                                let body = if is_en() {
                                    format!("Automatically pick 3 unused high UDP ports (20000–60000) and enable port knocking for SSH {node_ssh_port}")
                                } else {
                                    format!("在服务器上自动挑选 3 个高位空闲 UDP 端口（20000–60000，避开常见与占用端口）并启用 SSH {} 前置敲门", node_ssh_port)
                                };
                                this.more_ask(
                                    Tool::Fail2ban,
                                    tr("开启 SSH 前置敲门", "Enable SSH Port Knocking"),
                                    body,
                                    tr("开启并同步端口", "Enable & Sync"),
                                    "config.json".into(),
                                    Ok(s),
                                    Some(input),
                                    true,
                                    0,
                                    None,
                                    vec![
                                        tr("生效后会自动同步敲门端口顺序到当前 Otter 节点，后续连接自动敲门", "Automatically syncs the knock sequence to this Otter node for future connections").into(),
                                        tr("若服务器有云安全组/外部防火墙，请放行新生成的 3 个 UDP 端口", "If using a cloud security group or external firewall, allow the 3 new UDP ports").into(),
                                        tr("已建立的 SSH 会话与白名单 IP 不受影响，不会断开当前连接", "Active SSH sessions and allowlisted IPs are unaffected").into(),
                                    ],
                                    cx,
                                );
                            }
                            Err(e) => this.tool_notice_pub(e, cx),
                        }
                    } else {
                        let mut c = cfg_k.clone();
                        c.knock.enabled = true;
                        c.knock.ssh_port = node_ssh_port;
                        let body = if is_en() { format!("Enable port knocking for SSH {node_ssh_port} and sync to this Otter node") } else { format!("启用 SSH {} 前置敲门并同步到当前 Otter 节点", node_ssh_port) };
                        this.guard_save(c, tr("开启 SSH 前置敲门", "Enable SSH Port Knocking"), body, cx);
                    }
                } else {
                    let mut c = cfg_k.clone();
                    c.knock.enabled = false;
                    this.guard_save(c, tr("关闭 SSH 前置敲门", "Disable SSH Port Knocking"), tr("关闭 SSH 前置敲门，恢复 SSH 端口常规访问（同步清除本地节点敲门配置）", "Disables port knocking and restores normal SSH access (clears local knock config)").into(), cx);
                }
            })),
        ));

        // 敲门端口序列展示 + 一键更换
        let cfg_rot = st.config.clone();
        let ports_display = if knock_ports.is_empty() {
            tr("未分配（开启后自动挑选高位空闲 UDP 端口）", "Unassigned (auto-picked on enable)").to_string()
        } else {
            format!(
                "UDP  {}",
                knock_ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("  →  ")
            )
        };
        let mut port_ctl = div().flex().flex_row().items_center().gap(px(8.0));
        if !knock_ports.is_empty() {
            port_ctl = port_ctl.child(
                div()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::sunken())
                    .border_1()
                    .border_color(c::border())
                    .font_family(MONO)
                    .text_size(px(t::TYPE_CONTROL))
                    .text_color(if knock_on { c::online() } else { c::secondary() })
                    .child(ports_display),
            );
        }
        port_ctl = port_ctl.child(button("guard-knock-rotate", IconName::RefreshCw, tr("一键更换端口", "Rotate Ports")).on_click(cx.listener(move |this, _, _, cx| {
            let enable_after = cfg_rot.knock.enabled || true;
            match guard::rotate_knock_ports_script(&cfg_rot, enable_after, node_ssh_port) {
                Ok((s, input)) => this.more_ask(
                    Tool::Fail2ban,
                    tr("一键更换敲门端口", "Rotate Knock Ports"),
                    tr("自动避开常见端口与服务器使用中端口，随机生成 3 个全新高位 UDP 端口（20000–60000）", "Randomly picks 3 new unused high UDP ports (20000–60000)").into(),
                    tr("更换并同步", "Rotate & Sync"),
                    "config.json".into(),
                    Ok(s),
                    Some(input),
                    true,
                    0,
                    None,
                    vec![
                        tr("更换成功后自动热生效，并同步更新 Otter 当前节点的敲门端口顺序", "Hot-reloads and syncs the new knock sequence to this Otter node").into(),
                        tr("如有云安全组，请同步放行新生成的 3 个 UDP 端口", "Allow the 3 new UDP ports in your cloud security group if applicable").into(),
                    ],
                    cx,
                ),
                Err(e) => this.tool_notice_pub(e, cx),
            }
        })));
        c2 = c2.child(srow(
            tr("敲门端口顺序", "Knock Port Sequence"),
            tr("高位 UDP 端口（20000–60000，自动避开常见服务与占用端口），更换后自动同步到 Otter 节点", "High UDP ports (20000–60000, avoiding common/in-use ports); synced to Otter node on rotate"),
            port_ctl,
        ));

        // 敲门后放行时长
        let mut open_ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::KNOCK_OPENTIMES.into_iter().enumerate() {
            let on = st.config.knock.open_secs == secs;
            let cfg2 = st.config.clone();
            open_ctl = open_ctl.child(chip(("guard-kopen", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.knock.open_secs = secs;
                let body = if is_en() { format!("Allow SSH for {} after a valid knock", guard::fmt_secs(secs)) } else { format!("敲门成功后对来源 IP 放行 SSH {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("修改敲门放行时长", "Update Knock Open Window"), body, cx);
            })));
        }
        c2 = c2.child(srow(tr("敲门放行时长", "Knock Open Window"), tr("敲门成功后允许发起新 SSH 连接的窗口（已建立会话不断开）", "Window after knocking to open a new SSH connection (active sessions stay open)"), open_ctl));

        // 应急手动敲门命令（一键复制）
        if !knock_ports.is_empty() {
            let port_list = knock_ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ");
            let emergency_cmd = format!("for p in {port_list}; do echo ok | nc -u -w1 {node_host} $p; sleep 0.1; done");
            let cmd_copy = emergency_cmd.clone();
            c2 = c2.child(
                div()
                    .pt(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(small(tr("应急手动敲门命令（不在 Otter 电脑旁时可用）", "Emergency Manual Knock Command (when away from Otter)"), c::ghost()))
                            .child(chip(("guard-knock-copy", 0), tr("复制命令", "Copy Command"), false).on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(cmd_copy.clone()));
                                this.tool_notice_pub(tr("已复制应急敲门命令", "Copied emergency knock command"), cx);
                            }))),
                    )
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::sunken())
                            .border_1()
                            .border_color(c::border())
                            .font_family(MONO)
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::secondary())
                            .child(emergency_cmd),
                    )
                    .child(small(tr("提示：白名单中的 IP 跳过敲门；若服务器启用了云厂商安全组，请确认已放行上述 3 个 UDP 端口", "Tip: Allowlisted IPs skip knocking; ensure the 3 UDP ports above are allowed in your cloud security group"), c::warn())),
            );
        }

        div().flex().flex_col().gap(px(12.0)).child(c1).child(c2).into_any_element()
    }

    /// 子页签 2：网站防护（OpenResty / Nginx）
    fn guard_tab_web(
        &mut self,
        st: &GuardStatus,
        probe_in: &Entity<InputState>,
        wdir_in: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 0. 启用防护的网站选择（默认不选中，按站点精细开启）
        let mut all_sites: Vec<String> = st.available_web_sites.clone();
        for s in &st.config.web_sites {
            if !all_sites.contains(s) {
                all_sites.push(s.clone());
            }
        }
        all_sites.sort();
        all_sites.dedup();
        let selected_cnt = st.config.web_sites.len();
        let all_for_sel = all_sites.clone();
        let cfg_all = st.config.clone();
        let cfg_clr = st.config.clone();
        let mut site_chips = div().flex().flex_row().flex_wrap().gap(px(8.0));
        if all_sites.is_empty() {
            site_chips = site_chips.child(small(tr("当前未在日志目录中发现网站（部署网站或产生访问日志后会自动列出）", "No sites found in log directories yet (listed automatically once access logs appear)"), c::ghost()));
        } else {
            for (i, site) in all_sites.iter().enumerate() {
                let on = st.config.web_sites.contains(site);
                let s_name = site.clone();
                let cfg2 = st.config.clone();
                site_chips = site_chips.child(
                    div()
                        .id(("guard-wsite", i))
                        .h(px(30.0))
                        .px(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .border_1()
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .when(on, |d| d.bg(c::accent_soft()).border_color(c::accent().opacity(0.45)).text_color(c::text()))
                        .when(!on, |d| d.bg(c::sunken()).border_color(c::border()).text_color(c::muted()).hover(|s| s.border_color(c::border_strong()).text_color(c::text())))
                        .child(if on {
                            icon(IconName::Check, 13.0, c::accent()).into_any_element()
                        } else {
                            div().size(px(12.0)).rounded(px(3.0)).border_1().border_color(c::ghost()).into_any_element()
                        })
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(site.clone())))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut c = cfg2.clone();
                            if on {
                                c.web_sites.retain(|x| x != &s_name);
                            } else if !c.web_sites.contains(&s_name) {
                                c.web_sites.push(s_name.clone());
                            }
                            let body = if on {
                                if is_en() { format!("Disable web protection for {s_name}") } else { format!("关闭站点 {s_name} 的网站防护") }
                            } else if is_en() {
                                format!("Enable web protection for {s_name}")
                            } else {
                                format!("开启站点 {s_name} 的网站防护")
                            };
                            this.guard_save(c, tr("更新防护网站", "Update Protected Sites"), body, cx);
                        })),
                );
            }
        }
        let site_header_actions = (!all_sites.is_empty()).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(chip(("guard-ws-all", 0), tr("全选", "Select All"), false).on_click(cx.listener(move |this, _, _, cx| {
                    let n = all_for_sel.len();
                    let mut c = cfg_all.clone();
                    c.web_sites = all_for_sel.clone();
                    let body = if is_en() { format!("Enable protection for all {n} sites") } else { format!("为全部 {n} 个网站开启防护") };
                    this.guard_save(c, tr("全选防护网站", "Protect All Sites"), body, cx);
                })))
                .children((selected_cnt > 0).then(|| {
                    chip(("guard-ws-clr", 0), tr("全部取消", "Clear All"), false).on_click(cx.listener(move |this, _, _, cx| {
                        let mut c = cfg_clr.clone();
                        c.web_sites.clear();
                        this.guard_save(c, tr("取消全部网站防护", "Clear Protected Sites"), tr("清空已勾选站点，暂停所有网站防护", "Clears selected sites and pauses web protection").into(), cx);
                    }))
                }))
        });
        col = col.child(
            card()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .gap(px(8.0))
                                .child(section(tr("启用防护的网站", "Protected Websites")))
                                .child(small(
                                    if selected_cnt == 0 {
                                        tr("默认不选中，勾选后才对该站点生效", "None selected by default; check sites to protect").to_string()
                                    } else if is_en() {
                                        format!("Selected {selected_cnt} / {} sites", all_sites.len())
                                    } else {
                                        format!("已选 {selected_cnt} / {} 个站点", all_sites.len())
                                    },
                                    if selected_cnt == 0 { c::warn() } else { c::online() },
                                )),
                        )
                        .children(site_header_actions),
                )
                .child(small(tr("套了 Cloudflare 等 CDN 且未配置真实 IP 还原的站点建议不要勾选，避免误封回源节点；修改后 10 秒内热生效", "Avoid enabling on CDN-proxied sites (e.g. Cloudflare) without real-IP restoration to prevent banning CDN edges; hot-reloads within 10s"), c::ghost()))
                .child(site_chips),
        );

        // 1. 敏感路径探测拦截
        let mut c_probe = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("敏感路径探测拦截", "Sensitive Path Probe Blocking"))));
        let probe_on = st.config.web_probe.enabled;
        let cfg_p = st.config.clone();
        c_probe = c_probe.child(srow(
            tr("启用敏感路径探测拦截", "Enable Sensitive Path Blocking"),
            tr("内置拦截 /.env、/.git、/wp-login.php、/wp-admin、/phpmyadmin、/cgi-bin、/actuator 等恶意扫描", "Blocks built-in probes for /.env, /.git, /wp-login.php, /wp-admin, /phpmyadmin, /cgi-bin, /actuator, etc."),
            div().id("guard-probe-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-probe-sw", probe_on)).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg_p.clone();
                c.web_probe.enabled = !probe_on;
                this.guard_save(c, tr("敏感路径探测拦截", "Sensitive Path Blocking"), if probe_on { tr("关闭网站敏感路径探测拦截", "Disable sensitive path probe blocking").into() } else { tr("开启网站敏感路径探测拦截", "Enable sensitive path probe blocking").into() }, cx);
            })),
        ));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in guard::MAXRETRIES.into_iter().enumerate() {
            let on = st.config.web_probe.maxretry == n;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-wp-mr", i), if is_en() { format!("{n}x") } else { format!("{n} 次") }, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_probe.maxretry = n;
                let body = if is_en() { format!("Set sensitive probe threshold to {n} hits") } else { format!("敏感路径探测触发阈值设为 {n} 次") };
                this.guard_save(c, tr("敏感探测阈值", "Probe Threshold"), body, cx);
            })));
        }
        c_probe = c_probe.child(srow(tr("触发次数", "Max Hits"), tr("统计窗口内命中敏感路径（4xx）达到此次数即封禁", "Ban after this many 4xx hits on sensitive paths in the window"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::FINDTIMES.into_iter().enumerate() {
            let on = st.config.web_probe.findtime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-wp-ft", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_probe.findtime = secs;
                let body = if is_en() { format!("Set sensitive probe window to {}", guard::fmt_secs(secs)) } else { format!("敏感路径探测统计窗口设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("敏感探测窗口", "Probe Window"), body, cx);
            })));
        }
        c_probe = c_probe.child(srow(tr("统计窗口", "Time Window"), tr("累计探测次数的时间范围", "Time window for counting probe hits"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::BANTIMES.into_iter().enumerate() {
            let on = st.config.web_probe.bantime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-wp-bt", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_probe.bantime = secs;
                let body = if is_en() { format!("Set sensitive probe ban duration to {}", guard::fmt_secs(secs)) } else { format!("敏感路径探测封禁时长设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("敏感探测封禁时长", "Probe Ban Duration"), body, cx);
            })));
        }
        c_probe = c_probe.child(srow(tr("封禁时长", "Ban Duration"), tr("命中敏感路径探测后的封禁时长", "Ban duration after triggering probe rule"), ctl));

        // 自定义敏感路径管理
        let mut path_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        if st.config.extra_probe_paths.is_empty() {
            path_chips = path_chips.child(small(tr("尚未添加自定义路径（当前仅使用内置 27 条规则）", "No custom paths added (using 27 built-in rules)"), c::ghost()));
        } else {
            for (i, p) in st.config.extra_probe_paths.iter().enumerate() {
                let cfg2 = st.config.clone();
                let p2 = p.clone();
                path_chips = path_chips.child(
                    div()
                        .h(px(26.0))
                        .pl(px(10.0))
                        .pr(px(4.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::idle_soft())
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(p.clone())))
                        .child(
                            div()
                                .id(("guard-pp-x", i))
                                .size(px(18.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .rounded(px(t::RADIUS_XS))
                                .hover(|s| s.bg(c::raised()))
                                .child(icon(IconName::X, 11.0, c::ghost()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let mut c = cfg2.clone();
                                    c.extra_probe_paths.retain(|x| *x != p2);
                                    let body = if is_en() { format!("Stop treating {p2} as a sensitive probe path") } else { format!("不再将 {p2} 视为敏感探测路径") };
                                    this.guard_save(c, tr("移除自定义路径", "Remove Custom Path"), body, cx);
                                })),
                        ),
                );
            }
        }
        let cfg_pp = st.config.clone();
        c_probe = c_probe.child(
            div()
                .pt(px(10.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(tr("自定义敏感路径", "Custom Sensitive Paths")))
                .child(path_chips)
                .child(div().flex().flex_row().items_center().gap(px(10.0)).child(input_box(probe_in)).child(button("guard-pp-add", IconName::Plus, tr("添加路径", "Add Path")).on_click(cx.listener(move |this, _, window, cx| {
                    let v = this.mtext(I_PROBE_PATH, cx);
                    if v.is_empty() || !v.starts_with('/') {
                        return this.tool_notice_pub(tr("路径需以 / 开头，例如 /admin 或 /swagger", "Path must start with /, e.g. /admin or /swagger"), cx);
                    }
                    let mut c = cfg_pp.clone();
                    if c.extra_probe_paths.contains(&v) {
                        return this.tool_notice_pub(tr("该路径已存在", "Path already exists"), cx);
                    }
                    c.extra_probe_paths.push(v.clone());
                    let body = if is_en() { format!("Add sensitive probe path {v}") } else { format!("追加拦截路径 {v}") };
                    this.guard_save(c, tr("添加自定义敏感路径", "Add Custom Sensitive Path"), body, cx);
                    this.mset(I_PROBE_PATH, "", window, cx);
                })))),
        );
        col = col.child(c_probe);

        // 2. 高频异常扫描（404 / 403 / 401）
        let mut c_scan = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("高频异常扫描拦截（400 / 401 / 403 / 404）", "High-Frequency Error Scan Blocking (400/401/403/404)"))));
        let scan_on = st.config.web_scan.enabled;
        let cfg_sc = st.config.clone();
        c_scan = c_scan.child(srow(
            tr("启用高频异常扫描拦截", "Enable Error Scan Blocking"),
            tr("同一 IP 短时间内大量触发 404 / 403 / 401 响应时自动封禁（防目录爆破、接口枚举）", "Auto-bans IPs triggering excessive 404/403/401 responses in a short window (stops dir busting & enumeration)"),
            div().id("guard-scan-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-scan-sw", scan_on)).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg_sc.clone();
                c.web_scan.enabled = !scan_on;
                this.guard_save(c, tr("高频异常扫描拦截", "Error Scan Blocking"), if scan_on { tr("关闭高频异常扫描拦截", "Disable error scan blocking").into() } else { tr("开启高频异常扫描拦截", "Enable error scan blocking").into() }, cx);
            })),
        ));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in guard::WEB_SCAN_MAXRETRIES.into_iter().enumerate() {
            let on = st.config.web_scan.maxretry == n;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-ws-mr", i), if is_en() { format!("{n}x") } else { format!("{n} 次") }, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_scan.maxretry = n;
                let body = if is_en() { format!("Set error scan threshold to {n} hits") } else { format!("异常扫描触发阈值设为 {n} 次") };
                this.guard_save(c, tr("高频扫描阈值", "Error Scan Threshold"), body, cx);
            })));
        }
        c_scan = c_scan.child(srow(tr("触发次数", "Max Hits"), tr("统计窗口内 4xx 错误请求数阈值", "Max 4xx error responses in the window"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::WEB_SCAN_FINDTIMES.into_iter().enumerate() {
            let on = st.config.web_scan.findtime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-ws-ft", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_scan.findtime = secs;
                let body = if is_en() { format!("Set error scan window to {}", guard::fmt_secs(secs)) } else { format!("异常扫描统计窗口设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("高频扫描窗口", "Error Scan Window"), body, cx);
            })));
        }
        c_scan = c_scan.child(srow(tr("统计窗口", "Time Window"), tr("累计异常响应的时间窗口", "Time window for counting error responses"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::BANTIMES.into_iter().enumerate() {
            let on = st.config.web_scan.bantime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-ws-bt", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_scan.bantime = secs;
                let body = if is_en() { format!("Set error scan ban duration to {}", guard::fmt_secs(secs)) } else { format!("异常扫描封禁时长设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("高频扫描封禁时长", "Error Scan Ban Duration"), body, cx);
            })));
        }
        c_scan = c_scan.child(srow(tr("封禁时长", "Ban Duration"), tr("命中高频扫描后的封禁时长", "Ban duration after triggering error scan rule"), ctl));
        col = col.child(c_scan);

        // 3. 单 IP 高频请求防刷（CC 防护）
        let mut c_cc = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("单 IP 高频请求防刷（CC 防护）", "Per-IP Rate Limiting (CC Protection)"))));
        let cc_on = st.config.web_cc.enabled;
        let cfg_cc = st.config.clone();
        c_cc = c_cc.child(srow(
            tr("启用高频请求防刷", "Enable Rate Limiting"),
            tr("按总请求速率限制单 IP（含 200 正常响应），防恶意爬虫与突发刷接口；高并发静态站建议调高阈值或关闭", "Rate-limits total requests per IP (including 200 OK) to stop scrapers and floods; raise threshold or disable for busy static sites"),
            div().id("guard-cc-sw-w").flex_shrink_0().cursor_pointer().child(switch("guard-cc-sw", cc_on)).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg_cc.clone();
                c.web_cc.enabled = !cc_on;
                this.guard_save(c, tr("网站高频请求防刷", "Web Rate Limiting"), if cc_on { tr("关闭单 IP 高频请求防刷", "Disable per-IP rate limiting").into() } else { tr("开启单 IP 高频请求防刷", "Enable per-IP rate limiting").into() }, cx);
            })),
        ));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in guard::WEB_CC_MAXRETRIES.into_iter().enumerate() {
            let on = st.config.web_cc.maxretry == n;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-cc-mr", i), if is_en() { format!("{n}x") } else { format!("{n} 次") }, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_cc.maxretry = n;
                let body = if is_en() { format!("Set per-IP request limit to {n}") } else { format!("单 IP 请求数阈值设为 {n} 次") };
                this.guard_save(c, tr("CC 防刷阈值", "Rate Limit Threshold"), body, cx);
            })));
        }
        c_cc = c_cc.child(srow(tr("请求数阈值", "Request Limit"), tr("窗口内单 IP 总请求数达到该值即临时封禁", "Temporarily ban when a single IP hits this many requests in the window"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::WEB_CC_FINDTIMES.into_iter().enumerate() {
            let on = st.config.web_cc.findtime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-cc-ft", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_cc.findtime = secs;
                let body = if is_en() { format!("Set rate limit window to {}", guard::fmt_secs(secs)) } else { format!("CC 统计窗口设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("CC 防刷窗口", "Rate Limit Window"), body, cx);
            })));
        }
        c_cc = c_cc.child(srow(tr("统计窗口", "Time Window"), tr("计算单 IP 请求频率的时间窗口", "Time window for measuring per-IP request rate"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in guard::BANTIMES.into_iter().enumerate() {
            let on = st.config.web_cc.bantime == secs;
            let cfg2 = st.config.clone();
            ctl = ctl.child(chip(("guard-cc-bt", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut c = cfg2.clone();
                c.web_cc.bantime = secs;
                let body = if is_en() { format!("Set rate limit ban duration to {}", guard::fmt_secs(secs)) } else { format!("CC 触发封禁时长设为 {}", guard::fmt_secs(secs)) };
                this.guard_save(c, tr("CC 封禁时长", "Rate Limit Ban Duration"), body, cx);
            })));
        }
        c_cc = c_cc.child(srow(tr("封禁时长", "Ban Duration"), tr("触发高频防刷后的封禁时长", "Ban duration after exceeding rate limit"), ctl));
        col = col.child(c_cc);

        // 4. 日志监控来源
        let mut dir_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for (i, d) in st.config.web_log_dirs.iter().enumerate() {
            let cfg2 = st.config.clone();
            let d2 = d.clone();
            dir_chips = dir_chips.child(
                div()
                    .h(px(26.0))
                    .pl(px(10.0))
                    .pr(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::idle_soft())
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(d.clone())))
                    .child(
                        div()
                            .id(("guard-wd-x", i))
                            .size(px(18.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .rounded(px(t::RADIUS_XS))
                            .hover(|s| s.bg(c::raised()))
                            .child(icon(IconName::X, 11.0, c::ghost()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut c = cfg2.clone();
                                c.web_log_dirs.retain(|x| *x != d2);
                                let body = if is_en() { format!("Stop monitoring {d2}") } else { format!("停止监控 {d2}") };
                                this.guard_save(c, tr("移除日志目录", "Remove Log Directory"), body, cx);
                            })),
                    ),
            );
        }
        let cfg_wd = st.config.clone();
        col = col.child(
            card()
                .child(section(tr("日志监控来源", "Monitored Log Directories")))
                .child(small(tr("自动追踪下列目录中的所有 access.log / *.access.log（兼容 logrotate 轮转；修改日志目录需重启 otter-guard 生效）", "Tracks all access.log / *.access.log in these directories (logrotate-safe; restart otter-guard after changing directories)"), c::ghost()))
                .child(dir_chips)
                .child(div().flex().flex_row().items_center().gap(px(10.0)).child(input_box(wdir_in)).child(button("guard-wd-add", IconName::Plus, tr("添加目录", "Add Directory")).on_click(cx.listener(move |this, _, window, cx| {
                    let v = this.mtext(I_WEB_LOG_DIR, cx);
                    if v.is_empty() || !v.starts_with('/') {
                        return this.tool_notice_pub(tr("请输入绝对路径，例如 /var/log/nginx", "Enter an absolute path, e.g. /var/log/nginx"), cx);
                    }
                    let mut c = cfg_wd.clone();
                    if c.web_log_dirs.contains(&v) {
                        return this.tool_notice_pub(tr("该目录已在监控列表中", "Directory is already monitored"), cx);
                    }
                    c.web_log_dirs.push(v.clone());
                    let body = if is_en() { format!("Add web log monitoring path {v}") } else { format!("新增网站日志监控路径 {v}") };
                    this.guard_save(c, tr("添加日志目录", "Add Log Directory"), body, cx);
                    this.mset(I_WEB_LOG_DIR, "", window, cx);
                })))),
        );
        col.into_any_element()
    }

    /// 子页签 3：白名单
    fn guard_tab_whitelist(&mut self, st: &GuardStatus, ign_in: &Entity<InputState>, cx: &mut Context<Self>) -> AnyElement {
        let mut chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for (i, ip) in st.config.whitelist.iter().enumerate() {
            let cfg2 = st.config.clone();
            let ip2 = ip.clone();
            let is_client = !st.client.is_empty() && *ip == st.client;
            chips = chips.child(
                div()
                    .h(px(28.0))
                    .pl(px(10.0))
                    .pr(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::idle_soft())
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(ip.clone())))
                    .children(is_client.then(|| small(tr("本次连接", "This Session"), c::accent())))
                    .child(
                        div()
                            .id(("guard-wl-x", i))
                            .size(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .rounded(px(t::RADIUS_XS))
                            .hover(|s| s.bg(c::raised()))
                            .child(icon(IconName::X, 12.0, c::ghost()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut c = cfg2.clone();
                                c.whitelist.retain(|x| *x != ip2);
                                let body = if is_en() { format!("{ip2} will be subject to protection rules after removal") } else { format!("{ip2} 移出后将受防护规则约束") };
                                this.guard_save(c, tr("移出白名单", "Remove from Allowlist"), body, cx);
                            })),
                    ),
            );
        }
        let cfg_wl = st.config.clone();
        card()
            .child(section(tr("白名单", "Allowlist")))
            .child(small(tr("白名单中的 IP/网段永不被封（回环地址 127.0.0.0/8 与 ::1 硬编码保护）；加入白名单后若该 IP 正在封禁中会在 10 秒内自动解封", "Allowlisted IPs/CIDRs are never banned (loopback 127.0.0.0/8 and ::1 are always protected); currently banned IPs are unbanned within 10s"), c::ghost()))
            .child(chips)
            .child(div().flex().flex_row().items_center().gap(px(12.0)).child(input_box(ign_in)).child(button("guard-wl-add", IconName::Plus, tr("加入白名单", "Add to Allowlist")).on_click(cx.listener(move |this, _, window, cx| {
                let v = this.mtext(I_IGN, cx);
                if !crate::toolbox::common::valid_ip_or_cidr(&v) {
                    let msg = if is_en() { format!("\"{v}\" is not a valid IP or CIDR") } else { format!("「{v}」不是有效的 IP 或网段") };
                    return this.tool_notice_pub(msg, cx);
                }
                let mut c = cfg_wl.clone();
                if c.whitelist.contains(&v) {
                    return this.tool_notice_pub(tr("已经在白名单里了", "Already in allowlist"), cx);
                }
                c.whitelist.push(v.clone());
                let body = if is_en() { format!("{v} will never be banned by otter-guard") } else { format!("{v} 将永不被 otter-guard 封禁") };
                this.guard_save(c, tr("加入白名单", "Add to Allowlist"), body, cx);
                this.mset(I_IGN, "", window, cx);
            }))))
            .into_any_element()
    }

    fn f2b_legacy_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let info = match &self.dock.sys.tool.more.f2b {
            None => return reading(tr("读取 fail2ban 状态", "Loading fail2ban status")),
            Some(Err(e)) => return message(IconName::TriangleAlert, tr("读取不了 fail2ban", "Failed to load fail2ban"), e.clone()),
            Some(Ok(i)) => i.clone(),
        };
        let Some(ign_in) = self.mi(I_IGN).cloned() else { return reading(tr("准备", "Preparing")) };
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 没装
        if info.bin.is_none() {
            let pkg = info.pkg.clone();
            let conf = f2b::initial_conf(&info.client);
            let how = match pkg.as_str() {
                "apt" => tr("用 apt-get 安装 fail2ban", "Install fail2ban via apt-get"),
                "dnf" | "yum" => tr("用 dnf/yum 安装 fail2ban(源里没有时先装 epel-release)", "Install fail2ban via dnf/yum (installs epel-release if needed)"),
                _ => "",
            };
            let mut c1 = card().items_center().py(px(28.0)).gap(px(8.0)).child(icon(IconName::Ban, 24.0, c::ghost())).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("这台服务器没有安装 fail2ban", "fail2ban Is Not Installed"))).child(small(tr("fail2ban 会盯着登录日志,连续输错密码的 IP 自动封一段时间,挡 SSH 暴力破解。它是发行版的软件包,由 systemd 托管,不依赖 Otter 一直开着", "fail2ban watches login logs and bans IPs after repeated password failures. Managed by systemd independently of Otter."), c::ghost()));
            if how.is_empty() {
                c1 = c1.child(small(tr("没找到包管理器(apt、dnf、yum),请手动安装", "No supported package manager (apt, dnf, yum) found; please install manually"), c::warn()));
            } else {
                let how = how.to_string();
                let hint = if is_en() {
                    format!("Click Install: {how}, configure allowlist (including your IP), and enable sshd jail")
                } else {
                    format!("点安装:{how},写入白名单(含本次连接的来源 IP),打开 sshd 保护")
                };
                c1 = c1.child(small(hint, c::ghost())).child(button("f2b-install", IconName::Download, tr("安装并启用", "Install & Enable")).on_click(cx.listener(move |this, _, _, cx| {
                    match f2b::install_script(&pkg, &conf) {
                        Ok((s, input)) => {
                            let wl = if is_en() { format!("Allowlist: {}", conf.ignore().join(" ")) } else { format!("白名单:{}", conf.ignore().join(" ")) };
                            this.more_ask(Tool::Fail2ban, tr("安装 fail2ban", "Install fail2ban"), how.clone(), tr("安装 fail2ban", "Install fail2ban"), "fail2ban".into(), Ok(s), Some(input), true, 600, None, vec![wl, tr("sshd 保护默认打开;其它服务的保护需要自己在配置里启用", "sshd protection is enabled by default; enable other jails manually in config").into(), tr("安装需要联网下载软件包,可能要一两分钟", "Downloads packages over the network; may take 1–2 minutes").into()], cx);
                        }
                        Err(e) => this.tool_notice_pub(e, cx),
                    }
                })));
            }
            return col.child(c1).into_any_element();
        }

        // 没在运行
        if !info.active {
            return col
                .child(card().items_center().py(px(28.0)).gap(px(8.0)).child(icon(IconName::Ban, 24.0, c::warn())).child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).child(tr("fail2ban 已安装,但没有运行", "fail2ban Is Installed but Stopped"))).child(button("f2b-start", IconName::Play, tr("启动并设为开机自启", "Start & Enable on Boot")).on_click(cx.listener(|this, _, _, cx| {
                    this.more_ask(Tool::Fail2ban, tr("启动 fail2ban", "Start fail2ban"), tr("启动 fail2ban 并设为开机自启", "Start fail2ban and enable on boot").into(), tr("启动 fail2ban", "Start fail2ban"), "fail2ban".into(), Ok(f2b::service_script(true)), None, true, 0, None, Vec::new(), cx);
                }))))
                .into_any_element();
        }

        // 总览
        let (banned_now, banned_total, failed_now): (u64, u64, u64) = info.jails.iter().fold((0, 0, 0), |a, j| (a.0 + j.banned_now, a.1 + j.banned_total, a.2 + j.failed_now));
        let stat = |title: &'static str, big: String, sub: String| card().flex_1().min_w_0().gap(px(6.0)).child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(title)).child(div().text_size(px(t::TYPE_DISPLAY)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(big))).child(small(sub, c::ghost()));
        let total_sub = if is_en() { format!("{banned_total} total bans") } else { format!("累计封过 {banned_total} 次") };
        col = col.child(div().flex_shrink_0().flex().flex_row().gap(px(12.0)).child(stat(tr("现在被封", "Currently Banned"), banned_now.to_string(), total_sub)).child(stat(tr("正在失败计数", "Current Failures"), failed_now.to_string(), tr("还没到封禁条件的失败登录", "Failed logins not yet at ban threshold").into())).child(stat(tr("保护中的 jail", "Active Jails"), info.jails.len().to_string(), info.jails.iter().map(|j| j.name.clone()).collect::<Vec<_>>().join(if is_en() { ", " } else { "、" }))));

        // jail 和封禁列表
        let mut n = 0usize;
        for j in &info.jails {
            let j_sub = if is_en() { format!("{} · {}", j.name, j.banned.len()) } else { format!("{} · {} 个", j.name, j.banned.len()) };
            col = col.child(div().flex().flex_row().items_baseline().gap(px(8.0)).child(section(tr("被封的 IP", "Banned IPs"))).child(small(j_sub, c::ghost())));
            if j.banned.is_empty() {
                col = col.child(card().py(px(14.0)).child(small(tr("现在没有被封的 IP", "No IPs currently banned"), c::ghost())));
            } else {
                let rows: Vec<Stateful<Div>> = j
                    .banned
                    .iter()
                    .map(|ip| {
                        let (jn, ip2) = (j.name.clone(), ip.clone());
                        n += 1;
                        row(("f2b-ip", n)).child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(ip.clone()))).child(chip(("f2b-unban", n), tr("解封", "Unban"), false).on_click(cx.listener(move |this, _, _, cx| {
                            let body = if is_en() { format!("Unban {ip2} (jail: {jn}) so it can connect again") } else { format!("解封 {ip2}(jail:{jn}),它可以重新尝试登录") };
                            this.more_ask(Tool::Fail2ban, tr("解封 IP", "Unban IP"), body, tr("解封", "Unban"), ip2.clone(), f2b::unban_script(&jn, &ip2), None, true, 0, None, Vec::new(), cx);
                        })))
                    })
                    .collect();
                col = col.child(table_flow(div().child(head("IP")), rows, true));
            }
        }

        // 封禁参数
        let cur = info.jails.iter().find(|j| j.name == "sshd").or(info.jails.first());
        let mut c1 = card().gap(px(0.0)).child(div().pb(px(6.0)).child(section(tr("封禁规则", "Ban Policy"))));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in f2b::BANTIMES.into_iter().enumerate() {
            let on = cur.and_then(|j| j.bantime) == Some(secs);
            let info2 = info.clone();
            ctl = ctl.child(chip(("f2b-bt", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut conf = Self::f2b_conf(&info2);
                conf.set("bantime", &f2b::time_value(secs));
                let body = if is_en() { format!("Ban IPs for {}", f2b::fmt_secs(secs)) } else { format!("被封的 IP 封 {}", f2b::fmt_secs(secs)) };
                this.f2b_save(conf, tr("修改封禁时长", "Update Ban Duration"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("封禁多久", "Ban Duration"), tr("触发封禁后,这个 IP 被拦多长时间", "How long a banned IP stays blocked"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, (secs, label)) in f2b::FINDTIMES.into_iter().enumerate() {
            let on = cur.and_then(|j| j.findtime) == Some(secs);
            let info2 = info.clone();
            ctl = ctl.child(chip(("f2b-ft", i), label, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut conf = Self::f2b_conf(&info2);
                conf.set("findtime", &f2b::time_value(secs));
                let body = if is_en() { format!("Count failures within {}", f2b::fmt_secs(secs)) } else { format!("在 {} 内统计失败次数", f2b::fmt_secs(secs)) };
                this.f2b_save(conf, tr("修改统计窗口", "Update Time Window"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("统计窗口", "Time Window"), tr("在这段时间内累计失败次数", "Time window for counting failures"), ctl));
        let mut ctl = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, n) in f2b::MAXRETRIES.into_iter().enumerate() {
            let on = cur.and_then(|j| j.maxretry) == Some(n);
            let info2 = info.clone();
            ctl = ctl.child(chip(("f2b-mr", i), if is_en() { format!("{n}x") } else { format!("{n} 次") }, on).on_click(cx.listener(move |this, _, _, cx| {
                let mut conf = Self::f2b_conf(&info2);
                conf.set("maxretry", &n.to_string());
                let body = if is_en() { format!("Ban after {n} failures within the window") } else { format!("统计窗口内失败 {n} 次就封禁") };
                this.f2b_save(conf, tr("修改失败次数", "Update Max Retries"), body, cx);
            })));
        }
        c1 = c1.child(srow(tr("失败几次封禁", "Max Retries"), tr("统计窗口内失败达到这个次数就封", "Ban after this many failures in the window"), ctl));
        let on = info.jails.iter().any(|j| j.name == "sshd");
        let info2 = info.clone();
        c1 = c1.child(srow(tr("SSH 保护", "SSH Protection"), tr("盯着 sshd 的登录日志,连续失败的 IP 封掉", "Monitors sshd logs and bans IPs with repeated failures"), div().id("f2b-sshd").flex_shrink_0().cursor_pointer().child(switch("f2b-sshd-sw", on)).on_click(cx.listener(move |this, _, _, cx| {
            let mut conf = Self::f2b_conf(&info2);
            conf.set_sshd_enabled(!on);
            this.f2b_save(conf, tr("SSH 保护", "SSH Protection"), if on { tr("关闭 sshd 的 fail2ban 保护", "Disable fail2ban protection for sshd").to_string() } else { tr("打开 sshd 的 fail2ban 保护", "Enable fail2ban protection for sshd").to_string() }, cx);
        }))));
        col = col.child(c1);

        // 白名单
        let ign = info.conf.ignore();
        let shown = if ign.is_empty() { vec!["127.0.0.1/8".to_string(), "::1".to_string()] } else { ign.clone() };
        let mut chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for (i, ip) in shown.iter().enumerate() {
            let (info2, ip2) = (info.clone(), ip.clone());
            let is_client = *ip == info.client;
            chips = chips.child(
                div().h(px(28.0)).pl(px(10.0)).pr(px(4.0)).flex().flex_row().items_center().gap(px(4.0)).rounded(px(t::RADIUS_MD)).bg(c::idle_soft()).child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).child(SharedString::from(ip.clone()))).children(is_client.then(|| small(tr("本次连接", "This Session"), c::accent()))).child(
                    div().id(("f2b-ig-x", i)).size(px(20.0)).flex().items_center().justify_center().cursor_pointer().rounded(px(t::RADIUS_XS)).hover(|s| s.bg(c::raised())).child(icon(IconName::X, 12.0, c::ghost())).on_click(cx.listener(move |this, _, _, cx| {
                        let mut conf = Self::f2b_conf(&info2);
                        let list: Vec<String> = conf.ignore().into_iter().filter(|x| *x != ip2).collect();
                        conf.set_ignore(&list);
                        let body = if is_en() { format!("{ip2} may be banned on failed logins after removal") } else { format!("{ip2} 以后输错密码也会被封") };
                        this.f2b_save(conf, tr("移出白名单", "Remove from Allowlist"), body, cx);
                    })),
                ),
            );
        }
        let info2 = info.clone();
        col = col.child(
            card()
                .child(section(tr("白名单", "Allowlist")))
                .child(small(tr("白名单里的 IP 不会被封。默认放了本机回环和你这次连接的来源 IP,免得输错密码把自己封了", "Allowlisted IPs are never banned. Loopback and your current IP are included by default."), c::ghost()))
                .child(chips)
                .child(div().flex().flex_row().items_center().gap(px(12.0)).child(input_box(&ign_in)).child(button("f2b-ig-add", IconName::Plus, tr("加入白名单", "Add to Allowlist")).on_click(cx.listener(move |this, _, window, cx| {
                    let v = this.mtext(I_IGN, cx);
                    if !crate::toolbox::common::valid_ip_or_cidr(&v) {
                        let msg = if is_en() { format!("\"{v}\" is not a valid IP or CIDR") } else { format!("「{v}」不是有效的 IP 或网段") };
                        return this.tool_notice_pub(msg, cx);
                    }
                    let mut conf = Self::f2b_conf(&info2);
                    let mut list = conf.ignore();
                    if list.contains(&v) {
                        return this.tool_notice_pub(tr("已经在白名单里了", "Already in allowlist"), cx);
                    }
                    list.push(v.clone());
                    conf.set_ignore(&list);
                    let body = if is_en() { format!("{v} will never be banned by fail2ban") } else { format!("{v} 不会被 fail2ban 封禁") };
                    this.f2b_save(conf, tr("加入白名单", "Add to Allowlist"), body, cx);
                    this.mset(I_IGN, "", window, cx);
                })))),
        );

        // 服务
        col = col.child(div().flex().flex_row().items_center().justify_between().child(small(tr("fail2ban 由 systemd 托管,Otter 关掉后它照常工作", "fail2ban is managed by systemd and keeps running when Otter is closed"), c::ghost())).child(button("f2b-stop", IconName::Square, tr("停止 fail2ban", "Stop fail2ban")).on_click(cx.listener(|this, _, _, cx| {
            this.more_ask(Tool::Fail2ban, tr("停止 fail2ban", "Stop fail2ban"), tr("停止 fail2ban 并取消开机自启,现有的封禁会被解除", "Stops and disables fail2ban; existing bans will be lifted").into(), tr("停止 fail2ban", "Stop fail2ban"), "fail2ban".into(), Ok(f2b::service_script(false)), None, false, 0, None, vec![tr("停止期间没有任何防暴力破解保护", "No brute-force protection while stopped").into()], cx);
        }))));
        col.into_any_element()
    }

    // ---- 截图用的示例数据 ----

    pub(super) fn more_demo(&mut self) {
        let m = &mut self.dock.sys.tool.more;
        m.host = Some(host::parse_host("@@HOSTNAME\nweb-1\n@@STATIC\nweb-1\n@@HOSTS\n127.0.0.1\tlocalhost\n127.0.1.1\tweb-1\n10.0.4.20\tdb.internal db  # 数据库\n::1\tip6-localhost ip6-loopback\n@@MODE\nresolved\n@@DNS\nGlobal: 1.1.1.1 8.8.8.8\nLink 2 (eth0): 10.0.0.2\n@@CONF\n[Resolve]\nDNS=1.1.1.1 8.8.8.8\n"));
        m.sysctl = Some(sysctl::parse_sysctl("@@VALUES\nnet.ipv4.ip_forward 1\nnet.ipv4.tcp_congestion_control bbr\nnet.ipv4.tcp_syncookies 1\nnet.ipv4.icmp_echo_ignore_all 0\nnet.core.somaxconn 4096\nfs.file-max 524288\nvm.overcommit_memory 0\nvm.max_map_count 262144\n@@QDISC\nfq\n@@BBR\nyes\n@@CONF\nnet.core.somaxconn = 4096\nnet.core.default_qdisc = fq\nnet.ipv4.tcp_congestion_control = bbr\n"));
        m.ssh = Some(ssh::parse_ssh("@@SSHD\nport 2222\npermitrootlogin without-password\npasswordauthentication no\npubkeyauthentication yes\nmaxauthtries 4\nclientaliveinterval 60\n@@UNIT\nssh\n@@SOCKET\nno\n@@INCLUDE\nyes\n@@OTTER\nPort 2222\nPasswordAuthentication no\nMaxAuthTries 4\n@@KEYS\nU\troot\t/root\nK\tSHA256:Vq3xH7mP0uYk1bJ2nQeR9sTzL4wA6cDfG8hIoKpMlNs\t(ED25519)\tssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBqX me@laptop\nK\tSHA256:Bn7yT2kLq9XcR4vWmZ1oPeA5sDfG8hJ3uIiKlMnOpQr\t(RSA)\tfrom=\"10.0.0.0/8\" ssh-rsa AAAAB3NzaC1yc2E ci-runner\nU\tdeploy\t/home/deploy\nK\tSHA256:Zx1cV2bN3mQ4wE5rT6yU7iO8pAsDfGhJkLzXcVbNmQw\t(ED25519)\tssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPqX deploy@ci\n"));
        m.users = Some(users::parse_users("@@GROUP\nsudo\n@@USERS\nroot\t0\t/root\t/bin/bash\tpw\t0\troot\troot\ndeploy\t1000\t/home/deploy\t/bin/bash\tnopw\t0\tdeploy,sudo\tDeploy\nbackup\t1001\t/home/backup\t/bin/bash\tpw\t0\tbackup\t\nold-dev\t1002\t/home/old-dev\t/bin/bash\tlocked\t0\told-dev\t\nsvc\t1003\t/srv/svc\t/usr/sbin/nologin\tnopw\t0\tsvc\t\n"));
        m.f2b = Some(f2b::parse_f2b("@@BIN\n/usr/bin/fail2ban-client\n@@PKG\napt\n@@ACTIVE\nactive\n@@CLIENT\n203.0.113.9\n@@CONF\n[DEFAULT]\nbantime = 86400\nignoreip = 127.0.0.1/8 ::1 203.0.113.9\n\n[sshd]\nenabled = true\n@@JAILS\nJ\tsshd\nCurrently failed:\t3\nTotal failed:\t412\nCurrently banned:\t2\nTotal banned:\t57\nBanned IP list:\t198.51.100.7 192.0.2.44\nS\tbantime\t86400\nS\tfindtime\t600\nS\tmaxretry\t5\n"));
        m.guard = Some(Ok(guard::parse_status("arch=x86_64\nclient=203.0.113.9\ninstalled=1\nactive=1\njson={\"version\":\"0.1.0\",\"backend\":\"nftables\",\"now\":1700000500,\"total_bans\":57,\"active_bans\":[{\"ip\":\"198.51.100.7\",\"rule\":\"ssh\",\"reason\":\"SSH 暴力破解\",\"sample\":\"Failed password for root from 198.51.100.7 port 54321\",\"banned_at\":1700000100,\"expires_at\":1700003700,\"duration_secs\":3600,\"offenses\":2},{\"ip\":\"192.0.2.44\",\"rule\":\"web-probe\",\"reason\":\"网站敏感路径探测\",\"sample\":\"[app.access.log] GET /.env -> 404\",\"banned_at\":1700000300,\"expires_at\":1700086700,\"duration_secs\":86400,\"offenses\":1}],\"recent_events\":[],\"config\":{\"ssh\":{\"enabled\":true,\"maxretry\":5,\"findtime\":600,\"bantime\":3600},\"web_probe\":{\"enabled\":true,\"maxretry\":5,\"findtime\":300,\"bantime\":86400},\"web_scan\":{\"enabled\":true,\"maxretry\":30,\"findtime\":60,\"bantime\":3600},\"escalate\":true,\"whitelist\":[\"127.0.0.1/8\",\"::1\",\"203.0.113.9\"]}}\n")));
    }
}

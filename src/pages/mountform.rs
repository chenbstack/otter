//! 存储页的挂载管理:「挂载」按钮、行内编辑/卸载、挂载表单。
//! 逻辑(校验、脚本)在 `crate::mounts`,这里只管界面和把表单交给后台任务。

use gpui_kit::component::input::InputState;

use super::super::*;
use super::dockerpages::DockAsk;
use crate::docker::Action;
use crate::i18n::{is_en, tr};
use crate::mounts::{self, MountKind, MountSpec};
use crate::sysops::{self, Job, Kind, Mount};

/// 输入框下标
const SRC: usize = 0;
const MNT: usize = 1;
const FST: usize = 2;
const OPT: usize = 3;
const USR: usize = 4;
const PWD: usize = 5;
/// 高级里的数值参数:6.. 是通用输入槽,每种类型把前几个槽对应到 `前缀=值` 形式的选项
const P0: usize = 6;
const PARAM_SLOTS: usize = 5;

/// (选项前缀, 名称, 提示, 倍数):界面填的数 × 倍数 = 写进选项的值(NFS 的 timeo 内核按十分之一秒算,界面按秒填)
fn params(kind: MountKind) -> Vec<(&'static str, &'static str, &'static str, u64)> {
    match kind {
        MountKind::Local => vec![
            ("uid=", tr("属主 UID", "Owner UID"), "", 1),
            ("gid=", tr("属组 GID", "Group GID"), "", 1),
            ("umask=", tr("权限掩码", "Umask"), "", 1),
        ],
        MountKind::Nfs => vec![
            ("timeo=", tr("超时(秒)", "Timeout (s)"), "", 10),
            ("retrans=", tr("重试次数", "Retries"), "", 1),
            ("rsize=", tr("读块大小(KB)", "Read size (KB)"), "", 1024),
            ("wsize=", tr("写块大小(KB)", "Write size (KB)"), "", 1024),
        ],
        MountKind::Cifs => vec![
            ("uid=", tr("文件属主 UID", "File owner UID"), "", 1),
            ("gid=", tr("文件属组 GID", "File group GID"), "", 1),
            ("file_mode=", tr("文件权限", "File mode"), "", 1),
            ("dir_mode=", tr("目录权限", "Dir mode"), "", 1),
            ("domain=", tr("域 / 工作组", "Domain / Workgroup"), "", 1),
        ],
    }
}

#[derive(Default)]
pub(crate) struct MountUi {
    /// None 没打开;Some(None) 新增;Some(Some(挂载点)) 编辑那个挂载点
    pub(super) form: Option<Option<String>>,
    inputs: Option<Vec<Entity<InputState>>>,
    kind: MountKind,
    persist: bool,
    /// 编辑的 CIFS 挂载以前保存过凭据:用户名读不到,要重新填;密码留空沿用
    had_cred: bool,
    /// 高级区是否展开(各类型各有自己的高级项)
    pub(super) adv: bool,
    /// 高级里的下拉(文件系统类型 / SMB 版本)是否展开
    pick_open: bool,
}

impl Home {
    /// 打开表单:`edit` 是存储列表里的下标,None 是新增
    pub(super) fn mount_open(&mut self, edit: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.sys.mt.inputs.is_none() {
            let def = tr("默认", "Default");
            let v = ["", "/mnt/data", "auto", "defaults,nofail", "guest", "", def, def, def, def, def]
                .iter()
                .enumerate()
                .map(|(i, ph)| {
                    let e = cx.new(|cx| {
                        let s = InputState::new(window, cx).placeholder(*ph);
                        if i == PWD { s.masked(true) } else { s }
                    });
                    cx.observe(&e, |_, _, cx| cx.notify()).detach();
                    e
                })
                .collect();
            self.dock.sys.mt.inputs = Some(v);
        }
        let m: Option<Mount> = edit.and_then(|i| match &self.dock.sys.storage {
            Some(Ok(l)) => l.get(i).cloned(),
            _ => None,
        });
        let (kind, src, mnt, fst, opts, persist, cred) = match &m {
            Some(m) => {
                let e = m.fstab.as_ref();
                let fstype = e.map(|e| e.fstype.clone()).unwrap_or_else(|| m.fstype.clone());
                let kind = MountKind::guess(&fstype);
                let raw = e.map(|e| e.options.clone()).unwrap_or_else(|| kind.default_options().to_string());
                let cred = raw.split(',').any(|o| o.starts_with("credentials="));
                // 账号密码单独填:选项里不留 credentials / guest
                let opts: Vec<&str> = raw.split(',').filter(|o| !o.starts_with("credentials=") && *o != "guest" && !o.is_empty()).collect();
                (kind, e.map(|e| e.source.clone()).unwrap_or_else(|| m.dev.clone()), m.mount.clone(), fstype, opts.join(","), e.is_some(), cred)
            }
            None => (MountKind::Local, String::new(), String::new(), MountKind::Local.default_fstype().to_string(), MountKind::Local.default_options().to_string(), true, false),
        };
        // 数值参数从选项串里拆到各自的输入框
        let mut slots = vec![String::new(); PARAM_SLOTS];
        let mut rest: Vec<&str> = Vec::new();
        for o in opts.split(',').filter(|o| !o.is_empty()) {
            let hit = params(kind).iter().position(|(p, ..)| o.starts_with(p)).and_then(|i| {
                let (p, _, _, mult) = params(kind)[i];
                let v = &o[p.len()..];
                if mult == 1 {
                    return Some((i, v.to_string()));
                }
                // 带倍数的:除得尽才拆到输入框,否则原样留在选项里
                v.parse::<u64>().ok().filter(|n| n % mult == 0).map(|n| (i, (n / mult).to_string()))
            });
            match hit {
                Some((i, v)) => slots[i] = v,
                None => rest.push(o),
            }
        }
        let opts = rest.join(",");
        let has_param = slots.iter().any(|v| !v.is_empty());
        let mt = &mut self.dock.sys.mt;
        mt.kind = kind;
        mt.persist = persist;
        mt.had_cred = cred && kind == MountKind::Cifs;
        mt.adv = m.is_some() && (has_param || fst != kind.default_fstype() || opts != kind.default_options());
        mt.form = Some(m.as_ref().map(|m| m.mount.clone()));
        if let Some(ins) = &mt.inputs {
            for (i, v) in [(SRC, src), (MNT, mnt), (FST, fst), (OPT, opts), (USR, String::new()), (PWD, String::new())] {
                ins[i].update(cx, |s, cx| s.set_value(&v, window, cx));
            }
            for (i, v) in slots.iter().enumerate() {
                ins[P0 + i].update(cx, |s, cx| s.set_value(v, window, cx));
            }
            // 焦点放进弹窗:Esc、Enter 靠焦点在弹窗里才能收到
            let fh = ins[SRC].focus_handle(cx);
            window.focus(&fh, cx);
        }
        cx.notify();
    }

    /// 新增时换了类型:文件系统类型和选项换成该类型的默认值
    pub(super) fn mount_set_kind(&mut self, k: MountKind, window: &mut Window, cx: &mut Context<Self>) {
        let mt = &mut self.dock.sys.mt;
        if mt.kind == k {
            return;
        }
        mt.kind = k;
        mt.adv = false;
        mt.pick_open = false;
        if let Some(ins) = &mt.inputs {
            ins[FST].update(cx, |s, cx| s.set_value(k.default_fstype(), window, cx));
            ins[OPT].update(cx, |s, cx| s.set_value(k.default_options(), window, cx));
            for i in 0..PARAM_SLOTS {
                ins[P0 + i].update(cx, |s, cx| s.set_value("", window, cx));
            }
            let fh = ins[SRC].focus_handle(cx);
            window.focus(&fh, cx);
        }
        cx.notify();
    }

    /// 点了开关、选项之后把焦点放回表单里,保证 Esc / Enter 还能收到
    fn mount_refocus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ins) = &self.dock.sys.mt.inputs {
            let fh = ins[SRC].focus_handle(cx);
            window.focus(&fh, cx);
        }
    }

    /// 选项输入框里的各项(逗号分隔)
    fn mount_opts(&self, cx: &App) -> Vec<String> {
        match &self.dock.sys.mt.inputs {
            Some(ins) => ins[OPT].read(cx).value().split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
            None => vec![],
        }
    }

    fn mount_set_opts(&mut self, v: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.mount_refocus(window, cx);
        if let Some(ins) = &self.dock.sys.mt.inputs {
            ins[OPT].update(cx, |s, cx| s.set_value(&v.join(","), window, cx));
        }
        cx.notify();
    }

    /// 开关一个选项(ro 与 rw 互斥)
    fn mount_opt_toggle(&mut self, tok: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut v = self.mount_opts(cx);
        if v.iter().any(|x| x == tok) {
            v.retain(|x| x != tok);
        } else {
            if tok == "ro" {
                v.retain(|x| x != "rw");
            }
            v.push(tok.to_string());
        }
        self.mount_set_opts(v, window, cx);
    }

    /// 设置形如 `vers=3.0` 的选项;None 是去掉
    fn mount_opt_set(&mut self, prefix: &str, val: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let mut v = self.mount_opts(cx);
        v.retain(|x| !x.starts_with(prefix));
        if let Some(val) = val {
            v.push(format!("{prefix}{val}"));
        }
        self.mount_set_opts(v, window, cx);
    }

    fn mount_set_fstype(&mut self, t: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.mount_refocus(window, cx);
        if let Some(ins) = &self.dock.sys.mt.inputs {
            ins[FST].update(cx, |s, cx| s.set_value(t, window, cx));
        }
        cx.notify();
    }

    /// 表单内容 + 校验结果
    fn mount_check(&self, cx: &App) -> Result<MountSpec, String> {
        let mt = &self.dock.sys.mt;
        let ins = mt.inputs.as_ref().ok_or_else(|| tr("表单没有准备好", "Form is not ready").to_string())?;
        let editing = matches!(mt.form, Some(Some(_)));
        let get = |i: usize| ins[i].read(cx).value().to_string();
        let kind = mt.kind;
        let mount = match &mt.form {
            Some(Some(m)) => m.clone(),
            _ => get(MNT).trim().to_string(),
        };
        let mut options = get(OPT).trim().to_string();
        for (i, (prefix, name, _, mult)) in params(kind).iter().enumerate() {
            let v = get(P0 + i).trim().to_string();
            if v.is_empty() {
                continue;
            }
            let ok = if *prefix == "domain=" { v.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_')) } else { v.chars().all(|ch| ch.is_ascii_digit()) };
            if !ok {
                return Err(if is_en() {
                    format!("{name} {}", if *prefix == "domain=" { "may only contain letters, digits, dots, and hyphens" } else { "must be a number" })
                } else {
                    format!("{name}{}", if *prefix == "domain=" { "只能填字母、数字、点、横线" } else { "只能填数字" })
                });
            }
            if !options.is_empty() {
                options.push(',');
            }
            let v = if *mult == 1 {
                v
            } else {
                v.parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(*mult))
                    .ok_or_else(|| if is_en() { format!("{name} value is too large") } else { format!("{name}数值太大") })?
                    .to_string()
            };
            options.push_str(&format!("{prefix}{v}"));
        }
        let spec = MountSpec {
            kind,
            source: get(SRC).trim().to_string(),
            mount,
            fstype: if kind == MountKind::Cifs { "cifs".into() } else { get(FST).trim().to_string() },
            options,
            persist: mt.persist,
            user: if kind == MountKind::Cifs { get(USR).trim().to_string() } else { String::new() },
            password: if kind == MountKind::Cifs { get(PWD) } else { String::new() },
        };
        let existing: Vec<String> = match &self.dock.sys.storage {
            Some(Ok(l)) => l.iter().map(|m| m.mount.clone()).collect(),
            _ => Vec::new(),
        };
        mounts::validate(&spec, editing, &existing)?;
        if editing && mt.had_cred && kind == MountKind::Cifs && spec.user.is_empty() {
            return Err(tr("这个挂载用过账号,请填写用户名(密码留空沿用以前保存的)", "This mount uses credentials; enter a username (leave password blank to keep the saved one)").into());
        }
        Ok(spec)
    }

    fn mount_submit(&mut self, cx: &mut Context<Self>) {
        let spec = match self.mount_check(cx) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), std::time::Instant::now()));
                return cx.notify();
            }
        };
        let editing = matches!(self.dock.sys.mt.form, Some(Some(_)));
        // CIFS 密码走 stdin 第一行,不进脚本、不进命令行
        let input = (spec.kind == MountKind::Cifs && !spec.user.is_empty() && !spec.password.is_empty()).then(|| format!("{}\n", spec.password));
        let job = Job {
            label: if editing { tr("修改挂载", "Edit mount") } else { tr("挂载", "Mount") }.into(),
            target: spec.mount.clone(),
            script: mounts::mount_script(&spec, editing),
            root: true,
            input,
            reload: Some((Kind::Storage, sysops::STORAGE_SCRIPT.to_string(), false)),
            guard: None,
            secs: 90,
            calm: true,
        };
        self.dock.sys.mt.form = None;
        self.sys_run(job, cx);
    }

    /// 行内「卸载」:确认后卸载并从 fstab 移除
    pub(super) fn mount_ask_remove(&mut self, m: &Mount, cx: &mut Context<Self>) {
        let job = Job {
            label: tr("卸载挂载", "Unmount").into(),
            target: m.mount.clone(),
            script: mounts::remove_script(&m.mount),
            root: true,
            input: None,
            reload: Some((Kind::Storage, sysops::STORAGE_SCRIPT.to_string(), false)),
            guard: None,
            secs: 90,
            calm: false,
        };
        let detail = if m.fstab.is_some() { tr("挂载点,写在 /etc/fstab 里", "Mount point, configured in /etc/fstab") } else { tr("挂载点,临时挂载", "Mount point, temporary mount") };
        self.ask(
            DockAsk {
                title: tr("卸载挂载", "Unmount"),
                tile: IconName::Unplug,
                name: m.mount.clone(),
                detail,
                body: tr("卸载并从 /etc/fstab 移除,不会删除里面的文件,也不会删除挂载点目录。目录正在使用时会卸载失败并提示原因,不会强制卸载", "Unmounts and removes from /etc/fstab. Files and the mount directory are not deleted. If the directory is busy, unmount will fail rather than force-unmount."),
                label: tr("卸载", "Unmount"),
                action: Action::Sys(job),
                list: Vec::new(),
            },
            cx,
        );
    }

    pub(crate) fn mount_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.page != Page::Storage {
            return None;
        }
        let editing_mount = self.dock.sys.mt.form.clone()?;
        let ins = self.dock.sys.mt.inputs.clone()?;
        let mt = &self.dock.sys.mt;
        let editing = editing_mount.is_some();
        let kind = mt.kind;
        let check = self.mount_check(cx);
        let can = check.is_ok();
        let summary = match &check {
            Ok(s) if s.persist => {
                let target = if editing { editing_mount.clone().unwrap_or_default() } else { s.mount.clone() };
                if is_en() {
                    format!("Mount at {target} and add to /etc/fstab for auto-mount on boot")
                } else {
                    format!("挂载到 {target},并写入 /etc/fstab,开机自动挂载")
                }
            }
            Ok(s) => {
                let target = if editing { editing_mount.clone().unwrap_or_default() } else { s.mount.clone() };
                if is_en() {
                    format!("Mount temporarily at {target} (will not persist after reboot)")
                } else {
                    format!("只临时挂载到 {target},重启后不会自动挂载")
                }
            }
            Err(e) => e.clone(),
        };
        // 刚打开、什么都没填时不用红字吓人
        let untouched = ins[SRC].read(cx).value().trim().is_empty() && (editing || ins[MNT].read(cx).value().trim().is_empty());
        let warn = !can && !untouched;

        // 方案 B(docs/design/spec/01-dialog.md):标签在上,类型用选项卡片,开关用复选框,高级设置原处展开
        use crate::ui::{form_check, form_field, form_pair, option_card, option_cards, text_field};
        let mut body = crate::ui::form_body();
        let src_label = match kind {
            MountKind::Local => tr("设备", "Device"),
            MountKind::Nfs => tr("NFS 共享", "NFS Share"),
            MountKind::Cifs => tr("SMB 共享", "SMB Share"),
        };
        if editing {
            let hint = if is_en() {
                format!("{}: mount point cannot be changed; unmount and remount to move", kind.label())
            } else {
                format!("{},挂载点不能改;要换目录请卸载后重新挂载", kind.label())
            };
            body = body.child(form_field(tr("挂载点", "Mount Point")).hint(hint).child(crate::ui::field_static(editing_mount.clone().unwrap_or_default(), true)));
        } else {
            let kinds = [
                (MountKind::Local, IconName::HardDrive, tr("本地磁盘", "Local Disk"), tr("服务器上的硬盘或分区", "Disk or partition on server")),
                (MountKind::Nfs, IconName::Network, "NFS", tr("Linux 常用的网络共享", "Standard Linux network share")),
                (MountKind::Cifs, IconName::FolderOpen, "SMB", tr("NAS、Windows 共享", "NAS or Windows share")),
            ];
            body = body.child(form_field(tr("类型", "Type")).child(option_cards(kinds.into_iter().enumerate().map(|(i, (k, ic, title, desc))| {
                option_card(("mt-kind", i), ic, title, desc, kind == k).on_click(cx.listener(move |this, _, window, cx| this.mount_set_kind(k, window, cx)))
            }))));
        }
        body = body.child(form_field(src_label).required().hint(kind.source_hint()).child(text_field(&ins[SRC]).mono(true)));
        if !editing {
            body = body.child(form_field(tr("挂载点", "Mount Point")).required().hint(tr("服务器上的目录,不存在会自动创建;写绝对路径", "Absolute path on server; created automatically if missing")).child(text_field(&ins[MNT]).mono(true)));
        }
        if kind == MountKind::Cifs {
            body = body.child(form_pair(
                form_field(tr("用户名", "Username")).note(tr("可不填", "Optional")).hint(if mt.had_cred { tr("用过账号,请重新填写", "Credentials were saved; please re-enter username") } else { tr("留空是匿名访问", "Leave blank for guest access") }).child(text_field(&ins[USR])),
                form_field(tr("密码", "Password")).note(tr("可不填", "Optional")).hint(if editing { tr("留空沿用以前保存的密码", "Leave blank to keep saved password") } else { tr("存在 /root 下的凭据文件,权限 600", "Stored in a mode-600 credentials file under /root") }).child(text_field(&ins[PWD])),
            ));
        }
        body = body.child(
            form_check("mt-persist", mt.persist, tr("开机自动挂载", "Auto-mount on boot"), if editing { tr("写入 /etc/fstab;关掉会去掉这一行,当前挂载保持,重启后不再挂", "Writes to /etc/fstab; unchecking removes the entry while keeping the current mount until reboot") } else { tr("写入 /etc/fstab;关掉只做临时挂载,重启后消失", "Writes to /etc/fstab; unchecking creates a temporary mount lost on reboot") }).on_click(cx.listener(|this, _, window, cx| {
                this.mount_refocus(window, cx);
                this.dock.sys.mt.persist = !this.dock.sys.mt.persist;
                cx.notify();
            })),
        );
        let adv = mt.adv;
        body = body.child(div().flex().child(crate::ui::form_more("mt-adv", adv, tr("高级选项", "Advanced options")).on_click(cx.listener(|this, _, window, cx| {
            this.mount_refocus(window, cx);
            this.dock.sys.mt.adv = !this.dock.sys.mt.adv;
            this.dock.sys.mt.pick_open = false;
            cx.notify();
        }))));
        if adv {
            let opts = self.mount_opts(cx);
            let has = |t: &str| opts.iter().any(|x| x == t);
            let fst_now = ins[FST].read(cx).value().trim().to_string();
            // 下拉:(显示, 值);当前值不在列表里时补一项
            let dropdown = |id: &'static str, ic: IconName, mut items: Vec<(String, String)>, cur: String, vers: bool, cx: &mut Context<Self>| {
                if !items.iter().any(|(_, v)| *v == cur) && !cur.is_empty() {
                    items.push((cur.clone(), cur.clone()));
                }
                let sel = items.iter().position(|(_, v)| *v == cur).unwrap_or(0);
                let vals: Vec<String> = items.iter().map(|(_, v)| v.clone()).collect();
                let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                crate::ui::select_sized(
                    crate::ui::FIELD_H,
                    id,
                    ic,
                    items.into_iter().map(|(l, _)| crate::ui::MenuItem::new(l)).collect(),
                    sel,
                    self.dock.sys.mt.pick_open,
                    move |_, cx| {
                        e1.update(cx, |h, cx| {
                            h.dock.sys.mt.pick_open = !h.dock.sys.mt.pick_open;
                            cx.notify();
                        })
                    },
                    move |i, window, cx| {
                        let v = vals[i].clone();
                        e2.update(cx, |h, cx| {
                            h.dock.sys.mt.pick_open = false;
                            if vers {
                                h.mount_opt_set("vers=", if v.is_empty() { None } else { Some(v.as_str()) }, window, cx);
                            } else {
                                h.mount_set_fstype(&v, window, cx);
                            }
                        })
                    },
                    move |_, cx| {
                        e3.update(cx, |h, cx| {
                            h.dock.sys.mt.pick_open = false;
                            cx.notify();
                        })
                    },
                    None,
                )
            };
            let s = |v: &[(&str, &str)]| v.iter().map(|(l, v)| (l.to_string(), v.to_string())).collect::<Vec<_>>();
            match kind {
                MountKind::Local => {
                    let items = s(&[(tr("自动识别", "Auto-detect"), "auto"), ("ext4", "ext4"), ("xfs", "xfs"), ("btrfs", "btrfs"), ("exFAT", "exfat"), ("NTFS", "ntfs3"), ("FAT32", "vfat")]);
                    body = body.child(form_field(tr("文件系统类型", "Filesystem Type")).hint(tr("一般选「自动识别」,让系统自己判断", "Usually choose Auto-detect to let the system decide")).child(dropdown("mt-fst", IconName::HardDrive, items, fst_now.clone(), false, cx)));
                }
                MountKind::Nfs => {
                    let cards = [("nfs", tr("自动协商", "Auto-negotiate"), tr("客户端和服务器商量版本", "Client and server negotiate version")), ("nfs4", "NFSv4", tr("服务器只支持 v4 时选", "Choose if server only supports v4"))];
                    body = body.child(form_field(tr("NFS 版本", "NFS Version")).child(option_cards(cards.into_iter().enumerate().map(|(i, (v, title, desc))| {
                        option_card(("mt-nfsv", i), IconName::Network, title, desc, fst_now == v).on_click(cx.listener(move |this, _, window, cx| this.mount_set_fstype(v, window, cx)))
                    }))));
                }
                MountKind::Cifs => {
                    let cur = opts.iter().find_map(|x| x.strip_prefix("vers=")).unwrap_or("").to_string();
                    let items = s(&[(tr("自动", "Auto"), ""), ("3.1.1", "3.1.1"), ("3.0", "3.0"), ("2.1", "2.1"), ("2.0", "2.0")]);
                    body = body.child(form_field(tr("SMB 版本", "SMB Version")).hint(tr("「自动」由系统协商;老设备连不上时试 2.1 或 2.0", "Auto lets the system negotiate; try 2.1 or 2.0 for older devices")).child(dropdown("mt-vers", IconName::FolderOpen, items, cur, true, cx)));
                }
            }
            // 挂载选项:复选框两列
            let mut checks: Vec<(&'static str, &'static str, &'static str)> = vec![("nofail", tr("不在时继续开机", "Don't block boot"), tr("设备不在也不卡住开机 · nofail", "Continue booting if missing · nofail"))];
            if kind != MountKind::Local {
                checks.push(("_netdev", tr("等网络就绪", "Wait for network"), tr("网络通了再挂载 · _netdev", "Mount after network is up · _netdev")));
            }
            checks.push(("ro", tr("只读", "Read-only"), tr("不能写入 · ro", "No writes allowed · ro")));
            if kind != MountKind::Cifs {
                checks.push(("noatime", tr("不记访问时间", "No access time"), tr("减少写入 · noatime", "Reduce disk writes · noatime")));
            }
            let mut grid = div().flex().flex_col().gap(px(14.0));
            for pair in checks.chunks(2) {
                let mut r = div().flex().flex_row().gap(px(12.0));
                for (i, (tok, title, desc)) in pair.iter().enumerate() {
                    let tok: &'static str = tok;
                    r = r.child(div().flex_1().min_w_0().child(form_check(("mt-o", i + 10 * checks.iter().position(|x| x.0 == tok).unwrap_or(0)), has(tok), *title, *desc).on_click(cx.listener(move |this, _, window, cx| this.mount_opt_toggle(tok, window, cx)))));
                }
                if pair.len() == 1 {
                    r = r.child(div().flex_1());
                }
                grid = grid.child(r);
            }
            body = body.child(form_field(tr("挂载选项", "Mount Options")).child(grid));
            // 数值参数:两个一排
            let ps = params(kind);
            let note = match kind {
                MountKind::Local => tr("给 exFAT、NTFS 这类没有属主的文件系统用,如 1000、022;不填用系统默认", "For filesystems without POSIX ownership like exFAT/NTFS (e.g. 1000, 022); leave blank for defaults"),
                MountKind::Nfs => tr("超时默认 60 秒;块大小一般不用改;不填用系统默认", "Timeout defaults to 60s; block sizes rarely need tuning; leave blank for defaults"),
                MountKind::Cifs => tr("UID / GID 是文件显示为谁的,如 1000;权限如 0664、0775;不填用系统默认", "UID/GID for file ownership (e.g. 1000); modes like 0664, 0775; leave blank for defaults"),
            };
            let mut nums = div().flex().flex_col().gap(px(12.0));
            for group in (0..ps.len()).collect::<Vec<_>>().chunks(2) {
                let a = div().flex().flex_col().gap(px(6.0)).child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(ps[group[0]].1)).child(text_field(&ins[P0 + group[0]]).mono(true));
                let b: AnyElement = match group.get(1) {
                    Some(&j) => div().flex().flex_col().gap(px(6.0)).child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(ps[j].1)).child(text_field(&ins[P0 + j]).mono(true)).into_any_element(),
                    None => div().into_any_element(),
                };
                nums = nums.child(form_pair(a, b));
            }
            body = body.child(form_field(tr("数值参数", "Numeric Parameters")).note(tr("可不填", "Optional")).hint(note).child(nums));
            // 其他没有对应开关的选项(例如已有挂载里的 uid=、dmask=):原样保留,只读显示
            let known = ["defaults", "nofail", "_netdev", "ro", "rw", "noatime"];
            let other: Vec<&String> = opts.iter().filter(|x| !known.contains(&x.as_str()) && !x.starts_with("vers=")).collect();
            if !other.is_empty() {
                body = body.child(form_field(tr("其他选项", "Other Options")).note(tr("原样保留", "Preserved as-is")).child(crate::ui::field_static(other.iter().map(|x| x.as_str()).collect::<Vec<_>>().join(","), true)));
            }
        }
        let title = crate::ui::form_head(
            if editing { tr("编辑挂载", "Edit Mount") } else { tr("挂载存储", "Mount Storage") },
            if editing { tr("先卸载再按新参数挂载,失败会自动恢复原来的挂载", "Unmounts and remounts with new options; rolls back automatically on failure") } else { tr("用服务器自带的 mount 挂载,先试挂,成功了才改 /etc/fstab", "Tests mount with the server's mount command first; updates /etc/fstab only on success") },
            cx.listener(|this, _, _, cx| {
                this.dock.sys.mt.form = None;
                cx.notify();
            }),
        );
        let body = div().id("mt-body").flex_1().min_h_0().overflow_y_scroll().child(body);
        let cancel = crate::node_form::ctl_btn("mt-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
            this.dock.sys.mt.form = None;
            cx.notify();
        }));
        let submit = crate::ui::pri_btn("mt-ok", if editing { tr("保存", "Save") } else { tr("挂载", "Mount") }, can, None).on_click(cx.listener(|this, _, _, cx| this.mount_submit(cx)));
        let left: SharedString = if untouched { tr("填好来源和挂载点就可以挂载", "Enter source and mount point to mount").into() } else { summary.into() };
        let footer = crate::ui::form_foot(Some((left, if warn { c::danger() } else { c::ghost() })), [cancel.into_any_element(), submit.into_any_element()]);
        Some(crate::ui::modal(
            "mount-dialog",
            560.0,
            cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    this.dock.sys.mt.form = None;
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" => {
                    this.mount_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [title.into_any_element(), body.into_any_element(), footer.into_any_element()],
        ))
    }
}

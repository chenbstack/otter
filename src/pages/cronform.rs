//! 计划任务的新增/编辑窗口:先选任务类型(备份数据库 / 自定义命令),再用「每天 03:00」「每隔 30 分钟」这样的控件选运行时间,
//! 不直接写 cron 表达式(自定义命令留一个「高级」入口)。
//!
//! 备份数据库:选实例、选库、选保留份数;脚本生成在服务器上(`dbinst::sched_script`),cron 行用行尾注释记录选择,见 `docs/modules/pages.md`。
//! 备份任务一律以 root 运行:脚本放 `/opt/otter/databases/bin/`,计划写 `/etc/cron.d/otter-db-backup-<容器>-<编号>`;需要登录用户能 sudo(免密或节点里保存了密码)。

use super::logpane::{drawer_close, drawer_head, drawer_width};
use std::time::Instant;

use gpui_kit::component::input::InputState;
use gpui_kit::component::Sizable as _;

use super::super::*;
use crate::crontasks::{self, PruneOpts};
use crate::dbinst::{self, DbInstance};
use crate::i18n::{is_en, tr};
use crate::sysops::{self, Freq, FreqKind, Job, Kind};

#[derive(Clone, Copy, PartialEq, Default)]
pub(crate) enum TaskType {
    #[default]
    Backup,
    /// Docker 清理
    Prune,
    /// 网站模块装的证书续期(只能改时间,不能新建)
    Cert,
    Custom,
}

/// 表单状态(输入框之外的部分)
#[derive(Default)]
pub(crate) struct CronUi {
    ty: TaskType,
    freq: Freq,
    /// 直接写 cron 表达式
    advanced: bool,
    /// 备份的数据库容器
    inst: Option<String>,
    /// 选中的库
    dbs: Vec<String>,
    /// 实例里读到的库(只含能定时备份的):Ok(库名) / Err(原因)
    all: Option<Result<Vec<String>, String>>,
    /// 库名不合规(含 `-` 之类)而没列出的个数
    skipped: usize,
    /// 正在读库列表的请求标记
    loading: Option<String>,
    keep: u32,
    /// 备份完成后上传到的备份存储
    store: Option<i64>,
    /// 任务编号:新建时生成,编辑沿用;旧版本建的任务没有编号,保存时补一个
    id: String,
    /// 编辑的是 `/etc/cron.d` 里的任务(root 装的)
    file: Option<String>,
    /// 编辑的是别的软件写在系统 cron 文件里的一行:(文件, 原整行, 用户字段)
    sys: Option<(String, String, String)>,
    /// Docker 清理的选项
    prune: PruneOpts,
    /// 开着的下拉
    pick: Option<&'static str>,
}

const PRUNE_DAYS: [u32; 5] = [0, 1, 3, 7, 30];
const KEEPS: [u32; 4] = [3, 7, 14, 30];
const MIN_EVERY: [u32; 5] = [1, 5, 10, 15, 30];
const HOUR_EVERY: [u32; 7] = [1, 2, 3, 4, 6, 8, 12];
/// 周几的显示顺序(周一在前)和 cron 里的编号
const WEEK: [(&str, &str, u32); 7] = [
    ("周一", "Mon", 1),
    ("周二", "Tue", 2),
    ("周三", "Wed", 3),
    ("周四", "Thu", 4),
    ("周五", "Fri", 5),
    ("周六", "Sat", 6),
    ("周日", "Sun", 0),
];
const FREQS: [(&str, &str, FreqKind); 6] = [
    ("每隔几分钟", "Every N minutes", FreqKind::Minutes),
    ("每隔几小时", "Every N hours", FreqKind::Hours),
    ("每天", "Daily", FreqKind::Daily),
    ("每周", "Weekly", FreqKind::Weekly),
    ("每月", "Monthly", FreqKind::Monthly),
    ("开机时", "On reboot", FreqKind::Reboot),
];

/// 新任务编号:取当前时间的低位,6 位字母数字
fn new_task_id() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0) as u64;
    format!("{:06x}", (n ^ (n >> 24)) & 0xff_ffff)
}

fn hhmm(h: u32, m: u32) -> String {
    format!("{h:02}:{m:02}")
}

impl Home {
    /// 能定时备份的数据库实例(不含 Redis)
    fn cron_insts(&self) -> Vec<DbInstance> {
        dbinst::detect(&self.dock.snap.containers).into_iter().filter(|d| d.kind.backup_ext().is_some()).collect()
    }

    fn cron_inst(&self) -> Option<DbInstance> {
        let name = self.dock.sys.cf.inst.as_deref()?;
        self.cron_insts().into_iter().find(|d| d.container.name == name)
    }

    /// 打开新增/编辑表单(`line` 是要改的那一行;`sched`、`cmd` 是它现有的内容)
    pub(super) fn cron_open(&mut self, line: Option<usize>, sched: &str, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.sys.cron_inputs.is_none() {
            let v = ["*/5 * * * *", "/usr/local/bin/backup.sh", "03:00", "1"]
                .iter()
                .map(|ph| {
                    let e = cx.new(|cx| InputState::new(window, cx).placeholder(*ph));
                    cx.observe(&e, |_, _, cx| cx.notify()).detach();
                    e
                })
                .collect();
            self.dock.sys.cron_inputs = Some(v);
        }
        if self.dock.sys.cron_cmd.is_none() {
            let e = cx.new(|cx| gpui_kit::component::input::TextareaState::new(window, cx).placeholder("/usr/local/bin/backup.sh").rows(4));
            cx.observe(&e, |_, _, cx| cx.notify()).detach();
            self.dock.sys.cron_cmd = Some(e);
        }
        let insts = self.cron_insts();
        let mut cf = CronUi { keep: 7, id: new_task_id(), ..Default::default() };
        let task = dbinst::parse_sched(cmd).filter(|t| insts.iter().any(|d| d.container.name == t.ctr));
        let ptask = crontasks::parse_prune(cmd);
        let other = ptask.is_some();
        if let Some(t) = &ptask {
            cf.ty = TaskType::Prune;
            cf.prune = t.opts;
            cf.id = t.id.clone();
        }
        match &task {
            _ if other => {}
            Some(t) => {
                cf.ty = TaskType::Backup;
                cf.inst = Some(t.ctr.clone());
                cf.dbs = t.dbs.clone();
                cf.keep = t.keep;
                cf.store = t.store;
                if !t.id.is_empty() {
                    cf.id = t.id.clone();
                }
            }
            None if line.is_some() || !cmd.is_empty() => cf.ty = TaskType::Custom,
            None if insts.is_empty() => cf.ty = TaskType::Prune,
            None => {
                cf.ty = TaskType::Backup;
                cf.inst = insts.first().map(|d| d.container.name.clone());
            }
        }
        match Freq::from_cron(sched) {
            Some(f) => cf.freq = f,
            None if !sched.is_empty() => cf.advanced = true,
            None => {}
        }
        let freq = cf.freq;
        let (adv, cmd_text) = (if cf.advanced { sched.to_string() } else { String::new() }, if task.is_some() || other { String::new() } else { cmd.to_string() });
        self.dock.sys.cf = cf;
        if let Some(ins) = &self.dock.sys.cron_inputs {
            ins[0].update(cx, |s, cx| s.set_value(&adv, window, cx));
            if let Some(e) = &self.dock.sys.cron_cmd {
                e.update(cx, |s, cx| s.set_value(&cmd_text, window, cx));
            }
            ins[2].update(cx, |s, cx| s.set_value(&hhmm(freq.hour, freq.minute), window, cx));
            ins[3].update(cx, |s, cx| s.set_value(&freq.day.to_string(), window, cx));
        }
        self.dock.sys.cron_form = Some(line);
        cx.notify();
    }

    /// 编辑 `/etc/cron.d` 里 root 装的备份任务
    pub(super) fn cron_open_file(&mut self, file: &str, sched: &str, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.cron_open(None, sched, cmd, window, cx);
        let cf = &mut self.dock.sys.cf;
        cf.file = Some(file.to_string());
        if crontasks::is_cert_renew(file, cmd) {
            cf.ty = TaskType::Cert;
            cf.advanced = false;
            cf.freq.kind = FreqKind::Daily;
            let ins = self.dock.sys.cron_inputs.clone();
            if let (Some((h, m)), Some(ins)) = (sched.split_whitespace().collect::<Vec<_>>().get(..2).and_then(|v| Some((v[1].parse::<u32>().ok()?, v[0].parse::<u32>().ok()?))), ins) {
                self.dock.sys.cf.freq.hour = h;
                self.dock.sys.cf.freq.minute = m;
                ins[2].update(cx, |s, cx| s.set_value(&hhmm(h, m), window, cx));
            }
        }
    }

    /// 编辑系统 cron 文件里别的软件写的任务:只能当「自定义命令」改,保存时按原整行替换,用户字段保留
    pub(super) fn cron_open_sys(&mut self, file: &str, raw: &str, user: &str, sched: &str, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.cron_open(None, sched, cmd, window, cx);
        let cf = &mut self.dock.sys.cf;
        cf.ty = TaskType::Custom;
        cf.sys = Some((file.to_string(), raw.to_string(), user.to_string()));
        if let Some(e) = &self.dock.sys.cron_cmd {
            e.update(cx, |s, cx| s.set_value(cmd, window, cx));
        }
    }

    fn cron_notice(&mut self, msg: &'static str, cx: &mut Context<Self>) {
        self.dock.notice = Some((msg.into(), Instant::now()));
        cx.notify();
    }

    /// 备份类型:选好实例后读库列表(每次渲染前调用,收结果、发请求)
    pub(super) fn cron_pump(&mut self) {
        if self.dock.sys.cron_form.is_none() || self.dock.sys.cf.ty != TaskType::Backup {
            return;
        }
        let Some(inst) = self.cron_inst() else { return };
        let tag = format!("cron:dbs:{}", inst.container.name);
        if self.dock.sys.cf.loading.as_deref() == Some(&tag) {
            if let Some(r) = self.sys_docker().and_then(|d| d.db_take(&tag)) {
                let cf = &mut self.dock.sys.cf;
                cf.loading = None;
                cf.all = Some(r.map(|o| {
                    let rows = dbinst::parse_dbs(inst.kind, &o);
                    let usable: Vec<String> = rows.iter().filter(|r| !r.system && dbinst::valid_ident(&r.name)).map(|r| r.name.clone()).collect();
                    cf.skipped = rows.iter().filter(|r| !r.system).count() - usable.len();
                    usable
                }));
            }
            return;
        }
        if self.dock.sys.cf.all.is_none() && self.dock.sys.cf.loading.is_none() {
            if !inst.container.running() {
                self.dock.sys.cf.all = Some(Err(tr("这个数据库容器没有在运行,读不了库列表", "Database container is not running; cannot list databases").into()));
                return;
            }
            if let Some(d) = self.sys_docker() {
                d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(inst.kind.list_dbs_sql().to_string()));
                self.dock.sys.cf.loading = Some(tag);
            }
        }
    }

    /// 打开运行日志抽屉
    pub(super) fn cron_log_open(&mut self, name: &str, path: &str) {
        crate::logs::push(
            crate::logs::Level::Info,
            tr("计划任务", "Cron Jobs"),
            if is_en() { format!("Viewing log for {name}") } else { format!("查看{name}的运行日志") },
        );
        self.dock.sys.cron_log = Some((name.to_string(), path.to_string()));
        self.dock.sys.cron_logs.reset();
    }

    pub(super) fn cron_log_loaded(&mut self, res: Result<String, String>) {
        let sys = &mut self.dock.sys;
        if sys.cron_log_pending.take() != sys.cron_log.as_ref().map(|(_, p)| p.clone()) {
            // 换过任务:丢掉旧结果,马上读现在这份
            sys.cron_logs.reset();
            return;
        }
        sys.cron_logs.got(res.map(|t| t.lines().map(String::from).collect()));
    }

    /// 日志抽屉开着、需要靠重绘来触发下一次读取
    pub(super) fn cron_log_due(&self) -> bool {
        self.page == Page::Cron && !self.demo && self.dock.sys.cron_log.is_some() && self.dock.sys.cron_logs.wants_redraw()
    }

    fn cron_log_close(&mut self, cx: &mut Context<Self>) {
        self.dock.sys.cron_log = None;
        cx.notify();
    }

    /// 运行日志抽屉:和容器日志、网站日志同一套(`logpane`)
    pub(crate) fn cron_log_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.page != Page::Cron {
            return None;
        }
        let (name, path) = self.dock.sys.cron_log.clone()?;
        if self.demo {
            if self.dock.sys.cron_logs.lines.is_none() {
                self.dock.sys.cron_logs.got(Ok((1..=12)
                    .map(|d| {
                        if is_en() {
                            format!("2026-11-{d:02} 03:00:04 Backup shop completed, 12.4 MB")
                        } else {
                            format!("2026-11-{d:02} 03:00:04 备份 shop 完成,12.4 MB")
                        }
                    })
                    .collect()));
            }
        } else if self.dock.sys.cron_logs.due() {
            // 文件还没有(任务没跑过)就什么都不输出,界面显示「还没有日志」
            let n = self.dock.sys.cron_logs.tail();
            let script = format!("f='{path}'; [ ! -f \"$f\" ] || tail -n {n} \"$f\"");
            self.dock.sys.cron_logs.sent();
            self.dock.sys.cron_log_pending = Some(path.clone());
            self.sys_ask(Kind::CronLog, &script, true);
        }
        self.dock.sys.cron_logs.sync(window, cx);
        let sub = div().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(path));
        let close = drawer_close("cron-log-close").on_click(cx.listener(|this, _, _, cx| this.cron_log_close(cx)));
        let head = drawer_head(IconName::ScrollText, name, sub, [], close);
        let body = self.log_pane("cron-log", &self.dock.sys.cron_logs, |h| &mut h.dock.sys.cron_logs, tr("任务还没有运行记录", "No run logs yet"), cx);
        Some(crate::ui::drawer("cron-log-drawer", drawer_width(window), true, cx.listener(|this, _, _, cx| this.cron_log_close(cx)), [head.into_any_element(), body]).on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.cron_log_close(cx);
                cx.stop_propagation();
            }
        })))
    }

    /// 命令框里的内容:每行去掉首尾空白,空行丢掉,多行按顺序用 `; ` 连成一行(crontab 一行只能放一条)
    fn cron_cmd_text(&self, cx: &App) -> String {
        let Some(e) = &self.dock.sys.cron_cmd else { return String::new() };
        e.read(cx).value().lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ")
    }

    /// 表单里选的运行时间:cron 表达式
    fn cron_sched(&self, cx: &App) -> Result<String, String> {
        let ins = self.dock.sys.cron_inputs.as_ref().ok_or("")?;
        let cf = &self.dock.sys.cf;
        if cf.advanced {
            let s = ins[0].read(cx).value().split_whitespace().collect::<Vec<_>>().join(" ");
            return if s.is_empty() {
                Err(tr("还没有填计划", "Schedule is required").into())
            } else if sysops::valid_schedule(&s) {
                Ok(s)
            } else {
                Err(tr("还不是合法的计划:要 5 段(分 时 日 月 周),或 @daily 这样的简写", "Invalid schedule: use 5 fields (min hour day month weekday) or a macro like @daily").into())
            };
        }
        let mut f = cf.freq;
        if matches!(f.kind, FreqKind::Daily | FreqKind::Weekly | FreqKind::Monthly) {
            let (h, m) = sysops::parse_hhmm(&ins[2].read(cx).value()).ok_or_else(|| tr("时间要写成 03:00 这样(24 小时制)", "Time must be in 24-hour format like 03:00").to_string())?;
            (f.hour, f.minute) = (h, m);
        }
        if f.kind == FreqKind::Monthly {
            f.day = ins[3].read(cx).value().trim().parse().map_err(|_| tr("每月几号要填数字", "Day of month must be a number").to_string())?;
        }
        if f.kind == FreqKind::Weekly && f.weekdays & 0x7f == 0 {
            return Err(tr("至少选一个星期几", "Select at least one weekday").into());
        }
        f.to_cron().ok_or_else(|| tr("运行时间不合法", "Invalid schedule").to_string())
    }

    fn cron_submit(&mut self, cx: &mut Context<Self>) {
        let (Some(line), Some(ins)) = (self.dock.sys.cron_form, self.dock.sys.cron_inputs.clone()) else { return };
        let sched = match self.cron_sched(cx) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                return cx.notify();
            }
        };
        let reload = Some((Kind::Cron, sysops::CRON_SCRIPT.to_string(), false));
        match self.dock.sys.cf.ty {
            TaskType::Cert => {
                let Some((h, m)) = sched.split_whitespace().collect::<Vec<_>>().get(..2).and_then(|v| Some((v[1].parse::<u32>().ok()?, v[0].parse::<u32>().ok()?))) else {
                    return self.cron_notice(tr("续期只能设成每天固定时间", "Renewal must be scheduled at a fixed daily time"), cx);
                };
                let job = Job { label: tr("修改证书续期时间", "Update cert renewal schedule").into(), target: "crontab".into(), script: crate::web::cron_script(m, h), root: true, input: None, reload, guard: None, secs: 0, calm: false };
                self.dock.sys.cron_form = None;
                return self.sys_run(job, cx);
            }
            TaskType::Prune => {
                let cf = &self.dock.sys.cf;
                let id = cf.id.clone();
                let script = crontasks::prune_script(&cf.prune).and_then(|body| crontasks::install(&format!("prune-{id}.sh"), &body, &crontasks::prune_crond(&id), &sched, &crontasks::prune_cmd("@@BIN@@", &id, &cf.prune)));
                match script {
                    Ok(script) => {
                        let job = Job { label: tr("保存计划任务", "Save cron job").into(), target: "crontab".into(), script, root: true, input: None, reload, guard: None, secs: 0, calm: false };
                        self.dock.sys.cron_form = None;
                        self.dock.sys.cron_row = None;
                        self.sys_run(job, cx);
                    }
                    Err(e) => {
                        self.dock.notice = Some((e.into(), Instant::now()));
                        cx.notify();
                    }
                }
                return;
            }
            _ => {}
        }
        let Some(Ok(info)) = &self.dock.sys.cron else { return };
        if self.dock.sys.cf.ty == TaskType::Custom {
            let cmd = self.cron_cmd_text(cx);
            if cmd.is_empty() {
                return self.cron_notice(tr("命令不能为空", "Command cannot be empty"), cx);
            }
            if let Some((file, raw, user)) = self.dock.sys.cf.sys.clone() {
                let Some(job) = sysops::cron_file_replace_job(tr("修改任务", "Edit job"), &file, &raw, &format!("{sched} {user} {cmd}")) else { return self.cron_notice(tr("这个文件不能改", "This file cannot be modified"), cx) };
                self.dock.sys.cron_form = None;
                return self.sys_run(job, cx);
            }
            let text = sysops::crontab_replace(&info.user_text, line, Some(&format!("{sched} {cmd}")));
            self.dock.sys.cron_form = None;
            return self.cron_write(if line.is_some() { tr("修改任务", "Edit job") } else { tr("添加任务", "Add job") }, text, cx);
        }
        // 备份数据库
        let Some(inst) = self.cron_inst() else { return self.cron_notice(tr("先选一个数据库实例", "Select a database instance first"), cx) };
        let cf = &self.dock.sys.cf;
        let order = cf.all.as_ref().and_then(|r| r.as_ref().ok());
        let mut dbs: Vec<String> = match order {
            Some(all) => all.iter().filter(|d| cf.dbs.contains(d)).cloned().collect(),
            None => cf.dbs.clone(),
        };
        // 已选但这次没读到的(库被删了)不留
        dbs.dedup();
        if dbs.is_empty() {
            return self.cron_notice(tr("至少选一个要备份的库", "Select at least one database to back up"), cx);
        }
        let (ctr, keep, id, store) = (inst.container.name.clone(), cf.keep, cf.id.clone(), cf.store.filter(|sid| self.bstores.iter().any(|r| r.id == *sid)));
        let remote = match store.map(|sid| self.bs_remote(sid, inst.kind, &ctr)).transpose() {
            Ok(r) => r,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                return cx.notify();
            }
        };
        let body = match inst.kind.sched_script(&ctr, &id, &dbs, keep, remote.as_ref()) {
            Ok(b) => b,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                return cx.notify();
            }
        };
        // 备份任务一律以 root 运行、装在 /opt/otter 和 /etc/cron.d:不受登录用户的 docker 权限影响,脚本和备份都在 /opt/otter 下
        let cmd = dbinst::sched_cmd("@@BIN@@", &ctr, &id, &dbs, keep, store);
        let mut script = match dbinst::sched_install_root(&ctr, &id, &body, &sched, &cmd) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                return cx.notify();
            }
        };
        // 旧版本(没有编号)的 cron.d 任务改了之后换了文件名:旧文件删掉,免得重复执行
        if let Some(old) = cf.file.as_ref().filter(|f| **f != dbinst::sched_crond_file(&ctr, &id) && !f.contains(['\'', '\n'])) {
            script.push_str(&format!("rm -f '{old}'\n"));
        }
        let job = Job { label: tr("保存备份任务", "Save backup job").into(), target: "crontab".into(), script, root: true, input: None, reload, guard: None, secs: 0, calm: false };
        // 旧版本装在登录用户 crontab 里的任务:迁到 root 之后,把那一行从用户 crontab 里删掉
        let migrate = line.map(|l| sysops::crontab_replace(&info.user_text, Some(l), None));
        self.dock.sys.cron_form = None;
        self.dock.sys.cron_row = None;
        // 选了备份存储:先把 helper 和凭据配到这台服务器上,配好再装任务(App 不在线时 cron 也能上传)
        if let Some(row) = store.and_then(|sid| self.bstores.iter().find(|r| r.id == sid).cloned()) {
            match self.ensure_start(row, None, false) {
                Ok(e) => {
                    self.dock.sys.cron_ens = Some((e, job, migrate));
                    self.dock.notice = Some((tr("正在配置备份存储…", "Configuring backup storage…").into(), Instant::now()));
                }
                Err(m) => self.dock.notice = Some((m.into(), Instant::now())),
            }
            return cx.notify();
        }
        self.sys_run(job, cx);
        if let Some(text) = migrate {
            self.cron_write(tr("迁移旧备份任务", "Migrate legacy backup job"), text, cx);
        }
    }

    /// 每次渲染前:备份存储配好了就装定时任务
    pub(crate) fn cron_ens_pump(&mut self, cx: &mut Context<Self>) {
        let Some((mut e, job, migrate)) = self.dock.sys.cron_ens.take() else { return };
        match self.ensure_step(&mut e) {
            None => self.dock.sys.cron_ens = Some((e, job, migrate)),
            Some(Ok(_)) => {
                self.sys_run(job, cx);
                if let Some(text) = migrate {
                    self.cron_write(tr("迁移旧备份任务", "Migrate legacy backup job"), text, cx);
                }
            }
            Some(Err(m)) => {
                let msg = if is_en() { format!("Failed to configure backup storage; job not saved: {m}") } else { format!("备份存储配置失败,任务没有保存:{m}") };
                self.dock.notice = Some((msg.into(), Instant::now()));
                cx.notify();
            }
        }
    }

    pub(super) fn cron_write(&mut self, label: &str, text: String, cx: &mut Context<Self>) {
        self.dock.sys.cron_row = None;
        let j = Job { label: label.into(), target: "crontab".into(), script: "crontab -".into(), root: false, input: Some(text), reload: Some((Kind::Cron, sysops::CRON_SCRIPT.to_string(), false)), guard: None, secs: 0, calm: false };
        self.sys_run(j, cx);
    }

    fn cron_pick_inst(&mut self, name: String, cx: &mut Context<Self>) {
        if self.dock.sys.cf.inst.as_deref() == Some(&name) {
            return;
        }
        let cf = &mut self.dock.sys.cf;
        cf.inst = Some(name);
        cf.all = None;
        cf.loading = None;
        cf.dbs.clear();
        cf.skipped = 0;
        cx.notify();
    }

    /// 新增/编辑计划任务的窗口(没打开时是 None)
    pub(crate) fn cron_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if self.page != Page::Cron {
            return None;
        }
        let line = self.dock.sys.cron_form?;
        let ins = self.dock.sys.cron_inputs.clone()?;
        let cf = &self.dock.sys;
        let cf = &cf.cf;
        let editing = line.is_some() || cf.file.is_some() || cf.sys.is_some();
        let insts = self.cron_insts();
        let sched = self.cron_sched(cx);
        let backup = cf.ty == TaskType::Backup;
        let inst = self.cron_inst();

        // 能不能保存 + 底部那句话
        let meaning = |s: &str| {
            let d = sysops::describe(s);
            if is_en() { format!("Schedule: {d}") } else { format!("含义:{d}") }
        };
        let (can, summary, is_hint): (bool, String, bool) = if matches!(cf.ty, TaskType::Prune) {
            match (&sched, cf.prune.any()) {
                (Err(e), _) => (false, e.clone(), false),
                (_, false) => (false, tr("至少选一项要清理的内容", "Select at least one item to prune").into(), false),
                (Ok(s), _) => {
                    let (d, p) = (sysops::describe(s), cf.prune.describe());
                    (true, if is_en() { format!("{d}, prune {p}") } else { format!("{d},清理{p}") }, false)
                }
            }
        } else if cf.ty == TaskType::Cert {
            match &sched {
                Ok(s) => (true, meaning(s), true),
                Err(e) => (false, e.clone(), false),
            }
        } else if backup {
            if inst.is_none() {
                (false, if insts.is_empty() { tr("这台服务器上没有找到 PostgreSQL、MySQL、MariaDB 容器", "No PostgreSQL, MySQL, or MariaDB containers found on this server").into() } else { tr("先选一个数据库实例", "Select a database instance first").into() }, false)
            } else if cf.dbs.is_empty() {
                (false, tr("至少选一个要备份的库", "Select at least one database to back up").into(), false)
            } else {
                match &sched {
                    Ok(s) => {
                        let d = sysops::describe(s);
                        let msg = if is_en() { format!("{d}, back up {} DB(s), keep {}", cf.dbs.len(), cf.keep) } else { format!("{d},备份 {} 个库,保留 {} 份", cf.dbs.len(), cf.keep) };
                        (true, msg, false)
                    }
                    Err(e) => (false, e.clone(), false),
                }
            }
        } else {
            match &sched {
                Ok(s) if self.cron_cmd_text(cx).is_empty() => (false, meaning(s), true),
                Ok(s) => (true, meaning(s), true),
                Err(e) => (false, e.clone(), false),
            }
        };
        let warn = !can && !summary.is_empty() && !is_hint;

        let close = |this: &mut Home, cx: &mut Context<Home>| {
            this.dock.sys.cron_form = None;
            this.dock.sys.cf.pick = None;
            cx.notify();
        };
        use crate::ui::{field_static, form_check, form_field, form_link, form_pair, option_card, option_cards, text_field};
        let ghost = |s: SharedString| div().text_size(px(t::TYPE_BODY)).text_color(c::ghost()).child(s);
        // 两列复选框
        let grid = |items: Vec<AnyElement>| {
            let mut g = div().flex().flex_col().gap(px(14.0));
            let mut it = items.into_iter();
            while let Some(a) = it.next() {
                let b = it.next();
                g = g.child(div().flex().flex_row().gap(px(12.0)).child(div().flex_1().min_w_0().child(a)).child(div().flex_1().min_w_0().children(b)));
            }
            g
        };
        let mut body = crate::ui::form_body();

        // ---- 任务类型 ----
        if cf.ty == TaskType::Cert {
            // 和新建时同一种选项卡片;类型固定,只有一张
            let desc = if is_en() {
                format!("Checks site certs and auto-renews those expiring within {} days", crate::web::RENEW_DAYS)
            } else {
                format!("检查网站证书,不到 {} 天到期的自动续期", crate::web::RENEW_DAYS)
            };
            let card = option_card("cron-ty-cert", IconName::ShieldCheck, tr("证书续期", "Cert Renewal"), desc, true).cursor_default();
            body = body.child(form_field(tr("任务类型", "Task Type")).hint(tr("由网站模块安装,这里只能改每天检查的时间", "Installed by Websites module; only the daily check time can be changed here")).child(option_cards([card])));
        } else {
            let types = [
                (TaskType::Backup, IconName::DatabaseBackup, tr("备份数据库", "Database Backup"), tr("定时导出,保留最近几份", "Scheduled dumps, keeping recent copies")),
                (TaskType::Prune, IconName::BrushCleaning, tr("Docker 清理", "Docker Prune"), tr("清掉不用的镜像和缓存", "Remove unused images and cache")),
                (TaskType::Custom, IconName::SquareTerminal, tr("自定义命令", "Custom Command"), tr("写进登录用户的 crontab", "Written to the login user's crontab")),
            ];
            body = body.child(form_field(tr("任务类型", "Task Type")).child(option_cards(types.into_iter().enumerate().map(|(i, (ty, ic, title, desc))| {
                option_card(("cron-ty", i), ic, title, desc, cf.ty == ty).on_click(cx.listener(move |this, _, _, cx| {
                    this.dock.sys.cf.ty = ty;
                    this.dock.sys.cf.pick = None;
                    if ty == TaskType::Backup && this.dock.sys.cf.inst.is_none() {
                        this.dock.sys.cf.inst = this.cron_insts().first().map(|d| d.container.name.clone());
                    }
                    cx.notify();
                }))
            }))));
        }

        // ---- 类型专属 ----
        if backup {
            let inst_el: AnyElement = if insts.is_empty() {
                field_static(tr("没有找到可备份的数据库容器", "No supported database containers found"), false).into_any_element()
            } else {
                let labels = insts.iter().map(|d| format!("{} · {}", d.container.name, d.kind.label())).collect();
                let sel = insts.iter().position(|d| cf.inst.as_deref() == Some(&d.container.name)).unwrap_or(0);
                self.cron_select("cron-inst", IconName::Database, labels, sel, |h, i, cx| {
                    if let Some(d) = h.cron_insts().get(i) {
                        h.cron_pick_inst(d.container.name.clone(), cx);
                    }
                }, cx)
                .into_any_element()
            };
            body = body.child(form_field(tr("数据库实例", "Database Instance")).required().hint(if insts.is_empty() { tr("支持 PostgreSQL、MySQL、MariaDB 容器", "Supports PostgreSQL, MySQL, and MariaDB containers") } else { "" }).child(inst_el));

            let mut dbs_field = form_field(tr("备份哪些库", "Databases")).required();
            // 选择框一直显示:读取中框尾转圈,读不到时原因写在占位或框下方
            let (all, loading, placeholder, error): (Vec<String>, bool, &'static str, Option<String>) = match (&cf.all, &inst) {
                (_, None) => (Vec::new(), false, tr("先选实例", "Select an instance first"), None),
                (None, _) => (Vec::new(), true, tr("正在读取库列表…", "Loading databases…"), None),
                (Some(Err(e)), _) => (Vec::new(), false, tr("读不到库列表", "Failed to list databases"), Some(e.clone())),
                (Some(Ok(all)), _) if all.is_empty() => (Vec::new(), false, tr("这个实例里还没有可备份的库", "No backupable databases in this instance"), None),
                (Some(Ok(all)), _) => (all.clone(), false, tr("选择要备份的库", "Select databases to back up"), None),
            };
            let checked: Vec<usize> = all.iter().enumerate().filter(|(_, d)| cf.dbs.contains(d)).map(|(i, _)| i).collect();
            // 标签右侧:已选计数 + 全选 / 清空(用不上的那个不显示)
            if !all.is_empty() {
                let every = all.clone();
                dbs_field = dbs_field.action(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(if is_en() { format!("Selected {} / {}", checked.len(), all.len()) } else { format!("已选 {} / {}", checked.len(), all.len()) })))
                        .when(checked.len() < all.len(), |d| {
                            d.child(form_link("cron-db-all", None, tr("全选", "Select All")).on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.sys.cf.dbs = every.clone();
                                cx.notify();
                            })))
                        })
                        .when(!checked.is_empty(), |d| {
                            d.child(form_link("cron-db-none", None, tr("清空", "Clear")).on_click(cx.listener(|this, _, _, cx| {
                                this.dock.sys.cf.dbs.clear();
                                cx.notify();
                            })))
                        }),
                );
            }
            let select = self.cron_multi_select("cron-db", IconName::Database, all, checked, placeholder, loading, |h, i| {
                let cf = &mut h.dock.sys.cf;
                let Some(Ok(all)) = &cf.all else { return };
                let Some(name) = all.get(i).cloned() else { return };
                match cf.dbs.iter().position(|x| *x == name) {
                    Some(p) => {
                        cf.dbs.remove(p);
                    }
                    None => cf.dbs.push(name),
                }
            }, cx);
            let dbs_body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(select)
                .when_some(error, |d, e| d.child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::warn()).child(SharedString::from(e))));
            // 说明行一直占着:读完才冒出来的话,窗口高度会跳
            let skipped = cf.skipped;
            let skip_hint = if skipped > 0 {
                if is_en() { format!("{skipped} other DB(s) contain special chars (e.g. -) and cannot be scheduled") } else { format!("另有 {skipped} 个库的名字含特殊字符(如 -),不能定时备份") }
            } else {
                tr("名字含特殊字符(如 -)的库不能定时备份", "Databases with special characters (e.g. -) cannot be scheduled").to_string()
            };
            body = body.child(dbs_field.hint(skip_hint).child(dbs_body));

            let keeps: Vec<u32> = KEEPS.iter().copied().chain((!KEEPS.contains(&cf.keep)).then_some(cf.keep)).collect();
            let sel = keeps.iter().position(|n| *n == cf.keep).unwrap_or(0);
            let keep_el = self.cron_select("cron-keep", IconName::Archive, keeps.iter().map(|n| if is_en() { format!("{n} copies") } else { format!("{n} 份") }).collect(), sel, move |h, i, _| h.dock.sys.cf.keep = keeps[i], cx);
            let keep_f = form_field(tr("保留份数", "Retention")).hint(tr("只清理这个任务自己的旧备份,手动备份不删", "Only prunes old backups from this job; manual backups are kept")).child(keep_el);
            if self.bstores.is_empty() {
                body = body.child(form_pair(keep_f, div()));
            } else {
                let mut opts: Vec<(Option<i64>, String)> = vec![(None, tr("只留在服务器", "Server only").into())];
                opts.extend(self.bstores.iter().map(|r| (Some(r.id), r.name.clone())));
                let sel = opts.iter().position(|(sid, _)| *sid == cf.store).unwrap_or(0);
                let ids: Vec<Option<i64>> = opts.iter().map(|(sid, _)| *sid).collect();
                let st_el = self.cron_select("cron-store", IconName::CloudUpload, opts.into_iter().map(|(_, n)| n).collect(), sel, move |h, i, _| h.dock.sys.cf.store = ids[i], cx);
                body = body.child(form_pair(keep_f, form_field(tr("上传到", "Upload To")).hint(tr("由服务器上传,App 不在线也能传", "Uploaded directly by the server even when the app is closed")).child(st_el)));
            }
        } else if cf.ty == TaskType::Prune {
            let o = cf.prune;
            let opts: [(&str, &str, bool, fn(&mut PruneOpts)); 5] = [
                (tr("悬空镜像", "Dangling images"), tr("没有标签的旧镜像层", "Untagged old image layers"), o.dangling, |o| o.dangling = !o.dangling),
                (tr("已停止的容器", "Stopped containers"), tr("停着的容器连同可写层", "Exited containers and their writable layers"), o.containers, |o| o.containers = !o.containers),
                (tr("未使用的网络", "Unused networks"), tr("没有容器连接的网络", "Networks with no connected containers"), o.networks, |o| o.networks = !o.networks),
                (tr("构建缓存", "Build cache"), tr("docker build 留下的缓存", "Cache left by docker build"), o.builder, |o| o.builder = !o.builder),
                (tr("所有未使用的镜像", "All unused images"), tr("下次启动要重新拉取", "Will need to be re-pulled next time"), o.all_images, |o| o.all_images = !o.all_images),
            ];
            let checks = opts
                .into_iter()
                .enumerate()
                .map(|(i, (title, desc, on, f))| {
                    form_check(("cron-prune", i), on, title, desc)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            f(&mut this.dock.sys.cf.prune);
                            cx.notify();
                        }))
                        .into_any_element()
                })
                .collect();
            body = body.child(form_field(tr("清理什么", "What to Prune")).required().hint(tr("不清理存储卷:里面是数据,请到「存储卷」页手动处理", "Volumes are never pruned automatically; manage them in the Volumes page")).child(grid(checks)));
            let sel = PRUNE_DAYS.iter().position(|n| *n == o.days).unwrap_or(0);
            let days_el = self.cron_select("cron-pdays", IconName::CalendarClock, PRUNE_DAYS.iter().map(|n| if *n == 0 { tr("不限", "Any age").to_string() } else if is_en() { format!("Older than {n}d") } else { format!("{n} 天以前") }).collect(), sel, |h, i, _| h.dock.sys.cf.prune.days = PRUNE_DAYS[i], cx);
            body = body.child(form_pair(form_field(tr("只清理多久以前的", "Minimum Age")).hint(tr("刚更新留下的旧镜像先留几天,方便回退", "Keep recently replaced images for a few days for easy rollback")).child(days_el), div()));
        } else if cf.ty == TaskType::Custom {
            let area = div()
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .px(px(4.0))
                .py(px(4.0))
                .font_family(MONO)
                .text_size(px(t::TYPE_CONTROL))
                .children(self.dock.sys.cron_cmd.as_ref().map(|e| gpui_kit::component::input::Textarea::new(e).appearance(false).with_size(px(12.0 / 0.875))));
            body = body.child(form_field(tr("命令", "Command")).required().hint(tr("可以分多行写,每行一条,保存时按顺序用分号连起来;用登录用户的身份执行,路径写绝对路径更稳妥", "Multiple lines are joined with semicolons; runs as the login user — prefer absolute paths")).child(area));
        }

        // ---- 运行时间 ----
        let time_f = || form_field(tr("时间", "Time")).child(text_field(&ins[2]).mono(true));
        if cf.ty == TaskType::Cert {
            body = body.child(form_pair(form_field(tr("运行频率", "Frequency")).child(field_static(tr("每天", "Daily"), false)), time_f()));
        } else {
            // 切换「直接写 cron」:切过去时把当前选择翻成表达式放进输入框;切回时能反解就回填
            let toggle = form_link("cron-adv", None, if cf.advanced { tr("返回简单设置", "Simple mode") } else { tr("直接写 cron", "Edit cron expression") }).on_click(cx.listener(|this, _, window, cx| {
                let cur = this.cron_sched(cx).ok();
                let Some(ins) = this.dock.sys.cron_inputs.clone() else { return };
                this.dock.sys.cf.pick = None;
                if this.dock.sys.cf.advanced {
                    let s = ins[0].read(cx).value().to_string();
                    if let Some(f) = Freq::from_cron(&s) {
                        this.dock.sys.cf.freq = f;
                        ins[2].update(cx, |i, cx| i.set_value(&hhmm(f.hour, f.minute), window, cx));
                        ins[3].update(cx, |i, cx| i.set_value(&f.day.to_string(), window, cx));
                    }
                    this.dock.sys.cf.advanced = false;
                } else {
                    if let Some(s) = cur {
                        ins[0].update(cx, |i, cx| i.set_value(&s, window, cx));
                    }
                    this.dock.sys.cf.advanced = true;
                }
                cx.notify();
            }));
            if cf.advanced {
                body = body.child(form_field(tr("cron 表达式", "Cron Expression")).required().action(toggle).hint(tr("分 时 日 月 周,或 @daily、@reboot 这样的简写", "min hour day month weekday, or macros like @daily, @reboot")).child(text_field(&ins[0]).mono(true)));
            } else {
                let f = cf.freq;
                let sel = FREQS.iter().position(|(_, _, k)| *k == f.kind).unwrap_or(0);
                let freq_el = self.cron_select("cron-freq", IconName::CalendarClock, FREQS.iter().map(|(zh, en, _)| tr(zh, en).to_string()).collect(), sel, |h, i, _| h.dock.sys.cf.freq.kind = FREQS[i].2, cx);
                let freq_f = form_field(tr("运行频率", "Frequency")).action(toggle).child(freq_el);
                let every = |list: &[u32], max: u32, unit: &'static str, id: &'static str, cx: &mut Context<Self>| {
                    let ns: Vec<u32> = list.iter().copied().chain((!list.contains(&f.every) && f.every <= max).then_some(f.every)).collect();
                    let sel = ns.iter().position(|n| *n == f.every).unwrap_or(0);
                    let labels = ns.iter().map(|n| format!("{n} {unit}")).collect();
                    form_field(tr("间隔", "Interval")).child(self.cron_select(id, IconName::Timer, labels, sel, move |h, i, _| h.dock.sys.cf.freq.every = ns[i], cx))
                };
                let right: AnyElement = match f.kind {
                    FreqKind::Minutes => every(&MIN_EVERY, 59, tr("分钟", "min"), "cron-min", cx).into_any_element(),
                    FreqKind::Hours => every(&HOUR_EVERY, 23, tr("小时", "hr"), "cron-hour", cx).into_any_element(),
                    FreqKind::Daily | FreqKind::Weekly | FreqKind::Monthly => time_f().into_any_element(),
                    FreqKind::Reboot => div().into_any_element(),
                };
                body = body.child(form_pair(freq_f, right));
                if f.kind == FreqKind::Weekly {
                    let days = div().flex().flex_row().flex_wrap().gap(px(14.0)).children(WEEK.iter().enumerate().map(|(i, (zh, en, d))| {
                        let d = *d;
                        form_check(("cron-wd", i), f.weekdays & (1 << d) != 0, tr(zh, en), "").on_click(cx.listener(move |this, _, _, cx| {
                            this.dock.sys.cf.freq.weekdays ^= 1 << d;
                            cx.notify();
                        }))
                    }));
                    body = body.child(form_field(tr("星期", "Weekdays")).required().child(days));
                } else if f.kind == FreqKind::Monthly {
                    let suffix = div().text_size(px(t::TYPE_BODY)).text_color(c::ghost()).child(tr("号", ""));
                    body = body.child(form_pair(form_field(tr("日期", "Day of Month")).note("1–31").child(text_field(&ins[3]).mono(true).suffix(suffix)), div()));
                }
            }
        }

        let (heading, sub) = match cf.ty {
            TaskType::Custom => (if editing { tr("编辑计划任务", "Edit Cron Job") } else { tr("新增计划任务", "New Cron Job") }, tr("写进当前登录用户的 crontab,注释和其他任务保持不变", "Written to the login user's crontab; existing comments and jobs are preserved")),
            TaskType::Backup => (if editing { tr("编辑计划任务", "Edit Cron Job") } else { tr("新增计划任务", "New Cron Job") }, tr("在服务器上定时运行,App 关着也照常备份;备份可在「数据库」页下载、恢复", "Runs on schedule on the server even when the app is closed; download or restore in Databases")),
            _ => (if editing { tr("编辑计划任务", "Edit Cron Job") } else { tr("新增计划任务", "New Cron Job") }, tr("在服务器上定时运行,App 关着也会照常执行", "Runs on schedule on the server even when the app is closed")),
        };
        let title = crate::ui::form_head(heading, sub, cx.listener(move |this, _, _, cx| close(this, cx)));
        let body = div().id("cron-body").flex_1().min_h_0().overflow_y_scroll().child(body);
        let cancel = crate::node_form::ctl_btn("cron-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
        let submit = crate::ui::pri_btn("cron-ok", tr("保存", "Save"), can, None).on_click(cx.listener(|this, _, _, cx| this.cron_submit(cx)));
        let footer = crate::ui::form_foot(Some((summary.into(), if warn { c::danger() } else { c::ghost() })), [cancel.into_any_element(), submit.into_any_element()]);
        Some(crate::ui::modal(
            "cron-dialog",
            560.0,
            cx.listener(move |this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    close(this, cx);
                    cx.stop_propagation();
                }
                "enter" => {
                    this.cron_submit(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [title.into_any_element(), body.into_any_element(), footer.into_any_element()],
        ))
    }

    /// 同 `cron_select` 的多选版:点选项后菜单不收起
    fn cron_multi_select(&self, id: &'static str, ic: IconName, labels: Vec<String>, checked: Vec<usize>, placeholder: &'static str, loading: bool, on: impl Fn(&mut Home, usize) + 'static, cx: &mut Context<Self>) -> Div {
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        crate::ui::multi_select(
            id,
            ic,
            labels.into_iter().map(SharedString::from).collect(),
            checked,
            placeholder,
            loading,
            self.dock.sys.cf.pick == Some(id),
            move |_, cx| e1.update(cx, |h, cx| h.cron_toggle_pick(id, cx)),
            move |i, _, cx| {
                e2.update(cx, |h, cx| {
                    on(h, i);
                    cx.notify();
                })
            },
            move |_, cx| e3.update(cx, |h, cx| h.cron_close_pick(id, cx)),
        )
    }

    fn cron_toggle_pick(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let cf = &mut self.dock.sys.cf;
        cf.pick = if cf.pick == Some(id) { None } else { Some(id) };
        cx.notify();
    }

    fn cron_close_pick(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.dock.sys.cf.pick == Some(id) {
            self.dock.sys.cf.pick = None;
        }
        cx.notify();
    }

    /// 表单里的下拉:同一时间只开一个(`cf.pick` 记开着的那个)
    fn cron_select(&self, id: &'static str, ic: IconName, labels: Vec<String>, sel: usize, on: impl Fn(&mut Home, usize, &mut Context<Home>) + 'static, cx: &mut Context<Self>) -> Div {
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        crate::ui::select_sized(
            crate::ui::FIELD_H,
            id,
            ic,
            labels.into_iter().map(crate::ui::MenuItem::new).collect(),
            sel,
            self.dock.sys.cf.pick == Some(id),
            move |_, cx| e1.update(cx, |h, cx| h.cron_toggle_pick(id, cx)),
            move |i, _, cx| {
                e2.update(cx, |h, cx| {
                    h.dock.sys.cf.pick = None;
                    on(h, i, cx);
                    cx.notify();
                })
            },
            move |_, cx| e3.update(cx, |h, cx| h.cron_close_pick(id, cx)),
            None,
        )
    }
}

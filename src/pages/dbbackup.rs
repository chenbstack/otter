//! 数据库备份与恢复弹窗(数据库页里某个库的「备份」按钮)。
//! 备份文件在服务器 `/opt/otter/databases/backups/<容器名>/`,脚本构造和解析见 `dbinst`;长任务在服务器上脱离运行,这里只轮询列表。

use super::super::*;
use super::dockerpages::{icon_btn_c, loading};
use crate::dbinst::{self, Backups};
use crate::i18n::{is_en, tr};
use std::time::{Duration, Instant};

/// 正在忙时多久刷新一次列表
const POLL: Duration = Duration::from_secs(2);

pub(super) struct BackupDlg {
    pub db: String,
    pub data: Option<Result<Backups, String>>,
    pub last: Instant,
    /// 已发出「立即备份/恢复」,等脚本启动
    pub starting: bool,
    /// 启动命令已返回、等列表里出现这次备份时的(进行中+已有备份)数;用来让占位行不消失
    pub launched: Option<usize>,
    pub err: Option<String>,
    pub restore_ask: Option<String>,
    /// 恢复前是否先备份当前数据;由用户在确认框里勾选,每次打开确认框都从不勾选开始
    pub rs_pre: bool,
    pub del_ask: Option<String>,
    /// 这次打开弹窗后发起过恢复,等它出结果
    pub restoring: bool,
    /// 刚发起任务:到这个时刻之前一直刷新列表,等脚本把 `.part` 建出来
    pub watch: Instant,
    /// 要立刻刷新一次列表
    pub want: bool,
    /// 正在删除的备份文件名(删除按钮上转圈)
    pub deleting: Option<String>,
    /// 正在恢复的备份文件名(恢复按钮上转圈)
    pub rs_file: Option<String>,
    /// 正在下载的 (文件名, 下载 tag),进度从执行层取
    pub dl: Option<(String, String)>,
    /// 正在上传的 (服务器上的文件名, 上传 tag),进度同下载
    pub up: Option<(String, String)>,
    /// 备份后上传到的备份存储;None 只留在服务器本地
    pub store: Option<i64>,
    /// 「备份到」下拉是否展开
    pub store_open: bool,
    /// 服务器上记的目的地是否已经取过(只取一次;用户自己改过就不再覆盖)
    pub dest_done: bool,
    /// 正在把存储配到服务器上(装 helper、写凭据),完成后做 `ens_then`
    pub ens: Option<crate::backupstore_ui::Ensure>,
    /// None = 做一次新备份;Some(文件) = 只上传这份
    pub ens_then: Option<String>,
}

impl BackupDlg {
    pub fn new(db: String) -> Self {
        Self { db, data: None, last: Instant::now(), starting: false, launched: None, err: None, restore_ask: None, rs_pre: false, del_ask: None, restoring: false, watch: Instant::now(), want: false, deleting: None, rs_file: None, dl: None, up: None, store: None, store_open: false, dest_done: false, ens: None, ens_then: None }
    }

    /// 备份/恢复确实在进行(不含刚发起后的观察窗口):此时不能再发起新的
    fn active(&self) -> bool {
        self.starting || self.ens.is_some() || matches!(&self.data, Some(Ok(b)) if !b.running.is_empty() || b.restore.as_deref() == Some("running"))
    }

    fn busy(&self) -> bool {
        self.starting || self.ens.is_some() || Instant::now() < self.watch || matches!(&self.data, Some(Ok(b)) if !b.running.is_empty() || b.restore.as_deref() == Some("running") || b.files.iter().any(|f| f.up == Some(crate::backupstore::UpState::Running)))
    }

    /// 该刷新列表了(有任务在跑,隔 `POLL` 一次)
    pub fn poll_due(&self) -> bool {
        self.want || (self.busy() && self.last.elapsed() >= POLL)
    }
}

/// 从备份文件名里取时间:`<库>_20261125-221835[-pre].dump[.part]` → `2026-11-25 22:18`
fn name_time(name: &str) -> String {
    let ts = name.split('.').next().and_then(|st| st.rsplit_once('_')).map(|(_, t)| t).unwrap_or("");
    match (ts.get(0..4), ts.get(4..6), ts.get(6..8), ts.get(9..11), ts.get(11..13)) {
        (Some(y), Some(m), Some(d), Some(h), Some(mi)) => format!("{y}-{m}-{d} {h}:{mi}"),
        _ => name.to_string(),
    }
}

fn fmt_time(t: u64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(t as i64, 0).single().map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

impl Home {
    pub(super) fn dbm_bk_open(&mut self, db: String, cx: &mut Context<Self>) {
        let mut d = BackupDlg::new(db);
        if self.demo {
            d.data = Some(Ok(Backups {
                dir: "/opt/otter/databases/backups/demo-db".into(),
                files: vec![
                    dbinst::BackupFile { name: "app_20261125-101500.dump".into(), db: "app".into(), size: 48_300_000, mtime: 1_795_600_000, pre: false, auto: false, up: None },
                    dbinst::BackupFile { name: "app_20261124-030000-pre.dump".into(), db: "app".into(), size: 47_100_000, mtime: 1_795_500_000, pre: true, auto: false, up: None },
                ],
                ..Default::default()
            }));
        }
        self.dock.dbm.bk = Some(d);
        cx.notify();
    }

    /// 数据库备份页的用户操作写日志:容器、库、动作、文件
    fn bk_log(&self, what: &str, detail: impl AsRef<str>) {
        let (db, ctr) = (self.dock.dbm.bk.as_ref().map(|b| b.db.clone()).unwrap_or_default(), self.dbm_inst().map(|i| i.container.name).unwrap_or_default());
        crate::logs::push(crate::logs::Level::Info, "数据库", format!("用户操作:{what} 容器={ctr} 库={db} {}", detail.as_ref()));
    }

    /// 把当前选的备份目的地记到服务器上,下次打开自动选中
    fn dbm_bk_remember_dest(&mut self) {
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_ref() else { return };
        if self.demo {
            return;
        }
        self.bk_log("记住备份目的地", format!("{:?}", b.store));
        if let Ok(s) = dbinst::backup_dest_script(&inst.container.name, &b.db, b.store) {
            let tag = format!("dbm:bkdest:{}", inst.container.name);
            if let Some(d) = self.dbm_docker() {
                d.host_run(&tag, s, 30);
                self.dock.dbm.inflight.push(tag);
            }
        }
    }

    fn dbm_bk_close(&mut self, cx: &mut Context<Self>) {
        self.dock.dbm.bk = None;
        cx.notify();
    }

    /// 该发列表请求就发(刚打开、或有任务在跑到点了)
    pub(super) fn dbm_bk_request(&mut self) {
        if self.demo {
            return;
        }
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = &self.dock.dbm.bk else { return };
        let tag = format!("dbm:bkls:{}", inst.container.name);
        if self.dock.dbm.inflight.contains(&tag) || !(b.data.is_none() || b.poll_due()) {
            return;
        }
        match dbinst::backup_list_script(&inst.container.name) {
            Ok(s) => {
                if let Some(d) = self.dbm_docker() {
                    // 和备份、恢复同一个身份(能 sudo 就用 root):登录用户可能进不了 /opt/otter/databases,列表会指到别的目录
                    d.host_run(&tag, s, 30);
                    self.dock.dbm.inflight.push(tag);
                }
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.last = Instant::now();
                    b.want = false;
                }
            }
            Err(e) => {
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.data = Some(Err(e));
                }
            }
        }
    }

    /// 备份/恢复/删除/下载/列表的结果回来了(`tag` 形如 `dbm:bkls:<容器>`)
    pub(super) fn dbm_bk_result(&mut self, tag: &str, r: Result<String, String>) {
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        let mut refresh = false;
        match tag.split(':').nth(1) {
            Some("bkls") => {
                b.data = Some(r.map(|o| dbinst::parse_backups(&o, &b.db)));
                // 服务器上记着上次选的备份目的地:第一次读到列表时套用(存储已经不在本机就当没记)
                if !b.dest_done {
                    if let Some(Ok(d)) = &b.data {
                        b.dest_done = true;
                        if let Some(v) = &d.dest {
                            b.store = v.parse::<i64>().ok().filter(|id| self.bstores.iter().any(|r| r.id == *id));
                        }
                    }
                }
                if let (Some(before), Some(Ok(d))) = (b.launched, &b.data) {
                    // 列表里出现了这次备份(进行中或已完成/失败),或等太久了,占位行才撤掉
                    if d.running.len() + d.files.len() + d.failed.len() > before || Instant::now() >= b.watch {
                        b.launched = None;
                        b.starting = false;
                    }
                }
                if let Some(Ok(d)) = &b.data {
                    match d.restore.as_deref() {
                        Some("ok") if b.restoring => {
                            b.restoring = false;
                            b.rs_file = None;
                            self.dock.notice = Some((tr("恢复完成", "Restore complete").into(), Instant::now()));
                        }
                        Some(s) if b.restoring && s.starts_with("fail") => {
                            b.restoring = false;
                            b.rs_file = None;
                            b.err = Some(s.trim_start_matches("fail").trim().to_string());
                        }
                        _ => {}
                    }
                }
            }
            Some("bkrun" | "bkrs") => {
                let before = match &b.data {
                    Some(Ok(d)) => d.running.len() + d.files.len() + d.failed.len(),
                    _ => 0,
                };
                let backup = tag.starts_with("dbm:bkrun");
                b.starting = false;
                match r {
                    Ok(_) => {
                        if backup {
                            b.starting = true;
                            b.launched = Some(before);
                        }
                        refresh = true;
                        b.watch = Instant::now() + Duration::from_secs(10);
                    }
                    Err(e) => {
                        crate::logs::push(crate::logs::Level::Error, "数据库", format!("{}失败:{e}", if backup { "备份" } else { "恢复" }));
                        b.restoring = false;
                        b.rs_file = None;
                        b.launched = None;
                        b.err = Some(e);
                    }
                }
            }
            Some("bkup") => match r {
                Ok(_) => {
                    refresh = true;
                    b.watch = Instant::now() + Duration::from_secs(10);
                }
                Err(e) => b.err = Some(e),
            },
            Some("bkmv") => match r {
                Ok(o) => {
                    let tail = o.trim().trim_start_matches("migrated").trim();
                    self.dock.notice = Some((if is_en() { format!("Backups migrated: {tail}") } else { format!("已迁移备份:{tail}") }.into(), Instant::now()));
                    refresh = true;
                }
                Err(e) => b.err = Some(e),
            },
            Some("bkdel") => {
                b.deleting = None;
                match r {
                    Ok(_) => refresh = true,
                    Err(e) => b.err = Some(e),
                }
            }
            Some("bkcancel") => match r {
                Ok(_) => {
                    self.dock.notice = Some((tr("已中止备份", "Backup cancelled").into(), Instant::now()));
                    b.launched = None;
                    b.starting = false;
                    refresh = true;
                }
                Err(e) => b.err = Some(e),
            },
            Some("bkput") => {
                b.up = None;
                match r {
                    Ok(n) => {
                        self.dock.notice = Some((if is_en() { format!("Uploaded backup {n}") } else { format!("已上传备份 {n}") }.into(), Instant::now()));
                        refresh = true;
                    }
                    Err(e) => b.err = Some(e),
                }
            }
            Some("bkdest") => {
                if let Err(e) = r {
                    crate::logs::push(crate::logs::Level::Warn, "数据库", format!("记住备份目的地失败:{e}"));
                }
            }
            Some("bkdl") => {
                b.dl = None;
                match r {
                    Ok(p) => self.dock.notice = Some((if is_en() { format!("Saved to {p}") } else { format!("已保存到 {p}") }.into(), Instant::now())),
                    Err(e) => b.err = Some(e),
                }
            }
            _ => {}
        }
        if refresh {
            // 立刻再读一次列表,让「进行中」马上出现
            b.want = true;
            // 保持几秒的刷新,否则没有别的事在做时界面不重绘,要等下一次鼠标移动才看到新列表
            b.watch = b.watch.max(Instant::now() + Duration::from_secs(3));
        }
    }

    fn dbm_bk_start(&mut self, cx: &mut Context<Self>) {
        self.bk_log("立即备份", String::new());
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        if b.active() {
            return;
        }
        b.err = None;
        if self.demo {
            self.dock.notice = Some((tr("演示数据,没有真的备份", "Demo data: backup not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        if let Some(sid) = b.store {
            let Some(row) = self.bstores.iter().find(|r| r.id == sid).cloned() else {
                b.err = Some(tr("选的备份存储已经被删除", "Selected backup storage has been deleted").into());
                cx.notify();
                return;
            };
            b.starting = true;
            b.ens_then = None;
            match self.ensure_start(row, None, false) {
                Ok(e) => {
                    if let Some(b) = self.dock.dbm.bk.as_mut() {
                        b.ens = Some(e);
                    }
                }
                Err(m) => {
                    if let Some(b) = self.dock.dbm.bk.as_mut() {
                        b.starting = false;
                        b.err = Some(m);
                    }
                }
            }
            cx.notify();
            return;
        }
        match inst.kind.backup_script(&inst.container.name, &b.db, None) {
            Ok(s) => {
                b.starting = true;
                let tag = format!("dbm:bkrun:{}", inst.container.name);
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, s, 60);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(e) => b.err = Some(e),
        }
        cx.notify();
    }

    /// 补传/重试上传一份已有备份
    fn dbm_bk_upload(&mut self, file: String, cx: &mut Context<Self>) {
        self.bk_log("补传备份到存储", file.clone());
        let Some(b) = self.dock.dbm.bk.as_ref() else { return };
        if b.active() {
            return;
        }
        let Some(row) = b.store.or_else(|| self.bstores.first().map(|r| r.id)).and_then(|sid| self.bstores.iter().find(|r| r.id == sid).cloned()) else {
            self.dock.notice = Some((tr("先到「节点 → 备份存储」添加一个存储", "Add a storage under Nodes → Backup Storage first").into(), Instant::now()));
            cx.notify();
            return;
        };
        match self.ensure_start(row, None, false) {
            Ok(e) => {
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.err = None;
                    b.ens = Some(e);
                    b.ens_then = Some(file);
                }
            }
            Err(m) => {
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.err = Some(m);
                }
            }
        }
        cx.notify();
    }

    /// 每次渲染前:推进「配存储」流程,配好就启动备份/上传
    pub(crate) fn dbm_bk_pump(&mut self) {
        let Some(mut e) = self.dock.dbm.bk.as_mut().and_then(|b| b.ens.take()) else { return };
        let Some(inst) = self.dbm_inst() else { return };
        let Some(res) = self.ensure_step(&mut e) else {
            if let Some(b) = self.dock.dbm.bk.as_mut() {
                b.ens = Some(e);
            }
            return;
        };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        let (db, then, store) = (b.db.clone(), b.ens_then.take(), e.store_id());
        let ctr = inst.container.name.clone();
        let script = match (&res, &then) {
            (Err(m), _) => Err(m.clone()),
            (Ok(_), None) => self.bs_remote(store, inst.kind, &ctr).and_then(|r| inst.kind.backup_script(&ctr, &db, Some(&r))),
            (Ok(_), Some(f)) => self.bs_remote(store, inst.kind, &ctr).and_then(|r| crate::backupstore::upload_one_script(&r, &ctr, f)),
        };
        match script {
            Ok(sc) => {
                let tag = format!("dbm:{}:{ctr}", if then.is_some() { "bkup" } else { "bkrun" });
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, sc, 60);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(m) => {
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.starting = false;
                    b.err = Some(m);
                }
            }
        }
    }

    /// 中止服务器上进行中的备份(`part` 是 `.part` 文件名)
    fn dbm_bk_cancel(&mut self, part: String, cx: &mut Context<Self>) {
        self.bk_log("中止备份", part.clone());
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        b.err = None;
        if self.demo {
            self.dock.notice = Some((tr("演示数据,没有真的中止", "Demo data: cancel not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        match dbinst::backup_cancel_script(&inst.container.name, &part) {
            Ok(s) => {
                self.dock.notice = Some((tr("正在中止…", "Cancelling…").into(), Instant::now()));
                let tag = format!("dbm:bkcancel:{}", inst.container.name);
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, s, 30);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(e) => b.err = Some(e),
        }
        cx.notify();
    }

    fn dbm_bk_restore(&mut self, file: String, cx: &mut Context<Self>) {
        self.bk_log("恢复", format!("{file}(先备份当前数据={})", self.dock.dbm.bk.as_ref().is_some_and(|b| b.rs_pre)));
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        b.restore_ask = None;
        b.err = None;
        if self.demo {
            self.dock.notice = Some((tr("演示数据,没有真的恢复", "Demo data: restore not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        match inst.kind.restore_script(&inst.container.name, &b.db, &file, b.rs_pre) {
            Ok(s) => {
                b.starting = true;
                b.restoring = true;
                b.rs_file = Some(file.clone());
                let tag = format!("dbm:bkrs:{}", inst.container.name);
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, s, 60);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(e) => b.err = Some(e),
        }
        cx.notify();
    }

    /// 把旧位置的备份迁到 /opt/otter/databases/backups/(用户点了才做)
    fn dbm_bk_migrate(&mut self, cx: &mut Context<Self>) {
        self.bk_log("迁移旧位置备份", String::new());
        let Some(inst) = self.dbm_inst() else { return };
        if self.demo {
            self.dock.notice = Some((tr("演示数据,不会真的迁移", "Demo data: migration not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        let tag = format!("dbm:bkmv:{}", inst.container.name);
        if self.dock.dbm.inflight.contains(&tag) {
            return;
        }
        match dbinst::backup_migrate_script(&inst.container.name) {
            Ok(s) => {
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, s, 1800);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(e) => {
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.err = Some(e);
                }
            }
        }
        cx.notify();
    }

    fn dbm_bk_delete(&mut self, file: String, cx: &mut Context<Self>) {
        self.bk_log("删除备份", file.clone());
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        b.del_ask = None;
        b.err = None;
        if self.demo {
            if let Some(Ok(d)) = &mut b.data {
                d.files.retain(|f| f.name != file);
            }
            cx.notify();
            return;
        }
        match dbinst::backup_delete_script(&inst.container.name, &file) {
            Ok(s) => {
                b.deleting = Some(file.clone());
                let tag = format!("dbm:bkdel:{}", inst.container.name);
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, s, 60);
                    self.dock.dbm.inflight.push(tag);
                }
            }
            Err(e) => b.err = Some(e),
        }
        cx.notify();
    }

    /// 下载:先让用户选保存位置,再从服务器读回来
    fn dbm_bk_download(&mut self, file: String, window: &mut Window, cx: &mut Context<Self>) {
        self.bk_log("下载备份到本地", file.clone());
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        b.err = None;
        if self.demo {
            self.dock.notice = Some((tr("演示数据,没有真的下载", "Demo data: download not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        let home = match &b.data {
            Some(Ok(d)) => d.dir.clone(),
            _ => return,
        };
        let Some(remote) = dbinst::backup_remote_path(&home, &file) else {
            b.err = Some(tr("文件名里有不支持的字符", "Filename contains unsupported characters").into());
            cx.notify();
            return;
        };
        let dir = crate::platform::home_dir().join("Downloads");
        let rx = cx.prompt_for_new_path(&dir, Some(&file));
        let tag = format!("dbm:bkdl:{}", inst.container.name);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if let Some(d) = this.dbm_docker() {
                    d.fetch(&tag, &remote, path);
                    this.dock.dbm.inflight.push(tag.clone());
                    if let Some(b) = this.dock.dbm.bk.as_mut() {
                        b.dl = Some((file, tag));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 上传备份文件:选本地文件 → 看文件头是不是这个库能恢复的格式 → 流式传到服务器备份目录,命名成 `<库>_<时间>.<扩展名>` 出现在列表里
    fn dbm_bk_pick_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bk_log("上传备份文件(选择文件)", String::new());
        let Some(inst) = self.dbm_inst() else { return };
        let Some(b) = self.dock.dbm.bk.as_mut() else { return };
        b.err = None;
        if self.demo {
            self.dock.notice = Some((tr("演示数据,没有真的上传", "Demo data: upload not actually run").into(), Instant::now()));
            cx.notify();
            return;
        }
        let Some(ext) = inst.kind.backup_ext() else { return };
        let (kind, db, ctr) = (inst.kind, b.db.clone(), inst.container.name.clone());
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(tr("上传备份", "Upload Backup").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            // 只读开头一小段判断格式
            let head = std::fs::File::open(&path).and_then(|mut f| {
                use std::io::Read as _;
                let mut buf = vec![0u8; 8192];
                let n = f.read(&mut buf)?;
                buf.truncate(n);
                Ok(buf)
            });
            let _ = this.update(cx, |this, cx| {
                let checked = head.map_err(|e| if is_en() { format!("Failed to read local file: {e}") } else { format!("读取本地文件失败:{e}") }).and_then(|h| dbinst::check_upload(kind, &h));
                let name = format!("{db}_{}.{ext}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
                let tag = format!("dbm:bkput:{ctr}");
                match checked {
                    Err(e) => {
                        if let Some(b) = this.dock.dbm.bk.as_mut() {
                            b.err = Some(e);
                        }
                    }
                    Ok(gzip) => {
                        if let Some(d) = this.dbm_docker() {
                            d.put(&tag, path, &ctr, &name, gzip);
                            this.dock.dbm.inflight.push(tag.clone());
                            if let Some(b) = this.dock.dbm.bk.as_mut() {
                                b.up = Some((name, tag));
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn dbm_bk_overlays(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v = Vec::new();
        v.extend(self.dbm_bk_dialog(cx));
        v.extend(self.dbm_bk_confirms(cx));
        v
    }

    fn dbm_bk_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let b = self.dock.dbm.bk.as_ref()?;
        let inst = self.dbm_inst()?;
        let busy = b.active();
        let backing = (b.starting && !b.restoring) || matches!(&b.data, Some(Ok(d)) if !d.running.is_empty());
        let running = matches!(&b.data, Some(Ok(d)) if d.restore.as_deref() == Some("running"));
        let dir = if is_en() { format!("Server {}/backups/{}/", crate::srvdata::DB, inst.container.name) } else { format!("服务器 {}/backups/{}/", crate::srvdata::DB, inst.container.name) };

        let start = div()
            .id("dbm-bk-start")
            .h(px(30.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(t::RADIUS_MD))
            .text_size(px(t::TYPE_CONTROL))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c::accent())
            .cursor_pointer()
            .hover(|s| s.bg(c::field_hover()))
            .when(busy, |d| d.opacity(if backing { 1.0 } else { 0.5 }))
            .child(if backing { crate::ui::dot_spinner(("dbm-bk-start-spin", 0), c::accent()).into_any_element() } else { icon(IconName::DatabaseBackup, 14.0, c::accent()).into_any_element() })
            .child(if backing { tr("备份中…", "Backing up…") } else { tr("立即备份", "Backup Now") })
            .on_click(cx.listener(|this, _, _, cx| this.dbm_bk_start(cx)));

        // 备份目的地:按钮显示当前选择,点开一个面板选(只留在服务器 / 各个备份存储)
        let store_name = b.store.and_then(|id| self.bstores.iter().find(|r| r.id == id)).map(|r| r.name.clone());
        let on = store_name.is_some();
        let mut dest = div().relative().flex_shrink_0().mr(px(6.0)).child(
            div()
                .id("dbm-bk-store")
                .h(px(30.0))
                .px(px(10.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(if on { c::accent().opacity(0.4) } else { c::field_border() })
                .text_size(px(t::TYPE_CAPTION))
                .text_color(if on { c::accent() } else { c::muted() })
                .when(!self.bstores.is_empty(), |d| d.cursor_pointer().hover(|s| s.bg(c::field_hover())).when(b.store_open, |d| d.bg(c::field_hover())))
                .child(icon(IconName::CloudBackup, 13.0, if on { c::accent() } else { c::muted() }))
                .child(match &store_name {
                    Some(n) => if is_en() { format!("Upload to {n}") } else { format!("上传到 {n}") },
                    None if self.bstores.is_empty() => tr("只留在服务器(可在节点页添加存储)", "Server only (add storage in Nodes)").to_string(),
                    None => tr("只留在服务器", "Server only").to_string(),
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.bstores.is_empty() {
                        if let Some(b) = this.dock.dbm.bk.as_mut() {
                            b.store_open = !b.store_open;
                        }
                    }
                    cx.notify();
                })),
        );
        if b.store_open && !self.bstores.is_empty() {
            let mut items = vec![crate::ui::MenuItem::new(tr("只留在服务器", "Server only")).sub(tr("不上传,只保存在服务器上", "Keep on server without uploading")).icon(IconName::HardDrive)];
            items.extend(self.bstores.iter().map(|r| crate::ui::MenuItem::new(r.name.clone()).sub(r.bucket.clone()).icon(IconName::CloudBackup)));
            let selected = b.store.and_then(|id| self.bstores.iter().position(|r| r.id == id)).map(|i| i + 1).unwrap_or(0);
            let ids: Vec<i64> = self.bstores.iter().map(|r| r.id).collect();
            let (t1, t2) = (cx.entity(), cx.entity());
            dest = dest.child(div().absolute().top(px(34.0)).right_0().w(px(crate::ui::DROPDOWN_W)).h(px(0.0)).child(crate::ui::dropdown_menu(
                "dbm-bk-store-menu",
                items,
                Some(selected),
                crate::ui::MenuSide::Below,
                0.0,
                move |i, _, cx| {
                    t1.update(cx, |h, cx| {
                        if let Some(b) = h.dock.dbm.bk.as_mut() {
                            b.store = i.checked_sub(1).and_then(|k| ids.get(k).copied());
                            b.store_open = false;
                            b.dest_done = true;
                        }
                        h.dbm_bk_remember_dest();
                        cx.notify();
                    })
                },
                move |_, cx| {
                    t2.update(cx, |h, cx| {
                        if let Some(b) = h.dock.dbm.bk.as_mut() {
                            b.store_open = false;
                        }
                        cx.notify();
                    })
                },
            )));
        }

        let head = crate::ui::form_head(format!("{} · {}", tr("备份", "Backup"), b.db), dir, cx.listener(|this, _, _, cx| this.dbm_bk_close(cx)));

        let banner = |spin: bool, text: String, col: Rgba| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(col)
                .when(spin, |d| d.child(crate::ui::dot_spinner(("dbm-bk-spin", 0), col)))
                .child(div().flex_1().min_w_0().child(text))
        };
        let mut notes = div().flex().flex_col().gap(px(6.0));
        if running {
            notes = notes.child(banner(true, tr("正在恢复所选备份…", "Restoring selected backup…").into(), c::accent()));
        }
        if let Some(e) = &b.ens {
            notes = notes.child(banner(true, e.status().into(), c::accent()));
        }
        if b.starting && !running && !backing && b.ens.is_none() {
            notes = notes.child(banner(true, tr("正在启动…", "Starting…").into(), c::accent()));
        }
        if let Some((name, tag)) = &b.up {
            let (done, total) = self.dbm_docker().and_then(|d| d.fetch_progress(tag)).unwrap_or((0, 1));
            let frac = if total == 0 { 0.0 } else { (done as f32 / total as f32).clamp(0.0, 1.0) };
            notes = notes.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).truncate().child(if is_en() { format!("Uploading {name}") } else { format!("正在上传 {name}") }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(div().flex_1().h(px(4.0)).rounded_full().bg(c::field_hover()).child(div().h_full().w(relative(frac)).rounded_full().bg(c::accent())))
                            .child(div().w(px(130.0)).flex_none().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("{:.0}%  {} / {}", frac * 100.0, dbinst::fmt_size(done), dbinst::fmt_size(total)))),
                    ),
            );
        }
        if let Some(e) = &b.err {
            notes = notes.child(banner(false, e.clone(), c::danger()));
        }
        if let Some(Ok(d)) = &b.data {
            if let Some((n, kb)) = d.legacy {
                let moving = self.dock.dbm.inflight.iter().any(|t| t.starts_with("dbm:bkmv:"));
                notes = notes.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(if is_en() { format!("{n} legacy backups ({}) remain in ~/otter-backups; migrate to show them here", dbinst::fmt_size(kb * 1024)) } else { format!("旧位置 ~/otter-backups 里还有 {n} 个备份(共 {}),迁移后才会出现在这个列表里", dbinst::fmt_size(kb * 1024)) }))
                        .child(
                            div()
                                .id("dbm-bk-migrate")
                                .h(px(26.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(t::RADIUS_MD))
                                .border_1()
                                .border_color(c::field_border())
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::secondary())
                                .when(moving, |d| d.opacity(0.5))
                                .when(!moving, |d| d.cursor_pointer().hover(|s| s.bg(c::field_hover())))
                                .child(if moving { tr("迁移中…", "Migrating…") } else { tr("迁移到 /opt/otter", "Migrate to /opt/otter") })
                                .on_click(cx.listener(|this, _, _, cx| this.dbm_bk_migrate(cx))),
                        ),
                );
            }
        }

        let item = |id: usize, left: AnyElement, ops: Vec<AnyElement>| {
            div()
                .id(("dbm-bk-row", id))
                .min_h(px(42.0))
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .child(div().flex_1().min_w_0().child(left))
                .child(div().flex().flex_row().items_center().gap(px(2.0)).children(ops))
        };
        let deleting = b.deleting.clone();
        let restoring_file = if b.restoring { b.rs_file.clone() } else { None };
        let dl = b.dl.as_ref().map(|(n, tag)| (n.clone(), self.dbm_docker().and_then(|d| d.fetch_progress(tag))));
        let spin = |i: usize, col: Rgba| div().size(px(24.0)).flex().items_center().justify_center().child(crate::ui::dot_spinner(("dbm-bk-spin", i), col)).into_any_element();
        let mut list = div().flex().flex_col().gap(px(6.0));
        match &b.data {
            None => list = list.child(div().py(px(14.0)).child(loading(tr("正在读取备份…", "Loading backups…")))),
            Some(Err(e)) => list = list.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(e.clone())),
            Some(Ok(d)) => {
                let mut i = 0usize;
                if b.starting && !b.restoring && d.running.is_empty() {
                    let left = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("正在启动备份…", "Starting backup…")))
                        .into_any_element();
                    list = list.child(item(i, left, Vec::new()));
                    i += 1;
                }
                for (name, sz) in &d.running {
                    let part = name.clone();
                    let left = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).child(name_time(name)))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if is_en() { format!("Written {}", dbinst::fmt_size(*sz)) } else { format!("已写 {}", dbinst::fmt_size(*sz)) }))
                        .child(div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::accent().opacity(0.18)).text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).child(tr("备份中", "Backing up")))
                        .children(name.contains("-pre.").then(|| div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::field_hover()).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("恢复前", "Pre-restore"))))
                        .into_any_element();
                    let ops = vec![super::syspages::tip(icon_btn_c(("dbm-bk-stop", i), IconName::X, c::danger()), tr("中止备份", "Cancel Backup")).on_click(cx.listener(move |this, _, _, cx| this.dbm_bk_cancel(part.clone(), cx))).into_any_element()];
                    list = list.child(item(i, left, ops));
                    i += 1;
                }
                for (name, msg) in &d.failed {
                    let n = name.clone();
                    list = list.child(item(
                        i,
                        div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(if is_en() { format!("Backup failed: {msg}") } else { format!("备份失败:{msg}") }).into_any_element(),
                        vec![if deleting.as_deref() == Some(name.as_str()) { spin(i, c::danger()) } else { super::syspages::tip(icon_btn_c(("dbm-bk-fdel", i), IconName::Trash, c::danger()), tr("清除记录", "Clear Record")).on_click(cx.listener(move |this, _, _, cx| this.dbm_bk_delete(n.clone(), cx))).into_any_element() }],
                    ));
                    i += 1;
                }
                for f in &d.files {
                    let (n1, n2, n3, n4) = (f.name.clone(), f.name.clone(), f.name.clone(), f.name.clone());
                    let can_up = !self.bstores.is_empty() && !matches!(f.up, Some(crate::backupstore::UpState::Running | crate::backupstore::UpState::Ok(_)));
                    let up_tip = if matches!(f.up, Some(crate::backupstore::UpState::Fail(_))) { tr("重试上传", "Retry Upload") } else { tr("上传到备份存储", "Upload to Backup Storage") };
                    let line = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).child(fmt_time(f.mtime)))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(dbinst::fmt_size(f.size)))
                        .children(f.pre.then(|| div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::field_hover()).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("恢复前", "Pre-restore"))))
                        .children(f.auto.then(|| div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::field_hover()).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("定时", "Scheduled"))))
                        .children(f.up.as_ref().map(|u| match u {
                            crate::backupstore::UpState::Running => div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::accent().opacity(0.18)).text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).child(tr("上传中", "Uploading")),
                            crate::backupstore::UpState::Ok(_) => div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::online().opacity(0.16)).text_size(px(t::TYPE_CAPTION)).text_color(c::online()).child(tr("已上传", "Uploaded")),
                            crate::backupstore::UpState::Fail(m) => div().px(px(6.0)).rounded(px(t::RADIUS_SM)).bg(c::danger().opacity(0.14)).max_w(px(260.0)).truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(if is_en() { format!("Upload failed: {m}") } else { format!("上传失败:{m}") }),
                        }));
                    // 正在下载这一份:下面多一条进度条和百分比
                    let downloading = dl.as_ref().filter(|(n, _)| *n == f.name);
                    let left = div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(line)
                        .children(downloading.map(|(_, p)| {
                            let (done, total) = p.unwrap_or((0, f.size.max(1)));
                            let frac = if total == 0 { 0.0 } else { (done as f32 / total as f32).clamp(0.0, 1.0) };
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(div().flex_1().h(px(4.0)).rounded_full().bg(c::field_hover()).child(div().h_full().w(relative(frac)).rounded_full().bg(c::accent())))
                                .child(div().w(px(130.0)).flex_none().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("{:.0}%  {} / {}", frac * 100.0, dbinst::fmt_size(done), dbinst::fmt_size(total))))
                        }))
                        .into_any_element();
                    let ops = vec![
                        if can_up {
                            super::syspages::tip(icon_btn_c(("dbm-bk-up", i), IconName::CloudBackup, c::muted()), up_tip).on_click(cx.listener(move |this, _, _, cx| this.dbm_bk_upload(n4.clone(), cx))).into_any_element()
                        } else {
                            div().size(px(0.0)).into_any_element()
                        },
                        if downloading.is_some() {
                            spin(i, c::accent())
                        } else {
                            super::syspages::tip(icon_btn_c(("dbm-bk-dl", i), IconName::Download, c::muted()), tr("下载到本地", "Download")).on_click(cx.listener(move |this, _, window, cx| this.dbm_bk_download(n1.clone(), window, cx))).into_any_element()
                        },
                        if restoring_file.as_deref() == Some(f.name.as_str()) {
                            spin(i + 1000, c::accent())
                        } else {
                            super::syspages::tip(icon_btn_c(("dbm-bk-rs", i), IconName::Undo2, c::muted()), tr("恢复", "Restore")).on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(b) = this.dock.dbm.bk.as_mut() {
                                    b.restore_ask = Some(n2.clone());
                                    b.rs_pre = false;
                                }
                                cx.notify();
                            })).into_any_element()
                        },
                        if deleting.as_deref() == Some(f.name.as_str()) {
                            spin(i + 2000, c::danger())
                        } else {
                            super::syspages::tip(icon_btn_c(("dbm-bk-del", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(b) = this.dock.dbm.bk.as_mut() {
                                    b.del_ask = Some(n3.clone());
                                }
                                cx.notify();
                            })).into_any_element()
                        },
                    ];
                    list = list.child(item(i, left, ops));
                    i += 1;
                }
                if i == 0 {
                    list = list.child(
                        div()
                            .py(px(26.0))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(t::RADIUS_MD))
                            .border_1()
                            .border_dashed()
                            .border_color(c::field_border())
                            .child(icon(IconName::DatabaseBackup, 24.0, c::ghost()))
                            .child(div().text_size(px(t::TYPE_BODY)).text_color(c::muted()).child(tr("还没有备份", "No backups yet")))
                            .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("导出在服务器上进行,关掉 Otter 也不会中断", "Exports run on the server and continue even if Otter is closed"))),
                    );
                }
            }
        }

        let n = match &b.data {
            Some(Ok(d)) => d.files.len(),
            _ => 0,
        };
        let uploading = b.up.is_some();
        let upload = super::syspages::tip(
            icon_btn_c(("dbm-bk-pick", 0), IconName::Upload, if uploading { c::accent() } else { c::muted() }).on_click(cx.listener(move |this, _, window, cx| {
                if !uploading {
                    this.dbm_bk_pick_upload(window, cx);
                }
            })),
            tr("上传备份文件到服务器", "Upload backup file to server"),
        );
        let bar = div()
            .flex()
            .flex_row()
            .items_center()
            .child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if n > 0 { if is_en() { format!("{n} backups") } else { format!("{n} 份备份") } } else { tr("备份", "Backups").to_string() }))
            .child(dest)
            .child(upload)
            .child(start);
        let has_notes = running || (b.starting && !backing) || b.err.is_some() || b.ens.is_some() || b.up.is_some();
        let body = crate::ui::form_body()
            .gap(px(14.0))
            .child(bar)
            .children(has_notes.then_some(notes))
            .child(div().id("dbm-bk-list").max_h(px(300.0)).overflow_y_scroll().child(list));
        let foot = crate::ui::form_foot(
            Some((tr("恢复会覆盖库里现有数据;恢复时可以选择先备份当前数据", "Restoring overwrites existing database data; you can choose to back up current data first").into(), c::ghost())),
            [crate::node_form::ctl_btn("dbm-bk-done", None, tr("关闭", "Close"), 34.0).on_click(cx.listener(|this, _, _, cx| this.dbm_bk_close(cx))).into_any_element()],
        );
        let esc = cx.listener(|this: &mut Self, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.dbm_bk_close(cx);
                cx.stop_propagation();
            }
        });
        Some(crate::ui::modal("dbm-bk-dialog", 560.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element())
    }

    /// 恢复、删除前的确认框
    fn dbm_bk_confirms(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v = Vec::new();
        let Some(b) = self.dock.dbm.bk.as_ref() else { return v };
        let db = b.db.clone();
        if let Some(file) = b.restore_ask.clone() {
            let on = b.rs_pre;
            let pre_check = div()
                .id("dbm-bkrs-pre")
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .cursor_pointer()
                .child(
                    div()
                        .mt(px(1.0))
                        .size(px(16.0))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .border_1()
                        .when(on, |d| d.bg(c::accent()).border_color(c::accent()))
                        .when(!on, |d| d.border_color(c::field_border()))
                        .children(on.then(|| icon(IconName::Check, 12.0, c::on_accent()))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(tr("恢复前先备份当前数据", "Back up current data before restoring")))
                        .child(div().text_size(px(t::TYPE_MICRO + 1.0)).text_color(c::ghost()).child(tr("多占一份磁盘空间;不勾选则直接覆盖,无法回退", "Uses extra disk space; if unchecked, overwrites directly without rollback"))),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(b) = this.dock.dbm.bk.as_mut() {
                        b.rs_pre = !b.rs_pre;
                    }
                    cx.notify();
                }))
                .into_any_element();
            let spec = crate::confirm::Confirm {
                ids: ["dbm-bkrs-cancel", "dbm-bkrs-ok"],
                title: tr("恢复数据库", "Restore Database"),
                tile: Self::icon_tile(IconName::Undo2, c::accent(), c::accent().opacity(0.18)).into_any_element(),
                name: file.clone().into(),
                detail: "".into(),
                points: vec![
                    (IconName::Database, c::warn(), tr("库里现有的数据会被这份备份覆盖;备份之后新增的数据会丢失", "Existing data will be overwritten by this backup; any changes since the backup will be lost").into()),
                    (IconName::TriangleAlert, c::warn(), tr("恢复期间用到这个库的应用可能报错", "Applications using this database may encounter errors during restore").into()),
                ],
                ok_label: tr("覆盖并恢复", "Overwrite & Restore"),
                kind: crate::confirm::ConfirmKind::Action,
                extra: Some(pre_check),
            };
            v.push(self.delete_confirm("dbm-bkrs-dialog", spec, |this| { if let Some(b) = this.dock.dbm.bk.as_mut() { b.restore_ask = None; } }, move |this, cx| this.dbm_bk_restore(file.clone(), cx), cx).into_any_element());
        }
        if let Some(file) = b.del_ask.clone() {
            let spec = crate::confirm::Confirm {
                ids: ["dbm-bkdel-cancel", "dbm-bkdel-ok"],
                title: tr("删除备份", "Delete Backup"),
                tile: Self::icon_tile(IconName::DatabaseBackup, c::danger(), c::danger().opacity(0.18)).into_any_element(),
                name: file.clone().into(),
                detail: if is_en() { format!("Backup of {db}") } else { format!("{db} 的备份") }.into(),
                points: vec![
                    (IconName::Trash, c::danger(), tr("服务器上的这份备份文件会被删除,无法恢复", "This backup file on the server will be permanently deleted").into()),
                    (IconName::Database, c::online(), tr("数据库本身不受影响", "The database itself is not affected").into()),
                ],
                ok_label: tr("删除备份", "Delete Backup"),
                kind: crate::confirm::ConfirmKind::Danger,
                extra: None,
            };
            v.push(self.delete_confirm("dbm-bkdel-dialog", spec, |this| { if let Some(b) = this.dock.dbm.bk.as_mut() { b.del_ask = None; } }, move |this, cx| this.dbm_bk_delete(file.clone(), cx), cx).into_any_element());
        }
        v
    }
}

//! 数据库页的实例管理:选中一个数据库实例(按端口区分),直接显示它里面的库、用户(Redis 是运行信息)。
//! 所有读取都在容器里执行(见 `dbinst`),结果按 tag 从执行层取;密码不经过 Otter。

use super::super::*;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputEvent, InputState, Textarea, TextareaState};
use super::dockerpages::{head, loading, row, small, state_color, table_flow};
use crate::dbinst::{self, DbInstance, DbKind, DbRow, RedisInfo, UserRow};
use crate::dbsecret;
use crate::i18n::{is_en, tr};

type Loaded<T> = Option<Result<T, String>>;

#[derive(Default)]
pub(crate) struct DbMgr {
    /// 当前选中的容器名
    cur: String,
    /// 0 = 数据库,1 = 用户,2 = 设置(Redis:0 = 概览,2 = 设置)
    pub(super) sub: usize,
    dbs: Loaded<Vec<DbRow>>,
    users: Loaded<Vec<UserRow>>,
    redis: Loaded<RedisInfo>,
    /// 设置页:常用参数当前值(与 `dbparams::params` 对齐)、各参数的输入框、输入框要按读回的值重填
    pub(super) params: Loaded<Vec<Option<crate::dbparams::Cur>>>,
    pub(super) pins: Vec<Entity<InputState>>,
    pub(super) pfill: bool,
    pub(super) pbusy: bool,
    pub(super) pmsg: Option<Result<String, String>>,
    /// 配置修改抽屉
    pub(super) conf: Option<super::dbsettings::ConfDlg>,
    /// 管理员账号名(取自容器环境变量;不读密码)
    cred: Option<String>,
    /// 新建数据库抽屉
    form: Option<DbForm>,
    busy: bool,
    form_err: Option<String>,
    /// 提交中的 (库名, 用户名, 密码):成功后弹一次,密码只显示这一次
    pending: Option<(String, String, String)>,
    done: Option<(String, String, String)>,
    /// 等用户确认的重置密码 (用户名, 主机)
    reset_ask: Option<(String, String)>,
    reset_err: Option<String>,
    /// 等用户确认删除的库名
    drop_ask: Option<String>,
    /// 删库时一起删只属于它的用户(默认勾上)
    drop_users: bool,
    /// 备份与恢复弹窗(见 `dbbackup`)
    pub(super) bk: Option<super::dbbackup::BackupDlg>,
    /// 新建用户弹窗、等用户确认删除的用户 (用户名, 主机)
    uform: Option<UserForm>,
    /// 先改 pg_hba、成功后再接着跑的 SQL (tag, SQL)
    next_sql: Option<(String, String)>,
    udrop_ask: Option<(String, String)>,
    /// 一次性结果弹窗的种类:0 数据库已创建,1 密码已重置,2 用户已创建
    done_kind: u8,
    /// 连接信息弹窗:打开时才从容器环境变量读 (用户名, 密码),只放内存,关掉就丢
    conn_open: bool,
    conn: Option<Result<(String, zeroize::Zeroizing<String>), String>>,
    conn_show: bool,
    /// 服务器上各网卡的 IPv4(一行一个,读回来才有)和「复制连接串」菜单是否展开
    conn_addrs: Option<String>,
    conn_menu: bool,
    /// 数据库还在启动(刚装完):读取失败不报错,到点自动重试
    starting: bool,
    retry_at: Option<std::time::Instant>,
    tries: u32,
    /// 已发出还没收到结果的请求 tag
    pub(super) inflight: Vec<String>,
    /// 服务器上已保存密码的用户键(`用户` 或 `用户@主机`,见 `dbsecret`);读到之前为 None
    saved: Option<std::collections::HashSet<String>>,
    /// 正在写的键(写成功后记进 `saved`)
    save_key: Option<String>,
    /// 创建/重置成功后要写到服务器的 (键, 文件内容, 只在文件已存在时写)
    save_req: Option<(String, zeroize::Zeroizing<String>, bool)>,
    /// 删用户成功后要删掉保存的文件(键)
    del_key: Option<String>,
    /// 数据库操作成功后接着要做的事,由 `dbm_poll` 末尾执行
    follow: Option<Follow>,
    /// 创建/重置完成弹窗里,保存密码这一步的结果
    done_save: DoneSave,
    /// 正在看的已保存密码 (用户, 主机, 读回结果)
    secret: Option<(String, String, Option<Result<zeroize::Zeroizing<String>, String>>)>,
    /// 正在看的已保存密码是从哪个库那一行点开的(连接串要带库名)
    secret_db: Option<String>,
    /// 当前页的数据要重读(旧数据继续显示,读回来再替换)
    stale: bool,
    /// 最近一次读回库/用户/信息的时间,自动重读以它为准
    loaded_at: Option<std::time::Instant>,
    /// 上一次在前台渲染数据库页的时间、窗口是否在前台、是否失去过焦点
    seen: Option<std::time::Instant>,
    active: bool,
    blurred: bool,
}

/// 新建数据库抽屉里的输入
#[derive(Clone)]
struct DbForm {
    name: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    desc: Entity<TextareaState>,
    superuser: bool,
    show_pw: bool,
    /// 把这个库的用户密码保存到服务器(默认开)
    save_pw: bool,
}

/// 新建用户弹窗里的输入
#[derive(Clone)]
struct UserForm {
    name: Entity<InputState>,
    /// 授权 IP:MySQL 每行一个账号主机(默认 %),PostgreSQL 每行一个 IP 或网段(空 = 不限制)
    ips: Entity<TextareaState>,
    /// 打开时服务器上现有的;None = 还没读到(PostgreSQL 要读 pg_hba.conf)
    ips_orig: Option<Vec<String>>,
    /// 读回的 pg_hba.conf(PostgreSQL)
    hba: Option<Result<String, String>>,
    /// 读到后要填进输入框的文字,弹窗渲染时填
    ips_fill: Option<String>,
    password: Entity<InputState>,
    /// 授权的库和各自的权限档位,空 = 不授权
    grants: Vec<dbinst::Grant>,
    add_open: bool,
    /// 哪一行的权限下拉开着
    lv_open: Option<usize>,
    show_pw: bool,
    /// 把密码保存到服务器(默认开;编辑时不用)
    save_pw: bool,
    /// 编辑已有用户:(用户名, 主机);新建时为 None
    edit: Option<(String, String)>,
    /// 编辑时读回来的现有授权(读到之前为 None,保存时拿它和 `grants` 比出差异)
    orig: Option<Vec<dbinst::Grant>>,
}

/// 凭据卡片的内容(见 `dbm_cred_card`)
struct CredCard {
    title: &'static str,
    desc: Option<String>,
    db: Option<String>,
    user: String,
    pw: Option<String>,
    status: CredStatus,
    /// 底部栏:(提示文案, 颜色, 主按钮文案);为 None 时不显示底部栏
    foot: Option<(&'static str, Rgba, &'static str)>,
    close: CredClose,
    /// 取不到密码时的说明
    pw_missing: &'static str,
    /// 连接串里的用户名(和显示的 `用户@主机` 不同时给)
    uri_user: Option<String>,
}

enum CredStatus {
    Loading,
    Error(String),
    Ready,
}

#[derive(Clone, Copy)]
enum CredClose {
    Conn,
    Done,
    Secret,
}

/// 数据库操作成功后接着做的事
#[derive(Clone, Copy, PartialEq)]
enum Follow {
    Save,
    Delete,
}

/// 完成弹窗里「保存密码到服务器」这一步的状态
#[derive(Default, Clone, PartialEq)]
enum DoneSave {
    /// 没打开保存
    #[default]
    No,
    Saving,
    Saved,
    Failed(String),
}

/// 新结果替换旧的;新结果是错误而旧的是好数据时,保留旧的
fn keep_old<T>(slot: &mut Loaded<T>, new: Result<T, String>) {
    if new.is_err() && matches!(slot, Some(Ok(_))) {
        return;
    }
    *slot = Some(new);
}


const SUBS: [(&str, &str); 3] = [("数据库", "Databases"), ("用户", "Users"), ("设置", "Settings")];
const SUBS_REDIS: [(&str, &str); 2] = [("概览", "Overview"), ("设置", "Settings")];

impl DbMgr {
    fn reset(&mut self, cur: &str) {
        *self = DbMgr { cur: cur.to_string(), ..Default::default() };
    }
}

impl Home {
    pub(super) fn dbm_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref())
    }

    /// 要读的东西(tag, SQL/命令);已经有结果或在路上的不再发
    fn dbm_request(&mut self, inst: &DbInstance) {
        let m = &self.dock.dbm;
        let params_sql = crate::dbparams::read_sql(inst.kind);
        let (what, have, sql) = match (inst.kind, m.sub) {
            (k, 2) if !crate::dbparams::supported(k) => return,
            (_, 2) => ("params", m.params.is_some(), params_sql.as_str()),
            (DbKind::Redis, _) => ("redis", m.redis.is_some(), "INFO\n"),
            (k, 0) => ("dbs", m.dbs.is_some(), k.list_dbs_sql()),
            (k, _) => ("users", m.users.is_some(), k.list_users_sql()),
        };
        // 管理员密码一并读(Redis 没有)
        if m.cred.is_none() && !m.inflight.iter().any(|t| t.starts_with("dbm:cred:")) && inst.container.running() {
            if let (Some(args), Some(d)) = (inst.kind.admin_args(&inst.container.name), self.dbm_docker()) {
                let tag = format!("dbm:cred:{}", m.cur);
                d.db_run(&tag, args, None);
                self.dock.dbm.inflight.push(tag);
            }
        }
        // 服务器上已保存密码的用户(Redis 没有用户);重读时一起重读
        let m = &self.dock.dbm;
        let stag = format!("dbm:saved:{}", m.cur);
        if inst.kind != DbKind::Redis && (m.saved.is_none() || m.stale) && !m.inflight.contains(&stag) && inst.container.running() {
            if let (Ok(script), Some(d)) = (dbsecret::list_script(&inst.container.name), self.dbm_docker()) {
                d.host_run(&stag, script, 30);
                self.dock.dbm.inflight.push(stag);
            }
        }
        let m = &self.dock.dbm;
        let tag = format!("dbm:{what}:{}", m.cur);
        let have = have && (!m.stale || what == "params");
        if have || m.inflight.contains(&tag) || !inst.container.running() || m.retry_at.is_some_and(|t| std::time::Instant::now() < t) {
            return;
        }
        self.dock.dbm.retry_at = None;
        self.dock.dbm.stale = false;
        if let Some(d) = self.dbm_docker() {
            d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(sql.to_string()));
            self.dock.dbm.inflight.push(tag);
        }
    }

    /// 数据库操作成功后接着做:把密码写到服务器 / 删掉保存的文件
    fn dbm_follow(&mut self) {
        let Some(f) = self.dock.dbm.follow.take() else { return };
        let Some(inst) = self.dbm_inst() else { return };
        let cont = inst.container.name.clone();
        match f {
            Follow::Save => {
                let Some((key, content, only_if_exists)) = self.dock.dbm.save_req.take() else { return };
                let Ok(script) = dbsecret::save_script(&cont, &key, only_if_exists) else { return };
                let tag = format!("dbm:savepw:{cont}");
                if let Some(d) = self.dbm_docker() {
                    d.host_run_in(&tag, script, content.to_string(), 30);
                    let m = &mut self.dock.dbm;
                    m.inflight.push(tag);
                    m.save_key = Some(key);
                    m.done_save = DoneSave::Saving;
                }
            }
            Follow::Delete => {
                let Some(key) = self.dock.dbm.del_key.take() else { return };
                let Ok(script) = dbsecret::delete_script(&cont, &key) else { return };
                let tag = format!("dbm:delpw:{cont}");
                if let Some(d) = self.dbm_docker() {
                    d.host_run(&tag, script, 30);
                    let m = &mut self.dock.dbm;
                    m.inflight.push(tag);
                    if let Some(set) = m.saved.as_mut() {
                        set.remove(&key);
                    }
                }
            }
        }
    }

    fn dbm_poll(&mut self, kind: DbKind) {
        let tags = self.dock.dbm.inflight.clone();
        for tag in tags {
            let Some(r) = self.dbm_docker().and_then(|d| d.db_take(&tag)) else { continue };
            let m = &mut self.dock.dbm;
            m.inflight.retain(|t| *t != tag);
            if tag.starts_with("dbm:bk") {
                self.dbm_bk_result(&tag, r);
                continue;
            }
            if tag.starts_with("dbm:conn:") {
                m.conn = Some(r.map(|o| {
                    let (u, p) = o.split_once('\n').unwrap_or(("", &o));
                    (u.trim().to_string(), zeroize::Zeroizing::new(p.trim_end_matches(['\n', '\r']).to_string()))
                }));
                continue;
            }
            if tag.starts_with("dbm:addr:") {
                m.conn_addrs = Some(r.unwrap_or_default());
                continue;
            }
            if tag.starts_with("dbm:saved:") {
                m.saved = Some(r.unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect());
                continue;
            }
            if tag.starts_with("dbm:savepw:") {
                let key = m.save_key.take();
                m.done_save = match r {
                    Ok(_) => {
                        if let Some(k) = key {
                            m.saved.get_or_insert_with(Default::default).insert(k);
                        }
                        DoneSave::Saved
                    }
                    Err(e) => DoneSave::Failed(e),
                };
                continue;
            }
            if tag.starts_with("dbm:readpw:") {
                if let Some(sec) = m.secret.as_mut() {
                    sec.2 = Some(r.and_then(|t| dbsecret::parse(&t).map(|(_, _, pw)| zeroize::Zeroizing::new(pw)).ok_or_else(|| tr("文件内容读不懂", "Unable to parse file contents").to_string())));
                }
                continue;
            }
            if tag.starts_with("dbm:delpw:") {
                continue;
            }
            if tag.starts_with("dbm:cred:") {
                m.cred = r.ok().map(|o| o.trim().to_string()).filter(|u| !u.is_empty());
                continue;
            }
            if matches!(tag.split(':').nth(1), Some("dbs" | "users" | "redis" | "params")) {
                match &r {
                    Err(e) if (dbinst::is_starting(e) || dbinst::is_mysql_initializing(kind, e)) && m.tries < 40 => {
                        m.tries += 1;
                        m.starting = true;
                        m.retry_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
                        continue;
                    }
                    _ => {
                        m.starting = false;
                        m.tries = 0;
                    }
                }
            }
            let r = r.map_err(|e| dbinst::friendly_error(kind, &e));
            if tag.starts_with("dbm:cread:") {
                if let Some(d) = m.conf.as_mut() {
                    d.loading = false;
                    match r.and_then(|o| crate::dbconf::parse_read(&o)) {
                        Ok((mounted, text)) => {
                            d.mounted = mounted;
                            d.fill = Some(text);
                        }
                        Err(e) => d.err = Some(e),
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:cmount:") {
                if let Some(d) = m.conf.as_mut() {
                    d.mounting = false;
                    match r {
                        Ok(o) => match o.trim().strip_prefix("ERR:") {
                            Some(e) => d.err = Some(e.trim().to_string()),
                            None => d.reopen = true,
                        },
                        Err(e) => d.err = Some(e),
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:cwrite:") {
                if let Some(d) = m.conf.as_mut() {
                    d.busy = false;
                    match r {
                        Ok(o) => match o.trim().strip_prefix("ERR:") {
                            Some(e) => d.err = Some(e.trim().to_string()),
                            None => {
                                d.err = None;
                                d.saved = Some(match kind {
                                    DbKind::Postgres => tr("已保存并重载;标有「需重启」的参数要重启容器后生效", "Saved and reloaded; parameters marked Restart require a container restart"),
                                    _ => tr("已保存;重启容器后生效", "Saved; restart container to take effect"),
                                });
                            }
                        },
                        Err(e) => d.err = Some(e),
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:papply:") {
                m.pbusy = false;
                let r = r.and_then(|o| if kind == DbKind::Redis { crate::dbparams::redis_outcome(&o) } else { Ok(None) });
                m.pmsg = Some(r.map(|w| w.unwrap_or_else(|| tr("已保存", "Saved").to_string())));
                if m.pmsg.as_ref().is_some_and(|x| x.is_ok()) {
                    m.params = None;
                }
                continue;
            }
            if tag.starts_with("dbm:drop:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.dbs = None;
                        m.users = None;
                    }
                    Err(e) => m.reset_err = Some(e),
                }
                continue;
            }
            if tag.starts_with("dbm:ugrants:") {
                match r {
                    Ok(o) => {
                        if let Some(f) = m.uform.as_mut() {
                            f.grants = kind.parse_grants(&o);
                            f.orig = Some(f.grants.clone());
                        }
                    }
                    Err(e) => m.form_err = Some(e),
                }
                continue;
            }
            if tag.starts_with("dbm:hba:") {
                if let Some(f) = m.uform.as_mut() {
                    let parsed = r.and_then(|o| crate::dbconf::parse_read(&o)).map(|(_, t)| t);
                    if let (Ok(t), Some((u, _))) = (&parsed, &f.edit) {
                        let ips = crate::dbconf::hba_ips(t, u);
                        f.ips_fill = Some(if ips.is_empty() { "0.0.0.0/0".to_string() } else { ips.join("\n") });
                        f.ips_orig = Some(ips);
                    } else {
                        f.ips_orig = Some(Vec::new());
                    }
                    f.hba = Some(parsed);
                }
                continue;
            }
            if tag.starts_with("dbm:hbawrite:") {
                match r {
                    Ok(o) if !o.trim_start().starts_with("ERR:") => match m.next_sql.take() {
                        Some((t, sql)) => {
                            if let (Some(inst), Some(d)) = (self.dbm_inst(), self.dbm_docker()) {
                                d.db_run(&t, inst.kind.exec_args(&inst.container.name), Some(sql));
                                self.dock.dbm.inflight.push(t);
                            }
                        }
                        None => {
                            m.busy = false;
                            m.uform = None;
                            m.form_err = None;
                            m.users = None;
                        }
                    },
                    Ok(o) => {
                        m.busy = false;
                        m.next_sql = None;
                        m.pending = None;
                        m.save_req = None;
                        m.form_err = Some(o.trim_start().trim_start_matches("ERR:").trim().to_string());
                    }
                    Err(e) => {
                        m.busy = false;
                        m.next_sql = None;
                        m.pending = None;
                        m.save_req = None;
                        m.form_err = Some(e);
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:updateuser:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.users = None;
                        m.uform = None;
                        m.form_err = None;
                    }
                    Err(e) => m.form_err = Some(e),
                }
                continue;
            }
            if tag.starts_with("dbm:dropuser:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.users = None;
                        m.follow = m.del_key.is_some().then_some(Follow::Delete);
                    }
                    Err(e) => {
                        m.del_key = None;
                        m.reset_err = Some(e);
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:newuser:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.uform = None;
                        m.form_err = None;
                        m.users = None;
                        m.done = m.pending.take();
                        m.done_kind = 2;
                        m.follow = m.save_req.is_some().then_some(Follow::Save);
                    }
                    Err(e) => {
                        m.save_req = None;
                        m.form_err = Some(e);
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:reset:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.done = m.pending.take();
                        m.done_kind = 1;
                        m.follow = m.save_req.is_some().then_some(Follow::Save);
                    }
                    Err(e) => {
                        m.pending = None;
                        m.save_req = None;
                        m.reset_err = Some(e);
                    }
                }
                continue;
            }
            if tag.starts_with("dbm:create:") {
                m.busy = false;
                match r {
                    Ok(_) => {
                        m.form = None;
                        m.form_err = None;
                        m.dbs = None;
                        m.users = None;
                        m.done = m.pending.take();
                        m.done_kind = 0;
                        m.follow = m.save_req.is_some().then_some(Follow::Save);
                    }
                    Err(e) => {
                        m.save_req = None;
                        m.form_err = Some(e);
                    }
                }
                continue;
            }
            // 重读失败时旧数据继续显示(SWR),等下一轮再试;第一次读失败才显示错误
            m.loaded_at = Some(std::time::Instant::now());
            match tag.split(':').nth(1) {
                Some("dbs") => keep_old(&mut m.dbs, r.map(|o| dbinst::parse_dbs(kind, &o))),
                Some("users") => keep_old(&mut m.users, r.map(|o| dbinst::parse_users(kind, &o))),
                Some("params") => {
                    let first = !matches!(m.params, Some(Ok(_)));
                    keep_old(&mut m.params, r.map(|o| crate::dbparams::parse_current(kind, &o)));
                    m.pfill |= first;
                }
                _ => keep_old(&mut m.redis, r.and_then(|o| dbinst::redis_check(&o).map(|_| dbinst::parse_redis(&o)))),
            }
        }
        self.dbm_follow();
    }

    pub(crate) fn dbm_page(&mut self, list: Vec<DbInstance>, cx: &mut Context<Self>) -> AnyElement {
        if let Some(n) = self.dock.api.jump.clone() {
            if list.iter().any(|d| d.container.name == n) {
                self.dock.api.jump = None;
                self.dock.dbm.reset(&n);
            }
        }
        if !list.iter().any(|d| d.container.name == self.dock.dbm.cur) {
            let first = list[0].container.name.clone();
            self.dock.dbm.reset(&first);
        }
        let inst = list.iter().find(|d| d.container.name == self.dock.dbm.cur).cloned().unwrap_or_else(|| list[0].clone());
        if self.demo {
            self.dbm_demo(&inst);
        } else {
            if self.dbm_reload_due() {
                self.dock.dbm.stale = true;
            }
            self.dbm_poll(inst.kind);
            self.dbm_request(&inst);
        }
        self.dbm_request_uform(&inst);
        self.dbm_want_addrs(&inst);
        self.dbm_bk_request();

        let mut page = div().flex_1().min_h_0().pb(px(14.0)).flex().flex_col().gap(px(12.0));
        // 同一类型有多个实例时,按端口切换
        if list.len() > 1 {
            let mut chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
            for (i, d) in list.iter().enumerate() {
                let on = d.container.name == inst.container.name;
                let name = d.container.name.clone();
                chips = chips.child(
                    div()
                        .id(("dbm-inst", i))
                        .h(px(28.0))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(t::RADIUS_MD))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_CONTROL))
                        .border_1()
                        .border_color(if on { c::accent() } else { c::border() })
                        .text_color(if on { c::text() } else { c::muted() })
                        .child(div().size(px(7.0)).rounded_full().bg(state_color(&d.container).0))
                        .child(inst_port(d))
                        .child(small(d.container.name.clone(), c::ghost()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dock.dbm.reset(&name);
                            cx.notify();
                        })),
                );
            }
            page = page.child(chips);
        }


        if !inst.container.running() {
            return page.child(empty(IconName::Database, tr("容器没有运行", "Container not running")).desc(tr("先在「容器」页启动它,才能读取里面的数据", "Start it on the Containers page first to read its data")).warn()).into_any_element();
        }

        let m = &self.dock.dbm;
        let waiting = if m.sub == 2 { crate::dbparams::supported(inst.kind) && m.params.is_none() } else if inst.kind == DbKind::Redis { m.redis.is_none() } else if m.sub == 0 { m.dbs.is_none() } else { m.users.is_none() };
        if m.starting && waiting {
            return page.child(loading(tr("数据库正在启动,稍后自动重试…", "Database is starting, retrying automatically…"))).into_any_element();
        }
        // 文本按钮:没有底色和图标,悬停才出底色(和页头的「卸载」同一样式,颜色用次要文字色)
        let conn_btn = div()
            .id("dbm-conn")
            .h(px(34.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .rounded(px(t::RADIUS_MD))
            .cursor_pointer()
            .text_size(px(t::TYPE_CONTROL))
            .text_color(c::secondary())
            .hover(|s| s.bg(c::field_hover()).text_color(c::text()))
            .child(tr("连接信息", "Connection"))
            .on_click(cx.listener(|this, _, _, cx| this.dbm_conn_open(cx)));
        // 页签:SQL 库是 数据库/用户/设置,Redis 是 概览/设置(设置的序号固定为 2)
        let names: Vec<(usize, &'static str)> = if inst.kind == DbKind::Redis {
            vec![(0, tr(SUBS_REDIS[0].0, SUBS_REDIS[0].1)), (2, tr(SUBS_REDIS[1].0, SUBS_REDIS[1].1))]
        } else {
            SUBS.iter().enumerate().map(|(i, (zh, en))| (i, tr(zh, en))).collect()
        };
        let mut tabs = div().flex().flex_row().items_center().gap(px(4.0));
        for (i, name) in names {
            let on = self.dock.dbm.sub == i;
            tabs = tabs.child(
                div()
                    .id(("dbm-sub", i))
                    .h(px(28.0))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .rounded(px(t::RADIUS_MD))
                    .text_size(px(t::TYPE_CONTROL))
                    .when(on, |d| d.bg(c::field()).text_color(c::text()))
                    .when(!on, |d| d.text_color(c::muted()).hover(|s| s.bg(c::field_hover())))
                    .child(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.dbm.sub = i;
                        this.dock.dbm.pmsg = None;
                        cx.notify();
                    })),
            );
        }
        let sub = self.dock.dbm.sub;
        let right = div().flex().flex_row().items_center().gap(px(8.0)).child(conn_btn);
        let right = match (inst.kind, sub) {
            (DbKind::Redis, _) | (_, 2) => right,
            (_, 0) => right.child(button("dbm-new-db", IconName::Plus, tr("新建数据库", "New Database")).on_click(cx.listener(|this, _, window, cx| this.dbm_open_form(window, cx)))),
            _ => right.child(button("dbm-new-user", IconName::Plus, tr("新建用户", "New User")).on_click(cx.listener(|this, _, window, cx| this.dbm_open_uform(window, cx)))),
        };
        page = page.child(tabs.child(div().flex_1()).child(right));
        match (inst.kind, sub) {
            (_, 2) => page.child(self.dbm_settings(&inst, cx)).into_any_element(),
            (DbKind::Redis, _) => page.child(self.dbm_redis(cx)).into_any_element(),
            (_, 0) => page.child(self.dbm_db_table(inst.kind, cx)).into_any_element(),
            _ => page.child(self.dbm_user_table(inst.kind, cx)).into_any_element(),
        }
    }

    /// 清掉已读的库/用户/信息,下次渲染重新读(顶部「刷新」调用)
    /// 重试时间到了:让页面重绘一次,重新发起读取
    pub(crate) fn dbm_retry_due(&self) -> bool {
        self.dock.dbm.retry_at.is_some_and(|t| std::time::Instant::now() >= t) || self.dock.dbm.bk.as_ref().is_some_and(|b| b.poll_due()) || self.dbm_reload_due()
    }

    /// 自动重读:窗口在前台、没在操作(没有抽屉、弹窗、确认、请求在路上),距上次读回超过 `RELOAD_EVERY`
    pub(crate) fn dbm_reload_due(&self) -> bool {
        let m = &self.dock.dbm;
        m.active
            && !self.demo
            && !m.stale
            && m.inflight.is_empty()
            && m.form.is_none()
            && m.uform.is_none()
            && m.bk.is_none()
            && !m.conn_open
            && m.done.is_none()
            && m.reset_ask.is_none()
            && m.drop_ask.is_none()
            && m.udrop_ask.is_none()
            && !m.busy
            && m.sub != 2
            && m.loaded_at.is_some_and(|t| t.elapsed() >= std::time::Duration::from_secs(crate::prefs::page_secs()))
    }

    /// 每次渲染前(数据库页在前台时调用):窗口在后台不读;重新获得焦点、或离开数据库页一会儿再回来,马上重读一次(类似 SWR 的 revalidate on focus)
    /// 离开数据库页:下次进来要重读一次
    pub(crate) fn dbm_leave(&mut self) {
        self.dock.dbm.seen = None;
    }

    pub(crate) fn dbm_entered(&mut self, active: bool) {
        let m = &mut self.dock.dbm;
        let back = m.seen.is_none();
        m.active = active;
        if !active {
            m.blurred = true;
            return;
        }
        let refocus = std::mem::take(&mut m.blurred);
        m.seen = Some(std::time::Instant::now());
        if (back || refocus) && m.loaded_at.is_some() {
            m.stale = true;
        }
    }

    /// 当前在「设置」页签(页头的「卸载」只在这里显示)
    pub(crate) fn dbm_in_settings(&self) -> bool {
        self.dock.dbm.sub == 2
    }

    pub(crate) fn dbm_invalidate(&mut self) {
        let (cur, sub) = (self.dock.dbm.cur.clone(), self.dock.dbm.sub);
        self.dock.dbm.reset(&cur);
        self.dock.dbm.sub = sub;
    }

    /// 页头副标题位置的实例信息:状态点、容器名、类型版本、运行时间、端口(面板管理的加「只读」)
    /// 当前页签下选中的实例(没有选过就取第一个)
    pub(crate) fn dbm_current(&self) -> Option<DbInstance> {
        let cur = self.db_tab.min(super::dbpages::DB_TABS.len() - 1);
        let list: Vec<DbInstance> = dbinst::detect(&self.dock.snap.containers).into_iter().filter(|d| super::dbpages::DB_TABS[cur].1.contains(&d.kind)).collect();
        list.iter().find(|d| d.container.name == self.dock.dbm.cur).or(list.first()).cloned()
    }

    pub(crate) fn dbm_header_info(&self) -> Option<Div> {
        let inst = &self.dbm_current()?;
        let (fg, _) = state_color(&inst.container);
        let tun_badge = inst_port(inst).parse::<u16>().ok().and_then(|p| self.tunnel_find_local(self.sel, p)).and_then(|(r, s)| {
            s.state.is_running().then(|| {
                div()
                    .h(px(20.0))
                    .px(px(7.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .rounded_full()
                    .bg(c::online_soft())
                    .font_family(MONO)
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::online())
                    .child(div().size(px(5.0)).rounded_full().bg(c::online()))
                    .child(if is_en() { format!("Tunnel :{}", r.local_port) } else { format!("隧道 :{}", r.local_port) })
            })
        });
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(fg))
                .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(inst.container.name.clone()))
                .child(div().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::muted()).child(format!("{} {}", inst.kind.label(), inst.version)))
                .children(inst.container.ports.iter().filter(|p| p.contains("->")).take(2).map(|p| tag(p.clone())))
                .children(tun_badge)
                .children(inst.container.panel.map(|p| tag(if is_en() { format!("{p} · Read-only") } else { format!("{p} · 只读") }))),
        )
    }

    pub(super) fn dbm_inst(&self) -> Option<DbInstance> {
        dbinst::detect(&self.dock.snap.containers).into_iter().find(|d| d.container.name == self.dock.dbm.cur)
    }

    fn dbm_open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 app", "e.g. app")));
        let user = cx.new(|cx| InputState::new(window, cx).placeholder(tr("留空则与库名相同", "Leave blank to match database name")));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder(tr("密码", "Password")).masked(true).default_value(crate::dbinstall::gen_password()));
        let desc = cx.new(|cx| TextareaState::new(window, cx).rows(4));
        // 库名失焦时,用户名还是空的就直接抄库名
        let (n2, u2) = (name.clone(), user.clone());
        cx.subscribe_in(&name, window, move |_, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::Blur) && u2.read(cx).value().trim().is_empty() {
                let v = n2.read(cx).value().trim().to_string();
                if !v.is_empty() {
                    u2.update(cx, |s, cx| s.set_value(&v, window, cx));
                }
            }
        })
        .detach();
        let fh = name.focus_handle(cx);
        window.focus(&fh, cx);
        let m = &mut self.dock.dbm;
        m.form = Some(DbForm { name, user, password, desc, superuser: true, show_pw: false, save_pw: true });
        m.busy = false;
        m.form_err = None;
        cx.notify();
    }

    fn dbm_close_form(&mut self, cx: &mut Context<Self>) {
        self.dock.dbm.form = None;
        cx.notify();
    }

    fn dbm_submit(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.dock.dbm.form.clone() else { return };
        if self.dock.dbm.busy {
            return;
        }
        let name = f.name.read(cx).value().trim().to_string();
        let user = f.user.read(cx).value().trim().to_string();
        let user = if user.is_empty() { name.clone() } else { user };
        let pw = f.password.read(cx).value().to_string();
        let desc = f.desc.read(cx).value().trim().to_string();
        let Some(inst) = self.dbm_inst() else { return };
        let sql = match inst.kind.create_db_with_user_sql(&name, &user, &pw, f.superuser, if inst.kind == DbKind::Postgres { &desc } else { "" }) {
            Ok(q) => q,
            Err(e) => {
                self.dock.dbm.form_err = Some(e);
                cx.notify();
                return;
            }
        };
        // 「保存密码到服务器」:这个库的所有者用户的密码(PostgreSQL 用户没有主机,MySQL 是 用户@%)
        let host_key = if inst.kind == DbKind::Postgres { "" } else { "%" };
        let req = if f.save_pw {
            match dbsecret::key(&user, host_key) {
                Some(k) => Some((k, zeroize::Zeroizing::new(dbsecret::content(&user, host_key, &pw)), false)),
                None => {
                    self.dock.dbm.form_err = Some(tr("用户名里有不能用于保存的字符(只支持字母、数字和 _ . % -),请换个用户名,或关掉「保存密码」", "Username contains characters that cannot be saved (only letters, digits, and _ . % - are supported). Change the username or turn off Save Password.").into());
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        self.dock.dbm.done_save = DoneSave::No;
        if self.demo {
            let m = &mut self.dock.dbm;
            m.form = None;
            m.done = Some((name, user, pw));
            m.done_kind = 0;
            if let Some((k, _, _)) = req {
                m.saved.get_or_insert_with(Default::default).insert(k);
                m.done_save = DoneSave::Saved;
            }
            cx.notify();
            return;
        }
        let tag = format!("dbm:create:{}", inst.container.name);
        if let Some(d) = self.dbm_docker() {
            d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(sql));
            let m = &mut self.dock.dbm;
            m.inflight.push(tag);
            m.busy = true;
            m.form_err = None;
            m.pending = Some((name, user, pw));
            m.save_req = req;
        }
        cx.notify();
    }

    /// 确认后重置密码:生成新的强密码,在容器里执行 ALTER,成功后只显示一次
    fn dbm_reset_run(&mut self, user: String, host: String, cx: &mut Context<Self>) {
        self.dock.dbm.reset_ask = None;
        let Some(inst) = self.dbm_inst() else { return };
        let pw = crate::dbinstall::gen_password();
        let sql = match inst.kind.alter_password_sql(&user, &host, &pw) {
            Ok(q) => q,
            Err(e) => {
                self.dock.dbm.reset_err = Some(e);
                cx.notify();
                return;
            }
        };
        // 这个用户保存过密码:新密码同步覆盖服务器上的那份
        let host_key = if inst.kind == DbKind::Postgres { String::new() } else { host.clone() };
        let req = dbsecret::key(&user, &host_key).filter(|k| self.dock.dbm.saved.as_ref().is_some_and(|s| s.contains(k))).map(|k| (k, zeroize::Zeroizing::new(dbsecret::content(&user, &host_key, &pw)), true));
        self.dock.dbm.done_save = DoneSave::No;
        if self.demo {
            self.dock.dbm.done = Some((String::new(), user, pw));
            self.dock.dbm.done_kind = 1;
            self.dock.dbm.done_save = if req.is_some() { DoneSave::Saved } else { DoneSave::No };
            cx.notify();
            return;
        }
        let tag = format!("dbm:reset:{}", inst.container.name);
        if let Some(d) = self.dbm_docker() {
            d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(sql));
            let m = &mut self.dock.dbm;
            m.inflight.push(tag);
            m.busy = true;
            m.reset_err = None;
            m.pending = Some((String::new(), user, pw));
            m.save_req = req;
        }
        cx.notify();
    }

    /// 确认后删除数据库
    fn dbm_drop_run(&mut self, name: String, cx: &mut Context<Self>) {
        self.dock.dbm.drop_ask = None;
        let Some(inst) = self.dbm_inst() else { return };
        let drop_users = self.dock.dbm.drop_users;
        let sql = match if drop_users { inst.kind.drop_db_with_users_sql(&name) } else { inst.kind.drop_db_sql(&name) } {
            Ok(q) => q,
            Err(e) => {
                self.dock.dbm.reset_err = Some(e);
                cx.notify();
                return;
            }
        };
        if self.demo {
            if let Some(Ok(v)) = &mut self.dock.dbm.dbs {
                v.retain(|d| d.name != name);
            }
            cx.notify();
            return;
        }
        let tag = format!("dbm:drop:{}", inst.container.name);
        if let Some(d) = self.dbm_docker() {
            d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(sql));
            let m = &mut self.dock.dbm;
            m.inflight.push(tag);
            m.busy = true;
            m.reset_err = None;
        }
        cx.notify();
    }

    fn dbm_drop_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let name = self.dock.dbm.drop_ask.clone()?;
        let drop_users = self.dock.dbm.drop_users;
        let inst = self.dbm_inst()?;
        let spec = crate::confirm::Confirm {
            ids: ["dbm-drop-cancel", "dbm-drop-ok"],
            title: tr("删除数据库", "Delete Database"),
            tile: Self::icon_tile(IconName::Database, c::danger(), c::danger().opacity(0.18)).into_any_element(),
            name: name.clone().into(),
            detail: inst.kind.label().into(),
            points: vec![
                (IconName::Database, c::danger(), tr("库里的所有表和数据一并删除,无法恢复", "All tables and data in this database will be permanently deleted").into()),
                (IconName::Users, c::accent(), if drop_users { tr("只属于这个库的用户一起删除;还有别的库在用的用户保留", "Users exclusive to this database will be deleted; users with access to other databases are kept") } else { tr("所属用户不会被删除,可到「用户」里另行处理", "Associated users will not be deleted; manage them separately in Users") }.into()),
            ],
            ok_label: tr("删除数据库", "Delete Database"),
            kind: crate::confirm::ConfirmKind::Danger,
            extra: Some(crate::ui::form_check("dbm-drop-users", drop_users, tr("同时删除它的用户", "Also delete its users"), tr("建库时一起建的用户;只删没有别的库权限的", "Users created with this database; only deletes users with no other database grants")).on_click(cx.listener(|this, _, _, cx| {
                this.dock.dbm.drop_users = !this.dock.dbm.drop_users;
                cx.notify();
            })).into_any_element()),
        };
        Some(self.delete_confirm("dbm-drop-dialog", spec, |this| this.dock.dbm.drop_ask = None, move |this, cx| this.dbm_drop_run(name.clone(), cx), cx).into_any_element())
    }

    /// 重置密码前的确认框 / 失败提示
    fn dbm_reset_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(e) = self.dock.dbm.reset_err.clone() {
            let body = div()
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(tr("操作失败", "Operation Failed")))
                .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(e))
                .child(div().flex().flex_row().justify_end().child(button("dbm-reset-err-ok", IconName::Check, tr("知道了", "OK")).on_click(cx.listener(|this, _, _, cx| {
                    this.dock.dbm.reset_err = None;
                    cx.notify();
                }))));
            return Some(crate::ui::modal_glass("dbm-reset-err", 420.0, |_, _, _| {}, [body.into_any_element()]).into_any_element());
        }
        let (user, host) = self.dock.dbm.reset_ask.clone()?;
        let u2 = user.clone();
        let body = div()
            .p(px(20.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(if is_en() { format!("Reset password for {user}?") } else { format!("重置用户 {user} 的密码?") }))
            .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("会生成一个新的高强度密码,原密码立即失效;使用旧密码的应用需要改成新密码。新密码只显示一次。", "A new strong password will be generated and the old one will stop working immediately. Applications using the old password must be updated. The new password is shown only once.")))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.0))
                    .child(button("dbm-reset-cancel", IconName::X, tr("取消", "Cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.dock.dbm.reset_ask = None;
                        cx.notify();
                    })))
                    .child(button("dbm-reset-ok", IconName::RefreshCw, tr("重置", "Reset")).on_click(cx.listener(move |this, _, _, cx| this.dbm_reset_run(u2.clone(), host.clone(), cx)))),
            );
        Some(crate::ui::modal_glass("dbm-reset-ask", 440.0, |_, _, _| {}, [body.into_any_element()]).into_any_element())
    }

    fn dbm_open_uform(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 app_user", "e.g. app_user")));
        let pg = self.dbm_inst().is_some_and(|i| i.kind == DbKind::Postgres);
        let ips = cx.new(|cx| TextareaState::new(window, cx).placeholder(if pg { tr("一行一个 IP 或网段,如 203.0.113.5 或 10.0.0.0/8", "One IP or CIDR per line, e.g. 203.0.113.5 or 10.0.0.0/8") } else { tr("一行一个主机,% 表示任意,也可以 10.0.0.% 或 localhost", "One host per line; % for any, or e.g. 10.0.0.% or localhost") }).rows(3));
        ips.update(cx, |s, cx| s.set_value(if pg { "0.0.0.0/0" } else { "%" }, window, cx));
        let password = cx.new(|cx| InputState::new(window, cx).placeholder(tr("密码", "Password")).masked(true).default_value(crate::dbinstall::gen_password()));
        let fh = name.focus_handle(cx);
        window.focus(&fh, cx);
        let m = &mut self.dock.dbm;
        m.uform = Some(UserForm { name, ips, ips_orig: (!pg).then(|| vec!['%'.to_string()]), hba: None, ips_fill: None, password, grants: Vec::new(), add_open: false, lv_open: None, show_pw: false, save_pw: true, edit: None, orig: None });
        m.busy = false;
        m.form_err = None;
        cx.notify();
    }

    /// 编辑已有用户的按库授权:先弹窗,现有授权在 `dbm_request_uform` 里读回来
    fn dbm_open_edit(&mut self, user: String, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.dbm_open_uform(window, cx);
        let hosts: Vec<String> = match &self.dock.dbm.users {
            Some(Ok(v)) => v.iter().filter(|u| u.name == user && !u.host.is_empty()).map(|u| u.host.clone()).collect(),
            _ => Vec::new(),
        };
        let mysql = self.dbm_inst().is_some_and(|i| i.kind != DbKind::Postgres);
        if let Some(f) = self.dock.dbm.uform.as_mut() {
            if mysql {
                let hosts = if hosts.is_empty() { vec![host.clone()] } else { hosts };
                f.ips.update(cx, |s, cx| s.set_value(&hosts.join("\n"), window, cx));
                f.ips_orig = Some(hosts);
            } else {
                f.ips_orig = None;
            }
            f.edit = Some((user, host));
        }
        if self.demo {
            if let Some(f) = self.dock.dbm.uform.as_mut() {
                f.grants = vec![dbinst::Grant { db: "app".into(), level: dbinst::Level::Write, perms: 0 }];
                f.orig = Some(f.grants.clone());
            }
        }
        cx.notify();
    }

    /// 新建/编辑用户弹窗要用的数据:库列表(添加数据库的候选)、编辑时用户现有的授权
    fn dbm_request_uform(&mut self, inst: &DbInstance) {
        let m = &self.dock.dbm;
        let Some(f) = &m.uform else { return };
        if self.demo || !inst.container.running() {
            return;
        }
        let kind = inst.kind;
        let dbs_tag = format!("dbm:dbs:{}", m.cur);
        let mut jobs: Vec<(String, String)> = Vec::new();
        if m.dbs.is_none() && !m.inflight.contains(&dbs_tag) {
            jobs.push((dbs_tag, kind.list_dbs_sql().to_string()));
        }
        let gtag = format!("dbm:ugrants:{}", m.cur);
        if let (Some((u, h)), None) = (&f.edit, &f.orig) {
            let names: Option<Vec<String>> = match &m.dbs {
                Some(Ok(v)) => Some(v.iter().map(|d| d.name.clone()).collect()),
                Some(Err(_)) => Some(Vec::new()),
                None => (kind != DbKind::Postgres).then(Vec::new),
            };
            if let (Some(names), false, None) = (names, m.inflight.contains(&gtag), &m.form_err) {
                match kind.read_grants_sql(u, h, &names) {
                    Ok(q) => jobs.push((gtag, q)),
                    Err(e) => {
                        self.dock.dbm.form_err = Some(e);
                        return;
                    }
                }
            }
        }
        for (tag, sql) in jobs {
            if let Some(d) = self.dbm_docker() {
                d.db_run(&tag, kind.exec_args(&inst.container.name), Some(sql));
                self.dock.dbm.inflight.push(tag);
            }
        }
        // PostgreSQL:读 pg_hba.conf(现有的来源限制、保存时要在它上面改)
        let htag = format!("dbm:hba:{}", self.dock.dbm.cur);
        if kind == DbKind::Postgres && self.dock.dbm.uform.as_ref().is_some_and(|f| f.hba.is_none()) && !self.dock.dbm.inflight.contains(&htag) {
            match (crate::dbconf::read_script(kind, &inst.container.name, 1), self.dbm_docker()) {
                (Ok(script), Some(d)) => {
                    d.host_run(&htag, script, 30);
                    self.dock.dbm.inflight.push(htag);
                }
                (Err(e), _) => {
                    if let Some(f) = self.dock.dbm.uform.as_mut() {
                        f.hba = Some(Err(e));
                    }
                }
                _ => {}
            }
        }
    }

    fn dbm_close_uform(&mut self, cx: &mut Context<Self>) {
        self.dock.dbm.uform = None;
        cx.notify();
    }

    /// 提交新建/编辑用户。PostgreSQL 的来源限制写 pg_hba.conf,**先写它**再跑 SQL:写失败什么都没变,不会出现用户已建好却没有限制
    fn dbm_user_submit(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.dock.dbm.uform.clone() else { return };
        if self.dock.dbm.busy {
            return;
        }
        let Some(inst) = self.dbm_inst() else { return };
        let pg = inst.kind == DbKind::Postgres;
        let fail = |this: &mut Self, e: String, cx: &mut Context<Self>| {
            this.dock.dbm.form_err = Some(e);
            cx.notify();
        };
        let ips = match dbinst::parse_ips(inst.kind, &f.ips.read(cx).value()) {
            Ok(v) => v,
            Err(e) => return fail(self, e, cx),
        };
        if !pg && ips.is_empty() {
            return fail(self, tr("至少要有一个允许连接的主机(% 表示任意)", "At least one allowed host is required (% for any)").into(), cx);
        }
        let ctr = inst.container.name.clone();
        // (标记, SQL, 要先跑的 pg_hba 脚本)
        let (tag, sql, hba): (String, String, Option<String>);
        if let Some((user, host)) = f.edit.clone() {
            // 编辑:拿读回来的授权和现在的比,只改有变化的
            let (Some(orig), Some(ips_orig)) = (f.orig.clone(), f.ips_orig.clone()) else { return };
            let mut q = String::new();
            if pg {
                match inst.kind.update_grants_sql(&user, &host, &orig, &f.grants) {
                    Ok(v) => q = v,
                    Err(e) => return fail(self, e, cx),
                }
                hba = if ips != ips_orig {
                    match &f.hba {
                        Some(Ok(t)) => match crate::dbconf::write_script(inst.kind, &ctr, 1, &crate::dbconf::hba_apply(t, &user, &ips)) {
                            Ok(sc) => Some(sc),
                            Err(e) => return fail(self, e, cx),
                        },
                        _ => return fail(self, tr("读不到 pg_hba.conf,没法改授权 IP", "Cannot read pg_hba.conf to update allowed IPs").into(), cx),
                    }
                } else {
                    None
                };
            } else {
                hba = None;
                let res: Result<String, String> = (|| {
                    let mut q = String::new();
                    if ips.contains(&host) {
                        q += &inst.kind.update_grants_sql(&user, &host, &orig, &f.grants)?;
                    }
                    for h in ips.iter().filter(|h| !ips_orig.contains(h)) {
                        q += &inst.kind.clone_account_sql(&user, &host, h)?;
                        q += &inst.kind.grants_sql(&user, h, &f.grants)?;
                    }
                    for h in ips_orig.iter().filter(|h| !ips.contains(h)) {
                        q += &inst.kind.drop_user_sql(&user, h)?;
                    }
                    Ok(q)
                })();
                match res {
                    Ok(v) => q = v,
                    Err(e) => return fail(self, e, cx),
                }
            }
            if (q.is_empty() && hba.is_none()) || self.demo {
                self.dock.dbm.uform = None;
                cx.notify();
                return;
            }
            tag = format!("dbm:updateuser:{ctr}");
            sql = q;
        } else {
            let name = f.name.read(cx).value().trim().to_string();
            let host = if pg { String::new() } else { ips[0].clone() };
            let pw = f.password.read(cx).value().to_string();
            let req = if f.save_pw {
                match dbsecret::key(&name, &host) {
                    Some(k) => Some((k, zeroize::Zeroizing::new(dbsecret::content(&name, &host, &pw)), false)),
                    None => return fail(self, tr("用户名或主机里有不能用于保存的字符(只支持字母、数字和 _ . % -),请改一下,或关掉「保存密码」", "Username or host contains characters that cannot be saved (only letters, digits, and _ . % - are supported). Update it or turn off Save Password.").into(), cx),
                }
            } else {
                None
            };
            let q = if pg {
                inst.kind.create_user_with_grants_sql(&name, "", &pw, &f.grants)
            } else {
                ips.iter().try_fold(String::new(), |acc, h| inst.kind.create_user_with_grants_sql(&name, h, &pw, &f.grants).map(|x| acc + &x))
            };
            let q = match q {
                Ok(q) => q,
                Err(e) => return fail(self, e, cx),
            };
            hba = if pg && !ips.is_empty() {
                match &f.hba {
                    Some(Ok(t)) => match crate::dbconf::write_script(inst.kind, &ctr, 1, &crate::dbconf::hba_apply(t, &name, &ips)) {
                        Ok(sc) => Some(sc),
                        Err(e) => return fail(self, e, cx),
                    },
                    Some(Err(e)) => return fail(self, if is_en() { format!("Cannot read pg_hba.conf to restrict allowed IPs: {e}") } else { format!("读不到 pg_hba.conf,没法限制授权 IP:{e}") }, cx),
                    None => return fail(self, tr("正在读取 pg_hba.conf,稍等再试", "Loading pg_hba.conf, please try again shortly").into(), cx),
                }
            } else {
                None
            };
            self.dock.dbm.done_save = DoneSave::No;
            if self.demo {
                let m = &mut self.dock.dbm;
                m.uform = None;
                m.done = Some((f.grants.iter().map(|g| g.db.as_str()).collect::<Vec<_>>().join(", "), name, pw));
                m.done_kind = 2;
                if let Some((k, _, _)) = req {
                    m.saved.get_or_insert_with(Default::default).insert(k);
                    m.done_save = DoneSave::Saved;
                }
                cx.notify();
                return;
            }
            tag = format!("dbm:newuser:{ctr}");
            sql = q;
            let m = &mut self.dock.dbm;
            m.pending = Some((f.grants.iter().map(|g| g.db.as_str()).collect::<Vec<_>>().join(", "), name, pw));
            m.save_req = req;
        }
        let Some(d) = self.dbm_docker() else { return };
        let m_hba = hba.is_some();
        match hba {
            Some(script) => {
                d.host_run(&format!("dbm:hbawrite:{ctr}"), script, 60);
                let m = &mut self.dock.dbm;
                m.inflight.push(format!("dbm:hbawrite:{ctr}"));
                m.next_sql = (!sql.is_empty()).then(|| (tag.clone(), sql));
            }
            None => {
                d.db_run(&tag, inst.kind.exec_args(&ctr), Some(sql));
                self.dock.dbm.inflight.push(tag);
            }
        }
        let m = &mut self.dock.dbm;
        let _ = m_hba;
        m.busy = true;
        m.form_err = None;
        cx.notify();
    }

    /// 确认后删除用户
    fn dbm_udrop_run(&mut self, user: String, host: String, cx: &mut Context<Self>) {
        self.dock.dbm.udrop_ask = None;
        let Some(inst) = self.dbm_inst() else { return };
        let sql = match inst.kind.drop_user_sql(&user, &host) {
            Ok(q) => q,
            Err(e) => {
                self.dock.dbm.reset_err = Some(e);
                cx.notify();
                return;
            }
        };
        let host_key = if inst.kind == DbKind::Postgres { String::new() } else { host.clone() };
        let del = dbsecret::key(&user, &host_key).filter(|k| self.dock.dbm.saved.as_ref().is_some_and(|s| s.contains(k)));
        if self.demo {
            if let Some(Ok(v)) = &mut self.dock.dbm.users {
                v.retain(|u| !(u.name == user && u.host == host));
            }
            if let (Some(k), Some(s)) = (&del, self.dock.dbm.saved.as_mut()) {
                s.remove(k);
            }
            cx.notify();
            return;
        }
        let tag = format!("dbm:dropuser:{}", inst.container.name);
        if let Some(d) = self.dbm_docker() {
            d.db_run(&tag, inst.kind.exec_args(&inst.container.name), Some(sql));
            let m = &mut self.dock.dbm;
            m.inflight.push(tag);
            m.busy = true;
            m.reset_err = None;
            m.del_key = del;
        }
        cx.notify();
    }

    fn dbm_udrop_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (user, host) = self.dock.dbm.udrop_ask.clone()?;
        let inst = self.dbm_inst()?;
        let mysql = inst.kind != DbKind::Postgres;
        let spec = crate::confirm::Confirm {
            ids: ["dbm-udrop-cancel", "dbm-udrop-ok"],
            title: tr("删除用户", "Delete User"),
            tile: Self::icon_tile(IconName::Users, c::danger(), c::danger().opacity(0.18)).into_any_element(),
            name: if mysql { format!("{user}@{host}").into() } else { user.clone().into() },
            detail: inst.kind.label().into(),
            points: vec![
                (IconName::KeyRound, c::danger(), tr("用这个用户连接的应用会立即连不上", "Applications connecting with this user will lose access immediately").into()),
                (IconName::Database, c::accent(), if mysql { tr("它的库不会被删除", "Its databases will not be deleted").into() } else { tr("它还拥有库或对象时会删除失败,需要先转移或删除那些库", "Deletion will fail if this user still owns databases or objects; reassign or drop them first").into() }),
            ],
            ok_label: tr("删除用户", "Delete User"),
            kind: crate::confirm::ConfirmKind::Danger,
            extra: None,
        };
        Some(self.delete_confirm("dbm-udrop-dialog", spec, |this| this.dock.dbm.udrop_ask = None, move |this, cx| this.dbm_udrop_run(user.clone(), host.clone(), cx), cx).into_any_element())
    }

    /// 「新建用户」弹窗:用户名、(MySQL)主机、密码,可选授权一个库
    fn dbm_user_dialog(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let f = self.dock.dbm.uform.clone()?;
        let inst = self.dbm_inst()?;
        let mysql = inst.kind != DbKind::Postgres;
        let busy = self.dock.dbm.busy;
        // 读回来的现有授权 IP 填进输入框(要 &mut Window,放到本帧之后)
        if let Some(txt) = self.dock.dbm.uform.as_mut().and_then(|f| f.ips_fill.take()) {
            let a = f.ips.clone();
            window.defer(cx, move |w, cx| a.update(cx, |s, cx| s.set_value(&txt, w, cx)));
        }
        let ips_loading = f.edit.is_some() && f.ips_orig.is_none() && !matches!(f.hba, Some(Err(_)));
        use crate::ui::{FIELD_H, field_static, form_check, form_field, form_link, form_pair, select_sized, text_field};
        let ips_field = {
            let (label, hint) = if mysql {
                (tr("允许连接的主机", "Allowed Hosts"), tr("一行一个,% 表示任意。每个主机是一个独立账号,密码和权限相同", "One per line, % for any. Each host creates a separate account with the same password and grants.").to_string())
            } else {
                (tr("允许连接的 IP", "Allowed IPs"), match &f.hba {
                    Some(Err(e)) => if is_en() { format!("Cannot read pg_hba.conf: {e}") } else { format!("读不到 pg_hba.conf,不能设置:{e}") },
                    _ => tr("一行一个 IP 或网段。0.0.0.0/0 表示授权所有(= 不限制,也可以留空)。只管 Otter 写的规则;经 Docker 端口映射进来时,PostgreSQL 看到的可能是网关地址", "One IP or CIDR per line. 0.0.0.0/0 allows all (same as blank). Only manages rules written by Otter; via Docker port mapping, PostgreSQL may see the gateway address.").to_string(),
                })
            };
            let area = div().h(px(72.0)).rounded(px(t::RADIUS_MD)).bg(c::field()).border_1().border_color(c::field_border()).text_size(px(t::TYPE_BODY)).font_family(MONO).child(Textarea::new(&f.ips).appearance(false).with_size(px(t::TYPE_BODY / 0.875)).h_full());
            let hba_err = matches!(f.hba, Some(Err(_)));
            form_field(label)
                .when_note(!mysql, tr("可不填", "Optional"))
                .hint(if hba_err { String::new() } else { hint.clone() })
                .err(hba_err.then_some(hint))
                .child(if ips_loading { div().py(px(8.0)).child(loading(tr("正在读取现有授权 IP…", "Loading allowed IPs…"))).into_any_element() } else { area.into_any_element() })
        };
        let eye = super::syspages::tip(
            super::dockerpages::icon_btn(("dbm-uf-eye", 0), if f.show_pw { IconName::EyeOff } else { IconName::Eye }, c::muted()).on_click(cx.listener(|this, _, window, cx| {
                if let Some(f) = this.dock.dbm.uform.as_mut() {
                    f.show_pw = !f.show_pw;
                    let (masked, pw) = (!f.show_pw, f.password.clone());
                    pw.update(cx, |s, cx| s.set_masked(masked, window, cx));
                }
                cx.notify();
            })),
            if f.show_pw { tr("隐藏密码", "Hide Password") } else { tr("显示密码", "Show Password") },
        );
        let regen = super::syspages::tip(
            super::dockerpages::icon_btn(("dbm-uf-regen", 0), IconName::RefreshCw, c::muted()).on_click(cx.listener(|this, _, window, cx| {
                if let Some(f) = this.dock.dbm.uform.as_ref() {
                    f.password.update(cx, |s, cx| s.set_value(&crate::dbinstall::gen_password(), window, cx));
                }
            })),
            tr("重新生成", "Regenerate"),
        );
        let pw_inner = text_field(&f.password).mono(true).suffix(eye).suffix(regen);

        // 授权:每个库一行(库名 + 权限下拉 + 移除),行不加描边;自定义档在行下多一排复选框
        let pg = !mysql;
        let levels = [
            (dbinst::Level::Read, tr("只读", "Read-only"), tr("只能查询数据", "Query data only")),
            (dbinst::Level::Write, tr("读写", "Read/Write"), tr("查询、新增、修改、删除数据,不能改表结构", "Select, insert, update, delete data; no schema changes")),
            (dbinst::Level::All, tr("全部", "All"), if pg { tr("包括建表、改表、删表,拥有这个库的全部权限", "Includes creating, altering, and dropping tables; full privileges on this database") } else { tr("包括建表、改表、删表、建索引等,拥有这个库的全部权限", "Includes creating, altering, dropping tables and indexes; full privileges on this database") }),
            (dbinst::Level::Custom, tr("自定义", "Custom"), tr("勾选允许的操作", "Select allowed operations")),
        ];
        let mut rows = div().flex().flex_col().gap(px(10.0));
        for (i, g) in f.grants.iter().enumerate() {
            let sel = levels.iter().position(|(lv, _, _)| *lv == g.level).unwrap_or(0);
            let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
            let lv_sel = select_sized(
                FIELD_H,
                "dbm-ug-lv",
                IconName::ShieldCheck,
                levels.iter().map(|(_, l, d)| crate::ui::MenuItem::new(*l).sub(*d)).collect(),
                sel,
                f.lv_open == Some(i),
                move |_, cx| {
                    e1.update(cx, |h, cx| {
                        if let Some(f) = h.dock.dbm.uform.as_mut() {
                            f.lv_open = if f.lv_open == Some(i) { None } else { Some(i) };
                            f.add_open = false;
                        }
                        cx.notify();
                    })
                },
                move |k, _, cx| {
                    e2.update(cx, |h, cx| {
                        if let Some(f) = h.dock.dbm.uform.as_mut() {
                            f.lv_open = None;
                            if let Some(g) = f.grants.get_mut(i) {
                                let lv = levels[k].0;
                                if lv == dbinst::Level::Custom && g.level != dbinst::Level::Custom && g.perms == 0 {
                                    g.perms = g.level.bits(0).max(dbinst::P_SELECT);
                                }
                                g.level = lv;
                            }
                        }
                        cx.notify();
                    })
                },
                move |_, cx| {
                    e3.update(cx, |h, cx| {
                        if let Some(f) = h.dock.dbm.uform.as_mut() {
                            if f.lv_open == Some(i) {
                                f.lv_open = None;
                            }
                        }
                        cx.notify();
                    })
                },
                None,
            );
            let rm = super::syspages::tip(
                super::dockerpages::icon_btn(("dbm-ug-rm", i), IconName::X, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(f) = this.dock.dbm.uform.as_mut() {
                        if i < f.grants.len() {
                            f.grants.remove(i);
                        }
                        f.lv_open = None;
                    }
                    cx.notify();
                })),
                tr("移除这个库", "Remove database"),
            );
            let line = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0().child(field_static(g.db.clone(), true)))
                .child(div().flex_1().min_w_0().child(lv_sel))
                .child(rm);
            let mut item = div().flex().flex_col().gap(px(10.0)).child(line);
            if g.level == dbinst::Level::Custom {
                let all = [(dbinst::P_SELECT, tr("查询", "SELECT")), (dbinst::P_INSERT, tr("新增", "INSERT")), (dbinst::P_UPDATE, tr("修改", "UPDATE")), (dbinst::P_DELETE, tr("删除", "DELETE")), (dbinst::P_STRUCT, if pg { tr("建表", "CREATE") } else { tr("表结构", "DDL") })];
                item = item.child(div().flex().flex_row().flex_wrap().gap(px(14.0)).children(all.into_iter().enumerate().map(|(k, (bit, text))| {
                    form_check(("dbm-ug-p", i * 8 + k), g.perms & bit != 0, text, "").on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(g) = this.dock.dbm.uform.as_mut().and_then(|f| f.grants.get_mut(i)) {
                            g.perms ^= bit;
                        }
                        cx.notify();
                    }))
                })));
            }
            rows = rows.child(item);
        }
        // 还能添加的库:标签行右侧「+ 添加数据库」
        let free: Vec<String> = match &self.dock.dbm.dbs {
            Some(Ok(v)) => v.iter().filter(|d| !d.system && !f.grants.iter().any(|g| g.db == d.name)).map(|d| d.name.clone()).collect(),
            _ => Vec::new(),
        };
        let add_menu = (f.add_open && !free.is_empty()).then(|| {
            let (t1, t2) = (cx.entity(), cx.entity());
            let max_len = free.iter().map(|s| s.chars().count()).max().unwrap_or(0);
            let menu_w = ((max_len as f32) * 8.5 + 36.0).clamp(180.0, 300.0);
            let items: Vec<crate::ui::MenuItem> = free.iter().map(|n| crate::ui::MenuItem::new(n.clone())).collect();
            div().absolute().top(px(24.0)).right_0().w(px(menu_w)).h(px(0.0)).child(crate::ui::dropdown_menu(
                "dbm-ug-menu",
                items,
                None,
                crate::ui::MenuSide::Below,
                0.0,
                move |i, _, cx| {
                    t1.update(cx, |h, cx| {
                        if let (Some(f), Some(n)) = (h.dock.dbm.uform.as_mut(), free.get(i)) {
                            f.grants.push(dbinst::Grant { db: n.clone(), level: dbinst::Level::Read, perms: dbinst::P_SELECT });
                            f.add_open = false;
                        }
                        cx.notify();
                    })
                },
                move |_, cx| {
                    t2.update(cx, |h, cx| {
                        if let Some(f) = h.dock.dbm.uform.as_mut() {
                            f.add_open = false;
                        }
                        cx.notify();
                    })
                },
            ))
        });
        let n_free = match &self.dock.dbm.dbs {
            Some(Ok(v)) => v.iter().filter(|d| !d.system && !f.grants.iter().any(|g| g.db == d.name)).count(),
            _ => 0,
        };
        let add = (n_free > 0).then(|| {
            div().relative().flex().flex_row().justify_end().child(form_link("dbm-ug-add", Some(IconName::Plus), tr("添加数据库", "Add Database")).on_click(cx.listener(|this, _, _, cx| {
                if let Some(f) = this.dock.dbm.uform.as_mut() {
                    f.add_open = !f.add_open;
                    f.lv_open = None;
                }
                cx.notify();
            }))).children(add_menu)
        });
        let hint = if pg { tr("只对现有的库授权;表权限覆盖现有和以后管理员建的表", "Grants apply to existing databases only; table privileges cover current and future admin-created tables") } else { tr("只对现有的库授权,以后新建的库不会自动授权", "Grants apply to existing databases only; newly created databases are not granted automatically") };
        let mut grant = form_field(tr("数据库权限", "Database Privileges")).note(tr("可不选", "Optional")).hint(hint);
        if let Some(a) = add {
            grant = grant.action(a);
        }
        grant = if f.grants.is_empty() {
            grant.child(field_static(if n_free == 0 { tr("还没有可授权的数据库", "No databases available to grant") } else { tr("不授权任何库;点右上角「添加数据库」", "No database grants; click Add Database above") }, false))
        } else {
            grant.child(rows)
        };
        let editing = f.edit.is_some();
        let mut body = crate::ui::form_body();
        match &f.edit {
            Some((u, h)) => body = body.child(form_field(tr("用户", "User")).hint(tr("改密码请用列表里的「重置密码」", "Use Reset Password in the table to change the password")).child(field_static(if mysql { format!("{u}@{h}") } else { u.clone() }, true))),
            None => {
                body = body.child(form_pair(form_field(tr("用户名", "Username")).required().child(text_field(&f.name).mono(true)), form_field(tr("密码", "Password")).required().child(pw_inner)));
                body = body.child(
                    form_check(
                        "dbm-uf-save",
                        f.save_pw,
                        tr("保存密码到服务器", "Save password on server"),
                        if f.save_pw { tr("存到服务器的 /opt/otter/databases/secrets/(只有 root 能读),以后可以在列表里查看和复制", "Stored in /opt/otter/databases/secrets/ on the server (root-only); view and copy later from the list") } else { tr("不保存:密码只在创建后显示这一次,数据库里只存哈希,以后拿不到,只能重置密码", "Not saved: password is shown only once after creation; only its hash is stored in the database") },
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(f) = this.dock.dbm.uform.as_mut() {
                            f.save_pw = !f.save_pw;
                        }
                        cx.notify();
                    })),
                );
            }
        }
        body = body.child(ips_field).child(if editing && f.orig.is_none() && self.dock.dbm.form_err.is_none() { div().py(px(12.0)).child(loading(tr("正在读取现有权限…", "Loading current privileges…"))).into_any_element() } else { grant.into_any_element() });
        let err = self.dock.dbm.form_err.clone();
        let left: (SharedString, Rgba) = match err {
            Some(e) => (e.into(), c::danger()),
            None if editing => (tr("只改有变化的授权 IP 和库权限", "Only changed IPs and database grants will be updated").into(), c::ghost()),
            None if f.save_pw => (tr("创建后会显示一次密码,也已保存到服务器", "Password will be shown once after creation and saved on the server").into(), c::ghost()),
            None => (tr("密码只在创建成功后显示一次", "Password is shown only once after creation").into(), c::ghost()),
        };
        let enabled = !(editing && (f.orig.is_none() || ips_loading));
        let ok = crate::ui::pri_btn("dbm-uf-ok", if editing { tr("保存", "Save") } else { tr("创建", "Create") }, enabled, busy.then(|| SharedString::from(if editing { tr("保存中", "Saving") } else { tr("创建中", "Creating") }))).on_click(cx.listener(|this, _, _, cx| this.dbm_user_submit(cx)));
        let cancel = crate::node_form::ctl_btn("dbm-uf-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| this.dbm_close_uform(cx)));
        let head = crate::ui::form_head(
            if editing { tr("编辑用户", "Edit User") } else { tr("新建用户", "New User") },
            format!("{} · {}", inst.container.name, inst.kind.label()),
            cx.listener(|this, _, _, cx| this.dbm_close_uform(cx)),
        );
        let foot = crate::ui::form_foot(Some(left), [cancel.into_any_element(), ok.into_any_element()]);
        let body = div().id("dbm-uf-body").flex_1().min_h_0().overflow_y_scroll().child(body);
        let esc = cx.listener(|this: &mut Self, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.dbm_close_uform(cx);
                cx.stop_propagation();
            }
        });
        Some(crate::ui::modal("dbm-uform", 560.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element())
    }

    /// 调试(截图用):演示数据下直接打开某个弹层
    pub(crate) fn debug_dbm(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inst) = self.dbm_current() else { return };
        self.dock.dbm.reset(&inst.container.name);
        self.dbm_demo(&inst);
        match kind {
            "newdb" => self.dbm_open_form(window, cx),
            "newuser" | "newuser2" => {
                self.dock.dbm.sub = 1;
                self.dbm_open_uform(window, cx);
                if kind == "newuser2" {
                    if let Some(f) = self.dock.dbm.uform.as_mut() {
                        f.grants = vec![
                            dbinst::Grant { db: "app".into(), level: dbinst::Level::Custom, perms: dbinst::P_SELECT | dbinst::P_INSERT },
                            dbinst::Grant { db: "analytics".into(), level: dbinst::Level::Read, perms: 0 },
                            dbinst::Grant { db: "billing".into(), level: dbinst::Level::Write, perms: 0 },
                        ];
                    }
                }
            }
            "conn" => self.dbm_conn_open(cx),
            "backup" => self.dbm_bk_open("app".into(), cx),
            "backing" => {
                self.dbm_bk_open("app".into(), cx);
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.starting = true;
                    if let Some(Ok(d)) = b.data.as_mut() {
                        d.running.push(("app_20261125-102000.dump.part".into(), 3_400_000));
                    }
                    b.dl = Some(("app_20261125-101500.dump".into(), "x".into()));
                    b.restoring = true;
                    b.rs_file = Some("app_20261124-030000-pre.dump".into());
                }
            }
            "backup0" => {
                self.dbm_bk_open("app".into(), cx);
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.data = Some(Ok(Default::default()));
                }
            }
            "restore" => {
                self.dbm_bk_open("app".into(), cx);
                if let Some(b) = self.dock.dbm.bk.as_mut() {
                    b.restore_ask = Some("app_20261125-101500.dump".into());
                }
            }
            "created" | "reset" | "usercreated" => {
                self.dock.dbm.done = Some((if kind == "reset" { String::new() } else { "app".into() }, "app_user".into(), "Xk3-demo-password-9aQ".into()));
                self.dock.dbm.done_kind = match kind {
                    "created" => 0,
                    "reset" => 1,
                    _ => 2,
                };
            }
            "edituser" => {
                self.dock.dbm.sub = 1;
                self.dbm_open_edit("app_owner".into(), "%".into(), window, cx);
            }
            "udrop" => {
                self.dock.dbm.sub = 1;
                self.dock.dbm.udrop_ask = Some(("app_user".into(), "%".into()));
            }
            _ => {}
        }
    }

    /// 凭据卡片要用到服务器的网卡地址(内网/公网连接串):弹窗出现时读一次
    fn dbm_want_addrs(&mut self, inst: &DbInstance) {
        let m = &self.dock.dbm;
        if m.conn_addrs.is_some() || !(m.conn_open || m.done.is_some() || m.secret.is_some()) {
            return;
        }
        if self.demo {
            self.dock.dbm.conn_addrs = Some("192.168.1.10\n".into());
            return;
        }
        let tag = format!("dbm:addr:{}", inst.container.name);
        if m.inflight.contains(&tag) {
            return;
        }
        if let Some(d) = self.dbm_docker() {
            d.shell_run(&tag, dbinst::ADDR_SCRIPT);
            self.dock.dbm.inflight.push(tag);
        }
    }

    /// 打开「连接信息」:现读容器环境变量里的管理员账号和密码
    fn dbm_conn_open(&mut self, cx: &mut Context<Self>) {
        let Some(inst) = self.dbm_inst() else { return };
        let m = &mut self.dock.dbm;
        m.conn_open = true;
        m.conn_show = false;
        m.conn_menu = false;
        m.conn = None;
        if self.demo {
            self.dock.dbm.conn = Some(Ok(("postgres".into(), zeroize::Zeroizing::new("demo-password-123".into()))));
        } else if let Some(d) = self.dbm_docker() {
            let tag = format!("dbm:conn:{}", inst.container.name);
            d.db_run(&tag, inst.kind.conn_args(&inst.container.name), None);
            self.dock.dbm.inflight.push(tag);
        }
        cx.notify();
    }

    /// 查看服务器上已保存的用户密码(现读,只放内存)
    fn dbm_secret_open(&mut self, user: String, host: String, db: Option<String>, cx: &mut Context<Self>) {
        let Some(inst) = self.dbm_inst() else { return };
        self.dock.dbm.secret_db = db;
        let Some(key) = dbsecret::key(&user, &host) else { return };
        if self.demo {
            self.dock.dbm.secret = Some((user, host, Some(Ok(zeroize::Zeroizing::new("Xk3-demo-password-9aQ".into())))));
        } else {
            self.dock.dbm.secret = Some((user, host, None));
            let cont = inst.container.name.clone();
            if let (Ok(script), Some(d)) = (dbsecret::read_script(&cont, &key), self.dbm_docker()) {
                let tag = format!("dbm:readpw:{cont}");
                d.host_run(&tag, script, 30);
                self.dock.dbm.inflight.push(tag);
            }
        }
        cx.notify();
    }

    /// 「连接信息」:现读的管理员账号和密码
    fn dbm_conn_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.dock.dbm.conn_open {
            return None;
        }
        let (status, user, pw) = match &self.dock.dbm.conn {
            None => (CredStatus::Loading, String::new(), None),
            Some(Err(e)) => (CredStatus::Error(e.clone()), String::new(), None),
            Some(Ok((u, p))) => (CredStatus::Ready, u.clone(), (!p.is_empty()).then(|| p.to_string())),
        };
        let card = CredCard { title: tr("连接信息", "Connection Info"), desc: Some(tr("管理员账号取自容器的环境变量,只在这里显示,关闭后不保留。", "Admin credentials are read from container environment variables and are not stored after closing.").into()), db: None, user, pw, status, foot: None, close: CredClose::Conn, pw_missing: tr("容器环境变量里没有", "Not set in container env"), uri_user: None };
        self.dbm_cred_card(card, cx)
    }

    /// 凭据卡片(「连接信息」「数据库已创建」「密码已重置」共用):标题行带关闭、说明、字段列表(主机/端口/用户名/密码,各带复制,
    /// 主机行有「复制连接串」,可选本机/内网/公网地址)。`one_time` 时底部多一个「我已保存」,提醒密码只显示这一次。
    fn dbm_cred_card(&mut self, card: CredCard, cx: &mut Context<Self>) -> Option<AnyElement> {
        let inst = self.dbm_inst()?;
        let host = self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.node()).and_then(|id| self.groups.iter().flat_map(|g| g.nodes.iter()).find(|n| n.id == id)).map(|n| crate::ctl::split_user_host(&n.user_host).1).unwrap_or_default();
        let local_only = inst.container.ports.iter().find(|p| p.contains("->")).is_some_and(|p| p.starts_with("127.0.0.1:"));
        let show = self.dock.dbm.conn_show;
        let CredCard { title, desc, db, user, pw, status, foot, close, pw_missing, uri_user } = card;
        let uri_db = db.clone().unwrap_or_default();
        let ready = matches!(status, CredStatus::Ready);
        let do_close = move |this: &mut Self, cx: &mut Context<Self>| {
            let m = &mut this.dock.dbm;
            match close {
                CredClose::Conn => {
                    m.conn_open = false;
                    m.conn = None;
                }
                CredClose::Done => {
                    m.done = None;
                    m.done_save = DoneSave::No;
                }
                CredClose::Secret => m.secret = None,
            }
            m.conn_show = false;
            m.conn_menu = false;
            cx.notify();
        };
        // 一行一个字段:描边小框,左边标签、中间等宽值、右边操作(显示/复制)
        let row = |id: &'static str, k: &'static str, v: String, copy: Option<String>, extra: Option<AnyElement>| {
            div()
                .h(px(42.0))
                .pl(px(14.0))
                .pr(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .child(div().w(px(52.0)).flex_shrink_0().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(k))
                .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_BODY)).child(v))
                .children(extra)
                .children(copy.map(|text| super::syspages::tip(super::dockerpages::icon_btn((id, 0), IconName::Copy, c::muted()), tr("复制", "Copy")).on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))))))
        };
        let head = crate::ui::form_head(title, format!("{} · {}", inst.kind.label(), inst.container.name), cx.listener(move |this, _, _, cx| do_close(this, cx)));

        // 地址:本机 / 内网 / 公网各占一行,每行两个按钮——复制地址、复制用这个地址拼好的连接串
        let node_host = host.clone();
        let (private, public) = self.dock.dbm.conn_addrs.as_deref().map(|o| dbinst::classify_addrs(o, &node_host)).unwrap_or_default();
        let mut addrs: Vec<(String, &'static str)> = vec![("127.0.0.1".into(), tr("本机", "Local"))];
        if !local_only {
            addrs.extend(private.into_iter().map(|a| (a, tr("内网", "Private"))));
            addrs.extend(public.into_iter().map(|a| (a, tr("公网", "Public"))));
        }
        // 节点连接地址不在列表里(例如读地址失败、或是 IPv6)时也要有一行
        if !local_only && !addrs.iter().any(|(a, _)| *a == host) {
            addrs.push((host.clone(), tr("主机", "Host")));
        }
        let port = inst_port(&inst);
        let secret = std::rc::Rc::new(zeroize::Zeroizing::new(pw.clone().unwrap_or_default()));
        let mut fields = div().flex().flex_col().gap(px(8.0));
        if let Some(db) = db.filter(|d| !d.is_empty()) {
            fields = fields.child(row("dbm-cred-db", tr("数据库", "Database"), db.clone(), Some(db), None));
        }
        const ADDR_IDS: [&str; 8] = ["dbm-cred-a0", "dbm-cred-a1", "dbm-cred-a2", "dbm-cred-a3", "dbm-cred-a4", "dbm-cred-a5", "dbm-cred-a6", "dbm-cred-a7"];
        const URI_IDS: [&str; 8] = ["dbm-cred-u0", "dbm-cred-u1", "dbm-cred-u2", "dbm-cred-u3", "dbm-cred-u4", "dbm-cred-u5", "dbm-cred-u6", "dbm-cred-u7"];
        for (i, (a, label)) in addrs.iter().take(8).enumerate() {
            let uri_btn = ready.then(|| {
                let (kind, port, user, secret, a, uri_db) = (inst.kind, port.clone(), uri_user.clone().unwrap_or_else(|| user.clone()), secret.clone(), a.clone(), uri_db.clone());
                super::syspages::tip(super::dockerpages::icon_btn((URI_IDS[i], 0), IconName::Link, c::muted()), tr("复制连接串", "Copy Connection URI"))
                    .on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(dbinst::conn_uri(kind, &user, &secret, &a, &port, &uri_db, false)))))
                    .into_any_element()
            });
            fields = fields.child(row(ADDR_IDS[i], label, a.clone(), Some(a.clone()), uri_btn));
        }
        fields = fields.child(row("dbm-cred-port", tr("端口", "Port"), port.clone(), Some(port.clone()), None));
        match &status {
            CredStatus::Loading => fields = fields.child(div().py(px(10.0)).child(loading(tr("正在读取账号…", "Loading credentials…")))),
            CredStatus::Error(e) => fields = fields.child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::danger()).child(e.clone())),
            CredStatus::Ready => {
                if !user.is_empty() {
                    fields = fields.child(row("dbm-cred-user", tr("用户名", "Username"), user.clone(), Some(user.clone()), None));
                }
                match &pw {
                    None => fields = fields.child(row("dbm-cred-pw", tr("密码", "Password"), tr("未取到", "Unavailable").into(), None, Some(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(pw_missing).into_any_element()))),
                    Some(pw) => {
                        let eye = super::dockerpages::icon_btn(("dbm-cred-eye", 0), if show { IconName::EyeOff } else { IconName::Eye }, c::muted()).on_click(cx.listener(|this, _, _, cx| {
                            this.dock.dbm.conn_show = !this.dock.dbm.conn_show;
                            cx.notify();
                        }));
                        fields = fields.child(row("dbm-cred-pw", tr("密码", "Password"), if show { pw.clone() } else { "••••••••••••".into() }, Some(pw.clone()), Some(eye.into_any_element())));
                    }
                }
            }
        }
        let mut body = crate::ui::form_body().gap(px(14.0));
        if let Some(d) = desc {
            body = body.child(div().text_size(px(t::TYPE_BODY)).text_color(c::muted()).child(d));
        }
        body = body.child(fields);
        let active_nid = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| match t.kind {
            crate::workspace::TabKind::Node(id) => Some(id),
            _ => None,
        });
        let port_num = port.parse::<u16>().ok().filter(|&p| p > 0);
        let has_host_port = inst.container.ports.iter().any(|p| p.contains("->"));
        let docker_rhost = format!("{}{}", crate::tunnel::DOCKER_HOST_PREFIX, inst.container.name);
        if let Some((nid, pnum)) = active_nid.zip(port_num) {
            let existing = self.tunnel_find_local(nid, pnum);
            if let Some((trow, tsnap)) = existing {
                let tid = trow.id;
                let lp_str = trow.local_port.to_string();
                let addr_str = format!("127.0.0.1:{lp_str}");
                let remote_disp = match crate::tunnel::docker_target(&trow.remote_host) {
                    Some(cname) => match &tsnap.resolved_remote {
                        Some(ip) => if is_en() { format!("→ container {cname}:{} ({ip})", trow.remote_port) } else { format!("→ 容器 {cname}:{} ({ip})", trow.remote_port) },
                        None => if is_en() { format!("→ container {cname}:{}", trow.remote_port) } else { format!("→ 容器 {cname}:{}", trow.remote_port) },
                    },
                    None => format!("→ {}:{}", trow.remote_host, trow.remote_port),
                };
                let fix_tip: Option<&'static str> = if !has_host_port && trow.remote_host != docker_rhost {
                    if trow.remote_host == "127.0.0.1" {
                        Some(tr("未映射宿主机端口，需改为容器直连（自动跟随内网 IP）", "No host port mapped; switch to direct container connection (tracks container IP automatically)"))
                    } else {
                        Some(tr("当前使用固定内网 IP，容器重建后可能失效", "Using static container IP; may break after container rebuild"))
                    }
                } else {
                    None
                };
                let fix_banner = fix_tip.map(|msg| {
                    let target_go = docker_rhost.clone();
                    div()
                        .w_full()
                        .min_w_0()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::warn_soft())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon(IconName::TriangleAlert, 13.0, c::warn()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::warn())
                                        .child(msg),
                                ),
                        )
                        .child(
                            div()
                                .id("dbm-tun-fix-cip")
                                .h(px(24.0))
                                .px(px(9.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .rounded(px(t::RADIUS_SM))
                                .bg(c::warn().opacity(0.16))
                                .cursor_pointer()
                                .text_size(px(t::TYPE_MICRO))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c::warn())
                                .hover(|s| s.bg(c::warn().opacity(0.24)))
                                .child(tr("切换为容器直连", "Use Container Direct"))
                                .on_click(cx.listener(move |this, _, _, cx| this.tunnel_update_remote_host(tid, target_go.clone(), cx))),
                        )
                });
                if tsnap.state.is_running() {
                    let copy_uri_btn = ready.then(|| {
                        let (kind, lp_s, u, sec, udb) = (inst.kind, lp_str.clone(), uri_user.clone().unwrap_or_else(|| user.clone()), secret.clone(), uri_db.clone());
                        div()
                            .id("dbm-tun-copy-uri")
                            .h(px(24.0))
                            .px(px(8.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::online())
                            .cursor_pointer()
                            .text_size(px(t::TYPE_MICRO))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c::on_accent())
                            .hover(|s| s.opacity(0.9))
                            .child(icon(IconName::Link, 11.0, c::on_accent()))
                            .child(tr("复制隧道连接串", "Copy Tunnel URI"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(dbinst::conn_uri(kind, &u, &sec, "127.0.0.1", &lp_s, &udb, false)));
                                this.dock.notice = Some((tr("已复制 SSH 隧道连接串", "Copied SSH tunnel URI").into(), std::time::Instant::now()));
                                cx.notify();
                            }))
                    });
                    let addr_cp = addr_str.clone();
                    let last_err = tsnap.last_err.clone();
                    body = body.child(
                        div()
                            .px(px(14.0))
                            .py(px(12.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::online_soft())
                            .border_1()
                            .border_color(c::online().opacity(0.35))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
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
                                            .gap(px(6.0))
                                            .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(c::online()))
                                            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::online()).child(tr("SSH 隧道运行中", "SSH Tunnel Running"))),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .children(copy_uri_btn)
                                            .child(
                                                super::syspages::tip(super::dockerpages::icon_btn(("dbm-tun-cp", 0), IconName::Copy, c::online()), tr("复制隧道地址", "Copy Tunnel Address")).on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(addr_cp.clone()));
                                                    this.dock.notice = Some((tr("已复制隧道地址", "Copied tunnel address").into(), std::time::Instant::now()));
                                                    cx.notify();
                                                })),
                                            )
                                            .child(
                                                div()
                                                    .id("dbm-tun-stop")
                                                    .h(px(24.0))
                                                    .px(px(7.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(t::RADIUS_SM))
                                                    .cursor_pointer()
                                                    .text_size(px(t::TYPE_MICRO))
                                                    .text_color(c::danger())
                                                    .hover(|s| s.bg(c::danger().opacity(0.12)))
                                                    .child(tr("停止", "Stop"))
                                                    .on_click(cx.listener(move |this, _, _, cx| this.tunnel_stop_id(tid, cx))),
                                            )
                                            .child(
                                                super::syspages::tip(super::dockerpages::icon_btn(("dbm-tun-del-r", 0), IconName::Trash, c::danger()), tr("删除隧道", "Delete Tunnel"))
                                                    .on_click(cx.listener(move |this, _, _, cx| this.tunnel_delete_id(tid, cx))),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CAPTION))
                                    .child(div().flex_shrink_0().text_color(c::text()).child(addr_str))
                                    .child(div().flex_1().min_w_0().truncate().text_color(c::muted()).child(remote_disp)),
                            )
                            .children(fix_banner)
                            .when_some(last_err, |d, err| {
                                d.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::danger().opacity(0.08))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(icon(IconName::TriangleAlert, 12.0, c::danger()))
                                        .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(err)),
                                )
                            }),
                    );
                } else {
                    let active = tsnap.state.is_active();
                    let err_msg = match &tsnap.state {
                        crate::tunnel::TunnelState::Error(e) => Some(e.clone()),
                        _ => None,
                    };
                    let has_err = err_msg.is_some();
                    let status_label = match &tsnap.state {
                        crate::tunnel::TunnelState::Connecting => tr("连接中…", "Connecting…").to_string(),
                        crate::tunnel::TunnelState::Reconnecting(n) => if is_en() { format!("Reconnecting (#{n})…") } else { format!("重连中 (#{n})…") },
                        crate::tunnel::TunnelState::Error(_) => tr("重试启动", "Retry").to_string(),
                        _ => tr("一键启动隧道", "Start Tunnel").to_string(),
                    };
                    let trow_edit = trow.clone();
                    body = body.child(
                        div()
                            .px(px(14.0))
                            .py(px(12.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(if has_err { c::danger().opacity(0.08) } else { c::field() })
                            .border_1()
                            .border_color(if has_err { c::danger().opacity(0.35) } else { c::border() })
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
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
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(icon(IconName::ArrowRightLeft, 13.0, if has_err { c::danger() } else { c::accent() }))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(t::TYPE_CONTROL))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(if has_err { c::danger() } else { c::text() })
                                                            .child(if has_err {
                                                                if is_en() { format!("Tunnel failed · {}", trow.name) } else { format!("隧道启动失败 · {}", trow.name) }
                                                            } else {
                                                                if is_en() { format!("Tunnel ready · {}", trow.name) } else { format!("已有隧道 · {}", trow.name) }
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(MONO)
                                                    .text_size(px(t::TYPE_CAPTION))
                                                    .text_color(c::muted())
                                                    .child(format!("{addr_str} {remote_disp}")),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.0))
                                            .child(
                                                super::syspages::tip(super::dockerpages::icon_btn(("dbm-tun-edit-s", 0), IconName::Pencil, c::muted()), tr("编辑隧道端口", "Edit Tunnel Port"))
                                                    .on_click(cx.listener(move |this, _, window, cx| this.tunnel_open_modal(Some(trow_edit.clone()), window, cx))),
                                            )
                                            .child(
                                                super::syspages::tip(super::dockerpages::icon_btn(("dbm-tun-del-s", 0), IconName::Trash, c::danger()), tr("删除隧道", "Delete Tunnel"))
                                                    .on_click(cx.listener(move |this, _, _, cx| this.tunnel_delete_id(tid, cx))),
                                            )
                                            .child(if active {
                                                div()
                                                    .id("dbm-tun-cancel")
                                                    .h(px(28.0))
                                                    .px(px(10.0))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(t::RADIUS_SM))
                                                    .bg(c::field())
                                                    .border_1()
                                                    .border_color(c::border())
                                                    .cursor_pointer()
                                                    .text_size(px(t::TYPE_CAPTION))
                                                    .text_color(c::muted())
                                                    .hover(|s| s.text_color(c::danger()).border_color(c::danger().opacity(0.4)))
                                                    .child(if is_en() { format!("{status_label} (Cancel)") } else { format!("{status_label} (取消)") })
                                                    .on_click(cx.listener(move |this, _, _, cx| this.tunnel_stop_id(tid, cx)))
                                            } else {
                                                div()
                                                    .id("dbm-tun-start")
                                                    .h(px(28.0))
                                                    .px(px(12.0))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(t::RADIUS_SM))
                                                    .bg(c::accent())
                                                    .cursor_pointer()
                                                    .text_size(px(t::TYPE_CAPTION))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(c::on_accent())
                                                    .hover(|s| s.opacity(0.9))
                                                    .child(status_label)
                                                    .on_click(cx.listener(move |this, _, _, cx| this.tunnel_start_id(tid, cx)))
                                            }),
                                    ),
                            )
                            .children(fix_banner)
                            .when_some(err_msg, |d, err| {
                                d.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .px(px(10.0))
                                        .py(px(6.0))
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::danger().opacity(0.08))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(icon(IconName::TriangleAlert, 12.0, c::danger()))
                                        .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(err)),
                                )
                            }),
                    );
                }
            } else {
                let tun_name = format!("{} ({})", inst.kind.label(), inst.container.name);
                let tun_name_custom = tun_name.clone();
                let target_rhost = if has_host_port { "127.0.0.1".to_string() } else { docker_rhost.clone() };
                let hint_text: SharedString = if !has_host_port {
                    if is_en() { format!("No host port mapped; will connect directly to {} on the container network", inst.container.name) } else { format!("容器未映射宿主机端口，将动态解析 {} 内网直连", inst.container.name) }.into()
                } else if local_only {
                    tr("端口仅绑定在服务器本机(127.0.0.1)，需通过隧道访问", "Port is bound to localhost (127.0.0.1) only; connect via SSH tunnel").into()
                } else {
                    tr("无需向公网开放数据库防火墙端口", "No need to expose database ports on the public firewall").into()
                };
                let rhost_custom = target_rhost.clone();
                let rhost_quick = target_rhost;
                body = body.child(
                    div()
                        .px(px(14.0))
                        .py(px(12.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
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
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(icon(IconName::ArrowRightLeft, 13.0, c::accent()))
                                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("SSH 隧道安全连接", "Secure SSH Tunnel"))),
                                )
                                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(hint_text)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("dbm-tun-custom")
                                        .h(px(28.0))
                                        .px(px(9.0))
                                        .flex()
                                        .items_center()
                                        .rounded(px(t::RADIUS_SM))
                                        .cursor_pointer()
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::secondary())
                                        .hover(|s| s.bg(c::field_hover()).text_color(c::text()))
                                        .child(tr("自定义", "Custom"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            do_close(this, cx);
                                            this.tunnel_open_preset_to(nid, tun_name_custom.clone(), rhost_custom.clone(), pnum, window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("dbm-open-tunnel")
                                        .h(px(28.0))
                                        .px(px(11.0))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::accent())
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .text_size(px(t::TYPE_CAPTION))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c::on_accent())
                                        .child(icon(IconName::ArrowRightLeft, 11.0, c::on_accent()))
                                        .child(tr("一键开启隧道", "Start Tunnel"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.tunnel_quick_create_local_to(nid, tun_name.clone(), rhost_quick.clone(), pnum, cx);
                                        })),
                                ),
                        ),
                );
            }
        }
        let foot = foot.map(|(hint, col, btn)| {
            crate::ui::form_foot(
                Some((hint.into(), col)),
                [crate::ui::pri_btn("dbm-cred-ok", btn, true, None).on_click(cx.listener(move |this, _, _, cx| do_close(this, cx))).into_any_element()],
            )
        });
        let esc = cx.listener(move |this: &mut Self, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                do_close(this, cx);
                cx.stop_propagation();
            }
        });
        let body = div().id("dbm-cred-body").flex_1().min_h_0().overflow_y_scroll().child(body);
        let mut parts = vec![head.into_any_element(), body.into_any_element()];
        parts.extend(foot.map(|f| f.into_any_element()));
        Some(crate::ui::modal("dbm-cred", 540.0, esc, parts).into_any_element())
    }

    /// 数据库页的弹层:新建数据库抽屉、创建成功后的一次性密码
    pub(crate) fn dbm_overlays(&mut self, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v = Vec::new();
        v.extend(self.dbm_drawer(window, cx));
        v.extend(self.dbm_conf_drawer(cx));
        v.extend(self.dbm_done_dialog(cx));
        v.extend(self.dbm_reset_dialog(cx));
        v.extend(self.dbm_drop_dialog(cx));
        v.extend(self.dbm_udrop_dialog(cx));
        v.extend(self.dbm_user_dialog(window, cx));
        v.extend(self.dbm_conn_dialog(cx));
        v.extend(self.dbm_secret_dialog(cx));
        v.extend(self.dbm_bk_overlays(cx));
        v
    }

    /// 「保存密码到服务器」开关卡片(新建数据库、新建用户共用)
    fn dbm_save_card(on: bool, switch: impl IntoElement) -> Div {
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::field_border())
            .bg(c::field())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(t::TYPE_CONTROL)).child(tr("保存密码到服务器", "Save password on server")))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if on {
                        tr("存到服务器的 /opt/otter/databases/secrets/(只有 root 能读),以后可以在列表里查看和复制", "Stored in /opt/otter/databases/secrets/ on the server (root-only); view and copy later from the list")
                    } else {
                        tr("不保存:密码只在创建后显示这一次,数据库里只存哈希,以后拿不到,只能重置密码", "Not saved: password is shown only once after creation; only its hash is stored in the database")
                    })),
            )
            .child(switch)
    }

    fn dbm_drawer(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let f = self.dock.dbm.form.clone()?;
        let busy = self.dock.dbm.busy;
        let pg = self.dbm_inst().is_some_and(|i| i.kind == DbKind::Postgres);
        let input = |i: &Entity<InputState>| crate::ui::text_field(i).into_any_element();
        let col = |label: &'static str, inner: AnyElement| div().w_full().flex_none().child(super::composeedit::field_col(label, None, inner));
        let eye = super::syspages::tip(
            super::dockerpages::icon_btn(("dbm-form-eye", 0), if f.show_pw { IconName::EyeOff } else { IconName::Eye }, c::muted()).on_click(cx.listener(|this, _, window, cx| {
                if let Some(f) = this.dock.dbm.form.as_mut() {
                    f.show_pw = !f.show_pw;
                    let (masked, pw) = (!f.show_pw, f.password.clone());
                    pw.update(cx, |s, cx| s.set_masked(masked, window, cx));
                }
                cx.notify();
            })),
            if f.show_pw { tr("隐藏密码", "Hide Password") } else { tr("显示密码", "Show Password") },
        );
        let regen = super::syspages::tip(
            super::dockerpages::icon_btn(("dbm-form-regen", 0), IconName::RefreshCw, c::muted()).on_click(cx.listener(|this, _, window, cx| {
                if let Some(f) = this.dock.dbm.form.as_ref() {
                    f.password.update(cx, |s, cx| s.set_value(&crate::dbinstall::gen_password(), window, cx));
                }
            })),
            tr("重新生成", "Regenerate"),
        );
        let pw_inner = crate::ui::text_field(&f.password).suffix(eye).suffix(regen).into_any_element();
        let su = f.superuser;
        let su_card = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::field_border())
            .bg(c::field())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(t::TYPE_CONTROL)).child(tr("拥有该库的最高权限", "Full privileges on this database")))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if su { tr("可以建表、改表结构、授权,只限这个库,不影响其他库", "Can create/alter tables and manage grants for this database only") } else { tr("只能读写这个库的数据,不能改表结构", "Read and write data only; cannot alter schema") })),
            )
            .child(Self::pill_switch("dbm-form-su", su).on_click(cx.listener(|this, _, _, cx| {
                if let Some(f) = this.dock.dbm.form.as_mut() {
                    f.superuser = !f.superuser;
                }
                cx.notify();
            })));
        let head = div()
            .h(px(52.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(16.0))
            .border_b_1()
            .border_color(c::border())
            .child(icon(IconName::Database, 16.0, c::secondary()))
            .child(div().flex_1().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(tr("新建数据库", "New Database")))
            .child(super::syspages::tip(super::dockerpages::icon_btn(("dbm-form-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.dbm_close_form(cx))), tr("关闭", "Close")));
        let body = div()
            .id("dbm-form-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .p(px(16.0))
            .child(col(tr("数据库名称", "Database Name"), input(&f.name)))
            .child(col(tr("用户名", "Username"), input(&f.user)))
            .child(col(tr("密码", "Password"), pw_inner))
            .child(Self::dbm_save_card(
                f.save_pw,
                Self::pill_switch("dbm-form-save", f.save_pw).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(f) = this.dock.dbm.form.as_mut() {
                        f.save_pw = !f.save_pw;
                    }
                    cx.notify();
                })),
            ))
            .child(su_card)
            .children(pg.then(|| {
                let focused = f.desc.focus_handle(cx).is_focused(window);
                let area = div()
                    .w_full()
                    .px(px(4.0))
                    .py(px(2.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
                    .border_1()
                    .border_color(if focused { c::accent() } else { c::field_border() })
                    .h(px(110.0))
                    .overflow_hidden()
                    .text_color(c::text())
                    .text_size(px(t::TYPE_CONTROL))
                    .child(Textarea::new(&f.desc).appearance(false).with_size(px(12.0 / 0.875)).h_full());
                div().w_full().flex_none().flex().flex_col().gap(px(6.0)).child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("描述", "Description"))).child(area)
            }));
        let ok = div()
            .id("dbm-form-ok")
            .h(px(34.0))
            .px(px(18.0))
            .flex()
            .items_center()
            .rounded(px(t::RADIUS_MD))
            .text_size(px(t::TYPE_CONTROL))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(c::accent())
            .text_color(c::on_accent())
            .cursor_pointer()
            .hover(|s| s.opacity(0.88))
            .when(busy, |d| d.opacity(0.6))
            .gap(px(8.0))
            .when(busy, |d| d.child(crate::ui::dot_spinner(("dbm-ok-spin", 0), c::on_accent())))
            .child(if busy { tr("创建中", "Creating") } else { tr("创建", "Create") })
            .on_click(cx.listener(|this, _, _, cx| this.dbm_submit(cx)));
        let err = self.dock.dbm.form_err.clone();
        let foot = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(16.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(c::border())
            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(if err.is_some() { c::danger() } else { c::ghost() }).child(err.unwrap_or_else(|| if f.save_pw { tr("创建后会显示一次密码,也已保存到服务器", "Password will be shown once after creation and saved on the server").into() } else { tr("密码只在创建成功后显示一次", "Password is shown only once after creation").into() })))
            .child(ok);
        Some(
            crate::ui::drawer("dbm-drawer", 380.0, true, cx.listener(|this, _, _, cx| this.dbm_close_form(cx)), [head.into_any_element(), body.into_any_element(), foot.into_any_element()])
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" {
                        this.dbm_close_form(cx);
                        cx.stop_propagation();
                    }
                }))
                .into_any_element(),
        )
    }

    /// 创建数据库 / 重置密码成功后,一次性显示账号和密码(库里只存哈希,之后读不回来)
    fn dbm_done_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (db, user, pw) = self.dock.dbm.done.clone()?;
        let kind = self.dock.dbm.done_kind;
        let one_time = tr("密码只在这里显示这一次,数据库里也只存哈希,请现在复制。忘了只能重置密码。", "This password is shown only once; only its hash is stored in the database. Copy it now—if lost, you must reset it.");
        let desc = match (&self.dock.dbm.done_save, kind) {
            (DoneSave::No, 1) => tr("原密码已立即失效,使用旧密码的应用需要改成新密码。新密码只在这里显示这一次,Otter 不会保存。", "The old password is no longer valid; update applications to use the new one. This password is shown only once and is not saved by Otter.").to_string(),
            (DoneSave::No, 2) => if is_en() { format!("User created. {one_time}") } else { format!("用户已创建。{one_time}") },
            (DoneSave::No, _) => one_time.to_string(),
            (DoneSave::Saving, _) => tr("正在把密码保存到服务器…", "Saving password on server…").to_string(),
            (DoneSave::Saved, 1) => tr("原密码已立即失效,使用旧密码的应用需要改成新密码。服务器上保存的密码已同步更新。", "The old password is no longer valid; update applications to use the new one. The saved password on the server has been updated.").to_string(),
            (DoneSave::Saved, 2) => tr("用户已创建,密码已保存到服务器(只有 root 能读),以后可以在「用户」页点眼睛图标查看和复制。", "User created and password saved on server (root-only). Click the eye icon in Users to view or copy it later.").to_string(),
            (DoneSave::Saved, _) => tr("密码已保存到服务器(只有 root 能读),以后可以在「用户」页(PostgreSQL 也可以在库所属用户这一行)点眼睛图标查看和复制。", "Password saved on server (root-only). Click the eye icon in Users (or on the database row for PostgreSQL) to view or copy it later.").to_string(),
            (DoneSave::Failed(e), 1) => if is_en() { format!("The old password is no longer valid. Failed to update saved password on server: {e}. Copy the new password now—it is shown only once.") } else { format!("原密码已立即失效。服务器上保存的密码没能更新:{e}。新密码只在这里显示这一次,请现在复制。") },
            (DoneSave::Failed(e), _) => if is_en() { format!("Created, but failed to save password on server: {e}. {one_time}") } else { format!("已创建,但密码没能保存到服务器:{e}。{one_time}") },
        };
        let foot = match &self.dock.dbm.done_save {
            DoneSave::Saved => Some((tr("密码已保存到服务器,可在「用户」页随时查看", "Password saved on server; view anytime in Users"), c::muted(), tr("完成", "Done"))),
            DoneSave::Saving => Some((tr("正在保存密码到服务器…", "Saving password on server…"), c::muted(), tr("完成", "Done"))),
            DoneSave::No | DoneSave::Failed(_) => Some((tr("密码只显示这一次,关闭前请保存好", "Password is shown only once; save it before closing"), c::warn(), tr("我已保存", "I've Saved It"))),
        };
        let card = CredCard {
            title: [tr("数据库已创建", "Database Created"), tr("密码已重置", "Password Reset"), tr("用户已创建", "User Created")][kind.min(2) as usize],
            desc: Some(desc),
            db: Some(db),
            user,
            pw: Some(pw),
            status: CredStatus::Ready,
            foot,
            close: CredClose::Done,
            pw_missing: "",
            uri_user: None,
        };
        self.dbm_cred_card(card, cx)
    }

    /// 看服务器上保存的密码:读回来的文件内容只放内存,关闭即丢
    fn dbm_secret_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (user, host, got) = self.dock.dbm.secret.clone()?;
        let (status, pw) = match got {
            None => (CredStatus::Loading, None),
            Some(Err(e)) => (CredStatus::Error(e), None),
            Some(Ok(p)) => (CredStatus::Ready, Some(p.to_string())),
        };
        let uri_user = Some(user.clone());
        let who = if host.is_empty() { user } else { format!("{user}@{host}") };
        let card = CredCard { title: tr("已保存的密码", "Saved Password"), desc: Some(tr("取自服务器上保存的文件(只有 root 能读),只在这里显示,关闭后不保留。", "Read from the saved file on the server (root-only); displayed here only and discarded on close.").into()), db: self.dock.dbm.secret_db.clone(), user: who, pw, status, foot: None, close: CredClose::Secret, pw_missing: tr("文件里没有密码", "No password in file"), uri_user };
        self.dbm_cred_card(card, cx)
    }

    fn dbm_state<T>(r: &Loaded<T>, cx: &mut Context<Self>) -> Option<AnyElement> {
        match r {
            None => Some(loading(tr("正在读取…", "Loading…")).into_any_element()),
            Some(Err(e)) => {
                let retry = button("dbm-retry", IconName::RefreshCw, tr("重试", "Retry")).on_click(cx.listener(|this, _, _, cx| {
                    // 当前页重读:旧结果(错误)留着,读回来再替换
                    this.dock.dbm.stale = true;
                    this.dock.dbm.retry_at = None;
                    if this.dock.dbm.sub == 2 {
                        this.dock.dbm.params = None;
                    }
                    cx.notify();
                }));
                Some(empty(IconName::TriangleAlert, tr("读取失败", "Failed to load")).desc(e.clone()).danger().action(retry).into_any_element())
            }
            Some(Ok(_)) => None,
        }
    }

    fn dbm_db_table(&self, kind: DbKind, cx: &mut Context<Self>) -> AnyElement {
        if let Some(x) = Self::dbm_state(&self.dock.dbm.dbs, cx) {
            return x;
        }
        let Some(Ok(rows)) = &self.dock.dbm.dbs else { return div().into_any_element() };
        // 默认的系统库不显示
        let rows: Vec<&DbRow> = rows.iter().filter(|d| !d.system).collect();
        if rows.is_empty() {
            return empty(IconName::Database, tr("还没有业务数据库", "No user databases yet")).desc(tr("系统自带的库已隐藏,点右上角「新建数据库」开始使用", "System databases are hidden. Click New Database to get started.")).into_any_element();
        }
        let pg = kind == DbKind::Postgres;
        // 列宽固定,多出来的宽度给「描述」(MySQL 没有描述,留一个空位),名称列不再拉宽
        let mut header = div().child(head(tr("名称", "Name")).w(px(220.0))).child(head(if pg { tr("所属用户", "Owner") } else { tr("字符集", "Charset") }).w(px(160.0)));
        if pg {
            header = header.child(head(tr("编码", "Encoding")).w(px(70.0)));
        }
        header = header.child(head(tr("排序规则", "Collation")).w(px(170.0)));
        if !pg {
            header = header.child(head(tr("表数", "Tables")).w(px(60.0)));
        }
        header = header.child(head(tr("连接", "Conns")).w(px(60.0))).child(head(tr("大小", "Size")).w(px(90.0))).child(head(if pg { tr("描述", "Description") } else { "" }).flex_1().min_w_0()).child(head(tr("操作", "Actions")).w(px(140.0)).text_right());
        let admin = self.dock.dbm.cred.clone();
        let saved = self.dock.dbm.saved.clone().unwrap_or_default();
        let body = rows
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut r = row(("dbm-db", i))
                    .child(div().w(px(220.0)).truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                    .child(div().w(px(160.0)).truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(d.extra.clone()));
                if pg {
                    r = r.child(div().w(px(70.0)).text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(d.enc.clone()));
                }
                let mono = |w: f32, v: String| div().w(px(w)).truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(v);
                r = r.child(mono(170.0, d.collate.clone()));
                if !pg {
                    r = r.child(mono(60.0, d.tables.map(|n| n.to_string()).unwrap_or_default()));
                }
                r = r.child(mono(60.0, d.conns.map(|n| n.to_string()).unwrap_or_default()));
                r = r.child(mono(90.0, d.size.map(dbinst::fmt_size).unwrap_or_default()));
                r = r.child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(d.desc.clone()));
                // 重置密码只对 PostgreSQL 有意义(库有所属用户);管理员账号的密码来自容器环境变量,重置会让它失效,不给重置
                let owner = d.extra.clone();
                let can_reset = pg && !owner.is_empty() && admin.as_deref() != Some(owner.as_str());
                let name = d.name.clone();
                // PostgreSQL:库的所属用户;MySQL:库级权限里第一个存了密码的用户
                let pw_user: Option<(String, String)> = if pg {
                    dbsecret::key(&owner, "").filter(|k| saved.contains(k)).map(|_| (owner.clone(), String::new()))
                } else {
                    d.owners.iter().find(|(u, h)| dbsecret::key(u, h).is_some_and(|k| saved.contains(&k))).cloned()
                };
                let has_pw = pw_user.is_some();
                let dbn = d.name.clone();
                let pw_user = pw_user.unwrap_or_default();
                use super::dockerpages::icon_btn_c;
                use super::syspages::tip;
                r.child(
                    div()
                        .w(px(140.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .items_center()
                        .gap(px(2.0))
                        .children(has_pw.then(|| tip(icon_btn_c(("dbm-db-secret", i), IconName::Eye, c::muted()), tr("查看已保存的密码", "View Saved Password")).on_click(cx.listener(move |this, _, _, cx| this.dbm_secret_open(pw_user.0.clone(), pw_user.1.clone(), Some(dbn.clone()), cx)))))
                        .child(tip(icon_btn_c(("dbm-db-bk", i), IconName::DatabaseBackup, c::muted()), tr("备份与恢复", "Backup & Restore")).on_click(cx.listener({
                            let n = name.clone();
                            move |this, _, _, cx| this.dbm_bk_open(n.clone(), cx)
                        })))
                        .children(can_reset.then(|| {
                            tip(icon_btn_c(("dbm-db-reset", i), IconName::KeyRound, c::muted()), tr("重置密码", "Reset Password")).on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.dbm.reset_ask = Some((owner.clone(), String::new()));
                                cx.notify();
                            }))
                        }))
                        .child(tip(icon_btn_c(("dbm-db-drop", i), IconName::Trash, c::danger()), tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
                            this.dock.dbm.drop_ask = Some(name.clone());
                            this.dock.dbm.drop_users = true;
                            cx.notify();
                        }))),
                )
            })
            .collect();
        table_flow(header, body, true).into_any_element()
    }

    fn dbm_user_table(&self, kind: DbKind, cx: &mut Context<Self>) -> AnyElement {
        if let Some(x) = Self::dbm_state(&self.dock.dbm.users, cx) {
            return x;
        }
        let Some(Ok(rows)) = &self.dock.dbm.users else { return div().into_any_element() };
        let mysql = kind != DbKind::Postgres;
        let header = div().child(head(tr("用户", "User")).flex_1().min_w_0()).child(head(if mysql { tr("主机", "Host") } else { tr("权限", "Roles") }).w(px(240.0))).child(head(tr("操作", "Actions")).w(px(140.0)).text_right());
        let saved = self.dock.dbm.saved.clone().unwrap_or_default();
        let body = rows
            .iter()
            .enumerate()
            .map(|(i, u)| {
                row(("dbm-user", i))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).child(u.name.clone()))
                    .child(div().w(px(240.0)).truncate().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::muted()).child(if mysql { u.host.clone() } else { u.flags.clone() }))
                    .child({
                        let (n, h) = (u.name.clone(), u.host.clone());
                        let (n2, h2, n3, h3) = (u.name.clone(), u.host.clone(), u.name.clone(), u.host.clone());
                        let has_pw = !u.system && dbsecret::key(&u.name, &u.host).is_some_and(|k| saved.contains(&k));
                        let (n4, h4) = (u.name.clone(), u.host.clone());
                        div()
                            .w(px(140.0))
                            .flex()
                            .flex_row()
                            .justify_end()
                            .items_center()
                            .children(u.system.then(|| tag(tr("系统", "System"))))
                            .children(has_pw.then(|| {
                                super::syspages::tip(super::dockerpages::icon_btn_c(("dbm-usecret", i), IconName::Eye, c::muted()), tr("查看已保存的密码", "View Saved Password")).on_click(cx.listener(move |this, _, _, cx| this.dbm_secret_open(n4.clone(), h4.clone(), None, cx)))
                            }))
                            .children((!u.system).then(|| {
                                super::syspages::tip(super::dockerpages::icon_btn_c(("dbm-uedit", i), IconName::Pencil, c::muted()), tr("编辑权限", "Edit Privileges")).on_click(cx.listener(move |this, _, window, cx| this.dbm_open_edit(n3.clone(), h3.clone(), window, cx)))
                            }))
                            .children((!u.system).then(|| {
                                super::syspages::tip(super::dockerpages::icon_btn_c(("dbm-reset", i), IconName::KeyRound, c::muted()), tr("重置密码", "Reset Password")).on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.dbm.reset_ask = Some((n.clone(), h.clone()));
                                    cx.notify();
                                }))
                            }))
                            .children((!u.system).then(|| {
                                super::syspages::tip(super::dockerpages::icon_btn_c(("dbm-udel", i), IconName::Trash, c::danger()), tr("删除用户", "Delete User")).on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.dbm.udrop_ask = Some((n2.clone(), h2.clone()));
                                    cx.notify();
                                }))
                            }))
                    })
            })
            .collect();
        table_flow(header, body, true).into_any_element()
    }

    fn dbm_redis(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(x) = Self::dbm_state(&self.dock.dbm.redis, cx) {
            return x;
        }
        let Some(Ok(r)) = &self.dock.dbm.redis else { return div().into_any_element() };
        // 一组「标签 + 值」:只看信息和统计,不列具体的 key
        let cell = |k: &'static str, v: String| {
            div()
                .w(px(150.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(k))
                .child(div().truncate().text_size(px(t::TYPE_BODY)).font_family(MONO).text_color(c::text()).child(if v.is_empty() { "-".to_string() } else { v }))
        };
        let group = |title: &'static str, cells: Vec<Div>| {
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .p(px(16.0))
                .rounded(px(t::RADIUS_XL))
                .when(c::is_light(), |d| d.bg(c::field()))
                .border_1()
                .border_color(c::dialog_border())
                .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::BOLD).text_color(c::muted()).child(title))
                .child(div().flex().flex_row().flex_wrap().gap_x(px(24.0)).gap_y(px(14.0)).children(cells))
        };
        let total: u64 = r.keys.iter().map(|(_, n)| n).sum();
        let looked = r.hits + r.misses;
        let rate = if looked == 0 { "-".to_string() } else { format!("{:.1}%", r.hits as f64 * 100.0 / looked as f64) };
        let max = if r.max_memory == "0B" || r.max_memory.is_empty() { tr("不限", "Unlimited").to_string() } else { r.max_memory.clone() };
        let spaces = if r.keys.is_empty() { tr("无", "None").to_string() } else { r.keys.iter().map(|(n, k)| format!("{n}: {k}")).collect::<Vec<_>>().join(" · ") };
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(group(tr("信息", "Info"), vec![cell(tr("版本", "Version"), r.version.clone()), cell(tr("角色", "Role"), r.role.clone()), cell(tr("模式", "Mode"), r.mode.clone()), cell(tr("运行天数", "Uptime (days)"), r.uptime_days.clone())]))
            .child(group(tr("内存与连接", "Memory & Clients"), vec![cell(tr("已用内存", "Used Memory"), r.memory.clone()), cell(tr("内存峰值", "Peak Memory"), r.peak_memory.clone()), cell(tr("内存上限", "Max Memory"), max), cell(tr("连接数", "Clients"), r.clients.clone())]))
            .child(group(tr("统计", "Stats"), vec![cell(tr("Key 总数", "Total Keys"), total.to_string()), cell(tr("每秒命令", "Ops / sec"), r.ops.clone()), cell(tr("累计命令", "Total Commands"), r.commands.clone()), cell(tr("命中率", "Hit Rate"), rate), cell(tr("已过期", "Expired"), r.expired.clone()), cell(tr("被淘汰", "Evicted"), r.evicted.clone())]))
            .child(div().px(px(16.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(if is_en() { format!("Keys per DB  {spaces}") } else { format!("各库 Key 数  {spaces}") }))
            .into_any_element()
    }

    /// 演示模式:不连服务器,给一份固定的示例数据
    fn dbm_demo(&mut self, inst: &DbInstance) {
        let m = &mut self.dock.dbm;
        let db = |n: &str, e: &str, s: u64, sys: bool| DbRow { name: n.into(), extra: e.into(), enc: if e.starts_with("utf") { String::new() } else { "UTF8".into() }, conns: Some(if sys { 0 } else { ((s >> 24) % 6 + 1) as _ }), size: Some(s), collate: "en_US.utf8".into(), tables: Some(5), desc: if sys { String::new() } else { match n { "app" => tr("主业务库", "Main app DB"), "analytics" => tr("报表与埋点", "Reports & telemetry"), "billing" => tr("订单与账单", "Orders & billing"), _ => tr("指标归档", "Metrics archive") }.into() }, system: sys, owners: Vec::new() };
        m.dbs = Some(Ok(vec![db("app", if inst.kind == DbKind::Postgres { "app_owner" } else { "utf8mb4" }, 482 << 20, false), db("analytics", if inst.kind == DbKind::Postgres { "app_owner" } else { "utf8mb4" }, 1260 << 20, false), db("billing", if inst.kind == DbKind::Postgres { "app_owner" } else { "utf8mb4" }, 318 << 20, false), db("metrics", if inst.kind == DbKind::Postgres { "app_owner" } else { "utf8mb4" }, 86 << 20, false), db("postgres", "postgres", 7 << 20, true)]));
        m.users = Some(Ok(vec![UserRow { name: "app_owner".into(), host: "%".into(), flags: tr("可建库", "CREATEDB").into(), system: false }, UserRow { name: "readonly".into(), host: "10.0.0.%".into(), flags: String::new(), system: false }, UserRow { name: "backup".into(), host: "localhost".into(), flags: tr("复制", "REPLICATION").into(), system: false }, UserRow { name: "postgres".into(), host: "localhost".into(), flags: tr("超级用户", "SUPERUSER").into(), system: true }]));
        m.cred = Some("postgres".into());
        m.redis = Some(Ok(RedisInfo { version: "7.2.4".into(), memory: "1.2M".into(), clients: "3".into(), uptime_days: "12".into(), role: "master".into(), mode: "standalone".into(), max_memory: "0B".into(), peak_memory: "1.5M".into(), ops: "2".into(), commands: "10432".into(), hits: 900, misses: 100, expired: "4".into(), evicted: "0".into(), keys: vec![("db0".into(), 128)] }));
    }
}

/// 实例的主端口(如 `5432`),没有映射时显示容器名
fn inst_port(d: &DbInstance) -> String {
    d.container.ports.iter().find(|p| p.contains("->")).and_then(|p| p.split("->").next()).map(|p| p.rsplit(':').next().unwrap_or(p).to_string()).unwrap_or_else(|| d.kind.port().to_string())
}

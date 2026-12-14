//! SFTP 客户端:后台任务 + 命令通道,界面通过轮询共享状态拿结果。
//!
//! 用独立的 SSH 连接(和终端标签互不影响),认证复用 `Conn`;首次连接的主机指纹确认通过
//! `status()` 的 `HostPrompt` 交给界面。每条命令各开一个任务,长时间的传输不会堵住列目录。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::logs;
use crate::terminal::ssh::{Client, Conn, HostKeyPrompt, Io, PendingHost, Step, open_authenticated, runtime};
use russh::client::Handle as SshHandle;

const CHUNK: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Connecting,
    /// 首次连接,等用户确认主机指纹
    HostPrompt(HostKeyPrompt),
    Ready,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Unix 秒
    pub mtime: Option<i64>,
    /// 形如 `drwxr-xr-x`
    pub mode: String,
    pub owner: String,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DirState {
    pub entries: Vec<RemoteEntry>,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    Up,
    Down,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferState {
    Running,
    Done,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: u64,
    pub name: String,
    pub dir: Direction,
    pub total: u64,
    pub done: u64,
    pub state: TransferState,
}

impl Cmd {
    /// 给日志用的一句话(不含文件内容)
    pub(crate) fn describe(&self) -> String {
        match self {
            Cmd::List(p) => format!("列目录 {p}"),
            Cmd::Mkdir(p) => format!("新建文件夹 {p}"),
            Cmd::Remove { path, .. } => format!("删除 {path}"),
            Cmd::Rename { from, to } => format!("重命名 {from} → {to}"),
            Cmd::Upload { locals, remote_dir } => format!("上传 {} 项到 {remote_dir}", locals.len()),
            Cmd::Download { remote, local_dir, .. } => format!("下载 {remote} → {}", local_dir.display()),
            Cmd::ReadText(p) => format!("读文本 {p}"),
            Cmd::WriteText { path, data, .. } => format!("写文本 {path} ({} 字节)", data.len()),
        }
    }
}

pub(crate) enum Cmd {
    List(String),
    Mkdir(String),
    Remove { path: String, is_dir: bool },
    /// 重命名(同目录或移动);目的已存在时拒绝,不覆盖
    Rename { from: String, to: String },
    Upload { locals: Vec<PathBuf>, remote_dir: String },
    Download { remote: String, is_dir: bool, local_dir: PathBuf },
    /// 读一个文本文件给编辑器
    ReadText(String),
    /// 把编辑后的内容(已按原文件的换行/BOM 编码)写回;`expect` 是打开时的 mtime/大小,不一致说明服务器上被改过
    WriteText { path: String, data: Vec<u8>, expect: Option<Stamp> },
}

/// 在线编辑能打开的文件大小上限
pub const EDIT_MAX: u64 = 2 * 1024 * 1024;

/// 文件的 mtime(Unix 秒)和大小:保存前比较,发现服务器上的文件被别人改过
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stamp {
    pub mtime: Option<i64>,
    pub size: u64,
}

/// 原文件的换行风格和 BOM,保存时原样还原,避免整文件 diff
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextStyle {
    pub crlf: bool,
    pub bom: bool,
}

/// 编辑相关的异步结果,界面用 `take_edit` 取走
#[derive(Clone, Debug)]
pub enum EditMsg {
    Loaded { path: String, text: String, style: TextStyle, stamp: Stamp },
    LoadFailed { path: String, err: String },
    Saved { path: String, stamp: Stamp, sudo: bool },
    /// 服务器上的文件在打开后被改过
    Conflict { path: String },
    SaveFailed { path: String, err: String },
}

/// 字节 → 编辑器文本。拒绝过大、含 NUL(二进制)、不是 UTF-8 的内容;CRLF 统一成 LF 交给编辑器
pub fn decode_text(b: &[u8]) -> Result<(String, TextStyle), String> {
    if b.len() as u64 > EDIT_MAX {
        return Err(format!("文件太大(超过 {} MB),请下载后编辑", EDIT_MAX / 1024 / 1024));
    }
    if b.contains(&0) {
        return Err("不是文本文件(含二进制内容),不能在这里编辑".into());
    }
    let (bom, body) = match b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(r) => (true, r),
        None => (false, b),
    };
    let text = std::str::from_utf8(body).map_err(|_| "不是 UTF-8 编码的文本,不能在这里编辑".to_string())?;
    // 只有每个换行都是 CRLF 才算 CRLF 文件;混用的原样保留,不动
    let (n_lf, n_crlf) = (text.matches('\n').count(), text.matches("\r\n").count());
    let crlf = n_crlf > 0 && n_crlf == n_lf;
    let text = if crlf { text.replace("\r\n", "\n") } else { text.to_string() };
    Ok((text, TextStyle { crlf, bom }))
}

/// 编辑器文本 → 写回服务器的字节(还原 CRLF 和 BOM)
pub fn encode_text(text: &str, st: TextStyle) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 8);
    if st.bom {
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    if st.crlf {
        out.extend_from_slice(text.replace('\n', "\r\n").as_bytes());
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    out
}

pub(crate) struct Shared {
    status: Mutex<Status>,
    home: Mutex<String>,
    dirs: Mutex<HashMap<String, DirState>>,
    pub(crate) transfers: Mutex<Vec<Transfer>>,
    notice: Mutex<Option<String>>,
    host_prompt: PendingHost,
    steps: Arc<Mutex<Vec<Step>>>,
    next_id: AtomicU64,
    /// 就绪后的 SFTP 会话,服务器之间中转时从这里取
    session: Mutex<Option<Arc<SftpSession>>>,
    /// 编辑器的读写结果(同一时间只有一个编辑窗口);`edit_wait` 是还没出结果的请求数,界面据此继续轮询
    edit: Mutex<Option<EditMsg>>,
    edit_wait: AtomicU64,
}

/// 界面持有的一端;丢弃它会断开连接。
pub struct Sftp {
    cmd: mpsc::UnboundedSender<Cmd>,
    sh: Arc<Shared>,
    abort: tokio::task::AbortHandle,
    /// 复用终端连接时,对应的终端连接代数;终端重连后代数变了,这个 SFTP 就作废
    epoch: Option<u32>,
}

impl Drop for Sftp {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

// ---- 纯函数 ------------------------------------------------------------------
pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn mode_string(is_dir: bool, is_link: bool, perms: impl std::fmt::Display) -> String {
    format!("{}{perms}", if is_link { 'l' } else if is_dir { 'd' } else { '-' })
}

/// 一个待上传条目:本地路径、远程路径、是否目录、字节数
#[derive(Debug, PartialEq)]
struct PlanItem {
    local: PathBuf,
    remote: String,
    is_dir: bool,
    size: u64,
}

/// 展开要上传的文件/文件夹(目录先于其内容),跳过符号链接和读不了的项。
fn plan_upload(locals: &[PathBuf], remote_dir: &str) -> Vec<PlanItem> {
    fn walk(local: &Path, remote: String, out: &mut Vec<PlanItem>) {
        let Ok(md) = std::fs::symlink_metadata(local) else { return };
        if md.file_type().is_symlink() {
            return;
        }
        if md.is_dir() {
            out.push(PlanItem { local: local.to_path_buf(), remote: remote.clone(), is_dir: true, size: 0 });
            let mut names: Vec<_> = std::fs::read_dir(local).map(|rd| rd.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
            names.sort();
            for n in names {
                let n = n.to_string_lossy().into_owned();
                walk(&local.join(&n), join_remote(&remote, &n), out);
            }
        } else if md.is_file() {
            out.push(PlanItem { local: local.to_path_buf(), remote, is_dir: false, size: md.len() });
        }
    }
    let mut out = Vec::new();
    for p in locals {
        if let Some(name) = p.file_name() {
            walk(p, join_remote(remote_dir, &name.to_string_lossy()), &mut out);
        }
    }
    out
}

/// 服务器给的文件名必须是单个普通路径分量:不能是空、`.`、`..`,不能含分隔符或 NUL。
/// 否则恶意服务器可以用 `../../x` 这类名字让下载写到本地目标目录之外。
fn safe_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None))
}

fn fmt_err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// ---- 对外接口 ----------------------------------------------------------------
impl Sftp {
    /// `shared`:复用终端已认证的连接(和它的代数),直接开 SFTP 通道,不用再连一次;None 则自己连。
    pub fn connect(conn: Conn, shared: Option<(Arc<SshHandle<Client>>, u32)>) -> Sftp {
        let epoch = shared.as_ref().map(|s| s.1);
        let shared = shared.map(|s| s.0);
        let (tx, rx) = mpsc::unbounded_channel();
        let sh = Arc::new(Shared {
            status: Mutex::new(Status::Connecting),
            home: Mutex::new(String::new()),
            dirs: Mutex::new(HashMap::new()),
            transfers: Mutex::new(Vec::new()),
            notice: Mutex::new(None),
            host_prompt: Arc::new(Mutex::new(None)),
            steps: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(1),
            session: Mutex::new(None),
            edit: Mutex::new(None),
            edit_wait: AtomicU64::new(0),
        });
        let sh2 = sh.clone();
        let join = runtime().spawn(async move {
            let label = format!("{}@{}:{}", conn.user, conn.host, conn.port);
            logs::push(logs::Level::Debug, &label, "开始连接");
            let io = Io::headless(sh2.host_prompt.clone(), sh2.steps.clone());
            if let Err(e) = session_task(&conn, &label, &io, sh2.clone(), rx, shared).await {
                logs::push(logs::Level::Error, &label, e.clone());
                // 还没走到任何一步(没有认证信息等)也要让连接页显示失败
                if io.steps_empty() {
                    io.begin_step("连接服务器");
                }
                io.fail_step(&e);
                *sh2.status.lock().unwrap() = Status::Failed(e);
                wake();
            }
        });
        Sftp { cmd: tx, sh, abort: join.abort_handle(), epoch }
    }

    /// 不走 SFTP 的文件后端(容器里的文件):同样的界面状态,命令交给 `sink` 去执行(见 `docker.rs` 的 `ctfs_run`)。
    /// `sink` 在后台线程里被逐条调用,拿到命令和要写入结果的共享状态。
    pub(crate) fn via(epoch: Option<u32>, sink: impl Fn(Cmd, Arc<Shared>) + Send + 'static) -> Sftp {
        let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
        let sh = Arc::new(Shared {
            status: Mutex::new(Status::Ready),
            home: Mutex::new("/".into()),
            dirs: Mutex::new(HashMap::new()),
            transfers: Mutex::new(Vec::new()),
            notice: Mutex::new(None),
            host_prompt: Arc::new(Mutex::new(None)),
            steps: Arc::new(Mutex::new(Vec::new())),
            next_id: AtomicU64::new(1),
            session: Mutex::new(None),
            edit: Mutex::new(None),
            edit_wait: AtomicU64::new(0),
        });
        let sh2 = sh.clone();
        let join = runtime().spawn(async move {
            while let Some(cmd) = rx.recv().await {
                sink(cmd, sh2.clone());
            }
        });
        Sftp { cmd: tx, sh, abort: join.abort_handle(), epoch }
    }

    /// 把 `src` 服务器上的 `remote`(文件或文件夹)中转到本连接(目的服务器)的 `dst_dir` 下:
    /// 数据只经过本机内存,按块读源、写目的,读写流水线并行,不落盘。进度记在本连接的传输列表里。
    pub fn relay_from(&self, src: &Sftp, remote: &str, is_dir: bool, dst_dir: &str) {
        let (Some(from), Some(to)) = (src.session(), self.session()) else {
            notice(&self.sh, "服务器还没连上,无法传输".into());
            return;
        };
        let (sh, remote, dst_dir) = (self.sh.clone(), remote.to_string(), dst_dir.to_string());
        runtime().spawn(async move { relay(&from, &to, &sh, remote, is_dir, dst_dir).await });
    }

    pub(crate) fn session(&self) -> Option<Arc<SftpSession>> {
        self.sh.session.lock().ok().and_then(|g| g.clone())
    }

    pub fn epoch(&self) -> Option<u32> {
        self.epoch
    }

    pub fn status(&self) -> Status {
        if let Some(p) = self.sh.host_prompt.lock().ok().and_then(|g| g.as_ref().map(|(p, _)| p.clone())) {
            return Status::HostPrompt(p);
        }
        self.sh.status.lock().map(|s| s.clone()).unwrap_or(Status::Failed("内部错误".into()))
    }

    /// 连接过程的步骤,给「连接中」页用
    pub fn steps(&self) -> Vec<Step> {
        self.sh.steps.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// 回答主机指纹确认
    pub fn answer_host(&self, yes: bool) {
        if let Ok(mut g) = self.sh.host_prompt.lock() {
            if let Some(tx) = g.as_mut().and_then(|(_, tx)| tx.take()) {
                let _ = tx.send(yes);
            }
        }
    }

    /// 远程主目录(连接成功后才有)
    pub fn home(&self) -> String {
        self.sh.home.lock().map(|h| h.clone()).unwrap_or_default()
    }

    pub fn dir(&self, path: &str) -> Option<DirState> {
        self.sh.dirs.lock().ok().and_then(|d| d.get(path).cloned())
    }

    /// 请求(重新)读取目录;已有的旧内容保留到新结果回来
    pub fn list(&self, path: &str) {
        if let Ok(mut d) = self.sh.dirs.lock() {
            let e = d.entry(path.to_string()).or_default();
            e.loading = true;
            e.error = None;
        }
        let _ = self.cmd.send(Cmd::List(path.to_string()));
    }

    /// 写操作发出后把受影响的目录标成「加载中」:界面据此继续轮询,操作完成、目录重读好时马上刷新(否则要等下一次鼠标移动才看到变化)
    fn mark_loading(&self, path: &str) {
        if let Ok(mut d) = self.sh.dirs.lock() {
            d.entry(parent_of(path)).or_default().loading = true;
        }
    }

    pub fn mkdir(&self, path: &str) {
        self.mark_loading(path);
        let _ = self.cmd.send(Cmd::Mkdir(path.to_string()));
    }

    pub fn rename(&self, from: &str, to: &str) {
        self.mark_loading(from);
        self.mark_loading(to);
        let _ = self.cmd.send(Cmd::Rename { from: from.to_string(), to: to.to_string() });
    }

    pub fn remove(&self, path: &str, is_dir: bool) {
        self.mark_loading(path);
        let _ = self.cmd.send(Cmd::Remove { path: path.to_string(), is_dir });
    }

    pub fn upload(&self, locals: Vec<PathBuf>, remote_dir: &str) {
        let _ = self.cmd.send(Cmd::Upload { locals, remote_dir: remote_dir.to_string() });
    }

    pub fn download(&self, remote: &str, is_dir: bool, local_dir: PathBuf) {
        let _ = self.cmd.send(Cmd::Download { remote: remote.to_string(), is_dir, local_dir });
    }

    /// 请求读一个文本文件;结果经 `take_edit` 取回
    pub fn edit_read(&self, path: &str) {
        self.sh.edit_wait.fetch_add(1, Ordering::Relaxed);
        let _ = self.cmd.send(Cmd::ReadText(path.to_string()));
    }

    /// 请求把编辑后的内容写回;`expect` 为 None 表示不检查冲突(用户已确认覆盖)
    pub fn edit_write(&self, path: &str, data: Vec<u8>, expect: Option<Stamp>) {
        self.sh.edit_wait.fetch_add(1, Ordering::Relaxed);
        let _ = self.cmd.send(Cmd::WriteText { path: path.to_string(), data, expect });
    }

    pub fn take_edit(&self) -> Option<EditMsg> {
        self.sh.edit.lock().ok().and_then(|mut e| e.take())
    }

    pub fn transfers(&self) -> Vec<Transfer> {
        self.sh.transfers.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// 取走一条提示(完成/失败消息)
    pub fn take_notice(&self) -> Option<String> {
        self.sh.notice.lock().ok().and_then(|mut n| n.take())
    }

    /// 是否还有需要界面继续刷新的事:连接中、等确认、目录加载中、传输中
    pub fn busy(&self) -> bool {
        match self.status() {
            Status::Connecting | Status::HostPrompt(_) => return true,
            Status::Failed(_) => return false,
            Status::Ready => {}
        }
        let loading = self.sh.dirs.lock().map(|d| d.values().any(|s| s.loading)).unwrap_or(false);
        let moving = self.sh.transfers.lock().map(|t| t.iter().any(|x| x.state == TransferState::Running)).unwrap_or(false);
        loading || moving || self.sh.edit_wait.load(Ordering::Relaxed) > 0 || self.sh.edit.lock().map(|e| e.is_some()).unwrap_or(false) || self.sh.notice.lock().map(|n| n.is_some()).unwrap_or(false)
    }
}

// ---- 后台任务 ----------------------------------------------------------------
async fn session_task(conn: &Conn, label: &str, io: &Io, sh: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Cmd>, shared: Option<Arc<SshHandle<Client>>>) -> Result<(), String> {
    if let Some(e) = &conn.auth_error {
        return Err(e.clone());
    }
    if conn.auth.key.is_none() && !conn.auth.agent && conn.auth.password.is_none() {
        return Err("这个节点还没有保存密码或私钥,请先在节点的「编辑」里填写".into());
    }
    let session = match shared {
        Some(s) => {
            logs::push(logs::Level::Debug, label, "复用终端的连接");
            s
        }
        None => {
            let s = Arc::new(open_authenticated(conn, io).await?);
            logs::push(logs::Level::Debug, label, "认证成功");
            s
        }
    };
    io.begin_step("打开 SFTP");
    let ch = session.channel_open_session().await.map_err(|e| format!("打开会话失败:{e}"))?;
    ch.request_subsystem(true, "sftp").await.map_err(|e| format!("服务器没有启用 SFTP:{e}"))?;
    let sftp = Arc::new(SftpSession::new(ch.into_stream()).await.map_err(|e| format!("SFTP 初始化失败:{e}"))?);
    let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".into());
    io.done_step();
    *sh.home.lock().unwrap() = home;
    *sh.session.lock().unwrap() = Some(sftp.clone());
    *sh.status.lock().unwrap() = Status::Ready;
    wake();
    logs::push(logs::Level::Debug, label, "SFTP 已就绪");

    let root = Arc::new(Elevate { session: session.clone(), password: conn.auth.password.clone(), login_root: conn.user == "root", bad: std::sync::atomic::AtomicBool::new(false) });
    while let Some(cmd) = rx.recv().await {
        let (sftp, sh, root) = (sftp.clone(), sh.clone(), root.clone());
        tokio::spawn(async move { handle(cmd, &sftp, &sh, &root).await });
    }
    // session 在这里释放,连接关闭
    drop(session);
    Ok(())
}

static SFTP_WAKE: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> = std::sync::OnceLock::new();

fn sftp_wake_tx() -> &'static tokio::sync::watch::Sender<u64> {
    SFTP_WAKE.get_or_init(|| tokio::sync::watch::channel(0u64).0)
}

pub fn subscribe_wake() -> tokio::sync::watch::Receiver<u64> {
    sftp_wake_tx().subscribe()
}

pub(crate) fn wake() {
    sftp_wake_tx().send_modify(|v| *v = v.wrapping_add(1));
}

pub(crate) fn notice(sh: &Shared, msg: String) {
    logs::push(logs::Level::Info, "文件", msg.clone());
    if let Ok(mut n) = sh.notice.lock() {
        *n = Some(msg);
    }
    wake();
}

/// 写入编辑结果并把等待数减一
pub(crate) fn set_edit(sh: &Shared, msg: EditMsg) {
    match &msg {
        EditMsg::Loaded { path, stamp, .. } => logs::push(logs::Level::Info, "文件", format!("已读取 {path} ({} 字节)", stamp.size)),
        EditMsg::LoadFailed { path, err } => logs::push(logs::Level::Warn, "文件", format!("读取 {path} 失败:{err}")),
        EditMsg::Saved { path, sudo, .. } => logs::push(logs::Level::Info, "文件", format!("已保存 {path}{}", if *sudo { "(sudo)" } else { "" })),
        EditMsg::Conflict { path } => logs::push(logs::Level::Warn, "文件", format!("保存 {path} 冲突:服务器上的文件已被改动")),
        EditMsg::SaveFailed { path, err } => logs::push(logs::Level::Warn, "文件", format!("保存 {path} 失败:{err}")),
    }
    let _ = sh.edit_wait.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(1)));
    if let Ok(mut e) = sh.edit.lock() {
        *e = Some(msg);
    }
    wake();
}

pub(crate) fn set_dir(sh: &Shared, path: &str, state: DirState) {
    if let Ok(mut d) = sh.dirs.lock() {
        d.insert(path.to_string(), state);
    }
    wake();
}

async fn relist(sftp: &SftpSession, sh: &Shared, path: &str) {
    match list_dir(sftp, path).await {
        Ok(entries) => set_dir(sh, path, DirState { entries, loading: false, error: None }),
        Err(e) => set_dir(sh, path, DirState { entries: vec![], loading: false, error: Some(e) }),
    }
}

pub(crate) fn parent_of(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((p, _)) => p.to_string(),
    }
}

async fn handle(cmd: Cmd, sftp: &SftpSession, sh: &Shared, root: &Elevate) {
    if !matches!(cmd, Cmd::List(_)) {
        logs::push(logs::Level::Info, "SFTP", cmd.describe());
    }
    match cmd {
        Cmd::List(path) => relist(sftp, sh, &path).await,
        Cmd::Mkdir(path) => {
            if root.prefer(&path) {
                if let Some(r) = root.try_first(&mkdir_script(&path)).await {
                    match r {
                        Ok(()) => notice(sh, "已用 sudo 新建文件夹".into()),
                        Err(why) => notice(sh, format!("新建文件夹失败{}", why.hint())),
                    }
                    relist(sftp, sh, &parent_of(&path)).await;
                    return;
                }
            }
            if let Err(e) = sftp.create_dir(path.clone()).await {
                // 登录用户没权限时,改用 sudo 在服务器上建
                match root.run(&mkdir_script(&path)).await {
                    Ok(()) => notice(sh, "已用 sudo 新建文件夹".into()),
                    Err(why) => notice(sh, format!("新建文件夹失败:{e}{}", why.hint())),
                }
            }
            relist(sftp, sh, &parent_of(&path)).await;
        }
        Cmd::Remove { path, is_dir } => {
            let name = path.rsplit('/').next().unwrap_or(&path).to_string();
            if root.prefer(&path) {
                if let Some(r) = root.try_first(&crate::sysops::remove_script(&path)).await {
                    match r {
                        Ok(()) => notice(sh, format!("已用 sudo 删除 {name}")),
                        Err(why) => notice(sh, format!("删除 {name} 失败{}", why.hint())),
                    }
                    relist(sftp, sh, &parent_of(&path)).await;
                    return;
                }
            }
            match remove_tree(sftp, path.clone(), is_dir).await {
                Ok(()) => notice(sh, format!("已删除 {name}")),
                Err(e) => match root.run(&crate::sysops::remove_script(&path)).await {
                    Ok(()) => notice(sh, format!("已用 sudo 删除 {name}")),
                    Err(why) => notice(sh, format!("删除 {name} 失败:{e}{}", why.hint())),
                },
            }
            relist(sftp, sh, &parent_of(&path)).await;
        }
        Cmd::Rename { from, to } => {
            let short = from.rsplit('/').next().unwrap_or(&from).to_string();
            if sftp.try_exists(to.clone()).await.unwrap_or(false) {
                notice(sh, format!("重命名失败:{} 已存在", to.rsplit('/').next().unwrap_or(&to)));
            } else if root.prefer(&from) && root.prefer(&to) && matches!(root.try_first(&rename_script(&from, &to)).await, Some(Ok(()))) {
                notice(sh, format!("已用 sudo 重命名 {short}"));
            } else if let Err(e) = sftp.rename(from.clone(), to.clone()).await {
                match root.run(&rename_script(&from, &to)).await {
                    Ok(()) => notice(sh, format!("已用 sudo 重命名 {short}")),
                    Err(why) => notice(sh, format!("重命名失败:{e}{}", why.hint())),
                }
            }
            relist(sftp, sh, &parent_of(&from)).await;
            if parent_of(&to) != parent_of(&from) {
                relist(sftp, sh, &parent_of(&to)).await;
            }
        }
        Cmd::Upload { locals, remote_dir } => upload(sftp, sh, root, locals, remote_dir).await,
        Cmd::Download { remote, is_dir, local_dir } => download(sftp, sh, remote, is_dir, local_dir).await,
        Cmd::ReadText(path) => edit_read(sftp, sh, root, path).await,
        Cmd::WriteText { path, data, expect } => edit_write(sftp, sh, root, path, data, expect).await,
    }
}

/// 读文本:先用登录用户读,没权限再用 `sudo base64`
async fn edit_read(sftp: &SftpSession, sh: &Shared, root: &Elevate, path: String) {
    let r = async {
        let md = sftp.metadata(path.clone()).await.map_err(fmt_err)?;
        if md.file_type().is_dir() {
            return Err("这是文件夹".to_string());
        }
        let size = md.size.unwrap_or(0);
        if size > EDIT_MAX {
            return Err(format!("文件太大({} MB,上限 {} MB),请下载后编辑", size / 1024 / 1024, EDIT_MAX / 1024 / 1024));
        }
        let direct = async {
            let f = sftp.open(path.clone()).await.map_err(fmt_err)?;
            let mut buf = Vec::new();
            f.take(EDIT_MAX + 1).read_to_end(&mut buf).await.map_err(fmt_err)?;
            Ok::<_, String>(buf)
        }
        .await;
        let bytes = match direct {
            Ok(b) => b,
            Err(e) => {
                let script = format!("if b=$(base64 < {} 2>&1); then printf '%s' \"$b\"; else echo \"ERR:$b\"; fi", crate::sysops::quote(&path));
                let out = root.run_out(&script).await.map_err(|w| format!("{e}{}", w.hint()))?;
                crate::srvdata::b64_decode(&out).ok_or_else(|| format!("{e};sudo 读取的内容无法解码"))?
            }
        };
        let (text, style) = decode_text(&bytes)?;
        Ok((text, style, Stamp { mtime: md.mtime.map(|t| t as i64), size }))
    }
    .await;
    set_edit(
        sh,
        match r {
            Ok((text, style, stamp)) => EditMsg::Loaded { path, text, style, stamp },
            Err(err) => EditMsg::LoadFailed { path, err },
        },
    );
}

/// 写回文本:原地截断写(保留属主、权限、硬链接);没权限时先传临时文件,再用 sudo 覆盖过去
async fn edit_write(sftp: &SftpSession, sh: &Shared, root: &Elevate, path: String, data: Vec<u8>, expect: Option<Stamp>) {
    use russh_sftp::protocol::OpenFlags;
    let stat = |md: &russh_sftp::protocol::FileAttributes| Stamp { mtime: md.mtime.map(|t| t as i64), size: md.size.unwrap_or(0) };
    if let (Some(exp), Ok(now)) = (expect, sftp.metadata(path.clone()).await) {
        if stat(&now) != exp {
            set_edit(sh, EditMsg::Conflict { path });
            return;
        }
    }
    let direct = async {
        let mut f = sftp.open_with_flags(path.clone(), OpenFlags::WRITE | OpenFlags::TRUNCATE).await.map_err(fmt_err)?;
        f.write_all(&data).await.map_err(fmt_err)?;
        f.shutdown().await.map_err(fmt_err)
    }
    .await;
    let mut sudo = false;
    let r = match direct {
        Ok(()) => Ok(()),
        Err(e) => {
            sudo = true;
            let tmp = format!("/tmp/.otter-edit-{}-{}", std::process::id(), sh.next_id.fetch_add(1, Ordering::Relaxed));
            let staged = async {
                let mut f = sftp.create(tmp.clone()).await.map_err(fmt_err)?;
                f.write_all(&data).await.map_err(fmt_err)?;
                f.shutdown().await.map_err(fmt_err)
            }
            .await;
            match staged {
                Err(_) => Err(e),
                Ok(()) => {
                    let placed = root.run(&place_script(&tmp, &path)).await;
                    if placed.is_err() {
                        let _ = sftp.remove_file(tmp).await;
                    }
                    placed.map_err(|w| format!("{e}{}", w.hint()))
                }
            }
        }
    };
    set_edit(
        sh,
        match r {
            Ok(()) => {
                let stamp = sftp.metadata(path.clone()).await.map(|m| stat(&m)).unwrap_or(Stamp { mtime: None, size: data.len() as u64 });
                EditMsg::Saved { path, stamp, sudo }
            }
            Err(err) => EditMsg::SaveFailed { path, err },
        },
    );
}

// ---- sudo 兜底 ---------------------------------------------------------------
/// 登录用户做不了时,经 SSH exec 用 sudo 重试:免密 sudo 直接用,否则用节点保存的密码(`sudo -S`,密码走 stdin,不进命令行和日志)。
pub(crate) struct Elevate {
    session: Arc<SshHandle<Client>>,
    password: Option<zeroize::Zeroizing<String>>,
    /// 以 root 登录:不需要 sudo,也没有先试 sudo 的说法
    login_root: bool,
    /// 这个连接上 sudo 已经确认不可用(没装、没权限、密码不对),别再先试
    bad: std::sync::atomic::AtomicBool,
}

pub(crate) enum ElevateErr {
    /// sudo 需要密码但节点没保存,或密码不对、用户不在 sudoers
    NoSudo(String),
    /// sudo 可用,但命令本身失败
    Failed(String),
}

impl ElevateErr {
    /// 接在原始错误后面的补充说明
    fn hint(&self) -> String {
        match self {
            ElevateErr::NoSudo(m) => format!("(sudo 也不行:{m})"),
            ElevateErr::Failed(m) if m.is_empty() => String::new(),
            ElevateErr::Failed(m) => format!(";sudo 重试:{m}"),
        }
    }
}

/// 把 `sudo` 的失败原因归类成给人看的一句话;不是 sudo 自己的问题返回 None
pub(crate) fn sudo_problem(stderr: &str) -> Option<String> {
    let low = stderr.to_lowercase();
    if low.contains("sudo: command not found") || low.contains("sudo: not found") {
        Some("服务器没有 sudo".into())
    } else if low.contains("password is required") || low.contains("a terminal is required") {
        Some("需要密码,请在节点里保存登录密码".into())
    } else if low.contains("not in the sudoers") || low.contains("may not run sudo") {
        Some("当前用户没有 sudo 权限".into())
    } else if low.contains("incorrect password") || low.contains("sorry, try again") {
        Some("节点里保存的密码不对".into())
    } else {
        None
    }
}

impl Elevate {
    /// 非 root 登录、sudo 没被判定不可用、路径在系统目录里:登录用户几乎必然没权限,直接 sudo,省掉一次白试
    fn prefer(&self, path: &str) -> bool {
        const SYS: [&str; 7] = ["/etc/", "/opt/otter/", "/root/", "/var/lib/", "/usr/", "/boot/", "/srv/"];
        !self.login_root && !self.bad.load(Ordering::Relaxed) && SYS.iter().any(|d| path.starts_with(d))
    }

    /// 先 sudo 的尝试:sudo 不可用时记下来并返回 None,调用方回退到直接做
    async fn try_first(&self, script: &str) -> Option<Result<(), ElevateErr>> {
        match self.run(script).await {
            Err(ElevateErr::NoSudo(_)) => {
                self.bad.store(true, Ordering::Relaxed);
                None
            }
            r => Some(r),
        }
    }

    /// 以 root 跑一段 shell 脚本(已经是 root 就直接跑)。脚本输出以 `OK` 结尾算成功,`ERR:原因` 算失败;
    /// 不带这两种标记的脚本(如 mkdir)按退出码判断。
    async fn run(&self, script: &str) -> Result<(), ElevateErr> {
        self.run_out(script).await.map(|_| ())
    }

    /// 同 `run`,成功时返回脚本的标准输出
    async fn run_out(&self, script: &str) -> Result<String, ElevateErr> {
        let q = crate::sysops::quote(script);
        let t = std::time::Duration::from_secs(120);
        let r = match self.password.as_deref() {
            Some(pw) => {
                let data = format!("{pw}\n");
                crate::docker::exec(&self.session, &format!("if [ \"$(id -u)\" = 0 ]; then read -r _pw; sh -c {q}; else sudo -k; sudo -S -p '' sh -c {q}; fi"), Some(data.as_bytes()), t).await
            }
            None => crate::docker::exec(&self.session, &format!("if [ \"$(id -u)\" = 0 ]; then sh -c {q}; else sudo -n sh -c {q}; fi"), None, t).await,
        };
        let o = r.map_err(ElevateErr::Failed)?;
        if let Some(m) = sudo_problem(&o.stderr) {
            return Err(ElevateErr::NoSudo(m));
        }
        let out = o.stdout.trim();
        if let Some((_, msg)) = out.split_once("ERR:") {
            return Err(ElevateErr::Failed(msg.trim().to_string()));
        }
        if o.code != 0 {
            let m = o.stderr.trim();
            return Err(ElevateErr::Failed(m.lines().last().unwrap_or("").to_string()));
        }
        Ok(o.stdout)
    }
}

pub(crate) fn mkdir_script(path: &str) -> String {
    format!("mkdir -p -- {}", crate::sysops::quote(path))
}

/// 重命名脚本:目的已存在就拒绝(不覆盖),否则 `mv`
pub(crate) fn rename_script(from: &str, to: &str) -> String {
    let (f, t) = (crate::sysops::quote(from), crate::sysops::quote(to));
    format!("if [ -e {t} ] || [ -L {t} ]; then echo 'ERR:目标已存在'; exit 0; fi; o=$(mv -- {f} {t} 2>&1) && echo OK || echo \"ERR:$o\"")
}

/// 新名字是否合法:单个路径分量、不含分隔符
pub fn valid_new_name(name: &str) -> bool {
    safe_component(name)
}

/// 把临时文件放到目的路径(root 身份),成功后删临时文件
pub(crate) fn place_script(tmp: &str, dest: &str) -> String {
    let (t, d) = (crate::sysops::quote(tmp), crate::sysops::quote(dest));
    format!("cp -f -- {t} {d} && rm -f -- {t}")
}

pub(crate) fn new_transfer(sh: &Shared, name: String, dir: Direction, total: u64) -> u64 {
    let id = sh.next_id.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut t) = sh.transfers.lock() {
        // 只保留最近的 20 条,旧的已结束项先丢
        while t.len() >= 20 {
            match t.iter().position(|x| x.state != TransferState::Running) {
                Some(i) => {
                    t.remove(i);
                }
                None => break,
            }
        }
        t.push(Transfer { id, name, dir, total, done: 0, state: TransferState::Running });
    }
    id
}

pub(crate) fn progress(sh: &Shared, id: u64, add: u64) {
    if let Ok(mut t) = sh.transfers.lock() {
        if let Some(x) = t.iter_mut().find(|x| x.id == id) {
            x.done += add;
        }
    }
    wake();
}

pub(crate) fn finish(sh: &Shared, id: u64, r: Result<(), String>) {
    let mut msg = None;
    if let Ok(mut t) = sh.transfers.lock() {
        if let Some(x) = t.iter_mut().find(|x| x.id == id) {
            match r {
                Ok(()) => {
                    x.done = x.total;
                    x.state = TransferState::Done;
                    msg = Some(format!("{} {}完成", x.name, if x.dir == Direction::Up { "上传" } else { "下载" }));
                }
                Err(e) => {
                    msg = Some(format!("{} {}失败:{e}", x.name, if x.dir == Direction::Up { "上传" } else { "下载" }));
                    x.state = TransferState::Failed(e);
                }
            }
        }
    }
    if let Some(m) = msg {
        notice(sh, m);
    } else {
        wake();
    }
}

pub(crate) fn transfer_name(names: &[String]) -> String {
    match names {
        [] => "文件".into(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} 等 {} 项", rest.len() + 1),
    }
}

async fn list_dir(sftp: &SftpSession, path: &str) -> Result<Vec<RemoteEntry>, String> {
    let rd = sftp.read_dir(path.to_string()).await.map_err(fmt_err)?;
    let mut out = Vec::new();
    for e in rd {
        let name = e.file_name();
        if !safe_component(&name) {
            logs::push(logs::Level::Warn, "SFTP", format!("已忽略非法文件名 {name:?}"));
            continue;
        }
        let md = e.metadata();
        let ft = e.file_type();
        let is_link = ft.is_symlink();
        let full = join_remote(path, &name);
        let (mut is_dir, mut link) = (ft.is_dir(), None);
        let mut size = md.size.unwrap_or(0);
        if is_link {
            link = sftp.read_link(full.clone()).await.ok();
            if let Ok(t) = sftp.metadata(full.clone()).await {
                is_dir = t.file_type().is_dir();
                size = t.size.unwrap_or(size);
            }
        }
        let perms = md.permissions();
        out.push(RemoteEntry {
            name,
            is_dir,
            is_link,
            size,
            mtime: md.mtime.map(|t| t as i64),
            mode: mode_string(ft.is_dir(), is_link, perms),
            owner: md.user.clone().or(md.uid.map(|u| u.to_string())).unwrap_or_default(),
            link,
        });
    }
    // 文件夹在前,同类按名称(不分大小写)
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(out)
}

/// 递归删除。符号链接只删链接本身,不跟进。
fn remove_tree<'a>(sftp: &'a SftpSession, path: String, is_dir: bool) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if !is_dir {
            return sftp.remove_file(path).await.map_err(fmt_err);
        }
        if sftp.symlink_metadata(path.clone()).await.map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return sftp.remove_file(path).await.map_err(fmt_err);
        }
        for e in list_dir(sftp, &path).await? {
            let child = join_remote(&path, &e.name);
            remove_tree(sftp, child, e.is_dir && !e.is_link).await?;
        }
        sftp.remove_dir(path).await.map_err(fmt_err)
    })
}

async fn upload(sftp: &SftpSession, sh: &Shared, root: &Elevate, locals: Vec<PathBuf>, remote_dir: String) {
    let names: Vec<String> = locals.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
    let rd = remote_dir.clone();
    let plan = tokio::task::spawn_blocking(move || plan_upload(&locals, &rd)).await.unwrap_or_default();
    let total: u64 = plan.iter().map(|p| p.size).sum();
    let id = new_transfer(sh, transfer_name(&names), Direction::Up, total.max(1));
    let r = async {
        for it in &plan {
            if it.is_dir {
                // 已存在不算错
                if let Err(e) = sftp.create_dir(it.remote.clone()).await {
                    if !sftp.try_exists(it.remote.clone()).await.unwrap_or(false) {
                        root.run(&mkdir_script(&it.remote)).await.map_err(|w| format!("{}:{e}{}", it.remote, w.hint()))?;
                    }
                }
                continue;
            }
            let mut src = tokio::fs::File::open(&it.local).await.map_err(|e| format!("{}:{e}", it.local.display()))?;
            // 目的位置写不了:先传到登录用户能写的临时文件,传完用 sudo 放过去
            let (mut dst, staged) = match sftp.create(it.remote.clone()).await {
                Ok(f) => (f, None),
                Err(e) => {
                    let tmp = format!("/tmp/.otter-up-{}-{id}", std::process::id());
                    match sftp.create(tmp.clone()).await {
                        Ok(f) => (f, Some(tmp)),
                        Err(_) => return Err(format!("{}:{e}", it.remote)),
                    }
                }
            };
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = src.read(&mut buf).await.map_err(fmt_err)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n]).await.map_err(|e| format!("{}:{e}", it.remote))?;
                progress(sh, id, n as u64);
            }
            dst.shutdown().await.map_err(|e| format!("{}:{e}", it.remote))?;
            if let Some(tmp) = staged {
                let placed = root.run(&place_script(&tmp, &it.remote)).await;
                if placed.is_err() {
                    let _ = sftp.remove_file(tmp).await;
                }
                placed.map_err(|w| format!("{}:没有写入权限{}", it.remote, w.hint()))?;
            }
        }
        Ok(())
    }
    .await;
    finish(sh, id, r);
    relist(sftp, sh, &remote_dir).await;
}

/// 下载要做的事:先建本地目录,再逐个文件
enum DlItem {
    Dir(PathBuf),
    File { remote: String, local: PathBuf, size: u64 },
}

fn collect_download<'a>(sftp: &'a SftpSession, remote: String, local: PathBuf, is_dir: bool, size: u64, out: &'a mut Vec<DlItem>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if !is_dir {
            out.push(DlItem::File { remote, local, size });
            return Ok(());
        }
        out.push(DlItem::Dir(local.clone()));
        for e in list_dir(sftp, &remote).await? {
            if e.is_link {
                continue;
            }
            if !safe_component(&e.name) {
                return Err(format!("服务器返回了非法文件名 {:?}", e.name));
            }
            collect_download(sftp, join_remote(&remote, &e.name), local.join(&e.name), e.is_dir, e.size, out).await?;
        }
        Ok(())
    })
}

/// 本地已存在同名项时加 " (n)" 后缀,不覆盖
pub(crate) fn unique_local(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (1..)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

async fn download(sftp: &SftpSession, sh: &Shared, remote: String, is_dir: bool, local_dir: PathBuf) {
    let name = remote.trim_end_matches('/').rsplit('/').next().unwrap_or("文件").to_string();
    if !safe_component(&name) {
        notice(sh, format!("下载失败:非法文件名 {name:?}"));
        return;
    }
    let local = unique_local(&local_dir, &name);
    let id = new_transfer(sh, name, Direction::Down, 1);
    let r = async {
        let size = if is_dir { 0 } else { sftp.metadata(remote.clone()).await.map_err(fmt_err)?.size.unwrap_or(0) };
        let mut items = Vec::new();
        collect_download(sftp, remote.clone(), local.clone(), is_dir, size, &mut items).await?;
        let total: u64 = items.iter().map(|i| if let DlItem::File { size, .. } = i { *size } else { 0 }).sum();
        if let Ok(mut t) = sh.transfers.lock() {
            if let Some(x) = t.iter_mut().find(|x| x.id == id) {
                x.total = total.max(1);
            }
        }
        for it in items {
            match it {
                DlItem::Dir(p) if !p.starts_with(&local) => return Err(format!("路径越界 {}", p.display())),
                DlItem::File { local: l, .. } if !l.starts_with(&local) => return Err(format!("路径越界 {}", l.display())),
                DlItem::Dir(p) => tokio::fs::create_dir_all(&p).await.map_err(|e| format!("{}:{e}", p.display()))?,
                DlItem::File { remote, local, .. } => {
                    let mut src = sftp.open(remote.clone()).await.map_err(|e| format!("{remote}:{e}"))?;
                    let mut dst = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&local).await.map_err(|e| format!("{}:{e}", local.display()))?;
                    let mut buf = vec![0u8; CHUNK];
                    loop {
                        let n = src.read(&mut buf).await.map_err(|e| format!("{remote}:{e}"))?;
                        if n == 0 {
                            break;
                        }
                        dst.write_all(&buf[..n]).await.map_err(|e| format!("{}:{e}", local.display()))?;
                        progress(sh, id, n as u64);
                    }
                    dst.flush().await.map_err(fmt_err)?;
                }
            }
        }
        Ok(())
    }
    .await;
    finish(sh, id, r);
}

/// 目的服务器上已存在同名项时加 " (n)" 后缀,不覆盖
async fn unique_remote(sftp: &SftpSession, dir: &str, name: &str) -> String {
    let first = join_remote(dir, name);
    if !sftp.try_exists(first.clone()).await.unwrap_or(false) {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 1.. {
        let p = join_remote(dir, &format!("{stem} ({i}){ext}"));
        if !sftp.try_exists(p.clone()).await.unwrap_or(false) {
            return p;
        }
    }
    unreachable!()
}

/// 中转要做的事:先建目的目录,再逐个文件
enum RelayItem {
    Dir(String),
    File { from: String, to: String, size: u64 },
}

fn collect_relay<'a>(src: &'a SftpSession, from: String, to: String, is_dir: bool, size: u64, out: &'a mut Vec<RelayItem>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        if !is_dir {
            out.push(RelayItem::File { from, to, size });
            return Ok(());
        }
        out.push(RelayItem::Dir(to.clone()));
        for e in list_dir(src, &from).await? {
            if e.is_link {
                continue;
            }
            // 源服务器给的名字要当成目的服务器上的路径分量,同样不能含 `..`、分隔符
            if !safe_component(&e.name) {
                return Err(format!("源服务器返回了非法文件名 {:?}", e.name));
            }
            collect_relay(src, join_remote(&from, &e.name), join_remote(&to, &e.name), e.is_dir, e.size, out).await?;
        }
        Ok(())
    })
}

/// 读写之间缓冲的块数:读下一块的同时,前几块在写,吞吐接近两端中较慢的一边
const PIPE_DEPTH: usize = 6;

async fn relay_file(from_s: &SftpSession, to_s: &SftpSession, sh: &Shared, id: u64, from: &str, to: &str) -> Result<(), String> {
    let mut rd = from_s.open(from.to_string()).await.map_err(|e| format!("{from}:{e}"))?;
    let mut wr = to_s.create(to.to_string()).await.map_err(|e| format!("{to}:{e}"))?;
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(PIPE_DEPTH);
    // move:读完后 tx 随之释放,写端的 recv 才会结束
    let reader = async move {
        loop {
            let mut buf = vec![0u8; CHUNK];
            let n = rd.read(&mut buf).await.map_err(|e| format!("{from}:{e}"))?;
            if n == 0 {
                return Ok::<(), String>(());
            }
            buf.truncate(n);
            if tx.send(buf).await.is_err() {
                return Ok(()); // 写端出错已退出,错误由写端报告
            }
        }
    };
    let writer = async {
        while let Some(b) = rx.recv().await {
            wr.write_all(&b).await.map_err(|e| format!("{to}:{e}"))?;
            progress(sh, id, b.len() as u64);
        }
        wr.shutdown().await.map_err(|e| format!("{to}:{e}"))
    };
    tokio::try_join!(reader, writer).map(|_| ())
}

async fn relay(from_s: &SftpSession, to_s: &SftpSession, sh: &Shared, remote: String, is_dir: bool, dst_dir: String) {
    let name = remote.trim_end_matches('/').rsplit('/').next().unwrap_or("文件").to_string();
    if !safe_component(&name) {
        notice(sh, format!("传输失败:非法文件名 {name:?}"));
        return;
    }
    let dest = unique_remote(to_s, &dst_dir, &name).await;
    let id = new_transfer(sh, name, Direction::Up, 1);
    let r = async {
        let size = if is_dir { 0 } else { from_s.metadata(remote.clone()).await.map_err(fmt_err)?.size.unwrap_or(0) };
        let mut items = Vec::new();
        collect_relay(from_s, remote.clone(), dest.clone(), is_dir, size, &mut items).await?;
        let total: u64 = items.iter().map(|i| if let RelayItem::File { size, .. } = i { *size } else { 0 }).sum();
        if let Ok(mut t) = sh.transfers.lock() {
            if let Some(x) = t.iter_mut().find(|x| x.id == id) {
                x.total = total.max(1);
            }
        }
        for it in items {
            match it {
                RelayItem::Dir(p) => {
                    if let Err(e) = to_s.create_dir(p.clone()).await {
                        if !to_s.try_exists(p.clone()).await.unwrap_or(false) {
                            return Err(format!("{p}:{e}"));
                        }
                    }
                }
                RelayItem::File { from, to, .. } => relay_file(from_s, to_s, sh, id, &from, &to).await?,
            }
        }
        Ok(())
    }
    .await;
    finish(sh, id, r);
    relist(to_s, sh, &dst_dir).await;
}

// ---- 给 CLI / MCP 接管直接复用的单次 SFTP 传输(不走自动 sudo 提权) ----------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TransferSummary {
    pub local: String,
    pub remote: String,
    pub files: u64,
    pub bytes: u64,
}

fn expand_remote_tilde(remote: &str, home: &str) -> String {
    let trimmed = remote.trim();
    if trimmed == "~" {
        return home.to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return join_remote(home, rest);
    }
    trimmed.to_string()
}

async fn open_sftp_over(session: &SshHandle<Client>) -> Result<SftpSession, String> {
    let ch = session.channel_open_session().await.map_err(|e| format!("打开会话失败: {e}"))?;
    ch.request_subsystem(true, "sftp").await.map_err(|e| format!("服务器没有启用 SFTP: {e}"))?;
    SftpSession::new(ch.into_stream()).await.map_err(|e| format!("SFTP 初始化失败: {e}"))
}

/// 按确定的远端目标路径展开待上传清单(目录先于其内容,跳过符号链接)。
fn plan_upload_to(local: &Path, remote_dest: &str) -> Result<Vec<PlanItem>, String> {
    let md = std::fs::symlink_metadata(local).map_err(|e| format!("{}: {e}", local.display()))?;
    if md.file_type().is_symlink() {
        return Err(format!("{}: 暂不支持直接上传符号链接", local.display()));
    }
    fn walk(local: &Path, remote: String, out: &mut Vec<PlanItem>) -> Result<(), String> {
        let md = std::fs::symlink_metadata(local).map_err(|e| format!("{}: {e}", local.display()))?;
        if md.file_type().is_symlink() {
            return Ok(());
        }
        if md.is_dir() {
            out.push(PlanItem { local: local.to_path_buf(), remote: remote.clone(), is_dir: true, size: 0 });
            let mut names: Vec<_> = std::fs::read_dir(local)
                .map_err(|e| format!("{}: {e}", local.display()))?
                .flatten()
                .map(|e| e.file_name())
                .collect();
            names.sort();
            for n in names {
                let n = n.to_string_lossy().into_owned();
                walk(&local.join(&n), join_remote(&remote, &n), out)?;
            }
        } else if md.is_file() {
            out.push(PlanItem { local: local.to_path_buf(), remote, is_dir: false, size: md.len() });
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(local, remote_dest.to_string(), &mut out)?;
    Ok(out)
}

/// 通过已有 SSH 连接直接上传单个本地文件或目录到远端(不自动 sudo)。
pub(crate) async fn transfer_upload(session: Arc<SshHandle<Client>>, local: PathBuf, remote: String, overwrite: bool) -> Result<TransferSummary, String> {
    if !local.is_absolute() {
        return Err("local 必须是绝对路径".into());
    }
    let local_name = local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("无效的本地路径: {}", local.display()))?;

    let sftp = open_sftp_over(&session).await?;
    let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".into());
    let raw_remote = expand_remote_tilde(&remote, &home);
    if raw_remote.is_empty() {
        return Err("remote 不能为空".into());
    }
    let remote_is_dir = raw_remote.ends_with('/')
        || sftp.metadata(raw_remote.clone()).await.map(|m| m.file_type().is_dir()).unwrap_or(false);
    let remote_dest = if remote_is_dir {
        join_remote(raw_remote.trim_end_matches('/'), &local_name)
    } else {
        raw_remote
    };

    let local_for_plan = local.clone();
    let dest_for_plan = remote_dest.clone();
    let plan = tokio::task::spawn_blocking(move || plan_upload_to(&local_for_plan, &dest_for_plan))
        .await
        .map_err(|e| format!("扫描本地文件失败: {e}"))??;

    let mut files = 0u64;
    let mut bytes = 0u64;
    for it in &plan {
        if it.is_dir {
            if let Err(e) = sftp.create_dir(it.remote.clone()).await {
                if !sftp.try_exists(it.remote.clone()).await.unwrap_or(false) {
                    return Err(format!("创建远端目录 {} 失败: {e}", it.remote));
                }
            }
            continue;
        }
        if !overwrite && sftp.try_exists(it.remote.clone()).await.unwrap_or(false) {
            return Err(format!("远端文件已存在: {} (去掉 --no-overwrite 可覆盖)", it.remote));
        }
        let mut src = tokio::fs::File::open(&it.local).await.map_err(|e| format!("{}: {e}", it.local.display()))?;
        let mut dst = sftp.create(it.remote.clone()).await.map_err(|e| format!("{}: {e}", it.remote))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = src.read(&mut buf).await.map_err(|e| format!("{}: {e}", it.local.display()))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.map_err(|e| format!("{}: {e}", it.remote))?;
            bytes += n as u64;
        }
        dst.shutdown().await.map_err(|e| format!("{}: {e}", it.remote))?;
        files += 1;
    }

    Ok(TransferSummary {
        local: local.display().to_string(),
        remote: remote_dest,
        files,
        bytes,
    })
}

/// 通过已有 SSH 连接直接下载远端文件或目录到本地(不自动 sudo)。
pub(crate) async fn transfer_download(session: Arc<SshHandle<Client>>, remote: String, local: PathBuf, local_is_dir_hint: bool, overwrite: bool) -> Result<TransferSummary, String> {
    if !local.is_absolute() {
        return Err("local 必须是绝对路径".into());
    }
    let sftp = open_sftp_over(&session).await?;
    let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".into());
    let remote_path = expand_remote_tilde(&remote, &home);
    if remote_path.is_empty() {
        return Err("remote 不能为空".into());
    }
    let meta = sftp.metadata(remote_path.clone()).await.map_err(|e| format!("{remote_path}: {e}"))?;
    let is_dir = meta.file_type().is_dir();
    let size = meta.size.unwrap_or(0);

    let remote_name = remote_path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    let local_is_dir = local_is_dir_hint || local.is_dir();
    let target_local = if local_is_dir {
        if !safe_component(&remote_name) {
            return Err(format!("无法从远端路径推断安全文件名: {remote_path:?}"));
        }
        local.join(&remote_name)
    } else {
        local
    };

    let mut items = Vec::new();
    collect_download(&sftp, remote_path.clone(), target_local.clone(), is_dir, size, &mut items).await?;

    let mut files = 0u64;
    let mut bytes = 0u64;
    for it in items {
        match it {
            DlItem::Dir(p) if !p.starts_with(&target_local) => return Err(format!("路径越界 {}", p.display())),
            DlItem::File { local: l, .. } if !l.starts_with(&target_local) => return Err(format!("路径越界 {}", l.display())),
            DlItem::Dir(p) => tokio::fs::create_dir_all(&p).await.map_err(|e| format!("{}: {e}", p.display()))?,
            DlItem::File { remote: rpath, local: lpath, .. } => {
                if let Some(parent) = lpath.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| format!("{}: {e}", parent.display()))?;
                }
                let mut src = sftp.open(rpath.clone()).await.map_err(|e| format!("{rpath}: {e}"))?;
                let mut opts = tokio::fs::OpenOptions::new();
                opts.write(true);
                if overwrite {
                    opts.create(true).truncate(true);
                } else {
                    opts.create_new(true);
                }
                let mut dst = opts.open(&lpath).await.map_err(|e| format!("{}: {e}", lpath.display()))?;
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = src.read(&mut buf).await.map_err(|e| format!("{rpath}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    dst.write_all(&buf[..n]).await.map_err(|e| format!("{}: {e}", lpath.display()))?;
                    bytes += n as u64;
                }
                dst.flush().await.map_err(|e| format!("{}: {e}", lpath.display()))?;
                files += 1;
            }
        }
    }

    Ok(TransferSummary {
        local: target_local.display().to_string(),
        remote: remote_path,
        files,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_roundtrips_with_style() {
        for raw in ["a\nb\n", "a\r\nb\r\n", "\u{feff}a\r\nb", "", "无换行", "a\r\nb\nc\r\n"] {
            let (t, st) = decode_text(raw.as_bytes()).unwrap();
            assert_eq!(encode_text(&t, st), raw.as_bytes(), "{raw:?}");
        }
        assert!(decode_text("a\r\nb\r\n".as_bytes()).unwrap().1.crlf);
        // 换行混用:不当作 CRLF,原样保留 \r
        let (t, st) = decode_text(b"a\r\nb\n").unwrap();
        assert!(!st.crlf && t == "a\r\nb\n");
        assert!(decode_text(b"MZ\0\x01").unwrap_err().contains("二进制"));
        assert!(decode_text(&[0xff, 0xfe, 0x41]).unwrap_err().contains("UTF-8"));
        assert!(decode_text(&vec![b'a'; EDIT_MAX as usize + 1]).unwrap_err().contains("太大"));
    }

    #[test]
    fn sudo_scripts_quote_paths() {
        assert_eq!(mkdir_script("/opt/it's"), r"mkdir -p -- '/opt/it'\''s'");
        assert_eq!(place_script("/tmp/a", "/etc/b c"), "cp -f -- '/tmp/a' '/etc/b c' && rm -f -- '/tmp/a'");
    }

    #[test]
    fn rename_script_refuses_existing() {
        let s = rename_script("/a/it's", "/a/b");
        assert!(s.contains(r"'/a/it'\''s'") && s.contains("目标已存在"));
        assert!(valid_new_name("新名字.txt") && !valid_new_name("a/b") && !valid_new_name("..") && !valid_new_name(""));
    }

    #[test]
    fn sudo_problem_classified() {
        assert!(sudo_problem("sudo: a password is required").unwrap().contains("密码"));
        assert!(sudo_problem("bob is not in the sudoers file").unwrap().contains("sudo 权限"));
        assert!(sudo_problem("sh: sudo: command not found").unwrap().contains("没有 sudo"));
        assert_eq!(sudo_problem("mkdir: cannot create directory: File exists"), None);
    }

    #[test]
    fn join_and_parent() {
        assert_eq!(join_remote("/", "a"), "/a");
        assert_eq!(join_remote("/var/lib", "docker"), "/var/lib/docker");
        assert_eq!(join_remote("/var/", "x"), "/var/x");
        assert_eq!(parent_of("/var/lib/docker"), "/var/lib");
        assert_eq!(parent_of("/var"), "/");
        assert_eq!(parent_of("/var/"), "/");
    }

    #[test]
    fn plan_expands_dirs_before_children() {
        let d = std::env::temp_dir().join(format!("otter-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("proj/sub")).unwrap();
        std::fs::write(d.join("proj/a.txt"), b"hello").unwrap();
        std::fs::write(d.join("proj/sub/b.txt"), b"12").unwrap();
        let plan = plan_upload(&[d.join("proj")], "/srv");
        let got: Vec<_> = plan.iter().map(|p| (p.remote.as_str(), p.is_dir, p.size)).collect();
        assert_eq!(got, vec![("/srv/proj", true, 0), ("/srv/proj/a.txt", false, 5), ("/srv/proj/sub", true, 0), ("/srv/proj/sub/b.txt", false, 2)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unique_local_adds_suffix() {
        let d = std::env::temp_dir().join(format!("otter-uniq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(unique_local(&d, "a.txt"), d.join("a.txt"));
        std::fs::write(d.join("a.txt"), b"").unwrap();
        assert_eq!(unique_local(&d, "a.txt"), d.join("a (1).txt"));
        std::fs::write(d.join("a (1).txt"), b"").unwrap();
        assert_eq!(unique_local(&d, "a.txt"), d.join("a (2).txt"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_unsafe_names() {
        for bad in ["", ".", "..", "../x", "a/b", "/etc/passwd", "a\\b", "a\0b"] {
            assert!(!safe_component(bad), "{bad:?}");
        }
        for ok in ["a", ".bashrc", "新建 文件夹", "a b.tar.gz", "..x", "x.."] {
            assert!(safe_component(ok), "{ok:?}");
        }
    }

    #[test]
    fn mode_strings() {
        assert_eq!(mode_string(true, false, "rwxr-xr-x"), "drwxr-xr-x");
        assert_eq!(mode_string(false, true, "rwxrwxrwx"), "lrwxrwxrwx");
        assert_eq!(mode_string(false, false, "rw-r--r--"), "-rw-r--r--");
    }

    /// 端到端:对真实 sshd 走一遍 列目录 / 新建 / 上传(文件+文件夹)/ 下载 / 删除。
    /// 需要 `OTTER_TEST_SSH=user@host:port`(认证走 SSH Agent),且 `HOME` 指向临时目录;默认跳过。
    #[test]
    fn end_to_end_against_real_sshd() {
        let Ok(target) = std::env::var("OTTER_TEST_SSH") else { return };
        let work = std::env::var("OTTER_TEST_DIR").expect("OTTER_TEST_DIR 远程可写目录");
        let sftp = Sftp::connect(Conn::parse(&target), None);
        let wait = |cond: &dyn Fn() -> bool, what: &str| {
            for _ in 0..200 {
                if cond() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("等待超时:{what};状态 {:?}", sftp.status());
        };
        // 首次连接:确认主机指纹
        wait(&|| match sftp.status() {
            Status::HostPrompt(_) => {
                sftp.answer_host(true);
                false
            }
            Status::Ready => true,
            Status::Failed(e) => panic!("连接失败:{e}"),
            _ => false,
        }, "连接");
        assert!(!sftp.home().is_empty());

        // 本地素材
        let loc = std::env::temp_dir().join(format!("otter-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&loc);
        std::fs::create_dir_all(loc.join("proj/sub")).unwrap();
        std::fs::write(loc.join("proj/a.txt"), vec![7u8; 700_000]).unwrap();
        std::fs::write(loc.join("proj/sub/b.txt"), b"bee").unwrap();
        std::fs::write(loc.join("single.txt"), b"hello").unwrap();

        let list = |p: &str| {
            sftp.list(p);
            wait(&|| sftp.dir(p).is_some_and(|d| !d.loading), "列目录");
            sftp.dir(p).unwrap()
        };
        let busy = || sftp.transfers().iter().any(|t| t.state == TransferState::Running);

        // 新建文件夹
        sftp.mkdir(&join_remote(&work, "e2e"));
        let d = join_remote(&work, "e2e");
        wait(&|| sftp.dir(&work).is_some_and(|x| x.entries.iter().any(|e| e.name == "e2e" && e.is_dir)), "mkdir");

        // 上传文件 + 文件夹
        sftp.upload(vec![loc.join("proj"), loc.join("single.txt")], &d);
        std::thread::sleep(std::time::Duration::from_millis(200));
        wait(&|| !busy(), "上传");
        let ts = sftp.transfers();
        assert!(ts.iter().all(|t| t.state == TransferState::Done), "{ts:?}");
        let up = list(&d);
        assert!(up.error.is_none());
        let names: Vec<_> = up.entries.iter().map(|e| (e.name.as_str(), e.is_dir, e.size)).collect();
        assert_eq!(names, vec![("proj", true, up.entries[0].size), ("single.txt", false, 5)]);
        assert_eq!(list(&join_remote(&d, "proj")).entries.iter().find(|e| e.name == "a.txt").unwrap().size, 700_000);
        assert_eq!(list(&join_remote(&d, "proj/sub")).entries[0].name, "b.txt");

        // 下载文件夹(本地已有同名 → 自动加后缀)
        let dl = loc.join("dl");
        std::fs::create_dir_all(dl.join("proj")).unwrap();
        sftp.download(&join_remote(&d, "proj"), true, dl.clone());
        std::thread::sleep(std::time::Duration::from_millis(200));
        wait(&|| !busy(), "下载");
        assert_eq!(std::fs::read(dl.join("proj (1)/a.txt")).unwrap().len(), 700_000);
        assert_eq!(std::fs::read(dl.join("proj (1)/sub/b.txt")).unwrap(), b"bee");
        sftp.download(&join_remote(&d, "single.txt"), false, dl.clone());
        std::thread::sleep(std::time::Duration::from_millis(200));
        wait(&|| !busy(), "下载文件");
        assert_eq!(std::fs::read(dl.join("single.txt")).unwrap(), b"hello");

        // 服务器 → 服务器:第二条独立连接作为目的端,中转文件夹(含 700KB 文件)和单文件;重名自动加后缀
        let dst = Sftp::connect(Conn::parse(&target), None);
        for _ in 0..200 {
            if matches!(dst.status(), Status::Ready) {
                break;
            }
            if matches!(dst.status(), Status::HostPrompt(_)) {
                dst.answer_host(true);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let d2 = join_remote(&work, "e2e-dst");
        dst.mkdir(&d2);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let dbusy = || dst.transfers().iter().any(|t| t.state == TransferState::Running);
        for _ in 0..3 {
            dst.relay_from(&sftp, &join_remote(&d, "proj"), true, &d2);
            std::thread::sleep(std::time::Duration::from_millis(300));
            wait(&|| !dbusy(), "中转文件夹");
        }
        dst.relay_from(&sftp, &join_remote(&d, "single.txt"), false, &d2);
        std::thread::sleep(std::time::Duration::from_millis(300));
        wait(&|| !dbusy(), "中转文件");
        let ts = dst.transfers();
        assert!(ts.len() == 4 && ts.iter().all(|t| t.state == TransferState::Done && t.done == t.total), "{ts:?}");
        let list2 = |p: &str| {
            dst.list(p);
            for _ in 0..100 {
                if dst.dir(p).is_some_and(|d| !d.loading) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            dst.dir(p).unwrap()
        };
        let top: Vec<_> = list2(&d2).entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(top, vec!["proj", "proj (1)", "proj (2)", "single.txt"]);
        assert_eq!(list2(&join_remote(&d2, "proj (1)")).entries.iter().find(|e| e.name == "a.txt").unwrap().size, 700_000);
        assert_eq!(list2(&join_remote(&d2, "proj/sub")).entries[0].name, "b.txt");
        sftp.remove(&d2, true);

        // 递归删除
        sftp.remove(&d, true);
        wait(&|| sftp.dir(&work).is_some_and(|x| !x.loading && !x.entries.iter().any(|e| e.name == "e2e")), "删除");

        // 不存在的目录 → 报错而不是卡住
        let bad = list("/definitely/not/here");
        assert!(bad.error.is_some() && bad.entries.is_empty());
        let _ = std::fs::remove_dir_all(&loc);
    }

    #[test]
    fn transfer_names() {
        assert_eq!(transfer_name(&["a".into()]), "a");
        assert_eq!(transfer_name(&["a".into(), "b".into(), "c".into()]), "a 等 3 项");
    }

    #[test]
    fn expand_remote_tilde_handles_home_and_abs() {
        assert_eq!(expand_remote_tilde("~", "/home/chen"), "/home/chen");
        assert_eq!(expand_remote_tilde("~/app/a.txt", "/home/chen"), "/home/chen/app/a.txt");
        assert_eq!(expand_remote_tilde("/tmp/a.txt", "/home/chen"), "/tmp/a.txt");
        assert_eq!(expand_remote_tilde("rel/a.txt", "/home/chen"), "rel/a.txt");
    }
}

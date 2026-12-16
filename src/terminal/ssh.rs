//! SSH 会话:russh 跑在后台 tokio 运行时里,和界面之间用 channel 传字节。
//!
//! 对外是一对阻塞的 `Read`/`Write`(喂给 `gpui_xterm::TerminalView::new`)、
//! 一个调整行列的句柄和一个状态。密码、口令和主机密钥确认都在「连接中」页的卡片里完成(`Handle::secret_prompt/answer_secret`、`host_prompt/answer_host`)。

use crate::logs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use zeroize::Zeroizing;

use russh::client;
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect};
use tokio::sync::mpsc as tokio_mpsc;

/// 私钥认证材料(PEM 文本和可选口令),用完即清零。
#[derive(Clone)]
pub struct KeyAuth {
    pub pem: Zeroizing<String>,
    pub passphrase: Option<Zeroizing<String>>,
    /// 来源标签(导入时的路径),只用于日志
    pub label: String,
}

/// 一个节点的认证方式,可叠加;连接时依次尝试 私钥 → SSH Agent → 密码。
/// 三项都没有时,连接时在终端里问密码。
#[derive(Clone, Default)]
pub struct Auth {
    pub key: Option<KeyAuth>,
    pub agent: bool,
    pub password: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for Auth {
    // 不输出任何秘密内容
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Auth {{ key: {}, agent: {}, password: {} }}", self.key.is_some(), self.agent, self.password.is_some())
    }
}

impl Auth {
    fn describe(&self) -> String {
        let mut v = Vec::new();
        if let Some(k) = &self.key {
            v.push(format!("私钥 {}", k.label));
        }
        if self.agent {
            v.push("SSH Agent".into());
        }
        if self.password.is_some() {
            v.push("密码".into());
        }
        if v.is_empty() { "密码(手动输入)".into() } else { v.join("、") }
    }
}

#[derive(Clone, Debug)]
pub struct Conn {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    /// 读取已保存的认证信息失败(如系统凭据库不可用);连接时直接报这个错
    pub auth_error: Option<String>,
    /// 不开登录 shell,而是在 pty 里直接跑这条命令(容器终端的 `docker exec -it`)。这种连接断了不自动重连
    pub exec: Option<Exec>,
    /// SSH 前置敲门 UDP 端口序列（非空时在建 TCP 连接前按顺序发送 UDP 敲门包）
    pub knock_ports: Vec<u16>,
}

/// pty 里直接执行的命令
#[derive(Clone, Debug)]
pub struct Exec {
    pub command: String,
    /// 命令启动后先写给它的一行输入(`sudo -S` 要的密码)。命令行里不放密码
    pub stdin_first: Option<Zeroizing<String>>,
}

impl Conn {
    /// 是否有可自动使用的认证(私钥 / Agent / 已保存的密码);没有就要在终端里手输密码,不能自动重连。
    pub fn has_saved_auth(&self) -> bool {
        self.auth.key.is_some() || self.auth.agent || self.auth.password.is_some()
    }

    /// 从 `user@host` / `user@host:port` 解析,认证默认 SSH Agent。
    pub fn parse(user_host: &str) -> Conn {
        let (user, rest) = user_host.split_once('@').unwrap_or(("root", user_host));
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().unwrap()),
            _ => (rest, 22),
        };
        Conn { host: host.into(), port, user: user.into(), auth: Auth { agent: true, ..Default::default() }, auth_error: None, exec: None, knock_ports: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Connecting,
    /// 正在终端里等用户输入(确认指纹 / 密码 / 口令)
    Waiting,
    Connected,
    /// 连接中断后正在自动重连(第几次);终端画面保留,界面盖一层加载状态
    Reconnecting(u32),
    Closed(Option<String>),
}

/// 首次连接时等用户确认的主机密钥,界面的「连接中」页据此显示确认卡片。
#[derive(Clone, Debug, PartialEq)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub algo: String,
    pub fingerprint: String,
}

/// 终端已认证的 SSH 连接,连上后放在这里;SFTP 直接在它上面开通道,不用再连一次。
pub(crate) type Link = Arc<Mutex<Option<Arc<client::Handle<Client>>>>>;

/// 一次会话结束的原因
enum End {
    /// shell 正常退出(用户 exit / 服务器关闭了 shell)
    Exited,
    /// 连接意外中断(网络断开、服务器重启),可以自动重连
    Lost,
    /// 界面丢弃了句柄
    Dropped,
}

/// 连接偏好(设置页「连接」):保活间隔、连接超时(秒)、断线自动重连
static KEEPALIVE_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(15);
static CONNECT_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(15);
static AUTO_RECONNECT: AtomicBool = AtomicBool::new(true);
pub const KEY_KEEPALIVE: &str = "ssh_keepalive_secs";
pub const KEY_CONNECT_TIMEOUT: &str = "ssh_connect_timeout_secs";
pub const KEY_AUTO_RECONNECT: &str = "ssh_auto_reconnect";

pub fn keepalive_secs() -> u64 {
    KEEPALIVE_SECS.load(Ordering::Relaxed)
}
pub fn set_keepalive_secs(v: u64) {
    KEEPALIVE_SECS.store(v.clamp(5, 300), Ordering::Relaxed);
}
pub fn connect_secs() -> u64 {
    CONNECT_SECS.load(Ordering::Relaxed)
}
pub fn set_connect_secs(v: u64) {
    CONNECT_SECS.store(v.clamp(5, 300), Ordering::Relaxed);
}
pub fn auto_reconnect() -> bool {
    AUTO_RECONNECT.load(Ordering::Relaxed)
}
pub fn set_auto_reconnect(on: bool) {
    AUTO_RECONNECT.store(on, Ordering::Relaxed);
}

/// 启动时按记住的设置恢复
pub fn restore_prefs(st: &crate::store::Store) {
    if let Some(v) = st.get_setting(KEY_KEEPALIVE).and_then(|v| v.parse().ok()) {
        set_keepalive_secs(v);
    }
    if let Some(v) = st.get_setting(KEY_CONNECT_TIMEOUT).and_then(|v| v.parse().ok()) {
        set_connect_secs(v);
    }
    set_auto_reconnect(st.get_setting(KEY_AUTO_RECONNECT).as_deref() != Some("off"));
}

/// 自动重连的最多次数和每次之前等待的秒数
const RECONNECT_DELAYS: [u64; 5] = [1, 2, 4, 8, 15];

/// 连接过程中需要用户输入的密码/口令,界面的「连接中」页据此显示输入卡片(不在终端里问)。
#[derive(Clone, Debug, PartialEq)]
pub struct SecretPrompt {
    /// 每次提示唯一,界面据此重建输入框
    pub id: u64,
    pub title: String,
    pub hint: String,
    /// 上一次输入不对时的提示
    pub error: Option<String>,
    /// 是否提供「保存到节点」选项(只有保存的密码被拒、重新输入时才有)
    pub offer_save: bool,
}

/// 用户的回答:(输入, 是否保存到节点);取消为 None。
pub(crate) type SecretAnswer = Option<(Zeroizing<String>, bool)>;
pub(crate) type PendingSecret = Arc<Mutex<Option<(SecretPrompt, Option<tokio::sync::oneshot::Sender<SecretAnswer>>)>>>;

/// 待确认的主机密钥 + 回复通道。
pub(crate) type PendingHost = Arc<Mutex<Option<(HostKeyPrompt, Option<tokio::sync::oneshot::Sender<bool>>)>>>;

/// 连接过程里的一步,界面的「连接中」页据此逐步展示。
#[derive(Clone, Debug, PartialEq)]
pub enum StepState {
    Running,
    Done,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub label: &'static str,
    pub state: StepState,
}

/// 连接要走的步骤,顺序固定。
pub const STEP_LABELS: [&str; 3] = ["连接服务器", "身份认证", "打开终端"];

/// 后台 tokio 运行时,整个进程一个。
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("ssh").build().expect("tokio runtime")
    })
}

/// 终端读到的字节(阻塞读)。会话结束、发送端释放后返回 0,终端据此显示退出。
pub struct Output {
    rx: std_mpsc::Receiver<Vec<u8>>,
    left: Vec<u8>,
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left.is_empty() {
            match self.rx.recv() {
                Ok(v) => self.left = v,
                Err(_) => return Ok(0),
            }
        }
        let n = self.left.len().min(buf.len());
        buf[..n].copy_from_slice(&self.left[..n]);
        self.left.drain(..n);
        Ok(n)
    }
}

/// 终端写出的字节(按键、粘贴)。
pub struct Input(tokio_mpsc::UnboundedSender<Vec<u8>>);

impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // 会话已结束时丢弃输入,不报错
        let _ = self.0.send(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 界面持有的一端。丢弃它就会断开连接。
pub struct Handle {
    input: tokio_mpsc::UnboundedSender<Vec<u8>>,
    resize: tokio_mpsc::UnboundedSender<(u16, u16)>,
    pub status: Arc<Mutex<Status>>,
    pub steps: Arc<Mutex<Vec<Step>>>,
    host_prompt: PendingHost,
    secret: PendingSecret,
    ever: Arc<AtomicBool>,
    epoch: Arc<AtomicU32>,
    link: Link,
    /// 用户在终端里输入了新密码、登录成功、并选择保存:等界面写回节点(取走一次)
    new_password: PwSlot,
    abort: tokio::task::AbortHandle,
}

/// 一个可跨任务传递的密码槽
pub(crate) type PwSlot = Arc<Mutex<Option<Zeroizing<String>>>>;

impl Handle {
    /// 取走用户选择保存的新密码(只返回一次)
    pub(crate) fn take_new_password(&self) -> Option<Zeroizing<String>> {
        self.new_password.lock().ok().and_then(|mut g| g.take())
    }

    /// 当前可用的已认证连接(没连上、重连中为 None)
    pub(crate) fn session(&self) -> Option<Arc<client::Handle<Client>>> {
        self.link.lock().ok().and_then(|g| g.clone())
    }
    /// 每次(重新)连上加一;SFTP 据此知道旧通道已随旧连接失效
    pub fn generation(&self) -> u32 {
        self.epoch.load(Ordering::Relaxed)
    }
    /// 往会话里直接写字节(用来补发终端组件漏掉的按键)
    pub fn inputter(&self) -> tokio_mpsc::UnboundedSender<Vec<u8>> {
        self.input.clone()
    }
    pub fn resizer(&self) -> tokio_mpsc::UnboundedSender<(u16, u16)> {
        self.resize.clone()
    }
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or(Status::Closed(None))
    }
    /// 正在等用户确认的新主机指纹
    pub fn host_prompt(&self) -> Option<HostKeyPrompt> {
        self.host_prompt.lock().ok().and_then(|g| g.as_ref().map(|(p, _)| p.clone()))
    }
    /// 回答主机指纹确认:`true` 信任并继续,`false` 取消连接
    pub fn answer_host(&self, yes: bool) {
        if let Ok(mut g) = self.host_prompt.lock() {
            if let Some(tx) = g.as_mut().and_then(|(_, tx)| tx.take()) {
                let _ = tx.send(yes);
            }
        }
    }
    /// 正在等用户输入的密码/口令
    pub fn secret_prompt(&self) -> Option<SecretPrompt> {
        self.secret.lock().ok().and_then(|g| g.as_ref().map(|(p, _)| p.clone()))
    }
    /// 回答密码/口令输入:None 取消连接
    pub(crate) fn answer_secret(&self, a: SecretAnswer) {
        if let Ok(mut g) = self.secret.lock() {
            if let Some(tx) = g.as_mut().and_then(|(_, tx)| tx.take()) {
                let _ = tx.send(a);
            }
        }
    }
    pub fn steps(&self) -> Vec<Step> {
        self.steps.lock().map(|s| s.clone()).unwrap_or_default()
    }
    /// 是否进过 shell。没进过就是还在连或者连接失败,界面显示「连接中」页;进过之后断线只是盖一层重连状态。
    pub fn ever_connected(&self) -> bool {
        self.ever.load(Ordering::Relaxed)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

pub fn connect(conn: Conn, cols: usize, rows: usize, activity: Arc<super::Activity>) -> (Input, Output, Handle) {
    let (out_tx, out_rx) = std_mpsc::channel::<Vec<u8>>();
    let (in_tx, in_rx) = tokio_mpsc::unbounded_channel::<Vec<u8>>();
    let (rs_tx, rs_rx) = tokio_mpsc::unbounded_channel::<(u16, u16)>();
    let status = Arc::new(Mutex::new(Status::Connecting));
    let steps = Arc::new(Mutex::new(Vec::new()));
    let host_prompt: PendingHost = Arc::new(Mutex::new(None));
    let st = status.clone();
    let steps_io = steps.clone();
    let hp_io = host_prompt.clone();
    let secret: PendingSecret = Arc::default();
    let secret_io = secret.clone();
    let ever = Arc::new(AtomicBool::new(false));
    let epoch = Arc::new(AtomicU32::new(0));
    let link: Link = Arc::new(Mutex::new(None));
    let (ever_io, epoch_io, link_io) = (ever.clone(), epoch.clone(), link.clone());
    let new_password: PwSlot = Arc::new(Mutex::new(None));
    let new_pw_io = new_password.clone();
    let join = runtime().spawn(async move {
        let io = Io { out: out_tx, inp: Arc::new(tokio::sync::Mutex::new(in_rx)), status: st.clone(), steps: steps_io, host_prompt: hp_io, secret: secret_io, interactive: true, probe: false, ever: ever_io, epoch: epoch_io, link: link_io, activity, pw_override: Arc::new(Mutex::new(None)), save_pw: new_pw_io };
        let label = format!("{}@{}:{}", conn.user, conn.host, conn.port);
        logs::push(logs::Level::Debug, &label, "开始连接");
        let size = Arc::new(Mutex::new((cols as u16, rows as u16)));
        let mut rs_rx = rs_rx;
        let mut attempt = 0usize;
        let reason = loop {
            let epoch0 = io.epoch.load(Ordering::Relaxed);
            let (c, r) = size.lock().map(|g| *g).unwrap_or((80, 24));
            let res = run(&conn, c, r, io.clone(), &mut rs_rx, &size).await;
            if io.epoch.load(Ordering::Relaxed) != epoch0 {
                attempt = 0; // 这一轮连上过,重新计数
            }
            let lost = match res {
                Ok(End::Exited) => {
                    logs::push(logs::Level::Info, &label, "连接已关闭");
                    break None;
                }
                Ok(End::Dropped) => break None,
                Ok(End::Lost) => "连接中断".to_string(),
                Err(e) => e,
            };
            // 没进过 shell、认证/指纹问题、没有可自动使用的认证、次数用完:不再自动重连
            let retry = auto_reconnect() && io.ever.load(Ordering::Relaxed) && conn.exec.is_none() && conn.has_saved_auth() && !io.failed_at_auth() && !is_fatal(&lost) && attempt < RECONNECT_DELAYS.len();
            if !retry {
                // 重试用完了:写明次数,界面浮层据此告诉用户「不是没试」
                let exhausted = attempt >= RECONNECT_DELAYS.len();
                let lost = if exhausted { format!("已自动重试 {attempt} 次,仍然连不上:{lost}") } else { lost };
                logs::push(logs::Level::Error, &label, lost.clone());
                // 重试用完时界面会弹「连接已断开」浮层,已经写明原因,终端里不再重复打印
                if !exhausted {
                    io.say(&format!("\r\n\x1b[31m{lost}\x1b[0m\r\n"));
                }
                io.fail_step(&lost);
                break Some(lost);
            }
            let delay = RECONNECT_DELAYS[attempt];
            attempt += 1;
            set(&st, Status::Reconnecting(attempt as u32));
            logs::push(logs::Level::Warn, &label, format!("{lost},{delay} 秒后自动重连({attempt}/{})", RECONNECT_DELAYS.len()));
            // 断线期间敲的键不要在重连后一股脑发出去
            {
                let mut g = io.inp.lock().await;
                while g.try_recv().is_ok() {}
            }
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            io.steps.lock().map(|mut g| g.clear()).ok();
            logs::push(logs::Level::Debug, &label, "开始连接");
        };
        set(&st, Status::Closed(reason));
        // io 在这里释放,Output 读到 0
    });
    (Input(in_tx.clone()), Output { rx: out_rx, left: Vec::new() }, Handle { input: in_tx, resize: rs_tx, status, steps, host_prompt, secret, ever, epoch, link, new_password, abort: join.abort_handle() })
}

/// 重连也没有用的错误:主机指纹问题、认证被拒。
fn is_fatal(e: &str) -> bool {
    ["主机密钥", "未确认新主机", "认证失败", "读取认证信息失败"].iter().any(|k| e.contains(k))
}

fn set(st: &Arc<Mutex<Status>>, s: Status) {
    if let Ok(mut g) = st.lock() {
        *g = s;
    }
}

#[derive(Clone)]
pub(crate) struct Io {
    out: std_mpsc::Sender<Vec<u8>>,
    inp: Arc<tokio::sync::Mutex<tokio_mpsc::UnboundedReceiver<Vec<u8>>>>,
    status: Arc<Mutex<Status>>,
    steps: Arc<Mutex<Vec<Step>>>,
    host_prompt: PendingHost,
    secret: PendingSecret,
    /// 有界面可以回答密码输入(终端会话);SFTP/docker 的后台连接没有
    interactive: bool,
    /// 只测试能不能连上(编辑节点的「测试连接」):遇到没见过的主机密钥直接放行、不记录
    probe: bool,
    ever: Arc<AtomicBool>,
    epoch: Arc<AtomicU32>,
    link: Link,
    /// 终端的执行状态;SFTP 用的无界面会话里是个用不上的占位
    activity: Arc<super::Activity>,
    /// 保存的密码被拒、用户现场输入了能用的新密码:本次连接(含自动重连)改用它
    pw_override: PwSlot,
    /// 用户选择把新密码保存到节点
    save_pw: PwSlot,
}

impl Io {
    /// 没有终端的场景(SFTP):输出和输入都丢弃,只保留主机指纹确认。
    pub(crate) fn headless(host_prompt: PendingHost, steps: Arc<Mutex<Vec<Step>>>) -> Io {
        let (out, _) = std_mpsc::channel();
        let (_, inp) = tokio_mpsc::unbounded_channel();
        Io { out, inp: Arc::new(tokio::sync::Mutex::new(inp)), status: Arc::new(Mutex::new(Status::Connecting)), steps, host_prompt, secret: Arc::default(), interactive: false, probe: false, ever: Arc::new(AtomicBool::new(false)), epoch: Arc::new(AtomicU32::new(0)), link: Arc::new(Mutex::new(None)), activity: Arc::default(), pw_override: Arc::new(Mutex::new(None)), save_pw: Arc::new(Mutex::new(None)) }
    }

    /// 测试连接用的无界面会话:不问指纹、不记录新主机
    pub(crate) fn probe(steps: Arc<Mutex<Vec<Step>>>) -> Io {
        Io { probe: true, ..Io::headless(Arc::new(Mutex::new(None)), steps) }
    }

    /// 步骤里最近一条失败原因(比连接库返回的笼统错误更具体)
    pub(crate) fn failure(&self) -> Option<String> {
        self.steps.lock().ok().and_then(|g| g.iter().rev().find_map(|s| if let StepState::Failed(m) = &s.state { Some(m.clone()) } else { None }))
    }

    /// 挂出主机指纹确认,等界面回答(取消、会话被丢弃都算拒绝)
    async fn confirm_host(&self, prompt: HostKeyPrompt) -> bool {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if let Ok(mut g) = self.host_prompt.lock() {
            *g = Some((prompt, Some(tx)));
        }
        let ans = rx.await.unwrap_or(false);
        if let Ok(mut g) = self.host_prompt.lock() {
            *g = None;
        }
        ans
    }

    /// 开始下一步
    /// 失败时正停在「身份认证」这一步(重试也没用)
    pub(crate) fn failed_at_auth(&self) -> bool {
        self.steps.lock().map(|g| g.len() == 2 && g.last().is_some_and(|s| s.state == StepState::Running)).unwrap_or(false)
    }

    pub(crate) fn steps_empty(&self) -> bool {
        self.steps.lock().map(|g| g.is_empty()).unwrap_or(true)
    }

    pub(crate) fn begin_step(&self, label: &'static str) {
        if let Ok(mut g) = self.steps.lock() {
            g.push(Step { label, state: StepState::Running });
        }
    }

    /// 当前这步完成
    pub(crate) fn done_step(&self) {
        if let Ok(mut g) = self.steps.lock() {
            if let Some(last) = g.last_mut().filter(|s| s.state == StepState::Running) {
                last.state = StepState::Done;
            }
        }
    }

    /// 当前这步失败并记下原因。已经有失败原因(更具体的)就不覆盖。
    pub(crate) fn fail_step(&self, msg: &str) {
        if let Ok(mut g) = self.steps.lock() {
            if let Some(last) = g.last_mut().filter(|s| s.state == StepState::Running) {
                last.state = StepState::Failed(msg.to_string());
            }
        }
    }

    fn say(&self, text: &str) {
        let _ = self.out.send(text.as_bytes().to_vec());
    }

    /// 挂出密码/口令输入,等「连接中」页回答(取消、会话被丢弃返回 None)。没有界面的连接(SFTP、docker)直接返回 None。
    async fn ask_secret(&self, title: String, hint: String, error: Option<String>, offer_save: bool) -> SecretAnswer {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if !self.interactive {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let prompt = SecretPrompt { id: NEXT.fetch_add(1, Ordering::Relaxed), title, hint, error, offer_save };
        if let Ok(mut g) = self.secret.lock() {
            *g = Some((prompt, Some(tx)));
        }
        let ans = rx.await.unwrap_or(None);
        if let Ok(mut g) = self.secret.lock() {
            *g = None;
        }
        ans
    }

    /// 在终端里问一行。`echo=false` 不回显(密码)。Ctrl-C 或输入通道关闭返回 None。
    async fn ask(&self, prompt: &str, echo: bool) -> Option<String> {
        self.say(prompt);
        let prev = self.status.lock().map(|s| s.clone()).unwrap_or(Status::Connecting);
        set(&self.status, Status::Waiting);
        let mut line = String::new();
        let mut inp = self.inp.lock().await;
        let result = 'outer: loop {
            let chunk = inp.recv().await?;
            for ch in String::from_utf8_lossy(&chunk).chars() {
                match ch {
                    '\r' | '\n' => {
                        self.say("\r\n");
                        break 'outer Some(std::mem::take(&mut line));
                    }
                    '\u{3}' => {
                        self.say("^C\r\n");
                        break 'outer None;
                    }
                    '\u{7f}' | '\u{8}' => {
                        if line.pop().is_some() && echo {
                            self.say("\x08 \x08");
                        }
                    }
                    c if c.is_control() => {}
                    c => {
                        line.push(c);
                        if echo {
                            self.say(&c.to_string());
                        }
                    }
                }
            }
        };
        set(&self.status, prev);
        result
    }
}

pub(crate) fn known_hosts_file() -> PathBuf {
    // 和 macOS 上原来的 ~/Library/Application Support/otter/known_hosts 是同一个位置
    crate::store::data_dir().unwrap_or_else(|| crate::platform::home_dir().join(".otter")).join("known_hosts")
}

pub(crate) struct Client {
    io: Io,
    host: String,
    port: u16,
    /// 远程端口转发(-R)入站通道回调;非隧道会话为 None
    forwarded: Option<tokio_mpsc::UnboundedSender<russh::Channel<client::Msg>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            self.io.say("\x1b[31m不支持主机证书\x1b[0m\r\n");
            return Ok(false);
        };
        verify_host(&self.io, &self.host, self.port, key).await
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        _connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _handle: russh::ChannelOpenHandleInner<client::Msg>,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = &self.forwarded {
            let _ = tx.send(channel);
        }
        Ok(())
    }
}

/// 主机密钥:已知且一致才放行;首次见到要用户确认;不一致直接拒绝。
async fn verify_host(io: &Io, host: &str, port: u16, key: &PublicKey) -> Result<bool, russh::Error> {
    let path = known_hosts_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(&path);
    let fp = key.fingerprint(HashAlg::Sha256);
    match keys::known_hosts::check_known_hosts_path(host, port, key, &path) {
        Ok(true) => Ok(true),
        Ok(false) if io.probe => Ok(true),
        Ok(false) => {
            logs::push(logs::Level::Info, &format!("{host}:{port}"), format!("首次连接,等待确认指纹 {fp}"));
            let prompt = HostKeyPrompt { host: host.to_string(), port, algo: key.algorithm().to_string(), fingerprint: fp.to_string() };
            if io.confirm_host(prompt).await {
                let _ = keys::known_hosts::learn_known_hosts_path(host, port, key, &path);
                logs::push(logs::Level::Info, &format!("{host}:{port}"), format!("已信任新主机 {fp}"));
                Ok(true)
            } else {
                logs::push(logs::Level::Warn, &format!("{host}:{port}"), "未确认新主机,已取消连接");
                io.fail_step("未确认新主机的指纹,已取消连接");
                Ok(false)
            }
        }
        Err(keys::Error::KeyChanged { .. }) => {
            logs::push(logs::Level::Error, &format!("{host}:{port}"), format!("主机密钥与记录不一致,已拒绝连接(新指纹 {fp})"));
            io.fail_step(&format!("主机密钥与已记录的不一致,已拒绝连接(新指纹 {fp})。可能存在中间人攻击;若服务器确实重装过,请到「已知主机」里删除该主机的记录后重试"));
            io.say(&format!(
                "\x1b[1;31m警告:{host}:{port} 的主机密钥与记录不一致!\x1b[0m\r\n新指纹:{fp}\r\n可能存在中间人攻击,已拒绝连接。若服务器确实重装过,请先从\r\n{} 中删除该主机的记录。\r\n",
                path.display()
            ));
            Ok(false)
        }
        Err(e) => {
            io.say(&format!("\x1b[31m读取已知主机失败:{e}\x1b[0m\r\n"));
            Ok(false)
        }
    }
}

pub(crate) fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => crate::platform::home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

/// SSH 连接前按顺序向目标主机发送 UDP 敲门包（Port Knocking），任何失败均不阻塞后续 TCP 连接
async fn send_udp_knock(host: &str, ports: &[u16], label: &str) {
    if ports.is_empty() {
        return;
    }
    let Ok(Ok(mut addrs)) = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        tokio::net::lookup_host((host, ports[0])),
    )
    .await
    else {
        return;
    };
    let Some(first_addr) = addrs.next() else {
        return;
    };
    let target_ip = first_addr.ip();
    let bind_addr = if target_ip.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let Ok(sock) = tokio::net::UdpSocket::bind(bind_addr).await else {
        return;
    };
    logs::push(logs::Level::Debug, label, format!("发送 SSH 前置敲门序列: {:?}", ports));
    for (idx, &p) in ports.iter().enumerate() {
        let _ = sock.send_to(b"ok", (target_ip, p)).await;
        if idx + 1 < ports.len() {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        }
    }
    // 留短暂窗口让远端 otter-guard 写入防火墙放行集合
    tokio::time::sleep(std::time::Duration::from_millis(90)).await;
}

/// 建 TCP 连接。单次只等 3 秒,没连上就立刻重试(首个 SYN 被丢,如内网首包 ARP/路由未就绪,
/// 等满整个超时才发现不如重来一次);总时长受「连接超时」设置限制。
async fn tcp_connect(conn: &Conn, label: &str) -> Result<tokio::net::TcpStream, String> {
    const PER_TRY: std::time::Duration = std::time::Duration::from_secs(3);
    let total = std::time::Duration::from_secs(connect_secs());
    let start = std::time::Instant::now();
    let mut n = 0;
    loop {
        n += 1;
        let left = total.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err("连接超时".into());
        }
        if !conn.knock_ports.is_empty() {
            send_udp_knock(&conn.host, &conn.knock_ports, label).await;
        }
        match tokio::time::timeout(PER_TRY.min(left), tokio::net::TcpStream::connect((conn.host.as_str(), conn.port))).await {
            Ok(Ok(st)) => {
                let _ = st.set_nodelay(true);
                if n > 1 {
                    logs::push(logs::Level::Debug, label, format!("第 {n} 次尝试连上 TCP"));
                }
                return Ok(st);
            }
            // 明确被拒绝、主机名解析不了等:重试没用,直接报
            Ok(Err(e)) => return Err(format!("连接失败:{e}")),
            Err(_) => logs::push(logs::Level::Debug, label, format!("TCP 连接 3 秒没响应,重试(第 {n} 次)")),
        }
    }
}

/// 连接服务器、校验主机密钥、认证,返回已认证的会话(终端和 SFTP 共用)。
/// 过程会通过 `io` 记录步骤和日志;首次连接的指纹确认走 `io.confirm_host`。
pub(crate) async fn open_authenticated(conn: &Conn, io: &Io) -> Result<client::Handle<Client>, String> {
    open_authenticated_with_forward(conn, io, None).await
}

/// 同 `open_authenticated`,额外支持为远程端口转发(-R)注册入站通道回调。
pub(crate) async fn open_authenticated_with_forward(
    conn: &Conn,
    io: &Io,
    forwarded: Option<tokio_mpsc::UnboundedSender<russh::Channel<client::Msg>>>,
) -> Result<client::Handle<Client>, String> {
    let config = Arc::new(client::Config { inactivity_timeout: None, keepalive_interval: Some(std::time::Duration::from_secs(keepalive_secs())), ..Default::default() });
    let handler = Client { io: io.clone(), host: conn.host.clone(), port: conn.port, forwarded };
    let label = format!("{}@{}:{}", conn.user, conn.host, conn.port);
    io.begin_step(STEP_LABELS[0]);
    logs::push(logs::Level::Debug, &label, format!("正在连接 {}:{}", conn.host, conn.port));
    let stream = tcp_connect(conn, &label).await?;
    logs::push(logs::Level::Debug, &label, "TCP 已连通，开始 SSH 握手");
    let mut session = tokio::time::timeout(std::time::Duration::from_secs(connect_secs()), client::connect_stream(config, stream, handler))
        .await
        .map_err(|_| "连接超时".to_string())?
        .map_err(|e| match e {
            russh::Error::UnknownKey => "主机密钥未被接受,连接已中止".to_string(),
            e => format!("连接失败:{e}"),
        })?;

    io.done_step();
    logs::push(logs::Level::Debug, &label, "已建立连接,主机密钥校验通过");
    io.begin_step(STEP_LABELS[1]);
    logs::push(
        logs::Level::Debug,
        &label,
        format!("开始认证({})", conn.auth.describe()),
    );
    authenticate(conn, io, &mut session).await?;
    io.done_step();
    Ok(session)
}

async fn run(conn: &Conn, cols: u16, rows: u16, io: Io, resize: &mut tokio_mpsc::UnboundedReceiver<(u16, u16)>, size: &Arc<Mutex<(u16, u16)>>) -> Result<End, String> {
    let label = format!("{}@{}:{}", conn.user, conn.host, conn.port);
    let session = Arc::new(open_authenticated(conn, &io).await?);
    io.begin_step(STEP_LABELS[2]);
    logs::push(logs::Level::Debug, &label, "认证成功");

    let mut ch = session.channel_open_session().await.map_err(|e| format!("打开会话失败:{e}"))?;
    ch.request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[]).await.map_err(|e| format!("申请终端失败:{e}"))?;
    match &conn.exec {
        Some(x) => {
            ch.exec(true, x.command.as_bytes()).await.map_err(|e| format!("启动命令失败:{e}"))?;
            if let Some(first) = &x.stdin_first {
                // 命令开头先 `stty -echo`;稍等它跑完再写,密码才不会回显出来
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                let line = Zeroizing::new(format!("{}\n", first.as_str()));
                ch.data(line.as_bytes()).await.map_err(|e| e.to_string())?;
            }
        }
        None => ch.request_shell(true).await.map_err(|e| format!("启动 shell 失败:{e}"))?,
    }
    io.done_step();
    logs::push(logs::Level::Debug, &label, "已打开终端");
    logs::push(logs::Level::Info, &label, format!("终端已连接({})", conn.auth.describe()));
    set(&io.status, Status::Connected);
    io.ever.store(true, Ordering::Relaxed);
    io.epoch.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut g) = io.link.lock() {
        *g = Some(session.clone());
    }

    let inp = io.inp.clone();
    let mut inp = inp.lock().await;
    let end = loop {
        tokio::select! {
            data = inp.recv() => match data {
                Some(d) => {
                    io.activity.on_input(&d);
                    if let Err(e) = ch.data(&d[..]).await {
                        break Err(e.to_string());
                    }
                }
                None => break Ok(End::Dropped),
            },
            Some((c, r)) = resize.recv() => {
                if let Ok(mut g) = size.lock() {
                    *g = (c, r);
                }
                let _ = ch.window_change(c as u32, r as u32, 0, 0).await;
            }
            msg = ch.wait() => match msg {
                Some(ChannelMsg::Data { data }) => { let _ = io.out.send(data.to_vec()); }
                Some(ChannelMsg::ExtendedData { data, .. }) => { let _ = io.out.send(data.to_vec()); }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    io.say(&format!("\r\n[连接已关闭,退出码 {exit_status}]\r\n"));
                    break Ok(End::Exited);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                    // 正常退出时 exit-status 可能晚一点到:再等一小会儿,等不到才算意外中断
                    let mut exited = false;
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(600), async {
                        while let Some(m) = ch.wait().await {
                            if let ChannelMsg::ExitStatus { exit_status } = m {
                                io.say(&format!("\r\n[连接已关闭,退出码 {exit_status}]\r\n"));
                                exited = true;
                                break;
                            }
                        }
                    })
                    .await;
                    break Ok(if exited { End::Exited } else { End::Lost });
                }
                _ => {}
            },
        }
    };
    if let Ok(mut g) = io.link.lock() {
        *g = None;
    }
    let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
    end
}

/// 保存的密码被服务器拒绝后,在「连接中」页最多问 3 次新密码。登录成功返回 true,用户勾选保存时 `save_pw` 交给界面写回节点。
/// 没有界面的连接(sftp、docker 等后台连接)`ask_secret` 直接返回 None,这里就什么都不做。
async fn retype_password(conn: &Conn, io: &Io, session: &mut client::Handle<Client>, allowed: &Allowed) -> Result<bool, String> {
    let target = format!("{}@{}", conn.user, conn.host);
    let mut error = Some("保存的密码被服务器拒绝了,可能已经修改".to_string());
    for _ in 0..3 {
        let Some((p, save)) = io.ask_secret(format!("{target} 的新密码"), "输入服务器上现在的密码".into(), error.take(), true).await else { break };
        if p.is_empty() {
            break;
        }
        let r = password_login(session, conn, io, allowed, p.as_str()).await?;
        if !r {
            error = Some("密码不对,请重试".into());
            continue;
        }
        if let Ok(mut g) = io.pw_override.lock() {
            *g = Some(p.clone());
        }
        if save {
            if let Ok(mut g) = io.save_pw.lock() {
                *g = Some(p);
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// 服务器声明允许的认证方式(先发一次 `none` 探测得到);探测不出来时为 None,表示都试一遍
type Allowed = Option<Vec<russh::MethodKind>>;

fn allows(a: &Allowed, k: russh::MethodKind) -> bool {
    a.as_ref().map_or(true, |v| v.contains(&k))
}

async fn probe_methods(session: &mut client::Handle<Client>, user: &str) -> Result<Option<Allowed>, String> {
    use russh::client::AuthResult;
    Ok(match session.authenticate_none(user.to_string()).await {
        Ok(AuthResult::Success) => None,
        Ok(AuthResult::Failure { remaining_methods, .. }) if !remaining_methods.is_empty() => Some(Some(remaining_methods.iter().copied().collect())),
        _ => Some(None),
    })
}

fn method_names(a: &Allowed) -> String {
    use russh::MethodKind as M;
    let v: Vec<&str> = a
        .iter()
        .flatten()
        .filter_map(|k| match k {
            M::PublicKey => Some("私钥"),
            M::Password => Some("密码"),
            M::KeyboardInteractive => Some("键盘交互(验证码等)"),
            _ => None,
        })
        .collect();
    if v.is_empty() { "无".into() } else { v.join("、") }
}

/// 提示像是在要登录密码(而不是验证码、新密码)
fn is_password_prompt(p: &str) -> bool {
    let l = p.to_lowercase();
    (l.contains("password") || l.contains("密码")) && !["new", "retype", "again", "confirm", "新", "再次", "确认", "current"].iter().any(|w| l.contains(w))
}

/// 密码登录:服务器允许 password 就先试它;被拒或只允许 keyboard-interactive(UniFi、PAM 服务器常见)就走问答:
/// 像密码的提示用 `pw` 回答,其他提示(验证码、一次性口令)在连接页向用户要。
async fn password_login(session: &mut client::Handle<Client>, conn: &Conn, io: &Io, allowed: &Allowed, pw: &str) -> Result<bool, String> {
    use russh::MethodKind as M;
    if allows(allowed, M::Password) && session.authenticate_password(conn.user.clone(), pw.to_string()).await.map_err(|e| e.to_string())?.success() {
        return Ok(true);
    }
    if !allows(allowed, M::KeyboardInteractive) {
        return Ok(false);
    }
    use client::KeyboardInteractiveAuthResponse as K;
    let target = format!("{}@{}", conn.user, conn.host);
    let mut r = session.authenticate_keyboard_interactive_start(conn.user.clone(), None).await.map_err(|e| e.to_string())?;
    // 服务器反复要求回答时最多应付几轮,避免死循环
    for _ in 0..6 {
        match r {
            K::Success => return Ok(true),
            K::Failure { .. } => return Ok(false),
            K::InfoRequest { name, instructions, prompts } => {
                let mut answers = Vec::with_capacity(prompts.len());
                for p in &prompts {
                    if is_password_prompt(&p.prompt) {
                        answers.push(pw.to_string());
                        continue;
                    }
                    let text = p.prompt.trim().trim_end_matches([':', ':']).trim().to_string();
                    let hint = [name.trim(), instructions.trim(), text.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
                    let title = format!("{target} 需要验证信息");
                    let Some((v, _)) = io.ask_secret(title, if hint.is_empty() { "服务器要求输入验证信息".into() } else { hint }, None, false).await else {
                        return Err(if io.interactive { "已取消".into() } else { "服务器要求输入验证码,请先在终端标签里连接一次".into() });
                    };
                    answers.push(v.as_str().to_string());
                }
                r = session.authenticate_keyboard_interactive_respond(answers).await.map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(false)
}

async fn authenticate(conn: &Conn, io: &Io, session: &mut client::Handle<Client>) -> Result<(), String> {
    if let Some(e) = &conn.auth_error {
        return Err(e.clone());
    }
    let label = format!("{}@{}:{}", conn.user, conn.host, conn.port);
    let auth = &conn.auth;
    let mut errors: Vec<String> = Vec::new();

    // 先问服务器允许哪些方式,不盲试(省往返,不浪费 MaxAuthTries,报错也能说准)
    let allowed: Allowed = match probe_methods(session, &conn.user).await? {
        None => return Ok(()),
        Some(a) => a,
    };
    if let Some(a) = &allowed {
        logs::push(logs::Level::Info, &label, format!("服务器允许的认证方式:{}", method_names(&Some(a.clone()))));
    }
    use russh::MethodKind as M;

    if let Some(k) = auth.key.as_ref().filter(|_| allows(&allowed, M::PublicKey)) {
        match try_key(conn, io, session, k).await {
            Ok(true) => return Ok(()),
            Ok(false) => errors.push(format!("私钥 {} 被服务器拒绝", k.label)),
            Err(e) => {
                logs::push(logs::Level::Warn, &label, e.clone());
                errors.push(e);
            }
        }
    }
    if auth.agent && allows(&allowed, M::PublicKey) {
        match try_agent(conn, session).await {
            Ok(true) => return Ok(()),
            Ok(false) => errors.push("SSH Agent 里的密钥都被服务器拒绝".into()),
            Err(e) => {
                logs::push(logs::Level::Warn, &label, e.clone());
                errors.push(e);
            }
        }
    }
    let pw_ok = allows(&allowed, M::Password) || allows(&allowed, M::KeyboardInteractive);
    if !allows(&allowed, M::PublicKey) && (auth.key.is_some() || auth.agent) {
        errors.push("服务器不允许私钥登录".into());
    }
    if !pw_ok {
        // 服务器只认私钥等其他方式:不用密码去试,直接说清楚
        errors.push(format!("服务器不允许密码登录(它允许的方式:{})", method_names(&allowed)));
        return Err(errors.join(";"));
    }
    // 本次连接里用户现场输入过的新密码优先(自动重连时不用再问一遍)
    let overridden = io.pw_override.lock().ok().and_then(|g| g.clone());
    let had_saved = auth.password.is_some() || overridden.is_some();
    let password = match overridden.or_else(|| auth.password.clone()) {
        Some(p) => Some(p),
        // 什么都没配置:在终端里问密码
        None if auth.key.is_none() && !auth.agent => Some(io.ask_secret(format!("{}@{} 的密码", conn.user, conn.host), "这个节点没有保存登录方式,请输入密码".into(), None, false).await.ok_or("已取消")?.0),
        None => None,
    };
    if let Some(pw) = password {
        let r = password_login(session, conn, io, &allowed, pw.as_str()).await?;
        if r {
            return Ok(());
        }
        errors.push("密码不对或服务器不允许密码登录".into());
        // 保存的密码被拒(多半服务器上改过):在终端里让用户输入新密码,成功后问要不要写回节点
        if had_saved && retype_password(conn, io, session, &allowed).await? {
            return Ok(());
        }
    }
    Err(if errors.is_empty() { "认证失败".into() } else { errors.join(";") })
}

async fn try_key(conn: &Conn, io: &Io, session: &mut client::Handle<Client>, k: &KeyAuth) -> Result<bool, String> {
    let pass = k.passphrase.as_ref().map(|p| p.as_str().to_string());
    let key = match keys::decode_secret_key(&k.pem, pass.as_deref()) {
        Ok(key) => key,
        Err(keys::Error::KeyIsEncrypted) => {
            let p = io.ask_secret(format!("私钥 {} 的口令", k.label), "这把私钥有口令保护".into(), None, false).await.ok_or("已取消")?.0;
            keys::decode_secret_key(&k.pem, Some(p.as_str())).map_err(|e| format!("私钥口令不对或私钥无法读取:{e}"))?
        }
        Err(e) => return Err(format!("读取私钥 {} 失败:{e}", k.label)),
    };
    let hash = session.best_supported_rsa_hash().await.map_err(|e| e.to_string())?.flatten();
    Ok(session.authenticate_publickey(conn.user.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await.map_err(|e| e.to_string())?.success())
}

type DynAgent = keys::agent::client::AgentClient<Box<dyn keys::agent::client::AgentStream + Send + Unpin>>;

/// 连上本机的 SSH Agent:Unix 看 `SSH_AUTH_SOCK`;Windows 先试 OpenSSH 的命名管道,再试 Pageant。
async fn connect_agent() -> Result<DynAgent, String> {
    use keys::agent::client::AgentClient;
    #[cfg(unix)]
    {
        let c = AgentClient::connect_env().await.map_err(|e| format!("连不上 SSH Agent:{e}"))?;
        Ok(AgentClient::connect(c.into_inner()))
    }
    #[cfg(windows)]
    {
        let pipe = std::env::var("SSH_AUTH_SOCK").ok().filter(|p| p.starts_with(r"\\.\pipe\")).unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into());
        match AgentClient::connect_named_pipe(&pipe).await {
            Ok(c) => Ok(AgentClient::connect(c.into_inner())),
            Err(e1) => match AgentClient::connect_pageant().await {
                Ok(c) => Ok(AgentClient::connect(c.into_inner())),
                Err(e2) => Err(format!("连不上 SSH Agent(OpenSSH 管道:{e1};Pageant:{e2})")),
            },
        }
    }
}

async fn try_agent(conn: &Conn, session: &mut client::Handle<Client>) -> Result<bool, String> {
    let mut agent = connect_agent().await?;
    let ids = agent.request_identities().await.map_err(|e| format!("读取 Agent 密钥失败:{e}"))?;
    if ids.is_empty() {
        return Err("SSH Agent 里没有密钥(可先 ssh-add)".into());
    }
    let hash = session.best_supported_rsa_hash().await.map_err(|e| e.to_string())?.flatten();
    for id in ids {
        let keys::agent::AgentIdentity::PublicKey { key, .. } = id else { continue };
        let r = session.authenticate_publickey_with(conn.user.clone(), key, hash, &mut agent).await.map_err(|e| e.to_string())?;
        if r.success() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 端到端(默认跳过):终端连上 → SFTP 复用它的连接 → 连接被外部切断后自动重连。
    /// 需要 `OTTER_TEST_SSH=user@host:port`(SSH Agent 认证)、临时 `HOME`、`OTTER_TEST_READY=<文件>`:
    /// 测试在复用成功后写这个文件,等外部杀掉 sshd 会话进程,再期待状态走 Reconnecting → Connected 且代数加一。
    #[test]
    fn terminal_shares_session_and_reconnects() {
        let Ok(target) = std::env::var("OTTER_TEST_SSH") else { return };
        let ready = std::env::var("OTTER_TEST_READY").expect("OTTER_TEST_READY");
        let conn = Conn::parse(&target);
        let (_i, _o, h) = connect(conn.clone(), 80, 24, Default::default());
        let wait = |secs: u64, what: &str, f: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while std::time::Instant::now() < end {
                if f() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("等待超时:{what};状态 {:?}", h.status());
        };
        wait(20, "首次连上", &|| {
            if h.host_prompt().is_some() {
                h.answer_host(true);
            }
            h.status() == Status::Connected
        });
        let e0 = h.generation();
        assert!(h.ever_connected() && e0 == 1);

        // SFTP 复用终端的连接
        let sess = h.session().expect("连上后应有共享连接");
        let sftp = crate::sftp::Sftp::connect(conn, Some((sess, e0)));
        wait(20, "SFTP 就绪", &|| matches!(sftp.status(), crate::sftp::Status::Ready));
        let home = sftp.home();
        sftp.list(&home);
        wait(20, "列目录", &|| sftp.dir(&home).is_some_and(|d| !d.loading));
        assert!(sftp.dir(&home).unwrap().error.is_none());
        assert_eq!(sftp.epoch(), Some(e0));

        // 通知外部:可以切断连接了
        std::fs::write(&ready, b"ready").unwrap();
        wait(60, "进入重连", &|| matches!(h.status(), Status::Reconnecting(_)));
        assert!(h.session().is_none(), "重连期间不应有可用连接");
        wait(90, "重连成功", &|| h.status() == Status::Connected);
        assert!(h.generation() > e0, "重连后代数应加一");
        assert!(h.session().is_some());
        assert!(h.ever_connected());
    }

    #[test]
    fn parse_user_host() {
        let c = Conn::parse("root@1.2.3.4");
        assert_eq!((c.user.as_str(), c.host.as_str(), c.port), ("root", "1.2.3.4", 22));
        let c = Conn::parse("deploy@h.example.com:2222");
        assert_eq!((c.user.as_str(), c.host.as_str(), c.port), ("deploy", "h.example.com", 2222));
        let c = Conn::parse("h.example.com");
        assert_eq!((c.user.as_str(), c.port), ("root", 22));
    }

    #[test]
    fn password_prompt_vs_code_prompt() {
        for p in ["Password: ", "root@h's password:", "[sudo] password for x:", "密码:"] {
            assert!(super::is_password_prompt(p), "{p}");
        }
        for p in ["Verification code: ", "Enter OTP:", "New password:", "Retype new password:", "Current password:", "验证码:"] {
            assert!(!super::is_password_prompt(p), "{p}");
        }
    }
}

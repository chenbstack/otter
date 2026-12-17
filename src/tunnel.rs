//! SSH 端口转发隧道引擎:基于 `russh` + `tokio`,支持精确单端口的本地转发(-L)和远程转发(-R)。
//! 直接复用 Otter 的主机认证、密钥、前置敲门与已知主机校验,内置实时连接数/流量统计与断线自动重连。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc as tokio_mpsc, watch};

use crate::i18n::{is_en, tr};
use crate::logs;
use crate::store::{TunnelKind, TunnelRow};
use crate::terminal::ssh::{Client, Conn, Io, open_authenticated_with_forward, runtime};

/// 远端目标地址前缀:形如 `docker:ssawh-postgres-1`,启动/重连及转发失败时自动通过 `docker inspect` 动态解析容器最新内网 IP
pub const DOCKER_HOST_PREFIX: &str = "docker:";

pub fn docker_target(remote_host: &str) -> Option<&str> {
    remote_host.strip_prefix(DOCKER_HOST_PREFIX).map(str::trim).filter(|s| !s.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum TunnelState {
    #[default]
    Stopped,
    Connecting,
    Running,
    /// 断线后自动重连中(第 N 次)
    Reconnecting(u32),
    Error(String),
}

impl TunnelState {
    pub fn is_active(&self) -> bool {
        matches!(self, TunnelState::Connecting | TunnelState::Running | TunnelState::Reconnecting(_))
    }

    pub fn is_running(&self) -> bool {
        matches!(self, TunnelState::Running)
    }
}

#[derive(Clone, Debug, Default)]
pub struct TunnelSnapshot {
    pub state: TunnelState,
    pub active_conns: u64,
    pub total_conns: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// 最近一次转发建连失败的报错(如远端目标端口拒绝连接),成功建立新转发后清空
    pub last_err: Option<String>,
    /// 当 `remote_host` 为 `docker:<容器名>` 时,运行时实际解析到的容器内网 IP
    pub resolved_remote: Option<String>,
}

struct TunnelSlot {
    state: Mutex<TunnelState>,
    last_err: Mutex<Option<String>>,
    resolved_remote: Mutex<Option<String>>,
    active_conns: AtomicU64,
    total_conns: AtomicU64,
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
    stop_tx: watch::Sender<bool>,
}

impl TunnelSlot {
    fn new() -> (Arc<Self>, watch::Receiver<bool>) {
        let (stop_tx, stop_rx) = watch::channel(false);
        (
            Arc::new(Self {
                state: Mutex::new(TunnelState::Connecting),
                last_err: Mutex::new(None),
                resolved_remote: Mutex::new(None),
                active_conns: AtomicU64::new(0),
                total_conns: AtomicU64::new(0),
                bytes_up: AtomicU64::new(0),
                bytes_down: AtomicU64::new(0),
                stop_tx,
            }),
            stop_rx,
        )
    }

    fn set_state(&self, st: TunnelState) {
        if let Ok(mut g) = self.state.lock() {
            *g = st;
        }
    }

    fn set_last_err(&self, err: Option<String>) {
        if let Ok(mut g) = self.last_err.lock() {
            *g = err;
        }
    }

    fn set_resolved_remote(&self, ip: Option<String>) {
        if let Ok(mut g) = self.resolved_remote.lock() {
            *g = ip;
        }
    }

    fn resolved_remote(&self) -> Option<String> {
        self.resolved_remote.lock().ok().and_then(|g| g.clone())
    }

    fn snapshot(&self) -> TunnelSnapshot {
        TunnelSnapshot {
            state: self.state.lock().map(|g| g.clone()).unwrap_or_default(),
            active_conns: self.active_conns.load(Ordering::Relaxed),
            total_conns: self.total_conns.load(Ordering::Relaxed),
            bytes_up: self.bytes_up.load(Ordering::Relaxed),
            bytes_down: self.bytes_down.load(Ordering::Relaxed),
            last_err: self.last_err.lock().ok().and_then(|g| g.clone()),
            resolved_remote: self.resolved_remote(),
        }
    }
}

#[derive(Default)]
pub struct TunnelManager {
    slots: HashMap<i64, Arc<TunnelSlot>>,
}

impl TunnelManager {
    pub fn start(&mut self, row: TunnelRow, conn: Conn) {
        self.stop(row.id);
        let (slot, stop_rx) = TunnelSlot::new();
        self.slots.insert(row.id, slot.clone());
        runtime().spawn(async move {
            run_tunnel_loop(row, conn, slot, stop_rx).await;
        });
    }

    pub fn stop(&mut self, id: i64) {
        if let Some(slot) = self.slots.remove(&id) {
            let _ = slot.stop_tx.send(true);
            slot.set_state(TunnelState::Stopped);
        }
    }

    pub fn stop_all(&mut self) {
        for (_, slot) in self.slots.drain() {
            let _ = slot.stop_tx.send(true);
            slot.set_state(TunnelState::Stopped);
        }
    }

    pub fn snapshot(&self, id: i64) -> TunnelSnapshot {
        self.slots.get(&id).map(|s| s.snapshot()).unwrap_or_default()
    }

    pub fn running_count(&self) -> usize {
        self.slots.values().filter(|s| s.snapshot().state.is_running()).count()
    }

    pub fn any_active(&self) -> bool {
        self.slots.values().any(|s| s.snapshot().state.is_active())
    }
}

impl Drop for TunnelManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

async fn run_tunnel_loop(row: TunnelRow, conn: Conn, slot: Arc<TunnelSlot>, mut stop_rx: watch::Receiver<bool>) {
    let label = format!("tunnel:{}({}@{}:{})", row.name, conn.user, conn.host, conn.port);
    if let Some(err) = &conn.auth_error {
        slot.set_state(TunnelState::Error(err.clone()));
        logs::push(logs::Level::Error, &label, err.clone());
        return;
    }
    if conn.auth.key.is_none() && !conn.auth.agent && conn.auth.password.is_none() {
        let msg = tr("该主机未配置自动认证方式(私钥/密码/Agent),无法在后台开启隧道", "No automatic auth (key/password/Agent) configured for this host; cannot start tunnel in background").to_string();
        slot.set_state(TunnelState::Error(msg.clone()));
        logs::push(logs::Level::Error, &label, msg);
        return;
    }

    let mut attempt: u32 = 0;
    loop {
        if *stop_rx.borrow() {
            slot.set_state(TunnelState::Stopped);
            return;
        }
        if attempt == 0 {
            slot.set_state(TunnelState::Connecting);
        } else {
            slot.set_state(TunnelState::Reconnecting(attempt));
        }

        let res = match row.kind {
            TunnelKind::Local => run_local_once(&row, &conn, &slot, &mut stop_rx, &label).await,
            TunnelKind::Remote => run_remote_once(&row, &conn, &slot, &mut stop_rx, &label).await,
        };

        if *stop_rx.borrow() {
            slot.set_state(TunnelState::Stopped);
            logs::push(logs::Level::Info, &label, tr("隧道已停止", "Tunnel stopped"));
            return;
        }

        match res {
            Ok(()) => {
                // 正常结束但非用户主动停止(如远端断开)
                if !row.auto_reconnect {
                    slot.set_state(TunnelState::Error(tr("SSH 连接已断开", "SSH connection closed").into()));
                    return;
                }
            }
            Err((fatal, msg)) => {
                logs::push(logs::Level::Error, &label, msg.clone());
                if fatal || !row.auto_reconnect {
                    slot.set_state(TunnelState::Error(msg));
                    return;
                }
            }
        }

        attempt = attempt.saturating_add(1);
        let backoff = Duration::from_secs(match attempt {
            1 => 2,
            2 => 4,
            3 => 8,
            4 => 15,
            _ => 30,
        });
        slot.set_state(TunnelState::Reconnecting(attempt));
        tokio::select! {
            _ = stop_rx.changed() => {
                slot.set_state(TunnelState::Stopped);
                return;
            }
            _ = tokio::time::sleep(backoff) => {}
        }
    }
}

/// 本地转发(-L):监听本机 `local_host:local_port`,每个入站连接通过 SSH direct-tcpip 转发到 `remote_host:remote_port`。
/// 返回 `Err((fatal, msg))`,其中 `fatal = true` 表示端口被占或认证失败等无需重试的错误。
async fn run_local_once(
    row: &TunnelRow,
    conn: &Conn,
    slot: &Arc<TunnelSlot>,
    stop_rx: &mut watch::Receiver<bool>,
    label: &str,
) -> Result<(), (bool, String)> {
    let bind_addr = format!("{}:{}", row.local_host, row.local_port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| (true, if is_en() { format!("Failed to listen on local {bind_addr}: {e}") } else { format!("本地端口 {bind_addr} 监听失败:{e}") }))?;

    let io = Io::probe(Arc::new(Mutex::new(Vec::new())));
    let session = Arc::new(
        open_authenticated_with_forward(conn, &io, None)
            .await
            .map_err(|e| (is_fatal_ssh_err(&e), e))?,
    );

    let docker_cname = docker_target(&row.remote_host).map(str::to_string);
    if let Some(cname) = &docker_cname {
        let ip = resolve_container_ip(&session, cname).await.map_err(|e| (false, e))?;
        slot.set_resolved_remote(Some(ip.clone()));
        logs::push(logs::Level::Info, label, if is_en() { format!("Local forward ready {bind_addr} -> container {cname} ({ip}):{}", row.remote_port) } else { format!("本地转发已就绪 {bind_addr} -> 容器 {cname} ({ip}):{}", row.remote_port) });
    } else {
        slot.set_resolved_remote(None);
        logs::push(logs::Level::Info, label, if is_en() { format!("Local forward ready {bind_addr} -> {}:{}", row.remote_host, row.remote_port) } else { format!("本地转发已就绪 {bind_addr} -> {}:{}", row.remote_host, row.remote_port) });
    }

    slot.set_state(TunnelState::Running);

    let mut check_tick = tokio::time::interval(Duration::from_secs(2));
    check_tick.tick().await;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                let _ = session.disconnect(russh::Disconnect::ByApplication, "tunnel stopped", "").await;
                return Ok(());
            }
            _ = check_tick.tick() => {
                if session.is_closed() {
                    return Err((false, tr("SSH 会话已断开", "SSH session disconnected").into()));
                }
            }
            accept_res = listener.accept() => {
                let (tcp, peer) = match accept_res {
                    Ok(v) => v,
                    Err(e) => return Err((false, if is_en() { format!("Failed to accept local connection: {e}") } else { format!("接受本地连接失败:{e}") })),
                };
                let _ = tcp.set_nodelay(true);
                let session = session.clone();
                let slot = slot.clone();
                let rhost = row.remote_host.clone();
                let docker_cname = docker_cname.clone();
                let rport = row.remote_port as u32;
                let peer_ip = peer.ip().to_string();
                let peer_port = peer.port() as u32;
                let lbl = label.to_string();
                tokio::spawn(async move {
                    let target_ip = if docker_cname.is_some() {
                        slot.resolved_remote().unwrap_or_else(|| rhost.clone())
                    } else {
                        rhost.clone()
                    };
                    let ch = match session.channel_open_direct_tcpip(&target_ip, rport, &peer_ip, peer_port).await {
                        Ok(c) => {
                            slot.set_last_err(None);
                            c
                        }
                        Err(first_err) => {
                            // 若目标是动态容器,建连失败时自动重新解析容器最新内网 IP 并重试一次(应对容器重建换 IP)
                            if let Some(cname) = &docker_cname {
                                match resolve_container_ip(&session, cname).await {
                                    Ok(new_ip) if new_ip != target_ip => {
                                        slot.set_resolved_remote(Some(new_ip.clone()));
                                        logs::push(logs::Level::Info, &lbl, if is_en() { format!("Container {cname} internal IP changed to {new_ip}; switching target automatically") } else { format!("容器 {cname} 内网 IP 已更新为 {new_ip}，自动切换转发目标") });
                                        match session.channel_open_direct_tcpip(&new_ip, rport, &peer_ip, peer_port).await {
                                            Ok(c) => {
                                                slot.set_last_err(None);
                                                c
                                            }
                                            Err(e) => {
                                                let msg = if is_en() { format!("Cannot connect to container {cname} ({new_ip}:{rport}): {e}") } else { format!("容器 {cname} ({new_ip}:{rport}) 无法连接:{e}") };
                                                logs::push(logs::Level::Error, &lbl, msg.clone());
                                                slot.set_last_err(Some(msg));
                                                return;
                                            }
                                        }
                                    }
                                    Ok(_) => {
                                        let msg = if is_en() { format!("Cannot connect to container {cname} ({target_ip}:{rport}): {first_err}") } else { format!("容器 {cname} ({target_ip}:{rport}) 无法连接:{first_err}") };
                                        logs::push(logs::Level::Error, &lbl, msg.clone());
                                        slot.set_last_err(Some(msg));
                                        return;
                                    }
                                    Err(re) => {
                                        logs::push(logs::Level::Error, &lbl, re.clone());
                                        slot.set_last_err(Some(re));
                                        return;
                                    }
                                }
                            } else {
                                let msg = if is_en() { format!("Cannot connect to remote target {target_ip}:{rport}: {first_err}") } else { format!("远端目标 {target_ip}:{rport} 无法连接:{first_err}") };
                                logs::push(logs::Level::Error, &lbl, msg.clone());
                                slot.set_last_err(Some(msg));
                                return;
                            }
                        }
                    };
                    slot.total_conns.fetch_add(1, Ordering::Relaxed);
                    slot.active_conns.fetch_add(1, Ordering::Relaxed);
                    let _ = relay_counted(tcp, ch.into_stream(), &slot.bytes_up, &slot.bytes_down).await;
                    slot.active_conns.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }
}

/// 通过当前 SSH 会话动态获取远端 Docker 容器的最新内网 IPv4 地址
async fn resolve_container_ip(session: &russh::client::Handle<Client>, cname: &str) -> Result<String, String> {
    let q = format!("'{}'", cname.replace('\'', "'\\''"));
    let cmd = format!(
        "export LC_ALL=C; docker inspect -f '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}} {{{{end}}}}' {q} 2>/dev/null || sudo -n docker inspect -f '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}} {{{{end}}}}' {q} 2>&1"
    );
    let fut = async {
        let mut ch = session.channel_open_session().await.map_err(|e| if is_en() { format!("Failed to open resolve channel: {e}") } else { format!("打开解析通道失败:{e}") })?;
        ch.exec(true, cmd).await.map_err(|e| if is_en() { format!("Failed to inspect container {cname}: {e}") } else { format!("解析容器 {cname} 失败:{e}") })?;
        let mut out = Vec::new();
        while let Some(msg) = ch.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } | russh::ChannelMsg::ExtendedData { data, .. } => out.extend_from_slice(&data),
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&out);
        for tok in text.split_whitespace() {
            if tok.parse::<std::net::Ipv4Addr>().is_ok() {
                return Ok(tok.to_string());
            }
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Err(if is_en() { format!("Container {cname} is not running or has no internal IP") } else { format!("容器 {cname} 未运行或没有分配内网 IP") })
        } else {
            Err(if is_en() { format!("Cannot resolve internal IP for container {cname}: {trimmed}") } else { format!("无法解析容器 {cname} 内网 IP:{trimmed}") })
        }
    };
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .map_err(|_| if is_en() { format!("Timed out resolving internal IP for container {cname}") } else { format!("解析容器 {cname} 内网 IP 超时") })?
}

/// 远程转发(-R):在远程服务器监听 `remote_host:remote_port`,入站通道转发到本机 `local_host:local_port`。
async fn run_remote_once(
    row: &TunnelRow,
    conn: &Conn,
    slot: &Arc<TunnelSlot>,
    stop_rx: &mut watch::Receiver<bool>,
    label: &str,
) -> Result<(), (bool, String)> {
    let (fwd_tx, mut fwd_rx) = tokio_mpsc::unbounded_channel();
    let io = Io::probe(Arc::new(Mutex::new(Vec::new())));
    let session = open_authenticated_with_forward(conn, &io, Some(fwd_tx))
        .await
        .map_err(|e| (is_fatal_ssh_err(&e), e))?;

    session
        .tcpip_forward(&row.remote_host, row.remote_port as u32)
        .await
        .map_err(|e| (true, if is_en() { format!("Failed to listen on remote {}:{}: {e} (check if port is in use or sshd AllowTcpForwarding)", row.remote_host, row.remote_port) } else { format!("远程端口 {}:{} 监听失败:{e}(请检查端口是否被占用或 sshd AllowTcpForwarding 设置)", row.remote_host, row.remote_port) }))?;

    slot.set_state(TunnelState::Running);
    logs::push(logs::Level::Info, label, if is_en() { format!("Remote forward ready {}:{} -> {}:{}", row.remote_host, row.remote_port, row.local_host, row.local_port) } else { format!("远程转发已就绪 {}:{} -> {}:{}", row.remote_host, row.remote_port, row.local_host, row.local_port) });

    let mut check_tick = tokio::time::interval(Duration::from_secs(2));
    check_tick.tick().await;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                let _ = session.cancel_tcpip_forward(&row.remote_host, row.remote_port as u32).await;
                let _ = session.disconnect(russh::Disconnect::ByApplication, "tunnel stopped", "").await;
                return Ok(());
            }
            _ = check_tick.tick() => {
                if session.is_closed() {
                    return Err((false, tr("SSH 会话已断开", "SSH session disconnected").into()));
                }
            }
            maybe_ch = fwd_rx.recv() => {
                let Some(ch) = maybe_ch else {
                    return Err((false, tr("SSH 转发通道已关闭", "SSH forwarding channel closed").into()));
                };
                let slot = slot.clone();
                let lhost = row.local_host.clone();
                let lport = row.local_port;
                let lbl = label.to_string();
                tokio::spawn(async move {
                    let tcp = match TcpStream::connect((lhost.as_str(), lport)).await {
                        Ok(s) => {
                            slot.set_last_err(None);
                            s
                        }
                        Err(e) => {
                            let msg = if is_en() { format!("Cannot connect to local target {lhost}:{lport}: {e}") } else { format!("本机目标 {lhost}:{lport} 无法连接:{e}") };
                            logs::push(logs::Level::Error, &lbl, msg.clone());
                            slot.set_last_err(Some(msg));
                            return;
                        }
                    };
                    let _ = tcp.set_nodelay(true);
                    slot.total_conns.fetch_add(1, Ordering::Relaxed);
                    slot.active_conns.fetch_add(1, Ordering::Relaxed);
                    let _ = relay_counted(tcp, ch.into_stream(), &slot.bytes_up, &slot.bytes_down).await;
                    slot.active_conns.fetch_sub(1, Ordering::Relaxed);
                });
            }
        }
    }
}

fn is_fatal_ssh_err(msg: &str) -> bool {
    msg.contains("认证失败")
        || msg.contains("主机密钥")
        || msg.contains("私钥")
        || msg.contains("未被接受")
        || msg.contains("Authentication failed")
        || msg.contains("host key")
        || msg.contains("Host key")
        || msg.contains("private key")
        || msg.contains("rejected")
}

/// 双向透传并实时统计 `up`(local -> remote)与 `down`(remote -> local)字节数
async fn relay_counted<A, B>(local: A, remote: B, up: &AtomicU64, down: &AtomicU64) -> std::io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut lr, mut lw) = tokio::io::split(local);
    let (mut rr, mut rw) = tokio::io::split(remote);

    let c1 = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = lr.read(&mut buf).await?;
            if n == 0 {
                let _ = rw.shutdown().await;
                break;
            }
            rw.write_all(&buf[..n]).await?;
            up.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let c2 = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = rr.read(&mut buf).await?;
            if n == 0 {
                let _ = lw.shutdown().await;
                break;
            }
            lw.write_all(&buf[..n]).await?;
            down.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok::<(), std::io::Error>(())
    };

    let _ = tokio::join!(c1, c2);
    Ok(())
}

/// 格式化流量字节数(如 1.2 MB)
pub fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = b as f64;
    if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else if f >= KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{b} B")
    }
}

//! SSH 前置敲门（多端口 UDP 顺序敲门）引擎与安全高位空闲端口挑选器。

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc::Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 常见高位服务端口（避开，防止与常用服务冲突或被常规扫描器误触）
const COMMON_HIGH_PORTS: &[u16] = &[
    20000, 22222, 23750, 23760, 25565, 27017, 27018, 27019, 28017, 33060, 33890, 40000, 43170,
    44444, 48000, 50000, 50051, 51413, 51820, 54320, 55555, 56720, 59000, 60000,
];

/// 判断某端口是否属于常见/保留高位端口
pub fn is_common_or_reserved_port(p: u16) -> bool {
    if !(20000..=60000).contains(&p) {
        return true;
    }
    // 避开 Kubernetes 默认 NodePort 段 (30000-32767) 与常见整千端口
    if (30000..=32767).contains(&p) || p % 1000 == 0 {
        return true;
    }
    COMMON_HIGH_PORTS.contains(&p)
}

/// 扫描 Linux `/proc/net/{tcp,tcp6,udp,udp6}` 读取所有使用中的本地端口
pub fn scan_in_use_ports() -> HashSet<u16> {
    let mut used = HashSet::new();
    for path in [
        "/proc/net/tcp",
        "/proc/net/tcp6",
        "/proc/net/udp",
        "/proc/net/udp6",
    ] {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in raw.lines().skip(1) {
            // 第 2 列为 local_address:port（16 进制）
            let Some(local) = line.split_whitespace().nth(1) else {
                continue;
            };
            if let Some((_, port_hex)) = local.rsplit_once(':')
                && let Ok(port) = u16::from_str_radix(port_hex, 16)
                && port > 0
            {
                used.insert(port);
            }
        }
    }
    used
}

/// 在 20000..=60000 内随机挑选 `count` 个安全、分散、未被占用的高位 UDP 端口
pub fn pick_safe_high_ports(count: usize, exclude: &[u16]) -> Vec<u16> {
    let count = count.clamp(2, 5);
    let mut used = scan_in_use_ports();
    for &p in exclude {
        used.insert(p);
    }

    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let rs = std::collections::hash_map::RandomState::new();
    let mut h = rs.build_hasher();
    h.write_u64(seed);
    h.write_u32(std::process::id());
    seed ^= h.finish();

    let mut next_u64 = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let mut picked: Vec<u16> = Vec::with_capacity(count);
    for _ in 0..4000 {
        if picked.len() >= count {
            break;
        }
        let cand = 20001 + (next_u64() % 39990) as u16;
        if is_common_or_reserved_port(cand) || used.contains(&cand) {
            continue;
        }
        // 确保端口之间有一定间距（>= 100），避免连续号段
        if picked.iter().any(|&p| p.abs_diff(cand) < 100) {
            continue;
        }
        // 实测尝试绑定 UDP 端口确保真正可用
        if UdpSocket::bind(("0.0.0.0", cand)).is_err() {
            used.insert(cand);
            continue;
        }
        picked.push(cand);
        used.insert(cand);
    }
    picked
}

/// 顺序敲门状态机（纯内存，无 IO，便于单元测试）
pub struct KnockMatcher {
    ports: Vec<u16>,
    window: Duration,
    /// ip -> (当前已匹配步数, 第一步时间)
    progress: HashMap<IpAddr, (usize, Instant)>,
}

impl KnockMatcher {
    pub fn new(ports: Vec<u16>, window_secs: u64) -> Self {
        Self {
            ports,
            window: Duration::from_secs(window_secs.clamp(3, 60)),
            progress: HashMap::new(),
        }
    }

    /// 收到来自 `ip` 对 `port` 的 UDP 敲门包，返回是否完成全部序列
    pub fn on_packet(&mut self, ip: IpAddr, port: u16, now: Instant) -> bool {
        if self.ports.is_empty() {
            return false;
        }
        // 定期清理超时条目防止内存膨胀
        if self.progress.len() > 512 {
            let win = self.window;
            self.progress.retain(|_, (_, t)| now.saturating_duration_since(*t) <= win);
        }

        let next_stage = match self.progress.get(&ip).copied() {
            Some((stage, started)) if now.saturating_duration_since(started) <= self.window => {
                if self.ports.get(stage) == Some(&port) {
                    stage + 1
                } else if self.ports[0] == port {
                    1
                } else {
                    0
                }
            }
            _ => {
                if self.ports[0] == port {
                    1
                } else {
                    0
                }
            }
        };

        if next_stage == 0 {
            self.progress.remove(&ip);
            return false;
        }
        if next_stage >= self.ports.len() {
            self.progress.remove(&ip);
            return true;
        }
        let started = if next_stage == 1 {
            now
        } else {
            self.progress.get(&ip).map(|(_, t)| *t).unwrap_or(now)
        };
        self.progress.insert(ip, (next_stage, started));
        false
    }
}

/// 敲门监听句柄：支持配置热重载时无缝停旧启新
pub struct KnockHandle {
    stop: Arc<AtomicBool>,
}

impl KnockHandle {
    pub fn spawn(ports: Vec<u16>, window_secs: u64, on_open: Sender<IpAddr>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        if ports.len() < 2 {
            return Self { stop };
        }
        let (pkt_tx, pkt_rx) = std::sync::mpsc::channel::<(IpAddr, u16)>();

        for &port in &ports {
            let stop_c = stop.clone();
            let tx_c = pkt_tx.clone();
            thread::spawn(move || {
                // 优先双栈绑定（若失败降级 IPv4）
                let sock = UdpSocket::bind(("::", port))
                    .or_else(|_| UdpSocket::bind(("0.0.0.0", port)));
                let Ok(sock) = sock else {
                    eprintln!("[otter-guard] knock 无法绑定 UDP 端口 {port}");
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 64];
                while !stop_c.load(Ordering::Relaxed) {
                    if let Ok((_n, addr)) = sock.recv_from(&mut buf) {
                        let ip = normalize_ip(addr.ip());
                        if tx_c.send((ip, port)).is_err() {
                            break;
                        }
                    }
                }
            });
        }

        let stop_m = stop.clone();
        thread::spawn(move || {
            let mut matcher = KnockMatcher::new(ports, window_secs);
            while !stop_m.load(Ordering::Relaxed) {
                match pkt_rx.recv_timeout(Duration::from_millis(500)) {
                    Ok((ip, port)) => {
                        if matcher.on_packet(ip, port, Instant::now()) {
                            let _ = on_open.send(ip);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        Self { stop }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for KnockHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
                IpAddr::V4(std::net::Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    (s[6] & 0xff) as u8,
                    (s[7] >> 8) as u8,
                    (s[7] & 0xff) as u8,
                ))
            } else {
                IpAddr::V6(v6)
            }
        }
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knock_sequence_matcher() {
        let mut m = KnockMatcher::new(vec![24101, 38202, 51303], 10);
        let ip: IpAddr = "203.0.113.5".parse().unwrap();
        let t0 = Instant::now();

        assert!(!m.on_packet(ip, 24101, t0));
        assert!(!m.on_packet(ip, 38202, t0 + Duration::from_secs(1)));
        assert!(m.on_packet(ip, 51303, t0 + Duration::from_secs(2)));

        // 乱序重置
        assert!(!m.on_packet(ip, 24101, t0 + Duration::from_secs(3)));
        assert!(!m.on_packet(ip, 51303, t0 + Duration::from_secs(4)));
        assert!(!m.on_packet(ip, 38202, t0 + Duration::from_secs(5)));

        // 超时重置
        assert!(!m.on_packet(ip, 24101, t0 + Duration::from_secs(10)));
        assert!(!m.on_packet(ip, 38202, t0 + Duration::from_secs(25)));
    }

    #[test]
    fn pick_ports_are_high_and_non_common() {
        let ports = pick_safe_high_ports(3, &[24101]);
        assert_eq!(ports.len(), 3);
        for &p in &ports {
            assert!((20000..=60000).contains(&p));
            assert!(!is_common_or_reserved_port(p));
            assert_ne!(p, 24101);
        }
    }
}

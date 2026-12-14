//! 滑动窗口计数、累犯递增封禁、持久化状态（state.json）与事件历史（events.jsonl）。

use crate::config::{EVENTS_FILE, GuardConfig, MAX_BAN_SECS, STATE_FILE};
use crate::firewall::FirewallBackend;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EVENTS_KEEP: usize = 500;
const OFFENSE_WINDOW_SECS: u64 = 24 * 3600;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveBan {
    pub ip: String,
    pub rule: String,
    pub reason: String,
    #[serde(default)]
    pub sample: String,
    pub banned_at: u64,
    /// 到期 Unix 秒；0 表示永久封禁
    pub expires_at: u64,
    pub duration_secs: u64,
    #[serde(default = "default_one")]
    pub offenses: u32,
}

fn default_one() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BanEvent {
    pub ts: u64,
    /// "ban" | "manual_ban" | "unban"
    pub action: String,
    pub ip: String,
    pub rule: String,
    pub reason: String,
    #[serde(default)]
    pub sample: String,
    pub duration_secs: u64,
    #[serde(default)]
    pub offenses: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OffenseRecord {
    pub count: u32,
    pub last_ts: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GuardState {
    #[serde(default)]
    pub active_bans: Vec<ActiveBan>,
    #[serde(default)]
    pub total_bans: u64,
    #[serde(default)]
    pub offense_history: HashMap<String, OffenseRecord>,
    /// 守护进程运行时采集诊断统计（定期落盘供 status 展示）
    #[serde(default)]
    pub ssh_lines: u64,
    #[serde(default)]
    pub ssh_hits: u64,
    #[serde(default)]
    pub web_lines: u64,
    #[serde(default)]
    pub web_hits: u64,
    #[serde(default)]
    pub failing_now: usize,
}

impl GuardState {
    pub fn load(dir: &Path) -> Self {
        let p = dir.join(STATE_FILE);
        let Ok(raw) = std::fs::read_to_string(&p) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
        let tmp = dir.join(format!("{STATE_FILE}.tmp"));
        let dst = dir.join(STATE_FILE);
        let data = serde_json::to_vec_pretty(self).map_err(|e| format!("序列化状态失败: {e}"))?;
        std::fs::write(&tmp, data).map_err(|e| format!("写入状态失败: {e}"))?;
        std::fs::rename(&tmp, &dst).map_err(|e| format!("替换状态文件失败: {e}"))?;
        Ok(())
    }
}

pub fn append_event(dir: &Path, ev: &BanEvent) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(EVENTS_FILE);
    let Ok(line) = serde_json::to_string(ev) else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{line}");
    }
    // 定期截断避免文件无限增长
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let lines: Vec<&str> = raw.lines().collect();
        if lines.len() > MAX_EVENTS_KEEP + 100 {
            let keep = &lines[lines.len() - MAX_EVENTS_KEEP..];
            let _ = std::fs::write(&path, format!("{}\n", keep.join("\n")));
        }
    }
}

pub fn read_recent_events(dir: &Path, limit: usize) -> Vec<BanEvent> {
    let path = dir.join(EVENTS_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut list: Vec<BanEvent> = raw
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<BanEvent>(l).ok())
        .take(limit)
        .collect();
    list.reverse();
    list
}

/// 内存态检测引擎
pub struct Engine {
    pub dir: PathBuf,
    pub config: GuardConfig,
    pub state: GuardState,
    pub firewall: FirewallBackend,
    /// (rule, ip) -> 窗口内命中的时间戳队列
    windows: HashMap<(String, IpAddr), VecDeque<u64>>,
}

impl Engine {
    pub fn new(dir: PathBuf, config: GuardConfig, firewall: FirewallBackend) -> Self {
        let state = GuardState::load(&dir);
        Self {
            dir,
            config,
            state,
            firewall,
            windows: HashMap::new(),
        }
    }

    /// 守护进程启动时，将持久化中尚未过期的封禁重新同步到内核防火墙
    pub fn restore_active_bans(&mut self, now: u64) {
        self.sweep_expired(now);
        for b in &self.state.active_bans {
            if let Ok(ip) = b.ip.parse::<IpAddr>() {
                if self.config.is_whitelisted(ip) {
                    continue;
                }
                let rem = if b.expires_at == 0 {
                    0
                } else {
                    b.expires_at.saturating_sub(now).max(1)
                };
                let _ = self.firewall.ban(ip, rem);
            }
        }
    }

    /// 记录一次规则命中，若达到阈值则触发封禁并返回新生成的 `ActiveBan`
    pub fn record_hit(
        &mut self,
        rule: &str,
        ip: IpAddr,
        reason: &str,
        sample: &str,
        now: u64,
    ) -> Option<ActiveBan> {
        if self.config.is_whitelisted(ip) {
            return None;
        }
        let rule_cfg = match rule {
            "ssh" => &self.config.ssh,
            "web-probe" => &self.config.web_probe,
            "web-scan" => &self.config.web_scan,
            "web-cc" => &self.config.web_cc,
            _ => return None,
        };
        if !rule_cfg.enabled || rule_cfg.maxretry == 0 {
            return None;
        }
        let ip_s = ip.to_string();
        // 已在活跃封禁期内则跳过
        if self
            .state
            .active_bans
            .iter()
            .any(|b| b.ip == ip_s && (b.expires_at == 0 || b.expires_at > now))
        {
            return None;
        }

        let key = (rule.to_string(), ip);
        let q = self.windows.entry(key.clone()).or_default();
        let cutoff = now.saturating_sub(rule_cfg.findtime);
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        q.push_back(now);

        if (q.len() as u32) < rule_cfg.maxretry {
            return None;
        }
        // 触发封禁，清空该 IP 窗口队列
        q.clear();

        let (duration, offenses) = self.calc_ban_duration(&ip_s, rule_cfg.bantime, now);
        self.apply_ban(ip, rule, reason, sample, duration, offenses, false, now)
    }

    /// 计算封禁时长（含 24h 内累犯翻倍）
    fn calc_ban_duration(&mut self, ip_s: &str, base_secs: u64, now: u64) -> (u64, u32) {
        let rec = self.state.offense_history.entry(ip_s.to_string()).or_default();
        if rec.last_ts > 0 && now.saturating_sub(rec.last_ts) <= OFFENSE_WINDOW_SECS {
            rec.count = rec.count.saturating_add(1);
        } else {
            rec.count = 1;
        }
        rec.last_ts = now;
        let offenses = rec.count;

        if base_secs == 0 {
            return (0, offenses);
        }
        let dur = if self.config.escalate && offenses > 1 {
            let mult = 1u64.checked_shl((offenses - 1).min(10)).unwrap_or(1024);
            base_secs.saturating_mul(mult).min(MAX_BAN_SECS)
        } else {
            base_secs
        };
        (dur, offenses)
    }

    /// 执行封禁并持久化
    #[allow(clippy::too_many_arguments)]
    pub fn apply_ban(
        &mut self,
        ip: IpAddr,
        rule: &str,
        reason: &str,
        sample: &str,
        duration_secs: u64,
        offenses: u32,
        manual: bool,
        now: u64,
    ) -> Option<ActiveBan> {
        if self.config.is_whitelisted(ip) {
            return None;
        }
        if let Err(e) = self.firewall.ban(ip, duration_secs) {
            eprintln!("[otter-guard] firewall ban {ip} failed: {e}");
        }
        let ip_s = ip.to_string();
        let expires_at = if duration_secs == 0 {
            0
        } else {
            now.saturating_add(duration_secs)
        };
        let short_sample = truncate_chars(sample.trim(), 200);
        let ban = ActiveBan {
            ip: ip_s.clone(),
            rule: rule.to_string(),
            reason: reason.to_string(),
            sample: short_sample.clone(),
            banned_at: now,
            expires_at,
            duration_secs,
            offenses: offenses.max(1),
        };
        self.state.active_bans.retain(|b| b.ip != ip_s);
        self.state.active_bans.push(ban.clone());
        self.state.total_bans = self.state.total_bans.saturating_add(1);
        let _ = self.state.save(&self.dir);

        append_event(
            &self.dir,
            &BanEvent {
                ts: now,
                action: if manual { "manual_ban" } else { "ban" }.to_string(),
                ip: ip_s,
                rule: rule.to_string(),
                reason: reason.to_string(),
                sample: short_sample,
                duration_secs,
                offenses: offenses.max(1),
            },
        );
        Some(ban)
    }

    /// 手动解封
    pub fn unban(&mut self, ip: IpAddr, now: u64) -> Result<bool, String> {
        self.firewall.unban(ip)?;
        let ip_s = ip.to_string();
        let before = self.state.active_bans.len();
        self.state.active_bans.retain(|b| b.ip != ip_s);
        let removed = self.state.active_bans.len() != before;
        self.state.save(&self.dir)?;
        if removed {
            append_event(
                &self.dir,
                &BanEvent {
                    ts: now,
                    action: "unban".to_string(),
                    ip: ip_s,
                    rule: "manual".to_string(),
                    reason: "手动解封".to_string(),
                    sample: String::new(),
                    duration_secs: 0,
                    offenses: 0,
                },
            );
        }
        Ok(removed)
    }

    /// 一键解封全部当前被封 IP
    pub fn unban_all(&mut self, now: u64) -> Result<usize, String> {
        self.firewall.flush_bans()?;
        let count = self.state.active_bans.len();
        self.state.active_bans.clear();
        self.state.save(&self.dir)?;
        if count > 0 {
            append_event(
                &self.dir,
                &BanEvent {
                    ts: now,
                    action: "unban_all".to_string(),
                    ip: format!("{count} 个 IP"),
                    rule: "manual".to_string(),
                    reason: format!("一键解封全部（共 {count} 个 IP）"),
                    sample: String::new(),
                    duration_secs: 0,
                    offenses: 0,
                },
            );
        }
        Ok(count)
    }

    /// 清理已过期封禁与陈旧窗口
    pub fn sweep_expired(&mut self, now: u64) {
        let mut expired = Vec::new();
        self.state.active_bans.retain(|b| {
            let keep = b.expires_at == 0 || b.expires_at > now;
            if !keep {
                expired.push(b.ip.clone());
            }
            keep
        });
        if !expired.is_empty() {
            for ip_s in expired {
                if let Ok(ip) = ip_s.parse::<IpAddr>() {
                    let _ = self.firewall.unban(ip);
                }
            }
            let _ = self.state.save(&self.dir);
        }
        // 清理 24h 以上的累犯记录
        self.state
            .offense_history
            .retain(|_, r| now.saturating_sub(r.last_ts) <= OFFENSE_WINDOW_SECS);
        // 清理空窗口防止内存增长
        self.windows.retain(|_, q| !q.is_empty());
    }

    /// 正在失败计数中的 IP 数量
    pub fn failing_count(&self, now: u64) -> usize {
        self.windows
            .iter()
            .filter(|((rule, _), q)| {
                let ft = match rule.as_str() {
                    "ssh" => self.config.ssh.findtime,
                    "web-probe" => self.config.web_probe.findtime,
                    "web-scan" => self.config.web_scan.findtime,
                    "web-cc" => self.config.web_cc.findtime,
                    _ => 600,
                };
                q.back().is_some_and(|&t| now.saturating_sub(t) <= ft)
            })
            .count()
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_window_and_escalation() {
        let tmp = std::env::temp_dir().join(format!("otter-guard-test-{}", now_secs()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut cfg = GuardConfig::default();
        cfg.ssh.maxretry = 3;
        cfg.ssh.findtime = 60;
        cfg.ssh.bantime = 300;
        cfg.escalate = true;

        let mut eng = Engine::new(tmp.clone(), cfg, FirewallBackend::None);
        let ip: IpAddr = "198.51.100.77".parse().unwrap();

        assert!(eng.record_hit("ssh", ip, "SSH 密码失败", "sample1", 1000).is_none());
        assert!(eng.record_hit("ssh", ip, "SSH 密码失败", "sample2", 1010).is_none());
        let b1 = eng
            .record_hit("ssh", ip, "SSH 密码失败", "sample3", 1020)
            .expect("3rd hit should trigger ban");
        assert_eq!(b1.duration_secs, 300);
        assert_eq!(b1.offenses, 1);

        // 过期后再次触发，累犯时长翻倍
        eng.sweep_expired(1400);
        assert!(eng.state.active_bans.is_empty());

        assert!(eng.record_hit("ssh", ip, "SSH 密码失败", "s4", 1500).is_none());
        assert!(eng.record_hit("ssh", ip, "SSH 密码失败", "s5", 1505).is_none());
        let b2 = eng
            .record_hit("ssh", ip, "SSH 密码失败", "s6", 1510)
            .expect("repeat offense should trigger escalated ban");
        assert_eq!(b2.duration_secs, 600);
        assert_eq!(b2.offenses, 2);

        // 白名单永远不会被封
        let safe_ip: IpAddr = "127.0.0.1".parse().unwrap();
        for i in 0..10 {
            assert!(eng.record_hit("ssh", safe_ip, "test", "s", 2000 + i).is_none());
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

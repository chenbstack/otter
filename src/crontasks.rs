//! 计划任务里「Docker 清理」类型和网站证书续期的接管的纯逻辑:任务标记的生成与解析、服务器上的脚本、安装脚本。
//! 表单和列表在 `pages/cronform.rs`、`pages/syspages.rs`;设计见 `docs/modules/crontasks.md`。
//!
//! 做法和定时备份(`dbinst.rs`)一致:任务一律 root,脚本放 `/opt/otter/docker/bin/`,计划写 `/etc/cron.d/otter-<类型>-<编号>`,
//! cron 行尾带标记 `# otter:<类型> id=<编号> ...` 记录选项,列表据此显示、编辑据此回填。App 不在也能跑。

use crate::dbinst::valid_task_id;
use crate::srvdata;

pub const BIN: &str = "/opt/otter/docker/bin";
pub const LOGS: &str = "/opt/otter/docker/logs";
pub const PRUNE_MARK: &str = "# otter:docker-prune";
pub const PRUNE_CROND: &str = "/etc/cron.d/otter-docker-prune-";
/// 清理脚本的版本;改脚本内容必须加一,后台同步(`scriptsync`)靠它判断服务器上的是否过时
pub const PRUNE_LAYOUT: u32 = 2;

pub const UPDATE_CROND: &str = srvdata::DOCKER_UPDATE_CRON;
pub const UPDATE_SH: &str = "/opt/otter/docker/bin/container-update.sh";
pub const UPDATE_LOG: &str = "/opt/otter/docker/logs/update.log";
pub const UPDATE_MARK: &str = "# otter:docker-update";
/// 容器自动更新统一调度器固定频率(每分钟一次,不可修改;各容器由自身 schedule 独立控制)
pub const UPDATE_FIXED_SCHED: &str = "* * * * *";
/// 单个容器自动更新默认计划:每天 03:00
pub const UPDATE_DEFAULT_DAILY_HOUR: u8 = 3;
pub const UPDATE_DEFAULT_DAILY_MINUTE: u8 = 0;
/// 容器自动更新脚本的版本;改脚本内容必须加一(`scriptsync`)
pub const UPDATE_LAYOUT: u32 = 3;

// ---- Docker 清理 -----------------------------------------------------------------

/// 清理哪些东西
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneOpts {
    /// 悬空镜像(没有标签的旧镜像)
    pub dangling: bool,
    pub containers: bool,
    pub networks: bool,
    pub builder: bool,
    /// 所有没被容器使用的镜像
    pub all_images: bool,
    /// 只清理超过 N 天的;0 表示不限
    pub days: u32,
}

impl Default for PruneOpts {
    fn default() -> Self {
        Self { dangling: true, containers: false, networks: false, builder: false, all_images: false, days: 7 }
    }
}

impl PruneOpts {
    fn names(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        for (on, n) in [(self.dangling, "dangling"), (self.containers, "containers"), (self.networks, "networks"), (self.builder, "builder"), (self.all_images, "images")] {
            if on {
                v.push(n);
            }
        }
        v
    }

    pub fn any(&self) -> bool {
        !self.names().is_empty()
    }

    /// 一句话:「悬空镜像、已停止的容器,只清理超过 7 天的」
    pub fn describe(&self) -> String {
        let mut v = Vec::new();
        for (on, n) in [(self.all_images, "所有未使用的镜像"), (self.dangling && !self.all_images, "悬空镜像"), (self.containers, "已停止的容器"), (self.networks, "未使用的网络"), (self.builder, "构建缓存")] {
            if on {
                v.push(n);
            }
        }
        let mut s = v.join("、");
        if self.days > 0 {
            s.push_str(&format!(",只清理超过 {} 天的", self.days));
        }
        s
    }
}

/// 任务的 cron 命令部分:`<脚本> # otter:docker-prune id=<编号> opts=a,b days=7`
pub fn prune_cmd(bin: &str, id: &str, o: &PruneOpts) -> String {
    format!("{bin}/prune-{id}.sh {PRUNE_MARK} id={id} opts={} days={}", o.names().join(","), o.days)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneTask {
    pub id: String,
    pub opts: PruneOpts,
    pub script: String,
}

pub fn parse_prune(cmd: &str) -> Option<PruneTask> {
    let (path, rest) = cmd.split_once(PRUNE_MARK)?;
    let script = path.trim().to_string();
    let (mut id, mut o) = (String::new(), PruneOpts { dangling: false, days: 0, ..Default::default() });
    for tok in rest.split_whitespace() {
        if let Some(v) = tok.strip_prefix("id=") {
            id = v.to_string();
        } else if let Some(v) = tok.strip_prefix("opts=") {
            for n in v.split(',') {
                match n {
                    "dangling" => o.dangling = true,
                    "containers" => o.containers = true,
                    "networks" => o.networks = true,
                    "builder" => o.builder = true,
                    "images" => o.all_images = true,
                    _ => {}
                }
            }
        } else if let Some(v) = tok.strip_prefix("days=") {
            o.days = v.parse().unwrap_or(0);
        }
    }
    valid_task_id(&id).then_some(PruneTask { id, opts: o, script })
}

pub fn prune_crond(id: &str) -> String {
    format!("{PRUNE_CROND}{id}")
}

/// 选 docker 的写法:能直接用就直接用,否则 `sudo -n`(root 跑时就是前者)
const DOCKER_PRELUDE: &str = concat!(
    "#!/bin/sh\n",
    "PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin; export PATH\n",
    "DS=; if docker info >/dev/null 2>&1; then docker() { command docker \"$@\"; }; ",
    "elif sudo -n docker info >/dev/null 2>&1; then DS='sudo -n'; docker() { sudo -n docker \"$@\"; }; ",
    "else echo \"没有 docker 权限\" >&2; exit 1; fi\n",
);

fn log_prelude(file: &str) -> String {
    format!("mkdir -p {LOGS}; LOGF={LOGS}/{file}; log() {{ printf '%s %s\\n' \"$(date '+%F %T')\" \"$1\" >>\"$LOGF\"; }}\n")
}

const LOG_TRIM: &str = "[ -f \"$LOGF\" ] && tail -n 200 \"$LOGF\" >\"$LOGF.t\" && mv \"$LOGF.t\" \"$LOGF\"\n";

/// 清理脚本:每一项一条命令,结果(释放的空间或失败原因)写日志
pub fn prune_script(o: &PruneOpts) -> Result<String, String> {
    if !o.any() {
        return Err("至少选一项要清理的内容".into());
    }
    if o.days > 3650 {
        return Err("天数不合理".into());
    }
    let mut s = String::from(DOCKER_PRELUDE);
    s.push_str("# Otter 定时清理 Docker:由 Otter 生成,请在 Otter 的「计划任务」里修改,手改会被覆盖\n");
    s.push_str(&format!("# otter:script layout {PRUNE_LAYOUT}\n"));
    s.push_str(&log_prelude("prune.log"));
    let until = if o.days > 0 { format!(" --filter until={}h", o.days * 24) } else { String::new() };
    let mut step = |name: &str, cmd: String| {
        s.push_str(&format!("out=$(docker {cmd} 2>&1) && log \"{name}: $(printf '%s' \"$out\" | tail -n1)\" || log \"{name}失败: $(printf '%s' \"$out\" | tail -n1)\"\n"));
    };
    if o.containers {
        step("已停止的容器", format!("container prune -f{until}"));
    }
    if o.all_images {
        step("未使用的镜像", format!("image prune -a -f{until}"));
    } else if o.dangling {
        step("悬空镜像", format!("image prune -f{until}"));
    }
    if o.networks {
        step("未使用的网络", format!("network prune -f{until}"));
    }
    if o.builder {
        step("构建缓存", format!("builder prune -f{until}"));
    }
    s.push_str(LOG_TRIM);
    s.push_str("exit 0\n");
    Ok(s)
}

// ---- 安装 ------------------------------------------------------------------------

/// 装一个任务(root 身份):脚本写进 `/opt/otter/docker/bin/<name>`,计划写进 `file`。
/// `cmd` 里的 `@@BIN@@` 会被换成脚本目录
pub fn install(name: &str, body: &str, file: &str, sched: &str, cmd: &str) -> Result<String, String> {
    let ok_name = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    if !ok_name || body.contains("OTTER_EOF") || !crate::sysops::valid_schedule(sched) || cmd.contains(['\n', '\r']) || file.contains(['\'', '"', ' ', '\n']) {
        return Err("任务名或计划里有不支持的字符".into());
    }
    Ok(format!(
        r#"{lock}
B={BIN}; mkdir -p "$B" {LOGS} || exit 1; cat >"$B/{name}.tmp" <<'OTTER_EOF' || exit 1
{body}OTTER_EOF
chmod 700 "$B/{name}.tmp" && mv -f "$B/{name}.tmp" "$B/{name}" || exit 1; sed "s#@@BIN@@#$B#g" >"{file}.tmp" <<'OTTER_EOF' || exit 1
{sched} root {cmd}
OTTER_EOF
chmod 644 "{file}.tmp" && mv -f "{file}.tmp" "{file}"
"#,
        lock = srvdata::lock_or_fail()
    ))
}

// ---- 证书续期(网站模块装的,只接管显示和改时间)-----------------------------------

/// 计划任务页里认出网站模块的续期任务
pub fn is_cert_renew(source: &str, cmd: &str) -> bool {
    source == crate::web::CRON_FILE && cmd.trim() == crate::web::RENEW_SH
}

/// 续期日志在服务器上的位置
pub fn renew_log() -> String {
    format!("{}/logs/renew.log", srvdata::WEB)
}

// ---- 容器自动更新(统一计划任务 + /opt/otter/docker/update.json)------------------

/// 单个容器的自动更新周期
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateSchedule {
    /// 每天固定时刻(服务器本地时间)
    Daily { hour: u8, minute: u8 },
    /// 每 N 小时(N >= 1)
    EveryHours(u32),
    /// 每 N 分钟(N >= 1)
    EveryMinutes(u32),
}

impl Default for UpdateSchedule {
    fn default() -> Self {
        Self::Daily { hour: UPDATE_DEFAULT_DAILY_HOUR, minute: UPDATE_DEFAULT_DAILY_MINUTE }
    }
}

impl UpdateSchedule {
    pub fn describe(self) -> String {
        match self {
            Self::Daily { hour, minute } => format!("每天 {:02}:{:02}", hour.min(23), minute.min(59)),
            Self::EveryHours(n) => format!("每 {} 小时", n.max(1)),
            Self::EveryMinutes(n) => format!("每 {} 分钟", n.max(1)),
        }
    }

    pub fn to_json_value(self) -> serde_json::Value {
        match self {
            Self::Daily { hour, minute } => serde_json::json!({
                "kind": "daily",
                "hour": hour.min(23),
                "minute": minute.min(59),
            }),
            Self::EveryHours(n) => serde_json::json!({
                "kind": "hours",
                "every": n.max(1),
            }),
            Self::EveryMinutes(n) => serde_json::json!({
                "kind": "minutes",
                "every": n.max(1),
            }),
        }
    }

    pub fn parse_from_item(c: &serde_json::Value) -> Self {
        if let Some(sc) = c.get("schedule").and_then(|x| x.as_object()) {
            match sc.get("kind").and_then(|x| x.as_str()).unwrap_or("") {
                "daily" => {
                    let hour = sc
                        .get("hour")
                        .and_then(|x| x.as_u64())
                        .and_then(|n| u8::try_from(n).ok())
                        .filter(|&h| h < 24)
                        .unwrap_or(UPDATE_DEFAULT_DAILY_HOUR);
                    let minute = sc
                        .get("minute")
                        .and_then(|x| x.as_u64())
                        .and_then(|n| u8::try_from(n).ok())
                        .filter(|&m| m < 60)
                        .unwrap_or(UPDATE_DEFAULT_DAILY_MINUTE);
                    return Self::Daily { hour, minute };
                }
                "hours" => {
                    let every = sc
                        .get("every")
                        .and_then(|x| x.as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n >= 1)
                        .unwrap_or(6);
                    return Self::EveryHours(every);
                }
                "minutes" => {
                    let every = sc
                        .get("every")
                        .and_then(|x| x.as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n >= 1)
                        .unwrap_or(30);
                    return Self::EveryMinutes(every);
                }
                _ => {}
            }
        }
        // 兼容旧版 interval_mins
        if let Some(mins) = c
            .get("interval_mins")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1)
        {
            if mins >= 60 && mins % 60 == 0 {
                return Self::EveryHours(mins / 60);
            }
            return Self::EveryMinutes(mins);
        }
        Self::default()
    }
}

/// 解析每日时刻输入:支持 `HH:MM`(如 `03:00`、`3:5`)或纯小时数字(如 `3` -> `03:00`)
pub fn parse_daily_time(s: &str) -> Result<(u8, u8), String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("请输入每天检查时间，例如 03:00".into());
    }
    if let Some((h_str, m_str)) = s.split_once(':').or_else(|| s.split_once('：')) {
        let h: u8 = h_str.trim().parse().map_err(|_| "时间格式应为 HH:MM，例如 03:00".to_string())?;
        let m: u8 = m_str.trim().parse().map_err(|_| "时间格式应为 HH:MM，例如 03:00".to_string())?;
        if h >= 24 || m >= 60 {
            return Err("时间范围应为 00:00 到 23:59".into());
        }
        return Ok((h, m));
    }
    let h: u8 = s.parse().map_err(|_| "时间格式应为 HH:MM，例如 03:00".to_string())?;
    if h >= 24 {
        return Err("小时应在 0 到 23 之间".into());
    }
    Ok((h, 0))
}

/// 单个容器的自动更新策略
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateItem {
    pub auto: bool,
    pub schedule: UpdateSchedule,
    pub prune_old: bool,
    pub cascade: bool,
}

impl Default for UpdateItem {
    fn default() -> Self {
        Self {
            auto: false,
            schedule: UpdateSchedule::default(),
            prune_old: false,
            cascade: true,
        }
    }
}

/// 服务器 `/opt/otter/docker/update.json` 的结构(全局自动检查 + 按容器名索引的自动更新策略)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateCfg {
    pub auto_check: bool,
    pub containers: std::collections::BTreeMap<String, UpdateItem>,
}

impl UpdateCfg {
    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return out };
        out.auto_check = v.get("auto_check").and_then(|x| x.as_bool()).unwrap_or(false);
        let Some(map) = v.get("containers").and_then(|x| x.as_object()) else { return out };
        for (name, c) in map {
            let item = UpdateItem {
                auto: c.get("auto").and_then(|x| x.as_bool()).unwrap_or(false),
                schedule: UpdateSchedule::parse_from_item(c),
                prune_old: c.get("prune_old").and_then(|x| x.as_bool()).unwrap_or(false),
                cascade: c.get("cascade").and_then(|x| x.as_bool()).unwrap_or(true),
            };
            if item.auto {
                out.containers.insert(name.clone(), item);
            }
        }
        out
    }

    pub fn to_json(&self) -> String {
        let mut map = serde_json::Map::new();
        for (name, item) in &self.containers {
            if item.auto {
                map.insert(
                    name.clone(),
                    serde_json::json!({
                        "auto": true,
                        "schedule": item.schedule.to_json_value(),
                        "prune_old": item.prune_old,
                        "cascade": item.cascade,
                    }),
                );
            }
        }
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "auto_check": self.auto_check,
            "containers": map,
        }))
        .unwrap_or_else(|_| "{\"version\":1,\"auto_check\":false,\"containers\":{}}".into())
            + "\n"
    }

    pub fn get(&self, name: &str) -> UpdateItem {
        self.containers.get(name).cloned().unwrap_or_default()
    }

    pub fn set(&mut self, name: &str, item: UpdateItem) {
        if item.auto {
            self.containers.insert(name.to_string(), item);
        } else {
            self.containers.remove(name);
        }
    }

    pub fn enabled_count(&self) -> usize {
        self.containers.values().filter(|i| i.auto).count()
    }

    pub fn any_enabled(&self) -> bool {
        self.auto_check || self.enabled_count() > 0
    }
}

/// 计划任务页里认出统一容器更新任务
pub fn is_container_update(source: &str, cmd: &str) -> bool {
    source == UPDATE_CROND && (cmd.contains(UPDATE_MARK) || cmd.trim().starts_with(UPDATE_SH))
}

/// 容器自动更新脚本:加非阻塞 `flock -n` 防重入锁(支持 1 分钟短间隔),调 `otter-helper container auto-update`
pub fn update_script() -> String {
    format!(
        r#"#!/bin/sh
PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin; export PATH
# Otter 定时更新容器:由 Otter 生成,请在 Otter 的「计划任务」里修改,手改会被覆盖
# otter:script layout {UPDATE_LAYOUT}
mkdir -p {LOGS}
LOGF={UPDATE_LOG}
log() {{ printf '%s %s\n' "$(date '+%F %T')" "$1" >>"$LOGF"; }}
if command -v flock >/dev/null 2>&1; then
  exec 9>{lock} 2>/dev/null
  flock -n 9 || exit 0
fi
[ -x {helper} ] || {{ log "跳过:未安装 otter-helper"; exit 0; }}
[ -f {cfg} ] || exit 0
out=$({helper} container auto-update --config {cfg} --cache {cache} 2>&1)
rc=$?
summary=$(printf '%s\n' "$out" | tail -n 1)
if [ "$rc" -eq 0 ]; then
  case "$summary" in
    "OK updated=0 latest=0 skipped=0 failed=0") ;;
    *) printf '%s\n' "$out" | while IFS= read -r l; do [ -n "$l" ] && log "$l"; done ;;
  esac
else
  log "失败($rc): $summary"
fi
{LOG_TRIM}exit 0
"#,
        lock = srvdata::DOCKER_UPDATE_LOCK,
        helper = srvdata::HELPER,
        cfg = srvdata::DOCKER_UPDATE_JSON,
        cache = srvdata::DOCKER_CHECK_CACHE,
    )
}

/// 删除统一容器更新计划任务(保留 update.json 里的单容器设置)
pub fn update_cron_remove() -> String {
    format!("{}\nrm -f '{UPDATE_CROND}'", srvdata::lock_or_fail())
}

/// 幂等安装/对齐统一容器自动更新脚本(`/opt/otter/bin/container-update.sh`)与每分钟调度计划任务(`/etc/cron.d/otter-container-update`)
pub fn ensure_update_scheduler_snippet() -> String {
    let body = update_script();
    let cron_line = format!("{UPDATE_FIXED_SCHED} root {UPDATE_SH} {UPDATE_MARK}");
    format!(
        r#"
mkdir -p {BIN} {LOGS} || exit 1
if [ ! -f '{UPDATE_SH}' ] || ! grep -q '# otter:script layout {UPDATE_LAYOUT}' '{UPDATE_SH}' 2>/dev/null; then
  cat >'{UPDATE_SH}.tmp' <<'OTTER_EOF' || exit 1
{body}OTTER_EOF
  chmod 700 '{UPDATE_SH}.tmp' && mv -f '{UPDATE_SH}.tmp' '{UPDATE_SH}' || exit 1
fi
if [ ! -f '{UPDATE_CROND}' ] || [ "$(cat '{UPDATE_CROND}' 2>/dev/null)" != '{cron_line}' ]; then
  printf '%s\n' '{cron_line}' >'{UPDATE_CROND}.tmp' || exit 1
  chmod 644 '{UPDATE_CROND}.tmp' && mv -f '{UPDATE_CROND}.tmp' '{UPDATE_CROND}' || exit 1
fi"#
    )
}

/// 写入 `/opt/otter/docker/update.json`(0640);若开启了至少一个容器或全局检查,自动安装/对齐固定每分钟一次的统一调度任务
pub fn save_update_cfg_script(cfg: &UpdateCfg) -> Result<String, String> {
    let json = cfg.to_json();
    if json.contains("OTTER_EOF") {
        return Err("配置内容包含非法标记".into());
    }
    let ensure_cron = if cfg.any_enabled() {
        ensure_update_scheduler_snippet()
    } else {
        String::new()
    };
    Ok(format!(
        r#"{lock}
mkdir -p /opt/otter/docker || exit 1
cat >'{path}.tmp' <<'OTTER_EOF' || exit 1
{json}OTTER_EOF
chmod 640 '{path}.tmp' && mv -f '{path}.tmp' '{path}' || exit 1{ensure_cron}
"#,
        lock = srvdata::lock_or_fail(),
        path = srvdata::DOCKER_UPDATE_JSON,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_round_trip() {
        let o = PruneOpts { dangling: true, containers: true, days: 3, ..Default::default() };
        let cmd = prune_cmd("/opt/otter/docker/bin", "ab12cd", &o);
        let t = parse_prune(&cmd).unwrap();
        assert_eq!((t.id.as_str(), t.opts), ("ab12cd", o));
        assert!(parse_prune("/x.sh # otter:docker-prune id=x opts=images").is_none());
        assert_eq!(PruneOpts::default().describe(), "悬空镜像,只清理超过 7 天的");
    }

    fn sh_ok(script: &str) {
        let dir = std::env::temp_dir().join(format!("otter-ct-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(format!("{}.sh", script.len()));
        std::fs::write(&f, script).unwrap();
        let out = std::process::Command::new("sh").arg("-n").arg(&f).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scripts_are_valid_sh() {
        sh_ok(&prune_script(&PruneOpts { dangling: true, containers: true, networks: true, builder: true, all_images: false, days: 7 }).unwrap());
        sh_ok(&prune_script(&PruneOpts { all_images: true, days: 0, ..Default::default() }).unwrap());
        assert!(prune_script(&PruneOpts { dangling: false, ..Default::default() }).is_err());
        sh_ok(&update_script());
        assert!(is_container_update(UPDATE_CROND, &format!("{UPDATE_SH} {UPDATE_MARK}")));
    }

    #[test]
    fn update_cfg_round_trip() {
        let mut cfg = UpdateCfg::default();
        cfg.set("nginx", UpdateItem { auto: true, schedule: UpdateSchedule::EveryMinutes(15), prune_old: true, cascade: true });
        cfg.set("api", UpdateItem { auto: true, schedule: UpdateSchedule::Daily { hour: 4, minute: 30 }, prune_old: false, cascade: true });
        cfg.set("redis", UpdateItem { auto: false, schedule: UpdateSchedule::EveryHours(2), prune_old: false, cascade: true });
        assert_eq!(cfg.enabled_count(), 2);
        let parsed = UpdateCfg::parse(&cfg.to_json());
        assert_eq!(parsed, cfg);
        assert_eq!(parsed.get("nginx").schedule, UpdateSchedule::EveryMinutes(15));
        assert_eq!(parsed.get("api").schedule, UpdateSchedule::Daily { hour: 4, minute: 30 });
        assert_eq!(parsed.get("api").schedule.describe(), "每天 04:30");
        assert_eq!(parse_daily_time("03:15").unwrap(), (3, 15));
        assert_eq!(parse_daily_time("4").unwrap(), (4, 0));
        assert!(parse_daily_time("25:00").is_err());
        // 兼容旧版未带 schedule 的配置
        let legacy = UpdateCfg::parse(r#"{"version":1,"auto_check":false,"containers":{"app":{"auto":true},"fast":{"auto":true,"interval_mins":120}}}"#);
        assert_eq!(legacy.get("app").schedule, UpdateSchedule::Daily { hour: 3, minute: 0 });
        assert_eq!(legacy.get("fast").schedule, UpdateSchedule::EveryHours(2));
        let sh = save_update_cfg_script(&cfg).unwrap();
        assert!(sh.contains(UPDATE_CROND));
        assert!(sh.contains(UPDATE_FIXED_SCHED));
        sh_ok(&sh);
    }

    #[test]
    fn install_checks() {
        assert!(install("prune-ab12cd.sh", "echo\n", "/etc/cron.d/otter-docker-prune-ab12cd", "0 3 * * *", "@@BIN@@/prune-ab12cd.sh").is_ok());
        assert!(install("a;b", "x", "/etc/cron.d/x", "0 3 * * *", "c").is_err());
    }
}

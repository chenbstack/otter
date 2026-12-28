//! 独立居中容器编辑弹窗（参考 Dockhand EditContainerModal）：
//! 将容器「镜像与更新」和「常规 / 端口 / 环境变量 / 存储挂载 / 网络 / 资源与标签」合并在一个居中大窗口中，
//! 底层调用 `otter-helper container inspect-edit` 读取与 `container edit` 保存（自动区分不停机热更新与安全重建）。

use std::collections::BTreeMap;
use std::time::Instant;

use gpui_kit::component::input::InputState;
use serde_json::{Value, json};

use super::super::*;
use super::ctpanel::CheckInfo;
use crate::crontasks::{UpdateItem, UpdateSchedule};
use crate::i18n::{is_en, tr};
use crate::sysops::quote;

const DLG_W: f32 = 800.0;
const BODY_H: f32 = 520.0;
const NAV_W: f32 = 148.0;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CtEditTab {
    #[default]
    Image,
    General,
    Ports,
    Env,
    Mounts,
    Network,
    Resources,
}

impl CtEditTab {
    const ALL: [Self; 7] = [
        Self::Image,
        Self::General,
        Self::Ports,
        Self::Env,
        Self::Mounts,
        Self::Network,
        Self::Resources,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Image => tr("镜像与更新", "Image & Updates"),
            Self::General => tr("常规", "General"),
            Self::Ports => tr("端口映射", "Ports"),
            Self::Env => tr("环境变量", "Environment"),
            Self::Mounts => tr("存储挂载", "Mounts"),
            Self::Network => tr("网络", "Network"),
            Self::Resources => tr("资源与标签", "Resources & Labels"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Image => IconName::Download,
            Self::General => IconName::Settings,
            Self::Ports => IconName::Globe,
            Self::Env => IconName::FileCode,
            Self::Mounts => IconName::HardDrive,
            Self::Network => IconName::Network,
            Self::Resources => IconName::Cpu,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PortVal {
    host_ip: String,
    host_port: String,
    container_port: String,
    protocol: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KvVal {
    key: String,
    value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MountVal {
    kind: String,
    source: String,
    target: String,
    read_only: bool,
}

#[derive(Clone, Debug)]
struct EditOrig {
    name: String,
    running: bool,
    image: String,
    managed_by: Option<String>,
    compose_project: String,
    compose_readable: bool,
    restart_name: String,
    restart_max_retry: u64,
    privileged: bool,
    ports: Vec<PortVal>,
    env_user: Vec<KvVal>,
    env_image: Vec<KvVal>,
    mounts: Vec<MountVal>,
    network_mode: String,
    networks: Vec<String>,
    available_networks: Vec<String>,
    cpu_limit: Option<f64>,
    memory_mb: Option<u64>,
    labels_user: Vec<KvVal>,
}

struct PortRow {
    host_ip: Entity<InputState>,
    host_port: Entity<InputState>,
    container_port: Entity<InputState>,
    protocol: String,
}

struct KvRow {
    key: Entity<InputState>,
    value: Entity<InputState>,
}

struct MountRow {
    kind: String, // "bind" | "volume"
    source: Entity<InputState>,
    target: Entity<InputState>,
    read_only: bool,
}

#[derive(Default)]
enum EditPhase {
    #[default]
    Idle,
    Loading,
    Ready,
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AutoSchedKind {
    #[default]
    Daily,
    Hours,
    Minutes,
}

impl AutoSchedKind {
    const ALL: [Self; 3] = [Self::Daily, Self::Hours, Self::Minutes];

    fn label(self) -> &'static str {
        match self {
            Self::Daily => tr("每天", "Daily"),
            Self::Hours => tr("每 N 小时", "Every N hours"),
            Self::Minutes => tr("每 N 分钟", "Every N minutes"),
        }
    }

    fn from_sched(s: UpdateSchedule) -> (Self, String) {
        match s {
            UpdateSchedule::Daily { hour, minute } => (Self::Daily, format!("{hour:02}:{minute:02}")),
            UpdateSchedule::EveryHours(n) => (Self::Hours, n.max(1).to_string()),
            UpdateSchedule::EveryMinutes(n) => (Self::Minutes, n.max(1).to_string()),
        }
    }

    fn default_input(self) -> &'static str {
        match self {
            Self::Daily => "03:00",
            Self::Hours => "6",
            Self::Minutes => "30",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Daily => "03:00",
            Self::Hours => "6",
            Self::Minutes => "30",
        }
    }

    fn suffix(self) -> Option<&'static str> {
        match self {
            Self::Daily => None,
            Self::Hours => Some(tr("小时", "hr")),
            Self::Minutes => Some(tr("分钟", "min")),
        }
    }
}

#[derive(Clone, Debug)]
struct ServerClock {
    hhmm: String,
    tz_label: String,
    differs_from_local: bool,
}

fn parse_tz_offset_secs(z: &str) -> Option<i32> {
    let s = z.trim();
    if s.len() != 5 {
        return None;
    }
    let sign = match s.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hh: i32 = s[1..3].parse().ok()?;
    let mm: i32 = s[3..5].parse().ok()?;
    Some(sign * (hh * 3600 + mm * 60))
}

fn parse_server_clock(raw: &str) -> Option<ServerClock> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    let mut parts = line.split('|');
    let hhmm = parts.next()?.trim().to_string();
    let abbr = parts.next().unwrap_or("").trim();
    let offset = parts.next().unwrap_or("").trim();
    let iana = parts.next().unwrap_or("").trim();
    if hhmm.is_empty() {
        return None;
    }
    let offset_fmt = if offset.len() == 5 && matches!(offset.as_bytes()[0], b'+' | b'-') {
        format!("{}:{}", &offset[..3], &offset[3..])
    } else {
        offset.to_string()
    };
    let tz_name = if !iana.is_empty() { iana } else { abbr };
    let tz_label = match (tz_name.is_empty(), offset_fmt.is_empty()) {
        (false, false) => format!("{tz_name} ({offset_fmt})"),
        (false, true) => tz_name.to_string(),
        (true, false) => offset_fmt,
        (true, true) => String::new(),
    };
    let local_offset = chrono::Local::now().offset().local_minus_utc();
    let differs_from_local = parse_tz_offset_secs(offset).is_some_and(|srv| srv != local_offset);
    Some(ServerClock { hhmm, tz_label, differs_from_local })
}

#[derive(Default)]
pub(crate) struct CtEditUi {
    pub(crate) open: Option<String>,
    /// 服务器当前本地时间与时区（用于每日定时更新提示，避免 UTC 时区误判）
    server_clock: Option<ServerClock>,
    /// true = 新建或复制模式; false = 编辑已有容器
    creating: bool,
    /// 复制模式时记录源容器名
    clone_from: Option<String>,
    /// 新建模式下创建后是否立即启动
    start_after_create: bool,
    /// 从 docker run 导入后的反馈提示
    import_tip: Option<String>,
    tab: CtEditTab,
    phase: EditPhase,
    saving: bool,
    save_err: Option<String>,
    orig: Option<EditOrig>,

    name_in: Option<Entity<InputState>>,
    image_in: Option<Entity<InputState>>,
    pull_latest: bool,
    prune_old: bool,
    auto_update: bool,
    auto_update_orig: bool,
    auto_kind: AutoSchedKind,
    auto_val_in: Option<Entity<InputState>>,
    auto_sched_orig: UpdateSchedule,
    auto_kind_open: bool,
    auto_update_dirty: bool,
    restart_name: String,
    restart_open: bool,
    restart_retry_in: Option<Entity<InputState>>,
    privileged: bool,

    ports: Vec<PortRow>,
    env_user: Vec<KvRow>,
    env_img_open: bool,
    mounts: Vec<MountRow>,

    network_mode: String,
    net_mode_open: bool,
    net_custom_in: Option<Entity<InputState>>,
    networks: Vec<String>,
    add_net_open: bool,

    cpu_in: Option<Entity<InputState>>,
    mem_in: Option<Entity<InputState>>,
    labels_user: Vec<KvRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DiffKind {
    NoChange,
    HotUpdate(Vec<&'static str>),
    Recreate(Vec<&'static str>),
}

const RESTART_KEYS: [&str; 4] = ["no", "unless-stopped", "always", "on-failure"];

fn restart_opt_label(k: &str) -> &'static str {
    match k {
        "no" => tr("不自动重启 (no)", "No auto-restart (no)"),
        "unless-stopped" => tr("除非手动停止 (unless-stopped)", "Unless stopped (unless-stopped)"),
        "always" => tr("总是重启 (always)", "Always (always)"),
        "on-failure" => tr("失败时重启 (on-failure)", "On failure (on-failure)"),
        _ => "",
    }
}

const NET_MODE_KEYS: [&str; 4] = ["bridge", "host", "none", "custom"];

fn net_mode_label(k: &str) -> &'static str {
    match k {
        "bridge" => tr("桥接网络 (bridge)", "Bridge (bridge)"),
        "host" => tr("宿主机网络 (host)", "Host (host)"),
        "none" => tr("禁用网络 (none)", "None (none)"),
        "custom" => tr("自定义网络 / 共享容器网络", "Custom / Shared container network"),
        _ => "",
    }
}

impl Home {
    /// 打开独立居中的「新建容器」弹窗（可选预填镜像名）
    pub(crate) fn ct_create_open(&mut self, preset_image: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据,不会真的创建容器", "Demo data: container creation is not executed").into(), Instant::now()));
            cx.notify();
            return;
        }
        let img = preset_image.unwrap_or_default().trim().to_string();
        let suggested = suggest_container_name(&img);
        self.dock.edit = CtEditUi {
            open: Some(String::new()),
            creating: true,
            start_after_create: true,
            tab: CtEditTab::Image,
            phase: EditPhase::Ready,
            ..Default::default()
        };
        let orig = EditOrig {
            name: suggested,
            running: false,
            image: img,
            managed_by: None,
            compose_project: String::new(),
            compose_readable: false,
            restart_name: "unless-stopped".into(),
            restart_max_retry: 0,
            privileged: false,
            ports: Vec::new(),
            env_user: Vec::new(),
            env_image: Vec::new(),
            mounts: Vec::new(),
            network_mode: "bridge".into(),
            networks: vec!["bridge".into()],
            available_networks: vec!["bridge".into()],
            cpu_limit: None,
            memory_mb: None,
            labels_user: Vec::new(),
        };
        self.ct_edit_populate(orig, window, cx);
        self.ct_load_upd_cfg();
        self.ct_edit_fetch_server_clock();
        if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
            let cmd = format!(
                "if [ -x {h} ]; then {h} container networks; else docker network ls --format '{{{{.Name}}}}'; fi",
                h = crate::srvdata::HELPER
            );
            d.root_run("ct:edit:nets", cmd, 15);
        }
        cx.notify();
    }

    /// 打开独立居中的「复制容器」弹窗（读取源容器配置预填，以新建模式创建）
    pub(crate) fn ct_clone_open(&mut self, source_name: String, _window: &mut Window, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据,不会真的复制容器", "Demo data: container cloning is not executed").into(), Instant::now()));
            cx.notify();
            return;
        }
        self.dock.edit = CtEditUi {
            open: Some(source_name.clone()),
            creating: true,
            clone_from: Some(source_name.clone()),
            start_after_create: true,
            tab: CtEditTab::General,
            phase: EditPhase::Loading,
            ..Default::default()
        };
        self.ct_load_upd_cfg();
        self.ct_edit_fetch_server_clock();
        if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
            let cmd = format!(
                "if [ -x {h} ]; then {h} container inspect-edit {name}; else echo 'ERR {msg}' >&2; exit 1; fi",
                h = crate::srvdata::HELPER,
                name = quote(&source_name),
                msg = tr("未安装 otter-helper,请重新进入容器页自动推送", "otter-helper is not installed; re-enter the Containers page to push it automatically"),
            );
            d.root_run("ct:edit:inspect", cmd, 20);
        }
        cx.notify();
    }

    /// 打开独立居中的「编辑容器」弹窗
    pub(crate) fn ct_edit_open(&mut self, name: String, tab: CtEditTab, _window: &mut Window, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据,不会真的读取或编辑容器", "Demo data: container inspection and editing are not executed").into(), Instant::now()));
            cx.notify();
            return;
        }
        let ed = &mut self.dock.edit;
        *ed = CtEditUi {
            open: Some(name.clone()),
            tab,
            phase: EditPhase::Loading,
            ..Default::default()
        };
        self.ct_load_upd_cfg();
        self.ct_edit_fetch_server_clock();
        if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
            let cmd = format!(
                "if [ -x {h} ]; then {h} container inspect-edit {name}; else echo 'ERR {msg}' >&2; exit 1; fi",
                h = crate::srvdata::HELPER,
                name = quote(&name),
                msg = tr("未安装 otter-helper,请重新进入容器页自动推送", "otter-helper is not installed; re-enter the Containers page to push it automatically"),
            );
            d.root_run("ct:edit:inspect", cmd, 20);
        }
        cx.notify();
    }

    fn ct_edit_fetch_server_clock(&self) {
        if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
            let cmd = "tz=$(cat /etc/timezone 2>/dev/null || readlink /etc/localtime 2>/dev/null | sed 's|.*/zoneinfo/||'); printf '%s|%s\\n' \"$(date '+%H:%M|%Z|%z')\" \"$tz\"".to_string();
            d.root_run_quiet("ct:edit:tz", cmd, 10);
        }
    }

    pub(crate) fn ct_edit_close(&mut self, cx: &mut Context<Self>) {
        self.dock.edit = CtEditUi::default();
        cx.notify();
    }

    /// 帧同步：收集 `inspect-edit` 与 `edit` 后台命令结果
    pub(crate) fn ct_edit_pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 如果弹窗打开时 update.json 尚未加载完,加载回来后同步一次初始自动更新状态(仅编辑模式且用户未手动改动时)
        if !self.dock.edit.creating
            && !self.dock.edit.auto_update_dirty
            && let Some(name) = self.dock.edit.open.as_deref()
            && !name.is_empty()
            && let Some(cfg) = &self.dock.ct.cfg
        {
            let cur = cfg.get(name);
            if self.dock.edit.auto_update_orig != cur.auto || self.dock.edit.auto_sched_orig != cur.schedule {
                let (kind, val) = AutoSchedKind::from_sched(cur.schedule);
                self.dock.edit.auto_update_orig = cur.auto;
                self.dock.edit.auto_update = cur.auto;
                self.dock.edit.auto_sched_orig = cur.schedule;
                self.dock.edit.auto_kind = kind;
                if let Some(inp) = self.dock.edit.auto_val_in.clone() {
                    inp.update(cx, |s, cx| s.set_value(&val, window, cx));
                }
            }
        }
        let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) else {
            return;
        };
        let inspect_res = d.db_take("ct:edit:inspect");
        let nets_res = d.db_take("ct:edit:nets");
        let tz_res = d.db_take("ct:edit:tz");
        let apply_res = d.db_take("ct:edit:apply");
        if apply_res.is_some() {
            d.stream_clear("ct:edit:apply");
        }

        if let Some(Ok(out)) = tz_res {
            if self.dock.edit.open.is_some()
                && let Some(clk) = parse_server_clock(&out)
            {
                self.dock.edit.server_clock = Some(clk);
                cx.notify();
            }
        }

        if let Some(Ok(out)) = nets_res {
            if let Some(orig) = self.dock.edit.orig.as_mut() {
                let mut nets: Vec<String> = out.lines().map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
                nets.sort();
                nets.dedup();
                if !nets.is_empty() {
                    orig.available_networks = nets;
                    cx.notify();
                }
            }
        }

        if let Some(res) = inspect_res {
            if self.dock.edit.open.is_some() {
                match res {
                    Ok(out) => match parse_inspect_edit(&out) {
                        Ok(mut orig) => {
                            if self.dock.edit.creating {
                                orig.name = format!("{}-copy", orig.name);
                                orig.managed_by = None;
                                orig.compose_readable = false;
                                orig.compose_project.clear();
                            }
                            self.ct_edit_populate(orig, window, cx);
                        }
                        Err(e) => {
                            self.dock.edit.phase = EditPhase::Error(e);
                        }
                    },
                    Err(e) => {
                        self.dock.edit.phase = EditPhase::Error(e);
                    }
                }
                cx.notify();
            }
        }

        if let Some(res) = apply_res {
            self.dock.edit.saving = false;
            match res {
                Ok(out) => {
                    let last = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                    let target_name = self
                        .dock
                        .edit
                        .name_in
                        .as_ref()
                        .map(|i| i.read(cx).value().trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| self.dock.edit.open.clone().unwrap_or_default());
                    let notice = if last.starts_with("OK created") {
                        if last.contains("started=1") {
                            if is_en() { format!("Container {target_name} created and started") } else { format!("容器 {target_name} 已创建并启动") }
                        } else if is_en() {
                            format!("Container {target_name} created")
                        } else {
                            format!("容器 {target_name} 已创建")
                        }
                    } else if last.starts_with("OK hot-updated") {
                        if is_en() { format!("{target_name} hot-updated (no downtime)") } else { format!("{target_name} 已热更新（不停机）") }
                    } else if last.starts_with("OK noop") {
                        if is_en() { format!("{target_name} unchanged") } else { format!("{target_name} 配置无变化") }
                    } else if is_en() {
                        format!("{target_name} updated and recreated")
                    } else {
                        format!("{target_name} 已更新并重建")
                    };
                    self.dock.ct.checks.remove(&target_name);
                    self.dock.notice = Some((notice.into(), Instant::now()));
                    self.dock.edit = CtEditUi::default();
                    if let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) {
                        d.refresh();
                    }
                    self.ct_load_upd_cfg();
                }
                Err(e) => {
                    self.dock.edit.save_err = Some(e);
                }
            }
            cx.notify();
        }
    }

    fn ct_edit_populate(&mut self, orig: EditOrig, window: &mut Window, cx: &mut Context<Self>) {
        let name_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 my-app", "e.g. my-app")));
        name_in.update(cx, |s, cx| s.set_value(&orig.name, window, cx));

        let image_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 nginx:alpine", "e.g. nginx:alpine")));
        image_in.update(cx, |s, cx| s.set_value(&orig.image, window, cx));

        let retry_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("0 表示不限次", "0 for unlimited")));
        if orig.restart_max_retry > 0 {
            retry_in.update(cx, |s, cx| s.set_value(&orig.restart_max_retry.to_string(), window, cx));
        }

        let ports: Vec<PortRow> = orig
            .ports
            .iter()
            .map(|p| {
                let hip = cx.new(|cx| InputState::new(window, cx).placeholder("0.0.0.0"));
                hip.update(cx, |s, cx| s.set_value(&p.host_ip, window, cx));
                let hp = cx.new(|cx| InputState::new(window, cx).placeholder(tr("宿主机端口", "Host port")));
                hp.update(cx, |s, cx| s.set_value(&p.host_port, window, cx));
                let cp = cx.new(|cx| InputState::new(window, cx).placeholder(tr("容器端口", "Container port")));
                cp.update(cx, |s, cx| s.set_value(&p.container_port, window, cx));
                PortRow { host_ip: hip, host_port: hp, container_port: cp, protocol: p.protocol.clone() }
            })
            .collect();

        let env_user: Vec<KvRow> = orig
            .env_user
            .iter()
            .map(|kv| {
                let k = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
                k.update(cx, |s, cx| s.set_value(&kv.key, window, cx));
                let v = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));
                v.update(cx, |s, cx| s.set_value(&kv.value, window, cx));
                KvRow { key: k, value: v }
            })
            .collect();

        let mounts: Vec<MountRow> = orig
            .mounts
            .iter()
            .map(|m| {
                let src = cx.new(|cx| InputState::new(window, cx).placeholder(if m.kind == "volume" { tr("卷名称", "Volume name") } else { "/host/path" }));
                src.update(cx, |s, cx| s.set_value(&m.source, window, cx));
                let dst = cx.new(|cx| InputState::new(window, cx).placeholder("/container/path"));
                dst.update(cx, |s, cx| s.set_value(&m.target, window, cx));
                MountRow { kind: m.kind.clone(), source: src, target: dst, read_only: m.read_only }
            })
            .collect();

        let net_custom_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("自定义网络名或 container:容器名", "Custom network or container:<name>")));
        let net_mode_key = if matches!(orig.network_mode.as_str(), "bridge" | "default" | "") {
            "bridge".to_string()
        } else if matches!(orig.network_mode.as_str(), "host" | "none") {
            orig.network_mode.clone()
        } else {
            net_custom_in.update(cx, |s, cx| s.set_value(&orig.network_mode, window, cx));
            "custom".to_string()
        };

        let cpu_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制", "Unlimited")));
        if let Some(c) = orig.cpu_limit {
            cpu_in.update(cx, |s, cx| s.set_value(&format!("{c}"), window, cx));
        }
        let mem_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制", "Unlimited")));
        if let Some(m) = orig.memory_mb {
            mem_in.update(cx, |s, cx| s.set_value(&m.to_string(), window, cx));
        }

        let labels_user: Vec<KvRow> = orig
            .labels_user
            .iter()
            .map(|kv| {
                let k = cx.new(|cx| InputState::new(window, cx).placeholder("label.key"));
                k.update(cx, |s, cx| s.set_value(&kv.key, window, cx));
                let v = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
                v.update(cx, |s, cx| s.set_value(&kv.value, window, cx));
                KvRow { key: k, value: v }
            })
            .collect();

        let init_upd = if self.dock.edit.creating {
            UpdateItem::default()
        } else {
            self.dock.ct.cfg.as_ref().map(|c| c.get(&orig.name)).unwrap_or_default()
        };
        let (auto_kind, auto_val) = AutoSchedKind::from_sched(init_upd.schedule);
        let auto_val_in = cx.new(|cx| InputState::new(window, cx).placeholder(auto_kind.placeholder()));
        auto_val_in.update(cx, |s, cx| s.set_value(&auto_val, window, cx));
        let ed = &mut self.dock.edit;
        ed.name_in = Some(name_in);
        ed.image_in = Some(image_in);
        ed.auto_update = init_upd.auto;
        ed.auto_update_orig = init_upd.auto;
        ed.auto_kind = auto_kind;
        ed.auto_val_in = Some(auto_val_in);
        ed.auto_sched_orig = init_upd.schedule;
        ed.auto_kind_open = false;
        ed.auto_update_dirty = false;
        ed.restart_name = orig.restart_name.clone();
        ed.restart_retry_in = Some(retry_in);
        ed.privileged = orig.privileged;
        ed.ports = ports;
        ed.env_user = env_user;
        ed.mounts = mounts;
        ed.network_mode = net_mode_key;
        ed.net_custom_in = Some(net_custom_in);
        ed.networks = orig.networks.clone();
        ed.cpu_in = Some(cpu_in);
        ed.mem_in = Some(mem_in);
        ed.labels_user = labels_user;
        ed.orig = Some(orig);
        ed.phase = EditPhase::Ready;
    }

    fn ct_edit_effective_net_mode(&self, cx: &App) -> String {
        let ed = &self.dock.edit;
        if ed.network_mode == "custom" {
            ed.net_custom_in
                .as_ref()
                .map(|i| i.read(cx).value().trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "bridge".to_string())
        } else {
            ed.network_mode.clone()
        }
    }

    fn ct_edit_collect_ports(&self, cx: &App) -> Vec<PortVal> {
        let mut out: Vec<PortVal> = self
            .dock
            .edit
            .ports
            .iter()
            .filter_map(|p| {
                let cport = p.container_port.read(cx).value().trim().to_string();
                if cport.is_empty() {
                    return None;
                }
                Some(PortVal {
                    host_ip: p.host_ip.read(cx).value().trim().to_string(),
                    host_port: p.host_port.read(cx).value().trim().to_string(),
                    container_port: cport,
                    protocol: p.protocol.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| (&a.container_port, &a.protocol, &a.host_port, &a.host_ip).cmp(&(&b.container_port, &b.protocol, &b.host_port, &b.host_ip)));
        out
    }

    fn ct_edit_collect_kv(rows: &[KvRow], cx: &App) -> Vec<KvVal> {
        rows.iter()
            .filter_map(|r| {
                let k = r.key.read(cx).value().trim().to_string();
                if k.is_empty() {
                    return None;
                }
                Some(KvVal { key: k, value: r.value.read(cx).value().to_string() })
            })
            .collect()
    }

    fn ct_edit_collect_mounts(&self, cx: &App) -> Vec<MountVal> {
        let mut out: Vec<MountVal> = self
            .dock
            .edit
            .mounts
            .iter()
            .filter_map(|m| {
                let src = m.source.read(cx).value().trim().to_string();
                let dst = m.target.read(cx).value().trim().to_string();
                if src.is_empty() || dst.is_empty() {
                    return None;
                }
                Some(MountVal { kind: m.kind.clone(), source: src, target: dst, read_only: m.read_only })
            })
            .collect();
        out.sort_by(|a, b| a.target.cmp(&b.target));
        out
    }

    fn ct_edit_diff(&self, cx: &App) -> DiffKind {
        let ed = &self.dock.edit;
        let Some(orig) = &ed.orig else { return DiffKind::NoChange };

        let name = ed.name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let image = ed.image_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let ports = self.ct_edit_collect_ports(cx);
        let env_user = Self::ct_edit_collect_kv(&ed.env_user, cx);
        let mounts = self.ct_edit_collect_mounts(cx);
        let labels_user = Self::ct_edit_collect_kv(&ed.labels_user, cx);
        let net_mode = self.ct_edit_effective_net_mode(cx);
        let orig_nm = if matches!(orig.network_mode.as_str(), "default" | "") { "bridge" } else { orig.network_mode.as_str() };

        let mut recreate = Vec::new();
        if ed.pull_latest {
            recreate.push(tr("拉取最新镜像", "pull latest image"));
        }
        if image != orig.image {
            recreate.push(tr("镜像", "image"));
        }
        if name != orig.name {
            recreate.push(tr("名称", "name"));
        }
        if ed.privileged != orig.privileged {
            recreate.push(tr("特权模式", "privileged mode"));
        }
        if ports != orig.ports {
            recreate.push(tr("端口", "ports"));
        }
        if kv_map(&env_user) != kv_map(&orig.env_user) {
            recreate.push(tr("环境变量", "environment"));
        }
        if mounts != orig.mounts {
            recreate.push(tr("挂载", "mounts"));
        }
        if net_mode != orig_nm {
            recreate.push(tr("网络模式", "network mode"));
        }
        if kv_map(&labels_user) != kv_map(&orig.labels_user) {
            recreate.push(tr("标签", "labels"));
        }
        if !recreate.is_empty() {
            return DiffKind::Recreate(recreate);
        }

        let mut hot = Vec::new();
        let retry: u64 = ed.restart_retry_in.as_ref().and_then(|i| i.read(cx).value().trim().parse().ok()).unwrap_or(0);
        if ed.restart_name != orig.restart_name || (ed.restart_name == "on-failure" && retry != orig.restart_max_retry) {
            hot.push(tr("重启策略", "restart policy"));
        }
        let cpu: Option<f64> = ed
            .cpu_in
            .as_ref()
            .and_then(|i| {
                let s = i.read(cx).value().trim().to_string();
                if s.is_empty() { None } else { s.parse::<f64>().ok().filter(|&v| v > 0.0).map(|v| (v * 100.0).round() / 100.0) }
            });
        let mem: Option<u64> = ed
            .mem_in
            .as_ref()
            .and_then(|i| {
                let s = i.read(cx).value().trim().to_string();
                if s.is_empty() { None } else { s.parse::<u64>().ok().filter(|&v| v > 0) }
            });
        if cpu != orig.cpu_limit {
            hot.push(tr("CPU 限制", "CPU limit"));
        }
        if mem != orig.memory_mb {
            hot.push(tr("内存限制", "memory limit"));
        }
        let shared = net_mode == "host" || net_mode == "none" || net_mode.starts_with("container:");
        if !shared {
            let mut cur_n = ed.networks.clone();
            cur_n.sort();
            cur_n.dedup();
            let mut orig_n = orig.networks.clone();
            orig_n.sort();
            orig_n.dedup();
            if cur_n != orig_n {
                hot.push(tr("连接网络", "networks"));
            }
        }
        let auto_sched_changed = ed.auto_update && self.ct_edit_parse_auto_sched(cx).ok() != Some(ed.auto_sched_orig);
        if ed.auto_update != ed.auto_update_orig || auto_sched_changed {
            hot.push(tr("自动更新", "auto-update"));
        }
        if !hot.is_empty() {
            DiffKind::HotUpdate(hot)
        } else {
            DiffKind::NoChange
        }
    }

    fn ct_edit_parse_auto_sched(&self, cx: &App) -> Result<UpdateSchedule, String> {
        let ed = &self.dock.edit;
        let raw = ed.auto_val_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        match ed.auto_kind {
            AutoSchedKind::Daily => {
                let (h, m) = crate::crontasks::parse_daily_time(&raw)?;
                Ok(UpdateSchedule::Daily { hour: h, minute: m })
            }
            AutoSchedKind::Hours => {
                let n: u32 = raw.parse().map_err(|_| tr("小时数需为 1 到 168 之间的整数", "Hours must be an integer between 1 and 168").to_string())?;
                if !(1..=168).contains(&n) {
                    return Err(tr("小时数需在 1 到 168 之间", "Hours must be between 1 and 168").into());
                }
                Ok(UpdateSchedule::EveryHours(n))
            }
            AutoSchedKind::Minutes => {
                let n: u32 = raw.parse().map_err(|_| tr("分钟数需为 1 到 1440 之间的整数", "Minutes must be an integer between 1 and 1440").to_string())?;
                if !(1..=1440).contains(&n) {
                    return Err(tr("分钟数需在 1 到 1440 之间", "Minutes must be between 1 and 1440").into());
                }
                Ok(UpdateSchedule::EveryMinutes(n))
            }
        }
    }

    fn ct_edit_submit(&mut self, cx: &mut Context<Self>) {
        if self.dock.edit.saving {
            return;
        }
        let Some(target) = self.dock.edit.open.clone() else { return };
        let Some(orig) = self.dock.edit.orig.clone() else { return };
        if orig.managed_by.is_some() {
            return;
        }

        let creating = self.dock.edit.creating;
        let diff = if creating { DiffKind::Recreate(vec![tr("新建", "create")]) } else { self.ct_edit_diff(cx) };
        let auto_next = self.dock.edit.auto_update;
        let auto_sched_parsed = if auto_next {
            match self.ct_edit_parse_auto_sched(cx) {
                Ok(s) => Some(s),
                Err(e) => {
                    self.dock.edit.save_err = Some(e);
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let auto_changed = if creating {
            auto_next
        } else {
            auto_next != self.dock.edit.auto_update_orig
                || (auto_next && auto_sched_parsed != Some(self.dock.edit.auto_sched_orig))
        };
        // 如果只修改了「自动更新」设置而没有改容器本身配置，直接保存 update.json 并关闭弹窗
        if !creating && matches!(&diff, DiffKind::HotUpdate(items) if items.len() == 1 && items[0] == tr("自动更新", "auto-update")) {
            let mut item = self.dock.ct.cfg.as_ref().map(|c| c.get(&target)).unwrap_or_default();
            item.auto = auto_next;
            if let Some(sched) = auto_sched_parsed {
                item.schedule = sched;
            }
            self.ct_save_upd_item(&target, item, cx);
            self.dock.edit = CtEditUi::default();
            cx.notify();
            return;
        }

        let name = self.dock.edit.name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let image = self.dock.edit.image_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        if name.is_empty() {
            self.dock.edit.save_err = Some(tr("容器名称不能为空", "Container name cannot be empty").into());
            cx.notify();
            return;
        }
        if image.is_empty() {
            self.dock.edit.save_err = Some(tr("目标镜像不能为空", "Target image cannot be empty").into());
            cx.notify();
            return;
        }

        let cpu_str = self.dock.edit.cpu_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let cpu_limit = if cpu_str.is_empty() {
            None
        } else {
            match cpu_str.parse::<f64>() {
                Ok(v) if v > 0.0 => Some((v * 100.0).round() / 100.0),
                _ => {
                    self.dock.edit.save_err = Some(tr("CPU 限制必须是大于 0 的数字（例如 0.5 或 2）", "CPU limit must be a number greater than 0 (e.g. 0.5 or 2)").into());
                    cx.notify();
                    return;
                }
            }
        };
        let mem_str = self.dock.edit.mem_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let memory_mb = if mem_str.is_empty() {
            None
        } else {
            match mem_str.parse::<u64>() {
                Ok(v) if v >= 4 => Some(v),
                _ => {
                    self.dock.edit.save_err = Some(tr("内存限制必须是 ≥ 4 的整数（单位 MB）", "Memory limit must be an integer ≥ 4 (in MB)").into());
                    cx.notify();
                    return;
                }
            }
        };

        let retry: u64 = self.dock.edit.restart_retry_in.as_ref().and_then(|i| i.read(cx).value().trim().parse().ok()).unwrap_or(0);
        let ports: Vec<Value> = self
            .ct_edit_collect_ports(cx)
            .into_iter()
            .map(|p| json!({"host_ip": p.host_ip, "host_port": p.host_port, "container_port": p.container_port, "protocol": p.protocol}))
            .collect();
        let env_user: Vec<Value> = Self::ct_edit_collect_kv(&self.dock.edit.env_user, cx)
            .into_iter()
            .map(|e| json!({"key": e.key, "value": e.value}))
            .collect();
        let mounts: Vec<Value> = self
            .ct_edit_collect_mounts(cx)
            .into_iter()
            .map(|m| json!({"kind": m.kind, "source": m.source, "target": m.target, "read_only": m.read_only}))
            .collect();
        let labels_user: Vec<Value> = Self::ct_edit_collect_kv(&self.dock.edit.labels_user, cx)
            .into_iter()
            .map(|l| json!({"key": l.key, "value": l.value}))
            .collect();
        let net_mode = self.ct_edit_effective_net_mode(cx);

        let payload = json!({
            "name": name,
            "image": image,
            "restart": {
                "name": self.dock.edit.restart_name,
                "max_retry": retry,
            },
            "privileged": self.dock.edit.privileged,
            "ports": ports,
            "env_user": env_user,
            "mounts": mounts,
            "network_mode": net_mode,
            "networks": self.dock.edit.networks,
            "cpu_limit": cpu_limit,
            "memory_mb": memory_mb,
            "labels_user": labels_user,
        });
        let b64 = b64_encode(payload.to_string().as_bytes());

        let mut flags = String::new();
        if self.dock.edit.pull_latest {
            flags.push_str(" --pull");
        }
        if creating {
            if !self.dock.edit.start_after_create {
                flags.push_str(" --no-start");
            }
        } else if self.dock.edit.prune_old {
            flags.push_str(" --prune-old");
        }

        if auto_changed {
            let mut item = self.dock.ct.cfg.as_ref().map(|c| c.get(&name)).unwrap_or_default();
            item.auto = auto_next;
            if let Some(sched) = auto_sched_parsed {
                item.schedule = sched;
            }
            self.ct_save_upd_item(&name, item, cx);
        }
        let Some(d) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref()) else {
            return;
        };
        let need_ipv6 = self.dock.edit.networks.iter().any(|n| n == crate::srvdata::IPV6_NET);
        let ensure_ipv6 = if need_ipv6 {
            format!("set -e\n{}\n", crate::srvdata::ensure_ipv6_net_script())
        } else {
            String::new()
        };
        let cmd = if creating {
            format!(
                "{ensure_ipv6}printf %s {b64} | base64 -d | {h} container create --spec -{flags}",
                b64 = quote(&b64),
                h = crate::srvdata::HELPER,
            )
        } else {
            format!(
                "{ensure_ipv6}printf %s {b64} | base64 -d | {h} container edit {target} --spec -{flags} --cache {cache}",
                b64 = quote(&b64),
                h = crate::srvdata::HELPER,
                target = quote(&target),
                cache = crate::srvdata::DOCKER_CHECK_CACHE,
            )
        };
        d.root_run_stream("ct:edit:apply", cmd, 1800);
        self.dock.edit.saving = true;
        self.dock.edit.save_err = None;
        cx.notify();
    }

    fn ct_edit_import_docker_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.dock.edit.save_err = Some(tr("剪贴板里没有文本内容", "Clipboard has no text content").into());
            cx.notify();
            return;
        };
        let avail = self.dock.edit.orig.as_ref().map(|o| o.available_networks.clone()).unwrap_or_else(|| vec!["bridge".into()]);
        match parse_docker_run(&text, avail) {
            Ok(parsed) => {
                let summary = if is_en() {
                    format!(
                        "Imported: image {}, {} port(s), {} env var(s), {} mount(s)",
                        parsed.image,
                        parsed.ports.len(),
                        parsed.env_user.len(),
                        parsed.mounts.len()
                    )
                } else {
                    format!(
                        "已导入：镜像 {}，{} 个端口，{} 个环境变量，{} 个挂载",
                        parsed.image,
                        parsed.ports.len(),
                        parsed.env_user.len(),
                        parsed.mounts.len()
                    )
                };
                self.ct_edit_populate(parsed, window, cx);
                self.dock.edit.save_err = None;
                self.dock.edit.import_tip = Some(summary);
            }
            Err(e) => {
                self.dock.edit.save_err = Some(e);
            }
        }
        cx.notify();
    }

    fn ct_edit_paste_env(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.dock.edit.save_err = Some(tr("剪贴板里没有文本内容", "Clipboard has no text content").into());
            cx.notify();
            return;
        };
        let mut added = 0usize;
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let t = t.strip_prefix("export ").map(str::trim).unwrap_or(t);
            let Some((k, v)) = t.split_once('=') else { continue };
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            let mut val = v.trim();
            if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2) || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2) {
                val = &val[1..val.len() - 1];
            }
            if let Some(existing) = self.dock.edit.env_user.iter().find(|r| r.key.read(cx).value().trim() == key) {
                existing.value.update(cx, |s, cx| s.set_value(val, window, cx));
            } else {
                let ke = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
                ke.update(cx, |s, cx| s.set_value(key, window, cx));
                let ve = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));
                ve.update(cx, |s, cx| s.set_value(val, window, cx));
                self.dock.edit.env_user.push(KvRow { key: ke, value: ve });
            }
            added += 1;
        }
        if added == 0 {
            self.dock.edit.save_err = Some(tr("未在剪贴板中识别到 KEY=VALUE 格式的环境变量", "No KEY=VALUE environment variables found in clipboard").into());
        } else {
            self.dock.edit.save_err = None;
        }
        cx.notify();
    }

    /// 渲染独立居中的「编辑容器」弹窗
    pub(crate) fn ct_edit_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let name = self.dock.edit.open.clone()?;
        let ed = &self.dock.edit;

        let (title, sub) = if ed.creating {
            if let Some(src) = &ed.clone_from {
                (
                    if is_en() { format!("Clone Container · {src}") } else { format!("复制容器 · {src}") },
                    tr("基于原容器配置创建新容器，修改名称或其他参数后保存", "Create a new container from the original config; edit the name or other settings and save").to_string(),
                )
            } else {
                (
                    tr("新建容器", "New Container").to_string(),
                    tr("填写镜像和配置创建新容器，也可从剪贴板导入 docker run 命令", "Fill in the image and settings, or import a docker run command from clipboard").to_string(),
                )
            }
        } else {
            let s = match &ed.orig {
                Some(o) => format!("{} · {}", if o.running { tr("运行中", "Running") } else { tr("已停止", "Stopped") }, o.image),
                None => tr("正在读取容器配置…", "Loading container config…").to_string(),
            };
            (if is_en() { format!("Edit Container · {name}") } else { format!("编辑容器 · {name}") }, s)
        };
        let head = crate::ui::form_head(title, sub, cx.listener(|this, _, _, cx| this.ct_edit_close(cx)));

        let body: AnyElement = match &ed.phase {
            EditPhase::Idle | EditPhase::Loading => div().h(px(BODY_H)).flex().items_center().justify_center().child(crate::ui::loading(tr("正在读取容器配置…", "Loading container config…"))).into_any_element(),
            EditPhase::Error(err) => div()
                .h(px(BODY_H))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .px(px(32.0))
                .child(icon(IconName::TriangleAlert, 24.0, c::danger()))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(tr("读取容器配置失败", "Failed to load container config")))
                .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(err.clone()))
                .into_any_element(),
            EditPhase::Ready => {
                let orig = ed.orig.as_ref().unwrap();
                if let Some(panel) = &orig.managed_by {
                    div()
                        .h(px(BODY_H))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .px(px(36.0))
                        .child(icon(IconName::Lock, 26.0, c::muted()))
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(if is_en() { format!("Managed by {panel} (read-only)") } else { format!("{panel} 托管容器（只读）") }))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("为避免和原面板状态冲突，Otter 不直接编辑由其他面板创建的容器。", "To avoid state conflicts, Otter does not directly edit containers created by other panels.")))
                        .into_any_element()
                } else {
                    let compose_banner = orig.compose_readable.then(|| {
                        let proj = orig.compose_project.clone();
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .mx(px(20.0))
                            .mt(px(12.0))
                            .px(px(12.0))
                            .py(px(8.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::warn().opacity(0.12))
                            .child(icon(IconName::TriangleAlert, 14.0, c::warn()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::secondary())
                                    .child(if is_en() { format!("This container belongs to Compose stack \"{proj}\"; recreating it will not update compose.yml") } else { format!("该容器属于 Compose 堆栈「{proj}」，直接重建不会同步修改 compose.yml") }),
                            )
                            .child(
                                crate::ui::form_link("ct-edit-go-compose", Some(IconName::Layers), tr("去编辑堆栈", "Edit Stack")).on_click(cx.listener(move |this, _, window, cx| {
                                    this.ct_edit_close(cx);
                                    this.comp_open(&proj, window, cx);
                                })),
                            )
                    });

                    // 左侧分组导航
                    let nav = div()
                        .w(px(NAV_W))
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .p(px(12.0))
                        .border_r_1()
                        .border_color(c::line())
                        .children(CtEditTab::ALL.iter().enumerate().map(|(idx, &tab)| {
                            let active = ed.tab == tab;
                            let count: Option<usize> = match tab {
                                CtEditTab::Ports if !ed.ports.is_empty() => Some(ed.ports.len()),
                                CtEditTab::Env if !ed.env_user.is_empty() => Some(ed.env_user.len()),
                                CtEditTab::Mounts if !ed.mounts.is_empty() => Some(ed.mounts.len()),
                                CtEditTab::Network if !ed.networks.is_empty() => Some(ed.networks.len()),
                                CtEditTab::Resources if !ed.labels_user.is_empty() => Some(ed.labels_user.len()),
                                _ => None,
                            };
                            div()
                                .id(("ct-ed-nav", idx))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .h(px(34.0))
                                .px(px(10.0))
                                .rounded(px(t::RADIUS_MD))
                                .cursor_pointer()
                                .when(active, |d| d.bg(c::accent_soft()).text_color(c::accent()).font_weight(FontWeight::SEMIBOLD))
                                .when(!active, |d| d.text_color(c::secondary()).hover(|s| s.bg(c::hover())))
                                .child(icon(tab.icon(), 14.0, if active { c::accent() } else { c::muted() }))
                                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).child(tab.label()))
                                .children(count.map(|n| {
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(if active { c::accent() } else { c::ghost() })
                                        .child(n.to_string())
                                }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.edit.tab = tab;
                                    this.dock.edit.restart_open = false;
                                    this.dock.edit.net_mode_open = false;
                                    this.dock.edit.add_net_open = false;
                                    cx.notify();
                                }))
                        }));

                    let content = match ed.tab {
                        CtEditTab::Image => self.ct_edit_tab_image(&name, orig, cx),
                        CtEditTab::General => self.ct_edit_tab_general(cx),
                        CtEditTab::Ports => self.ct_edit_tab_ports(cx),
                        CtEditTab::Env => self.ct_edit_tab_env(orig, cx),
                        CtEditTab::Mounts => self.ct_edit_tab_mounts(cx),
                        CtEditTab::Network => self.ct_edit_tab_network(orig, cx),
                        CtEditTab::Resources => self.ct_edit_tab_resources(cx),
                    };

                    div()
                        .flex()
                        .flex_col()
                        .children(compose_banner)
                        .child(
                            div()
                                .h(px(BODY_H))
                                .flex()
                                .flex_row()
                                .min_h_0()
                                .child(nav)
                                .child(div().id("ct-edit-scroll").flex_1().min_w_0().min_h_0().overflow_y_scroll().child(content)),
                        )
                        .into_any_element()
                }
            }
        };

        let ready = matches!(ed.phase, EditPhase::Ready) && ed.orig.as_ref().is_some_and(|o| o.managed_by.is_none());
        let diff = if ready && !ed.creating { self.ct_edit_diff(cx) } else { DiffKind::NoChange };
        let (foot_left, btn_label, can_submit) = if let Some(err) = &ed.save_err {
            (Some((SharedString::from(err.clone()), c::danger())), if ed.creating { tr("重试创建", "Retry Create") } else { tr("重试保存", "Retry Save") }, ready)
        } else if !ready {
            (None, if ed.creating { tr("创建容器", "Create") } else { tr("保存", "Save") }, false)
        } else if ed.creating {
            let has_name = ed.name_in.as_ref().is_some_and(|i| !i.read(cx).value().trim().is_empty());
            let has_img = ed.image_in.as_ref().is_some_and(|i| !i.read(cx).value().trim().is_empty());
            let ok = has_name && has_img;
            let lbl = if ed.start_after_create { tr("创建并启动", "Create & Start") } else { tr("创建容器", "Create") };
            let tip = if let Some(t) = &ed.import_tip {
                (SharedString::from(t.clone()), c::online())
            } else if !has_img {
                (SharedString::from(tr("请先填写目标镜像（例如 nginx:alpine）", "Enter a target image first (e.g. nginx:alpine)")), c::ghost())
            } else if !has_name {
                (SharedString::from(tr("请填写容器名称（在「常规」分组中）", "Enter a container name (in the General tab)")), c::ghost())
            } else {
                (SharedString::from(tr("本地缺少镜像时会自动拉取", "Image will be pulled automatically if not present locally")), c::ghost())
            };
            (Some(tip), lbl, ok)
        } else {
            let sep = if is_en() { ", " } else { "、" };
            match &diff {
                DiffKind::NoChange => (Some((SharedString::from(tr("修改配置后即可保存，热更新项不会中断容器运行", "Modify settings to save; hot-update fields apply without downtime")), c::ghost())), tr("保存", "Save"), false),
                DiffKind::HotUpdate(items) => (
                    Some((SharedString::from(if is_en() { format!("Only {} changed — will hot-update without downtime", items.join(sep)) } else { format!("仅修改 {}，将不停机热更新", items.join(sep)) }), c::online())),
                    tr("保存（热更新）", "Save (Hot Update)"),
                    true,
                ),
                DiffKind::Recreate(items) => (
                    Some((SharedString::from(if is_en() { format!("{} changed — container will be recreated (auto-rollback on failure)", items.join(sep)) } else { format!("修改了 {}，保存时将重建容器（失败自动回滚）", items.join(sep)) }), c::accent())),
                    tr("保存并重建", "Save & Recreate"),
                    true,
                ),
            }
        };

        let stream_prog = if ed.saving {
            self.workspace
                .active
                .and_then(|i| self.workspace.tabs.get(i))
                .and_then(|t| t.docker.as_ref())
                .and_then(|d| d.stream_progress("ct:edit:apply"))
        } else {
            None
        };

        let cancel = crate::node_form::ctl_btn("ct-edit-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| this.ct_edit_close(cx)));
        let busy_txt = ed.saving.then(|| {
            if let Some(sp) = &stream_prog
                && let Some(p) = &sp.pull
            {
                let pct = if p.phase == "downloading" && p.dl_tot > 0 {
                    Some(((p.dl_cur as f64 / p.dl_tot as f64) * 100.0).clamp(0.0, 100.0).round() as u32)
                } else if p.phase == "extracting" && p.ext_tot > 0 {
                    Some(((p.ext_cur as f64 / p.ext_tot as f64) * 100.0).clamp(0.0, 100.0).round() as u32)
                } else if p.total_layers > 0 {
                    Some(((p.done_layers as f64 / p.total_layers as f64) * 100.0).clamp(0.0, 100.0).round() as u32)
                } else {
                    None
                };
                if p.phase == "extracting" {
                    return SharedString::from(match pct {
                        Some(v) => if is_en() { format!("Extracting {v}%") } else { format!("解压中 {v}%") },
                        None => tr("解压镜像…", "Extracting…").to_string(),
                    });
                }
                if p.phase != "done" {
                    return SharedString::from(match pct {
                        Some(v) => if is_en() { format!("Pulling {v}%") } else { format!("拉取中 {v}%") },
                        None => tr("拉取镜像…", "Pulling…").to_string(),
                    });
                }
            }
            SharedString::from(if ed.creating {
                tr("正在创建…", "Creating…")
            } else if matches!(diff, DiffKind::HotUpdate(_)) {
                tr("正在热更新…", "Hot-updating…")
            } else {
                tr("正在重建…", "Recreating…")
            })
        });
        let submit = crate::ui::pri_btn("ct-edit-save", btn_label, can_submit, busy_txt).on_click(cx.listener(|this, _, _, cx| this.ct_edit_submit(cx)));
        let footer = crate::ui::form_foot(foot_left, [cancel.into_any_element(), submit.into_any_element()]);

        let mut modal_children: Vec<AnyElement> = vec![head.into_any_element(), body];
        if ed.saving {
            modal_children.push(render_ct_edit_progress(stream_prog.as_ref(), ed.creating, ed.pull_latest).into_any_element());
        }
        modal_children.push(footer.into_any_element());

        Some(crate::ui::modal(
            "ct-edit-dialog",
            DLG_W,
            cx.listener(|this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    this.ct_edit_close(cx);
                    cx.stop_propagation();
                }
            }),
            modal_children,
        ))
    }

    // ---- 7 个分组表单 ----

    fn ct_edit_tab_image(&self, name: &str, orig: &EditOrig, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, button_busy, form_body, form_check, form_field, form_link, select_sized, text_field};
        let ed = &self.dock.edit;
        let checking = self.dock.ct.checking.as_deref().is_some_and(|w| w == "all" || w == name);
        let check_info = self.dock.ct.checks.get(name).map(|r| r.info.clone());
        let (st_label, st_color) = match &check_info {
            Some(CheckInfo::Update { local, remote }) => (if is_en() { format!("Update available ({local} → {remote})") } else { format!("发现新版本（{local} → {remote}）") }, c::accent()),
            Some(CheckInfo::Latest(d)) => (if is_en() { format!("Up to date ({d})") } else { format!("已是最新（{d}）") }, c::online()),
            Some(CheckInfo::Skip(why)) => (if is_en() { format!("Skipped ({why})") } else { format!("已跳过（{why}）") }, c::muted()),
            Some(CheckInfo::Fail(why)) => (if is_en() { format!("Check failed: {why}") } else { format!("检查失败：{why}") }, c::danger()),
            None => (tr("尚未检查远端镜像", "Remote image not checked yet").to_string(), c::ghost()),
        };
        let n_chk = name.to_string();
        let check_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(t::RADIUS_MD))
            .bg(c::field())
            .border_1()
            .border_color(c::field_border())
            .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(st_color).child(st_label))
            .child(
                button_busy("ct-ed-check", IconName::RefreshCw, if checking { tr("检查中…", "Checking…") } else { tr("检查更新", "Check Updates") }, checking).on_click(cx.listener(move |this, _, _, cx| {
                    this.ct_check_one(&n_chk, cx);
                })),
            );

        let pinned = orig.image.contains("@sha256:");

        let mut body = form_body();
        if ed.creating {
            let import_bar = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::field_border())
                .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(tr("复制一段 docker run 命令后可一键解析填入所有分组", "Copy a docker run command to auto-fill all tabs")))
                .child(form_link("ct-ed-import-run", Some(IconName::Clipboard), tr("从剪贴板导入 docker run", "Import docker run from Clipboard")).on_click(cx.listener(|this, _, window, cx| {
                    this.ct_edit_import_docker_run(window, cx);
                })));
            body = body.child(import_bar);
        } else {
            body = body.child(form_field(tr("远端镜像检测", "Remote Image Check")).note(tr("仅比对摘要，不拉取镜像层", "Compares digests only without pulling layers")).child(check_row));
        }

        if let Some(inp) = &ed.image_in {
            body = body.child(
                form_field(tr("目标镜像", "Target Image"))
                    .required()
                    .hint(if ed.creating {
                        tr("例如 nginx:alpine、redis:7-alpine 或 ghcr.io/org/app:latest", "e.g. nginx:alpine, redis:7-alpine, or ghcr.io/org/app:latest")
                    } else {
                        tr("修改标签可切换版本；保持原镜像并勾选下方「拉取最新镜像」即可一键升级", "Change the tag to switch versions, or keep the image and check \"Pull latest image\" below to upgrade")
                    })
                    .child(text_field(inp).mono(true)),
            );
        }

        body = body.child(
            form_check(
                "ct-ed-pull",
                ed.pull_latest,
                if ed.creating { tr("创建前强制拉取最新镜像", "Force pull latest image before creating") } else { tr("保存时拉取最新镜像", "Pull latest image on save") },
                if ed.creating {
                    tr("本地没有该镜像时默认会自动拉取；勾选后即使本地已有也会重新拉取", "Missing images are pulled automatically; check to re-pull even if already present locally")
                } else {
                    tr("勾选后即使未改标签也会执行 docker pull 并重建容器", "Runs docker pull and recreates the container even if the tag is unchanged")
                },
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.edit.pull_latest = !this.dock.edit.pull_latest;
                cx.notify();
            })),
        );
        if !ed.creating {
            body = body.child(
                form_check(
                    "ct-ed-prune",
                    ed.prune_old,
                    tr("重建后清理旧镜像", "Remove old image after recreate"),
                    tr("仅当旧镜像不再被任何容器使用时删除", "Deleted only if unused by any other container"),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.edit.prune_old = !this.dock.edit.prune_old;
                    cx.notify();
                })),
            );
        }
        let kind_idx = AutoSchedKind::ALL.iter().position(|k| *k == ed.auto_kind).unwrap_or(0);
        let kind_items: Vec<MenuItem> = AutoSchedKind::ALL.iter().map(|k| MenuItem::new(k.label())).collect();
        let (ie1, ie2, ie3) = (cx.entity(), cx.entity(), cx.entity());
        let kind_sel = select_sized(
            FIELD_H,
            "ct-ed-auto-kind",
            IconName::Clock,
            kind_items,
            kind_idx,
            ed.auto_kind_open,
            move |_, cx| {
                ie1.update(cx, |this, cx| {
                    this.dock.edit.auto_kind_open = !this.dock.edit.auto_kind_open;
                    cx.notify();
                });
            },
            move |i, window, cx| {
                if let Some(&kind) = AutoSchedKind::ALL.get(i) {
                    ie2.update(cx, |this, cx| {
                        let changed = this.dock.edit.auto_kind != kind;
                        this.dock.edit.auto_kind = kind;
                        if changed && let Some(inp) = this.dock.edit.auto_val_in.clone() {
                            inp.update(cx, |s, cx| {
                                s.set_value(kind.default_input(), window, cx);
                                s.set_placeholder(kind.placeholder(), window, cx);
                            });
                        }
                        this.dock.edit.auto_update_dirty = true;
                        this.dock.edit.auto_kind_open = false;
                        cx.notify();
                    });
                }
            },
            move |_, cx| {
                ie3.update(cx, |this, cx| {
                    this.dock.edit.auto_kind_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let mut auto_box = div().flex().flex_col().gap(px(10.0)).child(
            form_check(
                "ct-ed-auto",
                ed.auto_update,
                tr("自动更新此容器", "Auto-update this container"),
                if pinned {
                    tr("镜像已锁定 @sha256 摘要，自动更新会自动跳过", "Image is pinned to a @sha256 digest; auto-update will skip it")
                } else {
                    tr("按此容器的更新频率检查远端摘要，有新版才拉取并重建（带回滚）", "Checks remote digest on schedule; pulls and recreates with rollback only when updated")
                },
            )
            .when(!pinned, |d| {
                d.on_click(cx.listener(|this, _, _, cx| {
                    this.dock.edit.auto_update = !this.dock.edit.auto_update;
                    if !this.dock.edit.auto_update {
                        this.dock.edit.auto_kind_open = false;
                    }
                    this.dock.edit.auto_update_dirty = true;
                    cx.notify();
                }))
            }),
        );
        if ed.auto_update && !pinned {
            let val_field = ed.auto_val_in.as_ref().map(|inp| {
                let mut tf = text_field(inp).mono(true);
                if let Some(unit) = ed.auto_kind.suffix() {
                    tf = tf.suffix(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(unit));
                }
                div().w(px(130.0)).child(tf)
            });
            let row_label = match ed.auto_kind {
                AutoSchedKind::Daily => tr("检查与更新频率（服务器本地时间）", "Check & update schedule (server local time)"),
                AutoSchedKind::Hours | AutoSchedKind::Minutes => tr("检查与更新频率", "Check & update schedule"),
            };
            let tz_hint = (ed.auto_kind == AutoSchedKind::Daily).then(|| ed.server_clock.as_ref()).flatten().map(|clk| {
                let text = if clk.tz_label.is_empty() {
                    if is_en() { format!("Server now: {}", clk.hhmm) } else { format!("服务器当前时间 {}", clk.hhmm) }
                } else if clk.differs_from_local {
                    if is_en() {
                        format!("Server now: {} · {} (differs from local timezone)", clk.hhmm, clk.tz_label)
                    } else {
                        format!("服务器当前 {} · {}（与本机时区不同）", clk.hhmm, clk.tz_label)
                    }
                } else if is_en() {
                    format!("Server now: {} · {}", clk.hhmm, clk.tz_label)
                } else {
                    format!("服务器当前 {} · {}", clk.hhmm, clk.tz_label)
                };
                let color = if clk.differs_from_local { c::warn() } else { c::ghost() };
                div().text_size(px(t::TYPE_MICRO)).text_color(color).child(text)
            });
            auto_box = auto_box.child(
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
                            .gap(px(2.0))
                            .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(row_label))
                            .children(tz_hint),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().w(px(136.0)).child(kind_sel))
                            .children(val_field),
                    ),
            );
        }

        body = body
            .child(div().h(px(1.0)).bg(c::line()))
            .child(
                form_field(tr("自动更新", "Auto-Update"))
                    .note(tr("由固定每分钟的系统调度任务按各容器频率分别触发", "Triggered per container schedule by a minute-interval system cron job"))
                    .child(auto_box),
            );
        body
    }

    fn ct_edit_tab_general(&self, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_body, form_check, form_field, form_pair, select_sized, text_field};
        let ed = &self.dock.edit;
        let r_idx = RESTART_KEYS.iter().position(|k| *k == ed.restart_name).unwrap_or(0);
        let r_items: Vec<MenuItem> = RESTART_KEYS.iter().map(|k| MenuItem::new(restart_opt_label(k))).collect();
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let restart_sel = select_sized(
            FIELD_H,
            "ct-ed-restart",
            IconName::RotateCw,
            r_items,
            r_idx,
            ed.restart_open,
            move |_, cx| {
                e1.update(cx, |this, cx| {
                    this.dock.edit.restart_open = !this.dock.edit.restart_open;
                    cx.notify();
                });
            },
            move |i, _, cx| {
                e2.update(cx, |this, cx| {
                    if let Some(&k) = RESTART_KEYS.get(i) {
                        this.dock.edit.restart_name = k.to_string();
                    }
                    this.dock.edit.restart_open = false;
                    cx.notify();
                });
            },
            move |_, cx| {
                e3.update(cx, |this, cx| {
                    this.dock.edit.restart_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let mut body = form_body();
        if let Some(inp) = &ed.name_in {
            body = body.child(
                form_field(tr("容器名称", "Container Name"))
                    .required()
                    .hint(if ed.creating { tr("容器唯一名称，例如 my-app", "Unique container name, e.g. my-app") } else { tr("修改名称会重建容器", "Renaming will recreate the container") })
                    .child(text_field(inp).mono(true)),
            );
        }
        if ed.creating {
            body = body.child(
                form_check(
                    "ct-ed-autostart",
                    ed.start_after_create,
                    tr("创建后立即启动容器", "Start container immediately after creation"),
                    tr("取消勾选则仅创建容器但不启动", "Uncheck to create the container without starting it"),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.edit.start_after_create = !this.dock.edit.start_after_create;
                    cx.notify();
                })),
            );
        }
        let restart_field = form_field(tr("重启策略", "Restart Policy")).note(tr("支持热更新", "Hot-updatable")).child(restart_sel);
        if ed.restart_name == "on-failure" {
            if let Some(retry_in) = &ed.restart_retry_in {
                body = body.child(form_pair(restart_field, form_field(tr("最大重试次数", "Max Retries")).note(tr("0 为不限", "0 for unlimited")).child(text_field(retry_in).mono(true))));
            }
        } else {
            body = body.child(restart_field);
        }

        body = body.child(
            form_check(
                "ct-ed-priv",
                ed.privileged,
                tr("特权模式（Privileged）", "Privileged Mode"),
                tr("授予容器接近宿主机的完整内核权限，仅在确实需要时开启（修改会重建容器）", "Grants near-full host kernel privileges; enable only when necessary (changing recreates container)"),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.edit.privileged = !this.dock.edit.privileged;
                cx.notify();
            })),
        );
        body
    }

    fn ct_edit_tab_ports(&self, cx: &mut Context<Self>) -> Div {
        use crate::ui::{form_body, form_field, form_link, text_field};
        let ed = &self.dock.edit;
        let add = form_link("ct-ed-add-port", Some(IconName::Plus), tr("添加端口", "Add Port")).on_click(cx.listener(|this, _, window, cx| {
            let hip = cx.new(|cx| InputState::new(window, cx).placeholder("0.0.0.0"));
            let hp = cx.new(|cx| InputState::new(window, cx).placeholder("8080"));
            let cp = cx.new(|cx| InputState::new(window, cx).placeholder("80"));
            this.dock.edit.ports.push(PortRow { host_ip: hip, host_port: hp, container_port: cp, protocol: "tcp".into() });
            cx.notify();
        }));

        let list: AnyElement = if ed.ports.is_empty() {
            div().py(px(12.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("暂未配置端口映射，点击右上角「添加端口」新增", "No port mappings configured. Click \"Add Port\" above to add one.")).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child(div().w(px(130.0)).child(tr("宿主机 IP（可空）", "Host IP (optional)")))
                        .child(div().flex_1().child(tr("宿主机端口", "Host Port")))
                        .child(div().flex_1().child(tr("容器端口", "Container Port")))
                        .child(div().w(px(62.0)).child(tr("协议", "Proto")))
                        .child(div().w(px(28.0))),
                )
                .children(ed.ports.iter().enumerate().map(|(i, p)| {
                    let is_udp = p.protocol == "udp";
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(text_field(&p.host_ip).mono(true).w(px(130.0)))
                        .child(text_field(&p.host_port).mono(true).flex_1())
                        .child(text_field(&p.container_port).mono(true).flex_1())
                        .child(
                            div()
                                .id(("ct-ed-proto", i))
                                .w(px(62.0))
                                .h(px(crate::ui::FIELD_H))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(t::RADIUS_MD))
                                .bg(c::field())
                                .border_1()
                                .border_color(c::field_border())
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CONTROL))
                                .font_family(MONO)
                                .text_color(c::secondary())
                                .hover(|s| s.border_color(c::accent()))
                                .child(if is_udp { "UDP" } else { "TCP" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this.dock.edit.ports.get_mut(i) {
                                        row.protocol = if row.protocol == "udp" { "tcp".into() } else { "udp".into() };
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            super::dockerpages::icon_btn(("ct-ed-del-port", i), IconName::Trash, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                if i < this.dock.edit.ports.len() {
                                    this.dock.edit.ports.remove(i);
                                    cx.notify();
                                }
                            })),
                        )
                }))
                .into_any_element()
        };

        form_body().child(
            form_field(tr("端口映射", "Port Mappings"))
                .note(tr("宿主机端口留空则由 Docker 随机分配", "Leave host port empty for random assignment by Docker"))
                .action(add)
                .child(list),
        )
    }

    fn ct_edit_tab_env(&self, orig: &EditOrig, cx: &mut Context<Self>) -> Div {
        use crate::ui::{form_body, form_field, form_link, form_more, text_field};
        let ed = &self.dock.edit;
        let actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(14.0))
            .child(form_link("ct-ed-paste-env", Some(IconName::Clipboard), tr("从剪贴板导入 .env", "Import .env from Clipboard")).on_click(cx.listener(|this, _, window, cx| {
                this.ct_edit_paste_env(window, cx);
            })))
            .child(form_link("ct-ed-add-env", Some(IconName::Plus), tr("添加变量", "Add Variable")).on_click(cx.listener(|this, _, window, cx| {
                let k = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
                let v = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));
                this.dock.edit.env_user.push(KvRow { key: k, value: v });
                cx.notify();
            })));

        let list: AnyElement = if ed.env_user.is_empty() {
            div().py(px(12.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("未设置自定义环境变量（镜像内置默认值已自动继承）", "No custom environment variables (image defaults are inherited automatically)")).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .children(ed.env_user.iter().enumerate().map(|(i, row)| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(text_field(&row.key).mono(true).w(px(210.0)))
                        .child(text_field(&row.value).mono(true).flex_1())
                        .child(
                            super::dockerpages::icon_btn(("ct-ed-del-env", i), IconName::Trash, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                if i < this.dock.edit.env_user.len() {
                                    this.dock.edit.env_user.remove(i);
                                    cx.notify();
                                }
                            })),
                        )
                }))
                .into_any_element()
        };

        let mut body = form_body().child(
            form_field(tr("自定义环境变量", "Custom Environment Variables"))
                .note(tr("仅显示相对镜像默认新增或覆盖的变量", "Shows only variables added or overridden relative to image defaults"))
                .action(actions)
                .child(list),
        );

        if !orig.env_image.is_empty() {
            body = body.child(
                form_more(
                    "ct-ed-img-env-more",
                    ed.env_img_open,
                    if is_en() { format!("Image built-in variables ({})", orig.env_image.len()) } else { format!("镜像内置变量（{}）", orig.env_image.len()) },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.edit.env_img_open = !this.dock.edit.env_img_open;
                    cx.notify();
                })),
            );
            if ed.env_img_open {
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .p(px(12.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::field_border())
                        .children(orig.env_image.iter().enumerate().map(|(idx, kv)| {
                            let k_copy = kv.key.clone();
                            let v_copy = kv.value.clone();
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(t::TYPE_CAPTION))
                                .child(div().w(px(190.0)).truncate().font_family(MONO).text_color(c::secondary()).child(kv.key.clone()))
                                .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_color(c::ghost()).child(kv.value.clone()))
                                .child(form_link(("ct-ed-ovr-env", idx), None, tr("覆盖", "Override")).on_click(cx.listener(move |this, _, window, cx| {
                                    if !this.dock.edit.env_user.iter().any(|r| r.key.read(cx).value().trim() == k_copy) {
                                        let ke = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
                                        ke.update(cx, |s, cx| s.set_value(&k_copy, window, cx));
                                        let ve = cx.new(|cx| InputState::new(window, cx).placeholder("VALUE"));
                                        ve.update(cx, |s, cx| s.set_value(&v_copy, window, cx));
                                        this.dock.edit.env_user.push(KvRow { key: ke, value: ve });
                                        cx.notify();
                                    }
                                })))
                        })),
                );
            }
        }
        body
    }

    fn ct_edit_tab_mounts(&self, cx: &mut Context<Self>) -> Div {
        use crate::ui::{form_body, form_field, form_link, text_field};
        let ed = &self.dock.edit;
        let add = form_link("ct-ed-add-mnt", Some(IconName::Plus), tr("添加挂载", "Add Mount")).on_click(cx.listener(|this, _, window, cx| {
            let src = cx.new(|cx| InputState::new(window, cx).placeholder("/host/path"));
            let dst = cx.new(|cx| InputState::new(window, cx).placeholder("/container/path"));
            this.dock.edit.mounts.push(MountRow { kind: "bind".into(), source: src, target: dst, read_only: false });
            cx.notify();
        }));

        let list: AnyElement = if ed.mounts.is_empty() {
            div().py(px(12.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("暂未配置存储挂载（匿名卷会在重建时自动保留）", "No mounts configured (anonymous volumes are preserved on recreate)")).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child(div().w(px(64.0)).child(tr("类型", "Type")))
                        .child(div().flex_1().child(tr("宿主机路径 / 卷名", "Host Path / Volume")))
                        .child(div().flex_1().child(tr("容器内路径", "Container Path")))
                        .child(div().w(px(48.0)).child(tr("权限", "Mode")))
                        .child(div().w(px(28.0))),
                )
                .children(ed.mounts.iter().enumerate().map(|(i, m)| {
                    let is_vol = m.kind == "volume";
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id(("ct-ed-mkind", i))
                                .w(px(64.0))
                                .h(px(crate::ui::FIELD_H))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(t::RADIUS_MD))
                                .bg(c::field())
                                .border_1()
                                .border_color(c::field_border())
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::secondary())
                                .hover(|s| s.border_color(c::accent()))
                                .child(if is_vol { tr("存储卷", "Volume") } else { tr("绑定", "Bind") })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this.dock.edit.mounts.get_mut(i) {
                                        row.kind = if row.kind == "volume" { "bind".into() } else { "volume".into() };
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(text_field(&m.source).mono(true).flex_1())
                        .child(text_field(&m.target).mono(true).flex_1())
                        .child(
                            div()
                                .id(("ct-ed-mro", i))
                                .w(px(48.0))
                                .h(px(crate::ui::FIELD_H))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(t::RADIUS_MD))
                                .bg(if m.read_only { c::accent_soft() } else { c::field() })
                                .border_1()
                                .border_color(if m.read_only { c::accent() } else { c::field_border() })
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(if m.read_only { c::accent() } else { c::secondary() })
                                .child(if m.read_only { tr("只读", "RO") } else { tr("读写", "RW") })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(row) = this.dock.edit.mounts.get_mut(i) {
                                        row.read_only = !row.read_only;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            super::dockerpages::icon_btn(("ct-ed-del-mnt", i), IconName::Trash, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                if i < this.dock.edit.mounts.len() {
                                    this.dock.edit.mounts.remove(i);
                                    cx.notify();
                                }
                            })),
                        )
                }))
                .into_any_element()
        };

        form_body().child(
            form_field(tr("目录与存储卷挂载", "Bind Mounts & Volumes"))
                .note(tr("点击「绑定/存储卷」和「读写/只读」可切换", "Click Bind/Volume or RW/RO to toggle"))
                .action(add)
                .child(list),
        )
    }

    fn ct_edit_tab_network(&self, orig: &EditOrig, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_body, form_field, select_sized, text_field};
        let ed = &self.dock.edit;
        let nm_idx = NET_MODE_KEYS.iter().position(|k| *k == ed.network_mode).unwrap_or(0);
        let nm_items: Vec<MenuItem> = NET_MODE_KEYS.iter().map(|k| MenuItem::new(net_mode_label(k))).collect();
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let nm_sel = select_sized(
            FIELD_H,
            "ct-ed-netmode",
            IconName::Network,
            nm_items,
            nm_idx,
            ed.net_mode_open,
            move |_, cx| {
                e1.update(cx, |this, cx| {
                    this.dock.edit.net_mode_open = !this.dock.edit.net_mode_open;
                    cx.notify();
                });
            },
            move |i, _, cx| {
                e2.update(cx, |this, cx| {
                    if let Some(&k) = NET_MODE_KEYS.get(i) {
                        this.dock.edit.network_mode = k.to_string();
                    }
                    this.dock.edit.net_mode_open = false;
                    cx.notify();
                });
            },
            move |_, cx| {
                e3.update(cx, |this, cx| {
                    this.dock.edit.net_mode_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let mut body = form_body().child(form_field(tr("网络模式", "Network Mode")).hint(tr("修改网络模式会重建容器", "Changing network mode recreates the container")).child(nm_sel));
        if ed.network_mode == "custom" {
            if let Some(inp) = &ed.net_custom_in {
                body = body.child(form_field(tr("自定义网络 / 共享容器", "Custom Network / Shared Container")).hint(tr("填写网络名称，或填 container:<容器名> 与其他容器共享网络命名空间", "Enter a network name, or container:<name> to share another container's network namespace")).child(text_field(inp).mono(true)));
            }
        }

        let eff_nm = self.ct_edit_effective_net_mode(cx);
        let shared = eff_nm == "host" || eff_nm == "none" || eff_nm.starts_with("container:");
        if !shared {
            let ipv6_on = ed.networks.iter().any(|n| n == crate::srvdata::IPV6_NET);
            body = body.child(
                crate::ui::form_check(
                    "ct-ed-ipv6",
                    ipv6_on,
                    tr("启用 IPv6 出网", "Enable IPv6 Egress"),
                    tr("自动接入 otter-ipv6 双栈网络并保障 NAT66，容器内可直接发起 IPv6 请求（支持不停机热更新）", "Attaches to the otter-ipv6 dual-stack network with NAT66 so the container can make outbound IPv6 requests (hot-updatable)"),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    let net = crate::srvdata::IPV6_NET;
                    if let Some(pos) = this.dock.edit.networks.iter().position(|n| n == net) {
                        this.dock.edit.networks.remove(pos);
                    } else {
                        this.dock.edit.networks.push(net.to_string());
                    }
                    cx.notify();
                })),
            );

            let candidates: Vec<String> = orig
                .available_networks
                .iter()
                .filter(|n| !matches!(n.as_str(), "host" | "none") && n.as_str() != crate::srvdata::IPV6_NET && !ed.networks.contains(n))
                .cloned()
                .collect();

            let chips = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .children(ed.networks.iter().enumerate().map(|(i, n)| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::field_border())
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_family(MONO).text_color(c::text()).child(n.clone()))
                        .child(
                            div()
                                .id(("ct-ed-rm-net", i))
                                .cursor_pointer()
                                .child(icon(IconName::X, 12.0, c::ghost()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if i < this.dock.edit.networks.len() {
                                        this.dock.edit.networks.remove(i);
                                        cx.notify();
                                    }
                                })),
                        )
                }));

            let add_sel: Option<AnyElement> = (!candidates.is_empty()).then(|| {
                let items: Vec<MenuItem> = candidates.iter().map(|n| MenuItem::new(n.clone())).collect();
                let cand_clone = candidates.clone();
                let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                select_sized(
                    FIELD_H,
                    "ct-ed-add-net",
                    IconName::Plus,
                    items,
                    0,
                    ed.add_net_open,
                    move |_, cx| {
                        e1.update(cx, |this, cx| {
                            this.dock.edit.add_net_open = !this.dock.edit.add_net_open;
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        let cand = cand_clone.clone();
                        e2.update(cx, |this, cx| {
                            if let Some(net) = cand.get(i) {
                                if !this.dock.edit.networks.contains(net) {
                                    this.dock.edit.networks.push(net.clone());
                                }
                            }
                            this.dock.edit.add_net_open = false;
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        e3.update(cx, |this, cx| {
                            this.dock.edit.add_net_open = false;
                            cx.notify();
                        });
                    },
                    None,
                )
                .into_any_element()
            });

            body = body.child(
                form_field(tr("已连接网络", "Connected Networks"))
                    .note(tr("仅增删网络时支持不停机热更新", "Adding or removing networks only supports hot update without downtime"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(chips)
                            .children(add_sel),
                    ),
            );
        }
        body
    }

    fn ct_edit_tab_resources(&self, cx: &mut Context<Self>) -> Div {
        use crate::ui::{form_body, form_field, form_link, form_pair, text_field};
        let ed = &self.dock.edit;
        let mut body = form_body();
        if let (Some(cpu), Some(mem)) = (&ed.cpu_in, &ed.mem_in) {
            body = body.child(form_pair(
                form_field(tr("CPU 核数上限", "CPU Limit"))
                    .note(tr("支持热更新", "Hot-updatable"))
                    .hint(tr("留空为不限制，支持小数如 0.5", "Leave empty for unlimited; decimals like 0.5 supported"))
                    .child(text_field(cpu).mono(true).suffix(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(tr("核", "cores")))),
                form_field(tr("内存上限", "Memory Limit"))
                    .note(tr("支持热更新", "Hot-updatable"))
                    .hint(tr("留空为不限制，单位 MB", "Leave empty for unlimited (in MB)"))
                    .child(text_field(mem).mono(true).suffix(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("MB"))),
            ));
        }

        let add = form_link("ct-ed-add-lbl", Some(IconName::Plus), tr("添加标签", "Add Label")).on_click(cx.listener(|this, _, window, cx| {
            let k = cx.new(|cx| InputState::new(window, cx).placeholder("label.key"));
            let v = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
            this.dock.edit.labels_user.push(KvRow { key: k, value: v });
            cx.notify();
        }));
        let list: AnyElement = if ed.labels_user.is_empty() {
            div().py(px(12.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("暂未设置自定义标签（Compose 等系统标签已自动保护）", "No custom labels configured (Compose and system labels are preserved automatically)")).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .children(ed.labels_user.iter().enumerate().map(|(i, row)| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(text_field(&row.key).mono(true).w(px(210.0)))
                        .child(text_field(&row.value).mono(true).flex_1())
                        .child(
                            super::dockerpages::icon_btn(("ct-ed-del-lbl", i), IconName::Trash, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                if i < this.dock.edit.labels_user.len() {
                                    this.dock.edit.labels_user.remove(i);
                                    cx.notify();
                                }
                            })),
                        )
                }))
                .into_any_element()
        };
        body = body.child(div().h(px(1.0)).bg(c::line())).child(
            form_field(tr("自定义标签（Labels）", "Custom Labels"))
                .note(tr("修改标签会重建容器", "Changing labels recreates the container"))
                .action(add)
                .child(list),
        );
        body
    }
}

fn kv_map(items: &[KvVal]) -> BTreeMap<&str, &str> {
    items.iter().map(|kv| (kv.key.as_str(), kv.value.as_str())).collect()
}

fn parse_inspect_edit(out: &str) -> Result<EditOrig, String> {
    let line = out.lines().rev().find(|l| l.trim().starts_with('{')).ok_or_else(|| tr("服务器返回内容不是有效的 JSON", "Server response is not valid JSON").to_string())?;
    let v: Value = serde_json::from_str(line).map_err(|e| if is_en() { format!("Failed to parse container config: {e}") } else { format!("解析容器配置失败: {e}") })?;
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let running = v.get("running").and_then(|x| x.as_bool()).unwrap_or(false);
    let image = v.get("image").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let managed_by = v.get("managed_by").and_then(|x| x.as_str()).map(String::from);
    let compose_project = v.get("compose").and_then(|c| c.get("project")).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let compose_readable = v.get("compose").and_then(|c| c.get("readable")).and_then(|x| x.as_bool()).unwrap_or(false);
    let restart_name = v.get("restart").and_then(|r| r.get("name")).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("no").to_string();
    let restart_max_retry = v.get("restart").and_then(|r| r.get("max_retry")).and_then(|x| x.as_u64()).unwrap_or(0);
    let privileged = v.get("privileged").and_then(|x| x.as_bool()).unwrap_or(false);

    let ports: Vec<PortVal> = v
        .get("ports")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .map(|p| PortVal {
                    host_ip: p.get("host_ip").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    host_port: p.get("host_port").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    container_port: p.get("container_port").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    protocol: p.get("protocol").and_then(|x| x.as_str()).unwrap_or("tcp").to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let parse_kv = |key: &str| -> Vec<KvVal> {
        v.get(key)
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|e| KvVal {
                        key: e.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        value: e.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let env_user = parse_kv("env_user");
    let env_image = parse_kv("env_image");
    let labels_user = parse_kv("labels_user");

    let mounts: Vec<MountVal> = v
        .get("mounts")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .map(|m| MountVal {
                    kind: m.get("kind").and_then(|x| x.as_str()).unwrap_or("bind").to_string(),
                    source: m.get("source").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    target: m.get("target").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    read_only: m.get("read_only").and_then(|x| x.as_bool()).unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();

    let network_mode = v.get("network_mode").and_then(|x| x.as_str()).unwrap_or("bridge").to_string();
    let parse_str_arr = |key: &str| -> Vec<String> {
        v.get(key)
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str()).map(String::from).collect())
            .unwrap_or_default()
    };
    let networks = parse_str_arr("networks");
    let available_networks = parse_str_arr("available_networks");
    let cpu_limit = v.get("cpu_limit").and_then(|x| x.as_f64());
    let memory_mb = v.get("memory_mb").and_then(|x| x.as_u64());

    Ok(EditOrig {
        name,
        running,
        image,
        managed_by,
        compose_project,
        compose_readable,
        restart_name,
        restart_max_retry,
        privileged,
        ports,
        env_user,
        env_image,
        mounts,
        network_mode,
        networks,
        available_networks,
        cpu_limit,
        memory_mb,
        labels_user,
    })
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0xf) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn suggest_container_name(image: &str) -> String {
    let s = image.trim();
    if s.is_empty() {
        return String::new();
    }
    let no_digest = s.split('@').next().unwrap_or(s);
    let last = no_digest.rsplit('/').next().unwrap_or(no_digest);
    let base = last.split(':').next().unwrap_or(last);
    base.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect()
}

/// 将 `docker run ...` 命令拆成参数 token（支持单双引号与 `\` 换行续行）
fn split_shell_tokens(input: &str) -> Vec<String> {
    let joined = input.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = joined.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn parse_mem_mb(s: &str) -> Option<u64> {
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let (num_str, mult) = if let Some(n) = t.strip_suffix("gb").or_else(|| t.strip_suffix('g')) {
        (n, 1024.0)
    } else if let Some(n) = t.strip_suffix("mb").or_else(|| t.strip_suffix('m')) {
        (n, 1.0)
    } else if let Some(n) = t.strip_suffix("kb").or_else(|| t.strip_suffix('k')) {
        (n, 1.0 / 1024.0)
    } else {
        (t.as_str(), 1.0)
    };
    let v: f64 = num_str.trim().parse().ok()?;
    if v <= 0.0 {
        return None;
    }
    Some((v * mult).round().max(4.0) as u64)
}

fn parse_port_arg(raw: &str) -> Option<PortVal> {
    let (addr_part, proto) = match raw.rsplit_once('/') {
        Some((l, r)) if r.eq_ignore_ascii_case("tcp") || r.eq_ignore_ascii_case("udp") => (l, r.to_ascii_lowercase()),
        _ => (raw, "tcp".to_string()),
    };
    let parts: Vec<&str> = addr_part.split(':').collect();
    match parts.as_slice() {
        [cport] if !cport.is_empty() => Some(PortVal { host_ip: String::new(), host_port: String::new(), container_port: (*cport).into(), protocol: proto }),
        [hport, cport] if !cport.is_empty() => Some(PortVal { host_ip: String::new(), host_port: (*hport).into(), container_port: (*cport).into(), protocol: proto }),
        [hip, hport, cport] if !cport.is_empty() => Some(PortVal { host_ip: (*hip).into(), host_port: (*hport).into(), container_port: (*cport).into(), protocol: proto }),
        _ => None,
    }
}

/// 解析常见 `docker run` 命令为容器配置（支持 `--name`、`-p`、`-e`、`-v`、`--restart`、`--network`、`--privileged`、`--cpus`、`-m`、`-l`）
fn parse_docker_run(raw: &str, available_networks: Vec<String>) -> Result<EditOrig, String> {
    let tokens = split_shell_tokens(raw.trim().trim_start_matches('$').trim());
    let mut i = 0usize;
    if tokens.get(i).is_some_and(|t| t == "sudo") {
        i += 1;
    }
    if tokens.get(i).is_some_and(|t| t == "docker" || t == "podman") {
        i += 1;
    }
    if tokens.get(i).is_some_and(|t| t == "container") {
        i += 1;
    }
    if tokens.get(i).is_some_and(|t| t == "run") {
        i += 1;
    }
    if i >= tokens.len() {
        return Err(tr("未识别到有效的 docker run 命令", "No valid docker run command recognized").into());
    }

    let mut name = String::new();
    let mut image = String::new();
    let mut restart_name = "unless-stopped".to_string();
    let mut restart_max_retry = 0u64;
    let mut privileged = false;
    let mut ports = Vec::new();
    let mut env_user = Vec::new();
    let mut mounts = Vec::new();
    let mut network_mode = "bridge".to_string();
    let mut networks: Vec<String> = Vec::new();
    let mut cpu_limit = None;
    let mut memory_mb = None;
    let mut labels_user = Vec::new();

    // 已知带单值的非目标选项（遇到时跳过它的值，避免把值误当成镜像名）
    const SKIP_VAL_OPTS: &[&str] = &[
        "-h", "--hostname", "-u", "--user", "-w", "--workdir", "--entrypoint", "--platform",
        "--log-driver", "--log-opt", "--pull", "--env-file", "--add-host", "--dns", "--cap-add",
        "--cap-drop", "--device", "--gpus", "--ipc", "--pid", "--shm-size", "--stop-signal",
        "--stop-timeout", "--ulimit", "--userns", "--uts", "--cidfile", "--mac-address", "--ip",
        "--ip6", "--mount", "--tmpfs", "--health-cmd", "--health-interval", "--health-timeout",
        "--health-retries", "--health-start-period",
    ];

    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if !tok.starts_with('-') {
            image = tok.to_string();
            break;
        }
        let (flag, inline_val) = match tok.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (tok, None),
        };
        let mut take_val = |idx: &mut usize| -> Option<String> {
            if let Some(v) = inline_val {
                Some(v.to_string())
            } else if *idx + 1 < tokens.len() {
                *idx += 1;
                Some(tokens[*idx].clone())
            } else {
                None
            }
        };

        match flag {
            "--name" => {
                if let Some(v) = take_val(&mut i) {
                    name = v;
                }
            }
            "-p" | "--publish" => {
                if let Some(v) = take_val(&mut i)
                    && let Some(p) = parse_port_arg(&v)
                {
                    ports.push(p);
                }
            }
            "-e" | "--env" => {
                if let Some(v) = take_val(&mut i) {
                    let (k, val) = v.split_once('=').unwrap_or((v.as_str(), ""));
                    if !k.trim().is_empty() {
                        env_user.push(KvVal { key: k.trim().into(), value: val.into() });
                    }
                }
            }
            "-v" | "--volume" => {
                if let Some(v) = take_val(&mut i) {
                    let parts: Vec<&str> = v.split(':').collect();
                    if parts.len() >= 2 && !parts[0].trim().is_empty() && !parts[1].trim().is_empty() {
                        let src = parts[0].trim();
                        let dst = parts[1].trim();
                        let ro = parts.get(2).is_some_and(|m| m.split(',').any(|x| x.trim() == "ro"));
                        let kind = if src.starts_with('/') || src.starts_with("./") || src.starts_with("../") { "bind" } else { "volume" };
                        mounts.push(MountVal { kind: kind.into(), source: src.into(), target: dst.into(), read_only: ro });
                    }
                }
            }
            "--restart" => {
                if let Some(v) = take_val(&mut i) {
                    if let Some((rn, cnt)) = v.split_once(':') {
                        restart_name = rn.to_string();
                        restart_max_retry = cnt.parse().unwrap_or(0);
                    } else {
                        restart_name = v;
                    }
                }
            }
            "--network" | "--net" => {
                if let Some(v) = take_val(&mut i) {
                    network_mode = v.clone();
                    if !matches!(v.as_str(), "host" | "none") && !v.starts_with("container:") && !networks.contains(&v) {
                        networks.push(v);
                    }
                }
            }
            "--privileged" => {
                privileged = inline_val.is_none_or(|v| v != "false" && v != "0");
            }
            "--cpus" => {
                if let Some(v) = take_val(&mut i) {
                    cpu_limit = v.parse::<f64>().ok().filter(|&c| c > 0.0).map(|c| (c * 100.0).round() / 100.0);
                }
            }
            "-m" | "--memory" => {
                if let Some(v) = take_val(&mut i) {
                    memory_mb = parse_mem_mb(&v);
                }
            }
            "-l" | "--label" => {
                if let Some(v) = take_val(&mut i) {
                    let (k, val) = v.split_once('=').unwrap_or((v.as_str(), ""));
                    if !k.trim().is_empty() {
                        labels_user.push(KvVal { key: k.trim().into(), value: val.into() });
                    }
                }
            }
            f if SKIP_VAL_OPTS.contains(&f) => {
                let _ = take_val(&mut i);
            }
            _ => {}
        }
        i += 1;
    }

    if image.is_empty() {
        return Err(tr("未能从命令中识别出镜像名称", "Could not detect an image name from the command").into());
    }
    if name.is_empty() {
        name = suggest_container_name(&image);
    }
    if networks.is_empty() && !matches!(network_mode.as_str(), "host" | "none") && !network_mode.starts_with("container:") {
        networks.push(network_mode.clone());
    }

    Ok(EditOrig {
        name,
        running: false,
        image,
        managed_by: None,
        compose_project: String::new(),
        compose_readable: false,
        restart_name,
        restart_max_retry,
        privileged,
        ports,
        env_user,
        env_image: Vec::new(),
        mounts,
        network_mode,
        networks,
        available_networks,
        cpu_limit,
        memory_mb,
        labels_user,
    })
}

fn fmt_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn render_ct_edit_progress(sp: Option<&crate::docker::StreamProgress>, creating: bool, pull_latest: bool) -> Div {
    use crate::docker::fmt_bytes;

    let elapsed = sp.map(|s| s.started.elapsed().as_secs()).unwrap_or(0);
    let step_raw = sp.map(|s| s.step.as_str()).unwrap_or("").trim();
    let detail_raw = sp.map(|s| s.detail.as_str()).unwrap_or("").trim();

    let (title, right_meta, pct_opt, sub_line): (String, String, Option<f32>, Option<String>) = if let Some(sp) = sp
        && let Some(p) = &sp.pull
    {
        let title = if !step_raw.is_empty() {
            step_raw.to_string()
        } else {
            tr("正在拉取最新镜像…", "Pulling latest image…").to_string()
        };
        let layers_txt = if p.total_layers > 0 {
            if is_en() {
                format!("{}/{} layers", p.done_layers, p.total_layers)
            } else {
                format!("{}/{} 层", p.done_layers, p.total_layers)
            }
        } else {
            String::new()
        };

        let (ratio, metrics) = if p.phase == "downloading" && p.dl_tot > 0 {
            let r = (p.dl_cur as f32 / p.dl_tot as f32).clamp(0.0, 1.0);
            let mut parts = vec![format!("{} / {}", fmt_bytes(p.dl_cur), fmt_bytes(p.dl_tot))];
            if p.speed_bps > 0 {
                parts.push(format!("{}/s", fmt_bytes(p.speed_bps)));
            }
            if !layers_txt.is_empty() {
                parts.push(layers_txt);
            }
            parts.push(format!("{}%", (r * 100.0).round() as u32));
            (Some(r), parts.join(" · "))
        } else if p.phase == "extracting" && p.ext_tot > 0 {
            let r = (p.ext_cur as f32 / p.ext_tot as f32).clamp(0.0, 1.0);
            let mut parts = vec![tr("解压镜像", "Extracting").to_string()];
            if !layers_txt.is_empty() {
                parts.push(layers_txt);
            }
            parts.push(format!("{}%", (r * 100.0).round() as u32));
            (Some(r), parts.join(" · "))
        } else if p.phase == "done" {
            let mut parts = vec![tr("镜像已就绪", "Image ready").to_string()];
            if !layers_txt.is_empty() {
                parts.push(layers_txt);
            }
            (Some(1.0), parts.join(" · "))
        } else if p.total_layers > 0 {
            let r = (p.done_layers as f32 / p.total_layers as f32).clamp(0.0, 1.0);
            let mut parts = vec![tr("拉取镜像层", "Pulling layers").to_string(), layers_txt];
            parts.push(format!("{}%", (r * 100.0).round() as u32));
            (Some(r), parts.join(" · "))
        } else {
            let mut parts = vec![tr("正在解析镜像清单…", "Resolving manifest…").to_string()];
            if elapsed > 0 {
                parts.push(fmt_elapsed(elapsed));
            }
            (None, parts.join(" · "))
        };
        let sub = (!p.detail.is_empty()).then(|| p.detail.clone());
        (title, metrics, ratio, sub)
    } else {
        let title = if !step_raw.is_empty() {
            step_raw.to_string()
        } else if pull_latest {
            tr("正在拉取最新镜像并准备重建…", "Pulling latest image and preparing recreate…").to_string()
        } else if creating {
            tr("正在创建容器…", "Creating container…").to_string()
        } else {
            tr("正在应用容器变更…", "Applying container changes…").to_string()
        };
        let right = if elapsed > 0 {
            if is_en() { format!("Elapsed {}", fmt_elapsed(elapsed)) } else { format!("已用 {}", fmt_elapsed(elapsed)) }
        } else {
            tr("执行中…", "Running…").to_string()
        };
        let sub = (!detail_raw.is_empty()).then(|| detail_raw.to_string());
        (title, right, None, sub)
    };

    let track = div()
        .w_full()
        .h(px(4.0))
        .rounded(px(999.0))
        .bg(c::line())
        .overflow_hidden()
        .child(if let Some(pct) = pct_opt {
            div().h_full().w(relative(pct.max(0.02))).rounded(px(999.0)).bg(c::accent())
        } else {
            div().h_full().w(relative(0.28)).rounded(px(999.0)).bg(c::accent().opacity(0.65))
        });

    let mut box_el = div()
        .w_full()
        .px(px(18.0))
        .py(px(10.0))
        .bg(c::field())
        .border_t_1()
        .border_color(c::line())
        .flex()
        .flex_col()
        .gap(px(6.0))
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
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(7.0)).h(px(7.0)).rounded(px(999.0)).bg(c::accent()).flex_shrink_0())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(t::TYPE_CAPTION))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c::text())
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::secondary())
                        .child(right_meta),
                ),
        )
        .child(track);

    if let Some(sub) = sub_line {
        box_el = box_el.child(
            div()
                .w_full()
                .font_family(MONO)
                .text_size(px(t::TYPE_MICRO))
                .text_color(c::ghost())
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(sub),
        );
    }
    box_el
}

#[cfg(test)]
mod tests {
    use super::parse_docker_run;

    #[::core::prelude::v1::test]
    fn parses_multiline_docker_run() {
        let cmd = r#"
docker run -d \
  --name my-nginx \
  --restart on-failure:5 \
  -p 127.0.0.1:8080:80/tcp \
  -p 443:443 \
  -e TZ="Asia/Shanghai" \
  -e FOO=bar=baz \
  -v /srv/html:/usr/share/nginx/html:ro \
  -v nginx_conf:/etc/nginx/conf.d \
  --network mynet \
  --cpus 1.5 -m 512m \
  --privileged \
  -l app=web \
  nginx:alpine
"#;
        let p = parse_docker_run(cmd, vec!["bridge".into(), "mynet".into()]).unwrap();
        assert_eq!(p.name, "my-nginx");
        assert_eq!(p.image, "nginx:alpine");
        assert_eq!(p.restart_name, "on-failure");
        assert_eq!(p.restart_max_retry, 5);
        assert!(p.privileged);
        assert_eq!(p.ports.len(), 2);
        assert_eq!((p.ports[0].host_ip.as_str(), p.ports[0].host_port.as_str(), p.ports[0].container_port.as_str()), ("127.0.0.1", "8080", "80"));
        assert_eq!(p.env_user.len(), 2);
        assert_eq!(p.env_user[1].value, "bar=baz");
        assert_eq!(p.mounts.len(), 2);
        assert_eq!((p.mounts[0].kind.as_str(), p.mounts[0].read_only), ("bind", true));
        assert_eq!((p.mounts[1].kind.as_str(), p.mounts[1].read_only), ("volume", false));
        assert_eq!(p.network_mode, "mynet");
        assert_eq!(p.cpu_limit, Some(1.5));
        assert_eq!(p.memory_mb, Some(512));
        assert_eq!(p.labels_user[0].key, "app");
    }
}

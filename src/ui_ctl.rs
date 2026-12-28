//! 单服务器标签级的面板可视化操控引擎(与终端接管共享同一次授权与会话边界)。
//! 安全边界:
//! 1. 必须先通过 `takeover_begin` 接管目标服务器标签,且只能操作当前被接管的这一台服务器;
//! 2. 完全屏蔽顶部 Header(titlebar):探针不采集、snapshot 不暴露其他标签、坐标围栏禁止 y < TITLEBAR_H、screenshot 自动裁切顶部;
//! 3. 统一接管视觉:微光边框 + 穿透焦点原点/波纹 + 底部居中悬浮胶囊,随时按 Esc 暂停并挂起、再按 Esc 停止。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::*;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::ctl::{Client, Reply, RpcError};
use crate::logs::{self, Level};
use crate::ui::*;
use crate::workspace::{NodeMode, TabKind};
use crate::{Home, icon};

/// 当前激活标签是否处于接管中(决定 UiProbe 是否收集本帧内容区控件坐标,平时零开销)
static RECORDING: AtomicBool = AtomicBool::new(false);

/// 当前是否正在派发由 Agent 合成的键盘事件(避免 agent 按 Esc 关弹窗时误触发暂停)
static SYNTH_INPUT: AtomicBool = AtomicBool::new(false);

pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Relaxed)
}

pub fn is_synthetic_input() -> bool {
    SYNTH_INPUT.load(Ordering::Relaxed)
}

struct SynthGuard;
impl SynthGuard {
    fn enter() -> Self {
        SYNTH_INPUT.store(true, Ordering::SeqCst);
        Self
    }
}
impl Drop for SynthGuard {
    fn drop(&mut self) {
        SYNTH_INPUT.store(false, Ordering::SeqCst);
    }
}

/// 一帧内由 UiProbe 收集到的内容区可见交互控件。
#[derive(Clone, Debug)]
pub struct ProbeItem {
    pub role: &'static str,
    pub label: String,
    pub value: Option<String>,
    pub selected: Option<bool>,
    pub checked: Option<bool>,
    pub disabled: Option<bool>,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

thread_local! {
    static FRAME_PROBES: RefCell<Vec<ProbeItem>> = const { RefCell::new(Vec::new()) };
}

/// 每帧渲染开头同步采集开关并清空上一帧探针(由 `Home::render` 调用)。
pub fn begin_frame_probes(active_taken_over: bool) {
    RECORDING.store(active_taken_over, Ordering::Relaxed);
    if active_taken_over {
        FRAME_PROBES.with(|v| v.borrow_mut().clear());
    }
}

fn push_probe(item: ProbeItem) {
    FRAME_PROBES.with(|v| v.borrow_mut().push(item));
}

fn take_probes_snapshot() -> Vec<ProbeItem> {
    FRAME_PROBES.with(|v| v.borrow().clone())
}

/// 零视觉、零命中拦截的几何探针元素:挂在任意 `.relative()` 控件内,
/// 仅在当前标签处于接管态时记录内容区控件的精确窗口坐标(自动过滤顶部 Header)。
pub struct UiProbe {
    role: &'static str,
    label: String,
    value: Option<String>,
    selected: Option<bool>,
    checked: Option<bool>,
    disabled: Option<bool>,
}

impl UiProbe {
    pub fn new(role: &'static str, label: impl Into<String>) -> Self {
        Self { role, label: label.into(), value: None, selected: None, checked: None, disabled: None }
    }
    pub fn value(mut self, v: impl Into<String>) -> Self {
        self.value = Some(v.into());
        self
    }
    pub fn selected(mut self, s: bool) -> Self {
        self.selected = Some(s);
        self
    }
    pub fn checked(mut self, c: bool) -> Self {
        self.checked = Some(c);
        self
    }
    pub fn disabled(mut self, d: bool) -> Self {
        if d {
            self.disabled = Some(true);
        }
        self
    }
}

impl Element for UiProbe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.position = Position::Absolute;
        style.inset = Edges::all(Length::Definite(px(0.0).into()));
        (window.request_layout(style, [], cx), ())
    }
    fn prepaint(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _state: &mut (), window: &mut Window, _cx: &mut App) {
        if !is_recording() {
            return;
        }
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 1.0 || h <= 1.0 {
            return;
        }
        let vp = window.viewport_size();
        let x = f32::from(bounds.origin.x);
        let y = f32::from(bounds.origin.y);
        // 严格屏蔽顶部 Header(titlebar)与视口外元素
        if y < TITLEBAR_H - 1.0 || x + w < 0.0 || x > f32::from(vp.width) || y > f32::from(vp.height) {
            return;
        }
        push_probe(ProbeItem {
            role: self.role,
            label: self.label.clone(),
            value: self.value.clone(),
            selected: self.selected,
            checked: self.checked,
            disabled: self.disabled,
            x,
            y,
            w,
            h,
        });
    }
    fn paint(&mut self, _id: Option<&GlobalElementId>, _inspector_id: Option<&InspectorElementId>, _bounds: Bounds<Pixels>, _req: &mut (), _pre: &mut (), _window: &mut Window, _cx: &mut App) {}
}

pub fn probe(role: &'static str, label: impl Into<String>) -> Option<UiProbe> {
    is_recording().then(|| UiProbe::new(role, label))
}

// ---- 动画与交互状态(挂在 Home 上,绑定到当前被接管的 tab_id) ----------------

#[derive(Clone)]
struct ClickRipple {
    x: f32,
    y: f32,
    started: Instant,
    right: bool,
}

#[derive(Clone)]
struct ScrollCue {
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    until: Instant,
}

#[derive(Clone, Debug)]
struct UiRef {
    label: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl UiRef {
    fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

pub struct UiControl {
    /// 最近一次面板动作所属的 tab_id
    pub tab_id: Option<u64>,
    pub busy: bool,
    pub cursor_x: f32,
    pub cursor_y: f32,
    pub cursor_visible: bool,
    trail: Vec<(f32, f32, Instant)>,
    ripples: Vec<ClickRipple>,
    scroll_cue: Option<ScrollCue>,
    pause_waiters: HashMap<u64, Vec<oneshot::Sender<Result<(), RpcError>>>>,
    refs: HashMap<u64, HashMap<String, UiRef>>,
}

impl Default for UiControl {
    fn default() -> Self {
        Self {
            tab_id: None,
            busy: false,
            cursor_x: 320.0,
            cursor_y: 220.0,
            cursor_visible: false,
            trail: Vec::new(),
            ripples: Vec::new(),
            scroll_cue: None,
            pause_waiters: HashMap::new(),
            refs: HashMap::new(),
        }
    }
}

fn ulog(msg: impl Into<String>) {
    logs::push(Level::Info, "接管", msg);
}

/// 零新增依赖写出标准 RGBA PNG(复用 crate 已有的 `flate2`),用于裁切掉顶部 Header 后的截图保存。
fn write_rgba_png(path: &std::path::Path, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if (c & 1) != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            }
        }
        !c
    }
    fn write_chunk(out: &mut Vec<u8>, tag: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(body);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    let row_bytes = (width as usize) * 4;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for y in 0..(height as usize) {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        enc.write_all(&[0u8])?;
        enc.write_all(row)?;
    }
    let idat = enc.finish()?;
    let mut png = Vec::with_capacity(idat.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"IDAT", &idat);
    write_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

fn parse_keystroke(raw: &str, cx: &App) -> Result<Keystroke, RpcError> {
    let normalized = raw.trim().to_lowercase();
    if normalized.is_empty() {
        return Err(RpcError::new("bad_request", "key 不能为空"));
    }
    let parts: Vec<&str> = normalized.split(|c| c == '+' || c == '-').filter(|s| !s.is_empty()).collect();
    let mapped: Vec<&str> = parts
        .iter()
        .map(|p| match *p {
            "esc" => "escape",
            "return" => "enter",
            "del" => "delete",
            "bs" => "backspace",
            "pgup" => "pageup",
            "pgdn" => "pagedown",
            "meta" | "super" => "cmd",
            other => other,
        })
        .collect();
    let spec = mapped.join("-");
    Keystroke::parse_with_os(&spec, cx.platform_info().os)
        .map_err(|e| RpcError::new("bad_request", format!("无法识别按键「{raw}」: {e}")))
}

fn parse_point_args(params: &Value, refs: Option<&HashMap<String, UiRef>>, vp: Size<Pixels>) -> Result<(f32, f32, Option<String>), RpcError> {
    let min_y = TITLEBAR_H + 1.0;
    let max_x = (f32::from(vp.width) - 1.0).max(1.0);
    let max_y = (f32::from(vp.height) - 1.0).max(min_y);

    if let Some(r) = params.get("ref").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let item = refs
            .and_then(|m| m.get(r))
            .ok_or_else(|| RpcError::new("not_found", format!("找不到元素引用 {r},请先调用 ui_snapshot 刷新")))?;
        let (cx, cy) = item.center();
        if cy < TITLEBAR_H {
            return Err(RpcError::new("forbidden", "不能操作顶部标题栏,只能操作当前服务器内容区"));
        }
        return Ok((cx.clamp(1.0, max_x), cy.clamp(min_y, max_y), Some(item.label.clone())));
    }
    if let Some(txt) = params.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let empty = HashMap::new();
        let map = refs.unwrap_or(&empty);
        let mut candidates: Vec<&UiRef> = map.values().filter(|u| u.label == txt).collect();
        if candidates.is_empty() {
            let low = txt.to_lowercase();
            candidates = map.values().filter(|u| u.label.to_lowercase().contains(&low)).collect();
        }
        candidates.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        let item = candidates.first().ok_or_else(|| RpcError::new("not_found", format!("当前页面找不到匹配「{txt}」的控件,请先调用 ui_snapshot 查看")))?;
        let (cx, cy) = item.center();
        if cy < TITLEBAR_H {
            return Err(RpcError::new("forbidden", "不能操作顶部标题栏,只能操作当前服务器内容区"));
        }
        return Ok((cx.clamp(1.0, max_x), cy.clamp(min_y, max_y), Some(item.label.clone())));
    }
    let x = params.get("x").and_then(Value::as_f64);
    let y = params.get("y").and_then(Value::as_f64);
    match (x, y) {
        (Some(x), Some(y)) => {
            let y = y as f32;
            if y < TITLEBAR_H {
                return Err(RpcError::new("forbidden", format!("坐标 y={y:.0} 位于顶部标题栏(y < {TITLEBAR_H:.0}),不允许操作标题栏")));
            }
            Ok(((x as f32).clamp(1.0, max_x), y.clamp(min_y, max_y), None))
        }
        _ => Err(RpcError::new("bad_request", "需要提供坐标 (x, y),或者 ref / text")),
    }
}

impl Home {
    /// 接管结束时清理该标签对应的面板光标、元素引用和暂停等待队列。
    pub(crate) fn ui_ctl_on_takeover_ended(&mut self, tab_id: u64, reason: &'static str) {
        if let Some(waiters) = self.ui_ctl.pause_waiters.remove(&tab_id) {
            for tx in waiters {
                let _ = tx.send(Err(RpcError::revoked(reason)));
            }
        }
        self.ui_ctl.refs.remove(&tab_id);
        if self.ui_ctl.tab_id == Some(tab_id) {
            self.ui_ctl.tab_id = None;
            self.ui_ctl.cursor_visible = false;
            self.ui_ctl.trail.clear();
            self.ui_ctl.ripples.clear();
            self.ui_ctl.scroll_cue = None;
            self.ui_ctl.busy = false;
        }
    }

    /// 全局 Esc 拦截:当前激活标签处于接管态时,首次按 Esc 暂停并挂起,已暂停时再按 Esc 彻底停止接管。
    pub(crate) fn ui_ctl_handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if is_synthetic_input() {
            return false;
        }
        let Some(a) = self.workspace.active else { return false };
        let Some(tab) = self.workspace.tabs.get(a) else { return false };
        let Some(t) = tab.takeover.as_ref() else { return false };
        let tab_id = tab.id;
        let paused = t.paused;
        if !paused {
            self.ui_ctl_set_paused(tab_id, true, cx);
        } else {
            self.end_takeover(tab_id, Some("user_stopped"), window, cx);
        }
        true
    }

    /// 切换指定被接管标签的暂停/继续状态。
    pub(crate) fn ui_ctl_set_paused(&mut self, tab_id: u64, paused: bool, cx: &mut Context<Self>) {
        let Some(ix) = self.workspace.tabs.iter().position(|t| t.id == tab_id) else { return };
        let Some(t) = self.workspace.tabs[ix].takeover.as_mut() else { return };
        if t.paused == paused {
            return;
        }
        t.paused = paused;
        let name = t.client_name.clone();
        if paused {
            t.last_action = "已暂停(按 Esc 停止，或点击继续)".into();
            ulog(format!("用户暂停了 {name} 的接管"));
        } else {
            t.last_action = "已恢复接管".into();
            t.last_call = Instant::now();
            ulog(format!("用户恢复了 {name} 的接管"));
            if let Some(waiters) = self.ui_ctl.pause_waiters.remove(&tab_id) {
                for tx in waiters {
                    let _ = tx.send(Ok(()));
                }
            }
        }
        cx.notify();
    }

    /// 校验当前 `ui_*` 调用是否归属于一个已接管的服务器标签;
    /// `auto_focus` 为 true 时若目标标签未激活，自动切换到该已接管标签并清空旧帧控件快照(不再报 not_focused);
    /// `require_manage` 为 true 时要求当前处于「服务器」管理界面(终端界面必须走 SSH 接管接口)。
    fn ui_ctl_authorize(&mut self, client: &Client, params: &Value, auto_focus: bool, require_manage: bool) -> Result<(usize, u64), RpcError> {
        let sid = match params.get("session").and_then(Value::as_u64) {
            Some(s) => s,
            None => match self.workspace.active.and_then(|i| self.workspace.tabs.get(i)) {
                Some(t) if !matches!(t.kind, TabKind::Nodes) => t.id,
                _ => return Err(RpcError::new("bad_request", "缺少 session 参数,且当前未停留在服务器标签")),
            },
        };
        let Some(ix) = self.workspace.tabs.iter().position(|t| t.id == sid) else {
            return Err(RpcError::new("no_such_session", "没有这个会话"));
        };
        match self.workspace.tabs[ix].takeover.as_mut() {
            Some(t) if t.owned_by(client, params) => {
                t.last_call = Instant::now();
                t.client_id = client.id;
            }
            Some(_) => return Err(RpcError::new("busy", "这个会话已经被另一个 agent 接管")),
            None => return Err(RpcError::new("takeover_required", "请先调用 takeover_begin 接管该服务器会话")),
        }
        if auto_focus && self.workspace.active != Some(ix) {
            self.activate(ix);
            // 清空上一个标签残留的控件快照，让后续 ui_snapshot 等下一帧渲染后再采集
            FRAME_PROBES.with(|v| v.borrow_mut().clear());
        }
        if require_manage && self.workspace.tabs[ix].mode != NodeMode::Containers {
            let msg = if self.workspace.tabs[ix].mode == NodeMode::Terminal {
                "当前在终端界面:操作终端请直接使用 SSH 接管接口(send_input / send_key / read_screen / wait_for);如需操作服务器管理面板,请先调用 ui_mode 切换到 manage"
            } else {
                "当前不在服务器管理界面,请先调用 ui_mode 切换到 manage 后再操作服务器面板"
            };
            return Err(RpcError::new("wrong_mode", msg));
        }
        Ok((ix, sid))
    }

    /// JSON-RPC 分发入口(处理所有 `ui_*` 方法)。
    pub(crate) fn ui_ctl_call(&mut self, client: &Arc<Client>, method: &str, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match method {
            "ui_status" => self.ui_rpc_status(client, params, reply),
            "ui_pause" => match self.ui_ctl_authorize(client, params, false, false) {
                Ok((_, sid)) => {
                    self.ui_ctl_set_paused(sid, true, cx);
                    let _ = reply.send(Ok(json!({ "session": sid, "paused": true })));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            },
            "ui_resume" => match self.ui_ctl_authorize(client, params, false, false) {
                Ok((_, sid)) => {
                    self.ui_ctl_set_paused(sid, false, cx);
                    let _ = reply.send(Ok(json!({ "session": sid, "paused": false })));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            },
            "ui_mode" => self.ui_rpc_mode(client, params, reply, window, cx),
            "ui_snapshot" => self.ui_rpc_snapshot(client, params, reply, window, cx),
            "ui_screenshot" => self.ui_rpc_screenshot(client, params, reply, window, cx),
            "ui_move" => self.ui_rpc_move(client, params, reply, window, cx),
            "ui_click" => self.ui_rpc_click(client, params, reply, window, cx),
            "ui_scroll" => self.ui_rpc_scroll(client, params, reply, window, cx),
            "ui_drag" => self.ui_rpc_drag(client, params, reply, window, cx),
            "ui_type" => self.ui_rpc_type(client, params, reply, window, cx),
            "ui_key" => self.ui_rpc_key(client, params, reply, window, cx),
            _ => return false,
        }
        true
    }

    fn ui_rpc_status(&mut self, client: &Arc<Client>, params: &Value, reply: Reply) {
        match self.ui_ctl_authorize(client, params, false, false) {
            Ok((ix, sid)) => {
                let tab = &self.workspace.tabs[ix];
                let t = tab.takeover.as_ref().unwrap();
                let mode = match tab.mode {
                    NodeMode::Terminal => "terminal",
                    NodeMode::Files => "sftp",
                    NodeMode::Containers => "manage",
                };
                let _ = reply.send(Ok(json!({
                    "session": sid,
                    "active": true,
                    "focused": self.workspace.active == Some(ix),
                    "agent": t.client_name,
                    "mode": mode,
                    "paused": t.paused,
                    "busy": self.ui_ctl.busy && self.ui_ctl.tab_id == Some(sid),
                    "last_action": t.last_action,
                    "cursor": {
                        "x": self.ui_ctl.cursor_x.round(),
                        "y": self.ui_ctl.cursor_y.round(),
                        "visible": self.ui_ctl.cursor_visible && self.ui_ctl.tab_id == Some(sid),
                    },
                })));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }

    /// 受限模式切换:仅在当前被接管的这一台服务器内部切换 `terminal` / `sftp` / `manage`（支持在后台标签执行）。
    fn ui_rpc_mode(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (ix, sid) = match self.ui_ctl_authorize(client, params, false, false) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.workspace.tabs[ix].takeover.as_ref().is_some_and(|t| t.paused) {
            let _ = reply.send(Err(RpcError::new("paused", "用户已按 Esc 暂停接管，请等待用户恢复")));
            return;
        }
        let raw = params.get("mode").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
        let target = match raw.as_str() {
            "terminal" | "term" => NodeMode::Terminal,
            "sftp" | "files" => NodeMode::Files,
            "manage" | "server" | "docker" | "containers" => NodeMode::Containers,
            _ => {
                let _ = reply.send(Err(RpcError::new("bad_request", "mode 仅支持 terminal / sftp / manage")));
                return;
            }
        };
        if self.workspace.active == Some(ix) {
            self.set_mode(target, window, cx);
        } else {
            let old = self.workspace.tabs[ix].mode;
            if old != target {
                if old == NodeMode::Files || target == NodeMode::Files {
                    let tab = &mut self.workspace.tabs[ix];
                    std::mem::swap(&mut tab.files, &mut tab.stash);
                }
                self.workspace.tabs[ix].mode = target;
            }
            if target == NodeMode::Terminal
                && self.workspace.tabs[ix].term.is_none()
                && let Some(node_id) = self.workspace.tabs[ix].node()
            {
                let conn = self.conn_for(node_id);
                let session = self.start_session(conn, window, cx);
                self.workspace.tabs[ix].term = Some(session);
            }
        }
        if let Some(t) = self.workspace.tabs[ix].takeover.as_mut() {
            t.last_action = format!("切换到「{}」", target.label());
        }
        cx.notify();
        let _ = reply.send(Ok(json!({ "session": sid, "mode": raw, "label": target.label() })));
    }

    /// 采集当前被接管服务器内容区的结构化 JSON 快照(不含顶部 Header 与其他标签)。
    fn ui_rpc_snapshot(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (ix, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let interactive_only = params.get("interactive").and_then(Value::as_bool).unwrap_or(false);
        let need_frame = take_probes_snapshot().is_empty();
        if need_frame {
            cx.notify();
        }
        cx.spawn_in(window, async move |this, cx| {
            if need_frame {
                cx.background_executor().timer(Duration::from_millis(36)).await;
            }
            let res = this.update_in(cx, |this, window, _cx| this.build_ui_snapshot(ix, sid, interactive_only, window));
            match res {
                Ok(v) => {
                    let _ = reply.send(Ok(v));
                }
                Err(_) => {
                    let _ = reply.send(Err(RpcError::new("internal", "窗口已关闭")));
                }
            }
        })
        .detach();
    }

    fn build_ui_snapshot(&mut self, ix: usize, sid: u64, interactive_only: bool, window: &Window) -> Value {
        let vp = window.viewport_size();
        let mut probes = take_probes_snapshot();
        probes.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        let mut elements = Vec::new();
        let mut refs = HashMap::new();
        let mut seen_boxes: HashSet<(i32, i32, String)> = HashSet::new();
        for p in probes {
            if p.y < TITLEBAR_H - 1.0 {
                continue;
            }
            let key = ((p.x / 4.0) as i32, (p.y / 4.0) as i32, p.label.clone());
            if !seen_boxes.insert(key) {
                continue;
            }
            let r = format!("e{}", elements.len() + 1);
            let cx_pt = (p.x + p.w * 0.5).round();
            let cy_pt = (p.y + p.h * 0.5).round();
            let mut obj = json!({
                "ref": r,
                "role": p.role,
                "label": p.label,
                "bounds": [p.x.round(), p.y.round(), p.w.round(), p.h.round()],
                "center": [cx_pt, cy_pt],
            });
            if let Some(v) = &p.value {
                obj["value"] = json!(v);
            }
            if let Some(sel) = p.selected {
                obj["selected"] = json!(sel);
            }
            if let Some(chk) = p.checked {
                obj["checked"] = json!(chk);
            }
            if let Some(dis) = p.disabled {
                obj["disabled"] = json!(dis);
            }
            refs.insert(r, UiRef { label: p.label, x: p.x, y: p.y, w: p.w, h: p.h });
            elements.push(obj);
        }
        self.ui_ctl.refs.insert(sid, refs);

        let tab = &self.workspace.tabs[ix];
        let node_name = tab.node().and_then(|nid| self.all_nodes().find(|n| n.id == nid)).map(|n| n.name.clone());
        let mode = match tab.mode {
            NodeMode::Terminal => "terminal",
            NodeMode::Files => "sftp",
            NodeMode::Containers => "manage",
        };
        let active_page = (tab.mode == NodeMode::Containers).then(|| self.page.label());
        let paused = tab.takeover.as_ref().is_some_and(|t| t.paused);

        let mut out = json!({
            "content_area": {
                "x": 0.0,
                "y": TITLEBAR_H,
                "width": f32::from(vp.width).round(),
                "height": (f32::from(vp.height) - TITLEBAR_H).max(0.0).round(),
            },
            "context": {
                "session": sid,
                "node_name": node_name,
                "mode": mode,
                "page": active_page,
                "has_modal": crate::ui::modal_key_active(),
                "paused": paused,
            },
            "cursor": {
                "x": self.ui_ctl.cursor_x.round(),
                "y": self.ui_ctl.cursor_y.round(),
                "visible": self.ui_ctl.cursor_visible && self.ui_ctl.tab_id == Some(sid),
            },
            "elements": elements,
        });
        if !interactive_only {
            out["content"] = self.ui_page_content();
        }
        out
    }

    /// 截取当前被接管服务器的内容区 PNG(自动裁切掉顶部 Header,绝不暴露其他标签)。
    fn ui_rpc_screenshot(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, _cx: &mut Context<Self>) {
        if let Err(e) = self.ui_ctl_authorize(client, params, true, true) {
            let _ = reply.send(Err(e));
            return;
        }
        let vp = window.viewport_size();
        let scale = window.scale_factor();
        let out_path = params
            .get("out")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let ts = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
                std::env::temp_dir().join(format!("otter-ui-{ts}.png"))
            });
        match window.render_to_image() {
            Ok(img) => {
                // 裁掉顶部 Header(TITLEBAR_H),零新增依赖直接写出裁切后的 RGBA PNG
                let w = img.width();
                let h = img.height();
                let crop_y = ((TITLEBAR_H * scale).round() as u32).min(h.saturating_sub(1));
                let crop_h = h.saturating_sub(crop_y).max(1);
                let raw = img.into_raw();
                let start = (crop_y as usize) * (w as usize) * 4;
                if let Some(parent) = out_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match write_rgba_png(&out_path, w, crop_h, &raw[start..]) {
                    Ok(()) => {
                        let _ = reply.send(Ok(json!({
                            "path": out_path.to_string_lossy(),
                            "y_offset": TITLEBAR_H,
                            "width": f32::from(vp.width).round(),
                            "height": (f32::from(vp.height) - TITLEBAR_H).max(0.0).round(),
                            "image_width": w,
                            "image_height": crop_h,
                        })));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(RpcError::new("internal", format!("保存截图失败: {e}"))));
                    }
                }
            }
            Err(e) => {
                let _ = reply.send(Err(RpcError::new("internal", format!("离屏截图失败: {e}"))));
            }
        }
    }

    // ---- 动画动作:移动 / 点击 / 滚动 / 拖拽 / 输入 / 按键 ------------------

    fn ui_rpc_move(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let (tx, ty, label) = match parse_point_args(params, self.ui_ctl.refs.get(&sid), window.viewport_size()) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let action_text = match label {
            Some(l) => format!("移动到「{l}」"),
            None => format!("移动到 ({:.0}, {:.0})", tx, ty),
        };
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            animate_cursor_to(&this, &mut cx, sid, tx, ty, None).await?;
            Ok(json!({ "moved": true, "x": tx.round(), "y": ty.round() }))
        });
    }

    fn ui_rpc_click(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let (tx, ty, label) = match parse_point_args(params, self.ui_ctl.refs.get(&sid), window.viewport_size()) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let right = params.get("right").and_then(Value::as_bool).unwrap_or(false)
            || params.get("button").and_then(Value::as_str) == Some("right");
        let double = params.get("double").and_then(Value::as_bool).unwrap_or(false);
        let btn = if right { MouseButton::Right } else { MouseButton::Left };
        let verb = if double { "双击" } else if right { "右键点击" } else { "点击" };
        let action_text = match &label {
            Some(l) => format!("{verb}「{l}」"),
            None => format!("{verb} ({:.0}, {:.0})", tx, ty),
        };
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            animate_cursor_to(&this, &mut cx, sid, tx, ty, None).await?;
            wait_if_paused(&this, &mut cx, sid).await?;
            cx.background_executor().timer(Duration::from_millis(55)).await;
            wait_if_paused(&this, &mut cx, sid).await?;
            let count = if double { 2 } else { 1 };
            for c in 1..=count {
                this.update_in(&mut cx, |this, _window, cx| {
                    this.ui_ctl.ripples.push(ClickRipple { x: tx, y: ty, started: Instant::now(), right });
                    cx.notify();
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                cx.update(|window, app| {
                    let pos = point(px(tx), px(ty));
                    let mods = window.modifiers();
                    window.dispatch_event(
                        MouseDownEvent { button: btn, position: pos, modifiers: mods, click_count: c, first_mouse: false }.to_platform_input(),
                        app,
                    );
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                cx.background_executor().timer(Duration::from_millis(65)).await;
                cx.update(|window, app| {
                    let pos = point(px(tx), px(ty));
                    let mods = window.modifiers();
                    window.dispatch_event(
                        MouseUpEvent { button: btn, position: pos, modifiers: mods, click_count: c }.to_platform_input(),
                        app,
                    );
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                if c < count {
                    cx.background_executor().timer(Duration::from_millis(65)).await;
                }
            }
            cx.background_executor().timer(Duration::from_millis(90)).await;
            Ok(json!({ "clicked": true, "x": tx.round(), "y": ty.round(), "target": label }))
        });
    }

    fn ui_rpc_scroll(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let vp = window.viewport_size();
        let (tx, ty, label) = if params.get("x").is_some() || params.get("ref").is_some() || params.get("text").is_some() {
            match parse_point_args(params, self.ui_ctl.refs.get(&sid), vp) {
                Ok(v) => v,
                Err(e) => {
                    let _ = reply.send(Err(e));
                    return;
                }
            }
        } else if self.ui_ctl.cursor_visible && self.ui_ctl.cursor_y >= TITLEBAR_H {
            (self.ui_ctl.cursor_x, self.ui_ctl.cursor_y, None)
        } else {
            (f32::from(vp.width) * 0.5, (f32::from(vp.height) + TITLEBAR_H) * 0.5, None)
        };
        let dx = params.get("dx").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let dy = params.get("dy").and_then(Value::as_f64).unwrap_or(-320.0) as f32;
        let dir = if dy < 0.0 {
            "向下滚动"
        } else if dy > 0.0 {
            "向上滚动"
        } else if dx < 0.0 {
            "向右滚动"
        } else {
            "向左滚动"
        };
        let action_text = match &label {
            Some(l) => format!("{dir}「{l}」"),
            None => dir.to_string(),
        };
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            animate_cursor_to(&this, &mut cx, sid, tx, ty, None).await?;
            let steps: usize = 12;
            let mut prev = 0.0_f32;
            for i in 1..=steps {
                wait_if_paused(&this, &mut cx, sid).await?;
                let frac = ease_out_cubic(i as f32 / steps as f32);
                let step_frac = frac - prev;
                prev = frac;
                let phase = if i == 1 { TouchPhase::Started } else if i == steps { TouchPhase::Ended } else { TouchPhase::Moved };
                this.update_in(&mut cx, |this, _window, cx| {
                    this.ui_ctl.scroll_cue = Some(ScrollCue {
                        x: tx,
                        y: ty,
                        dx,
                        dy,
                        until: Instant::now() + Duration::from_millis(280),
                    });
                    cx.notify();
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                cx.update(|window, app| {
                    let mods = window.modifiers();
                    window.dispatch_event(
                        ScrollEvent {
                            position: point(px(tx), px(ty)),
                            delta: ScrollDelta::Pixels(point(px(dx * step_frac), px(dy * step_frac))),
                            modifiers: mods,
                            touch_phase: phase,
                            source: ScrollSource::Pointer,
                        }
                        .to_platform_input(),
                        app,
                    );
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                cx.background_executor().timer(Duration::from_millis(20)).await;
            }
            Ok(json!({ "scrolled": true, "x": tx.round(), "y": ty.round(), "dx": dx, "dy": dy }))
        });
    }

    fn ui_rpc_drag(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let vp = window.viewport_size();
        let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
            params.get("x1").and_then(Value::as_f64),
            params.get("y1").and_then(Value::as_f64),
            params.get("x2").and_then(Value::as_f64),
            params.get("y2").and_then(Value::as_f64),
        ) else {
            let _ = reply.send(Err(RpcError::new("bad_request", "drag 需要提供 x1, y1, x2, y2")));
            return;
        };
        if (y1 as f32) < TITLEBAR_H || (y2 as f32) < TITLEBAR_H {
            let _ = reply.send(Err(RpcError::new("forbidden", "不能拖拽到顶部标题栏区域")));
            return;
        }
        let min_y = TITLEBAR_H + 1.0;
        let max_x = (f32::from(vp.width) - 1.0).max(1.0);
        let max_y = (f32::from(vp.height) - 1.0).max(min_y);
        let x1 = (x1 as f32).clamp(1.0, max_x);
        let y1 = (y1 as f32).clamp(min_y, max_y);
        let x2 = (x2 as f32).clamp(1.0, max_x);
        let y2 = (y2 as f32).clamp(min_y, max_y);
        let action_text = format!("拖拽 ({:.0},{:.0}) → ({:.0},{:.0})", x1, y1, x2, y2);
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            animate_cursor_to(&this, &mut cx, sid, x1, y1, None).await?;
            wait_if_paused(&this, &mut cx, sid).await?;
            this.update_in(&mut cx, |this, _window, cx| {
                this.ui_ctl.ripples.push(ClickRipple { x: x1, y: y1, started: Instant::now(), right: false });
                cx.notify();
            })
            .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
            cx.update(|window, app| {
                let mods = window.modifiers();
                window.dispatch_event(
                    MouseDownEvent { button: MouseButton::Left, position: point(px(x1), px(y1)), modifiers: mods, click_count: 1, first_mouse: false }.to_platform_input(),
                    app,
                );
            })
            .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
            cx.background_executor().timer(Duration::from_millis(45)).await;
            animate_cursor_to(&this, &mut cx, sid, x2, y2, Some(MouseButton::Left)).await?;
            cx.update(|window, app| {
                let mods = window.modifiers();
                window.dispatch_event(
                    MouseUpEvent { button: MouseButton::Left, position: point(px(x2), px(y2)), modifiers: mods, click_count: 1 }.to_platform_input(),
                    app,
                );
            })
            .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
            Ok(json!({ "dragged": true }))
        });
    }

    fn ui_rpc_type(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let text = params.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        if text.is_empty() {
            let _ = reply.send(Err(RpcError::new("bad_request", "text 不能为空")));
            return;
        }
        let preview: String = text.chars().take(18).collect();
        let action_text = if text.chars().count() > 18 { format!("输入「{preview}…」") } else { format!("输入「{preview}」") };
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            let chars: Vec<char> = text.chars().collect();
            let delay_ms = if chars.len() > 60 { 6 } else if chars.len() > 25 { 12 } else { 22 };
            for ch in chars {
                wait_if_paused(&this, &mut cx, sid).await?;
                cx.update(|window, app| {
                    let _g = SynthGuard::enter();
                    if ch == '\n' {
                        let ks = Keystroke::parse_with_os("enter", app.platform_info().os).unwrap_or_default();
                        window.dispatch_event(KeyDownEvent { keystroke: ks.clone(), is_held: false, prefer_character_input: false }.to_platform_input(), app);
                        window.dispatch_event(KeyUpEvent { keystroke: ks }.to_platform_input(), app);
                    } else {
                        let s = ch.to_string();
                        let mut ks = Keystroke::parse_with_os(&s, app.platform_info().os).unwrap_or_default();
                        ks.key_char = Some(s);
                        window.dispatch_keystroke(ks, app);
                    }
                })
                .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
                cx.background_executor().timer(Duration::from_millis(delay_ms)).await;
            }
            Ok(json!({ "typed": text.chars().count() }))
        });
    }

    fn ui_rpc_key(&mut self, client: &Arc<Client>, params: &Value, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        let (_, sid) = match self.ui_ctl_authorize(client, params, true, true) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        if self.ui_ctl.busy {
            let _ = reply.send(Err(RpcError::new("busy", "上一个面板动作尚未完成")));
            return;
        }
        let raw = params.get("key").and_then(Value::as_str).unwrap_or("").to_string();
        let ks = match parse_keystroke(&raw, cx) {
            Ok(k) => k,
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
        };
        let action_text = format!("按键 {}", raw.trim());
        self.spawn_ui_action(sid, window, cx, reply, action_text, move |this, mut cx| async move {
            wait_if_paused(&this, &mut cx, sid).await?;
            cx.update(|window, app| {
                let _g = SynthGuard::enter();
                window.dispatch_event(KeyDownEvent { keystroke: ks.clone(), is_held: false, prefer_character_input: false }.to_platform_input(), app);
                window.dispatch_event(KeyUpEvent { keystroke: ks }.to_platform_input(), app);
            })
            .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
            cx.background_executor().timer(Duration::from_millis(40)).await;
            Ok(json!({ "pressed": raw }))
        });
    }

    fn spawn_ui_action<F, Fut>(&mut self, sid: u64, window: &mut Window, cx: &mut Context<Self>, reply: Reply, action_text: String, f: F)
    where
        F: FnOnce(WeakEntity<Home>, AsyncWindowContext) -> Fut + 'static,
        Fut: std::future::Future<Output = Result<Value, RpcError>> + 'static,
    {
        self.ui_ctl.busy = true;
        self.ui_ctl.tab_id = Some(sid);
        if let Some(ix) = self.workspace.tabs.iter().position(|t| t.id == sid) {
            if let Some(t) = self.workspace.tabs[ix].takeover.as_mut() {
                t.last_action = action_text;
                t.last_call = Instant::now();
            }
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = f(this.clone(), cx.clone()).await;
            let _ = this.update_in(cx, |this, _w, cx| {
                this.ui_ctl.busy = false;
                if let Some(ix) = this.workspace.tabs.iter().position(|t| t.id == sid) {
                    if let Some(t) = this.workspace.tabs[ix].takeover.as_mut() {
                        t.last_call = Instant::now();
                    }
                }
                cx.notify();
            });
            let _ = reply.send(res);
        })
        .detach();
    }

    // ---- 统一接管覆盖层(渲染在 body 内,不遮挡顶部 Header) ----------------

    pub(crate) fn ui_ctl_overlay_for_takeover(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ix = self.workspace.tabs.iter().position(|t| t.id == tab_id)?;
        let k = self.workspace.tabs[ix].takeover.as_ref()?;
        let now = Instant::now();

        self.ui_ctl.trail.retain(|(_, _, t)| now.duration_since(*t) < Duration::from_millis(260));
        self.ui_ctl.ripples.retain(|r| now.duration_since(r.started) < Duration::from_millis(420));
        if self.ui_ctl.scroll_cue.as_ref().is_some_and(|c| now >= c.until) {
            self.ui_ctl.scroll_cue = None;
        }
        let show_cursor_fx = self.ui_ctl.tab_id == Some(tab_id);
        let has_anim = show_cursor_fx && (!self.ui_ctl.trail.is_empty() || !self.ui_ctl.ripples.is_empty() || self.ui_ctl.scroll_cue.is_some());
        if has_anim {
            window.request_animation_frame();
        }

        let paused = k.paused;
        let agent = k.client_name.clone();
        let action = k.last_action.clone();
        let root_shell = k.root_shell;
        let sudo_mins = k.sudo.as_ref().map(|g| g.until.saturating_duration_since(now).as_secs().div_ceil(60));

        let dot_color = if paused { c::warn() } else { c::accent() };

        // 1) 内容区穿透层:尾迹、点击波纹、滚动方向提示、焦点原点(y 坐标相对 body 减 TITLEBAR_H)
        let mut cursor_layer = div().absolute().inset_0();
        if show_cursor_fx {
            let trail = self.ui_ctl.trail.clone();
            let ripples = self.ui_ctl.ripples.clone();
            let scroll_cue = self.ui_ctl.scroll_cue.clone();
            let cx_pos = self.ui_ctl.cursor_x;
            let cy_pos = (self.ui_ctl.cursor_y - TITLEBAR_H).max(0.0);
            let cursor_visible = self.ui_ctl.cursor_visible;

            for (tx, ty, ts) in trail {
                let age = now.duration_since(ts).as_secs_f32() / 0.26;
                let alpha = (1.0 - age).clamp(0.0, 1.0) * 0.28;
                let r = 4.0 * (1.0 - age * 0.5);
                let ly = (ty - TITLEBAR_H).max(0.0);
                cursor_layer = cursor_layer.child(
                    div().absolute().left(px(tx - r)).top(px(ly - r)).size(px(r * 2.0)).rounded_full().bg(dot_color.opacity(alpha)),
                );
            }

            for rp in ripples {
                let age = (now.duration_since(rp.started).as_secs_f32() / 0.42).clamp(0.0, 1.0);
                let r = 8.0 + ease_out_cubic(age) * 26.0;
                let alpha = (1.0 - age) * 0.85;
                let col = if rp.right { c::warn() } else { c::accent() };
                let ly = (rp.y - TITLEBAR_H).max(0.0);
                cursor_layer = cursor_layer.child(
                    div()
                        .absolute()
                        .left(px(rp.x - r))
                        .top(px(ly - r))
                        .size(px(r * 2.0))
                        .rounded_full()
                        .border_2()
                        .border_color(col.opacity(alpha))
                        .bg(col.opacity(alpha * 0.16)),
                );
            }

            if let Some(sc) = scroll_cue {
                let arrow = if sc.dy < 0.0 { "↓" } else if sc.dy > 0.0 { "↑" } else if sc.dx < 0.0 { "→" } else { "←" };
                let ly = (sc.y - TITLEBAR_H).max(0.0);
                cursor_layer = cursor_layer.child(
                    div()
                        .absolute()
                        .left(px(sc.x + 14.0))
                        .top(px((ly - 26.0).max(4.0)))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(999.0))
                        .bg(c::dialog_glass())
                        .border_1()
                        .border_color(c::accent().opacity(0.6))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(c::text())
                        .child(arrow),
                );
            }

            if cursor_visible {
                cursor_layer = cursor_layer
                    .child(
                        div()
                            .absolute()
                            .left(px(cx_pos - 14.0))
                            .top(px(cy_pos - 14.0))
                            .size(px(28.0))
                            .rounded_full()
                            .bg(dot_color.opacity(0.22))
                            .border_1()
                            .border_color(dot_color.opacity(0.65)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(cx_pos - 6.0))
                            .top(px(cy_pos - 6.0))
                            .size(px(12.0))
                            .rounded_full()
                            .bg(dot_color)
                            .border_2()
                            .border_color(c::on_accent()),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(cx_pos + 14.0))
                            .top(px(cy_pos + 10.0))
                            .max_w(px(220.0))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .bg(c::dialog_glass())
                            .border_1()
                            .border_color(dot_color.opacity(0.45))
                            .text_size(px(11.0))
                            .text_color(c::text())
                            .truncate()
                            .child(action.clone()),
                    );
            }
        }

        // 2) 底部居中悬浮状态胶囊(终端与面板统一样式,含 root/sudo 提示与暂停/停止按钮)
        let pause_btn = div()
            .id("takeover-pause-btn")
            .px(px(10.0))
            .h(px(24.0))
            .rounded(px(999.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .bg(if paused { c::accent() } else { c::raised() })
            .border_1()
            .border_color(if paused { c::accent() } else { c::border_strong() })
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if paused { c::on_accent() } else { c::text() })
            .hover(move |st| st.bg(if paused { c::accent().opacity(0.88) } else { c::raised_hi() }))
            .on_click(cx.listener(move |this, _, _, cx| this.ui_ctl_set_paused(tab_id, !paused, cx)))
            .child(if paused { "继续" } else { "暂停 Esc" });

        let stop_btn = div()
            .id("takeover-stop")
            .px(px(10.0))
            .h(px(24.0))
            .rounded(px(999.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .bg(c::danger().opacity(0.16))
            .border_1()
            .border_color(c::danger().opacity(0.45))
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c::danger())
            .hover(|st| st.bg(c::danger().opacity(0.28)))
            .on_click(cx.listener(move |this, _, window, cx| this.end_takeover(tab_id, Some("user_stopped"), window, cx)))
            .child(if paused { "停止 Esc" } else { "停止" });

        let status_label = if paused {
            format!("已暂停 · {agent} · 按 Esc 停止")
        } else {
            format!("{agent} 接管中 · {action}")
        };

        let capsule = div()
            .id("takeover-capsule")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(7.0))
            .rounded(px(999.0))
            .bg(c::dialog_glass())
            .border_1()
            .border_color(dot_color.opacity(0.55))
            .child(div().size(px(8.0)).rounded_full().bg(dot_color))
            .child(div().max_w(px(360.0)).truncate().text_size(px(12.0)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(status_label))
            .children(root_shell.then(|| {
                div()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(999.0))
                    .bg(c::warn_soft())
                    .text_size(px(10.5))
                    .text_color(c::warn())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(icon(IconName::TriangleAlert, 11.0, c::warn()))
                    .child("root")
            }))
            .children(sudo_mins.map(|mins| {
                div()
                    .id("takeover-sudo-badge")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(999.0))
                    .bg(c::warn_soft())
                    .text_size(px(10.5))
                    .text_color(c::warn())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(format!("sudo {mins}m"))
                    .child(
                        div()
                            .id("takeover-sudo-revoke")
                            .cursor_pointer()
                            .text_color(c::text())
                            .hover(|s| s.text_color(c::danger()))
                            .on_click(cx.listener(move |this, _, _, cx| this.revoke_sudo(tab_id, cx)))
                            .child("撤销"),
                    )
            }))
            .child(pause_btn)
            .child(stop_btn);

        let bar = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(16.0))
            .flex()
            .justify_center()
            .child(capsule);

        Some(div().absolute().inset_0().child(cursor_layer).child(bar).into_any_element())
    }
}

/// 若当前接管处于暂停状态,挂起直到用户点「继续」或彻底停止接管。
async fn wait_if_paused(this: &WeakEntity<Home>, cx: &mut AsyncWindowContext, sid: u64) -> Result<(), RpcError> {
    loop {
        let rx_opt = this
            .update_in(cx, |this, _w, _cx| {
                let Some(ix) = this.workspace.tabs.iter().position(|t| t.id == sid) else {
                    return Err(RpcError::revoked("tab_closed"));
                };
                let Some(t) = this.workspace.tabs[ix].takeover.as_ref() else {
                    return Err(RpcError::revoked("user_stopped"));
                };
                if this.workspace.active != Some(ix) {
                    return Err(RpcError::new("not_focused", "用户已切换到其他标签,面板动作已中止"));
                }
                if !t.paused {
                    return Ok(None);
                }
                let (tx, rx) = oneshot::channel();
                this.ui_ctl.pause_waiters.entry(sid).or_default().push(tx);
                Ok(Some(rx))
            })
            .map_err(|_| RpcError::new("internal", "窗口已关闭"))??;
        let Some(rx) = rx_opt else {
            return Ok(());
        };
        match rx.await {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(RpcError::revoked("user_stopped")),
        }
    }
}

/// 沿缓动曲线把焦点原点平滑移动到内容区目标点,每帧同步派发真实 `MouseMove`。
async fn animate_cursor_to(this: &WeakEntity<Home>, cx: &mut AsyncWindowContext, sid: u64, tx: f32, ty: f32, pressed: Option<MouseButton>) -> Result<(), RpcError> {
    let (sx, sy) = this
        .update_in(cx, |this, _w, _cx| {
            let Some(ix) = this.workspace.tabs.iter().position(|t| t.id == sid) else {
                return Err(RpcError::revoked("tab_closed"));
            };
            if this.workspace.tabs[ix].takeover.is_none() {
                return Err(RpcError::revoked("user_stopped"));
            }
            if this.workspace.active != Some(ix) {
                return Err(RpcError::new("not_focused", "用户已切换到其他标签"));
            }
            let sy = this.ui_ctl.cursor_y.max(TITLEBAR_H + 8.0);
            Ok((this.ui_ctl.cursor_x, sy))
        })
        .map_err(|_| RpcError::new("internal", "窗口已关闭"))??;

    let dist = ((tx - sx).powi(2) + (ty - sy).powi(2)).sqrt();
    let steps = ((dist / 36.0).round() as usize).clamp(8, 22);
    for i in 1..=steps {
        wait_if_paused(this, cx, sid).await?;
        let t = ease_out_cubic(i as f32 / steps as f32);
        let x = sx + (tx - sx) * t;
        let y = (sy + (ty - sy) * t).max(TITLEBAR_H + 1.0);
        this.update_in(cx, |this, _window, cx| {
            this.ui_ctl.tab_id = Some(sid);
            this.ui_ctl.cursor_x = x;
            this.ui_ctl.cursor_y = y;
            this.ui_ctl.cursor_visible = true;
            this.ui_ctl.trail.push((x, y, Instant::now()));
            cx.notify();
        })
        .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
        cx.update(|window, app| {
            let mods = window.modifiers();
            window.dispatch_event(
                MouseMoveEvent { position: point(px(x), px(y)), pressed_button: pressed, modifiers: mods }.to_platform_input(),
                app,
            );
        })
        .map_err(|_| RpcError::new("internal", "窗口已关闭"))?;
        cx.background_executor().timer(Duration::from_millis(16)).await;
    }
    Ok(())
}

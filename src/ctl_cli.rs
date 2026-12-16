//! `otter …` 和 `otter mcp`:连本地 socket 的薄客户端,不启动界面。
//! MCP 是主入口(stdio,按行分隔的 JSON-RPC),CLI 只给人和脚本查询用。

use std::io::{BufRead, BufReader, Write};
use crate::ipc::SyncStream;

use serde_json::{Value, json};

/// agent 自报的名称(必须提供):`--agent <名字>` > 环境变量 `OTTER_AGENT` > MCP 客户端自报的 `clientInfo.name`。界面上的确认框、遮罩、标签提示和日志
/// 都显示它。名称只是给用户看的,不是身份。
static AGENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn agent_name(default: Option<&str>) -> Result<String, CallError> {
    AGENT
        .get()
        .cloned()
        .or_else(|| std::env::var("OTTER_AGENT").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .or_else(|| default.map(String::from))
        .ok_or_else(|| CallError { kind: "bad_request".into(), message: "必须说明你是谁:加 --agent <名字>(或设环境变量 OTTER_AGENT),它会显示在用户的确认框和日志里".into() })
}

/// 连接 Otter:身份必须提供。
fn open_conn(default: Option<&str>) -> Result<Conn, CallError> {
    agent_name(default).and_then(|n| Conn::open(&n))
}

/// 从参数里取出 `--agent <名字>`(任何位置),返回剩下的参数。
fn take_agent(args: &[String]) -> Vec<String> {
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--agent" {
            if let Some(n) = it.next().map(|n| n.trim()).filter(|n| !n.is_empty()) {
                let _ = AGENT.set(n.to_string());
            }
        } else {
            rest.push(a.clone());
        }
    }
    rest
}

/// 一条到运行中 Otter 的连接。
pub struct Conn {
    rd: BufReader<SyncStream>,
    wr: SyncStream,
    next: u64,
}

pub struct CallError {
    pub kind: String,
    pub message: String,
}

impl Conn {
    pub fn open(client_name: &str) -> Result<Self, CallError> {
        let wr = crate::ipc::connect().map_err(|_| CallError { kind: "not_running".into(), message: "Otter is not running; open Otter first".into() })?;
        let rd = BufReader::new(wr.try_clone().map_err(|e| CallError { kind: "internal".into(), message: e.to_string() })?);
        let mut c = Self { rd, wr, next: 1 };
        c.call("hello", json!({ "client_name": client_name }))?;
        Ok(c)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let io = |e: std::io::Error| CallError { kind: "not_running".into(), message: format!("lost the connection to Otter: {e}") };
        let id = self.next;
        self.next += 1;
        let mut line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
        line.push('\n');
        self.wr.write_all(line.as_bytes()).map_err(io)?;
        let mut buf = String::new();
        if self.rd.read_line(&mut buf).map_err(io)? == 0 {
            return Err(CallError { kind: "not_running".into(), message: "Otter has quit".into() });
        }
        let v: Value = serde_json::from_str(&buf).map_err(|e| CallError { kind: "internal".into(), message: format!("response is not valid JSON: {e}") })?;
        if let Some(e) = v.get("error") {
            let kind = e.pointer("/data/kind").and_then(Value::as_str).unwrap_or("internal").to_string();
            let mut message = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(r) = e.pointer("/data/reason").and_then(Value::as_str) {
                message = format!("{message}(reason: {r})");
            }
            return Err(CallError { kind, message });
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// `otter nodes [--group <名字或id>]`
fn run_nodes(args: &[String]) -> i32 {
    let mut params = Value::Null;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--group" => match it.next() {
                // 纯数字按分组 id,否则按名字
                Some(g) => params = json!({ "group": g.parse::<i64>().map_or_else(|_| json!(g), |n| json!(n)) }),
                None => {
                    eprintln!("--group needs a group name or id");
                    return 2;
                }
            },
            other => {
                eprintln!("unknown argument {other}\nusage: otter nodes [--group <name|id>]");
                return 2;
            }
        }
    }
    match open_conn(None).and_then(|mut c| c.call("list_nodes", params)) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{}: {}", e.kind, e.message);
            if e.kind == "not_running" { 3 } else { 1 }
        }
    }
}

fn query_help(cmd: &str) -> &'static str {
    match cmd {
        "nodes" => "usage: otter nodes [--group <name|id>]\nList nodes as JSON: id, name, host/user/port, group, tags, OS, created_at, last_connected_at, connected. --group takes a group id when numeric, otherwise a group name.",
        "groups" => "usage: otter groups\nList groups as JSON: id, name, node_count.",
        "sessions" => "usage: otter sessions\nList the sessions open in Otter as JSON: session id, node, state, focused, taken over.",
        _ => "usage: otter current\nThe session the user is looking at, as JSON; null if there is none. Read-only, never switches tabs.",
    }
}

/// `otter <nodes|groups|sessions|current|takeover|release|run|type|key|screen|scroll>`:`args[0]` 是命令名。返回退出码。
pub fn run_ctl(args: &[String]) -> i32 {
    let args = &take_agent(args)[..];
    if args.len() > 1 && args[1..].iter().any(|a| a == "-h" || a == "--help") && matches!(args[0].as_str(), "nodes" | "groups" | "sessions" | "current") {
        println!("{}", query_help(&args[0]));
        return 0;
    }
    let (method, usage) = match args.first().map(String::as_str) {
        Some("nodes") => return run_nodes(&args[1..]),
        Some("groups") => ("list_groups", ""),
        Some("sessions") => ("list_sessions", ""),
        Some("current") => ("get_focus", ""),
        Some("ui") => return run_ui(&args[1..]),
        Some(c @ ("takeover" | "release" | "run" | "type" | "key" | "screen" | "scroll" | "sudo" | "upload" | "download")) => return run_leased(c, &args[1..]),
        _ => ("", "usage: otter <nodes|groups|sessions|current|takeover|release|run|type|key|screen|scroll|upload|download|ui> (see: otter --help)"),
    };
    if method.is_empty() {
        eprintln!("{usage}");
        return 2;
    }
    match open_conn(None).and_then(|mut c| c.call(method, Value::Null)) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{}: {}", e.kind, e.message);
            if e.kind == "not_running" { 3 } else { 1 }
        }
    }
}

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({ "name": name, "description": desc, "inputSchema": { "type": "object", "properties": props, "required": required } })
}

fn tools() -> Value {
    let sid = json!({ "type": "integer", "description": "会话 id,来自 list_sessions" });
    json!([
        tool("list_groups", "列出节点分组:id、名字、节点数", json!({}), &[]),
        tool("list_nodes", "列出 Otter 里的服务器节点(不含密码、私钥等秘密)。可用 group 只看某个分组", json!({ "group": { "description": "分组 id(数字)或分组名;不给则列出全部节点", "type": ["integer", "string"] } }), &[]),
        tool("list_sessions", "列出 Otter 里当前打开的会话(标签),含是否被接管", json!({}), &[]),
        tool("get_focus", "用户当前看着的会话;没有则返回 null", json!({}), &[]),
        tool("takeover_begin", "接管一个服务器会话(同时获得该服务器的终端与管理面板操控权限,仅限当前这台服务器,不暴露顶部标题栏与其他服务器)。每次都会弹窗请用户确认;用户随时可按 Esc 暂停或停止", json!({ "session": sid, "reason": { "type": "string", "description": "必填:告诉用户你要做什么" } }), &["session", "reason"]),
        tool("takeover_end", "交还接管。不会向终端发送任何按键", json!({ "session": sid }), &["session"]),
        tool("send_input", "向被接管的终端输入文本(必须处于「终端」界面,否则先调 ui_mode 切到 terminal)。单次最多 8KB。execute 为 true 时在末尾自动按回车执行,不要在 text 里自己带换行,并返回 mark(命令开始的位置,交给 wait_for 的 since)", json!({ "session": sid, "text": { "type": "string" }, "execute": { "type": "boolean", "description": "输入后自动回车执行,默认 false" } }), &["session", "text"]),
        tool("request_sudo", "屏幕上出现 sudo 或 su 的密码提示(「[sudo] password for …」「[sudo: authenticate] Password:」之类)后调用。命令行里 `otter run --sudo '<命令>'` 会自动完成这一步:请用户同意由 Otter 代为输入 sudo 密码,你拿不到密码。用户可选「仅这一次 / 10 分钟 / 30 分钟」;授权期内再遇到 sudo 提示,调用即直接代填不再弹窗。屏幕上不是 sudo/su 提示会被拒绝(no_sudo_prompt);su 要 root 密码,由用户在确认框里自己输入(只用一次);用户拒绝返回 sudo_denied。成功后用 wait_for 等命令继续", json!({ "session": sid, "reason": { "type": "string", "description": "必填:告诉用户为什么需要提权、要执行什么" } }), &["session", "reason"]),
        tool("send_key", "向被接管的终端发送一个按键:enter、tab、esc、up、down、left、right、home、end、pageup、pagedown、backspace、delete、space、ctrl+<字母>", json!({ "session": sid, "key": { "type": "string" } }), &["session", "key"]),
        tool("read_screen", "读取被接管终端当前屏幕的文本和光标位置", json!({ "session": sid }), &["session"]),
        tool("read_scrollback", "读取被接管终端最近的 N 行(含已滚出屏幕的),最多 500", json!({ "session": sid, "lines": { "type": "integer" } }), &["session"]),
        tool("wait_for", "等到屏幕出现匹配 pattern(正则)、或静默 idle_ms 毫秒、或超时,然后返回屏幕。执行命令的推荐用法:send_input(execute:true) 拿到 mark,再 wait_for 带上 since=mark,读返回的 output", json!({ "session": sid, "pattern": { "type": "string" }, "idle_ms": { "type": "integer" }, "timeout_ms": { "type": "integer", "description": "默认 10000,最大 120000" }, "since": { "type": "object", "description": "send_input(execute:true) 返回的 mark。带上它,返回里多一个 output:这条命令之后的新输出(含命令回显和结束时的提示符),pattern 也只在新输出里匹配" } }), &["session"]),
        tool("upload_file", "经被接管会话的 SSH 连接通过 SFTP 上传本机文件或目录到远端(不自动 sudo)。remote 为已存在目录或以 / 结尾时上传到该目录下;支持 ~ 展开", json!({ "session": sid, "local": { "type": "string", "description": "本机文件或目录的绝对路径" }, "remote": { "type": "string", "description": "远端目标文件或目录路径(支持 ~/...)" }, "overwrite": { "type": "boolean", "description": "远端文件已存在时是否覆盖,默认 true" } }), &["session", "local", "remote"]),
        tool("download_file", "经被接管会话的 SSH 连接通过 SFTP 下载远端文件或目录到本机(不自动 sudo)。local 为已存在目录或以 / 结尾时下载到该目录下;remote 支持 ~ 展开", json!({ "session": sid, "remote": { "type": "string", "description": "远端文件或目录路径(支持 ~/...)" }, "local": { "type": "string", "description": "本机目标文件或目录的绝对路径" }, "overwrite": { "type": "boolean", "description": "本机文件已存在时是否覆盖,默认 true" } }), &["session", "remote", "local"]),
        tool("ui_status", "查询当前被接管服务器会话的面板操控状态(是否聚焦、当前模式、是否暂停、焦点原点位置)", json!({ "session": sid }), &["session"]),
        tool("ui_pause", "暂停当前被接管会话的操控", json!({ "session": sid }), &["session"]),
        tool("ui_resume", "恢复当前被接管会话的操控", json!({ "session": sid }), &["session"]),
        tool("ui_mode", "在当前被接管的这一台服务器内部切换视图模式(terminal / sftp / manage),不会切换到其他服务器", json!({ "session": sid, "mode": { "type": "string", "enum": ["terminal", "sftp", "manage"], "description": "目标模式" } }), &["session", "mode"]),
        tool("ui_snapshot", "获取当前被接管服务器管理面板内容区的结构化 JSON 快照(必须处于「服务器」界面,否则先调 ui_mode 切到 manage;不含顶部标题栏与其他标签):包含当前页面业务数据 content 以及可见按钮/输入框/开关/卡片的 ref 与坐标", json!({ "session": sid, "interactive": { "type": "boolean", "description": "仅返回可交互控件,省略 content 业务摘要(默认 false)" } }), &["session"]),
        tool("ui_screenshot", "截取当前被接管服务器管理面板内容区画面(必须处于「服务器」界面;自动裁切掉顶部标题栏)并保存为 PNG 文件,返回路径与尺寸", json!({ "session": sid, "out": { "type": "string", "description": "可选输出 PNG 路径,默认存到系统临时目录" } }), &["session"]),
        tool("ui_move", "将可视化焦点原点平滑移动到当前服务器内容区的目标控件或坐标(触发真实 hover,禁止操作顶部标题栏)", json!({ "session": sid, "ref": { "type": "string", "description": "来自 ui_snapshot 的元素引用如 e1" }, "text": { "type": "string", "description": "按控件可见文案匹配" }, "x": { "type": "number" }, "y": { "type": "number" } }), &["session"]),
        tool("ui_click", "将焦点原点平滑移动到目标并点击(带点击波纹动画),支持 ref / text / (x,y),禁止操作顶部标题栏", json!({ "session": sid, "ref": { "type": "string", "description": "来自 ui_snapshot 的元素引用如 e1" }, "text": { "type": "string", "description": "按控件可见文案匹配" }, "x": { "type": "number" }, "y": { "type": "number" }, "right": { "type": "boolean", "description": "右键点击" }, "double": { "type": "boolean", "description": "双击" } }), &["session"]),
        tool("ui_scroll", "将焦点原点移动到目标区域并分帧平滑滚动(dy < 0 向下滚动,dy > 0 向上滚动)", json!({ "session": sid, "ref": { "type": "string" }, "text": { "type": "string" }, "x": { "type": "number" }, "y": { "type": "number" }, "dx": { "type": "number", "description": "水平滚动像素,默认 0" }, "dy": { "type": "number", "description": "垂直滚动像素,默认 -320(向下)" } }), &["session"]),
        tool("ui_drag", "按住左键将焦点原点在内容区从 (x1,y1) 平滑拖拽到 (x2,y2)", json!({ "session": sid, "x1": { "type": "number" }, "y1": { "type": "number" }, "x2": { "type": "number" }, "y2": { "type": "number" } }), &["session", "x1", "y1", "x2", "y2"]),
        tool("ui_type", "向当前聚焦的输入框逐字输入文本(支持中文与多行)", json!({ "session": sid, "text": { "type": "string" } }), &["session", "text"]),
        tool("ui_key", "向当前窗口发送按键或快捷键(enter/tab/esc/backspace/up/down/cmd+a/ctrl+c 等)", json!({ "session": sid, "key": { "type": "string" } }), &["session", "key"]),
    ])
}

/// `otter mcp`:stdio 上的 MCP 服务器。返回退出码。
pub fn run_mcp(args: &[String]) -> i32 {
    take_agent(args);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut client_name: Option<String> = None;
    let mut conn: Option<Conn> = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                if let Some(n) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
                    client_name = Some(n.to_string());
                }
                let ver = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2024-11-05");
                json!({ "protocolVersion": ver, "capabilities": { "tools": {} }, "serverInfo": { "name": "otter", "version": env!("CARGO_PKG_VERSION") } })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let known = tools().as_array().is_some_and(|a| a.iter().any(|t| t["name"] == name));
                let r = if !known {
                    Err(CallError { kind: "bad_request".into(), message: format!("未知工具 {name}") })
                } else {
                    if conn.is_none() {
                        match open_conn(client_name.as_deref()) {
                            Ok(c) => conn = Some(c),
                            Err(e) => {
                                reply(&mut out, id, tool_result(Err(e)));
                                continue;
                            }
                        }
                    }
                    let r = conn.as_mut().map(|c| c.call(name, args)).unwrap_or(Ok(Value::Null));
                    if r.as_ref().is_err_and(|e| e.kind == "not_running") {
                        conn = None;
                    }
                    r
                };
                tool_result(r)
            }
            // 通知(没有 id)不回
            _ if id.is_none() => continue,
            _ => {
                let _ = writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }));
                let _ = out.flush();
                continue;
            }
        };
        reply(&mut out, id, result);
    }
    0
}

fn reply(out: &mut std::io::Stdout, id: Option<Value>, result: Value) {
    if let Some(id) = id {
        let _ = writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let _ = out.flush();
    }
}

fn tool_result(r: Result<Value, CallError>) -> Value {
    match r {
        Ok(v) => {
            // 文本类结果直接给文本,其余给 JSON
            let text = match v.get("text").and_then(Value::as_str) {
                Some(t) if v.as_object().is_some_and(|o| o.len() == 1) => t.to_string(),
                _ => serde_json::to_string_pretty(&v).unwrap_or_default(),
            };
            json!({ "content": [{ "type": "text", "text": text }] })
        }
        Err(e) => json!({ "isError": true, "content": [{ "type": "text", "text": format!("{}: {}", e.kind, e.message) }] }),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn with_sudo_prepends_only_when_missing() {
        assert_eq!(super::with_sudo("systemctl restart nginx"), "sudo systemctl restart nginx");
        assert_eq!(super::with_sudo("sudo ls /root"), "sudo ls /root");
        assert_eq!(super::with_sudo("cd /x && sudo ls"), "cd /x && sudo ls");
        assert_eq!(super::with_sudo("echo pseudo-sudoku"), "sudo echo pseudo-sudoku");
        // su 自己就是提权,不再补 sudo
        assert_eq!(super::with_sudo("su -c 'apt-get update'"), "su -c 'apt-get update'");
    }

    use super::{CallError, tool_result, tools};

    #[test]
    fn tool_list_has_no_exec_and_all_require_valid_schema() {
        let t = tools();
        let names: Vec<&str> = t.as_array().unwrap().iter().filter_map(|x| x["name"].as_str()).collect();
        assert!(names.contains(&"takeover_begin") && names.contains(&"read_screen"));
        assert!(names.contains(&"upload_file") && names.contains(&"download_file"));
        assert!(names.contains(&"ui_mode") && names.contains(&"ui_snapshot") && names.contains(&"ui_click") && names.contains(&"ui_scroll"));
        assert!(!names.contains(&"ui_request") && !names.contains(&"ui_release"));
        assert!(!names.contains(&"exec"));
        for x in t.as_array().unwrap() {
            assert_eq!(x["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn local_paths_resolve_against_cwd_and_keep_trailing_slash() {
        let cwd = std::path::Path::new("/tmp/work");
        assert_eq!(super::resolve_local_path_from("/var/a.txt", cwd).unwrap(), "/var/a.txt");
        assert_eq!(super::resolve_local_path_from("a.txt", cwd).unwrap(), "/tmp/work/a.txt");
        assert_eq!(super::resolve_local_path_from("out/", cwd).unwrap(), "/tmp/work/out/");
        assert_eq!(super::resolve_local_path_from(".", cwd).unwrap(), "/tmp/work/.");
        assert!(super::resolve_local_path_from("   ", cwd).is_err());
    }

    #[test]
    fn errors_become_is_error_results() {
        let r = tool_result(Err(CallError { kind: "takeover_denied".into(), message: "x".into() }));
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().starts_with("takeover_denied"));
    }
}

fn print_ok(v: &Value) {
    match v.get("text").and_then(Value::as_str).or_else(|| v.get("output").and_then(Value::as_str)).or_else(|| v.get("screen").and_then(Value::as_str)) {
        Some(t) => println!("{t}"),
        None => println!("{}", serde_json::to_string(v).unwrap_or_default()),
    }
}

const ONCE_HELP: &str = "Taking over and releasing are separate commands: take over once, run as many commands as you like, release at the end.
The takeover is not tied to the command that created it (a token is kept under leases/ in Otter's data directory), so a failing command does not drop it.

Usage:
  otter takeover [options]          ask to take over a session (Otter shows a confirmation); stays held on success
  otter release [options]           hand the session back (sends no Ctrl+C)
  otter run [options] <command>     type a command, press Enter, wait for output, print it (needs a takeover)
  otter type [options] <text>       type text without pressing Enter
  otter key [options] <key>         press a key: enter tab esc up down ctrl+c ...
  otter screen [options]            print the current screen
  otter scroll [options] [lines]    print recent scrollback, 100 lines by default
  otter upload [options] <local> <remote>   upload a local file or directory over SFTP
  otter download [options] <remote> <local> download a remote file or directory over SFTP
Options:
  --session <id>     session id; default is the session the user is looking at (see: otter sessions)
  --reason <text>    required for takeover, --once, run --sudo and sudo: what you are doing; shown to the user in the confirmation
  --wait <regex>     run: wait until the new output matches (default: wait until output goes quiet)
  --idle <ms>        run: how long output must stay quiet, default 1000
  --timeout <ms>     run: longest wait, default 10000
  --agent <name>     required (every command): which agent you are, shown in the confirmation, overlay, tab tooltip and log; or set OTTER_AGENT
  --sudo             run: the command needs root; Otter prepends `sudo` if the command has none, and Otter asks the user once to approve typing the sudo password (you never see it)
  --no-overwrite     upload/download: fail if the destination file already exists (default: overwrite)
  --once             no persistent takeover: take over, act and release within this one command (asks every time)
A takeover ends after 30 minutes, or after 30 idle minutes; the user can stop it in Otter at any time.";

// ---- 持久接管的令牌:一条命令一个连接,令牌记在本机,下一条命令凭它继续 ----

fn lease_path(sid: u64) -> Option<std::path::PathBuf> {
    crate::ipc::data_dir().map(|d| d.join("leases").join(sid.to_string()))
}

fn lease_read(sid: u64) -> Option<String> {
    std::fs::read_to_string(lease_path(sid)?).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn lease_write(sid: u64, token: &str) {
    let Some(p) = lease_path(sid) else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&p, token).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn lease_clear(sid: u64) {
    if let Some(p) = lease_path(sid) {
        let _ = std::fs::remove_file(p);
    }
}

/// `--sudo` 时命令里没有 sudo 就在最前面补一个;已经带了就原样用(用户/agent 自己写的位置优先)。
fn with_sudo(cmd: &str) -> String {
    let has = cmd.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')).any(|w| w == "sudo" || w == "su");
    if has { cmd.to_string() } else { format!("sudo {}", cmd.trim_start()) }
}

/// `wait_for` 返回的屏幕最后一行像不像密码提示(含 password / 密码,冒号结尾)。服务端收到 `request_sudo` 时还会再看一遍。
fn at_password_prompt(v: &Value) -> bool {
    let text = v.get("screen").and_then(Value::as_str).or_else(|| v.get("output").and_then(Value::as_str)).unwrap_or("");
    text.lines().rev().find(|l| !l.trim().is_empty()).is_some_and(|l| { let l = l.trim().to_lowercase(); (l.ends_with(':') || l.ends_with('：')) && (l.contains("password") || l.contains("密码")) })
}

fn fail(e: &CallError) -> i32 {
    eprintln!("{}: {}", e.kind, e.message);
    match e.kind.as_str() {
        "not_running" => 3,
        "takeover_denied" => 4,
        _ => 1,
    }
}

/// 把 CLI 传入的本地路径按当前工作目录转成绝对路径(保留末尾 `/` 的目录语义,支持 `~/` 展开)。
fn resolve_local_path_from(raw: &str, cwd: &std::path::Path) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("本地路径不能为空".into());
    }
    let dir_hint = trimmed.ends_with('/') || trimmed.ends_with('\\');
    let expanded = if trimmed == "~" {
        std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| trimmed.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            Ok(home) => std::path::PathBuf::from(home).join(rest).to_string_lossy().into_owned(),
            Err(_) => trimmed.to_string(),
        }
    } else {
        trimmed.to_string()
    };
    let p = std::path::PathBuf::from(&expanded);
    let abs = if p.is_absolute() { p } else { cwd.join(p) };
    let mut s = abs.to_string_lossy().into_owned();
    if dir_hint && !s.ends_with('/') && !s.ends_with('\\') {
        s.push(std::path::MAIN_SEPARATOR);
    }
    Ok(s)
}

fn resolve_local_path(raw: &str) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("无法获取当前目录: {e}"))?;
    resolve_local_path_from(raw, &cwd)
}

/// `otter takeover|release|run|type|key|screen|scroll|upload|download`。
fn run_leased(cmd_name: &str, args: &[String]) -> i32 {
    let (mut sid, mut reason, mut pattern, mut idle, mut timeout, mut once, mut sudo, mut overwrite) = (None::<u64>, String::new(), None::<String>, 1000u64, 10_000u64, false, false, true);
    let mut rest: Vec<&str> = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--session" => sid = it.next().and_then(|v| v.parse().ok()),
            "--reason" => reason = it.next().cloned().unwrap_or_default(),
            "--wait" => pattern = it.next().cloned(),
            "--idle" => idle = it.next().and_then(|v| v.parse().ok()).unwrap_or(idle),
            "--timeout" => timeout = it.next().and_then(|v| v.parse().ok()).unwrap_or(timeout),
            "--once" => once = true,
            "--sudo" => sudo = true,
            "--no-overwrite" => overwrite = false,
            "-h" | "--help" => {
                println!("{ONCE_HELP}");
                return 0;
            }
            other => rest.push(other),
        }
    }
    let text = rest.join(" ");
    if matches!(cmd_name, "run" | "type" | "key") && text.is_empty() {
        eprintln!("{ONCE_HELP}");
        return 2;
    }
    if matches!(cmd_name, "upload" | "download") && rest.len() != 2 {
        eprintln!("usage: otter {} [options] {}", cmd_name, if cmd_name == "upload" { "<local> <remote>" } else { "<remote> <local>" });
        return 2;
    }
    // 接管和提权都必须说明要做什么,这句话会显示在用户的确认框里
    let needs_reason = cmd_name == "takeover" || cmd_name == "sudo" || once || (cmd_name == "run" && sudo);
    if needs_reason && reason.trim().is_empty() {
        eprintln!("bad_request: 必须用 --reason <说明> 告诉用户你要做什么(显示在确认框里)");
        return 2;
    }
    let mut c = match open_conn(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let sid = match sid {
        Some(s) => s,
        None => match c.call("get_focus", Value::Null).map(|v| v.get("session").and_then(Value::as_u64)) {
            Ok(Some(s)) => s,
            Ok(None) => {
                eprintln!("no session is open in Otter; pick one with --session (see: otter sessions)");
                return 1;
            }
            Err(e) => return fail(&e),
        },
    };

    // 申请接管:成功后把令牌记下来,命令结束也不放手
    if cmd_name == "takeover" {
        let token = lease_read(sid);
        let mut p = json!({ "session": sid, "lease": true, "reason": reason });
        if let Some(t) = &token {
            p["token"] = json!(t);
        }
        return match c.call("takeover_begin", p) {
            Ok(v) => {
                if let Some(l) = v.get("lease").and_then(Value::as_str) {
                    lease_write(sid, l);
                }
                println!("{}", json!({ "session": sid, "taken": true, "granted": v.get("granted"), "already": v.get("already") }));
                0
            }
            Err(e) => fail(&e),
        };
    }
    if cmd_name == "release" {
        let token = lease_read(sid);
        let r = c.call("takeover_end", json!({ "session": sid, "token": token }));
        lease_clear(sid);
        return match r {
            Ok(_) => {
                println!("{}", json!({ "session": sid, "released": true }));
                0
            }
            // 已经不在接管了(被用户停止、超时、App 重启)也算交还完成,只是提示一下
            Err(e) if matches!(e.kind.as_str(), "takeover_required" | "takeover_revoked" | "no_such_session") => {
                println!("{}", json!({ "session": sid, "released": false, "note": e.message }));
                0
            }
            Err(e) => fail(&e),
        };
    }

    // 其余命令:凭令牌操作;--once 时就地接管、结束时交还
    let token = if once {
        let begin = json!({ "session": sid, "reason": reason });
        if let Err(e) = c.call("takeover_begin", begin) {
            return fail(&e);
        }
        None
    } else {
        match lease_read(sid) {
            Some(t) => Some(t),
            None => {
                eprintln!("takeover_required: session {sid} is not taken over; run: otter takeover --session {sid}");
                return 1;
            }
        }
    };
    let with = |mut v: Value| {
        v["session"] = json!(sid);
        if let Some(t) = &token {
            v["token"] = json!(t);
        }
        v
    };
    let result = (|| match cmd_name {
        "screen" => c.call("read_screen", with(json!({}))),
        "scroll" => c.call("read_scrollback", with(json!({ "lines": rest.first().and_then(|n| n.parse::<u64>().ok()).unwrap_or(100) }))),
        "type" => c.call("send_input", with(json!({ "text": text, "execute": false }))),
        "key" => c.call("send_key", with(json!({ "key": text }))),
        "sudo" => c.call("request_sudo", with(json!({ "reason": reason }))),
        "upload" => {
            let local = resolve_local_path(rest[0]).map_err(|m| CallError { kind: "bad_request".into(), message: m })?;
            let remote = rest[1];
            c.call("upload_file", with(json!({ "local": local, "remote": remote, "overwrite": overwrite })))
        }
        "download" => {
            let remote = rest[0];
            let local = resolve_local_path(rest[1]).map_err(|m| CallError { kind: "bad_request".into(), message: m })?;
            c.call("download_file", with(json!({ "remote": remote, "local": local, "overwrite": overwrite })))
        }
        _ => {
            let text = if sudo { with_sudo(&text) } else { text.clone() };
            let sent = c.call("send_input", with(json!({ "text": text, "execute": true })))?;
            let wait = || {
                let mut w = with(json!({ "timeout_ms": timeout }));
                // 带上命令开始的位置,返回的 output 就只有这条命令之后的新内容
                if let Some(m) = sent.get("mark") {
                    w["since"] = m.clone();
                }
                match &pattern {
                    Some(p) => w["pattern"] = json!(p),
                    None => w["idle_ms"] = json!(idle),
                }
                w
            };
            let mut r = c.call("wait_for", wait())?;
            // sudo 停在固定提示语上:请用户同意,Otter 代填密码,再接着等命令跑完
            for _ in 0..3 {
                if !sudo || !at_password_prompt(&r) {
                    break;
                }
                c.call("request_sudo", with(json!({ "reason": reason })))?;
                r = c.call("wait_for", wait())?;
            }
            Ok(r)
        }
    })();
    if once {
        let _ = c.call("takeover_end", json!({ "session": sid }));
    }
    match result {
        Ok(v) => {
            print_ok(&v);
            if v.get("timeout").and_then(Value::as_bool) == Some(true) {
                eprintln!("(timed out waiting; the output above is what was on screen)");
            }
            0
        }
        Err(e) => {
            // 接管已经没了:令牌作废,告诉 agent 重新接管
            if matches!(e.kind.as_str(), "takeover_required" | "takeover_revoked" | "no_such_session") {
                lease_clear(sid);
                eprintln!("{}: {} (token discarded; to continue run: otter takeover --session {sid})", e.kind, e.message);
                return 1;
            }
            fail(&e)
        }
    }
}

// ---- 面板 UI 操控子命令: `otter ui <subcommand>`(复用单服务器 `otter takeover` 权限) ----

const UI_HELP: &str = "Panel UI Control (reuses the same `otter takeover` permission; scoped to that single server, header hidden):

Usage:
  otter ui status [--session <id>]                                               show active/mode/paused/cursor state
  otter ui pause | resume [--session <id>]                                       pause or resume takeover
  otter ui mode [--session <id>] <terminal|sftp|manage>                          switch mode within the taken-over server
  otter ui snapshot [--session <id>] [--interactive]                             structured JSON of content-area controls & data
  otter ui screenshot [--session <id>] [--out <path.png>]                        capture content-area PNG (header cropped)
  otter ui move [--session <id>] (<x> <y> | --ref <eN> | --text <label>)         smoothly move focus dot
  otter ui click [--session <id>] (<x> <y> | --ref <eN> | --text <label>) [--right] [--double]
  otter ui scroll [--session <id>] [<x> <y> | --ref <eN> | --text <label>] [--dx <n>] [--dy <n>]
  otter ui drag [--session <id>] <x1> <y1> <x2> <y2>                             smoothly drag
  otter ui type [--session <id>] <text>                                          type text into focused input
  otter ui key [--session <id>] <key>                                            press key or shortcut";

fn run_ui(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        println!("{UI_HELP}");
        return 0;
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{UI_HELP}");
        return 0;
    }
    let raw_rest = &args[1..];
    if raw_rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{UI_HELP}");
        return 0;
    }
    // 提前抽出 `--session <id>`
    let mut sid: Option<u64> = None;
    let mut rest_args: Vec<String> = Vec::with_capacity(raw_rest.len());
    let mut it = raw_rest.iter();
    while let Some(a) = it.next() {
        if a == "--session" {
            sid = it.next().and_then(|v| v.parse().ok());
        } else {
            rest_args.push(a.clone());
        }
    }

    let mut c = match open_conn(None) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };

    let sid = match sid {
        Some(s) => s,
        None => match c.call("get_focus", Value::Null).map(|v| v.get("session").and_then(Value::as_u64)) {
            Ok(Some(s)) => s,
            Ok(None) => {
                eprintln!("no session is open in Otter; pick one with --session (see: otter sessions)");
                return 1;
            }
            Err(e) => return fail(&e),
        },
    };

    let Some(token) = lease_read(sid) else {
        eprintln!("takeover_required: session {sid} is not taken over; run: otter takeover --session {sid} --reason \"...\"");
        return 1;
    };

    let mut params = json!({ "session": sid, "token": token });
    let method = match sub {
        "status" => "ui_status",
        "pause" => "ui_pause",
        "resume" => "ui_resume",
        "mode" => {
            let Some(m) = rest_args.first() else {
                eprintln!("usage: otter ui mode [--session <id>] <terminal|sftp|manage>");
                return 2;
            };
            params["mode"] = json!(m);
            "ui_mode"
        }
        "snapshot" => {
            if rest_args.iter().any(|a| a == "--interactive") {
                params["interactive"] = json!(true);
            }
            "ui_snapshot"
        }
        "screenshot" => {
            let mut it = rest_args.iter();
            while let Some(a) = it.next() {
                if a == "--out" {
                    if let Some(path) = it.next() {
                        match resolve_local_path(path) {
                            Ok(abs) => params["out"] = json!(abs),
                            Err(m) => {
                                eprintln!("bad_request: {m}");
                                return 2;
                            }
                        }
                    }
                }
            }
            "ui_screenshot"
        }
        "move" | "click" => {
            let mut nums: Vec<f64> = Vec::new();
            let mut it = rest_args.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--ref" => {
                        if let Some(v) = it.next() {
                            params["ref"] = json!(v);
                        }
                    }
                    "--text" => {
                        if let Some(v) = it.next() {
                            params["text"] = json!(v);
                        }
                    }
                    "--right" => params["right"] = json!(true),
                    "--double" => params["double"] = json!(true),
                    other => match other.parse::<f64>() {
                        Ok(n) => nums.push(n),
                        Err(_) => {
                            eprintln!("unknown argument: {other}\n{UI_HELP}");
                            return 2;
                        }
                    },
                }
            }
            if nums.len() >= 2 {
                params["x"] = json!(nums[0]);
                params["y"] = json!(nums[1]);
            }
            if sub == "move" { "ui_move" } else { "ui_click" }
        }
        "scroll" => {
            let mut nums: Vec<f64> = Vec::new();
            let mut it = rest_args.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--ref" => {
                        if let Some(v) = it.next() {
                            params["ref"] = json!(v);
                        }
                    }
                    "--text" => {
                        if let Some(v) = it.next() {
                            params["text"] = json!(v);
                        }
                    }
                    "--dx" => {
                        if let Some(v) = it.next().and_then(|s| s.parse::<f64>().ok()) {
                            params["dx"] = json!(v);
                        }
                    }
                    "--dy" => {
                        if let Some(v) = it.next().and_then(|s| s.parse::<f64>().ok()) {
                            params["dy"] = json!(v);
                        }
                    }
                    other => match other.parse::<f64>() {
                        Ok(n) => nums.push(n),
                        Err(_) => {
                            eprintln!("unknown argument: {other}\n{UI_HELP}");
                            return 2;
                        }
                    },
                }
            }
            if nums.len() >= 2 {
                params["x"] = json!(nums[0]);
                params["y"] = json!(nums[1]);
            }
            "ui_scroll"
        }
        "drag" => {
            let nums: Vec<f64> = rest_args.iter().filter_map(|s| s.parse::<f64>().ok()).collect();
            if nums.len() != 4 {
                eprintln!("usage: otter ui drag [--session <id>] <x1> <y1> <x2> <y2>");
                return 2;
            }
            params["x1"] = json!(nums[0]);
            params["y1"] = json!(nums[1]);
            params["x2"] = json!(nums[2]);
            params["y2"] = json!(nums[3]);
            "ui_drag"
        }
        "type" => {
            let text = rest_args.join(" ");
            if text.is_empty() {
                eprintln!("usage: otter ui type [--session <id>] <text>");
                return 2;
            }
            params["text"] = json!(text);
            "ui_type"
        }
        "key" => {
            let key = rest_args.join(" ");
            if key.is_empty() {
                eprintln!("usage: otter ui key [--session <id>] <key>");
                return 2;
            }
            params["key"] = json!(key);
            "ui_key"
        }
        other => {
            eprintln!("unknown ui subcommand: {other}\n\n{UI_HELP}");
            return 2;
        }
    };

    match c.call(method, params) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            if matches!(e.kind.as_str(), "takeover_required" | "takeover_revoked" | "no_such_session") {
                lease_clear(sid);
            }
            fail(&e)
        }
    }
}

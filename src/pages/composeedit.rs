//! 编辑堆栈的 compose 文件。
//!
//! 文件位置从容器标签里读(`docker inspect`),内容用 SSH 读写;保存只写文件,
//! 「重新部署」另外一个按钮(`docker compose up -d`),确认后才会影响正在运行的服务。

use gpui_kit::component::input::{Editor, EditorState, InputState};

use super::super::*;
use super::dockerpages::DockAsk;
use crate::ctfiles::CtKind;
use crate::docker::Action;
use crate::i18n::{is_en, tr};
use crate::sysops::{self, Job, Kind};

#[derive(Default)]
pub(crate) enum Phase {
    /// 读文件位置 / 文件内容中
    #[default]
    Loading,
    Ready,
    Err(String),
}

/// 新建堆栈
#[derive(Default)]
pub(crate) struct CreateUi {
    open: bool,
    name: Option<Entity<InputState>>,
    path: Option<Entity<InputState>>,
    /// 上一次自动填进「存储地址」的值:地址还等于它,说明用户没改过,可以跟着名称变
    last_auto: String,
    editor: Option<Entity<EditorState>>,
    env_editor: Option<Entity<EditorState>>,
    tab: Tab,
    creating: bool,
    /// 上一次创建已经把文件写到服务器上(启动失败):再次创建时覆盖它
    written: bool,
}

const DEFAULT_ROOT: &str = "/opt/otter/docker/compose";

const NEW_TEMPLATE: &str = "services:
  app:
    image: nginx:alpine
    restart: unless-stopped
    ports:
      - \"8080:80\"
";

#[derive(Clone, Copy, PartialEq, Default)]
enum Tab {
    #[default]
    Compose,
    Env,
}

#[derive(Default)]
pub(crate) struct CompUi {
    tab: Tab,
    /// env 文件:路径、内容状态(切到这个标签才读)、编辑器、原内容、写入要不要管理员权限
    env_path: String,
    env_started: bool,
    env_phase: Phase,
    env_missing: bool,
    env_root: bool,
    env_retried: bool,
    env_editor: Option<Entity<EditorState>>,
    env_orig: String,
    /// 正在编辑的堆栈
    open: Option<String>,
    phase: Phase,
    /// compose 文件和它所在的目录
    path: String,
    dir: String,
    /// 堆栈由多个文件组成时,其余的文件(这里只编辑第一个)
    others: Vec<String>,
    /// 启动时指定的 env 文件(`--env-file`),重新部署要原样带上
    envs: Vec<String>,
    /// 写入时要不要用管理员权限(文件当前登录用户写不了)
    root: bool,
    /// 读文件时已经用过管理员权限重试
    retried: bool,
    /// 文件在服务器上找不到时已经试过「容器内路径 → 宿主机路径」的换算
    map_tried: bool,
    /// 正在做路径换算(收到的结果是宿主机路径,不是文件内容)
    mapping: bool,
    /// 路径是换算来的:这是 compose 标签里记录的原路径(在管理器容器里),这时只读
    mapped: Option<String>,
    editor: Option<Entity<EditorState>>,
    /// 重新部署时强制拉取最新镜像
    pull: bool,
    /// 「应用」正在执行(收到结果后关闭抽屉或恢复按钮)
    pub(super) applying: bool,
    /// 「应用」开始的时间,底部状态条显示已用时
    pub(super) applying_since: Option<std::time::Instant>,
    pub(super) create: CreateUi,
    /// 打开(或上次保存)时的内容,用来判断有没有改动
    orig: String,
}

/// `docker inspect` 读 compose 标签:`文件1,文件2|工作目录`
/// 文件列表|工作目录|env 文件列表(旧版 compose 没有最后一项)
const LABEL_FMT: &str = r#"{{index .Config.Labels "com.docker.compose.project.config_files"}}|{{index .Config.Labels "com.docker.compose.project.working_dir"}}|{{index .Config.Labels "com.docker.compose.project.environment_file"}}"#;

/// 读文件内容:第一行标出当前用户能不能写它(`@@W` 能 / `@@R` 不能),后面是内容;
/// 找不到(`@@M`)或读不了(`@@D`)时只有这一行,不能当成空文件
pub(crate) fn read_script(path: &str) -> String {
    let q = sysops::quote(path);
    format!(
        "f={q}; if [ -w \"$f\" ]; then w=W; else w=R; fi; if [ -f \"$f\" ] && [ -r \"$f\" ]; then echo \"@@$w\"; cat -- \"$f\"; elif [ -e \"$f\" ]; then echo '@@D'; else echo '@@M'; fi"
    )
}

/// 堆栈由容器里的管理器(Dockge、Arcane 等)创建时,compose 标签里记的是容器内的路径。
/// 在所有运行中容器的挂载里找最长的、是这个路径前缀的目标目录,换算成宿主机路径;换算不了不输出
pub(crate) fn map_script(path: &str) -> String {
    const S: &str = r#"p=@P@; D=docker; $D ps -q >/dev/null 2>&1 || D='sudo -n docker'; for c in $($D ps -q 2>/dev/null); do $D inspect -f '{{range .Mounts}}{{.Destination}}|{{.Source}}{{"\n"}}{{end}}' "$c" 2>/dev/null; done | awk -F'|' -v p="$p" 'NF>=2 && $1!="" && (p==$1 || index(p,$1"/")==1) { if (length($1)>l) { l=length($1); s=$2 } } END { if (l) print s substr(p,l+1) }'"#;
    S.replace("@P@", &sysops::quote(path))
}

/// 读 env 文件:第一行 `@@W`/`@@R` 同上(文件不存在时看目录能不能写),`@@N` 表示文件不存在,后面是内容
fn env_read_script(path: &str) -> String {
    let q = sysops::quote(path);
    format!(
        "f={q}; if [ -e \"$f\" ]; then t=\"$f\"; else t=$(dirname -- \"$f\"); fi; if [ -w \"$t\" ]; then w=W; else w=R; fi; if [ -e \"$f\" ]; then echo \"@@$w\"; else echo \"@@N$w\"; fi; if [ -f \"$f\" ]; then cat -- \"$f\"; fi"
    )
}

/// 写文件:用 `cat >` 原地写入,保留文件的属主和权限
fn write_script(path: &str) -> String {
    let q = sysops::quote(path);
    format!("f={q}; cat > \"$f\"")
}

impl Home {
    fn comp_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref())
    }

    pub(crate) fn comp_open(&mut self, stack: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.comp.editor.is_none() {
            let ed = cx.new(|cx| EditorState::new(window, cx).language("yaml").line_number(true));
            cx.observe(&ed, |_, _, cx| cx.notify()).detach();
            self.dock.comp.editor = Some(ed);
        }
        if self.dock.comp.env_editor.is_none() {
            let ed = cx.new(|cx| EditorState::new(window, cx).language("yaml").line_number(true));
            cx.observe(&ed, |_, _, cx| cx.notify()).detach();
            self.dock.comp.env_editor = Some(ed);
        }
        let c = &mut self.dock.comp;
        c.tab = Tab::Compose;
        c.env_path.clear();
        c.env_started = false;
        c.env_phase = Phase::Loading;
        c.env_missing = false;
        c.env_root = false;
        c.env_retried = false;
        c.env_orig.clear();
        if let Some(ed) = c.env_editor.clone() {
            ed.update(cx, |s, cx| s.set_value("", window, cx));
        }
        c.open = Some(stack.to_string());
        c.phase = Phase::Loading;
        c.path.clear();
        c.dir.clear();
        c.others.clear();
        c.envs.clear();
        c.root = false;
        c.retried = false;
        c.map_tried = false;
        c.mapping = false;
        c.mapped = None;
        c.pull = false;
        c.applying = false;
        c.orig.clear();
        if let Some(ed) = c.editor.clone() {
            ed.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if self.demo {
            let (path, dir) = (format!("/opt/stacks/{stack}/docker-compose.yml"), format!("/opt/stacks/{stack}"));
            self.comp_ready(path, dir, DEMO_COMPOSE.replace("{name}", stack), false, window, cx);
            return;
        }
        let name = self.dock.snap.containers.iter().find(|c| c.project.as_deref() == Some(stack)).map(|c| c.name.clone());
        match (name, self.comp_docker()) {
            (Some(n), Some(d)) => d.ct_load(CtKind::Compose, stack, ["inspect", "-f", LABEL_FMT, &n].map(String::from).to_vec(), false),
            // 没有容器的堆栈(创建时启动失败留下的):文件在 Otter 的固定位置,直接读
            (None, Some(d)) if self.dock.snap.idle.iter().any(|n| n == stack) => {
                let dir = crate::srvdata::compose_dir(stack);
                let path = format!("{dir}/docker-compose.yml");
                d.sys_load(Kind::ComposeFile, &read_script(&path), false);
                self.dock.comp.path = path;
                self.dock.comp.dir = dir;
            }
            _ => self.dock.comp.phase = Phase::Err(tr("找不到这个堆栈的容器", "No container found for this stack").into()),
        }
        // 丢掉上次没取走的结果
        if let Some(d) = self.comp_docker() {
            let _ = d.sys_take(Kind::ComposeFile);
            let _ = d.sys_take(Kind::ComposeEnv);
        }
        cx.notify();
    }

    /// 收到「应用」的结果:成功关闭抽屉,失败恢复按钮(失败原因由通知条显示)
    pub(super) fn comp_applied(&mut self, notice: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock.comp.create.creating {
            if notice.starts_with("已创建") {
                self.dock.comp.create.creating = false;
                self.dock.comp.create.open = false;
                cx.notify();
            } else if notice.starts_with("创建失败") {
                self.dock.comp.create.creating = false;
                // 文件已经写下去了:再点「创建」要允许覆盖它,并把问题标在编辑器里
                if notice.contains("文件已写入") {
                    self.dock.comp.create.written = true;
                    self.create_mark_issue(notice, window, cx);
                }
            }
        }
        if !self.dock.comp.applying {
            return;
        }
        if notice.starts_with("已应用") {
            self.dock.comp.applying = false;
            self.comp_close(cx);
        } else if notice.starts_with("应用失败") {
            self.dock.comp.applying = false;
        }
    }

    fn comp_close(&mut self, cx: &mut Context<Self>) {
        self.dock.comp.open = None;
        cx.notify();
    }

    fn comp_ready(&mut self, path: String, dir: String, text: String, root: bool, window: &mut Window, cx: &mut Context<Self>) {
        let c = &mut self.dock.comp;
        c.path = path;
        c.dir = dir;
        c.env_path = match c.envs.first() {
            Some(e) if e.starts_with('/') => e.clone(),
            Some(e) => format!("{}/{e}", c.dir),
            None => format!("{}/.env", c.dir),
        };
        c.root = root;
        c.orig = text.clone();
        c.phase = Phase::Ready;
        if let Some(ed) = c.editor.clone() {
            ed.update(cx, |s, cx| s.set_value(&text, window, cx));
            let f = ed.focus_handle(cx);
            window.focus(&f, cx);
        }
    }

    fn comp_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let c = &mut self.dock.comp;
        if !matches!(c.phase, Phase::Ready) {
            return;
        }
        c.tab = tab;
        if tab == Tab::Env && !c.env_started {
            c.env_started = true;
            c.env_phase = Phase::Loading;
            if self.demo {
                self.env_ready("TZ=Asia/Shanghai\nPOSTGRES_PASSWORD=example\n".into(), false, false, window, cx);
            } else {
                let script = env_read_script(&self.dock.comp.env_path);
                if let Some(d) = self.comp_docker() {
                    d.sys_load(Kind::ComposeEnv, &script, false);
                }
            }
        }
        cx.notify();
    }

    fn env_ready(&mut self, text: String, missing: bool, root: bool, window: &mut Window, cx: &mut Context<Self>) {
        let c = &mut self.dock.comp;
        c.env_phase = Phase::Ready;
        c.env_missing = missing;
        c.env_root = root;
        c.env_orig = text.clone();
        if let Some(ed) = c.env_editor.clone() {
            ed.update(cx, |s, cx| s.set_value(&text, window, cx));
            if c.tab == Tab::Env {
                let f = ed.focus_handle(cx);
                window.focus(&f, cx);
            }
        }
    }

    fn env_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.demo || !self.dock.comp.env_started || !matches!(self.dock.comp.env_phase, Phase::Loading) {
            return;
        }
        let Some(res) = self.comp_docker().and_then(|d| d.sys_take(Kind::ComposeEnv)) else { return };
        match res {
            Ok(t) => {
                let (head, body) = t.split_once('\n').unwrap_or((t.as_str(), ""));
                let head = head.trim();
                let (missing, root) = (head.starts_with("@@N"), head.ends_with('R') || self.dock.comp.env_retried);
                self.env_ready(body.to_string(), missing, root, window, cx);
            }
            Err(e) if !self.dock.comp.env_retried && e.to_lowercase().contains("permission") => {
                self.dock.comp.env_retried = true;
                let script = env_read_script(&self.dock.comp.env_path);
                if let Some(d) = self.comp_docker() {
                    d.sys_load(Kind::ComposeEnv, &script, true);
                }
            }
            Err(e) => self.dock.comp.env_phase = Phase::Err(e),
        }
    }

    /// 每次渲染前调用:收后台读到的文件位置和内容
    pub(crate) fn comp_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.create_sync(window, cx);
        self.api_sync(window, cx);
        let Some(stack) = self.dock.comp.open.clone() else { return };
        self.env_sync(window, cx);
        if self.demo || !matches!(self.dock.comp.phase, Phase::Loading) {
            return;
        }
        let info = self.comp_docker().and_then(|d| d.ct_take(CtKind::Compose));
        if let Some((tag, res)) = info {
            if tag == stack {
                match res {
                    Err(e) => self.dock.comp.phase = Phase::Err(e),
                    Ok(t) => {
                        let mut parts = t.trim().splitn(3, '|');
                        let (files, dir, envs) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                        self.dock.comp.envs = envs.split(',').map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect();
                        let mut list = files.split(',').map(str::trim).filter(|f| !f.is_empty());
                        match list.next() {
                            None => self.dock.comp.phase = Phase::Err(tr("这个堆栈的容器没有记录 compose 文件的位置,可能不是用 docker compose 启动的", "This stack's containers have no recorded compose file path; it may not have been started with docker compose").into()),
                            Some(first) if !first.starts_with('/') => self.dock.comp.phase = Phase::Err(if is_en() { format!("Compose file path is not absolute: {first}") } else { format!("compose 文件路径不是绝对路径:{first}") }),
                            Some(first) => {
                                self.dock.comp.path = first.to_string();
                                self.dock.comp.dir = if dir.is_empty() { first.rsplit_once('/').map(|x| x.0.to_string()).unwrap_or_default() } else { dir.to_string() };
                                self.dock.comp.others = list.map(String::from).collect();
                                let script = read_script(first);
                                if let Some(d) = self.comp_docker() {
                                    d.sys_load(Kind::ComposeFile, &script, false);
                                }
                            }
                        }
                    }
                }
            }
        }
        let file = self.comp_docker().and_then(|d| d.sys_take(Kind::ComposeFile));
        if let Some(res) = file {
            if self.dock.comp.mapping {
                self.comp_mapped(res);
                return;
            }
            match res {
                Ok(t) if !matches!(t.lines().next().map(str::trim), Some("@@M" | "@@D")) => {
                    let (head, body) = t.split_once('\n').unwrap_or((t.as_str(), ""));
                    let (path, dir, root) = (self.dock.comp.path.clone(), self.dock.comp.dir.clone(), head.trim() == "@@R" || self.dock.comp.retried);
                    self.comp_ready(path, dir, body.to_string(), root, window, cx);
                }
                // 找不到或读不了:先用管理员权限再读一次(目录可能当前用户进不去)
                _ if !self.dock.comp.retried => {
                    self.dock.comp.retried = true;
                    let script = read_script(&self.dock.comp.path);
                    if let Some(d) = self.comp_docker() {
                        d.sys_load(Kind::ComposeFile, &script, true);
                    }
                }
                // 还是不行:路径可能是管理器容器里的路径,试着换算成宿主机路径
                _ if !self.dock.comp.map_tried => {
                    self.dock.comp.map_tried = true;
                    self.dock.comp.mapping = true;
                    let script = map_script(&self.dock.comp.path);
                    if let Some(d) = self.comp_docker() {
                        d.sys_load(Kind::ComposeFile, &script, false);
                    }
                }
                _ => self.comp_not_found(),
            }
        }
    }

    fn comp_not_found(&mut self) {
        let path = self.dock.comp.path.clone();
        self.dock.comp.phase = Phase::Err(if is_en() {
            format!("Cannot read compose file: {path}\nIt may be a path inside a manager container (Dockge, Arcane, etc.) that does not exist on the host, and no matching mount was found.")
        } else {
            format!("读不到 compose 文件:{path}\n它可能是管理这个堆栈的容器(Dockge、Arcane 等)里的路径,服务器上没有这个文件,也没有找到对应的挂载目录。")
        });
    }

    /// 路径换算的结果:换算出了不同的宿主机路径就改读它,并进入只读模式
    fn comp_mapped(&mut self, res: Result<String, String>) {
        let c = &mut self.dock.comp;
        c.mapping = false;
        let host = res.ok().map(|t| t.trim().to_string()).filter(|h| h.starts_with('/') && *h != c.path);
        let Some(host) = host else {
            self.comp_not_found();
            return;
        };
        let orig = std::mem::replace(&mut c.path, host.clone());
        // 工作目录按同样的偏移换算,算不出来就取文件所在目录
        let old_dir = std::mem::take(&mut c.dir);
        let new_dir = orig
            .strip_prefix(old_dir.as_str())
            .and_then(|suffix| host.strip_suffix(suffix))
            .map(String::from)
            .unwrap_or_else(|| host.rsplit_once('/').map(|x| x.0.to_string()).unwrap_or_default());
        for e in c.envs.iter_mut() {
            if let Some(rest) = e.strip_prefix(old_dir.as_str()).filter(|_| !old_dir.is_empty()) {
                *e = format!("{new_dir}{rest}");
            }
        }
        c.dir = new_dir;
        c.mapped = Some(orig);
        c.retried = false;
        let script = read_script(&host);
        if let Some(d) = self.comp_docker() {
            d.sys_load(Kind::ComposeFile, &script, false);
        }
    }

    fn tab_text(&self, tab: Tab, cx: &App) -> String {
        let c = &self.dock.comp;
        let ed = if tab == Tab::Env { &c.env_editor } else { &c.editor };
        ed.as_ref().map(|e| e.read(cx).value().to_string()).unwrap_or_default()
    }

    /// 这个标签的内容有没有改动(env 没读出来就没有改动)
    fn tab_dirty(&self, tab: Tab, cx: &App) -> bool {
        let c = &self.dock.comp;
        match tab {
            Tab::Compose => matches!(c.phase, Phase::Ready) && self.tab_text(tab, cx) != c.orig,
            Tab::Env => c.env_started && matches!(c.env_phase, Phase::Ready) && self.tab_text(tab, cx) != c.env_orig,
        }
    }

    fn comp_dirty(&self, cx: &App) -> bool {
        self.tab_dirty(self.dock.comp.tab, cx)
    }

    /// 路径是换算来的(文件属于管理器容器):只读,避免应用时相对路径指向别处
    fn comp_readonly_notice(&mut self, cx: &mut Context<Self>) -> bool {
        if self.dock.comp.mapped.is_none() {
            return false;
        }
        self.dock.notice = Some((tr("这个堆栈由容器里的管理器管理,这里只读;请在管理器里修改", "This stack is managed by a containerized manager and is read-only here; edit it in the manager instead").into(), std::time::Instant::now()));
        cx.notify();
        true
    }

    fn tab_save(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.comp_readonly_notice(cx) {
            return;
        }
        let mut text = self.tab_text(tab, cx);
        if tab == Tab::Compose && text.trim().is_empty() {
            self.dock.notice = Some((tr("compose 文件不能是空的", "Compose file cannot be empty").into(), std::time::Instant::now()));
            cx.notify();
            return;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let c = &mut self.dock.comp;
        let (path, root) = if tab == Tab::Env {
            c.env_orig = text.clone();
            c.env_missing = false;
            (c.env_path.clone(), c.env_root)
        } else {
            c.orig = text.clone();
            (c.path.clone(), c.root)
        };
        let job = Job { label: tr("保存", "Save").into(), target: path.clone(), script: write_script(&path), root, input: Some(text), reload: None, guard: None, secs: 0, calm: false };
        self.dock_act(Action::Sys(job), cx);
    }

    fn comp_save(&mut self, cx: &mut Context<Self>) {
        self.tab_save(self.dock.comp.tab, cx);
    }

    fn comp_redeploy(&mut self, cx: &mut Context<Self>) {
        let Some(stack) = self.dock.comp.open.clone() else { return };
        if self.comp_readonly_notice(cx) {
            return;
        }
        // 有没保存的修改先保存;确认弹窗要等用户点,写文件早就完成了
        for tab in [Tab::Compose, Tab::Env] {
            if self.tab_dirty(tab, cx) {
                self.tab_save(tab, cx);
            }
        }
        let action = Action::ComposeUp { project: stack.clone(), dir: self.dock.comp.dir.clone(), files: std::iter::once(self.dock.comp.path.clone()).chain(self.dock.comp.others.clone()).collect(), envs: self.dock.comp.envs.clone(), pull: self.dock.comp.pull };
        self.ask(
            DockAsk {
                title: tr("应用到堆栈", "Apply to Stack"),
                tile: IconName::Layers,
                name: stack,
                detail: "Docker Compose",
                body: tr("按 compose 文件和 env 重新创建有变化的服务,这些服务会短暂重启;没有变化的服务不受影响", "Recreates changed services based on the compose and .env files; unchanged services are unaffected"),
                label: tr("应用", "Apply"),
                action,
                list: Vec::new(),
            },
            cx,
        );
    }

    /// 编辑抽屉
    pub(crate) fn comp_dialog(&self, window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let stack = self.dock.comp.open.clone()?;
        let c = &self.dock.comp;
        let tab = c.tab;
        let (phase, editor, path) = if tab == Tab::Env { (&c.env_phase, c.env_editor.clone(), &c.env_path) } else { (&c.phase, c.editor.clone(), &c.path) };
        let ready = matches!(phase, Phase::Ready);
        let dirty = self.comp_dirty(cx);
        let w = (f32::from(window.viewport_size().width) * 0.62).clamp(520.0, 820.0);
        let sub = if path.is_empty() { tr("正在读取…", "Loading…").to_string() } else { path.clone() };
        let info = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .gap(px(12.0))
            .mx(px(16.0))
            .mt(px(14.0))
            .child(field_col(tr("堆栈名称", "Stack Name"), Some(190.0), crate::ui::field_static(stack.clone(), false)))
            .child(field_col(tr("文件路径", "File Path"), None, crate::ui::field_static(sub, true)));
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
            .child(icon(IconName::Layers, 16.0, c::secondary()))
            .child(div().flex_shrink_0().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(if is_en() { format!("Edit {stack}") } else { format!("编辑 {stack}") }))
            .child(div().w(px(4.0)))
            .child(super::syspages::chip(("comp-tab", 0), "Compose", tab == Tab::Compose).on_click(cx.listener(|this, _, window, cx| this.comp_tab(Tab::Compose, window, cx))))
            .child(super::syspages::chip(("comp-tab", 1), ".env", tab == Tab::Env).on_click(cx.listener(|this, _, window, cx| this.comp_tab(Tab::Env, window, cx))))
            .child(div().flex_1())
            .child(super::syspages::tip(super::dockerpages::icon_btn(("comp-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.comp_close(cx))), tr("关闭", "Close")));
        let hint = if ready && tab == Tab::Compose {
            match (&c.mapped, managed_hint(&c.path, c.others.len())) {
                (Some(orig), h) => Some(if is_en() {
                    format!("This stack is managed by a containerized manager (label path: {orig}). Showing the mapped host file as read-only; edit it in the manager.{}", h.map(|h| format!("\n{h}")).unwrap_or_default())
                } else {
                    format!("这个堆栈由容器里的管理器管理,标签里记的路径是 {orig}(在那个容器里),这里显示的是它在服务器上对应的文件,只读。请在管理器里修改{}", h.map(|h| format!("\n{h}")).unwrap_or_default())
                }),
                (None, h) => h,
            }
        } else if ready && c.env_missing {
            Some(tr("这个 env 文件还不存在,保存时会创建", "This .env file does not exist yet and will be created on save").to_string())
        } else {
            None
        };
        let hint = hint.map(|h| {
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .mx(px(16.0))
                .mt(px(12.0))
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::warn().opacity(0.12))
                .child(div().pt(px(1.0)).child(icon(IconName::TriangleAlert, 14.0, c::warn())))
                .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(h))
        });
        let body: AnyElement = match phase {
            Phase::Loading => crate::ui::loading(tr("正在读取…", "Loading…")).into_any_element(),
            Phase::Err(e) => div()
                .flex_1()
                .px(px(32.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(icon(IconName::TriangleAlert, 24.0, c::warn()))
                .child(div().text_center().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(e.clone()))
                .into_any_element(),
            Phase::Ready => div()
                .flex_1()
                .min_h_0()
                .mt(px(14.0))
                .border_t_1()
                .border_color(c::border())
                .bg(c::bg())
                .overflow_hidden()
                .children(editor.map(|e| Editor::new(&e).appearance(false).bordered(false).h_full()))
                .into_any_element(),
        };
        let applying = c.applying;
        let on = c.pull;
        let pull = div()
            .id("comp-pull")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .child(
                div()
                    .size(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .border_1()
                    .when(on, |d| d.bg(c::accent()).border_color(c::accent()))
                    .when(!on, |d| d.border_color(c::field_border()))
                    .children(on.then(|| icon(IconName::Check, 12.0, c::on_accent()))),
            )
            .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("强制拉取镜像", "Force pull images")))
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.comp.pull = !this.dock.comp.pull;
                cx.notify();
            }));
        let save = div()
            .id("comp-save")
            .h(px(34.0))
            .px(px(16.0))
            .flex()
            .items_center()
            .rounded(px(t::RADIUS_MD))
            .text_size(px(t::TYPE_CONTROL))
            .font_weight(FontWeight::SEMIBOLD)
            .when(ready && dirty, |d| d.bg(c::accent()).text_color(c::on_accent()).cursor_pointer().hover(|s| s.opacity(0.88)))
            .when(!(ready && dirty), |d| d.bg(c::field()).border_1().border_color(c::field_border()).text_color(c::ghost()))
            .child(tr("保存", "Save"))
            .on_click(cx.listener(|this, _, _, cx| {
                if this.comp_dirty(cx) {
                    this.comp_save(cx);
                }
            }));
        let status = applying.then(|| {
            let secs = c.applying_since.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            let what = if c.pull { tr("正在拉取最新镜像并重新创建服务", "Pulling latest images and recreating services") } else { tr("正在重新创建有变化的服务", "Recreating changed services") };
            let msg = if is_en() { format!("{what}… {secs}s elapsed") } else { format!("{what}… 已用 {secs} 秒") };
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(16.0))
                .pb(px(12.0))
                .child(crate::ui::dot_spinner_scaled(("comp-applying", 0), c::accent(), 1.2))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(msg))
        });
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
            .child(pull)
            .child(div().flex_1())
            .child(save)
            .child(
                crate::node_form::ctl_btn("comp-redeploy", None, if applying { tr("应用中…", "Applying…") } else { tr("应用", "Apply") }, 34.0)
                    .when(applying, |d| d.opacity(0.6))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.dock.comp.applying {
                            this.comp_redeploy(cx);
                        }
                    })),
            )
            ;
        Some(
            crate::ui::drawer("comp-drawer", w, false, cx.listener(|this, _, _, cx| this.comp_close(cx)), [head.into_any_element(), info.into_any_element()].into_iter().chain(hint.map(|h| h.into_any_element())).chain([body, foot.into_any_element()]).chain(status.map(|s| s.into_any_element()))).on_key_down(
                cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" {
                        this.comp_close(cx);
                        cx.stop_propagation();
                    } else if e.keystroke.key == "s" && e.keystroke.modifiers.platform && this.comp_dirty(cx) {
                        this.comp_save(cx);
                        cx.stop_propagation();
                    }
                }),
            ),
        )
    }
}

/// 上方小标签 + 下方控件(输入框用 `ui::text_field`,只读值用 `ui::field_static`);`w` 为 None 时撑满
pub(super) fn field_col(label: impl Into<SharedString>, w: Option<f32>, inner: impl IntoElement) -> Div {
    div()
        .flex_shrink_0()
        .when(w.is_none(), |d| d.flex_1().min_w_0())
        .when_some(w, |d, w| d.w(px(w)))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(label.into()))
        .child(inner)
}

/// 文件看起来由其他程序管理,或堆栈由多个文件组成时的提示
fn managed_hint(path: &str, extra: usize) -> Option<String> {
    let low = path.to_lowercase();
    let mut v: Vec<String> = Vec::new();
    if low.contains("/1panel/") && low.contains("/apps/") {
        v.push(tr("这是 1Panel 应用商店装的应用,1Panel 升级或修改参数时会重新生成这个文件,你的改动可能被覆盖", "Installed via 1Panel App Store; 1Panel regenerates this file on upgrades or config changes and may overwrite your edits").into());
    } else if low.contains("portainer") || low.contains("/data/compose/") {
        v.push(tr("这个堆栈可能由 Portainer 管理,它会用自己保存的内容覆盖这个文件", "This stack may be managed by Portainer, which can overwrite this file with its own copy").into());
    }
    if extra > 0 {
        v.push(if is_en() {
            format!("This stack consists of {} compose files. Only the first is edited here; all files are included when applying.", extra + 1)
        } else {
            format!("这个堆栈由 {} 个 compose 文件组成,这里只编辑第一个;应用时会带上全部文件", extra + 1)
        });
    }
    (!v.is_empty()).then(|| v.join("\n"))
}

const DEMO_COMPOSE: &str = "services:
  app:
    image: nginx:alpine
    container_name: {name}-app
    restart: unless-stopped
    ports:
      - \"8080:80\"
    volumes:
      - ./html:/usr/share/nginx/html:ro
    environment:
      - TZ=Asia/Shanghai
  db:
    image: postgres:16
    restart: unless-stopped
    environment:
      POSTGRES_PASSWORD: example
    volumes:
      - db-data:/var/lib/postgresql/data

volumes:
  db-data:
";

// ---- 新建堆栈 ----------------------------------------------------------------

fn default_dir(name: &str) -> String {
    format!("{DEFAULT_ROOT}/{name}")
}

impl Home {
    pub(crate) fn create_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let c = &mut self.dock.comp.create;
        if c.name.is_none() {
            let n = cx.new(|cx| InputState::new(window, cx).placeholder(tr("小写字母、数字、- 和 _,如 myapp", "Lowercase letters, digits, - and _, e.g. myapp")));
            cx.observe(&n, |_, _, cx| cx.notify()).detach();
            let p = cx.new(|cx| InputState::new(window, cx).placeholder(tr("堆栈文件所在的目录", "Directory for stack files")));
            cx.observe(&p, |_, _, cx| cx.notify()).detach();
            let e = cx.new(|cx| EditorState::new(window, cx).language("yaml").line_number(true));
            cx.observe(&e, |_, _, cx| cx.notify()).detach();
            c.name = Some(n);
            c.path = Some(p);
            let ev = cx.new(|cx| EditorState::new(window, cx).language("yaml").line_number(true));
            cx.observe(&ev, |_, _, cx| cx.notify()).detach();
            c.editor = Some(e);
            c.env_editor = Some(ev);
        }
        c.open = true;
        c.creating = false;
        c.written = false;
        c.tab = Tab::Compose;
        c.last_auto = default_dir("");
        let (n, p, e) = (c.name.clone(), c.path.clone(), c.editor.clone());
        let auto = c.last_auto.clone();
        if let (Some(n), Some(p), Some(e)) = (n, p, e) {
            n.update(cx, |s, cx| s.set_value("", window, cx));
            p.update(cx, |s, cx| s.set_value(&auto, window, cx));
            e.update(cx, |s, cx| s.set_value(NEW_TEMPLATE, window, cx));
            if let Some(ev) = self.dock.comp.create.env_editor.clone() {
                ev.update(cx, |s, cx| s.set_value("", window, cx));
            }
            let f = n.focus_handle(cx);
            window.focus(&f, cx);
        }
        cx.notify();
    }

    /// 清掉编辑器里上一次的问题标注
    fn create_clear_marks(&mut self, cx: &mut Context<Self>) {
        let c = &self.dock.comp.create;
        for e in [c.editor.clone(), c.env_editor.clone()].into_iter().flatten() {
            e.update(cx, |s, cx| {
                if let Some(set) = s.diagnostics_mut() {
                    set.clear();
                }
                cx.notify();
            });
        }
    }

    /// 启动失败的原因能认出位置时,在编辑器里标出来:
    /// 缺变量 → .env 里补一行 `NAME=`(没有才补)并切过去,compose 里用到它的行也标上;语法问题 → 标那一行
    fn create_mark_issue(&mut self, notice: &str, window: &mut Window, cx: &mut Context<Self>) {
        use crate::docker::{ComposeIssue, compose_issue};
        let Some(issue) = compose_issue(notice) else { return };
        let c = &self.dock.comp.create;
        let (Some(ce), Some(ee)) = (c.editor.clone(), c.env_editor.clone()) else { return };
        let mark = |e: &Entity<EditorState>, line: usize, msg: &str, cx: &mut Context<Self>| {
            let text = e.read(cx).value().to_string();
            let Some(l) = text.lines().nth(line) else { return };
            let range = lsp_types::Range::new(lsp_types::Position::new(line as u32, 0), lsp_types::Position::new(line as u32, l.encode_utf16().count() as u32));
            let d = lsp_types::Diagnostic { range, severity: Some(lsp_types::DiagnosticSeverity::ERROR), message: msg.to_string(), ..Default::default() };
            e.update(cx, |s, cx| {
                if let Some(set) = s.diagnostics_mut() {
                    set.push(d);
                }
                cx.notify();
            });
        };
        self.create_clear_marks(cx);
        match issue {
            ComposeIssue::Line(n) => {
                mark(&ce, n.saturating_sub(1), tr("docker compose 在这里报了语法问题", "docker compose reported a syntax error here"), cx);
                self.dock.comp.create.tab = Tab::Compose;
            }
            ComposeIssue::Var(name) => {
                let uses: Vec<usize> = ce.read(cx).value().lines().enumerate().filter(|(_, l)| l.contains(&format!("${{{name}")) || l.contains(&format!("${name}"))).map(|(i, _)| i).collect();
                for i in uses {
                    let msg = if is_en() { format!("Variable {name} has no value; set it in .env") } else { format!("变量 {name} 没有值,到 .env 里填上") };
                    mark(&ce, i, &msg, cx);
                }
                let mut env = ee.read(cx).value().to_string();
                let has = env.lines().any(|l| l.trim_start().strip_prefix(name.as_str()).is_some_and(|r| r.trim_start().starts_with('=')));
                if !has {
                    if !env.is_empty() && !env.ends_with('\n') {
                        env.push('\n');
                    }
                    env.push_str(&format!("{name}="));
                    ee.update(cx, |s, cx| s.set_value(&env, window, cx));
                }
                let line = env.lines().position(|l| l.trim_start().strip_prefix(name.as_str()).is_some_and(|r| r.trim_start().starts_with('='))).unwrap_or(0);
                mark(&ee, line, tr("在这里填上这个变量的值", "Enter the value for this variable here"), cx);
                self.dock.comp.create.tab = Tab::Env;
            }
        }
        cx.notify();
    }

    fn create_close(&mut self, cx: &mut Context<Self>) {
        self.dock.comp.create.open = false;
        cx.notify();
    }

    /// 存储地址没被用户改过时,跟着名称自动变
    fn create_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let c = &self.dock.comp.create;
        if !c.open {
            return;
        }
        let (Some(n), Some(p)) = (c.name.clone(), c.path.clone()) else { return };
        let auto = default_dir(n.read(cx).value().trim());
        let cur = p.read(cx).value().to_string();
        if cur == c.last_auto && cur != auto {
            self.dock.comp.create.last_auto = auto.clone();
            p.update(cx, |s, cx| s.set_value(&auto, window, cx));
        }
    }

    fn create_submit(&mut self, cx: &mut Context<Self>) {
        let c = &self.dock.comp.create;
        if c.creating {
            return;
        }
        let (Some(n), Some(p), Some(e)) = (c.name.clone(), c.path.clone(), c.editor.clone()) else { return };
        let name = n.read(cx).value().trim().to_string();
        let dir = p.read(cx).value().trim().to_string();
        let mut text = e.read(cx).value().to_string();
        let mut env = c.env_editor.clone().map(|v| v.read(cx).value().to_string()).unwrap_or_default();
        let err = if !crate::docker::valid_project(&name) {
            Some(tr("堆栈名只能用小写字母、数字、- 和 _,并以字母或数字开头", "Stack name must start with a letter or digit and contain only lowercase letters, digits, - and _"))
        } else if !dir.starts_with('/') || dir.chars().any(|c| c.is_control()) {
            Some(tr("存储地址要是以 / 开头的绝对路径", "Storage path must be an absolute path starting with /"))
        } else if text.trim().is_empty() {
            Some(tr("compose 内容不能是空的", "Compose content cannot be empty"))
        } else if self.node().stacks.iter().any(|s| s.name == name) {
            Some(tr("已经有同名的堆栈", "A stack with this name already exists"))
        } else {
            None
        };
        if let Some(m) = err {
            self.dock.notice = Some((m.into(), std::time::Instant::now()));
            cx.notify();
            return;
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        if !self.demo {
            self.dock.comp.create.creating = true;
        }
        if !env.trim().is_empty() && !env.ends_with('\n') {
            env.push('\n');
        }
        if env.trim().is_empty() {
            env.clear();
        }
        let overwrite = self.dock.comp.create.written;
        self.create_clear_marks(cx);
        self.dock_act(Action::ComposeCreate { project: name, dir, text, env, overwrite }, cx);
    }

    /// 新建抽屉
    pub(crate) fn create_drawer(&self, window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let c = &self.dock.comp.create;
        if !c.open {
            return None;
        }
        let w = (f32::from(window.viewport_size().width) * 0.62).clamp(520.0, 820.0);
        let creating = c.creating;
        let name = c.name.clone().map(|v| v.read(cx).value().trim().to_string()).unwrap_or_default();
        let dir = c.path.clone().map(|v| v.read(cx).value().trim().to_string()).unwrap_or_default();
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
            .child(icon(IconName::Layers, 16.0, c::secondary()))
            .child(div().flex_1().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(tr("创建堆栈", "Create Stack")))
            .child(super::syspages::tip(super::dockerpages::icon_btn(("create-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.create_close(cx))), tr("关闭", "Close")));
        let input = |i: Option<Entity<InputState>>, mono: bool| i.map(|i| crate::ui::text_field(&i).mono(mono).into_any_element()).unwrap_or_else(|| div().into_any_element());
        let tab = c.tab;
        let tabs = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(super::syspages::chip(("create-tab", 0), "docker-compose.yml", tab == Tab::Compose).on_click(cx.listener(|this, _, _, cx| {
                this.dock.comp.create.tab = Tab::Compose;
                cx.notify();
            })))
            .child(super::syspages::chip(("create-tab", 1), ".env", tab == Tab::Env).on_click(cx.listener(|this, _, _, cx| {
                this.dock.comp.create.tab = Tab::Env;
                cx.notify();
            })));
        let ed = if tab == Tab::Env { c.env_editor.clone() } else { c.editor.clone() };
        let editor = div()
            .flex_1()
            .min_h_0()
            .border_t_1()
            .border_color(c::border())
            .bg(c::bg())
            .overflow_hidden()
            .children(ed.map(|e| Editor::new(&e).appearance(false).bordered(false).h_full()));
        let row = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .gap(px(12.0))
            .child(field_col(tr("堆栈名称", "Stack Name"), Some(190.0), input(c.name.clone(), false)))
            .child(field_col(tr("存储地址", "Storage Path"), None, input(c.path.clone(), true)));
        let top = div().flex_shrink_0().flex().flex_col().gap(px(12.0)).px(px(16.0)).pt(px(16.0)).pb(px(12.0)).child(row).child(tabs);
        let body = div().flex_1().min_h_0().flex().flex_col().child(top).child(editor);
        let hint = if name.is_empty() {
            String::new()
        } else if is_en() {
            format!("Will create {}/docker-compose.yml and start", dir.trim_end_matches('/'))
        } else {
            format!("将创建 {}/docker-compose.yml 并启动", dir.trim_end_matches('/'))
        };
        let create = div()
            .id("create-ok")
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
            .when(creating, |d| d.opacity(0.6))
            .gap(px(8.0))
            .when(creating, |d| d.child(crate::ui::dot_spinner(("create-ok-spin", 0), c::on_accent())))
            .child(if creating { tr("创建中", "Creating") } else { tr("创建", "Create") })
            .on_click(cx.listener(|this, _, _, cx| this.create_submit(cx)));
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
            .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(hint))
            .child(create);
        Some(crate::ui::drawer("create-drawer", w, true, cx.listener(|this, _, _, cx| this.create_close(cx)), [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.create_close(cx);
                cx.stop_propagation();
            }
        })))
    }
}

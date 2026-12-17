//! 添加 / 编辑节点的弹窗表单。
//!
//! 添加和编辑共用(编辑由 `open_edit_node` 预填;密码、私钥等认证字段暂不回填)(标题、提交按钮文案由 `NodeForm::editing` 决定)。

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Home, MONO, c, icon, t};
use crate::i18n::{is_en, tr};
use crate::ui::{Glass as _, GlassHover as _, GlassStyle, MenuItem, MenuSide, dropdown_menu};
use crate::mock::{Node, NodeId};

#[derive(Clone, PartialEq)]
pub enum TestState {
    Idle,
    Running,
    Ok(u32),
    Err(SharedString),
}

pub struct NodeForm {
    /// Some((分组, 节点)) = 编辑已有节点;None = 新增
    pub editing: Option<NodeId>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    key_path: Entity<InputState>,
    passphrase: Entity<InputState>,
    note: Entity<InputState>,
    tags: Entity<InputState>,
    knock_ports: Entity<InputState>,
    /// 认证方式是叠加的(参考 Termius):用户名 + 密码始终显示,私钥、SSH Agent 按需添加
    use_key: bool,
    /// 私钥来源:true = 本机文件路径(旧方式),false = 钥匙串里的密钥(`key_id`)
    key_path_mode: bool,
    key_id: Option<i64>,
    /// 钥匙串密钥下拉是否展开
    key_menu: bool,
    use_agent: bool,
    use_knock: bool,
    show_pwd: bool,
    /// 「添加认证方式」下拉是否展开
    add_menu: bool,
    group: usize,
    /// 分组下拉是否展开
    group_menu: bool,
    test: TestState,
    /// 编辑时库里已有的认证信息
    existing_auth: Option<AuthRow>,
    /// 已保存的秘密读不出来(凭据库不可用等):保存时不动认证信息,避免把它们清掉
    auth_locked: bool,
    /// 点过提交后才显示必填项的错误态,避免一打开就满屏红框
    tried: bool,
}

impl NodeForm {
    pub fn new(group: usize, window: &mut Window, cx: &mut App) -> Self {
        let input = |placeholder: &'static str, value: &'static str, window: &mut Window, cx: &mut App| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
        };
        let form = Self {
            editing: None,
            name: input(tr("例如 prod-web-01", "e.g. prod-web-01"), "", window, cx),
            host: input("203.0.113.10", "", window, cx),
            port: input("22", "22", window, cx),
            user: input("root", "root", window, cx),
            password: cx.new(|cx| InputState::new(window, cx).placeholder("").masked(true)),
            key_path: input("~/.ssh/id_ed25519", "~/.ssh/id_ed25519", window, cx),
            passphrase: cx.new(|cx| InputState::new(window, cx).placeholder("").masked(true)),
            note: input("", "", window, cx),
            tags: input("web, db", "", window, cx),
            knock_ports: input(tr("如 24813, 39104, 52671", "e.g. 24813, 39104, 52671"), "", window, cx),
            use_key: false,
            key_path_mode: false,
            key_id: None,
            key_menu: false,
            use_agent: false,
            use_knock: false,
            show_pwd: false,
            add_menu: false,
            group,
            group_menu: false,
            test: TestState::Idle,
            tried: false,
            existing_auth: None,
            auth_locked: false,
        };
        let focus = form.host.focus_handle(cx);
        window.focus(&focus, cx);
        form
    }

    fn val(state: &Entity<InputState>, cx: &App) -> String {
        state.read(cx).value().trim().to_string()
    }

    fn parse_knock_ports(raw: &str) -> Result<Vec<u16>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for tok in trimmed.split(|c: char| c == ',' || c == '，' || c == '→' || c == '>' || c.is_whitespace()) {
            let t = tok.trim();
            if t.is_empty() {
                continue;
            }
            let p: u16 = t.parse().map_err(|_| if is_en() { format!("Invalid knock port \"{t}\" — enter a port between 1 and 65535") } else { format!("敲门端口「{t}」无效，请填写 1–65535 的端口号") })?;
            if p == 0 {
                return Err(tr("敲门端口号不能为 0", "Knock port cannot be 0").into());
            }
            out.push(p);
        }
        Ok(out)
    }
}

// ---- 认证信息的读写 -----------------------------------------------------------
use crate::store::{AuthRow, SLOT_KEY, SLOT_PASSPHRASE, SLOT_PASSWORD};
use zeroize::Zeroizing;

pub(crate) fn aad(id: NodeId, slot: &str) -> Vec<u8> {
    format!("{}:{slot}", id.0).into_bytes()
}

impl Home {
    pub(crate) fn ensure_vault(&mut self) -> Result<(), String> {
        if self.vault.is_none() {
            self.vault = Some(crate::secrets::Vault::open()?);
        }
        Ok(())
    }

    fn open_slot(&self, row: &AuthRow, id: NodeId, slot: &str) -> Result<Option<Zeroizing<String>>, String> {
        let Some((nonce, ct)) = row.secret(slot) else { return Ok(None) };
        let vault = self.vault.as_ref().ok_or_else(|| tr("主密钥未就绪", "Master key not ready"))?;
        let plain = vault.open_secret(nonce, ct, &aad(id, slot))?;
        String::from_utf8(plain.to_vec()).map(|s| Some(Zeroizing::new(s))).map_err(|_| tr("已保存的内容不是有效文本", "Saved content is not valid UTF-8 text").to_string())
    }

    /// 连接用:节点地址 + 解密后的认证信息。读取失败不会 panic,错误放进 `auth_error` 在连接页显示。
    pub(crate) fn conn_for(&mut self, id: NodeId) -> crate::terminal::ssh::Conn {
        use crate::terminal::ssh::{Auth, Conn, KeyAuth};
        let mut conn = Conn::parse(&self.node_by_id(id).map(|n| n.user_host.clone()).unwrap_or_default());
        if let Some(store) = self.store.as_ref() {
            conn.knock_ports = store.load_knock_ports(id);
        }
        let Some(row) = self.store.as_ref().map(|s| s.load_auth(id)) else { return conn };
        let row = match row {
            Ok(r) => r,
            Err(e) => {
                conn.auth_error = Some(if is_en() { format!("Failed to load credentials: {e}") } else { format!("读取认证信息失败:{e}") });
                return conn;
            }
        };
        // 没保存过任何认证方式(没密码、没私钥、没勾 SSH Agent)的节点不再默认走 SSH Agent:
        // 下面得到的 Auth 是空的,连接时在终端里手动输入密码
        if !row.secrets.is_empty() || row.key_id.is_some() {
            if let Err(e) = self.ensure_vault() {
                conn.auth_error = Some(e);
                return conn;
            }
        }
        let read = || -> Result<Auth, String> {
            // 引用了钥匙串里的密钥就用它,否则用节点自己存的私钥
            let key = if let Some(kid) = row.key_id {
                Some(self.load_key_auth(kid)?)
            } else {
                match self.open_slot(&row, id, SLOT_KEY)? {
                    Some(pem) => Some(KeyAuth { pem, passphrase: self.open_slot(&row, id, SLOT_PASSPHRASE)?, label: row.key_label.clone() }),
                    None => None,
                }
            };
            Ok(Auth { key, agent: row.use_agent, password: self.open_slot(&row, id, SLOT_PASSWORD)? })
        };
        match read() {
            Ok(a) => conn.auth = a,
            Err(e) => conn.auth_error = Some(e),
        }
        conn
    }

    /// 把节点里保存的密码换成新的(其余认证信息不动)。用户在终端里输入了新密码并选择保存时用。
    pub(crate) fn save_node_password(&mut self, id: NodeId, pw: &str) -> Result<(), String> {
        self.ensure_vault()?;
        let store = self.store.as_mut().ok_or_else(|| tr("本地库不可用", "Local database unavailable"))?;
        let mut row = store.load_auth(id)?;
        let (n, c) = self.vault.as_ref().ok_or_else(|| tr("主密钥未就绪", "Master key not ready"))?.seal(pw.as_bytes(), &aad(id, SLOT_PASSWORD))?;
        row.secrets.retain(|(slot, _, _)| slot != SLOT_PASSWORD);
        row.secrets.push((SLOT_PASSWORD.to_string(), n, c));
        store.save_auth(id, &row)
    }

    /// 取走各终端里「用户输入并选择保存」的新密码,写回对应节点。每秒由 ctl 的定时器调一次。
    pub(crate) fn persist_new_passwords(&mut self) {
        let pending: Vec<(NodeId, zeroize::Zeroizing<String>)> = self.workspace.tabs.iter().filter_map(|t| Some((t.node()?, t.term.as_ref()?.handle.take_new_password()?))).collect();
        for (id, pw) in pending {
            let name = self.node_by_id(id).map(|n| n.name.clone()).unwrap_or_default();
            match self.save_node_password(id, &pw) {
                Ok(()) => crate::logs::push(crate::logs::Level::Info, &name, "已更新节点里保存的密码"),
                Err(e) => crate::logs::push(crate::logs::Level::Error, &name, format!("保存新密码失败:{e}")),
            }
        }
    }

    pub(crate) fn node_by_id(&self, id: NodeId) -> Option<&Node> {
        self.groups.iter().flat_map(|g| g.nodes.iter()).find(|n| n.id == id)
    }

    /// 从弹窗读出要保存的认证信息并加密。`existing` 是编辑时库里已有的(私钥路径没变就沿用旧密文)。
    fn build_auth(&self, id: NodeId, existing: Option<&AuthRow>, cx: &App) -> Result<AuthRow, String> {
        let f = self.form.as_ref().ok_or_else(|| tr("弹窗已关闭", "Dialog closed"))?;
        let seal = |slot: &str, plain: &[u8]| -> Result<(String, Vec<u8>, Vec<u8>), String> {
            let (n, c) = self.vault.as_ref().ok_or_else(|| tr("主密钥未就绪", "Master key not ready"))?.seal(plain, &aad(id, slot))?;
            Ok((slot.to_string(), n, c))
        };
        let mut row = AuthRow { use_agent: f.use_agent, ..Default::default() };
        if f.use_key && !f.key_path_mode {
            row.key_id = f.key_id;
        }
        let pw = f.password.read(cx).value().to_string();
        if !pw.is_empty() {
            row.secrets.push(seal(SLOT_PASSWORD, pw.as_bytes())?);
        }
        let path = NodeForm::val(&f.key_path, cx);
        if f.use_key && f.key_path_mode && !path.is_empty() {
            row.key_label = path.clone();
            let same = existing.filter(|e| e.key_label == path).and_then(|e| e.secret(SLOT_KEY).map(|(n, c)| (n.to_vec(), c.to_vec())));
            match same {
                Some((n, c)) => row.secrets.push((SLOT_KEY.into(), n, c)),
                None => {
                    let pem = std::fs::read_to_string(crate::terminal::ssh::expand(&path)).map_err(|e| if is_en() { format!("Failed to read private key {path}: {e}") } else { format!("读取私钥 {path} 失败:{e}") })?;
                    match russh::keys::decode_secret_key(&pem, None) {
                        Ok(_) | Err(russh::keys::Error::KeyIsEncrypted) => {}
                        Err(e) => return Err(if is_en() { format!("{path} is not a valid private key: {e}") } else { format!("{path} 不是有效的私钥:{e}") }),
                    }
                    row.secrets.push(seal(SLOT_KEY, pem.as_bytes())?);
                }
            }
            let pass = f.passphrase.read(cx).value().to_string();
            if !pass.is_empty() {
                row.secrets.push(seal(SLOT_PASSPHRASE, pass.as_bytes())?);
            }
        }
        Ok(row)
    }

    /// 这次提交是否会写入秘密(决定要不要提前向系统凭据库取主密钥)
    fn form_has_secrets(&self, cx: &App) -> bool {
        self.form.as_ref().is_some_and(|f| !f.password.read(cx).value().is_empty() || (f.use_key && f.key_path_mode && !NodeForm::val(&f.key_path, cx).is_empty()))
    }
}

// ---- 交互 --------------------------------------------------------------------
impl Home {
    pub fn open_add_node(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (group, _) = self.locate(self.sel);
        self.form = Some(NodeForm::new(group, window, cx));
        cx.notify();
    }

    /// 打开编辑弹窗:用已有节点的值预填
    pub fn open_edit_node(&mut self, id: NodeId, window: &mut Window, cx: &mut Context<Self>) {
        let (gi, ni) = self.locate(id);
        let Some(n) = self.groups.get(gi).and_then(|g| g.nodes.get(ni)).filter(|n| n.id == id) else { return };
        let conn = crate::terminal::ssh::Conn::parse(&n.user_host);
        let (name, note, tags) = (n.name.clone(), n.note.clone(), n.tags.join(", "));
        let mut f = NodeForm::new(gi, window, cx);
        f.editing = Some(id);
        let set = |s: &Entity<InputState>, v: String, window: &mut Window, cx: &mut App| s.update(cx, |s, cx| s.set_value(v, window, cx));
        set(&f.name, name, window, cx);
        set(&f.host, conn.host, window, cx);
        set(&f.port, conn.port.to_string(), window, cx);
        set(&f.user, conn.user, window, cx);
        set(&f.note, note, window, cx);
        set(&f.tags, tags, window, cx);
        if let Some(ports) = self.store.as_ref().map(|s| s.load_knock_ports(id))
            && !ports.is_empty()
        {
            f.use_knock = true;
            set(&f.knock_ports, ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "), window, cx);
        }
        // 回显认证信息:密码、私钥路径、口令、是否用 Agent
        if let Some(row) = self.store.as_ref().map(|s| s.load_auth(id)) {
            match row {
                Ok(row) => {
                    f.use_agent = row.use_agent;
                    if row.key_id.is_some() {
                        f.use_key = true;
                        f.key_id = row.key_id;
                    } else if !row.key_label.is_empty() {
                        f.use_key = true;
                        f.key_path_mode = true;
                        set(&f.key_path, row.key_label.clone(), window, cx);
                    }
                    let mut err = None;
                    if !row.secrets.is_empty() {
                        err = self.ensure_vault().err();
                    }
                    if err.is_none() {
                        for (slot, input) in [(SLOT_PASSWORD, &f.password), (SLOT_PASSPHRASE, &f.passphrase)] {
                            match self.open_slot(&row, id, slot) {
                                Ok(Some(v)) => set(input, v.to_string(), window, cx),
                                Ok(None) => {}
                                Err(e) => err = Some(e),
                            }
                        }
                    }
                    if let Some(e) = err {
                        f.auth_locked = true;
                        f.test = TestState::Err(
                            if is_en() {
                                format!("Unable to read saved password/key: {e}. They will be left untouched when saving.")
                            } else {
                                format!("无法读取已保存的密码/私钥:{e}。保存时不会改动它们")
                            }
                            .into(),
                        );
                    }
                    f.existing_auth = Some(row);
                }
                Err(e) => {
                    f.auth_locked = true;
                    f.test = TestState::Err(if is_en() { format!("Failed to load credentials: {e}") } else { format!("读取认证信息失败:{e}") }.into());
                }
            }
        }
        self.form = Some(f);
        cx.notify();
    }

    /// 调试:截图时直接显示钥匙串密钥选择行(OTTER_FORM_KEY=1)
    pub(crate) fn debug_form_key(&mut self) {
        let first = self.keys.first().map(|k| k.id);
        if let Some(f) = &mut self.form {
            f.use_key = true;
            f.key_id = first;
            f.key_path_mode = first.is_none();
            // OTTER_FORM_MENU=1:同时展开「添加 SSH Agent」下拉,截图用
            f.add_menu = std::env::var("OTTER_FORM_MENU").is_ok();
        }
    }

    /// 调试:截图时展开分组下拉(OTTER_ADD_MENU=1)
    pub(crate) fn debug_open_group_menu(&mut self) {
        if let Some(f) = &mut self.form {
            // OTTER_ADD_MENU=auth 展开「添加认证方式」,其他值展开分组下拉
            if std::env::var("OTTER_ADD_MENU").as_deref() == Ok("auth") {
                f.add_menu = true;
            } else {
                f.group_menu = true;
            }
        }
    }

    /// 分组下拉:`Some(i)` = 选中第 i 个并收起;`None` = 切换展开
    fn set_group_menu(&mut self, pick: Option<usize>, cx: &mut Context<Self>) {
        if let Some(f) = &mut self.form {
            match pick {
                Some(i) => {
                    f.group = i;
                    f.group_menu = false;
                }
                None => f.group_menu = !f.group_menu,
            }
            cx.notify();
        }
    }

    fn close_menus(&mut self, cx: &mut Context<Self>) {
        if let Some(f) = &mut self.form {
            f.group_menu = false;
            f.add_menu = false;
            f.key_menu = false;
            cx.notify();
        }
    }

    fn close_form(&mut self, cx: &mut Context<Self>) {
        self.form = None;
        cx.notify();
    }

    fn submit_form(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &mut self.form else { return };
        f.tried = true;
        let name = NodeForm::val(&f.name, cx);
        let host = NodeForm::val(&f.host, cx);
        if name.is_empty() || host.is_empty() {
            cx.notify();
            return;
        }
        let user = NodeForm::val(&f.user, cx);
        let user = if user.is_empty() { "root".to_string() } else { user };
        let port = NodeForm::val(&f.port, cx).parse::<u16>().unwrap_or(22);
        let note = NodeForm::val(&f.note, cx);
        let tags: Vec<String> = NodeForm::val(&f.tags, cx).split(|c| c == ',' || c == '，').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
        let knock_ports = if f.use_knock {
            match NodeForm::parse_knock_ports(&NodeForm::val(&f.knock_ports, cx)) {
                Ok(v) => v,
                Err(e) => {
                    self.form_error(e, cx);
                    return;
                }
            }
        } else {
            Vec::new()
        };
        let g = f.group.min(self.groups.len() - 1);
        let editing = f.editing;
        let locked = f.auth_locked;
        let existing = f.existing_auth.clone();
        let user_host = crate::store::user_host(&user, &host, port);
        // 有秘密要写时先取主密钥;取不到就整体失败,不写半截
        if self.store.is_some() && !locked && self.form_has_secrets(cx) {
            if let Err(e) = self.ensure_vault() {
                self.form_error(e, cx);
                return;
            }
        }
        // 先把私钥文件读好、校验好(失败不会留下半个节点)
        let pre = if self.store.is_some() && !locked && editing.is_some() { editing.map(|id| self.build_auth(id, existing.as_ref(), cx)) } else { None };
        if let Some(Err(e)) = &pre {
            self.form_error(e.clone(), cx);
            return;
        }
        let id = match editing {
            Some(id) => {
                if let Some(store) = &mut self.store {
                    let new = crate::store::NewNode { group_id: self.groups[g].id, name: &name, user: &user, host: &host, port, note: &note, tags: &tags };
                    if let Err(e) = store.update_node(id, &new) {
                        crate::logs::push(crate::logs::Level::Error, "本地库", &format!("保存节点失败: {e}"));
                        self.form_error(if is_en() { format!("Save failed: {e}") } else { format!("保存失败:{e}") }, cx);
                        return;
                    }
                }
                id
            }
            None => match &mut self.store {
                Some(store) => {
                    let new = crate::store::NewNode { group_id: self.groups[g].id, name: &name, user: &user, host: &host, port, note: &note, tags: &tags };
                    match store.add_node(&new) {
                        Ok(id) => id,
                        Err(e) => {
                            crate::logs::push(crate::logs::Level::Error, "本地库", &format!("保存节点失败: {e}"));
                            self.form_error(if is_en() { format!("Save failed: {e}") } else { format!("保存失败:{e}") }, cx);
                            return;
                        }
                    }
                }
                None => {
                    let id = NodeId(self.next_id);
                    self.next_id += 1;
                    id
                }
            },
        };
        // 认证信息(新增时要等拿到节点 id 才能加密,密文绑定了 id)
        if let Some(store) = self.store.as_mut() {
            let _ = store.save_knock_ports(id, &knock_ports);
        }
        if self.store.is_some() && !locked {
            let row = match pre {
                Some(Ok(r)) => Ok(r),
                _ => self.build_auth(id, existing.as_ref(), cx),
            };
            let saved = row.and_then(|r| self.store.as_mut().unwrap().save_auth(id, &r));
            if let Err(e) = saved {
                crate::logs::push(crate::logs::Level::Error, "本地库", &format!("保存认证信息失败: {e}"));
                // 新增时节点已经写进库了:先放进列表,避免重试产生重复
                if editing.is_none() {
                    self.groups[g].nodes.push(Node { id, name: name.clone(), user_host: user_host.clone(), note: note.clone(), tags: tags.clone(), stacks: vec![], os: crate::osinfo::OsKind::Unknown, created_at: crate::store::now_secs(), last_connected: 0 });
                    self.form.as_mut().map(|f| f.editing = Some(id));
                }
                self.form_error(if is_en() { format!("Node saved, but credentials failed to save: {e}") } else { format!("节点已保存,但认证信息没存上:{e}") }, cx);
                return;
            }
        }

        if editing.is_some() {
            let old_g = self.locate(id).0;
            if let Some(pos) = self.groups[old_g].nodes.iter().position(|n| n.id == id) {
                let mut node = self.groups[old_g].nodes.remove(pos);
                node.name = name;
                node.user_host = user_host;
                node.note = note;
                node.tags = tags;
                if old_g == g {
                    self.groups[g].nodes.insert(pos, node);
                } else {
                    self.groups[g].nodes.push(node);
                }
            }
        } else {
            self.groups[g].nodes.push(Node { id, name, user_host, note, tags, stacks: vec![], os: crate::osinfo::OsKind::Unknown, created_at: crate::store::now_secs(), last_connected: 0 });
            self.sel = id;
            self.scroll = gpui_kit::component::VirtualListScrollHandle::new();
        }
        self.reload_keys();
        self.close_form(cx);
    }

    fn form_error(&mut self, msg: String, cx: &mut Context<Self>) {
        if let Some(f) = &mut self.form {
            f.test = TestState::Err(msg.into());
        }
        cx.notify();
    }

    /// 用表单里当前填的主机、端口、用户和认证方式真连一次:连上、认证通过就断开(不开 shell)。
    /// 没配置任何认证方式时无法在这里问密码,如实说明连接时会让用户输入。
    fn test_connection(&mut self, cx: &mut Context<Self>) {
        use crate::terminal::ssh::{Auth, Conn, Io, KeyAuth, open_authenticated, runtime};
        let Some(f) = &self.form else { return };
        let host = NodeForm::val(&f.host, cx);
        if host.is_empty() {
            self.form_error(tr("请先填写主机地址", "Please enter a host address first").into(), cx);
            return;
        }
        let user = NodeForm::val(&f.user, cx);
        let port = NodeForm::val(&f.port, cx).parse::<u16>().unwrap_or(22);
        let pw = f.password.read(cx).value().to_string();
        let (use_key, key_path_mode, key_id, use_agent) = (f.use_key, f.key_path_mode, f.key_id, f.use_agent);
        let path = NodeForm::val(&f.key_path, cx);
        let pass = f.passphrase.read(cx).value().to_string();
        // 私钥:钥匙串里的,或本机文件;读不出来就直接报
        let key = if !use_key {
            Ok(None)
        } else if !key_path_mode {
            match key_id {
                Some(kid) => self.ensure_vault().and_then(|_| self.load_key_auth(kid)).map(Some),
                None => Err(tr("请选择一把私钥", "Please select a private key").to_string()),
            }
        } else if path.is_empty() {
            Err(tr("请填写私钥路径", "Please enter a private key path").to_string())
        } else {
            std::fs::read_to_string(crate::terminal::ssh::expand(&path))
                .map_err(|e| if is_en() { format!("Failed to read private key {path}: {e}") } else { format!("读取私钥 {path} 失败:{e}") })
                .map(|pem| Some(KeyAuth { pem: Zeroizing::new(pem), passphrase: (!pass.is_empty()).then(|| Zeroizing::new(pass.clone())), label: path.clone() }))
        };
        let key = match key {
            Ok(k) => k,
            Err(e) => {
                self.form_error(e, cx);
                return;
            }
        };
        let auth = Auth { key, agent: use_agent, password: (!pw.is_empty()).then(|| Zeroizing::new(pw)) };
        if auth.key.is_none() && !auth.agent && auth.password.is_none() {
            // 没有可用的登录方式:只能验证到网络和主机密钥这一步,密码连接时再问
            if let Some(f) = &mut self.form {
                f.test = TestState::Err(tr("还没有配置登录方式:连接时会让你输入密码", "No auth method configured — you'll be prompted for a password when connecting").into());
            }
            cx.notify();
            return;
        }
        let knock_ports = match self.form.as_ref() {
            Some(f) if f.use_knock => match NodeForm::parse_knock_ports(&NodeForm::val(&f.knock_ports, cx)) {
                Ok(v) => v,
                Err(e) => {
                    self.form_error(e, cx);
                    return;
                }
            },
            _ => Vec::new(),
        };
        if let Some(f) = &mut self.form {
            f.test = TestState::Running;
        }
        cx.notify();
        let conn = Conn { host, port, user: if user.is_empty() { "root".into() } else { user }, auth, auth_error: None, exec: None, knock_ports };
        cx.spawn(async move |this, cx| {
            let started = std::time::Instant::now();
            let job = runtime().spawn(async move {
                let io = Io::probe(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
                let r = tokio::time::timeout(Duration::from_secs(20), open_authenticated(&conn, &io)).await;
                match r {
                    Ok(Ok(session)) => {
                        let _ = session.disconnect(russh::Disconnect::ByApplication, "", "en").await;
                        Ok(())
                    }
                    Ok(Err(e)) => Err(io.failure().filter(|m| !e.contains(m.as_str())).map(|m| format!("{e}({m})")).unwrap_or(e)),
                    Err(_) => Err(tr("连接超时", "Connection timed out").to_string()),
                }
            });
            let res = job.await.unwrap_or_else(|e| Err(if is_en() { format!("Internal error: {e}") } else { format!("内部错误:{e}") }));
            let ms = started.elapsed().as_millis() as u32;
            let _ = this.update(cx, |this, cx| {
                if let Some(f) = &mut this.form {
                    f.test = match res {
                        Ok(()) => TestState::Ok(ms),
                        Err(e) => TestState::Err(e.into()),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_pwd(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = &mut self.form else { return };
        f.show_pwd = !f.show_pwd;
        let masked = !f.show_pwd;
        f.password.update(cx, |s, cx| s.set_masked(masked, window, cx));
        cx.notify();
    }

    fn browse_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("选择私钥", "Select Private Key").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(f) = &this.form {
                    f.key_path.update(cx, |s, cx| s.set_value(path.display().to_string(), window, cx));
                }
            });
        })
        .detach();
    }
}

// ---- 渲染 --------------------------------------------------------------------
// 布局:窗口规范第 1 章方案 B(标签在上,`form_*` 部件)。

/// 行尾的小图标按钮(移除)
fn x_btn(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(28.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(t::RADIUS_SM))
        .cursor_pointer()
        .hover(|s| s.bg(c::hover()))
        .child(icon(IconName::X, 14.0, c::muted()))
}

/// 弹窗里的次要按钮:玻璃 CONTROL 样式
pub(crate) fn ctl_btn(id: &'static str, ic: Option<IconName>, text: &'static str, h: f32) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(h))
        .px(px(12.0))
        .glass(t::RADIUS_MD, GlassStyle::CONTROL)
        .cursor_pointer()
        .text_size(px(t::TYPE_CONTROL))
        .text_color(c::secondary())
        .hover(|s| {
            let g = GlassStyle::CONTROL.resolved();
            s.bg(crate::ui::glass_fill(g.hover_top, g.hover_bottom)).border_color(rgba(g.hover_border)).text_color(c::text())
        })
        .when_some(ic, |d, ic| d.child(icon(ic, 13.0, c::muted())))
        .child(text)
}

impl Home {
    pub fn node_dialog(&self, _window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let f = self.form.as_ref()?;
        let name_err = f.tried && NodeForm::val(&f.name, cx).is_empty();
        let host_err = f.tried && NodeForm::val(&f.host, cx).is_empty();

        use crate::ui::{FIELD_H, field_static, form_field, form_link, form_pair, select_sized, text_field};
        // 分组:下拉选择
        let this = cx.entity();
        let (t1, t2, t3) = (this.clone(), this.clone(), this);
        let group_select = select_sized(
            FIELD_H,
            "group-menu",
            IconName::Folder,
            self.groups.iter().map(|g| MenuItem::new(g.name.clone()).color(g.color)).collect(),
            f.group.min(self.groups.len() - 1),
            f.group_menu,
            move |_, cx| t1.update(cx, |h, cx| h.set_group_menu(None, cx)),
            move |i, _, cx| t2.update(cx, |h, cx| h.set_group_menu(Some(i), cx)),
            move |_, cx| t3.update(cx, |h, cx| h.close_menus(cx)),
            None,
        );

        let mut body = crate::ui::form_body()
            .child(form_field(tr("名称", "Name")).required().err(name_err.then_some(tr("填一个名字,方便在列表里认出它", "Enter a name to identify this node"))).child(text_field(&f.name).error(name_err)))
            .child(form_field(tr("地址", "Address")).required().hint(tr("IP 或域名", "IP or hostname")).err(host_err.then_some(tr("填服务器的 IP 或域名", "Enter the server's IP or hostname"))).child(text_field(&f.host).error(host_err).mono(true)))
            .child(form_pair(form_field(tr("用户名", "Username")).child(text_field(&f.user).mono(true)), form_field(tr("SSH 端口", "SSH Port")).child(text_field(&f.port).mono(true))));

        // ---- 认证 ----
        let eye = div()
            .id("toggle-pwd")
            .size(px(28.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(t::RADIUS_SM))
            .cursor_pointer()
            .hover(|s| s.bg(c::hover()))
            .child(icon(if f.show_pwd { IconName::EyeOff } else { IconName::Eye }, 15.0, c::muted()))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_pwd(window, cx)));

        // 密码标签行右侧「+ 私钥、SSH Agent、端口敲门」,点开下拉
        let mut remaining: Vec<&'static str> = vec![];
        if !f.use_key {
            remaining.push(tr("私钥", "Private Key"));
        }
        if !f.use_agent {
            remaining.push("SSH Agent");
        }
        if !f.use_knock {
            remaining.push(tr("端口敲门", "Port Knocking"));
        }
        let add_link = (!remaining.is_empty()).then(|| {
            let menu = f.add_menu.then(|| {
                let mut items = vec![];
                let mut kinds: Vec<u8> = vec![];
                if !f.use_key {
                    items.push(MenuItem::new(tr("私钥", "Private Key")).sub(tr("从钥匙串里选一把密钥", "Pick a key from your keychain")).icon(IconName::KeyRound));
                    kinds.push(0);
                }
                if !f.use_agent {
                    items.push(MenuItem::new("SSH Agent").sub(tr("使用本机 ssh-agent 中的密钥", "Use keys from local ssh-agent")).icon(IconName::FingerprintPattern));
                    kinds.push(1);
                }
                if !f.use_knock {
                    items.push(MenuItem::new(tr("端口敲门", "Port Knocking")).sub(tr("连接前自动按顺序发送 UDP 敲门包", "Send a sequence of UDP knock packets before connecting")).icon(IconName::Shield));
                    kinds.push(2);
                }
                let (t1, t2) = (cx.entity(), cx.entity());
                div()
                    .absolute()
                    .right_0()
                    .top_0()
                    .w(px(250.0))
                    .h(px(0.0))
                    .child(dropdown_menu(
                        "add-auth-menu",
                        items,
                        None,
                        MenuSide::Below,
                        22.0,
                        move |i, _, cx| {
                            let kind = kinds[i];
                            t1.update(cx, |h, cx| {
                                if let Some(f) = &mut h.form {
                                    match kind {
                                        0 => {
                                            f.use_key = true;
                                            // 默认选钥匙串里的第一把;为空时下拉里提示先去钥匙串添加
                                            f.key_path_mode = false;
                                            f.key_id = h.keys.first().map(|k| k.id);
                                        }
                                        1 => f.use_agent = true,
                                        _ => f.use_knock = true,
                                    }
                                    f.add_menu = false;
                                    cx.notify();
                                }
                            })
                        },
                        move |_, cx| t2.update(cx, |h, cx| h.close_menus(cx)),
                    ))
            });
            div()
                .relative()
                .flex()
                .flex_row()
                .justify_end()
                .child(form_link("add-auth", Some(IconName::Plus), remaining.join(tr("、", ", "))).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(f) = &mut this.form {
                        f.add_menu = true;
                        cx.notify();
                    }
                })))
                .children(menu)
        });
        let mut pwd = form_field(tr("密码", "Password")).note(tr("可不填", "Optional")).hint(tr("用密钥或 Agent 登录时可以不填", "Leave blank when signing in with a key or SSH Agent")).child(text_field(&f.password).suffix(eye));
        if let Some(a) = add_link {
            pwd = pwd.action(a);
        }
        body = body.child(pwd);
        if f.use_key && !f.key_path_mode {
            // 只从钥匙串里选;钥匙串为空时给一个提示项,选它什么也不做
            let mut items: Vec<MenuItem> = self.keys.iter().map(|k| MenuItem::new(k.name.clone()).sub(k.algo.trim_start_matches("ssh-").to_string()).icon(IconName::KeyRound)).collect();
            if items.is_empty() {
                items.push(MenuItem::new(tr("钥匙串里还没有密钥", "No keys in keychain")).sub(tr("先到节点页的「钥匙串」导入或生成", "Import or generate a key in Keychain first")).icon(IconName::KeyRound));
            }
            let n_keys = self.keys.len();
            let ids: Vec<i64> = self.keys.iter().map(|k| k.id).collect();
            let sel = f.key_id.and_then(|id| ids.iter().position(|&x| x == id)).unwrap_or(0);
            let (k1, k2, k3) = (cx.entity(), cx.entity(), cx.entity());
            let rm = x_btn("rm-key").on_click(cx.listener(|this, _, _, cx| {
                if let Some(f) = &mut this.form {
                    f.use_key = false;
                    f.key_id = None;
                    cx.notify();
                }
            }));
            let sel_el = select_sized(
                FIELD_H,
                "key-select",
                IconName::KeyRound,
                items,
                sel,
                f.key_menu,
                move |_, cx| k1.update(cx, |h, cx| { if let Some(f) = &mut h.form { f.key_menu = !f.key_menu; cx.notify(); } }),
                move |i, _, cx| {
                    k2.update(cx, |h, cx| {
                        if let Some(f) = &mut h.form {
                            if i < n_keys { f.key_id = Some(ids[i]) }
                            f.key_menu = false;
                            cx.notify();
                        }
                    })
                },
                move |_, cx| k3.update(cx, |h, cx| h.close_menus(cx)),
                Some(rm.into_any_element()),
            );
            body = body.child(form_field(tr("私钥", "Private Key")).hint(tr("钥匙串里的密钥;右侧 × 不再用私钥", "Key from your keychain; click × to remove")).child(sel_el));
        } else if f.use_key {
            body = body.child(
                form_field(tr("私钥文件", "Private Key File")).child(
                    text_field(&f.key_path)
                        .mono(true)
                        .suffix(ctl_btn("browse-key", Some(IconName::FolderOpen), tr("浏览", "Browse"), 28.0).on_click(cx.listener(|this, _, window, cx| this.browse_key(window, cx))))
                        .suffix(x_btn("rm-key").on_click(cx.listener(|this, _, _, cx| {
                            if let Some(f) = &mut this.form {
                                f.use_key = false;
                                cx.notify();
                            }
                        }))),
                ),
            );
            body = body.child(form_field(tr("私钥口令", "Passphrase")).note(tr("可不填", "Optional")).child(text_field(&f.passphrase)));
        }
        if f.use_agent {
            body = body.child(form_field("SSH Agent").child(field_static(tr("使用本机 ssh-agent 中的密钥", "Use keys from local ssh-agent"), false).child(x_btn("rm-agent").on_click(cx.listener(|this, _, _, cx| {
                if let Some(f) = &mut this.form {
                    f.use_agent = false;
                    cx.notify();
                }
            })))));
        }
        if f.use_knock {
            body = body.child(
                form_field(tr("端口敲门", "Port Knocking"))
                    .hint(tr("UDP 端口顺序，逗号或空格分隔；右侧 × 关闭敲门", "UDP port sequence, comma- or space-separated; click × to disable"))
                    .child(
                        text_field(&f.knock_ports)
                            .mono(true)
                            .suffix(x_btn("rm-knock").on_click(cx.listener(|this, _, window, cx| {
                                if let Some(f) = &mut this.form {
                                    f.use_knock = false;
                                    f.knock_ports.update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                }
                            }))),
                    ),
            );
        }
        body = body
            .child(form_pair(form_field(tr("分组", "Group")).child(group_select), form_field(tr("标签", "Tags")).note(tr("可不填", "Optional")).hint(tr("多个用逗号隔开", "Separate multiple tags with commas")).child(text_field(&f.tags))))
            .child(form_field(tr("备注", "Note")).note(tr("可不填", "Optional")).child(text_field(&f.note)));

        let test_result = match &f.test {
            TestState::Idle => None,
            TestState::Running => Some((c::muted(), tr("正在连接…", "Connecting...").to_string())),
            TestState::Ok(ms) => Some((c::online(), if is_en() { format!("Connected · {ms}ms") } else { format!("连接成功 · {ms}ms") })),
            TestState::Err(e) => Some((c::danger(), e.to_string())),
        };
        let can_submit = !NodeForm::val(&f.name, cx).is_empty() && !NodeForm::val(&f.host, cx).is_empty();
        let editing = f.editing.is_some();
        let test_btn = ctl_btn("test-conn", Some(IconName::Zap), tr("测试连接", "Test Connection"), 34.0).on_click(cx.listener(|this, _, _, cx| this.test_connection(cx)));
        let cancel = ctl_btn("cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| this.close_form(cx)));
        let submit = crate::ui::pri_btn("submit", if editing { tr("保存", "Save") } else { tr("添加节点", "Add Node") }, can_submit, None).on_click(cx.listener(|this, _, window, cx| this.submit_form(window, cx)));
        let footer = crate::ui::form_foot(test_result.map(|(color, text)| (SharedString::from(text), color)), [test_btn.into_any_element(), cancel.into_any_element(), submit.into_any_element()]);
        let header = crate::ui::form_head(
            if editing { tr("编辑节点", "Edit Node") } else { tr("添加节点", "Add Node") },
            tr("通过 SSH 连接一台服务器,服务器上不用装任何东西", "Connect to any server over SSH — no server-side installation required"),
            cx.listener(|this, _, _, cx| this.close_form(cx)),
        );

        Some(crate::ui::modal(
            "node-dialog",
            540.0,
            cx.listener(|this, e: &KeyDownEvent, window, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    match this.form.as_mut() {
                        Some(f) if f.add_menu || f.group_menu || f.key_menu => {
                            f.key_menu = false;
                            f.add_menu = false;
                            f.group_menu = false;
                            cx.notify();
                        }
                        _ => this.close_form(cx),
                    }
                    cx.stop_propagation();
                }
                "enter" => {
                    this.submit_form(window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            [header.into_any_element(), div().id("form-body").flex_1().min_h_0().overflow_y_scroll().child(body).into_any_element(), footer.into_any_element()],
        ))
    }
}

// ---- 端口悬停提示 ------------------------------------------------------------
pub struct PortsTip(pub Vec<String>);

impl Render for PortsTip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border_strong())
            .bg(c::raised_hi())
            .shadow_lg()
            .child(
                div()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child(if is_en() { format!("All Ports · {}", self.0.len()) } else { format!("全部端口 · {}", self.0.len()) }),
            )
            .children(self.0.iter().map(|p| {
                div()
                    .text_size(px(t::TYPE_CAPTION))
                    .font_family(MONO)
                    .text_color(c::secondary())
                    .child(p.clone())
            }))
    }
}

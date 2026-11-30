//! 「备份存储」页(节点页侧栏):对象存储账号的列表、添加/编辑/删除、测试连接,以及「把存储配到某台服务器上」的小流程 `Ensure`。
//! 设计见 `docs/modules/backupstore.md`。secret key 加密存本机(AAD 绑定存储编号),只在配到服务器时解密并经 stdin 写入 `/opt/otter/secrets/`。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use zeroize::Zeroizing;

use crate::backupstore as bs;
use crate::node_form::{ctl_btn, input_cell};
use crate::store::BackupStoreRow;
use crate::ui::{empty_state, field, tag};
use crate::{Home, MONO, c, icon, t};

pub fn store_aad(id: i64) -> Vec<u8> {
    format!("backupstore:{id}:secret_key").into_bytes()
}

// ---- 配置到服务器的流程 ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Probe,
    Deploy,
    Env,
}

/// 把一个备份存储配到当前服务器上:探测 → (没装或版本不同)推 helper → 写凭据(可选连带检测)。
/// 结果由 `Home::ensure_step` 在每次渲染时推进。
pub struct Ensure {
    tag: String,
    phase: Phase,
    store: BackupStoreRow,
    secret: Zeroizing<String>,
    check: bool,
    arch: String,
    pub started: std::time::Instant,
}

static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Ensure {
    pub fn store_id(&self) -> i64 {
        self.store.id
    }

    /// 当前阶段的说明
    pub fn status(&self) -> &'static str {
        match self.phase {
            Phase::Probe => "正在检查服务器…",
            Phase::Deploy => "正在安装 otter-helper…",
            Phase::Env => if self.check { "正在连接存储…" } else { "正在写入凭据…" },
        }
    }
}

fn val(s: &Entity<InputState>, cx: &App) -> String {
    s.read(cx).value().trim().to_string()
}

impl Home {
    pub(crate) fn reload_bstores(&mut self) {
        if let Some(Ok(v)) = self.store.as_ref().map(|s| s.list_backup_stores()) {
            self.bstores = v;
        }
    }

    fn bs_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| t.docker.as_ref())
    }

    /// 当前标签对应服务器的连接地址(备份在存储里的第一级目录用它)
    fn bs_host(&self) -> Result<String, String> {
        let id = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).and_then(|t| match t.kind {
            crate::workspace::TabKind::Node(id) => Some(id),
            _ => None,
        });
        let uh = id.and_then(|id| self.all_nodes().find(|n| n.id == id)).map(|n| n.user_host.clone()).ok_or("先连接一台服务器")?;
        Ok(crate::ctl::split_user_host(&uh).1)
    }

    /// 数据库备份上传到存储 `id` 的去向:`<地址>/database/<类型>/<容器>`
    pub(crate) fn bs_remote(&self, id: i64, kind: crate::dbinst::DbKind, ctr: &str) -> Result<bs::Remote, String> {
        bs::Remote::database(id, &self.bs_host()?, kind.remote_dir(), ctr)
    }

    /// 解密已保存的 secret key
    pub(crate) fn bs_secret(&self, id: i64) -> Result<Zeroizing<String>, String> {
        let (n, ct) = self.store.as_ref().ok_or("本地库不可用")?.backup_store_secret(id)?;
        let vault = self.vault.as_ref().ok_or("主密钥未就绪")?;
        let plain = vault.open_secret(&n, &ct, &store_aad(id))?;
        String::from_utf8(plain.to_vec()).map(Zeroizing::new).map_err(|_| "已保存的内容不是有效文本".to_string())
    }

    /// 开始把存储 `row` 配到当前服务器;`secret` 为空就用本机保存的
    pub(crate) fn ensure_start(&mut self, row: BackupStoreRow, secret: Option<String>, check: bool) -> Result<Ensure, String> {
        let secret = match secret {
            Some(s) if !s.is_empty() => Zeroizing::new(s),
            _ => {
                self.ensure_vault()?;
                self.bs_secret(row.id)?
            }
        };
        let tag = format!("bs:{}", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let d = self.bs_docker().ok_or("先连接一台服务器")?;
        d.host_run(&tag, bs::probe_script(), 20);
        Ok(Ensure { tag, phase: Phase::Probe, store: row, secret, check, arch: String::new(), started: std::time::Instant::now() })
    }

    /// 推进一步;完成返回 `Some(结果)`(Ok 里是检测输出)
    pub(crate) fn ensure_step(&self, e: &mut Ensure) -> Option<Result<String, String>> {
        let d = self.bs_docker()?;
        let r = d.db_take(&e.tag)?;
        let out = match r {
            Ok(o) => o,
            Err(m) => return Some(Err(if e.phase == Phase::Probe { format!("连不上服务器:{m}") } else { m })),
        };
        match e.phase {
            Phase::Probe => {
                let (arch, os, ver) = bs::parse_probe(&out);
                if os != "Linux" {
                    return Some(Err(format!("暂不支持这个系统({})", if os.is_empty() { "未知" } else { &os })));
                }
                e.arch = arch;
                if bs::version_ok(&ver) {
                    e.phase = Phase::Env;
                    d.host_run_in(&e.tag, bs::write_env_script(e.store.id, e.check), bs::env_content(&e.store, &e.secret), 90);
                } else {
                    let Some(gz) = bs::helper_gz(&e.arch) else {
                        return Some(Err(format!("这个版本的 Otter 没有带 {} 架构的 otter-helper", e.arch)));
                    };
                    e.phase = Phase::Deploy;
                    d.host_run_in(&e.tag, bs::deploy_script(), crate::srvdata::b64(gz), 120);
                }
            }
            Phase::Deploy => {
                e.phase = Phase::Env;
                d.host_run_in(&e.tag, bs::write_env_script(e.store.id, e.check), bs::env_content(&e.store, &e.secret), 90);
            }
            Phase::Env => return Some(Ok(out)),
        }
        None
    }

    /// 每次渲染前调用:推进测试连接
    pub(crate) fn bs_pump(&mut self, cx: &mut Context<Self>) {
        self.dbm_bk_pump();
        self.cron_ens_pump(cx);
        self.web_helper_pump(cx);
    }

    // ---- 弹窗状态 ----

    fn open_bs(&mut self, i: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let row = i.and_then(|i| self.bstores.get(i).cloned());
        let inp = |ph: &'static str, v: &str, masked: bool, window: &mut Window, cx: &mut App| cx.new(|cx| InputState::new(window, cx).placeholder(ph).masked(masked).default_value(v.to_string()));
        let r = row.clone().unwrap_or_default();
        let d = BsDialog {
            id: row.as_ref().map(|r| r.id),
            provider: if row.is_some() { r.provider.clone() } else { "aliyun".into() },
            sel_region: r.region.clone(),
            region_open: false,
            account: inp("账号 ID", &bs::provider(&r.provider).account_of(&r.endpoint), false, window, cx),
            name: inp("名称,例如 阿里云 OSS 备份", &r.name, false, window, cx),
            endpoint: inp("Endpoint,例如 https://s3.oss-cn-hangzhou.aliyuncs.com", &r.endpoint, false, window, cx),
            region: inp("Region,例如 cn-hangzhou", &r.region, false, window, cx),
            bucket: inp("Bucket", &r.bucket, false, window, cx),
            prefix: inp("路径前缀(可选),例如 otter", &r.prefix, false, window, cx),
            ak: inp("Access Key", &r.access_key, false, window, cx),
            sk: inp(if row.is_some() { "Secret Key(留空则不修改)" } else { "Secret Key" }, "", true, window, cx),
            path_style: r.path_style,
            error: None,
            tried: false,
            testing: false,
            test_result: None,
            loading: false,
            buckets: None,
            req: 0,
        };
        let mut d = d;
        if d.sel_region.is_empty() {
            d.sel_region = bs::provider(&d.provider).regions.first().map(|r| r.0.to_string()).unwrap_or_default();
        }
        let f = d.name.focus_handle(cx);
        window.focus(&f, cx);
        self.bs_modal = Some(BsModal::Edit(d));
        cx.notify();
    }

    fn bs_row(&self, cx: &App) -> Result<(BackupStoreRow, String), String> {
        self.bs_row_for(cx, true)
    }

    /// `need_bucket` 为假时不要求填 Bucket(列桶用)
    fn bs_row_for(&self, cx: &App, need_bucket: bool) -> Result<(BackupStoreRow, String), String> {
        let Some(BsModal::Edit(d)) = &self.bs_modal else { return Err(String::new()) };
        let pv = bs::provider(&d.provider);
        let custom = pv.endpoint.is_empty();
        let account = val(&d.account, cx);
        if pv.account && account.is_empty() {
            return Err("请填写 Cloudflare 账号 ID".into());
        }
        if !account.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err("账号 ID 只能是字母和数字".into());
        }
        let row = BackupStoreRow {
            id: d.id.unwrap_or(0),
            name: val(&d.name, cx),
            endpoint: if custom { val(&d.endpoint, cx).trim_end_matches('/').to_string() } else { pv.endpoint_for(&d.sel_region, &account) },
            region: if custom { val(&d.region, cx) } else { d.sel_region.clone() },
            bucket: val(&d.bucket, cx),
            prefix: val(&d.prefix, cx).trim_matches('/').to_string(),
            path_style: if custom { d.path_style } else { pv.path_style },
            access_key: val(&d.ak, cx),
            provider: d.provider.clone(),
        };
        let sk = d.sk.read(cx).value().trim().to_string();
        if row.name.is_empty() || row.endpoint.is_empty() || (need_bucket && row.bucket.is_empty()) || row.access_key.is_empty() || (d.id.is_none() && sk.is_empty()) {
            return Err("请填写名称、Endpoint、Bucket、Access Key 和 Secret Key".into());
        }
        if !(row.endpoint.starts_with("https://") || row.endpoint.starts_with("http://")) {
            return Err("Endpoint 要以 https:// 或 http:// 开头".into());
        }
        let bad = |s: &str| s.contains(['\n', '\r', '\0']);
        if [&row.name, &row.endpoint, &row.region, &row.bucket, &row.prefix, &row.access_key, &sk].iter().any(|s| bad(s)) {
            return Err("内容里不能有换行".into());
        }
        Ok((row, sk))
    }

    fn bs_err(&mut self, m: impl Into<SharedString>, cx: &mut Context<Self>) {
        if let Some(BsModal::Edit(d)) = &mut self.bs_modal {
            d.error = Some(m.into());
        }
        cx.notify();
    }

    fn submit_bs(&mut self, cx: &mut Context<Self>) {
        if let Some(BsModal::Edit(d)) = &mut self.bs_modal {
            d.tried = true;
        }
        let (row, sk) = match self.bs_row(cx) {
            Ok(r) => r,
            Err(m) => return self.bs_err(m, cx),
        };
        if self.store.is_none() {
            return self.bs_err("演示模式不保存", cx);
        }
        if let Err(e) = self.ensure_vault() {
            return self.bs_err(e, cx);
        }
        let vault = self.vault.as_ref().expect("ensure_vault 成功");
        let res = if row.id == 0 {
            self.store.as_mut().expect("上面检查过").add_backup_store(&row, |id| vault.seal(sk.as_bytes(), &store_aad(id)))
        } else {
            let secret = if sk.is_empty() { Ok(None) } else { vault.seal(sk.as_bytes(), &store_aad(row.id)).map(Some) };
            secret.and_then(|s| self.store.as_ref().expect("上面检查过").update_backup_store(&row, s)).map(|_| row.id)
        };
        match res {
            Ok(_) => {
                crate::logs::push(crate::logs::Level::Info, "备份存储", format!("已保存备份存储 {}", row.name));
                self.reload_bstores();
                self.bs_modal = None;
                cx.notify();
            }
            Err(e) => {
                crate::logs::push(crate::logs::Level::Error, "备份存储", format!("保存失败: {e}"));
                self.bs_err(format!("保存失败:{e}"), cx);
            }
        }
    }

    /// 在后台线程里跑一个会阻塞的本机网络请求,完成后回到界面线程
    pub(crate) fn net_spawn<T: Send + 'static>(cx: &mut Context<Self>, work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(&mut Home, T, &mut Context<Home>) + 'static) {
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { work() }).await;
            let _ = this.update(cx, |h, cx| done(h, r, cx));
        })
        .detach();
    }

    /// 加载桶列表:本机直连,用当前表单的凭据(没填 Secret Key 的已有存储用本机保存的)
    fn load_buckets(&mut self, cx: &mut Context<Self>) {
        if matches!(&self.bs_modal, Some(BsModal::Edit(d)) if d.loading) {
            return;
        }
        let (mut row, mut sk) = match self.bs_row_for(cx, false) {
            Ok(r) => r,
            Err(m) => return self.bs_err(m, cx),
        };
        if sk.is_empty() {
            match self.ensure_vault().and_then(|_| self.bs_secret(row.id)) {
                Ok(s) => sk = s.to_string(),
                Err(m) => return self.bs_err(m, cx),
            }
        }
        row.bucket.clear();
        let Some(BsModal::Edit(d)) = &mut self.bs_modal else { return };
        d.req += 1;
        let req = d.req;
        d.loading = true;
        d.buckets = None;
        d.error = None;
        let sk = Zeroizing::new(sk);
        Self::net_spawn(cx, move || bs::local_client(&row, &sk).list_buckets().map_err(|e| e.msg), move |h, r, cx| {
            let Some(BsModal::Edit(d)) = &mut h.bs_modal else { return };
            if d.req != req {
                return;
            }
            d.loading = false;
            d.buckets = Some(match r {
                Ok(v) if v.is_empty() => Err("账号下没有存储桶,或密钥没有列出桶的权限;可以直接手动输入".to_string()),
                Ok(v) => Ok(v),
                Err(m) => Err(format!("加载失败:{m}。可以直接手动输入")),
            });
            cx.notify();
        });
        cx.notify();
    }

    /// 测试连接:本机直连,列出、写一个小对象、读回、删除
    fn test_bs(&mut self, cx: &mut Context<Self>) {
        if matches!(&self.bs_modal, Some(BsModal::Edit(d)) if d.testing) {
            return;
        }
        let (row, mut sk) = match self.bs_row(cx) {
            Ok(r) => r,
            Err(m) => return self.bs_err(m, cx),
        };
        if sk.is_empty() {
            match self.ensure_vault().and_then(|_| self.bs_secret(row.id)) {
                Ok(s) => sk = s.to_string(),
                Err(m) => return self.bs_err(m, cx),
            }
        }
        let Some(BsModal::Edit(d)) = &mut self.bs_modal else { return };
        d.req += 1;
        let req = d.req;
        d.testing = true;
        d.test_result = None;
        d.error = None;
        let sk = Zeroizing::new(sk);
        Self::net_spawn(cx, move || bs::local_client(&row, &sk).check().map_err(|e| e.msg), move |h, r, cx| {
            let Some(BsModal::Edit(d)) = &mut h.bs_modal else { return };
            if d.req != req {
                return;
            }
            d.testing = false;
            d.test_result = Some(r.map(|_| "OK".to_string()));
            cx.notify();
        });
        cx.notify();
    }

    fn confirm_delete_bs(&mut self, cx: &mut Context<Self>) {
        let Some(BsModal::Delete { id }) = &self.bs_modal else { return };
        let id = *id;
        let name = self.bstores.iter().find(|b| b.id == id).map(|b| b.name.clone()).unwrap_or_default();
        match self.store.as_ref().map(|s| s.delete_backup_store(id)) {
            Some(Ok(())) => crate::logs::push(crate::logs::Level::Info, "备份存储", format!("已删除备份存储 {name}")),
            Some(Err(e)) => crate::logs::push(crate::logs::Level::Error, "备份存储", format!("删除失败: {e}")),
            None => {}
        }
        // 当前连着的服务器上的凭据一并清掉;别的服务器上的留着(不连不能清),提示里写明
        if let Some(d) = self.bs_docker() {
            d.host_run(&format!("bs:rm:{id}"), bs::remove_env_script(id), 20);
        }
        self.reload_bstores();
        self.bs_modal = None;
        cx.notify();
    }

    // ---- 视图 ----

    pub(crate) fn backup_stores_view(&self, cx: &mut Context<Self>) -> Div {
        if self.bs_browse.is_some() {
            return self.bs_browse_view(cx);
        }
        let add = crate::ui::button("bs-add", IconName::Plus, "添加存储").on_click(cx.listener(|this, _, window, cx| this.open_bs(None, window, cx)));
        let body = if self.bstores.is_empty() {
            empty_state(IconName::CloudBackup, "还没有备份存储", "添加一个 S3 兼容的对象存储(阿里云 OSS、腾讯 COS、Cloudflare R2、MinIO 等),数据库备份可以直接传上去").into_any_element()
        } else {
            let rows: Vec<_> = self
                .bstores
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    let act = |id: &'static str, ic: IconName, color: Rgba| div().id((id, i)).size(px(26.0)).flex_shrink_0().flex().items_center().justify_center().rounded(px(t::RADIUS_SM)).cursor_pointer().hover(|s| s.bg(c::hover())).child(icon(ic, 14.0, color));
                    let id = b.id;
                    crate::pages::dockerpages::row(("bs", i))
                        .h(px(52.0))
                        .child(div().size(px(32.0)).flex_shrink_0().flex().items_center().justify_center().rounded(px(t::RADIUS_MD)).border_1().border_color(c::accent().opacity(0.28)).bg(c::accent_soft()).child(icon(IconName::CloudBackup, 16.0, c::accent())))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(b.name.clone()))
                                .child(div().truncate().text_size(px(t::TYPE_MICRO)).font_family(MONO).text_color(c::ghost()).child(b.endpoint.clone())),
                        )
                        .child(div().w(px(200.0)).flex_shrink_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if b.prefix.is_empty() { b.bucket.clone() } else { format!("{}/{}", b.bucket, b.prefix) }))
                        .child(div().w(px(90.0)).flex_shrink_0().child(tag(bs::provider(&b.provider).name)))
                        .child(
                            div()
                                .w(px(84.0))
                                .flex()
                                .flex_row()
                                .justify_end()
                                .flex_shrink_0()
                                .child(act("bs-browse", IconName::FolderOpen, c::muted()).on_click(cx.listener(move |this, _, _, cx| this.open_bs_browse(i, cx))))
                                .child(act("bs-edit", IconName::Pencil, c::muted()).on_click(cx.listener(move |this, _, window, cx| this.open_bs(Some(i), window, cx))))
                                .child(act("bs-del", IconName::Trash, c::danger()).on_click(cx.listener(move |this, _, _, cx| {
                                    this.bs_modal = Some(BsModal::Delete { id });
                                    cx.notify();
                                }))),
                        )
                })
                .collect();
            use crate::pages::dockerpages::head;
            let header = div().child(div().w(px(32.0)).flex_shrink_0()).child(head("名称 / 地址").flex_1()).child(head("Bucket / 前缀").w(px(200.0)).flex_shrink_0()).child(head("厂商").w(px(90.0)).flex_shrink_0()).child(div().w(px(84.0)).flex_shrink_0());
            Self::list_table("bs-scroll", header, rows).into_any_element()
        };
        Self::side_view("备份存储", "管理对象存储账号。密钥加密后保存在本机,用到时才会写到对应服务器", Some(add), body)
    }

    pub(crate) fn bs_modal_view(&self, window: &Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let m = self.bs_modal.as_ref()?;
        if let BsModal::Delete { id } = m {
            let b = self.bstores.iter().find(|b| b.id == *id);
            let spec = crate::confirm::Confirm {
                ids: ["bs-del-cancel", "bs-del-ok"],
                title: "删除备份存储",
                tile: Self::icon_tile(IconName::CloudBackup, c::accent(), c::accent_soft()).into_any_element(),
                name: b.map(|b| b.name.clone()).unwrap_or_default().into(),
                detail: b.map(|b| b.endpoint.clone()).unwrap_or_default().into(),
                points: vec![
                    (IconName::KeyRound, c::danger(), "本机保存的密钥会删除,当前连接的服务器上的凭据文件一并清除".into()),
                    (IconName::Server, c::warn(), "其它服务器上的凭据文件需要连上后手动删除(/opt/otter/secrets/);已经传到存储里的备份不受影响".into()),
                    (IconName::CalendarClock, c::warn(), "用到它的定时备份在下次运行时会上传失败,请先改掉".into()),
                ],
                ok_label: "删除",
                kind: crate::confirm::ConfirmKind::Danger,
                extra: None,
            };
            return Some(self.delete_confirm("bs-del-dialog", spec, |this| this.bs_modal = None, |this, cx| this.confirm_delete_bs(cx), cx));
        }
        let BsModal::Edit(d) = m else { return None };
        let focus = |s: &Entity<InputState>| s.focus_handle(cx).is_focused(window);
        let miss = |s: &Entity<InputState>, need: bool| d.tried && need && val(s, cx).is_empty();
        let pv = bs::provider(&d.provider);
        let custom = pv.endpoint.is_empty();
        let chip = crate::pages::syspages::chip;
        let providers = div().flex().flex_row().flex_wrap().gap(px(4.0)).children(bs::PROVIDERS.iter().enumerate().map(|(i, p)| {
            let key = p.key;
            chip(("bs-prov", i), p.name, d.provider == key).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(BsModal::Edit(d)) = &mut this.bs_modal {
                    if d.provider != key {
                        d.provider = key.to_string();
                        d.sel_region = bs::provider(key).regions.first().map(|r| r.0.to_string()).unwrap_or_default();
                        d.test_result = None;
                        d.region_open = false;
                    }
                }
                cx.notify();
            }))
        }));
        let mut rows: Vec<AnyElement> = vec![providers.into_any_element(), field(IconName::Tag, focus(&d.name), miss(&d.name, true), input_cell(&d.name, false)).into_any_element()];
        if custom {
            rows.push(field(IconName::Globe, focus(&d.endpoint), miss(&d.endpoint, true), input_cell(&d.endpoint, true)).into_any_element());
            rows.push(field(IconName::MapPin, focus(&d.region), false, input_cell(&d.region, true)).into_any_element());
        } else {
            if pv.account {
                rows.push(field(IconName::User, focus(&d.account), d.tried && val(&d.account, cx).is_empty(), input_cell(&d.account, true)).into_any_element());
            }
            if pv.regions.len() > 1 {
                let items: Vec<crate::ui::MenuItem> = pv.regions.iter().map(|(id, label)| crate::ui::MenuItem::new(format!("{label}  ·  {id}"))).collect();
                let sel = pv.regions.iter().position(|(id, _)| *id == d.sel_region).unwrap_or(0);
                let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                rows.push(
                    crate::ui::select_sized(
                        42.0,
                        "bs-region",
                        IconName::MapPin,
                        items,
                        sel,
                        d.region_open,
                        move |_, cx| {
                            e1.update(cx, |h, cx| {
                                if let Some(BsModal::Edit(d)) = &mut h.bs_modal {
                                    d.region_open = !d.region_open;
                                }
                                cx.notify();
                            })
                        },
                        move |i, _, cx| {
                            e2.update(cx, |h, cx| {
                                if let Some(BsModal::Edit(d)) = &mut h.bs_modal {
                                    if let Some((id, _)) = bs::provider(&d.provider).regions.get(i) {
                                        d.sel_region = id.to_string();
                                        d.test_result = None;
                                    }
                                    d.region_open = false;
                                }
                                cx.notify();
                            })
                        },
                        move |_, cx| {
                            e3.update(cx, |h, cx| {
                                if let Some(BsModal::Edit(d)) = &mut h.bs_modal {
                                    d.region_open = false;
                                }
                                cx.notify();
                            })
                        },
                        None,
                    )
                    .into_any_element(),
                );
            }
            let ep = pv.endpoint_for(&d.sel_region, &val(&d.account, cx));
            rows.push(div().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::ghost()).truncate().child(if ep.is_empty() { "Endpoint 会在填完账号 ID 后生成".to_string() } else { format!("Endpoint  {ep}") }).into_any_element());
        }
        rows.extend(vec![
            field(
                IconName::Database,
                focus(&d.bucket),
                miss(&d.bucket, true),
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(input_cell(&d.bucket, true))
                    .child(
                        div()
                            .id("bs-load")
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .h(px(26.0))
                            .px(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(if d.loading { c::ghost() } else { c::accent() })
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()))
                            .child(icon(IconName::RefreshCw, 13.0, if d.loading { c::ghost() } else { c::accent() }))
                            .child(if d.loading { "加载中…" } else { "加载" })
                            .on_click(cx.listener(|this, _, _, cx| this.load_buckets(cx))),
                    ),
            )
            .into_any_element(),
        ]);
        if let Some(note) = match &d.buckets {
                Some(Ok(v)) => Some(div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.0))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("点选:"))
                    .children(v.iter().enumerate().map(|(i, name)| {
                        let n = name.clone();
                        chip(("bs-bucket", i), name.as_str(), val(&d.bucket, cx) == *name).on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(BsModal::Edit(d)) = &this.bs_modal {
                                let b = d.bucket.clone();
                                b.update(cx, |s, cx| s.set_value(n.clone(), window, cx));
                            }
                            cx.notify();
                        }))
                    }))
                    .into_any_element()),
                Some(Err(m)) => Some(div().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(m.clone()).into_any_element()),
                None => None,
            } {
            rows.push(note);
        }
        rows.extend(vec![
            field(IconName::Folder, focus(&d.prefix), false, input_cell(&d.prefix, true)).into_any_element(),
            field(IconName::User, focus(&d.ak), miss(&d.ak, true), input_cell(&d.ak, true)).into_any_element(),
            field(IconName::KeyRound, focus(&d.sk), miss(&d.sk, d.id.is_none()), input_cell(&d.sk, true)).into_any_element(),
            div()
                .id("bs-pathstyle")
                .when(!custom, |x| x.hidden())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(BsModal::Edit(d)) = &mut this.bs_modal {
                        d.path_style = !d.path_style;
                    }
                    cx.notify();
                }))
                .child(icon(if d.path_style { IconName::SquareCheck } else { IconName::Square }, 16.0, if d.path_style { c::accent() } else { c::muted() }))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("路径风格(MinIO、自建存储需要勾选;阿里云、腾讯云、AWS 不勾)"))
                .into_any_element(),
        ]);
        if !pv.hint.is_empty() {
            rows.push(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(pv.hint).into_any_element());
        }
        let testing = d.testing.then_some("正在连接存储…");
        let note: AnyElement = match (&d.test_result, testing) {
            (_, Some(s)) => div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(s).into_any_element(),
            (Some(Ok(_)), _) => div().flex().flex_row().items_center().gap(px(5.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::online()).child(icon(IconName::CircleCheck, 13.0, c::online())).child("连接正常,读写都通过").into_any_element(),
            (Some(Err(e)), _) => div().flex().flex_row().items_center().gap(px(5.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(icon(IconName::CircleX, 13.0, c::danger())).child(e.clone()).into_any_element(),
            _ => div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("测试在本机直连存储:列出、写入、读回并删除一个小对象,不需要连服务器").into_any_element(),
        };
        let btn = |id: &'static str, label: &'static str, primary: bool| {
            let b = div().id(id).flex().flex_row().items_center().h(px(34.0)).px(px(16.0)).rounded(px(t::RADIUS_MD)).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).cursor_pointer();
            if primary { b.bg(c::accent()).text_color(c::on_accent()).hover(|s| s.opacity(0.88)).child(label) } else { b.border_1().border_color(c::field_border()).bg(c::field()).text_color(c::secondary()).hover(|s| s.bg(c::hover())).child(label) }
        };
        let editing = d.id.is_some();
        let body = div().flex().flex_col().gap(px(10.0)).px(px(24.0)).pb(px(16.0)).children(rows).child(note);
        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(24.0))
            .py(px(14.0))
            .border_t_1()
            .border_color(c::line())
            .when_some(d.error.clone(), |x, e| x.child(div().flex_1().min_w_0().flex().flex_row().items_center().gap(px(5.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::danger()).child(icon(IconName::CircleX, 13.0, c::danger())).child(e)))
            .child(div().flex_1())
            .child(btn("bs-test", "测试连接", false).on_click(cx.listener(|this, _, _, cx| this.test_bs(cx))))
            .child(ctl_btn("bs-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.bs_modal = None;
                cx.notify();
            })))
            .child(btn("bs-save", "保存", true).on_click(cx.listener(|this, _, _, cx| this.submit_bs(cx))));
        let head = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .px(px(24.0))
            .pt(px(24.0))
            .pb(px(14.0))
            .child(div().text_size(px(t::TYPE_TITLE_LG)).font_weight(FontWeight::BOLD).child(if editing { "编辑备份存储" } else { "添加备份存储" }))
            .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child("S3 兼容的对象存储。建议用只授权这个 bucket 的子账号密钥:用到时它会存到对应服务器上"));
        Some(crate::ui::modal_bg(
            "bs-dialog",
            520.0,
            c::dialog(),
            cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    this.bs_modal = None;
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" => {
                    this.submit_bs(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }),
            vec![head.into_any_element(), body.into_any_element(), footer.into_any_element()],
        ))
    }
}

// ---- 状态 ------------------------------------------------------------------

pub enum BsModal {
    Edit(BsDialog),
    Delete { id: i64 },
}

pub struct BsDialog {
    id: Option<i64>,
    name: Entity<InputState>,
    endpoint: Entity<InputState>,
    region: Entity<InputState>,
    bucket: Entity<InputState>,
    prefix: Entity<InputState>,
    ak: Entity<InputState>,
    sk: Entity<InputState>,
    path_style: bool,
    provider: String,
    sel_region: String,
    region_open: bool,
    account: Entity<InputState>,
    error: Option<SharedString>,
    tried: bool,
    test_result: Option<Result<String, String>>,
    /// 正在测试连接
    testing: bool,
    /// 正在加载桶列表
    loading: bool,
    /// 每发起一次网络请求加 1;回来的结果编号对不上就丢弃(表单已经改过或弹窗关了)
    req: u64,
    /// 最近一次加载的结果(成功是桶名,失败是原因)
    buckets: Option<Result<Vec<String>, String>>,
}

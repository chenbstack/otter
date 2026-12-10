//! 单机「应用（App）」独立页面(`Page::Apps`)：
//! - 应用列表 + 边缘网络(`otter-edge`)就绪检查与旧版 host OpenResty 一键平滑迁移；
//! - 应用详情页（参考 zeabur-oss/zeabur）：概览与副本状态 / 域名与证书 / 容器与副本 / 环境变量 / 部署与回滚；
//! - 跨 Tab 统一草稿（`DraftBar`）+ 变更计划审阅（`AppPlan`）后原子下发。

use std::time::Instant;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};

use super::super::*;
use crate::apps::{
    self, AppAutoUpdate, AppDomain, AppEnv, AppHealth, AppPlan, AppProxyRoute, AppRecord,
    AppService, AppSpec, AppsSnapshot, EdgeStatus, HealthKind, MAX_REPLICAS,
};
use crate::crontasks::UpdateSchedule;

const TAG_LOAD: &str = "apps:load";
const TAG_APPLY: &str = "apps:apply";
const TAG_DEL: &str = "apps:del";
const TAG_MIGRATE: &str = "apps:migrate";
const TAG_LOGS: &str = "apps:logs";
const TAG_ACME_ADD: &str = "apps:acme_add";
const TAG_DNS_ADD: &str = "apps:dns_add";

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum AppTab {
    #[default]
    Overview,
    Logs,
    Networking,
    Env,
    Settings,
    Deployments,
}

impl AppTab {
    const ALL: [(Self, &'static str, IconName); 6] = [
        (Self::Overview, "概览", IconName::Activity),
        (Self::Logs, "日志与终端", IconName::ScrollText),
        (Self::Networking, "域名与访问", IconName::Globe),
        (Self::Env, "环境变量", IconName::FileCog),
        (Self::Settings, "设置", IconName::Settings),
        (Self::Deployments, "部署历史", IconName::RotateCw),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsPart {
    #[default]
    All,
    Compute,
    AutoUpdate,
    Health,
    Storage,
}

impl SettingsPart {
    const ALL: [(Self, &'static str); 5] = [
        (Self::All, "全部设置"),
        (Self::Compute, "计算与镜像"),
        (Self::AutoUpdate, "自动更新"),
        (Self::Health, "健康检查"),
        (Self::Storage, "存储挂载"),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AccessMode {
    #[default]
    Domain,
    HostPort,
}

impl AccessMode {
    const ALL: [(Self, &'static str, IconName); 2] = [
        (Self::Domain, "域名访问", IconName::Globe),
        (Self::HostPort, "IP + 端口", IconName::Network),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteModalTarget {
    Detail { svc_idx: usize, dom_idx: usize },
    CreateCurrent,
    CreateDomain(usize),
}

#[derive(Default)]
pub(crate) struct AppsUi {
    pub(crate) loaded: bool,
    pub(crate) loading: bool,
    busy: Option<&'static str>,
    pub(crate) snap: AppsSnapshot,
    open_app: Option<String>,
    active_svc: usize,
    tab: AppTab,
    settings_part: SettingsPart,
    /// 当前编辑中的应用草稿（跨 Tab 共享，供底部 DraftBar 汇总审阅）
    draft: Option<AppSpec>,
    review_open: bool,

    // 日志 Tab 状态（按副本切换）
    log_replica: Option<String>,
    log_text: String,
    log_loading: bool,

    // 当前服务的表单输入
    form_synced_for: Option<(String, usize)>,
    image_in: Option<Entity<InputState>>,
    port_in: Option<Entity<InputState>>,
    host_port_in: Option<Entity<InputState>>,
    cmd_in: Option<Entity<InputState>>,
    restart_open: bool,
    pull_open: bool,
    cpu_in: Option<Entity<InputState>>,
    mem_in: Option<Entity<InputState>>,

    // 登录私有镜像仓库模态弹窗（复用 Docker::login，不隐藏抽屉）
    reg_modal_open: bool,
    reg_modal_err: Option<String>,
    reg_host_in: Option<Entity<InputState>>,
    reg_user_in: Option<Entity<InputState>>,
    reg_pass_in: Option<Entity<InputState>>,
    reg_logging_in: bool,

    // 健康检查输入
    hc_kind_open: bool,
    hc_target_in: Option<Entity<InputState>>,
    hc_port_in: Option<Entity<InputState>>,
    hc_interval_in: Option<Entity<InputState>>,
    hc_timeout_in: Option<Entity<InputState>>,
    hc_retries_in: Option<Entity<InputState>>,

    // 镜像自动更新输入（0=每天HH:MM, 1=每N小时, 2=每N分钟）
    au_mode_idx: usize,
    au_mode_open: bool,
    au_val_in: Option<Entity<InputState>>,

    // 添加域名输入（含自动申请证书、301/302 重定向与 Basic Auth）
    dom_host_in: Option<Entity<InputState>>,
    dom_redir_in: Option<Entity<InputState>>,
    dom_redir_perm: bool,
    dom_auth_in: Option<Entity<InputState>>,
    /// 添加反向代理规则弹窗的目标
    route_modal_for: Option<RouteModalTarget>,
    route_modal_err: Option<String>,
    route_path_in: Option<Entity<InputState>>,
    /// 0..services.len() 为转发到本应用内服务，== services.len() 为自定义上游 URL
    route_target_idx: usize,
    route_target_open: bool,
    route_url_in: Option<Entity<InputState>>,
    route_strip_prefix: bool,
    /// 0=不使用证书(仅 HTTP), 1=自动申请 HTTPS 证书, 2..=复用已有证书(index-2)
    dom_cert_idx: usize,
    dom_cert_open: bool,
    dom_force_https: bool,
    /// 自动申请验证方式：0=DNS 验证（默认）, 1=HTTP-01 验证
    dom_acme_method_idx: usize,
    dom_acme_method_open: bool,
    /// 当前证书提供商下的已有 ACME 账号索引
    dom_acme_acct_idx: usize,
    dom_acme_acct_open: bool,
    /// 证书提供商：0=Let's Encrypt, 1=ZeroSSL
    dom_acme_ca_idx: usize,
    dom_acme_ca_open: bool,
    /// 新增 ACME 账号弹窗
    acme_modal_open: bool,
    acme_modal_err: Option<String>,
    acme_modal_email_in: Option<Entity<InputState>>,
    acme_adding: bool,
    acme_select_after_load: Option<String>,
    /// DNS 账号索引（对应 snap.dns_accts）
    dom_acme_dns_idx: usize,
    dom_acme_dns_open: bool,
    /// 新增 DNS 账号弹窗
    dns_modal_open: bool,
    dns_modal_err: Option<String>,
    dns_modal_prov_idx: usize,
    dns_modal_prov_open: bool,
    dns_modal_name_in: Option<Entity<InputState>>,
    dns_modal_v1_in: Option<Entity<InputState>>,
    dns_modal_v2_in: Option<Entity<InputState>>,
    dns_adding: bool,
    dns_select_after_load: Option<String>,

    // 环境变量输入（支持表单 / .env 批量文本模式切换）
    env_k_in: Option<Entity<InputState>>,
    env_v_in: Option<Entity<InputState>>,
    env_raw_mode: bool,
    env_raw_in: Option<Entity<TextareaState>>,
    env_raw_err: Option<String>,

    // 添加挂载输入（详情页与新建抽屉共用）
    mnt_src_in: Option<Entity<InputState>>,
    mnt_tgt_in: Option<Entity<InputState>>,
    mnt_ro: bool,

    // 新建应用右侧抽屉（极简必填 + 折叠高级区）
    create_open: bool,
    create_more_open: bool,
    create_env_raw_in: Option<Entity<TextareaState>>,
    create_err: Option<String>,
    create_id_in: Option<Entity<InputState>>,
    create_name_in: Option<Entity<InputState>>,
    create_svc_in: Option<Entity<InputState>>,
    create_img_in: Option<Entity<InputState>>,
    create_port_in: Option<Entity<InputState>>,
    create_cmd_in: Option<Entity<InputState>>,
    create_restart_idx: usize,
    create_restart_open: bool,
    create_pull_idx: usize,
    create_pull_open: bool,
    create_extra_nets: Vec<String>,
    create_sync_tz: bool,
    create_cpu_in: Option<Entity<InputState>>,
    create_mem_in: Option<Entity<InputState>>,
    create_replicas: u32,
    create_access_mode: AccessMode,
    create_host_port_in: Option<Entity<InputState>>,
    create_domains: Vec<AppDomain>,
    /// 新建抽屉当前域名下挂载的反向代理规则（默认含 `/` → 当前服务）
    create_routes: Vec<AppProxyRoute>,
    create_mounts: Vec<crate::apps::AppMount>,
    create_auto_update: bool,
    create_au_mode_idx: usize,
    create_au_mode_open: bool,
    create_au_val_in: Option<Entity<InputState>>,
    create_au_prune: bool,
    create_hc_kind: HealthKind,
    create_hc_kind_open: bool,
    create_hc_target_in: Option<Entity<InputState>>,
    create_hc_port_in: Option<Entity<InputState>>,
    create_hc_interval_in: Option<Entity<InputState>>,
    create_hc_timeout_in: Option<Entity<InputState>>,
    create_hc_retries_in: Option<Entity<InputState>>,

    // 添加服务弹窗
    add_svc_open: bool,
    add_svc_err: Option<String>,
    add_svc_name_in: Option<Entity<InputState>>,
    add_svc_img_in: Option<Entity<InputState>>,
    add_svc_port_in: Option<Entity<InputState>>,
}

impl Home {
    pub(crate) fn apps_reset(&mut self) {
        self.dock.apps = AppsUi::default();
    }

    fn apps_docker(&self) -> Option<&crate::docker::Docker> {
        self.workspace.active.and_then(|a| self.workspace.tabs.get(a)).and_then(|t| t.docker.as_ref())
    }

    pub(crate) fn apps_open_by_id(&mut self, app_id: &str, svc_name: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(spec) = self.dock.apps.snap.apps.iter().find_map(|r| r.spec.as_ref().filter(|s| s.id == app_id)).cloned() {
            let svc_idx = svc_name
                .and_then(|sn| spec.services.iter().position(|s| s.name == sn))
                .unwrap_or(0);
            self.dock.apps.open_app = Some(spec.id.clone());
            self.dock.apps.draft = Some(spec);
            self.dock.apps.active_svc = svc_idx;
            self.dock.apps.tab = AppTab::Overview;
            self.dock.apps.form_synced_for = None;
        }
        self.page = Page::Apps;
        self.apps_sync(window, cx);
        cx.notify();
    }

    pub(crate) fn apps_load(&mut self) {
        if self.demo || self.dock.apps.loading {
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_LOAD, apps::load_script(), 25);
        self.dock.apps.loading = true;
    }

    pub(crate) fn apps_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        if self.page == Page::Apps
            && !self.dock.apps.loaded
            && !self.dock.apps.loading
            && self.apps_docker().is_some_and(|d| d.status() == crate::sftp::Status::Ready)
        {
            self.apps_load();
        }
        let (r_load, r_apply, r_del, r_mig, r_logs, r_acme, r_dns) = {
            let Some(d) = self.apps_docker() else { return };
            (
                d.db_take(TAG_LOAD),
                d.db_take(TAG_APPLY),
                d.db_take(TAG_DEL),
                d.db_take(TAG_MIGRATE),
                d.db_take(TAG_LOGS),
                d.db_take(TAG_ACME_ADD),
                d.db_take(TAG_DNS_ADD),
            )
        };
        if let Some(res) = r_acme {
            self.dock.apps.acme_adding = false;
            match res {
                Ok(out) => {
                    if let Some(err) = out.lines().find_map(|l| l.strip_prefix("ERR:")) {
                        let msg = err.trim().to_string();
                        self.dock.apps.acme_modal_err = Some(msg);
                    } else {
                        self.dock.apps.acme_modal_err = None;
                        self.dock.apps.acme_modal_open = false;
                        self.dock.notice = Some(("ACME 账号已注册并同步到「网站」".into(), Instant::now()));
                        self.apps_load();
                    }
                }
                Err(e) => {
                    self.dock.apps.acme_modal_err = Some(format!("注册失败：{e}"));
                }
            }
            cx.notify();
        }
        if let Some(res) = r_dns {
            self.dock.apps.dns_adding = false;
            match res {
                Ok(_) => {
                    self.dock.apps.dns_modal_err = None;
                    self.dock.apps.dns_modal_open = false;
                    self.dock.notice = Some(("DNS 账号已保存并同步到「网站」".into(), Instant::now()));
                    self.apps_load();
                }
                Err(e) => {
                    self.dock.apps.dns_modal_err = Some(format!("保存失败：{e}"));
                }
            }
            cx.notify();
        }
        // 监听应用页发起的镜像仓库登录完成（Docker::login 会异步更新 registries）
        if self.dock.apps.reg_logging_in
            && let Some(d) = self.apps_docker()
            && let Some(res) = d.take_registries()
        {
            self.dock.apps.reg_logging_in = false;
            match res {
                Ok(list) => {
                    self.dock.apps.snap.registries = list.into_iter().map(|r| r.host).filter(|h| !h.is_empty()).collect();
                    self.dock.apps.snap.registries.sort();
                    self.dock.apps.snap.registries.dedup();
                    self.dock.apps.reg_modal_open = false;
                    self.dock.apps.reg_modal_err = None;
                    self.dock.notice = Some(("镜像仓库登录成功，已与「镜像仓库」页同步".into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.apps.reg_modal_err = Some(e);
                }
            }
            cx.notify();
        }
        if let Some(res) = r_logs {
            self.dock.apps.log_loading = false;
            match res {
                Ok(out) => self.dock.apps.log_text = out,
                Err(e) => self.dock.apps.log_text = format!("读取日志失败：{e}"),
            }
            cx.notify();
        }
        if let Some(res) = r_load {
            self.dock.apps.loading = false;
            self.dock.apps.loaded = true;
            if let Ok(out) = res {
                let snap = apps::parse_load_output(&out);
                let open_id = self.dock.apps.open_app.clone();
                if let Some(target_id) = self.dock.apps.acme_select_after_load.take() {
                    let cur_ca = if self.dock.apps.dom_acme_ca_idx == 1 { "zerossl" } else { "letsencrypt" };
                    if let Some(pos) = snap.acme_accts.iter().filter(|x| x.ca == cur_ca).position(|x| x.id == target_id) {
                        self.dock.apps.dom_acme_acct_idx = pos;
                    }
                }
                if let Some(target_dns) = self.dock.apps.dns_select_after_load.take()
                    && let Some(pos) = snap.dns_accts.iter().position(|x| x.id == target_dns)
                {
                    self.dock.apps.dom_acme_dns_idx = pos;
                }
                self.dock.apps.snap = snap;
                if let Some(id) = open_id {
                    if let Some(spec) = self.dock.apps.snap.apps.iter().find_map(|r| r.spec.as_ref().filter(|s| s.id == id)).cloned() {
                        if self.dock.apps.draft.is_none() {
                            self.dock.apps.draft = Some(spec);
                        }
                    } else {
                        self.dock.apps.open_app = None;
                        self.dock.apps.draft = None;
                    }
                }
            }
            cx.notify();
        }
        if let Some(res) = r_apply {
            self.dock.apps.busy = None;
            self.dock.apps.review_open = false;
            match res {
                Ok(_) => {
                    self.dock.apps.draft = None;
                    self.dock.apps.form_synced_for = None;
                    self.apps_load();
                    if let Some(d) = self.apps_docker() {
                        d.refresh();
                    }
                    self.dock.notice = Some(("应用配置已部署生效".into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some((format!("部署失败：{e}").into(), Instant::now()));
                }
            }
            cx.notify();
        }
        if let Some(res) = r_del {
            self.dock.apps.busy = None;
            match res {
                Ok(_) => {
                    self.dock.apps.open_app = None;
                    self.dock.apps.draft = None;
                    self.dock.apps.form_synced_for = None;
                    self.apps_load();
                    if let Some(d) = self.apps_docker() {
                        d.refresh();
                    }
                    self.dock.notice = Some(("应用已删除".into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some((format!("删除应用失败：{e}").into(), Instant::now()));
                }
            }
            cx.notify();
        }
        if let Some(res) = r_mig {
            self.dock.apps.busy = None;
            match res {
                Ok(_) => {
                    self.apps_load();
                    if let Some(d) = self.apps_docker() {
                        d.refresh();
                    }
                    self.dock.notice = Some(("OpenResty 已平滑迁移至 otter-edge 边缘网络".into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some((format!("迁移失败：{e}").into(), Instant::now()));
                }
            }
            cx.notify();
        }

        // 若当前打开了应用详情，把选中的服务配置同步到表单输入框
        if let Some(app_id) = self.dock.apps.open_app.clone() {
            let idx = self.dock.apps.active_svc;
            let need_sync = self.dock.apps.form_synced_for.as_ref() != Some(&(app_id.clone(), idx)) || self.dock.apps.image_in.is_none();
            if need_sync && let Some(svc) = self.dock.apps.draft.as_ref().and_then(|d| d.services.get(idx)).cloned() {
                self.apps_sync_svc_inputs(&svc, window, cx);
                self.dock.apps.form_synced_for = Some((app_id, idx));
            }
        }
    }

    fn apps_sync_svc_inputs(&mut self, svc: &AppService, window: &mut Window, cx: &mut Context<Self>) {
        let img = cx.new(|cx| InputState::new(window, cx).placeholder("例如 nginx:alpine 或 ghcr.io/org/app:latest"));
        img.update(cx, |s, cx| s.set_value(&svc.image, window, cx));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("例如 8080，0 表示无 HTTP 端口"));
        port.update(cx, |s, cx| s.set_value(&svc.container_port.to_string(), window, cx));
        let hport = cx.new(|cx| InputState::new(window, cx).placeholder("留空或 0 表示不映射宿主机端口"));
        if svc.host_port > 0 {
            hport.update(cx, |s, cx| s.set_value(&svc.host_port.to_string(), window, cx));
        }
        let cmd_i = cx.new(|cx| InputState::new(window, cx).placeholder("可选，如 node dist/server.js 或 --appendonly yes"));
        if !svc.command.is_empty() {
            cmd_i.update(cx, |s, cx| s.set_value(&svc.command, window, cx));
        }
        let cpu = cx.new(|cx| InputState::new(window, cx).placeholder("不限制"));
        if let Some(v) = svc.cpu_limit {
            cpu.update(cx, |s, cx| s.set_value(&format!("{v}"), window, cx));
        }
        let mem = cx.new(|cx| InputState::new(window, cx).placeholder("不限制（单位 MB）"));
        if let Some(v) = svc.memory_mb {
            mem.update(cx, |s, cx| s.set_value(&v.to_string(), window, cx));
        }
        let dh = cx.new(|cx| InputState::new(window, cx).placeholder("app.example.com"));
        let dr = cx.new(|cx| InputState::new(window, cx).placeholder("可选，如 example.com（301/302 跳转目标）"));
        let da = cx.new(|cx| InputState::new(window, cx).placeholder("可选，格式 user:password（Basic Auth）"));
        let ek = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
        let ev = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
        let eraw = cx.new(|cx| TextareaState::new(window, cx).placeholder("每行一条 KEY=VALUE，支持 # 注释与 export 前缀").rows(8));
        eraw.update(cx, |s, cx| s.set_value(&apps::format_dotenv(&svc.env), window, cx));
        let ms = cx.new(|cx| InputState::new(window, cx).placeholder("宿主机路径或卷名，如 /data/app"));
        let mt = cx.new(|cx| InputState::new(window, cx).placeholder("容器内路径，如 /app/data"));

        let h_tgt = cx.new(|cx| InputState::new(window, cx).placeholder("/health 或自定义探测命令"));
        h_tgt.update(cx, |s, cx| s.set_value(&svc.health.target, window, cx));
        let h_port = cx.new(|cx| InputState::new(window, cx).placeholder("0 表示沿用容器端口"));
        h_port.update(cx, |s, cx| s.set_value(&svc.health.port.to_string(), window, cx));
        let h_int = cx.new(|cx| InputState::new(window, cx).placeholder("15"));
        h_int.update(cx, |s, cx| s.set_value(&svc.health.interval_secs.to_string(), window, cx));
        let h_to = cx.new(|cx| InputState::new(window, cx).placeholder("5"));
        h_to.update(cx, |s, cx| s.set_value(&svc.health.timeout_secs.to_string(), window, cx));
        let h_ret = cx.new(|cx| InputState::new(window, cx).placeholder("3"));
        h_ret.update(cx, |s, cx| s.set_value(&svc.health.retries.to_string(), window, cx));

        let (au_mode_idx, au_val_str) = match svc.auto_update.schedule {
            UpdateSchedule::Daily { hour, minute } => (0, format!("{hour:02}:{minute:02}")),
            UpdateSchedule::EveryHours(n) => (1, n.to_string()),
            UpdateSchedule::EveryMinutes(n) => (2, n.to_string()),
        };
        let au_val = cx.new(|cx| InputState::new(window, cx).placeholder("例如 03:00 或 6"));
        au_val.update(cx, |s, cx| s.set_value(&au_val_str, window, cx));

        let a = &mut self.dock.apps;
        a.image_in = Some(img);
        a.port_in = Some(port);
        a.host_port_in = Some(hport);
        a.cmd_in = Some(cmd_i);
        a.restart_open = false;
        a.pull_open = false;
        a.cpu_in = Some(cpu);
        a.mem_in = Some(mem);
        a.hc_kind_open = false;
        a.hc_target_in = Some(h_tgt);
        a.hc_port_in = Some(h_port);
        a.hc_interval_in = Some(h_int);
        a.hc_timeout_in = Some(h_to);
        a.hc_retries_in = Some(h_ret);
        a.au_mode_idx = au_mode_idx;
        a.au_mode_open = false;
        a.au_val_in = Some(au_val);
        a.dom_host_in = Some(dh);
        a.dom_redir_in = Some(dr);
        a.dom_redir_perm = true;
        a.dom_auth_in = Some(da);
        a.dom_cert_idx = 0;
        a.dom_cert_open = false;
        a.dom_force_https = true;
        a.dom_acme_method_idx = 0;
        a.dom_acme_method_open = false;
        a.dom_acme_acct_idx = 0;
        a.dom_acme_acct_open = false;
        a.dom_acme_ca_idx = 0;
        a.dom_acme_ca_open = false;
        a.dom_acme_dns_idx = 0;
        a.dom_acme_dns_open = false;
        a.env_k_in = Some(ek);
        a.env_v_in = Some(ev);
        a.env_raw_in = Some(eraw);
        a.env_raw_err = None;
        a.mnt_src_in = Some(ms);
        a.mnt_tgt_in = Some(mt);
        a.mnt_ro = false;
    }

    fn apps_fetch_logs(&mut self, cname: String, cx: &mut Context<Self>) {
        self.dock.apps.log_replica = Some(cname.clone());
        if self.demo {
            self.dock.apps.log_text = format!("[demo] {cname} 正在运行中…\n2026-12-10T15:30:00Z listening on :80");
            cx.notify();
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        let cmd = format!("docker logs --timestamps --tail 200 {} 2>&1", crate::sysops::quote(&cname));
        d.root_run(TAG_LOGS, cmd, 20);
        self.dock.apps.log_loading = true;
        cx.notify();
    }

    /// 把当前服务输入框里的实时值合并回 `draft`
    fn apps_flush_svc_inputs(&mut self, cx: &App) {
        let idx = self.dock.apps.active_svc;
        let img = self.dock.apps.image_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let port = self.dock.apps.port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u16>().ok());
        let hport_raw = self.dock.apps.host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let cmd_raw = self.dock.apps.cmd_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let cpu_raw = self.dock.apps.cpu_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let mem_raw = self.dock.apps.mem_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let hc_target = self.dock.apps.hc_target_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let hc_port = self.dock.apps.hc_port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u16>().ok());
        let hc_int = self.dock.apps.hc_interval_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok());
        let hc_to = self.dock.apps.hc_timeout_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok());
        let hc_ret = self.dock.apps.hc_retries_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok());
        let au_mode = self.dock.apps.au_mode_idx;
        let au_val = self.dock.apps.au_val_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();

        if let Some(svc) = self.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(idx)) {
            if let Some(v) = img {
                svc.image = v;
            }
            if let Some(p) = port {
                svc.container_port = p;
            }
            if let Some(hp) = hport_raw {
                svc.host_port = if hp.is_empty() { 0 } else { hp.parse::<u16>().unwrap_or(svc.host_port) };
            }
            if let Some(c) = cmd_raw {
                svc.command = c;
            }
            svc.cpu_limit = if cpu_raw.is_empty() { None } else { cpu_raw.parse::<f64>().ok() };
            svc.memory_mb = if mem_raw.is_empty() { None } else { mem_raw.parse::<u64>().ok() };
            if let Some(t) = hc_target {
                svc.health.target = t;
            }
            if let Some(p) = hc_port {
                svc.health.port = p;
            }
            if let Some(v) = hc_int {
                svc.health.interval_secs = v.max(5);
            }
            if let Some(v) = hc_to {
                svc.health.timeout_secs = v.max(1);
            }
            if let Some(v) = hc_ret {
                svc.health.retries = v.max(1);
            }
            svc.auto_update.schedule = match au_mode {
                1 => UpdateSchedule::EveryHours(au_val.parse::<u32>().unwrap_or(6).max(1)),
                2 => UpdateSchedule::EveryMinutes(au_val.parse::<u32>().unwrap_or(30).max(1)),
                _ => match crate::crontasks::parse_daily_time(&au_val) {
                    Ok((hour, minute)) => UpdateSchedule::Daily { hour, minute },
                    Err(_) => svc.auto_update.schedule,
                },
            };
        }
    }

    pub(crate) fn apps_open_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = cx.new(|cx| InputState::new(window, cx).placeholder("例如 shop（小写字母、数字、-）"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("例如 商城系统"));
        let svc = cx.new(|cx| InputState::new(window, cx).placeholder("例如 web 或 api"));
        let img = cx.new(|cx| InputState::new(window, cx).placeholder("例如 nginx:alpine 或 ghcr.io/org/app:latest"));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("例如 80 或 8080"));
        let hport = cx.new(|cx| InputState::new(window, cx).placeholder("例如 8080"));
        let cmd_i = cx.new(|cx| InputState::new(window, cx).placeholder("可选，如 node dist/server.js 或 --appendonly yes"));
        let cpu = cx.new(|cx| InputState::new(window, cx).placeholder("不限制，例如 0.5 或 2"));
        let mem = cx.new(|cx| InputState::new(window, cx).placeholder("不限制，例如 512"));
        let dh = cx.new(|cx| InputState::new(window, cx).placeholder("app.example.com"));
        let eraw = cx.new(|cx| TextareaState::new(window, cx).placeholder("每行一条 KEY=VALUE，支持 # 注释（统一存为 0600 机密文件）").rows(5));
        let au_val = cx.new(|cx| InputState::new(window, cx).placeholder("例如 03:00 或 6"));
        au_val.update(cx, |s, cx| s.set_value("03:00", window, cx));
        let hc_tgt = cx.new(|cx| InputState::new(window, cx).placeholder("/health 或自定义探测命令"));
        hc_tgt.update(cx, |s, cx| s.set_value("/", window, cx));
        let hc_port = cx.new(|cx| InputState::new(window, cx).placeholder("0 表示沿用容器端口"));
        hc_port.update(cx, |s, cx| s.set_value("0", window, cx));
        let hc_int = cx.new(|cx| InputState::new(window, cx).placeholder("15"));
        hc_int.update(cx, |s, cx| s.set_value("15", window, cx));
        let hc_to = cx.new(|cx| InputState::new(window, cx).placeholder("5"));
        hc_to.update(cx, |s, cx| s.set_value("5", window, cx));
        let hc_ret = cx.new(|cx| InputState::new(window, cx).placeholder("3"));
        hc_ret.update(cx, |s, cx| s.set_value("3", window, cx));
        let ms = cx.new(|cx| InputState::new(window, cx).placeholder("宿主机路径或卷名，如 /data/app"));
        let mt = cx.new(|cx| InputState::new(window, cx).placeholder("容器内路径，如 /app/data"));

        let a = &mut self.dock.apps;
        a.create_id_in = Some(id);
        a.create_name_in = Some(name);
        a.create_svc_in = Some(svc);
        a.create_img_in = Some(img);
        a.create_port_in = Some(port);
        a.create_cmd_in = Some(cmd_i);
        a.create_restart_idx = 0;
        a.create_restart_open = false;
        a.create_pull_idx = 0;
        a.create_pull_open = false;
        a.create_extra_nets.clear();
        a.create_sync_tz = false;
        a.create_cpu_in = Some(cpu);
        a.create_mem_in = Some(mem);
        a.create_replicas = 1;
        a.create_access_mode = AccessMode::Domain;
        a.create_host_port_in = Some(hport);
        a.create_domains.clear();
        a.create_routes = vec![AppProxyRoute::for_service("/", "")];
        a.create_mounts.clear();
        a.create_more_open = false;
        a.create_env_raw_in = Some(eraw);
        a.create_auto_update = false;
        a.create_au_mode_idx = 0;
        a.create_au_mode_open = false;
        a.create_au_val_in = Some(au_val);
        a.create_au_prune = true;
        a.create_hc_kind = HealthKind::None;
        a.create_hc_kind_open = false;
        a.create_hc_target_in = Some(hc_tgt);
        a.create_hc_port_in = Some(hc_port);
        a.create_hc_interval_in = Some(hc_int);
        a.create_hc_timeout_in = Some(hc_to);
        a.create_hc_retries_in = Some(hc_ret);
        a.dom_host_in = Some(dh);
        a.dom_cert_idx = 0;
        a.dom_cert_open = false;
        a.dom_force_https = true;
        a.dom_acme_method_idx = 0;
        a.dom_acme_method_open = false;
        a.dom_acme_acct_idx = 0;
        a.dom_acme_acct_open = false;
        a.dom_acme_ca_idx = 0;
        a.dom_acme_ca_open = false;
        a.dom_acme_dns_idx = 0;
        a.dom_acme_dns_open = false;
        a.mnt_src_in = Some(ms);
        a.mnt_tgt_in = Some(mt);
        a.mnt_ro = false;
        a.create_err = None;
        a.create_open = true;
        cx.notify();
    }

    fn apps_open_add_svc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("例如 api 或 worker"));
        let img = cx.new(|cx| InputState::new(window, cx).placeholder("例如 redis:7-alpine"));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("8080（无端口填 0）"));
        port.update(cx, |s, cx| s.set_value("8080", window, cx));
        let a = &mut self.dock.apps;
        a.add_svc_name_in = Some(name);
        a.add_svc_img_in = Some(img);
        a.add_svc_port_in = Some(port);
        a.add_svc_err = None;
        a.add_svc_open = true;
        cx.notify();
    }

    fn apps_submit_apply(&mut self, mut spec: AppSpec, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据，不会写入服务器".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.busy.is_some() {
            return;
        }
        spec.revision = spec.revision.saturating_add(1).max(1);
        let script = match apps::apply_script(&spec, &self.dock.apps.snap.edge, &self.dock.apps.snap.acme_accts, &self.dock.apps.snap.dns_accts) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_APPLY, script, 180);
        self.dock.apps.busy = Some("正在部署应用…");
        self.dock.apps.open_app = Some(spec.id.clone());
        cx.notify();
    }

    fn apps_open_reg_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = cx.new(|cx| InputState::new(window, cx).placeholder("如 ghcr.io 或 registry.cn-hangzhou.aliyuncs.com（留空为 Docker Hub）"));
        let user = cx.new(|cx| InputState::new(window, cx).placeholder("用户名"));
        let pass = cx.new(|cx| InputState::new(window, cx).placeholder("密码或访问令牌 (Token)").masked(true));
        let a = &mut self.dock.apps;
        a.reg_host_in = Some(host);
        a.reg_user_in = Some(user);
        a.reg_pass_in = Some(pass);
        a.reg_modal_err = None;
        a.reg_modal_open = true;
        cx.notify();
    }

    fn apps_submit_reg_login(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据，不会登录真实镜像仓库".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.reg_logging_in {
            return;
        }
        let host = self.dock.apps.reg_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let user = self.dock.apps.reg_user_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let pass = self.dock.apps.reg_pass_in.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
        if user.is_empty() || pass.is_empty() {
            self.dock.apps.reg_modal_err = Some("请填写用户名和密码/令牌".into());
            cx.notify();
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        d.login(host, user, pass);
        self.dock.apps.reg_logging_in = true;
        self.dock.apps.reg_modal_err = None;
        cx.notify();
    }

    fn apps_open_route_modal(&mut self, target: RouteModalTarget, window: &mut Window, cx: &mut Context<Self>) {
        let p = cx.new(|cx| InputState::new(window, cx).placeholder("例如 /api/ 或 /ws"));
        let u = cx.new(|cx| InputState::new(window, cx).placeholder("例如 http://host.docker.internal:9000"));
        let a = &mut self.dock.apps;
        a.route_path_in = Some(p);
        a.route_url_in = Some(u);
        a.route_target_idx = match target {
            RouteModalTarget::Detail { svc_idx, .. } => svc_idx,
            RouteModalTarget::CreateCurrent | RouteModalTarget::CreateDomain(_) => 0,
        };
        a.route_target_open = false;
        a.route_strip_prefix = false;
        a.route_modal_err = None;
        a.route_modal_for = Some(target);
        cx.notify();
    }

    fn apps_open_acme_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let email = cx.new(|cx| InputState::new(window, cx).placeholder("例如 ops@example.com（用于证书到期通知）"));
        let a = &mut self.dock.apps;
        a.acme_modal_email_in = Some(email);
        a.acme_modal_err = None;
        a.acme_modal_open = true;
        cx.notify();
    }

    fn apps_open_dns_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provs = crate::web::dns_providers();
        let (_, _, _, phs) = provs[0];
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("例如 主域名 Cloudflare"));
        let v1 = cx.new(|cx| InputState::new(window, cx).placeholder(phs[0]));
        let v2 = cx.new(|cx| InputState::new(window, cx).placeholder(phs[1]));
        let a = &mut self.dock.apps;
        a.dns_modal_prov_idx = 0;
        a.dns_modal_prov_open = false;
        a.dns_modal_name_in = Some(name);
        a.dns_modal_v1_in = Some(v1);
        a.dns_modal_v2_in = Some(v2);
        a.dns_modal_err = None;
        a.dns_modal_open = true;
        cx.notify();
    }

    fn apps_register_acme_acct(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据，不会注册真实 ACME 账号".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.acme_adding {
            return;
        }
        let ca = if self.dock.apps.dom_acme_ca_idx == 1 { "zerossl" } else { "letsencrypt" };
        let email = self
            .dock
            .apps
            .acme_modal_email_in
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let script = match crate::web::acme_account_script(ca, &email, &self.dock.apps.snap.acme_accts) {
            Ok(s) => s,
            Err(e) => {
                self.dock.apps.acme_modal_err = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_ACME_ADD, script, 60);
        self.dock.apps.acme_select_after_load = Some(crate::web::acme_acct_id(ca, &email));
        self.dock.apps.acme_adding = true;
        self.dock.apps.acme_modal_err = None;
        cx.notify();
    }

    fn apps_submit_dns_acct(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some(("演示数据，不会保存 DNS 账号".into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.dns_adding {
            return;
        }
        let provs = crate::web::dns_providers();
        let (prov_id, _, keys, _) = provs[self.dock.apps.dns_modal_prov_idx.min(provs.len() - 1)];
        let name = self.dock.apps.dns_modal_name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let v1 = self.dock.apps.dns_modal_v1_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let v2 = if keys[1].is_empty() {
            String::new()
        } else {
            self.dock.apps.dns_modal_v2_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default()
        };
        let id = crate::web::dns_acct_id(prov_id, &name, &self.dock.apps.snap.dns_accts);
        let script = match crate::web::dns_account_script(&id, prov_id, &name, [&v1, &v2], &self.dock.apps.snap.dns_accts) {
            Ok(s) => s,
            Err(e) => {
                self.dock.apps.dns_modal_err = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_DNS_ADD, script, 30);
        self.dock.apps.dns_select_after_load = Some(id);
        self.dock.apps.dns_adding = true;
        self.dock.apps.dns_modal_err = None;
        cx.notify();
    }

    /// 解析当前自动申请证书表单所选的 `(acme_ca, acme_email, acme_dns)`
    fn apps_resolve_auto_cert(&self, _cx: &App) -> Result<(String, String, String), String> {
        let a = &self.dock.apps;
        let ca = if a.dom_acme_ca_idx == 1 { "zerossl" } else { "letsencrypt" }.to_string();
        let ca_lbl = if ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" };
        let filtered: Vec<&crate::web::AcmeAcct> = a.snap.acme_accts.iter().filter(|x| x.ca == ca).collect();
        let is_dns = a.dom_acme_method_idx == 0;
        let email = match filtered.get(a.dom_acme_acct_idx).or_else(|| filtered.first()) {
            Some(acc) => acc.email.clone(),
            None => return Err(format!("请先点击 ACME 账号右侧「+」新增一个 {ca_lbl} 账号")),
        };
        let dns = if is_dns {
            match a.snap.dns_accts.get(a.dom_acme_dns_idx) {
                Some(d) => d.id.clone(),
                None => return Err("DNS 验证请先点击 DNS 账号右侧「+」添加一个 DNS 账号".into()),
            }
        } else {
            String::new()
        };
        Ok((ca, email, dns))
    }

    /// 自动申请 HTTPS 证书配置块（先选证书提供商 + 验证方式并联动；选择 DNS 时才显示 ACME 账号与 DNS 账号，各带「+」弹窗按钮）
    fn apps_auto_cert_fields(&self, id_acct: &'static str, id_ca: &'static str, id_reg: &'static str, id_dns: &'static str, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_field, form_pair, select_sized};
        let a = &self.dock.apps;
        let cur_ca = if a.dom_acme_ca_idx == 1 { "zerossl" } else { "letsencrypt" };
        let ca_lbl = if cur_ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" };
        let is_dns = a.dom_acme_method_idx == 0;
        let is_new = id_dns == "app-new-dom-dns";

        let ca_items = vec![MenuItem::new("Let's Encrypt"), MenuItem::new("ZeroSSL")];
        let (ce1, ce2, ce3) = (cx.entity(), cx.entity(), cx.entity());
        let ca_sel = select_sized(
            FIELD_H,
            id_ca,
            IconName::Lock,
            ca_items,
            a.dom_acme_ca_idx.min(1),
            a.dom_acme_ca_open,
            move |_, cx| {
                ce1.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_ca_open = !this.dock.apps.dom_acme_ca_open;
                    cx.notify();
                });
            },
            move |i, _, cx| {
                ce2.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_ca_idx = i;
                    this.dock.apps.dom_acme_ca_open = false;
                    this.dock.apps.dom_acme_acct_idx = 0;
                    this.dock.apps.dom_acme_acct_open = false;
                    cx.notify();
                });
            },
            move |_, cx| {
                ce3.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_ca_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let method_items = vec![
            MenuItem::new("DNS 验证（推荐）"),
            MenuItem::new("HTTP-01 验证"),
        ];
        let (me1, me2, me3) = (cx.entity(), cx.entity(), cx.entity());
        let id_method = if is_new { "app-new-acme-method" } else { "app-dom-acme-method" };
        let method_sel = select_sized(
            FIELD_H,
            id_method,
            IconName::Globe,
            method_items,
            a.dom_acme_method_idx.min(1),
            a.dom_acme_method_open,
            move |_, cx| {
                me1.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_method_open = !this.dock.apps.dom_acme_method_open;
                    cx.notify();
                });
            },
            move |i, _, cx| {
                me2.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_method_idx = i;
                    this.dock.apps.dom_acme_method_open = false;
                    cx.notify();
                });
            },
            move |_, cx| {
                me3.update(cx, |this, cx| {
                    this.dock.apps.dom_acme_method_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let filtered_accts: Vec<&crate::web::AcmeAcct> = a.snap.acme_accts.iter().filter(|x| x.ca == cur_ca).collect();

        let mut box_el = div()
            .p(px(10.0))
            .rounded(px(t::RADIUS_SM))
            .border_1()
            .border_color(c::border())
            .bg(c::bg())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(form_pair(
                form_field("证书提供商").child(ca_sel),
                form_field("证书验证方式").child(method_sel),
            ));

        if !is_dns {
            if let Some(acc) = filtered_accts.first() {
                box_el = box_el.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::muted())
                        .child(format!("将使用 HTTP-01 验证并复用 {ca_lbl} 账号（{}）", acc.email)),
                );
            } else {
                box_el = box_el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("尚未配置 {ca_lbl} 账号")))
                        .child(
                            crate::ui::button(id_reg, IconName::Plus, "新增 ACME 账号").on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_acme_modal(window, cx);
                            })),
                        ),
                );
            }
            return box_el;
        }

        // 选择框尾部嵌入式「+」图标按钮（与选择框融为一体）
        let tail_plus = |id: &'static str| {
            div()
                .id(id)
                .w(px(32.0))
                .h_full()
                .flex_shrink_0()
                .border_l_1()
                .border_color(c::border())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()))
                .child(icon(IconName::Plus, 13.5, c::secondary()))
        };

        // ACME 账号：一体化外框（左侧选择 / 占位，尾部嵌入式「+」图标按钮）
        let acct_inner: AnyElement = if filtered_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(10.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconName::Shield, 13.0, c::muted()))
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("暂无 {ca_lbl} 账号")))
                .into_any_element()
        } else {
            let acct_items: Vec<MenuItem> = filtered_accts.iter().map(|x| MenuItem::new(x.email.clone())).collect();
            let acct_idx = a.dom_acme_acct_idx.min(acct_items.len().saturating_sub(1));
            let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
            div()
                .flex_1()
                .min_w_0()
                .child(
                    select_sized(
                        FIELD_H - 2.0,
                        id_acct,
                        IconName::Shield,
                        acct_items,
                        acct_idx,
                        a.dom_acme_acct_open,
                        move |_, cx| {
                            e1.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_acct_open = !this.dock.apps.dom_acme_acct_open;
                                cx.notify();
                            });
                        },
                        move |i, _, cx| {
                            e2.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_acct_idx = i;
                                this.dock.apps.dom_acme_acct_open = false;
                                cx.notify();
                            });
                        },
                        move |_, cx| {
                            e3.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_acct_open = false;
                                cx.notify();
                            });
                        },
                        None,
                    )
                    .border_0()
                    .bg(gpui::transparent_black()),
                )
                .into_any_element()
        };
        let acct_field = form_field("ACME 账号（与「网站」共用）").child(
            div()
                .h(px(FIELD_H))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .child(acct_inner)
                .child(tail_plus(id_reg).on_click(cx.listener(|this, _, window, cx| {
                    this.apps_open_acme_modal(window, cx);
                }))),
        );

        // DNS 账号：一体化外框（左侧选择 / 占位，尾部嵌入式「+」图标按钮）
        let id_dns_add = if is_new { "app-new-dns-plus" } else { "app-dom-dns-plus" };
        let dns_inner: AnyElement = if a.snap.dns_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .px(px(10.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconName::KeyRound, 13.0, c::muted()))
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("暂无 DNS 账号"))
                .into_any_element()
        } else {
            let dns_items: Vec<MenuItem> = a
                .snap
                .dns_accts
                .iter()
                .map(|d| MenuItem::new(format!("{}（{}）", d.name, d.provider)))
                .collect();
            let d_idx = a.dom_acme_dns_idx.min(dns_items.len().saturating_sub(1));
            let (de1, de2, de3) = (cx.entity(), cx.entity(), cx.entity());
            div()
                .flex_1()
                .min_w_0()
                .child(
                    select_sized(
                        FIELD_H - 2.0,
                        id_dns,
                        IconName::KeyRound,
                        dns_items,
                        d_idx,
                        a.dom_acme_dns_open,
                        move |_, cx| {
                            de1.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_dns_open = !this.dock.apps.dom_acme_dns_open;
                                cx.notify();
                            });
                        },
                        move |i, _, cx| {
                            de2.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_dns_idx = i;
                                this.dock.apps.dom_acme_dns_open = false;
                                cx.notify();
                            });
                        },
                        move |_, cx| {
                            de3.update(cx, |this, cx| {
                                this.dock.apps.dom_acme_dns_open = false;
                                cx.notify();
                            });
                        },
                        None,
                    )
                    .border_0()
                    .bg(gpui::transparent_black()),
                )
                .into_any_element()
        };
        let dns_field = form_field("DNS 账号（与「网站」共用）").child(
            div()
                .h(px(FIELD_H))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .child(dns_inner)
                .child(tail_plus(id_dns_add).on_click(cx.listener(|this, _, window, cx| {
                    this.apps_open_dns_modal(window, cx);
                }))),
        );

        box_el.child(form_pair(acct_field, dns_field))
    }

    fn apps_submit_migrate(&mut self, container: String, project: String, http_port: u16, https_port: u16, cx: &mut Context<Self>) {
        if self.demo || self.dock.apps.busy.is_some() {
            return;
        }
        let script = match apps::migrate_openresty_to_edge_script(&container, &project, http_port, https_port) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_MIGRATE, script, 120);
        self.dock.apps.busy = Some("正在平滑迁移 OpenResty…");
        cx.notify();
    }

    /// 匹配某应用服务的运行副本容器（按命名 `otter-app-<id>-<svc>-<n>`，不依赖 compose project）
    fn apps_service_containers<'a>(&'a self, app_id: &str, svc_name: &str) -> Vec<&'a crate::docker::Container> {
        let prefix = format!("otter-app-{app_id}-{svc_name}-");
        self.dock
            .snap
            .containers
            .iter()
            .filter(|c| c.name.starts_with(&prefix) && c.name[prefix.len()..].chars().all(|ch| ch.is_ascii_digit()))
            .collect()
    }

    pub(crate) fn apps_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock.apps.open_app.is_some() {
            self.apps_flush_svc_inputs(cx);
            self.apps_detail_view(cx)
        } else {
            self.apps_list_view(cx)
        }
    }

    fn apps_edge_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let busy = self.dock.apps.busy.is_some();
        match &self.dock.apps.snap.edge {
            EdgeStatus::Ready { .. } => None,
            EdgeStatus::NeedsMigration { container, project, http_port, https_port } => {
                let (ct, pr, hp, hsp) = (container.clone(), project.clone(), *http_port, *https_port);
                Some(
                    div()
                        .mb(px(14.0))
                        .px(px(14.0))
                        .py(px(11.0))
                        .rounded(px(t::RADIUS_MD))
                        .border_1()
                        .border_color(c::border())
                        .bg(c::field())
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
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .size(px(28.0))
                                        .flex_shrink_0()
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::accent_soft())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Zap, 14.0, c::accent())),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("OpenResty 尚未接入 otter-edge 边缘网络"))
                                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("当前为旧版 host 网络，迁移后支持应用多副本一跳直达与自动负载均衡（自动兼容已有站点，失败自动回滚）")),
                                ),
                        )
                        .child(
                            crate::ui::button_busy("apps-mig-edge", IconName::Zap, if busy { "迁移中…" } else { "一键平滑迁移" }, busy).on_click(cx.listener(move |this, _, _, cx| {
                                this.apps_submit_migrate(ct.clone(), pr.clone(), hp, hsp, cx);
                            })),
                        ),
                )
            }
            EdgeStatus::ExternalUnsupported { container } => Some(
                div()
                    .mb(px(14.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_color(c::danger().opacity(0.4))
                    .bg(c::danger().opacity(0.08))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconName::TriangleAlert, 14.0, c::danger()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(format!("检测到外部接管 Nginx（{container}）：应用域名与多副本路由仅支持 Otter 自装 OpenResty，外部接管暂不支持"))),
            ),
            EdgeStatus::Missing => Some(
                div()
                    .mb(px(14.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_color(c::border())
                    .bg(c::field())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child("服务器尚未安装 OpenResty；应用可先创建并运行容器，绑定域名与 HTTPS 证书需先安装 OpenResty"))
                    .child(
                        crate::ui::button("apps-go-web", IconName::Globe, "前往安装 OpenResty").on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            ),
        }
    }

    fn apps_list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex_1().min_w_0().flex().flex_col();
        if let Some(banner) = self.apps_edge_banner(cx) {
            col = col.child(banner);
        }
        if let Some(msg) = self.dock.apps.busy {
            col = col.child(
                div()
                    .mb(px(12.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::accent_soft())
                    .text_size(px(t::TYPE_CONTROL))
                    .text_color(c::accent())
                    .child(msg),
            );
        }

        if self.dock.apps.loading && !self.dock.apps.loaded {
            return col.child(div().py(px(48.0)).text_center().text_size(px(t::TYPE_BODY)).text_color(c::muted()).child("正在读取服务器应用列表…")).into_any_element();
        }

        if self.dock.apps.snap.apps.is_empty() {
            let empty = div()
                .my(px(28.0))
                .p(px(28.0))
                .rounded(px(t::RADIUS_LG))
                .border_1()
                .border_color(c::border())
                .bg(c::field().opacity(0.75))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(icon(IconName::Layers, 28.0, c::muted()))
                .child(div().text_size(px(t::TYPE_TITLE)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("还没有单机应用"))
                .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child("以应用为单位统一管理镜像、多副本扩缩容、环境变量以及 OpenResty 域名与 HTTPS 证书"))
                .child(
                    div().pt(px(6.0)).child(
                        crate::ui::pri_btn("apps-empty-new", "新建应用", true, None).on_click(cx.listener(|this, _, window, cx| {
                            this.apps_open_create(window, cx);
                        })),
                    ),
                );
            return col.child(empty).into_any_element();
        }

        let mut cards = div().flex().flex_row().flex_wrap().gap(px(12.0));
        for (i, rec) in self.dock.apps.snap.apps.iter().enumerate() {
            let Some(spec) = &rec.spec else { continue };
            let mut desired = 0u32;
            let mut ready = 0u32;
            let mut domains: Vec<String> = Vec::new();
            for svc in &spec.services {
                desired += svc.replicas;
                let cts = self.apps_service_containers(&spec.id, &svc.name);
                ready += cts.iter().filter(|c| c.running()).count() as u32;
                for d in &svc.domains {
                    if !d.host.is_empty() {
                        domains.push(d.host.clone());
                    }
                }
            }
            let healthy = desired > 0 && ready >= desired;
            let st_col = if desired == 0 { c::muted() } else if healthy { c::online() } else { c::warn() };
            let app_id = spec.id.clone();
            let spec_clone = spec.clone();

            let card = div()
                .id(("app-card", i))
                .w(px(320.0))
                .p(px(14.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .cursor_pointer()
                .hover(|s| s.border_color(c::accent().opacity(0.6)).bg(c::hover().opacity(0.6)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dock.apps.open_app = Some(app_id.clone());
                    this.dock.apps.draft = Some(spec_clone.clone());
                    this.dock.apps.active_svc = 0;
                    this.dock.apps.tab = AppTab::Overview;
                    this.dock.apps.form_synced_for = None;
                    cx.notify();
                }))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(spec.name.clone()))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("{} · v{}", spec.id, spec.revision))),
                        )
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(st_col.opacity(0.14))
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(st_col)
                                .child(format!("{ready}/{desired} 副本")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .children(spec.services.iter().map(|s| {
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(c::bg())
                                .border_1()
                                .border_color(c::border())
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::secondary())
                                .child(format!("{} ×{}", s.name, s.replicas))
                        })),
                )
                .when(!domains.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .font_family(MONO)
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::accent())
                            .child(icon(IconName::Globe, 12.0, c::accent()))
                            .child(div().flex_1().min_w_0().truncate().child(domains.join(", "))),
                    )
                });
            cards = cards.child(card);
        }

        col.child(cards).into_any_element()
    }

    fn apps_detail_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = self.dock.apps.draft.clone() else {
            return self.apps_list_view(cx);
        };
        let orig_rec = self.dock.apps.snap.apps.iter().find(|r| r.spec.as_ref().is_some_and(|s| s.id == draft.id));
        let orig_spec = orig_rec.and_then(|r| r.spec.as_ref());
        let plan = AppPlan::diff(orig_spec, &draft);
        let svc_idx = self.dock.apps.active_svc.min(draft.services.len().saturating_sub(1));
        let svc = &draft.services[svc_idx];
        let busy = self.dock.apps.busy.is_some();

        let mut root = div().flex_1().min_w_0().flex().flex_col().gap(px(12.0));
        if let Some(banner) = self.apps_edge_banner(cx) {
            root = root.child(banner);
        }

        // 1. 顶部应用头 + 返回列表 + 删除
        let del_id = draft.id.clone();
        let del_name = draft.name.clone();
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        crate::ui::button("app-back", IconName::ChevronLeft, "应用列表").on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.open_app = None;
                            this.dock.apps.draft = None;
                            this.dock.apps.form_synced_for = None;
                            this.dock.apps.review_open = false;
                            cx.notify();
                        })),
                    )
                    .child(div().text_size(px(t::TYPE_TITLE)).font_weight(FontWeight::BOLD).text_color(c::text()).child(draft.name.clone()))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("{} · v{}", draft.id, draft.revision))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        crate::ui::button("app-add-svc", IconName::Plus, "添加服务").on_click(cx.listener(|this, _, window, cx| {
                            this.apps_open_add_svc(window, cx);
                        })),
                    )
                    .child(
                        crate::ui::button("app-del", IconName::Trash, "删除应用").on_click(cx.listener(move |this, _, _, cx| {
                            if this.dock.apps.busy.is_some() {
                                return;
                            }
                            match apps::delete_script(&del_id, &this.dock.apps.snap.edge) {
                                Ok(script) => {
                                    if let Some(d) = this.apps_docker() {
                                        d.root_run(TAG_DEL, script, 60);
                                        this.dock.apps.busy = Some("正在删除应用…");
                                        cx.notify();
                                    }
                                }
                                Err(e) => {
                                    this.dock.notice = Some((format!("删除「{del_name}」失败：{e}").into(), Instant::now()));
                                    cx.notify();
                                }
                            }
                        })),
                    ),
            );
        root = root.child(header);

        // 2. 服务切换栏（单机应用内支持多个服务）
        let svc_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .children(draft.services.iter().enumerate().map(|(i, s)| {
                let active = i == svc_idx;
                let cts = self.apps_service_containers(&draft.id, &s.name);
                let up = cts.iter().filter(|c| c.running()).count();
                div()
                    .id(("app-svc-pill", i))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .border_1()
                    .border_color(if active { c::accent() } else { c::border() })
                    .bg(if active { c::accent_soft() } else { c::field() })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apps_flush_svc_inputs(cx);
                        this.dock.apps.active_svc = i;
                        this.dock.apps.form_synced_for = None;
                        cx.notify();
                    }))
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if active { c::text() } else { c::secondary() }).child(s.name.clone()))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(format!("{up}/{}", s.replicas)))
            }));
        root = root.child(svc_bar);

        // 3. 5 个详情 Tab（参考 Zeabur Service View）
        let tab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .border_b_1()
            .border_color(c::border())
            .pb(px(6.0))
            .children(AppTab::ALL.iter().enumerate().map(|(i, (tb, label, ic))| {
                let active = self.dock.apps.tab == *tb;
                div()
                    .id(("app-tab", i))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(t::RADIUS_SM))
                    .when(active, |d| d.bg(c::hover()))
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover().opacity(0.6)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apps_flush_svc_inputs(cx);
                        this.dock.apps.tab = *tb;
                        if *tb == AppTab::Logs
                            && let Some(d) = this.dock.apps.draft.clone()
                            && let Some(s) = d.services.get(this.dock.apps.active_svc)
                        {
                            let cts = this.apps_service_containers(&d.id, &s.name);
                            let target = this
                                .dock
                                .apps
                                .log_replica
                                .clone()
                                .filter(|n| cts.iter().any(|c| c.name == *n))
                                .or_else(|| cts.first().map(|c| c.name.clone()));
                            if let Some(cname) = target {
                                this.apps_fetch_logs(cname, cx);
                            }
                        }
                        cx.notify();
                    }))
                    .child(icon(*ic, 13.0, if active { c::accent() } else { c::muted() }))
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if active { c::text() } else { c::secondary() }).child(*label))
            }));
        root = root.child(tab_bar);

        // 4. Tab 主体内容
        let tab_body = match self.dock.apps.tab {
            AppTab::Overview => self.apps_tab_overview(&draft, svc, cx),
            AppTab::Logs => self.apps_tab_logs(&draft, svc, cx),
            AppTab::Networking => self.apps_tab_networking(svc_idx, svc, cx),
            AppTab::Env => self.apps_tab_env(svc_idx, svc, cx),
            AppTab::Settings => self.apps_tab_settings(svc_idx, svc, cx),
            AppTab::Deployments => self.apps_tab_deployments(orig_rec, cx),
        };
        root = root.child(tab_body);

        // 5. 底部浮动 DraftBar（跨 Tab 统一审阅变更）
        if !plan.is_empty() {
            let orig_opt = orig_spec.cloned();
            let draft_bar = div()
                .mt(px(8.0))
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::accent().opacity(0.5))
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().size(px(8.0)).rounded_full().bg(c::accent()))
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("有 {} 项未部署的更改", plan.changes.len())))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if plan.reload_nginx { "将同步更新 OpenResty 路由" } else { "仅更新容器配置" })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            crate::ui::button("app-draft-discard", IconName::X, "放弃").on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.apps.draft = orig_opt.clone();
                                this.dock.apps.form_synced_for = None;
                                this.dock.apps.review_open = false;
                                cx.notify();
                            })),
                        )
                        .child(
                            crate::ui::pri_btn("app-draft-review", if busy { "部署中…" } else { "审阅并应用" }, !busy, None).on_click(cx.listener(|this, _, _, cx| {
                                this.apps_flush_svc_inputs(cx);
                                this.dock.apps.review_open = true;
                                cx.notify();
                            })),
                        ),
                );
            root = root.child(draft_bar);
        }

        root.into_any_element()
    }

    fn apps_tab_overview(&self, spec: &AppSpec, svc: &AppService, cx: &mut Context<Self>) -> Div {
        let cts = self.apps_service_containers(&spec.id, &svc.name);
        let ready = cts.iter().filter(|c| c.running()).count();
        let mut box_el = div().flex().flex_col().gap(px(12.0));

        // 摘要双栏卡
        let summary = div()
            .p(px(14.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_row()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("服务「{}」· {ready}/{} 副本就绪", svc.name, svc.replicas)))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(format!("镜像：{}", svc.image)))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("边缘别名：{}:{}", svc.edge_alias(&spec.id), svc.container_port))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(4.0))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if !svc.domains.is_empty() {
                        format!("绑定域名：{} 个", svc.domains.len())
                    } else if svc.host_port > 0 {
                        format!("IP + 端口访问：:{} → {}", svc.host_port, svc.container_port)
                    } else {
                        "仅应用内网访问".into()
                    }))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("环境变量：{} 项", svc.env.len()))),
            );
        box_el = box_el.child(summary);

        // 副本运行明细
        let mut rep_list = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("运行副本（{}）", cts.len())));

        if cts.is_empty() {
            rep_list = rep_list.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("当前没有运行中的副本容器（若刚修改配置，请点击下方「审阅并应用」部署）"));
        } else {
            for (i, ct) in cts.into_iter().enumerate() {
                let st = self.dock.snap.stats.get(&ct.id).copied().unwrap_or_default();
                let cname = ct.name.clone();
                let (cn1, cn2, cn3, cn4) = (cname.clone(), cname.clone(), cname.clone(), cname.clone());
                let up = ct.running();
                rep_list = rep_list.child(
                    div()
                        .id(("app-rep", i))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::bg())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().size(px(7.0)).rounded_full().bg(if up { c::online() } else { c::danger() }))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(cname))
                                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(ct.status.clone())),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(if up { format!("{:.1}% · {}", st.cpu, docker::fmt_bytes(st.mem)) } else { "—".into() }))
                                .child(
                                    row_btn(("app-rep-file", i), IconName::Folder, "文件").on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn1.clone(), up, super::ctpanel::CtTab::Files, window, cx);
                                    })),
                                )
                                .child(
                                    row_btn(("app-rep-log", i), IconName::ScrollText, "日志").on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock.apps.tab = AppTab::Logs;
                                        this.apps_fetch_logs(cn2.clone(), cx);
                                    })),
                                )
                                .child(
                                    row_btn(("app-rep-term", i), IconName::SquareTerminal, "终端").on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn3.clone(), up, super::ctpanel::CtTab::Term, window, cx);
                                    })),
                                )
                                .child(
                                    row_btn(("app-rep-rst", i), IconName::RotateCw, "重启").on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock_act(crate::docker::Action::Restart(cn4.clone()), cx);
                                    })),
                                ),
                        ),
                );
            }
        }
        box_el.child(rep_list)
    }

    fn apps_tab_logs(&self, spec: &AppSpec, svc: &AppService, cx: &mut Context<Self>) -> Div {
        let cts = self.apps_service_containers(&spec.id, &svc.name);
        let cur_name = self
            .dock
            .apps
            .log_replica
            .clone()
            .filter(|n| cts.iter().any(|c| c.name == *n))
            .or_else(|| cts.first().map(|c| c.name.clone()));
        let cur_up = cur_name
            .as_ref()
            .and_then(|n| cts.iter().find(|c| c.name == *n))
            .is_some_and(|c| c.running());

        let mut bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0));

        let pills = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .children(cts.iter().enumerate().map(|(i, ct)| {
                let cname = ct.name.clone();
                let active = cur_name.as_deref() == Some(cname.as_str());
                let up = ct.running();
                let target = cname.clone();
                div()
                    .id(("app-log-rep", i))
                    .px(px(9.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .border_1()
                    .border_color(if active { c::accent() } else { c::border() })
                    .bg(if active { c::accent_soft() } else { c::field() })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apps_fetch_logs(target.clone(), cx);
                    }))
                    .child(div().size(px(6.0)).rounded_full().bg(if up { c::online() } else { c::danger() }))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(if active { c::text() } else { c::secondary() }).child(cname))
            }));
        bar = bar.child(pills);

        if let Some(cname) = cur_name.clone() {
            let (c_ref, c_term, c_file, c_live) = (cname.clone(), cname.clone(), cname.clone(), cname.clone());
            let loading = self.dock.apps.log_loading;
            bar = bar.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::ui::button_busy("app-log-refresh", IconName::RefreshCw, if loading { "刷新中…" } else { "刷新日志" }, loading).on_click(cx.listener(move |this, _, _, cx| {
                            this.apps_fetch_logs(c_ref.clone(), cx);
                        })),
                    )
                    .child(
                        crate::ui::button("app-log-live", IconName::ScrollText, "实时抽屉").on_click(cx.listener(move |this, _, window, cx| {
                            this.ct_open(c_live.clone(), cur_up, super::ctpanel::CtTab::Logs, window, cx);
                        })),
                    )
                    .child(
                        crate::ui::button("app-log-file", IconName::Folder, "文件").on_click(cx.listener(move |this, _, window, cx| {
                            this.ct_open(c_file.clone(), cur_up, super::ctpanel::CtTab::Files, window, cx);
                        })),
                    )
                    .child(
                        crate::ui::button("app-log-term", IconName::SquareTerminal, "进入终端").on_click(cx.listener(move |this, _, window, cx| {
                            this.ct_open(c_term.clone(), cur_up, super::ctpanel::CtTab::Term, window, cx);
                        })),
                    ),
            );
        }

        let content = if cts.is_empty() {
            div().py(px(28.0)).text_center().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("当前服务还没有运行中的副本容器").into_any_element()
        } else if self.dock.apps.log_loading && self.dock.apps.log_text.is_empty() {
            div().py(px(28.0)).text_center().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("正在拉取最近 200 行容器日志…").into_any_element()
        } else {
            let txt = if self.dock.apps.log_text.trim().is_empty() {
                "（暂无日志输出）".to_string()
            } else {
                self.dock.apps.log_text.clone()
            };
            div()
                .id("app-log-box")
                .h(px(420.0))
                .overflow_y_scroll()
                .p(px(12.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::sunken())
                .font_family(MONO)
                .text_size(px(11.5))
                .line_height(px(18.0))
                .text_color(c::secondary())
                .child(txt)
                .into_any_element()
        };

        div().flex().flex_col().gap(px(10.0)).child(bar).child(content)
    }

    fn apps_tab_networking(&self, svc_idx: usize, svc: &AppService, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_check, form_field, select_sized, text_field};
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 宿主机端口暴露（IP + 端口访问，单副本直通）
        let host_ip = self
            .workspace
            .active
            .and_then(|i| self.workspace.tabs.get(i))
            .and_then(|t| t.node())
            .and_then(|id| self.node_by_id(id))
            .map(|n| {
                let h = n.user_host.rsplit_once('@').map(|(_, h)| h).unwrap_or(&n.user_host);
                h.split(':').next().unwrap_or(h).to_string()
            })
            .unwrap_or_else(|| "<服务器IP>".into());
        if let Some(hpi) = &self.dock.apps.host_port_in {
            let hp = svc.host_port;
            let mut port_card = div()
                .p(px(12.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("IP + 端口访问（宿主机端口映射）"))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(if hp > 0 { c::accent() } else { c::muted() }).child(if hp > 0 {
                            format!("http://{host_ip}:{hp} → :{}", svc.container_port)
                        } else {
                            "未映射（不占宿主机端口）".into()
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().w(px(220.0)).child(text_field(hpi).mono(true)))
                        .child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("无域名时可通过 服务器IP:宿主机端口 直接访问；仅支持单副本，多副本请使用下方域名访问")),
                );
            if hp > 0 && svc.replicas > 1 {
                port_card = port_card.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child("当前副本数大于 1，无法直接映射同一宿主机端口；请将副本数调为 1 或清空宿主机端口改用域名访问"));
            }
            col = col.child(port_card);
        }

        // 已绑定域名列表
        let mut list = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("已绑定域名与 HTTPS 证书"))
                    .child(
                        crate::ui::form_link("app-manage-certs", Some(IconName::Shield), "前往「网站」管理证书与续期").on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            );

        if svc.domains.is_empty() {
            list = list.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("尚未绑定域名，可在下方添加；证书直接复用「网站」模块中的证书并跟随自动续期"));
        } else {
            for (di, d) in svc.domains.iter().enumerate() {
                let cert_lbl = if d.auto_cert {
                    let via = if d.acme_dns.is_empty() { "HTTP 验证" } else { "DNS 验证" };
                    if d.force_https {
                        format!("自动申请 HTTPS（{via} · 强制跳转）")
                    } else {
                        format!("自动申请 HTTPS（{via}）")
                    }
                } else if d.cert.is_empty() {
                    "仅 HTTP".to_string()
                } else if d.force_https {
                    format!("HTTPS · {}（强制跳转）", d.cert)
                } else {
                    format!("HTTPS · {}", d.cert)
                };
                let has_tls = d.has_https();
                let mut tags = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
                tags = tags.child(
                    div()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(t::RADIUS_XS))
                        .bg(if !has_tls { c::field() } else { c::online().opacity(0.14) })
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(if !has_tls { c::muted() } else { c::online() })
                        .child(cert_lbl),
                );
                if !d.redirect_to.is_empty() {
                    let code = if d.redirect_permanent { "301" } else { "302" };
                    tags = tags.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(t::RADIUS_XS))
                            .bg(c::accent_soft())
                            .font_family(MONO)
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::accent())
                            .child(format!("{code} → {}", d.redirect_to)),
                    );
                }
                if !d.basic_auth.is_empty() {
                    let user = d.basic_auth.split(':').next().unwrap_or("auth");
                    tags = tags.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(t::RADIUS_XS))
                            .bg(c::warn().opacity(0.14))
                            .font_family(MONO)
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::warn())
                            .child(format!("Basic Auth ({user})")),
                    );
                }
                let mut dom_card = div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::bg())
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(d.host.clone()))
                                    .child(tags),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .when(d.redirect_to.is_empty(), |el| {
                                        el.child(
                                            row_btn(("app-dom-add-rt", di), IconName::Plus, "添加反代").on_click(cx.listener(move |this, _, window, cx| {
                                                this.apps_open_route_modal(RouteModalTarget::Detail { svc_idx, dom_idx: di }, window, cx);
                                            })),
                                        )
                                    })
                                    .child(
                                        row_btn(("app-dom-rm", di), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx))
                                                && di < s.domains.len()
                                            {
                                                s.domains.remove(di);
                                                cx.notify();
                                            }
                                        })),
                                    ),
                            ),
                    );
                // 该域名下挂载的多条反向代理规则
                if d.redirect_to.is_empty() {
                    let routes: Vec<AppProxyRoute> = if d.routes.is_empty() {
                        vec![AppProxyRoute::for_service("/", &svc.name)]
                    } else {
                        d.routes.clone()
                    };
                    let mut rt_box = div()
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(c::line())
                        .flex()
                        .flex_col()
                        .gap(px(4.0));
                    for (ri, r) in routes.iter().enumerate() {
                        let tgt_lbl = if !r.target_url.is_empty() {
                            r.target_url.clone()
                        } else {
                            let sname = if r.target_service.is_empty() { svc.name.as_str() } else { r.target_service.as_str() };
                            format!("服务 {sname}")
                        };
                        let can_rm = d.routes.len() > 1;
                        rt_box = rt_box.child(
                            div()
                                .px(px(8.0))
                                .py(px(5.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(c::field())
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_CAPTION))
                                        .child(div().text_color(c::accent()).child(r.path.clone()))
                                        .child(div().text_color(c::ghost()).child("→"))
                                        .child(div().text_color(c::secondary()).child(tgt_lbl))
                                        .when(r.strip_prefix, |el| {
                                            el.child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::bg()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child("去前缀"))
                                        }),
                                )
                                .when(can_rm, |el| {
                                    el.child(
                                        row_btn(("app-dom-rt-rm", di * 100 + ri), IconName::X, "删除").on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(dom) = this
                                                .dock
                                                .apps
                                                .draft
                                                .as_mut()
                                                .and_then(|d| d.services.get_mut(svc_idx))
                                                .and_then(|s| s.domains.get_mut(di))
                                                && ri < dom.routes.len()
                                            {
                                                dom.routes.remove(ri);
                                                cx.notify();
                                            }
                                        })),
                                    )
                                }),
                        );
                    }
                    dom_card = dom_card.child(rt_box);
                }
                list = list.child(dom_card);
            }
        }
        col = col.child(list);

        // 添加域名表单（0=仅 HTTP, 1=自动申请证书, 2..=复用已有证书）
        let mut cert_opts: Vec<String> = vec![
            "不使用证书（仅 HTTP）".into(),
            "自动申请 HTTPS 证书（ACME）".into(),
        ];
        cert_opts.extend(self.dock.apps.snap.certs.iter().map(|c| format!("复用证书：{c}")));
        let cert_items: Vec<MenuItem> = cert_opts.iter().map(|s| MenuItem::new(s.clone())).collect();
        let c_idx = self.dock.apps.dom_cert_idx.min(cert_opts.len().saturating_sub(1));
        let is_auto_cert = c_idx == 1;
        let has_https_opt = c_idx >= 1;
        let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
        let cert_sel = select_sized(
            FIELD_H,
            "app-dom-cert",
            IconName::Shield,
            cert_items,
            c_idx,
            self.dock.apps.dom_cert_open,
            move |_, cx| {
                e1.update(cx, |this, cx| {
                    this.dock.apps.dom_cert_open = !this.dock.apps.dom_cert_open;
                    cx.notify();
                });
            },
            move |i, _, cx| {
                e2.update(cx, |this, cx| {
                    this.dock.apps.dom_cert_idx = i;
                    this.dock.apps.dom_cert_open = false;
                    cx.notify();
                });
            },
            move |_, cx| {
                e3.update(cx, |this, cx| {
                    this.dock.apps.dom_cert_open = false;
                    cx.notify();
                });
            },
            None,
        );

        let mut add_box = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("添加域名绑定"));

        if let (Some(hi), Some(ri), Some(ai)) = (
            &self.dock.apps.dom_host_in,
            &self.dock.apps.dom_redir_in,
            &self.dock.apps.dom_auth_in,
        ) {
            add_box = add_box
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(div().flex_1().child(form_field("域名").child(text_field(hi).mono(true))))
                        .child(div().w(px(260.0)).child(form_field("HTTPS 证书").child(cert_sel))),
                );
            if is_auto_cert {
                add_box = add_box.child(self.apps_auto_cert_fields("app-dom-acme-acct", "app-dom-acme-ca", "app-dom-acme-reg", "app-dom-dns", cx));
            }
            add_box = add_box
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(div().flex_1().child(text_field(ri).mono(true)))
                        .child(div().flex_1().child(text_field(ai).mono(true))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(14.0))
                                .when(has_https_opt, |d| {
                                    d.child(
                                        form_check("app-dom-fhttps", self.dock.apps.dom_force_https, "HTTP 强制跳转 HTTPS", "80 → 443 并保留 ACME 续期路径").on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.dom_force_https = !this.dock.apps.dom_force_https;
                                            cx.notify();
                                        })),
                                    )
                                })
                                .child(
                                    form_check("app-dom-rperm", self.dock.apps.dom_redir_perm, "永久重定向 (301)", "取消勾选则使用 302 临时跳转").on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.dom_redir_perm = !this.dock.apps.dom_redir_perm;
                                        cx.notify();
                                    })),
                                ),
                        )
                        .child(
                            crate::ui::button("app-dom-add", IconName::Plus, "加入草稿").on_click(cx.listener(move |this, _, window, cx| {
                                let host = this.dock.apps.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                if host.is_empty() {
                                    this.dock.notice = Some(("请输入域名".into(), Instant::now()));
                                    cx.notify();
                                    return;
                                }
                                let redirect_to = this.dock.apps.dom_redir_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                let basic_auth = this.dock.apps.dom_auth_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                let c_idx = this.dock.apps.dom_cert_idx;
                                let auto_cert = c_idx == 1;
                                let cert = if c_idx >= 2 {
                                    this.dock.apps.snap.certs.get(c_idx - 2).cloned().unwrap_or_default()
                                } else {
                                    String::new()
                                };
                                let (acme_ca, acme_email, acme_dns) = if auto_cert {
                                    match this.apps_resolve_auto_cert(cx) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            this.dock.notice = Some((e.into(), Instant::now()));
                                            cx.notify();
                                            return;
                                        }
                                    }
                                } else {
                                    ("letsencrypt".into(), String::new(), String::new())
                                };
                                let force_https = c_idx >= 1 && this.dock.apps.dom_force_https;
                                let redirect_permanent = this.dock.apps.dom_redir_perm;
                                if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                    let sname = s.name.clone();
                                    s.domains.push(AppDomain {
                                        host,
                                        routes: vec![AppProxyRoute::for_service("/", sname)],
                                        cert,
                                        force_https,
                                        auto_cert,
                                        acme_ca,
                                        acme_email,
                                        acme_dns,
                                        redirect_to,
                                        redirect_permanent,
                                        basic_auth,
                                    });
                                }
                                for inp in [this.dock.apps.dom_host_in.clone(), this.dock.apps.dom_redir_in.clone(), this.dock.apps.dom_auth_in.clone()].into_iter().flatten() {
                                    inp.update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                cx.notify();
                            })),
                        ),
                );
        }
        col.child(add_box)
    }

    fn apps_tab_settings(&self, svc_idx: usize, svc: &AppService, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_check, form_field, form_pair, select_sized, text_field};
        let a = &self.dock.apps;
        let part = a.settings_part;
        let show = |p: SettingsPart| part == SettingsPart::All || part == p;

        let mut col = div().flex().flex_col().gap(px(14.0));

        // 顶部锚点快捷导航条（参考 Zeabur PartNav）
        let nav = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .children(SettingsPart::ALL.iter().enumerate().map(|(i, (p, lbl))| {
                let active = part == *p;
                div()
                    .id(("app-set-part", i))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .border_1()
                    .border_color(if active { c::accent() } else { c::border() })
                    .bg(if active { c::accent_soft() } else { c::field() })
                    .cursor_pointer()
                    .text_size(px(t::TYPE_CAPTION))
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if active { c::text() } else { c::secondary() })
                    .child(*lbl)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.apps.settings_part = *p;
                        cx.notify();
                    }))
            }));
        col = col.child(nav);

        // ---- 分区 1：计算与镜像 ----
        if show(SettingsPart::Compute) {
            let mut card = div()
                .p(px(14.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("计算与镜像"));

            if let Some(inp) = &a.image_in {
                card = card.child(form_field("容器镜像").required().hint("修改标签或镜像地址后点击底部「审阅并应用」即可滚动更新").child(text_field(inp).mono(true)));
            }

            let cur_rep = svc.replicas;
            let stepper = div()
                .h(px(34.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::bg())
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .id("app-rep-dec")
                        .w(px(34.0))
                        .h_full()
                        .border_r_1()
                        .border_color(c::field_border())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .text_size(px(14.0))
                        .text_color(c::secondary())
                        .child("−")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                s.replicas = s.replicas.saturating_sub(1);
                                cx.notify();
                            }
                        })),
                )
                .child(
                    div()
                        .w(px(56.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family(MONO)
                        .text_size(px(t::TYPE_BODY))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c::text())
                        .child(format!("{cur_rep}")),
                )
                .child(
                    div()
                        .id("app-rep-inc")
                        .w(px(34.0))
                        .h_full()
                        .border_l_1()
                        .border_color(c::field_border())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .text_size(px(14.0))
                        .text_color(c::secondary())
                        .child("+")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                s.replicas = (s.replicas + 1).min(MAX_REPLICAS);
                                cx.notify();
                            }
                        })),
                );
            let rep_ctrl = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(stepper)
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("0 停止，最多 {MAX_REPLICAS} 副本")));

            let port_f = a
                .port_in
                .as_ref()
                .map(|inp| form_field("容器端口").hint("服务在容器内监听的端口（不占宿主机端口）").child(text_field(inp).mono(true)).into_any_element())
                .unwrap_or_else(|| div().into_any_element());

            card = card.child(form_pair(form_field("副本数 (Replicas)").child(rep_ctrl), port_f));

            if let (Some(ci), Some(mi)) = (&a.cpu_in, &a.mem_in) {
                card = card.child(form_pair(
                    form_field("CPU 上限（核）").hint("例如 0.5 或 2，留空不限制").child(text_field(ci).mono(true)),
                    form_field("内存上限（MB）").hint("例如 512 或 2048，留空不限制").child(text_field(mi).mono(true)),
                ));
            }

            if let Some(cmd_i) = &a.cmd_in {
                card = card.child(form_field("启动命令（可选）").child(text_field(cmd_i).mono(true)));
            }

            let rst_vals = ["unless-stopped", "always", "on-failure", "no"];
            let rst_items = vec![
                MenuItem::new("unless-stopped（默认）"),
                MenuItem::new("always（始终重启）"),
                MenuItem::new("on-failure（异常退出时重启）"),
                MenuItem::new("no（不自动重启）"),
            ];
            let rst_idx = rst_vals.iter().position(|v| *v == svc.restart_policy).unwrap_or(0);
            let (re1, re2, re3) = (cx.entity(), cx.entity(), cx.entity());
            let rst_sel = select_sized(
                FIELD_H,
                "app-set-rst",
                IconName::RotateCw,
                rst_items,
                rst_idx,
                a.restart_open,
                move |_, cx| {
                    re1.update(cx, |this, cx| {
                        this.dock.apps.restart_open = !this.dock.apps.restart_open;
                        cx.notify();
                    });
                },
                move |i, _, cx| {
                    re2.update(cx, |this, cx| {
                        this.dock.apps.restart_open = false;
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.restart_policy = rst_vals[i.min(3)].to_string();
                        }
                        cx.notify();
                    });
                },
                move |_, cx| {
                    re3.update(cx, |this, cx| {
                        this.dock.apps.restart_open = false;
                        cx.notify();
                    });
                },
                None,
            );

            let pull_vals = ["missing", "always"];
            let pull_items = vec![
                MenuItem::new("本地无镜像时拉取 (missing)"),
                MenuItem::new("部署前始终拉取最新 (always)"),
            ];
            let pull_idx = usize::from(svc.pull_policy == "always");
            let (pe1, pe2, pe3) = (cx.entity(), cx.entity(), cx.entity());
            let pull_sel = select_sized(
                FIELD_H,
                "app-set-pull",
                IconName::Download,
                pull_items,
                pull_idx,
                a.pull_open,
                move |_, cx| {
                    pe1.update(cx, |this, cx| {
                        this.dock.apps.pull_open = !this.dock.apps.pull_open;
                        cx.notify();
                    });
                },
                move |i, _, cx| {
                    pe2.update(cx, |this, cx| {
                        this.dock.apps.pull_open = false;
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.pull_policy = pull_vals[i.min(1)].to_string();
                        }
                        cx.notify();
                    });
                },
                move |_, cx| {
                    pe3.update(cx, |this, cx| {
                        this.dock.apps.pull_open = false;
                        cx.notify();
                    });
                },
                None,
            );
            card = card.child(form_pair(form_field("重启策略").child(rst_sel), form_field("镜像拉取策略").child(pull_sel)));

            // 私有镜像仓库状态 + 登录入口
            let reg_summary = if a.snap.registries.is_empty() {
                "当前仅使用公共仓库（如需拉取私有镜像请先登录仓库）".to_string()
            } else {
                format!("已登录私有仓库：{}", a.snap.registries.join("、"))
            };
            card = card.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(t::RADIUS_SM))
                    .border_1()
                    .border_color(c::border())
                    .bg(c::bg())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(reg_summary))
                    .child(
                        crate::ui::button("app-set-reg-add", IconName::KeyRound, "登录私有仓库").on_click(cx.listener(|this, _, window, cx| {
                            this.apps_open_reg_modal(window, cx);
                        })),
                    ),
            );

            // 额外接入的 Docker 网络（直连已有数据库/Redis 等容器网络）
            if !a.snap.networks.is_empty() {
                let mut net_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
                for (ni, net) in a.snap.networks.iter().enumerate() {
                    let selected = svc.extra_networks.iter().any(|x| x == net);
                    let net_name = net.clone();
                    net_chips = net_chips.child(
                        div()
                            .id(("app-set-net", ni))
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(if selected { c::accent() } else { c::border() })
                            .bg(if selected { c::accent_soft() } else { c::bg() })
                            .cursor_pointer()
                            .font_family(MONO)
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(if selected { c::text() } else { c::secondary() })
                            .child(if selected { format!("✓ {net}") } else { net.clone() })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                    if let Some(pos) = s.extra_networks.iter().position(|x| x == &net_name) {
                                        s.extra_networks.remove(pos);
                                    } else {
                                        s.extra_networks.push(net_name.clone());
                                    }
                                    cx.notify();
                                }
                            })),
                    );
                }
                card = card.child(form_field("额外接入的 Docker 网络（直连已有数据库或微服务）").child(net_chips));
            }

            card = card.child(
                form_check("app-set-tz", svc.sync_timezone, "同步宿主机时区", "自动以只读挂载 /etc/localtime，避免容器日志时间差 8 小时").on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                        s.sync_timezone = !s.sync_timezone;
                        cx.notify();
                    }
                })),
            );
            col = col.child(card);
        }

        // ---- 分区 2：镜像自动更新 ----
        if show(SettingsPart::AutoUpdate) {
            let au = &svc.auto_update;
            let mut card = div()
                .p(px(14.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("镜像自动更新"))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("由服务器统一每分钟调度器按此服务频率独立检查")),
                )
                .child(
                    form_check("app-au-en", au.enabled, "启用此服务镜像自动更新", "检测到远端新 Digest 时自动拉取并重建全部副本").on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.auto_update.enabled = !s.auto_update.enabled;
                            cx.notify();
                        }
                    })),
                );
            if au.enabled {
                let modes = [MenuItem::new("每天定时"), MenuItem::new("每 N 小时"), MenuItem::new("每 N 分钟")];
                let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                let mode_sel = select_sized(
                    FIELD_H,
                    "app-au-mode",
                    IconName::Clock,
                    modes.to_vec(),
                    a.au_mode_idx.min(2),
                    a.au_mode_open,
                    move |_, cx| {
                        e1.update(cx, |this, cx| {
                            this.dock.apps.au_mode_open = !this.dock.apps.au_mode_open;
                            cx.notify();
                        });
                    },
                    move |i, window, cx| {
                        e2.update(cx, |this, cx| {
                            this.dock.apps.au_mode_idx = i;
                            this.dock.apps.au_mode_open = false;
                            let def = match i {
                                1 => "6",
                                2 => "30",
                                _ => "03:00",
                            };
                            if let Some(inp) = this.dock.apps.au_val_in.clone() {
                                inp.update(cx, |s, cx| s.set_value(def, window, cx));
                            }
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        e3.update(cx, |this, cx| {
                            this.dock.apps.au_mode_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                let val_hint = match a.au_mode_idx {
                    1 => "每隔多少小时检查一次，例如 6",
                    2 => "每隔多少分钟检查一次，例如 30",
                    _ => "每天检查时刻（24 小时制），例如 03:00",
                };
                if let Some(vi) = &a.au_val_in {
                    card = card.child(form_pair(
                        form_field("检查频率").child(mode_sel),
                        form_field("时间 / 间隔").hint(val_hint).child(text_field(vi).mono(true)),
                    ));
                }
                card = card.child(
                    form_check("app-au-prune", au.prune_old, "更新后自动清理旧镜像", "释放不再被引用的旧版本镜像层").on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.auto_update.prune_old = !s.auto_update.prune_old;
                            cx.notify();
                        }
                    })),
                );
            }
            col = col.child(card);
        }

        // ---- 分区 3：健康检查 ----
        if show(SettingsPart::Health) {
            let hc = &svc.health;
            let kinds = [HealthKind::None, HealthKind::Http, HealthKind::Tcp, HealthKind::Cmd];
            let k_idx = kinds.iter().position(|k| *k == hc.kind).unwrap_or(0);
            let k_items: Vec<MenuItem> = kinds.iter().map(|k| MenuItem::new(k.label())).collect();
            let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
            let kind_sel = select_sized(
                FIELD_H,
                "app-hc-kind",
                IconName::Activity,
                k_items,
                k_idx,
                a.hc_kind_open,
                move |_, cx| {
                    e1.update(cx, |this, cx| {
                        this.dock.apps.hc_kind_open = !this.dock.apps.hc_kind_open;
                        cx.notify();
                    });
                },
                move |i, _, cx| {
                    e2.update(cx, |this, cx| {
                        this.dock.apps.hc_kind_open = false;
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.health.kind = kinds[i.min(3)];
                        }
                        cx.notify();
                    });
                },
                move |_, cx| {
                    e3.update(cx, |this, cx| {
                        this.dock.apps.hc_kind_open = false;
                        cx.notify();
                    });
                },
                None,
            );
            let preset_port = svc.container_port;
            let mut card = div()
                .p(px(14.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("健康检查（Docker Healthcheck）"))
                        .when(hc.kind == HealthKind::None && preset_port > 0, |d| {
                            d.child(
                                crate::ui::button("app-hc-preset", IconName::Zap, "一键填入 HTTP 探针").on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                        s.health.kind = HealthKind::Http;
                                        s.health.target = "/".into();
                                        s.health.port = preset_port;
                                    }
                                    if let Some(inp) = this.dock.apps.hc_target_in.clone() {
                                        inp.update(cx, |s, cx| s.set_value("/", window, cx));
                                    }
                                    if let Some(inp) = this.dock.apps.hc_port_in.clone() {
                                        inp.update(cx, |s, cx| s.set_value(&preset_port.to_string(), window, cx));
                                    }
                                    cx.notify();
                                })),
                            )
                        }),
                )
                .child(form_field("探测方式").child(kind_sel));

            if hc.kind != HealthKind::None {
                let mut hc_box = div()
                    .p(px(10.0))
                    .rounded(px(t::RADIUS_SM))
                    .border_1()
                    .border_color(c::border())
                    .bg(c::bg())
                    .flex()
                    .flex_col()
                    .gap(px(8.0));
                if hc.kind == HealthKind::Http
                    && let (Some(ti), Some(pi)) = (&a.hc_target_in, &a.hc_port_in)
                {
                    hc_box = hc_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(div().flex_1().child(form_field("HTTP 路径").child(text_field(ti).mono(true))))
                            .child(div().w(px(130.0)).child(form_field("端口（0=容器端口）").child(text_field(pi).mono(true)))),
                    );
                } else if hc.kind == HealthKind::Tcp
                    && let Some(pi) = &a.hc_port_in
                {
                    hc_box = hc_box.child(form_field("TCP 探测端口（0 表示沿用容器端口）").child(text_field(pi).mono(true)));
                } else if hc.kind == HealthKind::Cmd
                    && let Some(ti) = &a.hc_target_in
                {
                    hc_box = hc_box.child(form_field("自定义检测命令").child(text_field(ti).mono(true)));
                }
                if let (Some(ii), Some(toi), Some(ri)) = (&a.hc_interval_in, &a.hc_timeout_in, &a.hc_retries_in) {
                    hc_box = hc_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(div().flex_1().child(form_field("间隔（秒）").child(text_field(ii).mono(true))))
                            .child(div().flex_1().child(form_field("超时（秒）").child(text_field(toi).mono(true))))
                            .child(div().flex_1().child(form_field("重试次数").child(text_field(ri).mono(true)))),
                    );
                }
                card = card.child(hc_box);
            }
            col = col.child(card);
        }

        // ---- 分区 4：存储挂载 ----
        if show(SettingsPart::Storage) {
            let mut card = div()
                .p(px(14.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("存储挂载（{}）", svc.mounts.len())));

            if svc.mounts.is_empty() {
                card = card.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("暂无持久化目录或卷挂载"));
            } else {
                for (mi, m) in svc.mounts.iter().enumerate() {
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::bg())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(format!("{} → {}{}", m.source, m.target, if m.read_only { " (ro)" } else { "" })))
                            .child(row_btn(("app-mnt-rm", mi), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx))
                                    && mi < s.mounts.len()
                                {
                                    s.mounts.remove(mi);
                                    cx.notify();
                                }
                            }))),
                    );
                }
            }
            if let (Some(si), Some(ti)) = (&a.mnt_src_in, &a.mnt_tgt_in) {
                card = card
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(div().flex_1().child(text_field(si).mono(true)))
                            .child(div().flex_1().child(text_field(ti).mono(true))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                form_check("app-mnt-ro", a.mnt_ro, "只读挂载 (:ro)", "容器内禁止写入").on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.mnt_ro = !this.dock.apps.mnt_ro;
                                    cx.notify();
                                })),
                            )
                            .child(
                                crate::ui::button("app-mnt-add", IconName::Plus, "加入草稿").on_click(cx.listener(move |this, _, window, cx| {
                                    let src = this.dock.apps.mnt_src_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                    let tgt = this.dock.apps.mnt_tgt_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                    if src.is_empty() || tgt.is_empty() {
                                        return;
                                    }
                                    let ro = this.dock.apps.mnt_ro;
                                    if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                        s.mounts.push(crate::apps::AppMount { source: src, target: tgt, read_only: ro });
                                    }
                                    if let Some(inp) = this.dock.apps.mnt_src_in.clone() {
                                        inp.update(cx, |s, cx| s.set_value("", window, cx));
                                    }
                                    if let Some(inp) = this.dock.apps.mnt_tgt_in.clone() {
                                        inp.update(cx, |s, cx| s.set_value("", window, cx));
                                    }
                                    cx.notify();
                                })),
                            ),
                    );
            }
            col = col.child(card);
        }

        col
    }

    fn apps_tab_env(&self, svc_idx: usize, svc: &AppService, cx: &mut Context<Self>) -> Div {
        use crate::ui::text_field;
        let raw_mode = self.dock.apps.env_raw_mode;
        let mut col = div().flex().flex_col().gap(px(12.0));

        // 模式切换栏（表单模式 ↔ .env 文本批量编辑）
        let mode_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("环境变量（统一存放在 0600 机密文件，通过 --env-file 注入容器）"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("app-env-mode-form")
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(if !raw_mode { c::accent() } else { c::border() })
                            .bg(if !raw_mode { c::accent_soft() } else { c::field() })
                            .cursor_pointer()
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(if !raw_mode { c::text() } else { c::secondary() })
                            .child("表单模式")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.env_raw_mode = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("app-env-mode-raw")
                            .px(px(9.0))
                            .py(px(4.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(if raw_mode { c::accent() } else { c::border() })
                            .bg(if raw_mode { c::accent_soft() } else { c::field() })
                            .cursor_pointer()
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(if raw_mode { c::text() } else { c::secondary() })
                            .child(".env 批量编辑")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(s) = this.dock.apps.draft.as_ref().and_then(|d| d.services.get(svc_idx)) {
                                    let txt = apps::format_dotenv(&s.env);
                                    if let Some(ta) = this.dock.apps.env_raw_in.clone() {
                                        ta.update(cx, |st, cx| st.set_value(&txt, window, cx));
                                    }
                                }
                                this.dock.apps.env_raw_err = None;
                                this.dock.apps.env_raw_mode = true;
                                cx.notify();
                            })),
                    ),
            );
        col = col.child(mode_bar);

        if raw_mode {
            let mut raw_box = div()
                .p(px(12.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("支持直接粘贴标准 .env 内容（支持 export 前缀、# 注释、引号）；全部统一存为 0600 机密文件，已保存变量保持 `***` 即保留服务器原值"));

            if let Some(ta) = &self.dock.apps.env_raw_in {
                raw_box = raw_box.child(
                    div()
                        .p(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .border_1()
                        .border_color(c::field_border())
                        .bg(c::bg())
                        .font_family(MONO)
                        .child(Textarea::new(ta).appearance(false).with_size(px(12.0 / 0.875))),
                );
            }
            if let Some(err) = &self.dock.apps.env_raw_err {
                raw_box = raw_box.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(err.clone()));
            }
            raw_box = raw_box.child(
                div().flex().flex_row().justify_end().child(
                    crate::ui::pri_btn("app-env-raw-apply", "解析并应用到草稿", true, None).on_click(cx.listener(move |this, _, _, cx| {
                        let txt = this.dock.apps.env_raw_in.as_ref().map(|t| t.read(cx).value().to_string()).unwrap_or_default();
                        let existing = this
                            .dock
                            .apps
                            .draft
                            .as_ref()
                            .and_then(|d| d.services.get(svc_idx))
                            .map(|s| s.env.clone())
                            .unwrap_or_default();
                        let (parsed, errs) = apps::parse_dotenv(&txt, &existing);
                        if !errs.is_empty() {
                            this.dock.apps.env_raw_err = Some(errs.join("；"));
                            cx.notify();
                            return;
                        }
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.env = parsed;
                        }
                        this.dock.apps.env_raw_err = None;
                        this.dock.apps.env_raw_mode = false;
                        cx.notify();
                    })),
                ),
            );
            return col.child(raw_box);
        }

        let mut list = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(6.0));

        if svc.env.is_empty() {
            list = list.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("暂无环境变量"));
        } else {
            for (ei, e) in svc.env.iter().enumerate() {
                let val_disp = if e.secret {
                    if e.value.is_empty() && e.has_saved { "••••••••（已保存在服务器）".into() } else { "••••••••（待写入机密文件）".into() }
                } else {
                    e.value.clone()
                };
                list = list.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::bg())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .font_family(MONO)
                                .text_size(px(t::TYPE_CONTROL))
                                .child(div().text_color(c::text()).child(e.key.clone()))
                                .child(div().text_color(c::ghost()).child("="))
                                .child(div().flex_1().min_w_0().truncate().text_color(if e.secret { c::warn() } else { c::secondary() }).child(val_disp)),
                        )
                        .child(
                            row_btn(("app-env-rm", ei), IconName::Trash, "删除").on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx))
                                    && ei < s.env.len()
                                {
                                    s.env.remove(ei);
                                    cx.notify();
                                }
                            })),
                        ),
                );
            }
        }
        col = col.child(list);

        let mut add_box = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("添加环境变量"));

        if let (Some(ki), Some(vi)) = (&self.dock.apps.env_k_in, &self.dock.apps.env_v_in) {
            add_box = add_box
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(div().w(px(200.0)).child(text_field(ki).mono(true)))
                        .child(div().flex_1().child(text_field(vi).mono(true))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("固定写入 0600 机密 env 文件，不落盘到 app.json 明文"))
                        .child(
                            crate::ui::button("app-env-add", IconName::Plus, "加入草稿").on_click(cx.listener(move |this, _, window, cx| {
                                let k = this.dock.apps.env_k_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                if k.is_empty() {
                                    return;
                                }
                                let v = this.dock.apps.env_v_in.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
                                if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                    if let Some(ex) = s.env.iter_mut().find(|e| e.key == k) {
                                        ex.value = v;
                                        ex.secret = true;
                                        ex.has_saved = false;
                                    } else {
                                        s.env.push(AppEnv { key: k, value: v, secret: true, has_saved: false });
                                    }
                                }
                                if let Some(inp) = this.dock.apps.env_k_in.clone() {
                                    inp.update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                if let Some(inp) = this.dock.apps.env_v_in.clone() {
                                    inp.update(cx, |s, cx| s.set_value("", window, cx));
                                }
                                cx.notify();
                            })),
                        ),
                );
        }
        col.child(add_box)
    }

    fn apps_tab_deployments(&self, rec: Option<&AppRecord>, cx: &mut Context<Self>) -> Div {
        let mut box_el = div()
            .p(px(12.0))
            .rounded(px(t::RADIUS_MD))
            .border_1()
            .border_color(c::border())
            .bg(c::field())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("历史版本快照（最近 10 个版本，支持一键回滚）"));

        let revs = rec.map(|r| r.revisions.as_slice()).unwrap_or(&[]);
        if revs.is_empty() {
            return box_el.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("暂无历史版本记录"));
        }
        let cur_rev = rec.and_then(|r| r.spec.as_ref()).map(|s| s.revision).unwrap_or(0);
        for (i, r) in revs.iter().enumerate() {
            let is_cur = r.rev == cur_rev;
            let target_spec = r.spec.clone();
            let summary: String = r.spec.services.iter().map(|s| format!("{}:{} (×{})", s.name, s.image, s.replicas)).collect::<Vec<_>>().join(" · ");
            box_el = box_el.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::bg())
                    .border_1()
                    .border_color(if is_cur { c::accent().opacity(0.45) } else { c::border() })
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("v{}", r.rev)))
                                    .when(is_cur, |d| d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::accent_soft()).text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child("当前运行"))),
                            )
                            .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(summary)),
                    )
                    .when(!is_cur, |d| {
                        d.child(
                            row_btn(("app-rb", i), IconName::RotateCw, "回滚到此版本").on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.apps.draft = Some(target_spec.clone());
                                this.dock.apps.form_synced_for = None;
                                this.dock.apps.review_open = true;
                                cx.notify();
                            })),
                        )
                    }),
            );
        }
        box_el
    }

    /// 抽屉与模态弹窗（支持叠加渲染：抽屉在下，ACME/DNS/反代等弹窗叠在抽屉上方，不隐藏抽屉）
    pub(crate) fn apps_dialog(&self, _window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out: Vec<AnyElement> = Vec::new();
        if self.page != Page::Apps {
            return out;
        }
        use crate::ui::{FIELD_H, MenuItem, form_body, form_check, form_field, form_foot, form_head, form_pair, pri_btn, select_sized, text_field};

        if self.dock.apps.create_open {
            let a = &self.dock.apps;

            let sec_head = |ic: IconName, title: &'static str, badge: Option<usize>| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb(px(6.0))
                    .border_b_1()
                    .border_color(c::line())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(ic, 13.0, c::accent()))
                            .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title)),
                    )
                    .when_some(badge.filter(|&n| n > 0), |d, n| {
                        d.child(div().px(px(6.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::accent_soft()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child(format!("{n}")))
                    })
            };

            let mut scroll_body = div()
                .id("app-new-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(20.0))
                .py(px(16.0))
                .flex()
                .flex_col()
                .gap(px(20.0));

            // ---- 区块 1：基础信息与副本 ----
            let mut s1 = div().flex().flex_col().gap(px(12.0)).child(sec_head(IconName::Box, "基础信息与副本", None));
            if let (Some(id_i), Some(name_i)) = (&a.create_id_in, &a.create_name_in) {
                s1 = s1.child(form_pair(
                    form_field("应用标识").required().hint("/opt/otter/apps/<标识>").child(text_field(id_i).mono(true)),
                    form_field("应用名称").required().hint("界面展示名称").child(text_field(name_i)),
                ));
            }
            if let (Some(svc_i), Some(port_i)) = (&a.create_svc_in, &a.create_port_in) {
                s1 = s1.child(form_pair(
                    form_field("服务名称").required().hint("如 web / api").child(text_field(svc_i).mono(true)),
                    form_field("容器端口").required().hint("容器内监听端口").child(text_field(port_i).mono(true)),
                ));
            }
            if let Some(img_i) = &a.create_img_in {
                let reps = a.create_replicas;
                let stepper = div()
                    .h(px(34.0))
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_color(c::field_border())
                    .bg(c::field())
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .id("app-new-rep-dec")
                            .w(px(34.0))
                            .h_full()
                            .border_r_1()
                            .border_color(c::field_border())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()))
                            .text_size(px(14.0))
                            .text_color(c::secondary())
                            .child("−")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.create_replicas = this.dock.apps.create_replicas.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .w(px(52.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(MONO)
                            .text_size(px(t::TYPE_BODY))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c::text())
                            .child(format!("{reps}")),
                    )
                    .child(
                        div()
                            .id("app-new-rep-inc")
                            .w(px(34.0))
                            .h_full()
                            .border_l_1()
                            .border_color(c::field_border())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()))
                            .text_size(px(14.0))
                            .text_color(c::secondary())
                            .child("+")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.create_replicas = (this.dock.apps.create_replicas + 1).min(MAX_REPLICAS);
                                cx.notify();
                            })),
                    );
                s1 = s1.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(12.0))
                        .child(div().flex_1().min_w_0().child(form_field("容器镜像").required().child(text_field(img_i).mono(true))))
                        .child(div().flex_shrink_0().child(form_field("初始副本数").child(stepper))),
                );
            }
            scroll_body = scroll_body.child(s1);

            // ---- 区块 2：对外访问方式（三选一：域名访问 / IP + 端口 / 仅内网访问） ----
            let mode = a.create_access_mode;
            let mode_bar = div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .children(AccessMode::ALL.iter().enumerate().map(|(i, (m, lbl, ic))| {
                    let active = mode == *m;
                    div()
                        .id(("app-new-access-mode", i))
                        .flex_1()
                        .h(px(34.0))
                        .px(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .border_1()
                        .border_color(if active { c::accent() } else { c::border() })
                        .bg(if active { c::accent_soft() } else { c::field() })
                        .cursor_pointer()
                        .when(!active, |d| d.hover(|s| s.bg(c::hover().opacity(0.6))))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dock.apps.create_access_mode = *m;
                            this.dock.apps.create_err = None;
                            cx.notify();
                        }))
                        .child(icon(*ic, 13.0, if active { c::accent() } else { c::muted() }))
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if active { c::text() } else { c::secondary() }).child(*lbl))
                }));

            let badge = match mode {
                AccessMode::Domain => Some(a.create_domains.len()),
                _ => None,
            };
            let mut s2 = div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(sec_head(IconName::Globe, "对外访问方式", badge))
                .child(mode_bar);

            match mode {
                AccessMode::Domain => {
                    let mut cert_opts: Vec<String> = vec![
                        "不使用证书（仅 HTTP）".into(),
                        "自动申请 HTTPS 证书（ACME）".into(),
                    ];
                    cert_opts.extend(a.snap.certs.iter().map(|c| format!("复用证书：{c}")));
                    let cert_items: Vec<MenuItem> = cert_opts.iter().map(|s| MenuItem::new(s.clone())).collect();
                    let c_idx = a.dom_cert_idx.min(cert_opts.len().saturating_sub(1));
                    let is_auto_cert = c_idx == 1;
                    let has_https_opt = c_idx >= 1;
                    let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                    let cert_sel = select_sized(
                        FIELD_H,
                        "app-new-dom-cert",
                        IconName::Shield,
                        cert_items,
                        c_idx,
                        a.dom_cert_open,
                        move |_, cx| {
                            e1.update(cx, |this, cx| {
                                this.dock.apps.dom_cert_open = !this.dock.apps.dom_cert_open;
                                cx.notify();
                            });
                        },
                        move |i, _, cx| {
                            e2.update(cx, |this, cx| {
                                this.dock.apps.dom_cert_idx = i;
                                this.dock.apps.dom_cert_open = false;
                                cx.notify();
                            });
                        },
                        move |_, cx| {
                            e3.update(cx, |this, cx| {
                                this.dock.apps.dom_cert_open = false;
                                cx.notify();
                            });
                        },
                        None,
                    );
                    if let Some(hi) = &a.dom_host_in {
                        let cur_svc_name = a
                            .create_svc_in
                            .as_ref()
                            .map(|i| i.read(cx).value().trim().to_string())
                            .unwrap_or_default();
                        let cur_port = a
                            .create_port_in
                            .as_ref()
                            .map(|i| i.read(cx).value().trim().to_string())
                            .unwrap_or_default();

                        s2 = s2
                            .child(form_field("域名").child(text_field(hi).mono(true)))
                            .child(form_field("HTTPS 证书").child(cert_sel));
                        if is_auto_cert {
                            s2 = s2.child(self.apps_auto_cert_fields("app-new-acme-acct", "app-new-acme-ca", "app-new-acme-reg", "app-new-dom-dns", cx));
                        }

                        // 当前域名下挂载的反向代理规则区（一眼可见，可挂多条）
                        let mut rt_panel = div()
                            .p(px(10.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(c::border())
                            .bg(c::bg())
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child("反向代理规则"))
                                            .child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::field()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(format!("{} 条", a.create_routes.len()))),
                                    )
                                    .child(
                                        crate::ui::button("app-new-rt-add", IconName::Plus, "添加反代").on_click(cx.listener(|this, _, window, cx| {
                                            this.apps_open_route_modal(RouteModalTarget::CreateCurrent, window, cx);
                                        })),
                                    ),
                            );
                        let can_rm_rt = a.create_routes.len() > 1;
                        for (ri, r) in a.create_routes.iter().enumerate() {
                            let tgt_lbl = if !r.target_url.is_empty() {
                                r.target_url.clone()
                            } else {
                                let sn = if r.target_service.is_empty() { cur_svc_name.as_str() } else { r.target_service.as_str() };
                                match (sn.is_empty(), cur_port.is_empty()) {
                                    (false, false) => format!("当前服务 {sn}:{cur_port}"),
                                    (false, true) => format!("当前服务 {sn}"),
                                    (true, false) => format!("当前服务 :{cur_port}"),
                                    (true, true) => "当前服务".into(),
                                }
                            };
                            rt_panel = rt_panel.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(5.0))
                                    .rounded(px(t::RADIUS_XS))
                                    .bg(c::field())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_CAPTION))
                                            .child(div().text_color(c::accent()).child(r.path.clone()))
                                            .child(div().text_color(c::ghost()).child("→"))
                                            .child(div().text_color(c::secondary()).child(tgt_lbl))
                                            .when(r.strip_prefix, |el| {
                                                el.child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::bg()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child("去前缀"))
                                            }),
                                    )
                                    .when(can_rm_rt, |el| {
                                        el.child(row_btn(("app-new-rt-rm", ri), IconName::X, "删除").on_click(cx.listener(move |this, _, _, cx| {
                                            if ri < this.dock.apps.create_routes.len() && this.dock.apps.create_routes.len() > 1 {
                                                this.dock.apps.create_routes.remove(ri);
                                                cx.notify();
                                            }
                                        })))
                                    }),
                            );
                        }
                        s2 = s2.child(rt_panel);

                        s2 = s2.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(if has_https_opt {
                                    form_check("app-new-fhttps", a.dom_force_https, "HTTP 自动跳转 HTTPS", "证书统一存于「网站」目录并跟随自动续期")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.dom_force_https = !this.dock.apps.dom_force_https;
                                            cx.notify();
                                        }))
                                        .into_any_element()
                                } else {
                                    div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("仅通过 HTTP 访问，如需 HTTPS 请选择自动申请或复用已有证书").into_any_element()
                                })
                                .child(
                                    crate::ui::button("app-new-dom-add", IconName::Plus, "添加到域名列表").on_click(cx.listener(|this, _, window, cx| {
                                        let host = this.dock.apps.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        if host.is_empty() {
                                            return;
                                        }
                                        let svc_n = this.dock.apps.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                                        let c_idx = this.dock.apps.dom_cert_idx;
                                        let auto_cert = c_idx == 1;
                                        let cert = if c_idx >= 2 {
                                            this.dock.apps.snap.certs.get(c_idx - 2).cloned().unwrap_or_default()
                                        } else {
                                            String::new()
                                        };
                                        let (acme_ca, acme_email, acme_dns) = if auto_cert {
                                            match this.apps_resolve_auto_cert(cx) {
                                                Ok(v) => v,
                                                Err(e) => {
                                                    this.dock.apps.create_err = Some(e);
                                                    cx.notify();
                                                    return;
                                                }
                                            }
                                        } else {
                                            ("letsencrypt".into(), String::new(), String::new())
                                        };
                                        let routes: Vec<AppProxyRoute> = this
                                            .dock
                                            .apps
                                            .create_routes
                                            .iter()
                                            .cloned()
                                            .map(|mut r| {
                                                if r.target_url.is_empty() && r.target_service.is_empty() {
                                                    r.target_service = svc_n.clone();
                                                }
                                                r
                                            })
                                            .collect();
                                        let force_https = c_idx >= 1 && this.dock.apps.dom_force_https;
                                        this.dock.apps.create_domains.push(AppDomain {
                                            host,
                                            routes: if routes.is_empty() { vec![AppProxyRoute::for_service("/", svc_n)] } else { routes },
                                            cert,
                                            force_https,
                                            auto_cert,
                                            acme_ca,
                                            acme_email,
                                            acme_dns,
                                            redirect_to: String::new(),
                                            redirect_permanent: true,
                                            basic_auth: String::new(),
                                        });
                                        this.dock.apps.create_routes = vec![AppProxyRoute::for_service("/", "")];
                                        this.dock.apps.create_err = None;
                                        if let Some(inp) = this.dock.apps.dom_host_in.clone() {
                                            inp.update(cx, |s, cx| s.set_value("", window, cx));
                                        }
                                        cx.notify();
                                    })),
                                ),
                        );
                    }
                    if !a.create_domains.is_empty() {
                        s2 = s2.child(div().flex().flex_col().gap(px(6.0)).children(a.create_domains.iter().enumerate().map(|(di, d)| {
                            let tls_txt = if d.auto_cert {
                                "自动申请 HTTPS"
                            } else if d.cert.is_empty() {
                                "仅 HTTP"
                            } else {
                                &d.cert
                            };
                            let mut dcard = div()
                                .px(px(10.0))
                                .py(px(7.0))
                                .rounded(px(t::RADIUS_SM))
                                .bg(c::field())
                                .border_1()
                                .border_color(c::border())
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(format!("{} · {tls_txt}（{} 条反代）", d.host, d.routes.len().max(1))))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .gap(px(5.0))
                                                .child(row_btn(("app-new-dom-rt", di), IconName::Plus, "反代").on_click(cx.listener(move |this, _, window, cx| {
                                                    this.apps_open_route_modal(RouteModalTarget::CreateDomain(di), window, cx);
                                                })))
                                                .child(row_btn(("app-new-dom-rm", di), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                                    if di < this.dock.apps.create_domains.len() {
                                                        this.dock.apps.create_domains.remove(di);
                                                        cx.notify();
                                                    }
                                                }))),
                                        ),
                                );
                            for r in &d.routes {
                                let tgt = if !r.target_url.is_empty() { r.target_url.clone() } else { format!("服务 {}", r.target_service) };
                                dcard = dcard.child(
                                    div()
                                        .pl(px(8.0))
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::muted())
                                        .child(format!("{} → {}{}", r.path, tgt, if r.strip_prefix { " [去前缀]" } else { "" })),
                                );
                            }
                            dcard
                        })));
                    }
                }
                AccessMode::HostPort => {
                    let host_ip = self
                        .workspace
                        .active
                        .and_then(|i| self.workspace.tabs.get(i))
                        .and_then(|t| t.node())
                        .and_then(|id| self.node_by_id(id))
                        .map(|n| {
                            let h = n.user_host.rsplit_once('@').map(|(_, h)| h).unwrap_or(&n.user_host);
                            h.split(':').next().unwrap_or(h).to_string()
                        })
                        .unwrap_or_else(|| "<服务器IP>".into());
                    let hp_val = a
                        .create_host_port_in
                        .as_ref()
                        .map(|i| i.read(cx).value().trim().to_string())
                        .unwrap_or_default();
                    let preview = if hp_val.is_empty() {
                        format!("http://{host_ip}:<端口>")
                    } else {
                        format!("http://{host_ip}:{hp_val}")
                    };
                    if let Some(hpi) = &a.create_host_port_in {
                        s2 = s2.child(
                            form_field("宿主机端口")
                                .required()
                                .hint(format!("创建后可直接通过 {preview} 访问（单副本直通映射，不经过 OpenResty）"))
                                .child(text_field(hpi).mono(true)),
                        );
                    }
                    if a.create_replicas > 1 {
                        s2 = s2.child(
                            div()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(t::RADIUS_SM))
                                .border_1()
                                .border_color(c::danger().opacity(0.4))
                                .bg(c::danger().opacity(0.08))
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::danger())
                                .child("IP + 端口模式仅支持单副本（多个容器无法绑定同一宿主机端口）；请将上方副本数调为 1，或切换为「域名访问」"),
                        );
                    }
                }
            }
            scroll_body = scroll_body.child(s2);

            // ---- 折叠高级配置触发栏（参考 Zeabur ImageDrawer） ----
            let env_lines = a
                .create_env_raw_in
                .as_ref()
                .map(|t| t.read(cx).value().lines().filter(|l| {
                    let s = l.trim();
                    !s.is_empty() && !s.starts_with('#')
                }).count())
                .unwrap_or(0);
            let has_cmd = a.create_cmd_in.as_ref().is_some_and(|i| !i.read(cx).value().trim().is_empty());
            let adv_count = env_lines
                + a.create_mounts.len()
                + a.create_extra_nets.len()
                + usize::from(has_cmd)
                + usize::from(a.create_auto_update)
                + usize::from(a.create_hc_kind != HealthKind::None);
            let more_open = a.create_more_open;
            let more_toggle = div()
                .id("app-new-more-toggle")
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(if more_open { c::accent().opacity(0.45) } else { c::border() })
                .bg(c::field())
                .cursor_pointer()
                .hover(|s| s.bg(c::hover().opacity(0.6)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.apps.create_more_open = !this.dock.apps.create_more_open;
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon(if more_open { IconName::ChevronDown } else { IconName::ChevronRight }, 13.0, c::accent()))
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child("高级配置"))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("环境变量 / 挂载 / 启动命令 / 网络 / 仓库 / 自动更新 / 健康检查 / 资源")),
                )
                .when(adv_count > 0, |d| {
                    d.child(div().px(px(6.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::accent_soft()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child(format!("已配 {adv_count} 项")))
                });
            scroll_body = scroll_body.child(more_toggle);

            if more_open {
                // ---- 区块 3：环境变量（固定 .env 多行输入框，统一 0600 机密存储） ----
                let mut s3 = div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(sec_head(IconName::FileCog, "环境变量（.env）", Some(env_lines)));
                if let Some(ta) = &a.create_env_raw_in {
                    s3 = s3.child(
                        div()
                            .p(px(8.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(c::field_border())
                            .bg(c::field())
                            .font_family(MONO)
                            .child(Textarea::new(ta).appearance(false).with_size(px(12.0 / 0.875))),
                    );
                }
                scroll_body = scroll_body.child(s3);

                // ---- 区块 4：存储挂载 ----
                let mut s4 = div().flex().flex_col().gap(px(10.0)).child(sec_head(IconName::HardDrive, "存储挂载", Some(a.create_mounts.len())));
                if let (Some(si), Some(ti)) = (&a.mnt_src_in, &a.mnt_tgt_in) {
                    s4 = s4
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .child(div().flex_1().child(text_field(si).mono(true)))
                                .child(div().flex_1().child(text_field(ti).mono(true))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    form_check("app-new-mnt-ro", a.mnt_ro, "只读挂载 (:ro)", "容器内禁止写入").on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.mnt_ro = !this.dock.apps.mnt_ro;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    crate::ui::button("app-new-mnt-add", IconName::Plus, "添加挂载").on_click(cx.listener(|this, _, window, cx| {
                                        let src = this.dock.apps.mnt_src_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        let tgt = this.dock.apps.mnt_tgt_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        if src.is_empty() || tgt.is_empty() {
                                            return;
                                        }
                                        let ro = this.dock.apps.mnt_ro;
                                        this.dock.apps.create_mounts.push(crate::apps::AppMount { source: src, target: tgt, read_only: ro });
                                        if let Some(inp) = this.dock.apps.mnt_src_in.clone() {
                                            inp.update(cx, |s, cx| s.set_value("", window, cx));
                                        }
                                        if let Some(inp) = this.dock.apps.mnt_tgt_in.clone() {
                                            inp.update(cx, |s, cx| s.set_value("", window, cx));
                                        }
                                        cx.notify();
                                    })),
                                ),
                        );
                }
                if !a.create_mounts.is_empty() {
                    s4 = s4.child(div().flex().flex_col().gap(px(5.0)).children(a.create_mounts.iter().enumerate().map(|(mi, m)| {
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(format!("{} → {}{}", m.source, m.target, if m.read_only { " (ro)" } else { "" })))
                            .child(row_btn(("app-new-mnt-rm", mi), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                if mi < this.dock.apps.create_mounts.len() {
                                    this.dock.apps.create_mounts.remove(mi);
                                    cx.notify();
                                }
                            })))
                    })));
                }
                scroll_body = scroll_body.child(s4);

                // ---- 区块 5：运行配置、网络、仓库与运维策略 ----
                let mut s5 = div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(sec_head(IconName::Cpu, "启动命令、网络、策略与资源限制", None));

                if let Some(cmd_i) = &a.create_cmd_in {
                    s5 = s5.child(form_field("启动命令（可选）").child(text_field(cmd_i).mono(true)));
                }

                let rst_items = vec![
                    MenuItem::new("unless-stopped（默认）"),
                    MenuItem::new("always（始终重启）"),
                    MenuItem::new("on-failure（异常重启）"),
                    MenuItem::new("no（不自动重启）"),
                ];
                let (re1, re2, re3) = (cx.entity(), cx.entity(), cx.entity());
                let rst_sel = select_sized(
                    FIELD_H,
                    "app-new-rst",
                    IconName::RotateCw,
                    rst_items,
                    a.create_restart_idx.min(3),
                    a.create_restart_open,
                    move |_, cx| {
                        re1.update(cx, |this, cx| {
                            this.dock.apps.create_restart_open = !this.dock.apps.create_restart_open;
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        re2.update(cx, |this, cx| {
                            this.dock.apps.create_restart_idx = i;
                            this.dock.apps.create_restart_open = false;
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        re3.update(cx, |this, cx| {
                            this.dock.apps.create_restart_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                let pull_items = vec![
                    MenuItem::new("本地缺失时拉取 (missing)"),
                    MenuItem::new("部署前拉取最新 (always)"),
                ];
                let (pe1, pe2, pe3) = (cx.entity(), cx.entity(), cx.entity());
                let pull_sel = select_sized(
                    FIELD_H,
                    "app-new-pull",
                    IconName::Download,
                    pull_items,
                    a.create_pull_idx.min(1),
                    a.create_pull_open,
                    move |_, cx| {
                        pe1.update(cx, |this, cx| {
                            this.dock.apps.create_pull_open = !this.dock.apps.create_pull_open;
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        pe2.update(cx, |this, cx| {
                            this.dock.apps.create_pull_idx = i;
                            this.dock.apps.create_pull_open = false;
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        pe3.update(cx, |this, cx| {
                            this.dock.apps.create_pull_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                s5 = s5.child(form_pair(form_field("重启策略").child(rst_sel), form_field("镜像拉取策略").child(pull_sel)));

                // 私有镜像仓库状态 + 登录入口
                let reg_summary = if a.snap.registries.is_empty() {
                    "仅公共仓库（拉取私有镜像请先登录）".to_string()
                } else {
                    format!("已登录仓库：{}", a.snap.registries.join("、"))
                };
                s5 = s5.child(
                    div()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(t::RADIUS_SM))
                        .border_1()
                        .border_color(c::border())
                        .bg(c::bg())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(reg_summary))
                        .child(
                            crate::ui::button("app-new-reg-add", IconName::KeyRound, "登录私有仓库").on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_reg_modal(window, cx);
                            })),
                        ),
                );

                // 额外接入 Docker 网络（连接已有数据库/Redis 等）
                if !a.snap.networks.is_empty() {
                    let mut net_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
                    for (ni, net) in a.snap.networks.iter().enumerate() {
                        let selected = a.create_extra_nets.iter().any(|x| x == net);
                        let net_name = net.clone();
                        net_chips = net_chips.child(
                            div()
                                .id(("app-new-net", ni))
                                .px(px(9.0))
                                .py(px(4.0))
                                .rounded(px(t::RADIUS_SM))
                                .border_1()
                                .border_color(if selected { c::accent() } else { c::border() })
                                .bg(if selected { c::accent_soft() } else { c::bg() })
                                .cursor_pointer()
                                .font_family(MONO)
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(if selected { c::text() } else { c::secondary() })
                                .child(if selected { format!("✓ {net}") } else { net.clone() })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(pos) = this.dock.apps.create_extra_nets.iter().position(|x| x == &net_name) {
                                        this.dock.apps.create_extra_nets.remove(pos);
                                    } else {
                                        this.dock.apps.create_extra_nets.push(net_name.clone());
                                    }
                                    cx.notify();
                                })),
                        );
                    }
                    s5 = s5.child(form_field("额外接入的 Docker 网络（直连已有数据库/容器）").child(net_chips));
                }

                s5 = s5
                    .child(
                        form_check("app-new-tz", a.create_sync_tz, "同步宿主机时区", "自动挂载 /etc/localtime:ro，容器日志时间与宿主机一致").on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_sync_tz = !this.dock.apps.create_sync_tz;
                            cx.notify();
                        })),
                    )
                    .child(
                        form_check("app-new-au", a.create_auto_update, "启用镜像自动更新", "由服务器统一每分钟调度器按下方频率独立检查").on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_auto_update = !this.dock.apps.create_auto_update;
                            cx.notify();
                        })),
                    );
                if a.create_auto_update {
                    let modes = [MenuItem::new("每天定时"), MenuItem::new("每 N 小时"), MenuItem::new("每 N 分钟")];
                    let (ae1, ae2, ae3) = (cx.entity(), cx.entity(), cx.entity());
                    let au_sel = select_sized(
                        FIELD_H,
                        "app-new-au-mode",
                        IconName::Clock,
                        modes.to_vec(),
                        a.create_au_mode_idx.min(2),
                        a.create_au_mode_open,
                        move |_, cx| {
                            ae1.update(cx, |this, cx| {
                                this.dock.apps.create_au_mode_open = !this.dock.apps.create_au_mode_open;
                                cx.notify();
                            });
                        },
                        move |i, window, cx| {
                            ae2.update(cx, |this, cx| {
                                this.dock.apps.create_au_mode_idx = i;
                                this.dock.apps.create_au_mode_open = false;
                                let def = match i {
                                    1 => "6",
                                    2 => "30",
                                    _ => "03:00",
                                };
                                if let Some(inp) = this.dock.apps.create_au_val_in.clone() {
                                    inp.update(cx, |s, cx| s.set_value(def, window, cx));
                                }
                                cx.notify();
                            });
                        },
                        move |_, cx| {
                            ae3.update(cx, |this, cx| {
                                this.dock.apps.create_au_mode_open = false;
                                cx.notify();
                            });
                        },
                        None,
                    );
                    let val_hint = match a.create_au_mode_idx {
                        1 => "每隔多少小时，例如 6",
                        2 => "每隔多少分钟，例如 30",
                        _ => "每天检查时刻，例如 03:00",
                    };
                    if let Some(vi) = &a.create_au_val_in {
                        s5 = s5.child(form_pair(
                            form_field("更新频率").child(au_sel),
                            form_field("时间 / 间隔").hint(val_hint).child(text_field(vi).mono(true)),
                        ));
                    }
                    s5 = s5.child(
                        form_check("app-new-au-prune", a.create_au_prune, "更新后自动清理旧镜像", "释放不再被引用的旧版本镜像层").on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_au_prune = !this.dock.apps.create_au_prune;
                            cx.notify();
                        })),
                    );
                }
                // 健康检查（支持不启用 / HTTP GET 自定义路径 / TCP 端口 / 自定义命令）
                let hc_kinds = [HealthKind::None, HealthKind::Http, HealthKind::Tcp, HealthKind::Cmd];
                let hc_idx = hc_kinds.iter().position(|k| *k == a.create_hc_kind).unwrap_or(0);
                let hc_items: Vec<MenuItem> = hc_kinds.iter().map(|k| MenuItem::new(k.label())).collect();
                let (he1, he2, he3) = (cx.entity(), cx.entity(), cx.entity());
                let hc_sel = select_sized(
                    FIELD_H,
                    "app-new-hc-kind",
                    IconName::Activity,
                    hc_items,
                    hc_idx,
                    a.create_hc_kind_open,
                    move |_, cx| {
                        he1.update(cx, |this, cx| {
                            this.dock.apps.create_hc_kind_open = !this.dock.apps.create_hc_kind_open;
                            cx.notify();
                        });
                    },
                    move |i, window, cx| {
                        he2.update(cx, |this, cx| {
                            let next = hc_kinds[i.min(3)];
                            this.dock.apps.create_hc_kind = next;
                            this.dock.apps.create_hc_kind_open = false;
                            if let Some(inp) = this.dock.apps.create_hc_target_in.clone() {
                                let def = match next {
                                    HealthKind::Http => "/",
                                    HealthKind::Cmd => "",
                                    _ => "",
                                };
                                inp.update(cx, |s, cx| s.set_value(def, window, cx));
                            }
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        he3.update(cx, |this, cx| {
                            this.dock.apps.create_hc_kind_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                s5 = s5.child(form_field("健康检查方式").child(hc_sel));
                if a.create_hc_kind != HealthKind::None {
                    let mut hc_box = div()
                        .p(px(10.0))
                        .rounded(px(t::RADIUS_SM))
                        .border_1()
                        .border_color(c::border())
                        .bg(c::bg())
                        .flex()
                        .flex_col()
                        .gap(px(8.0));
                    if a.create_hc_kind == HealthKind::Http
                        && let (Some(ti), Some(pi)) = (&a.create_hc_target_in, &a.create_hc_port_in)
                    {
                        hc_box = hc_box.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .child(div().flex_1().child(form_field("HTTP 探测路径").child(text_field(ti).mono(true))))
                                .child(div().w(px(130.0)).child(form_field("端口（0=容器端口）").child(text_field(pi).mono(true)))),
                        );
                    } else if a.create_hc_kind == HealthKind::Tcp
                        && let Some(pi) = &a.create_hc_port_in
                    {
                        hc_box = hc_box.child(form_field("TCP 探测端口（0 表示沿用容器端口）").child(text_field(pi).mono(true)));
                    } else if a.create_hc_kind == HealthKind::Cmd
                        && let Some(ti) = &a.create_hc_target_in
                    {
                        hc_box = hc_box.child(form_field("自定义检测命令").child(text_field(ti).mono(true)));
                    }
                    if let (Some(ii), Some(toi), Some(ri)) = (&a.create_hc_interval_in, &a.create_hc_timeout_in, &a.create_hc_retries_in) {
                        hc_box = hc_box.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .child(div().flex_1().child(form_field("间隔（秒）").child(text_field(ii).mono(true))))
                                .child(div().flex_1().child(form_field("超时（秒）").child(text_field(toi).mono(true))))
                                .child(div().flex_1().child(form_field("重试次数").child(text_field(ri).mono(true)))),
                        );
                    }
                    s5 = s5.child(hc_box);
                }
                if let (Some(ci), Some(mi)) = (&a.create_cpu_in, &a.create_mem_in) {
                    s5 = s5.child(form_pair(
                        form_field("CPU 上限（核）").child(text_field(ci).mono(true)),
                        form_field("内存上限（MB）").child(text_field(mi).mono(true)),
                    ));
                }
                scroll_body = scroll_body.child(s5);
            }

            let head = form_head("新建单机应用", "", cx.listener(|this, _, _, cx| {
                this.dock.apps.create_open = false;
                cx.notify();
            }));
            let access_summary = match a.create_access_mode {
                AccessMode::Domain => format!("{} 域名", a.create_domains.len()),
                AccessMode::HostPort => {
                    let hp = a.create_host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                    if hp.is_empty() { "IP+端口（未填）".into() } else { format!("IP:{hp}") }
                }
            };
            let status = if let Some(e) = &a.create_err {
                Some((e.clone().into(), c::danger()))
            } else {
                Some((
                    format!("{} 副本 · {access_summary} · {} 变量 · {} 挂载", a.create_replicas, env_lines, a.create_mounts.len()).into(),
                    c::muted(),
                ))
            };
            let cancel = crate::node_form::ctl_btn("app-new-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.create_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-new-ok", "创建并部署", self.dock.apps.busy.is_none(), None).on_click(cx.listener(|this, _, _, cx| {
                let id = this.dock.apps.create_id_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let name = this.dock.apps.create_name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let svc_name = this.dock.apps.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                if svc_name.is_empty() {
                    this.dock.apps.create_err = Some("请填写服务名称".into());
                    cx.notify();
                    return;
                }
                let img = this.dock.apps.create_img_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let port: u16 = match this.dock.apps.create_port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u16>().ok()) {
                    Some(v) if v > 0 => v,
                    _ => {
                        this.dock.apps.create_err = Some("请填写有效的容器端口（1–65535）".into());
                        cx.notify();
                        return;
                    }
                };
                let cmd_str = this.dock.apps.create_cmd_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let rst_vals = ["unless-stopped", "always", "on-failure", "no"];
                let restart_policy = rst_vals[this.dock.apps.create_restart_idx.min(3)].to_string();
                let pull_policy = if this.dock.apps.create_pull_idx == 1 { "always" } else { "missing" }.to_string();
                let cpu_raw = this.dock.apps.create_cpu_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let mem_raw = this.dock.apps.create_mem_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();

                let cpu_limit = if cpu_raw.is_empty() {
                    None
                } else {
                    match cpu_raw.parse::<f64>() {
                        Ok(v) if v > 0.0 => Some(v),
                        _ => {
                            this.dock.apps.create_err = Some("CPU 上限需为大于 0 的数字".into());
                            cx.notify();
                            return;
                        }
                    }
                };
                let memory_mb = if mem_raw.is_empty() {
                    None
                } else {
                    match mem_raw.parse::<u64>() {
                        Ok(v) if v >= 16 => Some(v),
                        _ => {
                            this.dock.apps.create_err = Some("内存上限需为 ≥ 16 的整数（MB）".into());
                            cx.notify();
                            return;
                        }
                    }
                };

                let env_txt = this.dock.apps.create_env_raw_in.as_ref().map(|t| t.read(cx).value().to_string()).unwrap_or_default();
                let (env_final, errs) = apps::parse_dotenv(&env_txt, &[]);
                if !errs.is_empty() {
                    this.dock.apps.create_err = Some(errs.join("；"));
                    cx.notify();
                    return;
                }

                let au_val = this.dock.apps.create_au_val_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let au_schedule = if this.dock.apps.create_auto_update {
                    match this.dock.apps.create_au_mode_idx {
                        1 => match au_val.parse::<u32>() {
                            Ok(n) if n >= 1 => UpdateSchedule::EveryHours(n),
                            _ => {
                                this.dock.apps.create_err = Some("自动更新间隔小时数需为正整数".into());
                                cx.notify();
                                return;
                            }
                        },
                        2 => match au_val.parse::<u32>() {
                            Ok(n) if n >= 1 => UpdateSchedule::EveryMinutes(n),
                            _ => {
                                this.dock.apps.create_err = Some("自动更新间隔分钟数需为正整数".into());
                                cx.notify();
                                return;
                            }
                        },
                        _ => match crate::crontasks::parse_daily_time(&au_val) {
                            Ok((hour, minute)) => UpdateSchedule::Daily { hour, minute },
                            Err(e) => {
                                this.dock.apps.create_err = Some(e);
                                cx.notify();
                                return;
                            }
                        },
                    }
                } else {
                    UpdateSchedule::default()
                };

                let (domains_final, host_port_final) = match this.dock.apps.create_access_mode {
                    AccessMode::Domain => {
                        let mut ds = this.dock.apps.create_domains.clone();
                        // 若用户在域名框填了域名但忘了点「添加域名」，提交时自动一并带上
                        let typed_host = this.dock.apps.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                        if ds.is_empty() && !typed_host.is_empty() {
                            let c_idx = this.dock.apps.dom_cert_idx;
                            let auto_cert = c_idx == 1;
                            let cert = if c_idx >= 2 { this.dock.apps.snap.certs.get(c_idx - 2).cloned().unwrap_or_default() } else { String::new() };
                            let (acme_ca, acme_email, acme_dns) = if auto_cert {
                                match this.apps_resolve_auto_cert(cx) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        this.dock.apps.create_err = Some(e);
                                        cx.notify();
                                        return;
                                    }
                                }
                            } else {
                                ("letsencrypt".into(), String::new(), String::new())
                            };
                            let target_svc = if svc_name.is_empty() { "web".to_string() } else { svc_name.clone() };
                            let routes: Vec<AppProxyRoute> = this
                                .dock
                                .apps
                                .create_routes
                                .iter()
                                .cloned()
                                .map(|mut r| {
                                    if r.target_url.is_empty() && r.target_service.is_empty() {
                                        r.target_service = target_svc.clone();
                                    }
                                    r
                                })
                                .collect();
                            ds.push(AppDomain {
                                host: typed_host,
                                routes: if routes.is_empty() { vec![AppProxyRoute::for_service("/", target_svc)] } else { routes },
                                cert,
                                force_https: c_idx >= 1 && this.dock.apps.dom_force_https,
                                auto_cert,
                                acme_ca,
                                acme_email,
                                acme_dns,
                                redirect_to: String::new(),
                                redirect_permanent: true,
                                basic_auth: String::new(),
                            });
                        }
                        if ds.is_empty() {
                            this.dock.apps.create_err = Some("域名访问模式下请至少填写一个域名，或切换为「IP + 端口」".into());
                            cx.notify();
                            return;
                        }
                        (ds, 0u16)
                    }
                    AccessMode::HostPort => {
                        let hp_raw = this.dock.apps.create_host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                        let hp = match hp_raw.parse::<u16>() {
                            Ok(v) if v > 0 => v,
                            _ => {
                                this.dock.apps.create_err = Some("请填写有效的宿主机端口（1–65535）".into());
                                cx.notify();
                                return;
                            }
                        };
                        (Vec::new(), hp)
                    }
                };

                let mut spec = AppSpec::new_default(&id, if name.is_empty() { &id } else { &name });
                spec.revision = 0;
                spec.services[0] = AppService {
                    name: if svc_name.is_empty() { "web".into() } else { svc_name },
                    image: img,
                    replicas: this.dock.apps.create_replicas,
                    container_port: port,
                    host_port: host_port_final,
                    domains: domains_final,
                    env: env_final,
                    mounts: this.dock.apps.create_mounts.clone(),
                    cpu_limit,
                    memory_mb,
                    health: AppHealth {
                        kind: this.dock.apps.create_hc_kind,
                        target: this.dock.apps.create_hc_target_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_else(|| "/".into()),
                        port: this.dock.apps.create_hc_port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse().ok()).unwrap_or(0),
                        interval_secs: this.dock.apps.create_hc_interval_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(15).max(5),
                        timeout_secs: this.dock.apps.create_hc_timeout_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(5).max(1),
                        retries: this.dock.apps.create_hc_retries_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(3).max(1),
                    },
                    auto_update: AppAutoUpdate {
                        enabled: this.dock.apps.create_auto_update,
                        schedule: au_schedule,
                        prune_old: this.dock.apps.create_au_prune,
                    },
                    command: cmd_str,
                    restart_policy,
                    pull_policy,
                    extra_networks: this.dock.apps.create_extra_nets.clone(),
                    sync_timezone: this.dock.apps.create_sync_tz,
                };
                if let Err(e) = spec.validate() {
                    this.dock.apps.create_err = Some(e);
                    cx.notify();
                    return;
                }
                this.dock.apps.create_open = false;
                this.apps_submit_apply(spec, cx);
            }));
            let foot = form_foot(status, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::drawer(
                    "app-create-drawer",
                    660.0,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.dock.apps.create_open = false;
                        cx.notify();
                    }),
                    [head.into_any_element(), scroll_body.into_any_element(), foot.into_any_element()],
                )
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape"
                        && !this.dock.apps.acme_modal_open
                        && !this.dock.apps.dns_modal_open
                        && !this.dock.apps.reg_modal_open
                        && this.dock.apps.route_modal_for.is_none()
                    {
                        this.dock.apps.create_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .into_any_element(),
            );
        }

        // 模态弹窗叠加在抽屉/页面之上（关闭弹窗时抽屉保持打开不动）
        if self.dock.apps.acme_modal_open {
            let a = &self.dock.apps;
            let ca_lbl = if a.dom_acme_ca_idx == 1 { "ZeroSSL" } else { "Let's Encrypt" };
            let mut body = form_body().child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::secondary())
                    .child(format!("证书提供商：{ca_lbl}（注册后自动保存并与「网站」共用）")),
            );
            if let Some(ei) = &a.acme_modal_email_in {
                body = body.child(form_field("邮箱地址").required().hint("用于接收证书到期提醒，每个提供商同一邮箱只需注册一次").child(text_field(ei).mono(true)));
            }
            let head = form_head("新增 ACME 账号", "注册后自动选中该账号，无需重复配置", cx.listener(|this, _, _, cx| {
                this.dock.apps.acme_modal_open = false;
                cx.notify();
            }));
            let err = a.acme_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-acme-dlg-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.acme_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-acme-dlg-ok", if a.acme_adding { "注册中…" } else { "注册账号" }, !a.acme_adding, None).on_click(cx.listener(|this, _, _, cx| {
                this.apps_register_acme_acct(cx);
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-acme-add-dlg",
                    460.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.acme_modal_open = false;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if self.dock.apps.dns_modal_open {
            let a = &self.dock.apps;
            let provs = crate::web::dns_providers();
            let p_idx = a.dns_modal_prov_idx.min(provs.len() - 1);
            let (_, _, keys, phs) = provs[p_idx];
            let p_items: Vec<MenuItem> = provs.iter().map(|(_, n, _, _)| MenuItem::new(*n)).collect();
            let (pe1, pe2, pe3) = (cx.entity(), cx.entity(), cx.entity());
            let prov_sel = select_sized(
                FIELD_H,
                "app-dns-dlg-prov",
                IconName::Globe,
                p_items,
                p_idx,
                a.dns_modal_prov_open,
                move |_, cx| {
                    pe1.update(cx, |this, cx| {
                        this.dock.apps.dns_modal_prov_open = !this.dock.apps.dns_modal_prov_open;
                        cx.notify();
                    });
                },
                move |i, window, cx| {
                    pe2.update(cx, |this, cx| {
                        let provs = crate::web::dns_providers();
                        let idx = i.min(provs.len() - 1);
                        let (_, _, _, new_phs) = provs[idx];
                        this.dock.apps.dns_modal_prov_idx = idx;
                        this.dock.apps.dns_modal_prov_open = false;
                        this.dock.apps.dns_modal_v1_in = Some(cx.new(|cx| InputState::new(window, cx).placeholder(new_phs[0])));
                        this.dock.apps.dns_modal_v2_in = Some(cx.new(|cx| InputState::new(window, cx).placeholder(new_phs[1])));
                        cx.notify();
                    });
                },
                move |_, cx| {
                    pe3.update(cx, |this, cx| {
                        this.dock.apps.dns_modal_prov_open = false;
                        cx.notify();
                    });
                },
                None,
            );
            let mut body = form_body().child(form_field("DNS 服务商").required().child(prov_sel));
            if let Some(ni) = &a.dns_modal_name_in {
                body = body.child(form_field("账号名称").required().hint("用于区分不同 DNS 凭据，如「主域 Cloudflare」").child(text_field(ni)));
            }
            if let Some(v1) = &a.dns_modal_v1_in {
                body = body.child(form_field(keys[0]).required().hint(phs[0]).child(text_field(v1).mono(true)));
            }
            if !keys[1].is_empty()
                && let Some(v2) = &a.dns_modal_v2_in
            {
                body = body.child(form_field(keys[1]).required().hint(phs[1]).child(text_field(v2).mono(true)));
            }
            let head = form_head("新增 DNS 账号", "密钥以 0600 存放在服务器并与「网站」共用，支持自动续期", cx.listener(|this, _, _, cx| {
                this.dock.apps.dns_modal_open = false;
                cx.notify();
            }));
            let err = a.dns_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-dns-dlg-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.dns_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-dns-dlg-ok", if a.dns_adding { "保存中…" } else { "保存账号" }, !a.dns_adding, None).on_click(cx.listener(|this, _, _, cx| {
                this.apps_submit_dns_acct(cx);
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-dns-add-dlg",
                    480.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.dns_modal_open = false;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if self.dock.apps.reg_modal_open {
            let a = &self.dock.apps;
            let mut body = form_body();
            if let Some(hi) = &a.reg_host_in {
                body = body.child(form_field("仓库地址").hint("例如 ghcr.io、registry.cn-hangzhou.aliyuncs.com，留空为 Docker Hub").child(text_field(hi).mono(true)));
            }
            if let Some(ui) = &a.reg_user_in {
                body = body.child(form_field("用户名").required().child(text_field(ui).mono(true)));
            }
            if let Some(pi) = &a.reg_pass_in {
                body = body.child(form_field("密码 / 访问令牌").required().hint("仅通过 stdin 传给 docker login，不进入命令行或日志").child(text_field(pi).mono(true)));
            }
            let head = form_head("登录私有镜像仓库", "登录状态写入服务器 Docker 配置，与「镜像仓库」页共用", cx.listener(|this, _, _, cx| {
                this.dock.apps.reg_modal_open = false;
                cx.notify();
            }));
            let err = a.reg_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-reg-dlg-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.reg_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-reg-dlg-ok", if a.reg_logging_in { "登录中…" } else { "登录" }, !a.reg_logging_in, None).on_click(cx.listener(|this, _, _, cx| {
                this.apps_submit_reg_login(cx);
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-reg-login-dlg",
                    480.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.reg_modal_open = false;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if let Some(target) = self.dock.apps.route_modal_for {
            let a = &self.dock.apps;
            let (host_label, svc_opts): (String, Vec<(String, String)>) = match target {
                RouteModalTarget::Detail { svc_idx, dom_idx } => {
                    let Some(draft) = &a.draft else { return out };
                    let Some(dom) = draft.services.get(svc_idx).and_then(|s| s.domains.get(dom_idx)) else { return out };
                    let opts = draft
                        .services
                        .iter()
                        .map(|s| (s.name.clone(), format!("应用内服务：{}（端口 {}）", s.name, s.container_port)))
                        .collect();
                    (dom.host.clone(), opts)
                }
                RouteModalTarget::CreateCurrent => {
                    let host = a.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "当前域名".into());
                    let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                    let sport = a.create_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "80".into());
                    (host, vec![(sname.clone(), format!("当前服务：{sname}（端口 {sport}）"))])
                }
                RouteModalTarget::CreateDomain(di) => {
                    let Some(dom) = a.create_domains.get(di) else { return out };
                    let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                    let sport = a.create_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "80".into());
                    (dom.host.clone(), vec![(sname.clone(), format!("当前服务：{sname}（端口 {sport}）"))])
                }
            };
            let mut tgt_labels: Vec<String> = svc_opts.iter().map(|(_, lbl)| lbl.clone()).collect();
            tgt_labels.push("自定义上游地址（http://...）".into());
            let t_idx = a.route_target_idx.min(tgt_labels.len().saturating_sub(1));
            let is_custom = t_idx >= svc_opts.len();
            let t_items: Vec<MenuItem> = tgt_labels.iter().map(|s| MenuItem::new(s.clone())).collect();
            let (te1, te2, te3) = (cx.entity(), cx.entity(), cx.entity());
            let tgt_sel = select_sized(
                FIELD_H,
                "app-rt-tgt",
                IconName::Box,
                t_items,
                t_idx,
                a.route_target_open,
                move |_, cx| {
                    te1.update(cx, |this, cx| {
                        this.dock.apps.route_target_open = !this.dock.apps.route_target_open;
                        cx.notify();
                    });
                },
                move |i, _, cx| {
                    te2.update(cx, |this, cx| {
                        this.dock.apps.route_target_idx = i;
                        this.dock.apps.route_target_open = false;
                        cx.notify();
                    });
                },
                move |_, cx| {
                    te3.update(cx, |this, cx| {
                        this.dock.apps.route_target_open = false;
                        cx.notify();
                    });
                },
                None,
            );
            let mut body = form_body();
            if let Some(pi) = &a.route_path_in {
                body = body.child(form_field("路径前缀").required().hint("必须以 / 开头，例如 /api/ 或 /ws").child(text_field(pi).mono(true)));
            }
            body = body.child(form_field("转发目标").required().child(tgt_sel));
            if is_custom
                && let Some(ui) = &a.route_url_in
            {
                body = body.child(form_field("上游地址").required().hint("例如 http://host.docker.internal:9000").child(text_field(ui).mono(true)));
            }
            body = body.child(
                form_check("app-rt-strip", a.route_strip_prefix, "转发时去掉路径前缀", "例如 /api/users 转发到上游 /users").on_click(cx.listener(|this, _, _, cx| {
                    this.dock.apps.route_strip_prefix = !this.dock.apps.route_strip_prefix;
                    cx.notify();
                })),
            );
            let head = form_head(format!("为 {host_label} 添加反向代理规则"), "同一域名下可挂载多条路径规则，共用该域名的 HTTPS 证书", cx.listener(|this, _, _, cx| {
                this.dock.apps.route_modal_for = None;
                cx.notify();
            }));
            let err = a.route_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-rt-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.route_modal_for = None;
                cx.notify();
            }));
            let svc_names_only: Vec<String> = svc_opts.into_iter().map(|(n, _)| n).collect();
            let ok = pri_btn("app-rt-ok", "添加规则", true, None).on_click(cx.listener(move |this, _, _, cx| {
                let path = this.dock.apps.route_path_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                if !path.starts_with('/') {
                    this.dock.apps.route_modal_err = Some("路径前缀必须以 / 开头".into());
                    cx.notify();
                    return;
                }
                let strip_prefix = this.dock.apps.route_strip_prefix;
                let t_idx = this.dock.apps.route_target_idx;
                let (target_service, target_url) = if let Some(sname) = svc_names_only.get(t_idx).cloned() {
                    (sname, String::new())
                } else {
                    let u = this.dock.apps.route_url_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                    if !(u.starts_with("http://") || u.starts_with("https://")) {
                        this.dock.apps.route_modal_err = Some("上游地址需以 http:// 或 https:// 开头".into());
                        cx.notify();
                        return;
                    }
                    (String::new(), u)
                };
                let new_rt = AppProxyRoute { path: path.clone(), target_service, target_url, strip_prefix };
                match target {
                    RouteModalTarget::Detail { svc_idx, dom_idx } => {
                        if let Some(dom) = this
                            .dock
                            .apps
                            .draft
                            .as_mut()
                            .and_then(|d| d.services.get_mut(svc_idx))
                            .and_then(|s| s.domains.get_mut(dom_idx))
                        {
                            if dom.routes.iter().any(|r| r.path == path) {
                                this.dock.apps.route_modal_err = Some(format!("路径「{path}」已存在"));
                                cx.notify();
                                return;
                            }
                            dom.routes.push(new_rt);
                        }
                    }
                    RouteModalTarget::CreateCurrent => {
                        if this.dock.apps.create_routes.iter().any(|r| r.path == path) {
                            this.dock.apps.route_modal_err = Some(format!("路径「{path}」已存在"));
                            cx.notify();
                            return;
                        }
                        this.dock.apps.create_routes.push(new_rt);
                    }
                    RouteModalTarget::CreateDomain(di) => {
                        if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                            if dom.routes.iter().any(|r| r.path == path) {
                                this.dock.apps.route_modal_err = Some(format!("路径「{path}」已存在"));
                                cx.notify();
                                return;
                            }
                            dom.routes.push(new_rt);
                        }
                    }
                }
                this.dock.apps.route_modal_for = None;
                cx.notify();
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-route-add-dlg",
                    480.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.route_modal_for = None;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if self.dock.apps.add_svc_open {
            let mut body = form_body();
            if let Some(inp) = &self.dock.apps.add_svc_name_in {
                body = body.child(form_field("服务名称").required().hint("仅允许小写字母、数字和短横线，如 api、worker").child(text_field(inp).mono(true)));
            }
            if let Some(inp) = &self.dock.apps.add_svc_img_in {
                body = body.child(form_field("容器镜像").required().child(text_field(inp).mono(true)));
            }
            if let Some(inp) = &self.dock.apps.add_svc_port_in {
                body = body.child(form_field("容器端口").hint("无 HTTP 端口填 0").child(text_field(inp).mono(true)));
            }
            let head = form_head("添加服务到应用", "新服务将先加入草稿，点击底部「审阅并应用」后统一部署", cx.listener(|this, _, _, cx| {
                this.dock.apps.add_svc_open = false;
                cx.notify();
            }));
            let err = self.dock.apps.add_svc_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-svc-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.add_svc_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-svc-ok", "加入草稿", true, None).on_click(cx.listener(|this, _, _, cx| {
                let sname = this.dock.apps.add_svc_name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let img = this.dock.apps.add_svc_img_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let port: u16 = this.dock.apps.add_svc_port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse().ok()).unwrap_or(0);
                if !crate::srvdata::valid_name(&sname) {
                    this.dock.apps.add_svc_err = Some("服务名不合法".into());
                    cx.notify();
                    return;
                }
                if img.is_empty() {
                    this.dock.apps.add_svc_err = Some("镜像不能为空".into());
                    cx.notify();
                    return;
                }
                if let Some(d) = this.dock.apps.draft.as_mut() {
                    if d.services.iter().any(|s| s.name == sname) {
                        this.dock.apps.add_svc_err = Some("服务名已存在".into());
                        cx.notify();
                        return;
                    }
                    d.services.push(AppService { name: sname, image: img, replicas: 1, container_port: port, ..Default::default() });
                    this.dock.apps.active_svc = d.services.len() - 1;
                    this.dock.apps.form_synced_for = None;
                }
                this.dock.apps.add_svc_open = false;
                cx.notify();
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-add-svc-dlg",
                    480.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.add_svc_open = false;
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if self.dock.apps.review_open
            && let Some(draft) = self.dock.apps.draft.clone()
        {
            let orig = self.dock.apps.snap.apps.iter().find_map(|r| r.spec.as_ref().filter(|s| s.id == draft.id));
            let plan = AppPlan::diff(orig, &draft);
            let mut body = form_body().child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(plan.changes.iter().map(|ch| {
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .text_size(px(t::TYPE_CONTROL))
                            .text_color(c::text())
                            .child(format!("• {ch}"))
                    })),
            );
            if plan.reload_nginx {
                body = body.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).child("本次部署将同步写入 OpenResty 站点配置并执行 nginx -t 校验（失败自动回滚）"));
            }
            let head = form_head("审阅变更计划", "确认以下更改后将原子写入服务器并执行部署", cx.listener(|this, _, _, cx| {
                this.dock.apps.review_open = false;
                cx.notify();
            }));
            let cancel = crate::node_form::ctl_btn("app-rev-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.review_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-rev-ok", "确认并部署", self.dock.apps.busy.is_none(), None).on_click(cx.listener(move |this, _, _, cx| {
                this.apps_submit_apply(draft.clone(), cx);
            }));
            let foot = form_foot(None, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-review-dlg",
                    520.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.review_open = false;
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        out
    }
}

fn row_btn(id: (&'static str, usize), ic: IconName, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(26.0))
        .px(px(8.0))
        .rounded(px(t::RADIUS_SM))
        .border_1()
        .border_color(c::border())
        .bg(c::field())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .cursor_pointer()
        .hover(|s| s.bg(c::hover()))
        .text_size(px(t::TYPE_CAPTION))
        .text_color(c::secondary())
        .child(icon(ic, 11.5, c::muted()))
        .child(label)
}

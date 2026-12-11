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
    AppService, AppSpec, AppsSnapshot, EdgeStatus, HealthKind, ImportCandidate, ImportPlan,
    MAX_REPLICAS,
};
use crate::crontasks::UpdateSchedule;
use crate::ui::{Glass as _, GlassHover as _, GlassStyle};

const TAG_LOAD: &str = "apps:load";
const TAG_APPLY: &str = "apps:apply";
const TAG_DEL: &str = "apps:del";
const TAG_MIGRATE: &str = "apps:migrate";
const TAG_LOGS: &str = "apps:logs";
const TAG_ACME_ADD: &str = "apps:acme_add";
const TAG_DNS_ADD: &str = "apps:dns_add";
const TAG_IMPORT_SCAN: &str = "apps:import_scan";
const TAG_IMPORT_RUN: &str = "apps:import_run";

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
    const ALL: [(Self, &'static str, IconName); 3] = [
        (Self::Overview, "概览", IconName::Activity),
        (Self::Logs, "日志与终端", IconName::ScrollText),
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

#[derive(Clone, Debug)]
struct CreateImportCtx {
    source_container: String,
    legacy_conf_files: Vec<String>,
    warnings: Vec<String>,
    env_keys: Vec<String>,
    builtin_health: Option<String>,
    stop_old_first: bool,
    /// 非空时表示「加入已有应用」模式（目标应用 id）；None 表示「新建应用」模式
    target_existing_app_id: Option<String>,
    target_app_picker_open: bool,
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
    create_import: Option<CreateImportCtx>,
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
    create_dom_add_open: bool,
    create_dom_cert_open: Option<usize>,
    create_dom_acme_open: Option<(usize, u8)>,
    /// 新建抽屉当前域名下挂载的反向代理规则（默认含 `/` → 当前服务）
    create_routes: Vec<AppProxyRoute>,
    create_mounts: Vec<crate::apps::AppMount>,
    create_auto_update: bool,
    create_au_mode_idx: usize,
    create_au_mode_open: bool,
    create_au_val_in: Option<Entity<InputState>>,
    create_au_prune: bool,
    create_au_zero_downtime: bool,
    create_hc_kind: HealthKind,
    create_hc_kind_open: bool,
    create_hc_target_in: Option<Entity<InputState>>,
    create_hc_port_in: Option<Entity<InputState>>,
    create_hc_interval_in: Option<Entity<InputState>>,
    create_hc_timeout_in: Option<Entity<InputState>>,
    create_hc_retries_in: Option<Entity<InputState>>,
    /// 非空时表示抽屉正处于「编辑已有应用服务」模式：(app_id, svc_idx)
    create_edit_target: Option<(String, usize)>,
    /// 编辑模式下的原环境变量列表（用于保留未修改的 `***` 机密值）
    create_edit_orig_env: Vec<AppEnv>,

    // 添加服务弹窗
    add_svc_open: bool,
    add_svc_err: Option<String>,
    add_svc_name_in: Option<Entity<InputState>>,
    add_svc_img_in: Option<Entity<InputState>>,
    add_svc_port_in: Option<Entity<InputState>>,

    // 从现有容器/堆栈一键迁入向导（两步式，单次仅迁入 1 个服务）
    import_open: bool,
    import_step: u8,
    import_scanning: bool,
    import_running: bool,
    import_candidates: Vec<ImportCandidate>,
    import_preselect: Option<String>,
    import_selected: Option<ImportCandidate>,
    import_plan: Option<ImportPlan>,
    import_err: Option<String>,
    import_scan_err: Option<String>,
    import_inputs_dirty: bool,
    import_id_in: Option<Entity<InputState>>,
    import_name_in: Option<Entity<InputState>>,
    import_svc_in: Option<Entity<InputState>>,
    import_port_in: Option<Entity<InputState>>,
    import_hc_path_in: Option<Entity<InputState>>,
    import_au_mode_idx: usize,
    import_au_mode_open: bool,
    import_au_val_in: Option<Entity<InputState>>,
    import_target_app_id: Option<String>,
    /// 从某应用详情页点击「迁入服务」时预设的目标应用 id
    import_into_app_id: Option<String>,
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
            self.apps_apply_demo_env();
            return;
        }
        if self.page == Page::Apps
            && !self.dock.apps.loaded
            && !self.dock.apps.loading
            && self.apps_docker().is_some_and(|d| d.status() == crate::sftp::Status::Ready)
        {
            self.apps_load();
        }
        let (r_load, r_apply, r_del, r_mig, r_logs, r_acme, r_dns, r_imp_scan, r_imp_run) = {
            let Some(d) = self.apps_docker() else { return };
            (
                d.db_take(TAG_LOAD),
                d.db_take(TAG_APPLY),
                d.db_take(TAG_DEL),
                d.db_take(TAG_MIGRATE),
                d.db_take(TAG_LOGS),
                d.db_take(TAG_ACME_ADD),
                d.db_take(TAG_DNS_ADD),
                d.db_take(TAG_IMPORT_SCAN),
                d.db_take(TAG_IMPORT_RUN),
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
        if let Some(res) = r_imp_scan {
            self.dock.apps.import_scanning = false;
            match res {
                Ok(out) => {
                    let cands = apps::parse_import_candidates(&out);
                    self.dock.apps.import_candidates = cands;
                    self.dock.apps.import_scan_err = None;
                    if let Some(target) = self.dock.apps.import_preselect.take() {
                        let norm = target.trim().trim_start_matches('/');
                        let found = self
                            .dock
                            .apps
                            .import_candidates
                            .iter()
                            .find(|c| c.container_name == norm)
                            .cloned()
                            .or_else(|| {
                                let matches: Vec<_> = self
                                    .dock
                                    .apps
                                    .import_candidates
                                    .iter()
                                    .filter(|c| !c.compose_project.is_empty() && c.compose_project == norm)
                                    .collect();
                                if matches.len() == 1 {
                                    Some(matches[0].clone())
                                } else {
                                    None
                                }
                            });
                        if let Some(cand) = found {
                            self.apps_open_create_from_import(cand, window, cx);
                        } else {
                            self.dock.apps.import_scan_err = Some(format!(
                                "未在可迁入服务中找到「{norm}」（可能为受管应用或基础设施容器），请从下方列表选择"
                            ));
                        }
                    }
                }
                Err(e) => {
                    self.dock.apps.import_scan_err = Some(format!("扫描失败：{e}"));
                }
            }
            cx.notify();
        }
        if let Some(res) = r_imp_run {
            self.dock.apps.import_running = false;
            match res {
                Ok(_) => {
                    self.dock.apps.import_open = false;
                    self.dock.apps.create_open = false;
                    self.dock.apps.create_import = None;
                    self.dock.apps.create_err = None;
                    self.dock.apps.import_err = None;
                    self.dock.apps.import_plan = None;
                    self.dock.apps.import_selected = None;
                    if let Some(aid) = self.dock.apps.import_target_app_id.take() {
                        self.dock.apps.open_app = Some(aid);
                        self.dock.apps.draft = None;
                        self.dock.apps.active_svc = 0;
                        self.dock.apps.tab = AppTab::Overview;
                        self.dock.apps.form_synced_for = None;
                    }
                    self.apps_load();
                    if let Some(d) = self.apps_docker() {
                        d.refresh();
                    }
                    self.dock.sys.asked.remove(&crate::sysops::Kind::Web);
                    self.dock.notice = Some((
                        "服务已迁入应用并生效；如服务器运行了 Watchtower，请将该旧服务移出监控".into(),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    let clean = e
                        .lines()
                        .map(|l| l.trim())
                        .filter(|l| {
                            !l.is_empty()
                                && !(l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
                        })
                        .last()
                        .unwrap_or(e.trim());
                    let clean = clean.strip_prefix("ERR ").unwrap_or(clean);
                    let msg = format!("迁入失败（已触发自动回滚）：{clean}");
                    self.dock.apps.import_err = Some(msg.clone());
                    self.dock.apps.create_err = Some(msg);
                }
            }
            cx.notify();
        }

        if self.dock.apps.import_open && self.dock.apps.import_inputs_dirty {
            self.apps_sync_import_inputs(window, cx);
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
        a.create_dom_add_open = false;
        a.create_dom_cert_open = None;
        a.create_dom_acme_open = None;
        a.create_routes = vec![AppProxyRoute::for_service("/", "")];
        a.create_mounts.clear();
        a.create_more_open = false;
        a.create_env_raw_in = Some(eraw);
        a.create_auto_update = false;
        a.create_au_mode_idx = 0;
        a.create_au_mode_open = false;
        a.create_au_val_in = Some(au_val);
        a.create_au_prune = true;
        a.create_au_zero_downtime = false;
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
        a.create_import = None;
        a.create_edit_target = None;
        a.create_edit_orig_env.clear();
        a.create_open = true;
        cx.notify();
    }

    /// 打开统一配置抽屉编辑已有应用的指定服务（新建 / 迁入 / 编辑三合一）。
    fn apps_open_edit_svc(&mut self, app_id: String, svc_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(spec) = self
            .dock
            .apps
            .snap
            .apps
            .iter()
            .find_map(|r| r.spec.as_ref().filter(|s| s.id == app_id).cloned())
        else {
            return;
        };
        let idx = svc_idx.min(spec.services.len().saturating_sub(1));
        let Some(svc) = spec.services.get(idx).cloned() else { return };

        self.apps_open_create(window, cx);

        let a = &mut self.dock.apps;
        if let Some(i) = a.create_id_in.clone() {
            let v = spec.id.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_name_in.clone() {
            let v = spec.name.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_svc_in.clone() {
            let v = svc.name.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_img_in.clone() {
            let v = svc.image.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_port_in.clone() {
            let v = if svc.container_port > 0 { svc.container_port.to_string() } else { "80".into() };
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_host_port_in.clone() {
            let v = if svc.host_port > 0 { svc.host_port.to_string() } else { String::new() };
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_cmd_in.clone() {
            let v = svc.command.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_cpu_in.clone() {
            let v = svc.cpu_limit.map(|x| format!("{x}")).unwrap_or_default();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_mem_in.clone() {
            let v = svc.memory_mb.map(|x| x.to_string()).unwrap_or_default();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(ta) = a.create_env_raw_in.clone() {
            let v = apps::format_dotenv(&svc.env);
            ta.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_hc_target_in.clone() {
            let v = svc.health.target.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_hc_port_in.clone() {
            let v = svc.health.port.to_string();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_hc_interval_in.clone() {
            let v = svc.health.interval_secs.to_string();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_hc_timeout_in.clone() {
            let v = svc.health.timeout_secs.to_string();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_hc_retries_in.clone() {
            let v = svc.health.retries.to_string();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        let (au_mode_idx, au_val_s) = match svc.auto_update.schedule {
            UpdateSchedule::Daily { hour, minute } => (0, format!("{hour:02}:{minute:02}")),
            UpdateSchedule::EveryHours(n) => (1, n.to_string()),
            UpdateSchedule::EveryMinutes(n) => (2, n.to_string()),
        };
        if let Some(i) = a.create_au_val_in.clone() {
            i.update(cx, |s, cx| s.set_value(&au_val_s, window, cx));
        }
        let restart_idx = match svc.restart_policy.as_str() {
            "always" => 1,
            "on-failure" => 2,
            "no" => 3,
            _ => 0,
        };
        let pull_idx = if svc.pull_policy == "always" { 1 } else { 0 };
        a.create_replicas = svc.replicas;
        a.create_access_mode = if svc.host_port > 0 && svc.domains.is_empty() {
            AccessMode::HostPort
        } else {
            AccessMode::Domain
        };
        a.create_domains = svc.domains.clone();
        a.create_mounts = svc.mounts.clone();
        a.create_extra_nets = svc.extra_networks.clone();
        a.create_restart_idx = restart_idx;
        a.create_pull_idx = pull_idx;
        a.create_sync_tz = svc.sync_timezone;
        a.create_auto_update = svc.auto_update.enabled;
        a.create_au_mode_idx = au_mode_idx;
        a.create_au_prune = svc.auto_update.prune_old;
        a.create_au_zero_downtime = svc.auto_update.zero_downtime;
        a.create_hc_kind = svc.health.kind;
        a.create_more_open = true;
        a.create_edit_target = Some((spec.id, idx));
        a.create_edit_orig_env = svc.env;
        a.create_err = None;
        cx.notify();
    }

    /// 选中一个待迁入服务后，直接复用到「新建应用」完整抽屉并自动回填全部配置字段。
    fn apps_open_create_from_import(&mut self, cand: ImportCandidate, window: &mut Window, cx: &mut Context<Self>) {
        let plan = cand.to_default_import_plan();
        self.apps_open_create(window, cx);
        let svc = plan.spec.services.first().cloned().unwrap_or_default();
        let env_keys: Vec<String> = cand.env_keys.clone();
        let env_dotenv = apps::format_dotenv(&svc.env);
        let restart_idx = match svc.restart_policy.as_str() {
            "always" => 1,
            "on-failure" => 2,
            "no" => 3,
            _ => 0,
        };
        let (au_mode_idx, au_val_str) = match &svc.auto_update.schedule {
            UpdateSchedule::EveryHours(n) => (1, n.to_string()),
            UpdateSchedule::EveryMinutes(n) => (2, n.to_string()),
            UpdateSchedule::Daily { hour, minute } => (0, format!("{hour:02}:{minute:02}")),
        };
        let a = &mut self.dock.apps;
        if let Some(inp) = a.create_id_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&plan.spec.id, window, cx));
        }
        if let Some(inp) = a.create_name_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&plan.spec.name, window, cx));
        }
        if let Some(inp) = a.create_svc_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.name, window, cx));
        }
        if let Some(inp) = a.create_img_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.image, window, cx));
        }
        if let Some(inp) = a.create_port_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.container_port.to_string(), window, cx));
        }
        if let Some(inp) = a.create_cmd_in.clone()
            && !svc.command.is_empty()
        {
            inp.update(cx, |s, cx| s.set_value(&svc.command, window, cx));
        }
        if let Some(inp) = a.create_cpu_in.clone()
            && let Some(c) = svc.cpu_limit
        {
            inp.update(cx, |s, cx| s.set_value(&format!("{c}"), window, cx));
        }
        if let Some(inp) = a.create_mem_in.clone()
            && let Some(m) = svc.memory_mb
        {
            inp.update(cx, |s, cx| s.set_value(&m.to_string(), window, cx));
        }
        if let Some(inp) = a.create_env_raw_in.clone()
            && !env_dotenv.is_empty()
        {
            inp.update(cx, |s, cx| s.set_value(&env_dotenv, window, cx));
        }
        if let Some(inp) = a.create_au_val_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&au_val_str, window, cx));
        }
        if let Some(inp) = a.create_hc_target_in.clone()
            && !svc.health.target.is_empty()
        {
            inp.update(cx, |s, cx| s.set_value(&svc.health.target, window, cx));
        }
        if let Some(inp) = a.create_hc_port_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.health.port.to_string(), window, cx));
        }
        if let Some(inp) = a.create_hc_interval_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.health.interval_secs.to_string(), window, cx));
        }
        if let Some(inp) = a.create_hc_timeout_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.health.timeout_secs.to_string(), window, cx));
        }
        if let Some(inp) = a.create_hc_retries_in.clone() {
            inp.update(cx, |s, cx| s.set_value(&svc.health.retries.to_string(), window, cx));
        }
        a.create_replicas = svc.replicas.max(1);
        a.create_access_mode = AccessMode::Domain;
        a.create_domains = svc.domains.clone();
        a.create_mounts = svc.mounts.clone();
        a.create_extra_nets = svc.extra_networks.clone();
        a.create_restart_idx = restart_idx;
        a.create_sync_tz = svc.sync_timezone;
        a.create_auto_update = svc.auto_update.enabled;
        a.create_au_mode_idx = au_mode_idx;
        a.create_au_prune = svc.auto_update.prune_old;
        a.create_au_zero_downtime = svc.auto_update.zero_downtime;
        a.create_hc_kind = svc.health.kind;
        a.create_more_open = true;
        let builtin_health = (!cand.builtin_health_summary.is_empty()).then(|| cand.builtin_health_summary.clone());
        let preselected_app = a
            .import_into_app_id
            .take()
            .filter(|tid| a.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| &s.id == tid)));
        a.create_import = Some(CreateImportCtx {
            source_container: plan.source_container,
            legacy_conf_files: plan.legacy_conf_files,
            warnings: cand.warnings,
            env_keys,
            builtin_health,
            stop_old_first: plan.stop_old_first,
            target_existing_app_id: preselected_app,
            target_app_picker_open: false,
        });
        a.import_open = false;
        a.create_err = None;
        cx.notify();
    }

    /// 打开「从现有服务迁入」两步式向导（供应用页按钮与容器/堆栈面板快捷跳转使用）。
    /// 若传入 `Some(container_name)`，扫描完成后将自动预选该容器并直达第 2 步核对页。
    pub(crate) fn apps_open_import_into(&mut self, app_id: String, cx: &mut Context<Self>) {
        self.apps_open_import_for(None, cx);
        self.dock.apps.import_into_app_id = Some(app_id);
        cx.notify();
    }

    pub(crate) fn apps_open_import_for(&mut self, preselect_container: Option<String>, cx: &mut Context<Self>) {
        self.page = Page::Apps;
        {
            let a = &mut self.dock.apps;
            a.import_open = true;
            a.import_step = 0;
            a.import_into_app_id = None;
            a.import_preselect = preselect_container.and_then(|s| {
                let t = s.trim().trim_start_matches('/').to_string();
                if t.is_empty() { None } else { Some(t) }
            });
            a.import_selected = None;
            a.import_plan = None;
            a.import_err = None;
            a.import_scan_err = None;
            a.import_inputs_dirty = false;
            a.import_running = false;
            a.import_target_app_id = None;
        }
        if !self.dock.apps.loaded && !self.dock.apps.loading {
            self.apps_load();
        }
        self.apps_start_import_scan(cx);
        cx.notify();
    }

    fn apps_start_import_scan(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            let demo_cands = vec![
                ImportCandidate {
                    container_name: "tally".into(),
                    compose_project: "tally".into(),
                    compose_service: "tally".into(),
                    image: "ghcr.io/demo/tally:latest".into(),
                    status: "running".into(),
                    command: String::new(),
                    container_port: 3103,
                    host_ports: vec![3103],
                    env_keys: vec!["DATABASE_URL".into(), "SESSION_SECRET".into()],
                    env_vars: vec![
                        ("DATABASE_URL".into(), "postgres://tally:demo@postgresql:5432/tally".into()),
                        ("SESSION_SECRET".into(), "demo-secret-key".into()),
                    ],
                    mounts: Vec::new(),
                    restart_policy: "unless-stopped".into(),
                    cpu_limit: None,
                    memory_mb: Some(512),
                    extra_networks: vec!["pg_shared".into()],
                    health: AppHealth { kind: HealthKind::Http, target: "/health".into(), ..Default::default() },
                    health_from_image: true,
                    builtin_health_summary: "HTTP GET /health".into(),
                    domains: vec![
                        apps::ImportDomainPreview {
                            host: "tally.example.com".into(),
                            cert: "tally.example.com".into(),
                            force_https: true,
                            proxy_port: 3103,
                            conf_file: "tally.example.com.conf".into(),
                            has_custom_directives: false,
                        },
                        apps::ImportDomainPreview {
                            host: "tally-alt.example.com".into(),
                            cert: "tally-alt.example.com".into(),
                            force_https: true,
                            proxy_port: 3103,
                            conf_file: "tally-alt.example.com.conf".into(),
                            has_custom_directives: false,
                        },
                    ],
                    legacy_conf_files: vec!["tally-alt.example.com.conf".into(), "tally.example.com.conf".into()],
                    warnings: Vec::new(),
                },
                ImportCandidate {
                    container_name: "notes-sqlite".into(),
                    compose_project: String::new(),
                    compose_service: String::new(),
                    image: "ghcr.io/demo/notes:v2".into(),
                    status: "running".into(),
                    command: String::new(),
                    container_port: 8080,
                    host_ports: vec![8080],
                    env_keys: vec!["ADMIN_TOKEN".into()],
                    env_vars: vec![("ADMIN_TOKEN".into(), "demo-token".into())],
                    mounts: vec![apps::AppMount { source: "/data/notes".into(), target: "/app/data".into(), read_only: false }],
                    restart_policy: "always".into(),
                    cpu_limit: None,
                    memory_mb: None,
                    extra_networks: Vec::new(),
                    health: AppHealth::default(),
                    health_from_image: false,
                    builtin_health_summary: String::new(),
                    domains: vec![apps::ImportDomainPreview {
                        host: "notes.example.com".into(),
                        cert: "notes.example.com".into(),
                        force_https: true,
                        proxy_port: 8080,
                        conf_file: "notes.example.com.conf".into(),
                        has_custom_directives: false,
                    }],
                    legacy_conf_files: vec!["notes.example.com.conf".into()],
                    warnings: vec!["挂载了可写存储卷，迁入默认采用「先停旧后启新」且不可开启零中断蓝绿升级".into()],
                },
            ];
            self.dock.apps.import_scanning = false;
            self.dock.apps.import_candidates = demo_cands;
            self.dock.apps.import_scan_err = None;
            if let Some(target) = self.dock.apps.import_preselect.take() {
                if let Some(c) = self.dock.apps.import_candidates.iter().find(|x| x.container_name == target).cloned() {
                    self.apps_select_import_candidate(c);
                }
            }
            cx.notify();
            return;
        }
        let Some(d) = self.apps_docker() else {
            self.dock.apps.import_scan_err = Some("SSH 连接未就绪，请稍后重试".into());
            cx.notify();
            return;
        };
        d.root_run(TAG_IMPORT_SCAN, apps::scan_import_candidates_script(), 30);
        self.dock.apps.import_scanning = true;
        self.dock.apps.import_scan_err = None;
        cx.notify();
    }

    fn apps_select_import_candidate(&mut self, cand: ImportCandidate) {
        let plan = cand.to_default_import_plan();
        let a = &mut self.dock.apps;
        a.import_selected = Some(cand);
        a.import_plan = Some(plan);
        a.import_step = 1;
        a.import_err = None;
        a.import_inputs_dirty = true;
    }

    fn apps_sync_import_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = self.dock.apps.import_plan.clone() else {
            self.dock.apps.import_inputs_dirty = false;
            return;
        };
        let svc = plan.spec.services.first();
        let id_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 tally（小写字母、数字、-）"));
        id_in.update(cx, |s, cx| s.set_value(&plan.spec.id, window, cx));
        let name_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 Tally"));
        name_in.update(cx, |s, cx| s.set_value(&plan.spec.name, window, cx));
        let svc_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 web 或 api"));
        if let Some(s0) = svc {
            svc_in.update(cx, |s, cx| s.set_value(&s0.name, window, cx));
        }
        let port_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 3103（无 HTTP 端口填 0）"));
        if let Some(s0) = svc {
            port_in.update(cx, |s, cx| s.set_value(&s0.container_port.to_string(), window, cx));
        }
        let hc_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 /health（留空则不新增 HTTP 探针）"));
        if let Some(s0) = svc
            && s0.health.kind == HealthKind::Http
            && !s0.health.target.is_empty()
        {
            hc_in.update(cx, |s, cx| s.set_value(&s0.health.target, window, cx));
        }
        let (au_mode_idx, au_val_str) = match svc.map(|s0| &s0.auto_update.schedule) {
            Some(UpdateSchedule::EveryHours(n)) => (1, n.to_string()),
            Some(UpdateSchedule::EveryMinutes(n)) => (2, n.to_string()),
            Some(UpdateSchedule::Daily { hour, minute }) => (0, format!("{hour:02}:{minute:02}")),
            None => (0, "03:00".into()),
        };
        let au_val_in = cx.new(|cx| InputState::new(window, cx).placeholder("例如 03:00 / 6 / 30"));
        au_val_in.update(cx, |s, cx| s.set_value(&au_val_str, window, cx));
        let a = &mut self.dock.apps;
        a.import_id_in = Some(id_in);
        a.import_name_in = Some(name_in);
        a.import_svc_in = Some(svc_in);
        a.import_port_in = Some(port_in);
        a.import_hc_path_in = Some(hc_in);
        a.import_au_mode_idx = au_mode_idx;
        a.import_au_mode_open = false;
        a.import_au_val_in = Some(au_val_in);
        a.import_inputs_dirty = false;
    }

    fn apps_flush_import_inputs(&mut self, cx: &App) {
        let id_val = self.dock.apps.import_id_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let name_val = self.dock.apps.import_name_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let svc_val = self.dock.apps.import_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let port_val = self.dock.apps.import_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string());
        let hc_val = self.dock.apps.import_hc_path_in.as_ref().map(|i| i.read(cx).value().trim().to_string());

        if let Some(plan) = self.dock.apps.import_plan.as_mut() {
            if let Some(v) = id_val {
                plan.spec.id = v;
            }
            if let Some(v) = name_val {
                plan.spec.name = v;
            }
            if let Some(svc) = plan.spec.services.first_mut() {
                let old_svc_name = svc.name.clone();
                if let Some(v) = svc_val {
                    svc.name = v;
                }
                if svc.name != old_svc_name {
                    for dom in &mut svc.domains {
                        for rt in &mut dom.routes {
                            if rt.target_url.is_empty() && (rt.target_service == old_svc_name || rt.target_service.is_empty()) {
                                rt.target_service = svc.name.clone();
                            }
                        }
                    }
                }
                if let Some(p_raw) = port_val {
                    if p_raw.is_empty() {
                        svc.container_port = 0;
                    } else if let Ok(p) = p_raw.parse::<u16>() {
                        svc.container_port = p;
                    }
                }
                if let Some(hc_path) = hc_val {
                    if !hc_path.is_empty() {
                        svc.health.kind = HealthKind::Http;
                        svc.health.target = hc_path;
                    } else if svc.health.kind == HealthKind::Http {
                        svc.health.kind = HealthKind::None;
                        svc.health.target.clear();
                    }
                }
                if svc.has_writable_mounts() {
                    svc.auto_update.zero_downtime = false;
                }
            }
        }
    }

    fn apps_submit_import(&mut self, cx: &mut Context<Self>) {
        if self.dock.apps.import_running {
            return;
        }
        self.apps_flush_import_inputs(cx);
        let Some(mut plan) = self.dock.apps.import_plan.clone() else {
            return;
        };
        if !matches!(self.dock.apps.snap.edge, EdgeStatus::Ready { .. }) {
            self.dock.apps.import_err = Some("请先完成 OpenResty 边缘网络（otter-edge）迁移后再迁入服务".into());
            cx.notify();
            return;
        }
        if !crate::srvdata::valid_name(&plan.spec.id) {
            self.dock.apps.import_err = Some("应用标识不合法（仅允许小写字母、数字、点、下划线和短横线）".into());
            cx.notify();
            return;
        }
        if self.dock.apps.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| s.id == plan.spec.id)) {
            self.dock.apps.import_err = Some(format!("应用标识「{}」已存在，请更换其他标识", plan.spec.id));
            cx.notify();
            return;
        }
        if plan.spec.name.trim().is_empty() {
            self.dock.apps.import_err = Some("应用名称不能为空".into());
            cx.notify();
            return;
        }
        let Some(svc) = plan.spec.services.first() else {
            self.dock.apps.import_err = Some("缺少待迁入服务定义".into());
            cx.notify();
            return;
        };
        if !crate::srvdata::valid_name(&svc.name) {
            self.dock.apps.import_err = Some("服务名称不合法".into());
            cx.notify();
            return;
        }
        if svc.auto_update.enabled {
            let au_val = self
                .dock
                .apps
                .import_au_val_in
                .as_ref()
                .map(|i| i.read(cx).value().trim().to_string())
                .unwrap_or_default();
            let au_schedule = match self.dock.apps.import_au_mode_idx {
                1 => match au_val.parse::<u32>() {
                    Ok(n) if n >= 1 => UpdateSchedule::EveryHours(n),
                    _ => {
                        self.dock.apps.import_err = Some("自动更新间隔小时数需为正整数".into());
                        cx.notify();
                        return;
                    }
                },
                2 => match au_val.parse::<u32>() {
                    Ok(n) if n >= 1 => UpdateSchedule::EveryMinutes(n),
                    _ => {
                        self.dock.apps.import_err = Some("自动更新间隔分钟数需为正整数".into());
                        cx.notify();
                        return;
                    }
                },
                _ => match crate::crontasks::parse_daily_time(&au_val) {
                    Ok((hour, minute)) => UpdateSchedule::Daily { hour, minute },
                    Err(e) => {
                        self.dock.apps.import_err = Some(e);
                        cx.notify();
                        return;
                    }
                },
            };
            if let Some(s0) = plan.spec.services.first_mut() {
                s0.auto_update.schedule = au_schedule;
            }
        }
        if self.demo {
            self.dock.apps.import_open = false;
            self.dock.notice = Some(("演示数据，不会修改服务器容器与站点配置".into(), Instant::now()));
            cx.notify();
            return;
        }
        let (cmd, plan_json) = match apps::import_migrate_helper_request(&plan, &self.dock.apps.snap.edge) {
            Ok(v) => v,
            Err(e) => {
                self.dock.apps.import_err = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else {
            self.dock.apps.import_err = Some("SSH 连接未就绪，请稍后重试".into());
            cx.notify();
            return;
        };
        d.root_run_in(TAG_IMPORT_RUN, cmd, plan_json, 180);
        self.dock.apps.import_running = true;
        self.dock.apps.import_err = None;
        self.dock.apps.import_target_app_id = Some(plan.spec.id.clone());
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
                .size(px(FIELD_H))
                .flex_shrink_0()
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).border_color(c::border_strong()))
                .child(icon(IconName::Plus, 13.5, c::secondary()))
        };

        // ACME 账号：独立下拉框 + 右侧同高独立「+」按钮（避免双层边框嵌套）
        let acct_inner: AnyElement = if filtered_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h(px(FIELD_H))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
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
                .child(select_sized(
                    FIELD_H,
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
                ))
                .into_any_element()
        };
        let acct_field = form_field("ACME 账号（与「网站」共用）").child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(acct_inner)
                .child(tail_plus(id_reg).on_click(cx.listener(|this, _, window, cx| {
                    this.apps_open_acme_modal(window, cx);
                }))),
        );

        // DNS 账号：独立下拉框 + 右侧同高独立「+」按钮
        let id_dns_add = if is_new { "app-new-dns-plus" } else { "app-dom-dns-plus" };
        let dns_inner: AnyElement = if a.snap.dns_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h(px(FIELD_H))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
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
                .child(select_sized(
                    FIELD_H,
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
                ))
                .into_any_element()
        };
        let dns_field = form_field("DNS 账号（与「网站」共用）").child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(dns_inner)
                .child(tail_plus(id_dns_add).on_click(cx.listener(|this, _, window, cx| {
                    this.apps_open_dns_modal(window, cx);
                }))),
        );

        box_el.child(form_pair(acct_field, dns_field))
    }

    /// 单个已配置域名卡片内嵌的独立 ACME 自动申请配置区（直接读写 `create_domains[di]`）
    fn apps_domain_item_acme_box(&self, di: usize, d: &AppDomain, cx: &mut Context<Self>) -> Div {
        use crate::ui::{FIELD_H, MenuItem, form_field, form_pair, select_sized};
        const CA_IDS: [&str; 16] = [
            "imp-ca0", "imp-ca1", "imp-ca2", "imp-ca3", "imp-ca4", "imp-ca5", "imp-ca6", "imp-ca7",
            "imp-ca8", "imp-ca9", "imp-ca10", "imp-ca11", "imp-ca12", "imp-ca13", "imp-ca14", "imp-ca15",
        ];
        const METHOD_IDS: [&str; 16] = [
            "imp-mt0", "imp-mt1", "imp-mt2", "imp-mt3", "imp-mt4", "imp-mt5", "imp-mt6", "imp-mt7",
            "imp-mt8", "imp-mt9", "imp-mt10", "imp-mt11", "imp-mt12", "imp-mt13", "imp-mt14", "imp-mt15",
        ];
        const ACCT_IDS: [&str; 16] = [
            "imp-ac0", "imp-ac1", "imp-ac2", "imp-ac3", "imp-ac4", "imp-ac5", "imp-ac6", "imp-ac7",
            "imp-ac8", "imp-ac9", "imp-ac10", "imp-ac11", "imp-ac12", "imp-ac13", "imp-ac14", "imp-ac15",
        ];
        const DNS_IDS: [&str; 16] = [
            "imp-dn0", "imp-dn1", "imp-dn2", "imp-dn3", "imp-dn4", "imp-dn5", "imp-dn6", "imp-dn7",
            "imp-dn8", "imp-dn9", "imp-dn10", "imp-dn11", "imp-dn12", "imp-dn13", "imp-dn14", "imp-dn15",
        ];
        const REG_IDS: [&str; 16] = [
            "imp-rg0", "imp-rg1", "imp-rg2", "imp-rg3", "imp-rg4", "imp-rg5", "imp-rg6", "imp-rg7",
            "imp-rg8", "imp-rg9", "imp-rg10", "imp-rg11", "imp-rg12", "imp-rg13", "imp-rg14", "imp-rg15",
        ];
        const DPLUS_IDS: [&str; 16] = [
            "imp-dp0", "imp-dp1", "imp-dp2", "imp-dp3", "imp-dp4", "imp-dp5", "imp-dp6", "imp-dp7",
            "imp-dp8", "imp-dp9", "imp-dp10", "imp-dp11", "imp-dp12", "imp-dp13", "imp-dp14", "imp-dp15",
        ];
        let slot = di.min(15);
        let a = &self.dock.apps;
        let cur_ca = if d.acme_ca == "zerossl" { "zerossl" } else { "letsencrypt" };
        let ca_idx = usize::from(cur_ca == "zerossl");
        let ca_lbl = if cur_ca == "zerossl" { "ZeroSSL" } else { "Let's Encrypt" };
        let is_dns = !d.acme_dns.is_empty();
        let method_idx = usize::from(!is_dns);

        let (ce1, ce2, ce3) = (cx.entity(), cx.entity(), cx.entity());
        let ca_sel = select_sized(
            FIELD_H,
            CA_IDS[slot],
            IconName::Lock,
            vec![MenuItem::new("Let's Encrypt"), MenuItem::new("ZeroSSL")],
            ca_idx,
            a.create_dom_acme_open == Some((di, 0)),
            move |_, cx| {
                ce1.update(cx, |this, cx| {
                    this.dock.apps.create_dom_acme_open = if this.dock.apps.create_dom_acme_open == Some((di, 0)) { None } else { Some((di, 0)) };
                    cx.notify();
                });
            },
            move |i, _, cx| {
                ce2.update(cx, |this, cx| {
                    this.dock.apps.create_dom_acme_open = None;
                    let new_ca = if i == 1 { "zerossl" } else { "letsencrypt" };
                    let next_email = this
                        .dock
                        .apps
                        .snap
                        .acme_accts
                        .iter()
                        .find(|x| x.ca == new_ca)
                        .map(|x| x.email.clone())
                        .unwrap_or_default();
                    if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                        dom.acme_ca = new_ca.into();
                        dom.acme_email = next_email;
                    }
                    cx.notify();
                });
            },
            move |_, cx| {
                ce3.update(cx, |this, cx| {
                    if this.dock.apps.create_dom_acme_open == Some((di, 0)) {
                        this.dock.apps.create_dom_acme_open = None;
                        cx.notify();
                    }
                });
            },
            None,
        );

        let (me1, me2, me3) = (cx.entity(), cx.entity(), cx.entity());
        let method_sel = select_sized(
            FIELD_H,
            METHOD_IDS[slot],
            IconName::Globe,
            vec![MenuItem::new("DNS 验证（推荐）"), MenuItem::new("HTTP-01 验证")],
            method_idx,
            a.create_dom_acme_open == Some((di, 1)),
            move |_, cx| {
                me1.update(cx, |this, cx| {
                    this.dock.apps.create_dom_acme_open = if this.dock.apps.create_dom_acme_open == Some((di, 1)) { None } else { Some((di, 1)) };
                    cx.notify();
                });
            },
            move |i, _, cx| {
                me2.update(cx, |this, cx| {
                    this.dock.apps.create_dom_acme_open = None;
                    let first_dns = this.dock.apps.snap.dns_accts.first().map(|x| x.id.clone()).unwrap_or_default();
                    if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                        if i == 0 {
                            if dom.acme_dns.is_empty() {
                                dom.acme_dns = first_dns;
                            }
                        } else {
                            dom.acme_dns.clear();
                        }
                    }
                    cx.notify();
                });
            },
            move |_, cx| {
                me3.update(cx, |this, cx| {
                    if this.dock.apps.create_dom_acme_open == Some((di, 1)) {
                        this.dock.apps.create_dom_acme_open = None;
                        cx.notify();
                    }
                });
            },
            None,
        );

        let tail_plus = |id: &'static str| {
            div()
                .id(id)
                .size(px(FIELD_H))
                .flex_shrink_0()
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).border_color(c::border_strong()))
                .child(icon(IconName::Plus, 13.5, c::secondary()))
        };

        let filtered_accts: Vec<&crate::web::AcmeAcct> = a.snap.acme_accts.iter().filter(|x| x.ca == cur_ca).collect();
        let acct_inner: AnyElement = if filtered_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h(px(FIELD_H))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconName::Shield, 13.0, c::muted()))
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!("暂无 {ca_lbl} 账号")))
                .into_any_element()
        } else {
            let emails: Vec<String> = filtered_accts.iter().map(|x| x.email.clone()).collect();
            let acct_items: Vec<MenuItem> = emails.iter().map(|e| MenuItem::new(e.clone())).collect();
            let acct_idx = emails.iter().position(|e| e == &d.acme_email).unwrap_or(0);
            let (ae1, ae2, ae3) = (cx.entity(), cx.entity(), cx.entity());
            div()
                .flex_1()
                .min_w_0()
                .child(select_sized(
                    FIELD_H,
                    ACCT_IDS[slot],
                    IconName::Shield,
                    acct_items,
                    acct_idx,
                    a.create_dom_acme_open == Some((di, 2)),
                    move |_, cx| {
                        ae1.update(cx, |this, cx| {
                            this.dock.apps.create_dom_acme_open = if this.dock.apps.create_dom_acme_open == Some((di, 2)) { None } else { Some((di, 2)) };
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        let picked = emails.get(i).cloned().unwrap_or_default();
                        ae2.update(cx, |this, cx| {
                            this.dock.apps.create_dom_acme_open = None;
                            if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                dom.acme_email = picked.clone();
                            }
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        ae3.update(cx, |this, cx| {
                            if this.dock.apps.create_dom_acme_open == Some((di, 2)) {
                                this.dock.apps.create_dom_acme_open = None;
                                cx.notify();
                            }
                        });
                    },
                    None,
                ))
                .into_any_element()
        };
        let acct_field = form_field("ACME 账号").child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(acct_inner)
                .child(tail_plus(REG_IDS[slot]).on_click(cx.listener(|this, _, window, cx| {
                    this.apps_open_acme_modal(window, cx);
                }))),
        );

        let dns_inner: AnyElement = if !is_dns {
            div()
                .flex_1()
                .min_w_0()
                .h(px(FIELD_H))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconName::Globe, 13.0, c::muted()))
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("HTTP-01 无需 DNS 账号"))
                .into_any_element()
        } else if a.snap.dns_accts.is_empty() {
            div()
                .flex_1()
                .min_w_0()
                .h(px(FIELD_H))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon(IconName::KeyRound, 13.0, c::muted()))
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("暂无 DNS 账号"))
                .into_any_element()
        } else {
            let dns_ids: Vec<String> = a.snap.dns_accts.iter().map(|x| x.id.clone()).collect();
            let dns_items: Vec<MenuItem> = a
                .snap
                .dns_accts
                .iter()
                .map(|x| MenuItem::new(format!("{}（{}）", x.name, x.provider)))
                .collect();
            let d_idx = dns_ids.iter().position(|id| id == &d.acme_dns).unwrap_or(0);
            let (de1, de2, de3) = (cx.entity(), cx.entity(), cx.entity());
            div()
                .flex_1()
                .min_w_0()
                .child(select_sized(
                    FIELD_H,
                    DNS_IDS[slot],
                    IconName::KeyRound,
                    dns_items,
                    d_idx,
                    a.create_dom_acme_open == Some((di, 3)),
                    move |_, cx| {
                        de1.update(cx, |this, cx| {
                            this.dock.apps.create_dom_acme_open = if this.dock.apps.create_dom_acme_open == Some((di, 3)) { None } else { Some((di, 3)) };
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        let picked = dns_ids.get(i).cloned().unwrap_or_default();
                        de2.update(cx, |this, cx| {
                            this.dock.apps.create_dom_acme_open = None;
                            if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                dom.acme_dns = picked.clone();
                            }
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        de3.update(cx, |this, cx| {
                            if this.dock.apps.create_dom_acme_open == Some((di, 3)) {
                                this.dock.apps.create_dom_acme_open = None;
                                cx.notify();
                            }
                        });
                    },
                    None,
                ))
                .into_any_element()
        };
        let dns_field = form_field("DNS 账号").child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(dns_inner)
                .when(is_dns, |el| {
                    el.child(tail_plus(DPLUS_IDS[slot]).on_click(cx.listener(|this, _, window, cx| {
                        this.apps_open_dns_modal(window, cx);
                    })))
                }),
        );

        div()
            .p(px(10.0))
            .rounded(px(t::RADIUS_SM))
            .border_1()
            .border_color(c::border())
            .bg(c::bg().opacity(0.65))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(form_pair(
                form_field("证书提供商").child(ca_sel),
                form_field("证书验证方式").child(method_sel),
            ))
            .child(form_pair(acct_field, dns_field))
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

    pub(crate) fn apps_in_detail(&self) -> bool {
        self.page == Page::Apps && self.dock.apps.open_app.is_some()
    }

    pub(crate) fn apps_detail_fills_height(&self) -> bool {
        self.apps_in_detail() && self.dock.apps.tab == AppTab::Logs
    }

    pub(crate) fn apps_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.demo {
            self.apps_apply_demo_env();
        }
        if self.dock.apps.open_app.is_some() {
            self.apps_flush_svc_inputs(cx);
            self.apps_detail_view(cx)
        } else {
            self.apps_list_view(cx)
        }
    }

    /// 离屏截图调试：支持通过 `OTTER_APPS_DEMO=empty_mig|empty_ready|list|detail` 构造不同状态
    fn apps_apply_demo_env(&mut self) {
        let Ok(mode) = std::env::var("OTTER_APPS_DEMO") else {
            return;
        };
        if matches!(mode.as_str(), "list" | "detail")
            && !self.dock.snap.containers.iter().any(|c| c.name == "otter-app-billing-core-api-1")
        {
            let mut demo_snap = (*self.dock.snap).clone();
            for (cid, cname, cpu, mem) in [
                ("appct1", "otter-app-billing-core-api-1", 1.4, 142 * 1024 * 1024),
                ("appct2", "otter-app-billing-core-api-2", 1.1, 138 * 1024 * 1024),
                ("appct3", "otter-app-billing-core-api-3", 0.9, 135 * 1024 * 1024),
                ("appct4", "otter-app-billing-core-worker-1", 0.4, 96 * 1024 * 1024),
                ("appct5", "otter-app-billing-core-worker-2", 0.3, 94 * 1024 * 1024),
                ("appct6", "otter-app-portal-web-web-1", 0.6, 84 * 1024 * 1024),
                ("appct7", "otter-app-portal-web-web-2", 0.5, 82 * 1024 * 1024),
                ("appct8", "otter-app-metrics-collector-ingest-1", 0.8, 110 * 1024 * 1024),
            ] {
                demo_snap.containers.push(crate::docker::Container {
                    id: cid.into(),
                    name: cname.into(),
                    image: "demo:latest".into(),
                    state: "running".into(),
                    status: "运行 3 天".into(),
                    ..Default::default()
                });
                demo_snap.stats.insert(cid.into(), crate::docker::Stats { cpu, mem, ..Default::default() });
            }
            self.dock.snap = std::sync::Arc::new(demo_snap);
        }
        if self.dock.apps.loaded {
            return;
        }
        self.dock.apps.loaded = true;
        match mode.as_str() {
            "empty_mig" => {
                self.dock.apps.snap.edge = EdgeStatus::NeedsMigration {
                    container: "otter-openresty".into(),
                    project: "otter-openresty".into(),
                    http_port: 80,
                    https_port: 443,
                };
            }
            "empty_ready" => {
                self.dock.apps.snap.edge = EdgeStatus::Ready {
                    container: "otter-openresty".into(),
                    http_port: 80,
                    https_port: 443,
                };
            }
            "list" | "detail" => {
                self.dock.apps.snap.edge = EdgeStatus::Ready {
                    container: "otter-openresty".into(),
                    http_port: 80,
                    https_port: 443,
                };
                let mut api_dom = AppDomain::default();
                api_dom.host = "api.otter.dev".into();
                api_dom.cert = "otter.dev".into();
                api_dom.force_https = true;

                let mut web_dom = AppDomain::default();
                web_dom.host = "console.otter.dev".into();
                web_dom.auto_cert = true;
                web_dom.force_https = true;

                let app1 = AppSpec {
                    id: "billing-core".into(),
                    name: "计费中心 API".into(),
                    revision: 7,
                    updated_at: "2026-12-11T10:20:00Z".into(),
                    services: vec![
                        AppService {
                            name: "api".into(),
                            image: "ghcr.io/acme/billing-api:v2.4.1".into(),
                            replicas: 3,
                            container_port: 8080,
                            domains: vec![api_dom],
                            env: vec![
                                AppEnv { key: "DATABASE_URL".into(), value: String::new(), secret: true, has_saved: true },
                                AppEnv { key: "REDIS_URL".into(), value: String::new(), secret: true, has_saved: true },
                            ],
                            ..Default::default()
                        },
                        AppService {
                            name: "worker".into(),
                            image: "ghcr.io/acme/billing-worker:v2.4.1".into(),
                            replicas: 2,
                            container_port: 0,
                            ..Default::default()
                        },
                    ],
                };
                let app2 = AppSpec {
                    id: "portal-web".into(),
                    name: "用户门户前端".into(),
                    revision: 4,
                    updated_at: "2026-12-10T18:10:00Z".into(),
                    services: vec![AppService {
                        name: "web".into(),
                        image: "ghcr.io/acme/portal-web:1.12.0".into(),
                        replicas: 2,
                        container_port: 3000,
                        domains: vec![web_dom],
                        ..Default::default()
                    }],
                };
                let app3 = AppSpec {
                    id: "metrics-collector".into(),
                    name: "遥测采集网关".into(),
                    revision: 2,
                    updated_at: "2026-12-09T09:00:00Z".into(),
                    services: vec![AppService {
                        name: "ingest".into(),
                        image: "otel/opentelemetry-collector:0.114.0".into(),
                        replicas: 1,
                        container_port: 4318,
                        host_port: 14318,
                        ..Default::default()
                    }],
                };
                if mode == "detail" {
                    self.dock.apps.open_app = Some(app1.id.clone());
                    let mut edited = app1.clone();
                    edited.services[0].replicas = 4;
                    self.dock.apps.draft = Some(edited);
                }
                self.dock.apps.snap.apps = vec![
                    AppRecord {
                        spec: Some(app1.clone()),
                        revisions: vec![crate::apps::AppRevision {
                            rev: 7,
                            updated_at: "2026-12-11".into(),
                            spec: app1,
                        }],
                    },
                    AppRecord { spec: Some(app2), revisions: Vec::new() },
                    AppRecord { spec: Some(app3), revisions: Vec::new() },
                ];
            }
            _ => {}
        }
    }

    /// 页头实时状态行：边缘网络状态 + 应用与副本运行概况（与网站页、数据库页保持一致的 24px 信息行）
    pub(crate) fn apps_header_info(&self) -> Option<Div> {
        if (!self.dock.apps.loaded && !self.demo) || self.dock.apps.open_app.is_some() {
            return None;
        }
        let (edge_txt, edge_col) = match &self.dock.apps.snap.edge {
            EdgeStatus::Ready { .. } => ("边缘网关就绪", c::online()),
            EdgeStatus::NeedsMigration { .. } => ("边缘网关待接入", c::warn()),
            EdgeStatus::ExternalUnsupported { .. } => ("外部 Nginx 占用 80/443", c::danger()),
            EdgeStatus::Missing => ("未安装 OpenResty", c::ghost()),
        };
        let dot = || div().text_color(c::ghost()).child("·");
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .text_size(px(t::TYPE_CONTROL))
            .text_color(c::muted())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_color(if edge_col == c::ghost() { c::muted() } else { edge_col })
                    .child(div().size(px(6.0)).rounded_full().bg(edge_col))
                    .child(edge_txt),
            )
            .child(dot());

        let specs: Vec<&AppSpec> = self.dock.apps.snap.apps.iter().filter_map(|r| r.spec.as_ref()).collect();
        if specs.is_empty() {
            row = row
                .child(SharedString::from(self.node().name.clone()))
                .child(dot())
                .child("暂无单机应用");
        } else {
            let mut desired = 0u32;
            let mut ready = 0u32;
            let mut doms = 0usize;
            for sp in &specs {
                for svc in &sp.services {
                    desired += svc.replicas;
                    ready += self.apps_service_containers(&sp.id, &svc.name).iter().filter(|c| c.running()).count() as u32;
                    doms += svc.domains.iter().filter(|d| !d.host.is_empty()).count();
                }
            }
            let degraded = desired > 0 && ready < desired;
            row = row
                .child(SharedString::from(format!("{} 个应用", specs.len())))
                .child(dot())
                .child(
                    div()
                        .text_color(if degraded { c::warn() } else { c::muted() })
                        .child(SharedString::from(format!("{ready}/{desired} 副本运行中"))),
                );
            if doms > 0 {
                row = row.child(dot()).child(SharedString::from(format!("{doms} 个域名")));
            }
        }
        Some(row)
    }

    /// 页头右侧操作区：空状态不重复渲染「新建应用」，详情视图由应用头部卡片承载操作，避免双栏按钮打架
    pub(crate) fn apps_header_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.dock.apps.open_app.is_some() || (self.dock.apps.loading && !self.dock.apps.loaded) {
            return Vec::new();
        }
        let split_h = crate::ui::SEARCH_H;
        let loading = self.dock.apps.loading;
        let mut v: Vec<AnyElement> = Vec::new();

        if !self.dock.apps.snap.apps.is_empty() {
            v.push(
                crate::ui::button("apps-head-topo", IconName::Network, "服务拓扑")
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.page = Page::Topology;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            v.push(
                crate::ui::button("apps-import", IconName::Download, "从现有服务迁入")
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apps_open_import_for(None, cx);
                    }))
                    .into_any_element(),
            );
            v.push(
                crate::ui::button("apps-create", IconName::Plus, "新建应用")
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, window, cx| this.apps_open_create(window, cx)))
                    .into_any_element(),
            );
        }

        v.push(
            super::syspages::tip(
                div()
                    .id("apps-refresh")
                    .size(px(split_h))
                    .glass(t::RADIUS_MD, GlassStyle::CONTROL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| {
                        let g = GlassStyle::CONTROL;
                        s.bg(crate::ui::glass_fill(g.hover_top, g.hover_bottom)).border_color(rgba(g.hover_border))
                    })
                    .child(if loading {
                        crate::ui::dot_spinner(("apps-ref-spin", 0), c::muted()).into_any_element()
                    } else {
                        icon(IconName::RefreshCw, 13.5, c::muted()).into_any_element()
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apps_load();
                        cx.notify();
                    })),
                "重新扫描服务器应用与边缘网络状态",
            )
            .into_any_element(),
        );
        v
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
                        .px(px(16.0))
                        .py(px(12.0))
                        .glass(t::RADIUS_LG, GlassStyle::CARD)
                        .border_color(c::warn().opacity(0.28))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(14.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .size(px(32.0))
                                        .flex_shrink_0()
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::warn_soft())
                                        .border_1()
                                        .border_color(c::warn().opacity(0.32))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Zap, 14.0, c::warn())),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("OpenResty 尚未接入 otter-edge 边缘网络"))
                                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("当前为旧版 host 网络；平滑迁移后支持应用多副本一跳直达与零端口冲突路由，兼容已有站点且失败自动回滚")),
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
                    .px(px(16.0))
                    .py(px(11.0))
                    .glass(t::RADIUS_LG, GlassStyle::CARD)
                    .border_color(c::danger().opacity(0.36))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(28.0))
                            .flex_shrink_0()
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::danger().opacity(0.12))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::TriangleAlert, 14.0, c::danger())),
                    )
                    .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(format!("检测到外部接管 Nginx（{container}）：多副本边缘域名路由仅支持 Otter 自装 OpenResty，当前仅支持内网或单副本宿主机端口访问"))),
            ),
            EdgeStatus::Missing => Some(
                div()
                    .mb(px(14.0))
                    .px(px(16.0))
                    .py(px(11.0))
                    .glass(t::RADIUS_LG, GlassStyle::CARD)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(14.0))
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
                                    .bg(c::idle_soft())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(IconName::Globe, 14.0, c::muted())),
                            )
                            .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child("服务器尚未安装 OpenResty；容器应用可正常部署运行，绑定域名与自动 HTTPS 需先安装网站引擎")),
                    )
                    .child(
                        crate::ui::button("apps-go-web", IconName::Globe, "前往安装 OpenResty").on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            ),
        }
    }

    /// 空状态下的边缘网络提示卡：仅在需要动作/注意时作为独立同宽玻璃条显示（不包裹外层大卡片）
    fn apps_empty_edge_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let busy = self.dock.apps.busy.is_some();
        let base = || {
            div()
                .w_full()
                .px(px(16.0))
                .py(px(12.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(14.0))
        };

        match &self.dock.apps.snap.edge {
            EdgeStatus::Ready { .. } => None,
            EdgeStatus::NeedsMigration { container, project, http_port, https_port } => {
                let (ct, pr, hp, hsp) = (container.clone(), project.clone(), *http_port, *https_port);
                Some(
                    base()
                        .border_color(c::warn().opacity(0.28))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(11.0))
                                .child(
                                    div()
                                        .size(px(30.0))
                                        .flex_shrink_0()
                                        .rounded(px(t::RADIUS_SM))
                                        .bg(c::warn_soft())
                                        .border_1()
                                        .border_color(c::warn().opacity(0.30))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Zap, 13.5, c::warn())),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap(px(1.5))
                                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child("OpenResty 尚未接入 otter-edge 边缘网络"))
                                        .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("当前为旧版 host 网络，迁移后支持多副本零端口冲突直达（自动兼容已有站点，失败回滚）")),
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
                base()
                    .border_color(c::danger().opacity(0.32))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(9.0))
                            .child(icon(IconName::TriangleAlert, 14.0, c::danger()))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(format!("检测到外部 Nginx（{container}）占用 80/443，应用仅支持容器内网或单副本宿主机端口映射"))),
                    ),
            ),
            EdgeStatus::Missing => Some(
                base()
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
                                    .bg(c::idle_soft())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(IconName::Globe, 13.5, c::muted())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.5))
                                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child("服务器尚未安装 OpenResty"))
                                    .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("可先部署运行容器应用；绑定域名与 ACME 自动证书需安装 OpenResty")),
                            ),
                    )
                    .child(
                        crate::ui::button("apps-go-web", IconName::Globe, "安装 OpenResty").on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            ),
        }
    }

    fn apps_list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock.apps.loading && !self.dock.apps.loaded {
            return crate::ui::loading("正在读取服务器应用…").into_any_element();
        }

        let mut col = div().flex_1().min_w_0().pb(px(28.0)).flex().flex_col();
        if let Some(msg) = self.dock.apps.busy {
            col = col.child(
                div()
                    .mb(px(12.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .glass(t::RADIUS_MD, GlassStyle::CARD)
                    .border_color(c::accent().opacity(0.36))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(crate::ui::dot_spinner(("apps-busy-spin", 0), c::accent()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(msg)),
            );
        }

        if self.dock.apps.snap.apps.is_empty() {
            let stage_node = |ic: IconName, ic_col: Rgba, border_hi: bool, title: &'static str, mono_sub: &'static str, pips: bool| {
                let mut d = div()
                    .flex_1()
                    .min_w(px(184.0))
                    .px(px(14.0))
                    .py(px(12.0))
                    .glass(t::RADIUS_LG, GlassStyle::CARD);
                if border_hi {
                    d = d.border_color(c::accent().opacity(0.38));
                }
                d.flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div()
                                            .size(px(22.0))
                                            .rounded(px(6.0))
                                            .bg(ic_col.opacity(0.14))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(ic, 12.0, ic_col)),
                                    )
                                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title)),
                            )
                            .when(pips, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(2.5))
                                        .child(div().size(px(5.0)).rounded(px(1.5)).bg(c::online()))
                                        .child(div().size(px(5.0)).rounded(px(1.5)).bg(c::online()))
                                        .child(div().size(px(5.0)).rounded(px(1.5)).bg(c::online().opacity(0.45))),
                                )
                            }),
                    )
                    .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(mono_sub))
            };

            let stage_arrow = || {
                div()
                    .w(px(28.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().h(px(1.0)).bg(c::border_strong().opacity(0.6)))
                    .child(div().ml(px(-4.0)).child(icon(IconName::ChevronRight, 12.0, c::muted())))
            };

            let pipeline_row = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(stage_node(IconName::Globe, c::online(), false, "域名与 HTTPS", "OpenResty / ACME 自动续期", false))
                .child(stage_arrow())
                .child(stage_node(IconName::Network, c::accent(), true, "边缘网关", "127.0.0.11 DNS / 零端口冲突", false))
                .child(stage_arrow())
                .child(stage_node(IconName::Layers, c::secondary(), false, "多副本容器 0–16", "0600 机密变量 / 版本回滚", true));

            let body = div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c::text())
                        .child("部署第一个单机应用"),
                )
                .child(
                    div()
                        .max_w(px(490.0))
                        .text_center()
                        .text_size(px(t::TYPE_CONTROL))
                        .line_height(px(19.0))
                        .text_color(c::muted())
                        .child("把容器镜像、多副本扩缩容、机密环境变量与域名证书收敛在同一应用视图管理；跨页签修改先汇总计划再原子生效，随时一键回退历史快照。"),
                )
                .child(
                    div()
                        .pt(px(8.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            apps_primary_btn("apps-empty-new", IconName::Plus, "新建应用", 32.0).on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_create(window, cx);
                            })),
                        )
                        .child(
                            crate::ui::button("apps-empty-import", IconName::Download, "从现有服务迁入")
                                .h(px(32.0))
                                .px(px(13.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apps_open_import_for(None, cx);
                                })),
                        )
                        .child(
                            crate::ui::button("apps-empty-topo", IconName::Network, "查看服务拓扑")
                                .h(px(32.0))
                                .px(px(13.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.page = Page::Topology;
                                    cx.notify();
                                })),
                        ),
                );

            let stage_col = div()
                .w_full()
                .max_w(px(720.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(28.0))
                .child(pipeline_row)
                .child(body)
                .children(self.apps_empty_edge_bar(cx));

            let empty_wrap = div()
                .w_full()
                .flex_1()
                .pt(px(64.0))
                .pb(px(40.0))
                .flex()
                .flex_col()
                .items_center()
                .child(stage_col);

            return col.child(empty_wrap).into_any_element();
        }

        if let Some(banner) = self.apps_edge_banner(cx) {
            col = col.child(banner);
        }

        const APP_CARD_MIN_W: f32 = 350.0;
        const APP_CARD_GAP: f32 = 14.0;
        let vw = self.dock.view_w.max(720.0);
        let cols = (((vw + APP_CARD_GAP) / (APP_CARD_MIN_W + APP_CARD_GAP)).floor() as usize).max(2);

        let mut card_els: Vec<Stateful<Div>> = Vec::new();
        for (i, rec) in self.dock.apps.snap.apps.iter().enumerate() {
            let Some(spec) = &rec.spec else { continue };
            let mut desired = 0u32;
            let mut ready = 0u32;
            let mut total_cpu = 0.0f32;
            let mut total_mem = 0u64;
            let mut domains: Vec<(String, bool)> = Vec::new();
            let mut host_ports: Vec<u16> = Vec::new();

            for svc in &spec.services {
                desired += svc.replicas;
                let cts = self.apps_service_containers(&spec.id, &svc.name);
                for ct in &cts {
                    if ct.running() {
                        ready += 1;
                        if let Some(st) = self.dock.snap.stats.get(&ct.id) {
                            total_cpu += st.cpu;
                            total_mem = total_mem.saturating_add(st.mem);
                        }
                    }
                }
                if svc.host_port > 0 {
                    host_ports.push(svc.host_port);
                }
                for d in &svc.domains {
                    if !d.host.is_empty() {
                        domains.push((d.host.clone(), d.has_https()));
                    }
                }
            }

            let (st_lbl, st_col) = if desired == 0 {
                ("已停止".to_string(), c::muted())
            } else if ready >= desired {
                (format!("{ready}/{desired} 运行中"), c::online())
            } else if ready == 0 {
                (format!("0/{desired} 未就绪"), c::warn())
            } else {
                (format!("{ready}/{desired} 部分就绪"), c::warn())
            };
            let app_id = spec.id.clone();
            let edit_app_id = spec.id.clone();
            let spec_clone = spec.clone();

            // 域名 / 入口区（每行一条，呼吸感更强，图标克制不刺眼）
            let endpoint_el = if !domains.is_empty() {
                let extra = domains.len().saturating_sub(2);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .children(domains.iter().take(2).map(|(host, https)| {
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(icon(if *https { IconName::Lock } else { IconName::Globe }, 11.5, if *https { c::online().opacity(0.85) } else { c::muted() }))
                            .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(host.clone()))
                    }))
                    .when(extra > 0, |d| {
                        d.child(div().pl(px(17.5)).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("+ 另有 {extra} 个域名")))
                    })
            } else if let Some(hp) = host_ports.first() {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconName::Network, 11.5, c::muted()))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(format!(":{hp} 宿主机直通")))
            } else {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(IconName::Lock, 11.0, c::ghost()))
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child("仅内网访问"))
            };

            let svc_count = spec.services.len();
            let sub_meta = if svc_count == 1 {
                let s = &spec.services[0];
                let short_img = s.image.rsplit('/').next().unwrap_or(&s.image);
                if s.container_port > 0 {
                    format!("{short_img} · :{} · v{}", s.container_port, spec.revision)
                } else {
                    format!("{short_img} · v{}", spec.revision)
                }
            } else {
                format!("{svc_count} 个服务 · v{}", spec.revision)
            };

            // 多服务应用才展示服务子行，单服务应用避免与标题重复
            let multi_svcs = (svc_count > 1).then(|| {
                div()
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .children(spec.services.iter().take(3).map(|s| {
                        let cts = self.apps_service_containers(&spec.id, &s.name);
                        let up = cts.iter().filter(|c| c.running()).count() as u32;
                        let ok = s.replicas > 0 && up >= s.replicas;
                        let short_img = s.image.rsplit('/').next().unwrap_or(&s.image).to_string();
                        div()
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
                                    .gap(px(6.0))
                                    .child(div().size(px(5.0)).rounded_full().bg(if ok { c::online() } else { c::ghost() }))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::secondary()).child(s.name.clone())),
                            )
                            .child(div().flex_1().min_w_0().truncate().text_right().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(short_img))
                    }))
                    .when(svc_count > 3, |d| {
                        d.child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("+ 另有 {} 个服务", svc_count - 3)))
                    })
            });

            let has_zdt = spec.services.iter().any(|s| s.effective_zero_downtime());
            let stats_txt = if ready > 0 && (total_cpu > 0.0 || total_mem > 0) {
                format!("CPU {:.1}% · {}", total_cpu, docker::fmt_bytes(total_mem))
            } else {
                format!("{ready}/{desired} 副本")
            };

            let card = div()
                .id(("app-card", i))
                .flex_1()
                .min_w_0()
                .p(px(16.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .glass_hover(GlassStyle::CARD)
                .cursor_pointer()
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
                .gap(px(12.0))
                // 顶栏：应用名 + 镜像/端口副标（左），状态 + 快捷配置图标（右）
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(div().truncate().text_size(px(16.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(spec.name.clone()))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(sub_meta)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .px(px(7.0))
                                        .py(px(2.5))
                                        .rounded(px(99.0))
                                        .bg(st_col.opacity(0.12))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(div().size(px(5.5)).rounded_full().bg(st_col))
                                        .child(div().font_family(MONO).text_size(px(10.5)).text_color(st_col).child(st_lbl)),
                                )
                                .when(svc_count == 1, |d| {
                                    d.child(
                                        div()
                                            .id(("app-card-edit", i))
                                            .size(px(26.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(c::hover()))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(IconName::Settings, 13.0, c::muted()))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.apps_open_edit_svc(edit_app_id.clone(), 0, window, cx);
                                            })),
                                    )
                                }),
                        ),
                )
                .child(div().flex_1().child(endpoint_el))
                .children(multi_svcs)
                // 底部轻盈元信息行（通透无重色块分割）
                .child(
                    div()
                        .pt(px(10.0))
                        .border_t_1()
                        .border_color(c::line())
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
                                .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(stats_txt))
                                .when(has_zdt, |d| {
                                    d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(3.0)).bg(c::online_soft()).text_size(px(10.0)).text_color(c::online()).child("零中断"))
                                }),
                        )
                        .child(icon(IconName::ChevronRight, 13.0, c::ghost())),
                );
            card_els.push(card);
        }

        let mut grid = div().w_full().flex().flex_col().gap(px(APP_CARD_GAP));
        let mut it = card_els.into_iter();
        loop {
            let mut row_items: Vec<AnyElement> = Vec::with_capacity(cols);
            for _ in 0..cols {
                if let Some(c_el) = it.next() {
                    row_items.push(c_el.into_any_element());
                }
            }
            if row_items.is_empty() {
                break;
            }
            while row_items.len() < cols {
                row_items.push(div().flex_1().min_w_0().into_any_element());
            }
            grid = grid.child(div().w_full().flex().flex_row().items_stretch().gap(px(APP_CARD_GAP)).children(row_items));
        }

        col.child(grid).into_any_element()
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

        let mut total_desired = 0u32;
        let mut total_ready = 0u32;
        for s in &draft.services {
            total_desired += s.replicas;
            total_ready += self.apps_service_containers(&draft.id, &s.name).iter().filter(|c| c.running()).count() as u32;
        }
        let (app_st_lbl, app_st_fg, app_st_bg) = if total_desired == 0 {
            ("已停止".to_string(), c::muted(), c::idle_soft())
        } else if total_ready >= total_desired {
            (format!("{total_ready}/{total_desired} 运行中"), c::online(), c::online_soft())
        } else {
            (format!("{total_ready}/{total_desired} 部分就绪"), c::warn(), c::warn_soft())
        };

        let fills_h = self.dock.apps.tab == AppTab::Logs;
        let mut root = div()
            .flex_1()
            .min_w_0()
            .pt(px(16.0))
            .when(fills_h, |d| d.h_full().min_h_0().pb(px(16.0)))
            .when(!fills_h, |d| d.pb(px(28.0)))
            .flex()
            .flex_col()
            .gap(px(14.0));
        if let Some(banner) = self.apps_edge_banner(cx) {
            root = root.child(banner);
        }

        // 1. 极简无框面包屑工作台顶栏（彻底去除盒套盒，单服务不占多余切换行）
        let del_id = draft.id.clone();
        let del_name = draft.name.clone();
        let edit_app_id = draft.id.clone();
        let import_into_id = draft.id.clone();

        let header_bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("app-back")
                            .h(px(28.0))
                            .px(px(8.0))
                            .rounded(px(t::RADIUS_SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(t::TYPE_CONTROL))
                            .text_color(c::muted())
                            .child(icon(IconName::ChevronLeft, 14.0, c::muted()))
                            .child("应用")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.open_app = None;
                                this.dock.apps.draft = None;
                                this.dock.apps.form_synced_for = None;
                                this.dock.apps.review_open = false;
                                cx.notify();
                            })),
                    )
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child("/"))
                    .child(div().text_size(px(18.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(draft.name.clone()))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(format!("v{}", draft.revision)))
                    .child(
                        div()
                            .ml(px(4.0))
                            .px(px(8.0))
                            .py(px(2.5))
                            .rounded(px(99.0))
                            .bg(app_st_bg)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(div().size(px(5.5)).rounded_full().bg(app_st_fg))
                            .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(app_st_fg).child(app_st_lbl)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        crate::ui::button("app-edit-cfg", IconName::Settings, "编辑配置")
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_edit_svc(edit_app_id.clone(), svc_idx, window, cx);
                            })),
                    )
                    .child(
                        crate::ui::button("app-imp-svc", IconName::Download, "迁入服务")
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apps_open_import_into(import_into_id.clone(), cx);
                            })),
                    )
                    .child(
                        crate::ui::button("app-add-svc", IconName::Plus, "添加服务")
                            .h(px(30.0))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_add_svc(window, cx);
                            })),
                    )
                    .child(super::syspages::tip(
                        div()
                            .id("app-copy-diag")
                            .size(px(30.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(c::border())
                            .bg(c::field())
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()).border_color(c::border_strong()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::Copy, 13.0, c::secondary()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(draft) = this.dock.apps.draft.clone() else { return };
                                let svc_idx = this.dock.apps.active_svc.min(draft.services.len().saturating_sub(1));
                                let Some(svc) = draft.services.get(svc_idx) else { return };
                                let cts = this.apps_service_containers(&draft.id, &svc.name);
                                let up = cts.iter().filter(|c| c.running()).count();
                                let rep_text = format!("{up}/{} 运行中", svc.replicas);
                                let report = this.diag_report();
                                let ct_names: Vec<&str> = cts.iter().map(|c| c.name.as_str()).collect();
                                let svc_key = format!("{}/{}", draft.id, svc.name);
                                let rel: Vec<&crate::diagnose::DiagItem> = report
                                    .items
                                    .iter()
                                    .filter(|i| i.target == svc_key || ct_names.iter().any(|n| *n == i.target))
                                    .collect();
                                let env_keys: Vec<String> = svc.env.iter().map(|e| e.key.clone()).collect();
                                let md = crate::diagnose::format_service_markdown(
                                    &this.node().name,
                                    &format!("{} / {}", draft.name, svc.name),
                                    &svc.image,
                                    &rep_text,
                                    &rel,
                                    &env_keys,
                                    &this.dock.apps.log_text,
                                );
                                cx.write_to_clipboard(ClipboardItem::new_string(md));
                                this.dock.notice = Some(("已复制服务脱敏诊断包（Markdown）".into(), Instant::now()));
                                cx.notify();
                            })),
                        "复制脱敏诊断包",
                    ))
                    .child(super::syspages::tip(
                        div()
                            .id("app-del")
                            .size(px(30.0))
                            .rounded(px(t::RADIUS_SM))
                            .border_1()
                            .border_color(c::border())
                            .bg(c::field())
                            .cursor_pointer()
                            .hover(|s| s.bg(c::danger().opacity(0.12)).border_color(c::danger().opacity(0.45)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::Trash, 13.0, c::danger()))
                            .on_click(cx.listener(move |this, _, _, cx| {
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
                        "删除应用",
                    )),
            );
        root = root.child(header_bar);

        // 2. 标准下划线二级导航 Tab（与容器、数据库、网站模块完全统一）
        let rev_count = orig_rec.map(|r| r.revisions.len()).unwrap_or(0);
        let tabs = AppTab::ALL.iter().enumerate().map(|(i, (tb, label, _ic))| {
            let active = self.dock.apps.tab == *tb;
            let count = match tb {
                AppTab::Networking => (!svc.domains.is_empty()).then_some(svc.domains.len()),
                AppTab::Env => (!svc.env.is_empty()).then_some(svc.env.len()),
                AppTab::Deployments => (rev_count > 0).then_some(rev_count),
                _ => None,
            };
            crate::ui::page_tab(("app-tab", i), *label, count, active).on_click(cx.listener(move |this, _, _, cx| {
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
        });
        let tabs_row = crate::ui::page_tabs_row(tabs.collect::<Vec<_>>());

        // 3. Tab 主体内容（多服务时左侧提供清晰的服务列表栏，单服务保持极简全宽）
        let tab_body = match self.dock.apps.tab {
            AppTab::Overview => self.apps_tab_overview(&draft, svc_idx, svc, cx),
            AppTab::Logs => self.apps_tab_logs(&draft, svc, cx),
            AppTab::Deployments => self.apps_tab_deployments(orig_rec, cx),
            _ => self.apps_tab_overview(&draft, svc_idx, svc, cx),
        };

        if draft.services.len() > 1 {
            let mut svc_nav = div()
                .w(px(210.0))
                .flex_shrink_0()
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(12.0))
                        .h(px(36.0))
                        .border_b_1()
                        .border_color(c::line())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::SEMIBOLD).text_color(c::muted()).child("服务列表"))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("{}", draft.services.len()))),
                );
            let svcs_total = draft.services.len();
            for (i, s) in draft.services.iter().enumerate() {
                let active = i == svc_idx;
                let cts = self.apps_service_containers(&draft.id, &s.name);
                let up = cts.iter().filter(|c| c.running()).count() as u32;
                let dot_col = if s.replicas == 0 {
                    c::ghost()
                } else if up >= s.replicas {
                    c::online()
                } else {
                    c::warn()
                };
                let short_img = s.image.rsplit('/').next().unwrap_or(&s.image).to_string();
                let edit_id_side = draft.id.clone();
                svc_nav = svc_nav.child(
                    div()
                        .id(("app-svc-pill", i))
                        .px(px(12.0))
                        .py(px(9.0))
                        .when(i + 1 < svcs_total, |d| d.border_b_1().border_color(c::line().opacity(0.6)))
                        .bg(if active { c::seg_active().opacity(0.85) } else { c::bg().opacity(0.0) })
                        .cursor_pointer()
                        .hover(|st| if active { st } else { st.bg(c::hover().opacity(0.5)) })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.apps_flush_svc_inputs(cx);
                            this.dock.apps.active_svc = i;
                            this.dock.apps.form_synced_for = None;
                            if this.dock.apps.tab == AppTab::Logs
                                && let Some(d) = this.dock.apps.draft.clone()
                                && let Some(sv) = d.services.get(i)
                            {
                                let cts = this.apps_service_containers(&d.id, &sv.name);
                                if let Some(first) = cts.first() {
                                    this.apps_fetch_logs(first.name.clone(), cx);
                                }
                            }
                            cx.notify();
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(div().size(px(6.0)).rounded_full().bg(dot_col))
                                        .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }).text_color(if active { c::text() } else { c::secondary() }).child(s.name.clone())),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(div().font_family(MONO).text_size(px(10.5)).text_color(if active { c::secondary() } else { c::ghost() }).child(format!("{up}/{}", s.replicas)))
                                        .child(
                                            div()
                                                .id(("app-svc-side-edit", i))
                                                .size(px(20.0))
                                                .rounded(px(t::RADIUS_XS))
                                                .hover(|st| st.bg(c::hover()))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(icon(IconName::Settings, 11.0, c::muted()))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.apps_open_edit_svc(edit_id_side.clone(), i, window, cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(div().pl(px(12.0)).truncate().font_family(MONO).text_size(px(10.5)).text_color(c::ghost()).child(short_img)),
                );
            }

            let right_pane = div()
                .flex_1()
                .min_w_0()
                .when(fills_h, |d| d.h_full().min_h_0())
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(tabs_row)
                .child(tab_body);

            root = root.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(fills_h, |d| d.min_h_0())
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(14.0))
                    .child(svc_nav)
                    .child(right_pane),
            );
        } else {
            root = root.child(tabs_row).child(tab_body);
        }

        // 4. 底部不透明悬浮 DraftBar（跨 Tab 统一审阅变更）
        if !plan.is_empty() {
            let orig_opt = orig_spec.cloned();
            let draft_bar = div()
                .mt(px(4.0))
                .px(px(16.0))
                .py(px(11.0))
                .rounded(px(t::RADIUS_LG))
                .border_1()
                .border_color(c::accent().opacity(0.55))
                .bg(c::dialog())
                .shadow_lg()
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
                        .child(div().size(px(7.0)).rounded_full().bg(c::accent()))
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("有 {} 项未部署的更改", plan.changes.len())))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if plan.reload_nginx { "将同步热重载 OpenResty 路由" } else { "仅更新容器服务配置" })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            crate::ui::button("app-draft-discard", IconName::X, "放弃")
                                .h(px(32.0))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.apps.draft = orig_opt.clone();
                                    this.dock.apps.form_synced_for = None;
                                    this.dock.apps.review_open = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            apps_primary_btn("app-draft-review", IconName::Check, if busy { "部署中…" } else { "审阅并应用" }, 32.0)
                                .when(busy, |d| d.opacity(0.6))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !busy {
                                        this.apps_flush_svc_inputs(cx);
                                        this.dock.apps.review_open = true;
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            root = root.child(draft_bar);
        }

        root.into_any_element()
    }

    fn apps_tab_overview(&self, spec: &AppSpec, _svc_idx: usize, svc: &AppService, cx: &mut Context<Self>) -> Div {
        let cts = self.apps_service_containers(&spec.id, &svc.name);
        let ready = cts.iter().filter(|c| c.running()).count();
        let (mut svc_cpu, mut svc_mem) = (0.0f32, 0u64);
        for ct in &cts {
            if ct.running()
                && let Some(st) = self.dock.snap.stats.get(&ct.id)
            {
                svc_cpu += st.cpu;
                svc_mem = svc_mem.saturating_add(st.mem);
            }
        }

        // 通透玻璃卡片底座（保留底层点阵质感）
        let panel = || {
            div()
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .overflow_hidden()
                .flex()
                .flex_col()
        };

        let panel_head = |title: &'static str, right: Option<AnyElement>| {
            div()
                .px(px(16.0))
                .h(px(38.0))
                .border_b_1()
                .border_color(c::line())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(title))
                .when_some(right, |d, r| d.child(r))
        };

        let inst_act = |id: (&'static str, usize), ic: IconName, label: &'static str| {
            div()
                .id(id)
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(t::RADIUS_XS))
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()).text_color(c::text()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.5))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::secondary())
                .child(icon(ic, 12.0, c::muted()))
                .child(label)
        };

        // ======================== 左主栏（实时运行、访问入口、存储与环境变量） ========================
        let mut left_col = div().flex_1().min_w(px(440.0)).flex().flex_col().gap(px(14.0));

        // 1. 运行实例（最核心的实时状态与操作置顶）
        let (rep_col, rep_bg) = if svc.replicas == 0 {
            (c::muted(), c::idle_soft())
        } else if ready >= svc.replicas as usize {
            (c::online(), c::online_soft())
        } else {
            (c::warn(), c::warn_soft())
        };
        let deploy_mode = if svc.effective_zero_downtime() {
            "零中断升级"
        } else if svc.has_writable_mounts() {
            "可写挂载 · 停旧启新"
        } else {
            "常规升级"
        };
        let rep_head_right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(deploy_mode))
            .child(
                div()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(99.0))
                    .bg(rep_bg)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(div().size(px(5.0)).rounded_full().bg(rep_col))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(rep_col).child(format!("{ready}/{}", svc.replicas))),
            )
            .into_any_element();

        let mut inst_card = panel().child(panel_head("运行实例", Some(rep_head_right)));
        if cts.is_empty() {
            inst_card = inst_card.child(
                div()
                    .px(px(16.0))
                    .py(px(26.0))
                    .text_center()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::muted())
                    .child("当前没有运行中的副本容器（若刚修改配置，请点击底部「审阅并应用」下发部署）"),
            );
        } else {
            let total = cts.len();
            for (i, ct) in cts.into_iter().enumerate() {
                let st = self.dock.snap.stats.get(&ct.id).copied().unwrap_or_default();
                let cname = ct.name.clone();
                let (cn1, cn2, cn3, cn4) = (cname.clone(), cname.clone(), cname.clone(), cname.clone());
                let up = ct.running();
                inst_card = inst_card.child(
                    div()
                        .id(("app-rep", i))
                        .px(px(16.0))
                        .py(px(12.0))
                        .when(i + 1 < total, |d| d.border_b_1().border_color(c::line()))
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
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
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(div().size(px(7.0)).rounded_full().bg(if up { c::online() } else { c::danger() }))
                                        .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(cname)),
                                )
                                .child(
                                    div()
                                        .pl(px(15.0))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::muted())
                                        .child(div().truncate().child(ct.status.clone()))
                                        .when(up, |d| {
                                            d.child(div().text_color(c::ghost()).child("·"))
                                                .child(div().font_family(MONO).text_color(c::secondary()).child(format!("CPU {:.1}%", st.cpu)))
                                                .child(div().text_color(c::ghost()).child("·"))
                                                .child(div().font_family(MONO).text_color(c::secondary()).child(format!("内存 {}", docker::fmt_bytes(st.mem))))
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(2.0))
                                .child(
                                    inst_act(("app-rep-log", i), IconName::ScrollText, "日志").on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock.apps.tab = AppTab::Logs;
                                        this.apps_fetch_logs(cn2.clone(), cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-term", i), IconName::SquareTerminal, "终端").on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn3.clone(), up, super::ctpanel::CtTab::Term, window, cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-file", i), IconName::Folder, "文件").on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn1.clone(), up, super::ctpanel::CtTab::Files, window, cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-rst", i), IconName::RotateCw, "重启").on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock_act(crate::docker::Action::Restart(cn4.clone()), cx);
                                    })),
                                ),
                        ),
                );
            }
        }
        left_col = left_col.child(inst_card);

        // 2. 访问入口（域名与端口）
        let ep_summary = if !svc.domains.is_empty() {
            format!("{} 个域名 · :{}", svc.domains.len(), svc.container_port)
        } else if svc.host_port > 0 {
            format!("宿主机 :{} → :{}", svc.host_port, svc.container_port)
        } else if svc.container_port > 0 {
            format!("仅内网 · :{}", svc.container_port)
        } else {
            "无暴露端口".to_string()
        };
        let mut ep_card = panel().child(panel_head(
            "访问入口",
            Some(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(ep_summary).into_any_element()),
        ));
        if !svc.domains.is_empty() {
            let dlen = svc.domains.len();
            for (di, d) in svc.domains.iter().enumerate() {
                let https = d.has_https();
                let url = format!("{}://{}", if https { "https" } else { "http" }, d.host);
                let url_copy = url.clone();
                let cert_lbl = if d.auto_cert {
                    "ACME 自动".to_string()
                } else if !d.cert.is_empty() {
                    d.cert.clone()
                } else {
                    "仅 HTTP".to_string()
                };
                ep_card = ep_card.child(
                    div()
                        .px(px(16.0))
                        .py(px(10.0))
                        .when(di + 1 < dlen, |el| el.border_b_1().border_color(c::line()))
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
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
                                .child(icon(if https { IconName::Lock } else { IconName::Globe }, 13.0, if https { c::online() } else { c::muted() }))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(d.host.clone())),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded(px(t::RADIUS_XS))
                                        .bg(c::field())
                                        .font_family(MONO)
                                        .text_size(px(10.5))
                                        .text_color(c::muted())
                                        .child(cert_lbl),
                                )
                                .child(super::syspages::tip(
                                    super::dockerpages::icon_btn(("app-ov-dom-copy", di), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(url_copy.clone()));
                                        this.dock.notice = Some((format!("已复制 {url_copy}").into(), Instant::now()));
                                        cx.notify();
                                    })),
                                    "复制访问地址",
                                )),
                        ),
                );
            }
        } else if svc.host_port > 0 {
            ep_card = ep_card.child(
                div()
                    .px(px(16.0))
                    .py(px(11.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child("宿主机直通映射"))
                    .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(format!(":{} → :{}", svc.host_port, svc.container_port))),
            );
        } else {
            ep_card = ep_card.child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child("未绑定公网域名或宿主机端口，仅在应用内网可访问"),
            );
        }
        left_col = left_col.child(ep_card);

        // 3. 存储挂载与环境变量（紧凑平铺）
        let mut data_card = panel().child(panel_head(
            "存储与环境变量",
            Some(
                div()
                    .font_family(MONO)
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::ghost())
                    .child(format!("{} 个挂载 · {} 项环境变量", svc.mounts.len(), svc.env.len()))
                    .into_any_element(),
            ),
        ));
        if !svc.mounts.is_empty() {
            for m in &svc.mounts {
                let (rw_txt, rw_col, rw_bg) = if m.read_only {
                    ("ro", c::online(), c::online_soft())
                } else {
                    ("rw", c::warn(), c::warn_soft())
                };
                data_card = data_card.child(
                    div()
                        .px(px(16.0))
                        .py(px(9.5))
                        .border_b_1()
                        .border_color(c::line())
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
                                .child(icon(IconName::HardDrive, 12.5, c::muted()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::secondary())
                                        .child(format!("{} → {}", m.source, m.target)),
                                ),
                        )
                        .child(div().px(px(6.0)).py(px(1.5)).rounded(px(t::RADIUS_XS)).bg(rw_bg).font_family(MONO).text_size(px(10.0)).text_color(rw_col).child(rw_txt)),
                );
            }
        }
        if !svc.env.is_empty() {
            data_card = data_card.child(
                div()
                    .px(px(16.0))
                    .py(px(11.0))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .children(svc.env.iter().take(12).map(|e| {
                        div()
                            .px(px(7.0))
                            .py(px(2.5))
                            .rounded(px(t::RADIUS_XS))
                            .bg(c::field())
                            .font_family(MONO)
                            .text_size(px(11.0))
                            .text_color(c::secondary())
                            .child(e.key.clone())
                    }))
                    .when(svc.env.len() > 12, |d| {
                        d.child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("+{} 项", svc.env.len() - 12)))
                    }),
            );
        } else if svc.mounts.is_empty() {
            data_card = data_card.child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child("暂无持久化挂载目录与自定义环境变量"),
            );
        }
        left_col = left_col.child(data_card);

        // ======================== 右侧规格侧栏（资源配额 + 服务规格，Linear Inspector 风格） ========================
        let cpu_pct = svc.cpu_limit.filter(|&l| l > 0.0).map(|l| ((svc_cpu / ((l as f32) * 100.0)) * 100.0).clamp(0.0, 100.0)).unwrap_or(0.0);
        let mem_pct = svc.memory_mb.filter(|&l| l > 0).map(|l| ((svc_mem as f32 / (l as f32 * 1024.0 * 1024.0)) * 100.0).clamp(0.0, 100.0)).unwrap_or(0.0);

        let meter_row = |label: &'static str, val: String, limit: String, pct: f32, bar_col: Rgba| {
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(label))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .gap(px(4.0))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(val))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(limit)),
                        ),
                )
                .child(
                    div()
                        .h(px(3.5))
                        .w_full()
                        .rounded(px(99.0))
                        .bg(c::field())
                        .overflow_hidden()
                        .child(div().h_full().w(relative((pct / 100.0).max(if pct > 0.0 { 0.03 } else { 0.0 }))).rounded(px(99.0)).bg(bar_col)),
                )
        };

        let img_copy = svc.image.clone();
        let dns_val = if svc.container_port > 0 {
            format!("{}:{}", svc.edge_alias(&spec.id), svc.container_port)
        } else {
            svc.edge_alias(&spec.id)
        };
        let dns_copy = dns_val.clone();

        let hc_txt = match svc.health.kind {
            HealthKind::None => "跟随镜像内置（如有）".to_string(),
            HealthKind::Disabled => "不启用（--no-healthcheck）".to_string(),
            HealthKind::Http => format!("HTTP GET {}", svc.health.target),
            HealthKind::Tcp => format!("TCP :{}", if svc.health.port > 0 { svc.health.port } else { svc.container_port }),
            HealthKind::Cmd => svc.health.target.clone(),
        };
        let au_txt = if svc.auto_update.enabled {
            match svc.auto_update.schedule {
                UpdateSchedule::Daily { hour, minute } => format!("每日 {hour:02}:{minute:02}"),
                UpdateSchedule::EveryHours(n) => format!("每 {n} 小时"),
                UpdateSchedule::EveryMinutes(n) => format!("每 {n} 分钟"),
            }
        } else {
            "未开启".to_string()
        };

        let spec_kv = |k: &'static str, v: String, mono: bool| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(div().flex_shrink_0().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(k))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_right()
                        .when(mono, |d| d.font_family(MONO))
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::text())
                        .child(v),
                )
        };

        let mut inspector = panel()
            .w(px(330.0))
            .flex_shrink_0()
            .child(panel_head("资源与规格", None))
            // 资源配额区
            .child(
                div()
                    .px(px(16.0))
                    .py(px(13.0))
                    .border_b_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(meter_row(
                        "CPU",
                        if ready > 0 { format!("{svc_cpu:.1}%") } else { "—".into() },
                        svc.cpu_limit.map(|v| format!("/ {v:.2} 核")).unwrap_or_else(|| "/ 不限".into()),
                        cpu_pct,
                        c::cpu(),
                    ))
                    .child(meter_row(
                        "内存",
                        if ready > 0 { docker::fmt_bytes(svc_mem) } else { "—".into() },
                        svc.memory_mb.map(|v| format!("/ {v} MB")).unwrap_or_else(|| "/ 不限".into()),
                        mem_pct,
                        c::mem(),
                    )),
            )
            // 镜像与内网地址（堆叠式展示 + 一键复制，避免长镜像名挤占左侧标签）
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child("容器镜像"))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(svc.image.clone()))
                                    .child(super::syspages::tip(
                                        super::dockerpages::icon_btn(("app-ov-img-copy", 0), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(img_copy.clone()));
                                            this.dock.notice = Some(("已复制镜像地址".into(), Instant::now()));
                                            cx.notify();
                                        })),
                                        "复制镜像地址",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child("边缘内网地址"))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(dns_val))
                                    .child(super::syspages::tip(
                                        super::dockerpages::icon_btn(("app-ov-dns-copy", 0), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(dns_copy.clone()));
                                            this.dock.notice = Some(("已复制内网地址".into(), Instant::now()));
                                            cx.notify();
                                        })),
                                        "复制内网地址",
                                    )),
                            ),
                    ),
            )
            // 运行策略元数据
            .child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(9.0))
                    .child(spec_kv("重启策略", svc.restart_policy.clone(), true))
                    .child(spec_kv("健康检查", hc_txt, false))
                    .child(spec_kv("自动更新", au_txt, false)),
            );

        if !svc.extra_networks.is_empty() {
            inspector = inspector.child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child("附加网络"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(5.0))
                            .children(svc.extra_networks.iter().map(|n| {
                                div()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(t::RADIUS_XS))
                                    .bg(c::field())
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::secondary())
                                    .child(n.clone())
                            })),
                    ),
            );
        }

        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(14.0))
            .child(left_col)
            .child(inspector)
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

        let tool_btn = |id: &'static str, ic: IconName, label: &'static str| {
            div()
                .id(id)
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(t::RADIUS_XS))
                .cursor_pointer()
                .hover(|s| s.bg(c::hover()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::secondary())
                .child(icon(ic, 12.5, c::muted()))
                .child(label)
        };

        // 1. 融合式控制台顶栏（左侧副本标签 + 右侧轻量工具组）
        let mut head = div()
            .px(px(12.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(c::line())
            .bg(c::drawer())
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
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
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(t::RADIUS_XS))
                            .bg(if active { c::accent_soft() } else { c::bg().opacity(0.0) })
                            .border_1()
                            .border_color(if active { c::accent().opacity(0.45) } else { c::bg().opacity(0.0) })
                            .cursor_pointer()
                            .hover(|s| if active { s } else { s.bg(c::hover()) })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apps_fetch_logs(target.clone(), cx);
                            }))
                            .child(div().size(px(5.5)).rounded_full().bg(if up { c::online() } else { c::danger() }))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(if active { c::text() } else { c::muted() }).child(cname))
                    })),
            );

        if let Some(cname) = cur_name.clone() {
            let (c_ref, c_term, c_file, c_live) = (cname.clone(), cname.clone(), cname.clone(), cname.clone());
            let loading = self.dock.apps.log_loading;
            head = head.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(tool_btn("app-log-refresh", IconName::RefreshCw, if loading { "刷新中…" } else { "刷新" }).on_click(cx.listener(move |this, _, _, cx| {
                        this.apps_fetch_logs(c_ref.clone(), cx);
                    })))
                    .child(tool_btn("app-log-live", IconName::ScrollText, "实时流").on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_live.clone(), cur_up, super::ctpanel::CtTab::Logs, window, cx);
                    })))
                    .child(tool_btn("app-log-file", IconName::Folder, "文件").on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_file.clone(), cur_up, super::ctpanel::CtTab::Files, window, cx);
                    })))
                    .child(tool_btn("app-log-term", IconName::SquareTerminal, "终端").on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_term.clone(), cur_up, super::ctpanel::CtTab::Term, window, cx);
                    }))),
            );
        }

        // 2. 带行号与语义着色的终端日志正文区
        let raw_lines: Vec<&str> = self.dock.apps.log_text.lines().collect();
        let line_count = raw_lines.len();
        let body = if cts.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child("当前服务还没有运行中的副本容器")
                .into_any_element()
        } else if self.dock.apps.log_loading && self.dock.apps.log_text.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child(crate::ui::dot_spinner(("app-log-spin", 0), c::accent()))
                .child("正在拉取最近 200 行容器日志…")
                .into_any_element()
        } else if raw_lines.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::ghost())
                .child("暂无日志输出")
                .into_any_element()
        } else {
            div()
                .id("app-log-box")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .py(px(8.0))
                .bg(c::sunken().opacity(0.85))
                .flex()
                .flex_col()
                .children(raw_lines.into_iter().enumerate().map(|(li, raw)| {
                    // 分离 Docker RFC3339 时间戳前缀，使其弱化显示；按日志级别着色正文
                    let (ts_part, msg_part) = if let Some((head_tok, rest)) = raw.split_once(' ')
                        && head_tok.len() >= 20
                        && head_tok.contains('T')
                        && head_tok.ends_with('Z')
                    {
                        let short_ts = head_tok.get(11..19).unwrap_or(head_tok);
                        (Some(short_ts.to_string()), rest.to_string())
                    } else {
                        (None, raw.to_string())
                    };
                    let upper = msg_part.to_ascii_uppercase();
                    let (row_bg, msg_col) = if upper.contains("ERROR") || upper.contains("FATAL") || upper.contains("PANIC") {
                        (c::danger().opacity(0.08), c::danger())
                    } else if upper.contains("WARN") {
                        (c::warn_soft().opacity(0.28), c::warn())
                    } else if upper.contains("INFO") {
                        (c::bg().opacity(0.0), c::text())
                    } else {
                        (c::bg().opacity(0.0), c::secondary())
                    };
                    div()
                        .px(px(12.0))
                        .py(px(1.5))
                        .bg(row_bg)
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(10.0))
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .line_height(px(18.0))
                        .child(
                            div()
                                .w(px(28.0))
                                .flex_shrink_0()
                                .text_right()
                                .text_color(c::ghost().opacity(0.65))
                                .child(format!("{}", li + 1)),
                        )
                        .when_some(ts_part, |d, ts| {
                            d.child(div().flex_shrink_0().text_color(c::ghost()).child(ts))
                        })
                        .child(div().flex_1().min_w_0().text_color(msg_col).child(msg_part))
                }))
                .into_any_element()
        };

        // 3. 极细底部状态脚栏（容器名 · 行数 · 一键复制日志）
        let copy_log_txt = self.dock.apps.log_text.clone();
        let foot = div()
            .px(px(12.0))
            .h(px(28.0))
            .border_t_1()
            .border_color(c::line())
            .bg(c::drawer())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .text_size(px(t::TYPE_MICRO))
            .text_color(c::ghost())
            .child(
                div()
                    .font_family(MONO)
                    .child(format!(
                        "{} · {} 行",
                        cur_name.as_deref().unwrap_or("无实例"),
                        line_count,
                    )),
            )
            .when(!copy_log_txt.trim().is_empty(), |d| {
                d.child(
                    div()
                        .id("app-log-copy")
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(t::RADIUS_XS))
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()).text_color(c::text()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(icon(IconName::Copy, 11.0, c::muted()))
                        .child("复制日志")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_log_txt.clone()));
                            this.dock.notice = Some(("已复制当前容器日志".into(), Instant::now()));
                            cx.notify();
                        })),
                )
            });

        div()
            .flex_1()
            .min_h_0()
            .rounded(px(t::RADIUS_LG))
            .border_1()
            .border_color(c::border())
            .bg(c::dialog())
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(head)
            .child(body)
            .child(foot)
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
                .p(px(15.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .flex()
                .flex_col()
                .gap(px(10.0))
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
            .p(px(15.0))
            .glass(t::RADIUS_LG, GlassStyle::CARD)
            .flex()
            .flex_col()
            .gap(px(10.0))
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
            .p(px(15.0))
            .glass(t::RADIUS_LG, GlassStyle::CARD)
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
                    .h(px(28.0))
                    .px(px(11.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(t::TYPE_CONTROL))
                    .when(active, |d| d.glass(t::RADIUS_MD, GlassStyle::CONTROL).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                    .when(!active, |d| {
                        d.rounded(px(t::RADIUS_MD))
                            .border_1()
                            .border_color(c::field_border())
                            .bg(c::dialog().opacity(0.65))
                            .text_color(c::muted())
                            .hover(|s| s.bg(c::hover()).text_color(c::secondary()))
                    })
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
                .p(px(16.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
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
                        .text_size(px(14.0))
                        .text_color(if svc.replicas >= if svc.has_writable_mounts() || svc.host_port > 0 { 1 } else { MAX_REPLICAS } {
                            c::ghost()
                        } else {
                            c::secondary()
                        })
                        .when(svc.replicas < if svc.has_writable_mounts() || svc.host_port > 0 { 1 } else { MAX_REPLICAS }, |d| {
                            d.cursor_pointer().hover(|s| s.bg(c::hover()))
                        })
                        .child("+")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                let limit = if s.has_writable_mounts() || s.host_port > 0 { 1 } else { MAX_REPLICAS };
                                s.replicas = (s.replicas + 1).min(limit);
                                cx.notify();
                            }
                        })),
                );
            let rep_hint = if svc.has_writable_mounts() {
                "已挂载可写存储，仅支持单副本（0 停止 / 1 运行）".to_string()
            } else if svc.host_port > 0 {
                "已启用 IP+端口直通，仅支持单副本（0 停止 / 1 运行）".to_string()
            } else {
                format!("0 停止，最多 {MAX_REPLICAS} 副本")
            };
            let rep_ctrl = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(stepper)
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(if svc.has_writable_mounts() || svc.host_port > 0 { c::warn() } else { c::muted() }).child(rep_hint));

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
                .p(px(16.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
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
                let modes = [
                    crate::ui::MenuItem::new("每天定时"),
                    crate::ui::MenuItem::new("每 N 小时"),
                    crate::ui::MenuItem::new("每 N 分钟"),
                ];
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
            if svc.replicas == 1 {
                let has_rw_mount = svc.has_writable_mounts();
                let zd_blocked = svc.host_port > 0 || has_rw_mount;
                let zd_hint = if has_rw_mount {
                    "当前挂载了可写存储卷，类似 K8s RWO 卷无法双副本并行写入；移除可写挂载或改为只读后即可开启零中断升级"
                } else if svc.host_port > 0 {
                    "当前启用了宿主机端口映射，无法双副本并行；清空宿主机端口改用域名访问后即可生效"
                } else if matches!(svc.health.kind, HealthKind::None | HealthKind::Disabled) {
                    "更新或重新部署时先启动新副本，确认稳定运行后再接入流量并平滑停止旧副本（建议同时配置健康检查）"
                } else {
                    "更新或重新部署时先启动新副本，待健康检查通过后再接入 otter-edge 流量并平滑停止旧副本"
                };
                if zd_blocked {
                    card = card.child(disabled_form_check("零中断无缝升级（先启新副本）", "不可用", zd_hint));
                } else {
                    card = card.child(
                        form_check("app-au-zd", au.zero_downtime, "零中断无缝升级（先启新副本）", zd_hint).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                s.auto_update.zero_downtime = !s.auto_update.zero_downtime;
                                cx.notify();
                            }
                        })),
                    );
                }
                if au.zero_downtime && zd_blocked {
                    let warn_msg = if has_rw_mount {
                        "检测到可写存储挂载：实际更新时将自动降级为常规停旧启新，避免双实例并发写入锁冲突"
                    } else {
                        "检测到宿主机端口映射：实际更新时将自动降级为常规停旧启新；改用域名访问即可零中断切流"
                    };
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::warn_soft())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::warn())
                            .child(warn_msg),
                    );
                }
            }
            col = col.child(card);
        }

        // ---- 分区 3：健康检查 ----
        if show(SettingsPart::Health) {
            let hc = &svc.health;
            let kinds = [HealthKind::None, HealthKind::Disabled, HealthKind::Http, HealthKind::Tcp, HealthKind::Cmd];
            let k_idx = kinds.iter().position(|k| *k == hc.kind).unwrap_or(0);
            let k_items: Vec<MenuItem> = kinds
                .iter()
                .map(|k| {
                    let lbl = match k {
                        HealthKind::None => "跟随镜像内置（如有）",
                        HealthKind::Disabled => "不启用（禁用健康检查）",
                        other => other.label(),
                    };
                    MenuItem::new(lbl)
                })
                .collect();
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
                            s.health.kind = kinds[i.min(kinds.len() - 1)];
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
                .p(px(16.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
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
                        .when(matches!(hc.kind, HealthKind::None | HealthKind::Disabled) && preset_port > 0, |d| {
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

            if hc.kind == HealthKind::None {
                card = card.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.0))
                        .child(icon(IconName::Activity, 13.0, c::online()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::muted())
                                .child("沿用镜像 Dockerfile 内置的 HEALTHCHECK（如有），不额外覆盖；迁入与升级时自动等待 healthy，未内置则按进程存活判断。"),
                        ),
                );
            } else if hc.kind == HealthKind::Disabled {
                card = card.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.0))
                        .child(icon(IconName::Activity, 13.0, c::muted()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::muted())
                                .child("不启用健康检查（启动容器时传入 --no-healthcheck，禁用镜像内置探针）；部署与升级时仅按容器进程存活判断。"),
                        ),
                );
            } else {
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
                .p(px(16.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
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
                .p(px(15.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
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
            .p(px(15.0))
            .glass(t::RADIUS_LG, GlassStyle::CARD)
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
            .p(px(15.0))
            .glass(t::RADIUS_LG, GlassStyle::CARD)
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
        let revs = rec.map(|r| r.revisions.as_slice()).unwrap_or(&[]);
        if revs.is_empty() {
            return div()
                .p(px(24.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .text_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child("暂无历史版本快照");
        }
        let cur_rev = rec.and_then(|r| r.spec.as_ref()).map(|s| s.revision).unwrap_or(0);
        let mut list = div()
            .rounded(px(t::RADIUS_LG))
            .border_1()
            .border_color(c::border())
            .bg(c::sunken().opacity(0.45))
            .overflow_hidden()
            .flex()
            .flex_col();

        for (i, r) in revs.iter().enumerate() {
            let is_cur = r.rev == cur_rev;
            let target_spec = r.spec.clone();
            let summary: String = r.spec.services.iter().map(|s| format!("{} · {} (×{})", s.name, s.image.rsplit('/').next().unwrap_or(&s.image), s.replicas)).collect::<Vec<_>>().join("  /  ");
            list = list.child(
                div()
                    .px(px(14.0))
                    .py(px(11.0))
                    .when(i > 0, |d| d.border_t_1().border_color(c::line()))
                    .bg(if is_cur { c::accent_soft().opacity(0.35) } else { c::bg().opacity(0.0) })
                    .hover(|s| if is_cur { s } else { s.bg(c::hover().opacity(0.4)) })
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
                            .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(if is_cur { c::online() } else { c::border_strong() }))
                            .child(div().w(px(34.0)).flex_shrink_0().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(format!("v{}", r.rev)))
                            .when(is_cur, |d| {
                                d.child(div().px(px(6.0)).py(px(1.5)).rounded(px(99.0)).bg(c::online_soft()).text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(c::online()).child("当前生效"))
                            })
                            .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(summary)),
                    )
                    .when(!is_cur, |d| {
                        d.child(
                            row_btn(("app-rb", i), IconName::RotateCw, "回滚").on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.apps.draft = Some(target_spec.clone());
                                this.dock.apps.form_synced_for = None;
                                this.dock.apps.review_open = true;
                                cx.notify();
                            })),
                        )
                    }),
            );
        }
        list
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

            // 迁入模式专属卡片：展示源容器、本地机密继承、将被归档的旧站点 .conf 与切流模式开关
            if let Some(imp) = &a.create_import {
                let edge_ready = matches!(a.snap.edge, EdgeStatus::Ready { .. });
                let has_rw = a.create_mounts.iter().any(|m| !m.read_only);
                let mut imp_card = div()
                    .px(px(14.0))
                    .py(px(12.0))
                    .glass(t::RADIUS_LG, GlassStyle::CARD)
                    .border_color(c::accent().opacity(0.32))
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
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(icon(IconName::Layers, 14.0, c::accent()))
                                    .child(
                                        div()
                                            .text_size(px(t::TYPE_BODY))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c::text())
                                            .child(format!("迁入来源：{}", imp.source_container)),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded_full()
                                    .bg(c::accent_soft())
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::accent())
                                    .child(format!("已读取 {} 个环境变量", imp.env_keys.len())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child("下方环境变量区已自动填充原容器值，可直接核对或修改（如将数据库连接地址改为容器名或 host.docker.internal），部署时统一存为 0600 机密文件。"),
                    );
                if !edge_ready {
                    imp_card = imp_card.child(
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::warn_soft())
                            .border_1()
                            .border_color(c::warn().opacity(0.32))
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::warn())
                            .child("OpenResty 尚未接入 otter-edge 边缘网络，请先关闭此抽屉并在应用页顶部完成一键平滑迁移后再迁入。"),
                    );
                }
                if !imp.warnings.is_empty() {
                    let mut wbox = div()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::warn_soft())
                        .border_1()
                        .border_color(c::warn().opacity(0.28))
                        .flex()
                        .flex_col()
                        .gap(px(3.0));
                    for w in &imp.warnings {
                        wbox = wbox.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(format!("• {w}")));
                    }
                    imp_card = imp_card.child(wbox);
                }
                if !imp.legacy_conf_files.is_empty() {
                    imp_card = imp_card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .child(format!("切流时将自动归档以下 {} 个旧站点配置（失败自动还原）：", imp.legacy_conf_files.len())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(px(5.0))
                                    .children(imp.legacy_conf_files.iter().map(|f| {
                                        div()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(c::field())
                                            .border_1()
                                            .border_color(c::border())
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::secondary())
                                            .child(f.clone())
                                    })),
                            ),
                    );
                }
                imp_card = imp_card.child(
                    form_check(
                        "app-imp-drawer-stop-first",
                        imp.stop_old_first,
                        "切流前先停止旧容器（停旧启新）",
                        if has_rw {
                            "检测到可写存储卷，建议保持开启以避免新旧容器同时写入锁冲突（如 SQLite / 本地文件）"
                        } else {
                            "无状态服务可关闭此项，先启动新容器通过检查后再切流并停止旧容器"
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                            ctx.stop_old_first = !ctx.stop_old_first;
                            cx.notify();
                        }
                    })),
                );
                scroll_body = scroll_body.child(imp_card);
            }

            // ---- 区块 1：基础信息与副本 ----
            let mut s1 = div().flex().flex_col().gap(px(12.0)).child(sec_head(IconName::Box, "基础信息与副本", None));
            let existing_apps: Vec<(String, String, usize)> = a
                .snap
                .apps
                .iter()
                .filter_map(|r| r.spec.as_ref().map(|s| (s.id.clone(), s.name.clone(), s.services.len())))
                .collect();
            let append_target_id = a.create_import.as_ref().and_then(|c| c.target_existing_app_id.clone());

            if a.create_import.is_some() && !existing_apps.is_empty() {
                let is_append = append_target_id.is_some();
                let first_existing_id = existing_apps[0].0.clone();
                let mode_switch = div()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("app-imp-mode-new")
                            .flex_1()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .border_1()
                            .border_color(if !is_append { c::border_strong() } else { c::border() })
                            .bg(if !is_append { c::seg_active() } else { c::field() })
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                                    ctx.target_existing_app_id = None;
                                    ctx.target_app_picker_open = false;
                                }
                                this.dock.apps.create_err = None;
                                cx.notify();
                            }))
                            .child(icon(IconName::Plus, 12.5, if !is_append { c::text() } else { c::muted() }))
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if !is_append { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if !is_append { c::text() } else { c::muted() }).child("新建独立应用")),
                    )
                    .child(
                        div()
                            .id("app-imp-mode-append")
                            .flex_1()
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .border_1()
                            .border_color(if is_append { c::border_strong() } else { c::border() })
                            .bg(if is_append { c::seg_active() } else { c::field() })
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                                    if ctx.target_existing_app_id.is_none() {
                                        ctx.target_existing_app_id = Some(first_existing_id.clone());
                                    }
                                }
                                this.dock.apps.create_err = None;
                                cx.notify();
                            }))
                            .child(icon(IconName::Layers, 12.5, if is_append { c::text() } else { c::muted() }))
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if is_append { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if is_append { c::text() } else { c::muted() }).child("加入已有应用")),
                    );
                s1 = s1.child(form_field("迁入目标").child(mode_switch));

                if let Some(ref tid) = append_target_id {
                    let picker_open = a.create_import.as_ref().is_some_and(|c| c.target_app_picker_open);
                    let cur_idx = existing_apps.iter().position(|(aid, _, _)| aid == tid).unwrap_or(0);
                    let items: Vec<MenuItem> = existing_apps
                        .iter()
                        .map(|(aid, aname, n)| MenuItem::new(format!("{aname}（{aid} · {n} 个服务）")))
                        .collect();
                    let app_ids_for_pick: Vec<String> = existing_apps.iter().map(|(aid, _, _)| aid.clone()).collect();
                    let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                    s1 = s1.child(
                        form_field("选择目标应用")
                            .required()
                            .hint(format!("将作为新服务加入应用内网 otter-app-{tid}，不会重启该应用内已有服务"))
                            .child(select_sized(
                                FIELD_H,
                                "app-imp-target-app",
                                IconName::Layers,
                                items,
                                cur_idx,
                                picker_open,
                                move |_, cx| {
                                    e1.update(cx, |this, cx| {
                                        if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                                            ctx.target_app_picker_open = !ctx.target_app_picker_open;
                                        }
                                        cx.notify();
                                    });
                                },
                                move |idx, _, cx| {
                                    if let Some(picked) = app_ids_for_pick.get(idx).cloned() {
                                        e2.update(cx, |this, cx| {
                                            if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                                                ctx.target_existing_app_id = Some(picked);
                                                ctx.target_app_picker_open = false;
                                            }
                                            this.dock.apps.create_err = None;
                                            cx.notify();
                                        });
                                    }
                                },
                                move |_, cx| {
                                    e3.update(cx, |this, cx| {
                                        if let Some(ctx) = this.dock.apps.create_import.as_mut() {
                                            ctx.target_app_picker_open = false;
                                        }
                                        cx.notify();
                                    });
                                },
                                None,
                            )),
                    );
                }
            }

            if append_target_id.is_none()
                && let (Some(id_i), Some(name_i)) = (&a.create_id_in, &a.create_name_in)
            {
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
                            .text_size(px(14.0))
                            .text_color(if reps >= if a.create_mounts.iter().any(|m| !m.read_only) || a.create_access_mode == AccessMode::HostPort { 1 } else { MAX_REPLICAS } {
                                c::ghost()
                            } else {
                                c::secondary()
                            })
                            .when(reps < if a.create_mounts.iter().any(|m| !m.read_only) || a.create_access_mode == AccessMode::HostPort { 1 } else { MAX_REPLICAS }, |d| {
                                d.cursor_pointer().hover(|s| s.bg(c::hover()))
                            })
                            .child("+")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let has_rw = this.dock.apps.create_mounts.iter().any(|m| !m.read_only);
                                let limit = if has_rw || this.dock.apps.create_access_mode == AccessMode::HostPort { 1 } else { MAX_REPLICAS };
                                this.dock.apps.create_replicas = (this.dock.apps.create_replicas + 1).min(limit);
                                cx.notify();
                            })),
                    );
                let rep_field = if a.create_mounts.iter().any(|m| !m.read_only) {
                    form_field("初始副本数").hint("可写挂载仅支持单副本").child(stepper)
                } else if a.create_access_mode == AccessMode::HostPort {
                    form_field("初始副本数").hint("端口直通仅支持单副本").child(stepper)
                } else {
                    form_field("初始副本数").child(stepper)
                };
                s1 = s1.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(12.0))
                        .child(div().flex_1().min_w_0().child(form_field("容器镜像").required().child(text_field(img_i).mono(true))))
                        .child(div().flex_shrink_0().child(rep_field)),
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

                    // 1. 已配置域名列表置顶：每个域名独立配置 HTTPS 证书、强制 HTTPS 与反代规则
                    if !a.create_domains.is_empty() {
                        s2 = s2.child(div().flex().flex_col().gap(px(8.0)).children(a.create_domains.iter().enumerate().map(|(di, d)| {
                            let d_cert_idx = if d.auto_cert {
                                1
                            } else if !d.cert.is_empty() {
                                a.snap.certs.iter().position(|c| c == &d.cert).map(|i| i + 2).unwrap_or(0)
                            } else {
                                0
                            };
                            let d_has_https = d.auto_cert || !d.cert.is_empty();
                            let d_cert_items: Vec<MenuItem> = cert_opts.iter().map(|s| MenuItem::new(s.clone())).collect();
                            let (de1, de2, de3) = (cx.entity(), cx.entity(), cx.entity());
                            const DOM_CERT_IDS: [&str; 16] = [
                                "app-dom-c0", "app-dom-c1", "app-dom-c2", "app-dom-c3",
                                "app-dom-c4", "app-dom-c5", "app-dom-c6", "app-dom-c7",
                                "app-dom-c8", "app-dom-c9", "app-dom-c10", "app-dom-c11",
                                "app-dom-c12", "app-dom-c13", "app-dom-c14", "app-dom-c15",
                            ];
                            let d_cert_sel = select_sized(
                                FIELD_H,
                                DOM_CERT_IDS[di.min(DOM_CERT_IDS.len() - 1)],
                                IconName::Shield,
                                d_cert_items,
                                d_cert_idx.min(cert_opts.len().saturating_sub(1)),
                                a.create_dom_cert_open == Some(di),
                                move |_, cx| {
                                    de1.update(cx, |this, cx| {
                                        this.dock.apps.create_dom_cert_open = if this.dock.apps.create_dom_cert_open == Some(di) { None } else { Some(di) };
                                        cx.notify();
                                    });
                                },
                                move |sel_i, _, cx| {
                                    de2.update(cx, |this, cx| {
                                        this.dock.apps.create_dom_cert_open = None;
                                        if sel_i == 1 {
                                            let def_ca = this
                                                .dock
                                                .apps
                                                .snap
                                                .acme_accts
                                                .first()
                                                .map(|x| x.ca.clone())
                                                .unwrap_or_else(|| "letsencrypt".into());
                                            let def_email = this
                                                .dock
                                                .apps
                                                .snap
                                                .acme_accts
                                                .iter()
                                                .find(|x| x.ca == def_ca)
                                                .map(|x| x.email.clone())
                                                .unwrap_or_default();
                                            let def_dns = this
                                                .dock
                                                .apps
                                                .snap
                                                .dns_accts
                                                .first()
                                                .map(|x| x.id.clone())
                                                .unwrap_or_default();
                                            if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                                dom.auto_cert = true;
                                                dom.cert.clear();
                                                if dom.acme_ca.is_empty() {
                                                    dom.acme_ca = def_ca;
                                                }
                                                if dom.acme_email.is_empty() {
                                                    dom.acme_email = def_email;
                                                }
                                                if dom.acme_dns.is_empty() && !def_dns.is_empty() {
                                                    dom.acme_dns = def_dns;
                                                }
                                                dom.force_https = true;
                                            }
                                            this.dock.apps.create_err = None;
                                        } else if sel_i >= 2 {
                                            let chosen = this.dock.apps.snap.certs.get(sel_i - 2).cloned().unwrap_or_default();
                                            if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                                dom.auto_cert = false;
                                                dom.cert = chosen;
                                                dom.force_https = true;
                                            }
                                        } else if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                            dom.auto_cert = false;
                                            dom.cert.clear();
                                            dom.force_https = false;
                                        }
                                        cx.notify();
                                    });
                                },
                                move |_, cx| {
                                    de3.update(cx, |this, cx| {
                                        if this.dock.apps.create_dom_cert_open == Some(di) {
                                            this.dock.apps.create_dom_cert_open = None;
                                            cx.notify();
                                        }
                                    });
                                },
                                None,
                            );

                            let mut dcard = div()
                                .px(px(12.0))
                                .py(px(10.0))
                                .glass(t::RADIUS_MD, GlassStyle::CARD)
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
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
                                                .flex_row()
                                                .items_center()
                                                .gap(px(7.0))
                                                .child(icon(IconName::Globe, 13.0, c::accent()))
                                                .child(
                                                    div()
                                                        .font_family(MONO)
                                                        .text_size(px(t::TYPE_CONTROL))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(c::text())
                                                        .truncate()
                                                        .child(d.host.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.0))
                                                .child(row_btn(("app-new-dom-rt", di), IconName::Plus, "反代").on_click(cx.listener(move |this, _, window, cx| {
                                                    this.apps_open_route_modal(RouteModalTarget::CreateDomain(di), window, cx);
                                                })))
                                                .child(row_btn(("app-new-dom-rm", di), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                                    if di < this.dock.apps.create_domains.len() {
                                                        this.dock.apps.create_domains.remove(di);
                                                        if this.dock.apps.create_dom_cert_open == Some(di) {
                                                            this.dock.apps.create_dom_cert_open = None;
                                                        }
                                                        cx.notify();
                                                    }
                                                }))),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(div().flex_1().min_w_0().child(d_cert_sel))
                                        .when(d_has_https, |el| {
                                            el.child(
                                                div()
                                                    .id(("app-new-dom-fhttps", di))
                                                    .h(px(FIELD_H))
                                                    .px(px(10.0))
                                                    .rounded(px(t::RADIUS_MD))
                                                    .border_1()
                                                    .border_color(if d.force_https { c::accent().opacity(0.45) } else { c::border() })
                                                    .bg(if d.force_https { c::accent_soft() } else { c::field() })
                                                    .cursor_pointer()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0))
                                                    .text_size(px(t::TYPE_MICRO))
                                                    .text_color(if d.force_https { c::accent() } else { c::muted() })
                                                    .child(icon(IconName::Lock, 11.0, if d.force_https { c::accent() } else { c::muted() }))
                                                    .child(if d.force_https { "强制 HTTPS" } else { "允许 HTTP" })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                                                            dom.force_https = !dom.force_https;
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        }),
                                );
                            if d.auto_cert {
                                dcard = dcard.child(self.apps_domain_item_acme_box(di, d, cx));
                            }
                            for r in &d.routes {
                                let tgt = if !r.target_url.is_empty() { r.target_url.clone() } else { format!("服务 {}", r.target_service) };
                                dcard = dcard.child(
                                    div()
                                        .px(px(8.0))
                                        .py(px(4.0))
                                        .rounded(px(t::RADIUS_XS))
                                        .bg(c::field())
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::muted())
                                        .child(format!("{} → {}{}", r.path, tgt, if r.strip_prefix { " [去前缀]" } else { "" })),
                                );
                            }
                            dcard
                        })));
                    }

                    // 2. 添加新域名区域：已有域名时默认折叠为 "+ 添加更多域名"，无域名时直接展开
                    let show_add_form = a.create_domains.is_empty() || a.create_dom_add_open;
                    if !show_add_form {
                        s2 = s2.child(
                            div()
                                .id("app-new-dom-expand")
                                .h(px(34.0))
                                .px(px(12.0))
                                .rounded(px(t::RADIUS_MD))
                                .border_1()
                                .border_color(c::border())
                                .bg(c::field().opacity(0.75))
                                .cursor_pointer()
                                .hover(|s| s.bg(c::hover()).border_color(c::accent().opacity(0.45)))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(6.0))
                                .text_size(px(t::TYPE_CONTROL))
                                .text_color(c::secondary())
                                .child(icon(IconName::Plus, 13.0, c::accent()))
                                .child("添加更多域名（独立配置证书与反代规则）")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_dom_add_open = true;
                                    cx.notify();
                                })),
                        );
                    } else if let Some(hi) = &a.dom_host_in {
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

                        let mut add_box = div()
                            .p(px(12.0))
                            .rounded(px(t::RADIUS_MD))
                            .border_1()
                            .border_color(c::border())
                            .bg(c::field().opacity(0.6))
                            .flex()
                            .flex_col()
                            .gap(px(10.0));
                        if !a.create_domains.is_empty() {
                            add_box = add_box.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child("添加新域名"))
                                    .child(
                                        row_btn(("app-new-dom-collapse", 0), IconName::X, "收起").on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.create_dom_add_open = false;
                                            cx.notify();
                                        })),
                                    ),
                            );
                        }
                        add_box = add_box
                            .child(form_field("域名").child(text_field(hi).mono(true)))
                            .child(form_field("HTTPS 证书").child(cert_sel));
                        if is_auto_cert {
                            add_box = add_box.child(self.apps_auto_cert_fields("app-new-acme-acct", "app-new-acme-ca", "app-new-acme-reg", "app-new-dom-dns", cx));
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
                        add_box = add_box.child(rt_panel);

                        add_box = add_box.child(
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
                                        this.dock.apps.create_dom_add_open = false;
                                        this.dock.apps.create_err = None;
                                        if let Some(inp) = this.dock.apps.dom_host_in.clone() {
                                            inp.update(cx, |s, cx| s.set_value("", window, cx));
                                        }
                                        cx.notify();
                                    })),
                                ),
                        );
                        s2 = s2.child(add_box);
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
                + usize::from(a.create_replicas == 1 && a.create_au_zero_downtime)
                + usize::from(!matches!(a.create_hc_kind, HealthKind::None | HealthKind::Disabled));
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
                    let loopback_keys: Vec<String> = ta
                        .read(cx)
                        .value()
                        .lines()
                        .filter_map(|line| {
                            let s = line.trim();
                            if s.is_empty() || s.starts_with('#') {
                                return None;
                            }
                            let (k, v) = s.split_once('=')?;
                            let low = v.to_ascii_lowercase();
                            (low.contains("127.0.0.1") || low.contains("localhost"))
                                .then(|| k.trim().to_string())
                        })
                        .collect();
                    if !loopback_keys.is_empty() {
                        s3 = s3.child(
                            div()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(t::RADIUS_SM))
                                .bg(c::warn_soft())
                                .border_1()
                                .border_color(c::warn().opacity(0.35))
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(7.0))
                                .child(icon(IconName::TriangleAlert, 13.0, c::warn()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::warn())
                                        .child(format!(
                                            "变量 {} 包含 127.0.0.1 / localhost：应用容器运行在独立桥接网络中，访问宿主机请改为 host.docker.internal，访问同机数据库容器请改为容器名并添加对应附加网络。",
                                            loopback_keys.join("、"),
                                        )),
                                ),
                        );
                    }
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
                                        if !ro {
                                            if this.dock.apps.create_replicas > 1 {
                                                this.dock.apps.create_replicas = 1;
                                            }
                                            this.dock.apps.create_au_zero_downtime = false;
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
                if !a.create_mounts.is_empty() {
                    s4 = s4.child(div().flex().flex_col().gap(px(5.0)).children(a.create_mounts.iter().enumerate().map(|(mi, m)| {
                        let ro = m.read_only;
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::text())
                                    .child(format!("{} → {}", m.source, m.target)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(("app-new-mnt-rw", mi))
                                            .h(px(24.0))
                                            .px(px(8.0))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if ro { c::online().opacity(0.35) } else { c::warn().opacity(0.35) })
                                            .bg(if ro { c::online_soft() } else { c::warn_soft() })
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(if ro { c::online() } else { c::warn() })
                                            .child(if ro { "只读 (ro)" } else { "可写 (rw)" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(item) = this.dock.apps.create_mounts.get_mut(mi) {
                                                    item.read_only = !item.read_only;
                                                    if !item.read_only {
                                                        if this.dock.apps.create_replicas > 1 {
                                                            this.dock.apps.create_replicas = 1;
                                                        }
                                                        this.dock.apps.create_au_zero_downtime = false;
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(row_btn(("app-new-mnt-rm", mi), IconName::Trash, "移除").on_click(cx.listener(move |this, _, _, cx| {
                                        if mi < this.dock.apps.create_mounts.len() {
                                            this.dock.apps.create_mounts.remove(mi);
                                            cx.notify();
                                        }
                                    }))),
                            )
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
                    let modes = [
                    crate::ui::MenuItem::new("每天定时"),
                    crate::ui::MenuItem::new("每 N 小时"),
                    crate::ui::MenuItem::new("每 N 分钟"),
                ];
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
                if a.create_replicas == 1 {
                    let create_has_rw = a.create_mounts.iter().any(|m| !m.read_only);
                    let create_zd_blocked = a.create_access_mode == AccessMode::HostPort || create_has_rw;
                    let zd_hint = if create_has_rw {
                        "当前挂载了可写存储卷，类似 K8s RWO 卷无法双副本并行写入；移除可写挂载或改为只读后即可开启零中断升级"
                    } else if a.create_access_mode == AccessMode::HostPort {
                        "当前为 IP+端口直通模式，无法双实例并行；切换为域名访问后即可零中断切流"
                    } else {
                        "更新或重新部署时先启动新副本，确认正常后再切入 otter-edge 流量并平滑停旧副本"
                    };
                    if create_zd_blocked {
                        s5 = s5.child(disabled_form_check("零中断无缝升级（先启新副本）", "不可用", zd_hint));
                    } else {
                        s5 = s5.child(
                            form_check("app-new-au-zd", a.create_au_zero_downtime, "零中断无缝升级（先启新副本）", zd_hint).on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.create_au_zero_downtime = !this.dock.apps.create_au_zero_downtime;
                                cx.notify();
                            })),
                        );
                    }
                }
                // 健康检查：迁入时仅当镜像确有内置 HEALTHCHECK 才显示「跟随镜像内置」；新建时镜像未拉取，保留「跟随镜像内置（如有）」与「不启用」
                let is_import = a.create_import.is_some();
                let has_builtin = a.create_import.as_ref().is_some_and(|imp| imp.builtin_health.is_some());
                let hc_kinds: Vec<HealthKind> = if !is_import || has_builtin {
                    vec![HealthKind::None, HealthKind::Disabled, HealthKind::Http, HealthKind::Tcp, HealthKind::Cmd]
                } else {
                    vec![HealthKind::Disabled, HealthKind::Http, HealthKind::Tcp, HealthKind::Cmd]
                };
                let hc_idx = hc_kinds.iter().position(|k| *k == a.create_hc_kind).unwrap_or(0);
                let hc_items: Vec<MenuItem> = hc_kinds
                    .iter()
                    .map(|k| {
                        let lbl = match k {
                            HealthKind::None => {
                                if is_import { "跟随镜像内置" } else { "跟随镜像内置（如有）" }
                            }
                            HealthKind::Disabled => {
                                if !is_import {
                                    "不启用（禁用健康检查）"
                                } else if has_builtin {
                                    "不启用（禁用内置）"
                                } else {
                                    "不启用"
                                }
                            }
                            other => other.label(),
                        };
                        MenuItem::new(lbl)
                    })
                    .collect();
                let hc_kinds_cb = hc_kinds.clone();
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
                        let next = hc_kinds_cb[i.min(hc_kinds_cb.len() - 1)];
                        he2.update(cx, |this, cx| {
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
                if a.create_hc_kind == HealthKind::None && (!is_import || has_builtin) {
                    let mut hc_note = div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(7.0))
                                .child(icon(IconName::Activity, 13.0, c::online()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::muted())
                                        .child("沿用镜像 Dockerfile 内置的 HEALTHCHECK（如有），不额外覆盖；迁入与升级时自动等待 healthy，未内置则按进程存活判断。"),
                                ),
                        );
                    if let Some(bh) = a.create_import.as_ref().and_then(|imp| imp.builtin_health.as_ref()) {
                        hc_note = hc_note.child(
                            div()
                                .pl(px(20.0))
                                .min_w_0()
                                .truncate()
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::online())
                                .child(format!("镜像内置健康检查：{bh}")),
                        );
                    }
                    s5 = s5.child(hc_note);
                } else if a.create_hc_kind == HealthKind::Disabled || (a.create_hc_kind == HealthKind::None && is_import && !has_builtin) {
                    let msg = if is_import && !has_builtin {
                        "该镜像未内置健康检查，启动时传入 --no-healthcheck；迁入与升级时将按容器进程存活及端口探活判断。"
                    } else {
                        "不启用健康检查（启动时传入 --no-healthcheck，禁用镜像内置探针）；部署与升级时仅按容器进程存活判断。"
                    };
                    s5 = s5.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(7.0))
                            .child(icon(IconName::Activity, 13.0, c::muted()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::muted())
                                    .child(msg),
                            ),
                    );
                } else {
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

            let is_import_mode = a.create_import.is_some();
            let imp_running = a.import_running;
            let edge_ready = matches!(a.snap.edge, EdgeStatus::Ready { .. });
            let is_edit_mode = a.create_edit_target.is_some();
            let head_title = if let Some(imp) = &a.create_import {
                format!("迁入为应用 · {}", imp.source_container)
            } else if let Some((ref eid, _)) = a.create_edit_target {
                let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                if sname.is_empty() {
                    format!("编辑应用 · {eid}")
                } else {
                    format!("编辑配置 · {eid} / {sname}")
                }
            } else {
                "新建单机应用".into()
            };
            let head_sub = if is_import_mode {
                "已自动继承原容器配置，支持全部应用能力微调；旧容器仅停止不删除，失败自动回滚"
            } else if is_edit_mode {
                "修改后将自动对比变更并原子部署，随时可在「部署历史」一键回滚"
            } else {
                ""
            };
            let head = div()
                .px(px(18.0))
                .py(px(11.0))
                .border_b_1()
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
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(t::TYPE_BODY))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c::text())
                                .truncate()
                                .child(head_title),
                        )
                        .when(!head_sub.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .truncate()
                                    .child(head_sub),
                            )
                        }),
                )
                .child(
                    div()
                        .id("app-create-close")
                        .size(px(26.0))
                        .flex_shrink_0()
                        .rounded(px(t::RADIUS_SM))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .child(icon(IconName::X, 13.0, c::muted()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.dock.apps.import_running {
                                this.dock.apps.create_open = false;
                                this.dock.apps.create_import = None;
                                this.dock.apps.create_edit_target = None;
                                this.dock.apps.create_edit_orig_env.clear();
                                cx.notify();
                            }
                        })),
                );
            let access_summary = match a.create_access_mode {
                AccessMode::Domain => format!("{} 域名", a.create_domains.len()),
                AccessMode::HostPort => {
                    let hp = a.create_host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                    if hp.is_empty() { "IP+端口（未填）".into() } else { format!("IP:{hp}") }
                }
            };
            let status = if let Some(e) = &a.create_err {
                Some((e.clone().into(), c::danger()))
            } else if imp_running {
                Some(("正在服务器执行迁入与切流，请稍候…".into(), c::accent()))
            } else {
                Some((
                    format!("{} 副本 · {access_summary} · {} 变量 · {} 挂载", a.create_replicas, env_lines, a.create_mounts.len()).into(),
                    c::muted(),
                ))
            };
            let cancel = crate::node_form::ctl_btn("app-new-cancel", None, "取消", 34.0).on_click(cx.listener(|this, _, _, cx| {
                if !this.dock.apps.import_running {
                    this.dock.apps.create_open = false;
                    this.dock.apps.create_import = None;
                    this.dock.apps.create_edit_target = None;
                    this.dock.apps.create_edit_orig_env.clear();
                    cx.notify();
                }
            }));
            let can_submit_create = if is_import_mode {
                edge_ready && !imp_running && self.dock.apps.busy.is_none()
            } else {
                self.dock.apps.busy.is_none()
            };
            let ok_label = if is_import_mode {
                if imp_running { "迁入中…" } else { "确认并迁入" }
            } else if is_edit_mode {
                "保存并部署"
            } else {
                "创建并部署"
            };
            let ok = pri_btn(
                "app-new-ok",
                ok_label,
                can_submit_create,
                (is_import_mode && imp_running).then(|| "迁入中…".into()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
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
                let existing_env: Vec<AppEnv> = if this.dock.apps.create_edit_target.is_some() {
                    this.dock.apps.create_edit_orig_env.clone()
                } else {
                    this.dock
                        .apps
                        .create_import
                        .as_ref()
                        .map(|imp| {
                            imp.env_keys
                                .iter()
                                .map(|k| AppEnv { key: k.clone(), value: String::new(), secret: true, has_saved: true })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let (env_final, errs) = apps::parse_dotenv(&env_txt, &existing_env);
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

                let new_svc = AppService {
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
                        zero_downtime: this.dock.apps.create_replicas == 1
                            && this.dock.apps.create_au_zero_downtime
                            && !this.dock.apps.create_mounts.iter().any(|m| !m.read_only),
                    },
                    command: cmd_str,
                    restart_policy,
                    pull_policy,
                    extra_networks: this.dock.apps.create_extra_nets.clone(),
                    sync_timezone: this.dock.apps.create_sync_tz,
                };
                let append_app_id = this.dock.apps.create_import.as_ref().and_then(|c| c.target_existing_app_id.clone());
                let spec = if let Some((ref edit_app_id, edit_svc_idx)) = this.dock.apps.create_edit_target {
                    let Some(mut existing) = this
                        .dock
                        .apps
                        .snap
                        .apps
                        .iter()
                        .find_map(|r| r.spec.as_ref().filter(|s| &s.id == edit_app_id).cloned())
                    else {
                        this.dock.apps.create_err = Some("原应用不存在或已被删除".into());
                        cx.notify();
                        return;
                    };
                    if !name.is_empty() {
                        existing.name = name;
                    }
                    if let Some(slot) = existing.services.get_mut(edit_svc_idx) {
                        *slot = new_svc;
                    }
                    existing
                } else if let Some(ref target_app_id) = append_app_id {
                    let Some(mut existing) = this
                        .dock
                        .apps
                        .snap
                        .apps
                        .iter()
                        .find_map(|r| r.spec.as_ref().filter(|s| &s.id == target_app_id).cloned())
                    else {
                        this.dock.apps.create_err = Some(format!("目标应用「{target_app_id}」不存在或已被删除"));
                        cx.notify();
                        return;
                    };
                    if existing.services.iter().any(|s| s.name == new_svc.name) {
                        this.dock.apps.create_err = Some(format!("目标应用「{}」中已存在名为「{}」的服务，请更换服务名称", existing.name, new_svc.name));
                        cx.notify();
                        return;
                    }
                    existing.revision = existing.revision.saturating_add(1).max(1);
                    existing.services.push(new_svc);
                    existing
                } else {
                    let mut s = AppSpec::new_default(&id, if name.is_empty() { &id } else { &name });
                    s.revision = 0;
                    s.services[0] = new_svc;
                    s
                };
                if let Err(e) = spec.validate() {
                    this.dock.apps.create_err = Some(e);
                    cx.notify();
                    return;
                }
                if let Some(imp) = this.dock.apps.create_import.clone() {
                    if this.dock.apps.import_running {
                        return;
                    }
                    if !matches!(this.dock.apps.snap.edge, EdgeStatus::Ready { .. }) {
                        this.dock.apps.create_err = Some("请先完成 OpenResty 边缘网络（otter-edge）迁移后再迁入服务".into());
                        cx.notify();
                        return;
                    }
                    let is_append = imp.target_existing_app_id.is_some();
                    if !is_append && this.dock.apps.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| s.id == spec.id)) {
                        this.dock.apps.create_err = Some(format!("应用标识「{}」已存在，请更换其他标识", spec.id));
                        cx.notify();
                        return;
                    }
                    if this.demo {
                        this.dock.apps.create_open = false;
                        this.dock.apps.create_import = None;
                        this.dock.notice = Some(("演示数据，不会修改服务器容器与站点配置".into(), Instant::now()));
                        cx.notify();
                        return;
                    }
                    let plan = ImportPlan {
                        spec,
                        source_container: imp.source_container,
                        legacy_conf_files: imp.legacy_conf_files,
                        stop_old_first: imp.stop_old_first,
                        append_to_existing: is_append,
                    };
                    let (cmd, plan_json) = match apps::import_migrate_helper_request(&plan, &this.dock.apps.snap.edge) {
                        Ok(v) => v,
                        Err(e) => {
                            this.dock.apps.create_err = Some(e);
                            cx.notify();
                            return;
                        }
                    };
                    let Some(d) = this.apps_docker() else {
                        this.dock.apps.create_err = Some("SSH 连接未就绪，请稍后重试".into());
                        cx.notify();
                        return;
                    };
                    d.root_run_in(TAG_IMPORT_RUN, cmd, plan_json, 180);
                    this.dock.apps.import_running = true;
                    this.dock.apps.create_err = None;
                    this.dock.apps.import_target_app_id = Some(plan.spec.id.clone());
                    cx.notify();
                } else {
                    this.dock.apps.create_open = false;
                    this.dock.apps.create_edit_target = None;
                    this.dock.apps.create_edit_orig_env.clear();
                    this.apps_submit_apply(spec, cx);
                }
            }));
            let mut foot_btns: Vec<AnyElement> = Vec::new();
            if is_import_mode {
                foot_btns.push(
                    crate::node_form::ctl_btn("app-new-reselect", None, "重新选择", 34.0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.dock.apps.import_running {
                                this.dock.apps.create_open = false;
                                this.dock.apps.create_import = None;
                                this.dock.apps.import_open = true;
                                this.dock.apps.import_step = 0;
                                cx.notify();
                            }
                        }))
                        .into_any_element(),
                );
            }
            foot_btns.push(cancel.into_any_element());
            foot_btns.push(ok.into_any_element());
            let foot = div()
                .px(px(18.0))
                .py(px(10.0))
                .border_t_1()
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
                        .when_some(status, |d, (msg, col): (SharedString, Rgba)| {
                            let is_err = col == c::danger();
                            let copy_txt = msg.to_string();
                            d.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_start()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(t::TYPE_CAPTION))
                                            .line_height(px(16.0))
                                            .text_color(col)
                                            .line_clamp(3)
                                            .child(msg),
                                    )
                                    .when(is_err, |r| {
                                        r.child(super::syspages::tip(
                                            super::dockerpages::icon_btn(("app-create-err-copy", 0), IconName::Copy, c::muted()).on_click(cx.listener(move |_, _, _, cx| {
                                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_txt.clone()));
                                            })),
                                            "复制完整错误信息",
                                        ))
                                    }),
                            )
                        }),
                )
                .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).children(foot_btns));
            let drawer_inner = div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(c::bg())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(crate::ui::backdrop())
                .child(head)
                .child(scroll_body)
                .child(foot);
            out.push(
                crate::ui::drawer(
                    "app-create-drawer",
                    680.0,
                    true,
                    cx.listener(|this, _, _, cx| {
                        if !this.dock.apps.import_running {
                            this.dock.apps.create_open = false;
                            this.dock.apps.create_import = None;
                            cx.notify();
                        }
                    }),
                    [drawer_inner.into_any_element()],
                )
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape"
                        && !this.dock.apps.import_running
                        && !this.dock.apps.acme_modal_open
                        && !this.dock.apps.dns_modal_open
                        && !this.dock.apps.reg_modal_open
                        && this.dock.apps.route_modal_for.is_none()
                    {
                        this.dock.apps.create_open = false;
                        this.dock.apps.create_import = None;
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

        if let Some(el) = self.apps_import_dialog(cx) {
            out.push(el);
        }

        out
    }

    fn apps_import_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let a = &self.dock.apps;
        if !a.import_open {
            return None;
        }
        use crate::ui::{form_body, form_check, form_field, form_pair, pri_btn, text_field};

        let running = a.import_running;
        let scanning = a.import_scanning;
        let edge_ready = matches!(a.snap.edge, EdgeStatus::Ready { .. });

        let (title, subtitle) = if a.import_step == 0 {
            (
                "从现有服务迁入",
                "单次迁入 1 个业务服务，保留外部网络并自动归并同端口域名与证书",
            )
        } else {
            (
                "核对配置并迁入",
                "确认端口、网络、域名与切流策略；旧容器仅停止不删除，失败自动回滚",
            )
        };

        // 步骤进度胶囊（1 选择服务 → 2 核对并迁入）
        let step_pill = |num: &'static str, label: &'static str, active: bool, done: bool| {
            let (badge_bg, badge_fg, text_fg) = if done {
                (c::online_soft(), c::online(), c::secondary())
            } else if active {
                (c::accent(), c::on_accent(), c::text())
            } else {
                (c::field(), c::muted(), c::muted())
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .size(px(18.0))
                        .rounded_full()
                        .bg(badge_bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(t::TYPE_MICRO))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(badge_fg)
                        .child(if done { "✓" } else { num }),
                )
                .child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                        .text_color(text_fg)
                        .child(label),
                )
        };

        let head = div()
            .px(px(18.0))
            .py(px(11.0))
            .border_b_1()
            .border_color(c::border())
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
                            .size(px(30.0))
                            .flex_shrink_0()
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::accent_soft())
                            .border_1()
                            .border_color(c::accent().opacity(0.32))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::Layers, 14.0, c::accent())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(px(t::TYPE_BODY))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c::text())
                                    .truncate()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .truncate()
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded_full()
                            .bg(c::field().opacity(0.85))
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(step_pill("1", "选择服务", a.import_step == 0, a.import_step > 0))
                            .child(icon(IconName::ChevronRight, 10.0, c::muted()))
                            .child(step_pill("2", "核对迁入", a.import_step == 1, false)),
                    )
                    .child(
                        div()
                            .id("app-import-close")
                            .size(px(26.0))
                            .rounded(px(t::RADIUS_SM))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c::hover()))
                            .child(icon(IconName::X, 13.0, c::muted()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.dock.apps.import_running {
                                    this.dock.apps.import_open = false;
                                    cx.notify();
                                }
                            })),
                    ),
            );

        let mut scroll = div()
            .id("app-import-scroll")
            .max_h(px(540.0))
            .overflow_y_scroll();

        let mut body = form_body();

        if !edge_ready {
            body = body.child(
                div()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::warn_soft())
                    .border_1()
                    .border_color(c::warn().opacity(0.35))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(IconName::TriangleAlert, 14.0, c::warn()))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(t::TYPE_CONTROL))
                            .text_color(c::warn())
                            .child("OpenResty 尚未接入 otter-edge 边缘网络，请先关闭此弹窗并在应用页顶部完成一键平滑迁移后再执行迁入。"),
                    ),
            );
        }

        if a.import_step == 0 {
            if let Some(err) = &a.import_scan_err {
                body = body.child(
                    div()
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::warn_soft())
                        .border_1()
                        .border_color(c::warn().opacity(0.32))
                        .text_size(px(t::TYPE_CONTROL))
                        .text_color(c::warn())
                        .child(err.clone()),
                );
            }
            if scanning {
                body = body.child(
                    div()
                        .py(px(48.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(crate::ui::dot_spinner(("app-imp-scan-spin", 0), c::accent()))
                        .child(
                            div()
                                .text_size(px(t::TYPE_CONTROL))
                                .text_color(c::muted())
                                .child("正在扫描服务器上的运行中业务容器与站点配置…"),
                        ),
                );
            } else if a.import_candidates.is_empty() {
                body = body.child(
                    div().py(px(28.0)).child(
                        crate::ui::empty(IconName::Box, "未发现可迁入的业务容器")
                            .desc("已自动排除 Otter 受管应用、OpenResty、Watchtower 及常见数据库/缓存组件"),
                    ),
                );
            } else {
                let mut list = div().flex().flex_col().gap(px(10.0));
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(2.0))
                        .child(
                            div()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::muted())
                                .child(format!("发现 {} 个可迁入的运行中业务服务", a.import_candidates.len())),
                        )
                        .child(
                            div()
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child("点击任意服务进入配置核对"),
                        ),
                );
                for (idx, cand) in a.import_candidates.iter().enumerate() {
                    let cand_click = cand.clone();
                    let has_rw = cand.has_writable_mounts();
                    let show_stack = !cand.compose_project.is_empty() && cand.compose_project != cand.container_name;
                    let port_txt = if cand.container_port > 0 {
                        if cand.host_ports.is_empty() {
                            format!(":{}", cand.container_port)
                        } else {
                            let hps: Vec<String> = cand.host_ports.iter().map(|p| p.to_string()).collect();
                            format!("{} → :{}", hps.join("/"), cand.container_port)
                        }
                    } else {
                        "无 HTTP 端口".into()
                    };
                    let mut tags = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
                    tags = tags.child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(t::RADIUS_XS))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(icon(IconName::Network, 10.0, c::muted()))
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::secondary())
                                    .child(port_txt),
                            ),
                    );
                    if !cand.domains.is_empty() {
                        let first_host = cand.domains[0].host.clone();
                        let domain_label = if cand.domains.len() > 1 {
                            format!("{first_host} +{}", cand.domains.len() - 1)
                        } else {
                            first_host
                        };
                        tags = tags.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(c::accent_soft())
                                .border_1()
                                .border_color(c::accent().opacity(0.28))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(icon(IconName::Globe, 10.0, c::accent()))
                                .child(
                                    div()
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::accent())
                                        .child(domain_label),
                                ),
                        );
                    }
                    if !cand.extra_networks.is_empty() {
                        tags = tags.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(c::field())
                                .border_1()
                                .border_color(c::border())
                                .font_family(MONO)
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child(format!("网络 {}", cand.extra_networks.join(", "))),
                        );
                    }
                    if !cand.mounts.is_empty() {
                        tags = tags.child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(t::RADIUS_XS))
                                .bg(if has_rw { c::warn_soft() } else { c::field() })
                                .border_1()
                                .border_color(if has_rw { c::warn().opacity(0.28) } else { c::border() })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(icon(IconName::HardDrive, 10.0, if has_rw { c::warn() } else { c::muted() }))
                                .child(
                                    div()
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(if has_rw { c::warn() } else { c::muted() })
                                        .child(if has_rw {
                                            format!("{} 个可写挂载", cand.mounts.len())
                                        } else {
                                            format!("{} 个只读挂载", cand.mounts.len())
                                        }),
                                ),
                        );
                    }
                    let mode_badge = if has_rw {
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(c::warn_soft())
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::warn())
                            .child("停旧启新")
                    } else {
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(c::online_soft())
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::online())
                            .child("支持零中断")
                    };
                    list = list.child(
                        div()
                            .id(("app-imp-cand", idx))
                            .px(px(14.0))
                            .py(px(12.0))
                            .glass(t::RADIUS_LG, GlassStyle::CARD)
                            .cursor_pointer()
                            .hover(|s| s.border_color(c::accent().opacity(0.55)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_create_from_import(cand_click.clone(), window, cx);
                            }))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .relative()
                                    .size(px(38.0))
                                    .flex_shrink_0()
                                    .rounded(px(t::RADIUS_MD))
                                    .bg(c::field())
                                    .border_1()
                                    .border_color(c::border())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(IconName::Box, 16.0, c::accent()))
                                    .child(
                                        div()
                                            .absolute()
                                            .right(px(-2.0))
                                            .bottom(px(-2.0))
                                            .size(px(9.0))
                                            .rounded_full()
                                            .bg(c::online())
                                            .border_2()
                                            .border_color(c::bg()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .text_size(px(t::TYPE_BODY))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(c::text())
                                                    .truncate()
                                                    .child(cand.container_name.clone()),
                                            )
                                            .when(show_stack, |d| {
                                                d.child(
                                                    div()
                                                        .px(px(6.0))
                                                        .py(px(1.0))
                                                        .rounded(px(t::RADIUS_XS))
                                                        .bg(c::hover())
                                                        .font_family(MONO)
                                                        .text_size(px(t::TYPE_MICRO))
                                                        .text_color(c::muted())
                                                        .child(cand.compose_project.clone()),
                                                )
                                            })
                                            .child(mode_badge),
                                    )
                                    .child(
                                        div()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_CAPTION))
                                            .text_color(c::muted())
                                            .truncate()
                                            .child(cand.image.clone()),
                                    )
                                    .child(tags),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(8.0))
                                    .py(px(5.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(c::field())
                                    .border_1()
                                    .border_color(c::border())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::secondary())
                                    .child("迁入")
                                    .child(icon(IconName::ChevronRight, 13.0, c::muted())),
                            ),
                    );
                }
                body = body.child(list);
            }
        } else if let (Some(plan), Some(cand)) = (&a.import_plan, &a.import_selected) {
            let svc = plan.spec.services.first();
            let has_rw = svc.is_some_and(|s| s.has_writable_mounts());

            // 源容器摘要与机密 Env 保护提示
            body = body.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::field_border())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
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
                                    .gap(px(6.0))
                                    .child(icon(IconName::Box, 13.5, c::accent()))
                                    .child(
                                        div()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_CONTROL))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c::text())
                                            .child(plan.source_container.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .truncate()
                                    .child(cand.image.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child(format!(
                                "已识别 {} 个环境变量，迁入时将在服务器本地直接提取写入 0600 机密文件，不经客户端回传明文；宿主机端口映射已默认移除（host_port=0）。",
                                cand.env_keys.len()
                            )),
                    ),
            );

            if !cand.warnings.is_empty() {
                let mut warn_box = div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::warn_soft())
                    .border_1()
                    .border_color(c::warn().opacity(0.32))
                    .flex()
                    .flex_col()
                    .gap(px(4.0));
                for w in &cand.warnings {
                    warn_box = warn_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .child(div().pt(px(2.0)).child(icon(IconName::TriangleAlert, 12.5, c::warn())))
                            .child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::warn()).child(w.clone())),
                    );
                }
                body = body.child(warn_box);
            }

            if let (Some(id_i), Some(name_i)) = (&a.import_id_in, &a.import_name_in) {
                body = body.child(form_pair(
                    form_field("应用标识").required().hint("/opt/otter/apps/<标识>").child(text_field(id_i).mono(true)),
                    form_field("应用名称").required().hint("界面展示名称").child(text_field(name_i)),
                ));
            }
            if let (Some(svc_i), Some(port_i)) = (&a.import_svc_in, &a.import_port_in) {
                body = body.child(form_pair(
                    form_field("服务名称").required().hint("应用内服务标识").child(text_field(svc_i).mono(true)),
                    form_field("容器端口").required().hint("容器内监听端口").child(text_field(port_i).mono(true)),
                ));
            }
            if let Some(hc_i) = &a.import_hc_path_in {
                let hc_hint = match svc.map(|s| s.health.kind) {
                    Some(HealthKind::Cmd) => "原容器已配置命令探针；如需改为 HTTP 探测可填写路径（如 /health）",
                    Some(HealthKind::Tcp) => "原容器已配置 TCP 探针；如需改为 HTTP 探测可填写路径",
                    _ => "填写 HTTP 路径（如 /health）用于就绪探针，留空则不新增 HTTP 探针",
                };
                body = body.child(form_field("健康检查路径").hint(hc_hint).child(text_field(hc_i).mono(true)));
            }

            // 外部网络标签
            let extra_nets = svc.map(|s| s.extra_networks.clone()).unwrap_or_default();
            let mut nets_row = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
            if extra_nets.is_empty() {
                nets_row = nets_row.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child("无外部网络（仅接入 otter-edge 与应用内网）"),
                );
            } else {
                for (ni, net) in extra_nets.iter().enumerate() {
                    nets_row = nets_row.child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::field_border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::secondary())
                                    .child(net.clone()),
                            )
                            .child(
                                div()
                                    .id(("app-imp-net-rm", ni))
                                    .cursor_pointer()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::muted())
                                    .hover(|s| s.text_color(c::danger()))
                                    .child("×")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(s) = this
                                            .dock
                                            .apps
                                            .import_plan
                                            .as_mut()
                                            .and_then(|p| p.spec.services.first_mut())
                                            && ni < s.extra_networks.len()
                                        {
                                            s.extra_networks.remove(ni);
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
                }
            }
            body = body.child(
                form_field("保留的外部 Docker 网络")
                    .hint("用于直连现有数据库/缓存（PostgreSQL / Redis 等），点击 × 可移除")
                    .child(nets_row),
            );

            // 挂载卷列表（支持切换只读/可写与移除，实时联动 RWO 约束）
            let mounts = svc.map(|s| s.mounts.clone()).unwrap_or_default();
            let mut mnts_col = div().flex().flex_col().gap(px(6.0));
            if mounts.is_empty() {
                mnts_col = mnts_col.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child("无存储挂载（纯无状态服务，支持零中断蓝绿升级）"),
                );
            } else {
                for (mi, m) in mounts.iter().enumerate() {
                    let ro = m.read_only;
                    mnts_col = mnts_col.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(if ro { c::field_border() } else { c::warn().opacity(0.35) })
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::secondary())
                                    .truncate()
                                    .child(format!("{} → {}", m.source, m.target)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(("app-imp-mnt-ro", mi))
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(if ro { c::hover() } else { c::warn_soft() })
                                            .cursor_pointer()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(if ro { c::secondary() } else { c::warn() })
                                            .child(if ro { "RO" } else { "RW" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(p) = this.dock.apps.import_plan.as_mut()
                                                    && let Some(s) = p.spec.services.first_mut()
                                                    && let Some(mnt) = s.mounts.get_mut(mi)
                                                {
                                                    mnt.read_only = !mnt.read_only;
                                                    if s.has_writable_mounts() {
                                                        s.auto_update.zero_downtime = false;
                                                        p.stop_old_first = true;
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(("app-imp-mnt-rm", mi))
                                            .px(px(4.0))
                                            .cursor_pointer()
                                            .text_size(px(t::TYPE_CONTROL))
                                            .text_color(c::muted())
                                            .hover(|s| s.text_color(c::danger()))
                                            .child("×")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(p) = this.dock.apps.import_plan.as_mut()
                                                    && let Some(s) = p.spec.services.first_mut()
                                                    && mi < s.mounts.len()
                                                {
                                                    s.mounts.remove(mi);
                                                    if !s.has_writable_mounts() {
                                                        p.stop_old_first = false;
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    );
                }
            }
            body = body.child(
                form_field("存储挂载卷")
                    .hint("点击 RO/RW 可切换只读状态，或点击 × 移除不再需要的挂载（如日志目录）")
                    .child(mnts_col),
            );

            // 归并后的多域名与证书清单
            let mut dom_col = div().flex().flex_col().gap(px(6.0));
            if cand.domains.is_empty() {
                dom_col = dom_col.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child("未匹配到现有 OpenResty 站点域名（迁入后可在应用详情中随时绑定域名）"),
                );
            } else {
                for d in &cand.domains {
                    dom_col = dom_col.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::field_border())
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
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(icon(IconName::Globe, 12.5, c::accent()))
                                    .child(
                                        div()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_CONTROL))
                                            .text_color(c::text())
                                            .truncate()
                                            .child(d.host.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.5))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(if d.cert.is_empty() { c::hover() } else { c::accent_soft() })
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(if d.cert.is_empty() { c::muted() } else { c::accent() })
                                            .child(if d.cert.is_empty() {
                                                "仅 HTTP".to_string()
                                            } else {
                                                format!("证书: {}", d.cert)
                                            }),
                                    )
                                    .when(d.force_https, |el| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.5))
                                                .rounded(px(t::RADIUS_XS))
                                                .bg(c::hover())
                                                .text_size(px(t::TYPE_MICRO))
                                                .text_color(c::secondary())
                                                .child("强制 HTTPS"),
                                        )
                                    })
                                    .when(d.has_custom_directives, |el| {
                                        el.child(
                                            div()
                                                .px(px(5.0))
                                                .py(px(1.5))
                                                .rounded(px(t::RADIUS_XS))
                                                .bg(c::warn_soft())
                                                .text_size(px(t::TYPE_MICRO))
                                                .text_color(c::warn())
                                                .child("含自定义指令"),
                                        )
                                    }),
                            ),
                    );
                }
            }
            body = body.child(form_field("归并后的域名与证书").child(dom_col));

            if !plan.legacy_conf_files.is_empty() {
                let mut conf_row = div().flex().flex_row().flex_wrap().gap(px(6.0));
                for f in &plan.legacy_conf_files {
                    conf_row = conf_row.child(
                        div()
                            .px(px(7.0))
                            .py(px(2.5))
                            .rounded(px(t::RADIUS_XS))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::field_border())
                            .font_family(MONO)
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::muted())
                            .child(f.clone()),
                    );
                }
                body = body.child(
                    form_field("将被归档接管的旧站点配置")
                        .hint("切流时将移至 /opt/otter/websites/conf/conf.d.migrated-app-<id>/ 备份，失败自动还原")
                        .child(conf_row),
                );
            }

            // 切流模式与升级策略
            let au_enabled = svc.is_some_and(|s| s.auto_update.enabled);
            let zd_enabled = svc.is_some_and(|s| s.auto_update.zero_downtime) && !has_rw;
            let mut strat_col = div().flex().flex_col().gap(px(10.0));
            strat_col = strat_col.child(
                form_check(
                    "app-imp-stop-first",
                    plan.stop_old_first,
                    "先停旧容器再启新容器（适合有状态/可写卷）",
                    if has_rw {
                        "检测到可写存储卷，强烈建议保持开启以避免双容器同时写入锁冲突"
                    } else {
                        "取消勾选则先启动新容器并等待就绪后再切流并停止旧容器（零中断热切换）"
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(p) = this.dock.apps.import_plan.as_mut() {
                        p.stop_old_first = !p.stop_old_first;
                        cx.notify();
                    }
                })),
            );
            strat_col = strat_col.child(
                form_check(
                    "app-imp-au",
                    au_enabled,
                    "开启镜像自动更新",
                    "由服务器统一每分钟调度器按下方频率独立检查（替代 Watchtower）",
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = this
                        .dock
                        .apps
                        .import_plan
                        .as_mut()
                        .and_then(|p| p.spec.services.first_mut())
                    {
                        s.auto_update.enabled = !s.auto_update.enabled;
                        cx.notify();
                    }
                })),
            );
            if au_enabled {
                let modes = [
                    crate::ui::MenuItem::new("每天定时"),
                    crate::ui::MenuItem::new("每 N 小时"),
                    crate::ui::MenuItem::new("每 N 分钟"),
                ];
                let (ae1, ae2, ae3) = (cx.entity(), cx.entity(), cx.entity());
                let au_sel = select_sized(
                    FIELD_H,
                    "app-imp-au-mode",
                    IconName::Clock,
                    modes.to_vec(),
                    a.import_au_mode_idx.min(2),
                    a.import_au_mode_open,
                    move |_, cx| {
                        ae1.update(cx, |this, cx| {
                            this.dock.apps.import_au_mode_open = !this.dock.apps.import_au_mode_open;
                            cx.notify();
                        });
                    },
                    move |i, window, cx| {
                        ae2.update(cx, |this, cx| {
                            this.dock.apps.import_au_mode_idx = i;
                            this.dock.apps.import_au_mode_open = false;
                            let def = match i {
                                1 => "6",
                                2 => "30",
                                _ => "03:00",
                            };
                            if let Some(inp) = this.dock.apps.import_au_val_in.clone() {
                                inp.update(cx, |s, cx| s.set_value(def, window, cx));
                            }
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        ae3.update(cx, |this, cx| {
                            this.dock.apps.import_au_mode_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                let val_hint = match a.import_au_mode_idx {
                    1 => "每隔多少小时，例如 6",
                    2 => "每隔多少分钟，例如 30",
                    _ => "每天检查时刻，例如 03:00",
                };
                let prune_old = svc.is_none_or(|s| s.auto_update.prune_old);
                let mut au_box = div()
                    .pl(px(12.0))
                    .py(px(10.0))
                    .pr(px(12.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_col()
                    .gap(px(10.0));
                if let Some(vi) = &a.import_au_val_in {
                    au_box = au_box.child(form_pair(
                        form_field("更新频率").child(au_sel),
                        form_field("时间 / 间隔").hint(val_hint).child(text_field(vi).mono(true)),
                    ));
                }
                au_box = au_box.child(
                    form_check(
                        "app-imp-au-prune",
                        prune_old,
                        "更新后自动清理旧镜像",
                        "释放不再被引用的旧版本镜像层",
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(s) = this
                            .dock
                            .apps
                            .import_plan
                            .as_mut()
                            .and_then(|p| p.spec.services.first_mut())
                        {
                            s.auto_update.prune_old = !s.auto_update.prune_old;
                            cx.notify();
                        }
                    })),
                );
                strat_col = strat_col.child(au_box);
            }
            let zd_check = form_check(
                "app-imp-zd",
                zd_enabled,
                "开启零中断蓝绿升级（zero_downtime）",
                if has_rw {
                    "当前服务存在可写存储挂载，不可开启零中断升级（移除可写挂载或改为只读后可开启）"
                } else {
                    "升级时先启新副本就绪后再切流下线旧副本，避免服务中断"
                },
            );
            let zd_el = if has_rw {
                zd_check.opacity(0.55)
            } else {
                zd_check.on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = this
                        .dock
                        .apps
                        .import_plan
                        .as_mut()
                        .and_then(|p| p.spec.services.first_mut())
                        && !s.has_writable_mounts()
                    {
                        s.auto_update.zero_downtime = !s.auto_update.zero_downtime;
                        cx.notify();
                    }
                }))
            };
            strat_col = strat_col.child(zd_el);
            body = body.child(form_field("切流与升级策略").child(strat_col));
        }

        scroll = scroll.child(body);

        let foot_msg = if let Some(e) = &a.import_err {
            Some((e.clone().into(), c::danger()))
        } else if running {
            Some(("正在服务器执行迁入与切流，请稍候…".into(), c::accent()))
        } else {
            None
        };

        let mut foot_btns: Vec<AnyElement> = Vec::new();
        if a.import_step == 0 {
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-rescan", None, "重新扫描", 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.dock.apps.import_scanning {
                            this.apps_start_import_scan(cx);
                        }
                    }))
                    .into_any_element(),
            );
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-cancel", None, "取消", 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.apps.import_open = false;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        } else {
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-back", None, "上一步", 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.dock.apps.import_running {
                            this.dock.apps.import_step = 0;
                            this.dock.apps.import_err = None;
                            cx.notify();
                        }
                    }))
                    .into_any_element(),
            );
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-cancel2", None, "取消", 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.dock.apps.import_running {
                            this.dock.apps.import_open = false;
                            cx.notify();
                        }
                    }))
                    .into_any_element(),
            );
            let can_submit = edge_ready && !running;
            foot_btns.push(
                pri_btn(
                    "app-imp-submit",
                    if running { "迁入中…" } else { "确认并迁入" },
                    can_submit,
                    running.then(|| "迁入中…".into()),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.apps_submit_import(cx);
                }))
                .into_any_element(),
            );
        }

        let foot = div()
            .px(px(18.0))
            .py(px(10.0))
            .border_t_1()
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
                    .when_some(foot_msg, |d, (msg, col): (SharedString, Rgba)| {
                        d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(col).truncate().child(msg))
                    }),
            )
            .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).children(foot_btns));

        let inner = div()
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(crate::ui::backdrop())
            .child(head)
            .child(scroll)
            .child(foot);

        Some(
            crate::ui::modal_bg(
                "app-import-dlg",
                720.0,
                c::bg(),
                cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" && !this.dock.apps.import_running {
                        this.dock.apps.import_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
                [inner.into_any_element()],
            )
            .into_any_element(),
        )
    }
}

fn disabled_form_check(label: &'static str, badge: &'static str, hint: &'static str) -> Div {
    div()
        .py(px(4.0))
        .px(px(8.0))
        .rounded(px(t::RADIUS_SM))
        .bg(c::field().opacity(0.6))
        .border_1()
        .border_color(c::border())
        .flex()
        .flex_row()
        .items_start()
        .gap(px(10.0))
        .child(
            div()
                .mt(px(2.0))
                .size(px(16.0))
                .flex_shrink_0()
                .rounded(px(4.0))
                .bg(c::idle_soft())
                .border_1()
                .border_color(c::border())
                .flex()
                .items_center()
                .justify_center()
                .child(icon(IconName::Lock, 10.0, c::ghost())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(label))
                        .child(
                            div()
                                .px(px(6.0))
                                .py(px(1.0))
                                .rounded_full()
                                .bg(c::warn_soft())
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::warn())
                                .child(badge),
                        ),
                )
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(hint)),
        )
}

fn apps_primary_btn(id: &'static str, ic: IconName, label: &'static str, h: f32) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(h))
        .px(px(13.0))
        .rounded(px(t::RADIUS_MD))
        .border_1()
        .border_color(rgba(0xA8A0FF59))
        .bg(crate::ui::glass_fill(0x8379F7FF, 0x6C62E8FF))
        .cursor_pointer()
        .hover(|s| s.bg(crate::ui::glass_fill(0x8E85FAFF, 0x776DF0FF)).border_color(rgba(0xC0BAFF73)))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .text_size(px(t::TYPE_CONTROL))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c::on_accent())
        .child(icon(ic, 13.0, c::on_accent()))
        .child(label)
}

fn apps_danger_btn(id: &'static str, ic: IconName, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(30.0))
        .px(px(11.0))
        .glass(t::RADIUS_MD, GlassStyle::CONTROL)
        .cursor_pointer()
        .hover(|s| s.bg(c::danger().opacity(0.14)).border_color(c::danger().opacity(0.45)).text_color(c::danger()))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .text_size(px(t::TYPE_CONTROL))
        .text_color(c::danger())
        .child(icon(ic, 13.0, c::danger()))
        .child(label)
}

fn row_btn(id: (&'static str, usize), ic: IconName, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(26.0))
        .px(px(8.5))
        .glass(t::RADIUS_SM, GlassStyle::CONTROL)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.5))
        .cursor_pointer()
        .hover(|s| {
            let g = GlassStyle::CONTROL;
            s.bg(crate::ui::glass_fill(g.hover_top, g.hover_bottom)).border_color(rgba(g.hover_border)).text_color(c::text())
        })
        .text_size(px(t::TYPE_CAPTION))
        .text_color(c::secondary())
        .child(icon(ic, 11.5, c::muted()))
        .child(label)
}

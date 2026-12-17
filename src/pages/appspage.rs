//! 单机「应用（App）」独立页面(`Page::Apps`)：
//! - 应用列表 + 边缘网络(`otter-edge`)就绪检查与旧版 host OpenResty 一键平滑迁移；
//! - 应用详情页（参考 zeabur-oss/zeabur）：概览与副本状态 / 域名与证书 / 容器与副本 / 环境变量 / 部署与回滚；
//! - 跨 Tab 统一草稿（`DraftBar`）+ 变更计划审阅（`AppPlan`）后原子下发。

use std::time::{Duration, Instant};

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputState, Textarea, TextareaState};

use super::super::*;
use crate::apps::{
    self, AppAutoUpdate, AppDomain, AppEnv, AppHealth, AppPlan, AppProxyRoute, AppRecord,
    AppService, AppSpec, AppsSnapshot, EdgeStatus, HealthKind, ImportCandidate, ImportPlan,
    MAX_REPLICAS,
};
use crate::crontasks::UpdateSchedule;
use crate::i18n::{is_en, tr};
use crate::ui::{Glass as _, GlassHover as _, GlassStyle};

/// 解析 `docker image inspect --format '{{json .Config.Entrypoint}}\n{{json .Config.Cmd}}'` 输出
fn parse_image_builtin_cmd(raw: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for line in raw.lines().take(2) {
        let t = line.trim();
        if t.is_empty() || t == "null" {
            continue;
        }
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(t) {
            for arg in arr {
                if arg.contains(' ') || arg.contains('\t') {
                    parts.push(format!("\"{}\"", arg.replace('"', "\\\"")));
                } else {
                    parts.push(arg);
                }
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

const TAG_LOAD: &str = "apps:load";
const TAG_APPLY: &str = "apps:apply";
const TAG_DEL: &str = "apps:del";
const TAG_MIGRATE: &str = "apps:migrate";
const TAG_LOGS: &str = "apps:logs";
const TAG_ACME_ADD: &str = "apps:acme_add";
const TAG_DNS_ADD: &str = "apps:dns_add";
const TAG_IMPORT_SCAN: &str = "apps:import_scan";
const TAG_IMPORT_RUN: &str = "apps:import_run";
const TAG_LOGD_STATUS: &str = "apps:logd_status";
const TAG_LOGD_INSTALL: &str = "apps:logd_install";
const TAG_LOGD_DISABLE: &str = "apps:logd_disable";
const TAG_LOGD_QUERY: &str = "apps:logd_query";
const TAG_IMG_CMD: &str = "apps:img_cmd";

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
    fn all() -> [(Self, &'static str, IconName); 3] {
        [
            (Self::Overview, tr("概览", "Overview"), IconName::Activity),
            (Self::Logs, tr("日志与终端", "Logs & Terminal"), IconName::ScrollText),
            (Self::Deployments, tr("部署历史", "Deployments"), IconName::RotateCw),
        ]
    }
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
    fn all() -> [(Self, &'static str); 5] {
        [
            (Self::All, tr("全部设置", "All Settings")),
            (Self::Compute, tr("计算与镜像", "Compute & Image")),
            (Self::AutoUpdate, tr("自动更新", "Auto-Update")),
            (Self::Health, tr("健康检查", "Health Check")),
            (Self::Storage, tr("存储挂载", "Storage Mounts")),
        ]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AccessMode {
    #[default]
    Domain,
    HostPort,
    Internal,
}

impl AccessMode {
    fn all() -> [(Self, &'static str, IconName); 3] {
        [
            (Self::Domain, tr("域名访问", "Domain"), IconName::Globe),
            (Self::HostPort, tr("IP + 端口", "IP + Port"), IconName::Network),
            (Self::Internal, tr("仅内网", "Internal Only"), IconName::Lock),
        ]
    }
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

#[derive(Clone)]
struct AppLogDraftRow {
    service_name: String,
    enabled: bool,
    mode_file: bool,
    paths_in: Entity<TextareaState>,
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
    /// 本次部署临时强制拉取最新镜像（提交后自动复位，不修改已保存的拉取策略）
    force_pull_once: bool,

    // 日志 Tab 状态（实时副本日志 + 全应用聚合日志 + otter-logd 历史归档检索）
    log_replica: Option<String>,
    log_all_services: bool,
    log_svc_filter: Option<String>,
    log_select_mode: bool,
    log_select_view: Option<crate::logview::LogView>,
    /// 默认 false = 开启「跟随最新」自动刷新并滚动到底部
    log_follow_paused: bool,
    log_last_asked: Option<Instant>,
    log_scroll: ScrollHandle,
    log_text: String,
    log_loading: bool,
    log_archive_mode: bool,
    logd_status: crate::logd::LogdStatus,
    logd_probing: bool,
    logd_busy: Option<&'static str>,
    logd_all_services: bool,
    /// 0=1h, 1=6h, 2=24h, 3=7d, 4=全部
    logd_range_idx: usize,
    /// 0=全部, 1=ERROR, 2=WARN+
    logd_level_idx: usize,
    logd_source_filter: Option<String>,
    logd_q_in: Option<Entity<InputState>>,
    logd_query_loading: bool,
    logd_result: crate::logd::ArchiveQueryResult,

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
    au_tag_policy_open: bool,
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
    mnt_err: Option<String>,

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
    create_cmd_custom: bool,
    /// 从服务器本地镜像解析出的内置 ENTRYPOINT / CMD
    create_builtin_cmd: Option<String>,
    create_builtin_cmd_img: String,
    create_builtin_cmd_loading: bool,
    create_restart_idx: usize,
    create_restart_open: bool,
    create_pull_idx: usize,
    create_pull_open: bool,
    create_extra_nets: Vec<String>,
    create_ipv6: bool,
    create_sync_tz: bool,
    /// 是否开启日志归档（新建第 1 步与应用内服务表单共用）
    create_log_stdout: bool,
    /// false=容器日志（stdout/stderr，默认）；true=容器内指定目录/文件
    create_log_mode_file: bool,
    create_log_files_in: Option<Entity<TextareaState>>,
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
    create_au_tag_policy_idx: usize,
    create_au_tag_policy_open: bool,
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
    /// 新建应用两步向导：0=应用信息，1=配置服务（支持添加多个服务）
    create_step: u8,
    /// 两步向导第 2 步中已配置好的服务列表
    create_wizard_services: Vec<AppService>,
    /// 非空时表示当前表单正在编辑 `create_wizard_services[idx]`；None 表示正在配置新服务
    create_wizard_editing_idx: Option<usize>,
    /// 非空时表示抽屉正处于「向已有应用添加新服务」模式（目标 app_id）
    create_add_to_app: Option<String>,

    // 轻量「编辑应用」弹窗（应用级元数据：名称 + 日志归档入口）
    edit_app_id: Option<String>,
    edit_app_name_in: Option<Entity<InputState>>,
    edit_app_err: Option<String>,

    // 按服务独立控制的「应用日志聚合配置」弹窗
    log_cfg_app_id: Option<String>,
    log_cfg_rows: Vec<AppLogDraftRow>,
    log_cfg_max_mb: u32,
    log_cfg_err: Option<String>,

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
        let (r_load, r_apply, r_del, r_mig, r_logs, r_acme, r_dns, r_imp_scan, r_imp_run, r_logd_st, r_logd_inst, r_logd_dis, r_logd_q, r_img_cmd) = {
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
                d.db_take(TAG_LOGD_STATUS),
                d.db_take(TAG_LOGD_INSTALL),
                d.db_take(TAG_LOGD_DISABLE),
                d.db_take(TAG_LOGD_QUERY),
                d.db_take(TAG_IMG_CMD),
            )
        };
        if let Some(res) = r_img_cmd {
            self.dock.apps.create_builtin_cmd_loading = false;
            self.dock.apps.create_builtin_cmd = res.ok().and_then(|out| parse_image_builtin_cmd(&out));
            cx.notify();
        }
        // 新建/编辑服务抽屉打开时，按当前镜像名自动查询镜像内置 ENTRYPOINT / CMD
        if self.dock.apps.create_open && !self.dock.apps.create_builtin_cmd_loading {
            let cur_img = self
                .dock
                .apps
                .create_img_in
                .as_ref()
                .map(|i| i.read(cx).value().trim().to_string())
                .unwrap_or_default();
            if cur_img != self.dock.apps.create_builtin_cmd_img {
                self.dock.apps.create_builtin_cmd_img = cur_img.clone();
                self.dock.apps.create_builtin_cmd = None;
                if !cur_img.is_empty() && !cur_img.contains('\'') && !cur_img.contains('\n') {
                    if let Some(d) = self.apps_docker() {
                        let script = format!(
                            "docker image inspect --format '{{{{json .Config.Entrypoint}}}}\n{{{{json .Config.Cmd}}}}' '{}' 2>/dev/null || true",
                            cur_img
                        );
                        d.root_run(TAG_IMG_CMD, script, 10);
                        self.dock.apps.create_builtin_cmd_loading = true;
                    }
                }
            }
        }
        if let Some(res) = r_logd_st {
            self.dock.apps.logd_probing = false;
            if let Ok(out) = res {
                let st = crate::logd::parse_status(&out);
                let active_now = st.active;
                self.dock.apps.logd_status = st;
                if active_now
                    && self.dock.apps.log_archive_mode
                    && let Some(draft) = self.dock.apps.draft.clone()
                {
                    let svc_name = (!self.dock.apps.logd_all_services)
                        .then(|| draft.services.get(self.dock.apps.active_svc).map(|s| s.name.clone()))
                        .flatten();
                    self.apps_logd_query(draft.id, svc_name, cx);
                }
            }
            cx.notify();
        }
        if let Some(res) = r_logd_inst {
            self.dock.apps.logd_busy = None;
            match res {
                Ok(_) => {
                    self.dock.notice = Some((tr("otter-logd 日志聚合服务已安装并启动", "otter-logd log aggregation service installed and started").into(), Instant::now()));
                    self.apps_logd_probe();
                }
                Err(e) => {
                    self.dock.notice = Some(((if is_en() { format!("Failed to install otter-logd: {e}") } else { format!("安装 otter-logd 失败：{e}") }).into(), Instant::now()));
                }
            }
            cx.notify();
        }
        if let Some(res) = r_logd_dis {
            self.dock.apps.logd_busy = None;
            if res.is_ok() {
                self.dock.notice = Some((tr("已停止 otter-logd 日志聚合服务（已有日志保留）", "Stopped otter-logd log aggregation service (existing logs kept)").into(), Instant::now()));
                self.apps_logd_probe();
            }
            cx.notify();
        }
        if let Some(res) = r_logd_q {
            self.dock.apps.logd_query_loading = false;
            match res {
                Ok(out) => {
                    self.dock.apps.logd_result = crate::logd::parse_query_result(&out);
                }
                Err(e) => {
                    self.dock.apps.logd_result = crate::logd::ArchiveQueryResult {
                        error: Some(if is_en() { format!("Query failed: {e}") } else { format!("查询失败：{e}") }),
                        ..Default::default()
                    };
                }
            }
            cx.notify();
        }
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
                        self.dock.notice = Some((tr("ACME 账号已注册并同步到「网站」", "ACME account registered and synced to Websites").into(), Instant::now()));
                        self.apps_load();
                    }
                }
                Err(e) => {
                    self.dock.apps.acme_modal_err = Some(if is_en() { format!("Registration failed: {e}") } else { format!("注册失败：{e}") });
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
                    self.dock.notice = Some((tr("DNS 账号已保存并同步到「网站」", "DNS account saved and synced to Websites").into(), Instant::now()));
                    self.apps_load();
                }
                Err(e) => {
                    self.dock.apps.dns_modal_err = Some(if is_en() { format!("Save failed: {e}") } else { format!("保存失败：{e}") });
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
                    self.dock.notice = Some((tr("镜像仓库登录成功，已与「镜像仓库」页同步", "Registry login succeeded and synced with Registries page").into(), Instant::now()));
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
                Ok(out) => {
                    if self.dock.apps.log_text != out {
                        self.dock.apps.log_text = out;
                        if !self.dock.apps.log_follow_paused && !self.dock.apps.log_select_mode {
                            self.dock.apps.log_scroll.scroll_to_bottom();
                        }
                    }
                }
                Err(e) => self.dock.apps.log_text = if is_en() { format!("Failed to read logs: {e}") } else { format!("读取日志失败：{e}") },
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
                    self.dock.apps.create_open = false;
                    self.dock.apps.create_edit_target = None;
                    self.dock.apps.create_add_to_app = None;
                    self.dock.apps.create_edit_orig_env.clear();
                    self.dock.apps.create_wizard_services.clear();
                    self.dock.apps.create_wizard_editing_idx = None;
                    self.dock.apps.create_err = None;
                    self.dock.apps.draft = None;
                    self.dock.apps.form_synced_for = None;
                    self.apps_load();
                    if let Some(d) = self.apps_docker() {
                        d.refresh();
                    }
                    self.dock.notice = Some((tr("应用配置已部署生效", "App configuration deployed").into(), Instant::now()));
                }
                Err(e) => {
                    if self.dock.apps.create_open {
                        self.dock.apps.create_err = Some(if is_en() { format!("Deployment failed: {e}") } else { format!("部署失败：{e}") });
                    }
                    self.dock.notice = Some(((if is_en() { format!("Deployment failed: {e}") } else { format!("部署失败：{e}") }).into(), Instant::now()));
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
                    self.dock.notice = Some((tr("应用已删除", "App deleted").into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some(((if is_en() { format!("Failed to delete app: {e}") } else { format!("删除应用失败：{e}") }).into(), Instant::now()));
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
                    self.dock.notice = Some((tr("OpenResty 已平滑迁移至 otter-edge 边缘网络", "OpenResty smoothly migrated to otter-edge network").into(), Instant::now()));
                }
                Err(e) => {
                    self.dock.notice = Some(((if is_en() { format!("Migration failed: {e}") } else { format!("迁移失败：{e}") }).into(), Instant::now()));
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
                            self.dock.apps.import_scan_err = Some(if is_en() {
                                format!("Service \"{norm}\" not found in importable services (may be a managed app or infrastructure container); please select from the list below")
                            } else {
                                format!("未在可迁入服务中找到「{norm}」（可能为受管应用或基础设施容器），请从下方列表选择")
                            });
                        }
                    }
                }
                Err(e) => {
                    self.dock.apps.import_scan_err = Some(if is_en() { format!("Scan failed: {e}") } else { format!("扫描失败：{e}") });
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
                        tr("服务已迁入应用并生效；如服务器运行了 Watchtower，请将该旧服务移出监控", "Service imported and active; if Watchtower is running, remove the old container from its scope").into(),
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
                    let msg = if is_en() { format!("Import failed (auto-rolled back): {clean}") } else { format!("迁入失败（已触发自动回滚）：{clean}") };
                    self.dock.apps.import_err = Some(msg.clone());
                    self.dock.apps.create_err = Some(msg);
                }
            }
            cx.notify();
        }

        if self.dock.apps.import_open && self.dock.apps.import_inputs_dirty {
            self.apps_sync_import_inputs(window, cx);
        }

        if self.dock.apps.open_app.is_some() {
            self.web_ensure_loaded();
        }
        if self.dock.apps.open_app.is_some()
            && !self.dock.apps.logd_status.checked
            && !self.dock.apps.logd_probing
            && self.apps_docker().is_some_and(|d| d.status() == crate::sftp::Status::Ready)
        {
            self.apps_logd_probe();
        }

        if self.dock.apps.logd_q_in.is_none() && self.dock.apps.tab == AppTab::Logs && self.dock.apps.log_archive_mode {
            let qi = cx.new(|cx| InputState::new(window, cx).placeholder(tr("搜索关键词（不区分大小写）", "Search keyword (case-insensitive)")));
            self.dock.apps.logd_q_in = Some(qi);
        }

        // 划词复制模式：把当前可见日志同步到只读 LogView（支持鼠标自由框选与 Cmd+C）
        if self.dock.apps.tab == AppTab::Logs && self.dock.apps.log_select_mode {
            let text = self.apps_current_log_plain_text();
            if self.dock.apps.log_select_view.is_none() {
                self.dock.apps.log_select_view = Some(crate::logview::LogView::new(window, cx));
            }
            if let Some(v) = self.dock.apps.log_select_view.as_mut() {
                v.set(&text, false, window, cx);
            }
        }

        // 实时日志「跟随最新」自动刷新（默认开启，按 prefs::ctlog_secs() 间隔静默拉取）
        if self.apps_log_due()
            && let Some(d) = self.dock.apps.draft.clone()
        {
            if self.dock.apps.log_all_services {
                self.apps_fetch_all_logs(&d, cx);
            } else if let Some(s) = d.services.get(self.dock.apps.active_svc) {
                let cts = self.apps_service_containers(&d.id, &s.name);
                let target = self
                    .dock
                    .apps
                    .log_replica
                    .clone()
                    .filter(|n| cts.iter().any(|c| c.name == *n))
                    .or_else(|| cts.first().map(|c| c.name.clone()));
                if let Some(cname) = target {
                    self.apps_fetch_logs(cname, cx);
                }
            }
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
        let img = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 nginx:alpine 或 ghcr.io/org/app:latest", "e.g. nginx:alpine or ghcr.io/org/app:latest")));
        img.update(cx, |s, cx| s.set_value(&svc.image, window, cx));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 8080，0 表示无 HTTP 端口", "e.g. 8080, 0 if no HTTP port")));
        port.update(cx, |s, cx| s.set_value(&svc.container_port.to_string(), window, cx));
        let hport = cx.new(|cx| InputState::new(window, cx).placeholder(tr("留空或 0 表示不映射宿主机端口", "Blank or 0 for no host port mapping")));
        if svc.host_port > 0 {
            hport.update(cx, |s, cx| s.set_value(&svc.host_port.to_string(), window, cx));
        }
        let cmd_i = cx.new(|cx| InputState::new(window, cx).placeholder(tr("可选，如 node dist/server.js 或 --appendonly yes", "Optional, e.g. node dist/server.js or --appendonly yes")));
        if !svc.command.is_empty() {
            cmd_i.update(cx, |s, cx| s.set_value(&svc.command, window, cx));
        }
        let cpu = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制", "Unlimited")));
        if let Some(v) = svc.cpu_limit {
            cpu.update(cx, |s, cx| s.set_value(&format!("{v}"), window, cx));
        }
        let mem = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制（单位 MB）", "Unlimited (MB)")));
        if let Some(v) = svc.memory_mb {
            mem.update(cx, |s, cx| s.set_value(&v.to_string(), window, cx));
        }
        let dh = cx.new(|cx| InputState::new(window, cx).placeholder("app.example.com"));
        let dr = cx.new(|cx| InputState::new(window, cx).placeholder(tr("可选，如 example.com（301/302 跳转目标）", "Optional, e.g. example.com (301/302 redirect target)")));
        let da = cx.new(|cx| InputState::new(window, cx).placeholder(tr("可选，格式 user:password（Basic Auth）", "Optional, format user:password (Basic Auth)")));
        let ek = cx.new(|cx| InputState::new(window, cx).placeholder("KEY"));
        let ev = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
        let eraw = cx.new(|cx| TextareaState::new(window, cx).placeholder(tr("每行一条 KEY=VALUE，支持 # 注释与 export 前缀", "One KEY=VALUE per line; supports # comments and export prefix")).rows(8));
        eraw.update(cx, |s, cx| s.set_value(&apps::format_dotenv(&svc.env), window, cx));
        let ms = cx.new(|cx| InputState::new(window, cx).placeholder(tr("宿主机路径(./data、/data/app)或卷名", "Host path (./data, /data/app) or volume name")));
        let mt = cx.new(|cx| InputState::new(window, cx).placeholder(tr("容器内路径，如 /app/data", "Container path, e.g. /app/data")));

        let h_tgt = cx.new(|cx| InputState::new(window, cx).placeholder(tr("/health 或自定义探测命令", "/health or custom probe command")));
        h_tgt.update(cx, |s, cx| s.set_value(&svc.health.target, window, cx));
        let h_port = cx.new(|cx| InputState::new(window, cx).placeholder(tr("0 表示沿用容器端口", "0 to use container port")));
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
        let au_val = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 03:00 或 6", "e.g. 03:00 or 6")));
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

    /// 应用实时日志处于前台且开启了「跟随最新」且到达刷新间隔时返回 true，驱动自动刷新
    pub(crate) fn apps_log_due(&self) -> bool {
        let a = &self.dock.apps;
        if self.page != Page::Apps
            || self.demo
            || a.open_app.is_none()
            || a.tab != AppTab::Logs
            || a.log_archive_mode
            || a.log_follow_paused
            || a.log_select_mode
        {
            return false;
        }
        let interval = if a.log_loading {
            Duration::from_secs(40)
        } else {
            Duration::from_secs(crate::prefs::ctlog_secs())
        };
        match a.log_last_asked {
            None => false,
            Some(t) => t.elapsed() >= interval,
        }
    }

    fn apps_fetch_logs(&mut self, cname: String, cx: &mut Context<Self>) {
        self.dock.apps.log_all_services = false;
        self.dock.apps.log_svc_filter = None;
        self.dock.apps.log_replica = Some(cname.clone());
        self.dock.apps.log_last_asked = Some(Instant::now());
        if self.demo {
            self.dock.apps.log_text = if is_en() { format!("[demo] {cname} is running…\n2026-12-10T15:30:00Z listening on :80") } else { format!("[demo] {cname} 正在运行中…\n2026-12-10T15:30:00Z listening on :80") };
            cx.notify();
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        let cmd = format!("docker logs --timestamps --tail 200 {} 2>&1", crate::sysops::quote(&cname));
        d.root_run(TAG_LOGS, cmd, 20);
        self.dock.apps.log_loading = true;
        cx.notify();
    }

    /// 聚合拉取整个应用所有服务容器日志 + 关联域名网站日志（OpenResty access/error），由客户端统一按 UTC 时间戳精确归并排序。
    fn apps_fetch_all_logs(&mut self, spec: &AppSpec, cx: &mut Context<Self>) {
        self.dock.apps.log_all_services = true;
        self.dock.apps.log_last_asked = Some(Instant::now());
        let mut targets: Vec<(String, String)> = Vec::new();
        // (host, domain_site_name) 优先读新版按域名独立日志，再回落旧版 {host}.access.log
        let mut hosts: Vec<(String, String)> = Vec::new();
        for s in &spec.services {
            for ct in self.apps_service_containers(&spec.id, &s.name) {
                targets.push((s.name.clone(), ct.name.clone()));
            }
            for dm in &s.domains {
                let h = dm.host.trim();
                if !h.is_empty() && !hosts.iter().any(|(x, _)| x == h) {
                    hosts.push((h.to_string(), apps::domain_site_name(&spec.id, &s.name, h)));
                }
            }
        }
        if self.demo {
            let mut demo_lines = Vec::new();
            for (idx, s) in spec.services.iter().enumerate() {
                demo_lines.push(format!("@@SVC\t{}", s.name));
                demo_lines.push(format!(
                    "2026-12-12T13:50:0{idx}.120Z INFO service started on :{}",
                    s.container_port
                ));
                demo_lines.push(format!(
                    "2026-12-12T13:50:1{idx}.450Z INFO healthcheck ok (200)"
                ));
            }
            if let Some((h, _)) = hosts.first() {
                demo_lines.push(format!("@@WEB\t{h}\taccess"));
                demo_lines.push("172.18.0.1 - - [12/Dec/2026:13:50:12 +0000] \"GET /api/health HTTP/1.1\" 200 18 \"-\" \"Mozilla/5.0\"".to_string());
            }
            self.dock.apps.log_text = demo_lines.join("\n");
            self.dock.apps.log_loading = false;
            cx.notify();
            return;
        }
        if targets.is_empty() && hosts.is_empty() {
            self.dock.apps.log_text.clear();
            self.dock.apps.log_loading = false;
            cx.notify();
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        let per_ct = (400 / targets.len().max(1)).clamp(80, 200);
        let mut script_parts: Vec<String> = Vec::new();
        for (svc_name, ct_name) in &targets {
            script_parts.push(format!(
                "printf '@@SVC\\t%s\\n' {}\ndocker logs --timestamps --tail {per_ct} {} 2>&1 || true",
                crate::sysops::quote(svc_name),
                crate::sysops::quote(ct_name),
            ));
        }
        if !hosts.is_empty() {
            let per_web = (200 / hosts.len().max(1)).clamp(40, 120);
            let per_err = (80 / hosts.len().max(1)).clamp(20, 50);
            script_parts.push(format!(
                "W={w}; [ -f \"$W/target.env\" ] && . \"$W/target.env\"; N=${{OT_CONTAINER:-{c}}}",
                w = crate::srvdata::WEB,
                c = crate::web::CONTAINER,
            ));
            let mut read_site_files: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (h, sname) in &hosts {
                let acc_new = format!("{sname}.access.log");
                let err_new = format!("{sname}.error.log");
                let acc_old = format!("{h}.access.log");
                let err_old = format!("{h}.error.log");
                let allow_new = read_site_files.insert(sname.clone());
                let acc_cmd = if allow_new {
                    format!(
                        "(docker exec \"$N\" tail -n {per_web} /var/log/nginx/{an} 2>/dev/null || tail -n {per_web} \"$W/logs/\"{an} 2>/dev/null || docker exec \"$N\" tail -n {per_web} /var/log/nginx/{ao} 2>/dev/null || tail -n {per_web} \"$W/logs/\"{ao} 2>/dev/null) || true",
                        an = crate::sysops::quote(&acc_new),
                        ao = crate::sysops::quote(&acc_old),
                    )
                } else {
                    format!(
                        "(docker exec \"$N\" tail -n {per_web} /var/log/nginx/{ao} 2>/dev/null || tail -n {per_web} \"$W/logs/\"{ao} 2>/dev/null) || true",
                        ao = crate::sysops::quote(&acc_old),
                    )
                };
                let err_cmd = if allow_new {
                    format!(
                        "(docker exec \"$N\" tail -n {per_err} /var/log/nginx/{en} 2>/dev/null || tail -n {per_err} \"$W/logs/\"{en} 2>/dev/null || docker exec \"$N\" tail -n {per_err} /var/log/nginx/{eo} 2>/dev/null || tail -n {per_err} \"$W/logs/\"{eo} 2>/dev/null) || true",
                        en = crate::sysops::quote(&err_new),
                        eo = crate::sysops::quote(&err_old),
                    )
                } else {
                    format!(
                        "(docker exec \"$N\" tail -n {per_err} /var/log/nginx/{eo} 2>/dev/null || tail -n {per_err} \"$W/logs/\"{eo} 2>/dev/null) || true",
                        eo = crate::sysops::quote(&err_old),
                    )
                };
                script_parts.push(format!("printf '@@WEB\\t%s\\taccess\\n' {}\n{acc_cmd}", crate::sysops::quote(h)));
                script_parts.push(format!("printf '@@WEB\\t%s\\terror\\n' {}\n{err_cmd}", crate::sysops::quote(h)));
            }
        }
        let script = script_parts.join("\n");
        d.root_run(TAG_LOGS, script, 25);
        self.dock.apps.log_loading = true;
        cx.notify();
    }

    /// 导出当前日志视图（实时或历史归档，含当前筛选）的纯文本，供「划词复制」与「复制全部」共用。
    fn apps_current_log_plain_text(&self) -> String {
        let a = &self.dock.apps;
        if a.log_archive_mode {
            return a
                .logd_result
                .entries
                .iter()
                .map(|e| format!("[{}] [{}] {}", crate::logd::fmt_ts_short(e.ts_ms), e.service, e.msg))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if a.log_all_services {
            let lines = parse_global_log_output(&a.log_text);
            return lines
                .into_iter()
                .filter(|l| a.log_svc_filter.as_deref().is_none_or(|f| l.svc == f))
                .map(|l| match l.ts_ms {
                    Some(ms) => format!("[{}] [{}] {}", crate::logd::fmt_ts_short(ms), l.svc, l.msg),
                    None => format!("[{}] {}", l.svc, l.msg),
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        let svc_name = a
            .draft
            .as_ref()
            .and_then(|d| d.services.get(a.active_svc))
            .map(|s| s.name.as_str())
            .unwrap_or("service");
        a.log_text
            .lines()
            .map(|raw| {
                if let Some((head_tok, rest)) = raw.split_once(' ')
                    && let Some(ms) = parse_rfc3339_ms(head_tok)
                {
                    format!("[{}] [{}] {}", crate::logd::fmt_ts_short(ms), svc_name, rest)
                } else {
                    raw.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn apps_logd_probe(&mut self) {
        if self.demo {
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_LOGD_STATUS, crate::logd::status_script(), 10);
        self.dock.apps.logd_probing = true;
    }

    /// 一键为整个应用开启日志归档：若服务器未启用 otter-logd 则自动安装启动，并将该应用下所有服务开启 stdout/stderr 采集。
    fn apps_enable_log_archive_for_app(&mut self, app_id: String, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据，不会修改服务器", "Demo mode: server will not be modified").into(), Instant::now()));
            cx.notify();
            return;
        }
        if !self.dock.apps.logd_status.active {
            self.apps_logd_install(cx);
        }
        let Some(mut spec) = self
            .dock
            .apps
            .snap
            .apps
            .iter()
            .find_map(|r| r.spec.as_ref().filter(|s| s.id == app_id).cloned())
        else {
            return;
        };
        let mut changed = false;
        for s in &mut spec.services {
            if !s.log_collect.capture_stdout {
                s.log_collect.capture_stdout = true;
                changed = true;
            }
        }
        if changed {
            self.apps_submit_apply(spec, cx);
        }
    }

    fn apps_logd_install(&mut self, cx: &mut Context<Self>) {
        if self.demo || self.dock.apps.logd_busy.is_some() {
            return;
        }
        let arch = if !self.dock.apps.logd_status.arch.is_empty() {
            self.dock.apps.logd_status.arch.clone()
        } else {
            self.dock
                .mon
                .as_ref()
                .map(|m| m.now.host.arch.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "x86_64".into())
        };
        let Some(b64) = crate::logd::logd_base64(&arch) else {
            self.dock.notice = Some(((if is_en() { format!("This build does not bundle an otter-logd binary for {arch}") } else { format!("当前版本未内嵌 {arch} 架构的 otter-logd 二进制") }).into(), Instant::now()));
            cx.notify();
            return;
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run_in(TAG_LOGD_INSTALL, crate::logd::install_script(14, 2048), b64, 90);
        self.dock.apps.logd_busy = Some(tr("正在安装并启动 otter-logd…", "Installing & starting otter-logd…"));
        cx.notify();
    }

    fn apps_logd_disable(&mut self, cx: &mut Context<Self>) {
        if self.demo || self.dock.apps.logd_busy.is_some() {
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_LOGD_DISABLE, crate::logd::disable_script(), 20);
        self.dock.apps.logd_busy = Some(tr("正在停止 otter-logd…", "Stopping otter-logd…"));
        cx.notify();
    }

    fn apps_logd_query(&mut self, app_id: String, svc_name: Option<String>, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        let Some(d) = self.apps_docker() else { return };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|x| x.as_millis() as i64)
            .unwrap_or(0);
        let since_ms = match self.dock.apps.logd_range_idx {
            0 => Some(now_ms - 3_600_000),
            1 => Some(now_ms - 6 * 3_600_000),
            2 => Some(now_ms - 24 * 3_600_000),
            3 => Some(now_ms - 7 * 86_400_000),
            _ => None,
        };
        let level = match self.dock.apps.logd_level_idx {
            1 => Some("error".to_string()),
            2 => Some("error,warn".to_string()),
            _ => None,
        };
        let keyword = self
            .dock
            .apps
            .logd_q_in
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .filter(|s| !s.is_empty());
        let req = crate::logd::ArchiveQueryReq {
            app: app_id,
            service: svc_name,
            source: self.dock.apps.logd_source_filter.clone(),
            since_ms,
            until_ms: None,
            level,
            keyword,
            limit: 300,
        };
        d.root_run(TAG_LOGD_QUERY, crate::logd::query_script(&req), 20);
        self.dock.apps.logd_query_loading = true;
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
        let id = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 shop（小写字母、数字、-）", "e.g. shop (lowercase letters, digits, -)")));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 商城系统", "e.g. Storefront")));
        let svc = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 web 或 api", "e.g. web or api")));
        let img = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 nginx:alpine 或 ghcr.io/org/app:latest", "e.g. nginx:alpine or ghcr.io/org/app:latest")));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 80 或 8080", "e.g. 80 or 8080")));
        let hport = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 8080", "e.g. 8080")));
        let cmd_i = cx.new(|cx| InputState::new(window, cx).placeholder(tr("可选，如 node dist/server.js 或 --appendonly yes", "Optional, e.g. node dist/server.js or --appendonly yes")));
        let cpu = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制，例如 0.5 或 2", "Unlimited, e.g. 0.5 or 2")));
        let mem = cx.new(|cx| InputState::new(window, cx).placeholder(tr("不限制，例如 512", "Unlimited, e.g. 512")));
        let dh = cx.new(|cx| InputState::new(window, cx).placeholder("app.example.com"));
        let eraw = cx.new(|cx| TextareaState::new(window, cx).placeholder(tr("每行一条 KEY=VALUE，支持 # 注释（统一存为 0600 机密文件）", "One KEY=VALUE per line; supports # comments (stored in 0600 secret file)")).rows(5));
        let au_val = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 03:00 或 6", "e.g. 03:00 or 6")));
        au_val.update(cx, |s, cx| s.set_value("03:00", window, cx));
        let hc_tgt = cx.new(|cx| InputState::new(window, cx).placeholder(tr("/health 或自定义探测命令", "/health or custom probe command")));
        hc_tgt.update(cx, |s, cx| s.set_value("/", window, cx));
        let hc_port = cx.new(|cx| InputState::new(window, cx).placeholder(tr("0 表示沿用容器端口", "0 to use container port")));
        hc_port.update(cx, |s, cx| s.set_value("0", window, cx));
        let hc_int = cx.new(|cx| InputState::new(window, cx).placeholder("15"));
        hc_int.update(cx, |s, cx| s.set_value("15", window, cx));
        let hc_to = cx.new(|cx| InputState::new(window, cx).placeholder("5"));
        hc_to.update(cx, |s, cx| s.set_value("5", window, cx));
        let hc_ret = cx.new(|cx| InputState::new(window, cx).placeholder("3"));
        hc_ret.update(cx, |s, cx| s.set_value("3", window, cx));
        let ms = cx.new(|cx| InputState::new(window, cx).placeholder(tr("宿主机路径(./data、/data/app)或卷名", "Host path (./data, /data/app) or volume name")));
        let mt = cx.new(|cx| InputState::new(window, cx).placeholder(tr("容器内路径，如 /app/data", "Container path, e.g. /app/data")));
        let log_files = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(tr("可选，每行一条容器内日志路径或通配符，例如：\n/data/logs/*.log\n/var/log/nginx/error.log", "Optional, one container log path or glob per line, e.g.:\n/data/logs/*.log\n/var/log/nginx/error.log"))
                .rows(3)
        });

        let a = &mut self.dock.apps;
        a.create_id_in = Some(id);
        a.create_name_in = Some(name);
        a.create_svc_in = Some(svc);
        a.create_img_in = Some(img);
        a.create_port_in = Some(port);
        a.create_cmd_in = Some(cmd_i);
        a.create_cmd_custom = false;
        a.create_builtin_cmd = None;
        a.create_builtin_cmd_img.clear();
        a.create_builtin_cmd_loading = false;
        a.mnt_err = None;
        a.force_pull_once = false;
        a.create_restart_idx = 0;
        a.create_restart_open = false;
        a.create_pull_idx = 0;
        a.create_pull_open = false;
        a.create_extra_nets.clear();
        a.create_ipv6 = false;
        a.create_sync_tz = false;
        a.create_log_stdout = true;
        a.create_log_mode_file = false;
        a.create_log_files_in = Some(log_files);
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
        a.create_au_tag_policy_idx = 0;
        a.create_au_tag_policy_open = false;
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
        a.create_step = 0;
        a.create_wizard_services.clear();
        a.create_wizard_editing_idx = None;
        a.create_add_to_app = None;
        a.create_open = true;
        cx.notify();
    }

    /// 打开轻量「编辑应用」弹窗（修改应用名称，并可直达各服务日志归档独立配置）。
    fn apps_open_edit_app(&mut self, app_id: String, window: &mut Window, cx: &mut Context<Self>) {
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
        let name_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 商城系统", "e.g. Storefront")));
        name_in.update(cx, |s, cx| s.set_value(&spec.name, window, cx));
        self.dock.apps.edit_app_id = Some(spec.id);
        self.dock.apps.edit_app_name_in = Some(name_in);
        self.dock.apps.edit_app_err = None;
        cx.notify();
    }

    /// 打开「应用日志归档配置」弹窗：按服务独立控制开关与获取方式（容器日志 vs 容器内指定目录）。
    fn apps_open_log_cfg(&mut self, app_id: String, window: &mut Window, cx: &mut Context<Self>) {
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
        let logd_active = self.dock.apps.logd_status.active;
        let rows: Vec<AppLogDraftRow> = spec
            .services
            .iter()
            .map(|s| {
                let has_files = !s.log_collect.file_paths.is_empty();
                let svc_on = s.log_collect.capture_stdout || has_files;
                // 若服务器尚未开启 otter-logd，打开弹窗时默认全勾开启（默认容器日志），用户可直接微调后一键确认
                let enabled = if !logd_active { true } else { svc_on };
                let mode_file = has_files && !s.log_collect.capture_stdout;
                let ta = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder(tr("例如 /data/logs 或 /var/log/app/*.log", "e.g. /data/logs or /var/log/app/*.log"))
                        .rows(2)
                });
                if has_files {
                    let joined = s.log_collect.file_paths.join("\n");
                    ta.update(cx, |st, cx| st.set_value(&joined, window, cx));
                }
                AppLogDraftRow {
                    service_name: s.name.clone(),
                    enabled,
                    mode_file,
                    paths_in: ta,
                }
            })
            .collect();
        self.dock.apps.edit_app_id = None;
        self.dock.apps.log_cfg_app_id = Some(spec.id);
        self.dock.apps.log_cfg_rows = rows;
        self.dock.apps.log_cfg_max_mb = spec.log_max_mb;
        self.dock.apps.log_cfg_err = None;
        cx.notify();
    }

    /// 打开完整「服务配置抽屉」向已有应用追加一个新服务。
    fn apps_open_add_svc_drawer(&mut self, app_id: String, window: &mut Window, cx: &mut Context<Self>) {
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
        a.create_step = 1;
        a.create_add_to_app = Some(spec.id);
        a.create_access_mode = AccessMode::Internal;
        a.create_more_open = true;
        a.create_err = None;
        cx.notify();
    }

    /// 将指定 `AppService` 回填到服务配置抽屉的全部表单控件。
    fn apps_load_service_into_form(&mut self, svc: &AppService, window: &mut Window, cx: &mut Context<Self>) {
        let a = &mut self.dock.apps;
        if let Some(i) = a.create_svc_in.clone() {
            let v = svc.name.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_img_in.clone() {
            let v = svc.image.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = a.create_port_in.clone() {
            let v = if svc.container_port > 0 { svc.container_port.to_string() } else { String::new() };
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
        a.create_cmd_custom = !svc.command.trim().is_empty();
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
        a.create_access_mode = if !svc.domains.is_empty() {
            AccessMode::Domain
        } else if svc.host_port > 0 {
            AccessMode::HostPort
        } else {
            AccessMode::Internal
        };
        a.create_domains = svc.domains.clone();
        a.create_dom_add_open = false;
        a.create_dom_cert_open = None;
        a.create_dom_acme_open = None;
        a.create_routes = vec![AppProxyRoute::for_service("/", &svc.name)];
        if let Some(i) = a.dom_host_in.clone() {
            i.update(cx, |s, cx| s.set_value("", window, cx));
        }
        a.create_mounts = svc.mounts.clone();
        a.create_extra_nets = svc.extra_networks.clone();
        a.create_ipv6 = svc.ipv6;
        a.create_restart_idx = restart_idx;
        a.create_pull_idx = pull_idx;
        a.create_sync_tz = svc.sync_timezone;
        a.create_log_stdout = svc.log_collect.capture_stdout || !svc.log_collect.file_paths.is_empty();
        a.create_log_mode_file = !svc.log_collect.file_paths.is_empty() && !svc.log_collect.capture_stdout;
        if let Some(ta) = a.create_log_files_in.clone() {
            let v = svc.log_collect.file_paths.join("\n");
            ta.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        a.create_auto_update = svc.auto_update.enabled;
        a.create_au_mode_idx = au_mode_idx;
        a.create_au_tag_policy_idx = apps::tag_policy_idx(&svc.auto_update.tag_policy);
        a.create_au_tag_policy_open = false;
        a.create_au_prune = svc.auto_update.prune_old;
        a.create_au_zero_downtime = svc.auto_update.zero_downtime;
        a.create_hc_kind = svc.health.kind;
    }

    /// 重置服务配置抽屉中的单服务表单（保留应用名/ID 和已暂存的向导服务列表）。
    fn apps_reset_service_form(&mut self, default_access: AccessMode, window: &mut Window, cx: &mut Context<Self>) {
        let mut blank = AppService {
            name: String::new(),
            image: String::new(),
            replicas: 1,
            container_port: 0,
            ..Default::default()
        };
        blank.health.target = "/".into();
        self.apps_load_service_into_form(&blank, window, cx);
        self.dock.apps.create_access_mode = default_access;
        self.dock.apps.create_err = None;
    }

    /// 从当前抽屉表单读取并校验一个完整的 `AppService`。
    fn apps_read_service_form(&self, cx: &App) -> Result<AppService, String> {
        let a = &self.dock.apps;
        let svc_name = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        if svc_name.is_empty() {
            return Err(tr("请填写服务名称", "Please enter a service name").into());
        }
        if !crate::srvdata::valid_name(&svc_name) {
            return Err(if is_en() { format!("Invalid service name \"{svc_name}\" (only lowercase letters, digits, ., _, - allowed)") } else { format!("服务名「{svc_name}」不合法（仅允许小写字母、数字、._-）") });
        }
        let img = a.create_img_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        if img.is_empty() {
            return Err(tr("请填写容器镜像", "Please enter a container image").into());
        }
        let port_raw = a.create_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let port: u16 = if port_raw.is_empty() || port_raw == "0" {
            if a.create_access_mode == AccessMode::Internal {
                0
            } else {
                return Err(tr("请填写有效的容器端口（1–65535），或切换为「仅内网」", "Please enter a valid container port (1–65535), or switch to \"Internal Only\"").into());
            }
        } else {
            match port_raw.parse::<u16>() {
                Ok(v) if v > 0 => v,
                _ => return Err(tr("请填写有效的容器端口（1–65535）", "Please enter a valid container port (1–65535)").into()),
            }
        };
        let cmd_str = if a.create_cmd_custom {
            a.create_cmd_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let rst_vals = ["unless-stopped", "always", "on-failure", "no"];
        let restart_policy = rst_vals[a.create_restart_idx.min(3)].to_string();
        let pull_policy = if a.create_pull_idx == 1 { "always" } else { "missing" }.to_string();
        let cpu_raw = a.create_cpu_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let mem_raw = a.create_mem_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();

        let cpu_limit = if cpu_raw.is_empty() {
            None
        } else {
            match cpu_raw.parse::<f64>() {
                Ok(v) if v > 0.0 => Some(v),
                _ => return Err(tr("CPU 上限需为大于 0 的数字", "CPU limit must be a number greater than 0").into()),
            }
        };
        let memory_mb = if mem_raw.is_empty() {
            None
        } else {
            match mem_raw.parse::<u64>() {
                Ok(v) if v >= 16 => Some(v),
                _ => return Err(tr("内存上限需为 ≥ 16 的整数（MB）", "Memory limit must be an integer ≥ 16 (MB)").into()),
            }
        };

        let env_txt = a.create_env_raw_in.as_ref().map(|t| t.read(cx).value().to_string()).unwrap_or_default();
        let existing_env: Vec<AppEnv> = if a.create_edit_target.is_some() {
            a.create_edit_orig_env.clone()
        } else {
            a.create_import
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
            return Err(errs.join("；"));
        }

        let au_val = a.create_au_val_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let au_schedule = if a.create_auto_update {
            match a.create_au_mode_idx {
                1 => match au_val.parse::<u32>() {
                    Ok(n) if n >= 1 => UpdateSchedule::EveryHours(n),
                    _ => return Err(tr("自动更新间隔小时数需为正整数", "Auto-update interval hours must be a positive integer").into()),
                },
                2 => match au_val.parse::<u32>() {
                    Ok(n) if n >= 1 => UpdateSchedule::EveryMinutes(n),
                    _ => return Err(tr("自动更新间隔分钟数需为正整数", "Auto-update interval minutes must be a positive integer").into()),
                },
                _ => match crate::crontasks::parse_daily_time(&au_val) {
                    Ok((hour, minute)) => UpdateSchedule::Daily { hour, minute },
                    Err(e) => return Err(e),
                },
            }
        } else {
            UpdateSchedule::default()
        };

        let (domains_final, host_port_final) = match a.create_access_mode {
            AccessMode::Domain => {
                let mut ds = a.create_domains.clone();
                let typed_host = a.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                if ds.is_empty() && !typed_host.is_empty() {
                    let c_idx = a.dom_cert_idx;
                    let auto_cert = c_idx == 1;
                    let avail_certs = self.apps_available_certs();
                    let cert = if c_idx >= 2 { avail_certs.get(c_idx - 2).cloned().unwrap_or_default() } else { String::new() };
                    let (acme_ca, acme_email, acme_dns) = if auto_cert {
                        self.apps_resolve_auto_cert(cx)?
                    } else {
                        ("letsencrypt".into(), String::new(), String::new())
                    };
                    let target_svc = svc_name.clone();
                    let routes: Vec<AppProxyRoute> = a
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
                        force_https: c_idx >= 1 && a.dom_force_https,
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
                    return Err(tr("域名访问模式下请至少填写一个域名，或切换为「IP + 端口」/「仅内网」", "Enter at least one domain in Domain mode, or switch to \"IP + Port\" / \"Internal Only\"").into());
                }
                (ds, 0u16)
            }
            AccessMode::HostPort => {
                let hp_raw = a.create_host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let hp = match hp_raw.parse::<u16>() {
                    Ok(v) if v > 0 => v,
                    _ => return Err(tr("请填写有效的宿主机端口（1–65535）", "Please enter a valid host port (1–65535)").into()),
                };
                (Vec::new(), hp)
            }
            AccessMode::Internal => (Vec::new(), 0u16),
        };

        Ok(AppService {
            name: svc_name,
            image: img,
            replicas: a.create_replicas,
            container_port: port,
            host_port: host_port_final,
            domains: domains_final,
            env: env_final,
            mounts: a.create_mounts.clone(),
            cpu_limit,
            memory_mb,
            health: AppHealth {
                kind: a.create_hc_kind,
                target: a.create_hc_target_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_else(|| "/".into()),
                port: a.create_hc_port_in.as_ref().and_then(|i| i.read(cx).value().trim().parse().ok()).unwrap_or(0),
                interval_secs: a.create_hc_interval_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(15).max(5),
                timeout_secs: a.create_hc_timeout_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(5).max(1),
                retries: a.create_hc_retries_in.as_ref().and_then(|i| i.read(cx).value().trim().parse::<u32>().ok()).unwrap_or(3).max(1),
            },
            auto_update: AppAutoUpdate {
                enabled: a.create_auto_update,
                schedule: au_schedule,
                prune_old: a.create_au_prune,
                zero_downtime: a.create_replicas == 1
                    && a.create_au_zero_downtime
                    && a.create_access_mode != AccessMode::HostPort,
                tag_policy: apps::tag_policy_from_idx(a.create_au_tag_policy_idx).into(),
            },
            command: cmd_str,
            restart_policy,
            pull_policy,
            extra_networks: a.create_extra_nets.clone(),
            ipv6: a.create_ipv6,
            sync_timezone: a.create_sync_tz,
            log_collect: if !a.create_log_stdout {
                apps::AppLogCollect {
                    capture_stdout: false,
                    file_paths: Vec::new(),
                }
            } else if a.create_log_mode_file {
                let paths: Vec<String> = a
                    .create_log_files_in
                    .as_ref()
                    .map(|ta| {
                        ta.read(cx)
                            .value()
                            .lines()
                            .map(|l| l.trim().to_string())
                            .filter(|l| !l.is_empty() && !l.starts_with('#'))
                            .collect()
                    })
                    .unwrap_or_default();
                if paths.is_empty() {
                    return Err(tr("已选择「容器内指定目录」日志获取方式，请至少填写一条目录或文件路径", "Custom container path log mode selected; please enter at least one directory or file path").into());
                }
                apps::AppLogCollect {
                    capture_stdout: false,
                    file_paths: paths,
                }
            } else {
                apps::AppLogCollect {
                    capture_stdout: true,
                    file_paths: Vec::new(),
                }
            },
        })
    }

    /// 判断当前服务表单是否已经填写了任何核心字段（用于向导 Step 2 提交时判断是追加当前表单还是直接提交已添加的服务）。
    fn apps_service_form_has_input(&self, cx: &App) -> bool {
        let a = &self.dock.apps;
        let sn = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        let im = a.create_img_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
        !sn.is_empty() || !im.is_empty()
    }

    /// 打开统一服务配置抽屉编辑已有应用的指定服务（仅聚焦服务本身，不再混入应用级设置）。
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
        if let Some(i) = self.dock.apps.create_id_in.clone() {
            let v = spec.id.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        if let Some(i) = self.dock.apps.create_name_in.clone() {
            let v = spec.name.clone();
            i.update(cx, |s, cx| s.set_value(&v, window, cx));
        }
        self.apps_load_service_into_form(&svc, window, cx);
        let a = &mut self.dock.apps;
        a.create_step = 1;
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
        a.create_cmd_custom = !svc.command.trim().is_empty();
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
        a.create_access_mode = if !svc.domains.is_empty() {
            AccessMode::Domain
        } else if svc.host_port > 0 {
            AccessMode::HostPort
        } else {
            AccessMode::Domain
        };
        a.create_step = 1;
        a.create_domains = svc.domains.clone();
        a.create_mounts = svc.mounts.clone();
        a.create_extra_nets = svc.extra_networks.clone();
        a.create_ipv6 = svc.ipv6;
        a.create_restart_idx = restart_idx;
        a.create_sync_tz = svc.sync_timezone;
        a.create_auto_update = svc.auto_update.enabled;
        a.create_au_mode_idx = au_mode_idx;
        a.create_au_tag_policy_idx = apps::tag_policy_idx(&svc.auto_update.tag_policy);
        a.create_au_tag_policy_open = false;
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
                    auto_update: AppAutoUpdate::default(),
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
                    auto_update: AppAutoUpdate::default(),
                    domains: vec![apps::ImportDomainPreview {
                        host: "notes.example.com".into(),
                        cert: "notes.example.com".into(),
                        force_https: true,
                        proxy_port: 8080,
                        conf_file: "notes.example.com.conf".into(),
                        has_custom_directives: false,
                    }],
                    legacy_conf_files: vec!["notes.example.com.conf".into()],
                    warnings: vec![tr("挂载了可写存储卷，迁入默认采用「先停旧后启新」且不可开启零中断蓝绿升级", "Writable volume detected: import defaults to stop-old-first and zero-downtime blue/green upgrade is unavailable").into()],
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
            self.dock.apps.import_scan_err = Some(tr("SSH 连接未就绪，请稍后重试", "SSH connection not ready, please try again shortly").into());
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
        let id_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 tally（小写字母、数字、-）", "e.g. tally (lowercase letters, digits, -)")));
        id_in.update(cx, |s, cx| s.set_value(&plan.spec.id, window, cx));
        let name_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 Tally", "e.g. Tally")));
        name_in.update(cx, |s, cx| s.set_value(&plan.spec.name, window, cx));
        let svc_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 web 或 api", "e.g. web or api")));
        if let Some(s0) = svc {
            svc_in.update(cx, |s, cx| s.set_value(&s0.name, window, cx));
        }
        let port_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 3103（无 HTTP 端口填 0）", "e.g. 3103 (0 if no HTTP port)")));
        if let Some(s0) = svc {
            port_in.update(cx, |s, cx| s.set_value(&s0.container_port.to_string(), window, cx));
        }
        let hc_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 /health（留空则不新增 HTTP 探针）", "e.g. /health (leave blank to skip HTTP probe)")));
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
        let au_val_in = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 03:00 / 6 / 30", "e.g. 03:00 / 6 / 30")));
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
            self.dock.apps.import_err = Some(tr("请先完成 OpenResty 边缘网络（otter-edge）迁移后再迁入服务", "Please complete the OpenResty otter-edge migration before importing services").into());
            cx.notify();
            return;
        }
        if !crate::srvdata::valid_name(&plan.spec.id) {
            self.dock.apps.import_err = Some(tr("应用标识不合法（仅允许小写字母、数字、点、下划线和短横线）", "Invalid App ID (only lowercase letters, digits, ., _, - allowed)").into());
            cx.notify();
            return;
        }
        if self.dock.apps.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| s.id == plan.spec.id)) {
            self.dock.apps.import_err = Some(if is_en() { format!("App ID \"{}\" already exists, please choose another", plan.spec.id) } else { format!("应用标识「{}」已存在，请更换其他标识", plan.spec.id) });
            cx.notify();
            return;
        }
        if plan.spec.name.trim().is_empty() {
            self.dock.apps.import_err = Some(tr("应用名称不能为空", "App name cannot be empty").into());
            cx.notify();
            return;
        }
        let Some(svc) = plan.spec.services.first() else {
            self.dock.apps.import_err = Some(tr("缺少待迁入服务定义", "Missing service definition to import").into());
            cx.notify();
            return;
        };
        if !crate::srvdata::valid_name(&svc.name) {
            self.dock.apps.import_err = Some(tr("服务名称不合法", "Invalid service name").into());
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
                        self.dock.apps.import_err = Some(tr("自动更新间隔小时数需为正整数", "Auto-update interval hours must be a positive integer").into());
                        cx.notify();
                        return;
                    }
                },
                2 => match au_val.parse::<u32>() {
                    Ok(n) if n >= 1 => UpdateSchedule::EveryMinutes(n),
                    _ => {
                        self.dock.apps.import_err = Some(tr("自动更新间隔分钟数需为正整数", "Auto-update interval minutes must be a positive integer").into());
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
            self.dock.notice = Some((tr("演示数据，不会修改服务器容器与站点配置", "Demo mode: server containers and site configs will not be modified").into(), Instant::now()));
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
            self.dock.apps.import_err = Some(tr("SSH 连接未就绪，请稍后重试", "SSH connection not ready, please try again shortly").into());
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
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 api 或 worker", "e.g. api or worker")));
        let img = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 redis:7-alpine", "e.g. redis:7-alpine")));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder(tr("8080（无端口填 0）", "8080 (0 if none)")));
        port.update(cx, |s, cx| s.set_value("8080", window, cx));
        let a = &mut self.dock.apps;
        a.add_svc_name_in = Some(name);
        a.add_svc_img_in = Some(img);
        a.add_svc_port_in = Some(port);
        a.add_svc_err = None;
        a.add_svc_open = true;
        cx.notify();
    }

    /// 乐观更新本地应用元数据并轻量原子写入服务器 `app.json`（不触碰容器/Nginx，点击即生效）。
    fn apps_save_metadata_only(&mut self, spec: AppSpec, notice: &'static str, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据，不会写入服务器", "Demo mode: changes will not be written to server").into(), Instant::now()));
            cx.notify();
            return;
        }
        for rec in &mut self.dock.apps.snap.apps {
            if rec.spec.as_ref().is_some_and(|s| s.id == spec.id) {
                rec.spec = Some(spec.clone());
            }
        }
        if self.dock.apps.draft.as_ref().is_some_and(|d| d.id == spec.id) {
            self.dock.apps.draft = Some(spec.clone());
        }
        match apps::save_spec_only_script(&spec) {
            Ok(script) => {
                if let Some(d) = self.apps_docker() {
                    d.root_run(TAG_APPLY, script, 20);
                }
                self.dock.notice = Some((notice.into(), Instant::now()));
            }
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
            }
        }
        cx.notify();
    }

    /// 合并应用快照与网站模块已加载的证书目录名（去重排序），避免刚在网站页添加证书后在应用页看不到。
    fn apps_available_certs(&self) -> Vec<String> {
        let mut out = self.dock.apps.snap.certs.clone();
        if let Some(st) = self.web_state() {
            for c in &st.certs {
                if !c.name.is_empty() && !out.iter().any(|x| x == &c.name) {
                    out.push(c.name.clone());
                }
            }
        }
        out.sort();
        out
    }

    fn apps_submit_apply(&mut self, mut spec: AppSpec, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据，不会写入服务器", "Demo mode: changes will not be written to server").into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.busy.is_some() {
            return;
        }
        spec.revision = spec.revision.saturating_add(1).max(1);
        // 收集网站模块中已有的 app-<id>-*.conf 结构化配置，部署时增量合并，保留限流/自定义路径/Header等网站高级规则
        let existing_sites: std::collections::HashMap<String, crate::web::SiteSpec> = self
            .web_state()
            .map(|st| {
                st.sites
                    .iter()
                    .filter_map(|e| e.spec.as_ref().map(|sp| (sp.name.clone(), sp.clone())))
                    .collect()
            })
            .unwrap_or_default();
        let force_pull = std::mem::take(&mut self.dock.apps.force_pull_once);
        let script = match apps::apply_script_with_sites_opts(
            &spec,
            &self.dock.apps.snap.edge,
            &self.dock.apps.snap.acme_accts,
            &self.dock.apps.snap.dns_accts,
            &existing_sites,
            force_pull,
        ) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_APPLY, script, 180);
        self.dock.apps.busy = Some(tr("正在部署应用…", "Deploying app…"));
        self.dock.apps.open_app = Some(spec.id.clone());
        cx.notify();
    }

    fn apps_rollback_image(&mut self, spec: AppSpec, svc_name: String, image: String, old_image: String, old_id: String, cx: &mut Context<Self>) {
        if self.demo {
            self.dock.notice = Some((tr("演示数据，不会写入服务器", "Demo mode: changes will not be written to server").into(), Instant::now()));
            cx.notify();
            return;
        }
        if self.dock.apps.busy.is_some() {
            return;
        }
        let script = match apps::rollback_image_script(&spec, &svc_name, &image, &old_image, &old_id) {
            Ok(s) => s,
            Err(e) => {
                self.dock.notice = Some((e.into(), Instant::now()));
                cx.notify();
                return;
            }
        };
        let Some(d) = self.apps_docker() else { return };
        d.root_run(TAG_APPLY, script, 180);
        self.dock.apps.busy = Some(tr("正在回退镜像…", "Rolling back image…"));
        self.dock.apps.open_app = Some(spec.id);
        cx.notify();
    }

    /// 网站抽屉保存成功后，若站点归属某个应用服务，将最新域名/证书/强制 HTTPS 双向同步回 `app.json`（不重启容器）
    pub(super) fn apps_sync_from_site_spec(&mut self, site: &crate::web::SiteSpec, cx: &mut Context<Self>) {
        let Some((app_id, svc_name, host_opt)) = apps::parse_app_site_name(&site.name, &self.dock.apps.snap.apps) else {
            return;
        };
        let Some(mut spec) = self
            .dock
            .apps
            .snap
            .apps
            .iter()
            .filter_map(|r| r.spec.clone())
            .find(|sp| sp.id == app_id)
        else {
            return;
        };
        let Some(svc) = spec.services.iter_mut().find(|s| s.name == svc_name) else {
            return;
        };
        let extracted = apps::domains_from_site_spec(site, &svc.domains);
        let new_domains = if let Some(orig_host) = host_opt {
            // 按域名独立站点：仅精准更新该域名对应的条目，保留同服务其他域名不动
            let mut out = svc.domains.clone();
            if let Some(pos) = out.iter().position(|d| d.host.trim().eq_ignore_ascii_case(&orig_host)) {
                if let Some(updated) = extracted.into_iter().next() {
                    out[pos] = updated;
                }
            }
            out
        } else {
            extracted
        };
        if svc.domains == new_domains {
            return;
        }
        svc.domains = new_domains;
        self.apps_save_metadata_only(spec, tr("已同步网站配置到应用", "Website config synced to app"), cx);
    }

    fn apps_open_reg_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = cx.new(|cx| InputState::new(window, cx).placeholder(tr("如 ghcr.io 或 registry.cn-hangzhou.aliyuncs.com（留空为 Docker Hub）", "e.g. ghcr.io or registry.cn-hangzhou.aliyuncs.com (blank for Docker Hub)")));
        let user = cx.new(|cx| InputState::new(window, cx).placeholder(tr("用户名", "Username")));
        let pass = cx.new(|cx| InputState::new(window, cx).placeholder(tr("密码或访问令牌 (Token)", "Password or Access Token")).masked(true));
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
            self.dock.notice = Some((tr("演示数据，不会登录真实镜像仓库", "Demo mode: will not sign in to real registry").into(), Instant::now()));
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
            self.dock.apps.reg_modal_err = Some(tr("请填写用户名和密码/令牌", "Please enter username and password/token").into());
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
        let p = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 /api/ 或 /ws", "e.g. /api/ or /ws")));
        let u = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 http://host.docker.internal:9000", "e.g. http://host.docker.internal:9000")));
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
        let email = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 ops@example.com（用于证书到期通知）", "e.g. ops@example.com (for cert expiry notices)")));
        let a = &mut self.dock.apps;
        a.acme_modal_email_in = Some(email);
        a.acme_modal_err = None;
        a.acme_modal_open = true;
        cx.notify();
    }

    fn apps_open_dns_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provs = crate::web::dns_providers();
        let (_, _, _, phs) = provs[0];
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(tr("例如 主域名 Cloudflare", "e.g. Primary Cloudflare")));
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
            self.dock.notice = Some((tr("演示数据，不会注册真实 ACME 账号", "Demo mode: no real ACME account will be registered").into(), Instant::now()));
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
            self.dock.notice = Some((tr("演示数据，不会保存 DNS 账号", "Demo mode: DNS account will not be saved").into(), Instant::now()));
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
            None => return Err(if is_en() { format!("Please click \"+\" next to ACME Account to add a {ca_lbl} account first") } else { format!("请先点击 ACME 账号右侧「+」新增一个 {ca_lbl} 账号") }),
        };
        let dns = if is_dns {
            match a.snap.dns_accts.get(a.dom_acme_dns_idx) {
                Some(d) => d.id.clone(),
                None => return Err(tr("DNS 验证请先点击 DNS 账号右侧「+」添加一个 DNS 账号", "For DNS validation, click \"+\" next to DNS Account to add one first").into()),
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
            MenuItem::new(tr("DNS 验证（推荐）", "DNS-01 (Recommended)")),
            MenuItem::new(tr("HTTP-01 验证", "HTTP-01 Validation")),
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
                form_field(tr("证书提供商", "CA Provider")).child(ca_sel),
                form_field(tr("证书验证方式", "Validation Method")).child(method_sel),
            ));

        if !is_dns {
            if let Some(acc) = filtered_accts.first() {
                box_el = box_el.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::muted())
                        .child(if is_en() { format!("Will use HTTP-01 validation with {ca_lbl} account ({})", acc.email) } else { format!("将使用 HTTP-01 验证并复用 {ca_lbl} 账号（{}）", acc.email) }),
                );
            } else {
                box_el = box_el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if is_en() { format!("No {ca_lbl} account configured") } else { format!("尚未配置 {ca_lbl} 账号") }))
                        .child(
                            crate::ui::button(id_reg, IconName::Plus, tr("新增 ACME 账号", "Add ACME Account")).on_click(cx.listener(|this, _, window, cx| {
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
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if is_en() { format!("No {ca_lbl} account") } else { format!("暂无 {ca_lbl} 账号") }))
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
        let acct_field = form_field(tr("ACME 账号（与「网站」共用）", "ACME Account (shared with Websites)")).child(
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
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("暂无 DNS 账号", "No DNS accounts")))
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
        let dns_field = form_field(tr("DNS 账号（与「网站」共用）", "DNS Account (shared with Websites)")).child(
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
            vec![MenuItem::new(tr("DNS 验证（推荐）", "DNS-01 (Recommended)")), MenuItem::new(tr("HTTP-01 验证", "HTTP-01 Validation"))],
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
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if is_en() { format!("No {ca_lbl} account") } else { format!("暂无 {ca_lbl} 账号") }))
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
        let acct_field = form_field(tr("ACME 账号", "ACME Account")).child(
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
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("HTTP-01 无需 DNS 账号", "No DNS account needed for HTTP-01")))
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
                .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("暂无 DNS 账号", "No DNS accounts")))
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
        let dns_field = form_field(tr("DNS 账号", "DNS Account")).child(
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
                form_field(tr("证书提供商", "CA Provider")).child(ca_sel),
                form_field(tr("证书验证方式", "Validation Method")).child(method_sel),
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
        self.dock.apps.busy = Some(tr("正在平滑迁移 OpenResty…", "Migrating OpenResty…"));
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

    /// 检查某应用服务是否正在镜像更新/零中断切换（合并 apps 快照、拓扑实时探针与零中断临时容器）
    fn apps_service_updating(&self, app_id: &str, svc_name: &str) -> Option<&'static str> {
        let prefix = format!("otter-app-{app_id}-{svc_name}-");
        for (name, stage) in &self.dock.topo.probe.updating {
            if name.starts_with(&prefix) {
                return Some(apps::updating_stage_label(stage));
            }
        }
        for (name, stage) in &self.dock.apps.snap.updating {
            if name.starts_with(&prefix) {
                return Some(apps::updating_stage_label(stage));
            }
        }
        if self.dock.snap.containers.iter().any(|c| {
            c.name.starts_with(&prefix)
                && (c.name.contains("-otter-new-") || c.name.ends_with("-new"))
        }) {
            return Some(tr("更新中 · 切换副本", "Updating · Switching replicas"));
        }
        None
    }

    fn apps_app_updating(&self, spec: &AppSpec) -> Option<&'static str> {
        spec.services.iter().find_map(|s| self.apps_service_updating(&spec.id, &s.name))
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
                    status: tr("运行 3 天", "Up 3 days").into(),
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
                    name: tr("计费中心 API", "Billing API").into(),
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
                    log_max_mb: 0,
                };
                let app2 = AppSpec {
                    id: "portal-web".into(),
                    name: tr("用户门户前端", "User Portal Frontend").into(),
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
                    log_max_mb: 0,
                };
                let app3 = AppSpec {
                    id: "metrics-collector".into(),
                    name: tr("遥测采集网关", "Telemetry Gateway").into(),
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
                    log_max_mb: 0,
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
                        updates: Vec::new(),
                    },
                    AppRecord { spec: Some(app2), revisions: Vec::new(), updates: Vec::new() },
                    AppRecord { spec: Some(app3), revisions: Vec::new(), updates: Vec::new() },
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
            EdgeStatus::Ready { .. } => (tr("边缘网关就绪", "Edge Ready"), c::online()),
            EdgeStatus::NeedsMigration { .. } => (tr("边缘网关待接入", "Edge Migration Needed"), c::warn()),
            EdgeStatus::ExternalUnsupported { .. } => (tr("外部 Nginx 占用 80/443", "External Nginx on 80/443"), c::danger()),
            EdgeStatus::Missing => (tr("未安装 OpenResty", "OpenResty Missing"), c::ghost()),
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
                .child(tr("暂无单机应用", "No apps yet"));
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
                .child(SharedString::from(if is_en() { format!("{} apps", specs.len()) } else { format!("{} 个应用", specs.len()) }))
                .child(dot())
                .child(
                    div()
                        .text_color(if degraded { c::warn() } else { c::muted() })
                        .child(SharedString::from(if is_en() { format!("{ready}/{desired} replicas running") } else { format!("{ready}/{desired} 副本运行中") })),
                );
            if doms > 0 {
                row = row.child(dot()).child(SharedString::from(if is_en() { format!("{doms} domains") } else { format!("{doms} 个域名") }));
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
                crate::ui::button("apps-head-topo", IconName::Network, tr("服务拓扑", "Service Topology"))
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.page = Page::Topology;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            v.push(
                crate::ui::button("apps-import", IconName::Download, tr("从现有服务迁入", "Import Existing Service"))
                    .h(px(split_h))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apps_open_import_for(None, cx);
                    }))
                    .into_any_element(),
            );
            v.push(
                crate::ui::button("apps-create", IconName::Plus, tr("新建应用", "New App"))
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
                        let g = GlassStyle::CONTROL.resolved();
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
                tr("重新扫描服务器应用与边缘网络状态", "Rescan server apps and edge network status"),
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
                                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("OpenResty 尚未接入 otter-edge 边缘网络", "OpenResty is not connected to the otter-edge network")))
                                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("当前为旧版 host 网络；平滑迁移后支持应用多副本一跳直达与零端口冲突路由，兼容已有站点且失败自动回滚", "Legacy host network; smooth migration enables direct multi-replica routing with zero port conflicts, preserving existing sites with auto-rollback on failure"))),
                                ),
                        )
                        .child(
                            crate::ui::button_busy("apps-mig-edge", IconName::Zap, if busy { tr("迁移中…", "Migrating…") } else { tr("一键平滑迁移", "One-Click Migrate") }, busy).on_click(cx.listener(move |this, _, _, cx| {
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
                    .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(if is_en() { format!("External Nginx detected ({container}): multi-replica edge domain routing requires Otter-managed OpenResty; only internal or single-replica host port access is available") } else { format!("检测到外部接管 Nginx（{container}）：多副本边缘域名路由仅支持 Otter 自装 OpenResty，当前仅支持内网或单副本宿主机端口访问") })),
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
                            .child(div().flex_1().min_w_0().text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(tr("服务器尚未安装 OpenResty；容器应用可正常部署运行，绑定域名与自动 HTTPS 需先安装网站引擎", "OpenResty is not installed; container apps work normally, but binding domains and auto HTTPS require installing the web engine"))),
                    )
                    .child(
                        crate::ui::button("apps-go-web", IconName::Globe, tr("前往安装 OpenResty", "Install OpenResty")).on_click(cx.listener(|this, _, _, cx| {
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
                                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("OpenResty 尚未接入 otter-edge 边缘网络", "OpenResty is not connected to the otter-edge network")))
                                        .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("当前为旧版 host 网络，迁移后支持多副本零端口冲突直达（自动兼容已有站点，失败回滚）", "Legacy host network; migrating enables multi-replica zero-port-conflict routing (preserves existing sites, auto-rolls back on failure)"))),
                                ),
                        )
                        .child(
                            crate::ui::button_busy("apps-mig-edge", IconName::Zap, if busy { tr("迁移中…", "Migrating…") } else { tr("一键平滑迁移", "One-Click Migrate") }, busy).on_click(cx.listener(move |this, _, _, cx| {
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
                            .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(if is_en() { format!("External Nginx ({container}) occupies 80/443; apps only support internal network or single-replica host port mapping") } else { format!("检测到外部 Nginx（{container}）占用 80/443，应用仅支持容器内网或单副本宿主机端口映射") })),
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
                                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(tr("服务器尚未安装 OpenResty", "OpenResty is not installed on this server")))
                                    .child(div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("可先部署运行容器应用；绑定域名与 ACME 自动证书需安装 OpenResty", "Apps can run now; install OpenResty to bind domains and auto-issue ACME certs"))),
                            ),
                    )
                    .child(
                        crate::ui::button("apps-go-web", IconName::Globe, tr("安装 OpenResty", "Install OpenResty")).on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            ),
        }
    }

    fn apps_list_view(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock.apps.loading && !self.dock.apps.loaded {
            return crate::ui::loading(tr("正在读取服务器应用…", "Loading server apps…")).into_any_element();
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
                .child(stage_node(IconName::Globe, c::online(), false, tr("域名与 HTTPS", "Domains & HTTPS"), tr("OpenResty / ACME 自动续期", "OpenResty / ACME auto-renew"), false))
                .child(stage_arrow())
                .child(stage_node(IconName::Network, c::accent(), true, tr("边缘网关", "Edge Gateway"), tr("127.0.0.11 DNS / 零端口冲突", "127.0.0.11 DNS / zero port conflict"), false))
                .child(stage_arrow())
                .child(stage_node(IconName::Layers, c::secondary(), false, tr("多副本容器 0–16", "Multi-replica 0–16"), tr("0600 机密变量 / 版本回滚", "0600 secret env / rollback"), true));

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
                        .child(tr("部署第一个单机应用", "Deploy Your First App")),
                )
                .child(
                    div()
                        .max_w(px(490.0))
                        .text_center()
                        .text_size(px(t::TYPE_CONTROL))
                        .line_height(px(19.0))
                        .text_color(c::muted())
                        .child(tr("把容器镜像、多副本扩缩容、机密环境变量与域名证书收敛在同一应用视图管理；跨页签修改先汇总计划再原子生效，随时一键回退历史快照。", "Manage container images, multi-replica scaling, secret env vars, and HTTPS domains in one unified view. Changes across tabs are staged, reviewed as a plan, applied atomically, and roll back in one click.")),
                )
                .child(
                    div()
                        .pt(px(8.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            apps_primary_btn("apps-empty-new", IconName::Plus, tr("新建应用", "New App"), 32.0).on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_create(window, cx);
                            })),
                        )
                        .child(
                            crate::ui::button("apps-empty-import", IconName::Download, tr("从现有服务迁入", "Import Existing Service"))
                                .h(px(32.0))
                                .px(px(13.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apps_open_import_for(None, cx);
                                })),
                        )
                        .child(
                            crate::ui::button("apps-empty-topo", IconName::Network, tr("查看服务拓扑", "View Service Topology"))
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
            }

            let app_upd = self.apps_app_updating(spec);
            let (st_lbl, st_col) = if let Some(upd) = app_upd {
                (upd.to_string(), c::accent())
            } else if desired == 0 {
                (tr("已停止", "Stopped").to_string(), c::muted())
            } else if ready >= desired {
                (if is_en() { format!("{ready}/{desired} running") } else { format!("{ready}/{desired} 运行中") }, c::online())
            } else if ready == 0 {
                (if is_en() { format!("0/{desired} not ready") } else { format!("0/{desired} 未就绪") }, c::warn())
            } else {
                (if is_en() { format!("{ready}/{desired} partial") } else { format!("{ready}/{desired} 部分就绪") }, c::warn())
            };
            let app_id = spec.id.clone();
            let edit_app_id = spec.id.clone();
            let spec_clone = spec.clone();
            let svc_count = spec.services.len();

            // 方案 A：服务行单行紧凑化 + 对外服务优先（最多展示 3 行，超出折叠）
            let mut sorted_svcs: Vec<&crate::apps::AppService> = spec.services.iter().collect();
            sorted_svcs.sort_by_key(|s| {
                let has_dom = s.domains.iter().any(|d| !d.host.trim().is_empty());
                if has_dom {
                    0u8
                } else if s.host_port > 0 {
                    1u8
                } else {
                    2u8
                }
            });

            let mut svc_list = div()
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::line())
                .bg(c::field().opacity(0.35))
                .overflow_hidden()
                .flex()
                .flex_col();
            const MAX_SHOWN_SVCS: usize = 3;
            let shown_svcs = sorted_svcs.len().min(MAX_SHOWN_SVCS);
            for (si, s) in sorted_svcs.iter().take(MAX_SHOWN_SVCS).enumerate() {
                let cts = self.apps_service_containers(&spec.id, &s.name);
                let up = cts.iter().filter(|c| c.running()).count() as u32;
                let svc_upd = self.apps_service_updating(&spec.id, &s.name);
                let dot_col = if svc_upd.is_some() {
                    c::accent()
                } else if s.replicas == 0 {
                    c::ghost()
                } else if up >= s.replicas {
                    c::online()
                } else {
                    c::warn()
                };
                let short_img = s.image.rsplit('/').next().unwrap_or(&s.image).to_string();
                let img_port = if s.container_port > 0 {
                    format!("{short_img} · :{}", s.container_port)
                } else {
                    short_img
                };
                let svc_domains: Vec<(String, bool)> = s
                    .domains
                    .iter()
                    .filter(|d| !d.host.trim().is_empty())
                    .map(|d| (d.host.clone(), d.has_https()))
                    .collect();

                let right_el = if let Some((first_host, https)) = svc_domains.first() {
                    let url_open = format!("{}://{first_host}", if *https { "https" } else { "http" });
                    let extra_n = svc_domains.len().saturating_sub(1);
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(("app-card-dom", i * 16 + si))
                                .min_w_0()
                                .cursor_pointer()
                                .hover(|st| st.text_color(c::text()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.open_url(&url_open);
                                }))
                                .child(icon(if *https { IconName::Lock } else { IconName::Globe }, 10.5, if *https { c::online().opacity(0.85) } else { c::muted() }))
                                .child(div().truncate().font_family(MONO).text_size(px(11.5)).text_color(c::secondary()).child(first_host.clone()))
                                .child(div().flex_shrink_0().text_size(px(10.0)).text_color(c::ghost()).child("↗")),
                        )
                        .when(extra_n > 0, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(5.0))
                                    .py(px(0.5))
                                    .rounded(px(3.0))
                                    .bg(c::field())
                                    .font_family(MONO)
                                    .text_size(px(10.0))
                                    .text_color(c::ghost())
                                    .child(format!("+{extra_n}")),
                            )
                        })
                } else if s.host_port > 0 {
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(5.0))
                        .child(icon(IconName::Network, 10.5, c::muted()))
                        .child(div().truncate().font_family(MONO).text_size(px(11.0)).text_color(c::muted()).child(if is_en() { format!(":{} host port", s.host_port) } else { format!(":{} 宿主机直通", s.host_port) }))
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .child(
                            div()
                                .truncate()
                                .font_family(MONO)
                                .text_size(px(11.0))
                                .text_color(c::ghost())
                                .child(if is_en() { format!("Internal · {img_port}") } else { format!("内网 · {img_port}") }),
                        )
                };

                svc_list = svc_list.child(
                    div()
                        .px(px(11.0))
                        .py(px(7.5))
                        .min_h(px(32.0))
                        .when(si + 1 < shown_svcs || svc_count > MAX_SHOWN_SVCS, |d| {
                            d.border_b_1().border_color(c::line().opacity(0.75))
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(160.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.0))
                                .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(dot_col))
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_CAPTION))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c::text())
                                        .child(s.name.clone()),
                                ),
                        )
                        .child(right_el),
                );
            }
            if svc_count > MAX_SHOWN_SVCS {
                svc_list = svc_list.child(
                    div()
                        .px(px(11.0))
                        .py(px(6.0))
                        .font_family(MONO)
                        .text_size(px(10.5))
                        .text_color(c::ghost())
                        .child(if is_en() { format!("+ {} more services", svc_count - MAX_SHOWN_SVCS) } else { format!("+ 另有 {} 个服务", svc_count - MAX_SHOWN_SVCS) }),
                );
            }

            let has_zdt = spec.services.iter().any(|s| s.effective_zero_downtime());
            let has_au = spec.services.iter().any(|s| s.auto_update.enabled);
            let has_log = self.dock.apps.logd_status.active
                && spec
                    .services
                    .iter()
                    .any(|s| s.log_collect.capture_stdout || !s.log_collect.file_paths.is_empty());
            let foot_left_txt = if ready > 0 && (total_cpu > 0.0 || total_mem > 0) {
                format!("CPU {:.1}% · {}", total_cpu, docker::fmt_bytes(total_mem))
            } else {
                format!("otter-app-{}", spec.id)
            };

            let card = div()
                .id(("app-card", i))
                .relative()
                .children(crate::ui_ctl::is_recording().then(|| crate::ui_ctl::UiProbe::new("card", spec.name.clone())))
                .flex_1()
                .min_w_0()
                .p(px(15.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .glass_hover(GlassStyle::CARD)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dock.apps.open_app = Some(app_id.clone());
                    this.dock.apps.draft = Some(spec_clone.clone());
                    this.dock.apps.active_svc = 0;
                    this.dock.apps.tab = AppTab::Overview;
                    this.dock.apps.log_all_services = false;
                    this.dock.apps.log_svc_filter = None;
                    this.dock.apps.log_text.clear();
                    this.dock.apps.form_synced_for = None;
                    cx.notify();
                }))
                .flex()
                .flex_col()
                .gap(px(11.0))
                // 顶栏：应用名 + 版本/服务数（左），运行状态 + 编辑应用图标（右）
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
                                .flex_row()
                                .items_baseline()
                                .gap(px(7.0))
                                .child(div().truncate().text_size(px(15.5)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(spec.name.clone()))
                                .child(div().flex_shrink_0().font_family(MONO).text_size(px(10.5)).text_color(c::ghost()).child(if is_en() { format!("v{} · {svc_count} svcs", spec.revision) } else { format!("v{} · {svc_count} 服务", spec.revision) })),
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
                                .child(super::syspages::tip(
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
                                            this.apps_open_edit_app(edit_app_id.clone(), window, cx);
                                        })),
                                    tr("编辑应用信息", "Edit App Info"),
                                )),
                        ),
                )
                .child(svc_list)
                // 底部轻盈元信息行（实时资源/内网 + 能力徽章 + 进入详情）
                .child(
                    div()
                        .pt(px(2.0))
                        .flex()
                        .flex_row()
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
                                .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(foot_left_txt))
                                .when(has_zdt, |d| {
                                    d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(3.0)).bg(c::online_soft()).text_size(px(10.0)).text_color(c::online()).child(tr("零中断", "Zero-Downtime")))
                                })
                                .when(has_au, |d| {
                                    d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(3.0)).bg(c::field()).text_size(px(10.0)).text_color(c::muted()).child(tr("自动更新", "Auto-Update")))
                                })
                                .when(has_log, |d| {
                                    d.child(div().px(px(5.0)).py(px(1.0)).rounded(px(3.0)).bg(c::field()).text_size(px(10.0)).text_color(c::muted()).child(tr("日志聚合", "Log Aggregation")))
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(2.0))
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::ghost())
                                .child(tr("详情", "Details"))
                                .child(icon(IconName::ChevronRight, 12.0, c::ghost())),
                        ),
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
            grid = grid.child(div().w_full().flex().flex_row().items_start().gap(px(APP_CARD_GAP)).children(row_items));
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
            (tr("已停止", "Stopped").to_string(), c::muted(), c::idle_soft())
        } else if total_ready >= total_desired {
            (if is_en() { format!("{total_ready}/{total_desired} running") } else { format!("{total_ready}/{total_desired} 运行中") }, c::online(), c::online_soft())
        } else {
            (if is_en() { format!("{total_ready}/{total_desired} partial") } else { format!("{total_ready}/{total_desired} 部分就绪") }, c::warn(), c::warn_soft())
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
        if let Some(msg) = self.dock.apps.busy {
            root = root.child(
                div()
                    .px(px(14.0))
                    .py(px(9.0))
                    .glass(t::RADIUS_MD, GlassStyle::CARD)
                    .border_color(c::accent().opacity(0.36))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(crate::ui::dot_spinner(("apps-detail-busy-spin", 0), c::accent()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(msg)),
            );
        }

        // 1. 极简无框面包屑工作台顶栏（彻底去除盒套盒，单服务不占多余切换行）
        let del_id = draft.id.clone();
        let del_name = draft.name.clone();
        let edit_app_id = draft.id.clone();
        let add_svc_app_id = draft.id.clone();
        let add_svc_side_id = draft.id.clone();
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
                            .child(tr("应用", "Apps"))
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
                    )
                    .when_some(self.apps_app_updating(&draft), |d, upd_lbl| {
                        d.child(
                            div()
                                .px(px(8.0))
                                .py(px(2.5))
                                .rounded(px(99.0))
                                .bg(c::accent_soft())
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .child(div().size(px(5.5)).rounded_full().bg(c::accent()))
                                .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(c::accent()).child(upd_lbl)),
                        )
                    })
                    .child({
                        let logd_st = &self.dock.apps.logd_status;
                        let total_svcs = draft.services.len();
                        let enabled_svcs = draft
                            .services
                            .iter()
                            .filter(|s| s.log_collect.capture_stdout || !s.log_collect.file_paths.is_empty())
                            .count();
                        let logd_busy = self.dock.apps.logd_busy.is_some();
                        let aid_log = draft.id.clone();
                        let aid_cfg = draft.id.clone();
                        let svc_log = svc.name.clone();
                        let app_disk = logd_st
                            .app_bytes
                            .get(&draft.id)
                            .copied()
                            .unwrap_or(logd_st.disk_bytes);
                        let (dot_col, txt_col, bg_col, lbl, tip_txt): (Rgba, Rgba, Rgba, String, &'static str) = if logd_busy {
                            (c::accent(), c::accent(), c::accent_soft(), tr("正在开启日志聚合…", "Enabling log aggregation…").to_string(), tr("正在服务器部署并启动 otter-logd", "Deploying and starting otter-logd on server"))
                        } else if !logd_st.checked {
                            (c::ghost(), c::ghost(), c::field(), tr("检测日志聚合…", "Checking log aggregation…").to_string(), tr("正在检测服务器 otter-logd 状态", "Checking otter-logd status on server"))
                        } else if !logd_st.active {
                            (c::ghost(), c::secondary(), c::field(), tr("日志聚合未开启 · 开启配置", "Log Aggregation Off · Setup").to_string(), tr("点击为各服务选择采集方式并一键开启 otter-logd", "Click to choose log sources per service and enable otter-logd"))
                        } else if enabled_svcs == 0 {
                            (c::ghost(), c::secondary(), c::field(), tr("日志聚合已关闭 · 去开启", "Log Aggregation Off · Enable").to_string(), tr("otter-logd 已运行，点击为本应用服务开启采集", "otter-logd is running; click to enable log collection for this app"))
                        } else if enabled_svcs < total_svcs {
                            (c::warn(), c::warn(), c::warn_soft(), if is_en() { format!("Log Aggregation {enabled_svcs}/{total_svcs} · Manage") } else { format!("日志聚合 {enabled_svcs}/{total_svcs} · 管理") }, tr("点击独立配置各服务的日志聚合开关与空间上限", "Click to configure per-service log collection & storage cap"))
                        } else {
                            let usage_txt = if draft.log_max_mb > 0 {
                                format!("{} / {}", docker::fmt_bytes(app_disk), apps::fmt_log_limit_mb(draft.log_max_mb))
                            } else {
                                docker::fmt_bytes(app_disk)
                            };
                            (
                                c::online(),
                                c::online(),
                                c::online_soft(),
                                if is_en() { format!("Log Aggregation On · {usage_txt}") } else { format!("日志聚合已开启 · {usage_txt}") },
                                tr("点击查看聚合日志，右侧齿轮可调整空间上限与各服务采集方式", "Click to view aggregated logs; use the gear icon to adjust storage cap & sources"),
                            )
                        };
                        let all_on = logd_st.active && enabled_svcs == total_svcs;
                        div()
                            .ml(px(2.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(super::syspages::tip(
                                div()
                                    .id("app-hdr-logd-pill")
                                    .px(px(8.0))
                                    .py(px(2.5))
                                    .rounded(px(99.0))
                                    .bg(bg_col)
                                    .border_1()
                                    .border_color(if all_on { c::online().opacity(0.25) } else { c::border() })
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.88))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(div().size(px(5.5)).rounded_full().bg(dot_col))
                                    .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(txt_col).child(lbl))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if all_on {
                                            this.dock.apps.tab = AppTab::Logs;
                                            this.dock.apps.log_archive_mode = true;
                                            let sv = (!this.dock.apps.logd_all_services).then(|| svc_log.clone());
                                            this.apps_logd_query(aid_log.clone(), sv, cx);
                                            cx.notify();
                                        } else if this.dock.apps.logd_busy.is_none() {
                                            this.apps_open_log_cfg(aid_log.clone(), window, cx);
                                        }
                                    })),
                                tip_txt,
                            ))
                            .when(all_on, |d| {
                                d.child(super::syspages::tip(
                                    div()
                                        .id("app-hdr-logd-cfg")
                                        .size(px(22.0))
                                        .rounded(px(99.0))
                                        .border_1()
                                        .border_color(c::border())
                                        .bg(c::field())
                                        .cursor_pointer()
                                        .hover(|s| s.bg(c::hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Settings, 11.0, c::muted()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.apps_open_log_cfg(aid_cfg.clone(), window, cx);
                                        })),
                                    tr("独立配置各服务的日志聚合开关、获取方式与空间上限", "Configure per-service log collection toggles, sources, and storage limit"),
                                ))
                            })
                    })
                    .child(div().ml(px(4.0)).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("otter-app-{}", draft.id))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child({
                        let draft_for_all_logs = draft.clone();
                        crate::ui::button("app-global-logs", IconName::ScrollText, tr("全局日志", "Global Logs"))
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dock.apps.tab = AppTab::Logs;
                                this.dock.apps.log_archive_mode = false;
                                this.apps_fetch_all_logs(&draft_for_all_logs, cx);
                            }))
                    })
                    .child(
                        crate::ui::button("app-edit-meta", IconName::Settings, tr("编辑应用", "Edit App"))
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_edit_app(edit_app_id.clone(), window, cx);
                            })),
                    )
                    .child(
                        crate::ui::button("app-imp-svc", IconName::Download, tr("迁入服务", "Import Service"))
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.apps_open_import_into(import_into_id.clone(), cx);
                            })),
                    )
                    .child(
                        crate::ui::button("app-add-svc", IconName::Plus, tr("添加服务", "Add Service"))
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_add_svc_drawer(add_svc_app_id.clone(), window, cx);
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
                                let rep_text = if is_en() { format!("{up}/{} running", svc.replicas) } else { format!("{up}/{} 运行中", svc.replicas) };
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
                                this.dock.notice = Some((tr("已复制服务脱敏诊断包（Markdown）", "Copied redacted diagnostic bundle (Markdown)").into(), Instant::now()));
                                cx.notify();
                            })),
                        tr("复制脱敏诊断包", "Copy Redacted Diagnostic Bundle"),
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
                                            this.dock.apps.busy = Some(tr("正在删除应用…", "Deleting app…"));
                                            cx.notify();
                                        }
                                    }
                                    Err(e) => {
                                        this.dock.notice = Some(((if is_en() { format!("Failed to delete \"{del_name}\": {e}") } else { format!("删除「{del_name}」失败：{e}") }).into(), Instant::now()));
                                        cx.notify();
                                    }
                                }
                            })),
                        tr("删除应用", "Delete App"),
                    )),
            );
        root = root.child(header_bar);

        // 2. 顶部横向服务切换条（释放左侧空白，单服务/多服务均保持舒展的全宽两栏工作台）
        let svcs_total = draft.services.len();
        let mut svc_strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0));
        for (i, s) in draft.services.iter().enumerate() {
            let active = i == svc_idx;
            let cts = self.apps_service_containers(&draft.id, &s.name);
            let up = cts.iter().filter(|c| c.running()).count() as u32;
            let svc_upd = self.apps_service_updating(&draft.id, &s.name);
            let dot_col = if svc_upd.is_some() {
                c::accent()
            } else if s.replicas == 0 {
                c::ghost()
            } else if up >= s.replicas {
                c::online()
            } else {
                c::warn()
            };
            let short_img = s.image.rsplit('/').next().unwrap_or(&s.image).to_string();
            let edit_id_side = draft.id.clone();
            let del_svc_app_id = draft.id.clone();
            let del_svc_name = s.name.clone();
            svc_strip = svc_strip.child(
                div()
                    .id(("app-svc-pill", i))
                    .h(px(34.0))
                    .px(px(12.0))
                    .glass(t::RADIUS_MD, GlassStyle::CARD)
                    .when(active, |d| d.border_color(c::accent().opacity(0.65)).bg(c::seg_active().opacity(0.72)))
                    .cursor_pointer()
                    .hover(|st| if active { st } else { st.bg(c::hover().opacity(0.55)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apps_flush_svc_inputs(cx);
                        this.dock.apps.active_svc = i;
                        this.dock.apps.form_synced_for = None;
                        if this.dock.apps.tab == AppTab::Logs
                            && !this.dock.apps.log_archive_mode
                            && !this.dock.apps.log_all_services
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
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(div().size(px(6.5)).rounded_full().bg(dot_col))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(if active { c::text() } else { c::secondary() }).child(s.name.clone()))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(short_img))
                            .child(div().font_family(MONO).text_size(px(10.5)).text_color(if active { c::secondary() } else { c::ghost() }).child(format!("{up}/{}", s.replicas)))
                            .when(svc_upd.is_some(), |d| {
                                d.child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(c::accent_soft())
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c::accent())
                                        .child(tr("更新中", "Updating")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.0))
                            .pl(px(4.0))
                            .border_l_1()
                            .border_color(c::line())
                            .child(super::syspages::tip(
                                div()
                                    .id(("app-svc-side-edit", i))
                                    .size(px(22.0))
                                    .rounded(px(t::RADIUS_XS))
                                    .cursor_pointer()
                                    .hover(|st| st.bg(c::hover()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(IconName::Settings, 11.5, c::muted()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.apps_open_edit_svc(edit_id_side.clone(), i, window, cx);
                                    })),
                                tr("编辑此服务", "Edit this service"),
                            ))
                            .when(svcs_total > 1, |d| {
                                d.child(super::syspages::tip(
                                    div()
                                        .id(("app-svc-side-del", i))
                                        .size(px(22.0))
                                        .rounded(px(t::RADIUS_XS))
                                        .cursor_pointer()
                                        .hover(|st| st.bg(c::danger().opacity(0.14)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Trash, 11.0, c::muted()))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.dock.apps.busy.is_some() {
                                                return;
                                            }
                                            let Some(mut spec) = this
                                                .dock
                                                .apps
                                                .snap
                                                .apps
                                                .iter()
                                                .find_map(|r| r.spec.as_ref().filter(|sp| sp.id == del_svc_app_id).cloned())
                                            else {
                                                return;
                                            };
                                            if spec.services.len() <= 1 {
                                                return;
                                            }
                                            spec.services.retain(|sv| sv.name != del_svc_name);
                                            this.dock.apps.active_svc = this.dock.apps.active_svc.min(spec.services.len().saturating_sub(1));
                                            this.apps_submit_apply(spec, cx);
                                        })),
                                    tr("删除此服务", "Delete Service"),
                                ))
                            }),
                    ),
            );
        }
        svc_strip = svc_strip.child(
            div()
                .id("app-svc-side-add")
                .h(px(34.0))
                .px(px(10.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::line())
                .cursor_pointer()
                .hover(|st| st.bg(c::hover().opacity(0.55)).border_color(c::border_strong()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child(icon(IconName::Plus, 12.0, c::muted()))
                .child(tr("添加服务", "Add Service"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.apps_open_add_svc_drawer(add_svc_side_id.clone(), window, cx);
                })),
        );

        // 3. 标准下划线二级导航 Tab + 全宽内容区
        let rev_count = orig_rec.map(|r| r.revisions.len() + r.updates.len()).unwrap_or(0);
        let tabs = AppTab::all().into_iter().enumerate().map(|(i, (tb, label, _ic))| {
            let active = self.dock.apps.tab == tb;
            let count = match tb {
                AppTab::Networking => (!svc.domains.is_empty()).then_some(svc.domains.len()),
                AppTab::Env => (!svc.env.is_empty()).then_some(svc.env.len()),
                AppTab::Deployments => (rev_count > 0).then_some(rev_count),
                _ => None,
            };
            crate::ui::page_tab(("app-tab", i), label, count, active).on_click(cx.listener(move |this, _, _, cx| {
                this.apps_flush_svc_inputs(cx);
                this.dock.apps.tab = tb;
                if tb == AppTab::Logs
                    && !this.dock.apps.log_archive_mode
                    && let Some(d) = this.dock.apps.draft.clone()
                {
                    if this.dock.apps.log_all_services {
                        this.apps_fetch_all_logs(&d, cx);
                    } else if let Some(s) = d.services.get(this.dock.apps.active_svc) {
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
                }
                cx.notify();
            }))
        });
        let tabs_row = crate::ui::page_tabs_row(tabs.collect::<Vec<_>>());

        let tab_body = match self.dock.apps.tab {
            AppTab::Overview => self.apps_tab_overview(&draft, svc_idx, svc, cx),
            AppTab::Logs => self.apps_tab_logs(&draft, svc, cx),
            AppTab::Deployments => self.apps_tab_deployments(orig_rec, cx),
            _ => self.apps_tab_overview(&draft, svc_idx, svc, cx),
        };

        root = root.child(svc_strip).child(tabs_row).child(tab_body);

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
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(if is_en() { format!("{} undeployed changes", plan.changes.len()) } else { format!("有 {} 项未部署的更改", plan.changes.len()) }))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(if plan.reload_nginx { tr("将同步热重载 OpenResty 路由", "Will hot-reload OpenResty routes") } else { tr("仅更新容器服务配置", "Updates container service config only") })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            crate::ui::button("app-draft-discard", IconName::X, tr("放弃", "Discard"))
                                .h(px(32.0))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.apps.draft = orig_opt.clone();
                                    this.dock.apps.form_synced_for = None;
                                    this.dock.apps.review_open = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            apps_primary_btn("app-draft-review", IconName::Check, if busy { tr("部署中…", "Deploying…") } else { tr("审阅并应用", "Review & Apply") }, 32.0)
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

    fn apps_tab_overview(&self, spec: &AppSpec, svc_idx: usize, svc: &AppService, cx: &mut Context<Self>) -> Div {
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

        // ======================== 1. 全宽服务总览 Hero 卡（身份、镜像、内网、实时配额与策略一目了然） ========================
        let (rep_col, rep_bg, rep_txt) = if svc.replicas == 0 {
            (c::muted(), c::idle_soft(), tr("已停止", "Stopped").to_string())
        } else if ready >= svc.replicas as usize {
            (c::online(), c::online_soft(), if is_en() { format!("{ready}/{} running", svc.replicas) } else { format!("{ready}/{} 运行中", svc.replicas) })
        } else {
            (c::warn(), c::warn_soft(), if is_en() { format!("{ready}/{} partial", svc.replicas) } else { format!("{ready}/{} 部分就绪", svc.replicas) })
        };
        let deploy_mode = if svc.effective_zero_downtime() {
            tr("零中断升级", "Zero-Downtime Upgrade")
        } else if svc.has_writable_mounts() {
            tr("可写挂载 · 停旧启新", "Writable mount · Stop-old-first")
        } else {
            tr("常规升级", "Standard Upgrade")
        };
        let cpu_pct = svc.cpu_limit.filter(|&l| l > 0.0).map(|l| ((svc_cpu / ((l as f32) * 100.0)) * 100.0).clamp(0.0, 100.0)).unwrap_or(0.0);
        let mem_pct = svc.memory_mb.filter(|&l| l > 0).map(|l| ((svc_mem as f32 / (l as f32 * 1024.0 * 1024.0)) * 100.0).clamp(0.0, 100.0)).unwrap_or(0.0);
        let img_copy = svc.image.clone();
        let dns_val = if svc.container_port > 0 {
            format!("{}:{}", svc.edge_alias(&spec.id), svc.container_port)
        } else {
            svc.edge_alias(&spec.id)
        };
        let dns_copy = dns_val.clone();
        let hc_txt = match svc.health.kind {
            HealthKind::None => tr("跟随镜像健康检查", "Image Healthcheck").to_string(),
            HealthKind::Disabled => tr("关闭健康检查", "Healthcheck Off").to_string(),
            HealthKind::Http => format!("HTTP {}", svc.health.target),
            HealthKind::Tcp => format!("TCP :{}", if svc.health.port > 0 { svc.health.port } else { svc.container_port }),
            HealthKind::Cmd => tr("自定义命令探活", "Custom CMD Probe").to_string(),
        };
        let au_txt = if svc.auto_update.enabled {
            match svc.auto_update.schedule {
                UpdateSchedule::Daily { hour, minute } => if is_en() { format!("Auto-update daily {hour:02}:{minute:02}") } else { format!("自动更新 每日 {hour:02}:{minute:02}") },
                UpdateSchedule::EveryHours(n) => if is_en() { format!("Auto-update every {n}h") } else { format!("自动更新 每 {n}h") },
                UpdateSchedule::EveryMinutes(n) => if is_en() { format!("Auto-update every {n}m") } else { format!("自动更新 每 {n}m") },
            }
        } else {
            tr("自动更新 未开启", "Auto-update Off").to_string()
        };
        let edit_svc_app_id = spec.id.clone();

        let meter_cell = |label: &'static str, val: String, limit: String, pct: f32, bar_col: Rgba| {
            div()
                .w(px(180.0))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(label))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_baseline()
                                .gap(px(4.0))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(val))
                                .child(div().font_family(MONO).text_size(px(10.5)).text_color(c::ghost()).child(limit)),
                        ),
                )
                .child(
                    div()
                        .h(px(3.0))
                        .w_full()
                        .rounded(px(99.0))
                        .bg(c::field())
                        .overflow_hidden()
                        .child(div().h_full().w(relative((pct / 100.0).max(if pct > 0.0 { 0.03 } else { 0.0 }))).rounded(px(99.0)).bg(bar_col)),
                )
        };

        let policy_chip = |txt: String, mono: bool| {
            div()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(t::RADIUS_XS))
                .bg(c::field())
                .when(mono, |d| d.font_family(MONO))
                .text_size(px(10.5))
                .text_color(c::muted())
                .child(txt)
        };

        let hero_card = panel()
            .child(
                div()
                    .px(px(18.0))
                    .py(px(14.0))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(14.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(320.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(div().font_family(MONO).text_size(px(16.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(svc.name.clone()))
                                    .child(
                                        div()
                                            .px(px(7.5))
                                            .py(px(2.0))
                                            .rounded(px(99.0))
                                            .bg(rep_bg)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .child(div().size(px(5.0)).rounded_full().bg(rep_col))
                                            .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(rep_col).child(rep_txt)),
                                    )
                                    .when_some(self.apps_service_updating(spec.id.as_str(), svc.name.as_str()), |d, upd_lbl| {
                                        d.child(
                                            div()
                                                .px(px(7.5))
                                                .py(px(2.0))
                                                .rounded(px(99.0))
                                                .bg(c::accent_soft())
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.0))
                                                .child(div().size(px(5.0)).rounded_full().bg(c::accent()))
                                                .child(div().text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::MEDIUM).text_color(c::accent()).child(upd_lbl)),
                                        )
                                    })
                                    .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(deploy_mode)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(14.0))
                                    .child(
                                        div()
                                            .id("app-ov-img-copy")
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(c::text()))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::secondary())
                                            .child(icon(IconName::Box, 11.5, c::muted()))
                                            .child(svc.image.clone())
                                            .child(icon(IconName::Copy, 10.5, c::ghost()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(img_copy.clone()));
                                                this.dock.notice = Some((tr("已复制容器镜像地址", "Copied container image").into(), Instant::now()));
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id("app-ov-dns-copy")
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(c::text()))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::muted())
                                            .child(icon(IconName::Network, 11.5, c::muted()))
                                            .child(dns_val.clone())
                                            .child(icon(IconName::Copy, 10.5, c::ghost()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(dns_copy.clone()));
                                                this.dock.notice = Some((tr("已复制服务内网地址", "Copied service internal address").into(), Instant::now()));
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        crate::ui::button("app-ov-edit-svc", IconName::Settings, tr("编辑服务", "Edit Service"))
                            .h(px(30.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_edit_svc(edit_svc_app_id.clone(), svc_idx, window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(11.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(20.0))
                            .child(meter_cell(
                                "CPU",
                                if ready > 0 { format!("{svc_cpu:.1}%") } else { "—".into() },
                                svc.cpu_limit.map(|v| if is_en() { format!("/ {v:.2} cores") } else { format!("/ {v:.2} 核") }).unwrap_or_else(|| tr("/ 不限", "/ Unlimited").into()),
                                cpu_pct,
                                c::cpu(),
                            ))
                            .child(meter_cell(
                                tr("内存", "Memory"),
                                if ready > 0 { docker::fmt_bytes(svc_mem) } else { "—".into() },
                                svc.memory_mb.map(|v| format!("/ {v} MB")).unwrap_or_else(|| tr("/ 不限", "/ Unlimited").into()),
                                mem_pct,
                                c::mem(),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(policy_chip(if is_en() { format!("Restart {}", svc.restart_policy) } else { format!("重启 {}", svc.restart_policy) }, true))
                            .child(policy_chip(hc_txt, false))
                            .child(policy_chip(au_txt, false))
                            .child(policy_chip(
                                if !self.dock.apps.logd_status.active {
                                    tr("日志聚合 未开启", "Logs Not Enabled").to_string()
                                } else if svc.log_collect.capture_stdout && !svc.log_collect.file_paths.is_empty() {
                                    if is_en() { format!("Logs stdout + {} files", svc.log_collect.file_paths.len()) } else { format!("日志聚合 stdout + {} 文件", svc.log_collect.file_paths.len()) }
                                } else if svc.log_collect.capture_stdout {
                                    tr("日志聚合 stdout", "Logs stdout").to_string()
                                } else if !svc.log_collect.file_paths.is_empty() {
                                    if is_en() { format!("Logs {} files", svc.log_collect.file_paths.len()) } else { format!("日志聚合 {} 文件", svc.log_collect.file_paths.len()) }
                                } else {
                                    tr("日志聚合 已关闭", "Logs Off").to_string()
                                },
                                false,
                            ))
                            .when(svc.ipv6, |d| d.child(policy_chip(tr("IPv6 出网", "IPv6 Egress").to_string(), true)))
                            .children(svc.extra_networks.iter().map(|n| policy_chip(if is_en() { format!("Net {n}") } else { format!("网络 {n}") }, true))),
                    ),
            );

        // ======================== 2. 下方均衡双栏：左栏（访问入口 + 运行实例），右栏（存储挂载 + 环境变量） ========================
        let mut left_col = div().flex_1().min_w(px(380.0)).flex().flex_col().gap(px(14.0));
        let mut right_col = div().flex_1().min_w(px(340.0)).flex().flex_col().gap(px(14.0));

        // 左 1：访问入口（域名直接可点击在浏览器打开）
        let ep_summary = if !svc.domains.is_empty() {
            if is_en() { format!("{} domains · :{}", svc.domains.len(), svc.container_port) } else { format!("{} 个域名 · :{}", svc.domains.len(), svc.container_port) }
        } else if svc.host_port > 0 {
            if is_en() { format!("Host :{} → :{}", svc.host_port, svc.container_port) } else { format!("宿主机 :{} → :{}", svc.host_port, svc.container_port) }
        } else if svc.container_port > 0 {
            if is_en() { format!("Internal · :{}", svc.container_port) } else { format!("仅内网 · :{}", svc.container_port) }
        } else {
            tr("仅内网", "Internal Only").to_string()
        };
        let can_open_site = matches!(self.dock.apps.snap.edge, EdgeStatus::Ready { .. });
        let mut ep_card = panel().child(panel_head(
            tr("访问入口", "Endpoints"),
            Some(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(ep_summary).into_any_element()),
        ));
        if !svc.domains.is_empty() {
            let dlen = svc.domains.len();
            for (di, d) in svc.domains.iter().enumerate() {
                let https = d.has_https();
                let url = format!("{}://{}", if https { "https" } else { "http" }, d.host);
                let url_open = url.clone();
                let url_copy = url.clone();
                let spec_for_dom = spec.clone();
                let svc_for_dom = svc.clone();
                let dom_for_site = d.clone();
                let cert_lbl = if d.auto_cert {
                    tr("ACME 自动", "ACME Auto").to_string()
                } else if !d.cert.is_empty() {
                    d.cert.clone()
                } else {
                    tr("仅 HTTP", "HTTP Only").to_string()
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
                                .id(("app-ov-dom-open", di))
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.open_url(&url_open);
                                }))
                                .child(icon(if https { IconName::Lock } else { IconName::Globe }, 13.0, if https { c::online() } else { c::muted() }))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CONTROL)).text_color(c::text()).child(d.host.clone()))
                                .child(div().text_size(px(11.0)).text_color(c::ghost()).child("↗")),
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
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded(px(t::RADIUS_XS))
                                        .bg(c::field())
                                        .font_family(MONO)
                                        .text_size(px(10.5))
                                        .text_color(c::muted())
                                        .child(cert_lbl),
                                )
                                .when(can_open_site, |el| {
                                    el.child(super::syspages::tip(
                                        super::dockerpages::icon_btn(("app-ov-dom-cfg", di), IconName::Settings, c::muted()).on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.web_open_app_domain_site_drawer(&spec_for_dom, &svc_for_dom, &dom_for_site, window, cx);
                                            },
                                        )),
                                        tr("网站配置（证书、限流、代理等）", "Website config (certs, rate limit, proxy, etc.)"),
                                    ))
                                })
                                .child(super::syspages::tip(
                                    super::dockerpages::icon_btn(("app-ov-dom-copy", di), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(url_copy.clone()));
                                        this.dock.notice = Some(((if is_en() { format!("Copied {url_copy}") } else { format!("已复制 {url_copy}") }).into(), Instant::now()));
                                        cx.notify();
                                    })),
                                    tr("复制访问地址", "Copy URL"),
                                )),
                        ),
                );
            }
        } else if svc.host_port > 0 {
            let host_ip = self
                .workspace
                .active
                .and_then(|i| self.workspace.tabs.get(i))
                .and_then(|t| t.node())
                .and_then(|id| self.node_by_id(id))
                .map(|n| {
                    let h = n.user_host.rsplit_once('@').map(|(_, h)| h).unwrap_or(&n.user_host);
                    if let Some(rest) = h.strip_prefix('[') {
                        rest.split(']').next().map(|ip| format!("[{ip}]")).unwrap_or_else(|| h.to_string())
                    } else {
                        h.split(':').next().unwrap_or(h).to_string()
                    }
                })
                .filter(|s| !s.is_empty());
            let hp_url = host_ip
                .as_deref()
                .map(|ip| format!("http://{ip}:{}", svc.host_port));
            let hp_open = hp_url.clone();
            let hp_copy = hp_url.clone();
            ep_card = ep_card.child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .id("app-ov-hp-open")
                            .flex_1()
                            .min_w_0()
                            .when(hp_open.is_some(), |d| d.cursor_pointer())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .when_some(hp_open, |d, u| {
                                d.on_click(cx.listener(move |_, _, _, cx| {
                                    cx.open_url(&u);
                                }))
                            })
                            .child(icon(IconName::Globe, 13.0, c::accent()))
                            .child(
                                div()
                                    .truncate()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CONTROL))
                                    .text_color(c::text())
                                    .child(hp_url.unwrap_or_else(|| if is_en() { format!("Host :{}", svc.host_port) } else { format!("宿主机 :{}", svc.host_port) })),
                            )
                            .when(host_ip.is_some(), |d| d.child(div().text_size(px(11.0)).text_color(c::ghost()).child("↗"))),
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
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(t::RADIUS_XS))
                                    .bg(c::field())
                                    .font_family(MONO)
                                    .text_size(px(10.5))
                                    .text_color(c::muted())
                                    .child(format!(":{} → :{}", svc.host_port, svc.container_port)),
                            )
                            .when_some(hp_copy, |el, u| {
                                el.child(super::syspages::tip(
                                    super::dockerpages::icon_btn(("app-ov-hp-copy", 0), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(u.clone()));
                                        this.dock.notice = Some(((if is_en() { format!("Copied {u}") } else { format!("已复制 {u}") }).into(), Instant::now()));
                                        cx.notify();
                                    })),
                                    tr("复制访问地址", "Copy URL"),
                                ))
                            }),
                    ),
            );
        } else {
            let internal_url = format!("http://{dns_val}");
            let internal_copy = internal_url.clone();
            ep_card = ep_card.child(
                div()
                    .px(px(16.0))
                    .py(px(11.0))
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
                            .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("仅应用内网可访问（不对外暴露）", "Accessible only within the app private network (not exposed publicly)")))
                            .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::secondary()).child(internal_url)),
                    )
                    .child(super::syspages::tip(
                        super::dockerpages::icon_btn(("app-ov-int-copy", 0), IconName::Copy, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(internal_copy.clone()));
                            this.dock.notice = Some(((if is_en() { format!("Copied {internal_copy}") } else { format!("已复制 {internal_copy}") }).into(), Instant::now()));
                            cx.notify();
                        })),
                        tr("复制内网地址", "Copy Internal Address"),
                    )),
            );
        }
        left_col = left_col.child(ep_card);

        // 左 2：运行实例
        let mut inst_card = panel().child(panel_head(
            tr("运行实例", "Instances"),
            Some(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if is_en() { format!("{ready}/{} replicas", svc.replicas) } else { format!("{ready}/{} 副本", svc.replicas) }).into_any_element()),
        ));
        if cts.is_empty() {
            inst_card = inst_card.child(
                div()
                    .px(px(16.0))
                    .py(px(22.0))
                    .text_center()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::muted())
                    .child(tr("当前没有运行中的副本容器", "No running replica containers")),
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
                        .py(px(11.0))
                        .when(i + 1 < total, |d| d.border_b_1().border_color(c::line()))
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
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(div().size(px(6.5)).rounded_full().bg(if up { c::online() } else { c::danger() }))
                                        .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(cname)),
                                )
                                .child(
                                    div()
                                        .pl(px(14.5))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(7.0))
                                        .text_size(px(t::TYPE_MICRO))
                                        .text_color(c::muted())
                                        .child(div().truncate().child(ct.status.clone()))
                                        .when(up, |d| {
                                            d.child(div().text_color(c::ghost()).child("·"))
                                                .child(div().font_family(MONO).text_color(c::secondary()).child(format!("CPU {:.1}%", st.cpu)))
                                                .child(div().text_color(c::ghost()).child("·"))
                                                .child(div().font_family(MONO).text_color(c::secondary()).child(docker::fmt_bytes(st.mem)))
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
                                    inst_act(("app-rep-log", i), IconName::ScrollText, tr("日志", "Logs")).on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock.apps.tab = AppTab::Logs;
                                        this.apps_fetch_logs(cn2.clone(), cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-term", i), IconName::SquareTerminal, tr("终端", "Terminal")).on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn3.clone(), up, super::ctpanel::CtTab::Term, window, cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-file", i), IconName::Folder, tr("文件", "Files")).on_click(cx.listener(move |this, _, window, cx| {
                                        this.ct_open(cn1.clone(), up, super::ctpanel::CtTab::Files, window, cx);
                                    })),
                                )
                                .child(
                                    inst_act(("app-rep-rst", i), IconName::RotateCw, tr("重启", "Restart")).on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock_act(crate::docker::Action::Restart(cn4.clone()), cx);
                                    })),
                                ),
                        ),
                );
            }
        }
        left_col = left_col.child(inst_card);

        // 右 1：存储挂载
        let mut mnt_card = panel().child(panel_head(
            tr("存储挂载", "Storage Mounts"),
            Some(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if is_en() { format!("{} mounts", svc.mounts.len()) } else { format!("{} 个挂载", svc.mounts.len()) }).into_any_element()),
        ));
        if svc.mounts.is_empty() {
            mnt_card = mnt_card.child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child(tr("无持久化挂载目录（无状态容器）", "No persistent mounts (stateless container)")),
            );
        } else {
            let mlen = svc.mounts.len();
            for (mi, m) in svc.mounts.iter().enumerate() {
                let (rw_txt, rw_col, rw_bg) = if m.read_only {
                    ("RO", c::online(), c::online_soft())
                } else {
                    ("RW", c::warn(), c::warn_soft())
                };
                mnt_card = mnt_card.child(
                    div()
                        .px(px(16.0))
                        .py(px(9.5))
                        .when(mi + 1 < mlen, |d| d.border_b_1().border_color(c::line()))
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
        right_col = right_col.child(mnt_card);

        // 右 2：环境变量（明文键值表 + 一键复制 .env）
        let dotenv_all = apps::format_dotenv(&svc.env);
        let env_head_right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if is_en() { format!("{} items", svc.env.len()) } else { format!("{} 项", svc.env.len()) }))
            .when(!svc.env.is_empty(), |d| {
                d.child(
                    div()
                        .id("app-ov-env-copy-all")
                        .h(px(22.0))
                        .px(px(7.0))
                        .rounded(px(t::RADIUS_XS))
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()).text_color(c::text()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::muted())
                        .child(icon(IconName::Copy, 10.5, c::muted()))
                        .child(tr("复制 .env", "Copy .env"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(dotenv_all.clone()));
                            this.dock.notice = Some((tr("已复制环境变量（.env 格式）", "Copied env vars (.env format)").into(), Instant::now()));
                            cx.notify();
                        })),
                )
            })
            .into_any_element();
        let mut env_card = panel().child(panel_head(tr("环境变量", "Environment Variables"), Some(env_head_right)));
        if svc.env.is_empty() {
            env_card = env_card.child(
                div()
                    .px(px(16.0))
                    .py(px(12.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .child(tr("暂无自定义环境变量", "No custom environment variables")),
            );
        } else {
            let elen = svc.env.len();
            let mut env_list = div()
                .id("app-ov-env-scroll")
                .max_h(px(280.0))
                .overflow_y_scroll()
                .flex()
                .flex_col();
            for (ei, e) in svc.env.iter().enumerate() {
                let val_disp = if !e.value.is_empty() {
                    e.value.clone()
                } else if e.has_saved {
                    tr("(已保存在服务器)", "(saved on server)").to_string()
                } else {
                    String::new()
                };
                let kv_copy = format!("{}={}", e.key, e.value);
                env_list = env_list.child(
                    div()
                        .id(("app-ov-env-row", ei))
                        .px(px(16.0))
                        .py(px(7.5))
                        .when(ei + 1 < elen, |d| d.border_b_1().border_color(c::line().opacity(0.7)))
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(kv_copy.clone()));
                            this.dock.notice = Some((tr("已复制环境变量条目", "Copied env var entry").into(), Instant::now()));
                            cx.notify();
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(div().flex_shrink_0().font_family(MONO).text_size(px(11.5)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(e.key.clone()))
                        .child(div().flex_1().min_w_0().truncate().text_right().font_family(MONO).text_size(px(11.5)).text_color(if e.value.is_empty() { c::ghost() } else { c::text() }).child(val_disp)),
                );
            }
            env_card = env_card.child(env_list);
        }
        right_col = right_col.child(env_card);

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(hero_card)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap(px(14.0))
                    .child(left_col)
                    .child(right_col),
            )
    }

    fn apps_tab_logs(&self, spec: &AppSpec, svc: &AppService, cx: &mut Context<Self>) -> Div {
        let archive_mode = self.dock.apps.log_archive_mode;
        let logd_st = &self.dock.apps.logd_status;
        let app_id_for_mode = spec.id.clone();
        let svc_name_for_mode = svc.name.clone();

        let mode_switch = div()
            .h(px(30.0))
            .p(px(2.0))
            .rounded(px(t::RADIUS_SM))
            .bg(c::field())
            .border_1()
            .border_color(c::border())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .id("app-log-mode-live")
                    .h_full()
                    .px(px(10.0))
                    .rounded(px(t::RADIUS_XS))
                    .bg(if !archive_mode { c::seg_active() } else { c::bg().opacity(0.0) })
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .text_size(px(t::TYPE_MICRO))
                    .font_weight(if !archive_mode { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if !archive_mode { c::text() } else { c::muted() })
                    .child(tr("实时日志", "Live Logs"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.apps.log_archive_mode = false;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("app-log-mode-archive")
                    .h_full()
                    .px(px(10.0))
                    .rounded(px(t::RADIUS_XS))
                    .bg(if archive_mode { c::seg_active() } else { c::bg().opacity(0.0) })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(t::TYPE_MICRO))
                    .font_weight(if archive_mode { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(if archive_mode { c::text() } else { c::muted() })
                    .child(div().size(px(5.0)).rounded_full().bg(if logd_st.active { c::online() } else { c::ghost() }))
                    .child(tr("聚合日志", "Aggregated Logs"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.apps.log_archive_mode = true;
                        if this.dock.apps.log_all_services {
                            this.dock.apps.logd_all_services = true;
                        }
                        if !this.dock.apps.logd_status.checked {
                            this.apps_logd_probe();
                        } else if this.dock.apps.logd_status.active {
                            let sv = (!this.dock.apps.logd_all_services).then(|| svc_name_for_mode.clone());
                            this.apps_logd_query(app_id_for_mode.clone(), sv, cx);
                        }
                        cx.notify();
                    })),
            );

        if archive_mode {
            return self.apps_tab_logs_archive(spec, svc, mode_switch, cx);
        }

        let all_svcs_mode = self.dock.apps.log_all_services;
        let all_app_ct_count: usize = spec
            .services
            .iter()
            .map(|s| self.apps_service_containers(&spec.id, &s.name).len())
            .sum();
        let app_domains: Vec<String> = {
            let mut hs: Vec<String> = Vec::new();
            for s in &spec.services {
                for dm in &s.domains {
                    let h = dm.host.trim();
                    if !h.is_empty() && !hs.iter().any(|x| x == h) {
                        hs.push(h.to_string());
                    }
                }
            }
            hs
        };
        let app_domain_count = app_domains.len();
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

        // 1. 融合式控制台顶栏（模式切换 + 全局日志聚合 + 当前服务副本标签 + 右侧轻量工具组）
        let spec_for_all = spec.clone();
        let all_btn_lbl = if app_domain_count > 0 {
            tr("全部服务 + 网站", "All Services + Sites").to_string()
        } else {
            if is_en() { format!("All Services ({})", spec.services.len()) } else { format!("全部服务 ({})", spec.services.len()) }
        };
        let mut head = div()
            .h(px(46.0))
            .px(px(12.0))
            .border_b_1()
            .border_color(c::line())
            .bg(c::drawer())
            .flex()
            .flex_row()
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
                    .child(mode_switch)
                    .child({
                        let fallback_rep = cur_name.clone();
                        div()
                            .id("app-log-all-svcs")
                            .h(px(30.0))
                            .px(px(10.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(if all_svcs_mode { c::accent_soft() } else { c::bg().opacity(0.0) })
                            .border_1()
                            .border_color(if all_svcs_mode { c::accent().opacity(0.45) } else { c::border().opacity(0.6) })
                            .cursor_pointer()
                            .hover(|s| if all_svcs_mode { s } else { s.bg(c::hover()) })
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.dock.apps.log_all_services {
                                    this.dock.apps.log_all_services = false;
                                    this.dock.apps.log_svc_filter = None;
                                    if let Some(cname) = fallback_rep.clone() {
                                        this.apps_fetch_logs(cname, cx);
                                    } else {
                                        this.dock.apps.log_text.clear();
                                        cx.notify();
                                    }
                                } else {
                                    this.apps_fetch_all_logs(&spec_for_all, cx);
                                }
                            }))
                            .child(icon(IconName::Layers, 11.5, if all_svcs_mode { c::accent() } else { c::muted() }))
                            .child(
                                div()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .font_weight(if all_svcs_mode { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if all_svcs_mode { c::text() } else { c::muted() })
                                    .child(all_btn_lbl),
                            )
                    })
                    .children(cts.iter().enumerate().map(|(i, ct)| {
                        let cname = ct.name.clone();
                        let active = !all_svcs_mode && cur_name.as_deref() == Some(cname.as_str());
                        let up = ct.running();
                        let target = cname.clone();
                        div()
                            .id(("app-log-rep", i))
                            .h(px(30.0))
                            .px(px(10.0))
                            .rounded(px(t::RADIUS_SM))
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

        let loading = self.dock.apps.log_loading;
        let select_mode = self.dock.apps.log_select_mode;
        let following = !self.dock.apps.log_follow_paused && !select_mode;
        let follow_btn = super::syspages::tip(
            div()
                .id("app-log-follow")
                .h(px(26.0))
                .px(px(8.0))
                .rounded(px(t::RADIUS_XS))
                .bg(if following { c::online_soft() } else { c::bg().opacity(0.0) })
                .border_1()
                .border_color(if following { c::online().opacity(0.35) } else { c::bg().opacity(0.0) })
                .cursor_pointer()
                .hover(|s| if following { s } else { s.bg(c::hover()) })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(if following { c::online() } else { c::muted() })
                .child(div().size(px(5.5)).rounded_full().bg(if following { c::online() } else { c::ghost() }))
                .child(if following { tr("跟随最新", "Following") } else { tr("已暂停", "Paused") })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.apps.log_follow_paused = !this.dock.apps.log_follow_paused;
                    if !this.dock.apps.log_follow_paused {
                        this.dock.apps.log_select_mode = false;
                        this.dock.apps.log_scroll.scroll_to_bottom();
                        this.dock.apps.log_last_asked = Some(Instant::now() - Duration::from_secs(60));
                    }
                    cx.notify();
                })),
            if following {
                tr("自动定时刷新并跟随最新日志（点击暂停）", "Auto-refresh and follow latest logs (click to pause)")
            } else {
                tr("已暂停自动刷新（点击恢复跟随最新）", "Auto-refresh paused (click to resume)")
            },
        );
        let select_btn = div()
            .id("app-log-select-mode")
            .h(px(26.0))
            .px(px(8.0))
            .rounded(px(t::RADIUS_XS))
            .bg(if select_mode { c::accent_soft() } else { c::bg().opacity(0.0) })
            .border_1()
            .border_color(if select_mode { c::accent().opacity(0.45) } else { c::bg().opacity(0.0) })
            .cursor_pointer()
            .hover(|s| if select_mode { s } else { s.bg(c::hover()) })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .text_size(px(t::TYPE_CAPTION))
            .text_color(if select_mode { c::text() } else { c::secondary() })
            .child(icon(IconName::FileText, 12.0, if select_mode { c::accent() } else { c::muted() }))
            .child(if select_mode { tr("退出划选", "Exit Select") } else { tr("划词复制", "Select Text") })
            .on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.log_select_mode = !this.dock.apps.log_select_mode;
                cx.notify();
            }));
        let refresh_btn = |on_click: Box<dyn Fn(&mut Home, &ClickEvent, &mut Window, &mut Context<Home>)>| {
            div()
                .id("app-log-refresh")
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
                .child(icon(IconName::RefreshCw, 12.5, c::muted()))
                .child(tr("刷新", "Refresh"))
                .child(div().size(px(5.0)).rounded_full().bg(if loading { c::online() } else { c::bg().opacity(0.0) }))
                .on_click(cx.listener(move |this, ev, window, cx| {
                    on_click(this, ev, window, cx);
                }))
        };
        if all_svcs_mode {
            let spec_ref = spec.clone();
            head = head.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(follow_btn)
                    .child(select_btn)
                    .child(refresh_btn(Box::new(move |this, _, _, cx| {
                        this.apps_fetch_all_logs(&spec_ref, cx);
                    }))),
            );
        } else if let Some(cname) = cur_name.clone() {
            let (c_ref, c_term, c_file, c_live) = (cname.clone(), cname.clone(), cname.clone(), cname.clone());
            head = head.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .child(follow_btn)
                    .child(select_btn)
                    .child(refresh_btn(Box::new(move |this, _, _, cx| {
                        this.apps_fetch_logs(c_ref.clone(), cx);
                    })))
                    .child(tool_btn("app-log-live", IconName::ScrollText, tr("实时流", "Stream")).on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_live.clone(), cur_up, super::ctpanel::CtTab::Logs, window, cx);
                    })))
                    .child(tool_btn("app-log-file", IconName::Folder, tr("文件", "Files")).on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_file.clone(), cur_up, super::ctpanel::CtTab::Files, window, cx);
                    })))
                    .child(tool_btn("app-log-term", IconName::SquareTerminal, tr("终端", "Terminal")).on_click(cx.listener(move |this, _, window, cx| {
                        this.ct_open(c_term.clone(), cur_up, super::ctpanel::CtTab::Term, window, cx);
                    }))),
            );
        }

        // 1.5 全局模式下多来源快捷过滤条（各业务服务 + 各域名独立筛选，前端本地秒级过滤）
        let active_filter = self.dock.apps.log_svc_filter.clone();
        let svc_filter_bar = (all_svcs_mode && (spec.services.len() > 1 || app_domain_count > 0)).then(|| {
            div()
                .px(px(12.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(c::line())
                .bg(c::drawer().opacity(0.65))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("筛选来源", "Filter Source")))
                .child(
                    div()
                        .id("app-log-flt-all")
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(99.0))
                        .bg(if active_filter.is_none() { c::seg_active() } else { c::field().opacity(0.5) })
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(if active_filter.is_none() { c::text() } else { c::muted() })
                        .child(tr("全部", "All"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.log_svc_filter = None;
                            cx.notify();
                        })),
                )
                .children(spec.services.iter().enumerate().map(|(si, s)| {
                    let sname = s.name.clone();
                    let on = active_filter.as_deref() == Some(sname.as_str());
                    let col = svc_badge_color(spec, &sname);
                    let click_name = sname.clone();
                    div()
                        .id(("app-log-flt-svc", si))
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(99.0))
                        .bg(if on { col.opacity(0.16) } else { c::field().opacity(0.45) })
                        .border_1()
                        .border_color(if on { col.opacity(0.45) } else { c::bg().opacity(0.0) })
                        .cursor_pointer()
                        .hover(|st| if on { st } else { st.bg(c::hover()) })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.dock.apps.log_svc_filter.as_deref() == Some(click_name.as_str()) {
                                this.dock.apps.log_svc_filter = None;
                            } else {
                                this.dock.apps.log_svc_filter = Some(click_name.clone());
                            }
                            cx.notify();
                        }))
                        .child(div().size(px(5.5)).rounded_full().bg(col))
                        .child(div().font_family(MONO).text_size(px(11.0)).text_color(if on { c::text() } else { c::secondary() }).child(sname))
                }))
                .when(app_domain_count > 0, |d| {
                    d.child(div().w(px(1.0)).h(px(13.0)).bg(c::line()))
                        .children(app_domains.iter().enumerate().map(|(di, host)| {
                            let on = active_filter.as_deref() == Some(host.as_str());
                            let col = svc_badge_color(spec, host);
                            let click_host = host.clone();
                            div()
                                .id(("app-log-flt-dom", di))
                                .h(px(22.0))
                                .px(px(8.0))
                                .rounded(px(99.0))
                                .bg(if on { col.opacity(0.16) } else { c::field().opacity(0.45) })
                                .border_1()
                                .border_color(if on { col.opacity(0.45) } else { c::bg().opacity(0.0) })
                                .cursor_pointer()
                                .hover(|st| if on { st } else { st.bg(c::hover()) })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.dock.apps.log_svc_filter.as_deref() == Some(click_host.as_str()) {
                                        this.dock.apps.log_svc_filter = None;
                                    } else {
                                        this.dock.apps.log_svc_filter = Some(click_host.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(icon(IconName::Globe, 10.5, col))
                                .child(div().font_family(MONO).text_size(px(11.0)).text_color(if on { c::text() } else { c::secondary() }).child(host.clone()))
                        }))
                })
        });

        // 2. 带行号、统一时间格式（MM-DD HH:MM:SS）、彩色服务徽章与语义着色的终端日志正文区
        let parsed_all: Vec<GlobalLogLine> = if all_svcs_mode {
            parse_global_log_output(&self.dock.apps.log_text)
        } else {
            self.dock
                .apps
                .log_text
                .lines()
                .map(|raw| {
                    if let Some((head_tok, rest)) = raw.split_once(' ')
                        && let Some(ms) = parse_rfc3339_ms(head_tok)
                    {
                        GlobalLogLine {
                            ts_ms: Some(ms),
                            svc: svc.name.clone(),
                            msg: rest.to_string(),
                        }
                    } else {
                        GlobalLogLine {
                            ts_ms: None,
                            svc: svc.name.clone(),
                            msg: raw.to_string(),
                        }
                    }
                })
                .collect()
        };
        let total_line_count = parsed_all.len();
        let filtered_lines: Vec<GlobalLogLine> = if let Some(ref flt) = active_filter
            && all_svcs_mode
        {
            parsed_all
                .into_iter()
                .filter(|l| l.svc == *flt)
                .collect()
        } else {
            parsed_all
        };
        let line_count = filtered_lines.len();

        let no_cts = if all_svcs_mode {
            all_app_ct_count == 0 && app_domain_count == 0
        } else {
            cts.is_empty()
        };
        let body = if no_cts && !self.demo {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child(if all_svcs_mode {
                    tr("当前应用还没有运行中的服务容器或网站域名", "No running service containers or website domains in this app")
                } else {
                    tr("当前服务还没有运行中的副本容器", "No running replica containers for this service")
                })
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
                .child(if all_svcs_mode {
                    tr("正在聚合拉取应用内所有服务与网站日志…", "Fetching logs from all services and sites…")
                } else {
                    tr("正在拉取最近 200 行容器日志…", "Fetching last 200 container log lines…")
                })
                .into_any_element()
        } else if filtered_lines.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::ghost())
                .child(if active_filter.is_some() {
                    tr("筛选的来源暂无日志输出", "No log output for selected source")
                } else {
                    tr("暂无日志输出", "No log output")
                })
                .into_any_element()
        } else if select_mode && let Some(v) = &self.dock.apps.log_select_view {
            div()
                .flex_1()
                .min_h_0()
                .p(px(8.0))
                .bg(c::sunken().opacity(0.85))
                .child(v.view())
                .into_any_element()
        } else {
            div()
                .id("app-log-box")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.dock.apps.log_scroll)
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                    let dy = match ev.delta {
                        ScrollDelta::Pixels(p) => f32::from(p.y),
                        ScrollDelta::Lines(l) => l.y * 28.0,
                    };
                    if dy.abs() < 0.1 {
                        return;
                    }
                    let h = &this.dock.apps.log_scroll;
                    let max_y = f32::from(h.max_offset().y);
                    let cur_y = -f32::from(h.offset().y);
                    if dy > 0.0 && max_y > 4.0 && !this.dock.apps.log_follow_paused {
                        // 向上滚动看历史：自动暂停跟随最新
                        this.dock.apps.log_follow_paused = true;
                        cx.notify();
                    } else if dy < 0.0 && this.dock.apps.log_follow_paused {
                        // 向下滚到底部：自动重新开启跟随最新
                        let next_y = (cur_y - dy).min(max_y);
                        if max_y <= 4.0 || max_y - next_y <= 16.0 {
                            this.dock.apps.log_follow_paused = false;
                            this.dock.apps.log_scroll.scroll_to_bottom();
                            cx.notify();
                        }
                    }
                }))
                .py(px(8.0))
                .bg(c::sunken().opacity(0.85))
                .flex()
                .flex_col()
                .children(filtered_lines.iter().enumerate().map(|(li, line)| {
                    let upper = line.msg.to_ascii_uppercase();
                    let (row_bg, msg_col) = if upper.contains("ERROR")
                        || upper.contains("FATAL")
                        || upper.contains("PANIC")
                        || upper.contains(" 500 ")
                        || upper.contains(" 502 ")
                        || upper.contains(" 503 ")
                        || upper.contains(" 504 ")
                    {
                        (c::danger().opacity(0.08), c::danger())
                    } else if upper.contains("WARN") || upper.contains(" 404 ") || upper.contains(" 499 ") {
                        (c::warn_soft().opacity(0.28), c::warn())
                    } else if upper.contains("INFO") {
                        (c::bg().opacity(0.0), c::text())
                    } else {
                        (c::bg().opacity(0.0), c::secondary())
                    };
                    let sc = svc_badge_color(spec, &line.svc);
                    let ts_str = line.ts_ms.map(crate::logd::fmt_ts_short);
                    let line_copy = match &ts_str {
                        Some(ts) => format!("[{ts}] [{}] {}", line.svc, line.msg),
                        None => format!("[{}] {}", line.svc, line.msg),
                    };
                    div()
                        .id(("app-log-row", li))
                        .px(px(12.0))
                        .py(px(1.5))
                        .bg(row_bg)
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(line_copy.clone()));
                            this.dock.notice = Some((tr("已复制该行日志", "Copied log line").into(), Instant::now()));
                            cx.notify();
                        }))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(9.0))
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
                        .when_some(ts_str, |d, ts| {
                            d.child(div().flex_shrink_0().text_color(c::ghost()).child(ts))
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .rounded(px(3.0))
                                .bg(sc.opacity(0.13))
                                .text_size(px(10.5))
                                .text_color(sc)
                                .child(line.svc.clone()),
                        )
                        .child(div().flex_1().min_w_0().text_color(msg_col).child(line.msg.clone()))
                }))
                .into_any_element()
        };

        // 3. 极细底部状态脚栏（容器/全局范围 · 行数 · 一键复制日志）
        let copy_log_txt = if all_svcs_mode {
            filtered_lines
                .iter()
                .map(|l| match l.ts_ms {
                    Some(ms) => format!("[{}] [{}] {}", crate::logd::fmt_ts_short(ms), l.svc, l.msg),
                    None => format!("[{}] {}", l.svc, l.msg),
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            self.dock.apps.log_text.clone()
        };
        let foot_label = if all_svcs_mode {
            let scope_info = if app_domain_count > 0 {
                if is_en() { format!("{all_app_ct_count} containers + {app_domain_count} domains") } else { format!("{all_app_ct_count} 个容器 + {app_domain_count} 个域名") }
            } else {
                if is_en() { format!("{all_app_ct_count} containers") } else { format!("{all_app_ct_count} 个容器") }
            };
            if let Some(ref flt) = active_filter {
                if is_en() { format!("Global Logs ({scope_info}) · Filter {flt} · {line_count}/{total_line_count} lines") } else { format!("全局日志（{scope_info}） · 筛选 {flt} · {line_count}/{total_line_count} 行") }
            } else {
                if is_en() { format!("Global Logs ({scope_info}) · {line_count} lines") } else { format!("全局日志（{scope_info}） · {line_count} 行") }
            }
        } else {
            if is_en() { format!("{} · {} lines", cur_name.as_deref().unwrap_or("No instance"), line_count) } else { format!("{} · {} 行", cur_name.as_deref().unwrap_or("无实例"), line_count) }
        };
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
            .child(div().font_family(MONO).child(foot_label))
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
                        .child(tr("复制日志", "Copy Logs"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_log_txt.clone()));
                            this.dock.notice = Some((tr("已复制日志", "Copied logs").into(), Instant::now()));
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
            .children(svc_filter_bar)
            .child(body)
            .child(foot)
    }

    fn apps_tab_logs_archive(&self, spec: &AppSpec, svc: &AppService, mode_switch: Div, cx: &mut Context<Self>) -> Div {
        let a = &self.dock.apps;
        let st = &a.logd_status;
        let app_id = spec.id.clone();
        let svc_name = svc.name.clone();

        // 1. 未安装或未启动时展示简洁引导卡 + 一键安装开启
        if !st.active {
            let busy = a.logd_busy.is_some();
            let btn_lbl = a.logd_busy.unwrap_or(if st.installed { tr("启动 otter-logd", "Start otter-logd") } else { tr("一键安装并开启 otter-logd", "Install & Start otter-logd") });
            let head = div()
                .h(px(46.0))
                .px(px(12.0))
                .border_b_1()
                .border_color(c::line())
                .bg(c::drawer())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(mode_switch)
                .child(
                    div()
                        .font_family(MONO)
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::ghost())
                        .child(if !st.checked { tr("正在检测服务器 otter-logd 状态…", "Checking otter-logd status on server…") } else { tr("未启用日志聚合服务", "Log aggregation is not enabled") }),
                );
            let guide = div()
                .flex_1()
                .min_h(px(260.0))
                .p(px(28.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.0))
                .child(
                    div()
                        .size(px(44.0))
                        .rounded_full()
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::ScrollText, 19.0, c::secondary())),
                )
                .child(div().text_size(px(15.0)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("启用独立轻量日志聚合（otter-logd）", "Enable Lightweight Log Aggregation (otter-logd)")))
                .child(
                    div()
                        .max_w(px(520.0))
                        .text_center()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::muted())
                        .child(tr("独立 Rust 静态二进制（约 550 KB），常驻内存 < 15 MB（systemd 硬限 64 MB / 15% CPU），零监听端口、不破坏 docker logs。支持 stdout/stderr 与容器内日志文件双模式采集，容器重建或升级后历史日志不丢失，默认保留 14 天 / 上限 2 GB 自动淘汰。", "Standalone static Rust binary (~550 KB), < 15 MB RSS (systemd hard cap 64 MB / 15% CPU), zero listening ports, preserves docker logs. Collects stdout/stderr and in-container log files across container rebuilds, retaining 14 days / 2 GB max by default.")),
                )
                .child(
                    div()
                        .pt(px(4.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            crate::ui::button_busy("app-logd-install", IconName::Download, btn_lbl, busy)
                                .h(px(32.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apps_logd_install(cx);
                                })),
                        )
                        .child(
                            crate::ui::button("app-logd-recheck", IconName::RefreshCw, tr("重新检测", "Recheck"))
                                .h(px(32.0))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apps_logd_probe();
                                    cx.notify();
                                })),
                        ),
                );
            return div()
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
                .child(guide);
        }

        // 2. 已启用：工具栏（模式切换 + 范围 + 时间 + 级别 + 关键词搜索）
        let pill = |id: (&'static str, usize), label: &'static str, active: bool| {
            div()
                .id(id)
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(t::RADIUS_XS))
                .bg(if active { c::seg_active() } else { c::bg().opacity(0.0) })
                .border_1()
                .border_color(if active { c::border_strong().opacity(0.6) } else { c::bg().opacity(0.0) })
                .cursor_pointer()
                .hover(|s| if active { s } else { s.bg(c::hover()) })
                .flex()
                .items_center()
                .text_size(px(t::TYPE_MICRO))
                .text_color(if active { c::text() } else { c::muted() })
                .child(label)
        };

        let mut head_left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(mode_switch);

        if spec.services.len() > 1 {
            let (aid_tog, sn_tog) = (app_id.clone(), svc_name.clone());
            let all_on = a.logd_all_services;
            head_left = head_left.child(
                div()
                    .id("app-logd-all-svcs")
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(if all_on { c::accent_soft() } else { c::field() })
                    .border_1()
                    .border_color(if all_on { c::accent().opacity(0.45) } else { c::border() })
                    .cursor_pointer()
                    .hover(|s| if all_on { s } else { s.bg(c::hover()) })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.apps.logd_all_services = !this.dock.apps.logd_all_services;
                        this.dock.apps.logd_source_filter = None;
                        let sv = (!this.dock.apps.logd_all_services).then(|| sn_tog.clone());
                        this.apps_logd_query(aid_tog.clone(), sv, cx);
                    }))
                    .child(icon(IconName::Layers, 11.5, if all_on { c::accent() } else { c::muted() }))
                    .child(
                        div()
                            .text_size(px(t::TYPE_CAPTION))
                            .font_weight(if all_on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                            .text_color(if all_on { c::text() } else { c::muted() })
                            .child(tr("全部服务", "All Services")),
                    ),
            );
        }

        let (q_aid, q_sn) = (app_id.clone(), svc_name.clone());
        let select_mode = a.log_select_mode;
        let head_right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id("app-logd-select-mode")
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(t::RADIUS_XS))
                    .bg(if select_mode { c::accent_soft() } else { c::bg().opacity(0.0) })
                    .border_1()
                    .border_color(if select_mode { c::accent().opacity(0.45) } else { c::bg().opacity(0.0) })
                    .cursor_pointer()
                    .hover(|s| if select_mode { s } else { s.bg(c::hover()) })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(if select_mode { c::text() } else { c::secondary() })
                    .child(icon(IconName::FileText, 12.0, if select_mode { c::accent() } else { c::muted() }))
                    .child(if select_mode { tr("退出划选", "Exit Select") } else { tr("划词复制", "Select Text") })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.apps.log_select_mode = !this.dock.apps.log_select_mode;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("app-logd-search")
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
                    .child(icon(IconName::Search, 12.5, c::muted()))
                    .child(tr("检索", "Search"))
                    .child(div().size(px(5.0)).rounded_full().bg(if a.logd_query_loading { c::online() } else { c::bg().opacity(0.0) }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let sv = (!this.dock.apps.logd_all_services).then(|| q_sn.clone());
                        this.apps_logd_query(q_aid.clone(), sv, cx);
                    })),
            )
            .child(super::syspages::tip(
                div()
                    .id("app-logd-stop")
                    .size(px(26.0))
                    .rounded(px(t::RADIUS_XS))
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconName::Power, 12.0, c::muted()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apps_logd_disable(cx);
                    })),
                tr("停止 otter-logd 日志聚合服务（保留已有数据）", "Stop otter-logd log aggregation service (existing data kept)"),
            ));

        let head = div()
            .h(px(46.0))
            .px(px(12.0))
            .border_b_1()
            .border_color(c::line())
            .bg(c::drawer())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(head_left)
            .child(head_right);

        // 2.2 归档筛选条（时间范围 + 级别 + 关键词搜索）
        let mut filter_left = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(4.0));
        for (ri, rlbl) in ["1h", "6h", "24h", "7d", tr("全部", "All")].iter().enumerate() {
            let (aid, sn) = (app_id.clone(), svc_name.clone());
            filter_left = filter_left.child(pill(("app-logd-range", ri), rlbl, a.logd_range_idx == ri).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.apps.logd_range_idx = ri;
                let sv = (!this.dock.apps.logd_all_services).then(|| sn.clone());
                this.apps_logd_query(aid.clone(), sv, cx);
            })));
        }
        filter_left = filter_left.child(div().mx(px(4.0)).w(px(1.0)).h(px(14.0)).bg(c::line()));
        for (li, llbl) in [tr("全部", "All"), "ERROR", "WARN+"].iter().enumerate() {
            let (aid, sn) = (app_id.clone(), svc_name.clone());
            filter_left = filter_left.child(pill(("app-logd-lvl", li), llbl, a.logd_level_idx == li).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.apps.logd_level_idx = li;
                let sv = (!this.dock.apps.logd_all_services).then(|| sn.clone());
                this.apps_logd_query(aid.clone(), sv, cx);
            })));
        }
        let mut filter_bar = div()
            .px(px(12.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(c::line())
            .bg(c::drawer().opacity(0.65))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(filter_left);
        if let Some(qi) = &a.logd_q_in {
            filter_bar = filter_bar.child(div().w(px(220.0)).child(crate::ui::text_field(qi).h(px(26.0))));
        }

        // 2.5 全部服务模式下的「筛选来源」条（与实时日志保持完全一致的交互）
        let active_src_filter = a.logd_source_filter.clone();
        let src_filter_bar: Option<Div> = (a.logd_all_services && spec.services.len() > 1).then(|| {
            div()
                .px(px(12.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(c::line())
                .bg(c::drawer().opacity(0.65))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("筛选来源", "Filter Source")))
                .child(
                    div()
                        .id("app-logd-flt-all")
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(99.0))
                        .bg(if active_src_filter.is_none() { c::seg_active() } else { c::field().opacity(0.5) })
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover()))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(if active_src_filter.is_none() { c::text() } else { c::muted() })
                        .child(tr("全部", "All"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.logd_source_filter = None;
                            cx.notify();
                        })),
                )
                .children(spec.services.iter().enumerate().map(|(si, s)| {
                    let sname = s.name.clone();
                    let on = active_src_filter.as_deref() == Some(sname.as_str());
                    let col = svc_badge_color(spec, &sname);
                    let click_name = sname.clone();
                    div()
                        .id(("app-logd-flt-svc", si))
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded(px(99.0))
                        .bg(if on { col.opacity(0.16) } else { c::field().opacity(0.45) })
                        .border_1()
                        .border_color(if on { col.opacity(0.45) } else { c::bg().opacity(0.0) })
                        .cursor_pointer()
                        .hover(|st| if on { st } else { st.bg(c::hover()) })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.dock.apps.logd_source_filter.as_deref() == Some(click_name.as_str()) {
                                this.dock.apps.logd_source_filter = None;
                            } else {
                                this.dock.apps.logd_source_filter = Some(click_name.clone());
                            }
                            cx.notify();
                        }))
                        .child(div().size(px(5.5)).rounded_full().bg(col))
                        .child(div().font_family(MONO).text_size(px(11.0)).text_color(if on { c::text() } else { c::secondary() }).child(sname))
                }))
        });

        // 3. 日志结果展示区
        let res = &a.logd_result;
        let filtered_entries: Vec<&crate::logd::ArchiveLogEntry> = res
            .entries
            .iter()
            .filter(|e| active_src_filter.as_deref().is_none_or(|f| e.service == f))
            .collect();
        let body = if a.logd_query_loading && res.entries.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child(crate::ui::dot_spinner(("app-logd-spin", 0), c::accent()))
                .child(tr("正在检索聚合日志…", "Searching aggregated logs…"))
                .into_any_element()
        } else if let Some(ref err) = res.error {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::danger())
                .child(err.clone())
                .into_any_element()
        } else if filtered_entries.is_empty() {
            div()
                .flex_1()
                .min_h(px(220.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("当前筛选条件下暂无聚合日志", "No aggregated logs match the current filter")))
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("若刚启用 otter-logd，新产生的日志会在 3 秒内自动刷盘入库；可在顶部「日志聚合」齿轮中添加容器内日志文件路径", "If otter-logd was just enabled, new logs flush within 3s; add in-container log file paths via the Log Aggregation gear icon above")))
                .into_any_element()
        } else if select_mode && let Some(v) = &a.log_select_view {
            div()
                .flex_1()
                .min_h_0()
                .p(px(8.0))
                .bg(c::sunken().opacity(0.85))
                .child(v.view())
                .into_any_element()
        } else {
            div()
                .id("app-logd-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .py(px(8.0))
                .bg(c::sunken().opacity(0.85))
                .flex()
                .flex_col()
                .children(filtered_entries.iter().enumerate().map(|(i, e)| {
                    let (row_bg, msg_col) = match e.level.as_str() {
                        "error" => (c::danger().opacity(0.08), c::danger()),
                        "warn" => (c::warn_soft().opacity(0.28), c::warn()),
                        "debug" => (c::bg().opacity(0.0), c::muted()),
                        _ => (c::bg().opacity(0.0), c::text()),
                    };
                    let sc = svc_badge_color(spec, &e.service);
                    let file_src = (!matches!(e.source.as_str(), "stdout" | "stderr" | ""))
                        .then(|| e.source.rsplit('/').next().unwrap_or(&e.source).to_string());
                    let line_copy = format!("[{}] [{}] {}", crate::logd::fmt_ts_short(e.ts_ms), e.service, e.msg);
                    div()
                        .id(("app-logd-row", i))
                        .px(px(12.0))
                        .py(px(1.5))
                        .bg(row_bg)
                        .cursor_pointer()
                        .hover(|s| s.bg(c::hover().opacity(0.35)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(line_copy.clone()));
                            this.dock.notice = Some((tr("已复制该条聚合日志", "Copied log entry").into(), Instant::now()));
                            cx.notify();
                        }))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(9.0))
                        .font_family(MONO)
                        .text_size(px(11.5))
                        .line_height(px(18.0))
                        .child(
                            div()
                                .w(px(28.0))
                                .flex_shrink_0()
                                .text_right()
                                .text_color(c::ghost().opacity(0.65))
                                .child(format!("{}", i + 1)),
                        )
                        .child(div().flex_shrink_0().text_color(c::ghost()).child(crate::logd::fmt_ts_short(e.ts_ms)))
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .rounded(px(3.0))
                                .bg(sc.opacity(0.13))
                                .text_size(px(10.5))
                                .text_color(sc)
                                .child(e.service.clone()),
                        )
                        .when_some(file_src, |d, fname| {
                            d.child(div().flex_shrink_0().px(px(5.0)).rounded(px(3.0)).bg(c::field()).text_size(px(10.0)).text_color(c::muted()).child(fname))
                        })
                        .child(div().flex_1().min_w_0().text_color(msg_col).child(e.msg.clone()))
                }))
                .into_any_element()
        };

        // 4. 底部状态栏
        let copy_archive_txt = self.apps_current_log_plain_text();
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
            .font_family(MONO)
            .text_size(px(t::TYPE_MICRO))
            .text_color(c::ghost())
            .child(if is_en() {
                format!(
                    "otter-logd v{} · {} hits{} · {} blocks scanned · App usage {} (retain {}d / limit {})",
                    st.version,
                    filtered_entries.len(),
                    if res.has_more { "+" } else { "" },
                    res.scanned_blocks,
                    docker::fmt_bytes(st.app_bytes.get(&spec.id).copied().unwrap_or(st.disk_bytes)),
                    st.retention_days,
                    if spec.log_max_mb > 0 {
                        apps::fmt_log_limit_mb(spec.log_max_mb)
                    } else {
                        docker::fmt_bytes(st.max_bytes)
                    },
                )
            } else {
                format!(
                    "otter-logd v{} · 命中 {} 条{} · 扫描 {} 块 · 本应用占用 {}（保留 {} 天 / 上限 {}）",
                    st.version,
                    filtered_entries.len(),
                    if res.has_more { "+" } else { "" },
                    res.scanned_blocks,
                    docker::fmt_bytes(st.app_bytes.get(&spec.id).copied().unwrap_or(st.disk_bytes)),
                    st.retention_days,
                    if spec.log_max_mb > 0 {
                        apps::fmt_log_limit_mb(spec.log_max_mb)
                    } else {
                        docker::fmt_bytes(st.max_bytes)
                    },
                )
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(if is_en() {
                        format!(
                            "Source: {}{}",
                            if svc.log_collect.capture_stdout { "stdout/stderr" } else { "Files only" },
                            if svc.log_collect.file_paths.is_empty() {
                                String::new()
                            } else {
                                format!(" + {} file paths", svc.log_collect.file_paths.len())
                            }
                        )
                    } else {
                        format!(
                            "采集：{}{}",
                            if svc.log_collect.capture_stdout { "stdout/stderr" } else { "仅文件" },
                            if svc.log_collect.file_paths.is_empty() {
                                String::new()
                            } else {
                                format!(" + {} 个文件路径", svc.log_collect.file_paths.len())
                            }
                        )
                    })
                    .when(!copy_archive_txt.trim().is_empty(), |d| {
                        d.child(
                            div()
                                .id("app-logd-copy-all")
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
                                .child(tr("复制全部", "Copy All"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_archive_txt.clone()));
                                    this.dock.notice = Some((tr("已复制全部聚合日志", "Copied all aggregated logs").into(), Instant::now()));
                                    cx.notify();
                                })),
                        )
                    }),
            );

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
            .child(filter_bar)
            .when_some(src_filter_bar, |d, bar| d.child(bar))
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
            .unwrap_or_else(|| tr("<服务器IP>", "<server-ip>").into());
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
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("IP + 端口访问（宿主机端口映射）", "IP + Port Access (Host Port Mapping)")))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(if hp > 0 { c::accent() } else { c::muted() }).child(if hp > 0 {
                            format!("http://{host_ip}:{hp} → :{}", svc.container_port)
                        } else {
                            tr("未映射（不占宿主机端口）", "Unmapped (no host port used)").into()
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().w(px(220.0)).child(text_field(hpi).mono(true)))
                        .child(div().flex_1().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("无域名时可通过 服务器IP:宿主机端口 直接访问；仅支持单副本，多副本请使用下方域名访问", "Access via ServerIP:HostPort without a domain; single replica only (use Domain access for multiple replicas)"))),
                );
            if hp > 0 && svc.replicas > 1 {
                port_card = port_card.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(tr("当前副本数大于 1，无法直接映射同一宿主机端口；请将副本数调为 1 或清空宿主机端口改用域名访问", "Replicas > 1 cannot share a host port; set replicas to 1 or clear host port and use Domain access")));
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
                    .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("已绑定域名与 HTTPS 证书", "Bound Domains & HTTPS Certificates")))
                    .child(
                        crate::ui::form_link("app-manage-certs", Some(IconName::Shield), tr("前往「网站」管理证书与续期", "Manage certs & renewals in Websites")).on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Websites;
                            cx.notify();
                        })),
                    ),
            );

        if svc.domains.is_empty() {
            list = list.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("尚未绑定域名，可在下方添加；证书直接复用「网站」模块中的证书并跟随自动续期", "No domains bound yet. Add one below; certificates are shared with Websites and auto-renew")));
        } else {
            for (di, d) in svc.domains.iter().enumerate() {
                let cert_lbl = if d.auto_cert {
                    let via = if d.acme_dns.is_empty() { tr("HTTP 验证", "HTTP-01") } else { tr("DNS 验证", "DNS-01") };
                    if d.force_https {
                        if is_en() { format!("Auto HTTPS ({via} · Force redirect)") } else { format!("自动申请 HTTPS（{via} · 强制跳转）") }
                    } else {
                        if is_en() { format!("Auto HTTPS ({via})") } else { format!("自动申请 HTTPS（{via}）") }
                    }
                } else if d.cert.is_empty() {
                    tr("仅 HTTP", "HTTP Only").to_string()
                } else if d.force_https {
                    if is_en() { format!("HTTPS · {} (Force redirect)", d.cert) } else { format!("HTTPS · {}（强制跳转）", d.cert) }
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
                                            row_btn(("app-dom-add-rt", di), IconName::Plus, tr("添加反代", "Add Proxy")).on_click(cx.listener(move |this, _, window, cx| {
                                                this.apps_open_route_modal(RouteModalTarget::Detail { svc_idx, dom_idx: di }, window, cx);
                                            })),
                                        )
                                    })
                                    .child(
                                        row_btn(("app-dom-rm", di), IconName::Trash, tr("移除", "Remove")).on_click(cx.listener(move |this, _, _, cx| {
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
                            if is_en() { format!("Service {sname}") } else { format!("服务 {sname}") }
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
                                            el.child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::bg()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("去前缀", "Strip Prefix")))
                                        }),
                                )
                                .when(can_rm, |el| {
                                    el.child(
                                        row_btn(("app-dom-rt-rm", di * 100 + ri), IconName::X, tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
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
        let avail_certs = self.apps_available_certs();
        let mut cert_opts: Vec<String> = vec![
            tr("不使用证书（仅 HTTP）", "No certificate (HTTP only)").into(),
            tr("自动申请 HTTPS 证书（ACME）", "Auto-issue HTTPS certificate (ACME)").into(),
        ];
        cert_opts.extend(avail_certs.iter().map(|c| if is_en() { format!("Reuse cert: {}", crate::srvdata::display_name(c)) } else { format!("复用证书：{}", crate::srvdata::display_name(c)) }));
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
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("添加域名绑定", "Add Domain Binding")));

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
                        .child(div().flex_1().child(form_field(tr("域名", "Domain")).child(text_field(hi).mono(true))))
                        .child(div().w(px(260.0)).child(form_field(tr("HTTPS 证书", "HTTPS Certificate")).child(cert_sel))),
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
                                        form_check("app-dom-fhttps", self.dock.apps.dom_force_https, tr("HTTP 强制跳转 HTTPS", "Force HTTP to HTTPS"), tr("80 → 443 并保留 ACME 续期路径", "80 → 443 while preserving ACME challenge path")).on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.dom_force_https = !this.dock.apps.dom_force_https;
                                            cx.notify();
                                        })),
                                    )
                                })
                                .child(
                                    form_check("app-dom-rperm", self.dock.apps.dom_redir_perm, tr("永久重定向 (301)", "Permanent Redirect (301)"), tr("取消勾选则使用 302 临时跳转", "Uncheck to use 302 temporary redirect")).on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.dom_redir_perm = !this.dock.apps.dom_redir_perm;
                                        cx.notify();
                                    })),
                                ),
                        )
                        .child(
                            crate::ui::button("app-dom-add", IconName::Plus, tr("加入草稿", "Add to Draft")).on_click(cx.listener(move |this, _, window, cx| {
                                let host = this.dock.apps.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                if host.is_empty() {
                                    this.dock.notice = Some((tr("请输入域名", "Please enter a domain").into(), Instant::now()));
                                    cx.notify();
                                    return;
                                }
                                let redirect_to = this.dock.apps.dom_redir_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                let basic_auth = this.dock.apps.dom_auth_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                let c_idx = this.dock.apps.dom_cert_idx;
                                let auto_cert = c_idx == 1;
                                let avail_certs = this.apps_available_certs();
                                let cert = if c_idx >= 2 {
                                    avail_certs.get(c_idx - 2).cloned().unwrap_or_default()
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
            .children(SettingsPart::all().into_iter().enumerate().map(|(i, (p, lbl))| {
                let active = part == p;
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
                    .child(lbl)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.apps.settings_part = p;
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
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("计算与镜像", "Compute & Image")));

            if let Some(inp) = &a.image_in {
                card = card.child(form_field(tr("容器镜像", "Container Image")).required().hint(tr("修改标签或镜像地址后点击底部「审阅并应用」即可滚动更新", "Edit tag or image and click \"Review & Apply\" below to roll out")).child(text_field(inp).mono(true)));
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
                tr("已挂载可写存储，仅支持单副本（0 停止 / 1 运行）", "Writable mount attached: single replica only (0 stopped / 1 running)").to_string()
            } else if svc.host_port > 0 {
                tr("已启用 IP+端口直通，仅支持单副本（0 停止 / 1 运行）", "IP+Port mapping enabled: single replica only (0 stopped / 1 running)").to_string()
            } else {
                if is_en() { format!("0 to stop, up to {MAX_REPLICAS} replicas") } else { format!("0 停止，最多 {MAX_REPLICAS} 副本") }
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
                .map(|inp| form_field(tr("容器端口", "Container Port")).hint(tr("服务在容器内监听的端口（不占宿主机端口）", "Port the service listens on inside the container (does not occupy host port)")).child(text_field(inp).mono(true)).into_any_element())
                .unwrap_or_else(|| div().into_any_element());

            card = card.child(form_pair(form_field(tr("副本数 (Replicas)", "Replicas")).child(rep_ctrl), port_f));

            if let (Some(ci), Some(mi)) = (&a.cpu_in, &a.mem_in) {
                card = card.child(form_pair(
                    form_field(tr("CPU 上限（核）", "CPU Limit (cores)")).hint(tr("例如 0.5 或 2，留空不限制", "e.g. 0.5 or 2, blank for unlimited")).child(text_field(ci).mono(true)),
                    form_field(tr("内存上限（MB）", "Memory Limit (MB)")).hint(tr("例如 512 或 2048，留空不限制", "e.g. 512 or 2048, blank for unlimited")).child(text_field(mi).mono(true)),
                ));
            }

            if let Some(cmd_i) = &a.cmd_in {
                card = card.child(form_field(tr("启动命令（可选）", "Start Command (optional)")).child(text_field(cmd_i).mono(true)));
            }

            let rst_vals = ["unless-stopped", "always", "on-failure", "no"];
            let rst_items = vec![
                MenuItem::new(tr("unless-stopped（默认）", "unless-stopped (default)")),
                MenuItem::new(tr("always（始终重启）", "always (always restart)")),
                MenuItem::new(tr("on-failure（异常退出时重启）", "on-failure (restart on error)")),
                MenuItem::new(tr("no（不自动重启）", "no (never restart)")),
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
                MenuItem::new(tr("本地无镜像时拉取 (missing)", "Pull if missing (missing)")),
                MenuItem::new(tr("部署前始终拉取最新 (always)", "Always pull latest before deploy (always)")),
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
            card = card.child(form_pair(form_field(tr("重启策略", "Restart Policy")).child(rst_sel), form_field(tr("镜像拉取策略", "Image Pull Policy")).child(pull_sel)));

            // 私有镜像仓库状态 + 登录入口
            let reg_summary = if a.snap.registries.is_empty() {
                tr("当前仅使用公共仓库（如需拉取私有镜像请先登录仓库）", "Using public registries only (sign in to pull private images)").to_string()
            } else {
                if is_en() { format!("Signed-in registries: {}", a.snap.registries.join(", ")) } else { format!("已登录私有仓库：{}", a.snap.registries.join("、")) }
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
                        crate::ui::button("app-set-reg-add", IconName::KeyRound, tr("登录私有仓库", "Sign In to Registry")).on_click(cx.listener(|this, _, window, cx| {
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
                card = card.child(form_field(tr("额外接入的 Docker 网络（直连已有数据库或微服务）", "Extra Docker Networks (connect to existing DBs or services)")).child(net_chips));
            }

            card = card
                .child(
                    form_check("app-set-ipv6", svc.ipv6, tr("启用 IPv6 出网", "Enable IPv6 Egress"), tr("额外接入 otter-ipv6 双栈网络，容器内可直接发起 IPv6 请求", "Attaches otter-ipv6 dual-stack network so containers can make outbound IPv6 requests")).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.ipv6 = !s.ipv6;
                            cx.notify();
                        }
                    })),
                )
                .child(
                    form_check("app-set-tz", svc.sync_timezone, tr("同步宿主机时区", "Sync Host Timezone"), tr("自动以只读挂载 /etc/localtime，避免容器日志时间差 8 小时", "Mounts /etc/localtime read-only so container log timestamps match the host")).on_click(cx.listener(move |this, _, _, cx| {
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
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("镜像自动更新", "Image Auto-Update")))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("由服务器统一每分钟调度器按此服务频率独立检查", "Checked independently on this service's schedule by the server's per-minute scheduler"))),
                )
                .child(
                    form_check("app-au-en", au.enabled, tr("启用此服务镜像自动更新", "Enable image auto-update for this service"), tr("检测到远端新 Digest 时自动拉取并重建全部副本", "Automatically pulls and recreates all replicas when a new remote digest is detected")).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.auto_update.enabled = !s.auto_update.enabled;
                            cx.notify();
                        }
                    })),
                );
            if au.enabled {
                let tp_items = vec![
                    crate::ui::MenuItem::new(tr("仅当前标签（浮动标签）", "Current tag only (floating tag)")),
                    crate::ui::MenuItem::new(tr("补丁更新（Patch: 1.2.x）", "Patch updates (Patch: 1.2.x)")),
                    crate::ui::MenuItem::new(tr("次版本更新（Minor: 1.x.x）", "Minor updates (Minor: 1.x.x)")),
                    crate::ui::MenuItem::new(tr("全部正式版（Major: x.x.x）", "All releases (Major: x.x.x)")),
                ];
                let (te1, te2, te3) = (cx.entity(), cx.entity(), cx.entity());
                let tp_sel = select_sized(
                    FIELD_H,
                    "app-au-tag-policy",
                    IconName::Tag,
                    tp_items,
                    apps::tag_policy_idx(&au.tag_policy),
                    a.au_tag_policy_open,
                    move |_, cx| {
                        te1.update(cx, |this, cx| {
                            this.dock.apps.au_tag_policy_open = !this.dock.apps.au_tag_policy_open;
                            cx.notify();
                        });
                    },
                    move |i, _, cx| {
                        te2.update(cx, |this, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                s.auto_update.tag_policy = apps::tag_policy_from_idx(i).into();
                            }
                            this.dock.apps.au_tag_policy_open = false;
                            cx.notify();
                        });
                    },
                    move |_, cx| {
                        te3.update(cx, |this, cx| {
                            this.dock.apps.au_tag_policy_open = false;
                            cx.notify();
                        });
                    },
                    None,
                );
                let (tp_preview, tp_warn) = apps::tag_policy_preview(&svc.image, &au.tag_policy);
                card = card.child(
                    form_field(tr("标签策略", "Tag Policy"))
                        .child(tp_sel)
                        .child(div().text_size(px(t::TYPE_MICRO)).text_color(if tp_warn { c::warn() } else { c::muted() }).child(tp_preview)),
                );
                let modes = [
                    crate::ui::MenuItem::new(tr("每天定时", "Daily at time")),
                    crate::ui::MenuItem::new(tr("每 N 小时", "Every N hours")),
                    crate::ui::MenuItem::new(tr("每 N 分钟", "Every N minutes")),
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
                    1 => tr("每隔多少小时检查一次，例如 6", "Check every N hours, e.g. 6"),
                    2 => tr("每隔多少分钟检查一次，例如 30", "Check every N minutes, e.g. 30"),
                    _ => tr("每天检查时刻（24 小时制），例如 03:00", "Daily check time (24h), e.g. 03:00"),
                };
                if let Some(vi) = &a.au_val_in {
                    card = card.child(form_pair(
                        form_field(tr("检查频率", "Check Frequency")).child(mode_sel),
                        form_field(tr("时间 / 间隔", "Time / Interval")).hint(val_hint).child(text_field(vi).mono(true)),
                    ));
                }
                card = card.child(
                    form_check("app-au-prune", au.prune_old, tr("更新后自动清理旧镜像", "Auto-prune old images after update"), tr("释放不再被引用的旧版本镜像层", "Reclaim unused old image layers")).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                            s.auto_update.prune_old = !s.auto_update.prune_old;
                            cx.notify();
                        }
                    })),
                );
            }
            if svc.replicas == 1 {
                let has_rw_mount = svc.has_writable_mounts();
                let zd_blocked = svc.host_port > 0;
                let zd_hint = if svc.host_port > 0 {
                    tr("当前启用了宿主机端口映射，无法双副本并行；清空宿主机端口改用域名访问后即可生效", "Host port mapping prevents dual replicas; clear host port and use Domain access to enable")
                } else if matches!(svc.health.kind, HealthKind::None | HealthKind::Disabled) {
                    tr("更新或重新部署时先启动新副本，确认稳定运行后再接入流量并平滑停止旧副本（建议同时配置健康检查）", "Starts new replicas, verifies stability, then routes traffic and stops old ones (health check recommended)")
                } else {
                    tr("更新或重新部署时先启动新副本，待健康检查通过后再接入 otter-edge 流量并平滑停止旧副本", "Starts new replicas and waits for health check before routing otter-edge traffic and stopping old ones")
                };
                if zd_blocked {
                    card = card.child(disabled_form_check(tr("零中断无缝升级（先启新副本）", "Zero-Downtime Upgrade (start new replicas first)"), tr("不可用", "Unavailable"), zd_hint));
                } else {
                    card = card.child(
                        form_check("app-au-zd", au.zero_downtime, tr("零中断无缝升级（先启新副本）", "Zero-Downtime Upgrade (start new replicas first)"), zd_hint).on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                s.auto_update.zero_downtime = !s.auto_update.zero_downtime;
                                cx.notify();
                            }
                        })),
                    );
                }
                if au.zero_downtime && zd_blocked {
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::warn_soft())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::warn())
                            .child(tr("检测到宿主机端口映射：实际更新时将自动降级为常规停旧启新；改用域名访问即可零中断切流", "Host port mapping detected: updates will fall back to stop-old-first; switch to Domain access for zero-downtime")),
                    );
                } else if has_rw_mount {
                    card = card.child(
                        div()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(t::RADIUS_SM))
                            .bg(c::warn_soft())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::warn())
                            .child(if au.zero_downtime {
                                tr("警告：当前挂载了可写存储卷，零中断切换期间新旧副本会短暂同时运行；若卷内含 SQLite 等独占文件锁数据可能产生写入冲突，请确认业务支持并发访问", "Warning: writable volume attached. New and old replicas run concurrently during zero-downtime switch, which may conflict on exclusive locks like SQLite. Ensure your app supports concurrent access")
                            } else {
                                tr("提示：当前挂载了可写存储卷，开启零中断升级时新旧副本会短暂并行写入，若使用 SQLite 等独占锁文件请谨慎开启", "Note: writable volume attached. New and old replicas briefly write in parallel during zero-downtime switch; use caution with exclusive locks like SQLite")
                            }),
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
                        HealthKind::None => tr("跟随镜像内置（如有）", "Image Built-in (if any)"),
                        HealthKind::Disabled => tr("不启用（禁用健康检查）", "Disabled (no healthcheck)"),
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
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("健康检查（Docker Healthcheck）", "Health Check (Docker Healthcheck)")))
                        .when(matches!(hc.kind, HealthKind::None | HealthKind::Disabled) && preset_port > 0, |d| {
                            d.child(
                                crate::ui::button("app-hc-preset", IconName::Zap, tr("一键填入 HTTP 探针", "Fill HTTP Probe Preset")).on_click(cx.listener(move |this, _, window, cx| {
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
                .child(form_field(tr("探测方式", "Probe Type")).child(kind_sel));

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
                                .child(tr("沿用镜像 Dockerfile 内置的 HEALTHCHECK（如有），不额外覆盖；迁入与升级时自动等待 healthy，未内置则按进程存活判断。", "Uses the image Dockerfile built-in HEALTHCHECK if present; waits for healthy on import/upgrade, or falls back to process liveness.")),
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
                                .child(tr("不启用健康检查（启动容器时传入 --no-healthcheck，禁用镜像内置探针）；部署与升级时仅按容器进程存活判断。", "Disable health check (passes --no-healthcheck to override image built-in probe); deployment & upgrades check process liveness only.")),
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
                            .child(div().flex_1().child(form_field(tr("HTTP 路径", "HTTP Path")).child(text_field(ti).mono(true))))
                            .child(div().w(px(130.0)).child(form_field(tr("端口（0=容器端口）", "Port (0=container)")).child(text_field(pi).mono(true)))),
                    );
                } else if hc.kind == HealthKind::Tcp
                    && let Some(pi) = &a.hc_port_in
                {
                    hc_box = hc_box.child(form_field(tr("TCP 探测端口（0 表示沿用容器端口）", "TCP Probe Port (0 = container port)")).child(text_field(pi).mono(true)));
                } else if hc.kind == HealthKind::Cmd
                    && let Some(ti) = &a.hc_target_in
                {
                    hc_box = hc_box.child(form_field(tr("自定义检测命令", "Custom Check Command")).child(text_field(ti).mono(true)));
                }
                if let (Some(ii), Some(toi), Some(ri)) = (&a.hc_interval_in, &a.hc_timeout_in, &a.hc_retries_in) {
                    hc_box = hc_box.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(div().flex_1().child(form_field(tr("间隔（秒）", "Interval (s)")).child(text_field(ii).mono(true))))
                            .child(div().flex_1().child(form_field(tr("超时（秒）", "Timeout (s)")).child(text_field(toi).mono(true))))
                            .child(div().flex_1().child(form_field(tr("重试次数", "Retries")).child(text_field(ri).mono(true)))),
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
                .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(if is_en() { format!("Storage Mounts ({})", svc.mounts.len()) } else { format!("存储挂载（{}）", svc.mounts.len()) }));

            if svc.mounts.is_empty() {
                card = card.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("暂无持久化目录或卷挂载", "No persistent directories or volume mounts")));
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
                            .child(row_btn(("app-mnt-rm", mi), IconName::Trash, tr("移除", "Remove")).on_click(cx.listener(move |this, _, _, cx| {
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
                                form_check("app-mnt-ro", a.mnt_ro, tr("只读挂载 (:ro)", "Read-only mount (:ro)"), tr("容器内禁止写入", "Read-only inside container")).on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.mnt_ro = !this.dock.apps.mnt_ro;
                                    cx.notify();
                                })),
                            )
                            .child(
                                crate::ui::button("app-mnt-add", IconName::Plus, tr("加入草稿", "Add to Draft")).on_click(cx.listener(move |this, _, window, cx| {
                                    let src = this.dock.apps.mnt_src_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                    let tgt = this.dock.apps.mnt_tgt_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                    let app_dir = this.dock.apps.draft.as_ref().map(|d| d.dir());
                                    match crate::apps::normalize_mount(&src, &tgt, app_dir.as_deref()) {
                                        Ok((norm_src, norm_tgt)) => {
                                            this.dock.apps.mnt_err = None;
                                            let ro = this.dock.apps.mnt_ro;
                                            if let Some(s) = this.dock.apps.draft.as_mut().and_then(|d| d.services.get_mut(svc_idx)) {
                                                s.mounts.push(crate::apps::AppMount { source: norm_src, target: norm_tgt, read_only: ro });
                                            }
                                            if let Some(inp) = this.dock.apps.mnt_src_in.clone() {
                                                inp.update(cx, |s, cx| s.set_value("", window, cx));
                                            }
                                            if let Some(inp) = this.dock.apps.mnt_tgt_in.clone() {
                                                inp.update(cx, |s, cx| s.set_value("", window, cx));
                                            }
                                        }
                                        Err(e) => {
                                            this.dock.apps.mnt_err = Some(e);
                                        }
                                    }
                                    cx.notify();
                                })),
                            ),
                    )
                    .when_some(a.mnt_err.clone(), |d, e| {
                        d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(e))
                    });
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
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("环境变量（统一存放在 0600 机密文件，通过 --env-file 注入容器）", "Environment Variables (stored in 0600 secret file, injected via --env-file)")))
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
                            .child(tr("表单模式", "Form Mode"))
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
                            .child(tr(".env 批量编辑", ".env Bulk Edit"))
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
                .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("支持直接粘贴标准 .env 内容（支持 export 前缀、# 注释、引号）；全部统一存为 0600 机密文件，已保存变量保持 `***` 即保留服务器原值", "Paste standard .env content (supports export, # comments, quotes). Stored in a 0600 secret file; keeping `***` preserves the existing server value")));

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
                    crate::ui::pri_btn("app-env-raw-apply", tr("解析并应用到草稿", "Parse & Apply to Draft"), true, None).on_click(cx.listener(move |this, _, _, cx| {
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
            list = list.child(div().py(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("暂无环境变量", "No environment variables")));
        } else {
            for (ei, e) in svc.env.iter().enumerate() {
                let val_disp = if e.secret {
                    if e.value.is_empty() && e.has_saved { tr("••••••••（已保存在服务器）", "•••••••• (saved on server)").into() } else { tr("••••••••（待写入机密文件）", "•••••••• (pending write to secret file)").into() }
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
                            row_btn(("app-env-rm", ei), IconName::Trash, tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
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
            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("添加环境变量", "Add Environment Variable")));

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
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("固定写入 0600 机密 env 文件，不落盘到 app.json 明文", "Written to a 0600 secret env file, never stored in plaintext in app.json")))
                        .child(
                            crate::ui::button("app-env-add", IconName::Plus, tr("加入草稿", "Add to Draft")).on_click(cx.listener(move |this, _, window, cx| {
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
        let upds = rec.map(|r| r.updates.as_slice()).unwrap_or(&[]);
        if revs.is_empty() && upds.is_empty() {
            return div()
                .p(px(24.0))
                .glass(t::RADIUS_LG, GlassStyle::CARD)
                .text_center()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::muted())
                .child(tr("暂无部署或镜像更新记录", "No deployment or image update history"));
        }
        let mut wrap = div().flex().flex_col().gap(px(14.0));

        // 1. 镜像自动更新记录（由 otter-helper container update / auto-update 写入 updates.jsonl）
        if !upds.is_empty() {
            let spec_opt = rec.and_then(|r| r.spec.as_ref());
            let mut urows = div()
                .id("app-upd-scroll")
                .max_h(px(320.0))
                .overflow_y_scroll()
                .flex()
                .flex_col();
            for (i, u) in upds.iter().enumerate() {
                let short_img = if !u.old_image.is_empty() && u.old_image != u.image {
                    let old_t = u.old_image.rsplit('/').next().unwrap_or(&u.old_image);
                    let new_t = u.image.rsplit('/').next().unwrap_or(&u.image);
                    format!("{old_t} → {new_t}")
                } else {
                    u.image.rsplit('/').next().unwrap_or(&u.image).to_string()
                };
                let time_txt = if u.ts > 0 {
                    crate::logd::fmt_ts_short(u.ts.saturating_mul(1000))
                } else {
                    "—".to_string()
                };
                let digest_txt = if !u.old_id.is_empty() && !u.new_id.is_empty() {
                    format!("{} → {}", u.old_id, u.new_id)
                } else if !u.new_id.is_empty() {
                    u.new_id.clone()
                } else {
                    String::new()
                };
                let is_tag_rb = !u.old_image.trim().is_empty() && u.old_image.trim() != u.image.trim();
                let old_clean = u.old_id.trim().trim_start_matches("sha256:");
                let old_exists = !old_clean.is_empty()
                    && self.dock.snap.images.iter().any(|im| {
                        let id = im.id.trim().trim_start_matches("sha256:");
                        !id.is_empty() && (id.starts_with(old_clean) || old_clean.starts_with(id))
                    });
                let can_rb = (old_exists || is_tag_rb) && spec_opt.is_some_and(|sp| sp.services.iter().any(|s| s.name == u.service));
                let rb_btn: AnyElement = if let (true, Some(sp)) = (can_rb, spec_opt) {
                    let sp_c = sp.clone();
                    let svc_c = u.service.clone();
                    let img_c = u.image.clone();
                    let oimg_c = u.old_image.clone();
                    let oid_c = u.old_id.clone();
                    let tip_txt = if is_tag_rb {
                        if is_en() { format!("Roll back {} to {}{}", u.service, u.old_image, if old_exists { " (instant local switch)" } else { " (will auto-pull)" }) } else { format!("将 {} 回退到旧版本 {}{}", u.service, u.old_image, if old_exists { "（本地镜像秒切）" } else { "（将自动重新拉取）" }) }
                    } else {
                        if is_en() { format!("Roll back {} to previous image {}", u.service, u.old_id) } else { format!("将 {} 一键回退到旧镜像 {}", u.service, u.old_id) }
                    };
                    row_btn(("app-img-rb", i), IconName::RotateCw, tr("回退", "Revert"))
                        .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(tip_txt.clone())).into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.apps_rollback_image(sp_c.clone(), svc_c.clone(), img_c.clone(), oimg_c.clone(), oid_c.clone(), cx);
                        }))
                        .into_any_element()
                } else {
                    let tip_txt = if u.old_id.trim().is_empty() {
                        tr("该记录缺少旧镜像 ID，无法回退", "Missing previous image ID, cannot roll back").to_string()
                    } else if !old_exists {
                        if is_en() { format!("Previous image {} was pruned, cannot roll back", u.old_id) } else { format!("旧镜像 {} 已被清理，无法回退", u.old_id) }
                    } else {
                        tr("应用中已不存在该服务，无法回退", "Service no longer exists in app, cannot roll back").to_string()
                    };
                    div()
                        .id(("app-img-rb-dis", i))
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(px(t::RADIUS_SM))
                        .border_1()
                        .border_color(c::border())
                        .bg(c::field())
                        .opacity(0.45)
                        .cursor_default()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::muted())
                        .tooltip(move |_, cx| cx.new(|_| crate::files::Tip(tip_txt.clone())).into())
                        .child(icon(IconName::RotateCw, 11.5, c::muted()))
                        .child(tr("回退", "Revert"))
                        .into_any_element()
                };
                urows = urows.child(
                    div()
                        .flex_shrink_0()
                        .px(px(14.0))
                        .py(px(10.0))
                        .when(i > 0, |d| d.border_t_1().border_color(c::line()))
                        .hover(|s| s.bg(c::hover().opacity(0.4)))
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
                                .child(div().size(px(6.5)).flex_shrink_0().rounded_full().bg(c::accent()))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded(px(99.0))
                                        .bg(c::accent_soft())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c::accent())
                                        .child(tr("自动更新", "Auto-Update")),
                                )
                                .when(u.zero_downtime, |d| {
                                    d.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(6.0))
                                            .py(px(1.5))
                                            .rounded(px(99.0))
                                            .bg(c::online_soft())
                                            .text_size(px(10.5))
                                            .text_color(c::online())
                                            .child(tr("零中断", "Zero-Downtime")),
                                    )
                                })
                                .child(div().flex_shrink_0().font_family(MONO).text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(u.service.clone()))
                                .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(short_img.to_string())),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .when(!digest_txt.is_empty(), |d| {
                                    d.child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::secondary()).child(digest_txt))
                                })
                                .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(time_txt))
                                .child(rb_btn),
                        ),
                );
            }
            let ulist = div()
                .rounded(px(t::RADIUS_LG))
                .border_1()
                .border_color(c::border())
                .bg(c::sunken().opacity(0.45))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(14.0))
                        .h(px(34.0))
                        .border_b_1()
                        .border_color(c::line())
                        .bg(c::drawer().opacity(0.65))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(tr("镜像自动更新记录", "Image Auto-Update History")))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if is_en() { format!("Last {}", upds.len()) } else { format!("最近 {} 次", upds.len()) })),
                )
                .child(urows);
            wrap = wrap.child(ulist);
        }

        // 2. 配置版本快照（支持一键回滚）
        if !revs.is_empty() {
            let cur_rev = rec.and_then(|r| r.spec.as_ref()).map(|s| s.revision).unwrap_or(0);
            let mut list = div()
                .rounded(px(t::RADIUS_LG))
                .border_1()
                .border_color(c::border())
                .bg(c::sunken().opacity(0.45))
                .overflow_hidden()
                .flex()
                .flex_col();
            if !upds.is_empty() {
                list = list.child(
                    div()
                        .px(px(14.0))
                        .h(px(34.0))
                        .border_b_1()
                        .border_color(c::line())
                        .bg(c::drawer().opacity(0.65))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(tr("配置版本快照", "Config Revisions")))
                        .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if is_en() { format!("{} revisions", revs.len()) } else { format!("{} 个版本", revs.len()) })),
                );
            }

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
                                    d.child(div().px(px(6.0)).py(px(1.5)).rounded(px(99.0)).bg(c::online_soft()).text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(c::online()).child(tr("当前生效", "Active")))
                                })
                                .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(summary)),
                        )
                        .when(!is_cur, |d| {
                            d.child(
                                row_btn(("app-rb", i), IconName::RotateCw, tr("回滚", "Rollback")).on_click(cx.listener(move |this, _, _, cx| {
                                    this.dock.apps.draft = Some(target_spec.clone());
                                    this.dock.apps.form_synced_for = None;
                                    this.dock.apps.review_open = true;
                                    cx.notify();
                                })),
                            )
                        }),
                );
            }
            wrap = wrap.child(list);
        }
        wrap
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
            let is_import_mode = a.create_import.is_some();
            let is_edit_mode = a.create_edit_target.is_some();
            let is_add_svc_mode = a.create_add_to_app.is_some();
            let is_wizard_mode = !is_import_mode && !is_edit_mode && !is_add_svc_mode;
            let wizard_step = if is_wizard_mode { a.create_step } else { 1 };
            let imp_running = a.import_running;
            let edge_ready = matches!(a.snap.edge, EdgeStatus::Ready { .. });

            let sec_head = |ic: IconName, title: &'static str, badge: Option<usize>| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb(px(10.0))
                    .border_b_1()
                    .border_color(c::line())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .size(px(24.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(c::accent_soft())
                                    .child(icon(ic, 13.0, c::accent())),
                            )
                            .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title)),
                    )
                    .when_some(badge.filter(|&n| n > 0), |d, n| {
                        d.child(div().px(px(7.0)).py(px(1.5)).rounded_full().bg(c::accent_soft()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child(format!("{n}")))
                    })
            };
            let sec_card = |ic: IconName, title: &'static str, badge: Option<usize>| {
                div()
                    .flex_shrink_0()
                    .p(px(13.0))
                    .rounded(px(t::RADIUS_XL))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(sec_head(ic, title, badge))
            };

            let mut scroll_body = div()
                .id("app-new-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(14.0))
                .py(px(12.0))
                .flex()
                .flex_col()
                .gap(px(12.0));

            let env_lines = a
                .create_env_raw_in
                .as_ref()
                .map(|t| {
                    t.read(cx)
                        .value()
                        .lines()
                        .filter(|l| {
                            let s = l.trim();
                            !s.is_empty() && !s.starts_with('#')
                        })
                        .count()
                })
                .unwrap_or(0);

            if is_wizard_mode {
                let step0_active = wizard_step == 0;
                let step1_active = wizard_step == 1;
                let stepper_bar = div()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .id("app-wiz-step-0")
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .when(step1_active, |d| {
                                d.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_step = 0;
                                    this.dock.apps.create_err = None;
                                    cx.notify();
                                }))
                            })
                            .child(
                                div()
                                    .size(px(20.0))
                                    .rounded_full()
                                    .bg(if step0_active { c::accent() } else { c::online_soft() })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(MONO)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if step0_active { c::on_accent() } else { c::online() })
                                    .child(if step0_active { "1" } else { "✓" }),
                            )
                            .child(
                                div()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .font_weight(if step0_active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                                    .text_color(if step0_active { c::text() } else { c::secondary() })
                                    .child(tr("应用信息", "App Info")),
                            ),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(if step1_active { c::accent().opacity(0.45) } else { c::line() }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .size(px(20.0))
                                    .rounded_full()
                                    .bg(if step1_active { c::accent() } else { c::hover() })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(MONO)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if step1_active { c::on_accent() } else { c::muted() })
                                    .child("2"),
                            )
                            .child(
                                div()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .font_weight(if step1_active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if step1_active { c::text() } else { c::muted() })
                                    .child(tr("配置服务（可添加多个）", "Configure Services")),
                            ),
                    );
                scroll_body = scroll_body.child(stepper_bar);
            }

            if is_wizard_mode && wizard_step == 0 {
                let id_preview = a
                    .create_id_in
                    .as_ref()
                    .map(|i| i.read(cx).value().trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| tr("<应用标识>", "<app-id>").into());
                let mut step1_box = div()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(sec_head(IconName::Layers, tr("应用基础信息", "App Basics"), None));
                if let (Some(id_i), Some(name_i)) = (&a.create_id_in, &a.create_name_in) {
                    step1_box = step1_box.child(form_pair(
                        form_field(tr("应用标识", "App ID")).required().hint(tr("仅小写字母、数字、._-，创建后不可修改", "Lowercase letters, digits, ., _, - only; immutable after creation")).child(text_field(id_i).mono(true)),
                        form_field(tr("应用名称", "App Name")).required().hint(tr("界面展示名称，随时可改", "Display name in UI, editable anytime")).child(text_field(name_i)),
                    ));
                }
                step1_box = step1_box
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("配置与机密目录", "Config & Secrets Dir")))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::secondary()).child(format!("/opt/otter/apps/{id_preview}"))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("应用专属内网", "App Private Network")))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::secondary()).child(format!("otter-app-{id_preview}"))),
                            ),
                    )
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .child(
                                form_check(
                                    "app-wiz-log-en",
                                    a.create_log_stdout,
                                    tr("默认开启应用日志聚合（otter-logd）", "Enable app log aggregation (otter-logd) by default"),
                                    tr("下一步配置各服务时，可为每个服务独立开关并选择「容器日志」或「容器内指定目录」", "In the next step, toggle per service and choose \"Container Logs\" or \"Custom Path\""),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_log_stdout = !this.dock.apps.create_log_stdout;
                                    this.dock.apps.create_err = None;
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(
                        div()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field().opacity(0.6))
                            .border_1()
                            .border_color(c::line())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child(tr("一个应用可以包含 1 个或多个协作服务（例如前端 + API + Worker）。同应用内的服务会自动加入同一专属内网，可直接通过服务名互相访问；创建完成后仍可随时在应用详情中增删或独立编辑每个服务。", "An app can contain one or more cooperating services (e.g. Frontend + API + Worker). Services in the same app share a private network and reach each other by service name; you can add, remove, or edit services anytime after creation.")),
                    );
                scroll_body = scroll_body.child(step1_box);
            } else {
            if is_wizard_mode {
                let app_name_disp = a
                    .create_name_in
                    .as_ref()
                    .map(|i| i.read(cx).value().trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| tr("未命名应用", "Untitled App").into());
                let app_id_disp = a
                    .create_id_in
                    .as_ref()
                    .map(|i| i.read(cx).value().trim().to_string())
                    .unwrap_or_default();
                let mut svc_bar = div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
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
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(icon(IconName::Layers, 12.5, c::muted()))
                                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(app_name_disp))
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("({app_id_disp})"))),
                            )
                            .child(
                                div()
                                    .id("app-wiz-add-another")
                                    .h(px(26.0))
                                    .px(px(9.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .border_1()
                                    .border_color(c::border())
                                    .bg(c::dialog())
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c::hover()).border_color(c::border_strong()))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.5))
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::text())
                                    .child(icon(IconName::Plus, 11.5, c::accent()))
                                    .child(tr("暂存并添加另一个服务", "Stage & Add Another Service"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let svc = match this.apps_read_service_form(cx) {
                                            Ok(s) => s,
                                            Err(e) => {
                                                this.dock.apps.create_err = Some(e);
                                                cx.notify();
                                                return;
                                            }
                                        };
                                        let editing_idx = this.dock.apps.create_wizard_editing_idx;
                                        let dup = this
                                            .dock
                                            .apps
                                            .create_wizard_services
                                            .iter()
                                            .enumerate()
                                            .any(|(i, s)| Some(i) != editing_idx && s.name == svc.name);
                                        if dup {
                                            this.dock.apps.create_err = Some(if is_en() { format!("Service name \"{}\" already exists, please choose another", svc.name) } else { format!("服务名「{}」已存在，请更换", svc.name) });
                                            cx.notify();
                                            return;
                                        }
                                        if let Some(ei) = editing_idx
                                            && let Some(slot) = this.dock.apps.create_wizard_services.get_mut(ei)
                                        {
                                            *slot = svc;
                                        } else {
                                            this.dock.apps.create_wizard_services.push(svc);
                                        }
                                        this.dock.apps.create_wizard_editing_idx = None;
                                        this.apps_reset_service_form(AccessMode::Internal, window, cx);
                                        cx.notify();
                                    })),
                            ),
                    );
                let mut pills = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
                for (wi, ws) in a.create_wizard_services.iter().enumerate() {
                    let active = a.create_wizard_editing_idx == Some(wi);
                    let short_img = ws.image.rsplit('/').next().unwrap_or(&ws.image).to_string();
                    pills = pills.child(
                        div()
                            .id(("app-wiz-svc-chip", wi))
                            .h(px(26.0))
                            .pl(px(9.0))
                            .pr(px(5.0))
                            .rounded(px(99.0))
                            .border_1()
                            .border_color(if active { c::accent() } else { c::border() })
                            .bg(if active { c::accent_soft() } else { c::dialog() })
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(target_svc) = this.dock.apps.create_wizard_services.get(wi).cloned() {
                                    this.dock.apps.create_wizard_editing_idx = Some(wi);
                                    this.apps_load_service_into_form(&target_svc, window, cx);
                                    this.dock.apps.create_err = None;
                                    cx.notify();
                                }
                            }))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).font_weight(FontWeight::SEMIBOLD).text_color(if active { c::text() } else { c::secondary() }).child(ws.name.clone()))
                            .child(div().font_family(MONO).text_size(px(10.0)).text_color(c::ghost()).child(short_img))
                            .child(
                                div()
                                    .id(("app-wiz-svc-rm", wi))
                                    .size(px(16.0))
                                    .rounded_full()
                                    .hover(|s| s.bg(c::danger().opacity(0.18)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(IconName::X, 9.5, c::muted()))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        if wi < this.dock.apps.create_wizard_services.len() {
                                            this.dock.apps.create_wizard_services.remove(wi);
                                            match this.dock.apps.create_wizard_editing_idx {
                                                Some(ei) if ei == wi => {
                                                    this.dock.apps.create_wizard_editing_idx = None;
                                                    this.apps_reset_service_form(AccessMode::Domain, window, cx);
                                                }
                                                Some(ei) if ei > wi => {
                                                    this.dock.apps.create_wizard_editing_idx = Some(ei - 1);
                                                }
                                                _ => {}
                                            }
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
                }
                let adding_new = a.create_wizard_editing_idx.is_none();
                pills = pills.child(
                    div()
                        .id("app-wiz-svc-new-chip")
                        .h(px(26.0))
                        .px(px(9.0))
                        .rounded(px(99.0))
                        .border_1()
                        .border_color(if adding_new { c::accent() } else { c::border() })
                        .bg(if adding_new { c::accent_soft() } else { c::bg().opacity(0.0) })
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(if adding_new { c::text() } else { c::muted() })
                        .child(if a.create_wizard_services.is_empty() { tr("服务 #1（当前配置）", "Service #1 (current)") } else { tr("+ 新服务（当前配置）", "+ New Service (current)") })
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.dock.apps.create_wizard_editing_idx.is_some() {
                                this.dock.apps.create_wizard_editing_idx = None;
                                let def = if this.dock.apps.create_wizard_services.is_empty() {
                                    AccessMode::Domain
                                } else {
                                    AccessMode::Internal
                                };
                                this.apps_reset_service_form(def, window, cx);
                                cx.notify();
                            }
                        })),
                );
                svc_bar = svc_bar.child(pills);
                scroll_body = scroll_body.child(svc_bar);
            }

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
                                            .child(if is_en() { format!("Import source: {}", imp.source_container) } else { format!("迁入来源：{}", imp.source_container) }),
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
                                    .child(if is_en() { format!("Loaded {} env vars", imp.env_keys.len()) } else { format!("已读取 {} 个环境变量", imp.env_keys.len()) }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child(tr("下方环境变量区已自动填充原容器值，可直接核对或修改（如将数据库连接地址改为容器名或 host.docker.internal），部署时统一存为 0600 机密文件。", "Env vars below are pre-filled from the original container. Review or edit them (e.g. update DB host to container name or host.docker.internal); saved as a 0600 secret file on deploy.")),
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
                            .child(tr("OpenResty 尚未接入 otter-edge 边缘网络，请先关闭此抽屉并在应用页顶部完成一键平滑迁移后再迁入。", "OpenResty is not yet on the otter-edge network. Close this drawer and run One-Click Migration at the top of the Apps page first.")),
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
                                    .child(if is_en() { format!("The following {} legacy site configs will be archived on cutover (auto-restored on failure):", imp.legacy_conf_files.len()) } else { format!("切流时将自动归档以下 {} 个旧站点配置（失败自动还原）：", imp.legacy_conf_files.len()) }),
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
                        tr("切流前先停止旧容器（停旧启新）", "Stop old container before cutover (stop-old-first)"),
                        if has_rw {
                            tr("检测到可写存储卷，建议保持开启以避免新旧容器同时写入锁冲突（如 SQLite / 本地文件）", "Writable volume detected; keep enabled to avoid concurrent write lock conflicts (e.g. SQLite / local files)")
                        } else {
                            tr("无状态服务可关闭此项，先启动新容器通过检查后再切流并停止旧容器", "Stateless services can disable this to start the new container, pass checks, switch traffic, then stop the old one")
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
            let mut s1 = sec_card(IconName::Box, tr("基础信息与副本", "Basics & Replicas"), None);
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
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if !is_append { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if !is_append { c::text() } else { c::muted() }).child(tr("新建独立应用", "New Standalone App"))),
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
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(if is_append { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if is_append { c::text() } else { c::muted() }).child(tr("加入已有应用", "Add to Existing App"))),
                    );
                s1 = s1.child(form_field(tr("迁入目标", "Import Target")).child(mode_switch));

                if let Some(ref tid) = append_target_id {
                    let picker_open = a.create_import.as_ref().is_some_and(|c| c.target_app_picker_open);
                    let cur_idx = existing_apps.iter().position(|(aid, _, _)| aid == tid).unwrap_or(0);
                    let items: Vec<MenuItem> = existing_apps
                        .iter()
                        .map(|(aid, aname, n)| MenuItem::new(if is_en() { format!("{aname} ({aid} · {n} services)") } else { format!("{aname}（{aid} · {n} 个服务）") }))
                        .collect();
                    let app_ids_for_pick: Vec<String> = existing_apps.iter().map(|(aid, _, _)| aid.clone()).collect();
                    let (e1, e2, e3) = (cx.entity(), cx.entity(), cx.entity());
                    s1 = s1.child(
                        form_field(tr("选择目标应用", "Target App"))
                            .required()
                            .hint(if is_en() { format!("Will join app network otter-app-{tid} as a new service without restarting existing services") } else { format!("将作为新服务加入应用内网 otter-app-{tid}，不会重启该应用内已有服务") })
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

            if is_import_mode
                && append_target_id.is_none()
                && let (Some(id_i), Some(name_i)) = (&a.create_id_in, &a.create_name_in)
            {
                s1 = s1.child(form_pair(
                    form_field(tr("应用标识", "App ID")).required().hint(tr("/opt/otter/apps/<标识>", "/opt/otter/apps/<id>")).child(text_field(id_i).mono(true)),
                    form_field(tr("应用名称", "App Name")).required().hint(tr("界面展示名称", "Display name in UI")).child(text_field(name_i)),
                ));
            }
            if let (Some(svc_i), Some(port_i)) = (&a.create_svc_in, &a.create_port_in) {
                let port_hint = if a.create_access_mode == AccessMode::Internal {
                    tr("容器内监听端口（无端口可留空）", "Port listened inside container (blank if none)")
                } else {
                    tr("容器内监听端口", "Port listened inside container")
                };
                s1 = s1.child(form_pair(
                    form_field(tr("服务名称", "Service Name")).required().hint(tr("如 web / api / worker", "e.g. web / api / worker")).child(text_field(svc_i).mono(true)),
                    form_field(tr("容器端口", "Container Port")).hint(port_hint).child(text_field(port_i).mono(true)),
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
                    form_field(tr("初始副本数", "Initial Replicas")).hint(tr("可写挂载仅支持单副本", "Writable mount supports 1 replica only")).child(stepper)
                } else if a.create_access_mode == AccessMode::HostPort {
                    form_field(tr("初始副本数", "Initial Replicas")).hint(tr("端口直通仅支持单副本", "Host port mapping supports 1 replica only")).child(stepper)
                } else {
                    form_field(tr("初始副本数", "Initial Replicas")).child(stepper)
                };
                s1 = s1.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(12.0))
                        .child(div().flex_1().min_w_0().child(form_field(tr("容器镜像", "Container Image")).required().child(text_field(img_i).mono(true))))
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
                .children(AccessMode::all().into_iter().enumerate().map(|(i, (m, lbl, ic))| {
                    let active = mode == m;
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
                            this.dock.apps.create_access_mode = m;
                            this.dock.apps.create_err = None;
                            cx.notify();
                        }))
                        .child(icon(ic, 13.0, if active { c::accent() } else { c::muted() }))
                        .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }).text_color(if active { c::text() } else { c::secondary() }).child(lbl))
                }));

            let badge = match mode {
                AccessMode::Domain => Some(a.create_domains.len()),
                _ => None,
            };
            let mut s2 = sec_card(IconName::Globe, tr("对外访问方式", "Access Mode"), badge).child(mode_bar);

            match mode {
                AccessMode::Domain => {
                    let avail_certs = self.apps_available_certs();
                    let mut cert_opts: Vec<String> = vec![
                        tr("不使用证书（仅 HTTP）", "No certificate (HTTP only)").into(),
                        tr("自动申请 HTTPS 证书（ACME）", "Auto-issue HTTPS certificate (ACME)").into(),
                    ];
                    cert_opts.extend(avail_certs.iter().map(|c| if is_en() { format!("Reuse cert: {}", crate::srvdata::display_name(c)) } else { format!("复用证书：{}", crate::srvdata::display_name(c)) }));

                    // 1. 已配置域名列表置顶：每个域名独立配置 HTTPS 证书、强制 HTTPS 与反代规则
                    if !a.create_domains.is_empty() {
                        s2 = s2.child(div().flex().flex_col().gap(px(8.0)).children(a.create_domains.iter().enumerate().map(|(di, d)| {
                            let d_cert_idx = if d.auto_cert {
                                1
                            } else if !d.cert.is_empty() {
                                avail_certs.iter().position(|c| c == &d.cert).map(|i| i + 2).unwrap_or(0)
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
                                34.0,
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
                                            let chosen = this.apps_available_certs().get(sel_i - 2).cloned().unwrap_or_default();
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

                            let first_route = d.routes.first().map(|r| {
                                let tgt = if !r.target_url.is_empty() { r.target_url.clone() } else { r.target_service.clone() };
                                format!("{} → {}{}", r.path, tgt, if r.strip_prefix { tr(" [去前缀]", " [strip prefix]") } else { "" })
                            });
                            let mut dcard = div()
                                .px(px(11.0))
                                .py(px(8.0))
                                .rounded(px(t::RADIUS_MD))
                                .bg(c::sunken())
                                .border_1()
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
                                                        .flex_shrink_0()
                                                        .font_family(MONO)
                                                        .text_size(px(t::TYPE_CONTROL))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(c::text())
                                                        .child(d.host.clone()),
                                                )
                                                .when_some(first_route, |el, rt| {
                                                    el.child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .px(px(6.0))
                                                            .py(px(1.5))
                                                            .rounded(px(t::RADIUS_XS))
                                                            .bg(c::field())
                                                            .border_1()
                                                            .border_color(c::line())
                                                            .font_family(MONO)
                                                            .text_size(px(t::TYPE_MICRO))
                                                            .text_color(c::muted())
                                                            .child(rt),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.0))
                                                .child(row_btn(("app-new-dom-rt", di), IconName::Plus, tr("反代", "Proxy")).on_click(cx.listener(move |this, _, window, cx| {
                                                    this.apps_open_route_modal(RouteModalTarget::CreateDomain(di), window, cx);
                                                })))
                                                .child(super::syspages::tip(
                                                    super::dockerpages::icon_btn(("app-new-dom-rm", di), IconName::Trash, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                                                        if di < this.dock.apps.create_domains.len() {
                                                            this.dock.apps.create_domains.remove(di);
                                                            if this.dock.apps.create_dom_cert_open == Some(di) {
                                                                this.dock.apps.create_dom_cert_open = None;
                                                            }
                                                            cx.notify();
                                                        }
                                                    })),
                                                    tr("移除域名", "Remove domain"),
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(div().flex_1().min_w_0().child(d_cert_sel))
                                        .when(d_has_https, |el| {
                                            el.child(
                                                div()
                                                    .id(("app-new-dom-fhttps", di))
                                                    .h(px(34.0))
                                                    .px(px(9.0))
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
                                                    .child(if d.force_https { tr("强制 HTTPS", "Force HTTPS") } else { tr("允许 HTTP", "Allow HTTP") })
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
                            if d.routes.len() > 1 {
                                let mut extra = div().flex().flex_row().flex_wrap().gap(px(4.0));
                                for r in d.routes.iter().skip(1) {
                                    let tgt = if !r.target_url.is_empty() { r.target_url.clone() } else { r.target_service.clone() };
                                    let rt_txt = format!("{} → {}{}", r.path, tgt, if r.strip_prefix { tr(" [去前缀]", " [strip prefix]") } else { "" });
                                    extra = extra.child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(c::field())
                                            .border_1()
                                            .border_color(c::line())
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .text_color(c::muted())
                                            .child(rt_txt),
                                    );
                                }
                                dcard = dcard.child(extra);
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
                                .child(tr("添加更多域名（独立配置证书与反代规则）", "Add more domains (independent certs & proxy rules)"))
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
                                    .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(tr("添加新域名", "Add New Domain")))
                                    .child(
                                        row_btn(("app-new-dom-collapse", 0), IconName::X, tr("收起", "Collapse")).on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.create_dom_add_open = false;
                                            cx.notify();
                                        })),
                                    ),
                            );
                        }
                        add_box = add_box
                            .child(form_field(tr("域名", "Domain")).child(text_field(hi).mono(true)))
                            .child(form_field(tr("HTTPS 证书", "HTTPS Certificate")).child(cert_sel));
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
                                            .child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(tr("反向代理规则", "Reverse Proxy Rules")))
                                            .child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::field()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(if is_en() { format!("{} rules", a.create_routes.len()) } else { format!("{} 条", a.create_routes.len()) })),
                                    )
                                    .child(
                                        crate::ui::button("app-new-rt-add", IconName::Plus, tr("添加反代", "Add Proxy")).on_click(cx.listener(|this, _, window, cx| {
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
                                    (false, false) => if is_en() { format!("Current service {sn}:{cur_port}") } else { format!("当前服务 {sn}:{cur_port}") },
                                    (false, true) => if is_en() { format!("Current service {sn}") } else { format!("当前服务 {sn}") },
                                    (true, false) => if is_en() { format!("Current service :{cur_port}") } else { format!("当前服务 :{cur_port}") },
                                    (true, true) => tr("当前服务", "Current service").into(),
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
                                                el.child(div().px(px(5.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::bg()).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("去前缀", "Strip Prefix")))
                                            }),
                                    )
                                    .when(can_rm_rt, |el| {
                                        el.child(row_btn(("app-new-rt-rm", ri), IconName::X, tr("删除", "Delete")).on_click(cx.listener(move |this, _, _, cx| {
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
                                    form_check("app-new-fhttps", a.dom_force_https, tr("HTTP 自动跳转 HTTPS", "Auto-redirect HTTP to HTTPS"), tr("证书统一存于「网站」目录并跟随自动续期", "Certificates are stored in Websites and auto-renew"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dock.apps.dom_force_https = !this.dock.apps.dom_force_https;
                                            cx.notify();
                                        }))
                                        .into_any_element()
                                } else {
                                    div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("仅通过 HTTP 访问，如需 HTTPS 请选择自动申请或复用已有证书", "HTTP only; choose Auto HTTPS or reuse a certificate to enable HTTPS")).into_any_element()
                                })
                                .child(
                                    crate::ui::button("app-new-dom-add", IconName::Plus, tr("添加到域名列表", "Add to Domain List")).on_click(cx.listener(|this, _, window, cx| {
                                        let host = this.dock.apps.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        if host.is_empty() {
                                            return;
                                        }
                                        let svc_n = this.dock.apps.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                                        let c_idx = this.dock.apps.dom_cert_idx;
                                        let auto_cert = c_idx == 1;
                                        let avail_certs = this.apps_available_certs();
                                        let cert = if c_idx >= 2 {
                                            avail_certs.get(c_idx - 2).cloned().unwrap_or_default()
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
                        .unwrap_or_else(|| tr("<服务器IP>", "<server-ip>").into());
                    let hp_val = a
                        .create_host_port_in
                        .as_ref()
                        .map(|i| i.read(cx).value().trim().to_string())
                        .unwrap_or_default();
                    let preview = if hp_val.is_empty() {
                        if is_en() { format!("http://{host_ip}:<port>") } else { format!("http://{host_ip}:<端口>") }
                    } else {
                        format!("http://{host_ip}:{hp_val}")
                    };
                    if let Some(hpi) = &a.create_host_port_in {
                        s2 = s2.child(
                            form_field(tr("宿主机端口", "Host Port"))
                                .required()
                                .hint(if is_en() { format!("Accessible directly via {preview} after creation (single-replica direct mapping, bypasses OpenResty)") } else { format!("创建后可直接通过 {preview} 访问（单副本直通映射，不经过 OpenResty）") })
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
                                .child(tr("IP + 端口模式仅支持单副本（多个容器无法绑定同一宿主机端口）；请将上方副本数调为 1，或切换为「域名访问」", "IP + Port mode only supports 1 replica (multiple containers cannot bind the same host port); set replicas to 1 above or switch to Domain mode")),
                        );
                    }
                }
                AccessMode::Internal => {
                    let net_id = a
                        .create_add_to_app
                        .clone()
                        .or_else(|| a.create_edit_target.as_ref().map(|(id, _)| id.clone()))
                        .or_else(|| a.create_id_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()))
                        .unwrap_or_else(|| tr("<应用标识>", "<app-id>").into());
                    s2 = s2.child(
                        div()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child(if is_en() { format!("Joins app-private network otter-app-{net_id} only, exposing no public domain or host port; peer services in the same app can communicate by service name.") } else { format!("仅加入应用专属内网 otter-app-{net_id}，不暴露公网域名或宿主机端口；同应用内其他服务可直接通过服务名互相通信。") }),
                    );
                }
            }
            scroll_body = scroll_body.child(s2);

            // ---- 折叠高级配置触发栏（参考 Zeabur ImageDrawer） ----
            let has_cmd = a.create_cmd_custom
                && a.create_cmd_in.as_ref().is_some_and(|i| !i.read(cx).value().trim().is_empty());
            let adv_count = env_lines
                + a.create_mounts.len()
                + a.create_extra_nets.len()
                + usize::from(a.create_ipv6)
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
                        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(tr("高级配置", "Advanced Settings")))
                        .child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(tr("环境变量 / 挂载 / 启动命令 / 网络 / 仓库 / 自动更新 / 健康检查 / 资源", "Env / Mounts / Command / Networks / Registry / Auto-Update / Health / Resources"))),
                )
                .when(adv_count > 0, |d| {
                    d.child(div().px(px(6.0)).py(px(1.0)).rounded(px(t::RADIUS_XS)).bg(c::accent_soft()).font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::accent()).child(if is_en() { format!("{adv_count} configured") } else { format!("已配 {adv_count} 项") }))
                });
            scroll_body = scroll_body.child(more_toggle);

            if more_open {
                // ---- 区块 3：环境变量（固定 .env 多行输入框，统一 0600 机密存储） ----
                let mut s3 = sec_card(IconName::FileCog, tr("环境变量（.env）", "Environment Variables (.env)"), Some(env_lines));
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
                                .items_center()
                                .gap(px(8.0))
                                .child(icon(IconName::TriangleAlert, 13.0, c::warn()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(t::TYPE_CAPTION))
                                        .text_color(c::warn())
                                        .child(if is_en() {
                                            format!(
                                                "Variables {} contain 127.0.0.1 / localhost: app containers run in an isolated bridge network. Use host.docker.internal for the host, or the container name + extra network for co-located databases.",
                                                loopback_keys.join(", "),
                                            )
                                        } else {
                                            format!(
                                                "变量 {} 包含 127.0.0.1 / localhost：应用容器运行在独立桥接网络中，访问宿主机请改为 host.docker.internal，访问同机数据库容器请改为容器名并添加对应附加网络。",
                                                loopback_keys.join("、"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .id("app-env-fix-loopback")
                                        .flex_shrink_0()
                                        .h(px(26.0))
                                        .px(px(9.0))
                                        .rounded(px(t::RADIUS_XS))
                                        .border_1()
                                        .border_color(c::warn().opacity(0.45))
                                        .bg(c::dialog().opacity(0.65))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(c::warn().opacity(0.18)))
                                        .flex()
                                        .items_center()
                                        .text_size(px(t::TYPE_MICRO))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c::warn())
                                        .child(tr("一键替换为 host.docker.internal", "Replace with host.docker.internal"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let Some(ta) = this.dock.apps.create_env_raw_in.clone() else { return };
                                            let raw = ta.read(cx).value().to_string();
                                            let replaced: String = raw
                                                .lines()
                                                .map(|line| {
                                                    let trimmed = line.trim_start();
                                                    if trimmed.is_empty() || trimmed.starts_with('#') {
                                                        return line.to_string();
                                                    }
                                                    if let Some((k, v)) = line.split_once('=') {
                                                        let nv = v
                                                            .replace("127.0.0.1", "host.docker.internal")
                                                            .replace("localhost", "host.docker.internal")
                                                            .replace("LOCALHOST", "host.docker.internal")
                                                            .replace("Localhost", "host.docker.internal");
                                                        format!("{k}={nv}")
                                                    } else {
                                                        line.to_string()
                                                    }
                                                })
                                                .collect::<Vec<_>>()
                                                .join("\n");
                                            ta.update(cx, |s, cx| s.set_value(&replaced, window, cx));
                                            this.dock.notice = Some((tr("已将环境变量中的 127.0.0.1 / localhost 替换为 host.docker.internal", "Replaced 127.0.0.1 / localhost with host.docker.internal in env vars").into(), Instant::now()));
                                            cx.notify();
                                        })),
                                ),
                        );
                    }
                }
                scroll_body = scroll_body.child(s3);

                // ---- 区块 4：存储挂载 ----
                let mut s4 = sec_card(IconName::HardDrive, tr("存储挂载", "Storage Mounts"), Some(a.create_mounts.len()));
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
                                    form_check("app-new-mnt-ro", a.mnt_ro, tr("只读挂载 (:ro)", "Read-only mount (:ro)"), tr("容器内禁止写入", "Read-only inside container")).on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.mnt_ro = !this.dock.apps.mnt_ro;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    crate::ui::button("app-new-mnt-add", IconName::Plus, tr("添加挂载", "Add Mount")).on_click(cx.listener(|this, _, window, cx| {
                                        let src = this.dock.apps.mnt_src_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        let tgt = this.dock.apps.mnt_tgt_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                                        let app_id = this
                                            .dock
                                            .apps
                                            .create_edit_target
                                            .as_ref()
                                            .map(|(aid, _)| aid.clone())
                                            .or_else(|| this.dock.apps.create_add_to_app.clone())
                                            .or_else(|| {
                                                this.dock
                                                    .apps
                                                    .create_id_in
                                                    .as_ref()
                                                    .map(|i| i.read(cx).value().trim().to_string())
                                                    .filter(|s| !s.is_empty())
                                            });
                                        let app_dir = app_id.map(|id| format!("{}/{id}", crate::srvdata::APPS));
                                        match crate::apps::normalize_mount(&src, &tgt, app_dir.as_deref()) {
                                            Ok((norm_src, norm_tgt)) => {
                                                this.dock.apps.mnt_err = None;
                                                let ro = this.dock.apps.mnt_ro;
                                                this.dock.apps.create_mounts.push(crate::apps::AppMount { source: norm_src, target: norm_tgt, read_only: ro });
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
                                            }
                                            Err(e) => {
                                                this.dock.apps.mnt_err = Some(e);
                                            }
                                        }
                                        cx.notify();
                                    })),
                                ),
                        )
                        .when_some(a.mnt_err.clone(), |d, e| {
                            d.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::danger()).child(e))
                        });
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
                                            .child(if ro { tr("只读 (ro)", "Read-only (ro)") } else { tr("可写 (rw)", "Writable (rw)") })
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
                                    .child(row_btn(("app-new-mnt-rm", mi), IconName::Trash, tr("移除", "Remove")).on_click(cx.listener(move |this, _, _, cx| {
                                        if mi < this.dock.apps.create_mounts.len() {
                                            this.dock.apps.create_mounts.remove(mi);
                                            cx.notify();
                                        }
                                    }))),
                            )
                    })));
                }
                scroll_body = scroll_body.child(s4);

                // ---- 区块 5A：启动命令与镜像仓库 ----
                let mut s5 = sec_card(IconName::Terminal, tr("启动命令与镜像仓库", "Command & Registry"), None);

                if let Some(cmd_i) = &a.create_cmd_in {
                    let custom_cmd = a.create_cmd_custom;
                    let cmd_mode_bar = div()
                        .h(px(30.0))
                        .p(px(2.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::sunken())
                        .border_1()
                        .border_color(c::border())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .child(
                            div()
                                .id("app-new-cmd-builtin")
                                .flex_1()
                                .h_full()
                                .px(px(10.0))
                                .rounded(px(t::RADIUS_SM))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CONTROL))
                                .when(!custom_cmd, |d| d.bg(c::seg_active()).text_color(c::text()).font_weight(FontWeight::MEDIUM))
                                .when(custom_cmd, |d| d.text_color(c::ghost()).hover(|s| s.text_color(c::text())))
                                .child(tr("使用镜像内置命令", "Use Image Default"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_cmd_custom = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("app-new-cmd-custom")
                                .flex_1()
                                .h_full()
                                .px(px(10.0))
                                .rounded(px(t::RADIUS_SM))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_size(px(t::TYPE_CONTROL))
                                .when(custom_cmd, |d| d.bg(c::seg_active()).text_color(c::text()).font_weight(FontWeight::MEDIUM))
                                .when(!custom_cmd, |d| d.text_color(c::ghost()).hover(|s| s.text_color(c::text())))
                                .child(tr("自定义", "Custom"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_cmd_custom = true;
                                    cx.notify();
                                })),
                        );
                    let mut cmd_body = div().flex().flex_col().gap(px(8.0)).child(cmd_mode_bar);
                    if custom_cmd {
                        cmd_body = cmd_body.child(text_field(cmd_i).mono(true));
                    } else if a.create_builtin_cmd_loading {
                        cmd_body = cmd_body.child(
                            div()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::ghost())
                                .child(tr("正在读取镜像内置命令…", "Inspecting image default command…")),
                        );
                    } else if let Some(ref bcmd) = a.create_builtin_cmd {
                        cmd_body = cmd_body
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(t::RADIUS_MD))
                                    .bg(c::sunken())
                                    .border_1()
                                    .border_color(c::border())
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::secondary())
                                    .child(bcmd.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::ghost())
                                    .child(tr("镜像内置 ENTRYPOINT / CMD，镜像升级后自动跟随", "Image built-in ENTRYPOINT / CMD; follows image updates automatically")),
                            );
                    } else {
                        cmd_body = cmd_body.child(
                            div()
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::ghost())
                                .child(tr("跟随镜像内置 ENTRYPOINT / CMD 启动，镜像升级后自动生效", "Uses the image's built-in ENTRYPOINT / CMD; updates automatically with new images")),
                        );
                    }
                    s5 = s5.child(form_field(tr("启动命令", "Start Command")).child(cmd_body));
                }

                let rst_items = vec![
                    MenuItem::new(tr("unless-stopped（默认）", "unless-stopped (default)")),
                    MenuItem::new(tr("always（始终重启）", "always (always restart)")),
                    MenuItem::new(tr("on-failure（异常重启）", "on-failure (restart on error)")),
                    MenuItem::new(tr("no（不自动重启）", "no (never restart)")),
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
                    MenuItem::new(tr("本地缺失时拉取 (missing)", "Pull if missing (missing)")),
                    MenuItem::new(tr("部署前拉取最新 (always)", "Always pull latest (always)")),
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
                s5 = s5.child(form_pair(form_field(tr("重启策略", "Restart Policy")).child(rst_sel), form_field(tr("镜像拉取策略", "Image Pull Policy")).child(pull_sel)));

                // 私有镜像仓库状态 + 登录入口
                let reg_summary = if a.snap.registries.is_empty() {
                    tr("仅公共仓库（拉取私有镜像请先登录）", "Public registries only (sign in to pull private images)").to_string()
                } else {
                    if is_en() { format!("Signed-in registries: {}", a.snap.registries.join(", ")) } else { format!("已登录仓库：{}", a.snap.registries.join("、")) }
                };
                s5 = s5.child(
                    div()
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_MD))
                        .border_1()
                        .border_color(c::line())
                        .bg(c::sunken())
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(reg_summary))
                        .child(
                            crate::ui::button("app-new-reg-add", IconName::KeyRound, tr("登录私有仓库", "Sign In to Registry")).on_click(cx.listener(|this, _, window, cx| {
                                this.apps_open_reg_modal(window, cx);
                            })),
                        ),
                );
                scroll_body = scroll_body.child(s5);

                // ---- 区块 5B：网络与升级策略 ----
                let mut s5 = sec_card(IconName::RefreshCw, tr("网络与升级策略", "Networking & Upgrade Policy"), None);

                // 额外接入 Docker 网络（连接已有数据库/Redis 等）
                if !a.snap.networks.is_empty() {
                    let mut net_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
                    for (ni, net) in a.snap.networks.iter().enumerate() {
                        let selected = a.create_extra_nets.iter().any(|x| x == net);
                        let net_name = net.clone();
                        net_chips = net_chips.child(
                            div()
                                .id(("app-new-net", ni))
                                .px(px(10.0))
                                .py(px(4.5))
                                .rounded_full()
                                .border_1()
                                .border_color(if selected { c::accent().opacity(0.55) } else { c::border() })
                                .bg(if selected { c::accent_soft() } else { c::sunken() })
                                .cursor_pointer()
                                .font_family(MONO)
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(if selected { c::accent() } else { c::secondary() })
                                .hover(|s| if selected { s } else { s.bg(c::field_hover()).text_color(c::text()) })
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
                    s5 = s5.child(form_field(tr("额外接入的 Docker 网络（直连已有数据库/容器）", "Extra Docker Networks (connect to existing DBs/containers)")).child(net_chips));
                }

                s5 = s5
                    .child(
                        div()
                            .p(px(12.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::sunken())
                            .border_1()
                            .border_color(c::line())
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                form_check("app-new-ipv6", a.create_ipv6, tr("启用 IPv6 出网", "Enable IPv6 Egress"), tr("额外接入 otter-ipv6 双栈网络并自动保障 NAT66，容器内可直接发起 IPv6 请求", "Attaches otter-ipv6 dual-stack network with NAT66 so containers can make outbound IPv6 requests")).on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_ipv6 = !this.dock.apps.create_ipv6;
                                    cx.notify();
                                })),
                            )
                            .child(div().h(px(1.0)).w_full().bg(c::line()))
                            .child(
                                form_check("app-new-tz", a.create_sync_tz, tr("同步宿主机时区", "Sync Host Timezone"), tr("自动挂载 /etc/localtime:ro，容器日志时间与宿主机一致", "Mounts /etc/localtime:ro so container log time matches the host")).on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.create_sync_tz = !this.dock.apps.create_sync_tz;
                                    cx.notify();
                                })),
                            ),
                    )
                    .child(
                        form_check("app-new-au", a.create_auto_update, tr("启用镜像自动更新", "Enable Image Auto-Update"), tr("由服务器统一每分钟调度器按下方频率独立检查", "Checked independently on the schedule below by the server's per-minute scheduler")).on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_auto_update = !this.dock.apps.create_auto_update;
                            cx.notify();
                        })),
                    );
                if a.create_auto_update {
                    let modes = [
                    crate::ui::MenuItem::new(tr("每天定时", "Daily at time")),
                    crate::ui::MenuItem::new(tr("每 N 小时", "Every N hours")),
                    crate::ui::MenuItem::new(tr("每 N 分钟", "Every N minutes")),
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
                        1 => tr("每隔多少小时，例如 6", "Every N hours, e.g. 6"),
                        2 => tr("每隔多少分钟，例如 30", "Every N minutes, e.g. 30"),
                        _ => tr("每天检查时刻，例如 03:00", "Daily check time, e.g. 03:00"),
                    };
                    let tp_items = vec![
                        MenuItem::new(tr("仅当前标签（浮动标签）", "Current tag only (floating tag)")),
                        MenuItem::new(tr("补丁更新（Patch: 1.2.x）", "Patch updates (Patch: 1.2.x)")),
                        MenuItem::new(tr("次版本更新（Minor: 1.x.x）", "Minor updates (Minor: 1.x.x)")),
                        MenuItem::new(tr("全部正式版（Major: x.x.x）", "All releases (Major: x.x.x)")),
                    ];
                    let (tpe1, tpe2, tpe3) = (cx.entity(), cx.entity(), cx.entity());
                    let tp_sel = select_sized(
                        FIELD_H,
                        "app-new-au-tag-policy",
                        IconName::Tag,
                        tp_items,
                        a.create_au_tag_policy_idx.min(3),
                        a.create_au_tag_policy_open,
                        move |_, cx| {
                            tpe1.update(cx, |this, cx| {
                                this.dock.apps.create_au_tag_policy_open = !this.dock.apps.create_au_tag_policy_open;
                                cx.notify();
                            });
                        },
                        move |i, _, cx| {
                            tpe2.update(cx, |this, cx| {
                                this.dock.apps.create_au_tag_policy_idx = i;
                                this.dock.apps.create_au_tag_policy_open = false;
                                cx.notify();
                            });
                        },
                        move |_, cx| {
                            tpe3.update(cx, |this, cx| {
                                this.dock.apps.create_au_tag_policy_open = false;
                                cx.notify();
                            });
                        },
                        None,
                    );
                    let cur_img_val = a.create_img_in.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
                    let (tp_preview, tp_warn) = apps::tag_policy_preview(&cur_img_val, apps::tag_policy_from_idx(a.create_au_tag_policy_idx));
                    let mut au_box = div()
                        .p(px(12.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::sunken())
                        .border_1()
                        .border_color(c::line())
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            form_field(tr("标签策略", "Tag Policy"))
                                .child(tp_sel)
                                .child(div().text_size(px(t::TYPE_MICRO)).text_color(if tp_warn { c::warn() } else { c::muted() }).child(tp_preview)),
                        );
                    if let Some(vi) = &a.create_au_val_in {
                        au_box = au_box.child(form_pair(
                            form_field(tr("更新频率", "Check Frequency")).child(au_sel),
                            form_field(tr("时间 / 间隔", "Time / Interval")).hint(val_hint).child(text_field(vi).mono(true)),
                        ));
                    }
                    au_box = au_box.child(
                        form_check("app-new-au-prune", a.create_au_prune, tr("更新后自动清理旧镜像", "Auto-prune old images after update"), tr("释放不再被引用的旧版本镜像层", "Reclaim unused old image layers")).on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_au_prune = !this.dock.apps.create_au_prune;
                            cx.notify();
                        })),
                    );
                    s5 = s5.child(au_box);
                }
                if a.create_replicas == 1 {
                    let create_has_rw = a.create_mounts.iter().any(|m| !m.read_only);
                    let create_zd_blocked = a.create_access_mode == AccessMode::HostPort;
                    let zd_hint = if a.create_access_mode == AccessMode::HostPort {
                        tr("当前为 IP+端口直通模式，无法双实例并行；切换为域名访问后即可零中断切流", "IP+Port mode cannot run dual replicas; switch to Domain mode for zero-downtime cutover")
                    } else {
                        tr("更新或重新部署时先启动新副本，确认正常后再切入 otter-edge 流量并平滑停旧副本", "Starts new replicas, verifies readiness, then switches otter-edge traffic and stops old ones")
                    };
                    if create_zd_blocked {
                        s5 = s5.child(disabled_form_check(tr("零中断无缝升级（先启新副本）", "Zero-Downtime Upgrade (start new replicas first)"), tr("不可用", "Unavailable"), zd_hint));
                    } else {
                        s5 = s5.child(
                            form_check("app-new-au-zd", a.create_au_zero_downtime, tr("零中断无缝升级（先启新副本）", "Zero-Downtime Upgrade (start new replicas first)"), zd_hint).on_click(cx.listener(|this, _, _, cx| {
                                this.dock.apps.create_au_zero_downtime = !this.dock.apps.create_au_zero_downtime;
                                cx.notify();
                            })),
                        );
                        if create_has_rw {
                            s5 = s5.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(c::warn_soft())
                                    .text_size(px(t::TYPE_CAPTION))
                                    .text_color(c::warn())
                                    .child(if a.create_au_zero_downtime {
                                        tr("警告：当前挂载了可写存储卷，零中断切换期间新旧副本会短暂同时运行；若卷内含 SQLite 等独占文件锁数据可能产生写入冲突，请确认业务支持并发访问", "Warning: writable volume attached. New and old replicas run concurrently during zero-downtime switch, which may conflict on exclusive locks like SQLite. Ensure your app supports concurrent access")
                                    } else {
                                        tr("提示：当前挂载了可写存储卷，开启零中断升级时新旧副本会短暂并行写入，若使用 SQLite 等独占锁文件请谨慎开启", "Note: writable volume attached. New and old replicas briefly write in parallel during zero-downtime switch; use caution with exclusive locks like SQLite")
                                    }),
                            );
                        }
                    }
                }
                scroll_body = scroll_body.child(s5);

                // ---- 区块 5C：健康检查、资源与日志 ----
                let mut s5 = sec_card(IconName::Activity, tr("健康检查、资源与日志", "Health Check, Resources & Logs"), None);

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
                                if is_import { tr("跟随镜像内置", "Image Built-in") } else { tr("跟随镜像内置（如有）", "Image Built-in (if any)") }
                            }
                            HealthKind::Disabled => {
                                if !is_import {
                                    tr("不启用（禁用健康检查）", "Disabled (no healthcheck)")
                                } else if has_builtin {
                                    tr("不启用（禁用内置）", "Disabled (override built-in)")
                                } else {
                                    tr("不启用", "Disabled")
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
                s5 = s5.child(form_field(tr("健康检查方式", "Health Check Mode")).child(hc_sel));
                if a.create_hc_kind == HealthKind::None && (!is_import || has_builtin) {
                    let mut hc_note = div()
                        .px(px(12.0))
                        .py(px(9.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::sunken())
                        .border_1()
                        .border_color(c::line())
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
                                        .child(tr("沿用镜像 Dockerfile 内置的 HEALTHCHECK（如有），不额外覆盖；迁入与升级时自动等待 healthy，未内置则按进程存活判断。", "Uses the image Dockerfile built-in HEALTHCHECK if present; waits for healthy on import/upgrade, or falls back to process liveness.")),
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
                                .child(if is_en() { format!("Image built-in healthcheck: {bh}") } else { format!("镜像内置健康检查：{bh}") }),
                        );
                    }
                    s5 = s5.child(hc_note);
                } else if a.create_hc_kind == HealthKind::Disabled || (a.create_hc_kind == HealthKind::None && is_import && !has_builtin) {
                    let msg = if is_import && !has_builtin {
                        tr("该镜像未内置健康检查，启动时传入 --no-healthcheck；迁入与升级时将按容器进程存活及端口探活判断。", "Image has no built-in healthcheck (--no-healthcheck passed); import & upgrades check process liveness and port readiness.")
                    } else {
                        tr("不启用健康检查（启动时传入 --no-healthcheck，禁用镜像内置探针）；部署与升级时仅按容器进程存活判断。", "Disable health check (passes --no-healthcheck to override image built-in probe); deployment & upgrades check process liveness only.")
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
                                .child(div().flex_1().child(form_field(tr("HTTP 探测路径", "HTTP Probe Path")).child(text_field(ti).mono(true))))
                                .child(div().w(px(130.0)).child(form_field(tr("端口（0=容器端口）", "Port (0=container)")).child(text_field(pi).mono(true)))),
                        );
                    } else if a.create_hc_kind == HealthKind::Tcp
                        && let Some(pi) = &a.create_hc_port_in
                    {
                        hc_box = hc_box.child(form_field(tr("TCP 探测端口（0 表示沿用容器端口）", "TCP Probe Port (0 = container port)")).child(text_field(pi).mono(true)));
                    } else if a.create_hc_kind == HealthKind::Cmd
                        && let Some(ti) = &a.create_hc_target_in
                    {
                        hc_box = hc_box.child(form_field(tr("自定义检测命令", "Custom Check Command")).child(text_field(ti).mono(true)));
                    }
                    if let (Some(ii), Some(toi), Some(ri)) = (&a.create_hc_interval_in, &a.create_hc_timeout_in, &a.create_hc_retries_in) {
                        hc_box = hc_box.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .child(div().flex_1().child(form_field(tr("间隔（秒）", "Interval (s)")).child(text_field(ii).mono(true))))
                                .child(div().flex_1().child(form_field(tr("超时（秒）", "Timeout (s)")).child(text_field(toi).mono(true))))
                                .child(div().flex_1().child(form_field(tr("重试次数", "Retries")).child(text_field(ri).mono(true)))),
                        );
                    }
                    s5 = s5.child(hc_box);
                }
                if let (Some(ci), Some(mi)) = (&a.create_cpu_in, &a.create_mem_in) {
                    s5 = s5.child(form_pair(
                        form_field(tr("CPU 上限（核）", "CPU Limit (cores)")).child(text_field(ci).mono(true)),
                        form_field(tr("内存上限（MB）", "Memory Limit (MB)")).child(text_field(mi).mono(true)),
                    ));
                }
                s5 = s5.child(
                    form_check(
                        "app-new-log-stdout",
                        a.create_log_stdout,
                        tr("开启日志聚合（otter-logd）", "Enable Log Aggregation (otter-logd)"),
                        tr("保留容器重启与升级前的历史日志，不破坏 docker logs", "Retains historical logs across restarts and upgrades without affecting docker logs"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.apps.create_log_stdout = !this.dock.apps.create_log_stdout;
                        cx.notify();
                    })),
                );
                if a.create_log_stdout {
                    let mode_file = a.create_log_mode_file;
                    s5 = s5.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("app-new-log-m-stdout")
                                    .flex_1()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .border_1()
                                    .border_color(if !mode_file { c::accent() } else { c::border() })
                                    .bg(if !mode_file { c::accent_soft() } else { c::field() })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .font_weight(if !mode_file { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if !mode_file { c::text() } else { c::muted() })
                                    .child(tr("容器日志（stdout / stderr）", "Container Logs (stdout / stderr)"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.create_log_mode_file = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("app-new-log-m-file")
                                    .flex_1()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(t::RADIUS_SM))
                                    .border_1()
                                    .border_color(if mode_file { c::accent() } else { c::border() })
                                    .bg(if mode_file { c::accent_soft() } else { c::field() })
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(t::TYPE_CAPTION))
                                    .font_weight(if mode_file { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if mode_file { c::text() } else { c::muted() })
                                    .child(tr("容器内指定目录", "Custom Container Path"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dock.apps.create_log_mode_file = true;
                                        cx.notify();
                                    })),
                            ),
                    );
                    if mode_file
                        && let Some(lfi) = &a.create_log_files_in
                    {
                        s5 = s5.child(
                            form_field(tr("容器内日志目录 / 文件路径", "Container Log Directory / File Paths"))
                                .required()
                                .hint(tr("每行一条容器内目录或文件路径（如 /data/logs 或 /data/logs/*.log），优先映射宿主机卷，未挂载文件自动从 /proc/<pid>/root 无侵入直读", "One container dir or file path per line (e.g. /data/logs or /data/logs/*.log). Prefers host-mounted volumes; unmounted files are read non-invasively via /proc/<pid>/root"))
                                .child(
                                    div()
                                        .rounded(px(t::RADIUS_MD))
                                        .border_1()
                                        .border_color(c::field_border())
                                        .bg(c::field())
                                        .overflow_hidden()
                                        .child(Textarea::new(lfi).font_family(MONO).text_size(px(12.0))),
                                ),
                        );
                    }
                }
                scroll_body = scroll_body.child(s5);
            }
            } // end if !(is_wizard_mode && wizard_step == 0)

            let head_title = if let Some(imp) = &a.create_import {
                if is_en() { format!("Import as App · {}", imp.source_container) } else { format!("迁入为应用 · {}", imp.source_container) }
            } else if let Some((ref eid, _)) = a.create_edit_target {
                let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let aname = a
                    .snap
                    .apps
                    .iter()
                    .find_map(|r| r.spec.as_ref().filter(|s| &s.id == eid).map(|s| s.name.clone()))
                    .unwrap_or_else(|| eid.clone());
                if sname.is_empty() {
                    if is_en() { format!("Edit Service · {aname}") } else { format!("编辑服务 · {aname}") }
                } else {
                    if is_en() { format!("Edit Service · {aname} / {sname}") } else { format!("编辑服务 · {aname} / {sname}") }
                }
            } else if let Some(ref aid) = a.create_add_to_app {
                let aname = a
                    .snap
                    .apps
                    .iter()
                    .find_map(|r| r.spec.as_ref().filter(|s| &s.id == aid).map(|s| s.name.clone()))
                    .unwrap_or_else(|| aid.clone());
                if is_en() { format!("Add Service · {aname}") } else { format!("添加服务 · {aname}") }
            } else if wizard_step == 0 {
                tr("新建应用 · 第 1 步（应用信息）", "New App · Step 1 (App Info)").into()
            } else {
                tr("新建应用 · 第 2 步（配置服务）", "New App · Step 2 (Services)").into()
            };
            let head_sub = if is_import_mode {
                tr("已自动继承原容器配置，支持新建独立应用或加入已有应用；旧容器仅停止不删除，失败自动回滚", "Inherits original container config; create a new app or join an existing one. Old container is stopped (not deleted) and auto-restored on failure")
            } else if is_edit_mode {
                tr("仅编辑当前服务配置；修改后自动对比变更并原子部署，随时可在「部署历史」回滚", "Edits current service only; diffs changes and deploys atomically, with rollback in Deployments")
            } else if is_add_svc_mode {
                tr("新服务将加入该应用专属内网并原子部署，不会重启应用内其他已有服务", "New service will join the app private network and deploy atomically without restarting existing services")
            } else if wizard_step == 0 {
                tr("先确定应用名称与内网标识，下一步可为该应用配置 1 个或多个服务", "Choose an app name and internal ID first, then configure one or more services")
            } else {
                tr("可在此配置多个服务，或先创建首个服务后在应用详情中继续添加", "Configure multiple services here, or create the first and add more in App Details")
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
                                this.dock.apps.create_add_to_app = None;
                                this.dock.apps.create_edit_orig_env.clear();
                                this.dock.apps.create_wizard_services.clear();
                                this.dock.apps.create_wizard_editing_idx = None;
                                cx.notify();
                            }
                        })),
                );
            let access_summary = match a.create_access_mode {
                AccessMode::Domain => if is_en() { format!("{} domains", a.create_domains.len()) } else { format!("{} 域名", a.create_domains.len()) },
                AccessMode::HostPort => {
                    let hp = a.create_host_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                    if hp.is_empty() { tr("IP+端口（未填）", "IP+Port (unset)").into() } else { format!("IP:{hp}") }
                }
                AccessMode::Internal => tr("仅内网", "Internal Only").into(),
            };
            let status = if let Some(e) = &a.create_err {
                Some((e.clone().into(), c::danger()))
            } else if imp_running {
                Some((tr("正在服务器执行迁入与切流，请稍候…", "Importing and cutting over traffic on server…").into(), c::accent()))
            } else if is_wizard_mode && wizard_step == 0 {
                Some((tr("第 1/2 步 · 填写应用名称与标识", "Step 1/2 · Enter app name & ID").into(), c::muted()))
            } else if is_wizard_mode {
                let saved_n = a.create_wizard_services.len();
                let prefix = if saved_n > 0 { if is_en() { format!("{saved_n} services staged · ") } else { format!("已暂存 {saved_n} 个服务 · ") } } else { String::new() };
                Some((
                    (if is_en() { format!("{prefix}{} replicas · {access_summary} · {} env · {} mounts", a.create_replicas, env_lines, a.create_mounts.len()) } else { format!("{prefix}{} 副本 · {access_summary} · {} 变量 · {} 挂载", a.create_replicas, env_lines, a.create_mounts.len()) }).into(),
                    c::muted(),
                ))
            } else {
                Some((
                    (if is_en() { format!("{} replicas · {access_summary} · {} env · {} mounts", a.create_replicas, env_lines, a.create_mounts.len()) } else { format!("{} 副本 · {access_summary} · {} 变量 · {} 挂载", a.create_replicas, env_lines, a.create_mounts.len()) }).into(),
                    c::muted(),
                ))
            };
            let cancel = crate::node_form::ctl_btn("app-new-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                if !this.dock.apps.import_running {
                    this.dock.apps.create_open = false;
                    this.dock.apps.create_import = None;
                    this.dock.apps.create_edit_target = None;
                    this.dock.apps.create_add_to_app = None;
                    this.dock.apps.create_edit_orig_env.clear();
                    this.dock.apps.create_wizard_services.clear();
                    this.dock.apps.create_wizard_editing_idx = None;
                    cx.notify();
                }
            }));
            let can_submit_create = if is_import_mode {
                edge_ready && !imp_running && self.dock.apps.busy.is_none()
            } else {
                self.dock.apps.busy.is_none()
            };
            let wiz_total_svcs = if is_wizard_mode {
                let extra = usize::from(a.create_wizard_editing_idx.is_none() && (a.create_wizard_services.is_empty() || self.apps_service_form_has_input(cx)));
                a.create_wizard_services.len() + extra
            } else {
                1
            };
            let ok_label: SharedString = if is_wizard_mode && wizard_step == 0 {
                tr("下一步：配置服务 →", "Next: Configure Services →").into()
            } else if is_import_mode {
                if imp_running { tr("迁入中…", "Importing…").into() } else { tr("确认并迁入", "Confirm & Import").into() }
            } else if is_edit_mode {
                tr("保存并部署", "Save & Deploy").into()
            } else if is_add_svc_mode {
                tr("添加并部署", "Add & Deploy").into()
            } else if wiz_total_svcs > 1 {
                (if is_en() { format!("Create & Deploy ({wiz_total_svcs} services)") } else { format!("创建并部署（{wiz_total_svcs} 个服务）") }).into()
            } else {
                tr("创建并部署", "Create & Deploy").into()
            };
            let apply_busy = self.dock.apps.busy.is_some();
            let ok = pri_btn(
                "app-new-ok",
                ok_label,
                can_submit_create,
                if is_import_mode && imp_running {
                    Some(tr("迁入中…", "Importing…").into())
                } else if apply_busy {
                    Some(tr("部署中…", "Deploying…").into())
                } else {
                    None
                },
            )
            .on_click(cx.listener(|this, _, _, cx| {
                let is_import_mode = this.dock.apps.create_import.is_some();
                let is_edit_mode = this.dock.apps.create_edit_target.is_some();
                let is_add_svc_mode = this.dock.apps.create_add_to_app.is_some();
                let is_wizard_mode = !is_import_mode && !is_edit_mode && !is_add_svc_mode;

                let id = this.dock.apps.create_id_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                let name = this.dock.apps.create_name_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();

                // 两步向导第 1 步：校验应用基础信息并进入第 2 步
                if is_wizard_mode && this.dock.apps.create_step == 0 {
                    if !crate::srvdata::valid_name(&id) {
                        this.dock.apps.create_err = Some(tr("应用标识只允许小写字母、数字、点、下划线和短横线，且不能以 . 或 - 开头", "App ID may only contain lowercase letters, digits, ., _, - and cannot start with . or -").into());
                        cx.notify();
                        return;
                    }
                    if this.dock.apps.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| s.id == id)) {
                        this.dock.apps.create_err = Some(if is_en() { format!("App ID \"{id}\" already exists, please choose another") } else { format!("应用标识「{id}」已存在，请更换其他标识") });
                        cx.notify();
                        return;
                    }
                    if name.is_empty() {
                        this.dock.apps.create_err = Some(tr("请填写应用名称", "Please enter an app name").into());
                        cx.notify();
                        return;
                    }
                    this.dock.apps.create_step = 1;
                    this.dock.apps.create_err = None;
                    cx.notify();
                    return;
                }

                let append_app_id = this.dock.apps.create_import.as_ref().and_then(|c| c.target_existing_app_id.clone());
                let spec = if let Some((ref edit_app_id, edit_svc_idx)) = this.dock.apps.create_edit_target.clone() {
                    let new_svc = match this.apps_read_service_form(cx) {
                        Ok(s) => s,
                        Err(e) => {
                            this.dock.apps.create_err = Some(e);
                            cx.notify();
                            return;
                        }
                    };
                    let Some(mut existing) = this
                        .dock
                        .apps
                        .snap
                        .apps
                        .iter()
                        .find_map(|r| r.spec.as_ref().filter(|s| &s.id == edit_app_id).cloned())
                    else {
                        this.dock.apps.create_err = Some(tr("原应用不存在或已被删除", "Original app does not exist or has been deleted").into());
                        cx.notify();
                        return;
                    };
                    if let Some(slot) = existing.services.get_mut(edit_svc_idx) {
                        *slot = new_svc;
                    }
                    existing
                } else if let Some(ref add_app_id) = this.dock.apps.create_add_to_app.clone() {
                    let new_svc = match this.apps_read_service_form(cx) {
                        Ok(s) => s,
                        Err(e) => {
                            this.dock.apps.create_err = Some(e);
                            cx.notify();
                            return;
                        }
                    };
                    let Some(mut existing) = this
                        .dock
                        .apps
                        .snap
                        .apps
                        .iter()
                        .find_map(|r| r.spec.as_ref().filter(|s| &s.id == add_app_id).cloned())
                    else {
                        this.dock.apps.create_err = Some(tr("目标应用不存在或已被删除", "Target app does not exist or has been deleted").into());
                        cx.notify();
                        return;
                    };
                    if existing.services.iter().any(|s| s.name == new_svc.name) {
                        this.dock.apps.create_err = Some(if is_en() { format!("Service \"{}\" already exists in app \"{}\", please choose another name", new_svc.name, existing.name) } else { format!("应用「{}」中已存在名为「{}」的服务，请更换服务名称", existing.name, new_svc.name) });
                        cx.notify();
                        return;
                    }
                    existing.services.push(new_svc);
                    this.dock.apps.active_svc = existing.services.len().saturating_sub(1);
                    existing
                } else if let Some(ref target_app_id) = append_app_id {
                    let new_svc = match this.apps_read_service_form(cx) {
                        Ok(s) => s,
                        Err(e) => {
                            this.dock.apps.create_err = Some(e);
                            cx.notify();
                            return;
                        }
                    };
                    let Some(mut existing) = this
                        .dock
                        .apps
                        .snap
                        .apps
                        .iter()
                        .find_map(|r| r.spec.as_ref().filter(|s| &s.id == target_app_id).cloned())
                    else {
                        this.dock.apps.create_err = Some(if is_en() { format!("Target app \"{target_app_id}\" does not exist or has been deleted") } else { format!("目标应用「{target_app_id}」不存在或已被删除") });
                        cx.notify();
                        return;
                    };
                    if existing.services.iter().any(|s| s.name == new_svc.name) {
                        this.dock.apps.create_err = Some(if is_en() { format!("Service \"{}\" already exists in target app \"{}\", please choose another name", new_svc.name, existing.name) } else { format!("目标应用「{}」中已存在名为「{}」的服务，请更换服务名称", existing.name, new_svc.name) });
                        cx.notify();
                        return;
                    }
                    existing.revision = existing.revision.saturating_add(1).max(1);
                    existing.services.push(new_svc);
                    existing
                } else if is_wizard_mode {
                    let mut services = this.dock.apps.create_wizard_services.clone();
                    let need_read_cur = services.is_empty()
                        || this.apps_service_form_has_input(cx)
                        || this.dock.apps.create_wizard_editing_idx.is_some();
                    if need_read_cur {
                        let cur_svc = match this.apps_read_service_form(cx) {
                            Ok(s) => s,
                            Err(e) => {
                                this.dock.apps.create_err = Some(e);
                                cx.notify();
                                return;
                            }
                        };
                        if let Some(ei) = this.dock.apps.create_wizard_editing_idx
                            && let Some(slot) = services.get_mut(ei)
                        {
                            *slot = cur_svc;
                        } else {
                            services.push(cur_svc);
                        }
                    }
                    let mut s = AppSpec::new_default(&id, if name.is_empty() { &id } else { &name });
                    s.revision = 0;
                    s.services = services;
                    s
                } else {
                    let new_svc = match this.apps_read_service_form(cx) {
                        Ok(s) => s,
                        Err(e) => {
                            this.dock.apps.create_err = Some(e);
                            cx.notify();
                            return;
                        }
                    };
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
                        this.dock.apps.create_err = Some(tr("请先完成 OpenResty 边缘网络（otter-edge）迁移后再迁入服务", "Please complete the OpenResty otter-edge migration before importing services").into());
                        cx.notify();
                        return;
                    }
                    let is_append = imp.target_existing_app_id.is_some();
                    if !is_append && this.dock.apps.snap.apps.iter().any(|r| r.spec.as_ref().is_some_and(|s| s.id == spec.id)) {
                        this.dock.apps.create_err = Some(if is_en() { format!("App ID \"{}\" already exists, please choose another", spec.id) } else { format!("应用标识「{}」已存在，请更换其他标识", spec.id) });
                        cx.notify();
                        return;
                    }
                    if this.demo {
                        this.dock.apps.create_open = false;
                        this.dock.apps.create_import = None;
                        this.dock.notice = Some((tr("演示数据，不会修改服务器容器与站点配置", "Demo mode: server containers and site configs will not be modified").into(), Instant::now()));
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
                        this.dock.apps.create_err = Some(tr("SSH 连接未就绪，请稍后重试", "SSH connection not ready, please try again shortly").into());
                        cx.notify();
                        return;
                    };
                    d.root_run_in(TAG_IMPORT_RUN, cmd, plan_json, 180);
                    this.dock.apps.import_running = true;
                    this.dock.apps.create_err = None;
                    this.dock.apps.import_target_app_id = Some(plan.spec.id.clone());
                    cx.notify();
                } else {
                    let want_logd = spec
                        .services
                        .iter()
                        .any(|s| s.log_collect.capture_stdout || !s.log_collect.file_paths.is_empty());
                    this.dock.apps.create_err = None;
                    this.apps_submit_apply(spec, cx);
                    if want_logd && this.dock.apps.logd_status.checked && !this.dock.apps.logd_status.active {
                        this.apps_logd_install(cx);
                    }
                }
            }));
            let mut foot_btns: Vec<AnyElement> = Vec::new();
            if is_import_mode {
                foot_btns.push(
                    crate::node_form::ctl_btn("app-new-reselect", None, tr("重新选择", "Reselect"), 34.0)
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
            } else if is_wizard_mode && wizard_step == 0 {
                foot_btns.push(
                    crate::node_form::ctl_btn("app-wiz-goto-import", Some(IconName::Download), tr("从容器迁入", "Import Container"), 34.0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_open = false;
                            this.apps_open_import_for(None, cx);
                        }))
                        .into_any_element(),
                );
            } else if is_wizard_mode && wizard_step == 1 {
                foot_btns.push(
                    crate::node_form::ctl_btn("app-wiz-prev", None, tr("← 上一步", "← Back"), 34.0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.create_step = 0;
                            this.dock.apps.create_err = None;
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            foot_btns.push(cancel.into_any_element());
            foot_btns.push(ok.into_any_element());
            let foot = div()
                .bg(c::field())
                .border_t_1()
                .border_color(c::border())
                .flex()
                .flex_col()
                .when(is_edit_mode && a.create_pull_idx == 0, |d| {
                    let fp = a.force_pull_once;
                    d.child(
                        div()
                            .px(px(18.0))
                            .py(px(9.0))
                            .border_b_1()
                            .border_color(c::line())
                            .child(
                                form_check(
                                    "app-edit-force-pull",
                                    fp,
                                    tr("本次同时拉取最新镜像", "Pull latest image for this deploy"),
                                    tr("部署前执行 docker pull，不修改已保存的拉取策略", "Runs docker pull before deploy without changing saved pull policy"),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dock.apps.force_pull_once = !this.dock.apps.force_pull_once;
                                    cx.notify();
                                })),
                            ),
                    )
                })
                .child(
                    div()
                        .px(px(18.0))
                        .py(px(11.0))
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
                                                    tr("复制完整错误信息", "Copy Full Error"),
                                                ))
                                            }),
                                    )
                                }),
                        )
                        .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).children(foot_btns)),
                );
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
                    .child(if is_en() { format!("CA Provider: {ca_lbl} (auto-saved and shared with Websites)") } else { format!("证书提供商：{ca_lbl}（注册后自动保存并与「网站」共用）") }),
            );
            if let Some(ei) = &a.acme_modal_email_in {
                body = body.child(form_field(tr("邮箱地址", "Email Address")).required().hint(tr("用于接收证书到期提醒，每个提供商同一邮箱只需注册一次", "For certificate expiry reminders; only needs to be registered once per CA")).child(text_field(ei).mono(true)));
            }
            let head = form_head(tr("新增 ACME 账号", "Add ACME Account"), tr("注册后自动选中该账号，无需重复配置", "Automatically selected after registration"), cx.listener(|this, _, _, cx| {
                this.dock.apps.acme_modal_open = false;
                cx.notify();
            }));
            let err = a.acme_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-acme-dlg-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.acme_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-acme-dlg-ok", if a.acme_adding { tr("注册中…", "Registering…") } else { tr("注册账号", "Register Account") }, !a.acme_adding, None).on_click(cx.listener(|this, _, _, cx| {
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
            let mut body = form_body().child(form_field(tr("DNS 服务商", "DNS Provider")).required().child(prov_sel));
            if let Some(ni) = &a.dns_modal_name_in {
                body = body.child(form_field(tr("账号名称", "Account Name")).required().hint(tr("用于区分不同 DNS 凭据，如「主域 Cloudflare」", "Label to distinguish DNS credentials, e.g. \"Primary Cloudflare\"")).child(text_field(ni)));
            }
            if let Some(v1) = &a.dns_modal_v1_in {
                body = body.child(form_field(keys[0]).required().hint(phs[0]).child(text_field(v1).mono(true)));
            }
            if !keys[1].is_empty()
                && let Some(v2) = &a.dns_modal_v2_in
            {
                body = body.child(form_field(keys[1]).required().hint(phs[1]).child(text_field(v2).mono(true)));
            }
            let head = form_head(tr("新增 DNS 账号", "Add DNS Account"), tr("密钥以 0600 存放在服务器并与「网站」共用，支持自动续期", "Credentials stored at 0600 on server and shared with Websites for auto-renewal"), cx.listener(|this, _, _, cx| {
                this.dock.apps.dns_modal_open = false;
                cx.notify();
            }));
            let err = a.dns_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-dns-dlg-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.dns_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-dns-dlg-ok", if a.dns_adding { tr("保存中…", "Saving…") } else { tr("保存账号", "Save Account") }, !a.dns_adding, None).on_click(cx.listener(|this, _, _, cx| {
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
                body = body.child(form_field(tr("仓库地址", "Registry Host")).hint(tr("例如 ghcr.io、registry.cn-hangzhou.aliyuncs.com，留空为 Docker Hub", "e.g. ghcr.io or registry.cn-hangzhou.aliyuncs.com (blank for Docker Hub)")).child(text_field(hi).mono(true)));
            }
            if let Some(ui) = &a.reg_user_in {
                body = body.child(form_field(tr("用户名", "Username")).required().child(text_field(ui).mono(true)));
            }
            if let Some(pi) = &a.reg_pass_in {
                body = body.child(form_field(tr("密码 / 访问令牌", "Password / Access Token")).required().hint(tr("仅通过 stdin 传给 docker login，不进入命令行或日志", "Passed to docker login via stdin only; never appears in CLI args or logs")).child(text_field(pi).mono(true)));
            }
            let head = form_head(tr("登录私有镜像仓库", "Sign In to Private Registry"), tr("登录状态写入服务器 Docker 配置，与「镜像仓库」页共用", "Saved to server Docker config and shared with the Registries page"), cx.listener(|this, _, _, cx| {
                this.dock.apps.reg_modal_open = false;
                cx.notify();
            }));
            let err = a.reg_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-reg-dlg-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.reg_modal_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-reg-dlg-ok", if a.reg_logging_in { tr("登录中…", "Signing in…") } else { tr("登录", "Sign In") }, !a.reg_logging_in, None).on_click(cx.listener(|this, _, _, cx| {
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
                        .map(|s| (s.name.clone(), if is_en() { format!("App service: {} (port {})", s.name, s.container_port) } else { format!("应用内服务：{}（端口 {}）", s.name, s.container_port) }))
                        .collect();
                    (dom.host.clone(), opts)
                }
                RouteModalTarget::CreateCurrent => {
                    let host = a.dom_host_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| tr("当前域名", "Current domain").into());
                    let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                    let sport = a.create_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "80".into());
                    (host, vec![(sname.clone(), if is_en() { format!("Current service: {sname} (port {sport})") } else { format!("当前服务：{sname}（端口 {sport}）") })])
                }
                RouteModalTarget::CreateDomain(di) => {
                    let Some(dom) = a.create_domains.get(di) else { return out };
                    let sname = a.create_svc_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "web".into());
                    let sport = a.create_port_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "80".into());
                    (dom.host.clone(), vec![(sname.clone(), if is_en() { format!("Current service: {sname} (port {sport})") } else { format!("当前服务：{sname}（端口 {sport}）") })])
                }
            };
            let mut tgt_labels: Vec<String> = svc_opts.iter().map(|(_, lbl)| lbl.clone()).collect();
            tgt_labels.push(tr("自定义上游地址（http://...）", "Custom upstream URL (http://...)").into());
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
                body = body.child(form_field(tr("路径前缀", "Path Prefix")).required().hint(tr("必须以 / 开头，例如 /api/ 或 /ws", "Must start with /, e.g. /api/ or /ws")).child(text_field(pi).mono(true)));
            }
            body = body.child(form_field(tr("转发目标", "Forward Target")).required().child(tgt_sel));
            if is_custom
                && let Some(ui) = &a.route_url_in
            {
                body = body.child(form_field(tr("上游地址", "Upstream URL")).required().hint(tr("例如 http://host.docker.internal:9000", "e.g. http://host.docker.internal:9000")).child(text_field(ui).mono(true)));
            }
            body = body.child(
                form_check("app-rt-strip", a.route_strip_prefix, tr("转发时去掉路径前缀", "Strip path prefix when forwarding"), tr("例如 /api/users 转发到上游 /users", "e.g. forwards /api/users to upstream /users")).on_click(cx.listener(|this, _, _, cx| {
                    this.dock.apps.route_strip_prefix = !this.dock.apps.route_strip_prefix;
                    cx.notify();
                })),
            );
            let head = form_head(if is_en() { format!("Add Reverse Proxy Rule for {host_label}") } else { format!("为 {host_label} 添加反向代理规则") }, tr("同一域名下可挂载多条路径规则，共用该域名的 HTTPS 证书", "Multiple path rules can share the same domain and HTTPS certificate"), cx.listener(|this, _, _, cx| {
                this.dock.apps.route_modal_for = None;
                cx.notify();
            }));
            let err = a.route_modal_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-rt-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.route_modal_for = None;
                cx.notify();
            }));
            let svc_names_only: Vec<String> = svc_opts.into_iter().map(|(n, _)| n).collect();
            let ok = pri_btn("app-rt-ok", tr("添加规则", "Add Rule"), true, None).on_click(cx.listener(move |this, _, _, cx| {
                let path = this.dock.apps.route_path_in.as_ref().map(|i| i.read(cx).value().trim().to_string()).unwrap_or_default();
                if !path.starts_with('/') {
                    this.dock.apps.route_modal_err = Some(tr("路径前缀必须以 / 开头", "Path prefix must start with /").into());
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
                        this.dock.apps.route_modal_err = Some(tr("上游地址需以 http:// 或 https:// 开头", "Upstream URL must start with http:// or https://").into());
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
                                this.dock.apps.route_modal_err = Some(if is_en() { format!("Path \"{path}\" already exists") } else { format!("路径「{path}」已存在") });
                                cx.notify();
                                return;
                            }
                            dom.routes.push(new_rt);
                        }
                    }
                    RouteModalTarget::CreateCurrent => {
                        if this.dock.apps.create_routes.iter().any(|r| r.path == path) {
                            this.dock.apps.route_modal_err = Some(if is_en() { format!("Path \"{path}\" already exists") } else { format!("路径「{path}」已存在") });
                            cx.notify();
                            return;
                        }
                        this.dock.apps.create_routes.push(new_rt);
                    }
                    RouteModalTarget::CreateDomain(di) => {
                        if let Some(dom) = this.dock.apps.create_domains.get_mut(di) {
                            if dom.routes.iter().any(|r| r.path == path) {
                                this.dock.apps.route_modal_err = Some(if is_en() { format!("Path \"{path}\" already exists") } else { format!("路径「{path}」已存在") });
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

        if let Some(edit_id) = self.dock.apps.edit_app_id.clone() {
            let mut body = form_body();
            body = body.child(
                div()
                    .px(px(12.0))
                    .py(px(9.0))
                    .rounded(px(t::RADIUS_MD))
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
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("应用标识（只读）", "App ID (read-only)")))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(edit_id.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("应用专属内网", "App Private Network")))
                            .child(div().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::secondary()).child(format!("otter-app-{edit_id}"))),
                    ),
            );
            if let Some(inp) = &self.dock.apps.edit_app_name_in {
                body = body.child(
                    form_field(tr("应用名称", "App Name"))
                        .required()
                        .hint(tr("用于界面展示；修改单个服务请进入应用详情的服务列表", "Display name in UI; edit individual services from App Details"))
                        .child(text_field(inp)),
                );
            }
            let log_cfg_id = edit_id.clone();
            body = body.child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::field())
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
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::MEDIUM).text_color(c::text()).child(tr("应用日志聚合配置", "App Log Aggregation")))
                            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("按服务独立开关并选择容器日志或指定目录", "Toggle per service and choose container logs or custom path"))),
                    )
                    .child(
                        crate::ui::button("app-edit-open-logcfg", IconName::ScrollText, tr("去配置", "Configure"))
                            .flex_shrink_0()
                            .h(px(28.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apps_open_log_cfg(log_cfg_id.clone(), window, cx);
                            })),
                    ),
            );
            let head = form_head(tr("编辑应用信息", "Edit App Info"), tr("修改应用级名称；不重启应用内已有服务", "Update app display name without restarting existing services"), cx.listener(|this, _, _, cx| {
                this.dock.apps.edit_app_id = None;
                cx.notify();
            }));
            let err = self.dock.apps.edit_app_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-edit-meta-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.edit_app_id = None;
                cx.notify();
            }));
            let save_id = edit_id.clone();
            let ok = pri_btn("app-edit-meta-ok", tr("保存", "Save"), self.dock.apps.busy.is_none(), None).on_click(cx.listener(move |this, _, _, cx| {
                let new_name = this
                    .dock
                    .apps
                    .edit_app_name_in
                    .as_ref()
                    .map(|i| i.read(cx).value().trim().to_string())
                    .unwrap_or_default();
                if new_name.is_empty() {
                    this.dock.apps.edit_app_err = Some(tr("应用名称不能为空", "App name cannot be empty").into());
                    cx.notify();
                    return;
                }
                let Some(mut spec) = this
                    .dock
                    .apps
                    .snap
                    .apps
                    .iter()
                    .find_map(|r| r.spec.as_ref().filter(|s| s.id == save_id).cloned())
                else {
                    this.dock.apps.edit_app_err = Some(tr("原应用不存在或已被删除", "Original app does not exist or has been deleted").into());
                    cx.notify();
                    return;
                };
                if spec.name == new_name {
                    this.dock.apps.edit_app_id = None;
                    cx.notify();
                    return;
                }
                spec.name = new_name;
                this.dock.apps.edit_app_id = None;
                this.apps_save_metadata_only(spec, tr("已保存应用名称", "App name saved"), cx);
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-edit-meta-dlg",
                    460.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.edit_app_id = None;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                    [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
                )
                .into_any_element(),
            );
        }

        if let Some(cfg_app_id) = self.dock.apps.log_cfg_app_id.clone() {
            let logd_st = &self.dock.apps.logd_status;
            let logd_active = logd_st.active;
            let cfg_spec = self
                .dock
                .apps
                .snap
                .apps
                .iter()
                .find_map(|r| r.spec.as_ref().filter(|s| s.id == cfg_app_id));
            let app_display_name = cfg_spec.map(|s| s.name.clone()).unwrap_or_else(|| cfg_app_id.clone());
            let total_rows = self.dock.apps.log_cfg_rows.len();
            let enabled_rows = self.dock.apps.log_cfg_rows.iter().filter(|r| r.enabled).count();
            let all_enabled = total_rows > 0 && enabled_rows == total_rows;
            let cur_max_mb = self.dock.apps.log_cfg_max_mb;
            let app_used = logd_st
                .app_bytes
                .get(&cfg_app_id)
                .copied()
                .unwrap_or(logd_st.disk_bytes);
            let global_mb = (logd_st.max_bytes / (1024 * 1024)) as u32;
            let global_limit_txt = if global_mb > 0 {
                apps::fmt_log_limit_mb(global_mb)
            } else {
                docker::fmt_bytes(logd_st.max_bytes)
            };
            let eff_limit_txt = if cur_max_mb > 0 {
                if is_en() { format!("Used {} / {} · Retain {}d", docker::fmt_bytes(app_used), apps::fmt_log_limit_mb(cur_max_mb), logd_st.retention_days) } else { format!("已用 {} / {} · 保留 {} 天", docker::fmt_bytes(app_used), apps::fmt_log_limit_mb(cur_max_mb), logd_st.retention_days) }
            } else {
                if is_en() { format!("Used {} · No per-app limit · Retain {}d", docker::fmt_bytes(app_used), logd_st.retention_days) } else { format!("已用 {} · 不单独限制 · 保留 {} 天", docker::fmt_bytes(app_used), logd_st.retention_days) }
            };

            let mut body = form_body();
            if !logd_active {
                body = body.child(
                    div()
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::accent_soft().opacity(0.65))
                        .border_1()
                        .border_color(c::accent().opacity(0.28))
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::secondary())
                        .child(tr("保存后将自动在服务器安装并启动 otter-logd（内存 < 15 MB，硬限 64 MB，零监听端口）。", "Saving will automatically install and start otter-logd on the server (< 15 MB RAM, 64 MB hard cap, zero listening ports).")),
                );
            }

            // 分区 1：存储配额（等宽 6 格分段条 + 当前已用/保留天数一览）
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("存储空间上限", "Storage Limit")))
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .child(eff_limit_txt),
                            ),
                    )
                    .child(
                        div()
                            .h(px(32.0))
                            .p(px(2.5))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.0))
                            .children(apps::LOG_MAX_MB_PRESETS.iter().enumerate().map(|(pi, &(mb, label))| {
                                let on = cur_max_mb == mb;
                                div()
                                    .id(("app-logcfg-limit", pi))
                                    .flex_1()
                                    .h_full()
                                    .rounded(px(t::RADIUS_XS))
                                    .bg(if on { c::seg_active() } else { c::bg().opacity(0.0) })
                                    .border_1()
                                    .border_color(if on { c::accent().opacity(0.55) } else { c::bg().opacity(0.0) })
                                    .cursor_pointer()
                                    .hover(|s| if on { s } else { s.bg(c::hover()) })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(MONO)
                                    .text_size(px(11.0))
                                    .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                    .text_color(if on { c::text() } else { c::muted() })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dock.apps.log_cfg_max_mb = mb;
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::ghost())
                            .child(if is_en() { format!("When set to Unlimited, only the global server cap ({global_limit_txt}) and retention days apply; oldest blocks are evicted when exceeded.") } else { format!("选「不限」时仅受服务器总上限（{global_limit_txt}）与保留天数兜底；超出后自动淘汰最旧日志块。") }),
                    ),
            );

            // 分区 2：服务采集规则（紧凑一体化列表，每个服务单行控制开关 + 采集模式）
            let mut svc_section = div()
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
                                .child(div().text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(tr("服务采集", "Service Collection")))
                                .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("{enabled_rows}/{total_rows}"))),
                        )
                        .when(total_rows > 1, |d| {
                            d.child(
                                div()
                                    .id("app-logcfg-toggle-all")
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(t::RADIUS_XS))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c::hover()).text_color(c::text()))
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(c::muted())
                                    .child(if all_enabled { tr("全部关闭", "Disable All") } else { tr("全部开启", "Enable All") })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let target = !all_enabled;
                                        for r in &mut this.dock.apps.log_cfg_rows {
                                            r.enabled = target;
                                        }
                                        this.dock.apps.log_cfg_err = None;
                                        cx.notify();
                                    })),
                            )
                        }),
                );

            let mut rows_box = div()
                .id("app-logcfg-scroll")
                .max_h(px(320.0))
                .overflow_y_scroll()
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::border())
                .bg(c::field().opacity(0.65))
                .flex()
                .flex_col();
            for (ri, row) in self.dock.apps.log_cfg_rows.iter().enumerate() {
                let sname = row.service_name.clone();
                let en = row.enabled;
                let mf = row.mode_file;
                let badge_col = cfg_spec.map(|s| svc_badge_color(s, &sname)).unwrap_or_else(c::accent);
                let mut item = div()
                    .px(px(12.0))
                    .py(px(9.0))
                    .when(ri > 0, |d| d.border_t_1().border_color(c::line()))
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
                                    .id(("app-logcfg-en", ri))
                                    .flex_1()
                                    .min_w_0()
                                    .cursor_pointer()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(r) = this.dock.apps.log_cfg_rows.get_mut(ri) {
                                            r.enabled = !r.enabled;
                                        }
                                        this.dock.apps.log_cfg_err = None;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(px(15.0))
                                            .flex_shrink_0()
                                            .rounded(px(4.0))
                                            .border_1()
                                            .border_color(if en { c::accent() } else { c::border_strong() })
                                            .bg(if en { c::accent() } else { c::dialog() })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(en, |d| d.child(icon(IconName::Check, 10.5, rgb(0xFFFFFF)))),
                                    )
                                    .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(if en { badge_col } else { c::ghost().opacity(0.45) }))
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_CONTROL))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if en { c::text() } else { c::muted() })
                                            .child(sname),
                                    ),
                            )
                            .child(if en {
                                div()
                                    .h(px(26.0))
                                    .p(px(2.0))
                                    .flex_shrink_0()
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(c::dialog())
                                    .border_1()
                                    .border_color(c::border())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .id(("app-logcfg-m-std", ri))
                                            .h_full()
                                            .px(px(9.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(if !mf { c::seg_active() } else { c::bg().opacity(0.0) })
                                            .cursor_pointer()
                                            .hover(|s| if !mf { s } else { s.bg(c::hover()) })
                                            .flex()
                                            .items_center()
                                            .text_size(px(11.0))
                                            .font_weight(if !mf { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                            .text_color(if !mf { c::text() } else { c::muted() })
                                            .child(tr("容器日志", "Container Logs"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(r) = this.dock.apps.log_cfg_rows.get_mut(ri) {
                                                    r.mode_file = false;
                                                }
                                                this.dock.apps.log_cfg_err = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        div()
                                            .id(("app-logcfg-m-file", ri))
                                            .h_full()
                                            .px(px(9.0))
                                            .rounded(px(t::RADIUS_XS))
                                            .bg(if mf { c::seg_active() } else { c::bg().opacity(0.0) })
                                            .cursor_pointer()
                                            .hover(|s| if mf { s } else { s.bg(c::hover()) })
                                            .flex()
                                            .items_center()
                                            .text_size(px(11.0))
                                            .font_weight(if mf { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                            .text_color(if mf { c::text() } else { c::muted() })
                                            .child(tr("指定目录", "Custom Path"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(r) = this.dock.apps.log_cfg_rows.get_mut(ri) {
                                                    r.mode_file = true;
                                                }
                                                this.dock.apps.log_cfg_err = None;
                                                cx.notify();
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .flex_shrink_0()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(t::RADIUS_XS))
                                    .text_size(px(11.0))
                                    .text_color(c::ghost())
                                    .child(tr("已关闭", "Off"))
                                    .into_any_element()
                            }),
                    );
                if en && mf {
                    item = item.child(
                        div()
                            .pl(px(23.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(div().text_size(px(10.5)).text_color(c::ghost()).child(tr("容器内日志目录或文件路径（每行一条）", "Container log directory or file paths (one per line)")))
                            .child(
                                div()
                                    .rounded(px(t::RADIUS_SM))
                                    .border_1()
                                    .border_color(c::field_border())
                                    .bg(c::dialog())
                                    .overflow_hidden()
                                    .child(Textarea::new(&row.paths_in).font_family(MONO).text_size(px(11.5))),
                            ),
                    );
                }
                rows_box = rows_box.child(item);
            }
            svc_section = svc_section.child(rows_box);
            body = body.child(svc_section);

            let head = form_head(
                if is_en() { format!("Log Aggregation Settings · {app_display_name}") } else { format!("日志聚合设置 · {app_display_name}") },
                tr("保存后即时生效，不重启运行中的容器", "Takes effect immediately without restarting running containers"),
                cx.listener(|this, _, _, cx| {
                    this.dock.apps.log_cfg_app_id = None;
                    cx.notify();
                }),
            );
            let err = self.dock.apps.log_cfg_err.clone().map(|e| (e.into(), c::danger()));
            let cancel = crate::node_form::ctl_btn("app-logcfg-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.log_cfg_app_id = None;
                cx.notify();
            }));
            let save_aid = cfg_app_id.clone();
            let ok_txt = if !logd_active { tr("开启并保存", "Enable & Save") } else { tr("保存配置", "Save Config") };
            let ok = pri_btn("app-logcfg-ok", ok_txt, self.dock.apps.busy.is_none(), None).on_click(cx.listener(move |this, _, _, cx| {
                let mut per_svc: Vec<(String, apps::AppLogCollect)> = Vec::new();
                let mut any_on = false;
                for r in &this.dock.apps.log_cfg_rows {
                    let lc = if !r.enabled {
                        apps::AppLogCollect {
                            capture_stdout: false,
                            file_paths: Vec::new(),
                        }
                    } else if r.mode_file {
                        let paths: Vec<String> = r
                            .paths_in
                            .read(cx)
                            .value()
                            .lines()
                            .map(|l| l.trim().to_string())
                            .filter(|l| !l.is_empty() && !l.starts_with('#'))
                            .collect();
                        if paths.is_empty() {
                            this.dock.apps.log_cfg_err = Some(if is_en() { format!("Service \"{}\" uses custom directory mode; please enter at least one path", r.service_name) } else { format!("服务「{}」选择了指定目录模式，请填写至少一条路径", r.service_name) });
                            cx.notify();
                            return;
                        }
                        any_on = true;
                        apps::AppLogCollect {
                            capture_stdout: false,
                            file_paths: paths,
                        }
                    } else {
                        any_on = true;
                        apps::AppLogCollect {
                            capture_stdout: true,
                            file_paths: Vec::new(),
                        }
                    };
                    per_svc.push((r.service_name.clone(), lc));
                }
                let Some(mut spec) = this
                    .dock
                    .apps
                    .snap
                    .apps
                    .iter()
                    .find_map(|r| r.spec.as_ref().filter(|s| s.id == save_aid).cloned())
                else {
                    this.dock.apps.log_cfg_err = Some(tr("原应用不存在或已被删除", "Original app does not exist or has been deleted").into());
                    cx.notify();
                    return;
                };
                let mut changed = false;
                let want_max_mb = this.dock.apps.log_cfg_max_mb;
                if spec.log_max_mb != want_max_mb {
                    spec.log_max_mb = want_max_mb;
                    changed = true;
                }
                for s in &mut spec.services {
                    if let Some((_, lc)) = per_svc.iter().find(|(n, _)| n == &s.name)
                        && s.log_collect != *lc
                    {
                        s.log_collect = lc.clone();
                        changed = true;
                    }
                }
                this.dock.apps.log_cfg_app_id = None;
                if any_on && !this.dock.apps.logd_status.active {
                    this.apps_logd_install(cx);
                }
                if changed {
                    this.apps_save_metadata_only(spec, tr("已保存日志聚合配置", "Log aggregation config saved"), cx);
                } else {
                    cx.notify();
                }
            }));
            let foot = form_foot(err, [cancel.into_any_element(), ok.into_any_element()]);
            out.push(
                crate::ui::modal(
                    "app-log-cfg-dlg",
                    520.0,
                    cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.dock.apps.log_cfg_app_id = None;
                            cx.stop_propagation();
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
                body = body.child(div().text_size(px(t::TYPE_CAPTION)).text_color(c::accent()).child(tr("本次部署将同步写入 OpenResty 站点配置并执行 nginx -t 校验（失败自动回滚）", "This deploy will update OpenResty site configs and validate with nginx -t (auto-rollback on failure)")));
            }
            let fp = self.dock.apps.force_pull_once;
            body = body.child(
                div()
                    .pt(px(4.0))
                    .child(
                        form_check(
                            "app-rev-force-pull",
                            fp,
                            tr("本次同时拉取最新镜像", "Pull latest image for this deploy"),
                            tr("部署前对所有服务执行 docker pull，不修改已保存的拉取策略", "Runs docker pull for all services before deploy without changing saved pull policy"),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dock.apps.force_pull_once = !this.dock.apps.force_pull_once;
                            cx.notify();
                        })),
                    ),
            );
            let head = form_head(tr("审阅变更计划", "Review Change Plan"), tr("确认以下更改后将原子写入服务器并执行部署", "Confirm changes below to write atomically to server and deploy"), cx.listener(|this, _, _, cx| {
                this.dock.apps.review_open = false;
                cx.notify();
            }));
            let cancel = crate::node_form::ctl_btn("app-rev-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.apps.review_open = false;
                cx.notify();
            }));
            let ok = pri_btn("app-rev-ok", tr("确认并部署", "Confirm & Deploy"), self.dock.apps.busy.is_none(), None).on_click(cx.listener(move |this, _, _, cx| {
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
                tr("从现有服务迁入", "Import Existing Service"),
                tr("单次迁入 1 个业务服务，保留外部网络并自动归并同端口域名与证书", "Import one service at a time, preserving external networks and merging domains & certs"),
            )
        } else {
            (
                tr("核对配置并迁入", "Review & Import"),
                tr("确认端口、网络、域名与切流策略；旧容器仅停止不删除，失败自动回滚", "Verify ports, networks, domains, and cutover strategy; old container is stopped (not deleted) and auto-restored on failure"),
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
                            .child(step_pill("1", tr("选择服务", "Select Service"), a.import_step == 0, a.import_step > 0))
                            .child(icon(IconName::ChevronRight, 10.0, c::muted()))
                            .child(step_pill("2", tr("核对迁入", "Review Import"), a.import_step == 1, false)),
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
                            .child(tr("OpenResty 尚未接入 otter-edge 边缘网络，请先关闭此弹窗并在应用页顶部完成一键平滑迁移后再执行迁入。", "OpenResty is not yet on the otter-edge network. Close this dialog and run One-Click Migration at the top of the Apps page first.")),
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
                                .child(tr("正在扫描服务器上的运行中业务容器与站点配置…", "Scanning running containers and site configs…")),
                        ),
                );
            } else if a.import_candidates.is_empty() {
                body = body.child(
                    div().py(px(28.0)).child(
                        crate::ui::empty(IconName::Box, tr("未发现可迁入的业务容器", "No importable service containers found"))
                            .desc(tr("已自动排除 Otter 受管应用、OpenResty、Watchtower 及常见数据库/缓存组件", "Excludes Otter-managed apps, OpenResty, Watchtower, and common DB/cache containers")),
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
                                .child(if is_en() { format!("Found {} importable running services", a.import_candidates.len()) } else { format!("发现 {} 个可迁入的运行中业务服务", a.import_candidates.len()) }),
                        )
                        .child(
                            div()
                                .text_size(px(t::TYPE_MICRO))
                                .text_color(c::muted())
                                .child(tr("点击任意服务进入配置核对", "Click any service to review configuration")),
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
                        tr("无 HTTP 端口", "No HTTP port").into()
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
                                .child(if is_en() { format!("Net {}", cand.extra_networks.join(", ")) } else { format!("网络 {}", cand.extra_networks.join(", ")) }),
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
                                            if is_en() { format!("{} writable mounts", cand.mounts.len()) } else { format!("{} 个可写挂载", cand.mounts.len()) }
                                        } else {
                                            if is_en() { format!("{} read-only mounts", cand.mounts.len()) } else { format!("{} 个只读挂载", cand.mounts.len()) }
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
                            .child(tr("停旧启新", "Stop-Old-First"))
                    } else {
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(c::online_soft())
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::online())
                            .child(tr("支持零中断", "Zero-Downtime Ready"))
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
                                    .child(tr("迁入", "Import"))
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
                            .child(if is_en() {
                                format!(
                                    "Detected {} env vars. They will be extracted directly on the server into a 0600 secret file without transmitting plaintext to the client; host port mapping is removed by default (host_port=0).",
                                    cand.env_keys.len()
                                )
                            } else {
                                format!(
                                    "已识别 {} 个环境变量，迁入时将在服务器本地直接提取写入 0600 机密文件，不经客户端回传明文；宿主机端口映射已默认移除（host_port=0）。",
                                    cand.env_keys.len()
                                )
                            }),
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
                    form_field(tr("应用标识", "App ID")).required().hint(tr("/opt/otter/apps/<标识>", "/opt/otter/apps/<id>")).child(text_field(id_i).mono(true)),
                    form_field(tr("应用名称", "App Name")).required().hint(tr("界面展示名称", "Display name in UI")).child(text_field(name_i)),
                ));
            }
            if let (Some(svc_i), Some(port_i)) = (&a.import_svc_in, &a.import_port_in) {
                body = body.child(form_pair(
                    form_field(tr("服务名称", "Service Name")).required().hint(tr("应用内服务标识", "Service identifier within app")).child(text_field(svc_i).mono(true)),
                    form_field(tr("容器端口", "Container Port")).required().hint(tr("容器内监听端口", "Port listened inside container")).child(text_field(port_i).mono(true)),
                ));
            }
            if let Some(hc_i) = &a.import_hc_path_in {
                let hc_hint = match svc.map(|s| s.health.kind) {
                    Some(HealthKind::Cmd) => tr("原容器已配置命令探针；如需改为 HTTP 探测可填写路径（如 /health）", "Original container has a CMD probe; enter a path (e.g. /health) to switch to HTTP probe"),
                    Some(HealthKind::Tcp) => tr("原容器已配置 TCP 探针；如需改为 HTTP 探测可填写路径", "Original container has a TCP probe; enter a path to switch to HTTP probe"),
                    _ => tr("填写 HTTP 路径（如 /health）用于就绪探针，留空则不新增 HTTP 探针", "Enter HTTP path (e.g. /health) for readiness probe; leave blank to skip"),
                };
                body = body.child(form_field(tr("健康检查路径", "Health Check Path")).hint(hc_hint).child(text_field(hc_i).mono(true)));
            }

            // 外部网络标签
            let extra_nets = svc.map(|s| s.extra_networks.clone()).unwrap_or_default();
            let mut nets_row = div().flex().flex_row().flex_wrap().items_center().gap(px(6.0));
            if extra_nets.is_empty() {
                nets_row = nets_row.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child(tr("无外部网络（仅接入 otter-edge 与应用内网）", "No external networks (otter-edge & app network only)")),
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
                form_field(tr("保留的外部 Docker 网络", "Preserved External Docker Networks"))
                    .hint(tr("用于直连现有数据库/缓存（PostgreSQL / Redis 等），点击 × 可移除", "Connect directly to existing databases/caches (PostgreSQL / Redis, etc.); click × to remove"))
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
                        .child(tr("无存储挂载（纯无状态服务，支持零中断蓝绿升级）", "No storage mounts (stateless, supports zero-downtime upgrades)")),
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
                form_field(tr("存储挂载卷", "Storage Volumes"))
                    .hint(tr("点击 RO/RW 可切换只读状态，或点击 × 移除不再需要的挂载（如日志目录）", "Click RO/RW to toggle read-only, or × to remove unwanted mounts (e.g. log dirs)"))
                    .child(mnts_col),
            );

            // 归并后的多域名与证书清单
            let mut dom_col = div().flex().flex_col().gap(px(6.0));
            if cand.domains.is_empty() {
                dom_col = dom_col.child(
                    div()
                        .text_size(px(t::TYPE_CAPTION))
                        .text_color(c::ghost())
                        .child(tr("未匹配到现有 OpenResty 站点域名（迁入后可在应用详情中随时绑定域名）", "No matching OpenResty site domains found (you can bind domains anytime in App Details)")),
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
                                                tr("仅 HTTP", "HTTP Only").to_string()
                                            } else {
                                                if is_en() { format!("Cert: {}", d.cert) } else { format!("证书: {}", d.cert) }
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
                                                .child(tr("强制 HTTPS", "Force HTTPS")),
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
                                                .child(tr("含自定义指令", "Custom directives")),
                                        )
                                    }),
                            ),
                    );
                }
            }
            body = body.child(form_field(tr("归并后的域名与证书", "Merged Domains & Certificates")).child(dom_col));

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
                    form_field(tr("将被归档接管的旧站点配置", "Legacy Site Configs to Archive"))
                        .hint(tr("切流时将移至 /opt/otter/websites/conf/conf.d.migrated-app-<id>/ 备份，失败自动还原", "Backed up to /opt/otter/websites/conf/conf.d.migrated-app-<id>/ on cutover; auto-restored on failure"))
                        .child(conf_row),
                );
            }

            // 切流模式与升级策略
            let au_enabled = svc.is_some_and(|s| s.auto_update.enabled);
            let zd_enabled = svc.is_some_and(|s| s.auto_update.zero_downtime);
            let mut strat_col = div().flex().flex_col().gap(px(10.0));
            strat_col = strat_col.child(
                form_check(
                    "app-imp-stop-first",
                    plan.stop_old_first,
                    tr("先停旧容器再启新容器（适合有状态/可写卷）", "Stop old container before starting new one (for stateful / writable volumes)"),
                    if has_rw {
                        tr("检测到可写存储卷，强烈建议保持开启以避免双容器同时写入锁冲突", "Writable volume detected; strongly recommended to prevent concurrent write lock conflicts")
                    } else {
                        tr("取消勾选则先启动新容器并等待就绪后再切流并停止旧容器（零中断热切换）", "Uncheck to start new container until ready, then switch traffic and stop old container (zero-downtime)")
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
                    tr("开启镜像自动更新", "Enable Image Auto-Update"),
                    tr("由服务器统一每分钟调度器按下方频率独立检查（替代 Watchtower）", "Checked independently on the schedule below by the server's per-minute scheduler (replaces Watchtower)"),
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
                    crate::ui::MenuItem::new(tr("每天定时", "Daily at time")),
                    crate::ui::MenuItem::new(tr("每 N 小时", "Every N hours")),
                    crate::ui::MenuItem::new(tr("每 N 分钟", "Every N minutes")),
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
                    1 => tr("每隔多少小时，例如 6", "Every N hours, e.g. 6"),
                    2 => tr("每隔多少分钟，例如 30", "Every N minutes, e.g. 30"),
                    _ => tr("每天检查时刻，例如 03:00", "Daily check time, e.g. 03:00"),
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
                        form_field(tr("更新频率", "Check Frequency")).child(au_sel),
                        form_field(tr("时间 / 间隔", "Time / Interval")).hint(val_hint).child(text_field(vi).mono(true)),
                    ));
                }
                au_box = au_box.child(
                    form_check(
                        "app-imp-au-prune",
                        prune_old,
                        tr("更新后自动清理旧镜像", "Auto-prune old images after update"),
                        tr("释放不再被引用的旧版本镜像层", "Reclaim unused old image layers"),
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
            let zd_el = form_check(
                "app-imp-zd",
                zd_enabled,
                tr("开启零中断蓝绿升级（zero_downtime）", "Enable Zero-Downtime Blue/Green Upgrade (zero_downtime)"),
                if has_rw {
                    tr("警告：当前服务存在可写存储挂载，零中断切换期间新旧副本会短暂并行写入；若含 SQLite 等独占锁文件请谨慎开启", "Warning: writable mount attached. New and old replicas briefly write in parallel during zero-downtime switch; use caution with exclusive locks like SQLite")
                } else {
                    tr("升级时先启新副本就绪后再切流下线旧副本，避免服务中断", "Starts new replicas until ready before switching traffic and stopping old ones")
                },
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(s) = this
                    .dock
                    .apps
                    .import_plan
                    .as_mut()
                    .and_then(|p| p.spec.services.first_mut())
                {
                    s.auto_update.zero_downtime = !s.auto_update.zero_downtime;
                    cx.notify();
                }
            }));
            strat_col = strat_col.child(zd_el);
            body = body.child(form_field(tr("切流与升级策略", "Cutover & Upgrade Strategy")).child(strat_col));
        }

        scroll = scroll.child(body);

        let foot_msg = if let Some(e) = &a.import_err {
            Some((e.clone().into(), c::danger()))
        } else if running {
            Some((tr("正在服务器执行迁入与切流，请稍候…", "Importing and cutting over traffic on server…").into(), c::accent()))
        } else {
            None
        };

        let mut foot_btns: Vec<AnyElement> = Vec::new();
        if a.import_step == 0 {
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-rescan", None, tr("重新扫描", "Rescan"), 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.dock.apps.import_scanning {
                            this.apps_start_import_scan(cx);
                        }
                    }))
                    .into_any_element(),
            );
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-cancel", None, tr("取消", "Cancel"), 34.0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.dock.apps.import_open = false;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        } else {
            foot_btns.push(
                crate::node_form::ctl_btn("app-imp-back", None, tr("上一步", "Back"), 34.0)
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
                crate::node_form::ctl_btn("app-imp-cancel2", None, tr("取消", "Cancel"), 34.0)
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
                    if running { tr("迁入中…", "Importing…") } else { tr("确认并迁入", "Confirm & Import") },
                    can_submit,
                    running.then(|| tr("迁入中…", "Importing…").into()),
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
            let g = GlassStyle::CONTROL.resolved();
            s.bg(crate::ui::glass_fill(g.hover_top, g.hover_bottom)).border_color(rgba(g.hover_border)).text_color(c::text())
        })
        .text_size(px(t::TYPE_CAPTION))
        .text_color(c::secondary())
        .child(icon(ic, 11.5, c::muted()))
        .child(label)
}

struct GlobalLogLine {
    ts_ms: Option<i64>,
    svc: String,
    msg: String,
}

/// 实时日志与历史归档共用的来源徽章配色：业务服务与网站域名分别使用区分色板。
fn svc_badge_color(spec: &AppSpec, name: &str) -> Rgba {
    let svc_palette = [
        c::accent(),
        c::online(),
        c::warn(),
        rgb(0xc084fc),
        rgb(0xfb7185),
    ];
    if let Some(idx) = spec.services.iter().position(|s| s.name == name) {
        return svc_palette[idx % svc_palette.len()];
    }
    // 网站域名色板（清冷青蓝系，与业务服务视觉区分，且不同域名各自区分）
    let dom_palette = [
        rgb(0x38bdf8),
        rgb(0x2dd4bf),
        rgb(0x60a5fa),
        rgb(0x22d3ee),
        rgb(0x818cf8),
    ];
    let mut dom_idx = None;
    let mut seen = 0usize;
    for s in &spec.services {
        for dm in &s.domains {
            let h = dm.host.trim();
            if !h.is_empty() {
                if h == name {
                    dom_idx = Some(seen);
                    break;
                }
                seen += 1;
            }
        }
        if dom_idx.is_some() {
            break;
        }
    }
    let idx = dom_idx.unwrap_or_else(|| name.bytes().fold(0usize, |a, b| a.wrapping_add(b as usize)));
    dom_palette[idx % dom_palette.len()]
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// 解析 Docker RFC3339 时间戳（如 `2026-12-12T13:50:12.123456Z` 或带 `+08:00`）为 UTC 毫秒。
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    if s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    let mut rest = &s[19..];
    let mut ms: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits: String = after_dot.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let mut pad = digits;
            pad.truncate(3);
            while pad.len() < 3 {
                pad.push('0');
            }
            ms = pad.parse().unwrap_or(0);
        }
        rest = after_dot.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let tz_offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.len() >= 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let th: i64 = rest.get(1..3)?.parse().ok()?;
        let tm: i64 = rest.get(4..6)?.parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - tz_offset_secs;
    Some(secs * 1000 + ms)
}

/// 解析 Nginx access.log 中的 `[12/Dec/2026:13:50:12 +0000]` 时间戳，返回 (UTC毫秒, 去掉时间段后的消息)。
fn parse_nginx_access_line(raw: &str) -> (Option<i64>, String) {
    let Some(lb) = raw.find('[') else {
        return (None, raw.to_string());
    };
    let Some(rb_rel) = raw[lb + 1..].find(']') else {
        return (None, raw.to_string());
    };
    let rb = lb + 1 + rb_rel;
    let tok = &raw[lb + 1..rb];
    let ts_ms = (|| -> Option<i64> {
        // 12/Dec/2026:13:50:12 +0000
        let (dt, tz) = tok.split_once(' ')?;
        let (date_part, time_part) = dt.split_once(':')?;
        let mut dp = date_part.split('/');
        let d: u32 = dp.next()?.parse().ok()?;
        let mo: u32 = match dp.next()? {
            "Jan" => 1, "Feb" => 2, "Mar" => 3, "Apr" => 4, "May" => 5, "Jun" => 6,
            "Jul" => 7, "Aug" => 8, "Sep" => 9, "Oct" => 10, "Nov" => 11, "Dec" => 12,
            _ => return None,
        };
        let y: i64 = dp.next()?.parse().ok()?;
        let mut tp = time_part.split(':');
        let h: i64 = tp.next()?.parse().ok()?;
        let mi: i64 = tp.next()?.parse().ok()?;
        let se: i64 = tp.next()?.parse().ok()?;
        let tz_secs: i64 = if tz.len() == 5 && (tz.starts_with('+') || tz.starts_with('-')) {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            let th: i64 = tz.get(1..3)?.parse().ok()?;
            let tm: i64 = tz.get(3..5)?.parse().ok()?;
            sign * (th * 3600 + tm * 60)
        } else {
            0
        };
        Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - tz_secs) * 1000)
    })();
    if ts_ms.is_some() {
        let before = raw[..lb].trim_end().trim_end_matches(" - -").trim_end();
        let after = raw[rb + 1..].trim_start();
        let clean = if before.is_empty() {
            after.to_string()
        } else {
            format!("{before} {after}")
        };
        (ts_ms, clean)
    } else {
        (None, raw.to_string())
    }
}

/// 解析 Nginx error.log 开头的 `2026/12/12 13:50:12 ` 时间戳（默认按 UTC），返回 (UTC毫秒, 剩余消息)。
fn parse_nginx_error_line(raw: &str) -> (Option<i64>, String) {
    if raw.len() >= 19 {
        let b = raw.as_bytes();
        if b[4] == b'/' && b[7] == b'/' && b[10] == b' ' && b[13] == b':' && b[16] == b':' {
            let parsed = (|| -> Option<i64> {
                let y: i64 = raw.get(0..4)?.parse().ok()?;
                let mo: u32 = raw.get(5..7)?.parse().ok()?;
                let d: u32 = raw.get(8..10)?.parse().ok()?;
                let h: i64 = raw.get(11..13)?.parse().ok()?;
                let mi: i64 = raw.get(14..16)?.parse().ok()?;
                let se: i64 = raw.get(17..19)?.parse().ok()?;
                Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se) * 1000)
            })();
            if let Some(ms) = parsed {
                return (Some(ms), raw[19..].trim_start().to_string());
            }
        }
    }
    (None, raw.to_string())
}

/// 解析 `apps_fetch_all_logs` 返回的分段输出，按 UTC 毫秒稳定排序，保留最新 600 行。
fn parse_global_log_output(raw: &str) -> Vec<GlobalLogLine> {
    enum Section {
        Svc(String),
        Web { host: String, is_err: bool },
    }
    let mut cur: Option<Section> = None;
    let mut last_ts: Option<i64> = None;
    let mut items: Vec<(i64, usize, GlobalLogLine)> = Vec::new();
    for (seq, line) in raw.lines().enumerate() {
        if let Some(rest) = line.strip_prefix("@@SVC\t") {
            cur = Some(Section::Svc(rest.trim().to_string()));
            last_ts = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("@@WEB\t") {
            let mut sp = rest.splitn(2, '\t');
            let host = sp.next().unwrap_or("").trim().to_string();
            let is_err = sp.next().unwrap_or("").trim() == "error";
            cur = Some(Section::Web { host, is_err });
            last_ts = None;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        match &cur {
            Some(Section::Svc(sname)) => {
                let (ts_ms, msg) = if let Some((tok, rest)) = line.split_once(' ')
                    && let Some(ms) = parse_rfc3339_ms(tok)
                {
                    last_ts = Some(ms);
                    (Some(ms), rest.to_string())
                } else {
                    (last_ts, line.to_string())
                };
                items.push((ts_ms.unwrap_or(0), seq, GlobalLogLine { ts_ms, svc: sname.clone(), msg }));
            }
            Some(Section::Web { host, is_err }) => {
                let (ts_ms, clean) = if *is_err {
                    parse_nginx_error_line(line)
                } else {
                    parse_nginx_access_line(line)
                };
                let effective_ts = ts_ms.or(last_ts);
                if ts_ms.is_some() {
                    last_ts = ts_ms;
                }
                let msg = if *is_err {
                    format!("[error] {clean}")
                } else {
                    clean
                };
                items.push((
                    effective_ts.unwrap_or(0),
                    seq,
                    GlobalLogLine {
                        ts_ms: effective_ts,
                        svc: host.clone(),
                        msg,
                    },
                ));
            }
            None => {
                items.push((
                    0,
                    seq,
                    GlobalLogLine {
                        ts_ms: None,
                        svc: tr("日志", "Logs").to_string(),
                        msg: line.to_string(),
                    },
                ));
            }
        }
    }
    items.sort_by_key(|(ts, seq, _)| (*ts, *seq));
    let keep_from = items.len().saturating_sub(600);
    items.into_iter().skip(keep_from).map(|(_, _, l)| l).collect()
}

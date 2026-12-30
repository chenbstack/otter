//! 单机「应用（App）」模型、Docker Compose 与 OpenResty 边缘网络(`otter-edge`)联动纯逻辑。
//!
//! 设计要点（参考 zeabur-oss/zeabur，适配 Otter 单机无常驻架构）：
//! - 以服务器 `/opt/otter/apps/<app-id>/app.json` 为唯一事实源（决策 0002 / 0012）；
//! - 每个应用拥有专属内部网络 `otter-app-<id>`，对外暴露域名的服务额外接入共享网络 `otter-edge`；
//! - 多副本（`replicas > 1`）不绑定宿主机端口，由 `otter-openresty` 通过 Docker 内置 DNS `127.0.0.11`
//!   一跳直达 `otter-app-<id>-<svc>:<port>`，扩缩容与副本重启零 reload 自愈；
//! - 域名配置写入 `/opt/otter/websites/conf/conf.d/app-<id>-<svc>.conf`，证书直接引用
//!   `/opt/otter/websites/certs/` 并跟随网站模块自动续期；外部接管 Nginx 不支持多副本路由。

use serde_json::{Value, json};

use crate::srvdata;
use crate::sysops::quote;

/// 单个应用内最多允许的副本数上限（单机安全边界）
pub const MAX_REPLICAS: u32 = 16;

/// `otter-openresty` 对应用多副本边缘路由的就绪状态
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EdgeStatus {
    /// 自装 `otter-openresty` 已接入 `otter-edge` 网络，可直接一跳直达多副本
    Ready { container: String, http_port: u16, https_port: u16 },
    /// 自装 `otter-openresty` 仍为旧版 `host` 网络，可一键平滑迁移到 `otter-edge`
    NeedsMigration { container: String, project: String, http_port: u16, https_port: u16 },
    /// 外部接管的 Nginx（如 1Panel/宝塔），明确不支持应用自动路由
    ExternalUnsupported { container: String },
    /// 服务器尚未安装 OpenResty
    Missing,
}

impl Default for EdgeStatus {
    fn default() -> Self {
        Self::Missing
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppProxyRoute {
    pub path: String,
    /// 转发到本应用内的目标服务名（空表示使用 `target_url` 自定义上游）
    pub target_service: String,
    /// 自定义上游地址（如 `http://host.docker.internal:9000`）
    pub target_url: String,
    /// 是否在转发时剥离路径前缀（如 `/api/foo` → `/foo`）
    pub strip_prefix: bool,
}

impl AppProxyRoute {
    pub fn for_service(path: impl Into<String>, svc: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            target_service: svc.into(),
            target_url: String::new(),
            strip_prefix: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppDomain {
    pub host: String,
    /// 该域名下挂载的多条反向代理规则（默认含 `/` → 当前服务）
    pub routes: Vec<AppProxyRoute>,
    /// 引用的证书名（位于 `/opt/otter/websites/certs/<cert>`），空表示仅 HTTP
    pub cert: String,
    pub force_https: bool,
    /// 为 true 时部署前若证书不存在则自动经 `websites` 的 ACME 管线申请证书并纳入自动续期
    pub auto_cert: bool,
    /// 自动申请证书使用的 CA（`letsencrypt` | `zerossl`）
    pub acme_ca: String,
    /// 自动申请证书使用的 ACME 邮箱
    pub acme_email: String,
    /// 自动申请验证方式：空为 HTTP-01，非空为 `/opt/otter/websites/accounts/dns.json` 中的 DNS 账号 ID
    pub acme_dns: String,
    /// 可选：将本域名重定向到另一域名（如 `www.example.com` → `example.com`）
    pub redirect_to: String,
    /// true=301 永久重定向，false=302 临时重定向
    pub redirect_permanent: bool,
    /// 可选：HTTP Basic Auth 访问保护，格式 `user:password`
    pub basic_auth: String,
}

impl Default for AppDomain {
    fn default() -> Self {
        Self {
            host: String::new(),
            routes: Vec::new(),
            cert: String::new(),
            force_https: false,
            auto_cert: false,
            acme_ca: "letsencrypt".into(),
            acme_email: String::new(),
            acme_dns: String::new(),
            redirect_to: String::new(),
            redirect_permanent: true,
            basic_auth: String::new(),
        }
    }
}

impl AppDomain {
    /// 生效的证书目录名（手动指定优先；自动申请时按域名派生标准证书名）
    pub fn effective_cert(&self) -> String {
        if !self.cert.trim().is_empty() {
            self.cert.trim().to_string()
        } else if self.auto_cert && !self.host.trim().is_empty() {
            srvdata::name_of_domain(self.host.trim())
        } else {
            String::new()
        }
    }

    pub fn has_https(&self) -> bool {
        !self.effective_cert().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HealthKind {
    /// 不传健康检查参数，沿用镜像 Dockerfile 内置 HEALTHCHECK（未内置则按进程存活）
    #[default]
    None,
    /// 显式禁用健康检查（启动时传入 --no-healthcheck）
    Disabled,
    Http,
    Tcp,
    Cmd,
}

impl HealthKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Disabled => "disabled",
            Self::Http => "http",
            Self::Tcp => "tcp",
            Self::Cmd => "cmd",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "disabled" => Self::Disabled,
            "http" => Self::Http,
            "tcp" => Self::Tcp,
            "cmd" => Self::Cmd,
            _ => Self::None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "跟随镜像内置",
            Self::Disabled => "不启用",
            Self::Http => "HTTP GET",
            Self::Tcp => "TCP 端口",
            Self::Cmd => "自定义命令",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppHealth {
    pub kind: HealthKind,
    /// HTTP 路径（如 `/health`）或自定义命令
    pub target: String,
    /// 探测端口（0 表示自动沿用容器端口）
    pub port: u16,
    pub interval_secs: u32,
    pub timeout_secs: u32,
    pub retries: u32,
}

impl Default for AppHealth {
    fn default() -> Self {
        Self {
            kind: HealthKind::None,
            target: "/".into(),
            port: 0,
            interval_secs: 15,
            timeout_secs: 5,
            retries: 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppAutoUpdate {
    pub enabled: bool,
    pub schedule: crate::crontasks::UpdateSchedule,
    pub prune_old: bool,
    /// 单副本（replicas == 1 且未绑定宿主机端口）时先启动新副本，待健康/就绪后再切流量并停旧副本
    pub zero_downtime: bool,
    /// 标签追踪策略：`"exact"`（仅当前标签/浮动标签）、`"patch"`（补丁 1.2.x）、`"minor"`（次版本 1.x.x）、`"major"`（全部正式版 x.x.x）
    pub tag_policy: String,
}

impl Default for AppAutoUpdate {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: crate::crontasks::UpdateSchedule::default(),
            prune_old: true,
            zero_downtime: false,
            tag_policy: "exact".into(),
        }
    }
}

pub fn tag_policy_idx(p: &str) -> usize {
    match p.trim().to_ascii_lowercase().as_str() {
        "patch" => 1,
        "minor" => 2,
        "major" => 3,
        _ => 0,
    }
}

pub fn tag_policy_from_idx(idx: usize) -> &'static str {
    match idx {
        1 => "patch",
        2 => "minor",
        3 => "major",
        _ => "exact",
    }
}

pub fn tag_policy_label(p: &str) -> &'static str {
    match p.trim().to_ascii_lowercase().as_str() {
        "patch" => "补丁更新（Patch: 1.2.x）",
        "minor" => "次版本更新（Minor: 1.x.x）",
        "major" => "全部正式版（Major: x.x.x）",
        _ => "仅当前标签（浮动标签）",
    }
}

/// 根据当前填写的镜像名与标签策略生成实时预览说明，返回 `(提示文案, 是否警告)`
pub fn tag_policy_preview(image: &str, policy: &str) -> (String, bool) {
    let base = image.trim().split('@').next().unwrap_or("").trim();
    let tag = match (base.rfind('/'), base.rfind(':')) {
        (Some(sl), Some(cl)) if cl > sl => &base[cl + 1..],
        (None, Some(cl)) => &base[cl + 1..],
        _ => "latest",
    };
    let pol = policy.trim().to_ascii_lowercase();
    if pol == "exact" || pol.is_empty() {
        return (format!("当前标签 :{tag} → 仅在远端同名标签镜像 digest 变化时触发更新"), false);
    }
    let (prefix, rest) = if let Some(r) = tag.strip_prefix('v') {
        ("v", r)
    } else if let Some(r) = tag.strip_prefix('V') {
        ("V", r)
    } else {
        ("", tag)
    };
    let mut parts = rest.splitn(2, |c: char| !c.is_ascii_digit() && c != '.');
    let nums = parts.next().unwrap_or("");
    let suffix = &rest[nums.len()..];
    let segs: Vec<&str> = nums.split('.').filter(|s| !s.is_empty()).collect();
    let ok_ver = (segs.len() == 2 || segs.len() == 3)
        && segs.iter().all(|s| s.chars().all(|c| c.is_ascii_digit()))
        && (suffix.is_empty() || matches!(suffix.as_bytes()[0], b'-' | b'_' | b'.'));
    if !ok_ver {
        return (format!("当前标签 :{tag} 不是版本号格式（如 v1.2.3 / 1.2.3-alpine），将自动退回「仅当前标签」检查"), true);
    }
    let pattern = match pol.as_str() {
        "patch" => {
            if segs.len() == 3 {
                format!("{prefix}{}.{}.x{suffix}", segs[0], segs[1])
            } else {
                format!("{prefix}{}.x{suffix}", segs[0])
            }
        }
        "minor" => {
            if segs.len() == 3 {
                format!("{prefix}{}.x.x{suffix}", segs[0])
            } else {
                format!("{prefix}{}.x{suffix}", segs[0])
            }
        }
        _ => {
            if segs.len() == 3 {
                format!("{prefix}x.x.x{suffix}")
            } else {
                format!("{prefix}x.x{suffix}")
            }
        }
    };
    (format!("当前标签 :{tag} → 自动追踪 {pattern} 正式版（锁定同后缀，忽略 alpha/beta/rc，升级后同步回写配置）"), false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEnv {
    pub key: String,
    pub value: String,
    /// 为 true 时写入 `secrets/<svc>.env`（0600），不落盘到 `app.json` 明文，且读取时不回传明文
    pub secret: bool,
    /// 读取已有配置时标记服务器侧是否已保存该机密值（编辑留空表示保留原值）
    pub has_saved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppLogCollect {
    /// 是否由 `otter-logd` 采集容器 `stdout/stderr`（默认 true）
    pub capture_stdout: bool,
    /// 容器内额外采集的日志文件路径或 glob（如 `/data/logs/*.log`）
    pub file_paths: Vec<String>,
}

impl Default for AppLogCollect {
    fn default() -> Self {
        Self {
            capture_stdout: true,
            file_paths: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppService {
    pub name: String,
    pub image: String,
    pub replicas: u32,
    /// 容器内监听端口（0 表示后台 Worker，不暴露 HTTP 入口）
    pub container_port: u16,
    /// 可选宿主机映射端口（0 表示不映射；>0 时直接通过 `IP:host_port` 访问，仅支持单副本）
    pub host_port: u16,
    pub domains: Vec<AppDomain>,
    pub env: Vec<AppEnv>,
    pub mounts: Vec<AppMount>,
    pub cpu_limit: Option<f64>,
    pub memory_mb: Option<u64>,
    pub health: AppHealth,
    pub auto_update: AppAutoUpdate,
    /// 可选：覆盖/追加容器启动命令与参数（如 `node dist/server.js` 或 `--appendonly yes`）
    pub command: String,
    /// 重启策略：`unless-stopped` | `always` | `on-failure` | `no`
    pub restart_policy: String,
    /// 镜像拉取策略：`always`（每次部署前拉取最新）| `missing`（本地无镜像时拉取）
    pub pull_policy: String,
    /// 额外接入的已有 Docker 网络（例如连接已建好的数据库/Redis 网络）
    pub extra_networks: Vec<String>,
    /// 是否启用 IPv6 出网（额外接入 `otter-ipv6` 双栈网络，容器内可直接发起 IPv6 请求）
    pub ipv6: bool,
    /// 是否自动同步宿主机时区（挂载 `/etc/localtime:ro`）
    pub sync_timezone: bool,
    /// `otter-logd` 日志归档采集规则（stdout/stderr + 容器内文件）
    pub log_collect: AppLogCollect,
}

impl Default for AppService {
    fn default() -> Self {
        Self {
            name: "web".into(),
            image: "nginx:alpine".into(),
            replicas: 1,
            container_port: 80,
            host_port: 0,
            domains: Vec::new(),
            env: Vec::new(),
            mounts: Vec::new(),
            cpu_limit: None,
            memory_mb: None,
            health: AppHealth::default(),
            auto_update: AppAutoUpdate::default(),
            command: String::new(),
            restart_policy: "unless-stopped".into(),
            pull_policy: "missing".into(),
            extra_networks: Vec::new(),
            ipv6: false,
            sync_timezone: false,
            log_collect: AppLogCollect::default(),
        }
    }
}

/// 将用户输入的启动命令拆分为安全参数列表（支持单/双引号包裹，禁止换行）
pub fn split_shell_args(input: &str) -> Result<Vec<String>, String> {
    if input.contains(['\n', '\r']) {
        return Err("启动命令不能包含换行符".into());
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote_ch: Option<char> = None;
    let mut in_token = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote_ch {
            Some(q) => {
                if ch == q {
                    quote_ch = None;
                } else if q == '"' && ch == '\\' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote_ch = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                _ => {
                    in_token = true;
                    cur.push(ch);
                }
            },
        }
    }
    if quote_ch.is_some() {
        return Err("启动命令中存在未闭合的引号".into());
    }
    if in_token {
        args.push(cur);
    }
    Ok(args)
}

impl AppService {
    /// 在 `otter-edge` 网络中的稳定 DNS 别名
    pub fn edge_alias(&self, app_id: &str) -> String {
        format!("otter-app-{app_id}-{}", self.name)
    }

    pub fn has_public_domains(&self) -> bool {
        self.domains.iter().any(|d| !d.host.trim().is_empty())
    }

    /// 是否挂载了可写存储卷/目录（只读配置挂载不影响多实例并发）
    pub fn has_writable_mounts(&self) -> bool {
        self.mounts.iter().any(|m| !m.read_only && !m.source.trim().is_empty() && !m.target.trim().is_empty())
    }

    /// 当前服务是否满足单副本零中断升级条件（无宿主机端口映射；可写存储卷仅做风险警告，不做硬性拦截）
    pub fn can_zero_downtime(&self) -> bool {
        self.replicas == 1 && self.host_port == 0
    }

    /// 实际部署与自动更新时是否启用单副本蓝绿零中断切换
    pub fn effective_zero_downtime(&self) -> bool {
        self.auto_update.zero_downtime && self.can_zero_downtime()
    }
}

/// 应用级聚合日志磁盘空间上限预设档位（MB，`0` 表示不单独限制）
pub const LOG_MAX_MB_PRESETS: &[(u32, &str)] = &[
    (100, "100 MB"),
    (500, "500 MB"),
    (1024, "1 GB"),
    (2048, "2 GB"),
    (5120, "5 GB"),
    (0, "不限"),
];

pub fn fmt_log_limit_mb(mb: u32) -> String {
    if mb == 0 {
        "不限".into()
    } else if mb >= 1024 && mb % 1024 == 0 {
        format!("{} GB", mb / 1024)
    } else {
        format!("{mb} MB")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppSpec {
    pub id: String,
    pub name: String,
    pub revision: u32,
    pub updated_at: String,
    pub services: Vec<AppService>,
    /// 本应用聚合日志最大磁盘占用上限（MB，`0` 表示跟随全局默认上限）
    pub log_max_mb: u32,
}

impl AppSpec {
    /// 判断某服务是否需要接入 `otter-edge` 网络（自身绑定了域名，或被应用内任意域名的反代规则指向）
    pub fn service_needs_edge(&self, svc_name: &str) -> bool {
        self.services.iter().any(|s| {
            s.domains.iter().filter(|d| !d.host.trim().is_empty()).any(|d| {
                if d.routes.is_empty() {
                    s.name == svc_name
                } else {
                    d.routes.iter().any(|r| {
                        let t = r.target_service.trim();
                        if t.is_empty() && r.target_url.trim().is_empty() {
                            s.name == svc_name
                        } else {
                            t == svc_name
                        }
                    })
                }
            })
        })
    }
    pub fn new_default(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            revision: 1,
            updated_at: String::new(),
            services: vec![AppService::default()],
            log_max_mb: 0,
        }
    }

    pub fn compose_project(&self) -> String {
        format!("otter-app-{}", self.id)
    }

    pub fn dir(&self) -> String {
        format!("{}/{}", srvdata::APPS, self.id)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !srvdata::valid_name(&self.id) {
            return Err("应用标识只允许小写字母、数字、点、下划线和短横线，且不能以 . 或 - 开头".into());
        }
        if self.name.trim().is_empty() {
            return Err("应用名称不能为空".into());
        }
        if self.services.is_empty() {
            return Err("应用至少需要包含一个服务".into());
        }
        let mut seen = std::collections::HashSet::new();
        let mut seen_host_ports = std::collections::HashSet::new();
        for svc in &self.services {
            if !srvdata::valid_name(&svc.name) {
                return Err(format!("服务名「{}」不合法（仅允许小写字母、数字、._-）", svc.name));
            }
            if !seen.insert(svc.name.as_str()) {
                return Err(format!("服务名「{}」重复", svc.name));
            }
            if svc.image.trim().is_empty() {
                return Err(format!("服务「{}」的容器镜像不能为空", svc.name));
            }
            if svc.replicas > MAX_REPLICAS {
                return Err(format!("服务「{}」副本数不能超过 {MAX_REPLICAS}", svc.name));
            }
            if svc.replicas > 1 && svc.has_writable_mounts() {
                return Err(format!("服务「{}」挂载了可写存储卷，仅支持单副本（最多 1）；如需多副本请移除可写挂载或改为只读", svc.name));
            }
            if svc.host_port > 0 {
                if svc.container_port == 0 {
                    return Err(format!("服务「{}」配置了宿主机端口 {}，请先设置容器端口", svc.name, svc.host_port));
                }
                if svc.replicas > 1 {
                    return Err(format!("服务「{}」启用了 IP+端口访问（:{}），仅支持单副本；多副本请改用域名访问", svc.name, svc.host_port));
                }
                if !seen_host_ports.insert(svc.host_port) {
                    return Err(format!("应用内宿主机端口 {} 冲突", svc.host_port));
                }
            }
            if let Some(cpu) = svc.cpu_limit
                && cpu <= 0.0
            {
                return Err(format!("服务「{}」CPU 限制必须大于 0", svc.name));
            }
            if let Some(mem) = svc.memory_mb
                && mem < 16
            {
                return Err(format!("服务「{}」内存限制不能低于 16 MB", svc.name));
            }
            for m in &svc.mounts {
                if m.source.trim().is_empty() && m.target.trim().is_empty() {
                    continue;
                }
                normalize_mount(&m.source, &m.target, Some(&self.dir()))
                    .map_err(|e| format!("服务「{}」存储挂载不合法：{e}", svc.name))?;
            }
            for d in &svc.domains {
                let h = d.host.trim();
                if h.is_empty() {
                    continue;
                }
                if h.contains([' ', ';', '{', '}', '\n', '\r', '\'', '"']) {
                    return Err(format!("域名「{h}」包含非法字符"));
                }
                let redir = d.redirect_to.trim();
                if !redir.is_empty() {
                    if redir.contains([' ', ';', '{', '}', '\n', '\r', '\'', '"', '/']) {
                        return Err(format!("重定向目标域名「{redir}」包含非法字符"));
                    }
                    if redir.eq_ignore_ascii_case(h) {
                        return Err(format!("域名「{h}」不能重定向到自身"));
                    }
                } else if d.routes.is_empty() {
                    if svc.container_port == 0 {
                        return Err(format!("服务「{}」绑定了域名，请先设置容器端口", svc.name));
                    }
                } else {
                    let mut seen_paths = std::collections::HashSet::new();
                    for r in &d.routes {
                        let p = if r.path.trim().is_empty() { "/" } else { r.path.trim() };
                        if !p.starts_with('/') || p.contains([' ', ';', '{', '}', '\n', '\r']) {
                            return Err(format!("域名「{h}」的反代路径「{p}」不合法（需以 / 开头）"));
                        }
                        if !seen_paths.insert(p.to_string()) {
                            return Err(format!("域名「{h}」下存在重复的反代路径「{p}」"));
                        }
                        let ts = r.target_service.trim();
                        let tu = r.target_url.trim();
                        if !ts.is_empty() {
                            let Some(target) = self.services.iter().find(|s| s.name == ts) else {
                                return Err(format!("域名「{h}」路径「{p}」指向了不存在的服务「{ts}」"));
                            };
                            if target.container_port == 0 {
                                return Err(format!("反代目标服务「{ts}」未设置容器端口"));
                            }
                        } else if !tu.is_empty() {
                            if !(tu.starts_with("http://") || tu.starts_with("https://")) || tu.contains([' ', ';', '{', '}', '\n', '\r']) {
                                return Err(format!("自定义反代目标「{tu}」需以 http:// 或 https:// 开头"));
                            }
                        } else if svc.container_port == 0 {
                            return Err(format!("服务「{}」绑定了域名，请先设置容器端口", svc.name));
                        }
                    }
                }
                if !d.basic_auth.trim().is_empty() {
                    let ba = d.basic_auth.trim();
                    if ba.contains(['\n', '\r', '\'', '"', ';']) || !ba.contains(':') {
                        return Err(format!("域名「{h}」的访问认证格式应为 用户名:密码"));
                    }
                }
                if !d.cert.is_empty() && !srvdata::valid_name(&d.cert) {
                    return Err(format!("证书名「{}」不合法", d.cert));
                }
                if d.auto_cert {
                    let email = d.acme_email.trim();
                    if !email.contains('@') || email.contains(char::is_whitespace) || email.contains(['\'', '"', ';', '$', '`', '\\']) {
                        return Err(format!("域名「{h}」开启了自动申请证书，请填写有效的 ACME 邮箱"));
                    }
                    if h.starts_with("*.") && d.acme_dns.trim().is_empty() {
                        return Err(format!("泛域名「{h}」自动申请证书必须选择 DNS 验证账号"));
                    }
                }
            }
            if svc.health.kind == HealthKind::Cmd && svc.health.target.trim().is_empty() {
                return Err(format!("服务「{}」启用了自定义命令健康检查，但命令为空", svc.name));
            }
            if matches!(svc.health.kind, HealthKind::Http | HealthKind::Tcp)
                && svc.health.port == 0
                && svc.container_port == 0
            {
                return Err(format!("服务「{}」启用了健康检查，请填写探测端口或容器端口", svc.name));
            }
            if !svc.command.trim().is_empty() {
                split_shell_args(svc.command.trim())?;
            }
            if !matches!(svc.restart_policy.as_str(), "" | "unless-stopped" | "always" | "on-failure" | "no") {
                return Err(format!("服务「{}」的重启策略「{}」不受支持", svc.name, svc.restart_policy));
            }
            for net in &svc.extra_networks {
                let n = net.trim();
                if !n.is_empty() && n.contains([' ', ';', '{', '}', '\n', '\r', '\'', '"']) {
                    return Err(format!("额外网络名「{n}」包含非法字符"));
                }
            }
            for e in &svc.env {
                let k = e.key.trim();
                if k.is_empty() {
                    continue;
                }
                if !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("环境变量名「{k}」只允许字母、数字和下划线"));
                }
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> String {
        let svcs: Vec<Value> = self
            .services
            .iter()
            .map(|s| {
                let domains: Vec<Value> = s
                    .domains
                    .iter()
                    .filter(|d| !d.host.trim().is_empty())
                    .map(|d| {
                        let routes: Vec<Value> = if d.routes.is_empty() {
                            vec![json!({
                                "path": "/",
                                "target_service": s.name,
                                "target_url": "",
                                "strip_prefix": false,
                            })]
                        } else {
                            d.routes
                                .iter()
                                .map(|r| {
                                    json!({
                                        "path": if r.path.trim().is_empty() { "/" } else { r.path.trim() },
                                        "target_service": r.target_service.trim(),
                                        "target_url": r.target_url.trim(),
                                        "strip_prefix": r.strip_prefix,
                                    })
                                })
                                .collect()
                        };
                        json!({
                            "host": d.host.trim(),
                            "routes": routes,
                            "cert": d.effective_cert(),
                            "force_https": d.has_https() && d.force_https,
                            "auto_cert": d.auto_cert,
                            "acme_ca": if d.acme_ca.trim().is_empty() { "letsencrypt" } else { d.acme_ca.trim() },
                            "acme_email": d.acme_email.trim(),
                            "acme_dns": d.acme_dns.trim(),
                            "redirect_to": d.redirect_to.trim(),
                            "redirect_permanent": d.redirect_permanent,
                            "basic_auth": d.basic_auth.trim(),
                        })
                    })
                    .collect();
                let env_plain: Vec<Value> = s
                    .env
                    .iter()
                    .filter(|e| !e.key.trim().is_empty() && !e.secret)
                    .map(|e| json!({ "key": e.key.trim(), "value": e.value }))
                    .collect();
                let secret_keys: Vec<String> = s
                    .env
                    .iter()
                    .filter(|e| !e.key.trim().is_empty() && e.secret)
                    .map(|e| e.key.trim().to_string())
                    .collect();
                let mounts: Vec<Value> = s
                    .mounts
                    .iter()
                    .filter(|m| !m.source.trim().is_empty() && !m.target.trim().is_empty())
                    .map(|m| json!({ "source": m.source.trim(), "target": m.target.trim(), "read_only": m.read_only }))
                    .collect();
                json!({
                    "name": s.name,
                    "image": s.image.trim(),
                    "replicas": s.replicas,
                    "container_port": s.container_port,
                    "host_port": s.host_port,
                    "domains": domains,
                    "env": env_plain,
                    "secret_keys": secret_keys,
                    "mounts": mounts,
                    "cpu_limit": s.cpu_limit,
                    "memory_mb": s.memory_mb,
                    "health": {
                        "kind": s.health.kind.as_str(),
                        "target": s.health.target.trim(),
                        "port": s.health.port,
                        "interval_secs": s.health.interval_secs.max(5),
                        "timeout_secs": s.health.timeout_secs.max(1),
                        "retries": s.health.retries.max(1),
                    },
                    "auto_update": {
                        "enabled": s.auto_update.enabled,
                        "schedule": s.auto_update.schedule.to_json_value(),
                        "prune_old": s.auto_update.prune_old,
                        "zero_downtime": s.auto_update.zero_downtime,
                        "tag_policy": if s.auto_update.tag_policy.trim().is_empty() { "exact" } else { s.auto_update.tag_policy.trim() },
                    },
                    "command": s.command.trim(),
                    "restart_policy": if s.restart_policy.trim().is_empty() { "unless-stopped" } else { s.restart_policy.trim() },
                    "pull_policy": if s.pull_policy.trim() == "always" { "always" } else { "missing" },
                    "extra_networks": s.extra_networks.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).collect::<Vec<_>>(),
                    "ipv6": s.ipv6,
                    "sync_timezone": s.sync_timezone,
                    "log_collect": {
                        "capture_stdout": s.log_collect.capture_stdout,
                        "file_paths": s.log_collect.file_paths.iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>(),
                    },
                })
            })
            .collect();
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "id": self.id,
            "name": self.name.trim(),
            "revision": self.revision,
            "updated_at": self.updated_at,
            "log_max_mb": self.log_max_mb,
            "services": svcs,
        }))
        .unwrap_or_else(|_| "{}".into())
            + "\n"
    }

    pub fn from_json(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let id = v.get("id")?.as_str()?.trim().to_string();
        if !srvdata::valid_name(&id) {
            return None;
        }
        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(&id).to_string();
        let revision = v.get("revision").and_then(|x| x.as_u64()).unwrap_or(1) as u32;
        let updated_at = v.get("updated_at").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let mut services = Vec::new();
        if let Some(arr) = v.get("services").and_then(|x| x.as_array()) {
            for sv in arr {
                let Some(sname) = sv.get("name").and_then(|x| x.as_str()) else { continue };
                let image = sv.get("image").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let replicas = sv.get("replicas").and_then(|x| x.as_u64()).unwrap_or(1).min(u64::from(MAX_REPLICAS)) as u32;
                let container_port = sv.get("container_port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                let host_port = sv.get("host_port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                let mut domains = Vec::new();
                if let Some(ds) = sv.get("domains").and_then(|x| x.as_array()) {
                    for d in ds {
                        let host = d.get("host").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if host.is_empty() {
                            continue;
                        }
                        let cert = d.get("cert").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let auto_cert = d.get("auto_cert").and_then(|x| x.as_bool()).unwrap_or(false);
                        let has_tls = !cert.is_empty() || auto_cert;
                        let mut routes = Vec::new();
                        if let Some(rs) = d.get("routes").and_then(|x| x.as_array()) {
                            for r in rs {
                                let p = r.get("path").and_then(|x| x.as_str()).unwrap_or("/").to_string();
                                let ts = r.get("target_service").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                let tu = r.get("target_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                let strip = r.get("strip_prefix").and_then(|x| x.as_bool()).unwrap_or(false);
                                routes.push(AppProxyRoute { path: p, target_service: ts, target_url: tu, strip_prefix: strip });
                            }
                        } else {
                            // 兼容旧版单 path 字段
                            let legacy_path = d.get("path").and_then(|x| x.as_str()).unwrap_or("/").to_string();
                            routes.push(AppProxyRoute::for_service(legacy_path, sname));
                        }
                        domains.push(AppDomain {
                            host,
                            routes,
                            cert,
                            force_https: has_tls && d.get("force_https").and_then(|x| x.as_bool()).unwrap_or(false),
                            auto_cert,
                            acme_ca: d.get("acme_ca").and_then(|x| x.as_str()).unwrap_or("letsencrypt").to_string(),
                            acme_email: d.get("acme_email").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            acme_dns: d.get("acme_dns").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            redirect_to: d.get("redirect_to").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            redirect_permanent: d.get("redirect_permanent").and_then(|x| x.as_bool()).unwrap_or(true),
                            basic_auth: d.get("basic_auth").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        });
                    }
                }
                let mut env = Vec::new();
                if let Some(es) = sv.get("env").and_then(|x| x.as_array()) {
                    for e in es {
                        let key = e.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if key.is_empty() {
                            continue;
                        }
                        env.push(AppEnv {
                            key,
                            value: e.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            secret: false,
                            has_saved: false,
                        });
                    }
                }
                if let Some(sks) = sv.get("secret_keys").and_then(|x| x.as_array()) {
                    for k in sks.iter().filter_map(|x| x.as_str()) {
                        if !k.is_empty() {
                            env.push(AppEnv { key: k.to_string(), value: String::new(), secret: true, has_saved: true });
                        }
                    }
                }
                let mut mounts = Vec::new();
                if let Some(ms) = sv.get("mounts").and_then(|x| x.as_array()) {
                    for m in ms {
                        let source = m.get("source").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let target = m.get("target").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if source.is_empty() || target.is_empty() {
                            continue;
                        }
                        mounts.push(AppMount { source, target, read_only: m.get("read_only").and_then(|x| x.as_bool()).unwrap_or(false) });
                    }
                }
                let health = sv.get("health").map(|h| AppHealth {
                    kind: HealthKind::from_str(h.get("kind").and_then(|x| x.as_str()).unwrap_or("none")),
                    target: h.get("target").and_then(|x| x.as_str()).unwrap_or("/").to_string(),
                    port: h.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16,
                    interval_secs: h.get("interval_secs").and_then(|x| x.as_u64()).unwrap_or(15).max(5) as u32,
                    timeout_secs: h.get("timeout_secs").and_then(|x| x.as_u64()).unwrap_or(5).max(1) as u32,
                    retries: h.get("retries").and_then(|x| x.as_u64()).unwrap_or(3).max(1) as u32,
                }).unwrap_or_default();
                let auto_update = sv.get("auto_update").map(|au| AppAutoUpdate {
                    enabled: au.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false),
                    schedule: crate::crontasks::UpdateSchedule::parse_from_item(au),
                    prune_old: au.get("prune_old").and_then(|x| x.as_bool()).unwrap_or(true),
                    zero_downtime: au.get("zero_downtime").and_then(|x| x.as_bool()).unwrap_or(false),
                    tag_policy: au.get("tag_policy").and_then(|x| x.as_str()).unwrap_or("exact").trim().to_string(),
                }).unwrap_or_default();
                let extra_networks: Vec<String> = sv
                    .get("extra_networks")
                    .and_then(|x| x.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
                    .unwrap_or_default();
                let log_collect = sv
                    .get("log_collect")
                    .map(|lc| AppLogCollect {
                        capture_stdout: lc.get("capture_stdout").and_then(|x| x.as_bool()).unwrap_or(true),
                        file_paths: lc
                            .get("file_paths")
                            .and_then(|x| x.as_array())
                            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
                            .unwrap_or_default(),
                    })
                    .unwrap_or_default();
                services.push(AppService {
                    name: sname.to_string(),
                    image,
                    replicas,
                    container_port,
                    host_port,
                    domains,
                    env,
                    mounts,
                    cpu_limit: sv.get("cpu_limit").and_then(|x| x.as_f64()),
                    memory_mb: sv.get("memory_mb").and_then(|x| x.as_u64()),
                    health,
                    auto_update,
                    command: sv.get("command").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    restart_policy: sv.get("restart_policy").and_then(|x| x.as_str()).unwrap_or("unless-stopped").to_string(),
                    pull_policy: sv.get("pull_policy").and_then(|x| x.as_str()).unwrap_or("missing").to_string(),
                    extra_networks,
                    ipv6: sv.get("ipv6").and_then(|x| x.as_bool()).unwrap_or(false),
                    sync_timezone: sv.get("sync_timezone").and_then(|x| x.as_bool()).unwrap_or(false),
                    log_collect,
                });
            }
        }
        let log_max_mb = v.get("log_max_mb").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        Some(Self { id, name, revision, updated_at, services, log_max_mb })
    }
}

#[derive(Clone, Debug)]
pub struct AppRevision {
    pub rev: u32,
    pub updated_at: String,
    pub spec: AppSpec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUpdateEvent {
    pub ts: i64,
    pub service: String,
    pub container: String,
    pub old_image: String,
    pub image: String,
    pub old_id: String,
    pub new_id: String,
    pub zero_downtime: bool,
}

#[derive(Clone, Debug, Default)]
pub struct AppRecord {
    pub spec: Option<AppSpec>,
    pub revisions: Vec<AppRevision>,
    pub updates: Vec<AppUpdateEvent>,
}

/// 变更审阅计划（DraftBar 点击「审阅并应用」时展示）
#[derive(Clone, Debug, Default)]
pub struct AppPlan {
    pub changes: Vec<String>,
    pub affected_services: Vec<String>,
    pub reload_nginx: bool,
}

impl AppPlan {
    pub fn diff(orig: Option<&AppSpec>, next: &AppSpec) -> Self {
        let mut plan = Self::default();
        let Some(old) = orig else {
            plan.changes.push(format!("新建应用「{}」（{} 个服务）", next.name, next.services.len()));
            plan.affected_services = next.services.iter().map(|s| s.name.clone()).collect();
            plan.reload_nginx = next.services.iter().any(|s| s.has_public_domains());
            return plan;
        };
        if old.name != next.name {
            plan.changes.push(format!("应用名称：{} → {}", old.name, next.name));
        }
        for ns in &next.services {
            match old.services.iter().find(|s| s.name == ns.name) {
                None => {
                    plan.changes.push(format!("新增服务「{}」（{}，{} 副本）", ns.name, ns.image, ns.replicas));
                    plan.affected_services.push(ns.name.clone());
                    if ns.has_public_domains() {
                        plan.reload_nginx = true;
                    }
                }
                Some(os) => {
                    let mut touched = false;
                    if os.image != ns.image {
                        plan.changes.push(format!("{}：镜像 {} → {}", ns.name, os.image, ns.image));
                        touched = true;
                    }
                    if os.replicas != ns.replicas {
                        plan.changes.push(format!("{}：副本数 {} → {}", ns.name, os.replicas, ns.replicas));
                        touched = true;
                    }
                    if os.container_port != ns.container_port {
                        plan.changes.push(format!("{}：容器端口 {} → {}", ns.name, os.container_port, ns.container_port));
                        touched = true;
                        plan.reload_nginx = true;
                    }
                    if os.host_port != ns.host_port {
                        let fmt_p = |p: u16| if p == 0 { "不映射".into() } else { format!(":{p}") };
                        plan.changes.push(format!("{}：宿主机端口 {} → {}", ns.name, fmt_p(os.host_port), fmt_p(ns.host_port)));
                        touched = true;
                    }
                    if os.domains != ns.domains {
                        plan.changes.push(format!("{}：更新域名与证书配置（{} 条）", ns.name, ns.domains.len()));
                        plan.reload_nginx = true;
                        if os.has_public_domains() != ns.has_public_domains() {
                            touched = true;
                        }
                    }
                    if os.env != ns.env {
                        plan.changes.push(format!("{}：更新环境变量（{} 项）", ns.name, ns.env.len()));
                        touched = true;
                    }
                    if os.mounts != ns.mounts {
                        plan.changes.push(format!("{}：更新存储挂载（{} 项）", ns.name, ns.mounts.len()));
                        touched = true;
                    }
                    if os.cpu_limit != ns.cpu_limit || os.memory_mb != ns.memory_mb {
                        plan.changes.push(format!("{}：调整 CPU / 内存资源限制", ns.name));
                        touched = true;
                    }
                    if os.health != ns.health {
                        plan.changes.push(format!("{}：更新健康检查（{}）", ns.name, ns.health.kind.label()));
                        touched = true;
                    }
                    if os.auto_update != ns.auto_update {
                        if os.auto_update.enabled != ns.auto_update.enabled || os.auto_update.schedule != ns.auto_update.schedule || os.auto_update.prune_old != ns.auto_update.prune_old || os.auto_update.tag_policy != ns.auto_update.tag_policy {
                            let desc = if ns.auto_update.enabled {
                                format!("开启（{} · {}）", ns.auto_update.schedule.describe(), tag_policy_label(&ns.auto_update.tag_policy))
                            } else {
                                "关闭".into()
                            };
                            plan.changes.push(format!("{}：镜像自动更新 → {desc}", ns.name));
                        }
                        if os.auto_update.zero_downtime != ns.auto_update.zero_downtime {
                            plan.changes.push(format!(
                                "{}：单副本零中断无缝升级 → {}",
                                ns.name,
                                if ns.auto_update.zero_downtime { "开启（先启新副本）" } else { "关闭" }
                            ));
                        }
                        touched = true;
                    }
                    if os.command != ns.command {
                        plan.changes.push(format!("{}：更新启动命令", ns.name));
                        touched = true;
                    }
                    if os.restart_policy != ns.restart_policy {
                        plan.changes.push(format!("{}：重启策略 {} → {}", ns.name, os.restart_policy, ns.restart_policy));
                        touched = true;
                    }
                    if os.pull_policy != ns.pull_policy {
                        plan.changes.push(format!("{}：镜像拉取策略 → {}", ns.name, ns.pull_policy));
                        touched = true;
                    }
                    if os.extra_networks != ns.extra_networks {
                        plan.changes.push(format!("{}：更新额外接入网络（{} 个）", ns.name, ns.extra_networks.len()));
                        touched = true;
                    }
                    if os.ipv6 != ns.ipv6 {
                        plan.changes.push(format!("{}：IPv6 出网 → {}", ns.name, if ns.ipv6 { "开启" } else { "关闭" }));
                        touched = true;
                    }
                    if os.sync_timezone != ns.sync_timezone {
                        plan.changes.push(format!("{}：宿主机时区同步 → {}", ns.name, if ns.sync_timezone { "开启" } else { "关闭" }));
                        touched = true;
                    }
                    if os.log_collect != ns.log_collect {
                        plan.changes.push(format!(
                            "{}：更新日志采集配置（stdout: {}，文件 {} 条）",
                            ns.name,
                            if ns.log_collect.capture_stdout { "开" } else { "关" },
                            ns.log_collect.file_paths.len()
                        ));
                    }
                    if touched {
                        plan.affected_services.push(ns.name.clone());
                    }
                }
            }
        }
        for os in &old.services {
            if !next.services.iter().any(|s| s.name == os.name) {
                plan.changes.push(format!("移除服务「{}」", os.name));
                plan.affected_services.push(os.name.clone());
                if os.has_public_domains() {
                    plan.reload_nginx = true;
                }
            }
        }
        plan
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// 校验并规范化单条存储挂载：
/// - 宿主机 `source` 支持绝对路径（`/data/app`）、相对路径（`./data`，传入 `app_dir` 时自动展开到应用目录下）或 Docker 命名卷（`my_vol`）；
/// - 容器内 `target` 必须以 `/` 开头，且均不允许包含 `..` 路径穿越段或非法字符。
pub fn normalize_mount(source: &str, target: &str, app_dir: Option<&str>) -> Result<(String, String), String> {
    let src = source.trim();
    let tgt = target.trim();
    if src.is_empty() {
        return Err("宿主机路径或卷名不能为空".into());
    }
    if tgt.is_empty() {
        return Err("容器内路径不能为空".into());
    }
    if src.contains([':', '\n', '\r', '\0']) {
        return Err(format!("宿主机路径「{src}」不能包含冒号或换行"));
    }
    if tgt.contains([':', '\n', '\r', '\0']) {
        return Err(format!("容器内路径「{tgt}」不能包含冒号或换行"));
    }
    if !tgt.starts_with('/') {
        return Err(format!("容器内路径「{tgt}」必须以 / 开头（例如 /{tgt}）"));
    }
    if tgt.split('/').any(|seg| seg == "..") {
        return Err(format!("容器内路径「{tgt}」不能包含 .. 路径段"));
    }

    let norm_src = if src == "." || src.starts_with("./") {
        let rel = src.strip_prefix("./").unwrap_or("").trim_matches('/');
        if rel.split('/').any(|seg| seg == "..") {
            return Err(format!("宿主机路径「{src}」不能包含 .. 路径段"));
        }
        if let Some(dir) = app_dir.map(str::trim).filter(|d| !d.is_empty()) {
            let base = dir.trim_end_matches('/');
            if rel.is_empty() {
                base.to_string()
            } else {
                format!("{base}/{rel}")
            }
        } else if rel.is_empty() {
            ".".to_string()
        } else {
            format!("./{rel}")
        }
    } else if src == ".." || src.starts_with("../") {
        return Err("宿主机挂载不支持 .. 相对路径，请使用绝对路径（如 /data/app）或 ./子目录".into());
    } else if src.starts_with('/') {
        if src.split('/').any(|seg| seg == "..") {
            return Err(format!("宿主机路径「{src}」不能包含 .. 路径段"));
        }
        src.to_string()
    } else {
        // Docker 命名卷：[a-zA-Z0-9][a-zA-Z0-9_.-]*，不能含 `/`
        let mut chars = src.chars();
        let valid_vol = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        if !valid_vol {
            return Err(format!(
                "宿主机路径「{src}」格式不合法：目录请以 / 或 ./ 开头，命名卷仅允许字母、数字、._-"
            ));
        }
        src.to_string()
    };

    Ok((norm_src, tgt.to_string()))
}

/// 在生成 `docker run` 参数时，将 `.` / `./xxx` 相对路径展开到应用目录 `/opt/otter/apps/<id>/xxx`。
pub fn resolve_mount_source(source: &str, app_dir: &str) -> String {
    let src = source.trim();
    if src == "." || src.starts_with("./") {
        let rel = src.strip_prefix("./").unwrap_or("").trim_matches('/');
        let base = app_dir.trim_end_matches('/');
        if rel.is_empty() {
            base.to_string()
        } else {
            format!("{base}/{rel}")
        }
    } else {
        src.to_string()
    }
}

/// 为单个应用的单个副本生成 `docker run` 启动命令片段（不使用 docker compose，不产生 com.docker.compose.* 标签，不污染「堆栈」页）
pub fn render_run_replica(spec: &AppSpec, svc: &AppService, replica_idx: u32) -> String {
    let cname = format!("otter-app-{}-{}-{replica_idx}", spec.id, svc.name);
    render_run_replica_opts(spec, svc, replica_idx, &cname, true)
}

fn render_run_replica_opts(spec: &AppSpec, svc: &AppService, replica_idx: u32, cname: &str, connect_edge: bool) -> String {
    let internal_net = format!("otter-app-{}", spec.id);
    let restart = match svc.restart_policy.as_str() {
        "always" | "on-failure" | "no" => svc.restart_policy.as_str(),
        _ => "unless-stopped",
    };
    let mut cmd = format!(
        "docker run -d --name {cname} --restart {restart} --add-host=host.docker.internal:host-gateway --log-opt max-size=20m --log-opt max-file=5 --network {internal_net} --network-alias {svc_alias} --label otter.managed=app --label otter.app={app_id} --label otter.service={svc_name} --label otter.app.rev={rev} --label otter.app.replica={replica_idx}",
        cname = quote(cname),
        internal_net = quote(&internal_net),
        svc_alias = quote(&svc.name),
        app_id = quote(&spec.id),
        svc_name = quote(&svc.name),
        rev = spec.revision,
    );
    if let Some(cpu) = svc.cpu_limit {
        cmd += &format!(" --cpus {cpu:.2}");
    }
    if let Some(mem) = svc.memory_mb {
        cmd += &format!(" --memory {mem}m");
    }
    if svc.host_port > 0 && svc.container_port > 0 && svc.replicas == 1 {
        cmd += &format!(" -p {}:{}", svc.host_port, svc.container_port);
    }
    if svc.auto_update.enabled {
        cmd += " --label otter.auto-update=1";
    }
    if svc.health.kind == HealthKind::Disabled {
        cmd += " --no-healthcheck";
    } else if let Some(hcmd) = render_health_cmd(svc) {
        let interval = svc.health.interval_secs.max(5);
        let timeout = svc.health.timeout_secs.max(1);
        let retries = svc.health.retries.max(1);
        cmd += &format!(
            " --health-cmd {} --health-interval {interval}s --health-timeout {timeout}s --health-retries {retries}",
            quote(&hcmd),
        );
    }
    for e in svc.env.iter().filter(|e| !e.key.trim().is_empty() && !e.secret) {
        let kv = format!("{}={}", e.key.trim(), e.value);
        cmd += &format!(" -e {}", quote(&kv));
    }
    if svc.env.iter().any(|e| !e.key.trim().is_empty() && e.secret) {
        let env_path = format!("{}/secrets/{}.env", spec.dir(), svc.name);
        cmd += &format!(" --env-file {}", quote(&env_path));
    }
    let mut pre_lines = Vec::<String>::new();
    let app_dir = spec.dir();
    for m in svc.mounts.iter().filter(|m| !m.source.trim().is_empty() && !m.target.trim().is_empty()) {
        let raw_src = m.source.trim();
        let resolved_src = resolve_mount_source(raw_src, &app_dir);
        if raw_src == "." || raw_src.starts_with("./") {
            let q = quote(&resolved_src);
            pre_lines.push(format!("[ -e {q} ] || mkdir -p {q}"));
        }
        let ro = if m.read_only { ":ro" } else { "" };
        let spec_m = format!("{resolved_src}:{}{}", m.target.trim(), ro);
        cmd += &format!(" -v {}", quote(&spec_m));
    }
    if svc.sync_timezone {
        // 宿主机存在 /etc/localtime 时动态挂载只读时区文件
        pre_lines.push("TZ_ARG=''; [ -e /etc/localtime ] && TZ_ARG='-v /etc/localtime:/etc/localtime:ro'".into());
        cmd += " $TZ_ARG";
    }
    if !pre_lines.is_empty() {
        cmd = format!("{}\n{cmd}", pre_lines.join("\n"));
    }
    cmd += &format!(" {}", quote(svc.image.trim()));
    if !svc.command.trim().is_empty()
        && let Ok(args) = split_shell_args(svc.command.trim())
    {
        for a in args {
            cmd += &format!(" {}", quote(&a));
        }
    }
    if connect_edge && spec.service_needs_edge(&svc.name) {
        cmd += &format!(
            "\ndocker network connect --alias {} {} {}",
            quote(&svc.edge_alias(&spec.id)),
            quote(srvdata::EDGE_NET),
            quote(cname),
        );
    }
    if svc.ipv6 {
        cmd += &format!(
            "\ndocker network connect {} {} >/dev/null 2>&1 || true",
            quote(srvdata::IPV6_NET),
            quote(cname),
        );
    }
    for net in svc.extra_networks.iter().map(|n| n.trim()).filter(|n| !n.is_empty() && *n != internal_net && *n != srvdata::EDGE_NET && *n != srvdata::IPV6_NET) {
        cmd += &format!(
            "\ndocker network connect {} {} >/dev/null 2>&1 || true",
            quote(net),
            quote(cname),
        );
    }
    cmd
}

/// 旧版应用服务合并站点名（`app-<id>-<svc>`，仅用于兼容迁移）
pub fn site_name(app_id: &str, svc_name: &str) -> String {
    format!("app-{app_id}-{svc_name}")
}

/// 按域名独立拆分的站点名（`app-<id>-<svc>-<host>`，保证 <= 64 字符且符合 `srvdata::valid_name`）
pub fn domain_site_name(app_id: &str, svc_name: &str, host: &str) -> String {
    let h = srvdata::name_of_domain(host);
    let full = format!("app-{app_id}-{svc_name}-{h}");
    if full.len() <= 64 && srvdata::valid_name(&full) {
        return full;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in full.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let suffix = format!("-{:06x}", hash & 0xff_ffff);
    let keep = 64 - suffix.len();
    let prefix: String = full.chars().take(keep).collect();
    format!("{}{suffix}", prefix.trim_end_matches(['.', '-']))
}

/// 根据已有应用清单精确反查站点名对应的 `(app_id, svc_name, Option<host>)`：
/// - 命中新版按域名独立站点时，`Option<host>` 为 `Some(host)`；
/// - 命中旧版按服务合并站点时，`Option<host>` 为 `None`。
pub fn parse_app_site_name(name: &str, apps: &[AppRecord]) -> Option<(String, String, Option<String>)> {
    let bare = name.trim_end_matches(".off").trim_end_matches(".conf");
    for rec in apps {
        let Some(spec) = &rec.spec else { continue };
        for svc in &spec.services {
            for d in svc.domains.iter().filter(|d| !d.host.trim().is_empty()) {
                if domain_site_name(&spec.id, &svc.name, &d.host) == bare {
                    return Some((spec.id.clone(), svc.name.clone(), Some(d.host.trim().to_lowercase())));
                }
            }
            if site_name(&spec.id, &svc.name) == bare {
                return Some((spec.id.clone(), svc.name.clone(), None));
            }
        }
    }
    None
}

/// 为应用内单个服务的单个域名构造或增量合并独立 `web::SiteSpec`（每个域名独立站点、独立证书、独立日志与高级规则）。
pub fn build_domain_site_spec(
    spec: &AppSpec,
    svc: &AppService,
    d: &AppDomain,
    http_port: u16,
    https_port: u16,
    existing: Option<&crate::web::SiteSpec>,
) -> crate::web::SiteSpec {
    use crate::web::{Advanced, Backend, Listener, Location, SiteKind, SiteSpec};

    let host = d.host.trim().to_lowercase();
    let sname = domain_site_name(&spec.id, &svc.name, &host);
    let upstream_url = format!("http://{}:{}", svc.edge_alias(&spec.id), svc.container_port);

    let cert_s = d.effective_cert();
    let cert = (!cert_s.is_empty()).then_some(cert_s);
    let force = cert.is_some() && d.force_https;

    let mut listeners = vec![Listener {
        domains: vec![host.clone()],
        port: http_port,
        cert: None,
        force_https: force,
    }];
    if let Some(c) = cert {
        listeners.push(Listener {
            domains: vec![host],
            port: https_port,
            cert: Some(c),
            force_https: false,
        });
    }

    if let Some(ex) = existing {
        let mut merged = ex.clone();
        merged.name = sname;
        merged.listeners = listeners;
        match &mut merged.kind {
            SiteKind::Proxy { locations, .. } => {
                if let Some(root) = locations.iter_mut().find(|l| l.path == "/" && !l.exact && !l.regex) {
                    if matches!(&root.backend, Backend::Url(u) if u.starts_with("http://otter-app-") || u.starts_with("https://otter-app-")) {
                        root.backend = Backend::Url(upstream_url);
                    }
                } else {
                    locations.insert(0, Location::new("/", Backend::Url(upstream_url)));
                }
            }
            _ => {
                merged.kind = SiteKind::Proxy {
                    locations: vec![Location::new("/", Backend::Url(upstream_url))],
                    upstreams: Vec::new(),
                };
            }
        }
        return merged;
    }

    let has_https = listeners.iter().any(|l| l.cert.is_some());
    SiteSpec {
        name: sname,
        kind: SiteKind::Proxy {
            locations: vec![Location::new("/", Backend::Url(upstream_url))],
            upstreams: Vec::new(),
        },
        listeners,
        ipv6: false,
        hsts: has_https,
        adv: Advanced::default(),
    }
}

/// 为应用内单个服务构造合并的 `web::SiteSpec`（兼容旧版合并站点升级）
pub fn build_site_spec(
    spec: &AppSpec,
    svc: &AppService,
    http_port: u16,
    https_port: u16,
    existing: Option<&crate::web::SiteSpec>,
) -> crate::web::SiteSpec {
    use crate::web::{Advanced, Backend, Listener, Location, SiteKind, SiteSpec};

    let sname = site_name(&spec.id, &svc.name);
    let upstream_url = format!("http://{}:{}", svc.edge_alias(&spec.id), svc.container_port);

    let mut listeners: Vec<Listener> = Vec::new();
    let mut groups: Vec<(Option<String>, bool, Vec<String>)> = Vec::new();

    for d in svc.domains.iter().filter(|d| !d.host.trim().is_empty()) {
        let host = d.host.trim().to_lowercase();
        let cert_s = d.effective_cert();
        let cert = (!cert_s.is_empty()).then_some(cert_s);
        let force = cert.is_some() && d.force_https;
        if let Some(g) = groups.iter_mut().find(|(c, f, _)| *c == cert && *f == force) {
            if !g.2.contains(&host) {
                g.2.push(host);
            }
        } else {
            groups.push((cert, force, vec![host]));
        }
    }

    for (cert, force, domains) in groups {
        listeners.push(Listener {
            domains: domains.clone(),
            port: http_port,
            cert: None,
            force_https: force,
        });
        if let Some(c) = cert {
            listeners.push(Listener {
                domains,
                port: https_port,
                cert: Some(c),
                force_https: false,
            });
        }
    }

    if let Some(ex) = existing {
        let mut merged = ex.clone();
        merged.name = sname;
        if !listeners.is_empty() {
            merged.listeners = listeners;
        }
        match &mut merged.kind {
            SiteKind::Proxy { locations, .. } => {
                if let Some(root) = locations.iter_mut().find(|l| l.path == "/" && !l.exact && !l.regex) {
                    if matches!(&root.backend, Backend::Url(u) if u.starts_with("http://otter-app-") || u.starts_with("https://otter-app-")) {
                        root.backend = Backend::Url(upstream_url);
                    }
                } else {
                    locations.insert(0, Location::new("/", Backend::Url(upstream_url)));
                }
            }
            _ => {
                merged.kind = SiteKind::Proxy {
                    locations: vec![Location::new("/", Backend::Url(upstream_url))],
                    upstreams: Vec::new(),
                };
            }
        }
        return merged;
    }

    let has_https = listeners.iter().any(|l| l.cert.is_some());
    SiteSpec {
        name: sname,
        kind: SiteKind::Proxy {
            locations: vec![Location::new("/", Backend::Url(upstream_url))],
            upstreams: Vec::new(),
        },
        listeners,
        ipv6: false,
        hsts: has_https,
        adv: Advanced::default(),
    }
}

/// 从网站侧保存的 `web::SiteSpec` 反向提取最新的 `AppDomain` 列表（保留原 `prev` 中的 `auto_cert`/`acme_dns` 等应用元信息）
pub fn domains_from_site_spec(site: &crate::web::SiteSpec, prev: &[AppDomain]) -> Vec<AppDomain> {
    let mut host_order: Vec<String> = Vec::new();
    let mut host_cert: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut host_force: std::collections::HashMap<String, bool> = std::collections::HashMap::new();

    for l in &site.listeners {
        for raw_h in &l.domains {
            let h = raw_h.trim().to_lowercase();
            if h.is_empty() {
                continue;
            }
            if !host_order.contains(&h) {
                host_order.push(h.clone());
            }
            if let Some(c) = l.cert.as_deref().filter(|c| !c.trim().is_empty()) {
                host_cert.insert(h.clone(), c.trim().to_string());
            }
            if l.force_https {
                host_force.insert(h, true);
            }
        }
    }

    host_order
        .into_iter()
        .map(|h| {
            let old = prev.iter().find(|p| p.host.trim().eq_ignore_ascii_case(&h));
            let cert = host_cert.remove(&h).unwrap_or_default();
            let force_https = host_force.remove(&h).unwrap_or(false) && !cert.is_empty();
            let mut dom = old.cloned().unwrap_or_default();
            dom.host = h;
            dom.cert = cert;
            dom.force_https = force_https;
            dom
        })
        .collect()
}

/// 为应用内单个服务的每个域名分别渲染独立 OpenResty 配置文件（返回 `(site_name, conf_text)` 列表）
pub fn render_domain_nginx_confs_with_existing(
    spec: &AppSpec,
    svc: &AppService,
    http_port: u16,
    https_port: u16,
    existing_sites: &std::collections::HashMap<String, crate::web::SiteSpec>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut target = crate::web::Target::own();
    target.ports = (http_port, https_port);
    let legacy_key = site_name(&spec.id, &svc.name);
    for d in svc.domains.iter().filter(|d| !d.host.trim().is_empty()) {
        let host = d.host.trim().to_lowercase();
        if !seen.insert(host.clone()) {
            continue;
        }
        let sname = domain_site_name(&spec.id, &svc.name, &host);
        let existing = existing_sites.get(&sname).or_else(|| existing_sites.get(&legacy_key));
        let site_spec = build_domain_site_spec(spec, svc, d, http_port, https_port, existing);
        out.push((sname, crate::web::render_site(&site_spec, &target)));
    }
    out
}

/// 为应用内单个服务渲染标准 OpenResty 配置文件（用于单测或旧接口兼容）
pub fn render_nginx_conf_with_existing(
    spec: &AppSpec,
    svc: &AppService,
    http_port: u16,
    https_port: u16,
    existing: Option<&crate::web::SiteSpec>,
) -> Option<String> {
    if !svc.has_public_domains() {
        return None;
    }
    let site_spec = build_site_spec(spec, svc, http_port, https_port, existing);
    let mut target = crate::web::Target::own();
    target.ports = (http_port, https_port);
    Some(crate::web::render_site(&site_spec, &target))
}

/// 为应用内单个服务渲染 OpenResty 配置文件
pub fn render_nginx_conf(spec: &AppSpec, svc: &AppService, http_port: u16, https_port: u16) -> Option<String> {
    render_nginx_conf_with_existing(spec, svc, http_port, https_port, None)
}

fn render_health_cmd(svc: &AppService) -> Option<String> {
    let port = if svc.health.port > 0 { svc.health.port } else { svc.container_port };
    match svc.health.kind {
        HealthKind::None | HealthKind::Disabled => None,
        HealthKind::Http => {
            if port == 0 {
                return None;
            }
            let p = svc.health.target.trim();
            let path = if p.is_empty() {
                "/".to_string()
            } else if p.starts_with('/') {
                p.to_string()
            } else {
                format!("/{p}")
            };
            Some(format!(
                "sh -c 'curl -fsS http://127.0.0.1:{port}{path} >/dev/null 2>&1 || wget -qO- http://127.0.0.1:{port}{path} >/dev/null 2>&1'"
            ))
        }
        HealthKind::Tcp => {
            if port == 0 {
                return None;
            }
            Some(format!(
                "sh -c 'nc -z 127.0.0.1 {port} >/dev/null 2>&1 || (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null'"
            ))
        }
        HealthKind::Cmd => {
            let c = svc.health.target.trim();
            (!c.is_empty()).then(|| c.to_string())
        }
    }
}

fn render_domain_body(spec: &AppSpec, svc: &AppService, d: &AppDomain, is_https: bool) -> String {
    let redir = d.redirect_to.trim();
    if !redir.is_empty() {
        let code = if d.redirect_permanent { 301 } else { 302 };
        let scheme = if is_https || d.force_https { "https" } else { "http" };
        return format!("    location / {{ return {code} {scheme}://{redir}$request_uri; }}\n");
    }
    let auth_block = if !d.basic_auth.trim().is_empty() {
        let escaped = d.basic_auth.trim().replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "        access_by_lua_block {{\n            local expected = \"Basic \" .. ngx.encode_base64(\"{escaped}\")\n            if ngx.var.http_authorization ~= expected then\n                ngx.header[\"WWW-Authenticate\"] = 'Basic realm=\"Otter Protected\"'\n                return ngx.exit(401)\n            end\n        }}\n"
        )
    } else {
        String::new()
    };

    let fallback = vec![AppProxyRoute::for_service("/", &svc.name)];
    let routes = if d.routes.is_empty() { fallback.as_slice() } else { d.routes.as_slice() };

    let mut out = String::new();
    for r in routes {
        let path = if r.path.trim().is_empty() { "/" } else { r.path.trim() };
        let upstream = if !r.target_url.trim().is_empty() {
            r.target_url.trim().trim_end_matches('/').to_string()
        } else {
            let t_svc = if r.target_service.trim().is_empty() {
                svc
            } else {
                spec.services.iter().find(|s| s.name == r.target_service.trim()).unwrap_or(svc)
            };
            format!("http://{}:{}", t_svc.edge_alias(&spec.id), t_svc.container_port)
        };
        let rewrite_line = if r.strip_prefix && path != "/" {
            let clean = path.trim_end_matches('/');
            format!("        rewrite ^{clean}/?(.*)$ /$1 break;\n")
        } else {
            String::new()
        };
        out += &format!(
            "    location {path} {{\n{auth_block}{rewrite_line}        resolver 127.0.0.11 valid=1s ipv6=off;\n        set $otter_upstream {upstream};\n        proxy_pass $otter_upstream;\n        proxy_http_version 1.1;\n        proxy_connect_timeout 3s;\n        proxy_next_upstream error timeout invalid_header http_502 http_503;\n        proxy_next_upstream_tries 2;\n        proxy_set_header Host $host;\n        proxy_set_header X-Real-IP $remote_addr;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n        proxy_set_header X-Forwarded-Proto $scheme;\n        proxy_set_header Upgrade $http_upgrade;\n        proxy_set_header Connection \"upgrade\";\n        proxy_read_timeout 300s;\n    }}\n"
        );
    }
    out
}

/// 将当前环境变量格式化为 `.env` 批量编辑文本（全部固定存为 0600 机密文件）
pub fn format_dotenv(env: &[AppEnv]) -> String {
    let mut lines = Vec::new();
    for e in env.iter().filter(|e| !e.key.trim().is_empty()) {
        let k = e.key.trim();
        if e.value.is_empty() && e.has_saved {
            lines.push(format!("{k}=***"));
        } else {
            lines.push(format!("{k}={}", quote_dotenv_val(&e.value)));
        }
    }
    lines.join("\n")
}

fn quote_dotenv_val(v: &str) -> String {
    if v.is_empty() || v.contains([' ', '#', '"', '\'', '\t']) {
        format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        v.to_string()
    }
}

/// 解析 `.env` 批量文本为 `Vec<AppEnv>`，返回 `(变量列表, 报错行列表)`。
/// 所有环境变量一律固定标记为 `secret: true`（统一写入 0600 机密文件），保留已保存变量的 `has_saved` 状态。
pub fn parse_dotenv(text: &str, existing: &[AppEnv]) -> (Vec<AppEnv>, Vec<String>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((k_raw, v_raw)) = line.split_once('=') else {
            errors.push(format!("第 {} 行缺少 `=`：{line}", idx + 1));
            continue;
        };
        let key = k_raw.trim().to_string();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            errors.push(format!("第 {} 行变量名不合法：{key}", idx + 1));
            continue;
        }
        let mut val_part = v_raw.trim();
        if let Some(before) = val_part.strip_suffix("# secret") {
            val_part = before.trim_end();
        }
        let unquoted = if val_part.len() >= 2 && ((val_part.starts_with('"') && val_part.ends_with('"')) || (val_part.starts_with('\'') && val_part.ends_with('\''))) {
            val_part[1..val_part.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\")
        } else {
            val_part.to_string()
        };
        let prev = existing.iter().find(|e| e.key == key);
        let (value, has_saved) = if (unquoted == "***" || unquoted.is_empty()) && prev.is_some_and(|e| e.has_saved) {
            (String::new(), true)
        } else {
            (unquoted, prev.is_some_and(|e| e.has_saved))
        };
        if let Some(slot) = out.iter_mut().find(|e: &&mut AppEnv| e.key == key) {
            slot.value = value;
            slot.secret = true;
            slot.has_saved = has_saved;
        } else {
            out.push(AppEnv { key, value, secret: true, has_saved });
        }
    }
    (out, errors)
}

fn render_auto_update_sync(spec: &AppSpec) -> String {
    let mut entries = serde_json::Map::new();
    for svc in &spec.services {
        if !svc.auto_update.enabled {
            continue;
        }
        let start_first = svc.effective_zero_downtime();
        for idx in 1..=svc.replicas {
            let cname = format!("otter-app-{}-{}-{idx}", spec.id, svc.name);
            entries.insert(
                cname,
                json!({
                    "auto": true,
                    "schedule": svc.auto_update.schedule.to_json_value(),
                    "prune_old": svc.auto_update.prune_old,
                    "cascade": false,
                    "start_first": start_first,
                    "tag_policy": if svc.auto_update.tag_policy.trim().is_empty() { "exact" } else { svc.auto_update.tag_policy.trim() },
                }),
            );
        }
    }
    let has_enabled = !entries.is_empty();
    let patch_json = serde_json::to_string(&Value::Object(entries)).unwrap_or_else(|_| "{}".into());
    let prefix = format!("otter-app-{}-", spec.id);
    let cfg = srvdata::DOCKER_UPDATE_JSON;
    let ensure_cron = if has_enabled {
        crate::crontasks::ensure_update_scheduler_snippet()
    } else {
        String::new()
    };
    // 若服务器上有 python3，增量同步 update.json 中本应用前缀的容器条目，保留其他容器不变；开启了自动更新时同时确保统一 cron 调度器已安装
    format!(
        r#"if command -v python3 >/dev/null 2>&1; then
  mkdir -p "$(dirname '{cfg}')"
  python3 - '{cfg}' {prefix} {patch} <<'OTTER_PY_EOF'
import json, os, sys
path, prefix, patch_s = sys.argv[1], sys.argv[2], sys.argv[3]
patch = json.loads(patch_s)
data = {{"version": 2, "containers": {{}}}}
if os.path.exists(path):
    try:
        with open(path, "r", encoding="utf-8") as f:
            loaded = json.load(f)
        if isinstance(loaded, dict):
            data = loaded
    except Exception:
        pass
cts = data.get("containers")
if not isinstance(cts, dict):
    cts = {{}}
for k in [k for k in list(cts.keys()) if k.startswith(prefix)]:
    del cts[k]
for k, v in patch.items():
    cts[k] = v
data["containers"] = cts
if cts or os.path.exists(path):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(data, f, ensure_ascii=False, indent=2)
    os.replace(tmp, path)
OTTER_PY_EOF
fi{ensure_cron}
"#,
        prefix = quote(&prefix),
        patch = quote(&patch_json),
    )
}

fn yaml_q(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

/// 扫描服务器上的应用列表、历史快照、可用证书以及 `otter-openresty` 边缘网络状态
pub fn load_script() -> String {
    let w = srvdata::WEB;
    let apps = srvdata::APPS;
    let edge = srvdata::EDGE_NET;
    format!(
        r#"
printf '@@EDGE\n'
OT_OWN=1; OT_CONTAINER=otter-openresty; OT_HTTP=80; OT_HTTPS=443
[ -f '{w}/target.env' ] && . '{w}/target.env' 2>/dev/null || true
if docker inspect "$OT_CONTAINER" >/dev/null 2>&1; then
  net_mode=$(docker inspect -f '{{{{.HostConfig.NetworkMode}}}}' "$OT_CONTAINER" 2>/dev/null || true)
  nets=$(docker inspect -f '{{{{range $k,$v := .NetworkSettings.Networks}}}}{{{{$k}}}} {{{{end}}}}' "$OT_CONTAINER" 2>/dev/null || true)
  proj=$(docker inspect -f '{{{{index .Config.Labels "com.docker.compose.project"}}}}' "$OT_CONTAINER" 2>/dev/null || true)
  if [ "$OT_OWN" != "1" ] && [ -f '{w}/target.env' ]; then
    printf 'EXT|%s\n' "$OT_CONTAINER"
  elif printf ' %s ' "$nets" | grep -q " {edge} "; then
    printf 'READY|%s|%s|%s\n' "$OT_CONTAINER" "$OT_HTTP" "$OT_HTTPS"
  else
    printf 'MIGRATE|%s|%s|%s|%s|%s\n' "$OT_CONTAINER" "${{proj:-otter-openresty}}" "$OT_HTTP" "$OT_HTTPS" "$net_mode"
  fi
else
  printf 'MISSING\n'
fi
printf '@@CERTS\n'
CERTS_DIR="${{OT_CERTS:-{w}/certs}}"
if [ "$CERTS_DIR" != "NONE" ] && [ -d "$CERTS_DIR" ]; then
  for d in "$CERTS_DIR"/*; do
    [ -d "$d" ] || continue
    if [ -f "$d/fullchain.pem" ] || [ -f "$d/cert.pem" ]; then
      printf '%s\n' "$(basename "$d")"
    fi
  done
fi
printf '@@ACME\n'
[ -f '{w}/accounts/acme.json' ] && cat '{w}/accounts/acme.json' 2>/dev/null || true
printf '\n@@DNS\n'
[ -f '{w}/accounts/dns.json' ] && cat '{w}/accounts/dns.json' 2>/dev/null || true
printf '\n@@NETS\n'
docker network ls --format '{{{{.Name}}}}' 2>/dev/null || true
printf '\n@@REGS\n'
if [ -f /root/.docker/config.json ]; then cat /root/.docker/config.json 2>/dev/null || true; elif [ -f "$HOME/.docker/config.json" ]; then cat "$HOME/.docker/config.json" 2>/dev/null || true; fi
printf '\n@@UPDATING\n'
for uf in /var/lib/otter/updating/*.json; do
  [ -f "$uf" ] || continue
  cat "$uf" 2>/dev/null || true
  printf '\n'
done
printf '@@APPS\n'
for f in '{apps}'/*/app.json; do
  [ -f "$f" ] || continue
  id=$(basename "$(dirname "$f")")
  printf '@@APP %s\n' "$id"
  cat "$f"
  printf '\n'
  for rf in $(ls -1 "$(dirname "$f")/revisions/"*-app.json 2>/dev/null | sort -r | head -n 10); do
    printf '@@REV %s\n' "$(basename "$rf")"
    cat "$rf"
    printf '\n'
  done
  for sf in "$(dirname "$f")/secrets/"*.env; do
    [ -f "$sf" ] || continue
    printf '@@ENV %s\n' "$(basename "$sf" .env)"
    cat "$sf"
    printf '\n'
  done
  if [ -f "$(dirname "$f")/updates.jsonl" ]; then
    printf '@@UPD\n'
    tail -n 30 "$(dirname "$f")/updates.jsonl" 2>/dev/null || true
    printf '\n'
  fi
done
"#
    )
}

#[derive(Clone, Debug, Default)]
pub struct AppsSnapshot {
    pub edge: EdgeStatus,
    pub certs: Vec<String>,
    pub acme_accts: Vec<crate::web::AcmeAcct>,
    pub dns_accts: Vec<crate::web::DnsAcct>,
    pub networks: Vec<String>,
    pub registries: Vec<String>,
    pub apps: Vec<AppRecord>,
    /// 当前正在执行镜像更新/蓝绿切换的容器名 -> 阶段（`pulling`/`starting`/`switching`）
    pub updating: std::collections::HashMap<String, String>,
}

/// 将服务端更新阶段代码转换为统一中文短文案
pub fn updating_stage_label(stage: &str) -> &'static str {
    match stage.trim() {
        "pulling" => "更新中 · 拉取镜像",
        "starting" => "更新中 · 启动新副本",
        "switching" => "更新中 · 切换副本",
        _ => "更新中",
    }
}

pub fn parse_load_output(out: &str) -> AppsSnapshot {
    let mut snap = AppsSnapshot::default();
    let (_, rest) = out.split_once("@@EDGE\n").unwrap_or(("", out));
    let (edge_sec, rest) = rest.split_once("@@CERTS\n").unwrap_or((rest, ""));
    let (certs_sec, rest) = if let Some((c, r)) = rest.split_once("@@ACME\n") {
        (c, r)
    } else {
        rest.split_once("@@APPS\n").unwrap_or((rest, ""))
    };
    let (acme_sec, rest) = if let Some((ac, r2)) = rest.split_once("@@DNS\n") {
        (ac, r2)
    } else {
        ("", rest)
    };
    let (dns_sec, rest) = if let Some((dn, r3)) = rest.split_once("@@NETS\n") {
        (dn, r3)
    } else if let Some((dn, ap)) = rest.split_once("@@APPS\n") {
        (dn, ap)
    } else {
        ("", rest)
    };
    let (nets_sec, rest) = if let Some((nt, r4)) = rest.split_once("@@REGS\n") {
        (nt, r4)
    } else {
        ("", rest)
    };
    let (regs_sec, rest) = if let Some((rg, r5)) = rest.split_once("@@UPDATING\n") {
        (rg, r5)
    } else {
        ("", rest)
    };
    let (updating_sec, apps_sec) = if let Some((up, ap)) = rest.split_once("@@APPS\n") {
        (up, ap)
    } else {
        ("", rest)
    };
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    for line in updating_sec.lines() {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
            if ts > 0 && now_s > 0 && now_s.saturating_sub(ts) > 900 {
                continue;
            }
            let ct = v.get("container").and_then(Value::as_str).unwrap_or("").trim();
            let st = v.get("stage").and_then(Value::as_str).unwrap_or("updating").trim();
            if !ct.is_empty() {
                snap.updating.insert(ct.to_string(), st.to_string());
            }
        }
    }

    for line in nets_sec.lines() {
        let n = line.trim();
        if !n.is_empty() && !matches!(n, "bridge" | "host" | "none") && n != srvdata::EDGE_NET && n != srvdata::IPV6_NET {
            snap.networks.push(n.to_string());
        }
    }
    snap.networks.sort();
    snap.networks.dedup();
    if let Ok(regs) = crate::docker::parse_registries(regs_sec.trim()) {
        for r in regs {
            if !r.host.is_empty() {
                snap.registries.push(r.host);
            }
        }
    }
    snap.registries.sort();
    snap.registries.dedup();

    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(acme_sec.trim()) {
        for x in arr {
            if let (Some(id), Some(ca), Some(email)) = (
                x.get("id").and_then(|v| v.as_str()),
                x.get("ca").and_then(|v| v.as_str()),
                x.get("email").and_then(|v| v.as_str()),
            ) {
                snap.acme_accts.push(crate::web::AcmeAcct { id: id.into(), ca: ca.into(), email: email.into() });
            }
        }
    }
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(dns_sec.trim()) {
        for x in arr {
            if let (Some(id), Some(name), Some(provider)) = (
                x.get("id").and_then(|v| v.as_str()),
                x.get("name").and_then(|v| v.as_str()),
                x.get("provider").and_then(|v| v.as_str()),
            ) {
                snap.dns_accts.push(crate::web::DnsAcct { id: id.into(), name: name.into(), provider: provider.into() });
            }
        }
    }

    if let Some(line) = edge_sec.lines().find(|l| !l.trim().is_empty()) {
        let p: Vec<&str> = line.trim().split('|').collect();
        snap.edge = match p.first().copied().unwrap_or("") {
            "READY" if p.len() >= 4 => EdgeStatus::Ready {
                container: p[1].into(),
                http_port: p[2].parse().unwrap_or(80),
                https_port: p[3].parse().unwrap_or(443),
            },
            "MIGRATE" if p.len() >= 5 => EdgeStatus::NeedsMigration {
                container: p[1].into(),
                project: p[2].into(),
                http_port: p[3].parse().unwrap_or(80),
                https_port: p[4].parse().unwrap_or(443),
            },
            "EXT" if p.len() >= 2 => EdgeStatus::ExternalUnsupported { container: p[1].into() },
            _ => EdgeStatus::Missing,
        };
    }

    for line in certs_sec.lines() {
        let c = line.trim();
        if !c.is_empty() && !c.contains(['/', '\\', '\'', '"', ';', ' ', '\t']) && c != "." && c != ".." {
            if !snap.certs.iter().any(|x| x == c) {
                snap.certs.push(c.to_string());
            }
        }
    }
    snap.certs.sort();

    let mut cur_app: Option<AppRecord> = None;
    let mut mode: Option<&str> = None; // "app" | "rev" | "env"
    let mut env_svc: Option<String> = None;
    let mut buf = String::new();
    let flush = |cur: &mut Option<AppRecord>, mode: &mut Option<&str>, env_svc: &mut Option<String>, buf: &mut String| {
        if let (Some(rec), Some(m)) = (cur.as_mut(), *mode) {
            if m == "upd" {
                for raw in buf.lines() {
                    let line = raw.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
                        let service = v.get("service").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let container = v.get("container").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let old_image = v.get("old_image").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let image = v.get("image").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let old_id = v.get("old_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let new_id = v.get("new_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let zero_downtime = v.get("mode").and_then(Value::as_str) == Some("zero_downtime");
                        if !service.is_empty() || !image.is_empty() {
                            rec.updates.push(AppUpdateEvent {
                                ts,
                                service,
                                container,
                                old_image,
                                image,
                                old_id,
                                new_id,
                                zero_downtime,
                            });
                        }
                    }
                }
                rec.updates.sort_by(|a, b| b.ts.cmp(&a.ts));
            } else if m == "env" {
                if let (Some(spec), Some(sname)) = (rec.spec.as_mut(), env_svc.take())
                    && let Some(svc) = spec.services.iter_mut().find(|s| s.name == sname)
                {
                    for raw in buf.lines() {
                        let line = raw.trim();
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        if let Some((k, v)) = line.split_once('=') {
                            let key = k.trim();
                            if key.is_empty() {
                                continue;
                            }
                            if let Some(entry) = svc.env.iter_mut().find(|e| e.key == key) {
                                entry.value = v.to_string();
                                entry.has_saved = true;
                            } else {
                                svc.env.push(AppEnv {
                                    key: key.to_string(),
                                    value: v.to_string(),
                                    secret: true,
                                    has_saved: true,
                                });
                            }
                        }
                    }
                }
            } else if let Some(spec) = AppSpec::from_json(buf) {
                if m == "app" {
                    rec.spec = Some(spec);
                } else {
                    rec.revisions.push(AppRevision { rev: spec.revision, updated_at: spec.updated_at.clone(), spec });
                }
            }
        }
        buf.clear();
        *mode = None;
        *env_svc = None;
    };

    for line in apps_sec.lines() {
        if line.starts_with("@@APP ") {
            flush(&mut cur_app, &mut mode, &mut env_svc, &mut buf);
            if let Some(rec) = cur_app.take()
                && rec.spec.is_some()
            {
                snap.apps.push(rec);
            }
            cur_app = Some(AppRecord::default());
            mode = Some("app");
        } else if line.starts_with("@@REV ") {
            flush(&mut cur_app, &mut mode, &mut env_svc, &mut buf);
            mode = Some("rev");
        } else if let Some(sname) = line.strip_prefix("@@ENV ") {
            flush(&mut cur_app, &mut mode, &mut env_svc, &mut buf);
            mode = Some("env");
            env_svc = Some(sname.trim().to_string());
        } else if line == "@@UPD" {
            flush(&mut cur_app, &mut mode, &mut env_svc, &mut buf);
            mode = Some("upd");
        } else if mode.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    flush(&mut cur_app, &mut mode, &mut env_svc, &mut buf);
    if let Some(rec) = cur_app.take()
        && rec.spec.is_some()
    {
        snap.apps.push(rec);
    }
    snap.apps.sort_by(|a, b| {
        let ka = a.spec.as_ref().map(|s| s.id.as_str()).unwrap_or("");
        let kb = b.spec.as_ref().map(|s| s.id.as_str()).unwrap_or("");
        ka.cmp(kb)
    });
    snap
}

/// 原子部署/更新应用脚本：写 app.json + 历史快照 + 机密 env + 原生 docker run 编排副本（不走 compose，不污染堆栈页）+ 自动签发缺失 ACME 证书 + OpenResty 事务校验重载
pub fn apply_script(
    spec: &AppSpec,
    edge: &EdgeStatus,
    acme_accts: &[crate::web::AcmeAcct],
    dns_accts: &[crate::web::DnsAcct],
) -> Result<String, String> {
    apply_script_with_sites(spec, edge, acme_accts, dns_accts, &std::collections::HashMap::new())
}

/// 同 `apply_script`，并支持传入网站模块现有的 `SiteSpec` 映射（key 为 `app-<id>-<svc>`），增量合并保留网站侧高级规则
pub fn apply_script_with_sites(
    spec: &AppSpec,
    edge: &EdgeStatus,
    acme_accts: &[crate::web::AcmeAcct],
    dns_accts: &[crate::web::DnsAcct],
    existing_sites: &std::collections::HashMap<String, crate::web::SiteSpec>,
) -> Result<String, String> {
    apply_script_with_sites_opts(spec, edge, acme_accts, dns_accts, existing_sites, false)
}

/// 同 `apply_script_with_sites`，`force_pull = true` 时本次部署对全部副本数 > 0 的服务强制 `docker pull`（不修改 `app.json` 中的拉取策略）
pub fn apply_script_with_sites_opts(
    spec: &AppSpec,
    edge: &EdgeStatus,
    acme_accts: &[crate::web::AcmeAcct],
    dns_accts: &[crate::web::DnsAcct],
    existing_sites: &std::collections::HashMap<String, crate::web::SiteSpec>,
    force_pull: bool,
) -> Result<String, String> {
    spec.validate()?;
    let json_txt = spec.to_json();
    if json_txt.contains("OTTER_APP_EOF") {
        return Err("配置内容包含非法标记".into());
    }

    let dir = spec.dir();
    let internal_net = format!("otter-app-{}", spec.id);
    let w = srvdata::WEB;

    // 为机密环境变量生成 0600 env 文件写入逻辑（空值且 has_saved=true 时保留服务器上原有条目）
    let mut secret_script = String::new();
    for svc in &spec.services {
        let secs: Vec<&AppEnv> = svc.env.iter().filter(|e| !e.key.trim().is_empty() && e.secret).collect();
        if secs.is_empty() {
            continue;
        }
        let env_path = format!("{dir}/secrets/{}.env", svc.name);
        secret_script += &format!("touch '{env_path}' && chmod 600 '{env_path}'\n: > '{env_path}.new' && chmod 600 '{env_path}.new'\n");
        for e in secs {
            let k = e.key.trim();
            if e.value.is_empty() && e.has_saved {
                secret_script += &format!("grep -E '^{k}=' '{env_path}' | head -n 1 >> '{env_path}.new' || true\n");
            } else {
                let line = format!("{k}={}", e.value);
                secret_script += &format!("printf '%s\\n' {} >> '{env_path}.new'\n", quote(&line));
            }
        }
        secret_script += &format!("mv -f '{env_path}.new' '{env_path}'\n");
    }

    // 按服务编排副本：开启单副本零中断且无宿主机端口映射时走「先启新副本 → 健康就绪 → 接入 otter-edge 切流 → 停删旧副本 → 原地重命名」
    let mut run_script = String::from(
        "_ot_upd_files=\"\"\n\
_ot_upd_cleanup() { for _f in $_ot_upd_files; do rm -f \"$_f\" 2>/dev/null || true; done; }\n\
trap _ot_upd_cleanup EXIT\n\
_ot_upd_mark() {\n\
  mkdir -p /var/lib/otter/updating 2>/dev/null || return 0\n\
  _uf=\"/var/lib/otter/updating/$1.json\"\n\
  printf '{\"container\":\"%s\",\"stage\":\"%s\",\"pid\":%s,\"ts\":%s}\\n' \"$1\" \"$2\" \"$$\" \"$(date +%s)\" > \"$_uf\" 2>/dev/null || true\n\
  case \" $_ot_upd_files \" in *\" $_uf \"*) ;; *) _ot_upd_files=\"$_ot_upd_files $_uf\" ;; esac\n\
}\n",
    );
    for svc in &spec.services {
        if (force_pull || svc.pull_policy == "always") && svc.replicas > 0 {
            let cname = format!("otter-app-{}-{}-1", spec.id, svc.name);
            run_script += &format!("_ot_upd_mark {} pulling\n", quote(&cname));
            run_script += &format!("docker pull {}\n", quote(svc.image.trim()));
        }
    }
    // 清理已从应用 spec 中移除的服务容器
    let keep_svcs: Vec<String> = spec.services.iter().map(|s| s.name.clone()).collect();
    run_script += &format!(
        "for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}'); do\n  _sv=$(docker inspect -f '{{{{index .Config.Labels \"otter.service\"}}}}' \"$cid\" 2>/dev/null || true)\n  case \" $_sv \" in\n    {cases}) ;;\n    *) docker rm -f \"$cid\" >/dev/null 2>&1 || true ;;\n  esac\ndone\n",
        id = spec.id,
        cases = if keep_svcs.is_empty() {
            "__NONE__".to_string()
        } else {
            keep_svcs.iter().map(|s| format!("\" {s} \"")).collect::<Vec<_>>().join("|")
        },
    );
    for svc in &spec.services {
        if svc.effective_zero_downtime() {
            let cname = format!("otter-app-{}-{}-1", spec.id, svc.name);
            let tmp_name = format!("{cname}-new");
            let start_new = render_run_replica_opts(spec, svc, 1, &tmp_name, false);
            let start_fresh = render_run_replica(spec, svc, 1);
            let edge_connect = if spec.service_needs_edge(&svc.name) {
                format!(
                    "  docker network connect --alias {} {} {}\n  sleep 2\n",
                    quote(&svc.edge_alias(&spec.id)),
                    quote(srvdata::EDGE_NET),
                    quote(&tmp_name),
                )
            } else {
                String::new()
            };
            let port_check = if svc.container_port > 0 {
                format!(
                    r#"      _ip=$(docker inspect -f '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}} {{{{end}}}}' {tmp_q} 2>/dev/null | awk '{{print $1}}')
      if [ -n "$_ip" ]; then
        if command -v nc >/dev/null 2>&1; then
          if nc -z -w 1 "$_ip" {cport} >/dev/null 2>&1 && [ "$_i" -ge 2 ]; then _zd_ok=1; break; fi
        elif command -v bash >/dev/null 2>&1; then
          if timeout 1 bash -c "exec 3<>/dev/tcp/$_ip/{cport}" >/dev/null 2>&1 && [ "$_i" -ge 2 ]; then _zd_ok=1; break; fi
        elif [ "$_i" -ge 3 ]; then
          _zd_ok=1; break
        fi
      elif [ "$_i" -ge 3 ]; then
        _zd_ok=1; break
      fi"#,
                    tmp_q = quote(&tmp_name),
                    cport = svc.container_port,
                )
            } else {
                "      if [ \"$_i\" -ge 3 ]; then _zd_ok=1; break; fi".to_string()
            };
            run_script += &format!(
                r#"if docker inspect {cname_q} >/dev/null 2>&1; then
  _ot_upd_mark {cname_q} starting
  docker rm -f {tmp_q} >/dev/null 2>&1 || true
{start_new}
  _zd_ok=0
  for _i in $(seq 1 60); do
    _st=$(docker inspect -f '{{{{.State.Status}}}}' {tmp_q} 2>/dev/null || echo dead)
    if [ "$_st" = "exited" ] || [ "$_st" = "dead" ]; then break; fi
    _hl=$(docker inspect -f '{{{{if .State.Health}}}}{{{{.State.Health.Status}}}}{{{{else}}}}none{{{{end}}}}' {tmp_q} 2>/dev/null || echo none)
    if [ "$_st" = "running" ]; then
      if [ "$_hl" = "healthy" ]; then
        _zd_ok=1
        break
      elif [ "$_hl" = "none" ]; then
{port_check}
      fi
    fi
    if [ "$_hl" = "unhealthy" ]; then break; fi
    sleep 1
  done
  if [ "$_zd_ok" != "1" ]; then
    docker rm -f {tmp_q} >/dev/null 2>&1 || true
    echo "服务 {svc_name} 新副本未通过就绪检查，已中止切流并保留旧副本运行" >&2
    exit 1
  fi
  _ot_upd_mark {cname_q} switching
{edge_connect}  docker stop -t 30 {cname_q} >/dev/null 2>&1 || true
  docker rm -f {cname_q} >/dev/null 2>&1 || true
  docker rename {tmp_q} {cname_q}
  for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}' --filter 'label=otter.service={svc_name}'); do
    _cn=$(docker inspect -f '{{{{.Name}}}}' "$cid" 2>/dev/null | sed 's|^/||')
    [ "$_cn" = {cname_q} ] || docker rm -f "$cid" >/dev/null 2>&1 || true
  done
else
{start_fresh}
fi
"#,
                cname_q = quote(&cname),
                tmp_q = quote(&tmp_name),
                id = spec.id,
                svc_name = svc.name,
            );
        } else {
            run_script += &format!(
                "for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}' --filter 'label=otter.service={svc_name}'); do docker rm -f \"$cid\" >/dev/null 2>&1 || true; done\n",
                id = spec.id,
                svc_name = svc.name,
            );
            for idx in 1..=svc.replicas {
                run_script += &render_run_replica(spec, svc, idx);
                run_script.push('\n');
            }
        }
    }

    // 自动申请缺失的 ACME 证书（复用 websites/certs/ 与 otter-helper cert issue，签发后纳入 renew.sh 自动续期）
    let mut cert_issue_script = String::new();
    if let EdgeStatus::Ready { container, http_port, .. } = edge {
        let mut issued_names = std::collections::HashSet::new();
        for svc in &spec.services {
            for d in svc.domains.iter().filter(|d| d.auto_cert && !d.host.trim().is_empty()) {
                let cname = d.effective_cert();
                if cname.is_empty() || !issued_names.insert(cname.clone()) {
                    continue;
                }
                let dns_opt = if d.acme_dns.trim().is_empty() {
                    None
                } else {
                    Some(
                        dns_accts
                            .iter()
                            .find(|x| x.id == d.acme_dns.trim())
                            .cloned()
                            .unwrap_or_else(|| crate::web::DnsAcct {
                                id: d.acme_dns.trim().to_string(),
                                name: d.acme_dns.trim().to_string(),
                                provider: String::new(),
                            }),
                    )
                };
                let method = if dns_opt.is_some() { "dns" } else { "http" };
                let ca = if d.acme_ca.trim() == "zerossl" { "zerossl" } else { "letsencrypt" };
                let req = crate::web::IssueReq {
                    name: cname.clone(),
                    domains: vec![d.host.trim().to_string()],
                    email: d.acme_email.trim().to_string(),
                    ca: ca.into(),
                    method: method.into(),
                    dns: dns_opt,
                    staging: false,
                    auto: true,
                };
                let sub = crate::web::issue_job_script(&req, acme_accts)?;
                // HTTP-01 验证前先写临时 80 端口 ACME webroot 配置并重载 OpenResty，确保验证通畅
                let pre_http = if method == "http" {
                    let host = d.host.trim();
                    let tmp_cf = format!("{w}/conf/conf.d/app-{}-{}-acme-tmp.conf", spec.id, svc.name);
                    format!(
                        "  cat >'{tmp_cf}' <<'OTTER_ACME_TMP_EOF'\nserver {{\n    listen {http_port};\n    server_name {host};\n    location ^~ /.well-known/acme-challenge/ {{ root /www/acme; }}\n}}\nOTTER_ACME_TMP_EOF\n  docker exec {ct} openresty -s reload >/dev/null 2>&1 || docker exec {ct} nginx -s reload >/dev/null 2>&1 || true\n",
                        ct = quote(container),
                    )
                } else {
                    String::new()
                };
                let cleanup_http = if method == "http" {
                    let tmp_cf = format!("{w}/conf/conf.d/app-{}-{}-acme-tmp.conf", spec.id, svc.name);
                    format!("  rm -f '{tmp_cf}'\n")
                } else {
                    String::new()
                };
                cert_issue_script += &format!(
                    "if [ ! -f '{w}/certs/{cname}/fullchain.pem' ]; then\n{pre_http}  (\n{sub}\n  )\n{cleanup_http}fi\n"
                );
            }
        }
    }

    // OpenResty 站点同步（仅当 EdgeStatus::Ready 且有需要管理的域名或需清理旧 app-<id>-*.conf）
    let nginx_sync = match edge {
        EdgeStatus::Ready { container, http_port, https_port } => {
            let mut writes = String::new();
            for svc in &spec.services {
                for (sname, conf) in render_domain_nginx_confs_with_existing(spec, svc, *http_port, *https_port, existing_sites) {
                    let cf = format!("{w}/conf/conf.d/{sname}.conf");
                    writes += &format!("cat >'{cf}' <<'OTTER_APP_EOF'\n{conf}OTTER_APP_EOF\nchmod 640 '{cf}'\n");
                }
            }
            format!(
                r#"
BAK_DIR=$(mktemp -d)
cp -a '{w}'/conf/conf.d/app-{id}-*.conf "$BAK_DIR/" 2>/dev/null || true
rm -f '{w}'/conf/conf.d/app-{id}-*.conf
{writes}
if ! docker exec {ct} openresty -t >/dev/null 2>&1 && ! docker exec {ct} nginx -t >/dev/null 2>&1; then
  rm -f '{w}'/conf/conf.d/app-{id}-*.conf
  cp -a "$BAK_DIR"/app-{id}-*.conf '{w}/conf/conf.d/' 2>/dev/null || true
  rm -rf "$BAK_DIR"
  echo "OpenResty 配置校验失败，已回滚站点配置" >&2
  exit 1
fi
docker exec {ct} openresty -s reload >/dev/null 2>&1 || docker exec {ct} nginx -s reload >/dev/null 2>&1 || true
rm -rf "$BAK_DIR"
"#,
                id = spec.id,
                ct = quote(container),
            )
        }
        _ => {
            if spec.services.iter().any(|s| s.has_public_domains()) {
                return Err("请先在顶部完成 OpenResty 边缘网络迁移（或安装 OpenResty）后再绑定域名".into());
            }
            String::new()
        }
    };

    let ensure_ipv6_net = if spec.services.iter().any(|s| s.ipv6) {
        format!("{}\n", srvdata::ensure_ipv6_net_script())
    } else {
        String::new()
    };
    let update_sync = render_auto_update_sync(spec);
    Ok(format!(
        r#"{lock}
set -e
mkdir -p '{dir}/revisions' '{dir}/secrets'
chmod 750 '{dir}' '{dir}/revisions'
chmod 700 '{dir}/secrets'
docker network inspect '{internal_net}' >/dev/null 2>&1 || docker network create '{internal_net}' >/dev/null
{ensure_edge_net}
{ensure_ipv6_net}{secret_script}
cat >'{dir}/app.json.tmp' <<'OTTER_APP_EOF'
{json_txt}OTTER_APP_EOF
chmod 640 '{dir}/app.json.tmp' && mv -f '{dir}/app.json.tmp' '{dir}/app.json'
cp -f '{dir}/app.json' '{dir}/revisions/{rev:04}-app.json'
{run_script}{cert_issue_script}{nginx_sync}{update_sync}"#,
        lock = srvdata::lock_or_fail(),
        rev = spec.revision,
        ensure_edge_net = srvdata::ensure_edge_net_script(),
    ))
}

/// 将应用内某个服务的镜像一键回退到旧镜像（支持浮动标签本地 ID 回退，以及版本号标签回退并同步回写 app.json）
pub fn rollback_image_script(spec: &AppSpec, svc_name: &str, image: &str, old_image: &str, target_old_id: &str) -> Result<String, String> {
    let mut spec_run = spec.clone();
    let svc_idx = spec_run
        .services
        .iter()
        .position(|s| s.name == svc_name)
        .ok_or_else(|| format!("应用中未找到服务 {svc_name}"))?;
    let is_tag_rb = !old_image.trim().is_empty() && old_image.trim() != image.trim();
    let target_img = if is_tag_rb {
        old_image.trim().to_string()
    } else if !image.trim().is_empty() {
        image.trim().to_string()
    } else {
        spec_run.services[svc_idx].image.trim().to_string()
    };
    if target_img.is_empty() {
        return Err("镜像名不能为空".into());
    }
    let old_id = target_old_id.trim().trim_start_matches("sha256:");
    if !is_tag_rb && (old_id.len() < 6 || !old_id.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err("无效的历史镜像 ID".into());
    }
    let prev_img = spec_run.services[svc_idx].image.clone();
    if is_tag_rb {
        spec_run.services[svc_idx].image = target_img.clone();
    }
    let svc = &spec_run.services[svc_idx];
    let cname = format!("otter-app-{}-{}-1", spec_run.id, svc.name);
    let upd_file = format!("{}/{}/updates.jsonl", srvdata::APPS, spec_run.id);
    let prepare_img = if is_tag_rb {
        if old_id.len() >= 6 && old_id.chars().all(|c| c.is_ascii_hexdigit()) {
            format!(
                "if docker image inspect {old_q} >/dev/null 2>&1; then\n  docker tag {old_q} {img_q}\nelif ! docker image inspect {img_q} >/dev/null 2>&1; then\n  docker pull {img_q}\nfi\n",
                old_q = quote(old_id),
                img_q = quote(&target_img),
            )
        } else {
            format!("if ! docker image inspect {img_q} >/dev/null 2>&1; then\n  docker pull {img_q}\nfi\n", img_q = quote(&target_img))
        }
    } else {
        format!(
            "if ! docker image inspect {old_q} >/dev/null 2>&1; then\n  echo \"目标镜像 {old_id} 已被清理，无法回退\" >&2\n  exit 1\nfi\ndocker tag {old_q} {img_q}\n",
            old_q = quote(old_id),
            img_q = quote(&target_img),
        )
    };
    let mut script = format!(
        r#"set -euo pipefail
{lock}
_cur_id=$(docker image inspect -f '{{{{.Id}}}}' {prev_q} 2>/dev/null | sed 's/^sha256://' | cut -c1-12 || true)
{prepare_img}_new_id=$(docker image inspect -f '{{{{.Id}}}}' {img_q} 2>/dev/null | sed 's/^sha256://' | cut -c1-12 || true)
_ot_upd_files=""
_ot_upd_cleanup() {{ for _f in $_ot_upd_files; do rm -f "$_f" 2>/dev/null || true; done; }}
trap _ot_upd_cleanup EXIT
_ot_upd_mark() {{
  mkdir -p /var/lib/otter/updating 2>/dev/null || return 0
  _uf="/var/lib/otter/updating/$1.json"
  printf '{{"container":"%s","stage":"%s","pid":%s,"ts":%s}}\n' "$1" "$2" "$$" "$(date +%s)" > "$_uf" 2>/dev/null || true
  case " $_ot_upd_files " in *" $_uf "*) ;; *) _ot_upd_files="$_ot_upd_files $_uf" ;; esac
}}
"#,
        lock = srvdata::lock_or_fail(),
        prev_q = quote(&prev_img),
        img_q = quote(&target_img),
    );
    if svc.effective_zero_downtime() {
        let tmp_name = format!("{cname}-new");
        let start_new = render_run_replica_opts(&spec_run, svc, 1, &tmp_name, false);
        let start_fresh = render_run_replica(&spec_run, svc, 1);
        let edge_connect = if spec_run.service_needs_edge(&svc.name) {
            format!(
                "  docker network connect --alias {} {} {}\n  sleep 2\n",
                quote(&svc.edge_alias(&spec_run.id)),
                quote(srvdata::EDGE_NET),
                quote(&tmp_name),
            )
        } else {
            String::new()
        };
        let port_check = if svc.container_port > 0 {
            format!(
                r#"      _ip=$(docker inspect -f '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}} {{{{end}}}}' {tmp_q} 2>/dev/null | awk '{{print $1}}')
      if [ -n "$_ip" ]; then
        if command -v nc >/dev/null 2>&1; then
          if nc -z -w 1 "$_ip" {cport} >/dev/null 2>&1 && [ "$_i" -ge 2 ]; then _zd_ok=1; break; fi
        elif command -v bash >/dev/null 2>&1; then
          if timeout 1 bash -c "exec 3<>/dev/tcp/$_ip/{cport}" >/dev/null 2>&1 && [ "$_i" -ge 2 ]; then _zd_ok=1; break; fi
        elif [ "$_i" -ge 3 ]; then
          _zd_ok=1; break
        fi
      elif [ "$_i" -ge 3 ]; then
        _zd_ok=1; break
      fi"#,
                tmp_q = quote(&tmp_name),
                cport = svc.container_port,
            )
        } else {
            "      if [ \"$_i\" -ge 3 ]; then _zd_ok=1; break; fi".to_string()
        };
        script += &format!(
            r#"if docker inspect {cname_q} >/dev/null 2>&1; then
  _ot_upd_mark {cname_q} starting
  docker rm -f {tmp_q} >/dev/null 2>&1 || true
{start_new}
  _zd_ok=0
  for _i in $(seq 1 60); do
    _st=$(docker inspect -f '{{{{.State.Status}}}}' {tmp_q} 2>/dev/null || echo dead)
    if [ "$_st" = "exited" ] || [ "$_st" = "dead" ]; then break; fi
    _hl=$(docker inspect -f '{{{{if .State.Health}}}}{{{{.State.Health.Status}}}}{{{{else}}}}none{{{{end}}}}' {tmp_q} 2>/dev/null || echo none)
    if [ "$_st" = "running" ]; then
      if [ "$_hl" = "healthy" ]; then
        _zd_ok=1
        break
      elif [ "$_hl" = "none" ]; then
{port_check}
      fi
    fi
    if [ "$_hl" = "unhealthy" ]; then break; fi
    sleep 1
  done
  if [ "$_zd_ok" != "1" ]; then
    docker rm -f {tmp_q} >/dev/null 2>&1 || true
    echo "服务 {svc_name} 回退副本未通过就绪检查，已中止切流并保留原副本运行" >&2
    exit 1
  fi
  _ot_upd_mark {cname_q} switching
{edge_connect}  docker stop -t 30 {cname_q} >/dev/null 2>&1 || true
  docker rm -f {cname_q} >/dev/null 2>&1 || true
  docker rename {tmp_q} {cname_q}
else
{start_fresh}
fi
"#,
            cname_q = quote(&cname),
            tmp_q = quote(&tmp_name),
            svc_name = svc.name,
        );
    } else {
        script += &format!(
            "for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}' --filter 'label=otter.service={svc_name}'); do docker rm -f \"$cid\" >/dev/null 2>&1 || true; done\n",
            id = spec_run.id,
            svc_name = svc.name,
        );
        for idx in 1..=svc.replicas.max(1) {
            script += &render_run_replica(&spec_run, svc, idx);
            script.push('\n');
        }
    }
    if is_tag_rb {
        let dir = format!("{}/{}", srvdata::APPS, spec_run.id);
        let mut json_txt = spec_run.to_json();
        if !json_txt.ends_with('\n') {
            json_txt.push('\n');
        }
        script += &format!(
            "cat >'{dir}/app.json.tmp' <<'OTTER_APP_RB_EOF'\n{json_txt}OTTER_APP_RB_EOF\nchmod 640 '{dir}/app.json.tmp' && mv -f '{dir}/app.json.tmp' '{dir}/app.json'\n",
        );
    }
    let zd_mode = if svc.effective_zero_downtime() { "zero_downtime" } else { "recreate" };
    script += &format!(
        "mkdir -p \"$(dirname {uf})\" 2>/dev/null || true\nprintf '{{\"ts\":%s,\"service\":\"%s\",\"container\":\"%s\",\"old_image\":\"%s\",\"image\":\"%s\",\"old_id\":\"%s\",\"new_id\":\"%s\",\"mode\":\"%s\"}}\\n' \"$(date +%s)\" {svc_q} {cn_q} {prev_q} {img_q} \"$_cur_id\" \"$_new_id\" {zd_mode} >> {uf} 2>/dev/null || true\n",
        uf = quote(&upd_file),
        svc_q = quote(&svc.name),
        cn_q = quote(&cname),
        prev_q = quote(&prev_img),
        img_q = quote(&target_img),
    );
    Ok(script)
}

/// 仅原子更新 `app.json` 元数据（如应用名称、各服务日志归档配置），不触碰容器、证书或 OpenResty，耗时约 50ms。
pub fn save_spec_only_script(spec: &AppSpec) -> Result<String, String> {
    spec.validate()?;
    let dir = format!("{}/{}", srvdata::APPS, spec.id);
    let mut json_txt = spec.to_json();
    if !json_txt.ends_with('\n') {
        json_txt.push('\n');
    }
    Ok(format!(
        r#"set -e
{lock}
mkdir -p '{dir}'
cat >'{dir}/app.json.tmp' <<'OTTER_APP_EOF'
{json_txt}OTTER_APP_EOF
chmod 640 '{dir}/app.json.tmp' && mv -f '{dir}/app.json.tmp' '{dir}/app.json'
"#,
        lock = srvdata::lock_or_fail(),
    ))
}

/// 删除应用（按 label 移除全部应用副本容器、删除内部网络、清理关联 OpenResty 站点配置并重载、删除 `/opt/otter/apps/<id>`）
pub fn delete_script(app_id: &str, edge: &EdgeStatus) -> Result<String, String> {
    if !srvdata::valid_name(app_id) {
        return Err("无效的应用标识".into());
    }
    let dir = format!("{}/{app_id}", srvdata::APPS);
    let internal_net = format!("otter-app-{app_id}");
    let w = srvdata::WEB;
    let reload = match edge {
        EdgeStatus::Ready { container, .. } | EdgeStatus::NeedsMigration { container, .. } => format!(
            "rm -f '{w}'/conf/conf.d/app-{app_id}-*.conf\ndocker exec {ct} openresty -s reload >/dev/null 2>&1 || docker exec {ct} nginx -s reload >/dev/null 2>&1 || true\n",
            ct = quote(container)
        ),
        _ => format!("rm -f '{w}'/conf/conf.d/app-{app_id}-*.conf\n"),
    };
    Ok(format!(
        r#"{lock}
set -e
for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={app_id}'); do
  docker rm -f "$cid" >/dev/null 2>&1 || true
done
docker network rm '{internal_net}' >/dev/null 2>&1 || true
{reload}
rm -rf '{dir}'
"#,
        lock = srvdata::lock_or_fail(),
    ))
}

/// 一键平滑迁移旧版 `host` 网络的 `otter-openresty` 到 `otter-edge` bridge 网络（含预检、防火墙放行、探活与自动回滚）
pub fn migrate_openresty_to_edge_script(container: &str, project: &str, http_port: u16, https_port: u16) -> Result<String, String> {
    if !srvdata::valid_name(project) {
        return Err("无效的 OpenResty 堆栈名称".into());
    }
    let comp_dir = srvdata::compose_dir(project);
    let edge = srvdata::EDGE_NET;
    let w = srvdata::WEB;
    let ensure_edge_net = srvdata::ensure_edge_net_script();
    let allow_edge_fw = crate::firewall::allow_edge_bridge_script();
    Ok(format!(
        r#"{lock}
set -e
COMP='{comp_dir}/compose.yml'
[ -f "$COMP" ] || {{ echo "未找到 OpenResty compose 文件: $COMP" >&2; exit 1; }}

# 1. 迁移前预检：扫描旧站点指向 127.0.0.1 / localhost 的反代端口，拦截仅绑定 loopback 的上游
LOCAL_PORTS=$(awk '
  /^[[:space:]]*#/ {{ next }}
  {{
    line = $0
    sub(/#.*$/, "", line)
    while (match(line, /proxy_pass[[:space:]]+https?:\/\/(127\.0\.0\.1|localhost):[0-9]+/)) {{
      s = substr(line, RSTART, RLENGTH)
      sub(/.*:/, "", s)
      print s
      line = substr(line, RSTART + RLENGTH)
    }}
  }}
' '{w}'/conf/conf.d/*.conf 2>/dev/null | sort -u)

ACTIVE_PORTS=""
LOOPBACK_ONLY=""
if [ -n "$LOCAL_PORTS" ] && command -v ss >/dev/null 2>&1; then
  for p in $LOCAL_PORTS; do
    st=$(ss -ltnH "sport = :$p" 2>/dev/null | awk '
      {{
        addr = $4
        sub(/:[0-9]+$/, "", addr)
        if (addr == "127.0.0.1" || addr == "127.0.0.1%lo" || addr == "[::1]" || addr == "::1") has_lo = 1
        else if (addr != "") has_non_lo = 1
      }}
      END {{
        if (has_lo && !has_non_lo) print "LOOPBACK_ONLY"
        else if (has_lo || has_non_lo) print "OK"
        else print "NONE"
      }}
    ')
    if [ "$st" = "LOOPBACK_ONLY" ]; then
      sites=$(grep -El "proxy_pass[[:space:]]+https?://(127\.0\.0\.1|localhost):$p([^0-9]|$)" '{w}'/conf/conf.d/*.conf 2>/dev/null | xargs -r -n1 basename 2>/dev/null | tr '\n' ',' | sed 's/,$//')
      LOOPBACK_ONLY="${{LOOPBACK_ONLY}}  - 端口 ${{p}}（站点: ${{sites:-未知}}）
"
    elif [ "$st" = "OK" ]; then
      ACTIVE_PORTS="$ACTIVE_PORTS $p"
    fi
  done
fi
if [ -n "$LOOPBACK_ONLY" ]; then
  printf '迁移已中止：以下上游仅监听在 127.0.0.1，切换至 %s 后容器将无法访问：\n%s请先将对应服务监听地址改为 0.0.0.0（或接入 %s 网络）后再重试。\n' '{edge}' "$LOOPBACK_ONLY" '{edge}' >&2
  exit 1
fi

# 2. 创建共享边缘网络（固定网桥名）并放行宿主机防火墙来自该网桥的入站流量
{ensure_edge_net}
{allow_edge_fw}

# 3. 持久化备份 compose.yml 与 conf.d（迁移成功后保留，便于人工回溯）
BAK_COMP="$COMP.bak-host"
BAK_CONF='{w}/conf/conf.d.bak-host'
cp -f "$COMP" "$BAK_COMP"
rm -rf "$BAK_CONF"
mkdir -p "$BAK_CONF"
cp -a '{w}'/conf/conf.d/*.conf "$BAK_CONF/" 2>/dev/null || true

rollback() {{
  cp -f "$BAK_COMP" "$COMP"
  cp -a "$BAK_CONF"/*.conf '{w}/conf/conf.d/' 2>/dev/null || true
  docker compose -p '{project}' -f "$COMP" up -d --force-recreate >/dev/null 2>&1 || true
}}

# 4. 把旧站点里反代本机 127.0.0.1 / localhost 的目标平滑改写为 host.docker.internal
for f in '{w}'/conf/conf.d/*.conf; do
  [ -f "$f" ] || continue
  sed -i.tmp -E 's#(proxy_pass[[:space:]]+https?://)(127\.0\.0\.1|localhost)(:[0-9]+)#\1host.docker.internal\3#g' "$f" && rm -f "$f.tmp"
done

# 5. 重写 compose.yml：移除 network_mode: host，加入显式端口映射、host-gateway 与 otter-edge 网络
awk -v hp="{http_port}" -v hsp="{https_port}" -v net="{edge}" '
/^[[:space:]]*network_mode:[[:space:]]*host/ {{
  print "    ports:"
  print "      - \"" hp ":" hp "\""
  print "      - \"" hsp ":" hsp "\""
  print "    extra_hosts:"
  print "      - \"host.docker.internal:host-gateway\""
  print "    networks:"
  print "      - " net
  next
}}
{{ print }}
END {{
  print "networks:"
  print "  " net ":"
  print "    external: true"
}}
' "$BAK_COMP" > "$COMP.new"
mv -f "$COMP.new" "$COMP"

if ! docker compose -p '{project}' -f "$COMP" up -d --force-recreate; then
  rollback
  echo "重建 OpenResty 失败，已自动回滚至原 host 网络" >&2
  exit 1
fi
sleep 1
if ! docker exec {ct} openresty -t >/dev/null 2>&1 && ! docker exec {ct} nginx -t >/dev/null 2>&1; then
  rollback
  echo "迁移后 OpenResty 配置测试失败，已自动回滚至原 host 网络" >&2
  exit 1
fi

# 6. 迁移后真实上游连通性探活：确保原先可访问的本机端口在容器内经 host.docker.internal 同样可达
FAILED_PORTS=""
for p in $ACTIVE_PORTS; do
  if ! docker exec {ct} sh -c '
    if command -v nc >/dev/null 2>&1; then
      nc -z -w 2 host.docker.internal "$1" >/dev/null 2>&1
    elif command -v resty >/dev/null 2>&1; then
      resty -e "local s=ngx.socket.tcp(); s:settimeout(2000); local ok=s:connect(\"host.docker.internal\", tonumber(arg[1])); if ok then s:close() else os.exit(1) end" "$1" >/dev/null 2>&1
    else
      exit 0
    fi
  ' _ "$p"; then
    FAILED_PORTS="$FAILED_PORTS $p"
  fi
done
if [ -n "$FAILED_PORTS" ]; then
  rollback
  echo "迁移后容器无法连通上游端口 ($FAILED_PORTS )，可能仍被宿主机防火墙（如 nftables/iptables）拦截，已自动回滚至原 host 网络" >&2
  exit 1
fi
"#,
        lock = srvdata::lock_or_fail(),
        ct = quote(container),
    ))
}

// ============================================================================
// 从现有容器 / 堆栈一键迁入「应用（App）」
// ============================================================================

/// 从现有 OpenResty 站点配置中识别出的待接管域名预览
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDomainPreview {
    /// 域名（如 `tally.puzizi.cn`）
    pub host: String,
    /// 引用的证书目录名（位于 `/opt/otter/websites/certs/<cert>`，空表示仅 HTTP）
    pub cert: String,
    /// 是否强制 HTTPS（检测到 `return 301 https://` 等跳转）
    pub force_https: bool,
    /// 命中的反代目标端口（如 `3103`）
    pub proxy_port: u16,
    /// 对应的旧站点文件名（不含路径，如 `tally.puzizi.cn.conf`）
    pub conf_file: String,
    /// 是否检测到自定义高级 Nginx 指令（如 `access_by_lua` / `upstream` / `sub_filter` 等）
    pub has_custom_directives: bool,
}

/// 单个可迁入的现有容器候选项
#[derive(Clone, Debug, PartialEq)]
pub struct ImportCandidate {
    /// 源容器名（不含前导 `/`）
    pub container_name: String,
    /// 所属 Docker Compose project（非 Compose 容器为空）
    pub compose_project: String,
    /// 所属 Docker Compose service（非 Compose 容器为空）
    pub compose_service: String,
    /// 容器镜像
    pub image: String,
    /// 容器状态（如 `running`）
    pub status: String,
    /// 启动命令（已转为可安全拆分的 shell 参数串）
    pub command: String,
    /// 容器内监听端口（从 PortBindings / ExposedPorts 推断，0 表示无端口）
    pub container_port: u16,
    /// 宿主机映射端口列表（升序去重，如 `[3103]`）
    pub host_ports: Vec<u16>,
    /// 环境变量 key 列表（绝不含明文值，迁入时在服务器本地抽取）
    pub env_keys: Vec<String>,
    pub env_vars: Vec<(String, String)>,
    /// 挂载列表（volume / bind + read_only）
    pub mounts: Vec<AppMount>,
    /// 重启策略（`unless-stopped` | `always` | `on-failure` | `no`）
    pub restart_policy: String,
    /// CPU 核数限制
    pub cpu_limit: Option<f64>,
    /// 内存限制（MB）
    pub memory_mb: Option<u64>,
    /// 保留的外部 Docker 网络（已排除 `bridge` / `host` / `none` / `otter-edge`）
    pub extra_networks: Vec<String>,
    /// 推断的健康检查配置
    pub health: AppHealth,
    /// 健康检查是否完全来自镜像 Dockerfile 内置（未在容器/Compose 中额外覆盖）
    pub health_from_image: bool,
    /// 镜像内置健康检查的简明摘要（用于「跟随镜像内置」时展示）
    pub builtin_health_summary: String,
    /// 从 `/opt/otter/docker/update.json` 继承的原容器自动更新配置
    pub auto_update: AppAutoUpdate,
    /// 归并后的关联域名列表（按宿主机端口或容器名匹配）
    pub domains: Vec<ImportDomainPreview>,
    /// 将被归档接管的旧站点 `.conf` 文件名列表（去重排序）
    pub legacy_conf_files: Vec<String>,
    /// 风险与注意事项提示
    pub warnings: Vec<String>,
}

/// 用户确认后的单服务迁入计划
#[derive(Clone, Debug, PartialEq)]
pub struct ImportPlan {
    /// 目标应用配置（包含单个待迁入服务）
    pub spec: AppSpec,
    /// 源容器名（用于服务器本地抽取机密 Env 及切流后停止旧容器）
    pub source_container: String,
    /// 将被归档移走的旧站点 `.conf` 文件名列表（仅文件名，不含路径）
    pub legacy_conf_files: Vec<String>,
    /// true = 先停旧容器再启新容器（适合有可写挂载/SQLite/独占锁服务）；false = 热切换（先启新容器就绪后再切流并停旧容器）
    pub stop_old_first: bool,
    /// true = 将新服务增量迁入已有应用（`spec.services.last()` 为本次新增服务）；false = 创建全新应用
    pub append_to_existing: bool,
}

/// 判断容器是否属于可迁入的业务容器（默认排除 `otter.managed=app/websites/db` 及常见数据库/基础设施容器）
pub fn is_importable_container(name: &str, image: &str, otter_managed: &str) -> bool {
    let managed = otter_managed.trim().to_ascii_lowercase();
    if matches!(managed.as_str(), "app" | "websites" | "db") {
        return false;
    }
    let cname = name.trim().trim_start_matches('/').to_ascii_lowercase();
    if cname.is_empty()
        || cname.starts_with("otter-app-")
        || cname == "otter-openresty"
        || cname.starts_with("otter-db-")
    {
        return false;
    }
    let img_no_digest = image.trim().split('@').next().unwrap_or("");
    let img_no_tag = match img_no_digest.rsplit_once(':') {
        Some((before, after)) if !after.contains('/') => before,
        _ => img_no_digest,
    };
    let repo = img_no_tag.rsplit('/').next().unwrap_or(img_no_tag).to_ascii_lowercase();
    const BLOCKED: &[&str] = &[
        "openresty",
        "nginx",
        "watchtower",
        "postgres",
        "postgresql",
        "postgis",
        "timescaledb",
        "mysql",
        "mariadb",
        "redis",
        "valkey",
        "keydb",
        "mongo",
        "mongodb",
    ];
    for tok in BLOCKED {
        let match_tok = |s: &str| {
            s == *tok
                || s.starts_with(&format!("{tok}-"))
                || s.starts_with(&format!("{tok}_"))
                || s.ends_with(&format!("-{tok}"))
                || s.ends_with(&format!("_{tok}"))
        };
        if match_tok(&repo) || match_tok(&cname) {
            return false;
        }
    }
    true
}

fn sanitize_otter_name(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_start_matches(['.', '-']).trim_end_matches('-');
    if trimmed.is_empty() || !srvdata::valid_name(trimmed) {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn join_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl ImportCandidate {
    /// 是否存在可写存储挂载（排除只读 `/etc/localtime` 时区挂载）
    pub fn has_writable_mounts(&self) -> bool {
        self.mounts.iter().any(|m| {
            !m.read_only
                && !m.source.trim().is_empty()
                && !m.target.trim().is_empty()
                && m.target.trim() != "/etc/localtime"
        })
    }

    /// 默认切流策略：存在可写挂载时默认先停旧后启新，无状态/仅只读挂载时默认热切换
    pub fn default_stop_old_first(&self) -> bool {
        self.has_writable_mounts()
    }

    pub fn suggested_app_id(&self) -> String {
        let base = if !self.compose_project.trim().is_empty() {
            self.compose_project.as_str()
        } else {
            self.container_name.as_str()
        };
        sanitize_otter_name(base, "imported-app")
    }

    pub fn suggested_service_name(&self) -> String {
        let base = if !self.compose_service.trim().is_empty() {
            self.compose_service.as_str()
        } else {
            self.container_name.as_str()
        };
        sanitize_otter_name(base, "web")
    }

    /// 生成默认迁入草稿 `AppSpec`：
    /// - `host_port = 0`（去掉宿主机端口映射，改走 `otter-edge`）
    /// - 保留 `extra_networks`（维持与现有 DB/Redis 等外部网络直连）
    /// - 所有环境变量默认标记 `secret = true, has_saved = true`（明文值不回传客户端，迁入时服务器本地抽取）
    /// - 有可写挂载时 `zero_downtime = false`；无状态或仅只读挂载时默认 `zero_downtime = true`
    pub fn to_default_app_spec(&self) -> AppSpec {
        let app_id = self.suggested_app_id();
        let app_name = if !self.compose_project.trim().is_empty() {
            self.compose_project.trim().to_string()
        } else {
            self.container_name.trim().to_string()
        };
        let svc_name = self.suggested_service_name();

        let mut sync_timezone = false;
        let mut mounts = Vec::new();
        for m in &self.mounts {
            if m.target.trim() == "/etc/localtime" {
                sync_timezone = true;
                continue;
            }
            mounts.push(m.clone());
        }

        let mut seen_hosts = std::collections::HashSet::new();
        let mut domains = Vec::new();
        for d in &self.domains {
            let host = d.host.trim();
            if host.is_empty() || !seen_hosts.insert(host.to_ascii_lowercase()) {
                continue;
            }
            domains.push(AppDomain {
                host: host.to_string(),
                routes: vec![AppProxyRoute::for_service("/", &svc_name)],
                cert: d.cert.clone(),
                force_https: !d.cert.trim().is_empty() && d.force_https,
                ..Default::default()
            });
        }

        let env = if !self.env_vars.is_empty() {
            self.env_vars
                .iter()
                .map(|(k, v)| AppEnv {
                    key: k.clone(),
                    value: v.clone(),
                    secret: true,
                    has_saved: false,
                })
                .collect()
        } else {
            self.env_keys
                .iter()
                .map(|k| AppEnv {
                    key: k.clone(),
                    value: String::new(),
                    secret: true,
                    has_saved: true,
                })
                .collect()
        };

        let restart_policy = match self.restart_policy.as_str() {
            "always" | "on-failure" | "no" | "unless-stopped" => self.restart_policy.clone(),
            _ => "unless-stopped".into(),
        };

        let mut svc = AppService {
            name: svc_name,
            image: self.image.clone(),
            replicas: 1,
            container_port: self.container_port,
            host_port: 0,
            domains,
            env,
            mounts,
            cpu_limit: self.cpu_limit,
            memory_mb: self.memory_mb,
            health: if self.health_from_image && !self.builtin_health_summary.is_empty() {
                AppHealth::default()
            } else if self.builtin_health_summary.is_empty() && self.health.kind == HealthKind::None {
                AppHealth { kind: HealthKind::Disabled, ..AppHealth::default() }
            } else {
                self.health.clone()
            },
            auto_update: self.auto_update.clone(),
            command: self.command.clone(),
            restart_policy,
            pull_policy: "missing".into(),
            extra_networks: self.extra_networks.clone(),
            ipv6: false,
            sync_timezone,
            log_collect: AppLogCollect::default(),
        };
        // 无状态/仅只读挂载默认开启 zero_downtime，有可写挂载时默认关闭（但允许用户确认风险后手动开启）
        svc.auto_update.zero_downtime = svc.can_zero_downtime() && !svc.has_writable_mounts();

        AppSpec {
            id: app_id,
            name: app_name,
            revision: 1,
            updated_at: String::new(),
            services: vec![svc],
            log_max_mb: 0,
        }
    }

    /// 生成默认单服务迁入计划（含 `stop_old_first` 默认策略与待归档旧站点 `.conf` 列表）
    pub fn to_default_import_plan(&self) -> ImportPlan {
        ImportPlan {
            spec: self.to_default_app_spec(),
            source_container: self.container_name.clone(),
            legacy_conf_files: self.legacy_conf_files.clone(),
            stop_old_first: self.default_stop_old_first(),
            append_to_existing: false,
        }
    }
}

/// 只读扫描脚本：采集服务器上运行中的业务容器元数据（Env 仅返回脱敏 key 列表，绝不回传明文值）以及 `/opt/otter/websites/conf/conf.d/*.conf`
pub fn scan_import_candidates_script() -> String {
    let w = srvdata::WEB;
    format!(
        r#"
printf '@@CONTAINERS\n'
for cid in $(docker ps -q --filter 'status=running' 2>/dev/null); do
  printf '@@CONTAINER\n'
  docker inspect -f 'NAME={{{{.Name}}}}
IMAGE={{{{.Config.Image}}}}
STATUS={{{{.State.Status}}}}
MANAGED={{{{index .Config.Labels "otter.managed"}}}}
PROJECT={{{{index .Config.Labels "com.docker.compose.project"}}}}
SERVICE={{{{index .Config.Labels "com.docker.compose.service"}}}}
RESTART={{{{.HostConfig.RestartPolicy.Name}}}}
NANOCPUS={{{{.HostConfig.NanoCpus}}}}
MEMORY={{{{.HostConfig.Memory}}}}
CMD_JSON={{{{json .Config.Cmd}}}}
MOUNTS_JSON={{{{json .Mounts}}}}
PORTS_JSON={{{{json .HostConfig.PortBindings}}}}
EXPOSED_JSON={{{{json .Config.ExposedPorts}}}}
NET_MODE={{{{.HostConfig.NetworkMode}}}}
NETS_JSON={{{{json .NetworkSettings.Networks}}}}
HEALTH_JSON={{{{json .Config.Healthcheck}}}}
ENV_JSON={{{{json .Config.Env}}}}' "$cid" 2>/dev/null || continue
  _img_id=$(docker inspect -f '{{{{.Image}}}}' "$cid" 2>/dev/null || true)
  printf 'IMG_HEALTH_JSON='
  [ -n "$_img_id" ] && docker image inspect -f '{{{{json .Config.Healthcheck}}}}' "$_img_id" 2>/dev/null || printf 'null\n'
  printf 'ENV_KEYS='
  docker inspect -f '{{{{range .Config.Env}}}}{{{{println .}}}}{{{{end}}}}' "$cid" 2>/dev/null | sed 's/=.*//' | awk 'NF{{printf "%s%s", sep, $0; sep=","}} END{{print ""}}'
done
printf '@@CONFS\n'
for f in '{w}'/conf/conf.d/*.conf; do
  [ -f "$f" ] || continue
  bn=$(basename "$f")
  case "$bn" in
    00-default.conf|app-*.conf) continue ;;
  esac
  printf '@@CONF %s\n' "$bn"
  cat "$f" 2>/dev/null || true
  printf '\n'
done
printf '@@UPDATE_JSON\n'
cat '{u}' 2>/dev/null || true
printf '\n'
"#,
        u = srvdata::DOCKER_UPDATE_JSON,
    )
}

#[derive(Clone, Debug)]
struct ParsedLegacySite {
    conf_file: String,
    hosts: Vec<String>,
    cert: String,
    force_https: bool,
    proxy_targets: Vec<(String, u16)>,
    has_custom_directives: bool,
}

fn parse_legacy_nginx_conf(conf_file: &str, body: &str) -> ParsedLegacySite {
    let mut hosts = Vec::new();
    let mut cert = String::new();
    let mut force_https = false;
    let mut proxy_targets: Vec<(String, u16)> = Vec::new();
    let mut has_custom_directives = false;

    for raw_line in body.lines() {
        let no_comment = raw_line.split('#').next().unwrap_or("").trim();
        if no_comment.is_empty() {
            continue;
        }
        let lower = no_comment.to_ascii_lowercase();

        // 检测自定义高级指令
        if lower.contains("access_by_lua")
            || lower.contains("content_by_lua")
            || lower.contains("rewrite_by_lua")
            || lower.contains("lua_by_block")
            || lower.starts_with("upstream ")
            || lower.contains("sub_filter")
            || lower.contains("auth_request")
            || lower.contains("limit_req")
            || lower.contains("mirror ")
        {
            has_custom_directives = true;
        }

        // 检测强制 HTTPS 跳转
        if (lower.contains("return 301") || lower.contains("return 302") || lower.starts_with("rewrite "))
            && lower.contains("https://")
        {
            force_https = true;
        }

        // 解析 server_name
        if let Some(rest) = strip_directive(no_comment, "server_name") {
            let before_semi = rest.split(';').next().unwrap_or(rest);
            for tok in before_semi.split_whitespace() {
                let h = tok.trim().trim_end_matches(';');
                if h.is_empty()
                    || h == "_"
                    || h.eq_ignore_ascii_case("localhost")
                    || h == "127.0.0.1"
                    || h.contains('$')
                {
                    continue;
                }
                if !hosts.iter().any(|x: &String| x.eq_ignore_ascii_case(h)) {
                    hosts.push(h.to_string());
                }
            }
        }

        // 解析 ssl_certificate（排除 ssl_certificate_key）
        if cert.is_empty()
            && let Some(rest) = strip_directive(no_comment, "ssl_certificate")
        {
            let path = rest.split(';').next().unwrap_or(rest).trim().trim_matches(['"', '\'']);
            if let Some(c) = extract_cert_name(path) {
                cert = c;
            }
        }

        // 解析 proxy_pass 或 set $xxx http(s)://host:port
        if lower.contains("proxy_pass") || (lower.starts_with("set ") && (lower.contains("http://") || lower.contains("https://"))) {
            for (h, p) in extract_url_host_ports(no_comment) {
                if !proxy_targets.iter().any(|(eh, ep)| eh.eq_ignore_ascii_case(&h) && *ep == p) {
                    proxy_targets.push((h, p));
                }
            }
        }
    }

    ParsedLegacySite {
        conf_file: conf_file.to_string(),
        hosts,
        cert,
        force_https,
        proxy_targets,
        has_custom_directives,
    }
}

fn strip_directive<'a>(line: &'a str, directive: &str) -> Option<&'a str> {
    let trimmed = line.trim_start();
    if trimmed.len() <= directive.len() {
        return None;
    }
    let (head, tail) = trimmed.split_at(directive.len());
    if head.eq_ignore_ascii_case(directive) && tail.chars().next().is_some_and(char::is_whitespace) {
        Some(tail.trim_start())
    } else {
        None
    }
}

fn extract_cert_name(path: &str) -> Option<String> {
    if let Some((_, after)) = path.split_once("/certs/") {
        let name = after.split('/').next().unwrap_or("").trim();
        if !name.is_empty() && srvdata::valid_name(name) {
            return Some(name.to_string());
        }
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        let parent = parts[parts.len() - 2];
        if srvdata::valid_name(parent) {
            return Some(parent.to_string());
        }
    }
    None
}

fn extract_url_host_ports(line: &str) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    let mut rest = line;
    loop {
        let pos_http = rest.find("http://");
        let pos_https = rest.find("https://");
        let (idx, prefix_len) = match (pos_http, pos_https) {
            (Some(a), Some(b)) => {
                if a <= b {
                    (a, 7)
                } else {
                    (b, 8)
                }
            }
            (Some(a), None) => (a, 7),
            (None, Some(b)) => (b, 8),
            (None, None) => break,
        };
        let after = &rest[idx + prefix_len..];
        let token = after
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '/' | '"' | '\'' | '}'))
            .next()
            .unwrap_or("");
        if let Some((host, port_s)) = token.rsplit_once(':')
            && !host.is_empty()
            && let Ok(port) = port_s.parse::<u16>()
            && port > 0
        {
            out.push((host.trim_matches(['[', ']']).to_string(), port));
        }
        rest = after;
    }
    out
}

fn parse_healthcheck_json(val: &Value, default_port: u16) -> AppHealth {
    let Some(obj) = val.as_object() else {
        return AppHealth::default();
    };
    let Some(test) = obj.get("Test").and_then(|v| v.as_array()) else {
        return AppHealth::default();
    };
    let parts: Vec<String> = test.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
    if parts.is_empty() {
        return AppHealth::default();
    }
    if parts[0].eq_ignore_ascii_case("NONE") {
        return AppHealth { kind: HealthKind::Disabled, ..AppHealth::default() };
    }

    let ns_to_secs = |key: &str, fallback: u32, min_v: u32| -> u32 {
        obj.get(key)
            .and_then(|v| v.as_u64())
            .filter(|n| *n > 0)
            .map(|n| ((n / 1_000_000_000) as u32).max(min_v))
            .unwrap_or(fallback)
    };
    let interval_secs = ns_to_secs("Interval", 15, 5);
    let timeout_secs = ns_to_secs("Timeout", 5, 1);
    let retries = obj
        .get("Retries")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .map(|n| n as u32)
        .unwrap_or(3);

    let cmd_str = if parts[0] == "CMD-SHELL" && parts.len() >= 2 {
        parts[1..].join(" ")
    } else if parts[0] == "CMD" && parts.len() >= 2 {
        join_shell_args(&parts[1..])
    } else {
        join_shell_args(&parts)
    };

    // 尝试从简单本地 HTTP 探测命令提取 HealthKind::Http（便于在核对页直接编辑路径）
    if let Some((port, path)) = extract_local_http_probe(&cmd_str) {
        let eff_port = if port == default_port { 0 } else { port };
        return AppHealth {
            kind: HealthKind::Http,
            target: path,
            port: eff_port,
            interval_secs,
            timeout_secs,
            retries,
        };
    }

    AppHealth {
        kind: HealthKind::Cmd,
        target: cmd_str,
        port: 0,
        interval_secs,
        timeout_secs,
        retries,
    }
}

fn extract_local_http_probe(cmd: &str) -> Option<(u16, String)> {
    if !(cmd.contains("curl") || cmd.contains("wget")) {
        return None;
    }
    for prefix in ["http://127.0.0.1:", "http://localhost:"] {
        if let Some((_, after)) = cmd.split_once(prefix) {
            let token = after
                .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '|' | '&' | ')'))
                .next()
                .unwrap_or("");
            let (port_s, path) = match token.find('/') {
                Some(i) => (&token[..i], &token[i..]),
                None => (token, "/"),
            };
            if let Ok(port) = port_s.parse::<u16>()
                && port > 0
            {
                return Some((port, if path.is_empty() { "/".into() } else { path.to_string() }));
            }
        }
    }
    None
}

fn parse_container_block(block: &str) -> Option<ImportCandidate> {
    let mut name = String::new();
    let mut image = String::new();
    let mut status = String::new();
    let mut managed = String::new();
    let mut compose_project = String::new();
    let mut compose_service = String::new();
    let mut restart_policy = String::new();
    let mut nano_cpus: u64 = 0;
    let mut memory_bytes: u64 = 0;
    let mut cmd_json = String::new();
    let mut mounts_json = String::new();
    let mut ports_json = String::new();
    let mut exposed_json = String::new();
    let mut net_mode = String::new();
    let mut nets_json = String::new();
    let mut health_json = String::new();
    let mut img_health_json = String::new();
    let mut env_json = String::new();
    let mut env_keys_raw = String::new();

    for line in block.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "NAME" => name = v.trim().trim_start_matches('/').to_string(),
            "IMAGE" => image = v.trim().to_string(),
            "STATUS" => status = v.trim().to_string(),
            "MANAGED" => managed = v.trim().to_string(),
            "PROJECT" => compose_project = v.trim().to_string(),
            "SERVICE" => compose_service = v.trim().to_string(),
            "RESTART" => restart_policy = v.trim().to_string(),
            "NANOCPUS" => nano_cpus = v.trim().parse().unwrap_or(0),
            "MEMORY" => memory_bytes = v.trim().parse().unwrap_or(0),
            "CMD_JSON" => cmd_json = v.trim().to_string(),
            "MOUNTS_JSON" => mounts_json = v.trim().to_string(),
            "PORTS_JSON" => ports_json = v.trim().to_string(),
            "EXPOSED_JSON" => exposed_json = v.trim().to_string(),
            "NET_MODE" => net_mode = v.trim().to_string(),
            "NETS_JSON" => nets_json = v.trim().to_string(),
            "HEALTH_JSON" => health_json = v.trim().to_string(),
            "IMG_HEALTH_JSON" => img_health_json = v.trim().to_string(),
            "ENV_JSON" => env_json = v.trim().to_string(),
            "ENV_KEYS" => env_keys_raw = v.trim().to_string(),
            _ => {}
        }
    }

    if name.is_empty() || image.is_empty() {
        return None;
    }
    if !is_importable_container(&name, &image, &managed) {
        return None;
    }

    // 解析 Cmd
    let command = serde_json::from_str::<Value>(&cmd_json)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            let parts: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
            join_shell_args(&parts)
        })
        .unwrap_or_default();

    // 解析 Env 键值列表（排除运行时内置变量 PATH/HOSTNAME/HOME）
    let mut env_vars: Vec<(String, String)> = Vec::new();
    let mut env_keys = Vec::new();
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&env_json) {
        for item in arr {
            let Some(s) = item.as_str() else { continue };
            let (raw_k, raw_v) = s.split_once('=').unwrap_or((s, ""));
            let k = raw_k.trim();
            if k.is_empty()
                || matches!(k, "PATH" | "HOSTNAME" | "HOME")
                || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            if !env_keys.iter().any(|x| x == k) {
                env_keys.push(k.to_string());
                env_vars.push((k.to_string(), raw_v.to_string()));
            }
        }
    }
    if env_keys.is_empty() {
        for raw_k in env_keys_raw.split(',') {
            let k = raw_k.trim();
            if k.is_empty()
                || matches!(k, "PATH" | "HOSTNAME" | "HOME")
                || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            if !env_keys.iter().any(|x| x == k) {
                env_keys.push(k.to_string());
            }
        }
    }

    // 解析 Mounts（volume 优先用命名卷 Name，bind 用 Source）
    let mut mounts = Vec::new();
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&mounts_json) {
        for m in arr {
            let mtype = m.get("Type").and_then(|x| x.as_str()).unwrap_or("");
            let target = m.get("Destination").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if target.is_empty() {
                continue;
            }
            let source = if mtype == "volume" {
                let vname = m.get("Name").and_then(|x| x.as_str()).unwrap_or("").trim();
                if !vname.is_empty() {
                    vname.to_string()
                } else {
                    m.get("Source").and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
                }
            } else {
                m.get("Source").and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
            };
            if source.is_empty() {
                continue;
            }
            let read_only = !m.get("RW").and_then(|x| x.as_bool()).unwrap_or(true);
            mounts.push(AppMount { source, target, read_only });
        }
    }

    // 解析 PortBindings 与 ExposedPorts
    let mut container_port: u16 = 0;
    let mut host_ports: Vec<u16> = Vec::new();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&ports_json) {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for k in keys {
            let cport = k.split('/').next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
            if cport > 0 && container_port == 0 {
                container_port = cport;
            }
            if let Some(arr) = map.get(k).and_then(|v| v.as_array()) {
                for b in arr {
                    if let Some(hp) = b.get("HostPort").and_then(|x| x.as_str()).and_then(|s| s.parse::<u16>().ok())
                        && hp > 0
                    {
                        host_ports.push(hp);
                        if cport > 0 {
                            container_port = cport;
                        }
                    }
                }
            }
        }
    }
    host_ports.sort_unstable();
    host_ports.dedup();
    if container_port == 0
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&exposed_json)
    {
        let mut ports: Vec<u16> = map
            .keys()
            .filter_map(|k| k.split('/').next().and_then(|s| s.parse::<u16>().ok()))
            .filter(|p| *p > 0)
            .collect();
        ports.sort_unstable();
        if let Some(p) = ports.first() {
            container_port = *p;
        }
    }

    // 解析外部网络（排除 bridge / host / none / otter-edge），同时识别原容器是否为 host 网络
    let mut extra_networks = Vec::new();
    let mut is_host_net = net_mode.eq_ignore_ascii_case("host");
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&nets_json) {
        for net in map.keys() {
            let n = net.trim();
            if n == "host" {
                is_host_net = true;
            }
            if !n.is_empty() && !matches!(n, "bridge" | "host" | "none") && n != srvdata::EDGE_NET && n != srvdata::IPV6_NET {
                extra_networks.push(n.to_string());
            }
        }
    }
    extra_networks.sort();
    extra_networks.dedup();

    // 环境变量包含 127.0.0.1 / localhost 时，迁入独立桥接网络后会指向容器自身，提前给出告警
    let mut warnings = Vec::new();
    let loopback_keys: Vec<String> = env_vars
        .iter()
        .filter(|(_, v)| {
            let low = v.to_ascii_lowercase();
            low.contains("127.0.0.1") || low.contains("localhost")
        })
        .map(|(k, _)| k.clone())
        .collect();
    if !loopback_keys.is_empty() {
        let prefix = if is_host_net { "原容器使用 host 网络，" } else { "" };
        warnings.push(format!(
            "{prefix}环境变量 {} 包含 127.0.0.1 / localhost；迁入后容器将处于独立桥接网络，访问宿主机请改为 host.docker.internal，访问其他容器请改为容器名并添加对应附加网络",
            loopback_keys.join("、"),
        ));
    }

    // 解析 CPU / 内存限制
    let cpu_limit = if nano_cpus > 0 {
        Some(((nano_cpus as f64 / 1_000_000_000.0) * 100.0).round() / 100.0)
    } else {
        None
    };
    let memory_mb = if memory_bytes > 0 {
        Some((memory_bytes / (1024 * 1024)).max(16))
    } else {
        None
    };

    // 解析健康检查，并对比镜像内置 Healthcheck 以区分「镜像内置」与「容器/Compose 额外覆盖」
    let ct_health_val = serde_json::from_str::<Value>(&health_json).ok();
    let img_health_val = serde_json::from_str::<Value>(&img_health_json).ok();
    let health = ct_health_val
        .as_ref()
        .map(|v| parse_healthcheck_json(v, container_port))
        .unwrap_or_default();
    let health_from_image = matches!((&ct_health_val, &img_health_val), (Some(cv), Some(iv)) if !cv.is_null() && cv == iv);
    let builtin_health_summary = img_health_val
        .as_ref()
        .filter(|v| !v.is_null())
        .map(|iv| {
            let ih = parse_healthcheck_json(iv, container_port);
            match ih.kind {
                HealthKind::Http => format!("HTTP GET {}", ih.target),
                HealthKind::Tcp => format!("TCP :{}", if ih.port > 0 { ih.port } else { container_port }),
                HealthKind::Cmd if !ih.target.trim().is_empty() => ih.target,
                _ => String::new(),
            }
        })
        .unwrap_or_default();

    let restart_policy = match restart_policy.as_str() {
        "always" | "on-failure" | "no" | "unless-stopped" => restart_policy,
        _ => "unless-stopped".into(),
    };

    Some(ImportCandidate {
        container_name: name,
        compose_project,
        compose_service,
        image,
        status,
        command,
        container_port,
        host_ports,
        env_keys,
        env_vars,
        mounts,
        restart_policy,
        cpu_limit,
        memory_mb,
        extra_networks,
        health,
        health_from_image,
        builtin_health_summary,
        auto_update: AppAutoUpdate::default(),
        domains: Vec::new(),
        legacy_conf_files: Vec::new(),
        warnings,
    })
}

/// 解析 `scan_import_candidates_script()` 输出，返回过滤后的业务容器候选项并自动按端口/容器名归并多域名与旧站点 `.conf`
pub fn parse_import_candidates(raw: &str) -> Vec<ImportCandidate> {
    let (_, after_ct) = raw.split_once("@@CONTAINERS\n").unwrap_or(("", raw));
    let (ct_sec, after_confs) = after_ct.split_once("@@CONFS\n").unwrap_or((after_ct, ""));
    let (confs_sec, update_json_sec) = after_confs.split_once("@@UPDATE_JSON\n").unwrap_or((after_confs, ""));

    // 解析 /opt/otter/docker/update.json（继承原容器的自动更新开关、定时策略与清理旧镜像设置）
    let mut update_map: std::collections::HashMap<String, AppAutoUpdate> = std::collections::HashMap::new();
    if let Ok(v) = serde_json::from_str::<Value>(update_json_sec.trim())
        && let Some(cts) = v.get("containers").and_then(|x| x.as_object())
    {
        for (cname, item) in cts {
            let enabled = item
                .get("auto")
                .and_then(|x| x.as_bool())
                .or_else(|| item.get("enabled").and_then(|x| x.as_bool()))
                .unwrap_or(false);
            if enabled {
                update_map.insert(
                    cname.clone(),
                    AppAutoUpdate {
                        enabled: true,
                        schedule: crate::crontasks::UpdateSchedule::parse_from_item(item),
                        prune_old: item.get("prune_old").and_then(|x| x.as_bool()).unwrap_or(true),
                        zero_downtime: false,
                        tag_policy: item.get("tag_policy").and_then(|x| x.as_str()).unwrap_or("exact").trim().to_string(),
                    },
                );
            }
        }
    }

    let mut candidates = Vec::new();
    for block in ct_sec.split("@@CONTAINER\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(mut c) = parse_container_block(trimmed) {
            if let Some(au) = update_map.get(&c.container_name) {
                c.auto_update = au.clone();
            }
            candidates.push(c);
        }
    }

    // 解析旧站点 .conf
    let mut sites = Vec::new();
    let mut cur_file: Option<String> = None;
    let mut cur_body = String::new();
    for line in confs_sec.lines() {
        if let Some(fname) = line.strip_prefix("@@CONF ") {
            if let Some(prev) = cur_file.take() {
                sites.push(parse_legacy_nginx_conf(&prev, &cur_body));
                cur_body.clear();
            }
            cur_file = Some(fname.trim().to_string());
        } else if cur_file.is_some() {
            cur_body.push_str(line);
            cur_body.push('\n');
        }
    }
    if let Some(prev) = cur_file.take() {
        sites.push(parse_legacy_nginx_conf(&prev, &cur_body));
    }

    // 按宿主机映射端口或容器名/服务名归并站点域名与旧 .conf 文件
    for cand in &mut candidates {
        for site in &sites {
            if site.hosts.is_empty() {
                continue;
            }
            let matched_port = site.proxy_targets.iter().find_map(|(h, p)| {
                let is_local = matches!(
                    h.to_ascii_lowercase().as_str(),
                    "127.0.0.1" | "localhost" | "host.docker.internal" | "0.0.0.0"
                );
                if is_local
                    && (cand.host_ports.contains(p)
                        || (cand.host_ports.is_empty() && cand.container_port > 0 && cand.container_port == *p))
                {
                    Some(*p)
                } else if h.eq_ignore_ascii_case(&cand.container_name)
                    || (!cand.compose_service.is_empty() && h.eq_ignore_ascii_case(&cand.compose_service))
                {
                    Some(*p)
                } else {
                    None
                }
            });
            let Some(proxy_port) = matched_port else { continue };

            if !cand.legacy_conf_files.iter().any(|f| f == &site.conf_file) {
                cand.legacy_conf_files.push(site.conf_file.clone());
            }
            for host in &site.hosts {
                if let Some(existing) = cand.domains.iter_mut().find(|d| d.host.eq_ignore_ascii_case(host)) {
                    if existing.cert.is_empty() && !site.cert.is_empty() {
                        existing.cert = site.cert.clone();
                    }
                    existing.force_https |= site.force_https;
                    existing.has_custom_directives |= site.has_custom_directives;
                } else {
                    cand.domains.push(ImportDomainPreview {
                        host: host.clone(),
                        cert: site.cert.clone(),
                        force_https: site.force_https,
                        proxy_port,
                        conf_file: site.conf_file.clone(),
                        has_custom_directives: site.has_custom_directives,
                    });
                }
            }
        }
        cand.legacy_conf_files.sort();
        cand.legacy_conf_files.dedup();
        cand.domains.sort_by(|a, b| a.host.cmp(&b.host));

        if cand.has_writable_mounts() {
            cand.warnings.push("挂载可写存储卷（仅支持先停旧后启新，已禁用零中断升级）".into());
        }
        if cand.domains.iter().any(|d| d.has_custom_directives) {
            cand.warnings.push("原站点配置包含自定义 Nginx 指令，迁入后请核对路由行为".into());
        }
    }

    candidates.sort_by(|a, b| a.container_name.cmp(&b.container_name));
    candidates
}

fn valid_legacy_conf_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.ends_with(".conf")
        && n != "00-default.conf"
        && !n.starts_with("app-")
        && !n.contains('/')
        && !n.contains("..")
        && !n.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | ';' | '$' | '`'))
}

/// 生成调用 `otter-helper app migrate --plan -` 所需的 `(执行命令, stdin JSON 计划)`。
/// 相比纯 shell 脚本编排，纯 Rust helper 消除各 Linux 发行版 POSIX sh 差异，
/// 并将含机密环境变量的计划通过 stdin 传递，不进命令行，每步失败均返回明确报错并原子回滚。
pub fn import_migrate_helper_request(plan: &ImportPlan, edge: &EdgeStatus) -> Result<(String, String), String> {
    let EdgeStatus::Ready { container: edge_container, http_port, https_port } = edge else {
        return Err("请先完成 OpenResty 边缘网络迁移（或安装 OpenResty）后再迁入应用".into());
    };

    let src = plan.source_container.trim();
    if src.is_empty() || src.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\'' | '"' | ';')) {
        return Err("无效的源容器名称".into());
    }
    for cf in &plan.legacy_conf_files {
        if !valid_legacy_conf_name(cf) {
            return Err(format!("无效的旧站点配置文件名：{cf}"));
        }
    }

    let mut spec = plan.spec.clone();
    if !plan.append_to_existing && spec.services.len() != 1 {
        return Err("每次仅支持迁入单个服务".into());
    }
    if plan.append_to_existing && spec.services.len() < 2 {
        return Err("增量迁入已有应用时目标应用必须已包含原服务与新增服务".into());
    }
    for svc in &mut spec.services {
        if svc.has_writable_mounts() {
            svc.auto_update.zero_downtime = false;
        }
    }
    spec.validate()?;

    let svc = if plan.append_to_existing {
        spec.services.last().ok_or_else(|| "缺少待迁入服务".to_string())?
    } else {
        &spec.services[0]
    };
    let cmd_args = if svc.command.trim().is_empty() {
        Vec::new()
    } else {
        split_shell_args(svc.command.trim())?
    };
    let nginx_conf = render_nginx_conf(&spec, svc, *http_port, *https_port);

    let payload = json!({
        "app_id": spec.id,
        "app_dir": spec.dir(),
        "append_to_existing": plan.append_to_existing,
        "revision": spec.revision,
        "app_json": spec.to_json(),
        "source_container": src,
        "stop_old_first": plan.stop_old_first,
        "edge_container": edge_container,
        "edge_net": srvdata::EDGE_NET,
        "edge_bridge": srvdata::EDGE_BRIDGE,
        "websites_dir": srvdata::WEB,
        "docker_update_json": srvdata::DOCKER_UPDATE_JSON,
        "legacy_conf_files": plan.legacy_conf_files,
        "service": {
            "name": svc.name,
            "image": svc.image.trim(),
            "replicas": svc.replicas,
            "container_port": svc.container_port,
            "host_port": svc.host_port,
            "restart_policy": svc.restart_policy,
            "pull_policy": svc.pull_policy,
            "command": cmd_args,
            "cpu_limit": svc.cpu_limit,
            "memory_mb": svc.memory_mb,
            "sync_timezone": svc.sync_timezone,
            "auto_update": {
                "enabled": svc.auto_update.enabled,
                "schedule": svc.auto_update.schedule.to_json_value(),
                "prune_old": svc.auto_update.prune_old,
                "zero_downtime": svc.effective_zero_downtime(),
                "tag_policy": if svc.auto_update.tag_policy.trim().is_empty() { "exact" } else { svc.auto_update.tag_policy.trim() },
            },
            "health": {
                "kind": svc.health.kind.as_str(),
                "target": svc.health.target,
                "port": svc.health.port,
                "interval_secs": svc.health.interval_secs,
                "timeout_secs": svc.health.timeout_secs,
                "retries": svc.health.retries,
            },
            "env": svc.env.iter().filter(|e| !e.key.trim().is_empty()).map(|e| json!({
                "key": e.key.trim(),
                "value": e.value,
                "secret": e.secret,
                "has_saved": e.has_saved,
            })).collect::<Vec<_>>(),
            "mounts": svc.mounts.iter().filter(|m| !m.source.trim().is_empty() && !m.target.trim().is_empty()).map(|m| json!({
                "source": m.source.trim(),
                "target": m.target.trim(),
                "read_only": m.read_only,
            })).collect::<Vec<_>>(),
            "extra_networks": svc.extra_networks.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).collect::<Vec<_>>(),
            "needs_edge": spec.service_needs_edge(&svc.name),
            "edge_alias": svc.edge_alias(&spec.id),
            "nginx_conf": nginx_conf,
        }
    });

    let plan_json = serde_json::to_string(&payload).map_err(|e| format!("序列化迁入计划失败：{e}"))?;
    let cmd = format!(
        "{lock}\nif [ ! -x '{h}' ]; then\n  echo '服务器上未安装 otter-helper，请重新进入应用页等待自动同步后再试' >&2\n  exit 1\nfi\n'{h}' app migrate --plan -\n",
        lock = srvdata::lock_or_fail(),
        h = srvdata::HELPER,
    );
    Ok((cmd, plan_json))
}

/// 生成单服务迁入执行脚本（要求 `EdgeStatus::Ready`）：
/// - 校验应用 ID 合法且 `/opt/otter/apps/<id>` 不存在；
/// - 机密 Env 直接在服务器本地从源容器 `docker inspect` 抽取写入 `secrets/<svc>.env`（0600），再合并用户覆盖项；
/// - 支持热切换（`stop_old_first=false`）与先停旧后启新（`stop_old_first=true`）双模式；
/// - 归档旧 `.conf` 至 `/opt/otter/websites/conf/conf.d.migrated-app-<id>/`，写入 `app-<id>-<svc>.conf` 并执行 `openresty -t` + `reload`；
/// - 任何步骤失败触发完整 `rollback()`，清理新建容器与目录、恢复旧 `.conf` 并 `reload`，若已停旧容器则自动 `docker start` 拉起。
pub fn import_migrate_script(plan: &ImportPlan, edge: &EdgeStatus) -> Result<String, String> {
    let EdgeStatus::Ready { container: edge_container, http_port, https_port } = edge else {
        return Err("请先完成 OpenResty 边缘网络迁移（或安装 OpenResty）后再迁入应用".into());
    };

    let src = plan.source_container.trim();
    if src.is_empty() || src.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\'' | '"' | ';')) {
        return Err("无效的源容器名称".into());
    }
    for cf in &plan.legacy_conf_files {
        if !valid_legacy_conf_name(cf) {
            return Err(format!("无效的旧站点配置文件名：{cf}"));
        }
    }

    // 拷贝一份生效 spec，确保单次仅迁入 1 个服务（可写卷是否开启 zero_downtime 尊重用户选择）
    let spec = plan.spec.clone();
    if spec.services.len() != 1 {
        return Err("每次仅支持迁入单个服务".into());
    }
    spec.validate()?;

    let json_txt = spec.to_json();
    if json_txt.contains("OTTER_APP_EOF") {
        return Err("配置内容包含非法标记".into());
    }

    let dir = spec.dir();
    let internal_net = format!("otter-app-{}", spec.id);
    let w = srvdata::WEB;
    let src_q = quote(src);
    let edge_ct_q = quote(edge_container);

    // 1. 服务器本地机密 Env 抽取 + 用户覆盖合并脚本（明文不经过前端）
    let has_any_secret = spec
        .services
        .iter()
        .any(|s| s.env.iter().any(|e| !e.key.trim().is_empty() && e.secret));
    let mut secret_script = String::new();
    if has_any_secret {
        secret_script += &format!(
            "SRC_ENV=$(mktemp)\nchmod 600 \"$SRC_ENV\"\ndocker inspect -f '{{{{range .Config.Env}}}}{{{{println .}}}}{{{{end}}}}' {src_q} > \"$SRC_ENV\" 2>/dev/null || true\n"
        );
        for svc in &spec.services {
            let secs: Vec<&AppEnv> = svc.env.iter().filter(|e| !e.key.trim().is_empty() && e.secret).collect();
            if secs.is_empty() {
                continue;
            }
            let env_path = format!("{dir}/secrets/{}.env", svc.name);
            secret_script += &format!(": > '{env_path}' && chmod 600 '{env_path}'\n");
            for e in secs {
                let k = e.key.trim();
                if e.value.is_empty() && e.has_saved {
                    secret_script += &format!("grep -E '^{k}=' \"$SRC_ENV\" | head -n 1 >> '{env_path}' || true\n");
                } else {
                    let line = format!("{k}={}", e.value);
                    secret_script += &format!("printf '%s\\n' {} >> '{env_path}'\n", quote(&line));
                }
            }
        }
        secret_script += "rm -f \"$SRC_ENV\"\n";
    }

    // 2. 启动新容器 + 等待健康/运行就绪检查
    let mut start_and_wait = String::new();
    for svc in &spec.services {
        if svc.pull_policy == "always" && svc.replicas > 0 {
            start_and_wait += &format!(
                "if ! docker pull {}; then\n  rollback\n  echo \"拉取镜像失败\" >&2\n  exit 1\nfi\n",
                quote(svc.image.trim()),
            );
        }
        for idx in 1..=svc.replicas {
            let cname = format!("otter-app-{}-{}-{idx}", spec.id, svc.name);
            let cname_q = quote(&cname);
            let run_cmd = render_run_replica(&spec, svc, idx);
            start_and_wait += &format!(
                r#"_STAGE="启动新容器 {cname}"
_run_err_f=$(mktemp)
if ! (
{run_cmd}
) >/dev/null 2>"$_run_err_f"; then
  _run_err=$(tr '\r\n' ' ' <"$_run_err_f" | sed 's/  */ /g' | cut -c1-220)
  rm -f "$_run_err_f"
  fail_mig "启动新容器 {cname} 失败${{_run_err:+（$_run_err）}}"
fi
rm -f "$_run_err_f"
_STAGE="等待新容器 {cname} 就绪"
_mig_ok=0
for _i in $(seq 1 60); do
  _st=$(docker inspect -f '{{{{.State.Status}}}}' {cname_q} 2>/dev/null || echo dead)
  if [ "$_st" = "exited" ] || [ "$_st" = "dead" ]; then break; fi
  _hl=$(docker inspect -f '{{{{if .State.Health}}}}{{{{.State.Health.Status}}}}{{{{else}}}}none{{{{end}}}}' {cname_q} 2>/dev/null || echo none)
  if [ "$_st" = "running" ] && {{ [ "$_hl" = "healthy" ] || {{ [ "$_hl" = "none" ] && [ "$_i" -ge 3 ]; }}; }}; then
    _mig_ok=1
    break
  fi
  if [ "$_hl" = "unhealthy" ]; then break; fi
  sleep 1
done
if [ "$_mig_ok" != "1" ]; then
  _tail=$(docker logs --tail 3 {cname_q} 2>&1 | tr '\r\n' ' ' | sed 's/  */ /g' | cut -c1-220)
  fail_mig "新容器 {cname} 未通过就绪检查（status=$_st, health=$_hl）${{_tail:+，日志：$_tail}}"
fi
"#
            );
        }
        // 切流前实测 OpenResty 到新容器在 otter-edge 上的 TCP 连通性，不通则在动旧站点前直接回滚
        if svc.container_port > 0 && spec.service_needs_edge(&svc.name) {
            let alias = svc.edge_alias(&spec.id);
            let alias_q = quote(&alias);
            let cport = svc.container_port;
            start_and_wait += &format!(
                r#"_STAGE="探活 OpenResty -> {alias}:{cport}"
_edge_ok=0
for _j in 1 2 3; do
  if docker exec {edge_ct_q} sh -c '
    if command -v nc >/dev/null 2>&1; then
      nc -z -w 2 "$1" "$2" >/dev/null 2>&1
    elif command -v resty >/dev/null 2>&1; then
      resty -e "local s=ngx.socket.tcp(); s:settimeout(2000); local ok=s:connect(arg[1], tonumber(arg[2])); if ok then s:close() else os.exit(1) end" "$1" "$2" >/dev/null 2>&1
    else
      exit 0
    fi
  ' _ {alias_q} '{cport}'; then
    _edge_ok=1
    break
  fi
  sleep 1
done
if [ "$_edge_ok" != "1" ]; then
  fail_mig "OpenResty 无法连通新容器 {alias}:{cport}，请检查容器端口或进程监听地址"
fi
"#
            );
        }
    }

    // 3. 归档旧站点 .conf 与写入新 app-<id>-<svc>.conf + OpenResty 校验重载
    let mut archive_confs = String::new();
    if !plan.legacy_conf_files.is_empty() {
        archive_confs += "mkdir -p \"$MIG_BAK\"\nCONFS_MOVED=1\n";
        for cf in &plan.legacy_conf_files {
            let cf_q = quote(cf.trim());
            archive_confs += &format!(
                "if [ -f '{w}/conf/conf.d/'{cf_q} ]; then\n  mv -f '{w}/conf/conf.d/'{cf_q} \"$MIG_BAK/\"{cf_q}\nfi\n"
            );
        }
    }

    let mut writes = String::new();
    for svc in &spec.services {
        if let Some(conf) = render_nginx_conf(&spec, svc, *http_port, *https_port) {
            let cf = format!("{w}/conf/conf.d/app-{}-{}.conf", spec.id, svc.name);
            writes += &format!("cat >'{cf}' <<'OTTER_APP_EOF'\n{conf}OTTER_APP_EOF\nchmod 640 '{cf}'\n");
        }
    }

    let nginx_takeover = format!(
        r#"_STAGE="切换 OpenResty 站点配置"
{archive_confs}{writes}_ngx_err_f=$(mktemp)
if ! docker exec {edge_ct_q} openresty -t >/dev/null 2>"$_ngx_err_f" && ! docker exec {edge_ct_q} nginx -t >/dev/null 2>"$_ngx_err_f"; then
  _ngx_err=$(tr '\r\n' ' ' <"$_ngx_err_f" | sed 's/  */ /g' | cut -c1-220)
  rm -f "$_ngx_err_f"
  fail_mig "OpenResty 配置校验失败${{_ngx_err:+（$_ngx_err）}}"
fi
rm -f "$_ngx_err_f"
if ! docker exec {edge_ct_q} openresty -s reload >/dev/null 2>&1 && ! docker exec {edge_ct_q} nginx -s reload >/dev/null 2>&1; then
  fail_mig "OpenResty 重载失败"
fi
"#
    );

    // 4. 双模式编排：stop_old_first=true 先停旧再启新并接管；false 先启新就绪、接管域名后再停旧（不删除）
    let cutover_body = if plan.stop_old_first {
        format!(
            r#"# 模式 B（先停旧后启新）：停止源容器释放存储锁/端口
_STAGE="停止源容器 {src}"
if ! docker stop -t 30 {src_q} >/dev/null 2>&1; then
  fail_mig "停止源容器 {src} 失败"
fi
OLD_STOPPED=1
{start_and_wait}{nginx_takeover}"#
        )
    } else {
        format!(
            r#"# 模式 A（零中断热切换）：先启新容器就绪、原子接管域名，再停止源容器（不删除）
{start_and_wait}{nginx_takeover}_STAGE="停止源容器 {src}"
docker stop -t 30 {src_q} >/dev/null 2>&1 || true
"#
        )
    };

    let update_sync = render_auto_update_sync(&spec);
    Ok(format!(
        r#"{lock}
set -e
if [ -e '{dir}' ]; then
  echo "应用目录已存在（应用标识「{id}」已被占用），请更换应用标识" >&2
  exit 1
fi
if ! docker inspect {src_q} >/dev/null 2>&1; then
  echo "源容器不存在：{src}" >&2
  exit 1
fi

MIG_BAK='{w}/conf/conf.d.migrated-app-{id}'
APP_CREATED=0
CONFS_MOVED=0
OLD_STOPPED=0
SRC_ENV=""
_ROLLED_BACK=0
_ERR_REPORTED=0
_STAGE="初始化应用目录与网络"

rollback() {{
  set +e
  if [ "$_ROLLED_BACK" = "1" ]; then return 0; fi
  _ROLLED_BACK=1
  if [ -n "$SRC_ENV" ]; then rm -f "$SRC_ENV" >/dev/null 2>&1 || true; fi
  for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}'); do
    docker rm -f "$cid" >/dev/null 2>&1 || true
  done
  docker network rm '{internal_net}' >/dev/null 2>&1 || true
  rm -f '{w}'/conf/conf.d/app-{id}-*.conf >/dev/null 2>&1 || true
  if [ "$CONFS_MOVED" = "1" ] && [ -d "$MIG_BAK" ]; then
    cp -a "$MIG_BAK"/*.conf '{w}/conf/conf.d/' 2>/dev/null || true
    rm -rf "$MIG_BAK" >/dev/null 2>&1 || true
  fi
  docker exec {edge_ct_q} openresty -s reload >/dev/null 2>&1 || docker exec {edge_ct_q} nginx -s reload >/dev/null 2>&1 || true
  if [ "$APP_CREATED" = "1" ]; then
    rm -rf '{dir}' >/dev/null 2>&1 || true
  fi
  if [ "$OLD_STOPPED" = "1" ]; then
    docker start {src_q} >/dev/null 2>&1 || true
  fi
}}
fail_mig() {{
  _ERR_REPORTED=1
  rollback
  echo "$1" >&2
  exit 1
}}
trap 'rc=$?; if [ "$rc" -ne 0 ]; then rollback; if [ "$_ERR_REPORTED" != "1" ]; then echo "阶段「$_STAGE」异常退出（exit $rc）" >&2; fi; fi' EXIT

mkdir -p '{dir}/revisions' '{dir}/secrets'
APP_CREATED=1
chmod 750 '{dir}' '{dir}/revisions'
chmod 700 '{dir}/secrets'
docker network inspect '{internal_net}' >/dev/null 2>&1 || docker network create '{internal_net}' >/dev/null
{ensure_edge_net}
{ensure_ipv6_net}{secret_script}cat >'{dir}/app.json.tmp' <<'OTTER_APP_EOF'
{json_txt}OTTER_APP_EOF
chmod 640 '{dir}/app.json.tmp' && mv -f '{dir}/app.json.tmp' '{dir}/app.json'
cp -f '{dir}/app.json' '{dir}/revisions/{rev:04}-app.json'
{cutover_body}{update_sync}trap - EXIT
"#,
        lock = srvdata::lock_or_fail(),
        id = spec.id,
        rev = spec.revision,
        ensure_edge_net = srvdata::ensure_edge_net_script(),
        ensure_ipv6_net = if spec.services.iter().any(|s| s.ipv6) {
            format!("{}\n", srvdata::ensure_ipv6_net_script())
        } else {
            String::new()
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh_ok(script: &str) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let f = std::env::temp_dir().join(format!("otter-apps-{}-{id}.sh", std::process::id()));
        std::fs::write(&f, script).unwrap();
        let out = std::process::Command::new("sh").arg("-n").arg(&f).output().unwrap();
        std::fs::remove_file(&f).ok();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn app_spec_round_trip_and_render() {
        let mut spec = AppSpec::new_default("shop", "商城系统");
        spec.services[0].name = "api".into();
        spec.services[0].image = "ghcr.io/org/api:1.2".into();
        spec.services[0].replicas = 3;
        spec.services[0].container_port = 8080;
        spec.services[0].domains.push(AppDomain {
            host: "api.example.com".into(),
            routes: vec![
                AppProxyRoute::for_service("/", "api"),
                AppProxyRoute {
                    path: "/ext".into(),
                    target_service: String::new(),
                    target_url: "http://host.docker.internal:9000".into(),
                    strip_prefix: true,
                },
            ],
            cert: "example.com".into(),
            force_https: true,
            auto_cert: false,
            acme_ca: "letsencrypt".into(),
            acme_email: String::new(),
            acme_dns: String::new(),
            redirect_to: String::new(),
            redirect_permanent: true,
            basic_auth: "admin:pass123".into(),
        });
        spec.services[0].domains.push(AppDomain {
            host: "www.example.com".into(),
            routes: Vec::new(),
            cert: "example.com".into(),
            force_https: true,
            auto_cert: false,
            acme_ca: "letsencrypt".into(),
            acme_email: String::new(),
            acme_dns: String::new(),
            redirect_to: "api.example.com".into(),
            redirect_permanent: true,
            basic_auth: String::new(),
        });
        spec.services[0].health = AppHealth {
            kind: HealthKind::Http,
            target: "/healthz".into(),
            port: 0,
            interval_secs: 10,
            timeout_secs: 3,
            retries: 2,
        };
        spec.services[0].auto_update = AppAutoUpdate {
            enabled: true,
            schedule: crate::crontasks::UpdateSchedule::EveryHours(6),
            prune_old: true,
            zero_downtime: false,
            tag_policy: "patch".into(),
        };
        spec.services[0].env.push(AppEnv { key: "APP_ENV".into(), value: "prod".into(), secret: false, has_saved: false });
        spec.services[0].env.push(AppEnv { key: "DB_PASS".into(), value: "s3cret".into(), secret: true, has_saved: false });
        spec.services[0].cpu_limit = Some(1.5);
        spec.services[0].memory_mb = Some(512);
        spec.services[0].command = "node dist/server.js --title \"hello world\"".into();
        spec.services[0].restart_policy = "always".into();
        spec.services[0].pull_policy = "always".into();
        spec.services[0].extra_networks = vec!["otter-db-net".into()];
        spec.services[0].sync_timezone = true;

        spec.validate().unwrap();
        let json_txt = spec.to_json();
        // 机密变量绝不以明文出现在 app.json 中
        assert!(!json_txt.contains("s3cret"));
        assert!(json_txt.contains("DB_PASS"));

        let parsed = AppSpec::from_json(&json_txt).unwrap();
        assert_eq!(parsed.id, "shop");
        assert_eq!(parsed.services[0].replicas, 3);
        assert_eq!(parsed.services[0].domains[0].cert, "example.com");
        assert_eq!(parsed.services[0].restart_policy, "always");
        assert_eq!(parsed.services[0].pull_policy, "always");
        assert_eq!(parsed.services[0].extra_networks, vec!["otter-db-net"]);
        assert!(parsed.services[0].sync_timezone);
        assert!(parsed.services[0].env.iter().any(|e| e.key == "DB_PASS" && e.secret && e.has_saved && e.value.is_empty()));

        let run1 = render_run_replica(&spec, &spec.services[0], 1);
        assert!(run1.contains("otter-app-shop-api-1"));
        assert!(run1.contains("--restart always"));
        assert!(run1.contains("--log-opt max-size=20m --log-opt max-file=5"));
        assert!(run1.contains("/etc/localtime"));
        assert!(run1.contains("'hello world'"));
        assert!(run1.contains("docker network connect 'otter-db-net'"));
        assert!(run1.contains("otter-edge"));
        assert!(run1.contains("--env-file"));
        assert!(run1.contains("--health-cmd"));
        assert!(run1.contains("http://127.0.0.1:8080/healthz"));
        assert!(run1.contains("--label otter.auto-update=1"));
        assert!(!run1.contains("com.docker.compose"));
        assert!(!run1.contains(" -p "));

        let conf = render_nginx_conf(&spec, &spec.services[0], 80, 443).unwrap();
        assert!(conf.contains("# otter:site v"));
        assert!(conf.contains("resolver 127.0.0.11 valid=1s ipv6=off;"));
        assert!(conf.contains("proxy_next_upstream error timeout invalid_header http_502 http_503;"));
        assert!(conf.contains("http://otter-app-shop-api:8080"));
        assert!(conf.contains("/etc/otter/certs/example.com/fullchain.pem"));
        assert!(conf.contains("return 301 https://$host$request_uri;"));

        // 验证可被网站模块无损解析为 SiteSpec，且增量合并保留网站侧高级规则
        let (mut parsed, modified) = crate::web::parse_site(&conf).unwrap();
        assert!(!modified);
        assert_eq!(parsed.name, "app-shop-api");
        parsed.adv.gzip = Some(true);
        parsed.adv.read_timeout = Some(120);
        let merged = build_site_spec(&spec, &spec.services[0], 80, 443, Some(&parsed));
        assert_eq!(merged.adv.gzip, Some(true));
        assert_eq!(merged.adv.read_timeout, Some(120));
        let back_domains = domains_from_site_spec(&merged, &spec.services[0].domains);
        assert_eq!(back_domains.len(), 2);
        assert_eq!(back_domains[0].host, "api.example.com");
        assert_eq!(back_domains[0].cert, "example.com");
        assert!(back_domains[0].force_https);
    }

    #[test]
    fn dotenv_parse_and_format_works() {
        let existing = vec![
            AppEnv { key: "APP_ENV".into(), value: "prod".into(), secret: true, has_saved: false },
            AppEnv { key: "DB_PASS".into(), value: String::new(), secret: true, has_saved: true },
        ];
        let txt = format_dotenv(&existing);
        assert!(txt.contains("APP_ENV=prod"));
        assert!(txt.contains("DB_PASS=***"));

        let input = "# comment\nexport APP_ENV=staging\nDB_PASS=***\nNEW_KEY=\"hello world\"\nAPI_TOKEN=tok123\n";
        let (parsed, errs) = parse_dotenv(input, &existing);
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(parsed.len(), 4);
        assert!(parsed.iter().all(|e| e.secret));
        assert_eq!(parsed[0].value, "staging");
        assert!(parsed[1].has_saved && parsed[1].value.is_empty());
        assert_eq!(parsed[2].value, "hello world");
        assert_eq!(parsed[3].value, "tok123");
    }

    #[test]
    fn app_plan_diff_and_scripts_valid_sh() {
        let old = AppSpec::new_default("demo", "演示应用");
        let mut next = old.clone();
        next.services[0].replicas = 2;
        next.services[0].domains.push(AppDomain {
            host: "demo.test".into(),
            auto_cert: true,
            acme_email: "admin@demo.test".into(),
            force_https: true,
            ..Default::default()
        });
        let plan = AppPlan::diff(Some(&old), &next);
        assert!(!plan.is_empty());
        assert!(plan.reload_nginx);
        assert!(plan.changes.iter().any(|c| c.contains("副本数 1 → 2")));

        let ready = EdgeStatus::Ready { container: "otter-openresty".into(), http_port: 80, https_port: 443 };
        sh_ok(&load_script());
        let apply_sh = apply_script(&next, &ready, &[], &[]).unwrap();
        assert!(apply_sh.contains("otter-helper cert issue"));
        sh_ok(&apply_sh);
        sh_ok(&delete_script("demo", &ready).unwrap());
        sh_ok(&migrate_openresty_to_edge_script("otter-openresty", "otter-openresty", 80, 443).unwrap());
    }

    #[test]
    fn single_replica_zero_downtime_script_and_sync() {
        let old = AppSpec::new_default("solo", "单副本服务");
        let mut next = old.clone();
        next.services[0].replicas = 1;
        next.services[0].auto_update.enabled = true;
        next.services[0].auto_update.zero_downtime = true;
        next.services[0].domains.push(AppDomain { host: "solo.test".into(), ..Default::default() });

        let json_txt = next.to_json();
        let parsed = AppSpec::from_json(&json_txt).unwrap();
        assert!(parsed.services[0].auto_update.zero_downtime);

        let plan = AppPlan::diff(Some(&old), &next);
        assert!(plan.changes.iter().any(|c| c.contains("零中断无缝升级")));

        let ready = EdgeStatus::Ready { container: "otter-openresty".into(), http_port: 80, https_port: 443 };
        let apply_sh = apply_script(&next, &ready, &[], &[]).unwrap();
        assert!(apply_sh.contains("otter-app-solo-web-1-new"));
        assert!(apply_sh.contains("docker rename"));
        assert!(apply_sh.contains("\"start_first\":true"));
        sh_ok(&apply_sh);

        // 挂载可写存储卷后仅限制多副本，不再硬性禁止单副本零中断升级（改为前端风险警告）
        let mut with_ro = next.clone();
        with_ro.services[0].mounts.push(AppMount { source: "/etc/app.conf".into(), target: "/app/app.conf".into(), read_only: true });
        assert!(with_ro.services[0].effective_zero_downtime());
        with_ro.services[0].replicas = 2;
        assert!(with_ro.validate().is_ok());

        let mut with_rw = next.clone();
        with_rw.services[0].mounts.push(AppMount { source: "tmdb_data".into(), target: "/data".into(), read_only: false });
        assert!(with_rw.services[0].has_writable_mounts());
        assert!(with_rw.services[0].effective_zero_downtime());
        let rw_sh = apply_script(&with_rw, &ready, &[], &[]).unwrap();
        assert!(rw_sh.contains("otter-app-solo-web-1-new"));
        assert!(rw_sh.contains("\"start_first\":true"));
        sh_ok(&rw_sh);

        with_rw.services[0].replicas = 2;
        assert!(with_rw.validate().is_err());
    }

    #[test]
    fn parse_load_output_works() {
        let spec = AppSpec::new_default("blog", "个人博客");
        let raw = format!(
            "@@EDGE\nREADY|otter-openresty|80|443\n@@CERTS\nexample.com\n@@APPS\n@@APP blog\n{}\n",
            spec.to_json()
        );
        let snap = parse_load_output(&raw);
        assert_eq!(snap.edge, EdgeStatus::Ready { container: "otter-openresty".into(), http_port: 80, https_port: 443 });
        assert_eq!(snap.certs, vec!["example.com"]);
        assert_eq!(snap.apps.len(), 1);
        assert_eq!(snap.apps[0].spec.as_ref().unwrap().name, "个人博客");
    }

    #[test]
    fn migrate_openresty_script_preflight_firewall_and_probe() {
        let sh = migrate_openresty_to_edge_script("otter-openresty", "otter-openresty", 80, 443).unwrap();
        sh_ok(&sh);
        assert!(sh.contains("LOOPBACK_ONLY"), "应包含 127.0.0.1 仅回环监听预检");
        assert!(sh.contains("com.docker.network.bridge.name='otter-edge0'"), "应固定 otter-edge 网桥名");
        assert!(sh.contains("ufw allow in on"), "应放行 ufw 网桥入站");
        assert!(sh.contains("firewall-cmd --zone=trusted --add-interface"), "应放行 firewalld 网桥入站");
        assert!(sh.contains("OTTER-INPUT"), "应放行 Otter iptables 链网桥入站");
        assert!(sh.contains("conf.d.bak-host"), "应持久化备份 conf.d");
        assert!(sh.contains("nc -z -w 2 host.docker.internal"), "应在容器内做真实上游 TCP 探活");
        assert!(sh.contains("FAILED_PORTS"), "探活失败应自动回滚");
    }

    #[test]
    fn import_scan_script_valid_sh_and_redacts_env() {
        let sh = scan_import_candidates_script();
        sh_ok(&sh);
        assert!(sh.contains("sed 's/=.*//'"), "采集脚本必须在服务器侧剥离环境变量值，禁止回传明文");
        assert!(sh.contains("00-default.conf|app-*.conf"), "应排除默认站点和已有应用站点配置");
    }

    #[test]
    fn import_parse_candidates_multi_domain_merge_and_rwo_constraints() {
        let raw = r#"@@CONTAINERS
@@CONTAINER
NAME=/tally-web
IMAGE=ghcr.io/org/tally:latest
STATUS=running
MANAGED=
PROJECT=tally
SERVICE=web
RESTART=always
NANOCPUS=1500000000
MEMORY=536870912
CMD_JSON=["node","dist/server.js","--title","hello world"]
MOUNTS_JSON=[{"Type":"bind","Source":"/etc/localtime","Destination":"/etc/localtime","RW":false},{"Type":"bind","Source":"/opt/tally/config.yml","Destination":"/app/config.yml","RW":false}]
PORTS_JSON={"3000/tcp":[{"HostIp":"0.0.0.0","HostPort":"3103"}]}
EXPOSED_JSON={"3000/tcp":{}}
NETS_JSON={"bridge":{},"otter-edge":{},"tally_default":{},"otter-db-net":{}}
HEALTH_JSON={"Test":["CMD-SHELL","curl -fsS http://127.0.0.1:3000/healthz || exit 1"],"Interval":20000000000,"Timeout":4000000000,"Retries":4}
ENV_KEYS=PATH,HOSTNAME,DATABASE_URL,JWT_SECRET,NODE_ENV
@@CONTAINER
NAME=/tmdb
IMAGE=ghcr.io/org/tmdb:1.0
STATUS=running
MANAGED=
PROJECT=
SERVICE=
RESTART=unless-stopped
NANOCPUS=0
MEMORY=0
CMD_JSON=null
MOUNTS_JSON=[{"Type":"volume","Name":"tmdb_data","Source":"/var/lib/docker/volumes/tmdb_data/_data","Destination":"/data","RW":true}]
PORTS_JSON={"8080/tcp":[{"HostIp":"0.0.0.0","HostPort":"8090"}]}
EXPOSED_JSON=null
NETS_JSON={"bridge":{},"tmdb_net":{}}
HEALTH_JSON=null
ENV_KEYS=API_KEY
@@CONTAINER
NAME=/otter-openresty
IMAGE=openresty/openresty:alpine
STATUS=running
MANAGED=websites
PROJECT=otter-openresty
SERVICE=openresty
RESTART=always
NANOCPUS=0
MEMORY=0
CMD_JSON=null
MOUNTS_JSON=[]
PORTS_JSON={}
EXPOSED_JSON=null
NETS_JSON={"otter-edge":{}}
HEALTH_JSON=null
ENV_KEYS=PATH
@@CONTAINER
NAME=/tally-postgres
IMAGE=postgres:16-alpine
STATUS=running
MANAGED=
PROJECT=tally
SERVICE=db
RESTART=always
NANOCPUS=0
MEMORY=0
CMD_JSON=null
MOUNTS_JSON=[]
PORTS_JSON={}
EXPOSED_JSON=null
NETS_JSON={"tally_default":{}}
HEALTH_JSON=null
ENV_KEYS=POSTGRES_PASSWORD
@@CONTAINER
NAME=/watchtower
IMAGE=containrrr/watchtower:latest
STATUS=running
MANAGED=
PROJECT=
SERVICE=
RESTART=always
NANOCPUS=0
MEMORY=0
CMD_JSON=null
MOUNTS_JSON=[]
PORTS_JSON={}
EXPOSED_JSON=null
NETS_JSON={"bridge":{}}
HEALTH_JSON=null
ENV_KEYS=PATH
@@CONTAINER
NAME=/otter-app-demo-web-1
IMAGE=ghcr.io/org/demo:1
STATUS=running
MANAGED=app
PROJECT=
SERVICE=
RESTART=unless-stopped
NANOCPUS=0
MEMORY=0
CMD_JSON=null
MOUNTS_JSON=[]
PORTS_JSON={}
EXPOSED_JSON=null
NETS_JSON={"otter-edge":{}}
HEALTH_JSON=null
ENV_KEYS=PATH
@@CONFS
@@CONF tally.puzizi.cn.conf
server {
    listen 80;
    server_name tally.puzizi.cn;
    return 301 https://$host$request_uri;
}
server {
    listen 443 ssl;
    server_name tally.puzizi.cn;
    ssl_certificate /etc/otter/certs/tally.puzizi.cn/fullchain.pem;
    location / {
        proxy_pass http://127.0.0.1:3103;
    }
}
@@CONF tally.velumapp.cn.conf
server {
    listen 443 ssl;
    server_name tally.velumapp.cn;
    ssl_certificate /etc/otter/certs/velumapp.cn/fullchain.pem;
    location / {
        access_by_lua_block { ngx.log(ngx.INFO, "custom") }
        proxy_pass http://host.docker.internal:3103/;
    }
}
@@CONF tmdb.example.com.conf
server {
    listen 80;
    server_name tmdb.example.com;
    location / {
        proxy_pass http://127.0.0.1:8090;
    }
}
"#;

        let list = parse_import_candidates(raw);
        assert_eq!(list.len(), 2, "应排除 openresty/postgres/watchtower/otter.managed=app");

        let tally = list.iter().find(|c| c.container_name == "tally-web").unwrap();
        assert_eq!(tally.compose_project, "tally");
        assert_eq!(tally.container_port, 3000);
        assert_eq!(tally.host_ports, vec![3103]);
        assert_eq!(tally.extra_networks, vec!["otter-db-net", "tally_default"]);
        assert_eq!(tally.env_keys, vec!["DATABASE_URL", "JWT_SECRET", "NODE_ENV"]);
        assert_eq!(tally.cpu_limit, Some(1.5));
        assert_eq!(tally.memory_mb, Some(512));
        assert_eq!(tally.health.kind, HealthKind::Http);
        assert_eq!(tally.health.target, "/healthz");
        assert_eq!(tally.health.port, 0);
        assert_eq!(tally.domains.len(), 2, "同端口 3103 的两个站点应归并到同一候选");
        assert_eq!(tally.legacy_conf_files, vec!["tally.puzizi.cn.conf", "tally.velumapp.cn.conf"]);
        assert!(tally.domains.iter().any(|d| d.host == "tally.puzizi.cn" && d.cert == "tally.puzizi.cn" && d.force_https));
        assert!(tally.domains.iter().any(|d| d.host == "tally.velumapp.cn" && d.cert == "velumapp.cn" && d.has_custom_directives));
        assert!(!tally.has_writable_mounts());
        assert!(!tally.default_stop_old_first());

        let tally_spec = tally.to_default_app_spec();
        tally_spec.validate().unwrap();
        assert_eq!(tally_spec.id, "tally");
        let svc = &tally_spec.services[0];
        assert_eq!(svc.host_port, 0);
        assert!(svc.sync_timezone, "/etc/localtime 应转为 sync_timezone");
        assert_eq!(svc.mounts.len(), 1);
        assert!(svc.mounts[0].read_only);
        assert!(svc.auto_update.zero_downtime, "仅只读挂载应默认开启 zero_downtime");
        assert_eq!(svc.domains.len(), 2);
        assert!(svc.env.iter().all(|e| e.secret && e.has_saved && e.value.is_empty()));

        let tmdb = list.iter().find(|c| c.container_name == "tmdb").unwrap();
        assert!(tmdb.has_writable_mounts());
        assert!(tmdb.default_stop_old_first());
        assert!(tmdb.warnings.iter().any(|w| w.contains("可写存储卷")));
        assert_eq!(tmdb.mounts[0].source, "tmdb_data", "命名卷应优先使用卷名而非 _data 物理路径");
        let tmdb_plan = tmdb.to_default_import_plan();
        assert!(tmdb_plan.stop_old_first);
        assert!(!tmdb_plan.spec.services[0].auto_update.zero_downtime, "可写挂载必须关闭 zero_downtime");
        tmdb_plan.spec.validate().unwrap();
    }

    #[test]
    fn import_migrate_script_dual_mode_rollback_and_sh_valid() {
        let ready = EdgeStatus::Ready { container: "otter-openresty".into(), http_port: 80, https_port: 443 };
        let not_ready = EdgeStatus::NeedsMigration {
            container: "otter-openresty".into(),
            project: "otter-openresty".into(),
            http_port: 80,
            https_port: 443,
        };

        let mut spec = AppSpec::new_default("tally", "Tally");
        spec.services[0].name = "web".into();
        spec.services[0].image = "ghcr.io/org/tally:latest".into();
        spec.services[0].container_port = 3000;
        spec.services[0].host_port = 0;
        spec.services[0].extra_networks = vec!["tally_default".into()];
        spec.services[0].auto_update.zero_downtime = true;
        spec.services[0].env = vec![
            AppEnv { key: "DATABASE_URL".into(), value: String::new(), secret: true, has_saved: true },
            AppEnv { key: "NEW_TOKEN".into(), value: "override-val".into(), secret: true, has_saved: false },
        ];
        spec.services[0].domains.push(AppDomain {
            host: "tally.puzizi.cn".into(),
            routes: vec![AppProxyRoute::for_service("/", "web")],
            cert: "tally.puzizi.cn".into(),
            force_https: true,
            ..Default::default()
        });

        let plan_hot = ImportPlan {
            spec: spec.clone(),
            source_container: "tally-web".into(),
            legacy_conf_files: vec!["tally.puzizi.cn.conf".into(), "tally.velumapp.cn.conf".into()],
            stop_old_first: false,
            append_to_existing: false,
        };

        // 未就绪边缘网络必须拒绝迁入
        assert!(import_migrate_script(&plan_hot, &not_ready).is_err());

        // 单次仅允许迁入 1 个服务，多服务必须拒绝
        let mut multi_plan = plan_hot.clone();
        let mut extra_svc = AppService::default();
        extra_svc.name = "worker".into();
        multi_plan.spec.services.push(extra_svc);
        assert!(import_migrate_script(&multi_plan, &ready).is_err());

        // 模式 A：零中断热切换
        let sh_hot = import_migrate_script(&plan_hot, &ready).unwrap();
        sh_ok(&sh_hot);
        assert!(sh_hot.contains("trap 'rc=$?; if [ \"$rc\" -ne 0 ]; then rollback;"));
        assert!(sh_hot.contains("trap - EXIT"));
        assert!(sh_hot.contains("conf.d.migrated-app-tally"));
        assert!(sh_hot.contains("grep -E '^DATABASE_URL=' \"$SRC_ENV\""));
        assert!(sh_hot.contains("NEW_TOKEN=override-val"));
        assert!(sh_hot.contains("--log-opt max-size=20m --log-opt max-file=5"));
        assert!(sh_hot.contains("rollback()"));
        assert!(sh_hot.contains("nc -z -w 2 \"$1\" \"$2\""), "切流前应实测 OpenResty 到新容器端口连通性");
        assert!(sh_hot.contains("OpenResty 无法连通新容器"), "网关探活失败应自动回滚");
        assert!(!sh_hot.contains("docker rm -f 'tally-web'"), "切流成功后仅停止源容器，不得删除源容器");
        let pos_run = sh_hot.find("docker run -d").unwrap();
        let pos_reload = sh_hot.rfind("openresty -s reload").unwrap();
        let pos_stop = sh_hot.rfind("docker stop -t 30 'tally-web'").unwrap();
        assert!(pos_run < pos_reload && pos_reload < pos_stop, "热切换应先启新容器→重载域名→再停旧容器");

        // 模式 B：先停旧后启新（带可写挂载，用户显式开启 zero_downtime=true 时保留其选择）
        let mut rw_spec = spec;
        rw_spec.id = "tmdb".into();
        rw_spec.services[0].mounts.push(AppMount { source: "tmdb_data".into(), target: "/data".into(), read_only: false });
        rw_spec.services[0].auto_update.zero_downtime = true;
        let plan_stop_first = ImportPlan {
            spec: rw_spec,
            source_container: "tmdb".into(),
            legacy_conf_files: vec!["tmdb.example.com.conf".into()],
            stop_old_first: true,
            append_to_existing: false,
        };
        let sh_stop = import_migrate_script(&plan_stop_first, &ready).unwrap();
        sh_ok(&sh_stop);
        assert!(sh_stop.contains("OLD_STOPPED=1"));
        assert!(sh_stop.contains("docker start 'tmdb'"), "先停旧模式回滚时必须重新拉起旧容器");
        assert!(sh_stop.contains("\"zero_downtime\": true"), "带可写挂载时应尊重用户开启 zero_downtime 的选择");
        let pos_stop_b = sh_stop.find("docker stop -t 30 'tmdb'").unwrap();
        let pos_run_b = sh_stop.find("docker run -d").unwrap();
        assert!(pos_stop_b < pos_run_b, "先停旧模式应先停止旧容器再启动新容器");
    }

    #[test]
    fn health_disabled_passes_no_healthcheck() {
        let mut spec = AppSpec::new_default("hc-test", "HC Test");
        spec.services[0].image = "nginx:alpine".into();
        spec.services[0].container_port = 80;
        spec.services[0].health.kind = HealthKind::Disabled;
        let run = render_run_replica(&spec, &spec.services[0], 1);
        assert!(run.contains("--add-host=host.docker.internal:host-gateway"), "应用容器应默认注入 host.docker.internal");
        assert!(run.contains("--no-healthcheck"), "HealthKind::Disabled 应生成 --no-healthcheck");
        assert!(!run.contains("--health-cmd"));

        let parsed = parse_healthcheck_json(&serde_json::json!({"Test": ["NONE"]}), 80);
        assert_eq!(parsed.kind, HealthKind::Disabled);
        assert_eq!(HealthKind::from_str(HealthKind::Disabled.as_str()), HealthKind::Disabled);

        // host 网络容器引用 127.0.0.1 / localhost 应产生迁移告警
        let raw = "\
@@CONTAINERS
@@ITEM
NAME=tally
IMAGE=ghcr.io/foo/tally:latest
STATUS=Up 3 days
PROJECT=tally
SERVICE=tally
RESTART=always
NANO_CPUS=0
MEMORY=0
ENV_JSON=[\"TALLY_DATABASE_URL=postgresql://u:p@127.0.0.1:5432/tally\",\"TALLY_TRUSTED_PROXIES=127.0.0.1\"]
ENV_KEYS=TALLY_DATABASE_URL,TALLY_TRUSTED_PROXIES
MOUNTS_JSON=[]
PORTS_JSON={}
EXPOSED_JSON={\"3103/tcp\":{}}
NETS_JSON={\"host\":{}}
CMD_JSON=[]
HEALTH_JSON=null
IMG_HEALTH_JSON=null
@@CONFS
";
        let cands = parse_import_candidates(raw);
        assert_eq!(cands.len(), 1);
        assert!(
            cands[0].warnings.iter().any(|w| w.contains("TALLY_DATABASE_URL") && w.contains("host.docker.internal")),
            "host 网络引用 127.0.0.1 应触发告警: {:?}",
            cands[0].warnings
        );
    }

    #[test]
    fn mount_normalize_and_relative_expand() {
        // 相对路径展开
        assert_eq!(
            normalize_mount("./data", "/data", Some("/opt/otter/apps/demo")).unwrap(),
            ("/opt/otter/apps/demo/data".into(), "/data".into())
        );
        assert_eq!(
            normalize_mount("./data/", "/data", None).unwrap(),
            ("./data".into(), "/data".into())
        );
        // 绝对路径与命名卷
        assert_eq!(
            normalize_mount("/var/data", "/app/data", Some("/opt/otter/apps/demo")).unwrap(),
            ("/var/data".into(), "/app/data".into())
        );
        assert_eq!(
            normalize_mount("demo_vol", "/data", Some("/opt/otter/apps/demo")).unwrap(),
            ("demo_vol".into(), "/data".into())
        );
        // 非法情况：容器路径没以 / 开头、.. 穿越、含非法字符的卷名
        assert!(normalize_mount("/var/data", "data", Some("/opt/otter/apps/demo")).unwrap_err().contains("必须以 / 开头"));
        assert!(normalize_mount("../secret", "/data", Some("/opt/otter/apps/demo")).is_err());
        assert!(normalize_mount("./../secret", "/data", Some("/opt/otter/apps/demo")).is_err());
        assert!(normalize_mount("a/b", "/data", Some("/opt/otter/apps/demo")).is_err());

        // render_run_replica 自动展开 ./data 并生成 mkdir -p
        let mut spec = AppSpec::new_default("demo", "Demo");
        spec.services[0].image = "nginx:alpine".into();
        spec.services[0].mounts.push(AppMount { source: "./data".into(), target: "/data".into(), read_only: false });
        let run = render_run_replica(&spec, &spec.services[0], 1);
        assert!(run.contains("mkdir -p '/opt/otter/apps/demo/data'"), "{run}");
        assert!(run.contains("-v '/opt/otter/apps/demo/data:/data'"), "{run}");
    }
}

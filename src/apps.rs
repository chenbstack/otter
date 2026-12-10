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
    #[default]
    None,
    Http,
    Tcp,
    Cmd,
}

impl HealthKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Http => "http",
            Self::Tcp => "tcp",
            Self::Cmd => "cmd",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "http" => Self::Http,
            "tcp" => Self::Tcp,
            "cmd" => Self::Cmd,
            _ => Self::None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "不启用",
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
}

impl Default for AppAutoUpdate {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: crate::crontasks::UpdateSchedule::default(),
            prune_old: true,
        }
    }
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
    /// 是否自动同步宿主机时区（挂载 `/etc/localtime:ro`）
    pub sync_timezone: bool,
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
            sync_timezone: false,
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
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppSpec {
    pub id: String,
    pub name: String,
    pub revision: u32,
    pub updated_at: String,
    pub services: Vec<AppService>,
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
                    },
                    "command": s.command.trim(),
                    "restart_policy": if s.restart_policy.trim().is_empty() { "unless-stopped" } else { s.restart_policy.trim() },
                    "pull_policy": if s.pull_policy.trim() == "always" { "always" } else { "missing" },
                    "extra_networks": s.extra_networks.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).collect::<Vec<_>>(),
                    "sync_timezone": s.sync_timezone,
                })
            })
            .collect();
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "id": self.id,
            "name": self.name.trim(),
            "revision": self.revision,
            "updated_at": self.updated_at,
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
                }).unwrap_or_default();
                let extra_networks: Vec<String> = sv
                    .get("extra_networks")
                    .and_then(|x| x.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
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
                    sync_timezone: sv.get("sync_timezone").and_then(|x| x.as_bool()).unwrap_or(false),
                });
            }
        }
        Some(Self { id, name, revision, updated_at, services })
    }
}

#[derive(Clone, Debug)]
pub struct AppRevision {
    pub rev: u32,
    pub updated_at: String,
    pub spec: AppSpec,
}

#[derive(Clone, Debug, Default)]
pub struct AppRecord {
    pub spec: Option<AppSpec>,
    pub revisions: Vec<AppRevision>,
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
                        let desc = if ns.auto_update.enabled {
                            format!("开启（{}）", ns.auto_update.schedule.describe())
                        } else {
                            "关闭".into()
                        };
                        plan.changes.push(format!("{}：镜像自动更新 → {desc}", ns.name));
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
                    if os.sync_timezone != ns.sync_timezone {
                        plan.changes.push(format!("{}：宿主机时区同步 → {}", ns.name, if ns.sync_timezone { "开启" } else { "关闭" }));
                        touched = true;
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

/// 为单个应用的单个副本生成 `docker run` 启动命令片段（不使用 docker compose，不产生 com.docker.compose.* 标签，不污染「堆栈」页）
pub fn render_run_replica(spec: &AppSpec, svc: &AppService, replica_idx: u32) -> String {
    let cname = format!("otter-app-{}-{}-{replica_idx}", spec.id, svc.name);
    let internal_net = format!("otter-app-{}", spec.id);
    let restart = match svc.restart_policy.as_str() {
        "always" | "on-failure" | "no" => svc.restart_policy.as_str(),
        _ => "unless-stopped",
    };
    let mut cmd = format!(
        "docker run -d --name {cname} --restart {restart} --network {internal_net} --network-alias {svc_alias} --label otter.managed=app --label otter.app={app_id} --label otter.service={svc_name} --label otter.app.rev={rev} --label otter.app.replica={replica_idx}",
        cname = quote(&cname),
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
    if let Some(hcmd) = render_health_cmd(svc) {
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
    for m in svc.mounts.iter().filter(|m| !m.source.trim().is_empty() && !m.target.trim().is_empty()) {
        let ro = if m.read_only { ":ro" } else { "" };
        let spec_m = format!("{}:{}{}", m.source.trim(), m.target.trim(), ro);
        cmd += &format!(" -v {}", quote(&spec_m));
    }
    if svc.sync_timezone {
        // 宿主机存在 /etc/localtime 时动态挂载只读时区文件
        cmd = format!("TZ_ARG=''; [ -e /etc/localtime ] && TZ_ARG='-v /etc/localtime:/etc/localtime:ro'\n{cmd} $TZ_ARG");
    }
    cmd += &format!(" {}", quote(svc.image.trim()));
    if !svc.command.trim().is_empty()
        && let Ok(args) = split_shell_args(svc.command.trim())
    {
        for a in args {
            cmd += &format!(" {}", quote(&a));
        }
    }
    if spec.service_needs_edge(&svc.name) {
        cmd += &format!(
            "\ndocker network connect --alias {} {} {}",
            quote(&svc.edge_alias(&spec.id)),
            quote(srvdata::EDGE_NET),
            quote(&cname),
        );
    }
    for net in svc.extra_networks.iter().map(|n| n.trim()).filter(|n| !n.is_empty() && *n != internal_net && *n != srvdata::EDGE_NET) {
        cmd += &format!(
            "\ndocker network connect {} {} >/dev/null 2>&1 || true",
            quote(net),
            quote(&cname),
        );
    }
    cmd
}

/// 为应用内单个服务渲染 OpenResty 配置文件（写入 `/opt/otter/websites/conf/conf.d/app-<id>-<svc>.conf`）
pub fn render_nginx_conf(spec: &AppSpec, svc: &AppService, http_port: u16, https_port: u16) -> Option<String> {
    if !svc.has_public_domains() {
        return None;
    }
    let mut out = format!("# managed by otter app={} svc={}\n", spec.id, svc.name);

    for d in svc.domains.iter().filter(|d| !d.host.trim().is_empty()) {
        let host = d.host.trim();
        let cert_name = d.effective_cert();
        let has_cert = !cert_name.is_empty();

        // HTTP server 块（保留 ACME webroot 验证路径，便于网站模块自动续期证书）
        out += "server {\n";
        out += &format!("    listen {http_port};\n");
        out += &format!("    server_name {host};\n");
        out += "    location ^~ /.well-known/acme-challenge/ {\n";
        out += "        root /www/acme;\n";
        out += "    }\n";
        if has_cert && d.force_https {
            let target = if https_port == 443 {
                "https://$host$request_uri".to_string()
            } else {
                format!("https://$host:{https_port}$request_uri")
            };
            out += &format!("    location / {{ return 301 {target}; }}\n");
        } else {
            out += &render_domain_body(spec, svc, d, false);
        }
        out += "}\n";

        if has_cert {
            out += "server {\n";
            out += &format!("    listen {https_port} ssl;\n");
            out += "    http2 on;\n";
            out += &format!("    server_name {host};\n");
            out += &format!("    ssl_certificate /etc/otter/certs/{cert_name}/fullchain.pem;\n");
            out += &format!("    ssl_certificate_key /etc/otter/certs/{cert_name}/privkey.pem;\n");
            out += "    ssl_protocols TLSv1.2 TLSv1.3;\n";
            out += &render_domain_body(spec, svc, d, true);
            out += "}\n";
        }
    }
    Some(out)
}

fn render_health_cmd(svc: &AppService) -> Option<String> {
    let port = if svc.health.port > 0 { svc.health.port } else { svc.container_port };
    match svc.health.kind {
        HealthKind::None => None,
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
            "    location {path} {{\n{auth_block}{rewrite_line}        resolver 127.0.0.11 valid=3s ipv6=off;\n        set $otter_upstream {upstream};\n        proxy_pass $otter_upstream;\n        proxy_http_version 1.1;\n        proxy_set_header Host $host;\n        proxy_set_header X-Real-IP $remote_addr;\n        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n        proxy_set_header X-Forwarded-Proto $scheme;\n        proxy_set_header Upgrade $http_upgrade;\n        proxy_set_header Connection \"upgrade\";\n        proxy_read_timeout 300s;\n    }}\n"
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
        for idx in 1..=svc.replicas {
            let cname = format!("otter-app-{}-{}-{idx}", spec.id, svc.name);
            entries.insert(
                cname,
                json!({
                    "auto": true,
                    "schedule": svc.auto_update.schedule.to_json_value(),
                    "prune_old": svc.auto_update.prune_old,
                    "cascade": false,
                }),
            );
        }
    }
    let patch_json = serde_json::to_string(&Value::Object(entries)).unwrap_or_else(|_| "{}".into());
    let prefix = format!("otter-app-{}-", spec.id);
    let cfg = srvdata::DOCKER_UPDATE_JSON;
    // 若服务器上有 python3，增量同步 update.json 中本应用前缀的容器条目，保留其他容器不变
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
fi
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
for d in '{w}'/certs/*; do
  [ -d "$d" ] || continue
  [ -f "$d/fullchain.pem" ] && printf '%s\n' "$(basename "$d")"
done
printf '@@ACME\n'
[ -f '{w}/accounts/acme.json' ] && cat '{w}/accounts/acme.json' 2>/dev/null || true
printf '\n@@DNS\n'
[ -f '{w}/accounts/dns.json' ] && cat '{w}/accounts/dns.json' 2>/dev/null || true
printf '\n@@NETS\n'
docker network ls --format '{{{{.Name}}}}' 2>/dev/null || true
printf '\n@@REGS\n'
if [ -f /root/.docker/config.json ]; then cat /root/.docker/config.json 2>/dev/null || true; elif [ -f "$HOME/.docker/config.json" ]; then cat "$HOME/.docker/config.json" 2>/dev/null || true; fi
printf '\n@@APPS\n'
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
    let (regs_sec, apps_sec) = if let Some((rg, ap)) = rest.split_once("@@APPS\n") {
        (rg, ap)
    } else {
        ("", rest)
    };

    for line in nets_sec.lines() {
        let n = line.trim();
        if !n.is_empty() && !matches!(n, "bridge" | "host" | "none") && n != srvdata::EDGE_NET {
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
        if !c.is_empty() && srvdata::valid_name(c) {
            snap.certs.push(c.to_string());
        }
    }
    snap.certs.sort();

    let mut cur_app: Option<AppRecord> = None;
    let mut mode: Option<&str> = None; // "app" | "rev"
    let mut buf = String::new();
    let flush = |cur: &mut Option<AppRecord>, mode: &mut Option<&str>, buf: &mut String| {
        if let (Some(rec), Some(m)) = (cur.as_mut(), *mode) {
            if let Some(spec) = AppSpec::from_json(buf) {
                if m == "app" {
                    rec.spec = Some(spec);
                } else {
                    rec.revisions.push(AppRevision { rev: spec.revision, updated_at: spec.updated_at.clone(), spec });
                }
            }
        }
        buf.clear();
        *mode = None;
    };

    for line in apps_sec.lines() {
        if line.starts_with("@@APP ") {
            flush(&mut cur_app, &mut mode, &mut buf);
            if let Some(rec) = cur_app.take()
                && rec.spec.is_some()
            {
                snap.apps.push(rec);
            }
            cur_app = Some(AppRecord::default());
            mode = Some("app");
        } else if line.starts_with("@@REV ") {
            flush(&mut cur_app, &mut mode, &mut buf);
            mode = Some("rev");
        } else if mode.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    flush(&mut cur_app, &mut mode, &mut buf);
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
    spec.validate()?;
    let json_txt = spec.to_json();
    if json_txt.contains("OTTER_APP_EOF") {
        return Err("配置内容包含非法标记".into());
    }

    let dir = spec.dir();
    let internal_net = format!("otter-app-{}", spec.id);
    let edge_net = srvdata::EDGE_NET;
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

    // 清理旧容器并按期望副本数直接 docker run 启动（不打 com.docker.compose.* 标签）
    let mut run_script = String::new();
    for svc in &spec.services {
        if svc.pull_policy == "always" && svc.replicas > 0 {
            run_script += &format!("docker pull {}\n", quote(svc.image.trim()));
        }
    }
    run_script += &format!(
        "for cid in $(docker ps -aq --filter 'label=otter.managed=app' --filter 'label=otter.app={id}'); do docker rm -f \"$cid\" >/dev/null 2>&1 || true; done\n",
        id = spec.id
    );
    for svc in &spec.services {
        for idx in 1..=svc.replicas {
            run_script += &render_run_replica(spec, svc, idx);
            run_script.push('\n');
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
                if let Some(conf) = render_nginx_conf(spec, svc, *http_port, *https_port) {
                    let cf = format!("{w}/conf/conf.d/app-{}-{}.conf", spec.id, svc.name);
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

    let update_sync = render_auto_update_sync(spec);
    Ok(format!(
        r#"{lock}
set -e
mkdir -p '{dir}/revisions' '{dir}/secrets'
chmod 750 '{dir}' '{dir}/revisions'
chmod 700 '{dir}/secrets'
docker network inspect '{internal_net}' >/dev/null 2>&1 || docker network create '{internal_net}' >/dev/null
docker network inspect '{edge_net}' >/dev/null 2>&1 || docker network create '{edge_net}' >/dev/null
{secret_script}
cat >'{dir}/app.json.tmp' <<'OTTER_APP_EOF'
{json_txt}OTTER_APP_EOF
chmod 640 '{dir}/app.json.tmp' && mv -f '{dir}/app.json.tmp' '{dir}/app.json'
cp -f '{dir}/app.json' '{dir}/revisions/{rev:04}-app.json'
{run_script}{cert_issue_script}{nginx_sync}{update_sync}"#,
        lock = srvdata::lock_or_fail(),
        rev = spec.revision,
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

/// 一键平滑迁移旧版 `host` 网络的 `otter-openresty` 到 `otter-edge` bridge 网络（带自动回滚）
pub fn migrate_openresty_to_edge_script(container: &str, project: &str, http_port: u16, https_port: u16) -> Result<String, String> {
    if !srvdata::valid_name(project) {
        return Err("无效的 OpenResty 堆栈名称".into());
    }
    let comp_dir = srvdata::compose_dir(project);
    let edge = srvdata::EDGE_NET;
    let w = srvdata::WEB;
    Ok(format!(
        r#"{lock}
set -e
COMP='{comp_dir}/compose.yml'
[ -f "$COMP" ] || {{ echo "未找到 OpenResty compose 文件: $COMP" >&2; exit 1; }}
docker network inspect '{edge}' >/dev/null 2>&1 || docker network create '{edge}' >/dev/null

BAK_COMP="$COMP.bak-host"
BAK_CONF=$(mktemp -d)
cp -f "$COMP" "$BAK_COMP"
cp -a '{w}'/conf/conf.d/*.conf "$BAK_CONF/" 2>/dev/null || true

rollback() {{
  cp -f "$BAK_COMP" "$COMP"
  cp -a "$BAK_CONF"/*.conf '{w}/conf/conf.d/' 2>/dev/null || true
  docker compose -p '{project}' -f "$COMP" up -d --force-recreate >/dev/null 2>&1 || true
  rm -rf "$BAK_CONF"
}}

# 把旧站点里反代本机 127.0.0.1 / localhost 的目标平滑改写为 host.docker.internal
for f in '{w}'/conf/conf.d/*.conf; do
  [ -f "$f" ] || continue
  sed -i.tmp -E 's#(proxy_pass[[:space:]]+https?://)(127\.0\.0\.1|localhost)(:[0-9]+)#\1host.docker.internal\3#g' "$f" && rm -f "$f.tmp"
done

# 重写 compose.yml：移除 network_mode: host，加入显式端口映射、host-gateway 与 otter-edge 网络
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
  echo "迁移后 OpenResty 配置测试失败，已自动回滚" >&2
  exit 1
fi
rm -rf "$BAK_CONF"
"#,
        lock = srvdata::lock_or_fail(),
        ct = quote(container),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh_ok(script: &str) {
        let dir = std::env::temp_dir().join(format!("otter-apps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(format!("{}.sh", script.len()));
        std::fs::write(&f, script).unwrap();
        let out = std::process::Command::new("sh").arg("-n").arg(&f).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::fs::remove_dir_all(&dir).ok();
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
        assert!(conf.contains("resolver 127.0.0.11 valid=3s ipv6=off;"));
        assert!(conf.contains("http://otter-app-shop-api:8080"));
        assert!(conf.contains("/etc/otter/certs/example.com/fullchain.pem"));
        assert!(conf.contains("return 301 https://$host$request_uri;"));
        assert!(conf.contains("return 301 https://api.example.com$request_uri;"));
        assert!(conf.contains("ngx.encode_base64(\"admin:pass123\")"));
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
}

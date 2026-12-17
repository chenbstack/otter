//! `otter-helper app migrate --plan <文件|->`：
//! 以纯 Rust 编排将现有单个容器迁入 Otter 应用，彻底消除不同 Linux 发行版 POSIX sh 差异，
//! 每一步失败均返回明确报错并触发确定性回滚。

use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

type R<T = ()> = Result<T, (i32, String)>;

struct MigratePlan {
    app_id: String,
    app_dir: PathBuf,
    append_to_existing: bool,
    revision: u64,
    app_json: String,
    source_container: String,
    stop_old_first: bool,
    edge_container: String,
    edge_net: String,
    edge_bridge: String,
    websites_dir: PathBuf,
    docker_update_json: PathBuf,
    legacy_conf_files: Vec<String>,
    service: ServicePlan,
}

struct ServicePlan {
    name: String,
    image: String,
    replicas: u32,
    container_port: u16,
    host_port: u16,
    restart_policy: String,
    pull_policy: String,
    command: Vec<String>,
    cpu_limit: Option<f64>,
    memory_mb: Option<u64>,
    sync_timezone: bool,
    auto_update_enabled: bool,
    auto_update_schedule: Value,
    auto_update_prune_old: bool,
    auto_update_zero_downtime: bool,
    auto_update_tag_policy: String,
    health_kind: String,
    health_target: String,
    health_port: u16,
    health_interval_secs: u32,
    health_timeout_secs: u32,
    health_retries: u32,
    env: Vec<EnvPlan>,
    mounts: Vec<MountPlan>,
    extra_networks: Vec<String>,
    needs_edge: bool,
    edge_alias: String,
    nginx_conf: Option<String>,
}

struct EnvPlan {
    key: String,
    value: String,
    secret: bool,
    has_saved: bool,
}

struct MountPlan {
    source: String,
    target: String,
    read_only: bool,
}

struct RollbackGuard {
    app_id: String,
    svc_name: String,
    app_dir: PathBuf,
    append_to_existing: bool,
    orig_app_json: Option<Vec<u8>>,
    created_rev_file: Option<PathBuf>,
    created_env_file: Option<PathBuf>,
    internal_net: String,
    source_container: String,
    edge_container: String,
    websites_dir: PathBuf,
    mig_bak_dir: PathBuf,
    app_created: bool,
    confs_moved: bool,
    old_stopped: bool,
    committed: bool,
}

impl RollbackGuard {
    fn new(p: &MigratePlan) -> Self {
        let bak_name = if p.append_to_existing {
            format!("conf.d.migrated-app-{}-{}", p.app_id, p.service.name)
        } else {
            format!("conf.d.migrated-app-{}", p.app_id)
        };
        Self {
            app_id: p.app_id.clone(),
            svc_name: p.service.name.clone(),
            app_dir: p.app_dir.clone(),
            append_to_existing: p.append_to_existing,
            orig_app_json: None,
            created_rev_file: None,
            created_env_file: None,
            internal_net: format!("otter-app-{}", p.app_id),
            source_container: p.source_container.clone(),
            edge_container: p.edge_container.clone(),
            websites_dir: p.websites_dir.clone(),
            mig_bak_dir: p.websites_dir.join("conf").join(bak_name),
            app_created: false,
            confs_moved: false,
            old_stopped: false,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }

    fn rollback(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;

        // 1. 清理新建的应用容器（增量迁入已有应用时仅清理本次新增的服务容器，绝不碰已有服务）
        let app_filter = format!("label=otter.app={}", self.app_id);
        let svc_filter = format!("label=otter.service={}", self.svc_name);
        let mut ps_args = vec!["ps", "-aq", "--filter", "label=otter.managed=app", "--filter", &app_filter];
        if self.append_to_existing {
            ps_args.push("--filter");
            ps_args.push(&svc_filter);
        }
        if let Ok(out) = Command::new("docker").args(&ps_args).output() {
            for cid in String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|s| !s.is_empty()) {
                let _ = Command::new("docker").args(["rm", "-f", cid]).output();
            }
        }

        // 2. 清理新建的应用内网（仅新建应用时）
        if !self.append_to_existing {
            let _ = Command::new("docker").args(["network", "rm", &self.internal_net]).output();
        }

        // 3. 清理新写入的站点配置（增量迁入时仅清理本次服务的 conf）
        let conf_d = self.websites_dir.join("conf").join("conf.d");
        if self.append_to_existing {
            let _ = fs::remove_file(conf_d.join(format!("app-{}-{}.conf", self.app_id, self.svc_name)));
        } else {
            let prefix = format!("app-{}-", self.app_id);
            if let Ok(entries) = fs::read_dir(&conf_d) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let s = name.to_string_lossy();
                    if s.starts_with(&prefix) && s.ends_with(".conf") {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }

        // 4. 恢复被归档的旧站点 .conf 并重载 OpenResty
        if self.confs_moved && self.mig_bak_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&self.mig_bak_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("conf") {
                        let dst = conf_d.join(entry.file_name());
                        let _ = fs::copy(&path, &dst);
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.mig_bak_dir);
        }
        let _ = reload_openresty(&self.edge_container);

        // 5. 清理新建目录或恢复已有应用的 app.json
        if self.append_to_existing {
            if let Some(orig) = &self.orig_app_json {
                let _ = fs::write(self.app_dir.join("app.json"), orig);
            }
            if let Some(rf) = &self.created_rev_file {
                let _ = fs::remove_file(rf);
            }
            if let Some(ef) = &self.created_env_file {
                let _ = fs::remove_file(ef);
            }
        } else if self.app_created {
            let _ = fs::remove_dir_all(&self.app_dir);
        }

        // 6. 若已停止源容器，自动重新拉起
        if self.old_stopped {
            let _ = Command::new("docker").args(["start", &self.source_container]).output();
        }
    }
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        self.rollback();
    }
}

pub fn run(plan_arg: &str) -> R {
    let raw = if plan_arg == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf).map_err(|e| (4, format!("读取标准输入计划失败: {e}")))?;
        buf
    } else {
        fs::read_to_string(plan_arg).map_err(|e| (4, format!("读取计划文件失败: {e}")))?
    };

    let plan = parse_plan(&raw)?;
    execute(&plan)
}

fn parse_plan(raw: &str) -> R<MigratePlan> {
    let v: Value = serde_json::from_str(raw).map_err(|e| (2, format!("迁入计划 JSON 无效: {e}")))?;
    let s = |key: &str| -> R<String> {
        v.get(key)
            .and_then(Value::as_str)
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .ok_or_else(|| (2, format!("迁入计划缺少字段 {key}")))
    };

    let app_id = s("app_id")?;
    let app_dir = PathBuf::from(s("app_dir")?);
    let append_to_existing = v.get("append_to_existing").and_then(Value::as_bool).unwrap_or(false);
    let revision = v.get("revision").and_then(Value::as_u64).unwrap_or(1);
    let app_json = v
        .get("app_json")
        .and_then(Value::as_str)
        .ok_or_else(|| (2, "迁入计划缺少 app_json".to_string()))?
        .to_string();
    let source_container = s("source_container")?;
    let stop_old_first = v.get("stop_old_first").and_then(Value::as_bool).unwrap_or(false);
    let edge_container = s("edge_container")?;
    let edge_net = v.get("edge_net").and_then(Value::as_str).unwrap_or("otter-edge").to_string();
    let edge_bridge = v.get("edge_bridge").and_then(Value::as_str).unwrap_or("otter-edge0").to_string();
    let websites_dir = PathBuf::from(v.get("websites_dir").and_then(Value::as_str).unwrap_or("/opt/otter/websites"));
    let docker_update_json = PathBuf::from(
        v.get("docker_update_json")
            .and_then(Value::as_str)
            .unwrap_or("/opt/otter/docker/update.json"),
    );
    let legacy_conf_files: Vec<String> = v
        .get("legacy_conf_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let sv = v.get("service").ok_or_else(|| (2, "迁入计划缺少 service".to_string()))?;
    let ss = |key: &str| -> R<String> {
        sv.get(key)
            .and_then(Value::as_str)
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .ok_or_else(|| (2, format!("service 缺少字段 {key}")))
    };

    let health = sv.get("health");
    let au = sv.get("auto_update");

    let env: Vec<EnvPlan> = sv
        .get("env")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let key = item.get("key")?.as_str()?.trim().to_string();
                    if key.is_empty() {
                        return None;
                    }
                    Some(EnvPlan {
                        key,
                        value: item.get("value").and_then(Value::as_str).unwrap_or("").to_string(),
                        secret: item.get("secret").and_then(Value::as_bool).unwrap_or(true),
                        has_saved: item.get("has_saved").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mounts: Vec<MountPlan> = sv
        .get("mounts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let source = item.get("source")?.as_str()?.trim().to_string();
                    let target = item.get("target")?.as_str()?.trim().to_string();
                    if source.is_empty() || target.is_empty() {
                        return None;
                    }
                    Some(MountPlan {
                        source,
                        target,
                        read_only: item.get("read_only").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let extra_networks: Vec<String> = sv
        .get("extra_networks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let command: Vec<String> = sv
        .get("command")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();

    let service = ServicePlan {
        name: ss("name")?,
        image: ss("image")?,
        replicas: sv.get("replicas").and_then(Value::as_u64).unwrap_or(1) as u32,
        container_port: sv.get("container_port").and_then(Value::as_u64).unwrap_or(0) as u16,
        host_port: sv.get("host_port").and_then(Value::as_u64).unwrap_or(0) as u16,
        restart_policy: sv
            .get("restart_policy")
            .and_then(Value::as_str)
            .unwrap_or("unless-stopped")
            .to_string(),
        pull_policy: sv.get("pull_policy").and_then(Value::as_str).unwrap_or("missing").to_string(),
        command,
        cpu_limit: sv.get("cpu_limit").and_then(Value::as_f64),
        memory_mb: sv.get("memory_mb").and_then(Value::as_u64),
        sync_timezone: sv.get("sync_timezone").and_then(Value::as_bool).unwrap_or(true),
        auto_update_enabled: au.and_then(|x| x.get("enabled")).and_then(Value::as_bool).unwrap_or(false),
        auto_update_schedule: au.and_then(|x| x.get("schedule")).cloned().unwrap_or(Value::Null),
        auto_update_prune_old: au.and_then(|x| x.get("prune_old")).and_then(Value::as_bool).unwrap_or(true),
        auto_update_zero_downtime: au
            .and_then(|x| x.get("zero_downtime"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        auto_update_tag_policy: au
            .and_then(|x| x.get("tag_policy"))
            .and_then(Value::as_str)
            .unwrap_or("exact")
            .to_string(),
        health_kind: health
            .and_then(|h| h.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string(),
        health_target: health
            .and_then(|h| h.get("target"))
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_string(),
        health_port: health.and_then(|h| h.get("port")).and_then(Value::as_u64).unwrap_or(0) as u16,
        health_interval_secs: health
            .and_then(|h| h.get("interval_secs"))
            .and_then(Value::as_u64)
            .unwrap_or(15) as u32,
        health_timeout_secs: health
            .and_then(|h| h.get("timeout_secs"))
            .and_then(Value::as_u64)
            .unwrap_or(5) as u32,
        health_retries: health.and_then(|h| h.get("retries")).and_then(Value::as_u64).unwrap_or(3) as u32,
        env,
        mounts,
        extra_networks,
        needs_edge: sv.get("needs_edge").and_then(Value::as_bool).unwrap_or(false),
        edge_alias: sv
            .get("edge_alias")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| format!("otter-app-{}-{}", app_id, sv.get("name").and_then(Value::as_str).unwrap_or("web"))),
        nginx_conf: sv
            .get("nginx_conf")
            .and_then(Value::as_str)
            .filter(|x| !x.trim().is_empty())
            .map(String::from),
    };

    Ok(MigratePlan {
        app_id,
        app_dir,
        append_to_existing,
        revision,
        app_json,
        source_container,
        stop_old_first,
        edge_container,
        edge_net,
        edge_bridge,
        websites_dir,
        docker_update_json,
        legacy_conf_files,
        service,
    })
}

fn execute(plan: &MigratePlan) -> R {
    // 0. 前置校验
    if plan.append_to_existing {
        if !plan.app_dir.join("app.json").is_file() {
            return Err((4, format!("目标应用「{}」不存在或配置缺失", plan.app_id)));
        }
    } else if plan.app_dir.exists() {
        return Err((4, format!("应用目录已存在（应用标识「{}」已被占用），请更换应用标识", plan.app_id)));
    }
    let inspect = docker(&["inspect", &plan.source_container]);
    if inspect.is_err() {
        return Err((4, format!("源容器不存在：{}", plan.source_container)));
    }

    let mut guard = RollbackGuard::new(plan);

    // 1. 创建或校验应用目录与权限
    let rev_dir = plan.app_dir.join("revisions");
    let sec_dir = plan.app_dir.join("secrets");
    if plan.append_to_existing {
        let orig = fs::read(plan.app_dir.join("app.json")).map_err(|e| (4, format!("读取目标应用配置失败: {e}")))?;
        guard.orig_app_json = Some(orig);
        fs::create_dir_all(&rev_dir).map_err(|e| (4, format!("创建修订目录失败: {e}")))?;
        fs::create_dir_all(&sec_dir).map_err(|e| (4, format!("创建密钥目录失败: {e}")))?;
    } else {
        fs::create_dir_all(&rev_dir).map_err(|e| (4, format!("创建应用目录失败: {e}")))?;
        guard.app_created = true;
        fs::create_dir_all(&sec_dir).map_err(|e| (4, format!("创建密钥目录失败: {e}")))?;
        set_mode(&plan.app_dir, 0o750)?;
        set_mode(&rev_dir, 0o750)?;
        set_mode(&sec_dir, 0o700)?;
    }

    // 2. 确保应用内网与 otter-edge 边缘网络就绪
    let internal_net = format!("otter-app-{}", plan.app_id);
    if docker(&["network", "inspect", &internal_net]).is_err() {
        docker(&["network", "create", &internal_net]).map_err(|e| (4, format!("创建应用内网 {internal_net} 失败: {e}")))?;
    }
    if docker(&["network", "inspect", &plan.edge_net]).is_err() {
        let opt = format!("com.docker.network.bridge.name={}", plan.edge_bridge);
        docker(&["network", "create", "-o", &opt, &plan.edge_net])
            .map_err(|e| (4, format!("创建边缘网络 {} 失败: {e}", plan.edge_net)))?;
    }

    // 3. 写入机密 .env 文件（合并源容器保留值与用户覆盖值）
    let svc = &plan.service;
    let secret_envs: Vec<&EnvPlan> = svc.env.iter().filter(|e| e.secret).collect();
    let env_file_path = sec_dir.join(format!("{}.env", svc.name));
    if !secret_envs.is_empty() {
        let need_src_env = secret_envs.iter().any(|e| e.value.is_empty() && e.has_saved);
        let src_map = if need_src_env { read_source_env(&plan.source_container) } else { HashMap::new() };
        let mut lines = String::new();
        for e in &secret_envs {
            if e.value.is_empty() && e.has_saved {
                if let Some(orig) = src_map.get(&e.key) {
                    lines.push_str(&format!("{}={orig}\n", e.key));
                }
            } else {
                lines.push_str(&format!("{}={}\n", e.key, e.value));
            }
        }
        fs::write(&env_file_path, lines).map_err(|e| (4, format!("写入环境变量文件失败: {e}")))?;
        set_mode(&env_file_path, 0o600)?;
        guard.created_env_file = Some(env_file_path.clone());
    }

    // 4. 原子写入 app.json 与修订快照
    let app_json_tmp = plan.app_dir.join("app.json.tmp");
    let app_json_path = plan.app_dir.join("app.json");
    fs::write(&app_json_tmp, &plan.app_json).map_err(|e| (4, format!("写入 app.json 失败: {e}")))?;
    set_mode(&app_json_tmp, 0o640)?;
    fs::rename(&app_json_tmp, &app_json_path).map_err(|e| (4, format!("保存 app.json 失败: {e}")))?;
    let rev_file = rev_dir.join(format!("{:04}-app.json", plan.revision));
    fs::copy(&app_json_path, &rev_file).map_err(|e| (4, format!("写入修订快照失败: {e}")))?;
    guard.created_rev_file = Some(rev_file);

    // 5. 模式 B：先停旧容器释放存储锁/端口
    if plan.stop_old_first {
        docker(&["stop", "-t", "30", &plan.source_container])
            .map_err(|e| (4, format!("停止源容器 {} 失败: {e}", plan.source_container)))?;
        guard.old_stopped = true;
    }

    // 6. 拉取镜像（若 pull_policy == always）并启动新副本 + 等待就绪
    if svc.pull_policy == "always" && svc.replicas > 0 {
        docker(&["pull", &svc.image]).map_err(|e| (4, format!("拉取镜像 {} 失败: {e}", svc.image)))?;
    }

    let has_secret_file = !secret_envs.is_empty();
    for idx in 1..=svc.replicas {
        let cname = format!("otter-app-{}-{}-{idx}", plan.app_id, svc.name);
        let run_args = build_docker_run_args(plan, idx, &cname, &internal_net, has_secret_file.then_some(&env_file_path));
        let arg_refs: Vec<&str> = run_args.iter().map(String::as_str).collect();
        docker(&arg_refs).map_err(|e| (4, format!("启动新容器 {cname} 失败: {e}")))?;

        if svc.needs_edge {
            docker(&["network", "connect", "--alias", &svc.edge_alias, &plan.edge_net, &cname])
                .map_err(|e| (4, format!("将新容器 {cname} 接入边缘网络 {} 失败: {e}", plan.edge_net)))?;
        }
        for net in &svc.extra_networks {
            if net != &internal_net && net != &plan.edge_net {
                docker(&["network", "connect", net, &cname])
                    .map_err(|e| (4, format!("将新容器 {cname} 接入附加网络 {net} 失败: {e}")))?;
            }
        }

        wait_container_ready(&cname)?;
    }

    // 7. 切流前实测 OpenResty -> 新容器 TCP 连通性
    if svc.container_port > 0 && svc.needs_edge {
        probe_edge_connectivity(&plan.edge_container, &svc.edge_alias, svc.container_port)?;
    }

    // 8. 归档旧站点 .conf、写入新 app-<id>-<svc>.conf 并校验重载 OpenResty
    let conf_d = plan.websites_dir.join("conf").join("conf.d");
    if !plan.legacy_conf_files.is_empty() {
        fs::create_dir_all(&guard.mig_bak_dir).map_err(|e| (4, format!("创建旧站点备份目录失败: {e}")))?;
        guard.confs_moved = true;
        for cf in &plan.legacy_conf_files {
            let src_cf = conf_d.join(cf);
            if src_cf.is_file() {
                let dst_cf = guard.mig_bak_dir.join(cf);
                fs::rename(&src_cf, &dst_cf).map_err(|e| (4, format!("归档旧站点配置 {cf} 失败: {e}")))?;
            }
        }
    }
    if let Some(conf_body) = &svc.nginx_conf {
        let cf_path = conf_d.join(format!("app-{}-{}.conf", plan.app_id, svc.name));
        fs::write(&cf_path, conf_body).map_err(|e| (4, format!("写入新站点配置失败: {e}")))?;
        set_mode(&cf_path, 0o640)?;
    }
    test_openresty(&plan.edge_container)?;
    reload_openresty(&plan.edge_container)?;

    // 9. 模式 A：零中断切流成功后再停止旧容器（不删除）
    if !plan.stop_old_first {
        let _ = docker(&["stop", "-t", "30", &plan.source_container]);
    }

    // 10. 增量同步 /opt/otter/docker/update.json
    sync_auto_update_json(plan)?;

    guard.commit();
    println!("OK {}", plan.app_id);
    Ok(())
}

fn build_docker_run_args(
    plan: &MigratePlan,
    replica_idx: u32,
    cname: &str,
    internal_net: &str,
    env_file: Option<&PathBuf>,
) -> Vec<String> {
    let svc = &plan.service;
    let restart = match svc.restart_policy.as_str() {
        "always" | "on-failure" | "no" | "unless-stopped" => svc.restart_policy.as_str(),
        _ => "unless-stopped",
    };

    let mut args = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        cname.into(),
        "--restart".into(),
        restart.into(),
        "--add-host=host.docker.internal:host-gateway".into(),
        "--log-opt".into(),
        "max-size=20m".into(),
        "--log-opt".into(),
        "max-file=5".into(),
        "--network".into(),
        internal_net.into(),
        "--network-alias".into(),
        svc.name.clone(),
        "--label".into(),
        "otter.managed=app".into(),
        "--label".into(),
        format!("otter.app={}", plan.app_id),
        "--label".into(),
        format!("otter.service={}", svc.name),
        "--label".into(),
        format!("otter.app.rev={}", plan.revision),
        "--label".into(),
        format!("otter.app.replica={replica_idx}"),
    ];

    if let Some(cpu) = svc.cpu_limit {
        args.push("--cpus".into());
        args.push(format!("{cpu:.2}"));
    }
    if let Some(mem) = svc.memory_mb {
        args.push("--memory".into());
        args.push(format!("{mem}m"));
    }
    if svc.host_port > 0 && svc.container_port > 0 && svc.replicas == 1 {
        args.push("-p".into());
        args.push(format!("{}:{}", svc.host_port, svc.container_port));
    }
    if svc.auto_update_enabled {
        args.push("--label".into());
        args.push("otter.auto-update=1".into());
    }

    match svc.health_kind.as_str() {
        "disabled" => args.push("--no-healthcheck".into()),
        "http" | "tcp" | "cmd" => {
            if let Some(hcmd) = render_health_cmd(svc) {
                args.push("--health-cmd".into());
                args.push(hcmd);
                args.push("--health-interval".into());
                args.push(format!("{}s", svc.health_interval_secs.max(5)));
                args.push("--health-timeout".into());
                args.push(format!("{}s", svc.health_timeout_secs.max(1)));
                args.push("--health-retries".into());
                args.push(svc.health_retries.max(1).to_string());
            }
        }
        _ => {}
    }

    for e in svc.env.iter().filter(|e| !e.secret) {
        args.push("-e".into());
        args.push(format!("{}={}", e.key, e.value));
    }
    if let Some(ef) = env_file {
        args.push("--env-file".into());
        args.push(ef.to_string_lossy().into_owned());
    }
    for m in &svc.mounts {
        args.push("-v".into());
        let ro = if m.read_only { ":ro" } else { "" };
        args.push(format!("{}:{}{ro}", m.source, m.target));
    }
    if svc.sync_timezone && Path::new("/etc/localtime").exists() {
        args.push("-v".into());
        args.push("/etc/localtime:/etc/localtime:ro".into());
    }

    args.push(svc.image.clone());
    for c in &svc.command {
        args.push(c.clone());
    }
    args
}

fn render_health_cmd(svc: &ServicePlan) -> Option<String> {
    let port = if svc.health_port > 0 { svc.health_port } else { svc.container_port };
    match svc.health_kind.as_str() {
        "http" => {
            if port == 0 {
                return None;
            }
            let p = svc.health_target.trim();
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
        "tcp" => {
            if port == 0 {
                return None;
            }
            Some(format!(
                "sh -c 'nc -z 127.0.0.1 {port} >/dev/null 2>&1 || (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null'"
            ))
        }
        "cmd" => {
            let c = svc.health_target.trim();
            (!c.is_empty()).then(|| c.to_string())
        }
        _ => None,
    }
}

fn wait_container_ready(cname: &str) -> R {
    let mut last_st = String::from("unknown");
    let mut last_hl = String::from("none");
    for i in 1..=60 {
        let out = docker(&[
            "inspect",
            "-f",
            "{{.State.Status}}|{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}",
            cname,
        ]);
        let (st, hl) = match out {
            Ok(line) => {
                let mut parts = line.trim().splitn(2, '|');
                (
                    parts.next().unwrap_or("dead").to_string(),
                    parts.next().unwrap_or("none").to_string(),
                )
            }
            Err(_) => ("dead".to_string(), "none".to_string()),
        };
        last_st = st.clone();
        last_hl = hl.clone();
        if st == "exited" || st == "dead" || hl == "unhealthy" {
            break;
        }
        if st == "running" && (hl == "healthy" || (hl == "none" && i >= 3)) {
            return Ok(());
        }
        thread::sleep(Duration::from_secs(1));
    }

    let logs = tail_container_logs(cname);
    if logs.is_empty() {
        Err((4, format!("新容器 {cname} 未通过就绪检查（status={last_st}, health={last_hl}）")))
    } else {
        Err((4, format!("新容器 {cname} 未通过就绪检查（status={last_st}, health={last_hl}），日志：{logs}")))
    }
}

fn tail_container_logs(cname: &str) -> String {
    let Ok(out) = Command::new("docker").args(["logs", "--tail", "5", cname]).output() else {
        return String::new();
    };
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !combined.is_empty() {
            combined.push(' ');
        }
        combined.push_str(&err);
    }
    let flat: String = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut trimmed = String::new();
    for ch in flat.chars().take(240) {
        trimmed.push(ch);
    }
    trimmed
}

fn probe_edge_connectivity(edge_container: &str, alias: &str, port: u16) -> R {
    let probe_sh = r#"
if command -v nc >/dev/null 2>&1; then
  nc -z -w 2 "$1" "$2" >/dev/null 2>&1
elif command -v resty >/dev/null 2>&1; then
  resty -e 'local s=ngx.socket.tcp(); s:settimeout(2000); local ok=s:connect(arg[1], tonumber(arg[2])); if ok then s:close() else os.exit(1) end' "$1" "$2" >/dev/null 2>&1
else
  exit 0
fi
"#;
    let port_s = port.to_string();
    for _ in 0..3 {
        if docker(&["exec", edge_container, "sh", "-c", probe_sh, "_", alias, &port_s]).is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_secs(1));
    }
    Err((4, format!("OpenResty 无法连通新容器 {alias}:{port}，请检查容器监听地址与端口")))
}

fn test_openresty(edge_container: &str) -> R {
    match docker(&["exec", edge_container, "openresty", "-t"]) {
        Ok(_) => Ok(()),
        Err(e1) => match docker(&["exec", edge_container, "nginx", "-t"]) {
            Ok(_) => Ok(()),
            Err(_) => Err((4, format!("OpenResty 配置校验失败: {e1}"))),
        },
    }
}

fn reload_openresty(edge_container: &str) -> R {
    match docker(&["exec", edge_container, "openresty", "-s", "reload"]) {
        Ok(_) => Ok(()),
        Err(e1) => match docker(&["exec", edge_container, "nginx", "-s", "reload"]) {
            Ok(_) => Ok(()),
            Err(_) => Err((4, format!("OpenResty 重载失败: {e1}"))),
        },
    }
}

fn read_source_env(src: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(raw) = docker(&["inspect", "-f", "{{json .Config.Env}}", src]) else {
        return map;
    };
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw.trim()) else {
        return map;
    };
    for item in arr {
        if let Some(line) = item.as_str()
            && let Some((k, v)) = line.split_once('=')
        {
            map.insert(k.trim().to_string(), v.to_string());
        }
    }
    map
}

fn sync_auto_update_json(plan: &MigratePlan) -> R {
    let path = &plan.docker_update_json;
    let prefix = if plan.append_to_existing {
        format!("otter-app-{}-{}-", plan.app_id, plan.service.name)
    } else {
        format!("otter-app-{}-", plan.app_id)
    };
    let mut data = if path.is_file() {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({ "version": 2, "containers": {} }))
    } else {
        json!({ "version": 2, "containers": {} })
    };

    let Some(obj) = data.as_object_mut() else {
        return Ok(());
    };
    if !obj.get("containers").is_some_and(Value::is_object) {
        obj.insert("containers".into(), json!({}));
    }
    let cts = obj.get_mut("containers").and_then(Value::as_object_mut).unwrap();
    cts.retain(|k, _| !k.starts_with(&prefix) && k != &plan.source_container);

    let svc = &plan.service;
    if svc.auto_update_enabled {
        for idx in 1..=svc.replicas {
            let cname = format!("otter-app-{}-{}-{idx}", plan.app_id, svc.name);
            cts.insert(
                cname,
                json!({
                    "auto": true,
                    "schedule": svc.auto_update_schedule,
                    "prune_old": svc.auto_update_prune_old,
                    "cascade": false,
                    "start_first": svc.auto_update_zero_downtime,
                    "tag_policy": svc.auto_update_tag_policy,
                }),
            );
        }
    }

    if !cts.is_empty() || path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&data).map_err(|e| (4, format!("序列化 update.json 失败: {e}")))?;
        fs::write(&tmp, text).map_err(|e| (4, format!("写入 update.json 失败: {e}")))?;
        fs::rename(&tmp, path).map_err(|e| (4, format!("保存 update.json 失败: {e}")))?;
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> R {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| (4, format!("设置 {} 权限失败: {e}", path.display())))
}

fn docker(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| format!("无法执行 docker {}: {e}", args.first().copied().unwrap_or("")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("退出码 {}", out.status.code().unwrap_or(-1))
        };
        let flat: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        Err(flat.chars().take(240).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_build_run_args() {
        let raw = json!({
            "app_id": "tally",
            "app_dir": "/opt/otter/apps/tally",
            "revision": 1,
            "app_json": "{}",
            "source_container": "tally",
            "stop_old_first": true,
            "edge_container": "otter-openresty",
            "edge_net": "otter-edge",
            "edge_bridge": "otter-edge0",
            "websites_dir": "/opt/otter/websites",
            "docker_update_json": "/opt/otter/docker/update.json",
            "legacy_conf_files": ["tally.puzizi.cn.conf"],
            "service": {
                "name": "tally",
                "image": "stash.chenz.cc:5080/velum/tally:latest",
                "replicas": 1,
                "container_port": 3103,
                "host_port": 0,
                "restart_policy": "always",
                "pull_policy": "missing",
                "command": [],
                "sync_timezone": false,
                "health": { "kind": "disabled", "target": "/", "port": 0, "interval_secs": 15, "timeout_secs": 5, "retries": 3 },
                "env": [{ "key": "FOO", "value": "bar", "secret": true, "has_saved": false }],
                "mounts": [{ "source": "/opt/data", "target": "/data", "read_only": false }],
                "extra_networks": ["1panel-network"],
                "needs_edge": true,
                "edge_alias": "otter-app-tally-tally",
                "nginx_conf": "server { listen 80; }"
            }
        })
        .to_string();

        let plan = parse_plan(&raw).unwrap();
        let env_f = PathBuf::from("/opt/otter/apps/tally/secrets/tally.env");
        let args = build_docker_run_args(&plan, 1, "otter-app-tally-tally-1", "otter-app-tally", Some(&env_f));
        assert!(args.contains(&"--add-host=host.docker.internal:host-gateway".to_string()));
        assert!(args.contains(&"--no-healthcheck".to_string()));
        assert!(args.contains(&"--env-file".to_string()));
        assert!(args.contains(&"/opt/data:/data".to_string()));
    }
}

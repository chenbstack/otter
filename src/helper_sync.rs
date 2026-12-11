//! 进入服务器管理界面(容器模式)后,在后台检查 otter-helper:没装或版本和内嵌的不一致就推送(决策 0016、0019)。
//! 这样网站、防火墙、备份列表的读取一连上就能走 helper(`state read`),不用等到申请证书这类操作才顺带安装。
//! 只在进入管理界面时触发,终端和文件模式不碰服务器;之后把过时的定时任务脚本换成新版(`scriptsync`);每个标签每次连接只做一次;失败只写日志,不打扰界面(helper 不可用时各页面本来就退回 shell)。

use std::collections::HashMap;

use gpui::Context;

use crate::{Home, backupstore as bs, logs, scriptsync as ss};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperStatus {
    Probing,
    Deploying,
    /// 已就绪，附带远端实际版本号（如 `0.9.11`）
    Ready(String),
    /// 推送失败或不可用，附带简要原因
    Failed(String),
    /// 非 Linux 或无对应架构内嵌二进制
    Unsupported,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Probing,
    Deploying,
    /// helper 处理完了(参数:能不能用),开始扫定时任务脚本;非 Linux 直接 Done
    Helper(bool),
    Scanning(bool),
    Applying,
    Done,
}

struct Entry {
    phase: Phase,
    status: HelperStatus,
}

#[derive(Default)]
pub struct HelperSync(HashMap<u64, Entry>);

impl HelperSync {
    fn tag(id: u64) -> String {
        format!("hsync:{id}")
    }

    fn parse_ver(line: &str) -> String {
        line.split_whitespace()
            .nth(1)
            .filter(|v| !v.is_empty())
            .unwrap_or(bs::HELPER_VERSION)
            .to_string()
    }
}

impl Home {
    /// 当前聚焦标签的 otter-helper 同步状态与版本号（供概览页展示）
    pub(crate) fn helper_status(&self) -> Option<HelperStatus> {
        if self.demo {
            return Some(HelperStatus::Ready(bs::HELPER_VERSION.to_string()));
        }
        let id = self.workspace.active.and_then(|i| self.workspace.tabs.get(i))?.id;
        self.helper_sync.0.get(&id).map(|e| e.status.clone())
    }

    /// 手动重新触发当前标签的 otter-helper 探测与同步
    pub(crate) fn helper_resync(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        if let Some(id) = self.workspace.active.and_then(|i| self.workspace.tabs.get(i)).map(|t| t.id) {
            self.helper_sync.0.remove(&id);
            cx.notify();
        }
    }

    /// 每次渲染前调用(`bs_pump`):对进入过管理界面且已连上的标签推进「探测 → 推送」
    pub(crate) fn helper_sync_pump(&mut self, _cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        // 关掉的标签不再记着
        let live: Vec<u64> = self.workspace.tabs.iter().filter(|t| t.docker.is_some()).map(|t| t.id).collect();
        self.helper_sync.0.retain(|id, _| live.contains(id));
        for t in &self.workspace.tabs {
            let (Some(d), id) = (t.docker.as_ref(), t.id) else { continue };
            let tag = HelperSync::tag(id);
            let cur_phase = self.helper_sync.0.get(&id).map(|e| e.phase);
            match cur_phase {
                None => {
                    if t.mode == crate::workspace::NodeMode::Containers && d.status() == crate::sftp::Status::Ready {
                        d.host_run(&tag, bs::probe_script(), 20);
                        self.helper_sync.0.insert(id, Entry { phase: Phase::Probing, status: HelperStatus::Probing });
                    }
                }
                Some(Phase::Probing) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    let Ok(out) = r else {
                        let err = r.err().unwrap_or_else(|| "探测失败".into());
                        self.helper_sync.0.insert(id, Entry { phase: Phase::Done, status: HelperStatus::Failed(err) });
                        continue;
                    };
                    let (arch, os, ver) = bs::parse_probe(&out);
                    if os != "Linux" {
                        self.helper_sync.0.insert(id, Entry { phase: Phase::Done, status: HelperStatus::Unsupported });
                        continue;
                    }
                    if bs::version_ok(&ver) {
                        self.helper_sync.0.insert(
                            id,
                            Entry { phase: Phase::Helper(true), status: HelperStatus::Ready(HelperSync::parse_ver(&ver)) },
                        );
                        continue;
                    }
                    let Some(gz) = bs::helper_gz(&arch) else {
                        logs::push(logs::Level::Debug, "helper", format!("没有 {arch} 架构的内嵌 otter-helper,跳过"));
                        self.helper_sync.0.insert(id, Entry { phase: Phase::Helper(false), status: HelperStatus::Unsupported });
                        continue;
                    };
                    logs::push(logs::Level::Info, "helper", format!("服务器上的 otter-helper {},推送 {}", if ver.is_empty() { "未安装".to_string() } else { format!("是 {ver}") }, bs::HELPER_VERSION));
                    d.host_run_in(&tag, bs::deploy_script(), crate::srvdata::b64(gz), 120);
                    self.helper_sync.0.insert(id, Entry { phase: Phase::Deploying, status: HelperStatus::Deploying });
                }
                Some(Phase::Deploying) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    let ok = r.is_ok();
                    let status = match r {
                        Ok(o) => {
                            let line = o.lines().last().unwrap_or("").trim();
                            logs::push(logs::Level::Info, "helper", format!("otter-helper 已更新:{line}"));
                            HelperStatus::Ready(HelperSync::parse_ver(line))
                        }
                        Err(e) => {
                            logs::push(logs::Level::Warn, "helper", format!("推送 otter-helper 失败(各页面仍用 shell 读取):{e}"));
                            HelperStatus::Failed(e)
                        }
                    };
                    self.helper_sync.0.insert(id, Entry { phase: Phase::Helper(ok), status });
                }
                Some(Phase::Helper(ok)) => {
                    d.root_run(&tag, ss::scan_script(), 30);
                    if let Some(e) = self.helper_sync.0.get_mut(&id) {
                        e.phase = Phase::Scanning(ok);
                    }
                }
                Some(Phase::Scanning(helper_ok)) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    let mut next = Phase::Done;
                    match r {
                        Err(e) => logs::push(logs::Level::Warn, "脚本同步", format!("读取定时任务脚本失败:{e}")),
                        Ok(out) => {
                            let plan = ss::plan(&ss::parse_scan(&out), helper_ok);
                            for s in &plan.skipped {
                                logs::push(logs::Level::Warn, "脚本同步", s.clone());
                            }
                            if let Some(script) = ss::apply_script(&plan.updates) {
                                logs::push(logs::Level::Info, "脚本同步", format!("有 {} 个旧脚本,开始更新", plan.updates.len()));
                                d.root_run(&tag, script, 60);
                                next = Phase::Applying;
                            }
                        }
                    }
                    if let Some(e) = self.helper_sync.0.get_mut(&id) {
                        e.phase = next;
                    }
                }
                Some(Phase::Applying) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    match r {
                        Ok(o) => o.lines().filter(|l| !l.is_empty()).for_each(|l| logs::push(logs::Level::Info, "脚本同步", l.to_string())),
                        Err(e) => logs::push(logs::Level::Warn, "脚本同步", format!("更新脚本失败,下次连接再试:{e}")),
                    }
                    if let Some(e) = self.helper_sync.0.get_mut(&id) {
                        e.phase = Phase::Done;
                    }
                }
                Some(Phase::Done) => {}
            }
        }
    }
}

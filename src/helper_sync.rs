//! 进入服务器管理界面(容器模式)后,在后台检查 otter-helper:没装或版本和内嵌的不一致就推送(决策 0016、0019)。
//! 这样网站、防火墙、备份列表的读取一连上就能走 helper(`state read`),不用等到申请证书这类操作才顺带安装。
//! 只在进入管理界面时触发,终端和文件模式不碰服务器;之后把过时的定时任务脚本换成新版(`scriptsync`);每个标签每次连接只做一次;失败只写日志,不打扰界面(helper 不可用时各页面本来就退回 shell)。

use std::collections::HashMap;

use gpui::Context;

use crate::{Home, backupstore as bs, logs, scriptsync as ss};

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

#[derive(Default)]
pub struct HelperSync(HashMap<u64, Phase>);

impl HelperSync {
    fn tag(id: u64) -> String {
        format!("hsync:{id}")
    }
}

impl Home {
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
            match self.helper_sync.0.get(&id).copied() {
                None => {
                    if t.mode == crate::workspace::NodeMode::Containers && d.status() == crate::sftp::Status::Ready {
                        d.host_run(&tag, bs::probe_script(), 20);
                        self.helper_sync.0.insert(id, Phase::Probing);
                    }
                }
                Some(Phase::Probing) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    let Ok(out) = r else {
                        self.helper_sync.0.insert(id, Phase::Done);
                        continue;
                    };
                    let (arch, os, ver) = bs::parse_probe(&out);
                    if os != "Linux" || bs::version_ok(&ver) {
                        self.helper_sync.0.insert(id, if os == "Linux" { Phase::Helper(true) } else { Phase::Done });
                        continue;
                    }
                    let Some(gz) = bs::helper_gz(&arch) else {
                        logs::push(logs::Level::Debug, "helper", format!("没有 {arch} 架构的内嵌 otter-helper,跳过"));
                        self.helper_sync.0.insert(id, Phase::Helper(false));
                        continue;
                    };
                    logs::push(logs::Level::Info, "helper", format!("服务器上的 otter-helper {},推送 {}", if ver.is_empty() { "未安装".to_string() } else { format!("是 {ver}") }, bs::HELPER_VERSION));
                    d.host_run_in(&tag, bs::deploy_script(), crate::srvdata::b64(gz), 120);
                    self.helper_sync.0.insert(id, Phase::Deploying);
                }
                Some(Phase::Deploying) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    let ok = r.is_ok();
                    match r {
                        Ok(o) => logs::push(logs::Level::Info, "helper", format!("otter-helper 已更新:{}", o.lines().last().unwrap_or("").trim())),
                        Err(e) => logs::push(logs::Level::Warn, "helper", format!("推送 otter-helper 失败(各页面仍用 shell 读取):{e}")),
                    }
                    self.helper_sync.0.insert(id, Phase::Helper(ok));
                }
                Some(Phase::Helper(ok)) => {
                    d.root_run(&tag, ss::scan_script(), 30);
                    self.helper_sync.0.insert(id, Phase::Scanning(ok));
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
                    self.helper_sync.0.insert(id, next);
                }
                Some(Phase::Applying) => {
                    let Some(r) = d.db_take(&tag) else { continue };
                    match r {
                        Ok(o) => o.lines().filter(|l| !l.is_empty()).for_each(|l| logs::push(logs::Level::Info, "脚本同步", l.to_string())),
                        Err(e) => logs::push(logs::Level::Warn, "脚本同步", format!("更新脚本失败,下次连接再试:{e}")),
                    }
                    self.helper_sync.0.insert(id, Phase::Done);
                }
                Some(Phase::Done) => {}
            }
        }
    }
}

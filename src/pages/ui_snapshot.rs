//! 为 `otter ui snapshot` 提供当前页面的结构化业务内容摘要 (`content` 字段)。
//! 直接读取内存快照,零网络开销,让 agent 无需截图即可看懂当前屏幕的完整内容。

use serde_json::{Value, json};

use crate::topo::{self, TopoHealth};
use crate::workspace::{NodeMode, TabKind};
use crate::{Home, Page};

impl Home {
    /// 按当前激活标签/模式/页面生成结构化内容摘要。
    pub(crate) fn ui_page_content(&self) -> Value {
        let Some(ix) = self.workspace.active else {
            return self.snap_nodes_page();
        };
        let Some(tab) = self.workspace.tabs.get(ix) else {
            return self.snap_nodes_page();
        };
        match &tab.kind {
            TabKind::Nodes => self.snap_nodes_page(),
            TabKind::Node(nid) => match tab.mode {
                NodeMode::Terminal => {
                    let state = tab.term.as_ref().map(|t| format!("{:?}", t.handle.status())).unwrap_or_else(|| "none".into());
                    json!({
                        "kind": "terminal",
                        "node_id": nid.0,
                        "state": state,
                        "takeover": tab.takeover.is_some(),
                    })
                }
                NodeMode::Files => {
                    json!({
                        "kind": "sftp",
                        "node_id": nid.0,
                        "drawer_open": self.files.open,
                    })
                }
                NodeMode::Containers => self.snap_manage_page(),
            },
        }
    }

    fn snap_nodes_page(&self) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|g| {
                let nodes: Vec<Value> = g
                    .nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "id": n.id.0,
                            "name": n.name,
                            "user_host": n.user_host,
                            "os": n.os.key(),
                            "tags": n.tags,
                        })
                    })
                    .collect();
                json!({ "id": g.id, "name": g.name, "nodes": nodes })
            })
            .collect();
        json!({
            "kind": "nodes",
            "view": self.nodes_view.label(),
            "groups": groups,
        })
    }

    fn snap_manage_page(&self) -> Value {
        match self.page {
            Page::Topology => self.snap_topology(),
            Page::Apps => self.snap_apps(),
            Page::Containers | Page::Stacks => self.snap_containers(),
            Page::Images => self.snap_images(),
            Page::Volumes => self.snap_volumes(),
            Page::Websites => self.snap_websites(),
            Page::Firewall => self.snap_firewall(),
            Page::Storage => self.snap_storage(),
            Page::Cron => self.snap_cron(),
            Page::Overview => self.snap_overview(),
            _ => json!({
                "kind": "page",
                "page": self.page.label(),
                "containers_running": self.dock.snap.running(),
                "containers_total": self.dock.snap.containers.len(),
            }),
        }
    }

    fn snap_topology(&self) -> Value {
        let web = self.dock.sys.web.state().or(self.dock.topo.web_cache.as_ref());
        let mut g = topo::build_graph(
            &self.dock.snap,
            &self.dock.apps.snap,
            web,
            &self.dock.topo.probe,
            self.dock.topo.filter,
        );
        if !self.dock.topo.show_stopped {
            g.nodes.retain(|n| n.health != TopoHealth::Stopped);
            let keep: std::collections::HashSet<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
            g.edges.retain(|e| keep.contains(e.from.as_str()) && keep.contains(e.to.as_str()));
        }
        let nodes: Vec<Value> = g
            .nodes
            .iter()
            .map(|n| {
                json!({
                    "id": n.id,
                    "name": n.name,
                    "subtitle": n.subtitle,
                    "kind": format!("{:?}", n.kind),
                    "health": format!("{:?}", n.health),
                    "status": n.status_word,
                    "ready": n.ready,
                    "desired": n.desired,
                    "listen": n.listen_line,
                    "issue": n.issue,
                    "domains": n.domains,
                })
            })
            .collect();
        let edges: Vec<Value> = g
            .edges
            .iter()
            .map(|e| {
                json!({
                    "from": e.from,
                    "to": e.to,
                    "kind": format!("{:?}", e.kind),
                    "evidence": e.evidence,
                })
            })
            .collect();
        json!({
            "kind": "topology",
            "selected": self.dock.topo.selected,
            "show_stopped": self.dock.topo.show_stopped,
            "probing": self.dock.topo.probing,
            "nodes": nodes,
            "edges": edges,
        })
    }

    fn snap_apps(&self) -> Value {
        let apps: Vec<Value> = self
            .dock
            .apps
            .snap
            .apps
            .iter()
            .filter_map(|a| a.spec.as_ref())
            .map(|spec| {
                let svcs: Vec<Value> = spec
                    .services
                    .iter()
                    .map(|s| {
                        json!({
                            "name": s.name,
                            "image": s.image,
                            "host_port": s.host_port,
                            "port": s.health.port,
                            "domains": s.domains.iter().map(|d| d.host.as_str()).collect::<Vec<_>>(),
                            "auto_update": s.auto_update.enabled,
                        })
                    })
                    .collect();
                json!({
                    "id": spec.id,
                    "name": spec.name,
                    "revision": spec.revision,
                    "services": svcs,
                })
            })
            .collect();
        json!({
            "kind": "apps",
            "loaded": self.dock.apps.loaded,
            "loading": self.dock.apps.loading,
            "apps": apps,
        })
    }

    fn snap_containers(&self) -> Value {
        let list: Vec<Value> = self
            .dock
            .snap
            .containers
            .iter()
            .take(80)
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "image": c.image,
                    "state": c.state,
                    "status": c.status,
                    "ports": c.ports,
                })
            })
            .collect();
        json!({
            "kind": "containers",
            "running": self.dock.snap.running(),
            "total": self.dock.snap.containers.len(),
            "docker_version": self.dock.snap.version,
            "arch": self.dock.snap.arch,
            "containers": list,
        })
    }

    fn snap_images(&self) -> Value {
        let list: Vec<Value> = self
            .dock
            .snap
            .images
            .iter()
            .take(80)
            .map(|im| {
                json!({
                    "id": im.id,
                    "repo": im.repo,
                    "tag": im.tag,
                    "size": im.size,
                })
            })
            .collect();
        json!({
            "kind": "images",
            "total": self.dock.snap.images.len(),
            "images": list,
        })
    }

    fn snap_volumes(&self) -> Value {
        let list: Vec<Value> = self
            .dock
            .snap
            .volumes
            .iter()
            .take(80)
            .map(|v| {
                json!({
                    "name": v.name,
                    "driver": v.driver,
                    "size": v.size,
                })
            })
            .collect();
        json!({
            "kind": "volumes",
            "total": self.dock.snap.volumes.len(),
            "volumes": list,
        })
    }

    fn snap_websites(&self) -> Value {
        let Some(w) = self.dock.sys.web.state() else {
            return json!({ "kind": "websites", "loaded": false });
        };
        let now = chrono::Utc::now().timestamp();
        let sites: Vec<Value> = w
            .sites
            .iter()
            .map(|s| {
                json!({
                    "file": s.file,
                    "enabled": s.enabled,
                    "domains": s.spec.as_ref().map(|sp| sp.domains()).unwrap_or_default(),
                    "https": s.spec.as_ref().is_some_and(|sp| sp.listeners.iter().any(|l| l.port == 443 || l.cert.is_some())),
                })
            })
            .collect();
        let certs: Vec<Value> = w
            .certs
            .iter()
            .map(|c| json!({ "name": c.name, "domains": c.domains, "days_left": c.days_left(now) }))
            .collect();
        json!({
            "kind": "websites",
            "loaded": true,
            "sites": sites,
            "certs": certs,
        })
    }

    fn snap_firewall(&self) -> Value {
        let Some(Ok(fw)) = self.dock.sys.fw.as_ref() else {
            return json!({ "kind": "firewall", "loaded": false });
        };
        let rules: Vec<Value> = fw
            .rules
            .iter()
            .take(80)
            .map(|r| {
                json!({
                    "to": r.to,
                    "action": format!("{:?}", r.action),
                    "from": r.from,
                    "zone": r.zone,
                })
            })
            .collect();
        json!({
            "kind": "firewall",
            "ufw_installed": fw.ufw_installed,
            "ufw_active": fw.ufw_active,
            "firewalld_installed": fw.firewalld_installed,
            "firewalld_active": fw.firewalld_active,
            "ssh_ports": fw.ssh_ports,
            "default_in": fw.default_in,
            "rules": rules,
        })
    }

    fn snap_storage(&self) -> Value {
        let Some(Ok(mounts)) = self.dock.sys.storage.as_ref() else {
            return json!({ "kind": "storage", "loaded": false });
        };
        let list: Vec<Value> = mounts
            .iter()
            .map(|m| {
                json!({
                    "mount": m.mount,
                    "device": m.dev,
                    "fstype": m.fstype,
                    "total_kb": m.total_kb,
                    "used_kb": m.used_kb,
                    "pct": m.pct,
                })
            })
            .collect();
        json!({ "kind": "storage", "mounts": list })
    }

    fn snap_cron(&self) -> Value {
        let Some(Ok(ci)) = self.dock.sys.cron.as_ref() else {
            return json!({ "kind": "cron", "loaded": false });
        };
        json!({
            "kind": "cron",
            "jobs_count": ci.jobs.len(),
            "jobs": ci.jobs.iter().take(60).map(|j| json!({
                "schedule": j.schedule,
                "user": j.user,
                "cmd": j.cmd,
                "source": j.source,
            })).collect::<Vec<_>>(),
        })
    }

    fn snap_overview(&self) -> Value {
        json!({
            "kind": "overview",
            "docker_version": self.dock.snap.version,
            "arch": self.dock.snap.arch,
            "containers_running": self.dock.snap.running(),
            "containers_total": self.dock.snap.containers.len(),
            "images_total": self.dock.snap.images.len(),
            "volumes_total": self.dock.snap.volumes.len(),
        })
    }
}

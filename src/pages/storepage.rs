//! 应用商店页:应用目录的卡片列表、搜索和分类;已安装实例的升级、卸载。
//! 安装走统一的抽屉(`installui.rs`),升级和卸载的任务也在那个抽屉里显示进度。

use gpui_kit::component::input::InputState;

use super::super::*;
use crate::appstore::{self, App as AppDef, Record};
use crate::appupdate::{self, Status};
use crate::i18n::{is_en, tr};

pub(crate) struct Upgrade {
    app: AppDef,
    container: String,
    project: String,
    dir: String,
    /// 服务器上的实例记录和当前 compose;还没读到是 None
    rec: Option<(Record, String)>,
    err: Option<String>,
    ver: Entity<InputState>,
    /// 版本输入框是否已经按版本列表预填过
    filled: bool,
    /// 「可升级」检查给出的目标版本(预填用)和「同一个 tag 重新拉取」(浮动标签有新镜像)
    suggest: Option<String>,
    repull: bool,
    /// 目标版本下拉是否展开;选了「自定义版本号…」后显示输入框
    open: bool,
    custom: bool,
    /// 无 `.otter-app.json` 商店记录,仅精准替换原 compose 文件里的 `image:` 版本号
    compose_only: bool,
}

/// 一个已装实例的升级检查进度(见 `appupdate`)
#[derive(Default)]
pub(crate) struct Upd {
    status: Option<Status>,
    asked: bool,
    /// 检查时实例用的 tag;实例的 tag 变了(升级过)结果就作废
    tag: String,
    local: Option<String>,
    hub: Option<Option<std::collections::HashSet<String>>>,
}

pub(crate) struct Uninstall {
    app: AppDef,
    container: String,
    dir: String,
    delete: bool,
    confirm: Entity<InputState>,
    err: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StoreSort {
    #[default]
    Popular,
    Default,
    Name,
}

#[derive(Default)]
pub(crate) struct StoreUi {
    q: Option<Entity<InputState>>,
    cat: usize,
    sort: StoreSort,
    /// 0 没拉过 / 1 拉取中 / 2 成功 / 3 失败
    remote: u8,
    remote_err: String,
    /// 进入商店页的时间(离开页面清掉):为空就是刚进来,要拉一次在线目录
    seen: Option<std::time::Instant>,
    up: Option<Upgrade>,
    un: Option<Uninstall>,
    /// 各已装实例(容器名)的升级检查
    upd: std::collections::HashMap<String, Upd>,
    checked_at: Option<std::time::Instant>,
    /// 后台轮询检查结果的任务在跑
    polling: bool,
    /// 正在看详情的应用 id
    detail: Option<String>,
}

const T_REC: &str = "apprec";

impl Home {
    /// 每次渲染前:商店页第一次出现时去拉在线目录;收升级需要的实例记录
    pub(crate) fn store_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Store {
            // 离开了商店页:下次进来要重新拉一次在线目录
            self.dock.api.st.seen = None;
            return;
        }
        if self.dock.api.st.q.is_none() {
            let q = cx.new(|cx| InputState::new(window, cx).placeholder(tr("搜索应用…", "Search apps…")));
            cx.observe(&q, |_, _, cx| cx.notify()).detach();
            self.dock.api.st.q = Some(q);
            // 截图用:OTTER_STORE_DETAIL=<应用 id> 直接打开详情抽屉
            self.dock.api.st.detail = std::env::var("OTTER_STORE_DETAIL").ok();
            if let Ok(m) = std::env::var("OTTER_SHOT_JOB") {
                self.api_demo_job(&m);
            }
        }
        // 目录每天从仓库更新一次(启动时和后台定时,见 appstore::start_daily_refresh);进入商店页时只在缓存过期或上次失败时补拉一次。拉取期间继续显示已有目录
        let entered = self.dock.api.st.seen.is_none();
        self.dock.api.st.seen = Some(std::time::Instant::now());
        if entered && self.dock.api.st.remote != 1 && !self.demo && (self.dock.api.st.remote == 3 || appstore::cache_stale()) {
            self.store_refresh(cx);
        }
        // 检查结果缓存 10 分钟,过期后进商店页再重新检查(旧结果和缓存的版本列表都丢掉)
        if entered && self.dock.api.st.checked_at.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(600)) {
            self.dock.api.st.checked_at = Some(std::time::Instant::now());
            self.dock.api.st.upd.clear();
            let ids: Vec<String> = self.dock.snap.containers.iter().filter_map(|c| c.app.clone()).collect();
            for id in ids {
                self.dock.api.forget_tags(&id);
            }
        }
        self.store_check_updates(cx);
        // 检查结果到达时页面不一定会重绘:有没出结果的就每 0.5 秒推进一次,最多 60 秒
        let pending = self.dock.snap.containers.iter().any(|c| c.app.is_some() && self.dock.api.st.upd.get(&c.name).is_none_or(|u| u.status.is_none()));
        if pending && !self.dock.api.st.polling && !self.demo {
            self.dock.api.st.polling = true;
            cx.spawn(async move |this, cx| {
                for _ in 0..300 {
                    cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                    let done = this
                        .update(cx, |h, cx| {
                            h.store_check_updates(cx);
                            cx.notify();
                            !h.dock.snap.containers.iter().any(|c| c.app.is_some() && h.dock.api.st.upd.get(&c.name).is_none_or(|u| u.status.is_none()))
                        })
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                }
                let _ = this.update(cx, |h, _| h.dock.api.st.polling = false);
            })
            .detach();
        }
        if let Some(u) = self.dock.api.st.up.as_ref().filter(|u| u.rec.is_none() && u.err.is_none()) {
            let r = self.api_docker().and_then(|d| d.db_take(T_REC));
            let _ = u;
            if let Some(r) = r {
                let up = self.dock.api.st.up.as_mut().unwrap();
                match r.ok().and_then(|o| appstore::parse_record_or_compose(&o, &up.app.id, &up.project, &up.container)) {
                    Some((rec, compose, compose_only)) => {
                        up.rec = Some((rec, compose));
                        up.compose_only = compose_only;
                    }
                    None => up.err = Some(tr("这个实例没有 Otter 的安装记录或 compose 文件,不能升级", "This instance has no Otter install record or compose file and cannot be upgraded.").into()),
                }
            }
        }
        // 版本列表到了就预填一个目标版本
        let fill = self.dock.api.st.up.as_ref().filter(|u| !u.filled).and_then(|u| {
            let rec = &u.rec.as_ref()?.0;
            if u.repull {
                return Some(rec.version.clone());
            }
            if let Some(s) = &u.suggest {
                return Some(s.clone());
            }
            let list = self.dock.api.tags_of(&u.app.id)?;
            let cur_major = rec.version.split(['.', '-']).next().unwrap_or("").to_string();
            let pick = if u.app.kind.as_deref() == Some("database") { list.iter().find(|v| v.split(['.', '-']).next() == Some(cur_major.as_str())).cloned() } else { None };
            Some(pick.unwrap_or_else(|| list.get(appstore::default_index(&u.app, &list)).cloned().unwrap_or_default()))
        });
        if let Some(v) = fill {
            if let Some(u) = self.dock.api.st.up.as_mut() {
                u.filled = true;
                let e = u.ver.clone();
                e.update(cx, |s, cx| s.set_value(&v, window, cx));
            }
        }
    }

    /// 逐个已装实例做升级检查:版本列表到了先按 tag 判断,浮动标签再比镜像 digest
    fn store_check_updates(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        let cat = appstore::current();
        let list: Vec<crate::docker::Container> = self.dock.snap.containers.iter().filter(|c| c.app.is_some()).cloned().collect();
        for ct in list {
            let Some(app) = cat.apps.iter().find(|a| Some(&a.id) == ct.app.as_ref()).cloned() else { continue };
            let tag = ct.image.rsplit_once(':').map(|x| x.1.to_string()).unwrap_or_else(|| "latest".into());
            let name = ct.name.clone();
            if self.dock.api.st.upd.get(&name).is_some_and(|u| u.tag != tag) {
                self.dock.api.st.upd.remove(&name);
            }
            self.dock.api.st.upd.entry(name.clone()).or_default().tag.clone_from(&tag);
            if self.dock.api.st.upd.get(&name).is_some_and(|u| u.status.is_some()) {
                continue;
            }
            // 版本列表走统一入口(24 小时内更新过用本地的,否则用 Hub 补最新)
            self.api_fetch_tags(&app, cx);
            let Some(versions) = self.dock.api.tags_of(&app.id) else {
                if self.dock.api.tags_failed(&app.id) {
                    self.dock.api.st.upd.entry(name).or_default().status = Some(Status::Unknown);
                }
                continue;
            };
            let key = format!("stdig-{name}");
            let u = self.dock.api.st.upd.entry(name.clone()).or_default();
            if !u.asked {
                match appupdate::check_tag(&tag, &versions) {
                    Status::NeedDigest => {
                        u.asked = true;
                        let Some((repo, _, _)) = appstore::hub_pages(&app) else {
                            u.status = Some(Status::Unknown);
                            continue;
                        };
                        if let Some(d) = self.api_docker() {
                            d.host_run(&key, appupdate::local_digest_script(&ct.image), 30);
                        }
                        let (n2, t2) = (name.clone(), tag.clone());
                        cx.spawn(async move |this, cx| {
                            let r = cx.background_executor().spawn(async move { appupdate::fetch_hub_digests(&repo, &t2) }).await;
                            let _ = this.update(cx, |h, cx| {
                                if let Some(u) = h.dock.api.st.upd.get_mut(&n2) {
                                    u.hub = Some(r);
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                    st => {
                        u.status = Some(st);
                        u.asked = true;
                    }
                }
                continue;
            }
            if u.local.is_none() {
                if let Some(r) = self.api_docker().and_then(|d| d.db_take(&key)) {
                    self.dock.api.st.upd.entry(name.clone()).or_default().local = Some(r.unwrap_or_default());
                }
            }
            let u = self.dock.api.st.upd.entry(name).or_default();
            if let (Some(local), Some(hub)) = (&u.local, &u.hub) {
                u.status = Some(match hub {
                    Some(h) => appupdate::check_digest(local, h),
                    None => Status::Unknown,
                });
                cx.notify();
            }
        }
    }

    /// 某个实例的升级检查结果作废(装/升/卸之后)
    pub(crate) fn store_forget_check(&mut self, container: &str) {
        self.dock.api.st.upd.remove(container);
    }

    pub(crate) fn store_refresh(&mut self, cx: &mut Context<Self>) {
        self.dock.api.st.remote = 1;
        cx.spawn(async move |this, cx| {
            let r = cx.background_executor().spawn(async move { appstore::refresh_remote() }).await;
            let _ = this.update(cx, |h, cx| {
                match r {
                    Ok(()) => h.dock.api.st.remote = 2,
                    Err(e) => {
                        h.dock.api.st.remote = 3;
                        h.dock.api.st.remote_err = e;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn store_upgrade_open(&mut self, container: &str, app_id: &str, project: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app) = appstore::current().apps.iter().find(|a| a.id == app_id).cloned() else { return };
        let dir = appstore::stack_dir(&app, project);
        let ver = cx.new(|cx| InputState::new(window, cx).placeholder(tr("目标版本", "Target version")));
        cx.observe(&ver, |_, _, cx| cx.notify()).detach();
        if let Some(d) = self.api_docker() {
            d.host_run(T_REC, appstore::read_record_script(&dir), 30);
        }
        self.api_fetch_tags(&app, cx);
        let st = self.dock.api.st.upd.get(container).and_then(|u| u.status.clone());
        let (suggest, repull) = match st {
            Some(Status::NewTag(t)) => (Some(t), false),
            Some(Status::NewImage) => (None, true),
            _ => (None, false),
        };
        self.dock.api.st.up = Some(Upgrade { app, container: container.into(), project: project.into(), dir, rec: None, err: None, ver, filled: false, suggest, repull, open: false, custom: false, compose_only: false });
        cx.notify();
    }

    fn store_uninstall_open(&mut self, container: &str, app_id: &str, project: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app) = appstore::current().apps.iter().find(|a| a.id == app_id).cloned() else { return };
        let confirm = cx.new(|cx| InputState::new(window, cx).placeholder(container.to_string()));
        cx.observe(&confirm, |_, _, cx| cx.notify()).detach();
        let dir = appstore::stack_dir(&app, project);
        self.dock.api.st.un = Some(Uninstall { app, container: container.into(), dir, delete: false, confirm, err: None });
        cx.notify();
    }

    fn store_upgrade_go(&mut self, cx: &mut Context<Self>) {
        let Some(u) = self.dock.api.st.up.as_ref() else { return };
        let Some((rec, old)) = u.rec.clone() else { return };
        let target = u.ver.read(cx).value().trim().to_string();
        let app = u.app.clone();
        let dir = u.dir.clone();
        let container = u.container.clone();
        let compose_only = u.compose_only;
        let repull = self.dock.api.st.up.as_ref().is_some_and(|u| u.repull) && target == rec.version;
        if compose_only {
            let err = (if repull { Ok(()) } else { appstore::check_upgrade(&app, &rec.version, &target) })
                .err()
                .or_else(|| appstore::replace_compose_image_tag(&old, &target).err());
            if let Some(e) = err {
                self.dock.api.st.up.as_mut().unwrap().err = Some(e);
                cx.notify();
                return;
            }
            let new_compose = appstore::replace_compose_image_tag(&old, &target).unwrap();
            let script = appstore::upgrade_compose_image_script(&dir, &container, &new_compose, &app.name, &target);
            self.dock.api.st.up = None;
            self.api_job_raw(&app, &container, String::new(), if is_en() { format!("Upgrade {}", app.name) } else { format!("升级 {}", app.name) }, script, Vec::new(), false, cx);
            return;
        }
        let err = (if repull { Ok(()) } else { appstore::check_upgrade(&app, &rec.version, &target) }).err().or_else(|| appstore::render(&app, &rec.values_for(&app, &target)).err());
        if let Some(e) = err {
            self.dock.api.st.up.as_mut().unwrap().err = Some(e);
            cx.notify();
            return;
        }
        let v = rec.values_for(&app, &target);
        let plan = appstore::render(&app, &v).unwrap();
        let _ = old;
        let mut rec2 = rec.clone();
        rec2.version = target.clone();
        let script = appstore::upgrade_script(&app, &plan, &rec2);
        let _ = dir;
        self.dock.api.st.up = None;
        self.api_job_raw(&app, &plan.container, String::new(), if is_en() { format!("Upgrade {}", app.name) } else { format!("升级 {}", app.name) }, script, Vec::new(), false, cx);
    }

    fn store_uninstall_go(&mut self, cx: &mut Context<Self>) {
        let Some(u) = self.dock.api.st.un.as_ref() else { return };
        if u.delete && u.confirm.read(cx).value().trim() != u.container {
            self.dock.api.st.un.as_mut().unwrap().err = Some(tr("名称不一致", "Name does not match").into());
            cx.notify();
            return;
        }
        let (app, container, dir, delete) = (u.app.clone(), u.container.clone(), u.dir.clone(), u.delete);
        match appstore::uninstall_script(&dir, &container, delete) {
            Ok(script) => {
                self.dock.api.st.un = None;
                self.api_job_raw(&app, &container, String::new(), if is_en() { format!("Uninstall {}", app.name) } else { format!("卸载 {}", app.name) }, script, Vec::new(), true, cx);
            }
            Err(e) => {
                self.dock.api.st.un.as_mut().unwrap().err = Some(e);
                cx.notify();
            }
        }
    }

    // ---------------------------------------------------------------- 界面

    pub(crate) fn store_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let cat = appstore::current();
        let u = &self.dock.api.st;
        let q = u.q.as_ref().map(|q| q.read(cx).value().trim().to_lowercase()).unwrap_or_default();
        let arch = self.dock.snap.arch.clone();
        // 已装实例及其升级状态(「已安装」「可升级」页签用)
        let installed: Vec<(&AppDef, &crate::docker::Container)> = self
            .dock
            .snap
            .containers
            .iter()
            .filter_map(|ct| cat.apps.iter().find(|a| store_matches_container(&a.id, ct)).map(|a| (a, ct)))
            .collect();
        let upgradable = |ct: &crate::docker::Container| matches!(self.dock.api.st.upd.get(&ct.name).and_then(|u| u.status.as_ref()), Some(Status::NewTag(_) | Status::NewImage));
        let up_n = installed.iter().filter(|(_, ct)| upgradable(ct)).count();
        let supported_all = cat.apps.iter().filter(|a| a.supports(&arch)).count();
        let mut chips: Vec<(String, String)> = vec![("".into(), format!("{} {supported_all}", tr("全部", "All")))];
        chips.push((
            "@installed".into(),
            if installed.is_empty() {
                tr("已安装", "Installed").into()
            } else if up_n > 0 {
                if is_en() { format!("Installed {} · {up_n} updatable", installed.len()) } else { format!("已安装 {} · {up_n} 可升级", installed.len()) }
            } else {
                format!("{} {}", tr("已安装", "Installed"), installed.len())
            },
        ));
        for c_item in &cat.categories {
            let cnt = cat.apps.iter().filter(|a| a.supports(&arch) && a.category == c_item.id).count();
            chips.push((c_item.id.clone(), format!("{} {cnt}", appstore::category_name(&c_item.id, &c_item.name))));
        }
        let cur = u.cat.min(chips.len() - 1);
        let sel = chips[cur].0.clone();

        // 统一单行工具栏:左侧分类 chip + 右侧搜索框 + 排序/刷新(或已安装汇总/检查更新)
        let cur_sort = self.dock.api.st.sort;
        let remote_busy = u.remote == 1;
        let search = u.q.as_ref().map(|q| crate::ui::text_field(q).bar().flex_1().min_w(px(140.0)).max_w(px(260.0)).icon(IconName::Search));
        let cat_chips = div().flex_shrink_0().flex().flex_row().items_center().gap(px(4.0)).children(chips.iter().enumerate().map(|(i, (_, n))| {
            super::syspages::chip(("st-cat", i), n.clone(), i == cur).on_click(cx.listener(move |this, _, _, cx| {
                this.dock.api.st.cat = i;
                cx.notify();
            }))
        }));

        let right_controls: AnyElement = if sel == "@installed" {
            let running_n = installed.iter().filter(|(_, ct)| ct.running()).count();
            let stopped_n = installed.len().saturating_sub(running_n);
            let recheck_btn = div()
                .id("st-recheck-upd")
                .h(px(30.0))
                .px(px(10.0))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::field_border())
                .bg(c::field())
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::secondary())
                .cursor_pointer()
                .hover(|s| s.bg(c::field_hover()).text_color(c::text()))
                .child(icon(IconName::RefreshCw, 12.0, c::muted()))
                .child(tr("检查更新", "Check Updates"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dock.api.st.upd.clear();
                    this.dock.api.st.checked_at = Some(std::time::Instant::now());
                    let ids: Vec<String> = this.dock.snap.containers.iter().filter_map(|c| c.app.clone()).collect();
                    for id in ids {
                        this.dock.api.forget_tags(&id);
                    }
                    this.store_check_updates(cx);
                    cx.notify();
                }));
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .when(!installed.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .text_size(px(t::TYPE_CAPTION))
                            .child(div().flex().items_center().gap(px(5.0)).child(div().size(px(6.0)).rounded_full().bg(c::online())).child(div().text_color(c::secondary()).child(SharedString::from(format!("{} {running_n}", tr("运行中", "Running"))))))
                            .when(stopped_n > 0, |d| d.child(div().flex().items_center().gap(px(5.0)).child(div().size(px(6.0)).rounded_full().bg(c::ghost())).child(div().text_color(c::muted()).child(SharedString::from(format!("{} {stopped_n}", tr("已停止", "Stopped"))))))),
                    )
                    .child(recheck_btn)
                })
                .into_any_element()
        } else {
            let sort_btn = |id: &'static str, label: &'static str, mode: StoreSort| {
                let on = cur_sort == mode;
                div()
                    .id(id)
                    .h(px(24.0))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .rounded(px(t::RADIUS_SM))
                    .text_size(px(t::TYPE_CAPTION))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c::seg_active()).text_color(c::text()).font_weight(FontWeight::SEMIBOLD))
                    .when(!on, |d| d.text_color(c::muted()).hover(|s| s.text_color(c::secondary())))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.dock.api.st.sort = mode;
                        cx.notify();
                    }))
            };
            let sort_bar = div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(t::RADIUS_MD))
                .bg(c::field())
                .border_1()
                .border_color(c::border())
                .child(div().px(px(5.0)).flex().items_center().child(icon(IconName::ArrowUpDown, 11.0, c::ghost())))
                .child(sort_btn("st-sort-pop", tr("热度", "Popular"), StoreSort::Popular))
                .child(sort_btn("st-sort-def", tr("默认", "Default"), StoreSort::Default))
                .child(sort_btn("st-sort-name", tr("名称", "Name"), StoreSort::Name));
            let refresh_tip = if remote_busy {
                tr("正在同步目录…", "Syncing catalog…")
            } else if u.remote == 3 {
                tr("目录同步失败,点击重试", "Catalog sync failed, click to retry")
            } else {
                tr("刷新商店目录", "Refresh app catalog")
            };
            let refresh_btn = super::syspages::tip(
                div()
                    .id("st-refresh-cat")
                    .size(px(30.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(t::RADIUS_MD))
                    .border_1()
                    .border_color(if u.remote == 3 { c::warn().opacity(0.45) } else { c::field_border() })
                    .bg(c::field())
                    .cursor_pointer()
                    .hover(|s| s.bg(c::field_hover()))
                    .child(if remote_busy {
                        crate::ui::dot_spinner(("st-sync-spin", 0), c::muted()).into_any_element()
                    } else {
                        icon(IconName::RefreshCw, 13.0, if u.remote == 3 { c::warn() } else { c::muted() }).into_any_element()
                    })
                    .when(!remote_busy, |d| d.on_click(cx.listener(|this, _, _, cx| this.store_refresh(cx)))),
                refresh_tip,
            );
            div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).child(sort_bar).child(refresh_btn).into_any_element()
        };

        let toolbar = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(cat_chips)
            .child(div().flex_1().min_w_0().flex().flex_row().items_center().justify_end().gap(px(8.0)).children(search).child(right_controls));

        // 已安装:同样用卡片网格展示(搜索对容器名、应用名、简介生效);有新版本的排在最上面
        if sel == "@installed" {
            let cols = (((self.dock.view_w - 56.0) / 285.0).floor() as usize).clamp(1, 4);
            let mut ordered: Vec<&(&AppDef, &crate::docker::Container)> = installed.iter().collect();
            ordered.sort_by_key(|(_, ct)| !upgradable(ct));
            let mut inst_cards = Vec::new();
            for (app, ct) in ordered {
                if !q.is_empty() && !format!("{} {} {} {} {}", ct.name, app.name, app.id, app.summary, appstore::app_intro(app)).to_lowercase().contains(&q) {
                    continue;
                }
                let k = inst_cards.len();
                inst_cards.push(self.store_instance_card(app, ct, k, cx));
            }
            let body: AnyElement = if inst_cards.is_empty() {
                let msg = if installed.is_empty() { tr("还没有用商店安装的应用", "No apps installed from the store yet") } else { tr("没有匹配的实例", "No matching instances") };
                div().py(px(40.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(msg).into_any_element()
            } else {
                let mut rows = Vec::new();
                let mut it = inst_cards.into_iter();
                loop {
                    let mut row = div().flex_shrink_0().flex().flex_row().gap(px(10.0));
                    let mut n = 0;
                    for c in it.by_ref().take(cols) {
                        row = row.child(c);
                        n += 1;
                    }
                    if n == 0 {
                        break;
                    }
                    for _ in n..cols {
                        row = row.child(div().flex_1().min_w_0().p(px(14.0)).border_1());
                    }
                    rows.push(row);
                }
                div().flex_shrink_0().flex().flex_col().gap(px(10.0)).children(rows).into_any_element()
            };
            return div().flex_1().flex().flex_col().gap(px(12.0)).child(toolbar).child(body).into_any_element();
        }

        // 应用卡片:按窗口宽度算列数(每卡约 285px),每行等分,最后一行用空块补齐
        let cols = (((self.dock.view_w - 56.0) / 285.0).floor() as usize).clamp(1, 4);
        let mut filtered: Vec<(usize, &AppDef)> = cat
            .apps
            .iter()
            .enumerate()
            .filter(|(_, a)| a.supports(&arch) && (sel.is_empty() || a.category == sel) && (q.is_empty() || store_app_matches_query(a, &q)))
            .collect();
        match cur_sort {
            StoreSort::Popular => filtered.sort_by(|(i1, a1), (i2, a2)| a2.stars.cmp(&a1.stars).then_with(|| i1.cmp(i2))),
            StoreSort::Default => {}
            StoreSort::Name => filtered.sort_by(|(_, a1), (_, a2)| a1.name.to_lowercase().cmp(&a2.name.to_lowercase())),
        }
        let cards: Vec<Stateful<Div>> = filtered.into_iter().map(|(ai, a)| self.store_card(a, ai, &cat, cx)).collect();
        let total = cards.len();
        let mut rows = Vec::new();
        let mut it = cards.into_iter();
        loop {
            let mut row = div().flex_shrink_0().flex().flex_row().gap(px(10.0));
            let mut n = 0;
            for c in it.by_ref().take(cols) {
                row = row.child(c);
                n += 1;
            }
            if n == 0 {
                break;
            }
            for _ in n..cols {
                row = row.child(div().flex_1().min_w_0().p(px(12.0)).border_1());
            }
            rows.push(row);
        }
        let list = if total == 0 {
            div().py(px(40.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(tr("没有匹配的应用", "No matching apps")).into_any_element()
        } else {
            div().flex_shrink_0().flex().flex_col().gap(px(10.0)).children(rows).into_any_element()
        };
        div().flex_1().flex().flex_col().gap(px(12.0)).child(toolbar).child(list).into_any_element()
    }

    /// 已安装页签的应用卡片:与商店卡片同款三段式结构,右上角带更新图标+热度,底部放版本/更新与快捷操作
    fn store_instance_card(&self, app: &AppDef, ct: &crate::docker::Container, k: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let (name, app_id, project) = (ct.name.clone(), app.id.clone(), ct.project.clone().unwrap_or_else(|| ct.name.clone()));
        let (n2, a2, p2) = (name.clone(), app_id.clone(), project.clone());
        let detail_id = app.id.clone();
        let ver = ct.image.rsplit_once(':').map(|x| x.1.to_string()).unwrap_or_else(|| "latest".into());
        let status = self.dock.api.st.upd.get(&ct.name).and_then(|u| u.status.clone());
        let upgradable = matches!(status, Some(Status::NewTag(_) | Status::NewImage));
        let job = self.dock.api.job_of(&ct.name);
        let (up_busy, un_busy) = (
            job.is_some_and(|t| t.starts_with("升级") || t.starts_with("Upgrade")),
            job.is_some_and(|t| t.starts_with("卸载") || t.starts_with("Uninstall")),
        );
        let (st_text, st_color) = if ct.running() { (tr("运行中", "Running"), c::online()) } else { (tr("已停止", "Stopped"), c::ghost()) };
        let mapped_ports: Vec<String> = ct.ports.iter().filter(|p| p.contains("->")).filter_map(|p| p.split("->").next()).map(|s| s.trim_start_matches("0.0.0.0:").trim_start_matches("[::]:").to_string()).collect();
        let port_text = match mapped_ports.len() {
            0 => String::new(),
            1 => format!(":{}", mapped_ports[0]),
            2 => format!(":{} / :{}", mapped_ports[0], mapped_ports[1]),
            n => format!(":{} / :{} +{}", mapped_ports[0], mapped_ports[1], n - 2),
        };
        let store_managed = ct.app.as_deref() == Some(app.id.as_str());

        let status_pill = div()
            .h(px(18.0))
            .px(px(6.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded_full()
            .bg(if ct.running() { c::online().opacity(0.14) } else { c::idle_soft() })
            .text_size(px(t::TYPE_MICRO))
            .text_color(if ct.running() { c::online() } else { c::muted() })
            .child(div().size(px(4.5)).rounded_full().bg(st_color))
            .child(st_text);

        let upd_badge = upgradable.then(|| store_update_icon_badge(("st-inst-upd", k)));
        let star_badge = store_star_badge(app.stars);

        let ver_part = match &status {
            Some(Status::NewTag(nv)) => format!("{ver} → {nv}"),
            Some(Status::NewImage) => format!("{ver} → {}", tr("新镜像", "New image")),
            _ => ver.clone(),
        };
        let mut sub_parts = vec![name.clone(), ver_part];
        if !port_text.is_empty() {
            sub_parts.push(port_text);
        }
        let sub_text = sub_parts.join(" · ");
        let intro_text = appstore::app_intro(app);

        let (_, tint) = store_app_icon_tint(app);
        let features = appstore::app_features(app);
        let feat_block = (!features.is_empty()).then(|| {
            div()
                .pt(px(8.0))
                .border_t_1()
                .border_color(c::line())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(features.into_iter().take(2).map(|f| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(icon(IconName::Check, 11.0, tint.opacity(0.85)))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(SharedString::from(f)))
                }))
        });

        let up_btn = div()
            .id(("st-up", k))
            .h(px(26.0))
            .px(px(10.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .rounded(px(t::RADIUS_MD))
            .cursor_pointer()
            .text_size(px(t::TYPE_CAPTION))
            .when(upgradable, |d| d.bg(c::accent()).text_color(c::on_accent()).font_weight(FontWeight::SEMIBOLD).hover(|s| s.opacity(0.88)))
            .when(!upgradable, |d| d.border_1().border_color(c::field_border()).text_color(c::secondary()).hover(|s| s.bg(c::field_hover()).text_color(c::text())))
            .gap(px(5.0))
            .when(up_busy, |d| d.child(crate::ui::dot_spinner(("st-up-spin", k), if upgradable { c::on_accent() } else { c::muted() })))
            .child(if upgradable { tr("升级", "Upgrade") } else { tr("换版本", "Version") })
            .when(!(up_busy || un_busy), |d| {
                d.on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.store_upgrade_open(&n2, &a2, &p2, window, cx)
                }))
            });

        let un_btn = (store_managed || app.id != "openresty").then(|| {
            div()
                .id(("st-un", k))
                .h(px(26.0))
                .px(px(10.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .rounded(px(t::RADIUS_MD))
                .border_1()
                .border_color(c::danger().opacity(0.28))
                .cursor_pointer()
                .text_size(px(t::TYPE_CAPTION))
                .text_color(c::danger())
                .hover(|s| s.bg(c::danger().opacity(0.10)))
                .gap(px(5.0))
                .when(un_busy, |d| d.child(crate::ui::dot_spinner(("st-un-spin", k), c::danger())))
                .child(tr("卸载", "Uninstall"))
                .when(!(up_busy || un_busy), |d| {
                    d.on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.store_uninstall_open(&project, &app_id, &project.clone(), window, cx)
                    }))
                })
        });

        div()
            .id(("st-inst-card", k))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(t::RADIUS_XL))
            .bg(c::field())
            .border_1()
            .border_color(if upgradable { c::accent().opacity(0.45) } else { c::border() })
            .cursor_pointer()
            .hover(|s| s.bg(c::field_hover()).border_color(c::field_border()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(store_app_icon_box(app, 40.0, 36.0))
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
                                    .justify_between()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(SharedString::from(app.name.clone())))
                                            .child(status_pill),
                                    )
                                    .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(5.0)).children(upd_badge).children(star_badge)),
                            )
                            .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(if upgradable { c::accent() } else { c::ghost() }).child(SharedString::from(sub_text))),
                    ),
            )
            .child(
                div()
                    .h(px(36.0))
                    .overflow_hidden()
                    .text_size(px(t::TYPE_CAPTION))
                    .line_height(px(18.0))
                    .text_color(c::secondary().opacity(0.86))
                    .child(SharedString::from(intro_text)),
            )
            .children(feat_block)
            .child(
                div()
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(c::line())
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(6.0))
                    .child(up_btn)
                    .children(un_btn),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.dock.api.st.detail = Some(detail_id.clone());
                cx.notify();
            }))
    }

    fn store_card(&self, a: &AppDef, ai: usize, cat: &appstore::Catalog, cx: &mut Context<Self>) -> Stateful<Div> {
        let matched: Vec<&crate::docker::Container> = self.dock.snap.containers.iter().filter(|c| store_matches_container(&a.id, c)).collect();
        let n = matched.len();
        let running_n = matched.iter().filter(|c| c.running()).count();
        let has_upgrade = matched.iter().any(|ct| matches!(self.dock.api.st.upd.get(&ct.name).and_then(|u| u.status.as_ref()), Some(Status::NewTag(_) | Status::NewImage)));
        let web_taken = a.id == "openresty"
            && n == 0
            && self.dock.sys.web.state().is_some_and(|w| w.layout.is_some() || w.container.is_some());
        let id = a.id.clone();
        let cname = cat.categories.iter().find(|c| c.id == a.category).map(|c| appstore::category_name(&c.id, &c.name).to_string()).unwrap_or_else(|| a.category.clone());
        let rec_ver = store_app_recommended_ver(a);
        let def_ports = store_app_default_ports(a);

        let status_pill = if n > 0 {
            Some(
                div()
                    .h(px(18.0))
                    .px(px(6.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded_full()
                    .bg(c::online().opacity(0.14))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::online())
                    .child(div().size(px(4.5)).rounded_full().bg(if running_n > 0 { c::online() } else { c::ghost() }))
                    .child(SharedString::from(if n == 1 { tr("已安装", "Installed").into() } else if is_en() { format!("Installed {n}") } else { format!("已安装 {n}") })),
            )
        } else if web_taken {
            Some(
                div()
                    .h(px(18.0))
                    .px(px(6.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .rounded_full()
                    .bg(c::online().opacity(0.14))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::online())
                    .child(tr("已接管", "Managed")),
            )
        } else {
            None
        };

        let upd_badge = has_upgrade.then(|| store_update_icon_badge(("st-card-upd", ai)));
        let star_badge = store_star_badge(a.stars);

        // 优先展示更丰满的详细介绍(description),为空时回退 summary
        let intro_text = appstore::app_intro(a);

        // 标题下方的紧凑元数据行:分类 · 版本 · 默认端口
        let mut meta_parts: Vec<String> = vec![cname];
        if n > 0 {
            let cur_ver = matched[0].image.rsplit_once(':').map(|x| x.1).unwrap_or("latest");
            meta_parts.push(cur_ver.to_string());
        } else if let Some(v) = rec_ver {
            meta_parts.push(v);
        }
        if !def_ports.is_empty() {
            let p_str = if def_ports.len() == 1 {
                format!(":{}", def_ports[0].1)
            } else {
                format!(":{} / :{}", def_ports[0].1, def_ports[1].1)
            };
            meta_parts.push(p_str);
        }
        let meta_row = div()
            .truncate()
            .font_family(MONO)
            .text_size(px(t::TYPE_MICRO))
            .text_color(c::ghost())
            .child(SharedString::from(meta_parts.join(" · ")));

        // 前两条核心特性作为卡片亮点(无特性时为空)
        let (_, tint) = store_app_icon_tint(a);
        let features = appstore::app_features(a);
        let feat_block = (!features.is_empty()).then(|| {
            div()
                .pt(px(8.0))
                .border_t_1()
                .border_color(c::line())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(features.into_iter().take(2).map(|f| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(icon(IconName::Check, 11.0, tint.opacity(0.85)))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(SharedString::from(f)))
                }))
        });

        div()
            .id(("st-card", ai))
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(t::RADIUS_XL))
            .bg(c::field())
            .border_1()
            .border_color(if has_upgrade { c::accent().opacity(0.4) } else { c::border() })
            .cursor_pointer()
            .hover(|s| s.bg(c::field_hover()).border_color(c::field_border()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(store_app_icon_box(a, 40.0, 36.0))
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
                                    .justify_between()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(SharedString::from(a.name.clone())))
                                            .children(status_pill),
                                    )
                                    .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(5.0)).children(upd_badge).children(star_badge)),
                            )
                            .child(meta_row),
                    ),
            )
            .child(
                div()
                    .h(px(36.0))
                    .overflow_hidden()
                    .text_size(px(t::TYPE_CAPTION))
                    .line_height(px(18.0))
                    .text_color(c::secondary().opacity(0.86))
                    .child(SharedString::from(intro_text)),
            )
            .children(feat_block)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.dock.api.st.detail = Some(id.clone());
                cx.notify();
            }))
    }

    /// 应用详情抽屉:Hero 头部(Logo+简介+外链)、横向指标条、本机已装实例、无框核心特性清单、部署须知
    fn store_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.dock.api.st.detail.clone()?;
        let cat = appstore::current();
        let a = cat.apps.iter().find(|a| a.id == id)?.clone();
        let cname = cat.categories.iter().find(|c| c.id == a.category).map(|c| appstore::category_name(&c.id, &c.name).to_string()).unwrap_or_else(|| a.category.clone());
        let (_, tint) = store_app_icon_tint(&a);
        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.dock.api.st.detail = None;
            cx.notify();
        };

        let matched: Vec<crate::docker::Container> = self.dock.snap.containers.iter().filter(|c| store_matches_container(&a.id, c)).cloned().collect();
        let n = matched.len();
        let web_taken = a.id == "openresty"
            && n == 0
            && self.dock.sys.web.state().is_some_and(|w| w.layout.is_some() || w.container.is_some());
        let openresty_ready = a.id == "openresty" && (n > 0 || web_taken);

        // 顶部极简标题栏:仅放关闭按钮与镜像路径
        let repo_full = store_app_image_full(&a);
        let head = div()
            .h(px(46.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(20.0))
            .border_b_1()
            .border_color(c::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(icon(IconName::Package, 13.0, c::ghost()))
                    .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(SharedString::from(repo_full))),
            )
            .child(super::syspages::tip(super::dockerpages::icon_btn(("st-d-x", 0), IconName::X, c::muted()).on_click(cx.listener(move |this, _, _, cx| close(this, cx))), tr("关闭", "Close")));

        // Hero 区域:大 Logo + 应用名/分类/热度 + 完整简介 + 轻量外链按钮
        let intro = appstore::app_intro(&a);
        let links: Vec<(&'static str, &'static str, IconName, String)> = [
            ("st-d-web", tr("官方网站", "Website"), IconName::Globe, a.website.clone()),
            ("st-d-repo", tr("开源仓库", "Repository"), IconName::ExternalLink, a.repo.clone()),
        ]
        .into_iter()
        .filter_map(|(i, l, ic, u)| u.map(|u| (i, l, ic, u)))
        .collect();
        let link_row = (!links.is_empty()).then(|| {
            div().flex().flex_row().flex_wrap().items_center().gap(px(8.0)).pt(px(2.0)).children(links.into_iter().map(|(i, l, ic, u)| {
                let u2 = u.clone();
                div()
                    .id(i)
                    .h(px(24.0))
                    .px(px(9.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .rounded(px(t::RADIUS_SM))
                    .bg(c::field())
                    .border_1()
                    .border_color(c::border())
                    .cursor_pointer()
                    .hover(|s| s.bg(c::field_hover()).border_color(c::field_border()).text_color(c::text()))
                    .text_size(px(t::TYPE_MICRO))
                    .text_color(c::secondary())
                    .child(icon(ic, 11.0, c::muted()))
                    .child(l)
                    .on_click(move |_, _, _| crate::update::open_page(&u2))
            }))
        });

        let hero = div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(16.0))
            .child(store_app_icon_box(&a, 54.0, 50.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(div().truncate().text_size(px(18.0)).font_weight(FontWeight::BOLD).child(SharedString::from(a.name.clone())))
                            .child(
                                div()
                                    .h(px(20.0))
                                    .px(px(7.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .rounded(px(t::RADIUS_SM))
                                    .bg(tint.opacity(0.14))
                                    .text_size(px(t::TYPE_MICRO))
                                    .text_color(tint)
                                    .child(SharedString::from(cname.clone())),
                            )
                            .children(store_star_badge(a.stars)),
                    )
                    .child(div().text_size(px(t::TYPE_CONTROL)).line_height(px(20.0)).text_color(c::muted()).child(SharedString::from(intro)))
                    .children(link_row),
            );

        // 横向紧凑指标条(3 列竖线分隔,取代原来 4 个独立灰框)
        let ver_count = appstore::fallback_versions(&a).map(|l| l.len()).unwrap_or(0);
        let rec_ver = store_app_recommended_ver(&a).unwrap_or_else(|| "latest".into());
        let ver_sub = if ver_count > 1 {
            if is_en() { format!("{ver_count} versions") } else { format!("{ver_count} 个版本可选") }
        } else {
            tr("固定标签", "Fixed tag").into()
        };
        let def_ports = store_app_default_ports(&a);
        let (port_val, port_sub) = if def_ports.is_empty() {
            (tr("无", "None").into(), tr("无需端口映射", "No port mapping").into())
        } else {
            let vals = def_ports.iter().map(|(_, p)| p.to_string()).collect::<Vec<_>>().join(" · ");
            let subs = def_ports.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join(" / ");
            (vals, subs)
        };
        let arch_val = if a.arch.is_empty() { tr("全架构", "All arch").into() } else { a.arch.join(" / ") };
        let arch_sub = if a.limits { tr("支持 CPU/内存限制", "CPU & memory limits") } else { tr("容器化部署", "Containerized") }.to_string();

        let metric_col = |label: &'static str, val: String, sub: String, left_border: bool| {
            div()
                .flex_1()
                .min_w_0()
                .px(px(12.0))
                .when(left_border, |d| d.border_l_1().border_color(c::line()))
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(label))
                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(SharedString::from(val)))
                .child(div().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(SharedString::from(sub)))
        };

        let metrics_bar = div()
            .py(px(12.0))
            .rounded(px(t::RADIUS_LG))
            .bg(c::field())
            .border_1()
            .border_color(c::border())
            .flex()
            .flex_row()
            .items_stretch()
            .child(metric_col(tr("推荐版本", "Recommended"), rec_ver, ver_sub, false))
            .child(metric_col(tr("默认端口", "Default Ports"), port_val, port_sub, true))
            .child(metric_col(tr("支持架构", "Architectures"), arch_val, arch_sub, true));

        let section_head = |title: &'static str| {
            div()
                .text_size(px(t::TYPE_MICRO))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c::ghost())
                .child(title)
        };

        let mut body = div().id("st-detail-body").flex_1().min_h_0().overflow_y_scroll().p(px(20.0)).flex().flex_col().gap(px(20.0));
        body = body.child(hero).child(metrics_bar);

        // 当前服务器已安装实例
        if !matched.is_empty() {
            let mut inst_rows = Vec::new();
            for (idx, ct) in matched.iter().enumerate() {
                let ver = ct.image.rsplit_once(':').map(|x| x.1.to_string()).unwrap_or_else(|| "latest".into());
                let st = self.dock.api.st.upd.get(&ct.name).and_then(|u| u.status.clone());
                let is_up = matches!(st, Some(Status::NewTag(_) | Status::NewImage));
                let dot_c = if ct.running() { c::online() } else { c::ghost() };
                let (cn, aid2, proj) = (ct.name.clone(), a.id.clone(), ct.project.clone().unwrap_or_else(|| ct.name.clone()));
                let (aid3, proj3) = (a.id.clone(), proj.clone());
                let store_managed = ct.app.as_deref() == Some(a.id.as_str());
                let ver_text = match &st {
                    Some(Status::NewTag(nv)) => format!("{ver} → {nv}"),
                    Some(Status::NewImage) => format!("{ver} → {}", tr("新镜像", "New image")),
                    _ => ver,
                };
                let un_btn = (store_managed || a.id != "openresty").then(|| {
                    div()
                        .id(("st-d-un", idx))
                        .h(px(24.0))
                        .px(px(8.0))
                        .flex()
                        .items_center()
                        .rounded(px(t::RADIUS_SM))
                        .cursor_pointer()
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::danger())
                        .hover(|s| s.bg(c::danger().opacity(0.10)))
                        .child(tr("卸载", "Uninstall"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dock.api.st.detail = None;
                            this.store_uninstall_open(&proj3, &aid3, &proj3.clone(), window, cx);
                        }))
                });
                inst_rows.push(
                    div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::field())
                        .border_1()
                        .border_color(if is_up { c::accent().opacity(0.45) } else { c::border() })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(dot_c))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_CAPTION)).text_color(c::text()).child(SharedString::from(ct.name.clone())))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(if is_up { c::accent() } else { c::muted() }).child(SharedString::from(ver_text))),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .id(("st-d-up", idx))
                                        .h(px(24.0))
                                        .px(px(10.0))
                                        .flex()
                                        .items_center()
                                        .rounded(px(t::RADIUS_SM))
                                        .cursor_pointer()
                                        .text_size(px(t::TYPE_MICRO))
                                        .when(is_up, |d| d.bg(c::accent()).text_color(c::on_accent()).font_weight(FontWeight::SEMIBOLD))
                                        .when(!is_up, |d| d.border_1().border_color(c::field_border()).text_color(c::secondary()).hover(|s| s.bg(c::field_hover())))
                                        .child(if is_up { tr("升级", "Upgrade") } else { tr("换版本", "Version") })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dock.api.st.detail = None;
                                            this.store_upgrade_open(&cn, &aid2, &proj, window, cx);
                                        })),
                                )
                                .children(un_btn),
                        ),
                );
            }
            body = body.child(div().flex().flex_col().gap(px(8.0)).child(section_head(tr("当前服务器已安装", "Installed on this server"))).children(inst_rows));
        }

        // 无框透气核心特性清单
        let detail_features = appstore::app_features(&a);
        if !detail_features.is_empty() {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_head(tr("核心特性", "Highlights")))
                    .child(
                        div().flex().flex_col().gap(px(9.0)).children(detail_features.into_iter().map(|f| {
                            div()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(10.0))
                                .text_size(px(t::TYPE_CONTROL))
                                .text_color(c::secondary())
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .size(px(18.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .bg(tint.opacity(0.14))
                                        .child(icon(IconName::Check, 11.0, tint)),
                                )
                                .child(div().flex_1().min_w_0().line_height(px(20.0)).child(SharedString::from(f)))
                        })),
                    ),
            );
        }

        // 部署须知 + 默认安全特性标签
        let mut hints: Vec<&'static str> = Vec::new();
        if a.params.iter().any(|p| p.generate && p.secret) {
            hints.push(tr("自动生成随机强密码", "Auto-generated strong password"));
        }
        if a.params.iter().any(|p| p.id == "public" && p.default.as_bool() == Some(false)) {
            hints.push(tr("默认仅绑定 127.0.0.1", "Bound to 127.0.0.1 by default"));
        }
        if a.compose.contains("restart: unless-stopped") {
            hints.push(tr("随系统自动重启", "Auto-restart on boot"));
        }
        let notes = appstore::app_post_notes(&a);
        if notes.is_some() || !hints.is_empty() {
            let mut sec = div().flex().flex_col().gap(px(8.0)).child(section_head(tr("部署说明", "Deployment Notes")));
            if let Some(n_txt) = notes {
                sec = sec.child(
                    div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .rounded(px(t::RADIUS_MD))
                        .bg(c::accent_soft().opacity(0.45))
                        .border_1()
                        .border_color(c::accent().opacity(0.25))
                        .text_size(px(t::TYPE_CAPTION))
                        .line_height(px(19.0))
                        .text_color(c::secondary())
                        .child(SharedString::from(n_txt)),
                );
            }
            if !hints.is_empty() {
                sec = sec.child(div().flex().flex_row().flex_wrap().gap(px(6.0)).children(hints.into_iter().map(|h| {
                    div()
                        .h(px(22.0))
                        .px(px(8.0))
                        .flex()
                        .items_center()
                        .rounded(px(t::RADIUS_SM))
                        .bg(c::field())
                        .border_1()
                        .border_color(c::border())
                        .text_size(px(t::TYPE_MICRO))
                        .text_color(c::muted())
                        .child(h)
                })));
            }
            body = body.child(sec);
        }

        let aid = a.id.clone();
        let foot_status = if n > 0 {
            if is_en() { format!("{n} instance(s) installed on this server") } else { format!("当前服务器已运行/安装 {n} 个实例") }
        } else if web_taken {
            tr("当前服务器已由「网站」页接管", "Managed by the Websites page on this server").into()
        } else {
            tr("单容器 Docker Compose 部署 · 一键回滚", "Single-container Docker Compose · One-click rollback").into()
        };
        let foot = div()
            .h(px(58.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(20.0))
            .border_t_1()
            .border_color(c::border())
            .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(SharedString::from(foot_status)))
            .child(
                div()
                    .id("st-d-install")
                    .h(px(34.0))
                    .px(px(18.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::accent())
                    .text_size(px(t::TYPE_CONTROL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c::on_accent())
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .child(if openresty_ready { tr("前往网站", "Open Websites") } else if n == 0 { tr("立即安装", "Install") } else { tr("再装一个", "Install Another") })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.dock.api.st.detail = None;
                        if openresty_ready {
                            this.page = crate::Page::Websites;
                            cx.notify();
                        } else {
                            this.api_open(&aid, window, cx);
                        }
                    })),
            );
        Some(
            crate::ui::drawer("st-detail", 540.0, true, cx.listener(move |this, _, _, cx| close(this, cx)), [head.into_any_element(), body.into_any_element(), foot.into_any_element()])
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" {
                        this.dock.api.st.detail = None;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .into_any_element(),
        )
    }

    pub(crate) fn store_dialogs(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut v = Vec::new();
        v.extend(self.store_detail(cx));
        if let Some(u) = &self.dock.api.st.up {
            let ready = u.rec.is_some();
            let target_now = u.ver.read(cx).value().trim().to_string();
            let cur_ver = u.rec.as_ref().map(|(r, _)| r.version.clone()).unwrap_or_default();
            let is_repull = !cur_ver.is_empty() && target_now == cur_ver && u.repull;
            let action_label = if is_repull {
                tr("重新拉取", "Re-pull Image")
            } else if u.suggest.is_some() {
                tr("立即升级", "Upgrade Now")
            } else {
                tr("确认更换", "Switch Version")
            };
            let title_prefix = if u.suggest.is_some() { tr("升级", "Upgrade") } else { tr("更换版本", "Switch Version") };

            let head = div()
                .flex_shrink_0()
                .px(px(20.0))
                .py(px(16.0))
                .border_b_1()
                .border_color(c::border())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(store_app_icon_box(&u.app, 38.0, 34.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(SharedString::from(format!("{title_prefix} · {}", u.app.name))))
                        .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(SharedString::from(u.container.clone()))),
                )
                .child(super::syspages::tip(
                    super::dockerpages::icon_btn(("st-up-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| {
                        this.dock.api.st.up = None;
                        cx.notify();
                    })),
                    tr("关闭", "Close"),
                ));

            let body: AnyElement = match (&u.rec, &u.err) {
                (_, Some(e)) => div()
                    .p(px(20.0))
                    .child(
                        div()
                            .px(px(14.0))
                            .py(px(12.0))
                            .rounded(px(t::RADIUS_LG))
                            .bg(c::danger().opacity(0.10))
                            .border_1()
                            .border_color(c::danger().opacity(0.28))
                            .text_size(px(t::TYPE_CONTROL))
                            .text_color(c::danger())
                            .child(SharedString::from(e.clone())),
                    )
                    .into_any_element(),
                (None, _) => div()
                    .p(px(24.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(crate::ui::dot_spinner(("st-up-rec-load", 0), c::muted()))
                    .child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("正在读取服务器上的实例配置…", "Reading instance config from server…")))
                    .into_any_element(),
                (Some((rec, old)), _) => {
                    let target = target_now.clone();
                    let new_compose = if u.compose_only {
                        appstore::replace_compose_image_tag(old, &target).ok()
                    } else {
                        appstore::render(&u.app, &rec.values_for(&u.app, &target)).map(|p| p.compose).ok()
                    };
                    let diff: Vec<(char, String)> = new_compose
                        .as_deref()
                        .map(|nc| appstore::diff_lines(old, nc).into_iter().filter(|(k, _)| *k != ' ').collect())
                        .unwrap_or_default();
                    let add_n = diff.iter().filter(|(k, _)| *k == '+').count();
                    let del_n = diff.iter().filter(|(k, _)| *k == '-').count();
                    let check_warn = if target.is_empty() || (u.repull && target == rec.version) {
                        None
                    } else {
                        appstore::check_upgrade(&u.app, &rec.version, &target).err()
                    };

                    // 版本流向对照卡
                    let same_ver = !target.is_empty() && target == rec.version;
                    let target_display = if target.is_empty() { tr("请选择版本", "Select a version").to_string() } else { target.clone() };
                    let ver_banner = div()
                        .px(px(14.0))
                        .py(px(12.0))
                        .rounded(px(t::RADIUS_LG))
                        .bg(c::field())
                        .border_1()
                        .border_color(if !same_ver && !target.is_empty() { c::accent().opacity(0.32) } else { c::border() })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("当前版本", "Current Version")))
                                .child(div().truncate().font_family(MONO).text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(SharedString::from(rec.version.clone()))),
                        )
                        .child(
                            div()
                                .size(px(28.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(if !same_ver && !target.is_empty() { c::accent_soft() } else { c::idle_soft() })
                                .child(icon(IconName::ArrowRight, 13.0, if !same_ver && !target.is_empty() { c::accent() } else { c::muted() })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap(px(3.0))
                                .child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(if same_ver { tr("重新拉取同标签", "Re-pull Same Tag") } else { tr("目标版本", "Target Version") }))
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(MONO)
                                        .text_size(px(t::TYPE_BODY))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if target.is_empty() { c::ghost() } else if same_ver { c::secondary() } else { c::accent() })
                                        .child(SharedString::from(target_display)),
                                ),
                        );

                    let list = self.dock.api.tags_of(&u.app.id);
                    let mut items: Vec<crate::ui::MenuItem> = match &list {
                        Some(l) => l.iter().map(|v| crate::ui::MenuItem::new(v.clone())).collect(),
                        None => vec![crate::ui::MenuItem::new(tr("正在获取版本列表…", "Fetching versions…"))],
                    };
                    let n = list.as_ref().map_or(0, |l| l.len());
                    if list.is_some() {
                        items.push(crate::ui::MenuItem::new(tr("自定义版本号…", "Custom version…")));
                    }
                    let sel = if u.custom { n } else { list.as_ref().and_then(|l| l.iter().position(|v| *v == target)).unwrap_or(n) };
                    let (e1, e2, e3, ver_in) = (cx.entity(), cx.entity(), cx.entity(), u.ver.clone());
                    let ver_select = crate::ui::select_sized(
                        crate::ui::FIELD_H,
                        "st-up-ver",
                        IconName::Tag,
                        items,
                        sel,
                        u.open && list.is_some(),
                        move |_, cx| {
                            e1.update(cx, |h, cx| {
                                if let Some(u) = h.dock.api.st.up.as_mut() {
                                    u.open = !u.open;
                                }
                                cx.notify();
                            })
                        },
                        move |i, window, cx| {
                            let l = e2.read(cx).dock.api.tags_of(&e2.read(cx).dock.api.st.up.as_ref().map(|u| u.app.id.clone()).unwrap_or_default()).unwrap_or_default();
                            e2.update(cx, |h, cx| {
                                if let Some(u) = h.dock.api.st.up.as_mut() {
                                    u.open = false;
                                    u.custom = i >= l.len();
                                    if let Some(v) = l.get(i) {
                                        ver_in.update(cx, |s, cx| s.set_value(v, window, cx));
                                    }
                                }
                                cx.notify();
                            })
                        },
                        move |_, cx| {
                            e3.update(cx, |h, cx| {
                                if let Some(u) = h.dock.api.st.up.as_mut() {
                                    u.open = false;
                                }
                                cx.notify();
                            })
                        },
                        list.is_none().then(|| crate::ui::dot_spinner(("st-up-ver-load", 0), c::muted()).into_any_element()),
                    );

                    // Diff 预览块
                    let diff_block: AnyElement = if diff.is_empty() {
                        let msg = if same_ver {
                            tr("版本号未变，将重新拉取该标签最新镜像并重建容器", "Version unchanged; will re-pull the latest image for this tag and recreate the container.")
                        } else {
                            tr("compose.yml 配置无差异", "No changes to compose.yml")
                        };
                        div()
                            .px(px(12.0))
                            .py(px(10.0))
                            .rounded(px(t::RADIUS_MD))
                            .bg(c::field())
                            .border_1()
                            .border_color(c::border())
                            .text_size(px(t::TYPE_CAPTION))
                            .text_color(c::muted())
                            .child(msg)
                            .into_any_element()
                    } else {
                        let lines = diff.into_iter().map(|(k, l)| {
                            let is_add = k == '+';
                            div()
                                .px(px(10.0))
                                .py(px(2.0))
                                .bg(if is_add { c::online().opacity(0.10) } else { c::danger().opacity(0.10) })
                                .text_color(if is_add { c::online() } else { c::danger() })
                                .whitespace_nowrap()
                                .child(SharedString::from(format!("{k} {l}")))
                        });
                        div()
                            .rounded(px(t::RADIUS_LG))
                            .border_1()
                            .border_color(c::border())
                            .bg(c::field())
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .px(px(12.0))
                                    .py(px(7.0))
                                    .border_b_1()
                                    .border_color(c::line())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(tr("compose.yml 变更预览", "compose.yml diff preview")))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .font_family(MONO)
                                            .text_size(px(t::TYPE_MICRO))
                                            .child(div().text_color(c::online()).child(SharedString::from(format!("+{add_n}"))))
                                            .child(div().text_color(c::danger()).child(SharedString::from(format!("-{del_n}")))),
                                    ),
                            )
                            .child(div().py(px(6.0)).font_family(MONO).text_size(px(t::TYPE_CAPTION)).flex().flex_col().children(lines))
                            .into_any_element()
                    };

                    div()
                        .p(px(20.0))
                        .flex()
                        .flex_col()
                        .gap(px(16.0))
                        .child(ver_banner)
                        .child(crate::ui::form_field(tr("选择目标版本", "Target Version")).child(ver_select))
                        .children(u.custom.then(|| crate::ui::form_field(tr("自定义版本号", "Custom Version")).required().child(crate::ui::text_field(&u.ver).mono(true))))
                        .children(check_warn.map(|w| {
                            div()
                                .px(px(12.0))
                                .py(px(9.0))
                                .rounded(px(t::RADIUS_MD))
                                .bg(c::warn().opacity(0.10))
                                .border_1()
                                .border_color(c::warn().opacity(0.30))
                                .text_size(px(t::TYPE_CAPTION))
                                .text_color(c::warn())
                                .child(SharedString::from(w))
                        }))
                        .child(diff_block)
                        .into_any_element()
                }
            };

            let cancel = crate::node_form::ctl_btn("st-up-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(|this, _, _, cx| {
                this.dock.api.st.up = None;
                cx.notify();
            }));
            let go = crate::ui::pri_btn("st-up-go", action_label, ready, None).on_click(cx.listener(move |this, _, _, cx| {
                if ready {
                    this.store_upgrade_go(cx)
                }
            }));
            let foot = div()
                .h(px(58.0))
                .flex_shrink_0()
                .px(px(20.0))
                .border_t_1()
                .border_color(c::border())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(tr("自动备份 compose.yml.bak，启动失败自动回滚", "Backs up compose.yml.bak and rolls back automatically on failure")))
                .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).child(cancel).child(go));
            let body = div().id("st-up-body").flex_1().min_h_0().overflow_y_scroll().child(body);
            let _ = &u.project;
            let esc = cx.listener(|this: &mut Self, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    this.dock.api.st.up = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            });
            v.push(crate::ui::modal("st-up-dialog", 540.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element());
        }
        if let Some(u) = &self.dock.api.st.un {
            let name = u.container.clone();
            let delete = u.delete;
            let close = |this: &mut Self, cx: &mut Context<Self>| {
                this.dock.api.st.un = None;
                cx.notify();
            };
            let head = crate::ui::form_head(
                if is_en() { format!("Uninstall {} ({name})", u.app.name) } else { format!("卸载 {}({})", u.app.name, name) },
                tr("会停止并删除容器。默认保留数据卷和堆栈目录,以后可以原样装回来", "Stops and removes the container. Volumes and stack files are kept by default so you can reinstall later."),
                cx.listener(move |this, _, _, cx| close(this, cx)),
            );
            let body = crate::ui::form_body()
                .child(crate::ui::form_check("st-un-del", delete, tr("同时删除数据", "Also delete data"), tr("数据卷和堆栈目录一起删掉,不能恢复", "Permanently removes volumes and the stack directory.")).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(u) = this.dock.api.st.un.as_mut() {
                        u.delete = !u.delete;
                    }
                    cx.notify();
                })))
                .children(delete.then(|| crate::ui::form_field(if is_en() { format!("Type {name} to confirm") } else { format!("输入 {name} 确认") }).required().child(crate::ui::text_field(&u.confirm).mono(true))));
            let cancel = crate::node_form::ctl_btn("st-un-cancel", None, tr("取消", "Cancel"), 34.0).on_click(cx.listener(move |this, _, _, cx| close(this, cx)));
            let go = crate::confirm::danger_btn("st-un-go", tr("卸载", "Uninstall"), crate::confirm::ConfirmKind::Danger).on_click(cx.listener(|this, _, _, cx| this.store_uninstall_go(cx)));
            let foot = crate::ui::form_foot(u.err.clone().map(|e| (SharedString::from(e), c::danger())), [cancel.into_any_element(), go.into_any_element()]);
            let esc = cx.listener(move |this: &mut Self, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    close(this, cx);
                    cx.stop_propagation();
                }
            });
            v.push(crate::ui::modal("st-un-dialog", 540.0, esc, [head.into_any_element(), body.into_any_element(), foot.into_any_element()]).into_any_element());
        }
        v
    }
}

/// 判断容器是否属于指定商店应用:排除外部面板容器(如 1Panel/宝塔),
/// 除商店安装的 `otter.app` 标签外,通过「应用」或「网站」页安装的 Otter OpenResty(`otter-openresty`)也一并识别。
fn store_matches_container(app_id: &str, ct: &crate::docker::Container) -> bool {
    if ct.panel.is_some() {
        return false;
    }
    if ct.app.as_deref() == Some(app_id) {
        return true;
    }
    if app_id == "openresty" {
        return ct.name == crate::web::CONTAINER
            || ct.name.starts_with("otter-openresty-")
            || ct.project.as_deref() == Some(crate::web::CONTAINER);
    }
    false
}

/// 卸载用的容器名:Otter 装的应用堆栈名和容器名相同;这里取堆栈名
fn name_of(project: &str, _app: &str) -> String {
    project.to_string()
}

/// 商店应用图标盒:优先直接显示内置的官方 PNG Logo(无外框和背景),未知应用回退到语义色矢量图标
fn store_app_icon_box(a: &AppDef, box_size: f32, img_size: f32) -> Div {
    if let Some(path) = crate::assets::app_logo_path(&a.id) {
        return div()
            .size(px(box_size))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(gpui::img(path).size(px(img_size)).object_fit(gpui::ObjectFit::Contain).rounded(px(6.0)));
    }
    let (ic, tint) = store_app_icon_tint(a);
    div()
        .size(px(box_size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(t::RADIUS_MD))
        .bg(tint.opacity(0.13))
        .border_1()
        .border_color(tint.opacity(0.26))
        .child(icon(ic, (img_size - 4.0).max(16.0), tint))
}

/// 卡片右上角「有新版本可升级」图标徽章(放在 star 左侧)
fn store_update_icon_badge(id: (&'static str, usize)) -> Stateful<Div> {
    super::syspages::tip(
        div()
            .id(id)
            .size(px(20.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(t::RADIUS_SM))
            .bg(c::accent_soft())
            .border_1()
            .border_color(c::accent().opacity(0.35))
            .child(icon(IconName::ArrowUp, 11.0, c::accent())),
        tr("有新版本可升级", "Update available"),
    )
}

/// 卡片右上角 GitHub Stars 热度徽章
fn store_star_badge(stars: u64) -> Option<Div> {
    (stars > 0).then(|| {
        div()
            .h(px(20.0))
            .px(px(6.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .rounded(px(t::RADIUS_SM))
            .bg(c::warn().opacity(0.12))
            .text_color(c::warn())
            .child(div().text_size(px(13.0)).line_height(px(13.0)).mt(px(-1.0)).child("★"))
            .child(div().font_family(MONO).text_size(px(t::TYPE_MICRO)).child(SharedString::from(fmt_stars(stars))))
    })
}

/// 格式化 GitHub Stars(如 95620 -> "95.6k", 182400 -> "182k")
fn fmt_stars(n: u64) -> String {
    if n >= 100_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        let s = format!("{:.1}", n as f64 / 1_000.0);
        format!("{}k", s.trim_end_matches(".0"))
    } else {
        n.to_string()
    }
}

/// 根据应用图标和分类返回图标与语义主题色
fn store_app_icon_tint(a: &AppDef) -> (IconName, Rgba) {
    let ic = match a.icon.as_str() {
        "database" => IconName::Database,
        "globe" => IconName::Globe,
        "activity" => IconName::Activity,
        "hard-drive" => IconName::HardDrive,
        "notebook-pen" => IconName::NotebookPen,
        "file-text" => IconName::FileText,
        _ => IconName::Package,
    };
    let tint = match a.category.as_str() {
        "database" => c::net(),
        "ai" => c::mem(),
        "web" => c::accent(),
        "storage" => c::disk(),
        "monitor" => c::online(),
        "dev" => c::folder(),
        _ => c::secondary(),
    };
    (ic, tint)
}

/// 提取完整镜像仓库名(详情页规格用)
fn store_app_image_full(a: &AppDef) -> String {
    for line in a.compose.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("image:") {
            let img = rest.trim().trim_matches('"').trim_matches('\'');
            let base = img.split(':').next().unwrap_or(img);
            return base.to_string();
        }
    }
    match &a.versions {
        appstore::Versions::Dockerhub { repo, .. } => repo.clone(),
        _ => a.id.clone(),
    }
}

/// 获取推荐默认版本号(同时支持 Dockerhub、Static、None 三种版本源)
fn store_app_recommended_ver(a: &AppDef) -> Option<String> {
    if let Some(list) = appstore::fallback_versions(a) {
        if !list.is_empty() {
            let idx = appstore::default_index(a, &list);
            return list.get(idx).or_else(|| list.first()).cloned();
        }
    }
    match &a.versions {
        appstore::Versions::Static { list, default } => {
            if !default.is_empty() {
                Some(default.clone())
            } else {
                list.first().cloned()
            }
        }
        appstore::Versions::None { tag } => Some(tag.clone()),
        appstore::Versions::Dockerhub { .. } => None,
    }
}

/// 提取应用的默认端口列表 `(标签, 端口号)`
fn store_app_default_ports(a: &AppDef) -> Vec<(String, i64)> {
    a.params
        .iter()
        .filter(|p| p.ty == appstore::PType::Port)
        .filter_map(|p| {
            let port = p.default.as_i64().or_else(|| p.default.as_str().and_then(|s| s.parse().ok()))?;
            Some((appstore::port_label(&p.label), port))
        })
        .collect()
}

/// 扩展搜索匹配:名称、ID、简介、详细介绍、镜像名、特性
fn store_app_matches_query(a: &AppDef, q: &str) -> bool {
    if a.name.to_lowercase().contains(q)
        || a.id.to_lowercase().contains(q)
        || a.summary.to_lowercase().contains(q)
        || a.description.to_lowercase().contains(q)
        || appstore::app_intro(a).to_lowercase().contains(q)
        || store_app_image_full(a).to_lowercase().contains(q)
    {
        return true;
    }
    a.features.iter().any(|f| f.to_lowercase().contains(q))
        || appstore::app_features(a).iter().any(|f| f.to_lowercase().contains(q))
}

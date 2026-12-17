//! 数据库页:识别服务器上的数据库容器并列出;没有 Docker 时引导去容器页。

use super::super::*;
use super::dockerpages::problem_text;
use crate::dbinst::{self, DbInstance, DbKind};
use crate::docker::Problem;
use crate::i18n::tr;

pub(crate) const DB_TABS: [(&str, &[DbKind]); 3] = [("PostgreSQL", &[DbKind::Postgres]), ("MySQL", &[DbKind::Mysql, DbKind::Mariadb]), ("Redis", &[DbKind::Redis])];

impl Home {
    /// Docker 不可用时的数据库页:说明原因,给一个去「容器」页的按钮
    pub(crate) fn db_problem_page(&self, p: Problem, cx: &mut Context<Self>) -> Div {
        let (_, title, sub) = problem_text(&p);
        let (hint, go) = match p {
            Problem::NoDocker => (tr("数据库以容器方式运行,请先到「容器」页安装 Docker", "Databases run in containers. Please install Docker on the Containers page first.").to_string(), tr("去安装 Docker", "Install Docker")),
            _ => (sub, tr("去容器页处理", "Go to Containers")),
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pb(px(72.0))
            .gap(px(10.0))
            .child(icon(IconName::Database, 34.0, c::ghost()))
            .child(div().mt(px(4.0)).text_size(px(t::TYPE_TITLE_SM)).font_weight(FontWeight::SEMIBOLD).text_color(c::secondary()).child(title))
            .child(div().max_w(px(520.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::ghost()).child(hint))
            .child(button("db-goto-containers", IconName::Container, go).mt(px(6.0)).on_click(cx.listener(|this, _, _, cx| {
                this.page = Page::Containers;
                cx.notify();
            })))
    }

    /// 数据库页的类型页签:版式和容器页的页签一致,挂在页头下面的同一个位置
    pub(crate) fn db_tabs(&self, cx: &mut Context<Self>) -> Div {
        let all = dbinst::detect(&self.dock.snap.containers);
        let cur = self.db_tab.min(DB_TABS.len() - 1);
        let tabs = DB_TABS.iter().enumerate().map(|(i, (name, kinds))| {
            let n = all.iter().filter(|d| kinds.contains(&d.kind)).count();
            crate::ui::page_tab(("dbtab", i), *name, (n > 0).then_some(n), cur == i).on_click(cx.listener(move |this, _, _, cx| {
                this.db_tab = i;
                cx.notify();
            }))
        });
        crate::ui::page_tabs_row(tabs.collect::<Vec<_>>())
    }

    /// 数据库页:当前类型下选中一个实例(按端口区分),直接显示这个实例里的库/用户管理
    pub(crate) fn database_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let all: Vec<DbInstance> = dbinst::detect(&self.dock.snap.containers);
        let cur = self.db_tab.min(DB_TABS.len() - 1);
        let list: Vec<DbInstance> = all.into_iter().filter(|d| DB_TABS[cur].1.contains(&d.kind)).collect();
        if list.is_empty() {
            let ids: &[&str] = match cur { 1 => &["mysql", "mariadb"], 2 => &["redis"], _ => &["postgres"] };
            if let Some(e) = self.api_job_empty(IconName::Database, |id| ids.contains(&id), cx) {
                return e;
            }
            return div().flex_1().flex().flex_col().child(empty(IconName::Database, tr("没有这类数据库", "No databases of this type"))
                    .desc(tr("这台服务器上没有运行这类数据库容器", "No database containers of this type are running on this server"))
                    .action(button("db-install", IconName::Plus, tr("安装数据库", "Install Database")).on_click(cx.listener(|this, _, window, cx| { let id = match this.db_tab { 1 => "mysql", 2 => "redis", _ => "postgres" }; this.api_open(id, window, cx) })))).into_any_element();
        }
        self.dbm_page(list, cx)
    }
}

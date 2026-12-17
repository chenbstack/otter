//! 日志面板:右侧抽屉里的日志,容器、网站、计划任务和后台任务的日志共用。
//! 工具栏(搜索、行数、跟随最新、刷新)+ 只读文本区;抽屉头也在这里。读取由各页面自己做。

use std::time::{Duration, Instant};

use gpui_kit::component::input::InputState;

use super::super::*;
use crate::i18n::{is_en, tr};
use super::dockerpages::{icon_btn, loading, small};
use super::syspages::tip;
use crate::logview::LogView;

/// 可选的读取行数,第一个是默认值
const TAILS: [usize; 4] = [100, 200, 500, 1000];
/// 行数下拉框的宽度
const TAIL_W: f32 = 132.0;
/// 请求这么久还没回来就当丢了,允许重发
const LOST_AFTER: Duration = Duration::from_secs(40);

/// 日志刷新间隔
pub(crate) fn log_every() -> Duration {
    Duration::from_secs(crate::prefs::ctlog_secs())
}

#[derive(Default)]
pub(crate) struct LogPane {
    /// None = 还没读到
    pub lines: Option<Result<Vec<String>, String>>,
    /// 不再跟随最新日志
    paused: bool,
    search: Option<Entity<InputState>>,
    view: Option<LogView>,
    /// 上一次显示时的搜索词(变了要重设文本)
    q: String,
    /// 选中的行数在 `TAILS` 里的序号
    tail: usize,
    tail_open: bool,
    asked: Option<Instant>,
    inflight: bool,
}

impl LogPane {
    /// 换了日志来源:内容、暂停状态和读取节奏从头来(搜索框保留)
    pub fn reset(&mut self) {
        self.lines = None;
        self.paused = false;
        self.asked = None;
        self.inflight = false;
    }

    /// 该发下一次读取了(上一次已返回、过了间隔)
    pub fn due(&self) -> bool {
        match self.asked {
            None => true,
            Some(t) => t.elapsed() >= if self.inflight { LOST_AFTER } else { log_every() },
        }
    }

    /// 需要靠重绘来触发下一次读取(第一次读取由打开时的重绘触发)
    pub fn wants_redraw(&self) -> bool {
        self.asked.is_some() && self.due()
    }

    pub fn sent(&mut self) {
        self.asked = Some(Instant::now());
        self.inflight = true;
    }

    pub fn got(&mut self, res: Result<Vec<String>, String>) {
        self.inflight = false;
        self.lines = Some(res);
    }

    /// 读取时取最近多少行
    pub fn tail(&self) -> usize {
        TAILS[self.tail]
    }

    /// 读到的日志里最近 `tail` 行(内存里的任务输出靠它截断)
    fn recent<'a>(&self, lines: &'a [String]) -> &'a [String] {
        &lines[lines.len().saturating_sub(self.tail())..]
    }

    fn query(&self, cx: &App) -> String {
        self.search.as_ref().map(|s| s.read(cx).value().trim().to_lowercase()).unwrap_or_default()
    }

    /// 每次渲染前调用:建搜索框,把(按搜索词过滤后的)日志放进只读文本区,这样才能用鼠标选中复制。
    /// 暂停时文本冻结,正在选的内容不会被刷新冲掉;搜索词变了、还没显示过时照常更新
    pub fn sync(&mut self, window: &mut Window, cx: &mut Context<Home>) {
        if self.search.is_none() {
            let s = cx.new(|cx| InputState::new(window, cx).placeholder(tr("搜索日志", "Search logs")));
            cx.observe(&s, |_, _, cx| cx.notify()).detach();
            self.search = Some(s);
        }
        if self.view.is_none() {
            self.view = Some(LogView::new(window, cx));
        }
        let q = self.query(cx);
        let typing = self.search.as_ref().is_some_and(|s| s.read(cx).focus_handle(cx).is_focused(window));
        let Some(Ok(lines)) = &self.lines else { return };
        if self.paused && q == self.q && self.view.as_ref().is_some_and(|v| !v.is_empty()) {
            return;
        }
        let text = self.recent(lines).iter().filter(|l| q.is_empty() || l.to_lowercase().contains(&q)).map(String::as_str).collect::<Vec<_>>().join("\n");
        self.q = q;
        let follow = !self.paused && !typing;
        if let Some(v) = self.view.as_mut() {
            v.set(&text, follow, window, cx);
        }
    }
}

/// 拿到某处的日志面板状态(点按钮时用)
pub(crate) type PaneOf = fn(&mut Home) -> &mut LogPane;

impl Home {
    /// 工具栏 + 日志区。`empty` 是一行日志都没有时的说明
    pub(crate) fn log_pane(&self, id: &'static str, pane: &LogPane, of: PaneOf, empty: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let q = pane.query(cx);
        let follow = !pane.paused;
        let hit = |l: &String| q.is_empty() || l.to_lowercase().contains(&q);
        // 搜索时显示 匹配 / 总数
        let count = match &pane.lines {
            Some(Ok(l)) if !q.is_empty() => {
                let l = pane.recent(l);
                if is_en() {
                    format!("{} / {} lines", l.iter().filter(|x| hit(x)).count(), l.len())
                } else {
                    format!("{} / {} 行", l.iter().filter(|x| hit(x)).count(), l.len())
                }
            }
            _ => String::new(),
        };
        let (open_h, pick_h, dismiss_h) = (cx.entity(), cx.entity(), cx.entity());
        let tail_select = div().w(px(TAIL_W)).flex_shrink_0().child(crate::ui::select_sized(
            crate::ui::SEARCH_H,
            id,
            IconName::List,
            TAILS.iter().map(|n| crate::ui::MenuItem::new(if is_en() { format!("{n} lines") } else { format!("{n} 行") })).collect(),
            pane.tail,
            pane.tail_open,
            move |_, cx| {
                open_h.update(cx, |h, cx| {
                    let p = of(h);
                    p.tail_open = !p.tail_open;
                    cx.notify();
                })
            },
            move |i, _, cx| {
                pick_h.update(cx, |h, cx| {
                    let p = of(h);
                    p.tail = i.min(TAILS.len() - 1);
                    p.tail_open = false;
                    p.asked = None;
                    p.paused = false;
                    cx.notify();
                })
            },
            move |_, cx| {
                dismiss_h.update(cx, |h, cx| {
                    of(h).tail_open = false;
                    cx.notify();
                })
            },
            None,
        ));
        let toolbar = div()
            .h(px(48.0))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .children(pane.search.clone().map(|s| crate::ui::text_field(&s).bar().flex_1().icon(IconName::Search)))
            .children((!count.is_empty()).then(|| small(count, c::ghost())))
            .child(tail_select)
            .child(tip(
                icon_btn((id, 0usize), IconName::ChevronsDown, if follow { c::accent() } else { c::muted() }).when(follow, |d| d.bg(c::accent_soft())).on_click(cx.listener(move |this, _, _, cx| {
                    let p = of(this);
                    p.paused = !p.paused;
                    cx.notify();
                })),
                if follow { tr("正在跟随最新,点一下暂停", "Following latest, click to pause") } else { tr("跟随最新", "Follow latest") },
            ))
            .child(tip(
                icon_btn((id, 1usize), IconName::RefreshCw, c::muted()).on_click(cx.listener(move |this, _, _, cx| {
                    let p = of(this);
                    p.asked = None;
                    p.paused = false;
                    cx.notify();
                })),
                tr("刷新", "Refresh"),
            ));
        let content: AnyElement = match &pane.lines {
            None => loading(tr("正在读取日志…", "Loading logs…")).into_any_element(),
            Some(Err(e)) => drawer_note(IconName::TriangleAlert, tr("读不到日志", "Unable to load logs"), e.clone()),
            Some(Ok(lines)) if lines.is_empty() => drawer_note(IconName::ScrollText, tr("还没有日志", "No logs yet"), empty),
            Some(Ok(lines)) if !lines.iter().any(hit) => drawer_note(IconName::ScrollText, tr("没有匹配的日志", "No matching logs"), tr("换个关键字试试", "Try a different keyword")),
            // 日志区是一块下沉的「控制台」,和上面的工具栏分开;里面是只读文本区(可选中复制),
            // 点一下或滚动就暂停跟随,免得刷新冲掉选区
            Some(Ok(_)) => div()
                .id((id, 2usize))
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .bg(c::sunken().opacity(0.5))
                .border_t_1()
                .border_color(c::border())
                .py(px(6.0))
                .font_family(MONO)
                .text_size(px(t::TYPE_CAPTION))
                .capture_any_mouse_down(cx.listener(move |this, _, _, cx| {
                    of(this).paused = true;
                    cx.notify();
                }))
                .on_scroll_wheel(cx.listener(move |this, _, _, cx| {
                    of(this).paused = true;
                    cx.notify();
                }))
                .children(pane.view.as_ref().map(|v| v.view()))
                .into_any_element(),
        };
        div().flex_1().min_h_0().flex().flex_col().child(toolbar).child(content).into_any_element()
    }
}

/// 后台任务输出的来源。内容在内存里,由任务自己的轮询更新,抽屉只管显示
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Output {
    /// 网站任务(安装、签发、迁入)
    Web,
    /// 应用商店的安装、升级、卸载
    App,
    /// 安装 Docker
    Docker,
}

/// 打开着的任务输出抽屉;切了页面或节点就收起
#[derive(Default)]
pub(crate) struct OutputDrawer {
    open: Option<(Output, Page, Option<usize>)>,
    logs: LogPane,
}

impl Home {
    pub(crate) fn output_open(&mut self, src: Output, cx: &mut Context<Self>) {
        let what = match src {
            Output::Web => "网站任务",
            Output::App => "应用任务",
            Output::Docker => "Docker 安装",
        };
        crate::logs::push(crate::logs::Level::Info, "日志", format!("查看{what}的日志"));
        self.dock.out.logs.reset();
        self.dock.out.open = Some((src, self.page, self.workspace.active));
        cx.notify();
    }

    fn output_close(&mut self, cx: &mut Context<Self>) {
        self.dock.out.open = None;
        cx.notify();
    }

    pub(crate) fn output_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let (src, page, tab) = self.dock.out.open?;
        let found = if page != self.page || tab != self.workspace.active {
            None
        } else {
            match src {
                Output::Web => self.web_job_output(),
                Output::App => self.api_job_output(),
                Output::Docker => self.docker_install_output(),
            }
        };
        let Some((title, status, lines)) = found else {
            self.dock.out.open = None;
            return None;
        };
        self.dock.out.logs.got(Ok(lines));
        self.dock.out.logs.sync(window, cx);
        let sub = div().truncate().text_size(px(t::TYPE_CAPTION)).text_color(c::ghost()).child(SharedString::from(status));
        let close = drawer_close("out-log-close").on_click(cx.listener(|this, _, _, cx| this.output_close(cx)));
        let head = drawer_head(IconName::ScrollText, title, sub, [], close);
        let body = self.log_pane("out-log", &self.dock.out.logs, |h| &mut h.dock.out.logs, tr("任务还没有输出", "No output from this task yet"), cx);
        Some(crate::ui::drawer("out-log-drawer", drawer_width(window), true, cx.listener(|this, _, _, cx| this.output_close(cx)), [head.into_any_element(), body]).on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
            if e.keystroke.key == "escape" {
                this.output_close(cx);
                cx.stop_propagation();
            }
        })))
    }
}

/// 抽屉里居中的说明(没有内容、出错、容器没运行)
pub(crate) fn drawer_note(ic: IconName, title: impl Into<SharedString>, text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .px(px(32.0))
        .child(icon(ic, 26.0, c::ghost()))
        .child(div().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::MEDIUM).text_color(c::secondary()).child(title.into()))
        .child(div().max_w(px(380.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(text.into()))
        .into_any_element()
}

/// 带日志的抽屉宽度:窗口的 62%,限在 520–820
pub(crate) fn drawer_width(window: &Window) -> f32 {
    (f32::from(window.viewport_size().width) * 0.62).clamp(520.0, 820.0)
}

/// 抽屉头一行:图标 + 名字(下面一行小字)+ 下划线页签(线贴着头部底边)+ 关闭。
/// 页签固定靠右,名字和小字放不下就截断,不挤页签
pub(crate) fn drawer_head(ic: IconName, name: impl Into<SharedString>, sub: Div, tabs: impl IntoIterator<Item = AnyElement>, close: Stateful<Div>) -> Div {
    div()
        .h(px(48.0))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(28.0))
        .px(px(12.0))
        .border_b_1()
        .border_color(c::border())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(icon(ic, 16.0, c::secondary()))
                .child(div().flex_1().min_w_0().overflow_hidden().flex().flex_col().child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(name.into())).child(sub)),
        )
        .child(div().h_full().flex_shrink_0().flex().flex_row().gap(px(20.0)).children(tabs))
        .child(tip(close, tr("关闭", "Close")))
}

/// 抽屉头的关闭按钮(调用方接 `on_click`)
pub(crate) fn drawer_close(id: &'static str) -> Stateful<Div> {
    icon_btn((id, 0usize), IconName::X, c::muted())
}

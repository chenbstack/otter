//! 确认框组件(删除节点、分组、密钥、Docker 对象共用):红色警示 + 对象卡片 + 后果清单 + 取消/确认。
//! 和提示框(`ui::alert_*`,接管确认、连接已断开)是两个组件:确认框只管「要不要做这件破坏性操作」,固定的版式和按钮,调用方只给内容。

use super::*;
use crate::ui::modal;

/// 删除确认框的内容(见 `confirm_parts`)
pub(crate) struct Confirm {
    /// 取消、确认两个按钮的元素 id
    pub ids: [&'static str; 2],
    pub title: &'static str,
    /// 标题行左边的图标块(对象自己的图标,32)
    pub tile: AnyElement,
    pub name: SharedString,
    pub detail: SharedString,
    /// 后果清单,一条一行:(图标, 图标颜色, 文字)。会丢的东西用红色,不受影响的用绿色
    pub points: Vec<(IconName, Rgba, SharedString)>,
    pub ok_label: &'static str,
    /// 危险操作(红色、垃圾桶、「无法撤销」)还是普通操作(强调色、对勾、无副标题警告)
    pub kind: ConfirmKind,
    /// 清单下面的额外内容(比如一个勾选项);没有就 None
    pub extra: Option<AnyElement>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ConfirmKind {
    Danger,
    /// 危险操作,但确认按钮暂时不可点(倒数中):样式同 `Danger`,按钮变淡
    DangerWait,
    Action,
}

/// 删除确认框宽度(比表单弹窗窄:内容少,居中排版)
pub(crate) const CONFIRM_W: f32 = 400.0;
/// 确认框面板宽度
const CONFIRM_PANEL_W: f32 = 430.0;

/// 危险色/强调色的确认按钮(简洁文字,不堆砌重复图标)
pub(crate) fn danger_btn(id: &'static str, label: &'static str, kind: ConfirmKind) -> Stateful<Div> {
    let wait = kind == ConfirmKind::DangerWait;
    let bg = if kind != ConfirmKind::Action { c::danger() } else { c::accent() };
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(32.0))
        .px(px(15.0))
        .rounded(px(t::RADIUS_MD))
        .bg(bg)
        .text_color(c::on_accent())
        .text_size(px(t::TYPE_CONTROL))
        .font_weight(FontWeight::SEMIBOLD)
        .when(wait, |d| d.opacity(0.4))
        .when(!wait, |d| d.cursor_pointer().hover(|s| s.opacity(0.9)))
        .child(label)
}

impl Home {
    /// 删除确认框:包一层弹窗外壳,Esc 取消。内容见 `confirm_parts`。
    pub(crate) fn delete_confirm(
        &self,
        dialog_id: &'static str,
        spec: Confirm,
        cancel_fn: impl Fn(&mut Self) + Copy + 'static,
        ok_fn: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let parts = self.confirm_parts(spec, cancel_fn, ok_fn, cx);
        modal(
            dialog_id,
            CONFIRM_PANEL_W,
            cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cancel_fn(this);
                    cx.notify();
                    cx.stop_propagation();
                }
            }),
            parts,
        )
    }

    /// 确认框的内容(节点、分组、密钥、Docker、数据库共用),与全局弹窗统一三段式布局:
    /// 顶栏(图标 + 去重标题/对象名 + 关闭按钮) → 内容区(单卡片后果说明 + 额外控件) → 底栏(「此操作无法撤销」提示 + 取消/确认按钮)。
    pub(crate) fn confirm_parts(
        &self,
        spec: Confirm,
        cancel_fn: impl Fn(&mut Self) + Copy + 'static,
        ok_fn: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let danger = spec.kind != ConfirmKind::Action;
        let name_str = spec.name.trim();
        let title: SharedString = if !name_str.is_empty() && !spec.title.contains(name_str) {
            format!("{} · {}", spec.title, name_str).into()
        } else {
            spec.title.into()
        };
        let sub: SharedString = if !spec.detail.is_empty() {
            spec.detail
        } else if !name_str.is_empty() && spec.title.contains(name_str) {
            "".into()
        } else {
            "".into()
        };

        let head = div()
            .flex_shrink_0()
            .pl(px(16.0))
            .pr(px(12.0))
            .py(px(12.0))
            .border_b_1()
            .border_color(c::line())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(spec.tile)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().truncate().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::SEMIBOLD).text_color(c::text()).child(title))
                    .when(!sub.is_empty(), |d| {
                        d.child(div().truncate().text_size(px(t::TYPE_MICRO)).text_color(c::muted()).child(sub))
                    }),
            )
            .child(
                div()
                    .id("confirm-close")
                    .size(px(26.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(t::RADIUS_SM))
                    .cursor_pointer()
                    .hover(|s| s.bg(c::hover()))
                    .child(icon(IconName::X, 13.5, c::muted()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cancel_fn(this);
                        cx.notify();
                    })),
            );

        let multi = spec.points.len() > 1;
        let points_card = (!spec.points.is_empty()).then(|| {
            let mut card = div()
                .w_full()
                .rounded(px(t::RADIUS_LG))
                .bg(c::field())
                .border_1()
                .border_color(c::border())
                .overflow_hidden()
                .flex()
                .flex_col();
            for (i, (ic, color, text)) in spec.points.into_iter().enumerate() {
                let lead: AnyElement = if multi {
                    div().pt(px(2.0)).flex_shrink_0().child(icon(ic, 13.0, color)).into_any_element()
                } else {
                    div().mt(px(6.5)).size(px(6.0)).flex_shrink_0().rounded_full().bg(color).into_any_element()
                };
                card = card.child(
                    div()
                        .px(px(13.0))
                        .py(px(10.0))
                        .when(i > 0, |d| d.border_t_1().border_color(c::line()))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(9.0))
                        .child(lead)
                        .child(div().flex_1().min_w_0().line_height(relative(1.55)).text_size(px(t::TYPE_CONTROL)).text_color(c::secondary()).child(text)),
                );
            }
            card
        });

        let body = div()
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .children(points_card)
            .children(spec.extra);

        let cancel = crate::node_form::ctl_btn(spec.ids[0], None, crate::i18n::tr("取消", "Cancel"), 32.0).on_click(cx.listener(move |this, _, _, cx| {
            cancel_fn(this);
            cx.notify();
        }));
        let ok = danger_btn(spec.ids[1], spec.ok_label, spec.kind).on_click(cx.listener(move |this, _, _, cx| ok_fn(this, cx)));
        let foot = div()
            .flex_shrink_0()
            .px(px(16.0))
            .py(px(10.0))
            .bg(c::field())
            .border_t_1()
            .border_color(c::line())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(danger, |d| {
                        d.flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(t::TYPE_MICRO))
                            .text_color(c::danger())
                            .child(div().size(px(5.0)).rounded_full().bg(c::danger()))
                            .child(crate::i18n::tr("此操作无法撤销", "This action cannot be undone"))
                    }),
            )
            .child(div().flex_shrink_0().flex().flex_row().items_center().gap(px(8.0)).child(cancel).child(ok));

        vec![head.into_any_element(), body.into_any_element(), foot.into_any_element()]
    }
}

//! 文件页的文本编辑窗口:右键「编辑」打开,改完保存回服务器(SFTP)或容器(docker exec)。
//! 设计见 `docs/modules/sftp.md`「在线编辑」。读写在 `sftp.rs` / `docker.rs`,这里只管界面和状态。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::sftp::{EditMsg, Stamp, TextStyle, encode_text};
use crate::ui::modal_anim;
use crate::{Home, MONO, c, icon, t};

/// 编辑窗口尺寸(`layout.editor.w/h`,见 docs/design/tokens.md)
const WIN_W: f32 = 900.0;
const WIN_H: f32 = 620.0;

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    None,
    /// 关闭时有未保存的修改
    Discard,
    /// 服务器上的文件在打开后被改过
    Overwrite,
}

pub struct FEdit {
    path: String,
    name: String,
    editor: Entity<EditorState>,
    loading: bool,
    saving: bool,
    style: TextStyle,
    stamp: Stamp,
    /// 上次读到/保存的内容,和编辑器当前内容比较得出「未保存」
    orig: String,
    /// 正在保存的内容(保存成功后成为 `orig`)
    saving_text: String,
    error: Option<String>,
    saved: bool,
    ask: Ask,
}

/// 按扩展名选高亮语言;认不出的按纯文本
fn language_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "yml" | "yaml" => "yaml",
        "json" => "json",
        "toml" => "toml",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        "py" => "python",
        "js" | "mjs" => "javascript",
        "html" | "htm" => "html",
        "css" => "css",
        "rs" => "rust",
        _ => "text",
    }
}

impl Home {
    /// 打开编辑窗口并开始读文件。`path` 是远程栏当前后端(服务器或容器)里的完整路径。
    pub(crate) fn fedit_open(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.files.sftp() else { return };
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        let lang = language_of(&name);
        let editor = cx.new(|cx| EditorState::new(window, cx).language(lang).line_number(true));
        cx.observe(&editor, |_, _, cx| cx.notify()).detach();
        s.edit_read(&path);
        self.fedit = Some(FEdit { path, name, editor, loading: true, saving: false, style: TextStyle::default(), stamp: Stamp::default(), orig: String::new(), saving_text: String::new(), error: None, saved: false, ask: Ask::None });
        self.fedit_poll(cx);
        cx.notify();
    }

    /// 读写在后台,界面隔一会儿看一眼结果
    fn fedit_poll(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                let Ok(more) = this.update(cx, |this, cx| {
                    cx.notify();
                    this.fedit.is_some() && this.files.sftp().is_some_and(|s| s.busy())
                }) else {
                    break;
                };
                if !more {
                    break;
                }
            }
        })
        .detach();
    }

    /// 每帧渲染前调用:收后台的读写结果
    pub(crate) fn sync_fedit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.files.sftp() else { return };
        let msgs: Vec<EditMsg> = std::iter::from_fn(|| s.take_edit()).collect();
        for m in msgs {
            let Some(f) = self.fedit.as_mut() else { continue };
            match m {
                EditMsg::Loaded { path, text, style, stamp } if path == f.path => {
                    f.editor.update(cx, |e, cx| e.set_value(&text, window, cx));
                    f.orig = text;
                    f.style = style;
                    f.stamp = stamp;
                    f.loading = false;
                }
                EditMsg::LoadFailed { path, err } if path == f.path => {
                    let name = f.name.clone();
                    self.fedit = None;
                    self.files.set_notice(format!("无法编辑 {name}:{err}"));
                }
                EditMsg::Saved { path, stamp, sudo } if path == f.path => {
                    f.stamp = stamp;
                    f.orig = std::mem::take(&mut f.saving_text);
                    f.saving = false;
                    f.saved = true;
                    f.error = None;
                    if sudo {
                        self.files.set_notice(format!("已用 sudo 保存 {}", f.name));
                    }
                }
                EditMsg::Conflict { path } if path == f.path => {
                    f.saving = false;
                    f.ask = Ask::Overwrite;
                }
                EditMsg::SaveFailed { path, err } if path == f.path => {
                    f.saving = false;
                    f.error = Some(format!("保存失败:{err}"));
                }
                _ => {}
            }
        }
    }

    fn fedit_text(&self, cx: &App) -> String {
        self.fedit.as_ref().map(|f| f.editor.read(cx).value().to_string()).unwrap_or_default()
    }

    fn fedit_dirty(&self, cx: &App) -> bool {
        self.fedit.as_ref().is_some_and(|f| !f.loading && self.fedit_text(cx) != f.orig)
    }

    fn fedit_save(&mut self, force: bool, cx: &mut Context<Self>) {
        let text = self.fedit_text(cx);
        let Some(f) = self.fedit.as_mut() else { return };
        if f.loading || f.saving {
            return;
        }
        let Some(s) = self.files.sftp() else { return };
        s.edit_write(&f.path, encode_text(&text, f.style), (!force).then_some(f.stamp));
        f.saving = true;
        f.saving_text = text;
        f.error = None;
        f.saved = false;
        f.ask = Ask::None;
        self.fedit_poll(cx);
        cx.notify();
    }

    /// 关闭窗口;有未保存的修改先问
    fn fedit_close(&mut self, cx: &mut Context<Self>) {
        if self.fedit_dirty(cx) {
            if let Some(f) = self.fedit.as_mut() {
                f.ask = Ask::Discard;
            }
        } else {
            self.fedit = None;
        }
        cx.notify();
    }

    pub(crate) fn fedit_dialog(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let f = self.fedit.as_ref()?;
        let dirty = self.fedit_dirty(cx);
        let dir = f.path.rsplit_once('/').map(|(d, _)| if d.is_empty() { "/" } else { d }).unwrap_or("/").to_string();

        let head = div()
            .flex_shrink_0()
            .h(px(52.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .px(px(16.0))
            .border_b_1()
            .border_color(c::border())
            .child(icon(IconName::FilePen, 16.0, c::secondary()))
            .child(div().flex_none().text_size(px(t::TYPE_BODY)).font_weight(FontWeight::BOLD).child(f.name.clone()))
            .when(dirty, |d| d.child(div().size(px(7.0)).rounded_full().bg(c::warn())))
            .child(div().flex_1().min_w_0().truncate().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(dir))
            .child(crate::pages::syspages::tip(crate::pages::dockerpages::icon_btn(("fedit-x", 0), IconName::X, c::muted()).on_click(cx.listener(|this, _, _, cx| this.fedit_close(cx))), "关闭"));

        let body = div().flex_1().min_h_0().relative().bg(c::field()).overflow_hidden().child(Editor::new(&f.editor).appearance(false).bordered(false).h_full());
        let body = if f.loading {
            body.child(div().absolute().top_0().left_0().right_0().bottom_0().flex().items_center().justify_center().gap(px(8.0)).child(crate::ui::dot_spinner(("fedit-load", 0), c::muted())).child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child("读取中")))
        } else {
            body
        };

        let btn = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(34.0))
                .px(px(16.0))
                .flex()
                .items_center()
                .rounded(px(t::RADIUS_MD))
                .text_size(px(t::TYPE_CONTROL))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .when(primary, |d| d.bg(c::accent()).text_color(c::on_accent()).hover(|s| s.opacity(0.88)))
                .when(!primary, |d| d.bg(c::field()).border_1().border_color(c::field_border()).text_color(c::secondary()).hover(|s| s.text_color(c::text())))
                .child(label)
        };
        let note = |ic: IconName, col: Rgba, text: String| div().flex_1().min_w_0().flex().flex_row().items_center().gap(px(6.0)).text_size(px(t::TYPE_CONTROL)).text_color(col).child(icon(ic, 13.0, col)).child(div().min_w_0().truncate().child(text));
        let foot = div().flex_shrink_0().flex().flex_row().items_center().gap(px(10.0)).px(px(16.0)).py(px(12.0)).border_t_1().border_color(c::border());
        let foot = match f.ask {
            Ask::Discard => foot
                .child(note(IconName::TriangleAlert, c::warn(), "有未保存的修改,关闭后会丢失".into()))
                .child(btn("fedit-keep", "继续编辑", false).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(f) = this.fedit.as_mut() {
                        f.ask = Ask::None;
                    }
                    cx.notify();
                })))
                .child(btn("fedit-drop", "放弃修改", true).on_click(cx.listener(|this, _, _, cx| {
                    this.fedit = None;
                    cx.notify();
                }))),
            Ask::Overwrite => foot
                .child(note(IconName::TriangleAlert, c::warn(), "这个文件在你打开之后被改动过,保存会覆盖对方的修改".into()))
                .child(btn("fedit-no", "取消", false).on_click(cx.listener(|this, _, _, cx| {
                    if let Some(f) = this.fedit.as_mut() {
                        f.ask = Ask::None;
                    }
                    cx.notify();
                })))
                .child(btn("fedit-over", "覆盖保存", true).on_click(cx.listener(|this, _, _, cx| this.fedit_save(true, cx)))),
            Ask::None => {
                let status = if let Some(e) = f.error.clone() {
                    note(IconName::CircleX, c::danger(), e)
                } else if f.saved && !dirty {
                    note(IconName::CircleCheck, c::online(), "已保存".into())
                } else {
                    div().flex_1().font_family(MONO).text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(format!("{}{}", if f.style.crlf { "CRLF · " } else { "LF · " }, "UTF-8"))
                };
                let can = dirty && !f.saving;
                let save = div()
                    .id("fedit-save")
                    .h(px(34.0))
                    .px(px(18.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .rounded(px(t::RADIUS_MD))
                    .text_size(px(t::TYPE_CONTROL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(can || f.saving, |d| d.bg(c::accent()).text_color(c::on_accent()))
                    .when(can, |d| d.cursor_pointer().hover(|s| s.opacity(0.88)).on_click(cx.listener(|this, _, _, cx| this.fedit_save(false, cx))))
                    .when(!can && !f.saving, |d| d.bg(c::field()).border_1().border_color(c::field_border()).text_color(c::ghost()))
                    .when(f.saving, |d| d.opacity(0.6).child(crate::ui::dot_spinner(("fedit-save-spin", 0), c::on_accent())))
                    .child(if f.saving { "保存中" } else { "保存" });
                foot.child(status).child(btn("fedit-close", "关闭", false).on_click(cx.listener(|this, _, _, cx| this.fedit_close(cx)))).child(save)
            }
        };

        Some(modal_anim(
            "fedit-dialog",
            (WIN_W, WIN_H),
            (WIN_W, WIN_H),
            cx.listener(|this, e: &KeyDownEvent, _, cx| {
                let k = e.keystroke.key.as_str();
                if k == "escape" {
                    this.fedit_close(cx);
                    cx.stop_propagation();
                } else if k == "s" && e.keystroke.modifiers.platform {
                    this.fedit_save(false, cx);
                    cx.stop_propagation();
                }
            }),
            [head.into_any_element(), body.into_any_element(), foot.into_any_element()],
        ))
    }
}

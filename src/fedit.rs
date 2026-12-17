//! 文件页的文本编辑窗口:右键「编辑」打开,改完保存回服务器(SFTP)或容器(docker exec)。
//! 设计见 `docs/modules/sftp.md`「在线编辑」。读写在 `sftp.rs` / `docker.rs`,这里只管界面和状态。

use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::*;

use crate::i18n::{is_en, tr};
use crate::sftp::{EditMsg, Stamp, TextStyle, encode_text};
use crate::ui::modal_anim;
use crate::{Home, c, t};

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
                    self.files.set_notice(if is_en() { format!("Cannot edit {name}: {err}") } else { format!("无法编辑 {name}:{err}") });
                }
                EditMsg::Saved { path, stamp, sudo } if path == f.path => {
                    f.stamp = stamp;
                    f.orig = std::mem::take(&mut f.saving_text);
                    f.saving = false;
                    f.saved = true;
                    f.error = None;
                    if sudo {
                        self.files.set_notice(if is_en() { format!("Saved {} with sudo", f.name) } else { format!("已用 sudo 保存 {}", f.name) });
                    }
                }
                EditMsg::Conflict { path } if path == f.path => {
                    f.saving = false;
                    f.ask = Ask::Overwrite;
                }
                EditMsg::SaveFailed { path, err } if path == f.path => {
                    f.saving = false;
                    f.error = Some(if is_en() { format!("Save failed: {err}") } else { format!("保存失败:{err}") });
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

        let head = crate::ui::form_head(f.name.clone(), if dirty { format!("{dir} · {}", tr("有未保存的修改", "Unsaved changes")) } else { dir }, cx.listener(|this, _, _, cx| this.fedit_close(cx)));

        let body = div().flex_1().min_h_0().relative().bg(c::field()).overflow_hidden().child(Editor::new(&f.editor).appearance(false).bordered(false).h_full());
        let body = if f.loading {
            body.child(div().absolute().top_0().left_0().right_0().bottom_0().flex().items_center().justify_center().gap(px(8.0)).child(crate::ui::dot_spinner(("fedit-load", 0), c::muted())).child(div().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("读取中", "Loading..."))))
        } else {
            body
        };

        let ctl = |id: &'static str, label: &'static str| crate::node_form::ctl_btn(id, None, label, 34.0);
        let foot = match f.ask {
            Ask::Discard => crate::ui::form_foot(
                Some((tr("有未保存的修改,关闭后会丢失", "Unsaved changes will be lost if you close.").into(), c::warn())),
                [
                    ctl("fedit-keep", tr("继续编辑", "Keep Editing"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(f) = this.fedit.as_mut() {
                                f.ask = Ask::None;
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    crate::confirm::danger_btn("fedit-drop", tr("放弃修改", "Discard Changes"), crate::confirm::ConfirmKind::Danger)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.fedit = None;
                            cx.notify();
                        }))
                        .into_any_element(),
                ],
            ),
            Ask::Overwrite => crate::ui::form_foot(
                Some((tr("这个文件在你打开之后被改动过,保存会覆盖对方的修改", "This file was modified on the server after you opened it. Saving will overwrite those changes.").into(), c::warn())),
                [
                    ctl("fedit-no", tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(f) = this.fedit.as_mut() {
                                f.ask = Ask::None;
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                    crate::ui::pri_btn("fedit-over", tr("覆盖保存", "Overwrite"), true, None).on_click(cx.listener(|this, _, _, cx| this.fedit_save(true, cx))).into_any_element(),
                ],
            ),
            Ask::None => {
                let status: (SharedString, Rgba) = if let Some(e) = f.error.clone() {
                    (e.into(), c::danger())
                } else if f.saved && !dirty {
                    (tr("已保存", "Saved").into(), c::online())
                } else {
                    (format!("{}UTF-8", if f.style.crlf { "CRLF · " } else { "LF · " }).into(), c::ghost())
                };
                let can = dirty && !f.saving;
                let save = crate::ui::pri_btn("fedit-save", tr("保存", "Save"), can, f.saving.then(|| SharedString::from(tr("保存中", "Saving...")))).on_click(cx.listener(move |this, _, _, cx| {
                    if can {
                        this.fedit_save(false, cx)
                    }
                }));
                crate::ui::form_foot(Some(status), [ctl("fedit-close", tr("关闭", "Close")).on_click(cx.listener(|this, _, _, cx| this.fedit_close(cx))).into_any_element(), save.into_any_element()])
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

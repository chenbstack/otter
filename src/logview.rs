//! 只读的日志文本区:可以用鼠标选中、复制(普通 `div` 文本做不到),按 `log_hl` 着色。
//! 容器日志、网站日志、任务日志共用;文本没变就不重设(重设会清掉用户的选区)。

use gpui_kit::component::input::{Editor, EditorState};

use super::*;

pub struct LogView {
    ed: Entity<EditorState>,
    /// 当前显示的文本
    text: String,
}

impl LogView {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let ed = cx.new(|cx| EditorState::new(window, cx).language("plaintext").line_number(false).folding(false).soft_wrap(true));
        ed.update(cx, |s, cx| s.set_highlighter_factory(std::rc::Rc::new(|_| Some(Box::new(crate::log_hl::LogHighlighter::default()))), cx));
        Self { ed, text: String::new() }
    }

    /// 换文本。`follow` 为真时滚到末尾(会移动光标并聚焦编辑器,所以搜索框正在输入时不要传真)。返回文本是否变了
    pub fn set(&mut self, text: &str, follow: bool, window: &mut Window, cx: &mut App) -> bool {
        if self.text == text {
            return false;
        }
        self.text = text.to_string();
        let last = text.matches('\n').count() as u32;
        self.ed.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            if follow {
                s.set_cursor_position(lsp_types::Position::new(last, 0), window, cx);
            }
        });
        true
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 铺满父元素的只读编辑器(无外框,背景由父元素给)
    pub fn view(&self) -> Editor {
        Editor::new(&self.ed).appearance(false).bordered(false).readonly(true).h_full()
    }
}

//! 只读日志区的着色:时间、IP、URL、请求方法、状态码、错误/警告/成功关键字。
//! 接在编辑器的自定义高亮器上(同 `json_hl`),只换颜色,不改文本。

use std::ops::Range;
use std::sync::LazyLock;

use gpui_kit::base::input::{EditorState, FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter, Rope};
use gpui_kit::{Context, HighlightStyle, SharedString, Window};

use crate::ui::c;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// 时间、访问日志里的来源/大小/UA 等次要信息
    Time,
    /// 请求路径:一行里最该看清的部分
    Path,
    Url,
    Ip,
    Method,
    Error,
    Warn,
    Ok,
    Redirect,
}

/// 同一位置靠前的分支胜出:URL 在 IP 前,URL 里的 IP 不单独染色
static RULES: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        // 2026/12/04 06:18:50、2026-12-04T06:18:50.123Z、[04/Dec/2026:06:18:50 +0800]
        // 安装、任务脚本的步骤标题;apt 的报错行
        r"(?m:^(?P<step>==>.*)$)|(?m:^(?P<apt>E:))|",
        r"(?P<time>\b\d{4}[-/]\d\d[-/]\d\d[ T]\d\d:\d\d:\d\d(?:[.,]\d+)?(?:Z|[+-]\d\d:?\d\d)?|(?:- \S+ )?\[\d\d/[A-Za-z]{3}/\d{4}(?::\d\d){3}(?: [+-]\d{4})?\])",
        r#"|(?P<url>https?://[^\s<>"'\)\]]+)"#,
        r"|(?P<ip>\b(?:\d{1,3}\.){3}\d{1,3}(?::\d{1,5})?\b)",
        // 访问日志:请求行开头的方法和路径,引号结束后的状态码,再后面的大小、来源页、UA、耗时
        r#"|"(?P<method>GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|CONNECT) (?P<path>[^\s"]+)"#,
        r#"|HTTP/[\d.]+" (?P<status>[1-5]\d\d)\b(?P<tail>(?: (?:\d+|-)\b)?(?: "[^"\n]*"){0,2}(?: [\d.]+\b)*)"#,
        r"|(?P<error>(?i:\b(?:error|errors|fail|failed|failure|fatal|denied|refused|emerg|alert|crit|critical|panic|exception)\b|timed out|could not)|失败|错误)",
        r"|(?P<warn>(?i:\b(?:warn|warning|deprecated)\b)|跳过)",
        r"|(?P<ok>(?i:\b(?:ok|done|success|successful|successfully|running|started)\b)|成功|完成)",
    ))
    .expect("高亮规则是常量,必须能编译")
});

/// 整段文本里要着色的区间(字节偏移),按位置排好、互不重叠
fn tokens(text: &str) -> Vec<(Range<usize>, Kind)> {
    let mut out = Vec::new();
    for caps in RULES.captures_iter(text) {
        // 一次匹配可能带几段(方法+路径、状态码+尾部),按它们在行里的先后依次放入
        let named = [
            ("step", Kind::Path),
            ("apt", Kind::Error),
            ("time", Kind::Time),
            ("url", Kind::Url),
            ("ip", Kind::Ip),
            ("method", Kind::Method),
            ("path", Kind::Path),
            ("status", Kind::Ok),
            ("tail", Kind::Time),
            ("error", Kind::Error),
            ("warn", Kind::Warn),
            ("ok", Kind::Ok),
        ];
        for (name, kind) in named {
            let Some(m) = caps.name(name).filter(|m| !m.is_empty()) else { continue };
            let kind = match (name, m.as_str().as_bytes()[0]) {
                ("status", b'5') => Kind::Error,
                ("status", b'4') => Kind::Warn,
                ("status", b'3') => Kind::Redirect,
                _ => kind,
            };
            out.push((m.range(), kind));
        }
    }
    out
}

fn style(k: Kind) -> HighlightStyle {
    let color = match k {
        Kind::Time => c::muted(),
        Kind::Path => c::text(),
        Kind::Url | Kind::Redirect | Kind::Ip => c::folder(),
        Kind::Method => c::accent(),
        Kind::Error => c::danger(),
        Kind::Warn => c::warn(),
        Kind::Ok => c::online(),
    };
    HighlightStyle { color: Some(color.into()), ..Default::default() }
}

fn plain() -> HighlightStyle {
    HighlightStyle { color: Some(c::secondary().into()), ..Default::default() }
}

#[derive(Default)]
pub struct LogHighlighter {
    toks: Vec<(Range<usize>, Kind)>,
}

impl InputHighlighter for LogHighlighter {
    fn language(&self) -> SharedString {
        "plaintext".into()
    }

    fn update(&mut self, _edit: Option<InputEdit>, text: &Rope, _folding: bool, _window: &mut Window, _cx: &mut Context<EditorState>) {
        self.toks = tokens(&text.to_string());
    }

    fn styles(&self, range: &Range<usize>, _resolver: &dyn HighlightStyleResolver) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut out = Vec::new();
        let mut at = range.start;
        // 区间有序,二分跳到可见范围
        let first = self.toks.partition_point(|(r, _)| r.end <= range.start);
        for (r, k) in self.toks[first..].iter().take_while(|(r, _)| r.start < range.end) {
            let (s, e) = (r.start.max(range.start), r.end.min(range.end));
            if s > at {
                out.push((at..s, plain()));
            }
            out.push((s..e, style(*k)));
            at = e;
        }
        if at < range.end {
            out.push((at..range.end, plain()));
        }
        out
    }

    fn fold_ranges(&self, _text: &Rope) -> Vec<FoldRange> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, tokens};

    fn kinds(t: &str) -> Vec<(&str, Kind)> {
        tokens(t).into_iter().map(|(r, k)| (&t[r], k)).collect()
    }

    #[::core::prelude::v1::test]
    fn access_log_line() {
        let l = r#"10.0.0.1 - - [04/Dec/2026:06:18:50 +0800] "GET /x HTTP/2.0" 502 12 "-" "curl/8" 0.004"#;
        assert_eq!(kinds(l), vec![("10.0.0.1", Kind::Ip), ("- - [04/Dec/2026:06:18:50 +0800]", Kind::Time), ("GET", Kind::Method), ("/x", Kind::Path), ("502", Kind::Error), (r#" 12 "-" "curl/8" 0.004"#, Kind::Time)]);
    }

    #[::core::prelude::v1::test]
    fn error_log_line_and_chinese() {
        let l = "2026/12/04 06:18:50 [warn] 235#235: client: 223.85.206.129";
        assert_eq!(kinds(l), vec![("2026/12/04 06:18:50", Kind::Time), ("warn", Kind::Warn), ("223.85.206.129", Kind::Ip)]);
        assert_eq!(kinds("备份失败"), vec![("失败", Kind::Error)]);
        assert_eq!(kinds("==> 安装依赖\nE: broken"), vec![("==> 安装依赖", Kind::Path), ("E:", Kind::Error)]);
    }
}

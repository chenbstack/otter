//! 轻量双语切换(简体中文 / English)。
//! 界面渲染时通过 `tr(zh, en)` 或 `is_en()` 取文案;切换语言后调用 `apply_language` 并 `cx.notify()` 即可即时生效。

use std::sync::atomic::{AtomicBool, Ordering};

static EN: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn is_en() -> bool {
    EN.load(Ordering::Relaxed)
}

#[inline]
pub fn set_en(en: bool) {
    EN.store(en, Ordering::Relaxed);
}

#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if is_en() { en } else { zh }
}

/// 应用语言偏好:0 = 简体中文, 1 = English, 2 = 跟随系统。
/// 环境变量 `OTTER_LANG` (`en` / `zh`) 优先于偏好设置,便于调试和截图。
pub fn apply_language(mode: u64) {
    if let Ok(v) = std::env::var("OTTER_LANG") {
        let v = v.trim().to_ascii_lowercase();
        if v == "en" || v.starts_with("en_") || v.starts_with("en-") {
            set_en(true);
            return;
        }
        if v == "zh" || v.starts_with("zh_") || v.starts_with("zh-") {
            set_en(false);
            return;
        }
    }
    let en = match mode {
        0 => false,
        1 => true,
        _ => system_is_en(),
    };
    set_en(en);
}

fn system_is_en() -> bool {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let v = val.trim().to_ascii_lowercase();
            if v.is_empty() || v == "c" || v == "posix" || v.starts_with("c.") {
                continue;
            }
            return !v.starts_with("zh");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines() {
                    let trimmed = line.trim().trim_matches(|c| c == '"' || c == ',' || c == '(' || c == ')');
                    if trimmed.is_empty() {
                        continue;
                    }
                    return !trimmed.to_ascii_lowercase().starts_with("zh");
                }
            }
        }
    }
    false
}

//! 终端外观偏好:主题(亮暗双色板)、字体、字号。全局状态 + 存进 settings 表,
//! `start_session` 和容器抽屉终端都从这里取配置;设置页改动或切换系统外观后对已打开的终端即时生效(`Home::apply_term_prefs`)。
//! 每套主题内置深色/亮色两套色板,跟随界面外观自动切换。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::ui::{MONO, TERM_FONT};

pub const KEY_THEME: &str = "term_theme";
pub const KEY_FONT: &str = "term_font";
pub const KEY_SIZE: &str = "term_font_size";

pub const SIZE_MIN: f32 = 10.0;
pub const SIZE_MAX: f32 = 24.0;

pub type Rgb = (u8, u8, u8);

pub struct Palette {
    pub fg: Rgb,
    /// 主题的原背景色。终端和设置页预览都不画它(背景透明,让窗口底色透出来),只交给色板
    pub bg: Rgb,
    pub cursor: Rgb,
    /// 0–7 普通,8–15 明亮
    pub ansi: [Rgb; 16],
}

pub struct Theme {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: Palette,
    pub light: Palette,
}

impl Theme {
    pub fn palette(&'static self) -> &'static Palette {
        if crate::ui::c::is_light() { &self.light } else { &self.dark }
    }
}

const fn h(v: u32) -> Rgb {
    ((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// 默认主题(没有保存过选择时用)
pub const DEFAULT_ID: &str = "tokyo-night";

pub static THEMES: [Theme; 9] = [
    Theme {
        id: "tokyo-night",
        name: "Tokyo",
        dark: Palette {
            fg: h(0xC0CAF5),
            bg: h(0x1A1B26),
            cursor: h(0xC0CAF5),
            ansi: [
                h(0x15161E), h(0xF7768E), h(0x9ECE6A), h(0xE0AF68), h(0x7AA2F7), h(0xBB9AF7), h(0x7DCFFF), h(0xA9B1D6),
                h(0x414868), h(0xF7768E), h(0x9ECE6A), h(0xE0AF68), h(0x7AA2F7), h(0xBB9AF7), h(0x7DCFFF), h(0xC0CAF5),
            ],
        },
        // Tokyo Night Day
        light: Palette {
            fg: h(0x3760BF),
            bg: h(0xE1E2E7),
            cursor: h(0x3760BF),
            ansi: [
                h(0x3760BF), h(0xF52A65), h(0x587539), h(0x8C6C3E), h(0x2E7DE9), h(0x9854F1), h(0x007197), h(0x6172B0),
                h(0x848CB5), h(0xF52A65), h(0x587539), h(0x8C6C3E), h(0x2E7DE9), h(0x9854F1), h(0x007197), h(0x3760BF),
            ],
        },
    },
    Theme {
        id: "one-dark",
        name: "One",
        dark: Palette {
            fg: h(0xABB2BF),
            bg: h(0x282C34),
            cursor: h(0x528BFF),
            ansi: [
                h(0x282C34), h(0xE06C75), h(0x98C379), h(0xE5C07B), h(0x61AFEF), h(0xC678DD), h(0x56B6C2), h(0xABB2BF),
                h(0x5C6370), h(0xE06C75), h(0x98C379), h(0xE5C07B), h(0x61AFEF), h(0xC678DD), h(0x56B6C2), h(0xFFFFFF),
            ],
        },
        // Atom One Light
        light: Palette {
            fg: h(0x383A42),
            bg: h(0xFAFAFA),
            cursor: h(0x526FFF),
            ansi: [
                h(0x383A42), h(0xE45649), h(0x50A14F), h(0xC18401), h(0x4078F2), h(0xA626A4), h(0x0184BC), h(0x696C77),
                h(0xA0A1A7), h(0xE45649), h(0x50A14F), h(0xC18401), h(0x4078F2), h(0xA626A4), h(0x0184BC), h(0x1E2025),
            ],
        },
    },
    Theme {
        id: "dracula",
        name: "Dracula",
        dark: Palette {
            fg: h(0xF8F8F2),
            bg: h(0x282A36),
            cursor: h(0xF8F8F2),
            ansi: [
                h(0x21222C), h(0xFF5555), h(0x50FA7B), h(0xF1FA8C), h(0xBD93F9), h(0xFF79C6), h(0x8BE9FD), h(0xF8F8F2),
                h(0x6272A4), h(0xFF6E6E), h(0x69FF94), h(0xFFFFA5), h(0xD6ACFF), h(0xFF92DF), h(0xA4FFFF), h(0xFFFFFF),
            ],
        },
        // Alucard (Dracula Light)
        light: Palette {
            fg: h(0x1F1F1F),
            bg: h(0xFFFBEB),
            cursor: h(0x644AC9),
            ansi: [
                h(0x1F1F1F), h(0xCB3A2A), h(0x14710A), h(0x846E15), h(0x644AC9), h(0xA3144D), h(0x036A96), h(0x6C664B),
                h(0x7C7458), h(0xD74C3D), h(0x198A0D), h(0x9E841A), h(0x785CE0), h(0xBF1E5D), h(0x047FB4), h(0x1F1F1F),
            ],
        },
    },
    Theme {
        id: "catppuccin-mocha",
        name: "Catppuccin",
        dark: Palette {
            fg: h(0xCDD6F4),
            bg: h(0x1E1E2E),
            cursor: h(0xF5E0DC),
            ansi: [
                h(0x45475A), h(0xF38BA8), h(0xA6E3A1), h(0xF9E2AF), h(0x89B4FA), h(0xF5C2E7), h(0x94E2D5), h(0xBAC2DE),
                h(0x585B70), h(0xF38BA8), h(0xA6E3A1), h(0xF9E2AF), h(0x89B4FA), h(0xF5C2E7), h(0x94E2D5), h(0xA6ADC8),
            ],
        },
        // Catppuccin Latte
        light: Palette {
            fg: h(0x4C4F69),
            bg: h(0xEFF1F5),
            cursor: h(0xDC8A78),
            ansi: [
                h(0x5C5F77), h(0xD20F39), h(0x40A02B), h(0xDF8E1D), h(0x1E66F5), h(0xEA76CB), h(0x179299), h(0x6C6F85),
                h(0x8C8FA1), h(0xD20F39), h(0x40A02B), h(0xDF8E1D), h(0x1E66F5), h(0x8839EF), h(0x179299), h(0x4C4F69),
            ],
        },
    },
    Theme {
        id: "gruvbox-dark",
        name: "Gruvbox",
        dark: Palette {
            fg: h(0xEBDBB2),
            bg: h(0x282828),
            cursor: h(0xEBDBB2),
            ansi: [
                h(0x282828), h(0xCC241D), h(0x98971A), h(0xD79921), h(0x458588), h(0xB16286), h(0x689D6A), h(0xA89984),
                h(0x928374), h(0xFB4934), h(0xB8BB26), h(0xFABD2F), h(0x83A598), h(0xD3869B), h(0x8EC07C), h(0xEBDBB2),
            ],
        },
        // Gruvbox Light
        light: Palette {
            fg: h(0x3C3836),
            bg: h(0xFBF1C7),
            cursor: h(0x3C3836),
            ansi: [
                h(0x3C3836), h(0xCC241D), h(0x79740E), h(0xB57614), h(0x076678), h(0x8F3F71), h(0x427B58), h(0x665C54),
                h(0x928374), h(0x9D0006), h(0x79740E), h(0xB57614), h(0x076678), h(0x8F3F71), h(0x427B58), h(0x282828),
            ],
        },
    },
    Theme {
        id: "nord",
        name: "Nord",
        dark: Palette {
            fg: h(0xD8DEE9),
            bg: h(0x2E3440),
            cursor: h(0xD8DEE9),
            ansi: [
                h(0x3B4252), h(0xBF616A), h(0xA3BE8C), h(0xEBCB8B), h(0x81A1C1), h(0xB48EAD), h(0x88C0D0), h(0xE5E9F0),
                h(0x4C566A), h(0xBF616A), h(0xA3BE8C), h(0xEBCB8B), h(0x81A1C1), h(0xB48EAD), h(0x8FBCBB), h(0xECEFF4),
            ],
        },
        // Nord Light (Snow Storm)
        light: Palette {
            fg: h(0x2E3440),
            bg: h(0xECEFF4),
            cursor: h(0x2E3440),
            ansi: [
                h(0x2E3440), h(0xB54753), h(0x528050), h(0xA67426), h(0x4F73A0), h(0x8D5E8B), h(0x2E7D96), h(0x4C566A),
                h(0x7B88A1), h(0xBF616A), h(0x5B8C59), h(0xB8822D), h(0x5E81AC), h(0x9A6E9E), h(0x3B8EA8), h(0x2E3440),
            ],
        },
    },
    Theme {
        id: "monokai",
        name: "Monokai",
        dark: Palette {
            fg: h(0xF8F8F2),
            bg: h(0x272822),
            cursor: h(0xF8F8F0),
            ansi: [
                h(0x272822), h(0xF92672), h(0xA6E22E), h(0xF4BF75), h(0x66D9EF), h(0xAE81FF), h(0xA1EFE4), h(0xF8F8F2),
                h(0x75715E), h(0xF92672), h(0xA6E22E), h(0xF4BF75), h(0x66D9EF), h(0xAE81FF), h(0xA1EFE4), h(0xF9F8F5),
            ],
        },
        // Monokai Light
        light: Palette {
            fg: h(0x272822),
            bg: h(0xFAFAFA),
            cursor: h(0x272822),
            ansi: [
                h(0x272822), h(0xD91E5B), h(0x558B00), h(0xB37400), h(0x007EA8), h(0x7B4CE2), h(0x008585), h(0x5E5D52),
                h(0x8E8B7A), h(0xE62263), h(0x629E00), h(0xC78200), h(0x008FBF), h(0x8959EE), h(0x009999), h(0x272822),
            ],
        },
    },
    Theme {
        id: "github-dark",
        name: "GitHub",
        dark: Palette {
            fg: h(0xC9D1D9),
            bg: h(0x0D1117),
            cursor: h(0x58A6FF),
            ansi: [
                h(0x484F58), h(0xFF7B72), h(0x3FB950), h(0xD29922), h(0x58A6FF), h(0xBC8CFF), h(0x39C5CF), h(0xB1BAC4),
                h(0x6E7681), h(0xFFA198), h(0x56D364), h(0xE3B341), h(0x79C0FF), h(0xD2A8FF), h(0x56D4DD), h(0xF0F6FC),
            ],
        },
        // GitHub Light
        light: Palette {
            fg: h(0x24292F),
            bg: h(0xFFFFFF),
            cursor: h(0x0969DA),
            ansi: [
                h(0x24292F), h(0xCF222E), h(0x116329), h(0x9A6700), h(0x0969DA), h(0x8250DF), h(0x1B7C83), h(0x57606A),
                h(0x6E7781), h(0xA40E26), h(0x1A7F37), h(0xB07800), h(0x218BFF), h(0xA475F9), h(0x3192AA), h(0x1F2328),
            ],
        },
    },
    Theme {
        id: "solarized-dark",
        name: "Solarized",
        dark: Palette {
            fg: h(0x839496),
            bg: h(0x002B36),
            cursor: h(0x93A1A1),
            ansi: [
                h(0x073642), h(0xDC322F), h(0x859900), h(0xB58900), h(0x268BD2), h(0xD33682), h(0x2AA198), h(0xEEE8D5),
                h(0x586E75), h(0xCB4B16), h(0x7C9A1A), h(0xC9A227), h(0x6C9FD4), h(0x6C71C4), h(0x93A1A1), h(0xFDF6E3),
            ],
        },
        // Solarized Light
        light: Palette {
            fg: h(0x586E75),
            bg: h(0xFDF6E3),
            cursor: h(0x586E75),
            ansi: [
                h(0x073642), h(0xDC322F), h(0x718500), h(0xB58900), h(0x268BD2), h(0xD33682), h(0x2AA198), h(0x657B83),
                h(0x93A1A1), h(0xCB4B16), h(0x718500), h(0xB58900), h(0x268BD2), h(0x6C71C4), h(0x2AA198), h(0x073642),
            ],
        },
    },
];

/// `usize::MAX` = 还没选过,用默认主题
static THEME: AtomicUsize = AtomicUsize::new(usize::MAX);
static SIZE: AtomicU32 = AtomicU32::new(0);
static FONT: Mutex<String> = Mutex::new(String::new());

pub fn current_theme() -> &'static Theme {
    match THEME.load(Ordering::Relaxed) {
        i if i < THEMES.len() => &THEMES[i],
        _ => THEMES.iter().find(|t| t.id == DEFAULT_ID).unwrap_or(&THEMES[0]),
    }
}

/// 当前主题在当前界面外观(深色 / 亮色)下对应的色板
pub fn current() -> &'static Palette {
    current_theme().palette()
}

pub fn current_id() -> &'static str {
    current_theme().id
}

pub fn set_theme(id: &str) {
    if let Some(i) = THEMES.iter().position(|t| t.id == id) {
        THEME.store(i, Ordering::Relaxed);
    }
}

/// 当前字号(未设置时取默认)
pub fn size() -> f32 {
    let b = SIZE.load(Ordering::Relaxed);
    if b == 0 { TERM_FONT } else { f32::from_bits(b) }
}

pub fn set_size(v: f32) {
    SIZE.store(v.clamp(SIZE_MIN, SIZE_MAX).round().to_bits(), Ordering::Relaxed);
}

/// 用户选的字体名;空串 = 各平台默认等宽字体
pub fn font_choice() -> String {
    FONT.lock().map(|f| f.clone()).unwrap_or_default()
}

/// 实际使用的字体名
pub fn font() -> String {
    let f = font_choice();
    if f.is_empty() { MONO.to_string() } else { f }
}

pub fn set_font(name: &str) {
    if let Ok(mut f) = FONT.lock() {
        *f = name.to_string();
    }
}

/// 启动时按记住的设置恢复
pub fn restore(st: &crate::store::Store) {
    if let Some(id) = st.get_setting(KEY_THEME) {
        set_theme(&id);
    }
    if let Some(v) = st.get_setting(KEY_SIZE).and_then(|v| v.parse::<f32>().ok()) {
        set_size(v);
    }
    if let Some(f) = st.get_setting(KEY_FONT) {
        set_font(&f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_unique_and_default_is_tokyo_night() {
        for (i, a) in THEMES.iter().enumerate() {
            assert!(THEMES.iter().skip(i + 1).all(|b| b.id != a.id));
        }
        assert_eq!(THEMES[0].id, DEFAULT_ID);
        assert_eq!(current_id(), DEFAULT_ID);
    }

    #[test]
    fn size_is_clamped_and_unknown_theme_ignored() {
        set_size(99.0);
        assert_eq!(size(), SIZE_MAX);
        set_size(1.0);
        assert_eq!(size(), SIZE_MIN);
        let before = current_id();
        set_theme("nope");
        assert_eq!(current_id(), before);
        set_size(TERM_FONT);
    }
}

//! 编辑反向代理路径窗口的「缓存」标签:缓存时长、浏览器缓存、忽略的响应头都拆成选项,
//! 不让用户手写 `200 304 301 302 3d` 这样的长文本。表单里存选项,保存时 `read` 合成 `web::ProxyCache`,
//! 打开时 `from` 把已有设置拆回选项(认不出的状态码、响应头原样保留)。

use super::*;
use crate::i18n::{is_en, tr};

/// 时长单位: nginx 后缀
const UNIT_SUFFIX: [&str; 4] = ["s", "m", "h", "d"];

fn unit_label(i: usize) -> &'static str {
    match i {
        0 => tr("秒", "Sec"),
        1 => tr("分钟", "Min"),
        2 => tr("小时", "Hr"),
        _ => tr("天", "Day"),
    }
}

/// 缓存表单,参照 1Panel:服务器缓存(启用/停用 + 时间)和浏览器缓存(不修改/启用/停用 + 时间)分开控制。
/// 状态码、缓存键、忽略的响应头不让用户配置:新建用默认(200 301 302 304、默认键、忽略 Set-Cookie 等头),
/// 手改配置里已有的值(多条时长规则、别的状态码、别的头)原样保留。
pub(super) struct CacheForm {
    num: Entity<InputState>,
    unit: u8,
    /// 第一条规则的状态码(原样保留)
    codes: String,
    /// 第一条之后的规则(原样保留)
    rest: Vec<(String, String)>,
    key: Option<String>,
    ignore: Vec<String>,
    /// 浏览器缓存:0 不修改(默认)、1 启用、2 停用
    b_mode: u8,
    b_num: Entity<InputState>,
    b_unit: u8,
}

/// `3d` → (3, 天);周、月、年折成天,没有后缀按秒,`max` 折成 365 天
fn split_dur(t: &str) -> (String, u8) {
    let (n, suffix) = match t.char_indices().last() {
        Some((i, ch)) if ch.is_ascii_alphabetic() => (&t[..i], &t[i..]),
        _ => (t, "s"),
    };
    let n: u64 = if t == "max" { 365 } else { n.parse().unwrap_or(10) };
    let (n, suffix) = match suffix {
        "w" => (n * 7, "d"),
        "M" => (n * 30, "d"),
        "y" => (n * 365, "d"),
        _ if t == "max" => (n, "d"),
        s => (n, s),
    };
    let unit = UNIT_SUFFIX.iter().position(|u| *u == suffix).unwrap_or(1) as u8;
    (n.to_string(), unit)
}

fn dur_text(num: &str, unit: u8) -> Result<String, String> {
    let n: u32 = num.trim().parse().map_err(|_| tr("缓存时长要填正整数", "Cache duration must be a positive integer").to_string())?;
    if n == 0 {
        return Err(tr("缓存时长要大于 0", "Cache duration must be greater than 0").into());
    }
    Ok(format!("{n}{}", UNIT_SUFFIX[unit.min(3) as usize]))
}

impl CacheForm {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Home>) -> CacheForm {
        CacheForm {
            num: mk_in(tr("数字", "Number"), "10", window, cx),
            unit: 1,
            codes: "200 301 302 304".into(),
            rest: Vec::new(),
            key: None,
            ignore: ["Set-Cookie", "Cache-Control", "expires"].map(String::from).to_vec(),
            b_mode: 0,
            b_num: mk_in(tr("数字", "Number"), "7", window, cx),
            b_unit: 3,
        }
    }

    /// 服务器缓存的已有设置
    pub(super) fn from(c: &web::ProxyCache, window: &mut Window, cx: &mut Context<Home>) -> CacheForm {
        let mut f = CacheForm::new(window, cx);
        if let Some((codes, t)) = c.valid.first() {
            let (n, unit) = split_dur(t);
            f.codes = codes.clone();
            f.num = mk_in(tr("数字", "Number"), &n, window, cx);
            f.unit = unit;
        }
        f.rest = c.valid.iter().skip(1).cloned().collect();
        f.key = c.key.clone();
        f.ignore = c.ignore.clone();
        f
    }

    /// 浏览器缓存的已有设置
    pub(super) fn set_browser(&mut self, b: &web::BrowserCache, window: &mut Window, cx: &mut Context<Home>) {
        match b {
            web::BrowserCache::Keep => self.b_mode = 0,
            web::BrowserCache::Off => self.b_mode = 2,
            web::BrowserCache::For(t) => {
                let (n, unit) = split_dur(t);
                self.b_mode = 1;
                self.b_num = mk_in(tr("数字", "Number"), &n, window, cx);
                self.b_unit = unit;
            }
        }
    }

    pub(super) fn duplicate(&self, window: &mut Window, cx: &mut Context<Home>) -> CacheForm {
        CacheForm {
            num: mk_in(tr("数字", "Number"), &val(&self.num, cx), window, cx),
            unit: self.unit,
            codes: self.codes.clone(),
            rest: self.rest.clone(),
            key: self.key.clone(),
            ignore: self.ignore.clone(),
            b_mode: self.b_mode,
            b_num: mk_in(tr("数字", "Number"), &val(&self.b_num, cx), window, cx),
            b_unit: self.b_unit,
        }
    }

    /// 列表里「选项」列的简写,如 `缓存 10分钟`、`浏览器 7天`
    pub(super) fn summary(&self, server: bool, cx: &App) -> Vec<String> {
        let mut v = Vec::new();
        if server {
            let n = val(&self.num, cx);
            let u = self.unit.min(3) as usize;
            v.push(if is_en() { format!("Cache {n}{}", UNIT_SUFFIX[u]) } else { format!("缓存 {n}{}", unit_label(u)) });
        }
        match self.b_mode {
            1 => {
                let n = val(&self.b_num, cx);
                let u = self.b_unit.min(3) as usize;
                v.push(if is_en() { format!("Browser {n}{}", UNIT_SUFFIX[u]) } else { format!("浏览器 {n}{}", unit_label(u)) });
            }
            2 => v.push(tr("浏览器不缓存", "No browser cache").into()),
            _ => {}
        }
        v
    }

    pub(super) fn read(&self, cx: &App) -> Result<web::ProxyCache, String> {
        let mut valid = vec![(self.codes.clone(), dur_text(&val(&self.num, cx), self.unit).map_err(|e| if is_en() { format!("Server: {e}") } else { format!("服务器{e}") })?)];
        valid.extend(self.rest.iter().cloned());
        Ok(web::ProxyCache { valid, key: self.key.clone(), ignore: self.ignore.clone() })
    }

    pub(super) fn read_browser(&self, cx: &App) -> Result<web::BrowserCache, String> {
        Ok(match self.b_mode {
            1 => web::BrowserCache::For(dur_text(&val(&self.b_num, cx), self.b_unit).map_err(|e| if is_en() { format!("Browser: {e}") } else { format!("浏览器{e}") })?),
            2 => web::BrowserCache::Off,
            _ => web::BrowserCache::Keep,
        })
    }
}

/// 一块设置:标题和说明在左,选择在右;选中需要填写的项时,下面多一行「时间 + 单位」
fn card(title: &'static str, hint: &'static str, choice: Div, detail: Option<Div>) -> Div {
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .min_h(px(56.0))
        .px(px(14.0))
        .py(px(8.0))
        .child(div().flex_1().min_w_0().flex().flex_col().child(div().text_size(px(t::TYPE_CONTROL)).font_weight(FontWeight::MEDIUM).child(title)).child(div().text_size(px(t::TYPE_MICRO)).text_color(c::ghost()).child(hint)))
        .child(choice);
    div().flex_shrink_0().flex().flex_col().rounded(px(t::RADIUS_MD)).border_1().border_color(c::field_border()).child(head).children(detail.map(|d| div().border_t_1().border_color(c::line()).px(px(14.0)).py(px(10.0)).child(d)))
}

impl Home {
    fn pc(&mut self) -> Option<&mut CacheForm> {
        self.ed_loc().map(|l| &mut l.pc)
    }

    /// 单选一排(启用/停用 之类),高度和其他选项按钮一致
    fn seg(&self, id: &'static str, labels: &[&'static str], cur: usize, set: impl Fn(&mut Home, usize) + Clone + 'static, cx: &mut Context<Self>) -> Div {
        let mut row = div().flex().flex_row().gap(px(4.0));
        for (k, label) in labels.iter().enumerate() {
            let set = set.clone();
            row = row.child(opt_chip((id, k), *label, cur == k).on_click(cx.listener(move |this, _, _, cx| {
                set(this, k);
                cx.notify();
            })));
        }
        row
    }

    /// 「时间 + 单位」一行;输入框和选项按钮统一 28 高
    fn dur_row(&self, num: &Entity<InputState>, id: &'static str, unit: u8, set: impl Fn(&mut CacheForm, u8) + Clone + 'static, cx: &mut Context<Self>) -> Div {
        let labels = [unit_label(0), unit_label(1), unit_label(2), unit_label(3)];
        let units = self.seg(id, &labels, unit as usize, move |this, k| {
            if let Some(p) = this.pc() {
                set(p, k as u8);
            }
        }, cx);
        div().flex().flex_row().items_center().gap(px(10.0)).child(div().w(px(70.0)).child(crate::ui::text_field(num))).child(units)
    }

    /// 「缓存」标签的内容:服务器缓存、浏览器缓存,两块分开控制
    pub(super) fn loc_cache_fields(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(sd) = self.sd() else { return Vec::new() };
        let Some(Draft::Loc(l)) = sd.ed.as_ref().map(|e| &e.draft) else { return Vec::new() };
        let p = &l.pc;

        let srv_choice = self.seg("web-sd-pc-srv", &[tr("启用", "Enable"), tr("停用", "Disable")], if l.cache { 0 } else { 1 }, |this, k| {
            if let Some(l) = this.ed_loc() {
                l.cache = k == 0;
            }
        }, cx);
        let srv_detail = l.cache.then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(div().w(px(84.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("缓存时间", "Cache TTL")))
                .child(self.dur_row(&p.num, "web-sd-pc-unit", p.unit, |p, u| p.unit = u, cx))
        });
        let server = card(
            tr("服务器缓存", "Server Cache"),
            tr("相同请求在到期前直接返回服务器上的缓存,不再请求后端;缓存区在 /var/cache,站点共用一块,最多 1g", "Serve identical requests directly from server cache before expiry without hitting the backend; shared cache zone in /var/cache up to 1g"),
            srv_choice,
            srv_detail,
        );

        let b_choice = self.seg("web-sd-pc-exp", &[tr("不修改", "Keep"), tr("启用", "Enable"), tr("停用", "Disable")], p.b_mode as usize, |this, k| {
            if let Some(p) = this.pc() {
                p.b_mode = k as u8;
            }
        }, cx);
        let b_detail = (p.b_mode == 1).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(div().w(px(84.0)).text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("缓存时间", "Cache TTL")))
                .child(self.dur_row(&p.b_num, "web-sd-pc-eunit", p.b_unit, |p, u| p.b_unit = u, cx))
        });
        let hint = match p.b_mode {
            1 => tr("让浏览器缓存这么久(响应头 expires),期间不再发请求", "Cache in the browser for this duration (expires header) without re-requesting"),
            2 => tr("让浏览器不缓存(expires -1),每次都重新请求", "Disable browser caching (expires -1) so every request hits the server"),
            _ => tr("不修改后端返回的缓存响应头", "Keep cache headers returned by the backend unchanged"),
        };
        let browser = card(tr("浏览器缓存", "Browser Cache"), hint, b_choice, b_detail);
        vec![server.into_any_element(), browser.into_any_element()]
    }
}

#[cfg(test)]
mod dur_tests {
    use super::{dur_text, split_dur};

    #[test]
    fn durations_split_and_join() {
        assert_eq!(split_dur("3d").1, 3);
        assert_eq!(split_dur("10m").0, "10");
        assert_eq!(split_dur("90").1, 0);
        assert_eq!(split_dur("2w").0, "14");
        assert_eq!(split_dur("max").0, "365");
        assert_eq!(dur_text("3", 3).unwrap(), "3d");
        assert!(dur_text("0", 1).is_err());
        assert!(dur_text("x", 1).is_err());
    }
}

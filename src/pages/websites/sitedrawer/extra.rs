//! 站点抽屉里后加的高级项:压缩、访问控制、响应头、日志、错误页、真实 IP、重写规则(「高级」菜单),
//! 静态站点的首页/缓存/防盗链(「站点内容」菜单),流量限制(「流量限制」菜单)。
//! 枚举和列表直接存在 `Extra.a`(一份 `web::Advanced`),文本框是 `Entity`,保存时 `fill` 合并回 `Advanced`。

use super::*;
use crate::i18n::{is_en, tr};

pub(super) struct Extra {
    pub a: web::Advanced,
    gz_level: Entity<InputState>,
    gz_types: Entity<InputState>,
    realm: Entity<InputState>,
    idx: Entity<InputState>,
    cache_exts: Entity<InputState>,
    cache_time: Entity<InputState>,
    hot_exts: Entity<InputState>,
    cbt: Entity<InputState>,
    cht: Entity<InputState>,
    ka: Entity<InputState>,
    lim_rate: Entity<InputState>,
    lim_burst: Entity<InputState>,
    lim_conn: Entity<InputState>,
    lim_speed: Entity<InputState>,
    lim_after: Entity<InputState>,
    ip_list: Entity<TextareaState>,
    real_ip: Entity<TextareaState>,
    hot_allow: Entity<TextareaState>,
    exempt: Entity<TextareaState>,
}

/// 编辑窗口的草稿(响应头 / 错误页 / 重写规则 / 认证用户):两个输入框 + 一个选项
pub(super) struct KvForm {
    a: Entity<InputState>,
    b: Entity<InputState>,
    sel: usize,
}

fn mk_area(lines: &[String], window: &mut Window, cx: &mut Context<Home>) -> Entity<TextareaState> {
    let e = cx.new(|cx| TextareaState::new(window, cx).rows(4));
    if !lines.is_empty() {
        let text = lines.join("\n");
        e.update(cx, |s, cx| s.set_value(text.as_str(), window, cx));
    }
    cx.observe(&e, |_, _, cx| cx.notify()).detach();
    e
}

fn lines_of(e: &Entity<TextareaState>, cx: &App) -> Vec<String> {
    e.read(cx).value().split(|c: char| c.is_whitespace() || c == ',').filter(|x| !x.is_empty()).map(str::to_string).collect()
}

fn num_text<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

impl Extra {
    pub(super) fn new(adv: &web::Advanced, window: &mut Window, cx: &mut Context<Home>) -> Extra {
        let l = &adv.limits;
        Extra {
            a: adv.clone(),
            gz_level: mk_in(tr("默认 6", "Default 6"), &num_text(adv.gzip_level), window, cx),
            gz_types: mk_in(tr("留空用常见文本类型", "Leave empty for common text types"), adv.gzip_types.as_deref().unwrap_or(""), window, cx),
            realm: mk_in(tr("如 Private area", "e.g. Private area"), adv.auth.as_ref().map(|a| a.realm.as_str()).unwrap_or("Restricted"), window, cx),
            idx: mk_in("index.html index.htm", adv.index_files.as_deref().unwrap_or(""), window, cx),
            cache_exts: mk_in("js css png jpg", adv.cache_exts.as_deref().unwrap_or(""), window, cx),
            cache_time: mk_in("30d", adv.cache_time.as_deref().unwrap_or(""), window, cx),
            cbt: mk_in(tr("沿用全局(60)", "Global default (60)"), &num_text(adv.client_body_timeout), window, cx),
            cht: mk_in(tr("沿用全局(60)", "Global default (60)"), &num_text(adv.client_header_timeout), window, cx),
            ka: mk_in(tr("沿用全局(65)", "Global default (65)"), &num_text(adv.keepalive), window, cx),
            hot_exts: mk_in("jpg png gif webp", adv.hotlink_exts.as_deref().unwrap_or(""), window, cx),
            lim_rate: mk_in(tr("不限制", "Unlimited"), &num_text(l.req_rate), window, cx),
            lim_burst: mk_in("0", &if l.req_rate.is_some() { l.burst.to_string() } else { String::new() }, window, cx),
            lim_conn: mk_in(tr("不限制", "Unlimited"), &num_text(l.conn), window, cx),
            lim_speed: mk_in(tr("不限速,如 512k", "Unlimited, e.g. 512k"), l.speed.as_deref().unwrap_or(""), window, cx),
            lim_after: mk_in(tr("如 1m", "e.g. 1m"), l.speed_after.as_deref().unwrap_or(""), window, cx),
            ip_list: mk_area(&adv.ip_list, window, cx),
            real_ip: mk_area(&adv.real_ip, window, cx),
            hot_allow: mk_area(&adv.hotlink_allow, window, cx),
            exempt: mk_area(&l.exempt, window, cx),
        }
    }

    /// 把输入框里的值合并进 `adv`(其余字段已经在 `self.a`)
    pub(super) fn fill(&self, base: web::Advanced, is_static: bool, is_proxy: bool, cx: &App) -> Result<web::Advanced, String> {
        let mut a = web::Advanced { gzip: self.a.gzip, ip_mode: self.a.ip_mode, auth: self.a.auth.clone(), headers: self.a.headers.clone(), log_off: self.a.log_off, error_level: self.a.error_level.clone(), err_pages: self.a.err_pages.clone(), real_ip_header: self.a.real_ip_header.clone(), rewrites: self.a.rewrites.clone(), hotlink_none: self.a.hotlink_none, proxy_buffering: self.a.proxy_buffering, ..base };
        let some = |e: &Entity<InputState>| Some(val(e, cx)).filter(|v| !v.is_empty());
        a.gzip_level = opt_num(&self.gz_level, tr("压缩级别", "Compression level"), cx)?.map(|v| v.min(255) as u8);
        a.gzip_types = some(&self.gz_types);
        a.ip_list = if a.ip_mode != 0 { lines_of(&self.ip_list, cx) } else { Vec::new() };
        if let Some(au) = &mut a.auth {
            au.realm = val(&self.realm, cx);
        }
        a.client_body_timeout = opt_num(&self.cbt, tr("读请求体超时", "Client body timeout"), cx)?;
        a.client_header_timeout = opt_num(&self.cht, tr("读请求头超时", "Client header timeout"), cx)?;
        a.keepalive = opt_num(&self.ka, tr("keep-alive 超时", "Keep-alive timeout"), cx)?;
        a.real_ip = lines_of(&self.real_ip, cx);
        if a.real_ip.is_empty() {
            a.real_ip_header = None;
        }
        if is_static {
            a.index_files = some(&self.idx);
            a.cache_exts = some(&self.cache_exts);
            a.cache_time = some(&self.cache_time);
            a.hotlink_exts = some(&self.hot_exts);
            a.hotlink_allow = if a.hotlink_exts.is_some() { lines_of(&self.hot_allow, cx) } else { Vec::new() };
            a.hotlink_none = a.hotlink_exts.is_some() && a.hotlink_none;
        } else {
            a.hotlink_none = false;
        }
        let l = &self.a.limits;
        a.limits = web::Limits {
            req_rate: opt_num(&self.lim_rate, tr("请求速率", "Request rate"), cx)?,
            req_min: l.req_min,
            burst: opt_num(&self.lim_burst, tr("突发", "Burst"), cx)?.unwrap_or(0),
            nodelay: l.nodelay,
            conn: opt_num(&self.lim_conn, tr("并发连接数", "Concurrent connections"), cx)?,
            speed: some(&self.lim_speed),
            speed_after: some(&self.lim_speed).and(some(&self.lim_after)),
            exempt: lines_of(&self.exempt, cx),
        };
        if a.limits.req_rate.is_none() {
            a.limits.burst = 0;
            a.limits.nodelay = false;
        }
        Ok(a)
    }
}

pub(super) fn dialog_title(kind: EdKind, new: bool) -> (&'static str, &'static str) {
    match kind {
        EdKind::Header => (if new { tr("添加响应头", "Add Response Header") } else { tr("编辑响应头", "Edit Response Header") }, tr("给每个响应加上这个头(always:错误响应也带)", "Add this header to every response (always: include on error responses)")),
        EdKind::ErrPage => (if new { tr("添加错误页", "Add Error Page") } else { tr("编辑错误页", "Edit Error Page") }, tr("出现这个状态码时,改为显示另一个页面", "Show another page when this status code occurs")),
        EdKind::Rewrite => (if new { tr("添加重写规则", "Add Rewrite Rule") } else { tr("编辑重写规则", "Edit Rewrite Rule") }, tr("按正则改写请求路径,在匹配 location 之前执行", "Rewrite request path by regex before matching locations")),
        _ => (if new { tr("添加认证用户", "Add Auth User") } else { tr("编辑认证用户", "Edit Auth User") }, tr("访问站点要输入用户名和密码", "Require username and password to access this site")),
    }
}

/// 打开编辑窗口前造草稿
pub(super) fn open_draft(sd: &SiteDrawer, kind: EdKind, slot: Option<usize>, window: &mut Window, cx: &mut Context<Home>) -> Option<Draft> {
    let a = &sd.x.a;
    let (x, y, sel): (String, String, usize) = match (kind, slot) {
        (EdKind::Header, Some(i)) => a.headers.get(i).map(|(n, v)| (n.clone(), v.clone(), 0))?,
        (EdKind::Header, None) => (String::new(), String::new(), 0),
        (EdKind::ErrPage, Some(i)) => a.err_pages.get(i).map(|(c, t)| (c.to_string(), t.clone(), 0))?,
        (EdKind::ErrPage, None) => ("404".into(), "/404.html".into(), 0),
        (EdKind::Rewrite, Some(i)) => a.rewrites.get(i).map(|r| (r.regex.clone(), r.to.clone(), web::REWRITE_FLAGS.iter().position(|(f, _)| *f == r.flag).unwrap_or(0)))?,
        (EdKind::Rewrite, None) => (String::new(), String::new(), 3),
        (EdKind::User, Some(i)) => a.auth.as_ref()?.users.get(i).map(|u| (u.name.clone(), String::new(), 0))?,
        (EdKind::User, None) => (String::new(), String::new(), 0),
        _ => return None,
    };
    let (pa, pb) = match kind {
        EdKind::Header => (tr("如 X-Frame-Options", "e.g. X-Frame-Options"), tr("如 SAMEORIGIN", "e.g. SAMEORIGIN")),
        EdKind::ErrPage => (tr("状态码,如 404", "Status code, e.g. 404"), tr("/404.html 或 https://…", "/404.html or https://...")),
        EdKind::Rewrite => (tr("如 ^/old/(.*)$", "e.g. ^/old/(.*)$"), tr("如 /new/$1", "e.g. /new/$1")),
        _ => (tr("用户名", "Username"), if slot.is_some() { tr("留空表示不改密码", "Leave empty to keep password") } else { tr("至少 6 位", "At least 6 characters") }),
    };
    Some(Draft::Kv(KvForm { a: mk_in(pa, &x, window, cx), b: mk_in(pb, &y, window, cx), sel }))
}

/// 窗口里的表单(方案 B:标签在上)
pub(super) fn dialog_body(kind: EdKind, f: &KvForm, _window: &Window, cx: &mut Context<Home>) -> Div {
    use crate::ui::form_field as ff;
    let body = div().flex().flex_col().gap(px(20.0));
    match kind {
        EdKind::Header => body.child(ff(tr("名称", "Name")).required().hint(tr("字母、数字和 -", "Letters, digits, and -")).child(crate::ui::text_field(&f.a).mono(true))).child(ff(tr("值", "Value")).required().hint(tr("不能含引号和 $", "Cannot contain quotes or $")).child(crate::ui::text_field(&f.b))),
        EdKind::ErrPage => body
            .child(ff(tr("状态码", "Status Code")).required().hint("400–599").child(div().w(px(160.0)).child(crate::ui::text_field(&f.a))))
            .child(ff(tr("页面", "Page")).required().hint(tr("站内路径(以 / 开头,站点能访问到)或完整 URL(302 跳转)", "Site path (starting with /, accessible by the site) or full URL (302 redirect)")).child(crate::ui::text_field(&f.b).mono(true))),
        EdKind::Rewrite => {
            let sel = f.sel;
            let info = [
                (IconName::Route, tr("改写后重新匹配路径", "Re-match locations after rewriting")),
                (IconName::CornerDownRight, tr("改写后在当前路径里处理", "Process in current location after rewriting")),
                (IconName::Redo, tr("让浏览器临时跳到新地址", "Temporarily redirect browser to new URL")),
                (IconName::ArrowBigRight, tr("让浏览器永久跳到新地址", "Permanently redirect browser to new URL")),
            ];
            let card = |k: usize, cx: &mut Context<Home>| {
                crate::ui::option_card(("web-sd-ed-rwf", k), info[k].0, web::REWRITE_FLAGS[k].1, info[k].1, sel == k).on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(f) = this.ed_kv() {
                        f.sel = k;
                    }
                    cx.notify();
                }))
            };
            let flags = div().flex().flex_col().gap(px(10.0)).child(crate::ui::option_cards([card(0, cx), card(1, cx)])).child(crate::ui::option_cards([card(2, cx), card(3, cx)]));
            body.child(ff(tr("匹配", "Match")).note(tr("正则", "Regex")).required().hint(tr("对请求路径匹配", "Matched against the request path")).child(crate::ui::text_field(&f.a).mono(true)))
                .child(ff(tr("改写成", "Rewrite To")).required().hint(tr("可用 $1 引用括号里匹配到的内容", "Use $1 to reference captured groups")).child(crate::ui::text_field(&f.b).mono(true)))
                .child(ff(tr("处理方式", "Flag")).child(flags))
        }
        _ => body.child(ff(tr("用户名", "Username")).required().hint(tr("字母、数字和 . _ @ -", "Letters, digits, and . _ @ -")).child(crate::ui::text_field(&f.a))).child(ff(tr("密码", "Password")).child(crate::ui::text_field(&f.b))),
    }
}

/// 检查草稿;通过就写回列表
pub(super) fn commit(sd: &mut SiteDrawer, kind: EdKind, slot: Option<usize>, f: &KvForm, cx: &App) -> Result<(), String> {
    let (x, y) = (val(&f.a, cx), val(&f.b, cx));
    let a = &mut sd.x.a;
    fn put<T>(v: &mut Vec<T>, slot: Option<usize>, item: T) {
        match slot {
            Some(i) if i < v.len() => v[i] = item,
            _ => v.push(item),
        }
    }
    match kind {
        EdKind::Header => {
            if x.is_empty() || y.is_empty() {
                return Err(tr("名称和值都不能为空", "Name and value cannot be empty").into());
            }
            put(&mut a.headers, slot, (x, y));
        }
        EdKind::ErrPage => {
            let c: u16 = x.parse().map_err(|_| tr("状态码要填 400–599 的数字", "Status code must be a number between 400 and 599").to_string())?;
            if y.is_empty() {
                return Err(tr("页面不能为空", "Page cannot be empty").into());
            }
            if a.err_pages.iter().enumerate().any(|(i, (k, _))| *k == c && Some(i) != slot) {
                return Err(if is_en() { format!("Status code {c} already has an error page") } else { format!("状态码 {c} 已经有错误页了") });
            }
            put(&mut a.err_pages, slot, (c, y));
        }
        EdKind::Rewrite => {
            if x.is_empty() || y.is_empty() {
                return Err(tr("匹配和改写目标都不能为空", "Match pattern and target cannot be empty").into());
            }
            put(&mut a.rewrites, slot, web::Rewrite { regex: x, to: y, flag: web::REWRITE_FLAGS[f.sel.min(3)].0.to_string() });
        }
        _ => {
            if !web::valid_user(&x) {
                return Err(tr("用户名只能用字母、数字和 . _ @ -", "Username may only contain letters, digits, and . _ @ -").into());
            }
            let au = a.auth.get_or_insert_with(|| web::BasicAuth { realm: "Restricted".into(), users: Vec::new() });
            if au.users.iter().enumerate().any(|(i, u)| u.name == x && Some(i) != slot) {
                return Err(if is_en() { format!("User {x} already exists") } else { format!("用户 {x} 已经存在") });
            }
            let old = slot.and_then(|i| au.users.get(i)).and_then(|u| u.pass.clone());
            if slot.is_none() && y.len() < 6 {
                return Err(tr("新用户的密码至少 6 位", "Password for a new user must be at least 6 characters").into());
            }
            if !y.is_empty() && y.len() < 6 {
                return Err(tr("密码至少 6 位", "Password must be at least 6 characters").into());
            }
            put(&mut au.users, slot, web::AuthUser { name: x, pass: if y.is_empty() { old } else { Some(y) } });
        }
    }
    Ok(())
}

fn block() -> Div {
    div().flex_shrink_0().flex().flex_col().gap(px(12.0)).pt(px(16.0)).border_t_1().border_color(c::line())
}

fn st(s: impl Into<SharedString>) -> Div {
    div().min_w_0().truncate().text_size(px(t::TYPE_CONTROL)).child(s.into())
}

impl Home {
    pub(super) fn ed_kv(&mut self) -> Option<&mut KvForm> {
        match &mut self.sdm()?.ed.as_mut()?.draft {
            Draft::Kv(f) => Some(f),
            _ => None,
        }
    }

    fn xm(&mut self) -> Option<&mut web::Advanced> {
        self.sdm().map(|sd| &mut sd.x.a)
    }

    /// 一排单选 chip:`set` 写回 `Extra.a`
    fn x_chips(&self, id: &'static str, opts: &[&str], cur: usize, set: fn(&mut web::Advanced, usize), cx: &mut Context<Self>) -> Div {
        div().flex().flex_row().flex_wrap().gap(px(4.0)).children(opts.iter().enumerate().map(|(k, label)| {
            opt_chip((id, k), label.to_string(), cur == k).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(a) = this.xm() {
                    set(a, k);
                }
                cx.notify();
            }))
        }))
    }

    /// 一个简单的列表表格:每行 `[列1, 列2, 列3]`,点击行编辑,右侧编辑/删除
    #[allow(clippy::too_many_arguments)]
    fn x_table(&self, id: &'static str, cols: [(&'static str, Option<f32>); 3], rows: Vec<[String; 3]>, kind: EdKind, add: &'static str, remove: fn(&mut web::Advanced, usize), cx: &mut Context<Self>) -> Div {
        let colw = |d: Div, w: Option<f32>| match w {
            Some(w) => d.w(px(w)).flex_none(),
            None => d.flex_1(),
        };
        let header = div().child(colw(head(cols[0].0), cols[0].1)).child(colw(head(cols[1].0), cols[1].1)).child(colw(head(cols[2].0), cols[2].1)).child(div().w(px(COL_ACT)));
        let mut out = Vec::new();
        for (i, r) in rows.into_iter().enumerate() {
            let act = act_box(id, i)
                .w(px(COL_ACT))
                .child(tip(icon_btn((id, i * 2), IconName::Pencil, c::secondary()).on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(kind, Some(i), window, cx))), tr("编辑", "Edit")))
                .child(tip(
                    icon_btn((id, i * 2 + 1), IconName::Trash, c::danger()).on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(a) = this.xm() {
                            remove(a, i);
                        }
                        cx.notify();
                    })),
                    tr("删除", "Delete"),
                ));
            let mut rw = row((id, 1000 + i)).cursor_pointer().on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(kind, Some(i), window, cx)));
            for (k, v) in r.into_iter().enumerate() {
                rw = rw.child(colw(st(v).font_family(MONO), cols[k].1));
            }
            out.push(rw.child(act));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(table_flow(header, out, true))
            .child(add_btn(id, add).on_click(cx.listener(move |this, _, window, cx| this.web_sd_edit(kind, None, window, cx))))
    }

    fn x_toggle(&self, id: &'static str, label: &'static str, hint: &'static str, on: bool, set: fn(&mut web::Advanced, bool), cx: &mut Context<Self>) -> Stateful<Div> {
        toggle(id, label, hint, on).on_click(cx.listener(move |this, _, _, cx| {
            if let Some(a) = this.xm() {
                set(a, !on);
            }
            cx.notify();
        }))
    }

    // ---------------------------------------------------------------- 高级(扩充)

    pub(super) fn sd_advanced_more(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(sd) = self.sd() else { return Vec::new() };
        let x = &sd.x;
        let a = x.a.clone();
        let mut out: Vec<AnyElement> = Vec::new();

        // 客户端超时
        out.push(
            block()
                .child(section(tr("客户端超时", "Client Timeouts"), tr("慢速或掉线的客户端占着连接时,多久后放弃(秒);留空沿用全局设置", "How long (seconds) before dropping slow or stalled client connections; leave empty to use global defaults")))
                .child(field(tr("读请求头超时", "Client Header Timeout"), tr("客户端发完请求头的最长时间", "Max time for client to finish sending request headers"), &x.cht))
                .child(field(tr("读请求体超时", "Client Body Timeout"), tr("客户端上传请求体时两次读取之间的最长间隔;大文件上传慢的可以调大", "Max interval between reads while receiving request body; increase for slow large uploads"), &x.cbt))
                .child(field(tr("keep-alive 超时", "Keep-Alive Timeout"), tr("空闲连接保持多久;填 0 之外的整数", "How long to keep idle connections open; enter a non-zero integer"), &x.ka))
                .into_any_element(),
        );

        // 压缩
        let gz = match a.gzip {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        let mut b = block().child(section(tr("压缩", "Compression"), tr("gzip 压缩文本类响应,省带宽;图片、视频本来就是压缩过的,不用开", "Compress text responses with gzip to save bandwidth; images and videos are already compressed"))).child(self.x_chips("web-sd-gz", &[tr("沿用全局", "Global Default"), tr("开启", "On"), tr("关闭", "Off")], gz, |a, k| a.gzip = [None, Some(true), Some(false)][k], cx));
        if a.gzip == Some(true) {
            b = b.child(field(tr("压缩级别", "Compression Level"), tr("1–9,越大越省带宽越耗 CPU;留空为 6", "1–9, higher saves more bandwidth but uses more CPU; default 6"), &x.gz_level)).child(field(tr("压缩的类型", "MIME Types"), tr("MIME 类型,空格分隔;留空用常见的文本、JSON、JS、CSS、XML、SVG", "Space-separated MIME types; leave empty for common text, JSON, JS, CSS, XML, SVG"), &x.gz_types));
        }
        out.push(b.into_any_element());

        // 访问控制
        let mut b = block().child(section(tr("访问控制", "Access Control"), tr("限制谁能访问这个站点;验证证书用的 /.well-known/acme-challenge/ 目录始终放行", "Restrict who can access this site; /.well-known/acme-challenge/ is always allowed for certificate verification")));
        b = b.child(labeled(tr("IP 限制", "IP Restriction"), tr("只对本站生效;支持 IPv4/IPv6 和 CIDR(如 10.0.0.0/8)", "Applies to this site only; supports IPv4/IPv6 and CIDR (e.g. 10.0.0.0/8)"), self.x_chips("web-sd-ipm", &[tr("不限制", "Unlimited"), tr("只允许下列 IP", "Allow Only Listed IPs"), tr("拒绝下列 IP", "Deny Listed IPs")], a.ip_mode as usize, |a, k| a.ip_mode = k as u8, cx)));
        if a.ip_mode != 0 {
            b = b.child(area_field(tr("IP 列表", "IP List"), tr("每行一个,也可用空格或逗号分隔", "One per line, or separated by spaces/commas"), Some(&x.ip_list), 96.0));
        }
        let auth_on = a.auth.is_some();
        b = b.child(toggle("web-sd-auth", tr("基本认证", "Basic Auth"), tr("访问时弹出用户名密码框;密码只在服务器上保存哈希", "Prompt for username and password; only password hashes are stored on the server"), auth_on).on_click(cx.listener(move |this, _, _, cx| {
            if let Some(a) = this.xm() {
                a.auth = if auth_on { None } else { Some(web::BasicAuth { realm: "Restricted".into(), users: Vec::new() }) };
            }
            cx.notify();
        })));
        if let Some(au) = &a.auth {
            let rows = au.users.iter().map(|u| [u.name.clone(), if u.pass.is_some() { tr("将设置新密码", "New password will be set").to_string() } else { tr("沿用服务器上的密码", "Keep existing password on server").to_string() }, String::new()]).collect();
            b = b
                .child(field(tr("提示语", "Realm"), tr("浏览器弹窗里显示的文字", "Text shown in the browser login prompt"), &x.realm))
                .child(self.x_table("web-sd-au", [(tr("用户名", "Username"), Some(180.0)), (tr("密码", "Password"), None), ("", Some(1.0))], rows, EdKind::User, tr("添加用户", "Add User"), |a, i| {
                    if let Some(au) = &mut a.auth {
                        if i < au.users.len() {
                            au.users.remove(i);
                        }
                    }
                }, cx));
        }
        out.push(b.into_any_element());

        // 响应头
        let rows = a.headers.iter().map(|(n, v)| [n.clone(), v.clone(), String::new()]).collect();
        let b = block()
            .child(section(tr("响应头", "Response Headers"), tr("给每个响应加上自定义头,如安全头(X-Frame-Options、CSP)或 CORS(Access-Control-Allow-Origin)", "Add custom headers to every response, e.g. security headers (X-Frame-Options, CSP) or CORS (Access-Control-Allow-Origin)")))
            .child(self.x_table("web-sd-hd", [(tr("名称", "Name"), Some(200.0)), (tr("值", "Value"), None), ("", Some(1.0))], rows, EdKind::Header, tr("添加响应头", "Add Header"), |a, i| {
                if i < a.headers.len() {
                    a.headers.remove(i);
                }
            }, cx));
        out.push(b.into_any_element());

        // 日志
        let lv = ["warn", "info", "error", "crit"];
        let cur = a.error_level.as_deref().and_then(|l| lv.iter().position(|x| *x == l)).unwrap_or(0);
        let b = block()
            .child(section(tr("日志", "Logging"), tr("访问日志在 /opt/otter/websites/logs;关掉能省磁盘,但就没法排查访问问题了", "Access logs are stored in /opt/otter/websites/logs; disabling saves disk space but prevents troubleshooting")))
            .child(self.x_toggle("web-sd-logoff", tr("关闭访问日志", "Disable Access Log"), "access_log off", a.log_off, |a, v| a.log_off = v, cx))
            .child(labeled(tr("错误日志级别", "Error Log Level"), tr("warn 为默认;info 更详细,error/crit 只记严重问题", "warn is default; info is more verbose, error/crit log only severe issues"), self.x_chips("web-sd-lv", &[tr("warn(默认)", "warn (default)"), "info", "error", "crit"], cur, |a, k| a.error_level = (k != 0).then(|| ["warn", "info", "error", "crit"][k].to_string()), cx)));
        out.push(b.into_any_element());

        // 错误页
        let rows = a.err_pages.iter().map(|(c, t)| [c.to_string(), t.clone(), String::new()]).collect();
        let b = block().child(section(tr("错误页", "Error Pages"), tr("状态码出现时显示自定义页面;站内路径要能被这个站点访问到(静态站放个文件,代理站要让后端提供)", "Show a custom page for specific status codes; site paths must be reachable by this site"))).child(self.x_table("web-sd-ep", [(tr("状态码", "Code"), Some(100.0)), (tr("页面", "Page"), None), ("", Some(1.0))], rows, EdKind::ErrPage, tr("添加错误页", "Add Error Page"), |a, i| {
            if i < a.err_pages.len() {
                a.err_pages.remove(i);
            }
        }, cx));
        out.push(b.into_any_element());

        // 真实 IP
        const CLOUDFLARE_IPS: &str = "173.245.48.0/20\n103.21.244.0/22\n103.22.200.0/22\n103.31.4.0/22\n141.101.64.0/18\n108.162.192.0/18\n190.93.240.0/20\n188.114.96.0/20\n197.234.240.0/22\n198.41.128.0/17\n162.158.0.0/15\n104.16.0.0/13\n104.24.0.0/14\n172.64.0.0/13\n131.0.72.0/22\n2400:cb00::/32\n2606:4700::/32\n2803:f800::/32\n2405:b500::/32\n2405:8100::/32\n2a06:98c0::/29\n2c0f:f248::/32";
        let hs = web::REAL_IP_HEADERS;
        let hcur = a.real_ip_header.as_deref().and_then(|h| hs.iter().position(|x| *x == h)).unwrap_or(0);
        let has_rip = !lines_of(&x.real_ip, cx).is_empty();
        let rip_ent = x.real_ip.clone();
        let rip_ent_clr = x.real_ip.clone();
        let cf_preset = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("web-sd-cf-preset")
                    .h(px(26.0))
                    .px(px(10.0))
                    .rounded(px(t::RADIUS_MD))
                    .bg(c::accent_soft())
                    .border_1()
                    .border_color(c::accent().opacity(0.35))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::accent())
                    .hover(|s| s.bg(c::accent().opacity(0.24)))
                    .child(icon(IconName::Cloud, 12.0, c::accent()))
                    .child(tr("一键填入 Cloudflare 回源 IP", "Fill Cloudflare Origin IPs"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        rip_ent.update(cx, |s, cx| s.set_value(CLOUDFLARE_IPS, window, cx));
                        if let Some(a) = this.xm() {
                            a.real_ip_header = Some("CF-Connecting-IP".to_string());
                        }
                        cx.notify();
                    })),
            )
            .children(has_rip.then(|| {
                div()
                    .id("web-sd-rip-clear")
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(t::RADIUS_MD))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(t::TYPE_CAPTION))
                    .text_color(c::ghost())
                    .hover(|s| s.bg(c::hover()).text_color(c::text()))
                    .child(tr("清空", "Clear"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        rip_ent_clr.update(cx, |s, cx| s.set_value("", window, cx));
                        if let Some(a) = this.xm() {
                            a.real_ip_header = None;
                        }
                        cx.notify();
                    }))
            }));
        let b = block()
            .child(section(tr("客户端真实 IP", "Real Client IP"), tr("站点前面还有 CDN 或另一层代理时,日志、IP 限制、流量限制看到的都是代理的地址;在这里填可信代理,改用请求头里的真实 IP", "When behind a CDN or proxy, logs and limits see the proxy IP; list trusted proxies here to read the real IP from headers")))
            .child(cf_preset)
            .child(area_field(tr("可信代理", "Trusted Proxies"), tr("每行一个 IP 或 CIDR;留空表示不启用", "One IP or CIDR per line; leave empty to disable"), Some(&x.real_ip), 96.0))
            .child(labeled(tr("取 IP 的请求头", "Real IP Header"), tr("Cloudflare 用 CF-Connecting-IP,多数代理用 X-Forwarded-For（填写可信代理后生效）", "Use CF-Connecting-IP for Cloudflare, X-Forwarded-For for most proxies (active when trusted proxies are set)"), self.x_chips("web-sd-rih", &hs, hcur, |a, k| a.real_ip_header = Some(web::REAL_IP_HEADERS[k].to_string()), cx)));
        out.push(b.into_any_element());

        // 重写
        let rows = a.rewrites.iter().map(|r| [r.regex.clone(), r.to.clone(), web::REWRITE_FLAGS.iter().find(|(f, _)| *f == r.flag).map(|(_, l)| l.to_string()).unwrap_or_default()]).collect();
        let b = block().child(section(tr("重写规则", "Rewrite Rules"), tr("简单的路径改写或跳转;更复杂的写法用「配置原文」", "Simple path rewrites or redirects; use Raw Config for complex rules"))).child(self.x_table("web-sd-rw", [(tr("匹配", "Match"), None), (tr("改写成", "Target"), None), (tr("方式", "Flag"), Some(90.0))], rows, EdKind::Rewrite, tr("添加重写规则", "Add Rewrite Rule"), |a, i| {
            if i < a.rewrites.len() {
                a.rewrites.remove(i);
            }
        }, cx));
        out.push(b.into_any_element());
        out
    }

    // ---------------------------------------------------------------- 站点内容(静态站点补充)

    pub(super) fn sd_static_more(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(sd) = self.sd() else { return Vec::new() };
        let x = &sd.x;
        let hot_on = !val(&x.hot_exts, cx).is_empty();
        let none = x.a.hotlink_none;
        let mut hot = block().child(section(tr("防盗链", "Hotlink Protection"), tr("只允许本站和下列来源引用这些文件;其它站点引用会得到 403", "Only allow this site and listed referers to embed these files; others receive 403"))).child(field(tr("保护的扩展名", "Protected Extensions"), tr("空格分隔,不带点;留空表示不启用", "Space-separated without dots; leave empty to disable"), &x.hot_exts));
        if hot_on {
            hot = hot
                .child(area_field(tr("允许的来源域名", "Allowed Referer Domains"), tr("每行一个,可用 *.example.com;本站自己始终允许", "One per line, supports *.example.com; this site is always allowed"), Some(&x.hot_allow), 80.0))
                .child(self.x_toggle("web-sd-hnone", tr("允许没有 Referer 的请求", "Allow Empty Referer"), tr("直接在地址栏打开、部分 App 和下载工具不带 Referer", "Direct address-bar visits, some apps, and downloaders do not send a Referer"), none, |a, v| a.hotlink_none = v, cx));
        }
        vec![
            block().child(section(tr("默认首页", "Default Index"), tr("访问目录时依次尝试的文件", "Files tried in order when visiting a directory"))).child(field(tr("首页文件", "Index Files"), tr("空格分隔;留空为 index.html index.htm", "Space-separated; defaults to index.html index.htm"), &x.idx)).into_any_element(),
            block().child(section(tr("静态资源缓存", "Static Asset Caching"), tr("让浏览器缓存这些文件(Expires/Cache-Control);更新文件后要换文件名或等缓存过期", "Let browsers cache these files (Expires/Cache-Control); rename files or wait for expiry after updates"))).child(field(tr("扩展名", "Extensions"), tr("空格分隔,不带点,如 js css png;留空表示不缓存", "Space-separated without dots, e.g. js css png; leave empty to disable"), &x.cache_exts)).child(field(tr("缓存时长", "Cache Duration"), tr("如 30d、12h、1y,或 max;和扩展名一起填", "e.g. 30d, 12h, 1y, or max; fill together with extensions"), &x.cache_time)).into_any_element(),
            hot.into_any_element(),
        ]
    }

    // ---------------------------------------------------------------- 流量限制

    /// 预设:点一下把下面的输入填好(不动「不受限制的 IP」),之后还能手改
    fn sd_limit_presets(&self, cx: &mut Context<Self>) -> AnyElement {
        // (中文名, 英文名, 中文说明, 英文说明, 每秒请求数, 突发, 不延迟, 并发连接, 限速, 前面不限速)
        type P = (&'static str, &'static str, &'static str, &'static str, &'static str, &'static str, bool, &'static str, &'static str, &'static str);
        const PRESETS: [P; 5] = [
            ("不限制", "Unlimited", "清空下面所有限制", "Clear all limits below", "", "", false, "", "", ""),
            ("宽松", "Relaxed", "普通网站:每秒 20 个请求,突发 40,并发 50", "General sites: 20 req/s, burst 40, 50 concurrent", "20", "40", true, "50", "", ""),
            ("标准", "Standard", "防一般刷接口:每秒 10 个请求,突发 20,并发 20", "Basic API protection: 10 req/s, burst 20, 20 concurrent", "10", "20", true, "20", "", ""),
            ("严格", "Strict", "登录、验证码等敏感站:每秒 2 个请求,突发 5,并发 10", "Sensitive endpoints (login/OTP): 2 req/s, burst 5, 10 concurrent", "2", "5", false, "10", "", ""),
            ("下载站", "Download", "不限请求数:并发 5,每连接 1m/s(前 5m 不限速)", "No request limit: 5 concurrent, 1m/s per conn (first 5m unlimited)", "", "", false, "5", "1m", "5m"),
        ];
        let mut row = div().flex().flex_row().flex_wrap().gap(px(4.0));
        for (k, p) in PRESETS.iter().enumerate() {
            let (zh_name, en_name, zh_tip, en_tip, rate, burst, nodelay, conn, speed, after) = *p;
            let name = tr(zh_name, en_name);
            let tip_text = tr(zh_tip, en_tip);
            row = row.child(crate::pages::syspages::tip(
                opt_chip(("web-sd-lpre", k), name, false).on_click(cx.listener(move |this, _, window, cx| {
                    let Some(sd) = this.sdm() else { return };
                    let mut set = |e: &Entity<InputState>, v: &str, cx: &mut Context<Home>| e.update(cx, |s, cx| s.set_value(v, window, cx));
                    set(&sd.x.lim_rate, rate, cx);
                    set(&sd.x.lim_burst, burst, cx);
                    set(&sd.x.lim_conn, conn, cx);
                    set(&sd.x.lim_speed, speed, cx);
                    set(&sd.x.lim_after, after, cx);
                    sd.x.a.limits.req_min = false;
                    sd.x.a.limits.nodelay = nodelay;
                    cx.notify();
                })),
                tip_text,
            ));
        }
        labeled(tr("预设", "Presets"), tr("点一下填好下面的值,之后可以再改;不影响「不受限制的 IP」", "Click to fill values below (editable afterwards); does not change Exempt IPs"), row).into_any_element()
    }

    pub(super) fn sd_limits(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(sd) = self.sd() else { return div().into_any_element() };
        let x = &sd.x;
        let l = x.a.limits.clone();
        let rate_on = !val(&x.lim_rate, cx).is_empty();
        let mut rate = block().child(section(tr("请求速率", "Request Rate"), tr("限制每个客户端 IP 每秒/每分钟的请求数,超出的返回 429", "Limit requests per client IP per second/minute; excess requests return 429"))).child(field(tr("允许的请求数", "Allowed Requests"), tr("留空表示不限制", "Leave empty for unlimited"), &x.lim_rate));
        if rate_on {
            rate = rate
                .child(labeled(tr("时间单位", "Time Unit"), "", self.x_chips("web-sd-rmin", &[tr("每秒", "Per Second"), tr("每分钟", "Per Minute")], l.req_min as usize, |a, k| a.limits.req_min = k == 1, cx)))
                .child(field(tr("突发", "Burst"), tr("超出速率后还允许排队的请求数;留空为 0(超了立刻拒绝)", "Extra queued requests allowed above the rate; leave empty for 0 (reject immediately)"), &x.lim_burst))
                .child(self.x_toggle("web-sd-nodelay", tr("突发请求不延迟", "No Delay for Burst"), tr("不勾选时,突发的请求会被放慢到限定速率;勾选后立即处理,只是用完额度后才拒绝", "When off, burst requests are paced to the rate limit; when on, served immediately until quota is exhausted"), l.nodelay, |a, v| a.limits.nodelay = v, cx));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(section(tr("流量限制", "Rate Limits"), tr("防刷、防爬、保护后端;只对本站生效,按客户端 IP 统计", "Protect backends from abuse and scraping; applies to this site per client IP")))
            .child(self.sd_limit_presets(cx))
            .child(rate)
            .child(block().child(section(tr("并发连接", "Concurrent Connections"), tr("限制每个客户端 IP 同时打开的连接数,超出的返回 429", "Limit simultaneous open connections per client IP; excess returns 429"))).child(field(tr("最大并发连接数", "Max Concurrent Connections"), tr("留空表示不限制", "Leave empty for unlimited"), &x.lim_conn)))
            .child(block().child(section(tr("下载限速", "Download Speed Limit"), tr("限制每个连接的传输速度", "Limit transfer speed per connection"))).child(field(tr("限速", "Speed Limit"), tr("如 512k、2m(每秒);留空表示不限速", "e.g. 512k, 2m (per second); leave empty for unlimited"), &x.lim_speed)).child(field(tr("前面不限速的流量", "Limit After"), tr("传完这么多之后才开始限速,如 1m;留空从头限速", "Start throttling after transferring this amount, e.g. 1m; leave empty to throttle immediately"), &x.lim_after)))
            .child(block().child(section(tr("不受限制的 IP", "Exempt IPs"), tr("办公室、监控、健康检查等;对请求速率和并发连接都不生效", "Office, monitoring, or health-check IPs; exempt from rate and connection limits"))).child(area_field(tr("IP 列表", "IP List"), tr("每行一个 IP 或 CIDR", "One IP or CIDR per line"), Some(&x.exempt), 96.0)))
            .into_any_element()
    }
}

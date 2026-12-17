//! 备份存储的文件浏览:本机直连对象存储,按目录一层层看,可以把文件下载到本机「下载」目录。
//! 不经过服务器;只读(不提供删除,远端清理只由定时备份的保留份数负责)。设计见 `docs/modules/backupstore.md`。

use gpui_kit::assets::IconName;
use gpui_kit::*;
use zeroize::Zeroizing;

use crate::backupstore as bs;
use crate::i18n::{is_en, tr};
use crate::pages::dockerpages::{head, icon_btn_c, row};
use crate::store::BackupStoreRow;
use crate::ui::empty_state;
use crate::{Home, MONO, c, icon, t};

pub struct BsBrowse {
    row: BackupStoreRow,
    secret: Zeroizing<String>,
    /// 当前目录,相对存储前缀,空或以 `/` 结尾
    path: String,
    loading: bool,
    /// 每次请求加 1;结果回来时编号对不上就丢弃
    req: u64,
    /// (目录名,带结尾 `/`)
    dirs: Vec<String>,
    /// (键,大小,修改时间)
    files: Vec<(String, u64, String)>,
    error: Option<String>,
    /// 下载结果提示:(是否成功, 文字)
    notice: Option<(bool, String)>,
}

/// 键里最后一段
fn leaf(key: &str) -> &str {
    key.trim_end_matches('/').rsplit('/').next().unwrap_or(key)
}

/// `2026-11-28T05:40:58.000Z` → 本地时间 `2026-11-28 13:40`;解析不了就原样截取
fn fmt_time(s: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(t) => t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
        Err(_) => s.replace('T', " ").chars().take(16).collect(),
    }
}

/// 下载目录里不覆盖已有文件:重名就加 ` (2)`、` (3)`…
fn unique_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

impl Home {
    pub(crate) fn open_bs_browse(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(row) = self.bstores.get(i).cloned() else { return };
        let secret = match self.ensure_vault().and_then(|_| self.bs_secret(row.id)) {
            Ok(s) => s,
            Err(m) => {
                crate::logs::push(crate::logs::Level::Error, "备份存储", format!("读取密钥失败: {m}"));
                return;
            }
        };
        self.bs_browse = Some(BsBrowse { row, secret, path: String::new(), loading: false, req: 0, dirs: vec![], files: vec![], error: None, notice: None });
        self.bs_browse_go(String::new(), cx);
    }

    /// 进入目录 `path` 并读取内容
    fn bs_browse_go(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(b) = &mut self.bs_browse else { return };
        b.req += 1;
        let req = b.req;
        b.path = path.clone();
        b.loading = true;
        b.error = None;
        let (row, sk) = (b.row.clone(), b.secret.clone());
        Self::net_spawn(cx, move || bs::local_client(&row, &sk).list_dir(&path, 5).map_err(|e| e.msg), move |h, r, cx| {
            let Some(b) = &mut h.bs_browse else { return };
            if b.req != req {
                return;
            }
            b.loading = false;
            match r {
                Ok((mut dirs, files)) => {
                    dirs.sort();
                    let mut files: Vec<_> = files.into_iter().map(|o| (o.key, o.size, o.modified)).collect();
                    // 新的在前:备份文件最常看的是最近几份
                    files.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
                    b.dirs = dirs;
                    b.files = files;
                }
                Err(m) => {
                    b.dirs.clear();
                    b.files.clear();
                    b.error = Some(m);
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    fn bs_browse_download(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(b) = &mut self.bs_browse else { return };
        let dir = directories::UserDirs::new().and_then(|d| d.download_dir().map(|p| p.to_path_buf())).unwrap_or_else(|| crate::platform::home_dir().join("Downloads"));
        let _ = std::fs::create_dir_all(&dir);
        let dest = unique_path(&dir, leaf(&key));
        b.notice = Some((true, if is_en() { format!("Downloading {}...", leaf(&key)) } else { format!("正在下载 {} …", leaf(&key)) }));
        let (row, sk) = (b.row.clone(), b.secret.clone());
        let shown = dest.clone();
        Self::net_spawn(cx, move || bs::local_client(&row, &sk).download(&key, &dest).map_err(|e| e.msg), move |h, r, cx| {
            let Some(b) = &mut h.bs_browse else { return };
            b.notice = Some(match r {
                Ok(n) => (
                    true,
                    if is_en() {
                        format!("Downloaded {} ({}) → {}", leaf(&shown.to_string_lossy()), crate::dbinst::fmt_size(n), shown.display())
                    } else {
                        format!("已下载 {}({})→ {}", leaf(&shown.to_string_lossy()), crate::dbinst::fmt_size(n), shown.display())
                    },
                ),
                Err(m) => (false, if is_en() { format!("Download failed: {m}") } else { format!("下载失败:{m}") }),
            });
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn bs_browse_view(&self, cx: &mut Context<Self>) -> Div {
        let Some(b) = &self.bs_browse else { return div() };
        let back = crate::ui::button("bsb-back", IconName::ArrowLeft, tr("返回", "Back")).on_click(cx.listener(|this, _, _, cx| {
            this.bs_browse = None;
            cx.notify();
        }));
        // 面包屑:存储名 / 目录 / 目录
        let seg = |id: usize, label: String, to: Option<String>, cx: &mut Context<Self>| {
            let d = div().id(("bsb-crumb", id)).px(px(6.0)).h(px(24.0)).flex().items_center().rounded(px(t::RADIUS_SM)).text_size(px(t::TYPE_CAPTION));
            match to {
                Some(p) => d.text_color(c::accent()).cursor_pointer().hover(|s| s.bg(c::hover())).on_click(cx.listener(move |this, _, _, cx| this.bs_browse_go(p.clone(), cx))).child(label),
                None => d.text_color(c::text()).font_weight(FontWeight::SEMIBOLD).child(label),
            }
        };
        let parts: Vec<&str> = b.path.split('/').filter(|s| !s.is_empty()).collect();
        let mut crumbs = div().flex().flex_row().flex_wrap().items_center().gap(px(2.0)).px(px(crate::CONTENT_PAD)).pb(px(10.0));
        let root = if b.row.prefix.is_empty() { b.row.bucket.clone() } else { format!("{}/{}", b.row.bucket, b.row.prefix) };
        crumbs = crumbs.child(seg(0, root, (!parts.is_empty()).then(String::new), cx));
        let mut acc = String::new();
        for (i, p) in parts.iter().enumerate() {
            acc.push_str(p);
            acc.push('/');
            crumbs = crumbs.child(icon(IconName::ChevronRight, 12.0, c::ghost())).child(seg(i + 1, p.to_string(), (i + 1 < parts.len()).then(|| acc.clone()), cx));
        }

        let mut rows: Vec<Stateful<Div>> = Vec::new();
        for (i, d) in b.dirs.iter().enumerate() {
            let to = d.clone();
            rows.push(
                row(("bsb-dir", i))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.bs_browse_go(to.clone(), cx)))
                    .child(icon(IconName::Folder, 16.0, c::folder()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).text_color(c::text()).child(leaf(d).to_string()))
                    .child(div().w(px(90.0)).flex_shrink_0())
                    .child(div().w(px(130.0)).flex_shrink_0())
                    .child(div().w(px(24.0)).flex_shrink_0()),
            );
        }
        for (i, (key, size, modified)) in b.files.iter().enumerate() {
            let k = key.clone();
            rows.push(
                row(("bsb-file", i))
                    .child(icon(IconName::FileText, 16.0, c::muted()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(t::TYPE_BODY)).text_color(c::text()).child(leaf(key).to_string()))
                    .child(div().w(px(90.0)).flex_shrink_0().text_size(px(t::TYPE_CAPTION)).font_family(MONO).text_color(c::muted()).child(crate::dbinst::fmt_size(*size)))
                    .child(div().w(px(130.0)).flex_shrink_0().text_size(px(t::TYPE_CAPTION)).text_color(c::muted()).child(fmt_time(modified)))
                    .child(icon_btn_c(("bsb-dl", i), IconName::Download, c::muted()).on_click(cx.listener(move |this, _, _, cx| this.bs_browse_download(k.clone(), cx)))),
            );
        }
        let header = div()
            .child(div().w(px(16.0)).flex_shrink_0())
            .child(head(tr("名称", "Name")).flex_1())
            .child(head(tr("大小", "Size")).w(px(90.0)).flex_shrink_0())
            .child(head(tr("修改时间", "Modified")).w(px(130.0)).flex_shrink_0())
            .child(div().w(px(24.0)).flex_shrink_0());
        let table: AnyElement = if let Some(e) = &b.error {
            crate::ui::empty(IconName::CircleX, tr("读取失败", "Failed to load")).desc(e.clone()).into_any_element()
        } else if b.loading && rows.is_empty() {
            div().flex_1().flex().items_center().justify_center().text_size(px(t::TYPE_CONTROL)).text_color(c::muted()).child(tr("正在读取…", "Loading...")).into_any_element()
        } else if rows.is_empty() {
            empty_state(IconName::FolderOpen, tr("这里是空的", "Empty"), tr("还没有文件", "No files yet")).into_any_element()
        } else {
            Self::list_table("bsb-scroll", header, rows).into_any_element()
        };
        let notice = b.notice.as_ref().map(|(ok, m)| {
            let col = if *ok { c::muted() } else { c::danger() };
            div().px(px(crate::CONTENT_PAD)).pb(px(8.0)).text_size(px(t::TYPE_CAPTION)).text_color(col).truncate().child(m.clone())
        });
        let body = div().flex_1().min_h_0().flex().flex_col().child(crumbs).children(notice).child(table);
        Self::side_view(
            tr("浏览备份存储", "Browse Backup Storage"),
            tr("只读浏览,点文件右侧的按钮下载到本机「下载」目录", "Read-only browser; click the button on the right to download to your Downloads folder"),
            Some(back),
            body.into_any_element(),
        )
    }
}

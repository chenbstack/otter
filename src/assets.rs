//! 资源源:gpui-kit 自带的图标 + 程序内置的系统图标(`assets/os/*.svg`)和 agent 图标(`assets/agents/*.svg`),来源见各目录的 README。
//! 内置图标用 `include_bytes!` 编进二进制,运行时不依赖外部文件。

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};
use gpui_kit::assets::AllAssets;

pub struct AppAssets;

const OS_ICONS: &[(&str, &[u8])] = &[
    ("logo/otter.png", include_bytes!("../assets/logo/otter-96.png")),
    ("os/ubuntu.svg", include_bytes!("../assets/os/ubuntu.svg")),
    ("os/debian.svg", include_bytes!("../assets/os/debian.svg")),
    ("os/centos.svg", include_bytes!("../assets/os/centos.svg")),
    ("os/rocky.svg", include_bytes!("../assets/os/rocky.svg")),
    ("os/alma.svg", include_bytes!("../assets/os/alma.svg")),
    ("os/redhat.svg", include_bytes!("../assets/os/redhat.svg")),
    ("os/fedora.svg", include_bytes!("../assets/os/fedora.svg")),
    ("os/alpine.svg", include_bytes!("../assets/os/alpine.svg")),
    ("os/arch.svg", include_bytes!("../assets/os/arch.svg")),
    ("os/openwrt.svg", include_bytes!("../assets/os/openwrt.svg")),
    ("os/freebsd.svg", include_bytes!("../assets/os/freebsd.svg")),
    ("os/linux.svg", include_bytes!("../assets/os/linux.svg")),
    ("agents/anthropic.svg", include_bytes!("../assets/agents/anthropic.svg")),
    ("agents/openai.svg", include_bytes!("../assets/agents/openai.svg")),
    ("agents/githubcopilot.svg", include_bytes!("../assets/agents/githubcopilot.svg")),
    ("apps/adminer.png", include_bytes!("../assets/apps/adminer.png")),
    ("apps/filebrowser.png", include_bytes!("../assets/apps/filebrowser.png")),
    ("apps/gitea.png", include_bytes!("../assets/apps/gitea.png")),
    ("apps/grafana.png", include_bytes!("../assets/apps/grafana.png")),
    ("apps/halo.png", include_bytes!("../assets/apps/halo.png")),
    ("apps/it-tools.png", include_bytes!("../assets/apps/it-tools.png")),
    ("apps/mariadb.png", include_bytes!("../assets/apps/mariadb.png")),
    ("apps/meilisearch.png", include_bytes!("../assets/apps/meilisearch.png")),
    ("apps/memos.png", include_bytes!("../assets/apps/memos.png")),
    ("apps/minio.png", include_bytes!("../assets/apps/minio.png")),
    ("apps/mongodb.png", include_bytes!("../assets/apps/mongodb.png")),
    ("apps/mysql.png", include_bytes!("../assets/apps/mysql.png")),
    ("apps/n8n.png", include_bytes!("../assets/apps/n8n.png")),
    ("apps/new-api.png", include_bytes!("../assets/apps/new-api.png")),
    ("apps/ntfy.png", include_bytes!("../assets/apps/ntfy.png")),
    ("apps/open-webui.png", include_bytes!("../assets/apps/open-webui.png")),
    ("apps/openresty.png", include_bytes!("../assets/apps/openresty.png")),
    ("apps/pocketbase.png", include_bytes!("../assets/apps/pocketbase.png")),
    ("apps/postgres.png", include_bytes!("../assets/apps/postgres.png")),
    ("apps/qdrant.png", include_bytes!("../assets/apps/qdrant.png")),
    ("apps/rabbitmq.png", include_bytes!("../assets/apps/rabbitmq.png")),
    ("apps/redis.png", include_bytes!("../assets/apps/redis.png")),
    ("apps/rustfs.png", include_bytes!("../assets/apps/rustfs.png")),
    ("apps/stirling-pdf.png", include_bytes!("../assets/apps/stirling-pdf.png")),
    ("apps/sun-panel.png", include_bytes!("../assets/apps/sun-panel.png")),
    ("apps/syncthing.png", include_bytes!("../assets/apps/syncthing.png")),
    ("apps/umami.png", include_bytes!("../assets/apps/umami.png")),
    ("apps/uptime-kuma.png", include_bytes!("../assets/apps/uptime-kuma.png")),
    ("apps/valkey.png", include_bytes!("../assets/apps/valkey.png")),
    ("apps/vaultwarden.png", include_bytes!("../assets/apps/vaultwarden.png")),
    ("apps/wikijs.png", include_bytes!("../assets/apps/wikijs.png")),
];

/// 如果商店应用有内置官方 Logo PNG,返回资源路径(给 `gpui::img` 用)
pub fn app_logo_path(id: &str) -> Option<&'static str> {
    let target = format!("apps/{id}.png");
    OS_ICONS.iter().find(|(p, _)| *p == target).map(|(p, _)| *p)
}

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = OS_ICONS.iter().find(|(p, _)| *p == path) {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        AllAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        AllAssets.list(path)
    }
}

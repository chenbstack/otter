# Otter

中文 · [English](README.en.md) · [官网](https://chenbstack.github.io/otter/)

原生 SSH 客户端：终端、文件（SFTP）、SSH 隧道与服务器管理（Docker、应用商店、数据库、网站、防火墙）放在一个窗口里，支持深色 / 亮色双主题，服务器上不用装任何东西。基于 [GPUI](https://www.gpui.rs) 和 [russh](https://github.com/Eugeny/russh)，Rust 编写。

## 截图

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/stacks.png" alt="堆栈"><br>
      <b>堆栈与容器</b><br>Compose 堆栈和容器的实时 CPU、内存、网络、磁盘曲线；一键启停、编辑部署、流式上传镜像包与 SemVer 自动更新。
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/store.png" alt="应用商店"><br>
      <b>应用商店</b><br>内置 30+ 精选自托管应用，真实图标与热度排序，支持按分类筛选与一键安装、版本升级和回滚。
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/tunnels.png" alt="SSH 隧道"><br>
      <b>SSH 端口转发隧道</b><br>精确单端口本地转发（-L）与远程转发（-R），自动避开本机占用端口；支持 <code>docker:&lt;容器名&gt;</code> 动态解析容器内网直连。
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/light.png" alt="亮色主题"><br>
      <b>亮暗双主题</b><br>支持深色、亮色与跟随系统外观切换，9 套内置终端配色随界面外观自动切换亮暗色板。
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/files.png" alt="文件(SFTP)"><br>
      <b>文件（SFTP）</b><br>浏览、预览、拖入上传；可开双栏对照本地和服务器，容器内的文件也能直接查看和编辑。
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/takeover.png" alt="Agent 接管确认"><br>
      <b>Agent 接管确认</b><br>AI Agent 接管终端或面板前必须先经过你确认，可选择允许一次、24 小时或总是允许，随时一键停止。
    </td>
  </tr>
</table>

## 特点

- **原生、体积小**：Rust 编写，直接用 GPU 渲染，没有打包 Electron 或浏览器内核。macOS 安装包约 21 MB。
- **启动快**：冷启动约 0.25 秒（MacBook Pro，Apple M5 Pro），长列表滚动依然流畅。
- **亮暗双模式**：原生支持深色、亮色与跟随系统外观，9 套终端主题全部内置亮暗双色板自动联动。
- **服务器零安装**：所有操作走 SSH，服务器上不装 Web 面板，也不对外暴露管理端口。
- **默认安全**：密码和私钥口令加密存储，主密钥放在系统钥匙串；Agent 没有你的同意绝不能接管终端。

## 功能

- **节点与分组**：服务器分组、搜索、排序，支持从 CSV 或 `~/.ssh/config` 导入。
- **SSH 终端**：密码、私钥、SSH Agent 认证；多标签、GPU 渲染，内置 9 套亮暗双模式配色（Tokyo、One、Dracula、Catppuccin、Gruvbox、Nord、Monokai、GitHub、Solarized）。
- **SSH 隧道**：精确单端口本地转发（`-L`）与远程转发（`-R`），自动规避本机已占用端口；支持 `docker:<容器名>` 动态解析容器最新内网 IP（容器重建换 IP 自动热切换），与数据库、容器、防火墙、网站页深度联动。
- **文件（SFTP）**：浏览、预览、拖入上传、新建文件夹、删除；支持双栏对照与容器内文件浏览。
- **Docker 与应用部署**：堆栈、容器、镜像、存储卷、镜像仓库；支持流式上传本地镜像包（自动识别并重打标签）、SemVer 版本号自动更新策略与部署历史一键镜像回退。
- **应用商店**：一键安装 PostgreSQL、MySQL、Redis、n8n、Open WebUI、Grafana、MinIO、Vaultwarden 等 30+ 常用应用；真实图标、热度排序、多分类筛选，目录每天从仓库自动更新。
- **数据库**：管理 PostgreSQL、MySQL、MariaDB、Redis 的库与用户，查看和修改常用参数与配置文件，连接信息一键复制并支持一键开启 SSH 隧道直连。
- **网站**：基于 OpenResty 管理站点（反向代理、静态站、跳转）、HTTPS 证书自动签发与续期、性能和安全设置，与 1Panel / 宝塔和平共存。
- **服务器运维**：概览监控、巡检诊断、拓扑图、进程、服务、防火墙、计划任务、存储（空间透镜）。
- **自动更新**：通过 GitHub Release 检查新版本，在标题栏一键更新。
- **Agent 接口**：提供 CLI 与 MCP 接口，让 AI Agent 读取节点信息，并在你同意后安全接管终端或服务器面板。

## 安装

在 [Releases](../../releases) 页面下载:

- **macOS**:`.dmg`。应用没有公证,macOS 可能提示"已损坏,无法打开,您应该将它移到废纸篓"。其实没有损坏:拖进「应用程序」后执行一次 `xattr -cr /Applications/Otter.app`,再打开即可。
- **Windows**:`-setup.exe`。装到当前用户目录,不需要管理员权限。
- **Linux**:`.tar.gz`,内含 `otter-gui` 和 `otter`。

## 使用

打开 Otter,添加节点(或导入),点节点卡片即可打开它的终端、文件(SFTP)和服务器管理(容器、数据库、网站、应用商店等)。

### Agent

读取节点和会话不需要确认。接管终端每次都会先问你,接管期间界面有遮罩提示,随时可以一键停止。已授权的 agent 在「信任」页里,可以撤销。

命令行:

```bash
otter nodes                          # 服务器节点(JSON)
otter sessions                       # 已打开的终端会话
otter takeover --reason "查看磁盘" --agent my-agent
otter run "df -h"                    # 只返回这条命令的新输出
otter release                        # 把会话还给用户
otter --help                         # 全部命令
```

MCP(stdio),例如 Claude Code:

```bash
claude mcp add otter -- otter mcp
```

## 许可证

AGPL-3.0

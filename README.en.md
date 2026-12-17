# Otter

[中文](README.md) · English · [Website](https://chenbstack.github.io/otter/?lang=en)

A native SSH client: terminal, files (SFTP), SSH tunnels, and server management (Docker, app store, databases, websites, firewall) in one window, with light & dark themes and nothing to install on your servers. Built in Rust on [GPUI](https://www.gpui.rs) and [russh](https://github.com/Eugeny/russh).

## Screenshots

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/stacks.png" alt="Stacks"><br>
      <b>Stacks & Containers</b><br>Live CPU, memory, network and disk curves for Compose stacks and containers; one-click lifecycle actions, streaming image archive upload, and SemVer auto-updates.
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/store.png" alt="App store"><br>
      <b>App Store</b><br>30+ curated self-hosted apps with real icons, popularity sorting, and category filters — one-click install, diff-checked upgrades, and rollback.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/tunnels.png" alt="SSH Tunnels"><br>
      <b>SSH Port Forwarding Tunnels</b><br>Single-port local (-L) and remote (-R) forwarding with automatic local port conflict avoidance and <code>docker:&lt;container&gt;</code> dynamic container IP resolution.
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/light.png" alt="Light Theme"><br>
      <b>Light & Dark Themes</b><br>Dark, Light, and System appearance modes; all 9 built-in terminal themes carry paired dark & light palettes that switch automatically.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="assets/screenshots/files.png" alt="Files (SFTP)"><br>
      <b>Files (SFTP)</b><br>Browse, preview and drag-and-drop upload; optional dual panes for local vs. server, plus browsing and editing files inside containers.
    </td>
    <td width="50%" valign="top">
      <img src="assets/screenshots/takeover.png" alt="Agent takeover approval"><br>
      <b>Agent Takeover Approval</b><br>An AI agent must ask before taking over a terminal or server panel: allow once, for 24 hours, or always, and stop it any time with one click.
    </td>
  </tr>
</table>

## Highlights

- **Native and small**: a Rust app drawing straight on the GPU, with no Electron or browser engine bundled. The macOS download is about 21 MB.
- **Fast**: launches in about 0.25 s (MacBook Pro, Apple M5 Pro), and long scrolling lists stay smooth.
- **Light & dark themes**: dark, light, and follow-system appearance modes, with all 9 terminal themes automatically adapting their dark/light palettes.
- **Nothing installed on servers**: everything goes over SSH. No web panel on the server, and no extra management port exposed.
- **Safe by default**: passwords and key passphrases are encrypted on disk, with the master key in the system keychain. An agent can never take over a terminal without your approval.

## Features

- **Nodes & groups**: organize servers, search, sort, import from CSV or `~/.ssh/config`.
- **SSH terminal**: password, private key or SSH agent auth; multi-tab, GPU-rendered, with 9 adaptive dark/light themes (Tokyo, One, Dracula, Catppuccin, Gruvbox, Nord, Monokai, GitHub, Solarized).
- **SSH tunnels**: single-port local (`-L`) and remote (`-R`) forwarding, automatic local port conflict avoidance, `docker:<container>` dynamic internal IP resolution (seamlessly follows container recreates), and deep integration with databases, containers, firewall, and websites.
- **Files (SFTP)**: browse, preview, drag-and-drop upload, create folders, delete; dual-pane mode and container filesystem access.
- **Docker & app deployments**: stacks, containers, images, volumes, registries; streaming local Docker image archive upload with automatic tag detection and retagging, SemVer auto-update policies, and one-click deploy history rollback.
- **App store**: one-click install of 30+ apps including PostgreSQL, MySQL, Redis, n8n, Open WebUI, Grafana, MinIO, Vaultwarden and more — real icons, popularity sorting, categories, daily catalog sync, and silent update checks.
- **Databases**: manage PostgreSQL, MySQL, MariaDB, and Redis databases and users, edit parameters and configs, copy connection strings, and open direct SSH tunnels in one click.
- **Websites**: manage OpenResty sites (reverse proxy, static, redirect), automated HTTPS certificate issuance & renewal, performance and security settings; coexists with 1Panel and BT Panel.
- **Server ops**: overview metrics, diagnostics, topology, processes, services, firewall, cron jobs, storage (space lens).
- **Auto update**: checks GitHub Releases and updates in place from the header.
- **Agent interface**: CLI and MCP interfaces allowing AI agents to inspect nodes and, with your approval, safely take over terminal sessions or server panels.

## Install

Download from the [Releases](../../releases) page:

- **macOS**: `.dmg`. The app is not notarized, so macOS may say it "is damaged and can't be opened. You should move it to the Trash". It is not damaged: after dragging it to Applications, run `xattr -cr /Applications/Otter.app` once, then open it.
- **Windows**: `-setup.exe`. Installs per user, no admin rights needed.
- **Linux**: `.tar.gz` containing `otter-gui` and `otter`.

## Usage

Open Otter, add a node (or import), and click it to open its terminal, files (SFTP) and server management (containers, databases, websites, app store and more).

### Agents

Reading nodes and sessions needs no approval. Taking over a terminal always asks you first, shows an overlay while the agent types, and can be stopped with one click. Granted agents are listed on the **Trust** page, where you can revoke them.

Command line:

```bash
otter nodes                          # server nodes (JSON)
otter sessions                       # open terminal sessions
otter takeover --reason "check disk" --agent my-agent
otter run "df -h"                    # prints only the new output
otter release                        # hand the session back
otter --help                         # all commands
```

MCP (stdio), e.g. Claude Code:

```bash
claude mcp add otter -- otter mcp
```

## License

AGPL-3.0

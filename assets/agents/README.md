# Agent 图标

接管确认框、遮罩上按 agent 显示的品牌图标（见 `docs/modules/ctl.md`）。

来源：[Simple Icons](https://github.com/simple-icons/simple-icons) v13.21.0 的 SVG（数据以 CC0 1.0 发布），原样复制，未修改。

| 文件 | 对应 agent（按调用方程序路径或自报名称匹配） |
|---|---|
| `anthropic.svg` | Claude Code、Claude Desktop 等名称或路径含 `claude` 的 |
| `openai.svg` | Codex、ChatGPT 等含 `codex` / `openai` / `chatgpt` 的 |
| `githubcopilot.svg` | 含 `copilot` 的 |

这些图形是各自公司的商标，这里仅用来标识是哪个 agent 在申请接管。认不出的 agent 显示通用机器人图标。要加新的：从同一个包取 `icons/<slug>.svg` 放进本目录，在 `src/assets.rs` 登记，在 `takeover::agent_brand` 里加匹配规则，在 `docs/design/tokens.md` 的 `agent.*` 加颜色。

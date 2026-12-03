# AGENTS.md — MNS Project

> This file tells **AI coding agents** how to work in this project.

---

## Project Overview

- **Type**: Personal CLI investment tool (Rust)
- **Binary**: `target/release/mns.exe` (Windows) / `target/release/mns` (Linux/macOS)
- **Installed CLI**: `/Applications/MNS.app/Contents/MacOS/mns` — the DMG ships the CLI inside the app bundle at the same version as the GUI.
- **GUI process model**（P2 起）: `mns-gui` 本身是**常驻宿主**（无 AppShell 窗口，
  `QuitMode::Explicit`）。macOS 上宿主是 `Regular`，**独占唯一的 MNS Dock 图标**，
  并负责菜单栏、托盘界面、系统通知投递、管家守护进程启停，以及拉起短命窗口子进程：
  - `mns-gui --window [--page <slug>] [--about] [--refresh]` —— 主窗口
    （`<slug>`：`dashboard` / `portfolio` / `plan` / `performance` / `review` /
    `settings`，巡检页是 `review`）；
  - `mns-gui --window --butler`（或 `--window butler`）—— 管家窗口。
  两个窗口都跑 `QuitMode::LastWindowClosed`，关窗即进程退出（内存随进程回收），
  并以 `Accessory` 策略运行（不产生第二个 Dock 图标）。Accessory 应用没有自己的
  菜单栏，窗口前台时 macOS 显示的是上一个 Regular 应用的菜单栏；宿主那份
  `MNS / 文件 / 操作` 只是辅助入口，主入口是托盘菜单、Dock 图标与窗口内按钮。
  无参数启动 = 打开一次主窗；登录项带 `--tray` = 只驻留 Dock/托盘；点 Dock 图标
  = 打开/置前主窗（`on_reopen`）。每个模式用独立的 `ipc::listen` 通道做单实例锁：
  宿主 `mns-gui`、主窗 `mns-gui-window`、管家窗 `mns-gui-butler`；二次启动只会
  poke 已有进程。
  托盘简报走 `Signal::RequestBrief` → `mns-butlerd` → `Signal::Brief{json}`，宿主只排版。
  通知身份走 `notice_id`（`notice_id_for(at, trigger)`，FNV-1a，落盘时定一次）：
  `outbox.jsonl` / `pending.jsonl` 每条开口都带 id，旧行缺 id 时在
  `take_pending_at` 读取时补；投递把 id 写进 macOS `userInfo`，点击回调带 id
  返回宿主，宿主记一次 `~/.mns/agent/butler/notices.jsonl`（`delivered` /
  `clicked` 同 id 各一条）后拉起 `mns-gui --window butler --notice <id>`，
  窗口顶部显示通知上下文并滚动/高亮到对应消息；窗口已开则只 poke
  `Signal::NoticeFocus` 定位并置前，不重开、不重弹。
  管家健康由 `orchestrator::record_health` 落在 `~/.mns/agent/butler/health.json`，
  并随 `Signal::Brief` 的 `health` 字段一起回给宿主（宿主不再自己读状态文件），
  托盘据此亮红灯（菜单栏只放 22pt 图标，结论在 tooltip 与菜单首行——macOS 26
  菜单栏拥挤时会把带标题的状态项整项藏进溢出区）；同一判断还会把 Dock 图标
  换成带红点的版本（`set_dock_alert`），保证菜单栏图标被藏时仍有一条可见告警。`--tray` / `--background` 现在只表示「不自动开主窗」，
  宿主仍常驻 Dock。
- **Butler daemon**: `MNS.app/Contents/MacOS/mns-butlerd` is spawned by the GUI and keeps
  evaluating butler wake sources after the window closes. It reads the ledger directly
  through a read-only connection (facts are computed at wake time via
  `butler::orchestrator::ledger_facts`, no `facts.json` handoff) and it never posts system
  notifications (macOS rejects them from a helper executable — the GUI delivers).
  Stop it with the tray item 「停止管家进程」 or `pkill -f mns-butlerd` before testing
  butler state by hand, or your `mns-butler wake` will race with it. It is
  event-driven, not a poller: it sleeps until the next computed deadline
  (scheduled sweep, due task, due commitment, daily review, agent-init failure
  retry) and is
  woken by pokes from the GUI/CLI over the local channel (Unix socket, or
  `\\.\pipe\mns-<app>-<user>` on Windows) — no launchd/cron/Task Scheduler
  entry is involved.
  It is built with `--features agent`: when the deterministic kernel has nothing
  to say, it may start an ACP runtime for one short `agent-init` line (120 s
  timeout, silent on failure, same ledger caps as deterministic notices).
  agent-init failures back off 15 min → 1 h → 6 h (a clean「无」is not a
  failure), the daemon adds an agent-init retry wake source to the agenda while
  failures are pending, and every attempt is appended to
  `agent/butler/initlog.jsonl` (`mns-butler status` shows the last attempts and
  why they failed). The runtime shuts down after every turn, so it never leaves
  an orphan agent process behind.
  Daily review (`WakeSource::DailyReview`) is the other recurring wake source: at
  the configured time it runs `mns today --quiet`, then one ACP turn for the
  discipline conclusion, writes `~/.mns/agent/reviews/<id>.json`, appends one
  message to the butler conversation, and leaves the banner to the GUI (its copy
  never quotes the conclusion). It is the same pipeline as「立即巡检」in the
  review page, only headless (permission requests denied). `agent/last-review`
  (just a date) is written before the run starts, so a failed run is not retried
  that day — no second, possibly conflicting conclusion.
  The butler window's chat input supports `@` to reference recent review reports:
  IPC carries only `{id,title}`, and the daemon reads each body by id (at most 3
  reports, each truncated) before handing them to the model as context.
  The review page relays rather than opening an empty window: its guide card
  pokes the host with `Signal::ButlerRef { id, question }`, the host forwards it
  to an already-open butler window or spawns `--window butler --ref <id>
  [--ask <line>]`, and the window attaches that report (title read by id) and
  prefills the first `questions` entry when the input box is still empty. The
  same relay exists on a replayed report. `questions` is an exception channel,
  not a to-do list: the review prompt caps it at 0–2 closed facts whose answers
  would change today's verdict, and prose must never ask the user back.
  The chat session itself lives in butlerd (P4): the butler window is a thin
  client over a duplex connection to `mns-butlerd.sock` — it sends `ChatAttach`
  (mount; the daemon answers with a full `ChatSnapshot`), `ChatSend` (a user
  line; the daemon computes fresh ledger facts on a blocking thread, then runs
  the same ChatService logic the old in-window client had), `ChatSeen` and
  `ChatClear`; streaming replies arrive as `ChatDelta` lines. Dropping the
  connection is the whole detach protocol: an in-flight turn keeps running,
  settles and persists with no window attached, and a reopened window attaches
  back into the same conversation. `conversation.json` has exactly one writer —
  the daemon; `gui/` holds no `Session::save()`. The window renders only what
  snapshots carry (plus the live stream buffer), keeps the last snapshot when
  offline, and puts a line back into the input box when a send cannot be
  delivered. Outbound updates go through a bounded queue; when it fills, the
  daemon drops the connection and the next `ChatAttach` rebuilds from a full
  snapshot. A send during an in-flight turn is rejected with a restore hint
  instead of queueing. Butler memory commands ride the same path (writer_lock
  held only across load-modify-save, never across an LLM turn); the CLI keeps
  its direct-write access.
  When you need to run a command rather than build one, call this path first; it is authoritative over PATH. `~/mns` does not exist, and PATH may resolve to a stale copy (`~/QuickBins/mns` was 0.7.0 while the bundle was 0.8.0).
- **Data**: `~/.mns/config.toml` + `~/.mns/mns.db`. These are implementation details for runtime agents: read and write them only through the CLI. Do not open `mns.db` with `sqlite3` or parse `config.toml` internals to answer an account question — the GUI rejects such calls and the CLI is the supported interface.
- **App data root**: `~/.mns/` is the single writable root (AppData equivalent) for `reports/`, `agent/workspace/`, `agent/runs/` and `agent/reviews/`. Relative config values such as `report_output_dir = "./reports"` resolve against it via `config::resolve_data_path()`, never against `std::env::current_dir()` — a Finder-launched app has cwd `/`, which is read-only on macOS. Do not introduce new writes relative to cwd. `agent/reviews/` is the only store for review reports: both the review page history and the butler window's `@` picker read it. The legacy `agent/conversations/` archive is no longer read; existing files are left in place (no migration, no deletion).
- **Stack**: Rust edition 2024, SQLite (rusqlite), reqwest, clap, chrono, comfy-table

## Standard Workflow

### Build
```bash
cargo build --release
# 管家守护进程需要 agent 特性（agent-init 主动开口）：
cargo build --release --features agent --bin mns-butlerd
```

### Run
```bash
mns init [--force]    # 初始化，--force 跳过确认
mns cash deposit 10000  # 外部入金（XIRR 口径）；cash set 只用于纠错
mns buy 018966 1000 1.234 --date 2026-11-28  # 补录：--date 是成交日，不是录入日
mns portfolio         # 查看持仓
mns today             # 刷价 + 生成报告（决策日默认周五）
mns plan --monthly 3000  # 月投分配（plan 依赖本地恐贪快照）
mns guard             # 买入冷静期提示，不阻断交易
mns performance       # 只读：组合 XIRR / 实际回撤
mns market            # 市场概况
mns config params     # 全部可调参数
mns backtest update-data  # 重建三层日频数据集
mns backtest          # 默认 = 完整实盘审计（不是旧月频策略对比）
mns backtest mirror   # 严格执行 vs 真实流水
mns backtest asset --dataset hs300  # 单资产对照实验
mns backtest legacy   # 已降级，结论不可迁移到实盘
```
更多命令与数据契约见 [`.agents/skills/mns-backtest/SKILL.md`](.agents/skills/mns-backtest/SKILL.md)，
实盘买卖决策编排见 [`.agents/skills/mns-advisor/SKILL.md`](.agents/skills/mns-advisor/SKILL.md)，
功能地图与正确用法见 [`README_zh.md`](README_zh.md)。

使用 mns 辅助实盘决策前，先读 mns-advisor 的 `references/buy-sell-playbook.md` 与
`references/evidence-boundary.md`：情绪信号已被证伪为择时依据，不得据新闻或 FGI 给出买卖点。
该约束适用于 mns 巡检页（自由追问去管家窗口）、报告与买卖决策编排；管家（butler）
是自主人格，按双人格边界执行——会话可给倾向性观点（自我标注、数字同源、不谎称下单），
通知 banner 仍走最严话术口径。

### Package (Windows)
```powershell
# 需要 Inno Setup 6：winget install -e --id JRSoftware.InnoSetup
powershell -ExecutionPolicy Bypass -File scripts\make-installer.ps1
```
产物在 `target/dist/`：`MNS-<version>-win-x64-setup.exe`（按用户安装，无 UAC）与便携
ZIP。安装包把 `mns.exe` 放在 `mns-gui.exe` 同目录，不修改 PATH。
加 `-SkipBuild` 复用已有 release 产物，`-PortableOnly` 只出 ZIP。

### Test a change
```bash
cargo build --release
# Test the specific command you changed
mns portfolio
mns history
```

<!-- terrain:begin env-overview v4 -->
## AI 工程环境（Terrain）

本仓库由 Terrain 配置了 AI 工程环境。Coding Agent 请遵循以下约定：

- **知识资产**位于本仓库 **`.terrain/`**（Agent 友好的知识资产、人类友好的知识库、私域知识、源码索引；可随 Git 协作）
- **项目登记**在本地 `~/.terrain/registry.json`（仅记录仓库路径，不含知识正文）
- **Skills** 位于 `.agents/skills/` 与 `.claude/skills/`（由 Terrain 注入，可按需重新集成）
- **Agent 工具**约定在 `~/.terrain/bin/`（`rtk` / `codegraph` / `terrain`）；可选本地清单 `.terrain/env/agent-tools.json`（不入库）
- **无 Terrain 安装**时：RTK / CodeGraph 可降级为 `bunx` / `npx`（见 `rtk-skill`、`codegraph-skill`）
- **工作流**：先读知识 → 再查关系 → 最后读源码；shell 输出优先走 RTK
<!-- terrain:end env-overview -->

<!-- terrain:begin knowledge-guide v4 -->
## Terrain 知识资产

Coding Agent **必须先加载** `terrain-knowledge-skill`，并按其中分层策略查询 **`.terrain/`**（仓库内路径，非全局目录）。

| 层级 | 路径 | 何时使用 |
|------|------|----------|
| Agent 友好 | `.terrain/agent/context.md` | 模块划分、核心流程、系统边界 |
| 私域 | `.terrain/knowledge/` | 业务术语、内部框架/API/脚手架 |
| 人类友好 | `.terrain/human/` | Litho 人类友好的知识库（可选参考） |
| 源码 | `.terrain/agent/repomix.md`（见 `repomix-context-skill`） | 实现细节（本地索引，不入库） |
| 关系 | codegraph CLI（见 `codegraph-skill`） | 调用链、依赖关系、影响分析 |

**原则**：先宏观后微观；优先读已生成文档，再 grep 源码索引。

## 知识保鲜（必读）

1. 回答架构/模块问题前，优先执行 `~/.terrain/bin/terrain tools freshness --project <slug>`（或 `bunx @terrain-ai/cli tools freshness --project <slug>`）——该命令会按需重算并回写 `.terrain/.meta/freshness.json`，**不要**只静态读取该文件：它是本地缓存的快照，只在有人显式触发重算时才会更新，可能已经落后于当前 HEAD。CLI 不可用时才降级为直接读取该文件。
2. `freshness_score < 70` 时：不得仅凭 `agent/context.md` 下结论，须用 `grep repomix` 或 `codegraph` 交叉验证
3. `freshness_score < 50` 时：宏观架构上下文不可信，以 repomix 源码切片为准
4. 发现矛盾时的优先级：**repomix 源码 > codegraph > agent/context.md > human/**
5. `knowledge/` 私域文档视为人为维护；若 `refs` 指向的源码路径已删除，应降权处理
6. **CodeGraph 的 `<cg> status` 可能误报"最新"**（观察到索引 10 天未更新、期间 24 个提交改了源码，`status` 仍报正常，`query` 却查不到新符号）。做 impact/callers 分析前，先跑 `~/.terrain/bin/terrain tools codegraph-drift --project <slug>` 做独立的基于 git 的交叉验证；`likely_stale: true` 时先 `<cg> sync` 再查询（见 `codegraph-skill`）。
<!-- terrain:end knowledge-guide -->

<!-- terrain:begin skills v2 -->
### 可用 Skills

| Skill | 用途 |
|-------|------|
| `terrain-knowledge-skill` | `.terrain/` 知识分层与查询顺序（先读） |
| `repomix-context-skill` | grep/读取 `repomix.md` 源码切片 |
| `codegraph-skill` | 符号关系；`~/.terrain/bin/codegraph` 或 `bunx codegraph` |
| `rtk-skill` | 冗长 shell 加 rtk 前缀；`~/.terrain/bin/rtk` 或 `bunx @terrain-ai/rtk` |

加载顺序建议：knowledge → codegraph / repomix → rtk（执行命令时）。
<!-- terrain:end skills -->

<!-- terrain:begin tools v3 -->
### 工具链

| 工具 | 约定路径 | 无 Terrain 时降级 |
|------|----------|-------------------|
| RTK | `~/.terrain/bin/rtk` | `bunx @terrain-ai/rtk` 或 `npx @terrain-ai/rtk` |
| CodeGraph | `~/.terrain/bin/codegraph` | `bunx codegraph` 或 `npx codegraph` |
| Terrain CLI | `~/.terrain/bin/terrain` | `bunx @terrain-ai/cli` 或 `npx @terrain-ai/cli` |
| 知识文件 | `.terrain/` 仓库内路径 | 直接 Read/Grep，无需 CLI |

| 场景 | 用法 |
|------|------|
| 架构、私域知识 | 加载 `terrain-knowledge-skill` |
| 源码片段 | `repomix-context-skill`；`<rtk> grep` 搜索 pack |
| 符号关系 | `codegraph-skill`；检查 `~/.terrain/bin/codegraph` 是否存在（见 codegraph-skill） |
| git/test/build | `rtk-skill`；检查 `~/.terrain/bin/rtk` 是否存在（见 rtk-skill） |
| ACP 知识查询 | `~/.terrain/bin/terrain tools …` |
| 知识保鲜重算（自愈，勿只读静态 JSON） | `~/.terrain/bin/terrain tools freshness --project <slug>` |
| CodeGraph 独立过期检测（`<cg> status` 不可信时） | `~/.terrain/bin/terrain tools codegraph-drift --project <slug>` |

### Agent 工具解析（必读）

**一律使用约定路径**（`~/.terrain/bin/…`、`.terrain/…`），**不要**写机器相关的绝对路径（如 `/Users/…` 或 `C:\Users\…`）。

Windows 上工具部署在 `%USERPROFILE%\.terrain\bin\`（Git Bash / PowerShell 7+ 中可写为 `~/.terrain/bin/`），二进制带 `.exe` 后缀。

1. 执行前检查工具是否存在 — 见 `rtk-skill` / `codegraph-skill` 中的跨平台检查表（**不要**在 Windows 上使用 Unix 专用的 `test -x`）
2. 存在 → 用 `~/.terrain/bin/<tool> …`（词首 `~` 在 bash/zsh/Git Bash/PowerShell 7+ 会展开）
3. 不存在 → RTK / CodeGraph 用上表 `bunx` / `npx` 降级；Terrain CLI 请用户通过桌面应用操作
4. 可选参考：`.terrain/env/agent-tools.json`（本地生成、不入库），内容与约定路径一致

**不要**把 manifest 里的 `~` 路径赋给变量再引号调用（`"$VAR"` 不会展开 `~`）。直接写 `~/.terrain/bin/rtk` 或选用 `bunx` 前缀。

### RTK 要点（必读 `rtk-skill`）

- **必须显式**加 rtk 前缀 — Terrain 不启用 `rtk init` 全局 hook
- 内置 Read/Grep 不会自动走 RTK — 大文件用 `<rtk> read`，搜索用 `<rtk> grep`

**注意**：不要运行 `codegraph install` 或 `rtk init`（已由 Terrain + Skills 配置）。
<!-- terrain:end tools -->

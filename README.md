# NTRbuddy

在 GitHub Releases 下载 Windows 和 macOS 安装包。[NTRbuddy Releases](https://github.com/luyiheng1111/NTRbuddy/releases/latest)

把 **CodeBuddy 官方模型**接进 Claude Code / 其它支持 Anthropic、OpenAI 协议客户端的网关工具。
基于 **workbuddy-switch** 的架构做二次开发，目标形态是桌面 App，不需要再单独跑一个后台脚本。

本项目包含基于 [changexbc/workbuddy-switch](https://github.com/changexbc/workbuddy-switch) 修改的代码。该上游项目采用 MIT License；其版权声明及完整许可证文本见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。本项目中的新增代码与上游代码分别适用各自声明的许可。

---

## 1. 项目目标

做一个桌面软件，对外暴露两种协议的模型网关：

| 用途 | 地址 |
|---|---|
| Anthropic 协议 | `POST /v1/messages` |
| OpenAI 协议 | `POST /v1/chat/completions` |
| 模型清单 | `GET /v1/models` |
| 健康检查 | `GET /health` |
| 可视化控制台 | `/ui`（当前 Node 版已有，迁移后并入 Tauri 窗口） |

客户端（Claude Code、CC Switch、CodeBuddy CLI 等）只要把 `Base URL` 指向本机这个地址，
填任意 API Key，就能调用 CodeBuddy 官方的 16 个模型。

**核心价值是账号池轮换**：7 个账号的 token 轮换使用，遇到 401/402/429/5xx 或额度用尽（业务码
`6004`）自动换下一个号，失败账号冷却 60 秒，单请求最多尝试 4 次。

---

## 2. 当前状态（重要：已验证可运行）

**已经有一个完整可用的 Node 版网关**，位于 `codebuddy-gateway/`。它是参考实现，逻辑已经验证过，
迁移到 Rust 时的行为必须与它对齐。这个版本不是最终形态，但它证明了整条链路是通的。

### 2.1 Node 版网关文件

```
codebuddy-gateway/
├── server.mjs      # 网关后端，约 1050 行，零依赖 Node ESM
├── ui.html         # 可视化控制台，六面板，无外部依赖
├── config.json     # 配置
├── start.sh        # 启动脚本
├── stop.sh         # 停止脚本
├── gateway.log     # 运行日志
└── README.md       # 使用说明
```

### 2.2 已经验证过的测试矩阵（11/11 通过）

- `/health`、`/v1/models`（16 个）
- OpenAI 流式 + 非流式
- Anthropic 流式（事件序列完整，`message_start` → `message_stop`）+ 非流式（`end_turn`）
- 工具调用：正确返回 `{"city":"北京"}`，`stop_reason: tool_use`
- 多轮工具结果回传（`tool_result`）
- system 消息
- 长上下文（8.4K 字符中间捞针，精确命中）
- 8 路并发，全部非空
- 未知模型回落默认模型
- Claude Code 端到端：`--print` 正确；`--allowedTools Read` 读到真实文件返回正确内容

### 2.3 控制台功能（Node 版已实现并实测）

六个面板：概览 / 账号池 / 模型 / 对话测试 / 请求日志 / 设置。
对话面板支持 OpenAI、Anthropic 协议切换，支持流式。
设置面板可改默认模型、思考内容处理方式、换号次数。

---

## 3. 已反解并验证的 CodeBuddy 官方接口（迁移时必须保持一致）

这是本次项目最重要的技术资产，已经实测验证，**不要再猜**。

### 3.1 接口

```
POST https://copilot.tencent.com/v2/chat/completions
Header: authorization: Bearer <access_token>
```

**只支持流式**。非流式请求返回：

```json
{"code":11101,"msg":"Non-stream chat request is currently not supported"}
```

流式返回标准 OpenAI `chat.completion.chunk` SSE。网关对 `stream:false` 的客户端也是内部走流式再聚合。

**国际站变体**：`https://www.codebuddy.ai/v2`（`workbuddy-switch` 通过 `AI_CLI_OPENAI_BASE_URL` 导出）。
注意必须带 `/v2`，直接写 `CODEBUDDY_BASE_URL=https://www.codebuddy.ai` 会打到
`/chat/completions` 并返回 nginx `405 Not Allowed`。

### 3.2 模型 ID

**模型 ID 就是 IDE 截图里 16 个模型显示名的小写连字符形式**（不是猜的 GPT 风格名字）。
全部实测 HTTP 200：

```
hy4, hy4-flash, hy4-preview, hy4-preview-f,
step-5-preview, space-bunny,
deepseek-v4.1-flash, deepseek-v4-pro,
glm-5.3, glm-5.3-flash, glm-5.2,
kimi-k3.1-pro, kimi-k3, kimi-k2.8-preview,
minimax-m3.1-flash, mimo-v2.6-pro
```

注意：早先用 `claude-sonnet-4-5`、`gpt-5-pro`、`glm-5.3-flash-free` 这类名字，
返回 `{"code":11102,"msg":"model [x] service info not found"}`。**真实 ID 见上表。**

### 3.3 响应里的额度信息

上游响应携带 `usage.quota` 对象：

```json
{"model":"...","percent":...,"reset_at":...,"shared_models":...}
```

### 3.4 SSE 与工具调用细节

- 上游会发 `reasoning_content` delta，客户端不认思考块时默认丢弃（`reasoning: "drop"`）。
- 工具调用的 SSE 是**真实增量**：第一个 chunk 带完整 `name`，后续 chunk 带 `arguments` 片段，
  所有 chunk 都带 `index: 0`，需要**累加拼接**。

### 3.5 Token 池来源

桌面版从 WorkBuddy Switch 的本地账号库获取账号及令牌，不应把账号库、令牌或本机认证配置提交到仓库。

### 3.6 需要如实告知用户的风险

- 该接口是**反解**的，第三方使用很可能违反服务条款。
- 网关只绑定 `127.0.0.1`，**绝不能**绑 `0.0.0.0`。
- 本机账号库可能包含明文令牌，**不要提交进 git**。
- 比 `dsh-our-free-model` 干净：那个会伪造 UA/指纹，这里用的是真实 token。

---

## 4. 目标架构：基于 workbuddy-switch

workbuddy-switch 是一个 **Rust + Tauri 2 + React 19 + Vite + Tailwind 4** 的桌面应用，
已经实现了账号管理、签到、轮换、会话同步等。我们在这个基础上加一个**模型网关**能力，
复用它已有的账号池和轮换逻辑，这样不用单独开后台进程。

### 4.1 原项目结构

```
Cargo.toml                 # workspace，含 patch.crates-io indexmap
crates/
├── wb-switch-core/        # 核心逻辑，纯 Rust，不依赖 Tauri
│   └── src/modules/       # 账号/切换/会话/签到/轮换/限额/统计...
├── wb-switch-server/      # axum HTTP server（npm 安装形态用）
src-tauri/                 # Tauri 桌面壳
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   └── src/lib.rs         # 命令注册、后台循环、托盘
src/                       # React 前端
├── components/            # 50 个组件
├── lib/                   # 29 个工具
└── pages/                 # 5 个页面
package.json
vite.config.ts
```

### 4.2 分层约定

`wb-switch-core` 是纯 Rust 核心库，被三种宿主复用：
- 桌面 App（`src-tauri`）：通过 Tauri commands 调用
- HTTP server（`wb-switch-server`）：axum 路由直接调用
- CLI：终端命令直接调用

**网关逻辑应该放进 `wb-switch-core` 的新模块**（比如 `modules/gateway.rs`），
让桌面端和 HTTP server 都能复用，符合原项目分层。

### 4.3 上游源码

本仓库中的应用源码位于 `app/`。上游项目及其许可证信息见 [第三方许可声明](THIRD_PARTY_NOTICES.md)。

### 4.4 关键点：如何把网关并进原软件

原软件的 `src-tauri/src/lib.rs` 已经有 `spawn_background_loops`，启动时跑签到、轮换、
旅行等后台任务。**网关作为新的后台循环启动即可**：

1. 在 `wb-switch-core` 新增 `gateway` 模块，负责：
   - 读取账号池、选号轮换
   - 调用 CodeBuddy 官方接口（`reqwest` 已作为依赖存在）
   - 把 OpenAI/Anthropic 请求翻译成上游的 OpenAI 流式请求
   - 把上游 SSE 翻译成目标协议的 SSE
   - 统计、请求日志、额度查询
2. 桌面端在 `spawn_background_loops` 里启动一个本地 HTTP 监听（`axum`，端口默认 8327），
   只绑 `127.0.0.1`。
3. 前端新增一个「模型网关」页面，复用现有 UI 风格（Tailwind + Radix），
   把 Node 版控制台的六个面板用 React 重写进去。
4. 注册 Tauri command 给前端调用：查看模型、查看日志、测速、改配置、开关网关。

这样软件打开时网关自动启动，关掉软件网关自动停止，**不需要手动开脚本，也不用多开一个软件**。

---

## 5. 开发环境

构建桌面应用需要 Rust、Node.js/npm，以及 Tauri 2 对应平台的系统依赖。请参阅
[`app/docs/DEVELOPMENT.md`](app/docs/DEVELOPMENT.md) 获取开发说明。

---

## 7. 迁移与开发步骤（已全部完成，保留备查）

1. ~~**拉源码**~~：已完成，应用源码位于 `app/`。
2. ~~**建工程骨架**~~：已完成，工程在 `app/`。
3. ~~**写 core 网关模块**~~：已完成，`app/crates/wb-switch-core/src/modules/gateway.rs`。
4. ~~**接桌面端**~~：已完成，`app/src-tauri/src/gateway_host.rs`。
5. ~~**写前端页面**~~：已完成，`app/src/pages/GatewayPage.tsx`。
6. ~~**构建**~~：已完成，产出 `.app` 与 `.dmg`。
7. ~~**验证**~~：已完成，40 项 HTTP 矩阵 + Claude Code E2E 全通过。

复现构建与复测：

```bash
cd app
source "$HOME/.cargo/env"
npm install
npm run tauri build                      # 产出 App

# 无 GUI 复测（避开 Node 版的 8327）
cargo build -p wb-switch-server
./target/debug/wb-switch gateway --port 8328 &
node tests/gate-matrix.mjs http://127.0.0.1:8328
```

---

## 8. 目录约定

```
NTRbuddy/
├── app/                 # Rust/Tauri 应用
├── codebuddy-gateway/   # Node 参考网关
├── tools/               # 网关适配与 MCP 工具
└── README.md            # 本文档
```

`app/` 内部结构（沿袭原项目分层）：

```
app/
├── src-tauri/                     # 桌面宿主（窗口 / 托盘 / 自启 / 插件）
│   └── src/
│       ├── lib.rs                 # 插件注册 + 网关 bootstrap + command 列表
│       ├── gateway_host.rs        # ★ 网关监听生命周期 + 6 个 Tauri command
│       ├── commands.rs / tray.rs / update_service.rs / instance_lock.rs
│       └── main.rs
├── crates/
│   ├── wb-switch-core/            # 纯 Rust 业务核心（不依赖 Tauri）
│   │   └── src/modules/
│   │       ├── gateway.rs         # ★ 双协议网关：协议翻译 / 轮换 / SSE
│   │       └── ...（账号、切换、签到等原有 38 个模块）
│   └── wb-switch-server/          # 无 GUI 宿主，新增 `gateway` 子命令
├── src/                           # React 前端
│   └── pages/GatewayPage.tsx      # ★「模型网关」六面板页面
├── tests/gate-matrix.mjs          # ★ 11 项测试矩阵复测脚本
└── vendor-patched/indexmap/       # 构建兼容修复（保留）
```

---

## 9. 完成状态（已交付并验证）

全部 7 个步骤已完成，桌面 App 可双击运行。

### 9.1 交付物

| 产物 | 路径 |
|---|---|
| macOS App | `app/target/release/bundle/macos/NTRbuddy.app` |
| DMG 安装包 | `app/target/release/bundle/dmg/NTRbuddy_<版本>_aarch64.dmg` |
| 可复测脚本 | `app/tests/gate-matrix.mjs` |

### 9.2 关键实现说明

1. **包名与标识**：`productName=NTRbuddy`、`identifier=com.lyh.codebuddy-ntr`、
   lib `codebuddy_ntr_lib`、窗口标题与 `index.html` 品牌文案同步。
2. **剥离 agent-companion**：原项目 `vendor/agent-companion`（291 文件）与网关无关，
   整套移除——`Cargo.toml` 依赖、`companion.rs`、托盘菜单项、3 个 Tauri command、
   `src/` 下的悬浮窗组件与 `use-companion-enabled`、`prepare-*.mjs` 构建脚本。
   同时把 `tauri.conf.json` 的 `externalBin`、`createUpdaterArtifacts` 一并去掉。
3. **保留 `[patch.crates-io] indexmap`**：新版 Rust 上 `autocfg` 探测失败的构建兼容修复。
4. **网关核心** `crates/wb-switch-core/src/modules/gateway.rs`（约 1900 行）：
   - `anthropic_to_openai` / `openai_payload`：双协议请求翻译（system、tool_use、
     tool_result、图片、stop_sequences、tool_choice）
   - `call_with_rotation` + `candidate_order`：从 `~/.codebuddy-rotate/state.json`
     的激活账号起轮换，401/402/403/429/5xx 与业务码 6004/11103 换号，60 秒冷却，
     最多 `max_attempts` 次
   - `anthropic_sse` / `collect_as_anthropic`：OpenAI chunk → Anthropic 事件流
     （`message_start` → `content_block_*` → `message_delta` → `message_stop`），
     工具参数按 index 累加拼接
   - `collect_as_openai` / `openai_sse`：非流式聚合与流式透传
   - 配置为**覆盖合并**语义（对齐 Node `{...DEFAULTS, ...saved}`），并兼容
     Node 版 camelCase 键名；`models` 缺省自动用内置 16 个
   - `max_tokens` 下限 4096 / 上限 32000；未知模型按档位映射后回落默认
   - 只绑 `host` 配置项（默认 `127.0.0.1`）
5. **桌面宿主** `src-tauri/src/gateway_host.rs`：`OnceLock` 单例持有
   `GatewayState`，`bootstrap()` 在 setup 阶段按配置起 axum；6 个 command
   （`gateway_status/overview/logs/save_config/probe/set_enabled`）；
   改端口自动重启监听；托盘新增「模型网关」勾选项。
6. **前端** `src/pages/GatewayPage.tsx`：概览 / 账号池 / 模型 / 对话测试 /
   请求日志 / 设置六面板；侧栏底部常驻网关状态位（运行指示 + 端口 + 启停）；
   对话测试面板直接 `fetch` 本机端点，走真实 HTTP 链路而非 IPC。
7. **无 GUI 宿主**：`wb-switch-server` 新增 `gateway` 子命令
   （`wb-switch gateway --port 8328`），便于无窗口复测。

### 9.3 复测结果

**HTTP 测试矩阵 40 项全部通过**（对桌面 App 实测，`node tests/gate-matrix.mjs`）：

| 项 | 结果 |
|---|---|
| 1. `/health` + `/v1/models`（16 个模型） | ✅ |
| 2. OpenAI 流式（含 `[DONE]`） | ✅ |
| 3. OpenAI 非流式（`finish_reason`） | ✅ |
| 4. Anthropic 流式（事件序列完整、start/stop 配对） | ✅ |
| 5. Anthropic 非流式（`end_turn`） | ✅ |
| 6. 工具调用（`tool_use`，`{"city":"北京"}`） | ✅ |
| 7. 多轮工具结果回传（`tool_result`） | ✅ |
| 8. system 消息 | ✅ |
| 9. 长上下文捞针（8415 字符，精确命中） | ✅ |
| 10. 8 路并发 | ✅ 8/8 |
| 11. 未知模型回落默认 | ✅ |
| 附. 控制台 API（overview / logs / probe） | ✅ |

**Claude Code 端到端**（2.1.331，`ANTHROPIC_BASE_URL=http://127.0.0.1:8328`）：

- `--print "只回复四个字：全部通过"` → 返回「全部通过」✅
- `--allowedTools Read --print` 读 `README.md` → 返回 `# NTRbuddy`（与真实首行一致）✅

**其他**：`cargo test --workspace` 838 通过（含 8 个新增网关单测）；
`npm test` 68 通过；`tsc --noEmit` 无错误。

### 9.4 已知限制

- 网关控制台页面 `/ui` 未移植（原 Node 版是独立 HTML，Rust 版改由 App 内
  React 页面承载）；`/health` 仍返回 `console: "/ui"` 以兼容探测，但该路径
  不提供页面。
- 上游接口是反解的，随时可能变化；只监听回环地址，**不要**改成 `0.0.0.0`。

---

## 10. 关于 Node 版网关的处置

迁移完成后，`codebuddy-gateway/` 作为**参考实现保留**（逻辑基准和回归对照），
但最终交付的是 Rust/Tauri 桌面 App。Rust 版已通过全部复测，可作为替代方案使用。

## CodeBuddy Code headless → OpenAI / Anthropic（桌面网关）

桌面版模型网关通过独立的 `codebuddy -p` 非交互命令执行请求，不再使用 `buddycn --acp`。这条路径不需要打开 CodeBuddy IDE。需要安装并登录 CodeBuddy Code CLI；默认工作区为 `~/.wb-switch/workspace`，可以通过 `CODEBUDDY_HEADLESS_WORKSPACE` 修改。CLI 的工具权限遵从本机权限策略，网关不使用 `--dangerously-skip-permissions`。

支持 Anthropic Messages、OpenAI Chat Completions 和 OpenAI Responses API。每个请求可在 `model` 字段中指定 CodeBuddy CLI 支持的模型；`auto` 与 `codebuddy-acp` 是兼容别名，都会使用网关默认模型。模型清单可通过 `GET /v1/models` 查询。桌面版端口由 `~/.wb-switch/gateway-config.json` 配置，当前默认值以应用设置页显示为准。

也可以脱离桌面 App 单独启动适配器用于联调：

```bash
CODEBUDDY_HEADLESS_WORKSPACE="$PWD" node tools/codebuddy-headless-openai-gateway.mjs
```

独立适配器默认监听 `http://127.0.0.1:8330`，提供 `GET /health`、`GET /v1/models`、`POST /v1/chat/completions`、`POST /v1/responses` 和 `POST /v1/messages`。API Key 可由 `ACP_OPENAI_API_KEY` 设置；服务只绑定回环地址。

DSH 使用 OpenAI Responses 时，API Base URL 填写 `http://127.0.0.1:<网关端口>/v1`（例如 `http://127.0.0.1:8328/v1`），不要把 `/responses` 加进 Base URL；协议选 OpenAI Responses，模型可选 `auto` 或任一实际模型 ID。`auto` 和旧别名 `codebuddy-acp` 都映射到网关默认模型。

Anthropic Messages 已通过 `/v1/messages` 非流式与流式实测。Anthropic SDK/客户端若接受 Base URL 并自动追加 `/v1/messages`，填 `http://127.0.0.1:<网关端口>`；若客户端要求完整请求地址，则填 `http://127.0.0.1:<网关端口>/v1/messages`。也兼容以 `/v1` 为 Base URL 并追加 `/messages` 的客户端。使用 `x-api-key`（可填任意非空值，若网关未配置自己的 API Key）和 `anthropic-version: 2023-06-01`。模型可填 `auto` 或任一实际模型 ID。

网关调用日志按月写入 `~/.wb-switch/gateway-logs/YYYY-MM.jsonl`。每行包含协议、模型、状态、耗时、CLI 返回的真实 input/output/cache usage、credits 和错误摘要；不会写入对话正文、API Key 或请求头。


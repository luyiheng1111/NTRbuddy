# CodeBuddy 官方模型网关

把 CodeBuddy CLI 的官方模型（混元 Hy4、DeepSeek、GLM、Kimi、MiniMax、MiMo 等）暴露成本地
**OpenAI / Anthropic 双协议** HTTP 服务，供 CC Switch、Claude Code、Codex 或其他任意客户端使用。

零依赖，只用 Node 内置模块。

---

## 快速开始

```bash
cd ~/.codebuddy-gateway
./start.sh          # 启动（已在跑则只报状态）
./stop.sh           # 停止
```

**打开控制台：** <http://127.0.0.1:8327/ui>

启动后：

| 用途 | 地址 |
|---|---|
| **可视化控制台** | `http://127.0.0.1:8327/ui` |
| 健康检查 | `http://127.0.0.1:8327/health` |
| 模型清单 | `http://127.0.0.1:8327/v1/models` |
| OpenAI 协议 | `POST http://127.0.0.1:8327/v1/chat/completions` |
| Anthropic 协议 | `POST http://127.0.0.1:8327/v1/messages` |

---

## 控制台

六个面板：

- **概览** —— 请求数、token 用量、可用账号、运行时长；7 个账号的冷却状态一屏看完；
  底部直接列出 Claude Code / CC Switch / OpenAI 的接入参数，复制即用。
- **账号池** —— 每个账号的成功/失败次数、最近使用时间、最近错误。冷却中的显示倒计时。
- **模型** —— 16 个模型按调用量排序，带「测速」按钮，点一下就知道当前账号能不能用、
  延迟多少、走的是哪个号。
- **对话测试** —— 直接在界面里试模型，可在 OpenAI / Anthropic 两种协议间切换，
  支持流式，显示耗时和 token。排查链路问题不用开终端。
- **请求日志** —— 最近 200 条请求，含协议、模型、是否流式、消息数、走哪个账号、
  token 消耗、耗时、错误信息。
- **设置** —— 改默认模型、思考内容处理方式、换号次数，写回 `config.json` 立即生效。

页面每 3 秒自动刷新。改 `ui.html` 后刷新浏览器即可，不用重启网关。

---

## 接进 Claude Code

```bash
export ANTHROPIC_BASE_URL="http://127.0.0.1:8327"
export ANTHROPIC_AUTH_TOKEN="dummy"          # 网关未开鉴权时随便填
export ANTHROPIC_MODEL="deepseek-v4.1-flash"
export CLAUDE_CODE_DISABLE_UNKNOWN_MODEL_WINDOW_ENFORCEMENT=1   # 消除"模型未识别"警告
```

或用命令行参数：

```bash
claude --model deepseek-v4.1-flash "帮我看看这个仓库"
```

## 接进 CC Switch

在 CC Switch 里新增一个 Claude 供应商：

```
Base URL:  http://127.0.0.1:8327
API Key:   dummy          （或你在 config.json 里设置的 key）
Model:     deepseek-v4.1-flash
```

然后就能和已有的 Trae / relayrouter 配置并列切换。

## 接进任何 OpenAI 客户端

```
Base URL:  http://127.0.0.1:8327/v1
API Key:   dummy
Model:     deepseek-v4.1-flash
```

---

## 可用模型

以下 16 个已在 2026-11 实测返回 HTTP 200（就是 CodeBuddy IDE 里那份列表）：

| 模型 ID | 说明 |
|---|---|
| `hy4` / `hy4-flash` / `hy4-preview` / `hy4-preview-f` | 腾讯混元 Hy4 系列 |
| `step-5-preview` | 阶跃 Step-5 |
| `space-bunny` | Space-Bunny |
| `deepseek-v4.1-flash` / `deepseek-v4-pro` | DeepSeek V4 |
| `glm-5.3` / `glm-5.3-flash` / `glm-5.2` | 智谱 GLM |
| `kimi-k3.1-pro` / `kimi-k3` / `kimi-k2.8-preview` | 月之暗面 Kimi |
| `minimax-m3.1-flash` | MiniMax |
| `mimo-v2.6-pro` | 小米 MiMo |

`deepseek-v4.1-flash` 是默认模型（配置里的 `defaultModel`）。认不出的模型名会自动回落到它。

---

## 账号池与自动轮换

token 直接读 `~/.wb-switch/accounts.json`（就是你 workbuddy-switch 管的那份），
所以**切换账号不用重启网关**。

- 起点是 `~/.codebuddy-rotate/state.json` 里的当前激活账号
- 遇到 429 / 401 / 403 / 5xx，或业务码 `6004`（额度用尽），自动换下一个账号重试
- 失败账号进入 **60 秒冷却**，期间跳过
- 单次请求最多尝试 4 个账号（`maxAttempts`）
- 全部账号都不可用时，回退到 `~/.codebuddy-rotate/helper.cjs`

---

## 配置

编辑 `config.json`：

```jsonc
{
  "port": 8327,
  "key": "",                       // 非空则要求客户端带这个 key
  "defaultModel": "deepseek-v4.1-flash",
  "reasoning": "drop",             // drop 丢弃 | text 并入正文
  "maxAttempts": 4,
  "models": ["..."],
  "modelMap": {}                   // 显式别名，如 {"claude-sonnet-4-5": "deepseek-v4-pro"}
}
```

改完重启生效。

### `reasoning` 说明

上游多数模型会先吐 `reasoning_content`（思考过程）。

- `drop`：丢弃，只返回正文（**推荐**，Claude Code 这类客户端不认思考块）
- `text`：并入正文一起返回

注意：如果 `max_tokens` 给得太小，思考会先把额度吃光导致正文为空。网关已设 **4096 下限**兜底。

---

## 已通过的测试

| 项目 | 结果 |
|---|---|
| OpenAI 非流式 / 流式 | ✅ |
| Anthropic 非流式 / 流式（事件序列完整） | ✅ |
| Anthropic 工具调用（`tool_use`） | ✅ 正确返回 `{"city":"北京"}` |
| 多轮工具结果回传（`tool_result`） | ✅ 能基于结果继续回答 |
| system 消息 | ✅ |
| 长上下文（8.4K 字符中间捞针） | ✅ 精确命中 |
| 模型名回落 | ✅ 未知模型走默认 |
| Claude Code 端到端 | ✅ `--print` 与 Read 工具均正常 |
| 7 账号并发 | ✅ 无失败 |
| 控制台六个面板 | ✅ 数据实时、测速可用、配置可存 |

---

## 控制台 API

控制台自己用的接口，也可以直接用：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/overview` | 统计、账号池、模型用量、配置 |
| GET | `/api/logs` | 最近 100 条请求记录 |
| POST | `/api/probe` | `{"model":"hy4-flash"}` 探活并返回延迟 |
| POST | `/api/config` | 改 `defaultModel` / `reasoning` / `maxAttempts` |

---

## 注意事项

**1. 这不是腾讯官方支持的用法。** 端点是从 CodeBuddy CLI 逆向出来的
（`copilot.tencent.com/v2/chat/completions`，只接受流式）。腾讯随时可能改协议或加校验。

**2. 服务条款风险。** 第三方客户端调用官方模型，大概率不在许可范围内。你的账号是教育公益版，
被风控的话影响直接。请自行评估。

**3. 只监听 127.0.0.1。** 不要改成 `0.0.0.0`——那等于把你 7 个账号的额度开放给整个局域网。

**4. token 明文存在 `~/.wb-switch/accounts.json`。** 别让这个文件进 git。

**5. 上游只支持流式。** 非流式请求由网关聚合后再返回，所以 `stream: false` 会比流式慢一些
（要等全部生成完）。

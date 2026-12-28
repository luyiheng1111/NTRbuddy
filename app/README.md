# NTRbuddy

WorkBuddy、CodeBuddy IDE、CodeBuddy CLI 与 VS Code CodeBuddy 插件账号切换桌面 App（Tauri），四者均支持国内版 / 国际版，并提供积分到期与 Token 用量监控。

<p align="center">
  <img src="public/icon-transparent.png" alt="NTRbuddy 图标" width="128" />
</p>

多账号共享登录态，一键切换 WorkBuddy 登录账号。**会话复制**：把当前账号的会话以新 id 复制给目标账号，源账号数据不受影响，云端归属目标账号。**关联会话**：复制过的会话会自动建立跨账号关联，集中查看各账号副本状态，并把新增内容同步过去。

源码仓库：[luyiheng1111/NTRbuddy](https://github.com/luyiheng1111/NTRbuddy)。

## 快速开始

前往 [NTRbuddy GitHub Releases](https://github.com/luyiheng1111/NTRbuddy/releases/latest) 下载对应平台的安装包：

| 平台 | 安装包 | 安装方式 |
| --- | --- | --- |
| macOS Apple Silicon（M 系列，arm64） | `NTRbuddy_<版本>_aarch64.dmg` | 打开 DMG，将 `NTRbuddy.app` 拖入「应用程序」 |
| Windows x64 | `NTRbuddy_<版本>_x64-setup.exe` | 运行安装程序并按提示完成安装 |

macOS 首次启动若提示无法验证开发者，先在 Finder 中按住 Control 点击应用并选择「打开」，或前往「系统设置 → 隐私与安全性」选择「仍要打开」。仅当安装包来自上述官方 Releases、且系统仍提示「已损坏」时，再执行：

```bash
xattr -rd com.apple.quarantine "/Applications/NTRbuddy.app"
```

应用能启动但切换账号时提示无权限，请参阅下方 [macOS 权限说明](#macos-权限说明)。

另有 npm / webui 版本可在浏览器中使用，见文末 [npm / webui 版本](#npm--webui-版本)。

## 功能

| 模块 | 说明 |
| --- | --- |
| 账号管理 | OAuth 扫码登录、导入导出账号、删除账号 |
| 账号切换 | 一键切换 WorkBuddy 登录账号，切换过程实时显示进度 |
| 会话复制 | 把当前账号勾选的会话复制给目标账号，源账号数据不受影响 |
| 关联会话 | 复制过的会话自动建立跨账号关联；按客户端集中查看同一会话在各账号中的副本状态，支持增量同步、分歧处理与新增 / 解除关联 |
| 积分到期查询 | 自动查询每个账号的积分剩余量与到期时间；7 天内到期高亮，并按紧迫程度排序、标注「建议优先使用」 |
| 积分统计 | 汇总官方请求用量：总览、近 30 天趋势、模型分类、账号消耗与请求明细 |
| Token 统计 | 按来源查看 Token 总览与趋势，含构成占比、活跃热力图、项目/模型 Top 10 与会话排行 |
| CodeBuddy CLI | 与 WorkBuddy 复用同一账号库，默认账号独立，切换后新启动的 CLI 会话使用新账号 |
| WorkBuddy Code（原 CodeBuddy IDE） | 可在 IDE 切号弹窗复制旧版和 5.x 原生会话，或同步已关联的会话。CLI 和 WorkBuddy 桌面端独立管理 |
| VS Code CodeBuddy 插件 | 支持切换 VS Code 内的 CodeBuddy 插件账号；VS Code 运行时可自动关闭并在写入后重新打开 |
| JetBrains IDE 插件 | 支持切换 IntelliJ IDEA / PyCharm 内的 CodeBuddy 插件账号，一次切换写入所有装了插件的 IDE；IDE 运行时可自动关闭并在写入后重新打开 |
| 插件会话复制 | 切换插件账号时，可把当前插件账号的会话复制给目标账号（加法，源账号不变） |
| 自动轮换 | 支持仅临期优先，或在没有临期积分时优先使用指定账号的月度额度。有 CLI 会话运行时暂停切换 |
| 自动检查更新 | 默认检查 GitHub 正式版，通过侧栏、设置页和托盘查看更新 |
| 会话悬浮窗 | 桌面版内置 Agent Companion 悬浮栏，在桌面集中显示 Codex / WorkBuddy / CodeBuddy / Codeg 会话的运行中 / 待确认 / 已完成状态；悬停查看详情，支持跳转时点击回到原会话，托盘可临时隐藏 |
| 权限检测 | macOS 授权引导（App 管理 / 完全磁盘访问拖拽授权 + 自动检测） |

## 支持的工具

| 工具 | 账号切换 | 会话复制 | 自动关闭重开 | 自动轮换 | 悬浮窗监听 |
| --- | :---: | :---: | :---: | :---: | :---: |
| WorkBuddy | ✅ | ✅ | ✅ | — | ✅ |
| CodeBuddy IDE | ✅ | ✅ | ✅ | — | ✅ |
| CodeBuddy CLI | ✅ | — | — | ✅ | — |
| VS Code CodeBuddy 插件 | ✅ | ✅ | ✅ | — | ✅ |
| JetBrains IDE 插件（IDEA / PyCharm） | ✅ | — | ✅ | — | — |

✅ 表示支持，— 表示不支持。设置 →「支持工具」可按客户端逐个开启 / 关闭入口；关闭后该端入口与状态轮询一并隐藏，不影响账号库与其它端；JetBrains 端默认关闭，可在设置中随时打开。

手动切换 CodeBuddy CLI 账号时会先关闭正在运行的 CLI，当前会话会中断且不会自动重开。自动轮换遇到运行中的 CLI 会话会推迟切换。

### 会话悬浮窗（Agent Companion）

桌面版内置 [Agent Companion](https://github.com/changexbc/agent-companion) 悬浮栏：把各 AI Agent 的任务状态集中到桌面，一眼看出谁还在运行、谁需要你确认，支持跳转时点击即可回到原会话；悬浮栏可拖动调整位置，托盘可随时显示 / 隐藏。

| 监听来源 | 跳转到指定会话 | 点击后的行为 |
| --- | :---: | --- |
| Codex（Desktop / CLI） | ✅ | 打开 Codex Desktop 中的指定任务 |
| WorkBuddy（国内版 / 国际版） | ✅ | 打开对应版本中的指定对话 |
| CodeBuddy IDE（国内版 / 国际版） | — | 有工程路径时打开工程，否则只唤起 CodeBuddy |
| CodeBuddy VS Code 插件 | — | 尝试打开会话所属的 VS Code 工程，无法确定时只唤起 VS Code |
| Codeg | ✅ | 打开 Codeg 中的指定聊天会话 |

各来源都会显示运行中 / 待确认 / 已完成状态；CodeBuddy CLI 与 JetBrains 插件不在监听范围内。开启方式：左下角悬浮窗图标，或设置 → Agent Companion；首次使用在「悬浮窗设置」中完成接入（依赖对应客户端的 Hooks / Webhook），监听来源与外观样式也在那里调整。

网页演示里的悬浮栏：一个已完成的 Codex 会话与一个失败的 WorkBuddy 会话，各自弹出信息卡（截自[在线演示](https://changexbc.github.io/agent-companion/)，数据为虚构）。

![Agent Companion 悬浮栏演示：已完成与失败两种状态各自弹出信息卡](docs/images/agent-companion-demo-rail.png)

更多说明与独立版见 [Agent Companion 仓库](https://github.com/changexbc/agent-companion) · [在线演示](https://changexbc.github.io/agent-companion/)

## 使用

1. **添加与导出账号**：账号页 →「OAuth 扫码登录」「导入备份」；「导出」可将勾选账号备份为 JSON
2. **切换账号与账号信息**：账号卡片 →「切换」，可勾选复制当前会话；「账号信息」可给账号添加备注，并选择卡片上显示账号名 / 手机号 / 备注
3. **查看积分与统计**：账号页自动查询各账号积分到期情况，点「刷新积分」手动更新；侧栏进入「积分统计」「Token 统计」查看用量明细
4. **切换各客户端账号**：CodeBuddy CLI、CodeBuddy IDE、VS Code CodeBuddy 插件均可在账号卡片一键切换；CodeBuddy IDE 与 VS Code 插件支持在弹窗中勾选复制当前账号的会话。CodeBuddy IDE 首次使用前需先手动打开并登录一次
5. **管理关联会话**：侧栏「关联会话」按客户端查看同一会话在各账号中的副本状态，把新增内容增量同步到目标账号、处理内容分歧；「新增关联会话」可把会话复制到新账号并建立关联
6. **开关各端入口**：设置 →「支持工具」可按客户端逐个开启 / 关闭入口；关闭后该端在账号页隐藏、不再轮询状态，不影响账号库。JetBrains 端默认关闭
7. 在「设置 → CodeBuddy CLI 自动轮换」展开「启用自动轮换」，选择轮换策略并开启开关
8. 在「设置 → 自动更新」查看上次检查时间、手动检查更新或关闭自动检查。

### 自动检查更新

桌面版默认在启动约 5 秒后检查一次 GitHub 正式版，之后每 30 分钟检查一次，连接失败时约 5 分钟后重试。手动检查会重新计时。关闭「自动检查更新」后，仍可点击「检查更新」。

发现新版本时，前台窗口会显示「查看更新」提醒，后台运行时会尝试发送系统通知。错过提醒可以点击左下角的「新版」按钮，或从托盘和设置页查看。

点击「打开 GitHub 下载页」后，按系统选择 Windows x64 安装程序或 Apple Silicon 磁盘映像。只有发布方提供与当前平台和目标版本匹配的签名更新包时，才会出现应用内下载选项。应用会校验下载包的签名，等你确认重启后再安装。

### CodeBuddy CLI 自动轮换

旧配置默认沿用「仅临期优先」。如需优先消耗教师账号的当月额度，选择「临期优先＋指定账号优先」，在「优先账号」里勾选对应账号。名单按本地账号 ID 保存，改昵称或切回「仅临期优先」都会保留勾选。

1. 先在全部账号中查找**临期积分**，优先使用紧迫阈值内最早到期的有效积分。默认窗口为 72 小时，已过期、尚未生效或余额为零的包不参与。
2. 没有临期积分时，比较**指定账号的月度额度**，优先使用最早重置的额度。同一天重置时尽量留在当前账号。企业配额按接口的周期重置时间判断，个人套餐按已识别的基础用量商品码和周期结束时间判断。购买、奖励等余额不会让已用完月度额度的账号继续享有这一优先级。
3. 前两类都不可用时，使用**普通积分**。保留仍有有效积分的当前账号，否则选择其他可用账号。月度额度恢复后会重新参与优先选择。

「仅临期优先」只执行第一步。默认每 5 分钟检查一次，切换后冷却 120 分钟。有运行中的 CLI 会话时推迟切换。到期差异阈值（默认 24 小时）只在同级内比较。最小剩余积分按当前优先级的有效积分计算，默认 0。自动轮换只选择账号，账号内各积分包的扣减顺序由服务端决定。

![自动轮换设置示例，使用模拟账号](docs/images/auto-rotate.png)

## 界面预览

### 管理 WorkBuddy 与 CodeBuddy 账号

账号卡片集中展示登录状态、积分余额和到期资源，临期积分直接标注在对应卡片内，并按紧迫程度优先排列。

![账号管理页面（账号信息已脱敏）](docs/images/accounts-overview.png)

### 关联会话

WorkBuddy Code 在 NTRbuddy 中沿用「CodeBuddy IDE」入口。在当前账号下打开切号弹窗，进入「复制会话」即可查看 5.x 原生和旧版的可复制条数。打开复制开关后，原生对话旁会显示「5.x 原生」。只查看列表时可以直接取消，无需确认切换。

Windows 默认在 `%USERPROFILE%\.codebuddy` 读取 `codebuddy.db` 和 `projects`，macOS 默认使用 `~/.codebuddy`。有自定义目录时，确保 NTRbuddy 和 WorkBuddy Code 使用相同的 `CODEBUDDY_CONFIG_DIR`。只会列出当前登录账号的未删除会话中能确认本地正文的记录。若没有找到正文，先核对弹窗提示中的目录和登录账号，保留原始数据库和项目文件。

复制到其他账号的会话会自动建立关联：按客户端（WorkBuddy / CodeBuddy IDE / CodeBuddy 插件）集中展示同一会话在各账号中的副本状态，可把来源账号的新增内容增量同步到目标账号；出现内容分歧时选择要保留的一份，也可把会话复制到新账号并建立关联。

![关联会话页面](docs/images/session-links.png)

打开任一关联组可查看「会话关联图」：同一会话在各账号中的副本以分支图呈现，内容分歧时标出共同旧版与各自的独立更新，选定要保留的一份即可统一到其他账号。

![关联会话详情：内容分歧时的分支图](docs/images/session-links-branches.png)

### 积分统计

积分统计页展示官方请求用量、每日趋势、模型分布、账号消耗和请求明细，数据来源与更新时间会明确显示。

![积分统计页面](docs/images/credit-statistics.png)

### Token 统计

Token 统计页按来源展示 Token 总览与趋势、构成占比、活跃热力图、项目/模型 Top 10 与会话排行。

![Token 统计页面](docs/images/token-statistics.png)

## macOS 权限说明

切换账号需要写入 WorkBuddy 认证文件，macOS 要求授权「App 管理」（或「完全磁盘访问」）：

1. 首次切换报「无权限」时，点「打开系统设置」
2. 优先在 **App 管理** 里打开 workbuddy-switch 开关；若没有，则去 **完全磁盘访问** 把 workbuddy-switch 拖进带箭头的框
3. 授权后重启本应用生效；设置页「权限检测」可随时验证

## npm / webui 版本

```bash
npm i -g workbuddy-switch
workbuddy-switch              # 启动本地服务 + 自动打开浏览器
workbuddy-switch status       # 终端查看当前账号
```

界面与桌面 App 一致，功能覆盖上方全部模块，但不提供会话悬浮窗（桌面版专属）。webui 模式下的 macOS 权限由启动服务的终端进程决定；若终端已授权完全磁盘访问则无需额外操作。

## 致谢

感谢 [Linux.do](https://linux.do) 社区。

## 许可

[MIT](./LICENSE)

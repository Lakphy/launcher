# Launcher 单 daemon 职责复核

2026-12-23，基于 `f742f69` 的工作区，Launcher 0.5.5，macOS arm64。每个客户端同时只连接一台 daemon。验收编号对应[原方案](https://chatgpt.com/space/page_f5babcce12608191b7980effd4ecb28b)。下表区分实现范围和仍需实机验证的部分。

## 代码边界与回归入口

| 任务 | 场景 | 本轮核对结果 | 主要证据或复测入口 |
| --- | --- | --- | --- |
| P0-01 连接 | A1 | 进程归属、主机文件身份、连接和授权分别判断。替换连接时丢弃旧搜索、探测、配额、权限和编辑响应。 | `process.rs`、`host-files.test.ts`、两端 `daemon-api.test.ts` |
| P0-02 项目与工作树 | A2 | 三端恢复 Provider 历史也向主机登记。常规任务保存只传变更会话。旧快照不能移动项目，已登记但尚无首条消息的工作区能跨端保留。任务工作树取自主机创建回执。 | `daemon.rs`、`daemon/runtime_start.rs`、`test-daemon-workspace.ts` |
| P0-03 设置 | B1 | 以读取过的基准提交变更。桌面拒绝向旧服务整表回写，断线后的旧编辑不能自动套在新基准上。通用设置不能授予 Computer Use。 | `launcher-core/src/settings.rs`、`launcher-client/src/process.rs` |
| P0-04 运行时 | B2、B3 | 托管任务只由主机消费队列。启动、取消、后台停止和审批受任务、运行代次和轮次约束。工作目录被替换时停止派发并保留队列。 | `daemon/authority`、`daemon_offline.rs`、两端 `runtime-context.tsx` |
| P0-05 持久化 | A4、A5 | 业务数据由 daemon 保存。设备只持有内存中的未确认修改、展示偏好和连接凭据。强制退出可能丢失未送达的内容。 | `persistence/saves/tests.rs`、`editor-drafts.test.ts`、`test-daemon-workspace.ts` |
| P0-06 Git 与审批 | B4 | 提交与推送需要检查回执。自动暂存按精确文件、内容指纹和范围复核。丢弃按清单执行。移动端 Review 可暂存、取消暂存、提交、推送及丢弃。审批响应校验当前请求。 | `git_commit.rs`、`workspace.rs`、`git-review.test.ts`、`test-web-git.ts` |
| P0-07 主机选择器与链接 | A3 | 目录和资源由主机解析。三端处理文件位置，旧导航结果不能覆盖新目标。终端相对路径以会话工作目录为基准。 | `workspace/host.rs`、`host-files.test.ts`、`src/md/host.rs` |
| P1-01 传输 | C1 | 普通同机同对象可直接引用。临时内容、无路径内容及身份无法确认的设备文件进入托管目录。传输限制并发，租约保护进行中的临时目录。 | `attachments/transfers.rs`、`transfers.test.ts` |
| P1-02 标签与消息 | C2、C3 | 只向 Agent 发送路径正文。中断上传的占位不落入可恢复草稿。阻止旧快照覆盖带标签的草稿，保留已托管引用及回收宽限。 | `composer-drafts.ts`、`path-tags.test.ts`、`persistence/recovery_tests.rs` |
| P1-03 输入控件 | C2 | 三端保留插入位置，处理逆序完成、选区、表情和撤销。待上传标签被删后不能经撤销变成永久等待。 | `src/input/path_tags.rs`、`composer.tsx`、`use-path-composer.tsx` |
| P1-04 Provider、Skill、MCP | D1 | 编辑绑定原工作树与连接。可执行程序由主机解析。回环授权链接拒绝交给设备浏览器。 | `provider_editors.rs`、`provider-settings-page.tsx`、`provider-settings.tsx`、`driver/codex/requests.rs` |
| P1-05 终端 | D2 | 主机持有进程、写入权和回放缓冲，客户端区分分离与结束。缺少共享终端能力时禁用。 | `terminal/registry.rs`、`src/terminal/connection.rs`、[终端说明](terminal.md) |
| P1-06 语言、通知与服务 | D3 | 语言属设备，查询和未读状态属主机。退出或更新内置服务前，在主机停止接收新工作并复核阻塞项。取消后恢复接收。 | `src/app/quit.rs`、`server/dispatch.rs`、`test-daemon-wss.sh` |
| P2-01 内置编辑器 | A4、C4 | 打开、保存和另存都使用主机路径与版本。切换工作区时保护脏缓冲区，设备不查找外部 IDE。 | `host-text-editor.tsx`、`right-panel-git.test.tsx`、`workspace/editor_draft.rs` |
| P2-02 设备传输入口 | C4 | 系统选择器仅处理明确的设备传输。保留目录结构及空目录，未经确认不得覆盖设备文件。 | `src/app/composer/paths.rs`、`test-daemon-workspace.ts` |
| P2-03 按需预览 | E1 | 内置、独立和受管服务均使用独立预览站点，拒绝管理端口。票据单次使用，断开原连接撤销访问。 | `server/preview.rs`、`host-preview.test.ts`、`test-daemon-wss.sh` |
| P2-04 Computer Use | E2 | daemon 执行、探测桌面与程序、授予和撤销访问。开发版三端操作同一个主机任务，授权绑定连接。桌面不再用设备系统和图标推断主机应用。 | `server/computer_access.rs`、`src/app/settings.rs`、[开发版说明](computer-use.md) |
| P2-05 兼容与交付 | E3 | 逐能力判断旧版本。验证旧数据加载、迟到写入与管理端的兼容性门槛。 | [本机构建和验证记录](daemon-workspace.md#local-verification-record) |

## 兼容性复现

`scripts/test-daemon-workspace.ts` 的第二个 CLI 参数可选。提供旧版 CLI 时，脚本先在临时目录建立旧项目与含附件的草稿，关闭旧 worker，再启动当前版本。新客户端将旧附件转换为内联路径标签后，另一个连接模拟旧版整表保存。脚本验证该写入被拒绝，同时核对新草稿保持不变。

```sh
bun scripts/test-daemon-workspace.ts /path/to/current/launcher-daemon-cli /path/to/old/launcher-daemon-cli
```

本机用 0.3.8 和 0.5.5 验证了这条数据迁移路径。另行检查受管更新时，0.3.8 的空库有 5 条迁移，当前版本有 6 条。管理器在计划阶段返回 `incompatible`，保留原版本。这是回退保护，不能据此声称支持跨库版本的直接在线升级。相同迁移数的双构建测试使用隔离的 0.5.5-rc.1 测试前序版本与 0.5.5 开发构建。`scripts/test-daemon-update.sh` 的 13 项检查通过，覆盖回退、更新、重启、修复和 1,000 个会话的数据核对。没有安装系统服务或发布包。

## 本机端到端复测

2026-12-23，macOS arm64。桌面使用开发 watcher 签名并启动的 Launcher Debug。Web 使用隔离的测试工作区和独立 daemon，另一个 SDK 客户端同时读写。模拟 Pi 进程由真实的 Launcher Pi 驱动启动，记录收到的消息并按路径读文件。测试未调用外部模型。复跑命令见[验证记录](daemon-workspace.md#local-verification-record)。

| 操作 | 核对结果 |
| --- | --- |
| 桌面主机选择器 | 粘贴目录并回车，切换隐藏项，筛选并进入含中文和表情的子目录。35 个子目录从第一项开始显示，方向键移动选中项。由筛选框按 `⌘L` 全选主机路径，粘贴后点击“前往”，主机回执到达后按钮变为“打开”。按 Escape 返回首页，未登记到日常项目库。 |
| Web 选择项目和发送 | 通过主机选择器进入测试工作区，通过浏览器文件选择接口上传。检查含中文、表情和两个路径标签的消息，进程收到路径正文，无图片或文件二进制字段。 |
| Web 多端编辑 | SDK 读到 Web 未保存的主机草稿，再修改磁盘原件。Web 保存被拒，重载后仍能恢复草稿。另存副本、取消覆盖、下载、继续修改并保存，逐字节核对原件、副本与下载文件。 |
| Web 终端与 Git | 终端 `pwd` 返回主机工作目录。含空格和行号的 `./恢复副本 42.md:3` 打开内置编辑器。只暂存指定文件的 3 行，取消暂存并用 Escape 退出丢弃确认。磁盘内容保留，暂存区为空。 |

本次修复了设备慢读期间连接被提前关闭、取消阻塞读取后暂存滞留、桌面选择器加载时输入框移位和长目录初始定位错误。Web 使用应用内对话框处理另存与确认，修复窄面板中按钮及冲突提示被裁切的问题。桌面选择器优先处理路径聚焦与取消快捷键，避免触发聊天输入框聚焦或停止任务。路径拼写变化由主机重新解析。

以下 6 套脚本共通过 55 组检查。各脚本分别启动隔离服务，重复运行不重复计数。

| 脚本 | 通过项 | 重点断言 |
| --- | ---: | --- |
| `test-daemon-workspace.ts` | 6 | 10,000 个条目分 50 页。8 个连接用不同拼写登记同一目录，只有一个项目。文件与草稿各竞争 25 轮，共 50 次写入成功、350 次明确版本冲突，逐轮读回核对。整套连续通过 3 次。 |
| `test-daemon-runtime-e2e.ts` | 9 | 双端并发启动、重连、审批、队列、旧轮次取消、路径读取、工作目录被替换、真实 PTY 接管与回放。 |
| `test-daemon-transfers-e2e.ts` | 13 | 同机直引与临时副本、同名并发、断线隔离、慢读取消、下载快照。32 MiB 往返各 128 块，4,096 个子项成功，多一项被拒。 |
| `test-mobile-daemon-e2e.ts` | 9 | Bun 加载移动端实际业务模块，验证同地址重启后前后台连接恢复、文件导入、标签顺序、草稿、保存冲突、Git、Provider、Skill 和 MCP。 |
| `test-web-git.ts` | 9 | 嵌套仓库、同尺寸修改、提交期间并发保护和只重试推送。 |
| `test-daemon-wss.sh` | 9 | 启用压力选项。验证配对、票据撤销、预览、重启、令牌轮换及异常断开后的服务恢复。 |

受管 WSS 连续 3 轮各 1,000 次异常断开。每轮等待 5 秒，worker 都维持 17 个线程、17 个文件描述符，运行代次未变化，后续请求成功。压力前 RSS 为 25,360 KiB，轮末为 55,056、63,440、44,496 KiB。短测无法排除长期内存增长。

另用本机 TCP 中继模拟 40 ms 和 100 ms 的往返延迟。8 个并发 WSS 连接在每种延迟下各跑 3 轮，每轮共 1,000 次 `getSettings`，共 6,000 次成功。各轮请求 P95 分别落在 44.24–45.09 ms 和 109.09–120.03 ms。与同连接 Ping/Pong 的 P95 之差最大为 9.81 ms，低于脚本的 15 ms 上限。这一结果仅覆盖小请求，未模拟丢包或带宽限制。

## 仍需验收

- 本机的多个连接使用回环网络。还需在独立 Linux、Windows 主机和手机上复测同名文件、同端口干扰、容器挂载差异、弱网和后台恢复。Windows daemon 当前无共享 PTY。终端不跟踪 shell 内后续的 `cd`。
- 未实测 iOS 和 Android 原生界面、桌面和手机系统文件面板、原生输入法、真实模型服务和跨设备桌面控制。开发版授权、截图分流与辅助程序的自动测试不能替代这些场景。
- Git 写锁串行化 daemon 内的写入。外部进程仍能在校验后改动磁盘，发生错误时应刷新清单。退出确认复核阻塞类别与数量，不能区分数量完全相同的任务替换。
- 预览需要隔离域名和 TLS 路由。仅本机验证代理、票据、WebSocket 和受管入口。客户端只有内存中的未同步工作，不承诺断电后恢复未送达内容。

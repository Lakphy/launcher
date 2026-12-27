# Launcher 多服务器迁移评估

## 桌面与多端解耦实施进度 · 0.7.4 工作树

在保留现有单连接产品交互（未新增服务器选择器、跨主机侧栏或多窗口 UI 入口）的前提下，各层面向未来并连的纯技术解耦预备已完成：

### Rust 协议、客户端库与桌面端

| 边界 | 当前实现 |
| --- | --- |
| 配置与凭据 | [ServerKey 和 RemoteProfile](../crates/launcher-client/src/profiles.rs) 区分内置、环境变量和 CLI 命名配置；提供 `RemoteProfile::list()`、`observed_pins` / `pins()`、`SavedRemote::list_names()` / `remove()`（含 macOS Keychain 清理）。`server-profiles.json` 独立于偏好保存本地键、规范地址、显示名和身份记录；`remote-instances.json` 使用跨进程文件锁且 `RemoteProfile::forget()` 仅在无其余配置引用同地址时清理绑定。 |
| 握手与重连 | [握手](../crates/launcher-client/src/client.rs)区分 `ProbeError::InstanceMismatch`（`"instance mismatch"`）与 `ProbeError::StoreMismatch`（`"store mismatch"`，CLI 退出码 `6`），非回环 standalone 连接启用 30s 服务端心跳；[监督器](../crates/launcher-client/src/process.rs)改为基于断连通知的事件驱动重连并支持 `ShutdownGuard` 及时退出、`is_desktop_child()` / `is_managed()` 语义分离和 `update_token()` / `reload_profile_token()`。 |
| 设备偏好与同步 | [Desktop](../src/app/registry.rs) 持有共享偏好、单写入器 [DeviceStore](../crates/launcher-client/src/persistence/device.rs) 和 `Desktop::broadcast_device_change`（向所有打开工作台同步主题/字体/语言等设备变更），并提供 `Desktop::open_server` 与跨 server 共享帧预算 `PumpBudget`（每 16ms 窗上限 6ms）。 |
| 主机数据与并发 | [ServerContext](../src/app/server.rs) 独占同步订阅、目录恢复、运行时路由、写入回执，以及按 server 独立的 `transfer_slots`（4）与 `preview_slots`（2）信号量。自动补全、用量、配额、Plan Usage 事件均携带原连接并在异步回调中校验 `server.accepts(&origin)`；重连时自动重置配额与用量快照。 |
| 窗口、连接与通知 | [应用注册表](../src/app/registry.rs)按 `ServerKey` 去重；macOS [窗口底色视图](../src/platform.rs)按 `NSWindow` 指针分表存储避免多窗覆盖。系统通知携带服务器键和会话 UUID；Git 锁、终端、右栏草稿、退出协调均严格按 server 隔离，仅对桌面子进程执行 drain。 |
| 多实例 CLI 兼容 | [CLI 主机选择](../crates/launcher-daemon/src/cli/host.rs)区分 `None` / `Single` / `Multiple`，本机存在多个受管实例时不再阻断 `remote ...` 或 `--version` 等独立命令。 |

### TypeScript SDK、Web 与移动端

| 边界 | 当前实现 |
| --- | --- |
| 共享 SDK | [@launcher/client](../packages/launcher-client/src/index.ts) 为 `LauncherClient` 与传输子连接补齐 `storeId` / `expectedStoreId` / `onStoreId` 握手校验、`hostFileOwner`（`instanceId` → `storeId` → `epoch`）、`ComposerDraftWriter` 归属绑定、按 server 独立上限的 Provider 探测缓存、重连计时器清理，并抽出共享 [DaemonLink](../packages/launcher-client/src/daemon-link.ts)、[ServerRegistry](../packages/launcher-client/src/server-registry.ts) 和 `ServerScopeMap<T>`。 |
| Web 端 | [DaemonContext](../apps/web/src/lib/daemon-context.tsx) 迁移到共享 `DaemonLink`（含前后台切换感知）、持久 `storeId` 校验与稳定 `serverKey`（[daemonScopeKey](../apps/web/src/lib/connection.ts)）；React Query 键、图片缓存、导航记忆、Provider 探测与输入偏好全部按 `serverKey` / `hostFileOwner` 隔离，`TerminalSurface` 显式接收 `client`；[RuntimeProvider](../apps/web/src/lib/runtime-context.tsx) 将流式缓存与待办映射分桶至 `ServerScopeMap<WebRuntimeBucket>`。 |
| 移动端 | [DaemonContext](../apps/mobile/src/lib/daemon-context.tsx) 复用 `@launcher/client` 的 `DaemonLink` / `daemon-profile` / `daemon-retry`，接入 `storeId` 校验、`service.subscribe` 退订修复、`removeProfile` 缓存清理、按 `profile.id` 隔离偏好与探测缓存、`persistOrdered` 代次保护、`TerminalConsole` 显式传入 `client`；[RuntimeProvider](../apps/mobile/src/lib/runtime-context.tsx) 将运行时状态分桶至 `ServerScopeMap<MobileRuntimeBucket>`。 |

> 说明：桌面端 `Launcher` 当前仍直接持有唯一 `ServerContext`（适合「每窗一 server」形态）；若未来产品确定采用「单窗多 server 切换 / 统一侧栏」，再将 `ServerContext` 上提到 `Desktop` 实体即可，无需推翻上述隔离层。

### 生命周期

- 聚焦只改变应用命令和重新打开窗口的目标。macOS 隐藏窗口保留订阅与工作台。关闭辅助预览不会移除工作台。
- 断开释放对应工作台和订阅，保留身份记录。显式调用 [RemoteProfile::forget](../crates/launcher-client/src/profiles.rs) 可以在断开后移除本机的路由记录，保留 CLI 凭据和远端数据。重新创建配置会获得新键，旧通知不能命中新工作台。
- 两台 daemon 指向同一个物理仓库时仍能互相看到磁盘改动。客户端的锁限定在各自的服务器，不能协调跨进程 Git 写入。编辑器使用磁盘版本拒绝过期保存。

旧 standalone 若没有 `storeId`，自动恢复需要相同且有效的 worker epoch。确认换库后，旧上下文保留未确认的写入，拒绝自动重投。直接复制整个数据库会复制该 UUID，仅凭它无法识别这种副本。

### 重跑双 daemon 验证

在仓库根目录执行以下命令。[CI](../.github/workflows/test.yml) 单独运行这组用例。常规 Rust 单测会跳过需要独立 daemon 可执行文件的测试。

```sh
cargo build --locked -p launcher-daemon --bin launcher-daemon
cargo test --locked -p launcher --lib app::server::tests::two_daemons_ -- --ignored
```

[测试夹具](../src/app/server/tests.rs) 在无窗口的桌面测试进程内使用独立临时目录，启动两台真实 daemon。测试不连接外部模型服务。

| 用例 | 覆盖范围 |
| --- | --- |
| `two_daemons_isolate_writes_replay_and_replacement` | 同路径、项目和会话 UUID、Provider 和口令。核对写入、草稿、设置、错误、回放、单侧重启和换库拒绝。审批路由使用同 runtime ID 和请求 ID 的模拟 Provider。 |
| `two_daemons_isolate_registry_resources_notifications_and_exit` | 重复打开、焦点切换、通知解析、真实上传、[Git 查询与锁](../src/app/server/tests/git.rs)、[同 ID 终端](../src/app/server/tests/terminals.rs)、[同文件草稿和过期保存](../src/app/server/tests/editor.rs)、A 重连与 B 保持在线、并行退出保存和单侧断开。Windows 检查终端能力与缓存，实际 PTY 交互在 Unix 运行。 |
| `two_daemons_drain_only_the_desktop_child` | Unix 下由桌面监督器托管本机子进程，焦点在外部服务。验证首笔写入确认、子进程退出和外部服务继续接受新连接。 |

这些用例覆盖桌面连接和路由逻辑。系统通知中心、窗口交互和正式安装程序需要另行做平台验收。

## 原始评估基线

下文保留拆分前的实验、风险分析和当时的代码行号。第 2 节的换库写入是旧版本的复现结果。

2026-12-27 · Launcher 0.7.2 · `4a2c93e` 加本次审计时工作树中的改动，含新版主机文件选择器。以下行号对应这份工作树。下文的 server 指一个独立的 Launcher daemon 服务，同一台物理机可以运行多个服务。

**建议现在开始拆客户端，完成主机隔离后再开放并连。** 单个进程内的 Rust 和 TypeScript 客户端都已能同时操作两个 daemon。桌面、Web、移动端仍把连接、业务状态和当前视图绑定在一起。最危险的两处是用单台主机的快照更新混合列表，以及把旧主机尚未确认的写入交给新连接。

首版建议支持 A、B 同时在线，每个工作窗口或标签固定一台主机，切换只改变可见内容。后台主机继续接收进度、审批、未读和保存结果。若产品希望首版就用统一侧栏，可以在同一架构上提前做摘要汇总。**任何情况下都应让每台主机独立合并快照、保存任务、恢复运行时。** 这是工程建议，沿用[之前讨论的两种组织方式](client-web-parity.md#L129)，没有假定产品已选定布局。

## 1. 哪些迭代已经奏效

| 层次 | 判断 | 依据 |
| --- | --- | --- |
| 主机业务边界 | 可沿用 | [桌面依赖](../Cargo.toml#L15)经 `launcher-client` 和 `launcher-protocol` 访问主机。[后端](../crates/launcher-core/src/daemon.rs#L54)拥有项目、任务、文件、Git 和运行时，[任务写入](../crates/launcher-core/src/daemon.rs#L784)核对项目及工作树。无需为了并连搬动各主机数据库。 |
| Rust 连接 | 可按目标实例化 | [ClientInner](../crates/launcher-client/src/client.rs#L303)按连接持有请求、事件、游标、终端与授权。[DaemonSupervisor](../crates/launcher-client/src/process.rs#L485)各有一个目标、设置基准及重连状态。克隆同一 supervisor 共享一个目标，不同目标分别构造。 |
| 命令与重放 | 可复用已有保护 | [WorkspaceClient](../crates/launcher-client/src/workspace_client.rs#L149)固定原连接，支持回执时丢失响应只查原操作，同实例、同 epoch 才允许跨连接查。[RemoteDriverControl](../src/driver/mod.rs#L390)已绑定连接、任务和运行时，[重新附着](../src/driver/mod.rs#L302)核对原 runtime。 |
| TS SDK | 可按目标实例化 | [LauncherClient](../packages/launcher-client/src/client.ts#L171)独立持有请求、订阅、代次、传输和管理状态。[Hello](../packages/launcher-client/src/client.ts#L387)随该客户端携带自己的游标和预期实例。 |
| 桌面应用 | 需要拆所有权 | [启动](../src/daemon.rs#L7)用一组环境变量连接外部服务，或启动一个内置子进程。[应用入口](../src/lib.rs#L564)创建一个主窗口，[Launcher](../src/app.rs#L1178)持有唯一的 daemon、状态、任务写入器、输入草稿和服务管理状态。 |
| Web、移动端应用 | 已有部分隔离 | [Web 查询键](../apps/web/src/lib/daemon-api.ts#L45)带地址，[移动端查询键](../apps/mobile/src/lib/daemon-api.ts#L27)带 profile ID。两端切换连接都会销毁旧连接。移动端已有多配置与分开保存的凭据。 |

仓库的[工作区契约](daemon-workspace.md#L3)和[上一轮验收](daemon-workspace-audit.md#L3)明确约定每个客户端同时连接一个 daemon。之前的多端并发、重启、写冲突测试仍有价值，覆盖的是一台主机内的正确性。

## 2. 实验结果

在 macOS arm64 上从当前工作树单独构建 worker 和 CLI，使用回环地址、临时 HOME、独立数据目录和测试令牌。未接触日常项目、真实模型或已运行的桌面应用。下面区分真实进程、提取函数和模拟客户端。

| 验证 | 操作 | 观察 |
| --- | --- | --- |
| 两个真实 standalone 进程 | 一个 TS 进程建立两个 SDK 实例。A、B 登记同一路径、相同项目 UUID，使用成对相同的请求 ID 和不同草稿内容。 | 20 轮并行读回均正确。双方均报告 0.7.2、协议 9、无 `instanceId`，epoch 不同。 |
| Rust 和 TS 交叉读写 | 一个 Rust 进程建立两个后台 supervisor，分别使用 `StateStore::save_tasks` 和 `ComposerDraftStore`。两边写入相同会话 UUID、不同标题和正文。 | TS 从对应主机读到各自的标题、正文和变更后的草稿。这里只使用任务写入路径，未让两个 store 写设备偏好。 |
| 单侧故障 | 结束临时 A，B 连读 10 次，再以原数据目录、地址、令牌启动 A。 | B 全部成功，Rust 侧 B 的连接对象保持不变。A 的 epoch 改变，Rust 自动重新连接，TS 显式重连。两边数据仍分开。 |
| 同地址更换数据目录 | 旧 standalone 上创建项目，读取空草稿基准，准备一条新草稿。以同地址、同测试令牌、空数据目录替换进程。等 Rust supervisor 重连后，用原草稿 store 提交先前准备的内容。 | **新库接受了旧草稿。** 独立 TS 客户端确认新库无原项目，却读到了草稿。这是存储 API 级复现，保存由实验显式触发。没有证明界面在每次重启后都会自动提交，也没有对受管实例作相同推断。 |
| 混合列表反例 | 原样提取桌面 [merge_remote_session_catalog](../src/app/runtime.rs#L391)，向合并后的 A、B 列表只传 B 快照。另一次令 B 的列表行与 A 的已加载会话同 ID。 | 不同 ID 时，A 已启动的行从内存中消失。同 ID 时，结果保留 A 的消息却采用 B 的标题。未发生服务端删除。这个函数在单主机范围内的语义是合理的。 |
| Web 图片反例 | 两个模拟 client 同时调用当前 [fetchCachedActivityImage](../apps/web/src/lib/image-cache.ts#L51)，URL 同为 `attachment://same.png`，返回内容不同。 | A 被调用 1 次，B 被调用 0 次，两个调用方都取得 A 的内容。此项验证缓存函数的并发行为。 |

**重连风险值得先修。** [ComposerDraftStore::send_changes](../crates/launcher-client/src/persistence.rs#L302)在发送时取得 supervisor 当前 client。条件写核对草稿版本，空基准恰好也匹配空库。[桌面防抖保存](../src/app/drafts.rs#L327)和[退出保存](../src/app.rs#L2553)都需要保留产生编辑的目标。按主机创建独立 store 可以隔离 A、B 并连，仍需单独处理同一配置指向了另一份数据的情况。

## 3. 身份和状态应该放在哪里

### 四种身份各管一件事

| 标识 | 作用及失效条件 |
| --- | --- |
| `ServerKey`，建议新增 | 本设备生成并保存的配置 ID，离线也可导航。改显示名不变，更换目标默认分配新 ID。地址只是连接参数。已有移动端 profile ID 可以沿用。这个键无法证明对端是谁。 |
| 远端持久身份 | 已受管服务沿用 `instanceId`、[管理端与业务端核对](../crates/launcher-client/src/process.rs#L949)和[地址绑定](../crates/launcher-client/src/persistence.rs#L946)。若要识别同实例换库，可另加按数据目录持久化的可选 `storeId`，首次连接固定，换库重新确认。复制数据目录作为新服务时需要重建该身份。 |
| `epoch` | [事件中心启动时生成](../crates/launcher-core/src/server.rs#L794)，用于判断游标、运行时和终端能否续接。重启同一服务也会改变。 |
| 连接代次或原 client 引用 | 每次替换连接更新，用于拒绝旧搜索、探测、权限和订阅回调。Rust 可沿用 [same_connection](../crates/launcher-client/src/client.rs#L908)，TS 可沿用 client 引用和 generation。移除配置后重新添加时，旧回调也必须失效。 |

[当前 worker](../crates/launcher-daemon/src/main.rs#L190)只给 managed 提供 `instanceId`。TS [握手](../packages/launcher-client/src/client.ts#L453)会把这个字段交给[管理客户端](../packages/launcher-client/src/service.ts#L220)，Rust [服务操作](../crates/launcher-client/src/process.rs#L721)也会据此决定管理目标。直接给所有 standalone 填同名字段会改变旧客户端的管理行为。

**协议建议**　每条业务连接已指向一台 daemon，普通并连可继续使用 [v9 Request](../crates/launcher-protocol/src/protocol.rs#L134)。保留原有 session、runtime、turn、request ID 和服务端数据库键。需要透明跨重启恢复时，再用可协商的持久数据身份扩展 Hello，并让服务端核对预期身份。旧版外部服务缺少稳定身份且 epoch 改变时，先允许重新读取，冻结上代未确认写入、删除和草稿，保留内存副本供核对。受管实例校验失败时沿用拒绝连接的行为。内置子进程可利用已有归属证明，避免给正常本机启动增加额外交互。

### 建议的所有权

| 生命周期 | 独占状态 | 代码落点建议 |
| --- | --- | --- |
| 设备 / 应用 | 连接配置目录、凭据引用、主题、语言、字体、默认布局、内置监听设置、更新器与退出协调 | 从 [persistence.rs](../crates/launcher-client/src/persistence.rs#L458) 抽出设备偏好单写入器。在桌面入口管理注册表和内置进程归属。 |
| 每台 server | supervisor 或 TS client、当前连接和能力、服务管理、项目与任务列表、设置基准、未读、固定仓库、Provider、配额、运行时、写队列和草稿 | 每个 `ServerKey` 一个 `ServerContext`，有唯一同步负责人。先把 [runtime.rs](../src/app/runtime.rs#L840) 的同步线程和无界面依赖的快照归并抽出，再搬会话附着与命令。 |
| 每个窗口 / 标签 | 绑定的 server、选中项目与任务、导航栈、焦点、滚动、输入控件、弹窗、右栏和展示缓存 | 保留现有 `Launcher` 作为固定主机的工作台。编辑器与上传要登记所属 server，关闭视图前处理脏内容。首版打开同一配置时可以聚焦已有工作台。 |
| 跨主机入口 | 连接摘要、任务标题与状态、未读数、待审批数、搜索命中、通知跳转 | 只接收带来源的摘要和引用。点击后交回所属上下文加载正文、重新核对审批或执行操作。 |

单台主机内部仍可用 `HashMap<Uuid, SessionRuntime>`、`ProviderKind`、主机路径等原键。只有离开这层的引用需要组合身份，如 `TaskRef(ServerKey, sessionId)`、`RepoRef(ServerKey, root)`、`TerminalRef(ServerKey, terminalId)`。共享队列中的结果还要带原连接代次或请求标识。切换标签不能使 A 的合法保存回执失效，A 的结果更新 A，只有仍然展示该目标的视图才更新选择或焦点。

**两个容易混淆的场景**

- [`is_remote()`](../crates/launcher-client/src/process.rs#L709) 判断桌面是否持有可执行程序。外部管理的本机 daemon 也会返回 true。子进程归属、文件能否直引、管理通道是否可用、是否获准控制桌面要分别判断。保留已有的[文件身份证明](../crates/launcher-client/src/process.rs#L664)。
- 同一实例可能经两个地址连接。发现相同受管身份时，优先提示复用已有工作台，保留各自的凭据边界。反过来，两台 daemon 也可能指向同一物理仓库。[Git 写锁](../crates/launcher-core/src/repo_sync.rs#L110)只协调当前进程，客户端分区无法替代跨进程的仓库并发保护。

## 4. 桌面必须先拆的边界

在 `src/app.rs` 和 `src/app/` 下按 `\b(self|this|launcher)\.daemon\b` 匹配到 27 个 Rust 文件、118 处直接引用。计数仅表示检查范围，不等于 118 个缺陷。将工作台固定绑定一台主机，可以保留大部分局部调用，优先处理以下跨作用域行为。

### 4.1 任务写入与设备偏好

[StateStore::remote](../crates/launcher-client/src/persistence.rs#L1146) 对每个 daemon 建独立队列，却都解析到相同的 `app.json` 和 `state.json`。[PreferenceWriter](../crates/launcher-client/src/persistence/saves.rs#L24) 的互斥和关闭标志只在[各自队列](../crates/launcher-client/src/persistence/saves.rs#L228)内部共享，最终写入还使用相同的 `.json.quit` 名字。直接复制两个完整 Launcher 会引入偏好覆盖和退出恢复文件竞争。

1. 将 `Preferences`、恢复文件、旧版偏好迁移和窗口布局写入收归设备层。沿用现有文件格式，多个窗口的布局按窗口或配置索引。内置监听参数只供本机进程所有者使用。
2. 从 [PersistedState](../crates/launcher-client/src/persistence.rs#L532) 分出每台主机的项目、任务、设置和未读。保留 [SaveQueue](../crates/launcher-client/src/persistence/saves.rs#L329) 的脏版本、删除队列、已确认时间和退避逻辑，分别运行。单个保存批次只能看到本主机的任务，不能把混合列表传给 [Patch::capture](../crates/launcher-client/src/persistence/saves.rs#L87)。
3. 将输入草稿、写入基准、冲突 ID、防抖代次和待上传占位符归属到同一主机。不要反复用 [apply_daemon_settings](../crates/launcher-client/src/persistence.rs#L782) 覆盖一个共享对象，缺省的 `workspace_pins` 和 `workspace_unread` 可能保留上一台的值。

### 4.2 同步、合并与重连

目前 [同步线程](../src/app/runtime.rs#L840)跟踪一个 supervisor 的连接替换。[结果队列](../src/app/runtime.rs#L1063)通常只保留最后一份普通快照，随后比对唯一连接。[应用快照](../src/app/runtime.rs#L1257)会移除缺失行的运行时、右栏和任务切换记录，整表替换 projects。单纯把 A、B 接入同一队列，即便每条消息能辨认来源，仍会在合并前丢掉另一台的更新。

- 每台主机各自处理订阅、重放缺口、快照、设置、Provider、配额、错误与保存确认。只在主机内部合并普通快照。恢复快照、审批和操作回执必须保序。多个窗口复用同一主机同步结果，[take_resync_sessions](../crates/launcher-client/src/client.rs#L747) 会取走集合，[command_errors](../crates/launcher-client/src/process.rs#L777) 克隆的是同一接收端。
- 让连接管理器显式发布该主机的连接替换事件。现在 [host_images.reconnect](../src/app/runtime.rs#L1095) 的布尔值会触发编辑器、终端目录、Provider 和权限重置。[编辑器重连](../src/app/editor_draft.rs#L201)遍历全部停放面板，若两台共享容器，A 重连可能清掉 B 的干净编辑器，或将 B 的脏编辑器设为只读。
- 桌面 [TaskStateChanged](../crates/launcher-client/src/client.rs#L1798)只向上转发 revision，忽略会话范围，`ComposerDraftsChanged` 也未消费。当前[首次空列表时才接纳远端输入草稿](../src/app/runtime.rs#L1119)。若要求后台主机与其他设备实时同步草稿，应独立补上按主机订阅和带编辑基准的合并，避免覆盖本地未确认输入。

### 4.3 从发出操作到处理结果

以下是代码路径推演，前提是把多台主机接进一个可变工作台。

| 场景 | 当前路径 | 隔离要求 |
| --- | --- | --- |
| A、B 都有 `/repo`，A 切分支时用户转到 B | [分支回调](../src/app/branches.rs#L517)已向 A 发请求，回来只按当前路径判断，随后改当前 Worktree 的分支并调用保存。[仓库操作表](../src/app/repository_card.rs#L37)也按路径索引。 | 回执只释放 A 的仓库预留、刷新 A 的缓存。即使任务 UUID 全不同也要测这个场景。 |
| 加载历史、准备发送、恢复审批 | [详情加载](../src/app/sessions.rs#L192)、[运行时附着](../src/app/runtime.rs#L1355)、[发送准备](../src/app/runtime.rs#L3651)的完成入口按会话 ID 找回任务。 | 发起时捕获目标上下文，回到同一上下文。保留 runtime、turn、request 和版本核对。响应丢失的变更只向原目标查回执或读回结果。 |
| 同一文件、终端 ID、预览端口 | [终端链接](../src/app/terminal_page.rs#L1195)只传 cwd，[文件解析](../src/app/right_panel.rs#L2106)依赖当前会话，[预览](../src/app/host_preview.rs#L13)取当前 client。 | 链接携带来源主机和工作区。保留[终端恢复](../src/terminal/connection.rs#L244)的 epoch 检查。仓库归属还要核对[查看端路径拼接](../src/app/right_panel.rs#L2345)对异构系统的影响。 |
| 缩略图、附件和传输 | [remote_images](../src/app/image_preview.rs#L81)按引用缓存，完成后直接插入。新版[主机选择器](../src/app/host_picker.rs#L358)和 [Markdown 图片](../src/md/host_image.rs#L80)已有原连接或代次检查。 | 图片、加载中的请求、失败缓存都归属主机。保留设备文件身份验证。上传完成只替换原草稿的占位符。 |
| Provider、配额、Computer Use | [探测与配额](../src/app.rs#L1233)多用 ProviderKind 索引。[授权成功](../src/app/settings.rs#L2073)会遍历整个运行时表。 | 配额、模型目录、二进制路径、检查结果和服务升级计划独立。授权只作用于该连接所辖任务，重连仍需按原规则验证。 |

### 4.4 一台一个窗口仍需改的全局逻辑

- **通知与已读**　[通知标签](../src/app.rs#L145)只有会话 UUID，[响应处理](../src/lib.rs#L729)捕获首个窗口。改成按 `TaskRef` 找主机和工作台，再执行现有 [SessionHead 校验](../src/app/sessions.rs#L49)。旧通知无法唯一定位时只导航到选择页。[设置同步](../src/app/runtime.rs#L990)不能凭任意窗口活跃就清后台主机的未读。
- **窗口与进程寿命**　[macOS 关窗](../src/platform.rs#L245)隐藏单一主窗口，[重新打开](../src/lib.rs#L547)取首个窗口。关闭标签、断开服务、删除配置、退出应用要分开。按主机释放订阅、定时器、终端附着、预览和持有 supervisor 的后台任务。仅隐藏视图时保留连接。
- **退出与升级**　[退出检查](../src/app/quit.rs#L5)、[应用更新](../src/app/sidebar.rs#L723)和[最终保存](../src/app.rs#L2549)目前只看到一个工作台，退出观察者还强持有实体。全应用退出或更新要先汇总全部未同步工作，按主机列出风险，并行限时提交。只对自己启动的子进程执行 drain。单独[更新受管服务](../src/app/service.rs#L59)只核对、暂停和恢复该目标，B 离线不应阻塞 A 的管理操作。

## 5. Web 和移动端的迁移差异

- **独立 Web**　[连接上下文](../apps/web/src/lib/daemon-context.tsx#L85)在 open 时断开旧连接，清空全部图片和查询，重连又[全量失效](../apps/web/src/lib/daemon-context.tsx#L237)。把单个 client、重试计时器、generation 和 service 状态放入按配置 ID 管理的集合。查询、[导航记忆](../apps/web/src/lib/navigation-memory.ts#L64)、图片和进行中的加载统一按配置隔离。[路由](../apps/web/src/lib/router.ts#L53)携带非敏感的本地配置标识。每台外部服务单独校验 [Origin](../crates/launcher-core/src/server.rs#L1700)。
- **内置 Web**　当前连接强制使用本站地址，服务端 [`/web/v1`](../crates/launcher-core/src/web_ui.rs#L124) 检查同源。建议保持本站管理边界。若要从该页面连接其他服务，另行设计独立授权，不把本站登录票据转交其他 daemon。
- **移动端**　可直接参考[按 profile 分开存凭据](../apps/mobile/src/lib/daemon-storage.native.ts#L33)、[更换地址换 ID](../apps/mobile/src/lib/daemon-context.tsx#L415)和[附件隔离测试](../apps/mobile/src/lib/attachments.test.ts#L187)。[activate](../apps/mobile/src/lib/daemon-context.tsx#L179)仍会关闭旧 link。将 [DaemonLink](../apps/mobile/src/lib/daemon-link.ts#L55) 的可复用连接逻辑提到共享 SDK，每台独立维护退避、心跳和订阅，App 前后台策略由移动端适配。
- **两端共用的工作**　[Web](../apps/web/src/lib/runtime-context.tsx#L727) 和[移动端](../apps/mobile/src/lib/runtime-context.tsx#L606)的 attach 去重均按任务 ID，[切换时](../apps/mobile/src/lib/runtime-context.tsx#L1194)或 [epoch 变化时](../apps/web/src/lib/runtime-context.tsx#L1564)会整体清理。将 runtime、权限、队列、[草稿定时器](../apps/web/src/components/launcher-app.tsx#L1010)固定到每台主机。保留现有[审批请求检查](../apps/web/src/lib/runtime-context.tsx#L1402)。选中主机只负责导航，后台业务无需读取此值。

## 6. 并连成本

两次独立采样，在同一 Rust 探针进程内逐步增加空闲连接。每台构造一个外部 `DaemonSupervisor`、一个 `StateStore`、一个 `ComposerDraftStore`，等认证完成后再等 500 ms 采样。只数客户端线程，排除 worker、GPUI、桌面同步和业务运行时。

| 状态 | 初始 | 1 台 | 2 台 | 4 台 | 释放全部对象约 2 秒后 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 客户端线程数，两轮一致 | 1 | 6 | 10 | 18 | 2 |

从 1 台加到 4 台，每台多 4 个线程。桌面另外有[每个工作台的同步线程](../src/app/runtime.rs#L847)及[每个已附着运行时的转发线程](../src/driver/mod.rs#L225)。目前[加载快照会尝试附着所有忙碌任务](../src/app/runtime.rs#L1290)。这组数据不能预测流式 CPU、内存上限或可支持的服务器数量。

[事件中心](../crates/launcher-core/src/server.rs#L881)将普通运行时事件广播给业务订阅者，[回放](../crates/launcher-core/src/server.rs#L922)遍历日志。Rust [subscribe_runtime](../crates/launcher-client/src/client.rs#L844)负责客户端内分派。已订阅接收通道无界，未订阅或等待恢复时的[每个 runtime 缓冲区](../crates/launcher-client/src/client.rs#L1755)超过 4,096 条转入重新同步。单纯停掉隐藏标签的事件消费会积压。

- 继续消费后台连接，合并同一主机的普通更新。只有可见内容或未读、审批等摘要发生变化才通知相应视图。避免每个主机都触发一次根视图重绘。
- [桌面事件泵](../src/app.rs#L2752)以 120 ms 合批，[运行时处理](../src/app/runtime.rs#L4018)有 6 ms 软预算。共享 UI 线程要按有待处理事件的主机公平调度，避免按主机数放大预算。保留[传输上限](../src/app/composer/paths.rs#L17)并防止单台慢主机长期占满名额。
- 用同一条长对话跑 1、2、4 台主机，分别测后台空闲、连续输出、重连补放、并发大附件。按[性能手册](performance.md)记录前台提交频率、渲染次数、事件积压、审批响应延迟、线程、RSS 和流量。若后台流量成为瓶颈，再加可协商的摘要订阅或指定任务订阅，旧服务器仍按全量消费。

## 7. 建议的合并顺序和验收

| 顺序 | 可以独立交付的改动 | 合入前应证实 |
| --- | --- | --- |
| 1 · P0 | 固化双 daemon 测试，定义 `ServerKey`、连接代次、目标身份和替换策略。优先保护待保存草稿、脏任务和删除。 | 同地址同令牌换空库时，旧数据保持待核对，新库无写入。普通短断线能恢复，受管实例不匹配时拒绝操作。 |
| 2 · P0 | 从桌面任务写队列拆出设备偏好写入器。把 [CLI 命名远端和凭据引用](../crates/launcher-daemon/src/cli/remote.rs#L14)可复用部分移到中立模块，读取已有 pin 后再首次连接。保留环境变量启动和本机默认入口。 | 老用户偏好可读，设备文件只有一个写入者。A 的延迟回执不能清掉 B 的脏标记。改别名不丢关联，替换目标不继承旧编辑。 |
| 3 · P0 | 先保持单主机界面，抽出每台的同步、状态、运行时和保存。将 [Launcher::new](../src/app.rs#L2091) 中的业务初始化与控件创建分开。 | 无 UI 测试能同时运行两个上下文。相同 ID、相同路径、相同 Provider 的任务标题、正文、草稿和操作结果完全分开。A 刷新、断线、审批或重放不影响 B。 |
| 4 · P0 | 接入应用级连接注册表。明确连接、聚焦、关闭视图、断开、忘记配置和退出的区别。迁移通知、升级、权限、异步回执和资源缓存。 | 本机与远端并存。A 做 Git、上传和终端操作时聚焦 B，回执仍回 A。退出能看到后台未确认编辑，外部服务继续运行。重复打开同一配置不重复订阅。 |
| 5 · 各端开放前 | 共享 TS 连接逻辑，分别迁移独立 Web 和移动端。按 profile 拆运行时、查询、路由和图片缓存。 | 同 URL 返回不同图片，A 断开只取消 A。移动端回到前台分别恢复，B 的授权失败不打断 A。内置 Web 仍遵守同源约束。 |
| 6 · 按产品需要 | 汇总侧栏、跨主机搜索、通知中心和按需订阅。 | 允许部分主机离线。结果标明来源，只向目标服务发动作。后台流量不会使当前长对话的渲染频率随主机数线性增长。 |

前四步可以保留现有单主机工作台及大多数会话内 UUID。若从第一版就需要统一侧栏，只需把第六步的摘要和导航提前到第四步。不要合并可写任务列表，也无需先建设中心转发服务。

### 本次核验范围

| 现有测试入口 | 结果 |
| --- | ---: |
| `cargo test --locked --offline -p launcher-client --lib` | 80 通过 |
| `packages/launcher-client` 下 `bun run test` | 151 通过 |
| `apps/web` 下 `bun run test`，使用仓库配置的 Vitest | 287 通过 |
| `apps/mobile` 下 `bun run test` | 200 通过 |

以上 718 项为现有回归基线，第二节的实验单独计算。建议将双主机夹具和换库场景加入自动化回归，后续再覆盖同时运行的真实 Agent、审批与终端、受管 WSS 轮换、不同操作系统路径和移动设备后台恢复。本次未跑桌面视觉测试、全工作区 Rust 测试或外网压测。

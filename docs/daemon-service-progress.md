# Launcher daemon 实现与验收记录

2026-12-14 · 本地开发包 `0.3.8` · [已确认方案](daemon-service-plan.md) · [CLI 手册](../packages/launcher-daemon/README.md)

**最新一轮结果见[本机验收记录](daemon-local-acceptance.md)。** 该轮增加了慢速附件传输、提供商进程重启、空闲资源对照和重复升级测试。本文保留前两轮的测量值，用于追溯差异。文末摘要对应最新构建。

**本机可以试用独立服务。** 当前使用隔离实例、测试签名和自建更新源。npm 公共包、稳定更新源与分发签名尚未上线。第一次部署应使用试验目录，先保留现有库、WAL、附件和配置的可恢复副本。

## 2026-12-14 方案复核与回归验收

逐项核对[六项决策](daemon-service-plan.md#1-已确认的产品决策)和[验收清单](daemon-service-plan.md#81-测试清单)。此节记录第二轮复测。未注册个人系统服务，未使用真实聊天记录或提供商凭证。

| 工作包 | 本轮核对和修复 | 证据与边界 |
| --- | --- | --- |
| M0 基线 | 离线提交、同一消息只执行一次、冷读、回放缺口、长游标和大响应均有断言 | [离线测试](../crates/launcher-core/tests/daemon_offline.rs)与[传输测试](../crates/launcher-core/tests/daemon_transport.rs)可重复执行 |
| M1 版本与身份 | 已固定实例的连接同时核对管理路径与业务 Hello，worker 重启后核对代次。worker 停机时显示带时间的上次健康信息 | [Rust 客户端](../crates/launcher-client/src/client.rs)、[TS 客户端](../packages/launcher-client/src/client.ts)与[单地址 WSS 演练](../scripts/test-daemon-wss.sh)。上次健康记录只代表此前成功的探测 |
| M2 npm 安装 | 原命令按所选实例转入当前受管 CLI，多个实例时消除选择歧义。保留损坏安装的停止和修复入口 | [包测试](../scripts/test-daemon-package.ts)与[本机 registry](../scripts/test-daemon-registry.mjs)覆盖可选包缺失、无安装脚本、缓存重装和移除 Node 后重启 |
| M3 服务 | 区分 Web 登录自然过期与主动撤销。撤销后连接失效，未切换的相关预约不能继续。增加只读本地诊断 | [访问控制](../crates/launcher-manager/src/access.rs)和[诊断](../crates/launcher-daemon/src/cli/doctor.rs)。四端代码检查与协议测试已做，未做四台真机交叉操作 |
| M4 整套更新 | 先保存发起身份再确认受理，合并请求可按各自 ID 追踪。切换前复核授权、签名撤回、源构建、迁移与可用空间。切换中断时恢复日志，最终探活通过才报告成功 | [状态机测试](../crates/launcher-manager/src/updates/tests.rs)与[双版本演练](../scripts/test-daemon-update.sh)。备份核验涵盖 SQLite 内容，外部附件和仓库需独立保留。仅支持迁移版本匹配的升级，签名根由主机固定，换根仍需人工核验 |
| M5 持久化 | 分叉和回退的投影、操作及可重试结果在同一事务提交。保留故障恢复所需的草稿及引用，拒绝未知或缺段的迁移历史 | [存储回归](../crates/launcher-core/src/persistence/recovery_tests.rs)。真实用户库升级前仍需在副本对账 |
| M6 服务端会话 | 保护服务端已提交的历史和未读队列，清理中断的驱动。两个连接下，即使旧端使用更晚时间连续保存两次，也保留它未见的排队项。重新读取后可以明确删除 | [队列合并](../crates/launcher-core/src/daemon.rs)按连接记录最多 4,096 个消息 ID，不缓存正文。丢失观察记录时保守保留。旧 v9 快照缺少显式基准版本，需严格冲突检测的写入使用带修订号的 `CommitSession`，仍需对真实历史做新旧投影对账 |
| M7 连接与延迟 | 限制待发消息和并发请求，给审批、取消预留容量。写入受阻时继续读，空闲连接有心跳和失活超时。客户端处理迟到响应和旧连接通知，断线后重新同步 | [共享传输](../crates/launcher-transport/src/lib.rs)与[服务端](../crates/launcher-core/src/server.rs)。本机压力和延迟不等于真实主机容量 |
| M8 试点 | [三平台构建流程](../.github/workflows/daemon-package.yml)新增无界面 Rust 回归，[工作区 CI](../.github/workflows/test.yml)补齐 Web、移动端类型与测试 | 仅 macOS arm64 有本机执行证据。Linux 两种架构、真实主机服务生命周期、24 / 72 小时长测、正式签名和发布仍是上线前置条件 |

### 复测结果

- 连续两次运行 Rust 工作区，均为 1,256 项通过，0 失败。离线用例的父子进程合并计一次。默认忽略 34 项，其中 30 项需要外部提供商或特定服务，1 项为文档示例。另跑 2 个传输基准和 1 个数学缓存基准。
- SDK 56、Web 155、移动端 155，共 366 项通过。三端和打包脚本类型检查、协议生成一致性检查、Cua SDK 54 个原生方法测试通过。开发 watcher 重建并启动了签名验证通过的应用和对应 worker。按仓库约定未做视觉测试。
- 在 macOS 上单独执行新 CI 步骤，663 项无界面 Rust 测试通过，已计入工作区总数。Release 传输套件 7 项、数学缓存基准均通过。最终平台包解包后的 CLI、管理器和 worker 与本机构建逐字节相同。仅指定主包的本机 registry 安装和缓存离线重装都选中了相同版本的平台包。

下表为第二轮构建的 GetSettings 延迟，单位为毫秒。各组预热后测三轮，列出各轮分位数的范围。直连使用模拟后端，受管连接经过原生 TLS、管理器和 worker。

| 路径 | 三轮请求数合计 | P50 | P95 | P99 |
| --- | ---: | ---: | ---: | ---: |
| 直连 WS，1 连接 | 3,000 | 0.069–0.086 | 0.116–0.163 | 0.139–0.230 |
| 受管 WSS，1 连接 | 3,000 | 0.143–0.145 | 0.202–0.231 | 0.256–0.293 |
| 受管 WSS，3 连接 | 9,000 | 0.176–0.183 | 0.257–0.287 | 0.306–0.391 |
| 受管 WSS，8 连接 | 24,000 | 0.237–0.245 | 0.359–0.370 | 0.458–0.558 |
| 受管 WSS，8 连接，模拟 40 ms RTT | 3,000 | 44.735–46.215 | 48.295–51.881 | 51.732–61.295 |
| 受管 WSS，8 连接，模拟 100 ms RTT | 3,000 | 103.603–104.289 | 107.190–109.743 | 110.095–122.995 |

受管回环的 36,000 次请求全部成功，最慢一轮 P95 为 0.370 ms。模拟 40 / 100 ms RTT 时，相对同链路回显的 P95 最大差值分别为 0.954 / 2.060 ms。两项都达到方案的本机实验目标。

同一条直连 WS 在约 10 Mbit/s 下传输大响应，审批和取消各 51 次。从客户端发出到模拟后端收到，审批 P50 / P95 / P99 为 0.362 / 1.161 / 1.293 ms，取消为 0.285 / 1.323 / 4.412 ms。该测试没有计入真实提供商执行、跨公网或通过管理器传输大文件的耗时。

**更新和数据核验。** 两轮均使用独立测试签名和模拟前一版 `0.3.8-rc.1`，目标为最终开发包 `0.3.8`。先使候选管理器不可用，验证三程序回退。随后保持一个旧业务连接，两个客户端分别预约同一目标，确认生成同一操作，旧连接退出后只切换一次。每轮在回退后、升级成功后、修复并重新启动后逐条核对 1,000 个合成会话的身份、标题、消息 ID 和正文。

| 操作 | 第一轮 | 第二轮 |
| --- | ---: | ---: |
| 预约发起至另一端确认成功，含等待 | 12.589 s | 12.673 s |
| 旧连接开始关闭至另一端确认成功 | 11.901 s | 11.962 s |
| 故障注入，从请求至确认整套回退 | 21.957 s | 23.102 s |

另在第二个新实例上直接即时升级，从请求到另一端确认成功并复核三个构建、主机 CLI 用时 11.906 s。首个实例的操作数未变。以上是端到端样本，无法推导停写窗口或生产重启 P95。

**资源回收。** 3 轮各 1,000 次 WSS 异常断开后，管理器和 worker 的线程数保持 1 / 14，文件描述符为 11 / 10，后续调用正常。worker RSS 从压力前的 40,528 KiB 到各轮结束后的 50,288、50,544、50,800 KiB。内存未完全回到初值，短测不足以判定是否持续增长。另开空实例并关闭后台配额，100 秒内每 5 秒采样一次，共 21 个样本。仅管理器和 worker 常驻，RSS 中位数各为 6,128 和 9,792 KiB，合计约 15.5 MiB。CPU 中位数在 `ps` 精度下为 0%。后续的[本机验收](daemon-local-acceptance.md#连接内存与空闲成本)补测了空闲 30 分钟对照和单连接堆分配。真实提供商进程树仍待长测。

## 运行边界

| 入口 | 当前行为 |
| --- | --- |
| 本机桌面 | 继续由桌面托管独立 worker。关闭外部暴露时仍有私有回环连接，桌面与 worker 使用业务协议 v9 |
| 受管主机 | npm 启动 Rust CLI，主机的固定引导程序加载当前整套发布。管理器负责 TLS、认证、健康检查、更新和 worker 重启。稳态只有管理器与 worker 两个常驻服务进程 |
| 客户端 | 同一 WSS 根地址派生 `/v1`、`/web/v1` 和 `/manage/v1`。桌面、Web、手机和 CLI 均有版本与更新操作。管理协议 v1 只接受固定实例的变更请求 |
| 持久化 | 服务端先记用户意图，再调用提供商。会话水位、操作摘要、消息投影与删除记录保存在 SQLite。旧客户端仍可使用兼容保存接口，服务端接管的历史受保护。提供商响应不明时转为人工核对 |
| 传输 | 游标分页、断档回源、增量去重、固定工作池、按会话串行、订阅自动清理。协商分块后响应按 UTF-8 边界切成至多 80 KiB 的片段，单条逻辑响应上限 64 MiB。未协商时上限 48 MiB，超限有明确错误 |

## 在本机复现

使用原生架构的 Node 22.15+（22.x）或 Node 24+。在仓库根目录运行下面的命令。打包脚本读取根 Cargo 版本，拒绝三程序的版本或构建标识不一致。开发包没有经过分发签名、公证或 npm 发布。

```sh
cargo build --locked --release -p launcher-daemon --bin launcher-daemon-cli --bin launcher-daemon \
  -p launcher-manager --bin launcher-manager
bun scripts/package-daemon.ts
bun scripts/test-daemon-package.ts
bash scripts/test-daemon-wss.sh
```

打包输出在 `dist/daemon/`。以 Apple Silicon Mac 为例，下面的 Bash 脚本只在临时目录安装，退出时停止这台临时管理器并恢复原环境。示例关闭后台配额查询，使用回环动态端口，没有注册系统服务。

```sh
(
  set -eu
  packages="$PWD/dist/daemon"
  work="$(mktemp -d)"
  cd "$work"
  export HOME="$work/home" XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config"
  mkdir -p "$HOME"
  unset LAUNCHER_DAEMON_TOKEN LAUNCHER_DAEMON_ADDRESS
  printf '%s\n' '{"private": true}' > package.json
  npm install --offline --ignore-scripts --no-audit --no-fund \
    "$packages/lakphy-launcher-daemon-0.3.8.tgz" \
    "$packages/lakphy-launcher-daemon-darwin-arm64-0.3.8.tgz"
  cli="$work/node_modules/.bin/launcher-daemon"
  "$cli" --version --json
  "$cli" init --instance demo --bind 127.0.0.1:0 --no-background-quota --json > init.json
  "$cli" service run --instance demo > ready.json &
  manager=$!
  stop_demo() {
    kill -TERM "$manager" 2>/dev/null || true
    wait "$manager" || true
  }
  trap stop_demo EXIT
  for attempt in {1..100}; do
    [ -s ready.json ] && break
    sleep 0.1
  done
  address="$(node -p 'require("./ready.json").address')"
  token_file="$(node -p 'require("./init.json").tokenFile')"
  "$cli" remote add demo --address "ws://$address" --token-file "$token_file" --json
  "$cli" remote version demo --json
  "$cli" doctor --instance demo --json
  echo "临时目录保留在 $work"
)
```

### 如何看结果

- `--version --json` 返回实际 CLI 的 `cliVersion`、`buildId` 和 npm 引导包版本。多实例时需指定 `--instance NAME`。未受管的旧 daemon 只认业务 Hello，旧版自报的库版本保存在 `daemonVersion`，不可作为 `runningVersion`。
- `remote version` 先访问 `/manage/v1`，只有未固定实例且管理路径返回 404 才回落到业务 Hello。管理器启动时运行服务端 CLI 自检，查询时用临时内部凭证探测实际 worker。看 `managerVersion`、`serverCliVersion`、`runningVersion` 和各自的构建标识。重启 worker 会更换 `epoch`，保持 `instanceId`。业务不可用时 `runningVersion` 为 null，不能据此推断有无更新。
- `doctor` 检查本地配置、证书解析、程序文件摘要、凭证文件、可用磁盘空间、Git 和提供商程序路径。只读打开数据库，验证迁移历史与 SQLite 快速检查，汇总会话、冲突、待核对操作和本地更新日志。不会启动提供商或验证其账号登录，`authentication: "notProbed"` 表示未探测。运行状态以远程探测为准。当前启动器从 CLI 复制，校验固定发布目录的三个程序后进入管理器。
- 初始化仅在独占临时目录建库，随后将完整目录改名为实例目录。正常启动以读写方式打开已有 Launcher 库，禁用自动建库。数据库丢失、空白或校验失败时，先停止写入，保留现场和 WAL 文件，核对挂载与备份。不要用空库替代。
- macOS 实例默认位于 `~/Library/Application Support/Launcher/instances/NAME`，Linux 位于 `$XDG_DATA_HOME/Launcher/instances/NAME` 或 `~/.local/share/Launcher/instances/NAME`。客户端别名在 `~/.launcher/remotes/`，保存地址、实例身份和凭证引用。每个实例自己的目录和 token 需要限制在当前用户内。

### 对原有使用方式的影响

- 新 npm CLI 的独立前台命令 `run` 要求提供绝对路径 `--data-dir`，只允许回环监听。使用新的空目录，避免指向现有 Launcher 数据目录。桌面内置 worker 仍接受原来的调用参数。
- Rust 客户端和桌面通过环境变量连接外部实例时，明文地址限于回环。旧的 `ws://局域网地址` 需要换为可信的 WSS 服务根地址。桌面在启动其他线程前读取并移除环境中的连接凭证，防止后续子进程继承。
- 现有库新增 [0003 迁移](../db/migrations/0003_session_recovery.sql)，保存冲突原始行和删除记录。[0004 迁移](../db/migrations/0004_session_authority.sql)增加会话头、事件、水位与操作账本。受管模式用 WAL 和 FULL 同步。迁移验证使用隔离样本，升级真实库前仍需保留可恢复副本。

## 远程管理

主机初始化时使用可长期访问的固定端口。证书必须匹配地址且客户端信任其签发者。浏览器登录另需精确配置允许的 Origin 和可选的私有密码文件。远程 CLI 可以用下列命令管理，所有路径在对应设备上解释。

```sh
# 主机
launcher-daemon init --instance home --remote --bind "$BIND" \
  --tls-cert "$CERT" --tls-key "$KEY" --allow-origin "$WEB_ORIGIN" \
  --web-password-file "$PRIVATE_PASSWORD_FILE" --json
launcher-daemon service run --instance home

# 首台客户端
launcher-daemon remote add home --address "$WSS_ROOT" --token-file "$TOKEN_FILE" --json
launcher-daemon remote version home --json
launcher-daemon remote pair-code home --out "$INVITE" --json

# 通过安全途径将 0600 的邀请文件传到第二台设备后执行
launcher-daemon remote pair home --invite-file "$INVITE" --token-file "$NEW_TOKEN_FILE" --json
launcher-daemon remote devices home --json
```

邀请在 5 分钟后失效，只能兑换一次。输出文件使用新的绝对路径。所有通过验证的凭证都有完整管理权。Web 记住登录的票据有效期为 30 天。撤销设备用 `remote revoke home --device-id UUID --yes`，对应连接与票据会失效。轮换主凭证用 `remote rotate home --out /path/to/new-token --yes`，单独配对的其他设备仍需按需撤销。凭证不能放在 URL、命令参数、诊断记录或工单中。

### 发布源与升级

只查运行版本无需更新站点。配置更新源需要主机本地的 `updates/trust.json`，由受信任的维护者提供。它包含 `schema: 1`、`source` 和 `publicKey`。其中 source 是平台专用的绝对目录或 HTTPS 目录，publicKey 是独立核验过的 32 字节 Ed25519 公钥的 64 位十六进制文本。文件权限为 0600。HTTPS 获取使用主机的 `/usr/bin/curl`，不接受请求方传入的地址或命令。

[签名工具](../scripts/sign-daemon-update.mjs)使用受信任的来源版本 CLI、候选平台包与离线签名密钥，生成包和签名索引 `stable.json`。默认有效期 24 小时。不同平台使用独立源目录。递增序号，刷新前检查包与目标版本，撤销使用更高序号和 `--revoke`。主机保留已见的序号水位。当前采用单一固定公钥，换根要在本机独立核验并更换。只接受来源构建精确匹配、稳定版号递增且数据库迁移数兼容的整套更新。

```sh
# 只在隔离签名环境运行。私钥不能进入分发目录
node scripts/sign-daemon-update.mjs --package "$PLATFORM_TGZ" \
  --from-cli "$SOURCE_CLI" --out "$STAGE" --sequence "$SEQUENCE" \
  --key "$PRIVATE_KEY" > "$TRUST_CANDIDATE"

# 在任一已配对设备检查版本、摘要、兼容性和阻塞原因
launcher-daemon remote update home --check --json
REQUEST_ID=$(node -p "require('node:crypto').randomUUID()")
launcher-daemon remote update home --to "$TARGET_VERSION" --when-idle \
  --request-id "$REQUEST_ID" --yes --json
launcher-daemon remote update-status home --request-id "$REQUEST_ID" --json
launcher-daemon remote update-cancel home --operation-id "$OPERATION_ID" --json
```

- 省略 `--when-idle` 表示立即更新，有阻塞时返回 `busy`。预约默认受理即返回，指定 `--wait` 等终态。立即更新默认等待，指定 `--no-wait` 只等受理。等待超时时保留原请求 ID 继续查询，避免创建第二个操作。
- 进入切换前可取消。待审批、活动回合、未确认写入、后台任务、终端、未决外部动作和不能恢复的旧客户端都可能阻塞。取消成功后不会继续切换。只有 `succeeded` 表示三程序已全部升级。
- 管理器发起排空、复核授权与目标、做 SQLite 一致性备份，再交给引导程序切换。候选版本通过连续约 10 秒的探活与数据核对后才重新接单。提交前失败优先整套回退，内容或水位不一致时保守停在 `needsRecovery`，不会覆盖在线库。
- 断开后用另一设备查 `update-status`，再用 `remote version` 核对三个版本、构建和新 epoch。npm 外壳版本可以保持原值。无可信源时无法检查或申请新升级，已安装程序仍可运行。
- 如果提供商操作显示 `needsReview`，执行 `remote review home --json`，按会话、工作树及提供商实际结果逐一核对。确认后执行 `remote resolve home --session-id UUID --operation-id UUID --revision NUMBER --yes`。核对动作不会重新执行原请求。
- 恢复前先停止该实例，保留整个实例目录和外部工作区。相同版本和摘要的可信程序可执行 `service repair --instance home` 修复启动器与安装文件。随后以 `doctor`、启动和远程探活验证。切换前备份在 `updates/<operationId>.sqlite`，只含 SQLite 内容，附件与仓库必须另备份。

### 发布与上线门槛

[构建矩阵](../.github/workflows/daemon-package.yml)为 macOS arm64、Linux x64 和 Linux arm64 设置原生测试。运行 [候选发布流程](../.github/workflows/daemon-publish.yml) 前，先在三个平台构建经过分发验证的正式程序，构建标识格式为 `release-<完整提交 SHA>-<Rust target>-<构建编号>`。用相同入口和平台版本打包。核对 macOS 签名、公证和 Linux 动态库。将同一版本的一个主包与三个平台包作为审核过的 Release 资产，保留完整源码和许可证。

发布任务只能从正式版本标签手动触发。先在 GitHub 配置 `daemon-npm-candidate` 环境审批和标签限制，并为每个 npm 包配置该工作流的可信发布身份。审核四行按文件名对应的校验值，按 [脚本](../scripts/daemon-release.mjs) 规则将四行 `SHA256  文件名` 整行排序、以换行结尾并计算总 SHA-256。流程下载公开 Release 资产并再次验包，先发布平台包，逐一回读完整性，再发主包。已发布版本仅在摘要一致时跳过。发布标签仅为 `candidate`。逐平台从 registry 全新安装验证通过后才可推进正式标签与签名源。

## 测试与性能复现

```sh
cargo test --offline --locked --no-fail-fast
bun run protocol:check
bun run --filter @launcher/client check
bun run --filter @launcher/client test
bun run --filter @launcher/web typecheck
bun run --filter @launcher/web test
bun run --filter @launcher/mobile typecheck
bun run --filter @launcher/mobile test
node scripts/daemon-release.mjs inspect-local dist/daemon
node scripts/test-daemon-registry.mjs
cargo test --locked --release -p launcher-core -p launcher-daemon -p launcher-manager \
  --test daemon_transport -- --include-ignored --nocapture --test-threads=1
LAUNCHER_WSS_NETWORK=1 LAUNCHER_WSS_BENCH=1 LAUNCHER_WSS_STRESS=1 \
  LAUNCHER_WSS_STRESS_ROUNDS=3 bash scripts/test-daemon-wss.sh
bash scripts/test-daemon-update.sh "$PREDECESSOR_CLI" "$PLATFORM_TGZ"
node scripts/daemon-soak.mjs --pid "$MANAGER_PID" --seconds 1800 --interval 10
```

全量测试使用临时 HOME、独立 XDG 目录与隔离的提供商脚本。双版本测试构建方法见构建矩阵，前一版通过专用环境变量标识为 `0.3.8-rc.1`。它和 `0.3.8` 是两次原生编译，模拟前后版本，不能替代真实历史发布版的迁移验收。延迟模拟使用回环 TCP 双向中继，在 TLS 下面加入延迟，使用同连接 Ping/Pong 作参照。资源采样汇总 `ps` 的进程树 RSS 与 CPU，不采集命令行和聊天内容。RSS 累加可能重复计入共享页面。


## 2026-12-14 首轮本机验收结果

本轮在 Apple M1 Pro、macOS 27.3、Rust 1.97.0、Node 22.23.2、Bun 1.3.11 上执行。工作区基点为 `9339eff`，候选构建为 `dev-0.3.8-aarch64-apple-darwin`。测试使用隔离数据和本机回环。**当前可以在 Apple Silicon Mac 上试用，尚未通过生产试点。**

### 正确性与恢复

| 检查 | 实际结果 |
| --- | --- |
| Rust 工作区 | 默认测试 1,236 项通过，0 失败。离线测试会在子进程重复输出，按一个用例计算。34 个默认忽略项中另跑了 2 个传输基准和 1 个数学缓存基准，均通过。其余包括 30 个外部环境用例和 1 个文档示例 |
| TypeScript | SDK 50、Web 154、移动端 154，共 358 项通过。三处类型检查、打包脚本类型检查、冻结锁文件安装和协议生成一致性检查通过 |
| 工具与桌面 | Cua SDK 的 54 个原生方法冒烟检查通过。开发 watcher 已重建并拉起 Debug 应用及子进程，应用签名校验通过。未做视觉测试 |
| 存储 | Drizzle 元数据校验通过，在临时副本重新生成无差异。覆盖提交失败、冷读、重复位置、删除后迟到写入、单写者、备份隔离还原、外部动作中断后的核对。模拟提供商的离线执行覆盖单次、未预存会话、排队、旁观者和发起端退出 |
| npm | [安装测试](../scripts/test-daemon-package.ts)覆盖缺平台包、禁用安装脚本、独立运行、缺库、凭证权限和移除 Node 后重启。[本地 registry 测试](../scripts/test-daemon-registry.mjs)仅指定主包，在线及关闭本地 registry 后的缓存安装均正确选择 darwin-arm64。上面的 Bash 示例已实际执行 |
| WSS | 不信任证书、错误凭证、配对码单次消费、Web 记住登录、跨端管理、撤销、轮换、实例身份不符、worker 停机与重启均按预期处理 |
| 大响应与恢复 | [传输测试](../crates/launcher-core/tests/daemon_transport.rs)共 7 项通过。核对 3,000 条增量、9 组各 2,048 条回放、400 个历史游标、超过 48 MiB 的分块响应与后续请求 |
| 跨版本 | [双版本测试](../scripts/test-daemon-update.sh)覆盖签名与摘要错误、旧客户端阻塞、同 ID 重试和冲突、撤销预约发起人、断网后重启、另一端取消、整套回退、升级后重启与引导程序修复 |

双版本演练通过业务协议写入 1,000 个合成会话，每个含一条消息。初次写入、故障回退、升级成功、重启并修复引导程序后，逐个核对会话 ID、标题、消息 ID 与正文。三轮独立实例全部一致。每轮从发出请求计时至另一端能查到终态，包含本地包准备、备份、健康检查及查询开销。

| 动作 | 第一轮 | 第二轮 | 第三轮 |
| --- | ---: | ---: | ---: |
| 正常升级 | 11.098 s | 11.079 s | 11.033 s |
| 提交前使候选管理器不可用，自动回退 | 21.293 s | 21.291 s | 21.308 s |

这些样本未单独测量禁止写入窗口、主机冷启动或大型迁移。三轮不足以估算生产环境重启 P95。

### 延迟和资源

下表单位为毫秒。GetSettings 每组预热后测三轮，列出各轮分位数的最小值至最大值，测量请求均成功。直连组使用 Rust 客户端与模拟后端，受管组使用 Node 客户端和真实的管理器、worker。两组客户端和业务实现不同，不能直接相减估算 TLS 开销。

| 路径 | 每轮请求数 | P50 | P95 | P99 |
| --- | ---: | ---: | ---: | ---: |
| 直连 WS，1 连接 | 1,000 | 0.085–0.115 | 0.142–0.169 | 0.191–0.217 |
| 受管 WSS，1 连接 | 1,000 | 0.135–0.143 | 0.186–0.217 | 0.227–0.267 |
| 受管 WSS，3 连接 | 3,000 | 0.162–0.170 | 0.222–0.247 | 0.267–0.353 |
| 受管 WSS，8 连接 | 8,000 | 0.237–0.248 | 0.368–0.406 | 0.473–0.625 |
| 受管 WSS，8 连接，模拟 RTT 40 ms | 1,000 | 46.234–47.154 | 51.991–53.391 | 54.688–67.496 |
| 受管 WSS，8 连接，模拟 RTT 100 ms | 1,000 | 105.500–107.431 | 111.215–113.279 | 113.342–118.196 |

- 受管回环 GetSettings 三组共 36,000 次，最慢一轮 P95 为 0.406 ms，低于 10 ms 目标。模拟 40 和 100 ms 网络时，同轮 RPC 和回显的 P95 差值最大分别为 0.747 和 1.327 ms，低于 15 ms 目标。
- 直连同连接限速读取约 10 Mbit/s 时，曾复现写阻塞拖慢审批。修复后 release 复测，审批和取消各 51 次，P50 / P95 / P99 分别为 0.381 / 2.499 / 5.722 ms 和 0.266 / 2.577 / 11.591 ms。计时截止到模拟后端收到命令。实际提供商的响应、WSS 大文件传输和公网丢包仍需单测。
- WSS 异常断开先在延迟测试实例跑 3 × 1,000 次，再用新实例跑 5 × 1,000 次。每轮等待 5 秒后，管理器和 worker 分别为 1 和 14 个线程、11 和 10 个文件描述符，epoch 未变，后续 RPC 正常。第二组 worker RSS 从约 19.4 MiB 升至 46.1 MiB，最后三轮约为 45.6、45.8、46.1 MiB。需长测区分分配器保留内存与持续增长。
- 另开空实例、关闭后台配额，90 秒内每 5 秒采样一次，共 19 个样本。管理器和 worker 的 RSS 中位数分别为 5,968 和 9,632 KiB，合计约 15.2 MiB。两者 CPU 中位数在 `ps` 显示精度下为 0%。没有额外常驻子进程。此处未测每连接堆分配或 30 分钟空闲增量。

## 当前开发包与发布边界

本轮本机开发包的 SHA-256 可用 `node scripts/daemon-release.mjs inspect-local dist/daemon` 复核。重新编译后摘要可能改变。

| 文件 | SHA-256 |
| --- | --- |
| `lakphy-launcher-daemon-0.3.8.tgz` | `9aece4ca51e68e935752870a85ca93921f3ab9273155db3f7726c0ed8b30b02d` |
| `lakphy-launcher-daemon-darwin-arm64-0.3.8.tgz` | `1f4fc7060bce2440c171c880a8133a70f7b5507bda2ef1d48d7ab775990975d3` |

- `git diff --check`、新增文件行尾空白、工作流 YAML 解析、Shell 和 Node 脚本语法检查通过。全仓 `cargo fmt --all -- --check` 仍报 44 个文件，逐个对照 HEAD 均已有格式差异。保留了原有样式。编译仍有 `opencode_api.rs` 和 `review_diff.rs` 的未使用代码告警。
- Linux x64 和 ARM64 只配置了原生 CI，尚无运行结果。使用真实目标机完成系统服务登录、注销、开机、断电恢复和外网验证后再推广。还需四端真机互通、真实提供商、长期并发、24 / 72 小时断网重启测试与大库迁移对账。
- 未注册个人系统服务、迁入真实会话或执行公共发布。正式发布需核实 npm 权限、平台分发签名和公证、正式信任根及更新源。当前仅用临时私钥和本地目录演练更新。

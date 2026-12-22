# Launcher 编译资源调查与实施方案

> [P1 实施结果与回归验证](p1.md)记录了消息行增量编译、冷构建依赖、调试对象增长和历史清理。后续的容量上限和快照保留规则见[开发指南](../../CONTRIBUTING.md#development-cache-retention)。

> [P0 实施结果与回归验证](p0.md)记录了后续实测。全局关闭 ThinLTO 导致运行热点退化，最终保持开发配置，改为隔离调色板构造并优化构建队列。以下为改动前的调查记录。

## 后续验证：共享库的调试对象

macOS 的 [dev watcher](../../scripts/dev.ts) 将 P1 的 `split-debuginfo="off"` 扩展到桌面和 daemon 都使用的 client、protocol、transport、diagnostics，以及 daemon 使用的 manager。保留应用和 daemon 可执行文件的原有调试配置。首次切换会生成新指纹并重编受影响的依赖，旧产物可能暂时并存。

在隔离副本用 Rust 1.97.0 执行 `cargo build --locked --offline --lib -p launcher-client`，先测默认配置，再加上述四个共享库的 watcher 参数。两组各自预热后，交替切换 `client.rs` 中 `could not start launcher-daemon client thread` 的首字母大小写各 10 次，舍弃前两次。用 [measure.py](measure.py) 的 snapshot 按 inode 去重，比较第 2 次和第 10 次完成后的分配块。

| 8 次修改 | debug 目录净增长 | 新增独立对象 | 单次编译耗时中位数 |
| --- | ---: | ---: | ---: |
| 原配置 | 40.59 MiB | 136 | 2.83 s |
| 共享库使用归档内行表 | 0 MiB | 0 | 2.56 s |

两组顺序执行，耗时受机器负载影响。该结果只描述这组热编译，无法推算整个工作区的空间上限或冷编译成本。另用新配置构建了桌面、REPL 和 daemon，在副本中模拟了三天前的缓存并回收 17 个增量目录。回收前后，桌面和 daemon 共六处 LLDB 断点解析结果一致。

## 原始调查

适用范围为提交 `93f86e7` 的 macOS 开发构建。机器为 Apple M5 Pro，18 核、64 GiB，macOS 27.3，Rust / Cargo 1.96.0。以下数据来自同一台机器的开发日志、构建目录和隔离实验。Linux、Windows、从零编译与发布版需要各自测量。

**第一步先验证开发版关闭局部 ThinLTO。随后跳过过期打包，控制调试对象增长。** 本次主题编辑的主要 CPU 成本在主库代码生成，长时间卡住还可能包含 Cargo 锁等待。缓存混用了开发、测试和多种依赖特性。没有证据将这些开销归于运行中的渲染循环或内存泄漏。

在隔离副本中，仅对桌面主库关闭局部 ThinLTO。修改一个颜色并生成 Launcher 与 JS REPL 两个程序，较近的一次基线耗时为 10.05 秒，实验组为 2.51 秒。CPU 时间下降约 89%，峰值 RSS 下降约 43%。每轮新增的独立目标文件从 50.2 MiB 降到 48 KiB。只有这个局部磁盘指标超过了 100 倍。项目的默认配置和产品代码保持原样。

## 100 倍目标的边界

将“降低 100 倍”定义为同一任务、同等产物、各项剩余不超过 1%。以首轮热编译和当时磁盘快照为例，各项的分母不同。

| 指标 | 本机基线 | 1% 要求 | 约束 |
| --- | ---: | ---: | --- |
| 改一个颜色后生成两个桌面二进制 | 11.83 s | 118 ms | 这台机器上无改动的同类 Cargo 调用也约 300 ms，尚未计入 1 s 防抖与签名 |
| 该编译的 CPU 时间 | 39.33 CPU s | 0.39 CPU s | 需要几乎完全跳过原有编译工作 |
| 同一进程组采样峰值 RSS | 2,285 MiB | 22.85 MiB | 仅空构建就观测到约 189 MiB |
| 当时整个 `target/debug` 的占用 | 25.57 GiB | 262 MiB | 单是签名 App、主程序和 daemon 三项去重后约 283 MiB，还需放库与增量缓存 |

这些是对**现有本机构建路径**的约束。可把 100 倍作为某个可消除工作的目标，例如资源变更时的 Rust 编译次数或每轮多余目标文件增长。四项要分别报告。不能以热缓存对比冷构建，或把 `cargo check`、删缓存、转移到远端的成本记为同口径收益。

## 一次编辑的成本

### 真实开发记录

读取本机该工程 watcher 的一段 `watch3.log`，按每次 Cargo `Finished` 前的 `Compiling` 项分组，剔除出现构建目录锁等待的区段。不同改动的工作量有差异。表中只含 Cargo 时间，未计入打包和重启。

| 该轮重编译的包 | 成功样本 | 中位耗时 |
| --- | ---: | ---: |
| daemon 无需编译 | 11 | 0.21 s |
| app 无需编译 | 10 | 0.30 s |
| 仅 launcher | 11 | 18.85 s |
| launcher-core、launcher-daemon | 23 | 16.44 s |
| protocol、client、core、manager、daemon | 7 | 24.12 s |
| protocol、client、launcher | 5 | 28.16 s |

- 32 次 app 构建请求中，28 次完成签名，16 次启动，12 次在签名后检测到更新而放弃启动。**42.9% 是已签包的过期率**。其中一些可能在签名时才过期，不能把这部分比例直接当作能节省的时间。
- 6 次出现 `Blocking waiting for file lock on build directory`，其中 4 次整条 Cargo 命令耗时 105、112、146、233 秒。日志无法拆出各自等锁时长。测试日志里也出现了锁竞争，不能据此断定同一时刻的持锁者。
- Cua SDK 在该段中只编译一次，用时 107 秒。它在[独立 release 目录](../../scripts/cua-host.ts#L91)构建。Swift Helper、Web 和 Cua 都已有缓存，仍需区分首次未命中与热命中。

### 单变量实验

用 APFS 写时复制隔离源码和缓存，保留副本内部硬链接。沿用当前开发环境的 `gpui_platform/runtime_shaders` 和原有 Ghostty，未裁剪桌面功能。该特性来自本机 watcher 的 Cargo 包装脚本，仓库默认仍是预编译 Metal。桌面测试每次只切换 [Theme::dark 的 canvas](../../src/theme.rs#L116) 一个常量，`0x161618 ↔ 0x161619`。未运行副本的 UI、打包脚本或第二个 watcher。首次迁移缓存、重建 Swift 模块、切换配置的预热均剔除。

| 热编译变体 | 次数 | 耗时 s | CPU s | 峰值 RSS MiB | 新增对象 MiB | 新增对象 inode |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 首轮基线 | 4 | 11.83 | 39.33 | 2285 | 50.2 | 46 |
| 仅改为 -j1 | 2 | 34.11 | 35.16 | 1613 | 50.2 | 46 |
| 仅拆出字体 | 4 | 9.68 | 32.59 | 2148 | 50.2 | 46 |
| 拆出字体 + launcher 包 packed | 4 | 18.98 | 42.31 | 2135 | 0 | 0 |
| 还原基线复测 | 2 | 10.05 | 33.76 | 2303 | 50.2 | 46 |
| 两个桌面 bin · 仅主库 -Clto=off | 4 | 2.51 | 3.84 | 1308 | 0.047 | 1 |
| 仅将深浅色构造函数移到子模块 | 4 | 10.17 | 34.27 | 2287 | 50.2 | 46 |
| 仅编主库 · 默认 | 2 | 9.79 | 32.93 | 2289 | 50.2 | 46 |
| 仅编主库 · -Clto=off | 4 | 1.99 | 2.09 | 1325 | 0.047 | 1 |
| daemon · 默认 | 2 | 4.44 | 8.09 | 1191 | 16.2 | 12 |
| daemon · 仅 core packed | 2 | 4.44 | 8.15 | 1191 | 0 | 0 |

- `CPU s` 为 `/usr/bin/time -l` 的 user + sys。峰值为每约 0.15 秒采样一次的进程组 RSS 之和，可能重复计算共享页和漏掉瞬时峰值，不能等同于物理内存压力。磁盘列为 `deps/*.rcgu.o` 按 inode 去重后的净增长，**不等于 SSD 写入量或整个 target 的净增长**。各列分别取中位数。
- 首轮 [Cargo timings](https://doc.rust-lang.org/cargo/reference/timings.html) 显示主库约 10.82 秒，其中前端 1.68 秒、代码生成 9.13 秒。随后主程序约 0.58 秒，JS REPL 约 0.35 秒，两者并行。此次小改动应先缩小代码生成范围。换链接器即使消掉全部末端耗时，对整轮帮助也有限。
- 首轮基线每轮主库产生 256 个带新后缀的对象路径，按 inode 比对只有 46 个新对象。不要把路径数当作实际重编译单元数。`-j1` 把峰值压低约 29%，耗时变为 2.9 倍，CPU 总量约少 11%。保留现有 `jobs = 4`，内存紧张时才考虑临时限流。

### 哪些改动有效

**最强信号来自主库的局部 ThinLTO。** [Cargo 默认的 `lto = false`](https://doc.rust-lang.org/cargo/reference/profiles.html#lto) 在当前优化等级和多代码生成单元下，仍允许同一个 crate 内的 ThinLTO。显式 `"off"` 才禁用这一层。主库实验只改变这一个选项，热编译中位数从 9.79 秒到 1.99 秒，CPU 时间从 32.93 降到 2.09 秒，峰值 RSS 从 2,289 到 1,325 MiB。前端仍约 1.3 秒，代码生成阶段从约 8 秒降至约 0.3 秒。修改同一个字面量时需要重新生成的对象从 46 个降至 1 个。这个结果说明本例中跨单元优化放大了微小改动。

**计入两个桌面可执行文件后**，与还原基线相比，耗时 10.05 → 2.51 秒，约快 4 倍。CPU 时间 33.76 → 3.84 秒，约省 89%。峰值 RSS 2,303 → 1,308 MiB，约省 43%。四轮对象文件增量均为 48 KiB，约为原来 50.2 MiB 的 1/1,070。此项只度量新增的独立 `.rcgu.o` 文件块。此次优化组的整个 profile 四次净变化依次为 +51.4、+45.1、−0.8、+1.0 MiB，增量缓存有保留和轮换。不能把 1,070 倍用于总磁盘、写入量或其他编辑场景。

**实验范围。** 主库组用 `cargo rustc --lib`，桌面双 bin 组用 `cargo build`，并在隔离目录以临时 `RUSTC_WRAPPER` 仅对 `--crate-name launcher --crate-type lib` 追加 `-C lto=off`，其余依赖维持原编译选项。它们都不等于全局 profile 的结果。样本量小、顺序执行，首轮机器上另有编译，未混入本组 CPU 统计，但会影响调度与频率。还原基线与首轮差异约 15%，因此以还原后的相近基线交叉判断。全量冷编译、真实签名启动、长会话帧耗和运行能力仍需另测。

- **拆出字体**后，[原本内嵌的 16 个 TTF](../../src/assets.rs#L231)位于一个无依赖的本地 `launcher-fonts` 库。三组数据从 `const` 改为 `pub static`，保留 `include_bytes!`。逐字节检查发现每个原始字体在两个版本最终程序里都恰好出现一次，大小同为约 94.81 MiB。主库 .rmeta 从 52.82 到 9.98 MiB，.rlib 从 227.36 到 148.15 MiB。新字体库仍有 72.74 MiB 的 .rlib。与还原基线相比每轮耗时仅低约 4%，对象增量相同。不能把主库缩小的数字直接当成整个工程的节省。
- **调整整个桌面包的调试信息**会增加时间。macOS 的 [Cargo 默认策略](https://doc.rust-lang.org/cargo/reference/profiles.html#split-debuginfo) 会保留分散的调试对象。给拆出字体后的整个 launcher 包改用 [packed](https://doc.rust-lang.org/rustc/codegen-options/index.html#split-debuginfo)，每轮新增独立对象为零，但主 bin 阶段变成约 9.7 秒。实测主程序 dSYM 约 181 MiB，REPL 约 10 MiB，主程序与 dSYM UUID 匹配，LLDB 可查到 `theme.rs:116`。不建议这样全包开启。
- **仅调整库的调试信息**值得优先复测。用 [server.rs:1026](../../crates/launcher-core/src/server.rs#L1026) 错误文本的一处大小写切换独立测 daemon。仅给 `launcher-core` 设 packed，daemon 仍按默认设置链接。两组各 2 轮，时间均约 4.44 秒，新增独立对象由 16.2 MiB 降到零。LLDB 两组都能定位 `serve` 的第 1026 行，daemon 没有额外 dSYM。只证明该行符号可解析，尚未覆盖所有断点、堆栈和测试目标。切换时首次构建额外生成了一套产物，前几轮目录净变化不可当稳态收益。

## 硬盘去了哪里

[测量脚本](measure.py)按 `(st_dev, st_ino)` 去重并累计 `st_blocks × 512`。下表前四项互斥。APFS 写时复制、快照、文件系统元数据会影响实际可回收空间。

| `target/debug` 内部 | MiB |
| --- | ---: |
| 仅 deps | 12,315 |
| 仅 incremental | 9,534 |
| 两者硬链接共享，计一次 | 3,238 |
| 其他，含 Swift 缓存、build 目录、程序和 .app | 1,095 |
| **总计** | **26,183** |

- 从文件类型看，`deps/*.rcgu.o` 约 9.66 GiB，27,459 个不同 inode。主库单个哈希下有 20 轮对象路径，core 单个哈希下有 36 轮。部分当前二进制的调试映射仍指向独立对象或归档成员。不能按文件名、年龄或链接数直接删除。
- 从增量缓存看，含共享部分共 12.47 GiB。桌面、core、protocol、client 分别约 5.21、4.13、1.56、0.95 GiB。按文件类型看，依赖图 4.55 GiB、查询缓存 2.69 GiB、LLVM 位码 1.84 GiB。这些分类有交叉，不能与上表再相加。
- 另有 `.launcher-cache` 约 1.9 GiB，其中 Cua 的独立 target 约 1.43 GiB，10 份 Web 缓存约 349 MiB。`node_modules` 约 959 MiB。未将全局 Cargo、Bun 或其他工程的缓存计入主工程。
- 当前开发、测试和不同特性组合留下了多套产物。`liblauncher` 与 `liblauncher_core` 各有三个 .rlib，GPUI 的运行时、构建脚本、`test-support` 也有不同指纹。保留 [GPUI 测试功能的隔离](../../Cargo.toml#L68)，否则会改变刷新行为。历史缓存总量不能代表刚克隆后首次启动的成本。

## 实施顺序与验收条件

下列指标是建议验收门槛。每个阶段单独提交，先比较相同工作负载，再决定是否保留。避免一次改动同时更换依赖、编译选项和事件队列。

### 1. 先测整个开发配置的 LTO 开关

在独立副本里以 `CARGO_PROFILE_DEV_LTO=off` 作为唯一变化，给桌面和 daemon 使用相同设置。首次切换会改变大量依赖指纹，单列这一轮的时间、峰值和占用。不要交替切换同一个 target。与默认组比较长会话、终端、Markdown、列表滚动和文本布局的同负载帧耗，检查签名和符号。若主要编辑场景达标且运行效果无退化，候选正式改动仅为根 `[profile.dev]` 增加 `lto = "off"`，保留 O1/O2、断言、行表、增量及 release。注意 test 默认继承 dev，也要复测。

如果全局关闭使依赖的运行性能退化，撤回这个单行选项，再考虑缩小模块边界。Cargo 的 [package override](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides) 不能单独设置 `lto`。实验用的临时编译器包装脚本会增加缓存一致性风险，不建议作为正式构建方案。

### 2. 控制重复工作和排队

[dev.ts](../../scripts/dev.ts#L318) 在 app 路径上先编 daemon，再由 [bundle.sh](../../scripts/bundle.sh#L62) 编两个桌面 bin。[过期检查](../../scripts/dev.ts#L495) 在完整打包之后。[打包路径](../../scripts/bundle.sh#L164) 每轮复制 Web、重建整个 .app、解包 Ghostty 资源，并重签 Sparkle、REPL 和主程序。源码变更已经串行和防抖，重复主要出现在构建期间有新事件时。

1. 给每轮记录事件类别、版本、排队、Cargo、资源、签名、启动和最终是否采用。把脚本拆成“生成产物”和“打包”两个阶段，复用 `LAUNCHER_SKIP_CARGO_BUILD` 的已有入口。仅当前轮确认所需二进制就绪后，才把该变量传给打包子进程。保留当前编译参数与平台差异。
2. 合并变更用受影响步骤的并集。Rust 完成后、签名前和发布前各核对 app 版本。过期则保留新任务，跳过尚未开始的旧步骤。保留独立 daemon 版本，daemon 更新不能吞掉待发布的 app。初次启动后也要处理积压事件。不要杀掉正在提交增量缓存的 rustc。
3. 新包在同卷临时目录中组装并验证，成功再替换。失败留住旧包。代码签名身份、稳定的指定要求、Helper 权限、嵌套签名顺序及 Ghostty 校验不变。先用现有缓存，再评估按身份和内容缓存已签的嵌套组件。不要让签名原地修改与缓存或 Cargo 共享的硬链接。
4. 使用下面的输入表驱动 watcher，复用 [Web 输入列表](../../scripts/bundle-web.ts#L15) 和 [build.rs 输入](../../build.rs#L24)。补齐缺失监听项。缺文件、未知事件、溢出、工具链变化或前次失败都走保守重建。随开发进程载入的脚本或环境变化需要明确重载策略。

| 典型输入 | 至少刷新 | 验收 |
| --- | --- | --- |
| 桌面 UI Rust、TTF | 桌面和签名 | daemon 已就绪且输入未变时零 daemon 编译 |
| core、daemon、manager、[数据库迁移](../../crates/launcher-core/build.rs#L14) | daemon | 仍可热切换，无桌面签名或重启 |
| Web 源码、Vite 配置、Web 包依赖 | Web 和签名 | 二进制有效时零 Rust 编译，仍校验 patched WASM |
| 图标 SVG、语言文件 | 按依赖合并 Rust、Web、打包 | 三语、图标、内嵌资源同步更新 |
| protocol、client、transport、diagnostics、根清单、编译配置 | 两侧 Rust 和受影响的资源、签名 | 不丢跨端更新，不混用测试特性 |
| 终端 Swift / 构建脚本、Info.plist | 按 build.rs 重编相关产物并打包 | 终端、更新元数据与签名一致 |

**验收时**回放编辑期间再次保存、只改 daemon、改完 Web 再改 Rust、构建失败恢复、首次启动中再改动等序列。已判过期版本不得进入下一阶段，过期包发布次数为零，最后一个有效版本必须启动。记录保存至可用的 p50/p95，分别报告有无锁等待。先把全量测试与高频编辑错峰，只有锁等待仍占主导时才试用有容量上限的独立测试目录，并合计两边磁盘占用。

### 3. 缩小源码重编译范围

[桌面主库](../../src/lib.rs#L31)的现有依赖文件涵盖 82 个 Rust 文件、约 10.68 万行。[core](../../crates/launcher-core/src/lib.rs) 约 8 万行。这里包含注释和测试源，不能用行数推算编译时间。以下改动按成本和证据择优。

- 先用热点模块的实际改动验证编译边界。仅把 `Theme::dark/light` 移到同 crate 的子模块，本次仍新增 46 个对象，收益不足。优先提取稳定、内聚、依赖单向且有现成测试的代码，避免机械拆文件。
- 字体原始字节适合放在一个无 GPUI 依赖的叶子库，保持顺序、字重、CoreText 和 GPUI 注册、Mermaid 字体数据库及离线能力。只有多轮磁盘增长或内存确认受益才合并，避免为少量时间收益增加维护面。不要在渲染时读取字体文件。
- [REPL](../../src/bin/launcher_js_repl.rs) 只需要 [js_repl.rs](../../src/js_repl.rs) 及其窄依赖，当前却在桌面包内。若独立工具开发频繁，可把 REPL 和 rquickjs 移到独立 package，保留同名 bin、`CARGO_PKG_VERSION`、能力检查、stdio 协议和进程回收，更新三个平台的打包脚本与 CI。验收为独立构建无需 GPUI，UI 改动后 REPL 保持 fresh。当前它与桌面链接并行，单独拆分的整轮收益有限。
- 词库在 [桌面](../../src/lib.rs#L3)、[core](../../crates/launcher-core/src/lib.rs#L9)、[protocol](../../crates/launcher-protocol/src/lib.rs#L9)重复展开。可在共享层提供翻译接口，保留借用、插值、语言切换、回退和 YAML 变更跟踪，迁移表内容没变化时不重写。再按 timings 决定是否分离纯 Markdown 解析等稳定模块。避免为降低泛型数量在每帧增加堆分配或动态派发。

### 4. 控制磁盘增长，保留符号与增量能力

- 先试 macOS 的 dev 构建只对 `launcher-core` 使用 `--config 'profile.dev.package.launcher-core.split-debuginfo="packed"'`。确认 dSYM、断点、行号、崩溃符号化、测试二进制与增量速度。仅在连续编辑后整个目录增量确实下降时保留。若同时改 LTO，需要再测两项合用的边际收益，不能叠加百分比。
- Web 缓存先做占用报告和淘汰预览。以本次 10 个等量快照为例，若只保留最近成功的两个，理论少约 279 MiB。实际按容量和最近使用时间淘汰，保护当前版本、并发使用和临时目录。Cua 先保留固定 revision、补丁、完整 SDK 与头文件，单独管理可再生的编译缓存，统计下次未命中成本。不要自动清空整个 target 或用户数据。
- 已有历史对象不会因新配置自动消失。先在独立目录测相同的 30 次改动序列，比较第 5 到 30 次的占用增长。需要迁移旧缓存时先结束相关构建，确认调试会话、旧签名包和回滚不再依赖它。此次未清理用户缓存。

### 5. 优化冷构建与共享依赖

[开发配置](../../.cargo/config.toml#L31)已有 `jobs = 4`、`line-tables-only`。[Cargo.toml](../../Cargo.toml#L197) 将开发包设为 O1、非工作区依赖设为 O2。发布版才显式用跨 crate 的 thin LTO 与单代码生成单元。按 [Cargo 配置优先级](https://doc.rust-lang.org/cargo/reference/profiles.html#overrides)，只加 `build-override` 盖不过通配包设置。先测冷构建关键路径，保留 GPUI、布局、文字和图像热路径优化。

1. **稳定目标集合**。macOS 普通及构建依赖按包 ID 去重，桌面 512、daemon 253、交集 214。按本机 timings 二者各有 730、350 个构建单元。相同包可因目标、构建角色、[特性合并](https://doc.rust-lang.org/cargo/reference/features.html#feature-unification)而产生不同产物。日志中同一轮确有两次编译 protocol/client 的情况。隔离测试一次 Cargo 调用同时选择三个 bin，对比冷启动与共享层改动。若采用，稳定选择集合，避免交替产生第三套指纹。验证 daemon 的序列化、错误隔离、热切换，若引入 UI 耦合或重复产物则保留分离路径。
2. **移除不必要的构建依赖**。锁定的 [GPUI macOS 清单](https://github.com/egoist/zed/blob/57bd4fe181639797d395978d5de17bc9e10a6219/crates/gpui_macos/Cargo.toml#L67-L69) 另编一份宿主 GPUI。[build.rs](https://github.com/egoist/zed/blob/57bd4fe181639797d395978d5de17bc9e10a6219/crates/gpui_macos/build.rs#L71-L102) 使用它取得源码目录。在现有 `waku-webview` 分支对应的源码副本试验验证相邻目录后再定位，保留普通依赖、五个输入源文件跟踪和 cbindgen。只在仓库布局及独立发布方式都可用时推进上游补丁。逐项比较生成的 scene.h、Metal 两种模式及功能。不要原地改全局 Cargo 缓存。
3. **检查 AVIF 编码可达性**。[通用 image 声明](../../Cargo.toml#L60)关闭默认特性，[macOS 声明](../../Cargo.toml#L86)又打开。锁定的 [GPUI 清单](https://github.com/egoist/zed/blob/57bd4fe181639797d395978d5de17bc9e10a6219/Cargo.toml#L640-L658) 已明确选择除 AVIF 编码外的格式。可试去掉 macOS 的重复声明，核查 `cargo tree -e features -i image` 及 `ravif` 链。保留右栏 AVIF 文件处理、截图、粘贴、WebView、Mermaid 及所有既有格式。发现任何依赖编码能力的入口就放弃该改动。

## 复现与合并门槛

在仓库根执行 `python3 docs/build-cost/measure.py` 仅读取本地目录。带命令时脚本会执行命令，计时包含 Cargo 子进程，目录扫描在计时之外。`--dir` 只决定统计哪个目录。建议在独立源码副本使用独立 target，保持同一 Rust、SDK、缓存源与编译特性。测冷构建用新的空目录，先报本地依赖已缓存的结果，联网下载另列。不要在 watcher 管理的目录做实验。

```sh
# 在独立源码副本中使用，与日常构建保持同一组 features。
export CARGO_TARGET_DIR="$PWD/target"
python3 docs/build-cost/measure.py -- cargo build --locked --timings \
  -p launcher --bin launcher --bin launcher_js_repl
python3 docs/build-cost/measure.py -- cargo build --locked --timings \
  -p launcher-daemon --features dev-binary --bin launcher-debug-daemon

# 主库级诊断，对照组去掉命令末尾的 -- -C lto=off。
python3 docs/build-cost/measure.py -- cargo rustc --locked --timings \
  -p launcher --lib -- -C lto=off

# 全 dev profile 候选，在预热过相同设置的独立目录中比较。
CARGO_PROFILE_DEV_LTO=off python3 docs/build-cost/measure.py -- \
  cargo build --locked --timings -p launcher --bin launcher --bin launcher_js_repl

# 单独实验联合构建。只在本机原本使用运行时着色器时补加对应 feature。
python3 docs/build-cost/measure.py -- cargo build --locked --timings \
  -p launcher --bin launcher --bin launcher_js_repl \
  -p launcher-daemon --features launcher-daemon/dev-binary --bin launcher-debug-daemon
```

- 本次桌面命令另加 `--offline --features gpui_platform/runtime_shaders`，相关本地依赖已就绪。[采样表](samples.csv)按执行顺序列出 34 轮热编译，去掉预热。`a_flip` 与 `a2_flip` 是两组基线，`f_flip` 是字体拆分，`packed_flip` 在字体拆分上切换符号格式，`app_off_flip` 为双 bin 的局部 LTO 实验。`profile_delta_mib` 为整个 debug 目录的净变化，可为负数。判断方案时要另计配置迁移的首次重编译和新旧目录并存峰值。
- 每项改动先按 A/B/A 复测，再重复至少 20 次日常编辑取 p50/p95，冷构建独立重复至少 3 次。覆盖无改动、主题、复杂的消息行、core、protocol、Web、翻译、Swift 和测试并发。记录 CPU 秒、峰值 RSS、磁盘存量和斜率、实际写入量、Cargo 时间与保存到可用时间。实际写入量另用 Instruments 的文件活动跟踪，不能从目录净变化推断。
- 建议保留门槛为主要场景的目标指标改善至少 15%，其他指标超过 5% 的稳定退化需解释并重新取舍。对纯去重改动可直接用冗余工作降为零验收。任何能力、视觉、响应性、可访问性或调试功能退化均回退该项。保留 release 设置独立验证。
- 实施时按仓库 CI 跑 `cargo test --locked`、`bun run protocol:check`、三平台构建和相关 Helper/REPL 测试。用真实 watcher 验证成功签名、失败恢复、资源一致性和热更新。对涉及渲染的变更按[性能手册](../performance.md)复验同一份长会话的帧耗与流式 CPU，视觉验证按项目约定另行安排。本次为调查与隔离编译，未跑完整回归或视觉测试。

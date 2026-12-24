# 路线图

> 草案，2026-11-15。`docs/` 是已实现的规范；本文件只写未做的部分、顺序与未定事项。

## 1. 当前位置

| 层 | 已交付 | 规范 |
|---|---|---|
| 语言与格式 | 指令表、`.csp` 镜像、装配期名字绑定、rig 指纹 | [`isa.md`](docs/isa.md) [`binfmt.md`](docs/binfmt.md) [`asm.md`](docs/asm.md) |
| 执行 | 定长 tick、sensor 快照、命令合并、fuel、`WAIT`/`YIELD`/`FLUSH` | [`exec.md`](docs/exec.md) |
| 宿主 | 多实例、tick 循环、trace、fault、动作目录 | [`vm.md`](docs/vm.md) |
| 中断 | `INTR`、原因模板（含 `{vs:name}` 字符串插值）、票据、多轮裁决、`Load`（可带输入参数）/`Silence`/`Restore`；事件带身体读数，rig 随握手一次交付 | [`interrupt.md`](docs/interrupt.md) |
| 边界 | body 与仲裁器各三种打包；`--decisions` / `--replay` | [`backend.md`](docs/backend.md) |
| 观测 | 纸带 `--record` 与精确重放 `--replay-run` | [`record.md`](docs/record.md) |
| 工程 | 三平台 CI、MSRV 1.89、`thumbv7em` no_std、QEMU 固件；nightly 跑 4096 例属性、变异测试、fuzz 语料回放 | `.github/workflows/ci.yml`、`nightly.yml` |

核心已足够支撑快路径；缺“写 → 跑 → 看 → 改”的回路与第一具真实身体。

## 2. 前提

来自产品文档 `ai-game.md`（不在本仓库）：

1. 实时性优先于推理能力：反应时间超过上限，决策再聪明也没有效果。
2. 快慢双路径：快路径质量越高，慢路径能被容忍的延迟越大。
3. 代码是 LLM 的母语，也是输入设备：csa 必须能现场写、现场编译、现场替换。
4. 感知不在实时链路里解决：全程录制，事后把时序数据交给慢路径分析。

## 3. 里程碑

顺序：先闭环，再扩面。H0、H1 与具体游戏无关；H2 才需要选定身体。

### H0 迭代回路 ✅ 0.5–1 周

源行、机器可读结果与助记符前缀规则都已交付；下一站是 H1。

| 编号 | 交付 | 验收 |
|---|---|---|
| R0.1 ✅ | `cyinea` 默认产出 debug 构建：镜像尾部内嵌调试段（`flags` bit 0，标签表 + `pc → 行:列`）；`--strip` 产出 release 构建 | debug / release 执行一致，哈希不同；`--strip` 的字节等于 release |
| R0.2 ✅ | `cyinevm` 在 fault 与 `INTR` 事件中渲染 `file:line:col`；`--trace` 是冻结的观察格式，不动 | 测试钉住 `(probe.csa:8:5)` 形式的输出 |
| R0.3 ✅ | `cyinevm --report json`：终态（`budget`/`halted`/`stopped`/`faulted`/`environment`）、tick 数、实例列表；诊断统一 `--json`（stderr JSONL），退出码分 `3/4/5` | 端到端用例钉住两条记录与三个退出码 |
| R0.4 ✅ | 助记符前缀一致性由 `crates/cyberspine-isa/tests/mnemonics.rs` 钉住（[`isa.md`](docs/isa.md) §11） | 违反规则的助记符让测试失败；7 条无前缀例外逐条核对 |

依赖：无。格式定在 [`binfmt.md`](docs/binfmt.md) §6.7。

### H1 可观察性 🟡 只剩 R1.4

纸带只存两条外部输入流（sensor 快照与裁决），其余由纯 VM 重放重新产生；R1.1–R1.3 已交付，
R1.4 未做。

| 编号 | 交付 | 验收 |
|---|---|---|
| R1.1 ✅ | `--record <file>`：一份 JSON 文档（hz / rig / `--var` + `sensors` 与 `rulings` 两个数组） | 录制不向 body 多发 `sample`，不改变任何 tick 的内容；`--record` 前后 `--trace` 一致 |
| R1.2 ✅ | `--replay-run <file>`：不驱动后端的精确重放，镜像必须精确匹配 | 重放 trace 与录制时逐字节相同；`rig`/`hz`/shape 不符各自被拒 |
| R1.3 ✅ | `InterruptEvent` 携带身体读数（`Sensors`），rig 在装配时交一次 | 仲裁器按名字取下标读到数值；maze 的 `--headless` 输出逐字不变 |
| R1.4 | 导演通道：本地 JSON 控制面 `state` / `switch <action>` / `pause` / `param` | 无中断也能换动作；慢路径能主动探查 |

依赖：R0.3。
R1.3 把 CSPA 升到 4（事件带 `sensors`），随后握手改带 rig 的 manifest，升到 5。

### H2 第一具真实身体 ⬜ 3–4 周

唯一需要选定游戏的里程碑。

| 编号 | 交付 | 验收 |
|---|---|---|
| R2.1 | 平台选型（D1、D2） | 决策记录写进 §5 |
| R2.2 | body crate：平台输入 / 状态做成 `Backend` + rig manifest | 指纹校验通过，`cyinevm` 能直接驱动 |
| R2.3 | 标准动作骨架：轮询 sensor、no-progress 探测、`INTR` 模板（从 maze demo 抽出） | 新动作从模板起步 |
| R2.4 | 延迟基线：loopback → 真实，报 p50/p99 | 数字进 `--report json` |

依赖：H1。
验收：4 个动作（走 / 打 / 跳 / 撤）+ 一次真实的“掉血 → fallback → 慢路径 → 切动作”。

### H3 慢路径接缝 ⬜ 1–2 周

| 编号 | 交付 | 验收 |
|---|---|---|
| R3.1 | 规则型 arbiter 参考实现（无网络、可测试） | 覆盖 H2 的四类中断 |
| R3.2 | 模型型 arbiter：超时降级到规则 | 模型不可用时 tick 不延长 |
| R3.3 | 决策模型接口（Jev 一类），不绑定具体实现 | 换模型只换一个 crate |

依赖：R1.3。

### H4 复盘闭环 ⬜ 1 周

| 编号 | 交付 | 验收 |
|---|---|---|
| R4.1 | run 归档：录制 + 裁决 + 目标 + 结局 | 一次 run 是一个目录，可搬移 |
| R4.2 | 分析包：时间轴摘要，直接喂 LLM | 同一 run 两次生成结果一致 |
| R4.3 | 回写规范：人 / LLM 同一条流程 | 文档 + 一个示例 run |

依赖：H1、H2。

### H5 未排期

- 屏幕-only 感知（无 mod / 无内部状态的游戏）。
- 多游戏 body 抽象与标准 rig 库（键盘 / 鼠标 / 手柄）。
- ISA 扩展：`.data` 数据段、`CALL`/`RET`；按运行期值取列表下标改为汇编期展开（§5.1），不进 ISA。
- 冻结 `isa_version`、发布 crates。
- 性能项：单块 arena、取消边界检查（[`exec.md`](docs/exec.md) §11）。

## 4. 明确不做

[`isa.md`](docs/isa.md) §12 之外，本路线追加：

- 调度器 / 动作选择。
- 全局变量、`spawn`/`await`、`FEQ`。
- 实时视觉感知（多模态推理进 16 ms 闭环目前不成立）。
- 游戏内存修改 / 注入作弊：若要做，单独文档，不进主路线。
- 实时把世界状态推给慢路径：录制替代，见 §2 第 4 条。

## 5. 未定事项

| 编号 | 问题 | 影响 | 建议 |
|---|---|---|---|
| D1 | 目标游戏 | H2 全部 | Minecraft / Fabric：能拿到可信状态 |
| D2 | 是否允许读游戏内部状态 | 感知质量 = 快路径上限 | 第一版允许；屏幕-only 放 H5 |
| D3 | 画面帧是否进 v1 录制 | 存储与帧率 | 先 PPM，每秒几帧 |
| D4 | 慢路径模型部署形态（本地 / 云） | H3 的延迟与降级策略 | 本地规则 + 远端模型 |
| D5 | 输入注入层级（游戏内 API / `SendInput` / 虚拟 HID） | 兼容性与工程风险 | 游戏内 API 优先；OS 层放 H5 |

### 5.1 已记录的设计（未实现）：汇编期循环展开

列表长度在装配期已知，所以"按运行期值取下标"不做成指令，而是把循环在装配期展开：`.for` 块按元素
复制一份，下标始终是常量。这样 `isa.md` §1 第 5 条（索引按构造合法、零运行期边界检查）和 G12
（只有 fuel 一种 fault）都不动，镜像格式与 `isa_version` 也不变。

```asm
.for k in inventory[0..8]        # 半开区间；`inventory` 单独写表示整段
    IVGET   i2, inventory[k]
    IEQ     i2, i1, L_found
    JMP     L_next
L_found:                          # 块内定义的标签按迭代改名（L_found@3）
    SEXCITE equip, names[k]
    JMP     L_done                # 块外标签原样
L_next:
.end
```

- 展开后 `inventory[k]` → `inventory_3`、`names[k]` → `names_3`，`L_found` 的引用与定义一起改名；
  块外看不见带后缀的名字。
- 循环变量是编译期 u32，只能出现在 `name[k]` 方括号里和数字立即数位置（`IMOVI i6, k`）；后者是
  "运行期给槽位、程序选元素"所必需的。
- 需要放开解析期限制：现在方括号与数字立即数只接受字面量（`text/imm.rs`、`assembler.rs` 的
  `split_ref`）。
- 待定：展开后指令数上限与嵌套深度；空范围是否报错（倾向报错）；是否要 `.slice name = list[a..b]`
  这种命名声明（倾向不要）。
- 为什么不是指令：`FVGETX`/`IVGETX` 一类会永久占用 ISA 与镜像契约，还要定义运行期越界语义，与
  "零运行期检查"冲突；展开只是 `.csa` 语言层，`.csp` 仍是静态镜像。

## 6. 风险

| 风险 | 触发条件 | 缓解 |
|---|---|---|
| 感知质量不足 | sensor 少或抖 | 选能读状态的游戏；sensor 先窄而准 |
| 延迟预算被击穿 | 裁决 / 模型同步阻塞 tick | arbiter 是非阻塞模型；R3.2 强制降级 |
| 输入被游戏拦截 | OS 层注入 | 游戏内 API 优先 |
| 回归无法自动化 | 真游戏依赖人工 | 录制回放进 CI |
| token 成本 | 每次中断都问模型 | 规则 / 决策模型挡在前面 |
| 工程失控 | 三个子系统并行 | H0 / H1 与游戏解耦 |

## 7. 变更记录

- 2026-11-15：草案：H0–H4 的范围与验收；D1–D5 未定。
- 2026-11-16：R0.1 / R0.2 落地；调试信息改为内嵌调试段（`binfmt.md` §6.7），不再用 `.cspd` 旁路。
- 2026-11-21：诊断重构（[`diagnostics.md`](docs/diagnostics.md)）：单一 `Diagnostic` 载体、每 crate 稳定码、`cyberspine-report` 唯一渲染器；`cyinea`/`cyinevm` 的 `--json` 与 `--report json`；退出码改为 `3/4/5`；fault/INTR 的源行路径按镜像目录解析（此前打印的是相对路径）。R0.3 完成。
- 2026-11-21：body 与 arbiter 的失败携带 `Cause`（码 + 消息 + help）；仲裁器失败跨线带码（预发布阶段不 bump 线上版本）。中断/裁决事件流搬进 `cyberspine-report`，`--json` 下与诊断、终态同一套记录。`Code` 支持运行时拥有的字符串，插件可以给自己的失败起名。
- 2026-11-24：拆出 `cyberspine-run-report`：诊断渲染留在 `cyberspine-report`，中断/裁决事件流与运行终态独立；`cyinea` 不再经由报告层链接 host/arbiter。
- 2026-11-24：maze demo 与 `cyinevm` 共用 `cyberspine-host::Run`（装载、登记、pump；现已并入 `cyberspine-runtime::Runtime`）和同一个事件渲染器；`maze --headless` 的输出与文档一致，并由快照钉住。
- 2026-11-24：诊断截断不再静默：`--json` 末尾追加 `kind:"truncated"`，人读末尾追加 `note`；诊断/事件渲染写不进 stderr 时按环境失败退出 5。
- 2026-11-24：`--decisions` 在运行结束时显式 flush；写盘失败（磁盘满、只读挂载）按环境失败退出 5 并报 `rt.decisions`。
- 2026-11-24：镜像写入路径补齐三条：`write_image` 拒绝超过 4 MiB 的产物，`verify` 先校验 debug 段再编码（短行表返回错误而非 panic），debug 标签名与 source 一样拒绝 NUL。
- 2026-11-24：body 的 `Failure` 消息按帧上限截断；RPC 服务对每个请求做 `catch_unwind`，把 body panic 变成 `PANIC` Failure，连接与后续请求继续。
- 2026-11-24：PR CI 覆盖 firmware 与 fuzz workspace 的 fmt/clippy/编译；xtask 的构建/检查调用带 `--locked`（`fmt` 除外）；maze 二进制补上 `finish` 的 0/1 与 `dylib:self` 测试；`assemble_unwind` 记录到 panic 时在退出返回非零。
- 2026-11-30：v0.1 收口：R0.4 由 `tests/mnemonics.rs` 钉住助记符前缀规则；#23 的三处扩展陷阱改成编译期/构造期拒绝；#25 收尾（`Unload` 自指被宿主拒绝，`cyinea --json` 帮助文案改为 stderr，快照随之更新）；#26 的 bump 分配器按绝对地址对齐并用 CAS 推进，`FSIN` 改为精确位断言，固件增加 `allocator` 检查。
- 2026-12-01：裁决可带装载参数：`Operation::Load` 增加 `params`，按名绑定动作输入并覆盖宿主 `--var`，只对该实例生效；CSPA 协议升 v3，裁决日志的 `load` 记下完整绑定（旧录制仍可读）；`INTR` 原因模板新增 `{vs:name}`，字符串变量按原样插值；maze demo 改为一份 `maze.csa` + `turn` 装载参数，删掉两个方向镜像。
- 2026-12-01：格式 v2 与类型化肌肉：`muscles` 改为 `{name, type}`（f32/i32/string），新增 `IEXCITE`/`SEXCITE`（`imm = muscle:16 | var_s:16`）、`vars_s` 表与 `input` 参数、变量/传感器列表；`.group` 删除（批量写入改由显式循环表达）；wire 协议升 v2，命令向量变成 f32/i32/string 三条按类型 rank 排列的数组；`--var name=value` 注入输入，trace 增加 i32/string 列；格式 major 升 2、ISA 版本升 2。`.snap` 与手工黄金镜像按新布局重生成，maze 的端到端输出未变。
- 2026-12-02：纸带与精确重放（[`record.md`](docs/record.md)）：`--record <file>` 写一份 JSON 文档，`sensors` / `rulings` 两个数组里只有每 tick 的 sensor 快照与每条被应用的裁决；`--replay-run <file>` 用不驱动后端的 mock body 重放，镜像按 `rig`/`hz`/shape 校验，`--trace` 与录制逐字节相同。不存命令、中断、fault、结局，也不存镜像字节；跨镜像与开环试跑明确不做。CSPA 升 5：事件带 `sensors`，`Hello` 带 rig 的 manifest，仲裁器在 `open` 时拿到后端声明；`--decisions` 的行加上 `kind`（旧文件仍可读）。

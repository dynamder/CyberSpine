# 纸带与回放：设计规范

状态：**已实现**（`--record` / `--replay-run`）
依赖：[`isa.md`](isa.md) G7/G9、[`exec.md`](exec.md)、[`interrupt.md`](interrupt.md) §7、[`vm.md`](vm.md) §6
范围：纸带格式、记录点、精确重放、拒绝面、非目标

---

## 0. 一句话

一次运行对 VM 而言只有两条**外部输入流**：每 tick 的 sensor 快照，和每一条中断裁决。VM 是纯函数，
命令、中断、fault、装载与结局都是它的输出——所以纸带只存这两条流，其余在重放时重新产生。

---

## 1. 为什么只有两条流

- **程序也是输入，但不进纸带**。传感器里有一部分变化是动作引起的：换一个程序，世界会走向别处，
  旧纸带从第一次命令分歧之后就是虚构的。因此纸带只支持**镜像精确匹配**的重放，程序由 `-i`
  在重放时给出；一致性由 `rig` / `hz` / shape 三道检查兜底，纸带本身不存镜像字节。
- **推导值不存**。命令、中断文本、fault、装载实例、结局都能从「纸带 + 程序」重新算出来；
  存它们等于存两份真相，而且会和 VM 的演进脱节。
- **观测照旧**。重放就是一次真正的运行（只是 body 换成录制的读数），`--trace`、`--json`、
  `--report` 原样可用；录制时 `--trace` 写出的字节，重放时逐字节相同。

---

## 2. 文档格式

一个文件、一份 JSON 文档。顶层是整场运行不变的静态事实，`records` 是两条流。

```json
{
  "schema": 1,
  "hz": 60,
  "rig": "9f3a…",
  "vocabulary": {
    "muscles_f": ["forward"],
    "muscles_i": [],
    "sensors_f": ["x", "y"],
    "sensors_i": ["bumps"]
  },
  "vars": {"target": "sword"},
  "records": [
    {"kind": "tick", "tick": 0,
     "sensors": {"f": [4.0, 11.0], "i": [4], "muscles_f": [0.5], "muscles_i": []}},

    {"kind": "ruling", "ticket": 1, "tick": 8,
     "operations": [{"load": {"action": "maze.csa", "params": {"turn": "1"}}}],
     "completion": "unfinished"}
  ]
}
```

| 字段 | 含义 |
|---|---|
| `schema` | 格式版本，当前 `1`。不认识的值按 `rt.tape` 拒绝 |
| `hz` | 这次运行的点钟；重放镜像必须相同 |
| `rig` | 镜像的 rig 指纹，64 位十六进制；重放镜像必须相同 |
| `vocabulary` | body 的名字表，四个数组的顺序就是 `sensors` 四个数组的槽位顺序 |
| `vars` | 宿主 `--var` 的绑定；重放用它们装载镜像 |
| `records` | 两条流，顺序有意义 |

记录只有两种，每一条都带 `kind`：

- `tick`：`tick` 从 0 起连续，`sensors` 正好是 VM 在这一 tick 交给程序的那四个数组
  （`SensorsView` 的 owned 形式）。
- `ruling`：一次被应用的裁决——`ticket`、被应用的 `tick`、`operations`、`completion`。
  与 `--decisions` 写出的行完全同形。

一个 tick 的记录按因果顺序写：`tick` 在先，这一 tick 产生的 `ruling` 在后。浮点有限时是 JSON
数字，非有限时是 `"NaN"` / `"inf"` / `"-inf"`（与 `--trace` 的拼写一致；payload 不属于契约，
[`isa.md`](isa.md) G9）。

---

## 3. 记录

`--record <PATH>`：

- 文件在第一个镜像被接纳之前打开，头部随即写出；之后每个 tick 追加记录，`Runtime::finish`
  写出收尾的 `]}` 并 flush。写入失败是环境失败（`rt.record`，退出 5），运行本身的结局仍然报告。
- 录制是纯观察：复用已经采好的快照与已经合并的命令，不额外 `sample`，不改变任何 tick 的内容。
  实时节奏下的磁盘延迟体现为既有的 `overruns`。
- `--ticks 0` 也产出完整文档（只有头部，`records` 为空）。
- 输出路径的约束与 `--decisions` 相同：与任一输入相同即拒绝（`rt.output-overwrite`），
  两个输出指向同一文件也拒绝（`rt.output-conflict`）。两者都是退出 3。

## 4. 重放

`--replay-run <PATH>`：

1. 读整份文档，校验 `schema` 与形状；读不出或不认识是 `rt.tape`（退出 5）。
2. 用 `vocabulary` 造一个 mock body：`shape()` 来自四张名字表，`sample()` 依次交回 `tick`
   记录的读数，`commit()` / `step()` 空转。它不驱动任何真实后端。
3. 镜像由 `-i` 给出，逐项校验：`rig` 不等 → `rt.replay-rig`（3）；`hz` 不等 → `rt.replay-hz`（3）；
   镜像与词汇表的 shape 不等 → 既有的 `rt.shape-mismatch`（3）。
4. 裁决直接从 `ruling` 记录回放（`Replay` 仲裁器），不需要外部仲裁器；`Load` 仍由宿主的
   `--actions` 解析——纸带不存动作字节，重放必须给同一批动作。
5. 长度 = `tick` 记录数；跑完即止。mock body 在纸带用尽后仍被要求读数时，报
   `rt.replay-exhausted`（退出 5）——这只会在纸带损坏或 VM 不再是纯函数时发生。
   重放的结局由重放循环归纳（跑满纸带是 `budget`），不含录制时宿主的停止原因
   （`--until-halt`、Ctrl-C）；它只影响 `--report` 的 `outcome` 标签，不影响轨迹。

重放隐含 unpaced；它与 `--backend`、`--interrupt`、`--replay`、`--var`、`--ticks`、
`--until-halt`、`--unpaced`、`--record` 同用是用法错误（退出 2）。

`--decisions` 仍可与重放同用，写出这次重放应用的裁决——用来验证录制的裁决确实被应用。

---

## 5. 与 `--decisions` / `--replay` 的关系

- `--decisions <PATH>` 写的是裁决流的 JSON Lines，每行 `{"kind":"ruling",…}`；读取端仍接受
  没有 `kind` 的旧文件（按 ruling 解析）。
- `--replay <PATH>` 用裁决流代替仲裁器，对象是活的 body：它重放**裁决**，不重放世界。
- `--replay-run` 重放**整场运行**：世界来自纸带，裁决来自纸带，body 是 mock。
  两者互斥，因为一个要求外部的 body，一个不使用 body。

---

## 6. 非目标与已知限制

- **跨镜像 / 开环试跑**：传感器由动作引起，换程序后纸带不再描述这个世界。要支持"改完动作拿旧数据测"，
  需要后端确定性契约（副作用重放），不在本规范内。
- **副作用重放**：不重新驱动真实后端。
- **画面帧**：不属于纸带。它既不参与 VM 的输入，也不是重放所需。
- **镜像字节**：纸带不存动作内容，也不存它们的哈希；"精确匹配"是重放的前提，不是纸带能证明的性质。
- **内存**：读取端把整份文档读进内存。它是为一次调试会话准备的（几分钟、几十兆），
  不是给整天的运行归档用的；需要时可以改为流式读取，格式不必变。

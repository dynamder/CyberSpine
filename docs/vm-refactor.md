# VM 执行层重构设计

状态：已实现（2026-12）。本文归档；语义已并入 `exec.md` / `interrupt.md` / `vm.md`。

> 命名备注：本文写作时的 `cyberspine-vm` 是现在的 `cyberspine-runtime`（可嵌入的运行时库），`cyberspine-runtime` 是现在的 `cyberspine-vm`（`cyinevm` 进程）。文中保留当时的名字；类型 `Vm` 即现在的 `Runtime`。
范围：`cyberspine-exec`、`cyberspine-vm`、原 `cyberspine-host`、`cyberspine-runtime` 的驱动边界，以及 arbiter 协议。
非目标：`.csa` 语法、`.csp` 布局、rig 指纹、CLI 参数、诊断渲染；`cyberspine-core` facade 与测试归位。

> 本文记录重构时的目标与阶段，现已实现。当前规范以 `exec.md`、`interrupt.md`、`vm.md` 为准。

---

## 0. 结论

执行层只需要四个名词：

1. **`VerifiedImage`**：静态校验过的程序。
2. **`Coroutine`**：运行时实例，拥有镜像和执行状态。
3. **`Scheduler`**：只调度已存在的 Coroutine。
4. **`Vm`**：最上层，拥有 body、arbiter、scheduler、records；唯一能加载/停止实例的层。

`Program`、`Slot`、`Host`、`Session`、`Run`、`Registry`、`Interrupts` 全部消失。

---

## 1. 所有权

```text
Vm<B, P>
├─ body: B
├─ snapshot: SnapshotBuffers        // rig_f / rig_i / rig_muscles
├─ scheduler: Scheduler
│    ├─ coroutines: Vec<Coroutine>
│    └─ silenced: HashSet<InstanceId>
├─ arbitration: Arbitration
│    ├─ arbiter: Box<dyn Arbiter>
│    ├─ pending: HashMap<TicketId, Pending>
│    └─ ticket_ids
├─ records: Records
│    ├─ loads: LoadLedger
│    └─ decisions: Option<DecisionLog>
├─ resolver: Option<Box<dyn ActionResolver>>
└─ _policy: PhantomData<P>
```

| 对象 | 所有者 | 说明 |
|---|---|---|
| `Coroutine` | `Scheduler` | 一个运行时实例，一个 `VerifiedImage` |
| `Scheduler` | `Vm` | clock、coroutines、merge、fault、trace |
| `Backend` | `Vm` | 每 tick 的 sample/commit/step |
| `Arbiter` | `Vm`（`Box<dyn Arbiter>`） | 可运行时更换 |
| `Arbitration` | `Vm` | 票、in-flight、裁决翻译 |
| `Records` | `Vm` | 装载历史 + 裁决记录 |
| `ActionResolver` | `Vm` | CSA 动作文件解析 |

`Scheduler` 不依赖 `cyberspine-arbiter`；`TicketId`、`Operation`、`InterruptEvent` 只出现在 `Vm`/`Arbitration`/arbiter 协议里。

---

## 2. `Coroutine`（`cyberspine-exec`）

```rust
pub struct Coroutine {
    id: InstanceId,
    action: Box<str>,
    image: VerifiedImage,

    pc: usize,
    regs: Registers,
    vars_f: Box<[f32]>,
    vars_i: Box<[i32]>,
    pending: Box<[f32]>,
    published: Box<[f32]>,
    pend_mask: Mask,
    publ_mask: Mask,

    wake_at: u64,
    status: Status,
    fault: Option<Fault>,
    interrupt: Option<PendingInterrupt>,
}
```

没有 `sensors_f/i`、没有 `ticket`、没有 `silenced`、没有 `layer`。`layer` 从 `image.header().layer` 取。

```rust
impl Coroutine {
    pub fn new(image: VerifiedImage) -> Self;                  // 固件：id 0、action ""
    pub fn with_identity(id: InstanceId, action: Box<str>, image: VerifiedImage) -> Self;

    pub fn id(&self) -> InstanceId;
    pub fn action(&self) -> &str;
    pub fn image(&self) -> &VerifiedImage;
    pub fn layer(&self) -> u16;

    pub fn resume(&mut self, sensors: &SensorsView<'_>, now: u64, dt: f32) -> Step;
    pub fn resume_interrupted(&mut self, reason: u32) -> Result<(), InterruptError>;

    pub fn status(&self) -> Status;
    pub fn pc(&self) -> usize;
    pub fn wake_at(&self) -> u64;
    pub fn fault(&self) -> Option<Fault>;
    pub fn interrupt(&self) -> Option<PendingInterrupt>;
    pub fn published(&self, muscle: usize) -> Option<f32>;
    pub fn registers(&self) -> &Registers;
    pub fn vars_f(&self) -> &[f32];
    pub fn vars_i(&self) -> &[i32];

    pub fn render_reason(&self, reason: u32) -> Box<str>;
}
```

### 2.1 sensor 只读快照

`Coroutine` 不存 sensor 副本。body 快照属于 VM，`resume` 只接收一个只读视图：

```rust
pub struct SensorsView<'a> {
    pub f: &'a [f32],        // body 的 backend f32 观测，packed
    pub i: &'a [i32],        // body 的 backend i32 观测，packed
    pub muscles: &'a [f32],  // body 的 muscle 读回
}
```

`FSENSE` / `ISENSE` 在读取时用 `image.plan()` 解析：

```rust
OpCode::Fsense => {
    let index = insn.imm_index();
    let value = match self.image.plan().f[index] {
        SensorFSource::Backend(k) => sensors.f[k],
        SensorFSource::Muscle(k) => sensors.muscles[k],
        SensorFSource::Dt => dt,
    };
    self.wf(insn.rd, value);
    Flow::Next
}

OpCode::Isense => {
    let index = insn.imm_index();
    let value = match self.image.plan().i[index] {
        SensorISource::Backend(k) => sensors.i[k],
        SensorISource::Tick => now as i32,
    };
    self.wi(insn.rd, value);
    Flow::Next
}
```

### 2.2 状态与步骤

```rust
pub enum Status {
    Suspended,   // YIELD 后下一 tick 可运行，或 WAIT 未到 wake_at
    Parked,      // INTR，等待裁决
    Halted,
    Faulted,
}

pub enum Step {
    Yielded,
    Waited { until: u64 },
    Parked { reason: u32, pc: usize },
    Halted,
    Faulted(Fault),
    Dead,
}
```

`Status::Parked` / `Step::Parked`，与 `parked` 语义统一。

`Fault` 仍是 v1 唯一的 `FuelExhausted`。`PendingInterrupt { reason, pc }` 不变。

---

## 3. `Scheduler`（`cyberspine-vm`）

```rust
pub struct Scheduler {
    coroutines: Vec<Coroutine>,
    silenced: HashSet<InstanceId>,

    now: u64,
    hz: Hz,
    dt: f32,

    merged: Vec<Option<f32>>,
    merge_order: Vec<usize>,

    faults: Vec<FaultRecord>,
    instance_ids: IdSource<InstanceId>,

    tracing: bool,
    trace: Trace,
}
```

没有 body、没有 `rig_*` 缓冲、没有 `parked` 表、没有 `tickets`、没有 `ticket_ids`、没有 arbiter 类型。

### 3.1 写操作（`pub(crate)`，只有 `Vm` 能调）

```rust
impl Scheduler {
    pub(crate) fn new(muscle_count: usize, hz: Hz) -> Self;

    pub(crate) fn insert(&mut self, image: VerifiedImage, action: Box<str>) -> InstanceId;
    pub(crate) fn remove(&mut self, id: InstanceId) -> Option<Coroutine>;

    pub(crate) fn resume(&mut self, sensors: &SensorsView<'_>) -> Vec<Parked>;
    pub(crate) fn merge(&mut self) -> &[Option<f32>];
    pub(crate) fn end_tick(&mut self);

    pub(crate) fn take_faults(&mut self) -> Vec<FaultRecord>;

    pub(crate) fn is_parked(&self, instance: InstanceId, reason: u32) -> bool;
    pub(crate) fn resume_parked(&mut self, instance: InstanceId, reason: u32)
        -> Result<(), InterruptError>;
    pub(crate) fn silence(&mut self, instance: InstanceId, on: bool) -> bool;

    pub(crate) fn set_tracing(&mut self, on: bool);
    pub(crate) fn set_trace_capacity(&mut self, ticks: usize);
}
```

### 3.2 读操作（公开只读）

```rust
impl Scheduler {
    pub fn coroutines(&self) -> impl Iterator<Item = &Coroutine>;
    pub fn coroutine(&self, id: InstanceId) -> Option<&Coroutine>;
    pub fn now(&self) -> u64;
    pub fn hz(&self) -> Hz;
    pub fn dt(&self) -> f32;
    pub fn is_idle(&self) -> bool;
    pub fn trace(&self) -> TraceIter<'_>;
    pub fn trace_dropped(&self) -> u64;
    pub fn tracing(&self) -> bool;
}
```

### 3.3 `resume`

```rust
pub(crate) struct Parked {
    pub instance: InstanceId,
    pub reason: u32,
    pub pc: usize,
    pub tick: u64,
}

pub(crate) fn resume(&mut self, sensors: &SensorsView<'_>) -> Vec<Parked> {
    let mut parked = Vec::new();
    let now = self.now;
    let dt = self.dt;

    for coroutine in &mut self.coroutines {
        if matches!(
            coroutine.status(),
            Status::Parked | Status::Halted | Status::Faulted
        ) || coroutine.wake_at() > now
        {
            continue;
        }

        if let Step::Parked { reason, pc } = coroutine.resume(sensors, now, dt) {
            parked.push(Parked {
                instance: coroutine.id(),
                reason,
                pc,
                tick: now,
            });
        }
    }

    parked
}
```

`Parked` 只是“这个实例在本 tick park 了，原因是 reason”；票号由 `Vm`/`Arbitration` 分配。

### 3.4 `merge`

```rust
pub(crate) fn merge(&mut self) -> &[Option<f32>] {
    self.merged.fill(None);

    for &index in &self.merge_order {
        let coroutine = &self.coroutines[index];
        if self.silenced.contains(&coroutine.id()) || coroutine.status() == Status::Faulted {
            continue;
        }
        for (muscle, slot) in self.merged.iter_mut().enumerate() {
            if let Some(value) = coroutine.published(muscle) {
                *slot = Some(value);
            }
        }
    }

    &self.merged
}
```

- 本 tick 才 `HALT` 的实例仍参与 merge，下一 tick 已被移除（保持现状）。
- `Parked` 的实例继续贡献它上次发布的命令。
- `Silence` 是显式不贡献。

### 3.5 `end_tick`

```rust
pub(crate) fn end_tick(&mut self) {
    if self.tracing {
        self.trace.push(self.now, &self.merged);
    }
    self.now += 1;

    let before = self.coroutines.len();
    let mut kept = Vec::with_capacity(before);
    for coroutine in self.coroutines.drain(..) {
        match coroutine.status() {
            Status::Halted => {
                self.silenced.remove(&coroutine.id());
            }
            Status::Faulted => {
                self.faults.push(FaultRecord::of(&coroutine));
                self.silenced.remove(&coroutine.id());
            }
            _ => kept.push(coroutine),
        }
    }

    self.coroutines = kept;
    if self.coroutines.len() != before {
        self.rebuild_merge_order();
    }
}
```

`FaultRecord::of` 在移除前构造，包含 `action` / `site`，VM 不需要为了 fault 再持有 image/debug；它只读 Coroutine，不借 `Scheduler` 的其它字段。

### 3.6 解除 park（Resume）

```rust
pub(crate) fn is_parked(&self, instance: InstanceId, reason: u32) -> bool {
    self.coroutine(instance).is_some_and(|coroutine| {
        coroutine.status() == Status::Parked
            && coroutine
                .interrupt()
                .is_some_and(|pending| pending.reason == reason)
    })
}

pub(crate) fn resume_parked(
    &mut self,
    instance: InstanceId,
    reason: u32,
) -> Result<(), InterruptError> {
    let coroutine = self
        .coroutines
        .iter_mut()
        .find(|coroutine| coroutine.id() == instance)
        .ok_or(InterruptError::NotParked)?;

    if coroutine.status() != Status::Parked {
        return Err(InterruptError::NotParked);
    }

    coroutine.resume_interrupted(reason)
}
```

`remove` 只移除 Coroutine 并清 `silenced`；票在 `Arbitration` 里，按“票比实例活得久”的规则继续存在。

### 3.7 `FaultRecord`

```rust
pub struct FaultRecord {
    pub instance: InstanceId,
    pub fault: Fault,
    pub action: Box<str>,
    pub site: Option<SourceSite>,
}
```

`Scheduler::source_of(instance, pc)` 返回未加目录的 `SourceSite`；`SourceSite::resolve(action)` 才把 debug 段的相对路径接到镜像目录上。

---

## 4. `Vm<B, P>`（最上层）

```rust
pub struct Vm<B: Backend, P: RigPolicy> {
    body: B,
    snapshot: SnapshotBuffers,

    scheduler: Scheduler,
    arbitration: Arbitration,
    records: Records,
    resolver: Option<Box<dyn ActionResolver>>,

    accumulator: f64,
    max_ticks_per_frame: u32,
    overruns: u64,

    _policy: PhantomData<P>,
}
```

### 4.1 `Policy` 保持泛型

```rust
impl<B: Backend, P: RigPolicy> Vm<B, P> {
    pub fn start(
        body: B,
        image: VerifiedImage,
        action: Box<str>,
        arbiter: ArbiterSlot,
        config: VmConfig,
    ) -> Result<(Self, InstanceId), (B, LoadError)>;

    pub fn load(&mut self, image: VerifiedImage, action: Box<str>)
        -> Result<InstanceId, LoadError>;
}
```

- `P` 是 `Strict` / `Permissive` / `ShapeOnly` 之一，只在构造时确定。
- 没有 `set_policy`；`PhantomData<P>` 让“构造后改策略”不可表达。
- `admit::<P>` 在 `start` 和 `load` 都使用同一个 `P::check`。
- `LinkedBody::Policy` 决定 `Vm` 的具体 `P`；`run_external` 用 `Strict`。

### 4.2 构造类型

```rust
pub struct VmConfig {
    pub resolver: Option<Box<dyn ActionResolver>>,
    pub decisions: Option<Log>,
    pub fallback: Fallback,
}

pub struct ArbiterSlot {
    pub arbiter: Box<dyn Arbiter>,
    pub notices: Option<Box<dyn NoticeSource>>,
}
```

`ArbiterSlot` 让运行时替换时同时处理 `NoticeSource`。

`start` 的顺序：

1. `admit::<P>(&body, image.header().hz, &image)`；失败返回 `(body, LoadError)`，body 不丢；
2. `shape = body.shape()`；
3. `scheduler = Scheduler::new(shape.muscles, image.header().hz)`；
4. `records = Records::new(&image)`；
5. `id = scheduler.insert(image, action.clone())`；
6. `records.push_load(id, image.header().layer, action)`；
7. `arbitration = Arbitration::new(arbiter, config.fallback)`；
8. `snapshot = SnapshotBuffers::new(shape)`。

### 4.3 成员变更

只有 `Vm` 能加载/停止：

```rust
pub fn load(&mut self, image: VerifiedImage, action: Box<str>)
    -> Result<InstanceId, LoadError> {
    admit::<P>(&self.body, self.scheduler.hz(), &image)?;

    let layer = image.header().layer;
    let id = self.scheduler.insert(image, action.clone());
    self.records.push_load(id, layer, action);
    Ok(id)
}

pub fn stop(&mut self, id: InstanceId) -> bool {
    self.scheduler.remove(id).is_some()
}
```

`Operation::Load` 通过 `load_action(name)` 走 `resolver.resolve`，再走同一个 `load`。

### 4.4 tick

```rust
pub fn tick(&mut self) -> Result<Vec<Report>, VmError> {
    self.body.sample(&mut self.snapshot.snapshot())?;

    let parked = self.scheduler.resume(&self.snapshot.view());
    let commands = self.scheduler.merge();

    let dt = self.scheduler.dt();
    self.body.commit(commands, dt)?;
    self.body.step(dt)?;

    self.scheduler.end_tick();

    let now = self.scheduler.now();
    let available = self
        .resolver
        .as_ref()
        .map(|resolver| resolver.actions())
        .unwrap_or_default();
    let poll = self.arbitration.poll(parked, &self.scheduler, &available, now);

    let mut reports = poll.reports;
    self.apply(poll.effects, &mut reports);
    self.records.write_decisions(poll.decisions)?;

    Ok(reports)
}
```

顺序固定：`sample → resume → merge → commit → step → end_tick → poll → apply → record`。

### 4.5 效果分发

```rust
pub(crate) enum Effect {
    Load { action: Box<str> },
    Stop { instance: InstanceId },
    Silence { instance: InstanceId },
    Restore { instance: InstanceId },
    Resume { instance: InstanceId, reason: u32 },
}

fn apply(&mut self, effects: Vec<Effect>, reports: &mut Vec<Report>) {
    for effect in effects {
        match effect {
            Effect::Load { action } => { /* load_action；失败写 Report */ }
            Effect::Stop { instance } => { /* self.stop；失败写 Report */ }
            Effect::Silence { instance } => { /* scheduler.silence */ }
            Effect::Restore { instance } => { /* scheduler.silence */ }
            Effect::Resume { instance, reason } => { /* scheduler.resume_parked */ }
        }
    }
}
```

- `Load` / `Stop` 是 VM 级。
- `Silence` / `Restore` / `Resume` 是 Scheduler 级。
- `Resume` 不是 arbiter 的 `Operation`，它是 `Finished` 的完成效果。

### 4.6 帧推进

```rust
pub fn advance(&mut self, seconds: f64) -> Result<Vec<Report>, VmError> {
    self.accumulator += seconds.max(0.0);
    let dt = f64::from(self.scheduler.dt());
    let mut ticks = 0;
    let mut reports = Vec::new();

    while self.accumulator >= dt {
        if ticks >= self.max_ticks_per_frame {
            self.overruns += 1;
            self.accumulator = 0.0;
            break;
        }
        reports.extend(self.tick()?);
        self.accumulator -= dt;
        ticks += 1;
    }

    Ok(reports)
}
```

每 tick 都 pump，不再有“一帧最多 8 tick、帧末才 pump”的分叉。

### 4.7 运行时更换 arbiter

```rust
pub fn set_arbiter(&mut self, slot: ArbiterSlot) -> Vec<Notice>;
```

`Arbitration::replace`：

1. drain 旧 `NoticeSource`；
2. 对每个未结算 `Pending.event` 调用新 arbiter 的 `deliver`；
3. 保留 `pending`，后续轮次继续。

### 4.8 观察与收尾

```rust
pub fn take_faults(&mut self) -> Vec<FaultRecord>;
pub fn take_notices(&mut self) -> Vec<Notice>;
pub fn take_failure(&mut self) -> Option<ArbiterError>;

pub fn scheduler(&self) -> &Scheduler;
pub fn records(&self) -> &Records;
pub fn loaded(&self) -> &[Loaded];

pub fn body(&self) -> &B;
pub fn body_mut(&mut self) -> &mut B;

pub fn now(&self) -> u64;
pub fn dt(&self) -> f32;
pub fn overruns(&self) -> u64;

pub fn set_tracing(&mut self, on: bool);
pub fn set_max_ticks_per_frame(&mut self, ticks: u32);

pub fn finish(self) -> Result<(), LogError>;
```

`VmError { Backend(BackendError), Decisions(LogError) }`。arbiter 失败通过 `take_failure()` 报告，由 runtime 决定退出类。

---

## 5. `Arbitration`（`cyberspine-vm`）

```rust
pub(crate) struct Arbitration {
    arbiter: Box<dyn Arbiter>,
    notices: Option<Box<dyn NoticeSource>>,
    pending: HashMap<TicketId, Pending>,
    ticket_ids: IdSource<TicketId>,
    fallback: Fallback,
    failure: Option<ArbiterError>,
}

struct Pending {
    ticket: TicketId,
    instance: InstanceId,
    reason: u32,
    event: InterruptEvent,
    trail: Vec<Round>,
}
```

### 5.1 协议类型

```rust
pub enum Operation {
    Load { action: Box<str> },      // action 仍是 CSA 动作名
    Stop { instance: InstanceId },
    Silence { instance: InstanceId },
    Restore { instance: InstanceId },
}

pub enum Completion {
    Unfinished,
    Finished,
}

pub struct Ruling {
    pub source: Box<str>,
    pub note: Box<str>,
    pub operations: Vec<Operation>,
    pub completion: Completion,
}

pub struct Decision {
    pub ticket: TicketId,
    pub ruling: Ruling,
}

pub struct InterruptEvent {
    pub ticket: TicketId,
    pub instance: InstanceId,
    ...
}

pub struct TicketId(u64);

pub struct Batch {
    pub decisions: Vec<Decision>,
    pub failure: Option<ArbiterError>,
    pub abandoned: Vec<TicketId>,
}
```

`Fallback` 是宿主对无法裁决的票的兜底策略：

```rust
pub enum Fallback {
    Stop,
    Continue,
}
```

- `Action` 这个名字留给 CSA 动作；裁决里的操作叫 `Operation`。
- 没有 `Verdict`、没有 `Operation::Unload`、没有 `EventId`。
- `TicketId` 从分配到最后只有一个名字。

### 5.2 `poll`

```rust
pub(crate) struct Poll {
    pub effects: Vec<Effect>,
    pub reports: Vec<Report>,
    pub decisions: Vec<DecisionRecord>,
}

pub(crate) fn poll(
    &mut self,
    parked: Vec<Parked>,
    scheduler: &Scheduler,
    available_actions: &[Box<str>],
    now: u64,
) -> Poll
```

对每个 `Parked`：

1. `ticket = self.ticket_ids.issue()`；
2. 从 `scheduler.coroutine(instance)` 取 `action` / `layer` / `image_hash` / `site` / `reason` 文本；从 `scheduler.coroutines()` 取 `instances`；
3. 组 `InterruptEvent { ticket, ... }`；协议里的 `InstanceId` 与调度器里的 `InstanceId` 是同一个类型，边界不再映射；
4. `arbiter.deliver(event.clone())`；
5. `pending.insert(ticket, Pending { ... })`。

对每个 `Decision`：

- 未知票：报告；
- 把 `operations` 翻译成 `Effect`，保持顺序；
- `Unfinished`：保留 `Pending`，追加 `trail`，不碰 Scheduler；
- `Finished`：移除 `Pending`；如果本轮没有 `Stop(interrupted)`，且 `scheduler.is_parked(instance, reason)`，追加 `Effect::Resume`；
- 产出 `DecisionRecord`。

`abandoned` / `failure`：对每个未结算票按 `Fallback` 结算：

- `Fallback::Continue`：如果仍 park，发 `Resume`；
- `Fallback::Stop`：如果实例还在，发 `Stop`；
- 无论实例在不在，票都移除。

### 5.3 `Stop` 与 `Resume`

| | `Stop` | `Resume` |
|---|---|---|
| 来源 | `Operation::Stop` | `Finished` 的完成效果 |
| 出现轮次 | 任意轮，`Unfinished` 也可以 | 只在 `Finished` |
| 对 Coroutine | 移除 | 解除 park，继续执行 |
| 对票 | 不影响，票继续存在 | 票已结算 |

`Stop(interrupted) + Unfinished` 合法：实例没了，票继续参与后续轮次。`Stop(interrupted) + Load(new)` 也合法。

### 5.4 内置仲裁器

`--on-interrupt` 的内置仲裁器只是一个 `Arbiter` 实现：

- `stop`：对每个事件 `Finished`，`operations = [Operation::Stop { instance: event.instance }]`；
- `continue`：对每个事件 `Finished`，`operations = []`。

`Fallback` 只用于 `abandoned` / `failure`，与内置仲裁器共享 `Stop` / `Continue` 两个词。

---

## 6. `Records`（`cyberspine-vm`）

```rust
pub(crate) struct Records {
    loads: LoadLedger,
    decisions: Option<DecisionLog>,
}

pub(crate) struct LoadLedger {
    names: Vec<String>,
    rig: Fingerprint,
    loaded: Vec<Loaded>,
}

pub struct Loaded {
    pub id: InstanceId,
    pub layer: u16,
    pub action: Box<str>,
}

pub struct DecisionRecord {
    pub ticket: TicketId,
    pub tick: u64,
    pub operations: Vec<Operation>,
    pub completion: Completion,
}
```

- `LoadLedger` 只记“装载过什么”，供 `--report` 的 `instances`。
- `DecisionLog` 只在 `--decisions` 时存在；`Arbitration` 不持有它。
- `Replay` 是 arbiter 输入，不是 record。
- `Vm::finish` 统一 flush。

---

## 7. 模块与 crate

| crate / 模块 | 内容 |
|---|---|
| `cyberspine-exec` | `Coroutine`、`Status`、`Step`、`Fault`、`PendingInterrupt`、`SensorsView`、`InstanceId`、`Registers` |
| `cyberspine-vm::vm` | `Vm<B, P>`、`VmConfig`、`ArbiterSlot`、`VmError`、`SnapshotBuffers` |
| `cyberspine-vm::scheduler` | `Scheduler`、`Parked`、`Trace` |
| `cyberspine-vm::arbitration` | `Arbitration`、`Pending`、`Poll`、`Effect`、`Fallback` |
| `cyberspine-vm::records` | `Records`、`LoadLedger`、`DecisionLog`、`Loaded`、`DecisionRecord` |
| `cyberspine-vm::actions` | `ActionResolver`、`ActionDirectory`、`ActionError` |
| `cyberspine-vm::decisions` | `Replay`、`Log` |
| `cyberspine-vm::report` | `Report`、`RoundTrace` |
| `cyberspine-vm::backend` | `Backend`、`Snapshot`、`Shape`、`BackendError` |
| `cyberspine-vm::io` / `dummy` | `read_image` / `DummyBackend` |
| `cyberspine-runtime` | CLI、pacing、输出 |
| `cyberspine-host` | 删除 |

依赖方向：

```
exec (no_std) ← vm (std, 依赖 arbiter) ← runtime
                  ↑
              backend / plugin
```

`Scheduler` 不依赖 `cyberspine-arbiter`；只有 `Vm` / `Arbitration` 依赖它。

`cyberspine-run-report` 只消费 `Report`/`RunReport`，不依赖 `Scheduler`/`Arbitration`；`cyberspine-backend` 继续只依赖 `Backend` trait。

---

## 8. 迁移阶段

| 阶段 | 内容 | 验证 |
|---|---|---|
| **P0** | 基线：`cargo xtask ci`，保存 maze headless、`cyinea` 镜像哈希、`cyinevm --trace/--report`，列出受协议/JSON 影响的快照 | 全绿 |
| **P1** | `Coroutine` 合并：删 `Program`/`Sensors`/`fill_sensors`；`Coroutine` 持有 image/state/id/action；`InstanceId` 进 exec；`Slot` 删除 | exec/vm/core 测试、firmware |
| **P2** | Scheduler 纯化：删 `rig_*`；`new(muscle_count, hz)`、`resume(&SensorsView) -> Vec<Parked>`、`merge()`、`end_tick()`；`is_parked`/`resume_parked`/`silence`；`Parked` | vm 单测、无行为变化 |
| **P3** | 合并 crate：`host` 模块并入 `cyberspine-vm`；删 `cyberspine-host`；引入 `Vm<B,P>`，拥有 body/snapshot/scheduler/arbitration/records；Scheduler 变更方法 `pub(crate)`；`Interrupts` 改名 `Arbitration` | workspace 编译、runtime/maze |
| **P4** | 协议简化：`Operation`/`Completion`/`TicketId`；删 `Verdict`/`Unload`/`EventId`；票独立于 Coroutine；`Unfinished` 不碰 Scheduler；`Finished` 自动 `Resume`；`Effect` 分层；`replace` 重投 | arbiter/backend fixture、maze handover、CLI |
| **P5** | 记录收口：`LoadLedger` + `DecisionLog` 进 `Records`；`Arbitration` 只产 `DecisionRecord`；`Vm::finish` 统一 flush | `--report`/`--decisions`/`--replay` |
| **P6** | 文档与快照：`exec.md`/`interrupt.md`/`vm.md`/`backend.md`；wire v2；JSON 字段改名；更新 `.snap` 并说明契约变更 | `cargo xtask ci`、release build、maze diff |

P1 → P2 → P3 是顺序依赖；P4 依赖 P3；P5 依赖 P4。

---

## 9. 必须钉住的测试

1. `Stop(interrupted) + Unfinished`：票保留；后续 `Load`/`Stop`/`Finished` 正常。
2. `Finished` 且实例仍 park：自动 `Resume`，下一 tick 从 `pc + 1` 继续。
3. `Finished` 且实例已被 `Stop`：票结算，无 `Resume`、无错误。
4. `Stop` 另一个有自己 pending 票的实例：那张票保留，之后可 `Finished`。
5. 运行中 `replace` arbiter：pending 事件重投，新 arbiter 能结算。
6. `abandoned` / `failure` 且实例已不存在：fallback 结算不 panic。
7. `Silence`/`Restore`/`Resume` 指向已不存在或已不 park 的实例：报告，不破坏票表。
8. `Policy` 泛型：`Vm<_, Permissive>` 构造后不能变成 `Strict`；`P::check` 在 `load` 仍然生效。

---

## 10. 协议与契约变更

不考虑向后兼容，项目未发布。

- `cyberspine-arbiter` 的 `Action` → `Operation`；
- 删除 `Verdict`、`Operation::Unload`、`EventId`；
- `Completion` 只剩 `Unfinished` / `Finished`；
- `Decision` / `InterruptEvent` 的 `event` 字段改为 `ticket`；
- `Rulings` / `Tick` payload 变化，CSPA `VERSION` 升到 2；
- `--decisions` 的 JSON 字段改为 `ticket` / `operations`；
- `--replay` 只读新格式；
- `tests/snapshots/` 中涉及事件/决策 JSON 的快照更新，并在提交说明中写明这是预期契约变更。

`.csa`/`.csp`、rig 指纹、`INTR` 指令语义、CLI 参数不变。

---

## 11. 验收标准

- 公开概念只剩：`Image`/`VerifiedImage`、`Coroutine`、`Scheduler`、`Vm<B,P>`、`InstanceId`、`TicketId`、`Backend`、`Operation`/`Completion`、`Report`、`Records`。
- 不再出现：`Program`、`Host`、`Session`、`Run`、`Slot`、`Registry`、`Interrupts`、`EventId`、`Verdict`、arbiter 的 `Action`。
- `Scheduler` 没有 body/`rig_*`/ticket/arbiter 依赖；变更方法 `pub(crate)`。
- `Vm` 是唯一公开驱动和成员变更入口；`Policy` 泛型不可运行时更改。
- 票的生命周期独立于 Coroutine；`Finished` 自动 `Resume`；`Stop` 不清票。
- 记录全在 `Vm`；`Arbitration` 不持有 `Log`。
- `.csa`/`.csp` 字节不变；wire v2、JSON 改名、相关 `.snap` 更新有说明。

---

## 12. 未决项

1. `InstanceId`、`TicketId`、`RegId` 已移入零依赖的 `cyberspine-id`，`InstanceRef` 删除；arbiter 通过 serde feature 复用同一类型，边界不再映射。
2. `Scheduler::source_of` 只返回 `SourceSite { source, line, column }`，不再依赖 `std::path`；路径拼接在 `SourceSite::resolve(action)` 里，由 VM/运行时调用。
3. `Status::Parked` / `Step::Parked { reason, pc }` 已改名，`exec.md`/`isa.md` 已同步；`resume` 在已 park 时返回同一个 step。
4. `VmConfig` / `ArbiterSlot` 的最终字段以实现为准，但所有权不变。
5. `--decisions` 的 JSON schema 字段名在 P4 定稿；一旦定稿就是契约。

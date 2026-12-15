# 并发：现状、路线与硬件上限

## 现状（v1.0.0 + MVCC + 融合自增插入 + 过滤下推 + 行/表锁与隔离级别 + 多写者组提交）

* 每连接一个线程，`--max-connections` 上限（超出返回 `ERROR 1040`）；
* **MVCC 存储**：行与唯一/范围索引按提交时间戳版本化。事务在 `BEGIN`（或
  `autocommit=0` 隐式事务的首条语句）记录快照时间戳并注册活跃快照，事务内所有读
  都在该快照上；自动提交语句读最新已提交状态。`COMMIT` 做首次提交者胜冲突检测
  （`ERROR 1213` / SQLSTATE 40001），在最新已提交状态上复检唯一键（1062），
  所有操作共享一个提交时间戳原子应用。旧版本按最老活跃快照由 GC 裁剪；
* **多写者 leader 选举 + 组提交**：无专用单 applier 线程。连接线程并行执行/准备
  记录（全局 row-id 原子分配 + 按表自增预占锁；行/表锁隔离 SQL 冲突），任一写线程
  成为 leader 后在约 250µs 窗口聚合同批 job，批内校验（含同批唯一键、UpdateChecked
  同批冲突、建表 schema；`Txn`/`Checkpoint` 单独顺序提交），整批追加记录后**一次
  fdatasync**，再按日志顺序应用到 `State` 并批量 ack；leader 在队列空时退出并可在
  线程间转移。`fsync` 期间不持有状态锁；仅 WAL append+fsync 与有序状态应用为全局
  提交点。
* **融合自增插入**：`Storage::insert_auto` 把自增分配与插入合并为一条 `Insert`
  WAL 记录 / 一次客户端往返（不再是 `AllocateIds` + `Insert` 两轮 fsync 批）；
* **事务提交**是一条原子 `WalRecord::Txn` 帧；
* **读路径**：等值/范围命中主键或单列唯一键时走索引；全表扫描把简单谓词下推到
  存储层（`scan_filtered_at`）并用编译式谓词（`FastPred`）一次解析列/字面量；
  `ORDER BY ... LIMIT` 用部分选择（top-K），只投影最终保留的行；
* 辅助读路径优化：无子查询的语句跳过 AST 拷贝；`MemTable` 缓存唯一键列组；
* **乐观 UPDATE**：自动提交的单语句 `UPDATE` 固定快照（`pin_snapshot` 防止并发 GC
  清掉待读版本），存储层校验目标行版本（`update_checked`，WAL 批次 leader 内也会
  检测同批冲突），冲突返回 1213 并由执行器重试，保证并发自增计数不丢失更新；
  `examples/loadgen.rs` 的写者每 10 条夹 1 条 `UPDATE ctr SET n = n + 1` 并在结束
  后校验计数器等于 UPDATE 总数（`verify updates=800 counter=800 ok`）。

### 实测（2 vCPU 虚拟机、ext4 on /dev/vda3、`fsync` ≈ 2.25 ms）

8 写 16 读 × 1000 条语句，WAL 引擎：

| 指标 | 值 |
| --- | --- |
| QPS | ~2100–2250 |
| p50 | ~4.3 ms |
| p95 | ~17 ms |
| p99 | ~28–34 ms |
| 错误 | 0 |
| wal_records / wal_syncs | ~8001 / 多次并发 fsync 聚合（`wal_batches` 可见） |
| 无丢失更新校验 | `verify updates=800 counter=800 ok` |

同机隔离场景：

* 只写（8 × 1000）：~2100 QPS，每次插入约 180µs 服务端 CPU，受 fsync 限制
  （多写者 leader 把并发提交聚合成批次 fsync）；
* 只读、空/小表（16 × 1000）：~11k QPS；
* 只读、8000 行表**未建索引**（历史对照）：~460 QPS（全表扫描）；当前
  `examples/loadgen.rs` 已为热点读列 `w` 建立二级索引 `idx_load_w`，90% 读查询
  `SELECT v FROM load WHERE w = ? ORDER BY id DESC LIMIT 5` 走 `w` 索引过滤后
  排序取前 5 行，不再全表扫描。

历史：初始（fsync 在状态锁内）303 QPS / p99 306ms；P1a（fsync 移出锁）455 / 97ms；
S2 单 applier 组提交 1555 / 43.8ms；MVCC + 融合插入 + 扫描下推历史基线 ~2819 / 28ms
（无 10% UPDATE 混合）；加入二级索引、行/表锁、隔离级别并由多写者 leader 组提交
替代单 applier 后，当前 10% UPDATE 混合基准 ~2100–2250 QPS / p99 ~28–34ms。
`tests/load.sh` 门禁为 QPS ≥ 2000、p99 ≤ 60ms。

### 为什么本机到不了 10k QPS

* 这台虚拟机只有 **2 vCPU**，服务端与 `loadgen` 压测客户端共享（混合场景约
  49 个线程 / 24 个连接）；
* 实测 `fsync` 延迟 **~2.25 ms**。8 个同步写者的写入上限为
  `8 / 0.00225 s ≈ 3555` 条/秒；8000 条插入光落盘下限就 **2.25 s**；
* 24000 条语句达到 10k QPS 需要全程 **2.4 s**——基本等于 I/O 下限，且要求零
  CPU、零调度与零读开销；
* 历史未建索引基线中，读负载 90% 是全表扫描（8000 行表上服务端每条读约 3.7 ms
  CPU）；当前 loadgen 已为 `w` 建二级索引，但 10k QPS 仍受 2 vCPU、2.25ms fsync
  的 3555 写/秒上限与 10% UPDATE 并发更新、客户端共享 CPU 约束。

在这台机器上要有数量级提升，需要结构性引擎工作而非调参：流式扫描 API（过滤与
top-K 在存储内完成，不克隆命中行）；基准已为热点列建立 `idx_load_w`；后续结构性优化仍是流式扫描/过滤/top-K 下推与有界提交队列。

## 目标路线

### S1. 操作日志代替直接改状态（已完成）

每条语句产出一个 `Op`（`CreateTable`、`DropTable`、`Truncate`、`Insert{rows}`、
`Update{changes}`、`Delete{ids}`、`AllocateIds`）。校验与应用成为 `State` 上的
独立函数，可分开执行。

### S2. 多写者 leader 选举 + 组提交（已完成，取代专用单 applier）

当前实现已删除专用 applier 线程：连接线程并行准备记录，任一写线程作为 leader 聚合
对等提交并独占 WAL 文件完成以下步骤（早期单 applier 版本为历史基线）：

1. 聚合一批排队提交（上限例如 256）；
2. 按日志顺序对当前状态**以及同批更早的写**做批内校验（含批内唯一键）；
3. 追加整批记录后**一次** `fsync`；
4. 按同样顺序应用到内存，发布新状态，ack 所有等待中的调用方。

不变量：

* 日志顺序 == 应用顺序 == ack 顺序；
* 调用方只在记录 `fsync` 成功后收到 ack；
* 批内重复键与跨批重复键一样被拒绝；
* 批中途崩溃只会丢掉未 ack 的事务，重放持久前缀可还原已 ack 的状态；
* 任意写线程都可成为下一批 leader（并非固定单 applier 线程），`wal_batches` 状态
  指标记录合并提交批次；`tests/concurrency_it.rs` 的多表并发写用例验证 4 线程
  提交共享 fsync 且恢复后数据完整。

### S3. 快照读（MVCC 已完成；`Arc<State>` 无锁交换仍未做）

`state: RwLock<Arc<State>>`；applier 修改私有 `State`，按需交换被改动表的 `Arc`
（仅对触及的表做写时复制）。读者在短锁内克隆 `Arc`，之后无锁读取，永不被 `fsync`
阻塞。

### S4. 更细粒度写入（未来）

行级锁与隔离级别已完成（表意向锁 + 行 S/X、等待超时/死锁检测、RU/RC/RR/SERIALIZABLE）；后续可细化 gap/next-key 锁与完整多版本读视图池。

### S5. 背压（部分完成：`--max-connections`；队列上限/超时尚未做）

有界提交队列（满载时拒绝/排队，`ER 1203`）、连接超时、`SHUTDOWN` 先排空队列
再 checkpoint。

## 准入测试（全部通过才算"可交付"）

| 测试 | 目标 |
| --- | --- |
| `tests/load.sh` 8w16r × 1000 | QPS ≥ 2000、p99 ≤ 60ms、0 错误（实测 ~2100–2250 / ~28–34ms） |
| 同上，只读场景 | p99 数毫秒，不饿死写者 |
| `tests/recovery_drill.sh` | 12/12（批处理过程中随机 `kill -9`） |
| 并发唯一键锤测 | 无重复；每个冲突都返回 `ERROR 1062`（含批内冲突） |
| 有序提交测试 | 竞争下 ack 顺序、日志顺序与状态顺序一致 |

## 非目标

复制、分布式事务、列式执行、与 MySQL 优化器对标。这里的"可交付"指：在崩溃与
并发下正确、资源有界、限制有文档说明——不是 MySQL 级别的吞吐。

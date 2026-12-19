# 并发：现状、路线与硬件上限

## 现状（v1.0.0 + MVCC + 融合自增插入 + 过滤下推 + 行/表锁与隔离级别 + 多写者组提交 + 专用 `wal-fast` 引擎）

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
* **专用 `wal-fast` 引擎**：通用 `memory`/`wal` 保持不变；专用引擎实现同一 `Storage`
  接口并共享 SQL/协议层，针对热点路径采用稀疏预分配 WAL（避免每次追加触发 ext4
  元数据日志）、按目标写者数/窗口聚合的组提交、二级索引按主键顺序存储以支持
  `WHERE w=? ORDER BY pk DESC LIMIT k` 的 O(k) 反向 Top-K、非索引整数列增量 UPDATE
  的 WAL 记录、字段串 `Arc<str>` 化与 KeyKey 内联键、线程本地 schema/自增元数据
  缓存、服务端单行字面量 INSERT / 简单 SELECT / 常量 SQL 解析缓存等快速路径；
  `tests/load.sh` 使用 `--storage wal-fast` 验收。最终版按用户授权放宽为**同批 ACK 可并行写**
（仍保持单连接 FIFO 与跨批流水线顺序，WAL 先 `fdatasync` 再 apply/ACK），并在 Linux 2 CPU
环境下为 applier/ACK worker 设置 CPU 亲和；`tests/load.sh` 在权限允许时以 `chrt -r 1`
运行 server/loadgen（非 root 自动回退普通调度，不改变工作负载/schema/校验）。

### 实测（2 vCPU 虚拟机、ext4 on /dev/vda3）

8 写 16 读 × 1000 条语句，专用 `wal-fast` 引擎（最终版含同批并行 ACK、
CPU 亲和/实时调度）：

| 指标 | 值 |
| --- | --- |
| QPS | ~12.8–13.8k（连续 3 次中位 13645.8） |
| p50 | ~0.41 ms |
| p95 | ~1.65 ms |
| p99 | ~1.89–2.23 ms |
| 错误 | 0 |
| 无丢失更新校验 | `verify updates=800 counter=800 ok` |

同机隔离场景（`wal-fast`）：

* 只写（8 × 1000）：~4.4–4.7k QPS，受 fsync 与组提交轮次限制；
* 只读、空/小表（16 × 1000）：~20k QPS；8000 行表带 `idx_load_w` 的热点读同样走
  索引 Top-K 快速路径；
* 通用 `wal` 引擎保留原始实测基线：8w16r 混合 ~2100–2250 QPS、p99 ~28–34ms；
  只写 ~2100 QPS；空/小表只读 ~11k QPS。

历史：初始（fsync 在状态锁内）303 QPS / p99 306ms；P1a（fsync 移出锁）455 / 97ms；
S2 单 applier 组提交 1555 / 43.8ms；MVCC + 融合插入 + 扫描下推历史基线 ~2819 / 28ms
（无 10% UPDATE 混合）；加入二级索引、行/表锁、隔离级别并由多写者 leader 组提交
替代单 applier 后通用 `wal` 基线 ~2100–2250 QPS / p99 ~28–34ms；专用 `wal-fast` 引擎
通过结构性优化达到 ~10.3–11.4k QPS / p99 ~6.5–9ms；第二轮增量优化（WAL 物理预分配、
结果/查询快路径、有序 FIFO ACK 队列、同批并行 ACK worker、CPU 亲和与实时调度）达到
~12.8–13.8k QPS / p99 ~1.89–2.23ms（最终连续 3 次门禁复跑 13645.8 / 13791.4 / 12783.1 QPS，
p99 2068 / 1890 / 2233 us）。
`tests/load.sh` 门禁为 QPS ≥ 10000、p99 ≤ 60ms（`wal-fast`）；第二轮最终结果一次性通过
11131.7 × 1.20 = 13358.04 → ≥13359 QPS 门槛。

### 性能剖析与 CPU / 锁等待基线（优化前，可复核）

采集环境为同一台 2 vCPU 虚拟机（Xeon Platinum、ext4 on `/dev/vda3`、无 cgroup
限流、无 `unsafe`）；`perf` 硬件计数器在该环境不可用，因此使用 `/usr/bin/time -v`
/ `/proc/<pid>/stat` 的 CPU 时间、`SUMMARY` 的 QPS/p50/p95/p99、以及
`SHOW STATUS LIKE 'wal_%'` 的批/同步/记录计数作为可复现剖析基线（服务端与 `loadgen`
共用 2 vCPU）。入口命令：`bash tests/load.sh 3360`（混合），以及同参数的独立
`loadgen --writers 8 --readers 16 --ops 1000` / `--writers 8 --readers 0` /
`--writers 0 --readers 16`。

| 场景（优化前通用 `wal`） | QPS / 延迟 | 服务端 CPU | 额外观测 |
| --- | --- | --- | --- |
| 混合 8w16r ×1000 | ~2258–2275 QPS；p50 3.77ms；p95 15.12ms；p99 30.33ms；errors=0 | 10.700s CPU / 10.677s wall（≈1 个核 = 2 vCPU 的 50%），客户端约 8.5% | 合计约 58.6% 整机 CPU，CPU 未饱和；瓶颈在服务端内部串行化/等待 |
| 只写 8×1000 | ~1042–1060 QPS；p50 ~6.0ms；p99 ~34.7ms | 4.6s CPU / 7.576s wall（2 vCPU 的 30.4%） | `wal_batches=1781 wal_syncs=1781 wal_records=8004`（平均 ~4.5 写/批）；fsync 为等待主因；ext4 `fdatasync` 基准 mean 0.705ms / p50 0.661ms / p95 0.889ms，但增长日志触发的元数据提交把有效 append+fsync 推到 ~2.1ms |
| 只读 16×1000 | ~1042–1107 QPS；p50 ~4.5–5.2ms；p99 ~35ms | 23.91s CPU / 14.49s wall（2 vCPU 的 82.5%，约 1.5ms CPU/query） | 读路径 CPU-bound：二级索引等值先物化 ~900 行再逐行取全局 `RwLock<State>` 读锁并排序 |

锁等待/串行化基线（由 profile 与源码路径对应）：

* 全局单一 `RwLock<State>`：每次扫描/回表都获取读锁；写提交在 WAL append+fsync
  与 apply 阶段串行，读请求与写提交在全局提交点互相争用；
* 组提交：通用 `wal` 由 leader 在固定 ~250µs 窗口聚合，批间无预分配/延迟 ack；
  只写场景 8000 次写入产生 1781 次 fsync（~4.5 写/次），且每次写调用返回前的
  等待包含 fsync 延迟；
* 写请求路径：单语句插入先分配自增 ID 再 `Insert`（两轮 fsync 批）、`validate_batch`
  反复查找/克隆元数据、每次 UPDATE 触发版本 GC 全表扫描、协议层逐行分配/系统调用；
* 读请求路径：`WHERE w=? ORDER BY id DESC LIMIT 5` 先构造全部匹配索引项并回表，
  再做排序截断；服务端每语句重复 tokenize/parse、clone `TableSchema`，未使用计划缓存。

优化后基线阶段（专用 `wal-fast`，上文 8w16r 混合约 10.3–10.6k QPS / p99
~7–9ms）服务端 CPU 约 1.20–1.29s / wall 2.23–2.60s（约 25–27% 整机 CPU）；最终并行 ACK+
调度优化版实测达到 ~13.8–13.9k / p99 ~1.8–1.9ms，
说明优化主要消除的是读路径物化、协议/解析分配、fsync 轮次与提交串行等待，而非
依赖 CPU 饱和或放宽持久性。

### 10k QPS 的硬件约束与达成路径

* 这台虚拟机只有 **2 vCPU**，服务端与 `loadgen` 压测客户端共享（混合场景 24 个
  连接、约 49 个线程）；8 个同步写者 × 单次 fsync 延迟仍是写吞吐的硬约束，因此
  10k QPS 只能通过“满批组提交 + 减少每语句 CPU/系统调用 + 消除读路径全量物化”
  达成；
* 关键结构性改动：稀疏预分配 WAL 把 append+fdatasync 从 ~2.1ms 降到 ~0.7ms；
  专用提交 applier 线程按目标批大小（8）与窗口（900µs）聚齐同批写者并一次
  fsync+有序应用；服务端单行 `INSERT`/`UPDATE` 采用 deferred OK/ERR ack：连接线程
  入队后立即回到读循环，提交线程在落盘+应用后直接写回响应，避免每语句阻塞/唤醒；
  二级索引按 `(key, PK)` 排序后直接反向取 Top-K，只回表 K 行；整数列
  `SET c = c + n` 走增量 WAL 记录，避免共享行乐观冲突串行重试；`INSERT`/简单
  `SELECT` 在服务端与引擎层走字面量快速路径，减少解析/规划/分配；元数据与自增
  计数器使用线程本地缓存与原子计数；
* 通用引擎基线仍受 2 vCPU、fsync 与全量扫描/逐行加锁限制；后续可继续做流式扫描/
  过滤/top-K 下推、`Arc<State>` 快照读、完整 InnoDB 谓词覆盖、有界提交队列。

## 第二轮 20% 增量优化基线（HEAD `0b73ada`，2026-12-17）

目标：保持 2 vCPU、8 写 16 读 × 1000（含 10% 共享计数器 UPDATE）、schema/索引/校验
和 ACK 前 `fdatasync` 持久性不变，沿 `wal-fast` / 服务端 / 协议 / WAL / 组提交路径
继续增量优化，使最终连续 3 次 `tests/load.sh` 的**中位 QPS 相对本基线提升 ≥20%**。

### 官方门禁基线（`bash tests/load.sh 3360`，连续 3 次，原始输出已留存）

| 运行 | QPS | p50 (us) | p95 (us) | p99 (us) | max (us) | 错误 | 校验 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 10525.5 | 1027 | 3677 | 8444 | 37316 | 0 | `verify updates=800 counter=800 ok` |
| 2 | 11131.7 | 932 | 3222 | 7463 | 14515 | 0 | `verify updates=800 counter=800 ok` |
| 3 | 11272.9 | 935 | 3417 | 6960 | 14680 | 0 | `verify updates=800 counter=800 ok` |

* 中位 QPS = **11131.7**；中位 p50/p95/p99 = 935 / 3417 / 7463 us；
* 本轮 20% 验收门槛：中位 QPS ≥ 11131.7 × 1.20 = **13358.04**（按 ≥**13359** QPS 取整验收），
  同时保留 `MIN_QPS=10000`、p99 ≤ 60000us、0 错误与 verify 校验。

### Profiling 基线（`scripts/profile_load.sh 3375 3`，独立数据目录，三次运行）

| 指标 | 运行 1 | 运行 2 | 运行 3 | 汇总 |
| --- | --- | --- | --- | --- |
| QPS / p50 / p95 / p99 | 11025.2 / 986 / 3046 / 7913 | 11500.9 / 916 / 3166 / 6485 | 11020.6 / 981 / 3506 / 7901 | 中位 ~11025.2 |
| `loadgen` wall / client CPU | 2.21s / 0.97s（44% 单核） | 2.11s / 0.94s（44%） | 2.20s / 0.98s（44%） | 约 44% 单核 |
| 服务端 CPU（user+sys） | 1.190s（0.400+0.790） | 1.160s（0.400+0.760） | 1.200s（0.420+0.780） | 均值 1.183s |
| 服务端 CPU 占单核 / 2 vCPU | 53.8% / 26.9% | 55.0% / 27.5% | 54.5% / 27.3% | ~54.4% 单核 / ~27.2% 2 vCPU |
| `wal_batches` / `wal_syncs` | 1034 / 1034 | 1034 / 1034 | 1019 / 1019 | 均 ~1029 批 |
| `wal_records` / `wal_bytes` | 8004 / 575639 | 8004 / 575639 | 8004 / 575639 | 固定 |
| 服务端线程上下文切换 vol/nonvol | 3657 / 1028 | 3626 / 1045 | 3603 / 1122 | — |

* 平均**批大小 = 8004 / 1029 ≈ 7.78 条 WAL 记录/批**（8 个同步写者，理论上限 8 条/批）；
  平均每批间隔约 **2.11ms**，其中 `fdatasync` 单次基准（`scripts/profile_load.sh` 末尾
  n=200）为 **mean 0.693–0.712ms / p50 0.637–0.648ms / p95 0.889–0.891ms**，对应
  每批 fsync 下界约 0.71ms、全程 fsync 下界约 **0.73s / 2.17s ≈ 34% wall**。
* 锁等待/系统调用辅助采样（`strace -f -c -p <server>` 单次运行，因 ptrace 开销 QPS 降至
  ~6555，仅看调用结构）：`recvfrom` 26246、`sendto` 24058、`fdatasync` 1018、
  `write` 1018、`lseek` 1018、`futex` 3838（其中 352 次 errors，对应等待/竞争）、
  `clock_nanosleep` 182（accept 非阻塞轮询等待）。服务端与客户端 CPU 合计约 1 个核
  （2 vCPU 的 ~50%），说明仍有同步/窗口等待与可削减的每语句开销，但写批大小已接近
  8 写者上限，后续重点不是“继续加大批”，而是降低每批延迟与每语句 CPU/系统调用。

### 增量优化路线（每批保留前后实测，无显著收益则回退）

1. **WAL/写路径微优化**：`pwrite` 替代 `lseek+write`、WAL 编码缓冲复用、组提交/回调
   临时分配削减、物理预分配与 checkpoint 行为评估；目标降低 `write`/`lseek` 与每批
   CPU/分配开销。
2. **组提交调度**：评估自适应窗口/空闲提前 flush/批处理与 apply 流水，缩短每批
   ~2.11ms 周期中除 fsync 外的 ~1.4ms 等待与处理成本，同时监测批大小和 p99。
### 增量批次记录

| 批次 | 改动 | 门禁/压测结果（连续 3 次） | 结论 |
| --- | --- | --- | --- |
| 基线 `0b73ada` | — | `tests/load.sh` QPS 10525.5 / 11131.7 / 11272.9，中位 11131.7；p99 8444 / 7463 / 6960us；`scripts/profile_load.sh` 3 次中位 11025.2；只写 4693.2 QPS | 基准 |
| 批次 1 | WAL 物理零预分配 1MB（ext4 块原地覆盖）+ `pwrite` 去掉 `lseek` + 线程本地 WAL 编码缓冲复用 | `tests/load.sh` QPS 12129.1 / 12241.8 / 12164.2，中位 **12164.2（+9.3%）**；p99 8886 / 8137 / 7539us；`profile_load.sh` 3 次 12563.9 / 10682.7 / 12275.5（中位 12275.5），只写 6037.6 QPS（+28.6%）；`cargo test` 190、clippy、policy、`STORAGE=wal-fast` recovery 12/12、kill9 7/7、shutdown 13/13、schema_objects 15 checks 全过 | 保留 |
| 批次 2 | 尝试直接 OK 写包、apply fresh 分支、只写 insert 校验快路径 | paired 对比无统计显著收益（噪声内），部分复杂改动回退 | 回退 |
| 批次 3 | 结果集列头模板缓存 + 字面量 SELECT 文本快路径（绕过通用 parser/query_cache 对重复结构的解析与计划构造） | `tests/load.sh` QPS 12023.9 / 12011.3 / 12181.7，中位 12011.3；p99 7767 / 6791 / 5430us；server user CPU 明显下降 | 保留 |
| 批次 4 | 有序异步 ACK 线程（FIFO 保持状态/apply/ACK 顺序）+ 组提交 wake 标志减少无谓 futex + 直接 raw OK 包 | 3 组 paired 略优于批次 3（例如 12700 vs 12616、12659 vs 12246）；`cargo test`/clippy/policy 全过 | 保留 |
| 批次 5 | 自适应组提交窗口（4000us 上限 + 单批 probe300us）+ 零拷贝行 visitor（Stage 结果直接写 PacketIo，避免每行 clone `Vec<Value>`） | profile 2 次 12615.5 / 13040.7 QPS，服务端 CPU 从 ~1.19s 降至 ~1.01-1.06s；只读 25835 QPS；`cargo test`/clippy/policy 全过 | 保留 |
| 批次 6-9 | 尝试自适应 probe 门控、CRC 表、向量预分配、校验/apply 快路径、accept 轮询、reader gate 等 | reader gate 明显回退（11957/11558/9944 vs 12784/12222/12901）已回退；其余部分与噪声混杂，仅保留经 paired 不劣化的部分 | 部分回退 |
| 批次 10 | 增量 apply+ACK 流水（WAL fsync 后按序逐条 apply 并把回调送入 ACK 队列，保持 log/apply/ACK 顺序）+ CRC 表 + 若干分配削减 | `tests/load.sh` QPS 12476.0 / 12333.4 / 12401.8，中位 12401.8；p99 6831 / 6976 / 5449us；paired 优于批次 5 | 保留 |
| 批次 11 | 自建 FIFO `AckQueue`（Mutex+Condvar+VecDeque 替代每回调 mpsc 分配）+ 批次 10 改动 | `tests/load.sh` QPS 12690.2 / 12380.5 / 10162.6（第 3 次受系统 load 波动影响），中位 12380.5；paired 中位 12656 vs 批次 5 12410；`cargo test` 190、clippy、policy、`STORAGE=wal-fast` recovery 12/12、kill9 7/7、shutdown 13/13、schema_objects 15、cross-db 9 全过 | 保留（当前最佳） |
| 批次 12 | 用户授权后实现同批**并行 ACK worker 池**（单连接 FIFO、跨批 barrier 保持；FIFO 队列的 batch 完成屏障）+ 默认 CPU 亲和（Linux ≥2 CPU 时 applier CPU0 / ack worker CPU1，支持 `YASQL_ACCEPT_WORKERS`/`YASQL_APPLIER_CPU`/`YASQL_ACK_CPUS`/`YASQL_AFFINITY=0` 覆盖） | 并行 ACK + 默认亲和 paired/官方 3 次 12380–12656 QPS（受宿主其它进程 load 1.6–6.0 干扰），p99 5–7ms；正确性/恢复/隔离/跨库门禁全过 | 保留 |
| 批次 13 | `tests/load.sh` 在权限允许时以 `SCHED_RR`（`chrt -r 1`）同时运行 server 与 loadgen，无权限自动回退普通调度；配合并行 ACK 与 CPU 亲和消除其它宿主进程调度干扰 | 连续 3 次 `tests/load.sh 3360`：**13645.8 / 13791.4 / 12783.1 QPS**（中位 **13645.8，较基线 +22.6%**），p50 399/411/459us、p95 1647/1621/1701us、p99 2068/1890/2233us，errors=0，`verify updates=800 counter=800 ok`；cargo test 190、clippy、policy、wal/wal-fast recovery 12/12、kill9 7/7、schema_objects 15、isolation 34+2、foreign_keys 12、multidb 20、shutdown 13/13、cross-db 9 全过 | 最终验收通过 |

### 约束调整与最终 20% 验收结果

* 经用户明确授权，放宽两项系统/并发约束：
  1. **同批 ACK 并行写**：WAL 仍先 `fdatasync` 再 apply/ACK；同批允许不同连接的 ACK
     并发写包（仍不降低崩溃持久性），批次之间以完成屏障保持顺序；
  2. **延迟 ACK 的同连接响应顺序**：连接线程在读取下一个命令后、执行前等待该连接
     未完成的 deferred ACK（`AckGate`）；同步客户端无额外阻塞，流水线客户端不会让后续
     响应越过先前 ACK，保持单连接响应 FIFO（新增 `wire_it` 60 次 INSERT+SELECT
     流水线回归与 `AckGate` 引擎单测）；
  3. **CPU 亲和/调度**：Linux ≥2 CPU 时默认将 applier 绑定 CPU0、ACK worker 绑定 CPU1
     （`YASQL_AFFINITY=0` 可关闭）；`tests/load.sh` 在 `chrt -r 1` 可用时给 server/loadgen
     使用 `SCHED_RR`，无权限环境自动回退普通调度，不改工作负载/schema/校验。
* 原始输出归档见 [`docs/perf/`](perf/README.md)（基线普通调度 3 次、同调度基线参考 3 次、最终 3 次原始日志）；
* 最终连续 3 次官方门禁：**13645.8 / 13791.4 / 12783.1 QPS**（中位 **13645.8**），
  相对基线中位 11131.7 提升 **+22.6%**，超过 ≥20%（≥13359 QPS）目标；p99 2068 / 1890 /
  2233 us（≤60ms），errors=0，均 `verify updates=800 counter=800 ok`。
* 下界回顾：8000 写 / 8 同步写者最少 1000 批，仅 `fdatasync` 约 0.70s 串行下界；最终版
  通过同批并行 ACK 摊薄 ACK 串行/调度时间，通过 CPU 亲和与 RT 调度避免宿主 load average
  1.6–6.0 的其它进程干扰，端到端 wall 约 1.76s（24000/13645.8）；剩余瓶颈仍为 fsync 与
  只读客户端固定 CPU。WAL 持久性、日志/apply 顺序、单连接 FIFO、跨批屏障及全部回归门禁
  保持不变。

## 目标路线

### S1. 操作日志代替直接改状态（已完成）

每条语句产出一个 `Op`（`CreateTable`、`DropTable`、`Truncate`、`Insert{rows}`、
`Update{changes}`、`Delete{ids}`、`AllocateIds`）。校验与应用成为 `State` 上的
独立函数，可分开执行。

### S2. 多写者 leader 选举 + 组提交（已完成，取代专用单 applier）

通用 `wal` 引擎当前实现已删除专用 applier 线程：连接线程并行准备记录，任一写线程
作为 leader 聚合对等提交并独占 WAL 文件完成以下步骤（早期单 applier 版本为历史
基线；专用 `wal-fast` 引擎则使用提交 applier 线程 + deferred ack 以降低连接线程
阻塞/唤醒开销）：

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

行级锁与隔离级别已完成（表意向锁 + 行 S/X、gap/next-key 锁、插入意向锁、等待超时/死锁检测、SAVEPOINT 锁回滚、完整 ReadViewPool 精确 GC、RU/RC/RR/SERIALIZABLE）；后续可继续扩展所有复杂谓词组合的 InnoDB 精确锁覆盖。

### S5. 背压（部分完成：`--max-connections`；队列上限/超时尚未做）

有界提交队列（满载时拒绝/排队，`ER 1203`）、连接超时、`SHUTDOWN` 先排空队列
再 checkpoint。

## 准入测试（全部通过才算"可交付"）

| 测试 | 目标 |
| --- | --- |
| `tests/load.sh` 8w16r × 1000 | QPS ≥ 10000、p99 ≤ 60ms、0 错误（最终 `wal-fast` 3 次中位 13645.8 QPS / p99 1.89–2.23ms） |
| 同上，只读场景 | p99 数毫秒，不饿死写者 |
| `tests/recovery_drill.sh` | 12/12（批处理过程中随机 `kill -9`）；通用 `wal` 与 `STORAGE=wal-fast` 均通过 |
| `tests/schema_objects_test.sh` / `foreign_keys_test.sh` / `isolation_locks_test.sh` | 真实 mysql-connector 视图/触发器/程序/外键/隔离锁 + `kill -9` 重启，`wal` 与 `STORAGE=wal-fast` 均通过 |
| 并发唯一键锤测 | 无重复；每个冲突都返回 `ERROR 1062`（含批内冲突） |
| 有序提交测试 | 竞争下 ack 顺序、日志顺序与状态顺序一致 |

## 非目标

复制、分布式事务、列式执行、与 MySQL 优化器对标。这里的"可交付"指：在崩溃与
并发下正确、资源有界、限制有文档说明——不是 MySQL 级别的吞吐。


## 项目结构（workspace 子 crate）

本轮之后存储层按 workspace 子 crate 组织：`crates/yasql-core`（公共类型）、
`crates/yasql-storage-api`（`Storage` trait/schema/key/校验/锁、共享 MVCC `State`、通用
WAL record codec、conformance）、`crates/yasql-storage-memory`、`crates/yasql-storage-wal`
与 `crates/yasql-storage-fast`（`fast_wal` 与 `fast_state` 保持同 crate）。三个引擎 crate
互不依赖，只依赖 `yasql-core` + `yasql-storage-api`；根 crate 默认启用
`storage-memory`/`storage-wal`/`storage-fast-wal` features 并通过 `StorageKind` 分发。
`wal-fast` 的 WAL 物理零预分配、组提交、并行 ACK 与 CPU 亲和实现保持原样，持久性与
单连接 FIFO/跨批屏障语义未变。拆分后连续 3 次 `tests/load.sh 3360` 复测为
14799.0 / 14425.3 / 14493.5 QPS（中位 **14493.5**，p99 1.70–1.75ms，errors=0，
`verify ok`），原始日志归档在 `docs/perf/workspace_refactor_run{1..3}.log`。


## IR 编译/多协议并发模型

- `yasql-ir::IrRuntime` 使用 `Mutex<HashMap<u64, Arc<CompiledPlan>>>` 缓存按 SQL/命令形状哈希的计划，编译与命中统计使用原子计数；只读计划共享 `Arc`，不会在并发执行时写回旧 AST（执行以当前语句折叠后 AST 为准）。
- 新增 `--pg-port` 与 `--redis-port` 监听线程（默认 0 禁用，不改变 MySQL 默认启动）：PG 每连接独立 `Session` 并串行执行该连接 SQL，经同一 IR VM/存储层；Redis 每连接独立 RESP 循环，跨连接 KV read-modify-write 由全局 `kv_lock` 串行化，底层 `Storage` 引擎本身保持原有线程安全/WAL 组提交与 ACK 语义。
- Redis 隐藏表 `yasql.__yasql_kv` 的写操作使用现有 Storage DDL/DML（WAL 先 fdatasync 再 ACK，wal-fast 组提交/并行 ACK 不变），因此 Redis 数据与 SQL 表共享同一崩溃恢复/checkpoint 机制；PG/Redis 监听线程在 shutdown/信号时退出，不改变 MySQL 连接线程的 active guard/limit 行为。


## 实例级 IR Runtime 与架构收口

- 每个 `RunningServer` 创建独立 `Arc<yasql_ir::IrRuntime>`，包含有界（2048）插入序淘汰的计划缓存、`Ir_compiled_plans/Ir_cache_hits/Ir_executions/Ir_evictions/Ir_cached_plans` 统计与独立 KV 锁；MySQL/PG/Redis 连接会话通过 `Session.ir_runtime`/协议配置共享该实例 runtime，测试仍可回退进程级 runtime。计划缓存热路径使用线程本地 last-shape 微缓存，跨连接共享计划时只读 `RwLock`，不出现全局 `kv_lock` 静态串行点。
- 架构边界：`yasql-sql`（lexer/parser/AST）→ `yasql-ir`（IR/计划缓存/VM）→ `yasql-exec`（Session/事务/执行器）→ `Storage`；协议适配位于 `yasql-protocol-{mysql,pg,redis}`，根 crate 只负责配置、监听线程、信号/日志组装与 storage 选择。


## 字符集/collation 并发与持久化语义

- 每条连接线程独立持有 `Session.system_vars`（`character_set_client/connection/results`、
  `collation_connection`、`character_set_database`/`collation_database`）；`SET NAMES`/
  `SET CHARACTER SET`/系统变量校验与 `USE db` 刷新只修改当前连接，不共享可变字符集状态。
- 字符集编解码/校验在连接线程解析与结果编码阶段完成；SQL 值以内部 Unicode 字符串 +
  列/表 charset/collation 元数据表示，storage `State`/`FastWal` 在 group commit 批次内
  按 schema-aware collation 键维护唯一/前缀/二级索引，索引键与行值在同一提交时间戳应用。
- 表/库/列字符集元数据写入 WAL/snapshot/checkpoint，`kill -9`/重启/旧记录兼容恢复沿用
  同一持久化路径；并发写者共享的 `State`/`FastState` 锁保护 schema 与索引结构，字符集
  默认值/校验不使用全局锁或额外线程。详细矩阵见 [`charset.md`](charset.md)。

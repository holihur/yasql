# 架构与存储

## 组件一览

```
客户端 (mysql CLI / mysql-connector / SQLAlchemy)
        │  TCP: MySQL 协议 (protocol.rs, server.rs)
        ▼
SQL 引擎 (sql/: lexer → parser → engine)
        │  面向 trait TableAccess（存储直连 或 事务副本）
        ▼
存储接口 (crates/yasql-storage-api: trait Storage / TableSchema / shared MVCC State)
        ├── yasql-storage-memory 易失：RwLock<State>
        ├── yasql-storage-wal    持久：WAL + snapshot + 多写者 leader 组提交
        └── yasql-storage-fast   专用 wal-fast：批处理组提交 + 并行 ACK worker
              │
              ▼
yasql-core (Value / Column / 错误类型) + yasql-storage-api（共享 State、WAL 记录编解码、锁、conformance）
```

- **零核心依赖**：存储引擎、WAL、MVCC、索引、SQL 解析与执行、MySQL 协议、
  SHA-1 全部自研。第三方 crate 只有白名单里的 `rustls` + `rustls-pemfile`（TLS）、`serde_json`（JSON 函数）与 `mlua`（Redis Lua 5.1 脚本）；
  `Cargo.lock` 共 73 个包（含 yasql 自身、12 个内部 workspace crate 与 60 个传递依赖，如 ring/getrandom/mio/mlua-sys/lua-src 等）。
- **Workspace 子 crate 边界**：`crates/yasql-core` 提供共享类型；`crates/yasql-storage-api`
  提供 `Storage` trait、schema/index/key/校验/锁、MVCC `State` 与通用 WAL record codec；
  `yasql-storage-memory`、`yasql-storage-wal`、`yasql-storage-fast` 三个引擎 crate 只依赖
  `yasql-core` + `yasql-storage-api`，彼此无依赖；根 `yasql` crate 通过默认 feature
  `storage-memory`/`storage-wal`/`storage-fast-wal` 组装并用 `StorageKind` 分发（CLI
  `--storage memory|wal|wal-fast` 行为不变）。
- **Rust 代码无 `unsafe`**：`SIGTERM/SIGINT/SIGHUP` 由 `build.rs` 调用系统 `cc`
  编译 `src/signal_helper.c` 并链接进二进制；C handler 只创建
  `/tmp/yasql-shutdown-<pid>` 标志文件，`src/signals.rs` 用安全 `std::fs` 轮询。

## 代码结构

```
src/
  main.rs        命令行参数、--config、启动与信号
  lib.rs         库入口（协议 + 服务端 + 引擎，可被测试直接引用）
  signals.rs     SIGTERM/SIGINT/SIGHUP 标志文件轮询（safe std；C 桩见 build.rs/signal_helper.c）
  protocol.rs    MySQL 包格式：长度编码、握手、OK/ERR/EOF、列定义、行编码、二进制参数解码
  server.rs      连接处理：握手/认证、命令循环、多语句、预处理语句、结果集写出、日志
  sha1.rs        手写 SHA-1 与 mysql_native_password scramble
  sql/
    lexer.rs     词法分析（字符串转义、注释、反引号、占位符、语句切分）
    ast.rs       AST
    parser.rs    递归下降语法分析
    bind.rs      预处理参数在 AST 层绑定（Param → Lit），无字面量拼接
    engine/      执行器（按职责拆分，避免单文件上帝模块）：
                   mod.rs(Session/Outcome/入口)、executor.rs、plan.rs、query.rs、
                   select.rs、join.rs、expr.rs、aggregates.rs、ddl.rs、dml.rs、
                   routines.rs、auth.rs、info.rs、tests.rs
    txn.rs       会话事务：快照时间戳 + 表副本 + 差异提交 + TableAccess 适配
  storage/
    mod.rs       根 crate 的存储 facade：re-export 公共 API、按 feature/StorageKind 组装并 open 引擎；SQL 相关 WAL 重放回归测试
crates/
  yasql-core/src/types.rs       Value / DataType / Column / 错误类型 / 比较与 LIKE 匹配 / MySQL wire 常量
  yasql-storage-api/src/
    lib.rs       trait Storage（含 MVCC 快照读与 insert_auto）、TableSchema/IndexDef/KeyPart、共享校验与 key 编码
    state.rs     MVCC 状态：版本化行与索引、快照读、事务规划/冲突检测、GC、批量 WAL 校验
    record.rs    通用 WAL record 编解码、帧封装/解析（magic/len/CRC32）
    locks.rs     行/表锁管理器：意向锁/共享/排他、条件变量等待超时 1205、等待图死锁 1213
    conformance.rs  任何 Storage 实现都必须通过的契约测试
  yasql-storage-memory/src/lib.rs  易失引擎：RwLock<State>
  yasql-storage-wal/src/lib.rs     崩溃安全引擎：WAL 帧/CRC32/fsync、多写者 leader 选举组提交、全局 row-id/表自增分配器、重放、checkpoint、入口锁/overlay 委托
  yasql-storage-fast/src/
    fast_state.rs  wal-fast 专用 MVCC/有序索引/零拷贝 visitor 状态
    fast_wal.rs    wal-fast 引擎：物理零预分配、pwrite、组提交、AckQueue 并行 worker、CPU 亲和
examples/
  loadgen.rs     压测客户端（8 写 16 读 × N 条，统计 QPS/p50/p95/p99）
```

## 存储引擎

| 引擎 | 持久化 | 说明 |
| --- | --- | --- |
| `memory` | 否 | `yasql-storage-memory`：进程内 `RwLock<State>`，测试与临时库用；退出即丢 |
| `wal` | 是 | `yasql-storage-wal`：追加 WAL + batched fsync，启动时重放；checkpoint 折叠为快照 |
| `wal-fast` | 是 | `yasql-storage-fast`：专用高性能 WAL 引擎（物理零预分配、组提交、并行 ACK worker），默认 feature 启用 |

数据目录（`--data-dir`）：

```
data/
  wal.log        追加日志：每条记录 = magic "YWAL" + 长度 + CRC32 + 载荷
  snapshot.dat   最近一次 checkpoint 的完整状态（tmp + fsync + rename 原子替换）
```

WAL 记录类型：`CreateTable`、`DropTable`、`Truncate`、`Insert`（显式 row id）、
`Update`（row id + 列下标补丁）、`Delete`（row id 列表）、`AllocateIds`（预占自增）、
`Txn(Vec<WalRecord>)`（整笔事务，共享一个提交时间戳），以及目录对象
`CreateView`/`ReplaceView`/`DropView`、`CreateTrigger`/`DropTrigger`、
`CreateRoutine`/`DropRoutine`、`AlterTable`（`ALTER TABLE` 更新/替换表 schema，如列、索引、外键与注释）、
`CreateDatabase`/`DropDatabase`、`CreateUser`/`DropUser`/`ReplaceUser`、
`SetGlobalIsolation`（全局隔离级别）。
`TableSchema` 随表保存 `foreign_keys`（列、引用表/列、ON DELETE/UPDATE 动作）。
快照格式为 `YSNAP005`，头部带 `commit_ts`，快照 body 同样以 `WalRecord` 帧保存表
数据、数据库/用户/授权目录与上述目录对象（含 `TableSchema.indexes` 显式索引定义）；
重启后提交时间戳继续单调递增。

### 持久性保证

- **提交即持久**：记录 append 且 `sync_data()`（fdatasync）成功后才向调用方 ack；
  `kill -9` 不会丢已确认的行（`tests/recovery_drill.sh` 连跑 3 轮验证）。
- **损坏尾部**：magic / 长度 / CRC 任一不匹配即视为未完成记录，截断到最后一个完好
  记录，其余日志继续重放，进程不崩溃（恢复不 panic）。
- **幂等重放**：记录是绝对操作（显式 row id、列下标、id 删除、自增预占/显式值推进），
  同一日志重放两次结果一致。
- **checkpoint**：`Drop` 时自动折叠；`SHUTDOWN`/SIGTERM 优雅关闭路径同样会写快照
  并清空 `wal.log`；快照通过 tmp + fsync + rename 原子替换。

## MVCC

`State` 维护单调递增的 `commit_ts`，行与索引都按提交时间戳保留历史：

- 行：`RowId -> BTreeMap<Ts, Option<Vec<Value>>>`（`None` 为墓碑）；
- 唯一键哈希索引：`key -> BTreeMap<Ts, Option<RowId>>`；
- 单列唯一键有序索引（范围查询）：`key -> BTreeMap<Ts, Option<RowId>>`；
- 通用二级有序索引（复合约束 + 显式 `CREATE INDEX`）：
  `Vec<KeyPart> -> RowId -> BTreeMap<Ts, bool>`，支持左前缀等值、复合键范围与
  NULL 键，随插入/更新/删除按提交时间戳维护并在 GC 中裁剪；显式索引 DDL 通过
  `AlterTable(TableSchema)` 记录持久化并重建该表索引；
- `TRUNCATE` 记录时间戳，旧快照仍能看到截断前的行。
- 读路径：优化器基于表行数与选择率估计及 WHERE 简单合取谓词（`= < <= > >=`、
  `BETWEEN`、AND）按索引左前缀选择 `const`/`ref`/`range`/`index`/`ALL`；索引条目
  接口返回 `(row_id, 索引列解码行)`，支持声明列覆盖索引免回表（`Using index`）、
  索引键序扫描消除排序（`Using index for order by`）、仅引用索引列的残余谓词在
  回表前求值（真实 ICP，`Using index condition`）以及 JOIN 内表等值索引嵌套循环；
  `rows_scanned` 对唯一等值计 1、索引等值/范围/ICP/索引序按检查的索引条目数、
  全表过滤按实际检查行数。
- 目录对象（视图 `views`、触发器 `triggers` + 创建顺序 `trigger_order`、存储过程/
  函数 `routines`、表级外键 `foreign_keys`、表级显式索引 `indexes`、数据库集合
  `databases`、用户/授权 `users`）保存在 `State` 内，DDL 以独立 WAL 记录提交
  （不允许放进 `Txn`），随 WAL 重放与快照 checkpoint 持久化；触发器按表名/时机/
  事件查找。`DROP DATABASE` 清理该库前缀的全部表、索引、触发器、视图与存储程序。
- 隔离/锁：`Session` 保存 `isolation` 与 `lock_wait_timeout_secs`；`Storage::lock_table/row/gap/insert_intention`
  委托 `LockManager`（表意向锁 IS/IX、记录 S/X、按列 KeyPart 区间的 gap/next-key 锁与
  插入意向锁；键范围锁阻塞区间内的 INSERT/UPDATE 新键并支持 1205/1213 等待图与
  SAVEPOINT checkpoint 回滚，无索引表使用隐式 clustered-index 全表 gap 锁）；
  `ReadViewPool` 按稳定 view id 和快照时间戳管理活跃读视图（每个事务同时固定一致的普通
  SELECT 快照视图与当前读写视图），`State/FastState::gc` 仅保留最新版本及每个活跃视图
  可见的版本并回收其余历史版本，提交/回滚/死锁自动回滚/断连时注销；`SAVEPOINT` 各自
  固定独立 read view，回滚/释放/提交时关闭，避免锁定读或当前读 DML 刷新导致旧版本被 GC
  丢失。`State.uncommitted` 保存每连接当前事务的未提交
  insert/update/delete 快照，供 READ UNCOMMITTED 读在 `scan/scan_at/scan_filtered_at`
  叠加；READ COMMITTED / 锁定读通过 `Txn::rebase_write_snapshot` 刷新读视图并保留本地
  写；RR 的锁定读与事务性 UPDATE/DELETE 以临时/当前读视图执行并保留独立 consistent
  read view，普通 SELECT 始终按原快照可见；范围和等值 DML 在锁/扫描前刷新当前读以包含
  快照后提交的行。非唯一二级索引等值/范围谓词同样获取 gap 锁，SAVEPOINT 回滚恢复锁模式升级前的
  模式。自动提交 DML 的表意向锁/行 probe 不跨越 WAL fsync，保留组提交聚合。
- 认证/授权：握手阶段从 `State.users` 查询用户口令（`root` 口令由启动参数覆盖），
  `Session.user` 进入执行层；`execute` 入口按语句目标库/表校验全局/库/表作用域授权
  （`1044`/`1142`/`1227`），`SHOW DATABASES`/`SHOW TABLES`/`information_schema`
  按当前用户可见库过滤。
- 外键级联/约束在引擎层用 `TableAccess` 完成（父/子表扫描、`all_tables`
  查找引用约束、递归深度保护 32）；涉及外键的表上自动提交 DML 在隐式事务中执行，
  保证级联失败整条语句回滚，显式事务中失败语句回滚暂存变更。

读取 API 分带快照与不带快照两组（`scan_at` / `lookup_unique_at` / `get_row_at` /
`lookup_range_at` / `scan_filtered_at`；不带快照即读最新已提交状态）。

### 事务语义

- `BEGIN`（或 `autocommit=0` 的首条 DML）时记录快照时间戳并注册活跃快照，会话内
  所有读都在该快照上（可重复读近似，看不到之后其他会话提交的行/值）。
- `COMMIT`：先做**首次提交者胜**写-写冲突检测（任何行版本晚于快照 → `ERROR 1213` /
  SQLSTATE 40001），再在最新已提交状态上复检唯一键（1062），为插入行重新分配
  row id，最后以单个 `WalRecord::Txn` 原子落盘/重放，所有操作共享一个提交时间戳。
- `ROLLBACK` 直接丢弃副本并释放快照。
- 事务副本加载表时除了按快照读行，还会复制存储层当前自增计数（`auto_counter`），
  因此删除最高自增 id 后不会在新事务/重启后复用旧 id。
- 自动提交下命中触发器或外键约束/引用的 DML 在隐式事务（`Txn` 路径）中执行，
  保证触发器/级联失败时整条语句回滚；显式事务中失败语句回滚该语句的暂存变更
  （保留事务继续）。
- **GC**：按最老活跃快照裁剪历史（保留 `> min` 的全部版本 + `<= min` 的最新版本，
  墓碑历史可整段回收）；无活跃快照时每 256 次提交顺带清理一次。
- 连接断开 / `COM_RESET_CONNECTION` 时回滚事务并释放快照，避免泄漏的快照阻塞 GC。

### 写路径（`wal` 引擎，多写者组提交）

1. **无专用单 applier 线程**：连接线程并行执行 SQL、持有表/行锁并在调用线程完成
   记录准备。`INSERT` 的 row id 由全局 `AtomicU64` 递增分配；自增列按表在
   `Mutex<HashMap<table, next_auto>>` 分配器中预占（显式值推进下界），`CREATE/DROP/
   TRUNCATE` 及 WAL 应用后与 `State.auto_counter` 取最大值同步，保证已删除高 id
   不复活且并发分配不重复。`Storage::insert_auto` 融合自增分配与插入为一条
   `Insert` 记录/一次往返。
2. **leader 选举批量提交**：任一写线程将准备好的 job（记录、payload、回执）放入
   `CommitQueue`；若当前无 leader，则自己成为 leader。leader 在约 250µs 聚合窗口内
   聚合同批 job（最多 256），对整批做 `State::validate_batch` 校验（唯一键/同批写、
   UpdateChecked 冲突检测；`Txn` 与 `Checkpoint` 在其位置单独顺序计划/提交），
   整批追加日志并**一次 fdatasync**，再按日志顺序应用到 `State` 并批量 ack。
   `fsync` 期间不持有状态锁；若整批校验失败则回退逐条校验/提交，单条坏语句不连累
   同批其他语句。leader 仅在队列为空时退出，角色可在任意连接线程间转移。
3. **并行边界**：表/行锁让不同表/不同行的 SQL 执行与记录准备并行；WAL 追加+fsync
   （保证日志顺序/durability）与有序 MVCC 状态应用仍是全局提交点。单条 `Txn`
   仍是一条原子 `WalRecord::Txn` 记录并共享一个提交时间戳。
4. durability 不变：所有 ack 都发生在 fsync 成功之后；撕裂尾部截断、幂等重放与
   checkpoint 语义不变。

### 读路径

- `WHERE` 等值/范围命中主键或单列唯一键时走索引（`EXPLAIN` 显示 `const`/`range`）。
- 全表扫描：简单谓词在编译期解析列下标（`FastPred`）并下推到存储层
  （`scan_filtered_at`），被过滤掉的行不克隆；`ORDER BY ... LIMIT` 用部分选择
  （top-K）并只投影最终保留的行。
- 无子查询的语句跳过 AST 拷贝；预处理语句只解析一次，`EXECUTE` 在 AST 上绑定参数。

## 并发模型

见 [`docs/concurrency.md`](concurrency.md)：单进程 `RwLock<State>`、多写者 leader
选举组提交、MVCC 快照读、行/表锁与隔离级别、连接上限与背压现状，以及专用
`wal-fast` 引擎的 10k QPS 优化与压测历史。

## 依赖与许可

`Cargo.toml` 声明的第三方 crate 仅白名单三项：

- `rustls` + `rustls-pemfile`（TLS 1.2/1.3，`ring` 后端；未启用 TLS 时不触发）；
- `serde_json`（JSON 函数与 JSON 文档解析）；
- `mlua`（Redis EVAL/EVALSHA/SCRIPT 的 Lua 5.1 运行时，vendored Lua 由系统 `cc` 编译）。

`build.rs` 在编译期用系统 `cc` 编译 `src/signal_helper.c`（仅 POSIX signal 注册 +
标志文件写入），不引入任何 crate，也不包含 Rust `unsafe`。

许可证：MIT（见 `LICENSE`）。


## go-mysql-server 测试集移植与覆盖概况

- **上游来源与 provenance**：vendor 自 `dolthub/go-mysql-server` 固定 commit
  `d483d117d2d7e7624c86f3d21afd2b1657d21221`（Apache-2.0，许可原文
  `tests/go_mysql_server/upstream/LICENSE`）；按原样保留 93 个
  `upstream/enginetest/queries/*.go` 查询源文件与 48 个 `upstream/enginetest/setup/data/*`
  标准表 fixture 数据文件，未改动上游文件。
- **测试框架与比较规则**：`tests/go_mysql_server/extract.py` 将上游 Go 声明转换为
  `inventory.json`（6201 条候选）和 `cases.json`；`fixtures.py`/`profiles.json`
  加载声明级 setup fixture；`runner.py` 使用真实 `mysql-connector-python` 连接
  release 内存实例，严格比较列名/列序、类型化行值（整数/浮点/十进制/字符串/字节/
  NULL/日期时间）、错误码、影响行数/InsertID，仅对文档化非确定性值归一化。
- **当前覆盖统计**：`cargo test --workspace` 共 241 项（根 `yasql` lib 10、`yasql-core` 5、`yasql-exec` 80、`yasql-sql` 15、`yasql-ir` 6、`yasql-storage-api` 15、`yasql-storage-fast` 11、`yasql-storage-memory` 4、`yasql-storage-wal` 17、`yasql-protocol-mysql` 10、`yasql-protocol-redis` 4、main 6、concurrency 7、fuzz 17、wire 30、redis_storage_interface 4）；go-mysql-server 6201 条候选中启用 **3445 条全部通过、0 失败、
  0 unexpected error**，其余 **2756 条**逐条记录在 `tests/go_mysql_server/manifest.tsv`
  （`id<TAB>category<TAB>reason`）；主要边界类别为 result-mismatch 620、
  out-of-scope-feature 610、unsupported-warning-assertions 300、setup-error 191、
  go-unsupported-expr 179、unexpected-error 161、expected-error-not-raised 128、
  unsupported-syntax 115、result-or-error-mismatch 101、upstream-skip 85、
  upstream-write-info-assertion 75、upstream-plan-assertion 58、
  missing-table-or-fixture 28、unmapped-expected-error 22 及按函数名分类的
  unsupported-function:* 等。
- **历史回归门禁**：`tests/go_mysql_server/history_pass.tsv` 保存全部已提交 manifest
  快照与当前基线的累计历史通过 ID（3445 条）；`runner.py --mode gate` 强制历史 ID
  不得进入 manifest、不得被静态 skip 且必须实际通过，否则以 `history-regression`
  失败退出；`tests/go_mysql_server_test.sh 3391` 已接入 CI `test` job。
- **ORM 兼容质量报告**：GORM、XORM 与 go-sql-driver/mysql（Go，上游全量）、SQLAlchemy（Python）、Prisma（Node.js/TypeScript）、Hibernate ORM（Java）、Laravel Eloquent（PHP）七套真实 MySQL 协议套件通过 `--storage memory` 临时实例运行；`reports/orm_runs/*.json` 汇总生成 `reports/orm_compatibility.{json,tsv}` 与 `docs/orm_compatibility.md`（`scripts/generate_orm_report.py --check`），当前七套真实客户端用例 0 失败（GORM 16 条上游非 MySQL/已知方言跳过、go-sql-driver/mysql 6 条上游环境条件跳过逐条列明，合计统计见报告）；`.github/workflows/orm-weekly.yml` 每周日 UTC 03:00 + 手动触发，在 `RUNNER_TEMP` 内安装/克隆/缓存并清理，不占本地持久存储。
- **产品边界**：明确不支持/超出当前产品范围的复制/binlog、分布式、MySQL 8 全部 200+ UCA/
  语言 tailoring collation 权重矩阵（已实现 38 字符集/79 主流 collation 与显式边界，见 `docs/charset.md`）、GIS/空间、全文、向量、事件、Load Data、生成列、表函数、
  时态表等按类别 skip；Go harness 专有断言（plan/write-info/iter 等）单独分类，不做
  静默丢弃或放宽比较。Phase 1/2/3 范围内缺陷已在 yasql 引擎/执行器/类型/DDL/DML/
  优化器/索引/外键/程序对象代码中修复，并在 `src/sql/engine/tests.rs` 与
  `tests/wire_it.rs` 固化回归；所有既有本地门禁与 Docker 卷持久化验证保持全绿。
- **开源交付与迭代**：发布/安全检查脚本与 Linux 发布流程见 `docs/release.md`、
  `SECURITY.md`、`tests/repo_policy_check.sh`；AI 原生迭代闭环见
  `docs/iteration-model.md`、`AGENTS.md`、`scripts/iterate.py`；编译期可选错误采集
  分析见 `src/error_analysis.rs` 与 `docs/error-analysis.md`（`error-analysis` feature，
  默认关闭、无全局状态开销）。

## IR / 安全 JIT 编译层与多协议架构

```
MySQL wire (protocol/conn/query)  ─┐
PostgreSQL wire v3 (server/pg.rs) ─┼─> SQL parser → AST (yasql-ir::ast)
Redis RESP2 (server/redis.rs)     ─┼─> KvCommand::from_args
                                   │
                                   ▼
                    yasql-ir::IrRuntime
                    ├─ compile_sql/fast/kv：按 SQL/命令形状归一化哈希缓存
                    ├─ lower_expr → IrExpr::validate / fold（类型/常量折叠）
                    ├─ CompiledPlan { ops: SqlShape / FastSql / Kv }
                    └─ VM：SqlExecutor / KvStore（存储层后端）
                                   │
                                   ▼
                 Storage（memory / wal / wal-fast）＋ Redis KV 隐藏表
```

- **安全 JIT**：本仓库零 `unsafe`、零新外部依赖，因此 JIT 定义为 IR→内部字节码/可执行计划（`CompiledPlan`/`IrOp`）的即时编译与形状缓存，不生成原生机器码；`mysql` 的 `execute_sql/execute_parsed`、服务器快速路径（经 `IrRuntime::execute_fast` 计划与后端）、PG 与 Redis 命令均先经过 `yasql-ir` 编译/缓存与 VM 分发，不得新增绕过 IR 的协议执行入口。
- **MySQL 快速路径**：`server/query.rs` 的 INSERT/UPDATE/SELECT 文本快速路径通过 `execute_fast` 记录 `PlanKind::SqlFast` 编译计划后调用快速后端；预处理执行与缓存 SELECT/UPDATE 回退统一走 `execute_parsed`（IR VM），不再直接调用 `engine::execute`。
- **IR 编译能力**：`sql_shape()` 把字面量/空白归一化为形状用于缓存；编译器对 AST 表达式执行 `lower_expr`→`IrExpr::validate/fold`（支持 Lit/Col/Bin/Not/Neg 及递归子表达式），并做写操作识别；缓存计划不携带旧 AST，执行时折叠当前 AST，避免形状缓存污染字面量。KV 计划记录 opcode/arity，VM 校验并根据 plan opcode 分发；`SHOW STATUS` 暴露 `Ir_compiled_plans/Ir_cache_hits/Ir_executions/Ir_cached_plans`。
- **Redis 数据模型**：`--redis-port`（默认 0 禁用）经 RESP2/RESP3 解析→`KvCommand`→IR KV VM；Redis 适配器只依赖 `yasql-storage-api` 的通用 `KvStorage` 接口，隐藏表 `yasql.__yasql_kv_v2` 使用二进制键与复合主键 `(ns,k)` 保存可空过期时间与二进制值，`kv_apply` 经 `commit_txn` 提供跨键原子批次、`kv_scan` 提供按行增量游标、`kv_savepoint/kv_restore_savepoint` 提供检查点恢复，随 memory/wal/wal-fast 的 WAL/checkpoint/snapshot 持久化；进程内 `kv_lock` 串行化跨连接 read-modify-write。支持真实 Redis 8.0.0 元数据快照（265 顶层 / 394 命令名，含嵌套子命令/key_specs/文档）和范围内核心命令/子命令（String/Key/Expire/Bitmap/HLL、Hash、List、Set、ZSet、Geo、Stream、`MULTI/EXEC/WATCH`、Pub/Sub、阻塞、过期与 `maxmemory` 淘汰、`CLIENT/COMMAND/INFO/CONFIG/ACL/MEMORY/SLOWLOG/LATENCY` 等）、Lua 5.1 `EVAL`/`EVALSHA`/`SCRIPT`/`FUNCTION`（`mlua` vendored Lua，含 `cjson/bit/cmsgpack/struct` 与 `redis.setresp` 等）；边界、兼容门禁与真实客户端差分见 `docs/redis_compat.md`。
- **PostgreSQL 支持边界**：`--pg-port`（默认 0 禁用）实现 PG v3 Startup、SSLRequest 返回 `N`、空密码/配置密码 cleartext 认证、Simple Query 与基础 Extended Query（Parse/Bind/Describe/Execute/Sync）、RowDescription/DataRow/CommandComplete/ErrorResponse/ReadyForQuery 及基本类型 OID/text 编码；SQL 统一经 parser→IR→VM→Storage。完整 PG 方言/系统目录/SCRAM/prepared 类型推断不在边界内。


## 字符集/collation 统一路径

`yasql-core::charset` 提供 38 字符集静态表/编解码、41 项字符集目录、286 项 collation 元数据与比较 API；`yasql-sql` 在解析/DDL 中强制校验库/表/列字符集与 collation 一致性（1115/1253/1273），`yasql-exec` 统一解析列/表达式字符集元数据（`CHARSET`/`COLLATION`/`CONVERT`/`CAST`/`LENGTH`/`HEX`/`SHOW FULL COLUMNS`/`SHOW TABLE STATUS`），`yasql-storage-api` 与 `yasql-storage-fast` 按 collation/前缀键维护唯一/二级索引并持久化到 WAL/snapshot/checkpoint，MySQL 协议按结果字符集编码列名/值/字段 id；PG/Redis 继续经 IR/存储层运行。

# 测试、门禁与 CI

## 测试清单

`cargo test --workspace` 共 **242** 项（含 next-key/gap 锁、插入意向锁与 ReadViewPool/GC 新增回归；当前按 workspace crate 分布）：

| 测试 | 内容 |
| --- | --- |
| `yasql` lib 单元测试（10） | 存储 conformance/恢复/撕裂尾部/幂等重放/自增、MVCC 快照与 GC、事务提交/冲突、SQL 解析与执行（聚合/JOIN/子查询/函数/类型/DECIMAL/DATE/TIME/BLOB/rows_scanned/日期）、RIGHT/NATURAL/USING JOIN 与相关子查询、视图/触发器/存储过程与函数/用户变量、外键约束与级联、显式索引/优化器/ONLY_FULL_GROUP_BY（覆盖索引、真实 ICP、索引序扫描、JOIN 逐表 EXPLAIN/内表索引嵌套循环、代价选择、LEFT/RIGHT JOIN WHERE 空值拒绝与反连接回归）、SHOW TABLES FROM 与集合运算公共类型/括号分支 LIMIT、数据库目录与用户/GRANT/REVOKE、四种隔离级别（RU 脏读/RC/RR/SERIALIZABLE）、行/表/gap/next-key 锁与插入意向锁、1205 超时、等待图死锁 1213、SAVEPOINT 锁回滚、ReadViewPool 精确版本回收、并发 FOR UPDATE 递增无丢失更新、全局隔离级别 WAL 恢复、绑定参数、协议编解码、`wal-fast` 专用引擎快速路径、MVCC/索引/批量校验、WAL 记录编解码、视图/触发器/存储程序/用户元数据重放、checkpoint 与撕裂尾部恢复、并行 ACK 队列批次屏障/单连接 FIFO、延迟 ACK gate 阻塞语义、零拷贝 visitor 与错误传播、fast-wal 并发一致性等 |
| `src/main.rs`（6） | CLI 参数、配置文件默认值与 CLI 覆盖 |
| `crates/yasql-exec`（81） | Session/事务/MVCC/隔离锁/DDL/DML/查询/表达式/存储层错误与 SQL 执行回归（原 engine 单测迁入） |
| `crates/yasql-sql`（15） | 词法/解析器/AST 语法与类型解析回归（原 parser 测试迁入） |
| `crates/yasql-core`（5） | 字符集/collation 目录、38 字符集矩阵 roundtrip/非法输入、binary 无损、主流 collation 比较/LIKE 核心规则 |
| `crates/yasql-ir`（6） | IR lowering/校验/常量折叠、SQL 形状缓存与错误传播、KV VM 命令与形状缓存、SHA-1 向量、全数据类型 KV 编解码往返 |
| `crates/yasql-protocol-mysql`（10） | MySQL wire 包编解码/握手/类型/错误/握手认证 |
| `crates/yasql-protocol-redis`（4） | RESP2/RESP3 编解码（Map/Set/Bool/Double/Null/Push/PairMap）、Redis 8.0 命令元数据注册表（实时快照 265 顶层 / 394 命令名）、arity/子命令/错误解析、HELLO 2/3、CLIENT/COMMAND/INFO/CONFIG/ACL/MEMORY/SLOWLOG/LATENCY 等框架命令、Lua 转换；数据命令与三引擎行为回归在 `tests/redis_storage_interface_it.rs` 与 `tests/redis_*interop.py` |
| `crates/yasql-storage-api`（15） | Storage trait/MVCC State/索引/唯一键/collation 键/记录编解码/schema 字符集旧记录兼容 |
| `crates/yasql-storage-fast`（11） | FastWal 日志/恢复/状态索引/快照/持久化/并发 ACK 基础测试 |
| `crates/yasql-storage-memory`（4） | Memory 引擎接口与事务/元数据一致性 |
| `crates/yasql-storage-wal`（17） | WAL 引擎恢复/重放/checkpoint/撕裂尾部/外键/索引/数据库权限/隔离/记录兼容 |
| `tests/wire_it.rs`（30） | 手写 std 客户端的协议级集成测试：握手、查询、错误、预处理、`autocommit=0` 回滚、多语句、集合运算/CTE/窗口、视图/触发器/存储过程、RIGHT/NATURAL/USING JOIN 与相关子查询、外键约束/级联/ALTER/元数据、显式索引/优化器/EXPLAIN/ONLY_FULL_GROUP_BY、多库/用户认证/GRANT/REVOKE/SHOW GRANTS、SHOW TABLES FROM、集合运算类型提升与括号分支 ORDER/LIMIT、隔离级别/行锁/超时/死锁/并发 FOR UPDATE 递增、未配置 TLS 时 SSLRequest 拒绝路径、专用 `wal-fast` 引擎快速 INSERT/索引 Top-K/增量 UPDATE、视图/触发器/存储程序/唯一约束/外键级联/显式事务回滚提交，以及 `USE`/`COM_INIT_DB` 切换同名表跨库缓存隔离、并行 ACK worker 并发读写、同一连接流水线请求 FIFO 响应顺序回归等 |
| `tests/redis_storage_interface_it.rs`（4） | Redis 通用存储接口适配、HELLO/CLIENT/RESP3 框架与 Lua 脚本回归（EVAL/EVALSHA/SCRIPT、类型转换/错误、MemoryStorage 后端）；通用 `KvStorage` 的原子批次/游标/savepoint/过期 conformance 在三引擎单测中执行 |
| `tests/concurrency_it.rs`（7） | 并发不变量：唯一键唯一赢家、自增唯一、读一致、并发 UPDATE 无丢失更新（内存 + WAL + `wal-fast`）、WAL 多写者 leader 组提交（4 表并发 160 提交共享 fsync、`wal_batches` 计数、恢复完整）、`wal-fast` 多写者组提交与重放状态一致（6 线程并发自增、8 线程并发 UPDATE、恢复后计数/行数完整） |
| `tests/fuzz_it.rs`（17） | 确定性 fuzz 目标（解析/绑定/二进制参数/协议/WAL 解码等，种子可复现） |

脚本与真实驱动门禁（脚本自行启动/关闭实例，退出码非 0 即失败）。下列 WAL 恢复类脚本
支持 `STORAGE=wal|wal-fast`（默认 `wal`）；CI 除默认通用 `wal` 外，另以
`STORAGE=wal-fast` 运行 schema_objects/recovery/kill9/isolation/foreign_keys/
multidb/shutdown 门禁，确保 10k 门禁采用的专用引擎同样通过真实客户端崩溃恢复与并发校验：

| 脚本 | 验证内容 | 参考结果 |
| --- | --- | --- |
| `tests/recovery_drill.sh 3307` | 3 轮 `kill -9` / 撕裂尾部 / 重启后行数与内容一致 / 幂等重放 | 12/12 |
| `tests/kill9_load.sh 3370` | 并发写入时随机 `kill -9`，重启后已 ack 数据不丢、无重复/损坏 | 7/7 |
| `tests/interop.sh 3306` | 真实 mysql/mariadb 客户端：类型、事务、DDL、新增标量/聚合/压缩函数等 | 26/26 |
| `tests/tls_test.sh 3332` | 自签证书启动 TLS（rustls），`mysql --ssl` 握手（含 cipher 校验）+ `--skip-ssl` 明文仍可用 | 全过 |
| `tests/schema_objects_test.sh 3385` | 真实 mysql-connector 验证视图/触发器/存储过程/函数语义，WAL 下 `kill -9` 重启后视图/触发器/存储程序恢复一致 | 29 + 15 checks |
| `tests/joins_subquery_test.sh 3386` | 真实 mysql-connector 验证 RIGHT/NATURAL/USING JOIN（列合并/别名/限定/错误码）、LEFT/RIGHT JOIN WHERE `IS NULL` 反连接/空值拒绝回归与相关子查询（标量/EXISTS/IN/NOT IN/嵌套/三值逻辑/JOIN ON/DML/预处理） | 41 checks |
| `tests/foreign_keys_test.sh 3387` | 真实 mysql-connector 验证外键 DDL（CREATE/ALTER/内联/复合/唯一列）、四种动作与多级/自引用级联、1451/1452/3730 等错误码、information_schema/SHOW CREATE 元数据；WAL `kill -9` 重启后约束与级联恢复 | 32 + 12 checks |
| `tests/indexes_test.sh 3388` | 真实 mysql-connector 验证 CREATE [UNIQUE] INDEX/DROP INDEX、普通/唯一/复合索引查询与 DML 维护、EXPLAIN 访问类型/命中/估计、覆盖索引 `Using index`、真实 ICP、索引序扫描 `Using index for order by`、JOIN 逐表 EXPLAIN 与内表索引查找、rows_scanned 精确口径、ONLY_FULL_GROUP_BY 默认与关闭、索引相关错误码、预处理查询 | 73 checks |
| `tests/multidb_permissions_test.sh 3389` | 真实 mysql-connector + SQLAlchemy 验证 CREATE/DROP DATABASE（含非空库清理与 IF 规则）、库隔离、`SHOW TABLES FROM/IN db`（列名、库不存在 1049、按库过滤）、information_schema 元数据、CREATE USER/GRANT/REVOKE/SHOW GRANTS、1045/1044/1142/1227/1396 等错误码；WAL `kill -9` 重启后数据库/用户/授权恢复 | 53 + 20 checks |
| `tests/isolation_locks_test.sh 3390` | 真实 mysql-connector 多连接/多线程：四种隔离级别可观察差异（RU 脏读/RC 不可重复读/RR 快照/SERIALIZABLE 阻写）、FOR UPDATE/FOR SHARE、gap/next-key/二级索引/无索引表锁、SAVEPOINT 锁回滚、RR DML 快照与范围当前读、1205 超时、1213/40001 死锁牺牲者回滚、并发 FOR UPDATE 递增与并行不同行更新、全局隔离级别 WAL `kill -9` 重启恢复 | 66 + 2 checks |
| `STORAGE=wal-fast tests/schema_objects_test.sh 3394` 等 | 同一组真实客户端崩溃恢复/并发/约束/权限/优雅关闭门禁在专用 `wal-fast` 引擎上运行（schema_objects 29+15、recovery 12/12、kill9 7/7、isolation 66+2、foreign_keys 32+12、multidb 53+20、shutdown 13/13） | 全过 |
| `tests/fast_wal_cross_db_test.sh 3401` | 真实 mysql-connector：同一连接 `USE a/b` 与握手指定库切换同名表、相同 SQL 文本的读/写隔离（`wal-fast` 与 `wal` 均运行） | 9 checks |
| `docs/protocol/pg_redis_interop.log` | PG/Redis 协议脚本原始输出归档（可复现命令见 docs/protocol/README.md） | PASS |
| `tests/pg_redis_test.sh`（含 PG/Redis 协议验收、通用 KV 存储接口、数据/事务/PubSub/阻塞/Lua/行为门禁与 `MULTI/EXEC` 多键事务三引擎重启回归）与 `tests/charset_test.sh`（mysql-connector 真实客户端字符集/重启持久化验收） | 真实协议脚本：Redis RESP2/RESP3、PG v3 Simple+Extended Query/错误与认证；memory/wal/wal-fast 及 WAL kill -9 后 KV/表数据与事务恢复 | PASS |
| `tests/redis_compat_test.sh` | Redis 8.0 兼容门禁：`tests/redis/commands_8.0_full.json`（真实 Redis 8.0.0 `COMMAND`/`COMMAND DOCS`/`COMMAND LIST`/`ACL CAT` 快照：`COMMAND COUNT=265`、`COMMAND LIST=394`、ACL 21 类别）与 yasql 回复逐项一致（含嵌套子命令、key_specs、flags、文档）；368 条安全命令/子命令可执行探针（无 not-implemented/unknown 回退）；官方测试子集 `tests/redis_official_subset.py`；对真实 `redis-server`（优先 Redis 8.0，回退系统 Redis 7）的 RESP2/RESP3 协议值差分 `tests/redis_differential.py`（覆盖最新审计语义/错误/ACL/FUNCTION/Lua/RESP3）、存储引擎依赖隔离、真实 `redis-cli`（RESP2/RESP3/`--pipe`）与 `redis-benchmark`、三引擎行为/事务/PubSub/阻塞/Lua/`kill -9` 回归，以及 asynq v0.25.1 Go 客户端测试套件 `tests/redis_asynq_test.sh`（根包 123/123（含子测试）通过、`x/rate` 17/17 通过） | PASS |
| `tests/fast_wal_parallel_ack_test.sh 3403` | 真实 mysql-connector 并发读写 + 并行 ACK worker/FIFO/增量 apply、reactor 延迟移交断连锁/读视图清理、CPU 亲和默认与 opt-out、taskset/SCHED_RR 回退路径 | 6+6 checks + fallback |
| `tests/mtr_subset.sh 3340` | 自撰 mtr 形态套件（34 例）+ **官方 MySQL mysql-test 子集**（33 例，diff 官方 `.result`） | 34/34；官方 30/30 通过 + 3 skip（9%） |
| `tests/go_mysql_server_test.sh 3391` | vendor 自 dolthub/go-mysql-server 固定 commit 的 `enginetest/queries` 6201 条候选（真实 mysql-connector 严格比较；结构化 manifest 逐条 skip/xfail 原因；enabled 用例 0 失败） | 3527 enabled 全过，2674 逐条分类 skip/xfail |
| `tests/orm/run_{gorm,xorm,gomysql_driver,sqlalchemy,prisma,hibernate,laravel}.sh` | 七套真实 MySQL 协议客户端门禁：GORM/XORM 上游全量、go-sql-driver/mysql 上游全量（含 TLS/LOAD DATA/存储过程/BIT/时间精度）、SQLAlchemy、Prisma、Hibernate ORM、Laravel Eloquent；全部连接 `--storage memory` 临时实例，依赖/源码/缓存位于临时目录 | 全过，报告见 `docs/orm_compatibility.md` |
| `.github/workflows/orm-weekly.yml` | 每周日 03:00 UTC + 手动触发：在 runner 临时目录准备 Go/Node/Java/PHP/Python 与各 ORM 套件，运行七套门禁、生成/校验 `reports/orm_compatibility.{json,tsv}` 与 `docs/orm_compatibility.md` 并清理全部临时数据（不占本地存储） | 7/7 客户端门禁全过、报告自动刷新 |
| `tests/shutdown_test.sh 3331` | `SHUTDOWN` / SIGTERM 优雅关闭、退出码 0、checkpoint 后重启一致 | 13/13 |
| `tests/daemon_service_test.sh` | `--daemon` 后台分离/PID 文件/重复启动拒绝/MySQL 连接/SIGTERM 清理，以及 `scripts/yasql-service.sh` systemd 用户单元 install/uninstall/dry-run（临时 unit-dir，`--no-start`） | 12 checks |
| `tests/dump_roundtrip.sh 3350 3351` | mysqldump 导出 → 新实例导入 → 逐行比对 | 5/5 |
| `tests/redis_command_probe.py` / `tests/redis_behavior_interop.py` / `tests/redis_data_interop.py` / `tests/redis_tx_pubsub_interop.py` | Redis 8.0 可执行命令探针（368/394 安全命令名）、键空间/RESP3/WATCH/MULTI `SELECT`/驱逐/Lua 只读与沙箱/FUNCTION flags/重名/只读变体防写入/过期选项校验/COMMAND INFO key_specs/GETKEYSANDFLAGS/ACL CAT 21 类别与 selectors/XPENDING idle/XINFO lag/HLL/SORT/SCAN/CLIENT/ACL、`MONITOR`/`SHUTDOWN`/PubSub RESP2 限制及边界数据类型/命令形状、全数据类型/事务/PubSub/阻塞/过期三引擎真实 RESP 回归 | 全过 |
| `tests/load.sh 3360` | 8 写 16 读 × 1000（写者混入 10% UPDATE 共享计数器，专用 `wal-fast` 引擎）：0 错误、无丢失更新、QPS ≥ 10000、p99 ≤ 60ms | PASS（最终 3 次 13405.3 / 14028.2 / 14222.6 QPS，中位 14028.2 ≥13359，p99 1.79–2.47ms，verify ok；同批并行 ACK + CPU 亲和 + `scripts/sched_exec.sh` SCHED_RR/自动回退；原始日志见 `docs/perf/`） |
| `tests/repo_policy_check.sh` | 仓库策略：扫描 `src`/`tests`/`crates` 零 Rust `unsafe`、workspace 各 manifest 外部依赖白名单（内部 path crate 仅限 workspace 且引擎间无互相依赖）、上游 provenance hash 一致、无跟踪 `.pyc`、`COMPATIBILITY.md` 未漂移、发布/许可文档存在 | PASS |
| `.github/workflows/coverage.yml` | 全量覆盖率工作流：instrumented `yasql` + `cargo test --workspace` + gms 3527 条 + PG/Redis/真实 MySQL 客户端 + driver/SQLAlchemy + charset/TLS/daemon/mtr + 全部 WAL/fast-WAL 恢复门禁 + redis 行为/数据/事务 + asynq 客户端合并 LLVM profile 生成 `lcov.info`（系统 redis 8.0.5 与 8.0.0 参考差分版本不一致时不跑 differential）；`main` 推送额外包含 7 套 ORM 套件；发布 `badge` 分支 `coverage.json` 与 `coverage-lcov` artifact；配置 `CODECOV_TOKEN` 时额外上传 Codecov | `scripts/coverage_full.sh` |
| `tests/log_rotation_test.sh 3393` | `--log-file` 内置 JSON 日志滚动：按大小（900B/保留 2 文件）与按时间（1s）轮转、时间戳命名、活动/历史/新活动文件内容与保留数量 | 12/12 |
| `python3 tests/driver_interop.py <port>` | mysql-connector-python：文本 + 预处理二进制协议、错误恢复、BLOB 二进制参数逐字节往返 | 全过 |
| `python3 tests/sqlalchemy_interop.py <port>` | SQLAlchemy：DDL、事务/回滚、反射、DECIMAL/Numeric | 全过 |
| `tests/sqlancer_test.sh [port]` | SQLancer v2.0.0 MySQL provider（`TLP_WHERE`/`PQS`）本地持续差分 fuzz：mise Java 21.0.2、固定 jar/依赖 SHA-256、按轮/种子运行；不作为 GitHub Actions job | PASS（smoke seed1 2083 / seed2 1985 queries，0 anomalies） |

其他：

```bash
cargo bench                             # 协议编解码 / 词法语法 / 引擎 / 存储原语
cargo test --workspace                  # 全部 workspace crate 测试（242 项）
YASQL_FUZZ_ITERS=200000 cargo test --workspace --test fuzz_it   # 放大 fuzz 轮次
cargo llvm-cov --lib --tests            # 覆盖率（需 cargo-llvm-cov）
```

## mysql-test 子集

`tests/mtr_subset.sh` 包含两套门禁，均以真实 MySQL 协议客户端/连接执行：

### 1. 自撰 mtr 形态回归套件（`tests/mtr/`，34 例）

每个 `<name>.test` 是纯 SQL 脚本，`<name>.result` 是期望输出；用真实 `mysql`
客户端 `--batch --force` 执行并 diff（归一化行号等易变输出）。当前 **34 例、
34/34 通过、0 skip**。这是针对 yasql 支持面的自建兼容回归套件（t3/t4 语法、
事务、类型、约束、索引等），与官方子集互补。

### 2. MySQL 官方 mysql-test 子集（`tests/official_mtr/`，33 例）

- **来源**：Ubuntu 包 `mysql-testsuite-8.0`（`8.0.46-0ubuntu0.24.04.6`，对应
  上游 MySQL 8.0.46 `mysql-test/` 树）。`.test` 与官方 `.result` 按原样 vendored
  进仓库（保留上游 `t/`、`r/` 与 `suite/.../t/`、`suite/.../r/` 路径），未修改
  内容；逐文件来源与说明见 `tests/official_mtr/README.md`。
- **筛选**：纯 SQL、单连接、不依赖 binlog/复制/系统表；覆盖主套件 `t/` 与
  `suite/innodb/t`、`suite/engines/funcs/t`。
- **runner**：`tests/mtr_official.py` 解析 mtr 指令（`--echo`、`--error`、
  `--sorted_result`、`--replace_column/result/regex`、`--disable_*_log`、
  `--query_vertical`、`--delimiter` 等），通过 MySQL 协议连接 yasql 逐条执行，
  渲染 mtr 输出并与官方 `.result` 逐行 diff；每个用例前重置全部库表。
- **结果**：**33 个用例：30 通过 / 0 失败 / 3 skip（9.1% ≤ 20%）**。
  `tests/official_mtr/SKIP.txt` 逐条列出 skip 用例与未支持特性理由：
  `REPLACE INTO`/`CHECK TABLE`、`UNIX_TIMESTAMP`/`SET time_zone`、DATETIME
  减法数值格式差异。
- **收尾扩展**：t8 新增两个官方用例 `t/de_limit.test`（`DELETE ... ORDER BY ... LIMIT`，
  顺带补齐该语法）与 `t/ix_drop_error.test`（DROP INDEX 缺失错误 `1091`；runner 修正
  同行为多条语句拆分与 `--error`/错误输出渲染为官方 `ERROR <sqlstate>: <message>` 格式），
  并将 DROP 缺失错误文案对齐官方 `Can't DROP '...'; check that column/key exists`。
- **门禁**：`tests/mtr_subset.sh` 依次运行两套套件；官方子集要求 100% 通过
  （0 失败）、总数 ≥30、skip ≤20%。CI 的 `mysql-test format subset` 步骤执行同一
  脚本。

## go-mysql-server `enginetest/queries` 移植套件

- 来源：`dolthub/go-mysql-server` 固定 commit `d483d117d2d7e7624c86f3d21afd2b1657d21221`，
  Apache-2.0；原始 93 个查询源文件与 48 个 setup fixture 原样 vendor 在
  `tests/go_mysql_server/upstream/`（provenance 与使用见
  `tests/go_mysql_server/README.md`）。
- 抽取库存：`extract.py` 解析得到 **6201 条**候选（script 2006、query 3676、
  write 265、query_error 209、generic_error 46；177 个可转换声明；24 个自定义
  结构/非目标声明与 2 个含函数字面量声明列入库存未转换原因）。
- 真实协议 runner：`runner.py` 通过 `mysql-connector-python` 连接 release 内存
  实例，逐用例重置数据库并按声明 profile 加载上游 setup fixture；严格校验列名/列序、
  行值类型与内容、NULL、BLOB、日期时间、影响行数/InsertID 与错误码（Go error kind
  到 MySQL errno 映射表显式维护）；仅对 SQL 无顶层 ORDER BY 时的结果行做 multiset
  比较、`bool ↔ 0/1`、Go time/Timespan/OkResult 字面量做明确文档化归一化。
- 门禁与清单：`manifest.tsv` 记录 2674 条 skip/xfail（每行 `id<TAB>category<TAB>reason`），
  不在 manifest 的 3527 条 enabled 用例门禁要求 **0 失败**；当前分类主要包括
  `out-of-scope-feature` 610（GIS/JSON/全文/向量/事件/charset-collation 矩阵/
  Load Data/生成列/表函数/时态表）、`unsupported-syntax` 115、`result-mismatch` 620、
  `unexpected-error` 161、`expected-error-not-raised` 128、`setup-error` 191、
  `missing-table-or-fixture` 28、`unsupported-function:*` 按函数名分类、
  `unsupported-warning-assertions` 300、`upstream-plan-assertion` 58、
  `go-unsupported-expr` 179、`upstream-write-info-assertion` 75、
  `upstream-skip` 85、`unmapped-expected-error` 22 等；每条原因保留具体错误/差异/SQL 摘要。
  历史启用回归门禁：`history_pass.tsv` 固定曾通过用例（当前 3527 条），`--mode gate`
  禁止这些 ID 进入 manifest 或被静态 skip，且必须执行并通过，否则报 `history-regression`。
- 同步落地的产品修复：RFC3339/紧凑数字日期解析、BOOLEAN 别名、外键非唯一父索引、
  索引前缀语法、DUAL、`IF/DATE/TIME/STR_TO_DATE/UNIX_TIMESTAMP/FROM_UNIXTIME/
  UTC_TIMESTAMP/GREATEST/LEAST/LOCATE/INSTR/INSERT/TRUNCATE/HEX/OCT/SIGN/
  MAKE_SET/EXPORT_SET/FROM_BASE64/TO_BASE64/ANY_VALUE` 等函数与数值/窗口列类型推断；
  新增 lib 单测 `go_mysql_server_compat_fixes` 与 wire 单测
  `go_mysql_server_compat_fixes_over_the_wire`。
- 运行命令：`tests/go_mysql_server_test.sh 3391`（gate）；全量 baseline 报告可用
  `python3 tests/go_mysql_server/runner.py <port> --mode baseline --report ...`；
  CI `test` job 已接入 gate。

## ORM 兼容质量报告

- 报告入口：`docs/orm_compatibility.md`；机器可读：`reports/orm_compatibility.json` / `.tsv`；原始结果：`reports/orm_runs/*.json`。
- 覆盖 Go/GORM、Go/XORM 与 go-sql-driver/mysql（均上游 `go test -count=1 ./...` 真实 MySQL 路径）、Python/SQLAlchemy、Node.js/TypeScript/Prisma、Java/Hibernate ORM、PHP/Laravel Eloquent；均通过真实 MySQL 协议连接 `--storage memory` 临时实例执行。
- 生成/校验：`python3 scripts/generate_orm_report.py` / `python3 scripts/generate_orm_report.py --check`；校验要求七个客户端套件齐全、计数一致、失败数为 0、输出无漂移。
- 复现：`cargo build --release` 后依次运行 `bash tests/orm/run_{gorm,xorm,sqlalchemy,prisma,hibernate,laravel}.sh`；每个脚本只使用临时目录并在退出时清理。
- 跳过策略：GORM 仅允许上游自身方言/已知 MySQL 唯一键匹配限制的显式测试跳过（16 条，报告逐条列明，非 yasql skip）；go-sql-driver/mysql 仅允许上游环境条件跳过（MariaDB PARSEC 插件、外部 zstd DSN、performance_schema 连接属性、fuzz 无效 DSN seed，共 6 条，逐条列明）；其它五套套件 0 跳过，发现任何 yasql 不兼容问题均修产品代码并补回归，不允许隐藏失败。

## CI

`.github/workflows/ci.yml` 两个 job（另有 `.github/workflows/release.yml` 在 `v*` tag 上构建 Linux 发布资产与 GHCR Linux amd64 镜像；`.github/workflows/orm-weekly.yml` 每周定时在临时 runner 目录运行七套真实客户端兼容门禁并刷新 `docs/orm_compatibility.md` / `reports/orm_compatibility.{json,tsv}`，不保留本地数据）：

- `test`：`cargo build --release`、`cargo test`、Clippy（阻断门禁：
  `cargo clippy --all-targets -- -D warnings`）、`tests/repo_policy_check.sh`、`log_rotation_test.sh`、`recovery_drill.sh`、
  `kill9_load.sh`、`interop.sh`、`tls_test.sh`、`mtr_subset.sh`（自撰 + 官方 mysql-test 子集）、
  `schema_objects_test.sh`、`joins_subquery_test.sh`、`foreign_keys_test.sh`、`indexes_test.sh`、`multidb_permissions_test.sh`、`isolation_locks_test.sh`、`go_mysql_server_test.sh`、`shutdown_test.sh`、`dump_roundtrip.sh`、`load.sh`，以及真实驱动
  `driver_interop.py` + `sqlalchemy_interop.py`；另以 `STORAGE=wal-fast` 复跑
  schema_objects/recovery/kill9/isolation/foreign_keys/multidb/shutdown 门禁；
- `docker`：`docker build` → 带卷 `docker run` → kill/重启验证卷持久化。

`test` job 另外运行编译期 `error-analysis` feature 的
`cargo test --locked --features error-analysis` 与对应 clippy 检查（默认构建仍为零采集）；
相关行为见 [`error-analysis.md`](error-analysis.md)。

辅助迭代入口见 [`iteration-model.md`](iteration-model.md) 与 `AGENTS.md`：
`python3 scripts/iterate.py triage` 分诊、`cases` 定向真实协议评测、`verify` 快速验证、
`gate` 全量门禁；`scripts/generate_compat.py --check` 由策略检查调用。

本机不启动 Docker 容器，Docker 验证由 GitHub Actions 首次运行时产出。

## 失败排查

- 脚本失败时会自行输出失败断言与差异；端口被占用时先 `pkill -x yasql`。
- `SHUTDOWN` / SIGTERM 关闭后检查数据目录：`snapshot.dat` 存在且 `wal.log` 为空
  （checkpoint 成功）。
- 恢复演练失败时保留 `--data-dir` 现场可手动重启重放 WAL 复查。


## 原 143 项测试保留与断言迁移说明（t8 验收）

新目标开始前（旧里程碑 HEAD `d856145`）的 **143 项测试用例全部保留**（测试函数名与
覆盖点均在当前 `cargo test` 的 242 项中，未删除、未改名；新增 36 项）。仅因补齐
此前"未支持/限制"能力而按 MySQL 语义更新了以下断言，并在对应里程碑的 CHANGELOG
与新增回归中重复覆盖：

- **相关子查询 / JOIN**：原先断言 `ERROR 1235` 或静态展开的子查询改用外层作用域
  求值（结果一致并新增 `1242`/`1242`/三值逻辑断言）；`RIGHT`/`NATURAL`/`USING`
  JOIN 从拒绝/旧语义改为真实外连接与列合并；`SELECT t.col` 输出列名按 MySQL
  规则改为不带限定符（同步更新自撰 mtr `.result`）。
- **事务/锁**：`SELECT ... FOR UPDATE/SHARE/LOCK IN SHARE MODE` 从"解析忽略"改为
  真实表意向锁+行锁与当前读；`@@transaction_isolation`/`SHOW VARIABLES` 从固定
  `REPEATABLE-READ` 改为会话/全局可设置值；`mvcc_snapshot_isolation_and_conflict`
  中显式事务 stale UPDATE 的断言按行锁当前读更新（持锁重读最新行并成功提交），
  唯一键 `1062` 冲突、快照读、提交冲突与恢复不变量仍由其余断言/测试覆盖。
- **默认 SQL 模式**：`ONLY_FULL_GROUP_BY` 默认开启，原宽松分组查询断言改为在
  `SET sql_mode=''` 下验证并新增默认模式 `1055` 断言；`rows_scanned` 断言改为
  统一后的"检查行数"口径（全表过滤=检查行数，索引路径=匹配行数）。
- **多库/权限与元数据**：显式数据库目录要求先 `CREATE DATABASE`/`USE`（未知库
  `1049`），`SHOW DATABASES`/`information_schema.schemata` 包含 `information_schema`；
  握手接入用户目录认证；原先断言为空的 `information_schema.views/triggers/
  routines/referential_constraints/table_constraints/statistics` 改为真实填充内容。
- **官方 mtr 子集**：旧 31 例保留并随能力补齐解除 3 个 skip（`long_tmpdir`、
  `innodb_bug41904`、`innodb_bug52199`）；t8 再新增 `de_limit`、`ix_drop_error`
  两个官方用例，共 33 例（30 通过 / 3 skip，9.1%），skip 理由继续在
  `tests/official_mtr/SKIP.txt` 列明。
- **审计复核修正（第二轮）**：
  * `SHOW TABLES FROM/IN db` 按目标库过滤并校验库存在/权限，新增引擎测试
    `set_operations_types_and_show_tables_from`、wire 测试
    `set_operation_types_and_show_tables_from_over_the_wire` 与多库真实客户端检查；
  * 集合运算先按跨分支公共类型归并再转换/去重（`1 UNION 1.0`、`1 UNION '1'` 各 1 行），
    括号分支保留自身 `ORDER BY`/`LIMIT`（`(SELECT ... LIMIT 0) UNION ...` 等）并加入
    引擎/wire 用例；
  * 优化器补充覆盖索引、索引序扫描、真实索引条件下推、表行数/选择率基础代价模型、
    JOIN 内表索引嵌套循环与逐表 EXPLAIN；旧 `EXPLAIN` 断言按真实语义迁移：非覆盖
    `SELECT *` 不再错误报告 `Using index`、已被索引查找消费的谓词不再虚报
    `Using index condition`，真实残余索引谓词/覆盖投影/索引序/连接路径分别断言
    （`tests/indexes_interop.py` 73 checks、自撰 mtr `explain_index` 与引擎测试）；
  * 外连接 WHERE 下推只允许全部为 INNER JOIN 时下推到单表扫描/索引；LEFT/RIGHT JOIN 保留空值扩展后再应用最终 WHERE，防止 `IS NULL` 反连接被提前过滤掉；新增引擎回归 `outer_join_where_null_rejection_and_antijoin` 与 `joins_interop.py` 5 项真实客户端检查；
  * `rows_scanned` 新增 ICP 索引下推检查（命中 25/过滤后 0 行均计数 25）与索引序扫描（100 条）；
  * WAL 写路径删除专用单 applier 线程，改为多写者执行/准备 + 任意写线程 leader
    选举组提交（`CommitQueue` + Condvar，约 250µs 聚合、一次 fsync、有序校验/应用），
    新增 `wal_batches` 指标与 `wal_multi_writer_parallel_commit_batches_fsyncs`
    并发持久性用例；单条 `Txn` 原子记录/fsync ack/崩溃恢复/幂等重放不变量保持不变。

上述迁移未弱化任何原有安全/持久性/协议断言（WAL fsync、kill -9、唯一键、并发
不变量、TLS、协议编码等测试均保持原断言并通过）。

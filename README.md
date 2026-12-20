# yasql 1.0.0

[English](README.en.md) | 中文

[![CI](https://github.com/holihur/yasql/actions/workflows/ci.yml/badge.svg)](https://github.com/holihur/yasql/actions/workflows/ci.yml)
[![coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fholihur%2Fyasql%2Fbadge%2Fcoverage.json&v=2)](https://github.com/holihur/yasql/actions/workflows/coverage.yml)

[自托管覆盖率数据](https://github.com/holihur/yasql/blob/badge/index.md) · [coverage 工作流](https://github.com/holihur/yasql/actions/workflows/coverage.yml)

单机 **MySQL 协议兼容服务端**：核心（存储引擎、WAL、MVCC、索引、SQL 解析与执行、
MySQL 协议、SHA-1）全部自研，第三方 crate 仅白名单中的 `rustls`、
`rustls-pemfile`（TLS）、`serde_json`（JSON 函数）与 `mlua`（Redis Lua 5.1 脚本）；**Rust 代码无 `unsafe`**
（信号处理由 `build.rs` 编译链接的极小 C 桩写入标志文件实现）。`mysql` /
`mariadb` 客户端及 MySQL 驱动可以像连真 MySQL 一样连上来执行 SQL。

> 定位：单机 MySQL 协议兼容 SQL 服务，适合本地开发、CI/测试库、嵌入式场景与
> 协议/引擎实验；不是完整 MySQL 替代品，不支持复制/binlog/分布式/完整
> charset-collation 矩阵等（见 [COMPATIBILITY.md](COMPATIBILITY.md)）。
> 当前发布物仅提供 **Linux** 版本（GitHub Release Linux 二进制与 GHCR Linux
> amd64 镜像）；默认 root 空密码仅用于本地开发，共享部署请设置密码并启用 TLS，
> 见 [SECURITY.md](SECURITY.md)。

```
$ cargo build --release
$ ./target/release/yasql
yasql 8.0.0-yasql listening on 127.0.0.1:3306
  user: root   password: <empty>

$ mysql -h 127.0.0.1 -P 3306 -u root -e "CREATE TABLE t(id INT, name VARCHAR(32)); \
    INSERT INTO t VALUES (1,'a'),(2,'b'); SELECT * FROM t ORDER BY id;"
id	name
1	a
2	b
```

## 快速开始

### 一键安装（Linux x86_64）

无需 clone 或编译，直接下载 GitHub Release、校验 SHA256 并安装：

```bash
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh
```

指定版本或安装目录（默认 root/可写时安装到 `/usr/local/bin`，否则 `~/.local/bin`）：

```bash
# 指定版本
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh -s -- --version v1.0.0

# 指定安装目录
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | YASQL_INSTALL_DIR="$HOME/.local/bin" sh

# 或直接运行仓库内脚本
YASQL_VERSION=v1.0.0 YASQL_INSTALL_DIR="$HOME/.local/bin" ./scripts/install.sh
```

脚本仅支持 Linux x86_64，自动检测 `curl`/`wget`、下载 release tarball 与
`SHA256SUMS`、校验后以原子替换安装，并运行 `yasql --version` 验证。若安装目录
不在 `PATH` 中会给出 `export PATH=...` 提示；可用 `YASQL_VERSION`、
`YASQL_INSTALL_DIR`、`YASQL_REPO`、`YASQL_BASE_URL`（镜像）覆盖默认行为。

### 守护进程与系统服务

```bash
# 后台守护进程（等待监听端口就绪后父进程返回；PID 文件默认 data-dir/yasql.pid 或 /tmp/yasql-<port>.pid）
./target/release/yasql --daemon --storage wal --data-dir ./data \
  --log-file ./yasql.log --pid-file ./yasql.pid

# 安装为 systemd 系统服务（root）/ 用户服务（非 root 自动 user scope）
sudo ./scripts/yasql-service.sh install --bin /usr/local/bin/yasql --redis-port 6379
sudo ./scripts/yasql-service.sh status
sudo ./scripts/yasql-service.sh uninstall        # 默认保留数据目录；--purge 才删除
```

系统服务脚本支持 `install` / `uninstall` / `start` / `stop` / `restart` / `status`，
可使用 `--scope system|user`、`--config FILE`、`--run-user USER`、`--data-dir DIR`
等参数；详细说明见 [`docs/operations.md`](docs/operations.md#守护进程与系统服务)。

### 从源码构建

```bash
cargo build --release
./target/release/yasql                      # 默认 127.0.0.1:3306、root、空密码、memory 引擎
./target/release/yasql --storage wal --data-dir ./data   # 崩溃安全持久化（通用）
./target/release/yasql --storage wal-fast --data-dir ./data # 专用高吞吐 WAL 引擎
./target/release/yasql --port 3307 --user alice --password s3cret

# TLS
./target/release/yasql --tls-cert server.crt --tls-key server.key
```

常用选项：`--storage memory|wal|wal-fast`、`--data-dir PATH`、`--tls-cert/--tls-key`、
`--config FILE`、`--log-level`、`--log-file PATH`（JSON 日志文件，支持按
`--log-max-size` 大小与 `--log-rotate-secs` 时间滚动、`--log-keep-files` 保留历史）、
`--slow-query-ms`、`--max-connections`。
完整选项、配置文件、日志、备份、Docker 部署与性能基线见
[`docs/operations.md`](docs/operations.md)。错误收集/分析是**编译期配置**：
默认关闭；需要时用 `cargo build --release --features error-analysis` 构建，详见
[`docs/error-analysis.md`](docs/error-analysis.md)。

## 特性概览

- **崩溃安全持久化**：`wal` 引擎追加 WAL（帧头 + CRC32）并在 ack 前 `fdatasync`，
  组提交合并 fsync；`kill -9` 后重放恢复、撕裂尾部自动截断、重放幂等；
  `memory` 引擎为易失实现。两套引擎共用同一 conformance 测试。
- **事务、隔离级别与锁**：`BEGIN`/`COMMIT`/`ROLLBACK`；行与唯一/范围索引按提交时间戳
  多版本；`SET SESSION/GLOBAL TRANSACTION ISOLATION LEVEL` 与 `@@transaction_isolation`
  支持 `READ UNCOMMITTED`（未提交脏读 overlay）/`READ COMMITTED`（逐语句刷新读视图）/
  `REPEATABLE READ`（默认快照）/`SERIALIZABLE`（表共享锁阻止幻读）；`SELECT ... FOR UPDATE`/
  `FOR SHARE` 与 DML 使用表意向锁+行锁（当前读、等待/提交时释放），`innodb_lock_wait_timeout`
  超时返回 `1205`，等待图死锁检测回滚牺牲者返回 `1213`/40001；提交仍以单条 `Txn` 记录
  经组提交 fsync 原子落盘，旧版本按最老活跃快照 GC。
- **SQL**：手写 lexer/parser/executor；聚合 + `GROUP BY`/`HAVING`、`DISTINCT`、
  `CASE`/`CAST`、字符串/数值/日期函数、`INNER/LEFT/RIGHT/NATURAL/USING JOIN`、
  非相关与相关（标量/`EXISTS`/`IN`/`NOT IN`）子查询、`UNION`/`INTERSECT`/`EXCEPT`（含 ALL）、`WITH [RECURSIVE]` CTE、
  窗口函数（`ROW_NUMBER`/`RANK`/`DENSE_RANK`/`LEAD`/`LAG`/`FIRST_VALUE`/
  `LAST_VALUE`/`NTH_VALUE` 与窗口聚合，`ROWS`/`RANGE` 帧）、真正的
  `DECIMAL`/`DATE`/`DATETIME`/`TIME` 类型；集合运算做跨分支公共类型归并后再去重
  （数值/小数/字符串提升）并保留括号分支自己的 `ORDER BY`/`LIMIT`；`SHOW TABLES
  [FULL] [FROM|IN db]` 按目标库过滤元数据与权限。
- **约束与索引**：`PRIMARY KEY`/`UNIQUE`（含复合、NULL 不冲突）1062、`NOT NULL` 1048、
  自增列融合分配；`CREATE [UNIQUE] INDEX`/`DROP INDEX`（普通/唯一/复合索引，持久化到
  schema/WAL/快照），主键/唯一键哈希等值 + 有序范围索引 + 二级复合有序索引；基于表行
  数与选择率估计的基础代价优化器选择 `const`/`ref`/`range`/`index`/`ALL` 访问路径；
  支持真实覆盖索引（投影/谓词/排序列均在声明索引列内，无整行回表）、索引键序扫描
  消除排序（`Using index for order by`）、索引条件下推（残余谓词仅引用索引列时在
  回表前过滤，`Using index condition`）与 JOIN 内表等值索引嵌套循环（`ref`/`eq_ref`）；
  `EXPLAIN` 对 JOIN 逐表输出实际访问类型/命中索引/扫描估计/Extra，`SHOW INDEX`/
  `information_schema.statistics` 可见；`rows_scanned` 口径：唯一等值 1、索引等值/范围
  按匹配/检查行数、全表扫描按检查行数；`ONLY_FULL_GROUP_BY` 默认开启（非分组列 `1055`，
  `SET sql_mode` 可关闭，主键函数依赖放行）。
- **协议与客户端**：Handshake v10、`mysql_native_password`、文本/二进制结果集、
  多语句、预处理语句 AST 级参数绑定（`sql/bind.rs`）、rustls TLS 1.2/1.3、
  多库隔离（`db.table`）与 `information_schema` 只读视图。
- **类型**：`DECIMAL`（i128 定点）、`DATE/DATETIME/TIME`、`BLOB/BINARY/VARBINARY`
  （`Value::Bytes` 原始字节保真、UTF-8 无效字节不损坏；支持 `0x...`/`X'...'` 字面量）。
- **多库与权限**：显式数据库目录 `CREATE/DROP DATABASE [IF NOT EXISTS|IF EXISTS]`（`1007`/`1008`、`USE` 未知库 `1049`、非空库 DROP 级联清理表/视图/触发器/存储程序、`SHOW DATABASES`/`information_schema.schemata/tables/columns` 按库与权限过滤）；用户与授权 `CREATE USER/DROP USER`（`IDENTIFIED BY`）、`GRANT/REVOKE`（`*.*`/`db.*`/`db.table` 作用域、`SELECT/INSERT/UPDATE/DELETE/CREATE/DROP/ALTER/INDEX/REFERENCES/...` 与 `ALL`、`WITH GRANT OPTION`）、`SHOW GRANTS [FOR user]`；认证失败 `1045`、库权限 `1044`、表级 `1142`、用户/授权管理 `1227`/`1396`/`1141`；数据库/用户/授权目录随 WAL/快照持久化。
- **外键**：`CREATE TABLE` 表级/列级 `FOREIGN KEY ... REFERENCES`（`CONSTRAINT` 命名、复合键、省略引用列默认父表主键）与 `ALTER TABLE ADD/DROP FOREIGN KEY`；`ON DELETE/UPDATE` 支持 `CASCADE`/`RESTRICT`/`NO ACTION`/`SET NULL`（含多级级联、自引用、非主键唯一列）；DML 约束错误码 `1451`/`1452`，删父表 `3730`、截断被引用表 `1701`；`SHOW CREATE TABLE` 与 `information_schema.referential_constraints/table_constraints/key_column_usage/columns` 元数据；随 WAL/快照持久化。
- **SQL 对象**：视图（`CREATE [OR REPLACE] VIEW` / `DROP VIEW` / `SHOW CREATE VIEW`，嵌套视图、列别名、`SHOW FULL TABLES` 标 `VIEW`、`information_schema.views`）；触发器（`BEFORE/AFTER INSERT/UPDATE/DELETE FOR EACH ROW`，`OLD/NEW`、`SET NEW`、多触发器按创建顺序、错误回滚语句/隐式事务、`information_schema.triggers`）；存储过程/函数（`CREATE/DROP PROCEDURE/FUNCTION`、`CALL`、`IN/OUT/INOUT`、`BEGIN...END`/`DECLARE`/`SET`/`IF`/`WHILE`/`LEAVE`/`ITERATE`/`RETURN`、`SELECT ... INTO`、`information_schema.routines`）；用户变量 `SET @v = ...` / `SELECT @v`。
- **SQL 兼容补充**：多表 `DROP TABLE a, b`、`ANALYZE/CHECK/OPTIMIZE/REPAIR TABLE`、`SELECT ... FOR UPDATE [NOWAIT|SKIP LOCKED]`（行锁/意图锁，NOWAIT/SKIP LOCKED 解析忽略）、`SLEEP()`、mysqldump 版本化注释（顶层整体 `/*M!...*/` 在内部可解析时执行，否则忽略；`/*!NNNNN ...*/` 在版本 ≤ 80000 时展开执行内容）。
- **运维面**：`--config` 配置文件、stderr JSON 日志（`query_error`/`slow_query`）、
  连接上限（ERROR 1040）、`SHUTDOWN`/`SIGTERM`/`SIGINT`/`SIGHUP` 优雅关闭
  （checkpoint 后退出码 0）、`mysqldump` 导出导入 round-trip。
- **并发与压测**：通用 `wal` 多写者 leader 选举组提交（无专用单 applier 线程；专用 `wal-fast` 使用提交 applier 线程 + deferred ack；连接线程并行执行
  与准备，按表自增分配器锁/全局 row-id 原子分配，选中 leader 在 ~250µs 聚合窗口内
  批校验并一次 fsync，再按日志顺序应用；仅 WAL append+fsync 与有序状态应用为串行点）、
  行/表锁管理器（表意向锁+行共享/排他锁、等待超时 1205、死锁检测 1213、自动提交
  行锁 probe 不阻塞组提交）、全表扫描谓词下推（`FastPred` + `scan_filtered_at`）、
  `ORDER BY ... LIMIT` top-K 与索引序扫描。8 写 16 读 × 1000（写者混入 10% 并发
  UPDATE 共享计数器，结束校验无丢失更新；专用 `wal-fast` 引擎，本机 2 vCPU，
  loadgen 为热点读谓词 `w` 建二级索引）实测 **~12.8–13.8k QPS、p99 ~1.89–2.23ms、0 错误**（最终连续 3 次中位 13645.8，较基线 +22.6%；含同批并行 ACK、CPU 亲和/RT 调度，无权限自动回退）；
  门禁 `tests/load.sh` 要求 QPS ≥ 10000、p99 ≤ 60ms 且 `verify updates=800 counter=800 ok`。
  通用 `wal` 引擎仍提供原有通用语义，其基线约 ~2100–2250 QPS、p99 ~28–34ms（见 concurrency.md）。

## 文档

| 文档 | 内容 |
| --- | --- |
| [`docs/charset.md`](docs/charset.md) | 字符集/collation 支持矩阵：已实现/未实现项、静态表来源、测试与边界 |
| [`docs/sqlancer.md`](docs/sqlancer.md) | SQLancer v2.0.0 本地持续差分测试：mise Java 工具链、固定依赖校验、运行参数与回归修复记录 |
| [`docs/architecture.md`](docs/architecture.md) | 组件与代码结构、workspace 子 crate 依赖图与 feature 默认值、存储引擎、WAL/快照格式、持久性保证、MVCC 设计、读写路径 |
| [`docs/sql.md`](docs/sql.md) | SQL 支持矩阵、列类型、表达式/函数、系统变量、事务语义、不支持项与已知行为 |
| [`docs/protocol.md`](docs/protocol.md) | 协议支持矩阵、认证、TLS、预处理参数绑定、多库与 `information_schema`、错误码 |
| [`docs/operations.md`](docs/operations.md) | CLI 选项、配置文件、日志、优雅关闭/信号、备份恢复、Docker 部署、压测基线 |
| [`docs/concurrency.md`](docs/concurrency.md) | 并发模型、组提交/MVCC、专用 `wal-fast` 引擎 10k QPS 优化、压测历史与后续路线 |
| [`docs/testing.md`](docs/testing.md) | 242 项测试清单、门禁脚本（含 TLS、视图/触发器/存储程序、JOIN/子查询、外键、索引/优化器、多库/权限、隔离/锁/死锁 WAL 重启、Docker 卷持久化）、自撰 mtr 套件、官方 mysql-test 子集与 go-mysql-server 移植套件、CI |
| [`docs/orm_compatibility.md`](docs/orm_compatibility.md) | 主流语言 ORM 与 MySQL 驱动真实客户端兼容质量报告（GORM/XORM/go-sql-driver/mysql/SQLAlchemy/Prisma/Hibernate/Laravel，机器可读 `reports/orm_compatibility.{json,tsv}`，每周 CI 更新） |
| [`COMPATIBILITY.md`](COMPATIBILITY.md) | 自动生成的兼容性矩阵、覆盖统计与明确产品边界 |
| [`docs/security.md`](docs/security.md) / [`SECURITY.md`](SECURITY.md) | 威胁模型、默认安全行为、部署加固与漏洞私密报告流程 |
| [`docs/release.md`](docs/release.md) | 版本策略、Linux 发布资产/校验和/SBOM、GHCR 镜像与升级回滚流程 |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) / [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) | 本地开发、门禁约束、go-mysql-server 覆盖维护与协作规范 |
| [`docs/iteration-model.md`](docs/iteration-model.md) / [`AGENTS.md`](AGENTS.md) | AI 原生四层迭代模型、定向评测 `scripts/iterate.py` 与 AI agent 硬契约 |
| [`docs/error-analysis.md`](docs/error-analysis.md) | 编译期 `error-analysis` Cargo feature：错误采集范围、分析分类、`SHOW STATUS`/日志/库 API 与隐私边界 |
| [`NOTICE`](NOTICE) / [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md) | 上游测试文件 Apache-2.0 归属与 Rust 第三方依赖许可说明 |
| [`CHANGELOG.md`](CHANGELOG.md) | 版本变更记录 |

## IR 与多协议入口

`crates/yasql-ir` 提供协议无关 IR、IR→字节码/可执行计划的安全 JIT 编译缓存（零 `unsafe`、Lua 仅 `mlua` 白名单依赖）与 VM；`crates/yasql-sql` 提供 lexer/parser/AST，`crates/yasql-exec` 提供 Session/事务/执行器，`crates/yasql-protocol-{mysql,pg,redis}` 提供独立协议适配，`crates/yasql-error-analysis` 管理编译期错误分析。MySQL、PostgreSQL（`--pg-port`，默认 0=禁用）和 Redis（`--redis-port`，默认 0=禁用）统一经 IR 分发，由现有存储层处理数据与持久化；每个 server 实例持有独立 `IrRuntime`（计划缓存/指标/KV 锁）与有界 FIFO 淘汰。Redis 8.0 standalone 兼容经 `yasql-storage-api` 通用 KV 接口在 `memory`/`wal`/`wal-fast` 上提供 RESP2/RESP3、核心数据类型、事务/PubSub/阻塞/过期淘汰与 Lua 5.1/`FUNCTION`，完整范围、门禁与已知边界见 [`docs/redis_compat.md`](docs/redis_compat.md)。详见 [`docs/architecture.md`](docs/architecture.md) 与 [`docs/operations.md`](docs/operations.md)。

## 存储层 Workspace 结构

存储层已拆分为独立 workspace 子 crate：`crates/yasql-core`（公共类型）、
`crates/yasql-storage-api`（`Storage` trait、schema/index/key/校验/锁、共享 MVCC `State`、
通用 WAL 记录编解码与 conformance）、`crates/yasql-storage-memory`（`memory`）、
`crates/yasql-storage-wal`（`wal`）与 `crates/yasql-storage-fast`（`wal-fast` + `fast_state`）。
三个引擎 crate 只依赖 `yasql-core` + `yasql-storage-api`，彼此无依赖；根 `yasql` crate 通过
默认 feature `storage-memory`、`storage-wal`、`storage-fast-wal` 组装并用 `StorageKind`
分发，CLI `--storage memory|wal|wal-fast` 与持久性/ACK 语义保持不变。详见
[`docs/architecture.md`](docs/architecture.md)。

## 状态与限制

部署形态与能力边界：单机进程，适用于本地开发、CI 测试库与协议/引擎实验。
专用 `wal-fast` 引擎在 8 写 16 读 × 1000（含 10% 并发 UPDATE，2 vCPU）下实测约
10.3–11.4k QPS；第二轮增量优化（WAL 物理预分配、查询/结果快路径、同批并行 ACK、CPU 亲和/RT 调度）达到 **~12.8–13.8k QPS、p99 ~1.89–2.23ms**；通用 `wal` 引擎基线约 2100–2250 QPS、p99 ~28–34ms。
未实现复制/binlog/GTID、分布式事务与集群。

- 多写者并行执行/准备与行表锁按行/表隔离冲突，WAL append+fsync 与有序 MVCC 状态应用仍是全局提交点（崩溃安全与单条 `Txn` 原子要求）；已实现 next-key/gap 锁、插入意向锁与 MVCC read view 池（按活跃视图集合精确回收版本、提交/回滚/断连清理视图、SAVEPOINT 回滚锁）；覆盖主键/唯一索引/普通二级索引列上的范围与等值谓词，无索引表使用隐式 clustered-index 全表 gap 锁；复杂/不可解析谓词保守锁定相关索引全范围。
- 索引支持等值/范围/左前缀复合查询、覆盖索引（仅限显式索引声明的列，不含 InnoDB 隐式附带主键列）、索引序扫描、索引条件下推与 JOIN 内表索引嵌套循环；无索引合并/直方图/连接顺序重排；结果集一次性在内存构包。
- `mysql-test` 门禁含两套：自撰 mtr 形态回归套件（`tests/mtr/`，34 例）与从
  MySQL 8.0.46 `mysql-test` 套件 vendored 的官方子集（`tests/official_mtr/`，
  33 例：30 通过、3 skip 9.1% 并逐条给出理由，diff 官方 `.result`）；见
  [`docs/testing.md`](docs/testing.md#mysql-test-子集)。
- 专用 `wal-fast` 引擎的结构性优化（二级索引 Top-K、增量更新、批量 WAL 组提交、
  快速路径与元数据缓存）及后续路线见 [`docs/concurrency.md`](docs/concurrency.md)。
- 完整方言与协议边界见 [`docs/sql.md`](docs/sql.md#不支持项明确边界) 与
  [`docs/protocol.md`](docs/protocol.md)。

## 测试

```bash
cargo test --workspace               # 242 项单元/集成/并发/协议/fuzz 测试（workspace 全 crate）
tests/recovery_drill.sh 3307         # WAL 崩溃恢复演练（3 轮，12/12）
tests/kill9_load.sh 3370             # 并发 kill -9 持久性（7/7）
tests/interop.sh 3306                # 真实 mysql/mariadb 客户端（23/23）
tests/mtr_subset.sh 3340             # 自撰 34 例 + 官方 mysql-test 子集 33 例
tests/go_mysql_server_test.sh 3391   # go-mysql-server enginetest/queries 真实协议门禁
tests/shutdown_test.sh 3331          # 优雅关闭（13/13）
tests/tls_test.sh 3332               # TLS 握手（mysql 客户端 + rustls）
tests/schema_objects_test.sh 3385    # 视图/触发器/存储程序 + WAL kill -9 重启
tests/joins_subquery_test.sh 3386    # RIGHT/NATURAL/USING JOIN + 相关子查询真实客户端
tests/foreign_keys_test.sh 3387      # 外键 DDL/级联/错误码 + WAL kill -9 重启
tests/indexes_test.sh 3388           # 索引/优化器/EXPLAIN/rows_scanned/ONLY_FULL_GROUP_BY
tests/multidb_permissions_test.sh 3389  # 多库目录/用户/权限 + WAL kill -9 重启
tests/isolation_locks_test.sh 3390   # 隔离级别/行锁/1205/死锁 1213/并发写 + WAL 重启
tests/dump_roundtrip.sh 3350 3351    # mysqldump 往返（5/5）
tests/load.sh 3360                   # 8 写 16 读压测门禁
python3 tests/driver_interop.py 3306        # mysql-connector
python3 tests/sqlalchemy_interop.py 3306    # SQLAlchemy
```

更多测试说明、CI 配置与排查见 [`docs/testing.md`](docs/testing.md)。go-mysql-server
上游兼容性套件固定 commit `d483d117d2d7e7624c86f3d21afd2b1657d21221`（Apache-2.0），
当前 6201 条候选中启用 **3527** 条全部通过、**2674** 条逐条分类 skip/xfail，累计历史
通过门禁 **3527** 个 ID；自动生成矩阵见 [`COMPATIBILITY.md`](COMPATIBILITY.md)。

## 依赖与许可

- 第三方 crate：`rustls`、`rustls-pemfile`（TLS 1.2/1.3，ring 后端）与 `serde_json`（JSON 函数）；
  `Cargo.lock` 共 73 个包（含 yasql 自身、12 个内部 workspace crate 与 60 个传递依赖，如 ring/getrandom/mio/mlua-sys/lua-src 等）。未启用 TLS 时不触发。
- Rust 代码不含 `unsafe`：SIGTERM/SIGINT/SIGHUP 由 `build.rs` 用系统 `cc` 编译的
  `src/signal_helper.c` 安装 handler（只创建 `/tmp/yasql-shutdown-<pid>` 标志
  文件），`src/signals.rs` 用安全 `std::fs` 轮询。
- 许可证：MIT（见 [`LICENSE`](LICENSE)）；vendor 的上游测试文件为 Apache-2.0，
  详见 [`NOTICE`](NOTICE) 与 [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md)。
- 当前发布平台：仅 **Linux**（详见 [`docs/release.md`](docs/release.md)）。

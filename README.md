# yasql 1.0.0

一个**零第三方依赖**（只用 Rust 标准库）实现的 **MySQL 协议兼容服务端**。
它监听 TCP 端口，`mysql` / `mariadb` 命令行客户端以及 MySQL 驱动可以像连真
MySQL 一样连上来执行 SQL，数据存在进程内存里，进程退出即消失。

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

## 特性

- **核心零依赖**：存储引擎、WAL、索引、SQL 解析与执行、MySQL 协议、SHA-1 全部
  自研；第三方依赖只有三个：TLS 用的 `rustls` + `rustls-pemfile`，以及信号处理用的
  `libc`（`Cargo.lock` 共 28 个包，其余都是 rustls 的传递依赖）。不用 TLS 时不触碰
  rustls；`libc` 只用于安装 `SIGTERM/SIGINT/SIGHUP` 处理器。
- **真实客户端可用**：MariaDB/MySQL CLI、`mysql-connector-python`（文本协议 +
  预处理语句二进制协议）均已实测互通。
- **协议**：Handshake v10、`mysql_native_password` 认证、文本结果集、二进制结果
  集、多语句。
- **SQL**：手写词法/语法分析器 + 执行器，非 `LIKE 'x%'` 式的假解析。
- **可插拔存储引擎**：`trait Storage` 一行抽象，`memory`（易失）与 `wal`
  （崩溃安全）两套实现，`--storage` 切换；同一套 conformance 测试约束两者语义。
- **崩溃安全**：`wal` 引擎每次提交先追加 WAL 并 `fsync`，再改内存；`kill -9`
  后重启数据不丢；尾部半写记录按 magic+长度+CRC32 识别并截断；恢复幂等。
- **事务与 MVCC**：`BEGIN`/`COMMIT`/`ROLLBACK` 真正生效；行与唯一索引按提交时间戳
  做多版本，事务在快照时间戳上读取（可重复读），提交时做 first-committer-wins
  写-写冲突检测（`ERROR 1213` / SQLSTATE 40001），旧版本按最老活跃快照自动回收。
  未提交数据对其他连接不可见，回滚后逐行一致。
- **约束**：主键/唯一键强制唯一（`ERROR 1062`，支持多列唯一键、NULL 不冲突）。
- **索引**：主键/唯一键维护哈希索引（等值）与有序索引（范围），`WHERE id = ?`、
  `WHERE id >= ?` 命中索引；`EXPLAIN` 显示 `const`/`range` 与命中的键，
  `SHOW STATUS` 的 `rows_scanned` 可量化扫描量。
- **并发**：每连接一个线程，多客户端并发互不串包。
- **可验证**：73+ 单元/集成测试、17 个确定性 fuzz 目标、`cargo bench` 基准、
  真实客户端互通脚本、崩溃恢复演练脚本。

## 快速开始

```bash
cargo build --release
./target/release/yasql                      # 默认 127.0.0.1:3306，用户 root，空密码
./target/release/yasql --port 3307 --user alice --password s3cret
```

命令行选项：

| 选项 | 说明 | 默认值 |
| --- | --- | --- |
| `-h, --host <ADDR>` | 监听地址 | `127.0.0.1` |
| `-P, --port <PORT>` | 监听端口 | `3306` |
| `-u, --user <NAME>` | 接受的用户名 | `root` |
| `-p, --password <PASS>` | 接受的密码（空表示任何密码都通过） | 空 |
| `--storage <KIND>` | 存储引擎：`memory`（易失）/ `wal`（崩溃安全） | `memory` |
| `--data-dir <PATH>` | `wal` 引擎的数据目录 | `./data` |
| `--tls-cert <PEM>` | 证书链（PEM）；与 `--tls-key` 同时给出才启用 TLS | 未启用 |
| `--tls-key <PEM>` | 私钥（PEM） | 未启用 |
| `--help` / `--version` | 帮助 / 版本 | |

例子：

```bash
# 崩溃安全的单机实例（数据落到 ./data，重启后仍在）
./target/release/yasql --storage wal --data-dir ./data

# 纯内存，进程退出即丢
./target/release/yasql --storage memory
```

默认只监听 `127.0.0.1`，不会暴露到 `0.0.0.0`。TLS 是可选的：给出
`--tls-cert/--tls-key` 后服务端才在握手时宣告 `CLIENT_SSL`，客户端用 `--ssl`
（或驱动里开启 TLS）即可加密；未配置 TLS 时明文连接照常工作。

## 部署

**二进制**

```bash
cargo build --release
./target/release/yasql --storage wal --data-dir /var/lib/yasql
```

**Docker**（镜像内必须监听 0.0.0.0，发布时仍建议只绑本机）

```bash
docker build -t yasql:1.0.0 .
docker run -d --name yasql \
  -p 127.0.0.1:3306:3306 \
  -v yasql-data:/data \
  yasql:1.0.0
```

镜像为多阶段构建（`rust:1-bookworm` → `debian:bookworm-slim`），以 uid 10001
的 `yasql` 用户运行，`/data` 是卷，默认参数就是 `--storage wal --data-dir /data`。
Docker 构建与运行验证在 CI 的 `docker` job 里执行（本机不跑容器）。

## 备份与恢复

- **逻辑备份**：`mysqldump` 直接可用（`--skip-ssl --no-tablespaces --skip-lock-tables`），
  导出→导入由 `tests/dump_roundtrip.sh` 验证逐行一致。
- **物理备份**：停服后复制整个 `--data-dir`（`wal.log` + `snapshot.dat`）；
  任何时刻的目录副本都能启动，恢复时会重放 WAL 并截断撕裂尾部。
- **checkpoint**：`SHUTDOWN`（或 `COM_SHUTDOWN`）会折叠 WAL 写快照并以退出码 0 结束；
  正常停机后再复制目录最小。
- **注意**：没有增量备份/时间点恢复，也没有在线热备。

## 压测基线

`tests/load.sh` 跑 **8 写 16 读 × 1000 条**（共 24000 条语句）并设门禁
（默认 QPS ≥ 200、p99 ≤ 600ms）。本机（WAL 引擎、每提交 fsync）实测：

| 指标 | 值 |
| --- | --- |
| QPS | ~1555 |
| p50 | ~8.2 ms |
| p95 | ~29.8 ms |
| p99 | ~43.8 ms |
| 错误 | 0 |

（P1a 之前：298 / 55 / 202 / 308 ms；P1a 之后、S2 组提交之前：455 / 3.2 / 66 / 97 ms。）

现状：单 applier 组提交（批内一次 fsync），p99 已低于 50ms 目标；写仍全局串行
（无表级/行级锁、无 MVCC、无快照读），QPS 1555 未达 2000 目标。门槛值
（QPS ≥ 1200、p99 ≤ 80ms）按当前基线设。

## CI

`.github/workflows/ci.yml` 在一个 job 里跑：`cargo test`、Clippy（非阻断）、
`recovery_drill.sh`、`interop.sh`、`mtr_subset.sh`、`shutdown_test.sh`、
`dump_roundtrip.sh`、`load.sh`、真实驱动测试；另一个 job 构建 Docker 镜像并用卷验证持久化。
`SIGTERM` 与 `SHUTDOWN` 共用同一条关闭路径。

## mysql-test 子集

`tests/mtr_subset.sh` 是 mtr 形态的 runner：每个 `tests/mtr/<name>.test` 是一个
SQL 脚本，`<name>.result` 是期望输出，runner 用真实客户端 `--batch --force`
执行并 diff（归一化行号），门禁为 **100% 通过 + skip ≤20% + 用例 ≥30**。
当前 **33 例、33/33 通过、0 skip**。

**偏差必须明确**：用例是**按 yasql 支持面自撰**的 mtr 格式文件，不是官方
`mysql-test/t` 原文。原因：官方 802 个 `.test` 里最小的一批几乎全是
`--source include/have_*.inc` + 平台/管理用例（`admin_interface.test`、
`mysqld--help-win.test` 等），找不到 ≥30 个"单连接、纯 SQL、无 include、
能在本引擎 100% 通过"的文件；硬凑会导致大量 skip，违反门槛。若要严格的官方
原文子集，需要先按 README 的限制扩展引擎（information_schema 全列、
`SHOW WARNINGS` 码表、字符集/collation 等）。

## 并发模型与限制（务必先读）

- **连接**：每连接一个线程（`std::thread`）；并发上限 `--max-connections`（默认 256），
  超出时首包返回 `ERROR 1040 (08004) Too many connections` 并立即关闭（与 mysqld 一致）。
  仍无提交队列上限/超时回收。
- **状态**：进程内一把全局 `RwLock<State>`；表数据、自增计数、唯一键索引都在里面。
- **写路径**：单一 applier 线程按队列顺序批处理：批内校验（含批内唯一键）→ 一次
  `fsync` → 按序应用 → 批量 ack；`fsync` 期间不持有状态锁，读者只在毫秒级的校验/
  应用窗口排队。durability 不变（fsync 后才 ack）。
- **读路径**：读锁；事务内是快照（首次触及表时物化），跨表无 MVCC。
- **实测**（8 写 16 读 × 1000，WAL）：QPS ~1555，p50 ~8.2ms，p95 ~29.8ms，
  p99 ~43.8ms（fsync 移出状态锁后是 455 / 3.2 / 66 / 97；之前是 303 / 54 / 200 / 306）。

结论：这是**单机、低并发、可接受百毫秒尾延迟**的定位（内部工具、CI 测试库、
协议/引擎教学与实验），**不是高并发 OLTP，也不应以"生产数据库"宣称**。

要往上走需要（均未实现）：

1. **组提交**：专用 WAL 写线程 + 提交队列，一次 fsync 覆盖一批事务；须按日志顺序
   串行 apply，并做批内唯一键校验（否则批内重复键会同时通过校验）。
2. **快照读**：`Arc<State>` + 按表 COW，写者发布新快照，读者零锁读。
3. **表级/行级锁与 MVCC**：多表写并行，最终到行级。
4. **背压**：连接上限、提交队列上限、超时回收。

验收标准：同一 `tests/load.sh` 下 **QPS ≥ 2000、p99 ≤ 50ms、0 错误**，且
`recovery_drill.sh` 仍 12/12（组提交不得破坏持久性）。

## 存储引擎

| 引擎 | 持久化 | 说明 |
| --- | --- | --- |
| `memory` | 否 | 进程内 `RwLock<State>`，测试与临时库用；退出即丢 |
| `wal` | 是 | 追加 WAL + 每次提交 `fsync`，启动时重放；checkpoint 折叠为快照 |

数据目录（`--data-dir`）：

```
data/
  wal.log        每次提交一条记录：magic "YWAL" + 长度 + CRC32 + 载荷
  snapshot.dat   最近一次 checkpoint 的完整状态（tmp + fsync + rename 原子替换）
```

保证与语义：

- **提交即持久**：记录 append 并 `sync_data()` 成功后才返回 OK；`kill -9` 不会
  丢已提交的行（`tests/recovery_drill.sh` 连跑 3 轮验证）。
- **损坏尾部**：magic / 长度 / CRC 任一不匹配即视为未完成事务，截断到最后一个
  完好记录，其余日志继续重放，进程不崩溃。
- **幂等重放**：记录是"绝对操作"（插入带显式 row id、更新带列下标、删除按 id、
  自增用 `AllocateIds` 预占），同一日志重放两次结果一致。
- **单写多读**：一把 `RwLock`；读不阻塞读，写串行。没有 MVCC/行锁（见不支持项）。
- **checkpoint**：`Drop` 时自动折叠；也可显式调用。执行 `checkpoint` 会写快照
  并清空 `wal.log`。

## TLS

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
  -keyout server.key -out server.crt -subj "/CN=localhost"
./target/release/yasql --tls-cert server.crt --tls-key server.key

mysql --ssl -h 127.0.0.1 -P 3306 -u root -e "status" | grep -i cipher
# SSL:  Cipher in use is TLS_AES_256_GCM_SHA384
```

- 只有同时提供证书与私钥时才启用；只给一个会在启动时报错。
- 启用后服务端在握手包中宣告 `CLIENT_SSL`，客户端请求 SSL 时先完成 TLS 握手
  （rustls，`ring` 后端，TLS 1.2 + 1.3），再继续 MySQL 认证。
- 客户端不请求 SSL 时仍可明文连接（与 MySQL 的 PREFERRED 语义一致）；
  未启用 TLS 的服务端收到 SSLRequest 会返回 `ERROR 1043`。
- 没有客户端证书校验（`with_no_client_auth`），也没有证书热加载。

## SQL 支持矩阵

**DDL / DML**

| 语句 | 说明 |
| --- | --- |
| `CREATE TABLE [IF NOT EXISTS] name (...)` | 列定义、`NOT NULL`、`DEFAULT`、`AUTO_INCREMENT`、`PRIMARY KEY`、表级 `PRIMARY KEY (...)`；表选项（`ENGINE=`、`CHARSET=` 等）解析后忽略 |
| `DROP TABLE [IF EXISTS] name` | |
| `TRUNCATE TABLE name` | 清空行并把自增计数复位 |
| `INSERT INTO t [(cols)] VALUES (...), (...)` / `INSERT INTO t SET a=1` | 多行插入，省略的列取 `DEFAULT` |
| `SELECT ... [FROM t] [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT ...]` | 支持无 `FROM` 的单行查询 |
| `SELECT DISTINCT ...` | 结果集去重 |
| 聚合 `COUNT/SUM/AVG/MIN/MAX`、`COUNT(DISTINCT x)` | 无 `GROUP BY` 时整表一组；与 `GROUP BY`/`HAVING` 正常配合 |
| `[INNER] JOIN t [AS a] ON ...` / `LEFT [OUTER] JOIN t [AS a] ON ...` | 表别名、`ON` 条件、`t.col` 限定列；`USING`/`RIGHT`/`NATURAL` 返回 `ERROR 1235` |
| `expr [NOT] IN (SELECT ...)`、`EXISTS (SELECT ...)`、标量 `(SELECT ...)` | 非相关子查询；相关子查询返回 `ERROR 1235` |
| `CASE [expr] WHEN ... THEN ... [ELSE ...] END`、`CAST(x AS SIGNED/CHAR/DECIMAL/...)` | |
| `UPDATE t SET c = expr, ... [WHERE ...]` | 表达式可引用旧值 |
| `DELETE FROM t [WHERE ...]` | |
| `SHOW TABLES [LIKE 'p%']`、`SHOW DATABASES`、`SHOW VARIABLES [LIKE ...]`、`SHOW WARNINGS`、`SHOW CREATE TABLE t`、`SHOW COLUMNS FROM t` | |
| `DESCRIBE t` / `DESC t` / `EXPLAIN t` | 输出 `Field/Type/Null/Key/Default/Extra` |
| `EXPLAIN SELECT ...` | 单行查询计划：`type=const`（唯一键等值）、`type=range`（唯一键范围）或 `type=ALL`（全表扫描） |
| `SHOW INDEX FROM t` | 主键/唯一键的索引元数据 |
| `SHOW STATUS [LIKE 'p%']` | 引擎指标：`tables`、`rows`、`bytes`、`wal_bytes`、`rows_scanned` 等 |
| `SELECT ... FROM information_schema.tables / columns / schemata` | 只读虚拟视图（表、列、schema 元数据） |
| `USE db` | 只记录当前库名（见“限制”） |
| `BEGIN` / `START TRANSACTION`、`COMMIT`、`ROLLBACK` | 真正的事务：写操作先落在事务副本里，提交时才写入存储 |
| `SET autocommit = 0|1`（含 `SET @@session.autocommit`） | 关闭后语句进入隐式事务，直到 `COMMIT`/`ROLLBACK`；`SELECT @@autocommit` 反映当前值 |
| 其它 `SET ...`、`FLUSH ...`、`LOCK/UNLOCK` | 接受但无实际操作 |
| `CREATE DATABASE` / `DROP DATABASE` | 接受但无实际操作 |

**列类型**（按 MySQL 类型码在协议层保真）：

| 声明 | 内部表示 | 协议类型 |
| --- | --- | --- |
| `INT/INTEGER/SMALLINT/TINYINT/MEDIUMINT` | i64 | `MYSQL_TYPE_LONG` |
| `BIGINT` | i64 | `MYSQL_TYPE_LONGLONG` |
| `DOUBLE/FLOAT/REAL` | f64 | `MYSQL_TYPE_DOUBLE` |
| `DECIMAL(p,s)/NUMERIC(p,s)` | i128 定点（未缩放整数 + scale） | `MYSQL_TYPE_NEWDECIMAL`（文本形式） |
| `VARCHAR(n)/CHAR(n)` | String | `MYSQL_TYPE_VAR_STRING` |
| `TEXT/BLOB/JSON` 系列 | String | `MYSQL_TYPE_BLOB` |
| `DATE` / `DATETIME` / `TIMESTAMP` / `TIME` | 规范化字符串 | `MYSQL_TYPE_DATE` / `DATETIME` / `TIME`（二进制行为 MySQL 打包格式） |
| `YEAR` | 字符串 | `MYSQL_TYPE_VAR_STRING` |

`DECIMAL` 会按声明 scale 四舍五入（`12.345 → 12.35`），超出精度返回 `ERROR 1264`；
非法日期/小数返回 `ERROR 1292`。`DATE/DATETIME/TIME` 在二进制协议里按 4/7/8 字节
打包，已用 mysql-connector-python 验证可还原成 `date/datetime/timedelta`。

**表达式**：`= <> != < <= > >=`、`AND OR NOT`、`IS [NOT] NULL`、
`[NOT] LIKE`（`%`、`_`、`\` 转义）、`[NOT] IN (...)`、`[NOT] BETWEEN ... AND ...`、
算术 `+ - * / %`、括号、字面量（数字/字符串/`NULL`/`TRUE`/`FALSE`）、列引用
（可带 `t.col` 前缀）、`ORDER BY` 列名或序号。

**内建函数**：

- 字符串：`CONCAT`、`CONCAT_WS`、`UPPER`/`LOWER`、`LENGTH`、`CHAR_LENGTH`、
  `SUBSTRING`/`SUBSTR`、`LEFT`、`RIGHT`、`TRIM`/`LTRIM`/`RTRIM`、`REPLACE`、
  `LPAD`/`RPAD`。
- 数值：`ABS`、`ROUND`、`CEIL`/`CEILING`、`FLOOR`、`MOD`、`POW`/`POWER`、`SQRT`。
- 日期：`NOW`/`CURRENT_TIMESTAMP`、`CURDATE`、`CURTIME`、`YEAR`、`MONTH`、`DAY`、
  `HOUR`、`MINUTE`、`SECOND`、`DATEDIFF`、`DATE_ADD`/`DATE_SUB`（`INTERVAL n DAY|
  MONTH|YEAR|HOUR|MINUTE|SECOND`）、`DATE_FORMAT`（`%Y %m %d %H %i %s %M %b %a %W %T`）。
- 系统/会话：`VERSION()`、`DATABASE()`、`CONNECTION_ID()`、`USER()` /
  `CURRENT_USER()`、`ASCII()` / `ORD()`。

**系统变量**（`SELECT @@x` / `@@session.x`）：`version`、`version_comment`、
`character_set_*`、`collation_*`、`autocommit`、`sql_mode`、`max_allowed_packet`、
`lower_case_table_names`、`transaction_isolation`、`tx_isolation`、`hostname`、
`port`、`server_id`、`wait_timeout`、`interactive_timeout`、`sql_auto_is_null`、
`auto_increment_increment`、`foreign_key_checks`、`have_ssl`、`protocol_version` 等；
未知变量返回 `ERROR 1193`。

## 事务

```sql
BEGIN;                                   -- 开事务（已有事务会被隐式提交）
INSERT INTO t (name) VALUES ('x');       -- 只对本会话可见
SELECT * FROM t;                         -- 能看到自己的写入
ROLLBACK;                                -- 丢弃；或者 COMMIT 落库
```

语义（明确边界）：

- **未提交不可见**：事务把触及的表快照进内存副本，只有 `COMMIT` 才写入存储，
  因此其他连接读不到未提交数据（无脏读）。
- **回滚即丢弃**：`ROLLBACK` 直接丢掉副本，所以"回滚后与事务前逐行一致"是构造上成立的。
- **提交时校验**：`COMMIT` 用副本与快照的差异生成变更，先整体校验主键/唯一键
  （冲突返回 `ERROR 1062`，且不写入任何一张表），再落库。
- **语句级快照**：事务内第一次触及某表时取快照；之后其他连接对同表的已提交修改
  不会出现在本事务里（可重复读近似），写冲突由提交时的唯一键校验兜底。
- **DDL 隐式提交**：`CREATE TABLE` / `DROP TABLE` / `TRUNCATE` 会先提交当前事务
  （与 MySQL 一致）。
- **不做**：隔离级别配置、行锁/MVCC、跨会话死锁检测、分布式事务。

## 协议支持矩阵

| 能力 | 状态 |
| --- | --- |
| Handshake v10 + `mysql_native_password`（空密码 / 口令 scramble 校验） | ✅ |
| `COM_QUERY`（文本结果集，EOF 结尾） | ✅ |
| `COM_PING`、`COM_QUIT`、`COM_INIT_DB` | ✅ |
| `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` / `COM_STMT_CLOSE` / `COM_STMT_RESET` | ✅（`?` 占位符、二进制参数解码、二进制行编码） |
| `COM_SET_OPTION`、`COM_RESET_CONNECTION` | ✅ |
| 多语句（`CLIENT_MULTI_STATEMENTS` + `SERVER_MORE_RESULTS_EXISTS`） | ✅ |
| OK / ERR / EOF 包，`#` + 5 字符 SQLSTATE | ✅ |
| `CLIENT_SSL` / TLS 1.2 + 1.3 | ✅ 配置证书后启用；未配置时返回 `ERROR 1043` |
| `CLIENT_DEPRECATE_EOF` | ❌ 不宣告，始终使用 EOF 包 |
| 压缩协议、`LOAD DATA LOCAL INFILE`、游标（`COM_STMT_FETCH`）、`COM_FIELD_LIST` | ❌ 返回错误包 |
| 权限 / 用户体系（单一用户口令） | ❌ |

## 不支持项（明确边界）

- **持久化覆盖**：`wal` 引擎保证单机崩溃不丢已提交数据，但没有压缩、归档、
  增量备份、时间点恢复；`memory` 引擎退出即丢。
- **事务的边界**：MVCC 快照隔离 + 首次提交者胜（写-写冲突返回 1213），
  没有隔离级别配置、行锁、死锁检测；写仍由单个 applier 串行提交，跨表事务在
  WAL 中以单条 `Txn` 记录原子落盘。
- **SQL 方言边界**：`UNION`/`INTERSECT`/`EXCEPT`、窗口函数、CTE（`WITH`）、
  视图、触发器、存储过程、外键、`RIGHT`/`NATURAL` JOIN、`JOIN ... USING`、
  相关子查询、`CREATE INDEX` 均返回 `ERROR 1235`（未知函数为 `ERROR 1305`）。
- **JOIN 限制**：只支持 `INNER`/`LEFT` + `ON`，没有优化器（嵌套循环执行），
  也没有索引下推；`GROUP BY` 未开启 `ONLY_FULL_GROUP_BY`，非分组列取组内第一行。
- **索引**：只有主键/单列唯一键有索引（哈希等值 + 有序范围）；复合唯一键只做唯一
  性校验，不能用于查询加速；普通列没有索引（`CREATE INDEX` 未实现），
  `WHERE` 里的非唯一谓词仍是全表扫描，也没有优化器/代价模型。
- **多库隔离**：仍未实现——只有一个全局表空间，`USE db` / `COM_INIT_DB` 只改变
  `DATABASE()` 与 `SHOW TABLES` 的列名，`information_schema` 里也只报告 `yasql`。
- **压缩协议**：未实现（不会协商 `CLIENT_COMPRESS`）；TLS 见上表。
- **信号**：`SIGTERM` / `SIGINT` / `SIGHUP` 已捕获——handler 只做一次原子置位，
  accept 循环 ≤20ms 内退出并 checkpoint，**退出码 0**（`shutdown_test.sh` 覆盖）。
  `kill -9` 无法捕获，但已提交数据不丢（恢复演练 12/12）。
- **性能**：非目标。单写锁 + 锁内 fsync，读者会被排队（详见「并发模型与限制」，
  实测 p99 ~306ms）；结果集一次性在内存里构包，不分块流式发送；不要用于生产或大表。

其他已知行为细节：

- `VARCHAR(n)` 超长时**截断**而不是报 `ERROR 1406`；非数字文本写入整型列报
  `ERROR 1366`。
- 排序时 `NULL` 升序在前、降序在后（MySQL 行为）。
- 自增列插入 `NULL` 或 `0` 会分配下一个值；显式插入更大的值会推进计数器。
- 预处理语句：`PREPARE` 只做语法解析与列元数据推导（按 schema 与投影计划，
  不执行语句、无副作用）；`EXECUTE` 目前把参数按 SQL 字面量转义后代入语句再
  执行（真正的二进制参数绑定是 t4 的工作）。每次 `EXECUTE` 都会重新发送自己的
  列定义，因此客户端看到的类型始终与本次响应一致。
- 每个连接一个线程，没有连接数上限；没有任何超时/心跳。

## 代码结构

```
src/
  main.rs        命令行参数、启动
  lib.rs         库入口（协议 + 服务端 + 引擎可被测试直接引用）
  protocol.rs    MySQL 包格式：长度编码、握手、OK/ERR/EOF、列定义、行编码、二进制参数解码
  server.rs      连接处理：握手/认证、命令循环、多语句、预处理语句、结果集写出
  sha1.rs        手写 SHA-1 与 mysql_native_password scramble
  types.rs       Value / DataType / Column / 错误类型 / 比较与 LIKE 匹配
  sql/
    lexer.rs     词法分析（字符串转义、注释、反引号、占位符、语句切分）
    ast.rs       AST
    parser.rs    递归下降语法分析
    engine.rs    执行器：面向 TableAccess（存储或事务），表达式求值/类型转换/排序/投影
    txn.rs       会话事务：表快照 + 差异提交 + 提交时唯一键校验
  storage/
    mod.rs       trait Storage（schema/scan/insert/update/delete/allocate/flush/stats）+ 引擎选择
    state.rs     共享内存状态与状态迁移 + 主键/唯一键索引（哈希等值、有序范围）
    memory.rs    易失引擎：RwLock<State>
    wal.rs       崩溃安全引擎：帧格式 + CRC32 + fsync + 重放 + checkpoint
    conformance.rs  任何 Storage 实现都必须通过的契约测试
benches/
  yasql_bench.rs  harness=false 基准（协议编解码 / 词法语法 / 引擎 / 存储原语）
tests/
  wire_it.rs        手写 std 客户端的协议级集成测试（握手、查询、错误、预处理、并发）
  fuzz_it.rs        17 个确定性 fuzz 目标（种子可复现）
  recovery_drill.sh 崩溃恢复演练（kill -9 / 撕裂尾部 / 反复重启）
  interop.sh        真实 mysql/mariadb 客户端互通脚本
  driver_interop.py mysql-connector-python（文本 + 二进制协议）互通脚本
```

## 测试

```bash
cargo test                        # 140 个测试：单元 + 引擎 + 事务 + SQL + TLS + fuzz + 协议集成
tests/mtr_subset.sh 3340          # mtr 形态套件（33 例，diff .result）
tests/shutdown_test.sh 3331       # SHUTDOWN 优雅关闭（退出码 0 + checkpoint）
tests/dump_roundtrip.sh 3350 3351 # mysqldump 导出→新实例导入→逐行比对
tests/load.sh 3360                # 8 写 16 读 × 1000，QPS ≥1200 / p99 ≤80ms 门禁
tests/recovery_drill.sh 3307      # WAL 崩溃恢复演练（需 mysql 客户端）
tests/interop.sh 3306             # 真实 MariaDB/MySQL 客户端互通
python3 tests/driver_interop.py 3306   # mysql-connector：文本 + 预处理语句
python3 tests/sqlalchemy_interop.py 3306  # SQLAlchemy：DDL/事务/反射/Numeric
cargo bench                       # 基准（YASQL_BENCH_QUICK=1 快速模式）
cargo llvm-cov --lib --tests      # 覆盖率报告
```

各脚本都会自行启动/关闭实例，退出码非 0 即失败。

fuzz：`YASQL_FUZZ_ITERS=200000 cargo test --test fuzz_it` 可放大轮次；失败信息里
带种子与迭代号，便于复现。

bench 关键基线（release，10k 行表）：`engine/insert` ~50k ops/s，
`engine/select` 全表扫描 ~26 ops/s（无索引，全表克隆），
`protocol/handshake_packet` ~1.6M ops/s。

## 依赖与许可

`Cargo.toml` 只声明 TLS 相关的两个白名单 crate：

```
$ cargo tree | head -4
yasql v0.1.0 (/root/yasql)
├── rustls v0.23.49
│   ├── ...
└── rustls-pemfile v2.2.0
$ cargo tree | wc -l   # 24（含 rustls 的传递依赖）
```

不启用 TLS 时这些代码路径不会被触发。

尚未选择开源许可证。

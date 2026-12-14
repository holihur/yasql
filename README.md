# yasql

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

- **零依赖**：`Cargo.toml` 的 `[dependencies]` 为空，`cargo tree` 只有 `yasql`
  自己，没有 build script。SHA-1（`mysql_native_password` 需要）也是手写的。
- **真实客户端可用**：MariaDB/MySQL CLI、`mysql-connector-python`（文本协议 +
  预处理语句二进制协议）均已实测互通。
- **协议**：Handshake v10、`mysql_native_password` 认证、文本结果集、二进制结果
  集、多语句。
- **SQL**：内存表 + 手写词法/语法分析器 + 执行器，非 `LIKE 'x%'` 式的假解析。
- **并发**：每连接一个线程，多客户端并发互不串包。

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
| `--help` / `--version` | 帮助 / 版本 | |

默认只监听 `127.0.0.1`，不会暴露到 `0.0.0.0`；也不支持 TLS，所以客户端需要用
明文连接（MariaDB 客户端加 `--skip-ssl`，默认的 PREFERRED 也会自动回退到明文）。

## SQL 支持矩阵

**DDL / DML**

| 语句 | 说明 |
| --- | --- |
| `CREATE TABLE [IF NOT EXISTS] name (...)` | 列定义、`NOT NULL`、`DEFAULT`、`AUTO_INCREMENT`、`PRIMARY KEY`、表级 `PRIMARY KEY (...)`；表选项（`ENGINE=`、`CHARSET=` 等）解析后忽略 |
| `DROP TABLE [IF EXISTS] name` | |
| `TRUNCATE TABLE name` | 清空行并把自增计数复位 |
| `INSERT INTO t [(cols)] VALUES (...), (...)` / `INSERT INTO t SET a=1` | 多行插入，省略的列取 `DEFAULT` |
| `SELECT ... [FROM t] [WHERE ...] [ORDER BY ...] [LIMIT ...]` | 支持无 `FROM` 的单行查询 |
| `UPDATE t SET c = expr, ... [WHERE ...]` | 表达式可引用旧值 |
| `DELETE FROM t [WHERE ...]` | |
| `SHOW TABLES [LIKE 'p%']`、`SHOW DATABASES`、`SHOW VARIABLES [LIKE ...]`、`SHOW WARNINGS`、`SHOW CREATE TABLE t`、`SHOW COLUMNS FROM t` | |
| `DESCRIBE t` / `DESC t` | 输出 `Field/Type/Null/Key/Default/Extra` |
| `USE db` | 只记录当前库名（见“限制”） |
| `SET ...`、`BEGIN`、`START TRANSACTION`、`COMMIT`、`ROLLBACK`、`FLUSH ...` | 接受但无实际操作 |
| `CREATE DATABASE` / `DROP DATABASE` | 接受但无实际操作 |

**列类型**：`INT/INTEGER/SMALLINT/TINYINT/MEDIUMINT` → 整数，
`BIGINT` → 64 位整数，`DOUBLE/FLOAT/DECIMAL` → 浮点，
`VARCHAR(n)/CHAR(n)` → 变长字符串，`TEXT/BLOB/JSON` 系列 → 文本，
`DATE/DATETIME/TIMESTAMP/TIME/YEAR` → 字符串。

**表达式**：`= <> != < <= > >=`、`AND OR NOT`、`IS [NOT] NULL`、
`[NOT] LIKE`（`%`、`_`、`\` 转义）、`[NOT] IN (...)`、`[NOT] BETWEEN ... AND ...`、
算术 `+ - * / %`、括号、字面量（数字/字符串/`NULL`/`TRUE`/`FALSE`）、列引用
（可带 `t.col` 前缀）、`ORDER BY` 列名或序号。

**内建函数**：`VERSION()`、`DATABASE()`、`CONNECTION_ID()`、`USER()` /
`CURRENT_USER()`、`NOW()` / `CURRENT_TIMESTAMP()`、`ASCII()` / `ORD()`。

**系统变量**（`SELECT @@x` / `@@session.x`）：`version`、`version_comment`、
`character_set_*`、`collation_*`、`autocommit`、`sql_mode`、`max_allowed_packet`、
`lower_case_table_names`、`transaction_isolation`、`tx_isolation`、`hostname`、
`port`、`server_id`、`wait_timeout`、`interactive_timeout`、`sql_auto_is_null`、
`auto_increment_increment`、`foreign_key_checks`、`have_ssl`、`protocol_version` 等；
未知变量返回 `ERROR 1193`。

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
| `CLIENT_SSL` / TLS | ❌ 明确拒绝（`ERROR 1043`） |
| `CLIENT_DEPRECATE_EOF` | ❌ 不宣告，始终使用 EOF 包 |
| 压缩协议、`LOAD DATA LOCAL INFILE`、游标（`COM_STMT_FETCH`）、`COM_FIELD_LIST` | ❌ 返回错误包 |
| 权限 / 用户体系（单一用户口令） | ❌ |

## 不支持项（明确边界）

- **持久化**：全部数据在内存，进程退出即丢失，没有 WAL/落盘/dump。
- **事务与并发控制**：`COMMIT`/`ROLLBACK` 是空操作，没有锁语义；每次语句执行都
  在一把全局互斥锁内完成，行级/表级隔离和 MVCC 都不存在。
- **JOIN / 聚合函数（`COUNT`、`SUM`…）/ `GROUP BY` / `HAVING` / `UNION` /
  子查询 / 视图 / 触发器 / 存储过程 / 窗口函数**：解析即报错
  （`ERROR 1235` 或 `ERROR 1305`）。
- **索引**：`PRIMARY KEY`、`UNIQUE` 只作为元数据（`DESCRIBE` 里能看到），
  **不强制唯一性**；也没有任何索引结构，查询都是全表扫描。
- **多库隔离**：只有一个全局表空间，`USE db` / `COM_INIT_DB` 只改变
  `DATABASE()` 和 `SHOW TABLES` 的列名，不会隔离数据。
- **TLS/压缩**：见上表。
- **性能**：非目标。结果集一次性在内存里构包，不分块流式发送；不要用于生产或
  大表。

其他已知行为细节：

- `VARCHAR(n)` 超长时**截断**而不是报 `ERROR 1406`；非数字文本写入整型列报
  `ERROR 1366`。
- 排序时 `NULL` 升序在前、降序在后（MySQL 行为）。
- 自增列插入 `NULL` 或 `0` 会分配下一个值；显式插入更大的值会推进计数器。
- 预处理语句的实现方式：`PREPARE` 时统计占位符并在数据副本上试跑以取得列元
  数据；`EXECUTE` 时把参数按 SQL 字面量转义后代入语句再执行。因此
  `SELECT ?` 这类“由参数决定列类型”的语句，`PREPARE` 阶段看到的列类型是
  `NULL` 对应的类型，但每次 `EXECUTE` 的响应里都会重新发送自己的列定义，
  客户端侧是一致的。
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
    engine.rs    内存存储 + 执行器 + 表达式求值 + 类型转换
tests/
  wire_it.rs        手写 std 客户端的协议级集成测试（握手、查询、错误、预处理、并发）
  interop.sh        真实 mysql/mariadb 客户端互通脚本
  driver_interop.py mysql-connector-python（文本 + 二进制协议）互通脚本
```

## 测试

```bash
cargo test                 # 49 个测试：单元 + 引擎 + 协议集成
tests/interop.sh 3306      # 真实 MariaDB/MySQL 客户端互通（需 mysql 客户端）
python3 tests/driver_interop.py 3306   # 真实驱动 + 预处理语句互通（可选依赖）
```

`tests/interop.sh` 会自行启动一个实例、跑完 DDL/DML/错误码/并发/预处理检查后关
闭，退出码非 0 即失败。

## 依赖与许可

`Cargo.toml` 没有任何依赖：

```
$ cargo tree
yasql v0.1.0 (/root/yasql)
$ cat Cargo.lock     # 只有 yasql 一个 package
```

尚未选择开源许可证。

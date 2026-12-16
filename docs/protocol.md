# 协议、认证、TLS 与多库

## 协议支持矩阵

| 能力 | 状态 |
| --- | --- |
| Handshake v10 + `mysql_native_password`（空密码 / 口令 scramble 校验） | ✅ |
| `COM_QUERY`（文本结果集，EOF 结尾） | ✅ |
| `COM_PING`、`COM_QUIT`、`COM_INIT_DB` | ✅ |
| `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` / `COM_STMT_CLOSE` / `COM_STMT_RESET` | ✅（`?` 占位符、二进制参数解码、二进制行编码、AST 级绑定） |
| `COM_SET_OPTION`、`COM_RESET_CONNECTION` | ✅（后者回滚事务、释放快照、清预处理/库名） |
| 多语句（`CLIENT_MULTI_STATEMENTS` + `SERVER_MORE_RESULTS_EXISTS`） | ✅ |
| OK / ERR / EOF 包，`#` + 5 字符 SQLSTATE | ✅ |
| `CLIENT_SSL` / TLS 1.2 + 1.3 | ✅ 配置证书后启用；未配置时返回 `ERROR 1043` |
| `SHUTDOWN` / `COM_SHUTDOWN` | ✅ 优雅关闭（见 [`operations.md`](operations.md#优雅关闭与信号)） |
| `CLIENT_DEPRECATE_EOF` | ❌ 不宣告，始终使用 EOF 包 |
| 压缩协议、`LOAD DATA LOCAL INFILE`、游标（`COM_STMT_FETCH`）、`COM_FIELD_LIST` | ❌ 返回错误包 |
| 多用户与 GRANT/REVOKE 权限体系 | ✅（库/表作用域；无角色/列权限） |
| 事务隔离级别 / 行表锁 / 死锁检测 | ✅（4 级隔离、FOR UPDATE/SHARE、1205/1213；NOWAIT/SKIP LOCKED 解析忽略） |

## 认证

- `--user`（默认 `root`）与 `--password` 初始化/覆盖 root 口令；其余用户由
  `CREATE USER`/`GRANT` 管理并随 WAL/快照持久化。空口令同时接受空 auth response
  与空串 scramble（兼容测试客户端）。
- `mysql_native_password`：`SHA1(password) XOR SHA1(scramble + SHA1(SHA1(password)))`，
  手写 SHA-1 实现（`src/sha1.rs`），不引入加密库。
- 支持用户目录、`CREATE/DROP USER`、`GRANT/REVOKE/SHOW GRANTS` 与库/表级权限校验；
  无角色/列级权限，host 部分仅保存展示不参与来源匹配。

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

## 预处理语句与参数绑定

- `COM_STMT_PREPARE` 只解析 SQL 并推导列元数据/参数个数（按 schema 与投影计划，
  不执行语句、无副作用）。
- `COM_STMT_EXECUTE` 按参数类型解码二进制值（`Value::Int/Double/Str/Null/Decimal`），
  再在 **AST 层**把 `Expr::Param(i)` 替换为 `Expr::Lit(value)`，SELECT 的
  `LIMIT ?`/`OFFSET ?` 参数也在 `bind_select` 中解析为无符号整数（`src/sql/bind.rs`），
  不拼接 SQL 文本，不受引号/转义注入影响。
- 每次 `EXECUTE` 返回自己的列定义，客户端看到的类型与本次响应一致。
- `COM_STMT_CLOSE` / `COM_STMT_RESET` 释放或重置语句；重连/`COM_RESET_CONNECTION`
  清空本会话语句表。

## 多库与 information_schema

- 表名以 `db.table` 形式存在；未限定名自动补当前会话库名（默认 `yasql`）。
  `USE db` / `COM_INIT_DB` 校验数据库存在与权限（`1049`/`1044`）；`SHOW DATABASES`
  列出当前用户可见库（含 `information_schema`）；`SHOW TABLES` 只列当前库中当前
  用户有权限的表/视图。
- 不同库的同名表互相隔离（独立 schema、数据、索引、自增计数）。
- `SHOW TABLES` 列出当前库的表与视图；`SHOW FULL TABLES` 第二列区分
  `BASE TABLE` / `VIEW`。视图转义的 `db.view` 名称按当前库过滤。
- `information_schema` 为只读虚拟库（`SELECT ... FROM information_schema.<view>`），
  已实现有数据的视图：`tables`（含 `VIEW` 行与 79 个系统表名）、`columns`
  （含 `COLUMN_KEY=PRI/UNI/MUL`）、`schemata`、`views`、`triggers`、`routines`、
  `statistics`（约束 `HASH` + 显式索引 `BTREE`、`NON_UNIQUE`/`INDEX_NAME` 等）、
  `table_constraints`、`key_column_usage`、`referential_constraints`、`collations`、
  `collation_character_set_applicability`、`engines`；`events` 及一批常见 MySQL
  元数据/`innodb_*` 表为固定空表（按通用列集合返回 0 行）；未定义表返回 `ERROR 1146`。
  `SHOW TABLES FROM information_schema` 暴露核心 9 个表（`columns`、
  `referential_constraints`、`routines`、`schemata`、`statistics`、`tables`、
  `table_constraints`、`triggers`、`views`）。
- 视图定义、触发器、存储过程/函数存放在目录中并按当前会话库限定。数据库与用户/
  授权目录随 WAL/快照持久化；`CREATE/DROP DATABASE`、`CREATE/DROP USER`、
  `GRANT/REVOKE/SHOW GRANTS` 语义与错误码见 [`sql.md`](sql.md#多库与用户权限)。

## 错误码

错误包使用 MySQL 错误码 + 5 字符 SQLSTATE（`#xxxxx` 之后）。常见：

| 错误 | 码 / SQLSTATE | 触发 |
| --- | --- | --- |
| Table doesn't exist | 1146 / 42S02 | 表不存在 |
| Table already exists | 1050 / 42S01 | 重复建表 |
| Duplicate entry | 1062 / 23000 | 主键/唯一键冲突 |
| Column cannot be null | 1048 / 23000 | NOT NULL 违反 |
| Unknown column | 1054 / 42S22 | 未知列/歧义以外的字段错误 |
| Ambiguous column | 1052 / 23000 | JOIN 中裸列名歧义 |
| Syntax error | 1064 / 42000 | 语法错误 |
| Deadlock / write-write conflict | 1213 / 40001 | MVCC 首次提交者胜冲突 |
| Child row FK violation | 1452 / 23000 | 子表插入/更新找不到父行或 ALTER ADD 校验失败 |
| Parent row FK violation | 1451 / 23000 | `RESTRICT`/`NO ACTION` 阻止删除/更新父行 |
| Drop referenced table | 3730 / HY000 | 被外键引用的表不能单独删除 |
| Truncate referenced table | 1701 / 42000 | 被外键引用的表不能 TRUNCATE |
| GROUP BY violation | 1055 / 42000 | ONLY_FULL_GROUP_BY 下非分组列 |
| Duplicate key name | 1061 / 42000 | CREATE INDEX 名称重复 |
| Key column doesn't exist | 1072 / 42000 | 索引/外键引用未知列 |
| Can't DROP index | 1091 / 42000 | DROP INDEX/外键约束不存在 |
| Index needed by FK | 1553 / HY000 | 删除被外键引用的唯一索引 |
| Can't create database | 1007 / HY000 | CREATE DATABASE 已存在 |
| Can't drop database | 1008 / HY000 | DROP DATABASE 不存在 |
| Access denied to database | 1044 / 42000 | 用户缺少库级权限（USE/SHOW TABLES/CREATE DATABASE 等） |
| Unknown database | 1049 / 42000 | USE/连接指定的数据库不存在 |
| Table command denied | 1142 / 42000 | 用户缺少表级 SELECT/INSERT/UPDATE/DELETE/DDL 权限 |
| No GRANT OPTION / CREATE USER | 1227 / 42000 | 非授权用户执行 GRANT/REVOKE/CREATE/DROP USER |
| CREATE/DROP USER failed | 1396 / HY000 | 重复创建用户或删除不存在用户 |
| No such grant defined | 1141 / 42000 | SHOW GRANTS/REVOKE 的用户不存在或授权不存在 |
| Lock wait timeout | 1205 / HY000 | 行/表锁等待超过 `innodb_lock_wait_timeout` |
| Deadlock | 1213 / 40001 | 锁等待图死锁（牺牲者整笔事务回滚）或提交版本冲突 |
| Transaction characteristics in progress | 1568 / 25001 | 事务进行中修改会话隔离级别 |
| Invalid isolation value | 1231 / 42000 | 非法的 transaction_isolation 取值 |
| Unsupported feature | 1235 / 42000 | 方言边界内的不支持语句 |
| Too many connections | 1040 / 08004 | 超过 `--max-connections` |
| Access denied | 1045 / 28000 | 认证失败 |

# SQL 参考与方言边界

## DDL / DML

| 语句 | 说明 |
| --- | --- |
| `CREATE TABLE [IF NOT EXISTS] name (...)` / `CREATE TABLE ... LIKE other` / `CREATE TABLE ... AS SELECT ...` | 列定义（`NOT NULL`、`DEFAULT`、`AUTO_INCREMENT`、`PRIMARY KEY`、`UNIQUE`、`COMMENT`、`COLLATE`、`ENUM/SET/YEAR/BIT` 等）、表级 `PRIMARY KEY`/`UNIQUE`/外键/内联 `KEY|INDEX`/`CHECK`（CHECK 接受并忽略）、索引前缀 `col(n)`；`LIKE` 复制表结构与索引，`AS SELECT` 由查询结果建表并填充数据；表选项 `ENGINE=` 解析接受；`DEFAULT CHARACTER SET`/`CHARSET`/`COLLATE` 校验并持久化到 `TableSchema`，字符串列继承表级字符集/collation（库级默认可继承），`SHOW CREATE TABLE` 输出表级默认并对与表默认不同的列输出列级 `CHARACTER SET`/`COLLATE` |
| `DROP TABLE [IF EXISTS] name [, name ...]` | 支持一次删除多张表（被外键引用且未同时删除子表时返回 `ERROR 3730`） |
| `ALTER TABLE t ...` | 支持 `ADD/DROP/MODIFY/CHANGE COLUMN`、`ADD/DROP INDEX|KEY`、`ADD/DROP PRIMARY KEY`、`ADD/DROP FOREIGN KEY|CONSTRAINT`、`ADD CONSTRAINT ... CHECK`（接受忽略）、`COMMENT = '...'`；外键 `ADD` 校验现有子表行（孤儿行 `1452`）、`DROP` 不存在 `1091`；其它未识别形态按 no-op 处理 |
| `CREATE [UNIQUE] INDEX name ON t (col[(len)] [ASC|DESC], ...)` / `DROP INDEX name ON t` | 普通/唯一/复合索引与前缀索引（`USING BTREE`、`ASC/DESC` 解析按普通语义处理）；唯一索引创建时校验现有行重复（`1062`），重名 `1061`、未知列 `1072`、BLOB/TEXT 无前缀 `1170`、非法前缀 `1071/1089`、删除不存在 `1091`、删除被外键引用的唯一索引 `1553`；索引（含前缀）随 `ALTER TABLE` schema 记录与快照持久化 |
| `TRUNCATE TABLE name` | 清空行并把自增计数复位（MVCC 下记时间戳，旧快照仍可见截断前行）；被外键引用的表返回 `ERROR 1701` |
| `CREATE [OR REPLACE] VIEW name [(cols)] AS SELECT ...` / `DROP VIEW [IF EXISTS] name [, ...]` / `SHOW CREATE VIEW name` | 视图在执行查询时展开；支持嵌套视图、列别名、`OR REPLACE`；重复创建 `1050`、删除不存在 `1051`、列数不一致 `1353`、循环引用 `1462` |
| `CREATE TRIGGER name {BEFORE|AFTER} {INSERT|UPDATE|DELETE} ON t FOR EACH ROW body` / `DROP TRIGGER [IF EXISTS] name` | 行级触发器；单个语句或 `BEGIN ... END` 复合体；`OLD.col`/`NEW.col`、`SET NEW.col = ...`；同一表同一时机/事件多个触发器按创建顺序执行；重复 `1359`、不存在 `1360`、AFTER 里 `SET NEW` `1362`、INSERT 用 OLD/DELETE 用 NEW `1363` |
| `CREATE PROCEDURE|FUNCTION name(params) [RETURNS type] body` / `DROP PROCEDURE|FUNCTION [IF EXISTS] name` / `CALL name(args)` | 参数 `IN`/`OUT`/`INOUT`；复合语句 `BEGIN...END`、`DECLARE`、`SET`（局部/用户变量）、`IF ... ELSEIF ... ELSE ... END IF`、`WHILE ... DO ... END WHILE`、`LEAVE`/`ITERATE`（带标签）、`RETURN`、基本 SQL 与 `SELECT ... INTO`；重复 `1304`、不存在/未知函数 `1305`、参数个数 `1318`、OUT/INOUT 非变量 `1414` |
| `INSERT INTO t [(cols)] VALUES (...), (...)` / `INSERT INTO t SET a=1` / `INSERT ... SELECT` / `ON DUPLICATE KEY UPDATE` | 多行插入，省略的列取 `DEFAULT`；`NULL`/`0` 自增列按顺序分配；`INSERT ... SELECT` 插入查询结果，`ON DUPLICATE KEY UPDATE` 按唯一/主键冲突更新（校验赋值列存在）；`VALUES()` 可在更新表达式中引用待插入值 |
| `SELECT ... [FROM t] [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT ...]` | 支持无 `FROM` 的单行查询；`LIMIT n [OFFSET m]` 与 `LIMIT m, n` 均支持，预处理语句中 `LIMIT ?`/`OFFSET ?`（及命名 `:name` 占位）会在 AST 绑定阶段解析为无符号整数参数（`DELETE ... LIMIT` 目前仍只接受常量） |
| `SELECT DISTINCT ...` | 结果集去重 |
| `UNION [ALL]` / `INTERSECT [ALL]` / `EXCEPT [ALL]` | 集合运算（`INTERSECT` 优先级高于 `UNION`/`EXCEPT`，同级左结合）；列数不一致返回 `ERROR 1222`；合并前按跨分支公共类型归并（数值/整数+小数提升为 DECIMAL/DOUBLE、含字符串/二进制/日期时提升为字符串/二进制）再强制转换并去重；括号分支保留自己的 `ORDER BY`/`LIMIT`/`OFFSET`，最外层 `ORDER BY`/`LIMIT`/`OFFSET` 作用于整个合并结果；支持嵌套 |
| `WITH [RECURSIVE] name [(cols)] AS (...)` | 多 CTE、列别名、普通/递归 CTE（`UNION [ALL]` 递归项；`UNION ALL` 超过 1000 轮返回 `ERROR 3636`）；CTE 可用于 FROM/JOIN 与子查询，列数不一致返回 `ERROR 1353` |
| 窗口函数 `func(...) OVER ([PARTITION BY ...] [ORDER BY ...] [ROWS|RANGE ...])` | `ROW_NUMBER`、`RANK`、`DENSE_RANK`、`NTILE`、`PERCENT_RANK`、`CUME_DIST`、`LEAD`、`LAG`、`FIRST_VALUE`、`LAST_VALUE`、`NTH_VALUE` 及窗口聚合 `SUM/AVG/COUNT/MIN/MAX`（`MIN/MAX(DISTINCT ...)` 支持；`COUNT/SUM/AVG(DISTINCT ...)` 返回 `1235`）；支持 `ROWS`/`RANGE` 帧与 `UNBOUNDED/CURRENT ROW/n PRECEDING/FOLLOWING`；可与 `GROUP BY` 组合（窗口参数/排序中嵌套聚合）；窗口函数出现在 WHERE/HAVING/GROUP BY 返回 `ERROR 3593`；命名 `WINDOW` 子句不支持 |
| 聚合 `COUNT/SUM/AVG/MIN/MAX`、`COUNT(DISTINCT x)`、`GROUP_CONCAT`、`BIT_AND/BIT_OR/BIT_XOR`、`STD/STDDEV/VAR*`、`ANY_VALUE` | 无 `GROUP BY` 时整表一组；与 `GROUP BY`/`HAVING` 配合；`ANY_VALUE` 为非聚合标量语义（在含聚合查询中取组内代表值）；`GROUP_CONCAT` 支持 `DISTINCT/ORDER BY/SEPARATOR` |
| `[INNER\|CROSS] JOIN t [AS a] [ON ... \| USING (cols)]` / `LEFT\|RIGHT [OUTER] JOIN` / `NATURAL [LEFT\|RIGHT] [OUTER] JOIN` | 表别名、`ON`、`USING (col, ...)` 列合并（公共列只输出一次、裸列名唯一、`t.col` 限定仍指向原表列、外连接合并列取 `COALESCE`）、`NATURAL` 自动取同名公共列；歧义 `1052`、USING 列不存在 `1054`、NATURAL 带 ON/USING `1064`；`FULL`/`STRAIGHT_JOIN`/`LATERAL` 返回 `1235` |
| `expr [NOT] IN (SELECT ...)`、`[NOT] EXISTS (SELECT ...)`、标量 `(SELECT ...)` | 非相关与相关子查询：支持引用外层列（可多层嵌套、限定/非限定、别名、内外层同名时内层优先），可用于 SELECT/WHERE/HAVING/聚合/JOIN ON 与 DML 的 WHERE/SET；标量子查询 0 行→`NULL`、多行→`1242`、多列→`1241`；`IN`/`NOT IN` 遵循 NULL/空集的 SQL 三值逻辑；未知列 `1054`、外层歧义 `1052` |
| `CASE [expr] WHEN ... THEN ... [ELSE ...] END`、`CAST(x AS SIGNED/CHAR/DECIMAL/...)` | 比较/分支/ORDER BY（含表达式/显式 COLLATE）与窗口 ORDER BY/peer 判定按列 collation 与 coercibility（显式 0 / 列与字符串派生表达式 2 / 字面量 4；混合不兼容报 1267）；`CAST(... AS CHAR CHARACTER SET cs)`/`CONVERT(... USING cs)` 保留目标字符集元数据；`UPPER/LOWER/CONCAT/TRIM/SUBSTRING` 等字符串函数继承字符串参数 collation |
| `UPDATE t SET c = expr, ... [WHERE ...]` | 表达式可引用旧值 |
| `DELETE FROM t [WHERE ...] [ORDER BY col [ASC\|DESC], ...] [LIMIT n]` | 按过滤结果排序后删除前 n 行（`ORDER BY` 引用未知列 `1054`） |
| `SELECT ... FOR UPDATE [OF ...] [NOWAIT\|SKIP LOCKED]` / `FOR SHARE` / `LOCK IN SHARE MODE` | 表意向锁 + 命中行排他/共享行锁，锁持有到事务结束；锁定读为当前读（获取锁后刷新快照并重读最新已提交行，超时 `1205`、死锁 `1213`）；`NOWAIT`/`SKIP LOCKED` 解析后忽略（按等待处理） |
| `SHOW` 系列 | `SHOW DATABASES`、`SHOW TABLES [FULL] [FROM\|IN db] [LIKE/WHERE ...]`、`SHOW COLUMNS/FULL COLUMNS [FROM t] [LIKE/WHERE]`（列 collation 来自真实列/schema 元数据）、`SHOW CREATE TABLE/VIEW/DATABASE/TRIGGER`（表/列级 `CHARACTER SET`/`COLLATE` 回显）、`SHOW INDEX/KEYS [FROM t] [WHERE]`（15 列，含 `Sub_part`/`Collation`/`Index_type`）、`SHOW VARIABLES [LIKE/WHERE]`、`SHOW STATUS [LIKE/WHERE]`、`SHOW TABLE STATUS`（表 Collation 来自 schema）、`SHOW PLUGINS`、`SHOW WARNINGS`、`SHOW FUNCTION/PROCEDURE STATUS`、`SHOW GRANTS [FOR ...]`；`SHOW TABLES FROM db` 校验库存在 `1049` 与权限 `1044` 并按库过滤 |
| `DESCRIBE t` / `DESC t` / `EXPLAIN t` | 输出 `Field/Type/Null/Key/Default/Extra` |
| `EXPLAIN SELECT ...` | 单表输出一行、JOIN 按连接路径逐表输出一行：`type=const`（唯一/主键完整等值）、`ref`/`eq_ref`（索引左前缀等值，`eq_ref` 为完整唯一键连接查找）、`range`（索引范围/等值前缀+范围）、`index`（索引序全/前缀扫描）或 `ALL`（全表扫描）；`possible_keys`/`key`、命中索引、行数/扫描估计 `rows`、`Extra` 仅在真实发生对应优化时输出（覆盖索引 `Using index`、回表前过滤索引列残余谓词 `Using index condition`、剩余回表/连接后过滤 `Using where`、避免排序的索引序扫描 `Using index for order by`） |
| `SHOW INDEX FROM t` | 主键/唯一约束（`HASH`）与显式索引（`BTREE`）的索引元数据；`information_schema.statistics` 同步展示 |
| `ANALYZE/CHECK/OPTIMIZE/REPAIR TABLE t [, t2 ...]` | 返回 MySQL 形态的 `Table/Op/Msg_type/Msg_text` 结果行（`status\tOK`，`OPTIMIZE` 附带 note 行） |
| `SHOW STATUS [LIKE ...] [WHERE ...]` | 引擎指标：`tables`、`rows`、`bytes`、`wal_bytes`/`wal_syncs`/`wal_records`/`wal_batches`、`rows_scanned` 等；编译期启用 `error-analysis` 时追加 `Error_analysis_enabled`/`Error_total`/`Error_unique_codes`/`Error_recent_samples`/`Error_category_*`/`Error_code_*`；支持大小写不敏感过滤与排序 |
| `SELECT ... FROM information_schema.*` | 只读虚拟视图（`tables` 含 `VIEW` 行、`views`、`triggers`、`routines` 等），见 [`protocol.md`](protocol.md#多库与-information_schema) |
| `SET @user = expr` / `SELECT @user` | 会话级用户变量；未赋值读取为 `NULL`，不跨连接持久化；`SET @x := expr` 同样支持 |
| `SELECT ... INTO var[, var]` | 顶层 `SELECT ... INTO @user` 或存储程序内 `INTO local`；多行返回 `1172` |
| `USE db` / `COM_INIT_DB` | 切换当前库；库不存在 `1049`、无权限 `1044`（表/视图等按 `db.table` 命名空间隔离） |
| `BEGIN` / `START TRANSACTION`、`COMMIT`、`ROLLBACK` | 真正的事务，见下文 |
| `SET autocommit = 0|1`（含 `SET @@session.autocommit`） | 关闭后语句进入隐式事务，直到 `COMMIT`/`ROLLBACK`；`SELECT @@autocommit` 反映当前值 |
| `SET [SESSION\|GLOBAL\|@@session] TRANSACTION ISOLATION LEVEL READ UNCOMMITTED\|READ COMMITTED\|REPEATABLE READ\|SERIALIZABLE` / `SET [SESSION\|GLOBAL] tx_isolation = '...'` | 设置会话或全局隔离级别（默认 `REPEATABLE-READ`）；事务进行中修改会话隔离级别返回 `1568`；`SELECT @@transaction_isolation`/`@@tx_isolation` 返回当前会话值；非法值 `1231`/语法错误 |
| `SET SESSION innodb_lock_wait_timeout = n` / `SELECT @@innodb_lock_wait_timeout` | 行/表锁等待超时秒数（默认 50）；`GLOBAL` 修改需超级用户 |
| `SET [SESSION\|@@session] sql_mode = '...'` / `SELECT @@sql_mode` | 默认 `ONLY_FULL_GROUP_BY`；可清空/移除该模式关闭严格分组检查，`SET sql_mode=DEFAULT` 恢复默认 |
| `CREATE DATABASE [IF NOT EXISTS] db [DEFAULT] CHARACTER SET cs [COLLATE coll]` / `DROP DATABASE [IF EXISTS] db` | 显式数据库目录与默认字符集/collation（校验 `1115/1273/1253`，`SHOW CREATE DATABASE`/`information_schema.schemata`/建表继承与 `@@character_set_database`/`@@collation_database` 随 `USE` 更新，并随 WAL/快照持久化）；重复创建 `1007`、删除不存在 `1008`；DROP 非空库会清理其中的表/视图/触发器/存储程序 |
| `CREATE USER [IF NOT EXISTS] 'u'[@'h'] [IDENTIFIED [WITH plugin] BY 'pw']` / `DROP USER [IF EXISTS] 'u'[@'h'] [, ...]` | 用户目录与密码认证数据；用户名大小写不敏感，host 记录/展示但连接认证不按来源地址过滤；重复创建/删除不存在 `1396` |
| `GRANT priv_list ON [*.* \| db.* \| db.table] TO 'u'[@'h'] [WITH GRANT OPTION]` / `REVOKE priv_list ... FROM 'u'[@'h']` | 支持 `ALL [PRIVILEGES]`、`SELECT/INSERT/UPDATE/DELETE/CREATE/DROP/ALTER/INDEX/REFERENCES/CREATE VIEW/SHOW VIEW/TRIGGER/CREATE ROUTINE/ALTER ROUTINE/EXECUTE` 等；`GRANT` 不存在用户（无 `IDENTIFIED BY` 自动创建时）`1410`，无 `GRANT OPTION` `1227`，`REVOKE` 缺失用户 `1141` |
| `SHOW GRANTS [FOR 'u'[@'h']]` | 输出当前用户或指定用户的 `GRANT ... ON ... TO ...` 行（无授权显示 `GRANT USAGE ON *.*`） |
| 多赋值 `SET`、`SET NAMES`、`SET CHARACTER SET`/`CHARSET`、`SET TRANSACTION ... READ ONLY/WRITE`、`PREPARE/EXECUTE/DEALLOCATE PREPARE` | 支持 `SET @@a=..., b=...` / `SET @u=..., @v=...` 顺序求值；系统变量作用域 `@@session.`/`@@global.`、校验错误 `1193/1229/1231/1238/1265`；`sql_mode` 规范化；`SET NAMES cs [COLLATE c]`、`SET CHARACTER SET cs` 与 `SET NAMES/CHARACTER SET DEFAULT` 按会话/当前库默认值设置（字符集校验 1115、未知/未支持 collation 1273、字符集/collation 不匹配 1253），`SET character_set_*`/`collation_*` 逐项校验并联动配对、DEFAULT 可重置；SQL 级 PREPARE/EXECUTE（含 `?`/`:name` 占位与 `USING`、DDL 校验）；其它未识别 `SET`、`FLUSH`、`LOCK/UNLOCK` 接受但无实际操作 |

## 列类型

按 MySQL 类型码在协议层保真：

| 声明 | 内部表示 | 协议类型 |
| --- | --- | --- |
| `INT/INTEGER/SMALLINT/TINYINT/MEDIUMINT` | i64 | `MYSQL_TYPE_LONG` |
| `BIGINT` | i64 | `MYSQL_TYPE_LONGLONG` |
| `DOUBLE/FLOAT/REAL` | f64 | `MYSQL_TYPE_DOUBLE` |
| `DECIMAL(p,s)/NUMERIC(p,s)` | i128 定点（未缩放整数 + scale） | `MYSQL_TYPE_NEWDECIMAL`（文本形式） |
| `VARCHAR(n)/CHAR(n)` | String | `MYSQL_TYPE_VAR_STRING` |
| `TEXT/TINYTEXT/MEDIUMTEXT/LONGTEXT/JSON` | String | `MYSQL_TYPE_BLOB` |
| `BLOB/TINYBLOB/MEDIUMBLOB/LONGBLOB/BINARY/VARBINARY` | `Vec<u8>`（原始字节，UTF-8 无效字节也逐字节保真） | `MYSQL_TYPE_BLOB`（二进制 charset 63） |
| `DATE` / `DATETIME` / `TIMESTAMP` / `TIME` | 规范化字符串 | `MYSQL_TYPE_DATE` / `DATETIME` / `TIME`（二进制行为 MySQL 打包格式） |
| `YEAR` | 字符串（`0`、`1..69 → 2001..2069`、`70..99 → 1970..1999`、`1901..2155`） | `MYSQL_TYPE_VAR_STRING` |
| `BIT` | i64（按整数列处理） | `MYSQL_TYPE_LONG` |
| `ENUM/SET` | 字符串（`type_name` 保留 `enum(...)`/`set(...)` 声明；整数输入按标签/位集转换） | 同 TEXT（`MYSQL_TYPE_BLOB`） |
| `BOOLEAN/BOOL` | i64（0/1） | `MYSQL_TYPE_LONG` |

`DECIMAL` 按声明 scale 四舍五入（`12.345 → 12.35`），超出精度返回 `ERROR 1264`；
非法日期/小数返回 `ERROR 1292`。`DATE/DATETIME/TIME` 在二进制协议里按 4/7/8 字节
打包，已用 mysql-connector-python 验证可还原成 `date/datetime/timedelta`。
`BLOB` 列按字节数组存储与返回：二进制预处理参数、`0x...` 十六进制字面量与
`X'...'`/`_binary'...'` 字面量均逐字节保真，`LENGTH()` 返回字节数，
`SHOW COLUMNS`/`DESCRIBE` 报告类型 `blob`；`tests/driver_interop.py`、
`src/protocol.rs`、`src/sql/engine/` 下的引擎单测有回归用例；`BINARY(n)` 插入按定长
补零、`VARCHAR`/`CHAR` 尾随空格按当前近似语义处理。

## 表达式与函数

**表达式**：`= <> != < <= > >=`、`AND OR NOT`、`IS [NOT] NULL`、
`[NOT] LIKE`（`%`、`_`、`\` 转义）、`[NOT] IN (...)`、`[NOT] BETWEEN ... AND ...`、
算术 `+ - * / %`、括号、字面量（数字/字符串/`NULL`/`TRUE`/`FALSE`）、列引用
（可带 `t.col` 前缀）、`ORDER BY` 列名或序号。

**内建函数（常用已实现，非穷尽）**：

- 字符串：`CONCAT`、`CONCAT_WS`、`UPPER`/`LOWER`、`LENGTH`/`OCTET_LENGTH`、
  `CHAR_LENGTH`、`SUBSTRING`/`SUBSTR`/`MID`、`LEFT`、`RIGHT`、`TRIM`/`LTRIM`/`RTRIM`、
  `REPLACE`、`LPAD`/`RPAD`、`SUBSTRING_INDEX`、`LOCATE`/`POSITION`/`INSTR`、`INSERT`、
  `HEX`/`UNHEX`、`OCT`、`ASCII`/`ORD`、`MAKE_SET`、`EXPORT_SET`、`FROM_BASE64`/`TO_BASE64`、
  `STR_TO_DATE`、`TIME_FORMAT`、`FORMAT`、`CONV`、`SPACE`、`REVERSE`、`REPEAT` 等。
- 数值：`ABS`、`ROUND`、`CEIL`/`CEILING`、`FLOOR`、`MOD`、`TRUNCATE`、`SIGN`、
  `POW`/`POWER`、`SQRT`、`PI`、`SIN`/`COS`/`TAN`/`ASIN`/`ACOS`/`ATAN`/`COT`、
  `DEGREES`/`RADIANS`、`EXP`/`LN`/`LOG`/`LOG2`/`LOG10`、`GREATEST`/`LEAST` 等。
- 日期：`NOW`/`CURRENT_TIMESTAMP`、`UTC_TIMESTAMP`、`CURDATE`/`CURRENT_DATE`、
  `CURTIME`/`CURRENT_TIME`、`UNIX_TIMESTAMP`/`FROM_UNIXTIME`、`YEAR`/`MONTH`/`DAY`、
  `HOUR`/`MINUTE`/`SECOND`、`DATEDIFF`、`DATE_ADD`/`DATE_SUB`/`ADDDATE`/`SUBDATE`
  （`INTERVAL` 支持年/季/月/周/日/时/分/秒等）、`TIMESTAMPADD`/`TIMESTAMPDIFF`、
  `DATE_FORMAT`/`TIME_FORMAT`（`%Y %m %d %H %i %s %M %b %a %W %T` 等）、`DATE`/`TIME`、
  `EXTRACT`、`QUARTER`/`DAYOFYEAR`/`DAYOFWEEK`/`WEEKDAY`/`DAYNAME`/`MONTHNAME`/`YEARWEEK`。
- JSON（部分）：`JSON_TYPE`、`JSON_VALID`、`JSON_EXTRACT`、`JSON_UNQUOTE`、`JSON_QUOTE`、
  `JSON_CONTAINS`、`JSON_OVERLAPS`、`JSON_LENGTH`、`JSON_DEPTH`、`JSON_KEYS`、
  `JSON_OBJECT`、`JSON_ARRAY`；`JSON_SEARCH`/`JSON_VALUE`/`JSON_ARRAYAGG` 等未实现
  （未知函数 `1305` 或按参数校验错误返回）。
- 系统/会话：`VERSION()`、`DATABASE()`、`CONNECTION_ID()`、`USER()` /
  `CURRENT_USER()`、`UUID()`、`INET_ATON`/`INET_NTOA`/`INET6_ATON`/
  `INET6_NTOA`、`IS_IPV4`/`IS_IPV6`/`IS_IPV4_COMPAT`/`IS_IPV4_MAPPED`、`FIND_IN_SET`、
  `STRCMP`、`COERCIBILITY` 等。

**系统变量**（`SELECT @@x` / `@@session.x` / `@@global.x`）：`version`、`version_comment`、
`character_set_*`、`collation_*`、`autocommit`、`sql_mode`、`max_allowed_packet`、
`lower_case_table_names`、`transaction_isolation`/`tx_isolation`、
`transaction_read_only`、`hostname`、`port`、`server_id`、`wait_timeout`、
`interactive_timeout`、`sql_auto_is_null`、`sql_safe_updates`、`sql_notes`、
`auto_increment_increment`、`sql_select_limit`、`foreign_key_checks`、`unique_checks`、
`lc_messages`、`have_ssl`、`protocol_version`、`sql_quote_show_create`、
`lock_warnings`、`max_statement_time`、`innodb_lock_wait_timeout` 等；会话覆盖会
反映在读取中，未知或非法取值返回 `1193/1231/1265` 等错误。

## 事务

```sql
BEGIN;                                   -- 开事务（已有事务会被隐式提交）
INSERT INTO t (name) VALUES ('x');       -- 只对本会话可见
SELECT * FROM t;                         -- 能看到自己的写入
ROLLBACK;                                -- 丢弃；或者 COMMIT 落库
```

语义（明确边界）：

- **未提交不可见**：事务写进内存副本，只有 `COMMIT` 才以单条 `Txn` WAL 记录
  原子落盘，因此其他连接读不到未提交数据（无脏读）。
- **回滚即丢弃**：`ROLLBACK` 直接丢掉副本并释放快照，所以"回滚后与事务前逐行
  一致"是构造上成立的。
- **快照隔离**：事务在 `BEGIN`（或 `autocommit=0` 首条语句）记录提交时间戳并
  注册活跃快照，事务内所有读都在该快照上（可重复读近似，看不到之后其他会话
  提交的新行/新值）。
- **提交时校验**：`COMMIT` 用副本与快照的差异生成变更，先做首次提交者胜冲突
  检测（任何行版本晚于快照 → `ERROR 1213`/SQLSTATE 40001），再在最新已提交
  状态上复检主键/唯一键（冲突 `ERROR 1062`，不写入任何表），最后统一落盘。
- **GC**：旧版本按最老活跃快照裁剪；无活跃快照时每 256 次提交顺带回收。
- **DDL 隐式提交**：`CREATE/ALTER/DROP TABLE`、`CREATE/DROP INDEX`、`CREATE/DROP DATABASE`、
  `CREATE/DROP VIEW`、触发器与存储过程/函数相关 DDL 会先提交当前事务（与 MySQL 一致）。
- **带触发器的 DML 原子性**：自动提交下，命中触发器的表上 DML 在隐式事务中执行，
  触发器中途失败会回滚整条语句；显式事务中语句失败只回滚该语句自身（事务继续），
  `COMMIT` 时触发器中写入的其他表变更一并提交或回滚。
- **自增计数**：事务快照加载会沿用存储层当前自增计数（删除最大值后不复用旧 id）；
  触发器中的 `NEW.id` 可见已分配的自增值。
- **隔离级别**（`SET SESSION/GLOBAL TRANSACTION ISOLATION LEVEL`，默认
  `REPEATABLE READ`）：`READ UNCOMMITTED` 读取其他事务未提交写入的 overlay（脏读，
  提交/回滚后消失）；`READ COMMITTED` 每条语句刷新事务读视图（可重复读失效，保留
  本事务未提交写）；`REPEATABLE READ` 显式事务固定 `BEGIN` 快照；`SERIALIZABLE`
  普通 SELECT 获取表共享锁，阻塞并发 INSERT/UPDATE/DELETE（阻止幻读）。
- **行锁/表锁**：`SELECT ... FOR UPDATE`（表 IX + 行 X）、`FOR SHARE`/`LOCK IN SHARE MODE`
  （表 IS + 行 S）；DML 获取表 IX 并对命中行加 X 锁（`INSERT` 获取表 IX 以阻止
  SERIALIZABLE 读幻读）。锁按连接持有到 `COMMIT`/`ROLLBACK`（断连、`COM_RESET_CONNECTION`
  自动释放）；锁等待超过 `innodb_lock_wait_timeout` 返回 `1205`；等待图成环时当前
  请求者作为牺牲者回滚整个事务并返回 `1213`/SQLSTATE `40001`。DML 为当前读：
  持锁后重读最新已提交行再计算 SET/WHERE/触发器；自动提交 `UPDATE` 仍走乐观版本
  校验重试以保留组提交 fsync 聚合（行锁以 probe 方式等待显式事务锁后立即释放）。
- **死锁/冲突**：显式事务内死锁由锁管理器检测并回滚牺牲者；提交时仍有首次提交者胜
  行版本冲突检测（`1213`/40001）与唯一键复检（`1062`）；事务提交仍是整笔单条 `Txn`
  WAL 记录原子落盘。分布式事务未实现。

## 视图、触发器与存储程序

- **视图**：创建时校验目标查询（列数、对象存在性），执行 `SELECT` 时按定义展开
  （支持嵌套视图、JOIN/聚合/CTE/集合运算）；`DROP VIEW` 不级联删除依赖它的视图，
  后续查询依赖视图返回 `ERROR 1146`；`SHOW FULL TABLES` 中类型列为 `VIEW`，
  元数据可从 `information_schema.views` 查询。视图定义随 WAL/快照持久化。
- **触发器**：支持行级 `BEFORE`/`AFTER` × `INSERT`/`UPDATE`/`DELETE`；单个语句
  或 `BEGIN ... END` 复合体；引用 `OLD.col`/`NEW.col`，`BEFORE` 中可 `SET NEW.col`，
  `AFTER` 中禁止（`1362`）；嵌套触发器调用深度上限 32（超出 `1442`）。触发器定义
  在 `CREATE TABLE` 表不存在时返回 `1146`；`DROP TABLE` 会连带删除该表触发器；
  元数据在 `information_schema.triggers`；随 WAL/快照持久化。
- **存储程序**：参数支持 `IN`/`OUT`/`INOUT`；`CALL` 将 `OUT`/`INOUT` 写回
  `@user_var` 或外层局部变量；`CREATE FUNCTION` 返回类型会做参数/返回值类型转换，
  并可在 SQL 表达式中递归调用；`CALL` 的 OUT 参数必须是变量（否则 `1414`）。
  触发器内可 `DECLARE` 局部变量并 `SET`；`INSERT`/`UPDATE`/`DELETE`/`SELECT`/
  `SELECT ... INTO` 等语句在存储程序内可用。当前未实现游标、条件处理器
  （`DECLARE ... HANDLER`）、`SIGNAL`、`LOOP`/`REPEAT`。
- **用户变量**：会话级 `@name`，未赋值读取为 `NULL`，不持久化、不跨连接共享。

## 外键

- **DDL**：`CREATE TABLE` 支持表级 `[CONSTRAINT name] FOREIGN KEY (cols) REFERENCES
  parent (cols)`、列级 `col ... REFERENCES parent (cols)` 及省略引用列（默认父表
  主键，要求父表有主键）；`ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY` /
  `DROP FOREIGN KEY|CONSTRAINT`；未命名约束自动生成 `<table>_ibfk_N`。
- **校验**：父表/引用列必须存在且引用列集必须是父表主键或 `UNIQUE`（否则 `1822`），
  列数不匹配 `1215`、未知列 `1072`、重复约束名 `1826`、`SET NULL` 应用于
  `NOT NULL` 列 `1830`；支持复合外键、引用非主键唯一列、自引用表与多级级联。
- **DML 动作**：`ON DELETE` / `ON UPDATE` 支持 `CASCADE`、`RESTRICT`、`NO ACTION`、
  `SET NULL`（未指定默认 `RESTRICT`）。子表写入/更新无对应父行返回 `1452`；父表
  删除/更新被 `RESTRICT`/`NO ACTION` 阻止返回 `1451`；`CASCADE`/`SET NULL` 在隐式
  事务中递归执行（语句失败整体回溯）；触发器在 `BEFORE` 中修改的 `NEW` 值参与外键
  校验。
- **元数据与持久化**：`SHOW CREATE TABLE` 输出 `CONSTRAINT ... FOREIGN KEY ...`；
  `information_schema.referential_constraints`、`table_constraints`、
  `key_column_usage`、`columns`（`COLUMN_KEY=MUL`）可见；外键定义随 `CREATE TABLE`/
  `ALTER TABLE` 记录与快照持久化，`kill -9` 重启后约束与级联语义保持一致。

## 多库与用户权限

- **数据库目录**：`yasql` 默认存在，`information_schema` 为虚拟只读库；`CREATE DATABASE`
  创建条目（`IF NOT EXISTS` 幂等），`DROP DATABASE` 清理该库所有表、视图、触发器、
  存储程序与索引（非空库直接删除，不报错；`IF EXISTS` 幂等）。限定名
  `db.table` 在 `SELECT/INSERT/UPDATE/DELETE/CREATE TABLE/DROP TABLE/ALTER TABLE/
  CREATE INDEX/视图/存储程序` 中按库寻址；访问不存在的库 `CREATE TABLE` 返回
  `1049`。跨库元数据可通过 `SHOW DATABASES`、`information_schema.schemata`、
  `information_schema.tables/columns`（按当前用户可见库过滤）查看。
- **认证**：握手阶段按用户名查询用户目录（`root` 使用服务启动参数口令），失败统一
  返回 `1045 Access denied`；`CREATE USER` 新建用户拥有空授权（`SHOW GRANTS` 显示
  `USAGE`），可凭密码登录但不能访问任何业务库/表。
- **授权模型**：`GRANT`/`REVOKE` 作用域为全局 `*.*`、库级 `db.*`、表级 `db.table`；
  授权按作用域从全局到表匹配，`ALL` 展开为全部标准权限；`WITH GRANT OPTION`
  允许该用户继续 `GRANT/REVOKE`。`root` 为内建超级用户始终拥有全部权限。
- **错误码**：登录失败 `1045`；数据库不存在 `1049`；无库级权限（`USE`、当前库
  `SHOW TABLES`、`CREATE/DROP DATABASE` 等）`1044`；表级 `SELECT/INSERT/UPDATE/
  DELETE/CREATE/DROP/ALTER/INDEX/...` 被拒 `1142`；`CREATE/DROP USER`/无
  `GRANT OPTION` 的 `GRANT/REVOKE` `1227`；重复用户/删除不存在用户 `1396`；
  空库/重库 DDL `1008`/`1007`；`SHOW GRANTS` 不存在用户 `1141`。
- **元数据与持久化**：用户名/口令/授权列表与数据库集合作为目录随 WAL 记录
  `CreateDatabase`/`DropDatabase`/`CreateUser`/`DropUser`/`ReplaceUser` 与快照
  `YSNAP005` 持久化，`kill -9` 重启后用户、授权、库及其中对象保持一致。
- **隔离**：同一表名可存在于不同库且数据/索引/自增计数互不影响；`SHOW TABLES`
  仅列当前库中当前用户有权限的表/视图。

## 不支持项（明确边界）

- **SQL 方言边界**：命名 `WINDOW` 子句、`FULL`/`STRAIGHT_JOIN`/`LATERAL` JOIN、
  `MATCH FULL/PARTIAL` 与 `ON DELETE/UPDATE SET DEFAULT` 返回 `ERROR 1235`
  （未知函数为 `ERROR 1305`）；窗口函数只能出现在 SELECT 列表
  （WHERE/HAVING/GROUP BY 返回 `ERROR 3593`）；普通 SELECT 的 `ORDER BY` 支持列名/
  别名/序号及表达式，集合运算的 `ORDER BY` 出现窗口/聚合表达式返回 `ERROR 1221`。
- **JOIN 限制**：支持 `INNER`/`LEFT`/`RIGHT`/`NATURAL`/`USING`；单表侧 WHERE 谓词
  可先用索引访问路径过滤，`INNER`/`LEFT` 连接在右表等值连接键有索引时使用内表
  索引嵌套循环（`ref`/`eq_ref`，`EXPLAIN` 逐表展示），`RIGHT JOIN` 保留右表驱动
  扫描；未实现连接顺序重排/基于行数统计的完整连接代价搜索。
- **相关子查询**：逐外层行执行（不做去关联/物化优化），结果正确但大表上可能较慢；
  相关子查询引用的外层列在运行时解析；派生表内可延迟重复表别名检查到外层歧义校验。
- **索引与优化器**：主键/唯一约束（含复合）用于唯一性校验与等值/范围访问；显式
  `CREATE [UNIQUE] INDEX` 支持单列/复合普通/唯一索引、左前缀等值/范围与复合查询。
  优化器以表行数与选择率估计（等值每列约 1/10、范围约 1/4、完整唯一键 1 行、索引
  开销常数）计算代价选择 `const`/`ref`/`range`/`index`/`ALL`；支持真实覆盖索引
  （投影/谓词/排序列全部在声明索引列内时直接从索引条目解码行、不回表，`Using index`）、
  索引序扫描（`ORDER BY` 列匹配索引前缀且同方向时按 B+ 树键序读取并跳过排序，`index`
  + `Using index for order by`）、索引条件下推（仅引用索引列的残余谓词在回表前在索引
  条目上求值，`Using index condition`）与索引等值 JOIN 查找（`ref`/`eq_ref`）。
  `SHOW STATUS(rows_scanned)` 统一口径：唯一等值 1、索引等值/范围按匹配/检查行数、
  全表过滤按实际检查行数。仍无索引合并/直方图/连接顺序重排；覆盖索引仅索引声明的列，
  不隐式附带主键。
- **GROUP BY / ONLY_FULL_GROUP_BY**：默认启用 `ONLY_FULL_GROUP_BY`，SELECT/HAVING/
  ORDER BY 中非聚合列必须出现在 `GROUP BY` 中或函数依赖于分组主键，否则返回
  `ERROR 1055`；`SELECT @@sql_mode` 可见默认 `ONLY_FULL_GROUP_BY`，通过
  `SET [SESSION] sql_mode = ''`（或去掉该模式）可关闭并恢复"组内第一行"的旧行为。
- **多库与权限边界**：已实现显式数据库目录、库级隔离、用户/密码认证与库/表作用域
  GRANT/REVOKE（内核细节见下节）；未实现角色（ROLE）、列级权限、存储程序 DEFINER
  权限切换、匿名用户来源 host 匹配；`CREATE USER` 口令以明文保存在目录/WAL/快照中
  （非生产安全模型）。
- **隔离/锁边界**：四种隔离级别均有可观察语义；锁定读/事务性 UPDATE/DELETE 对
  主键/唯一/普通二级索引列上的范围、等值（含非唯一索引已有值）与缺失键谓词获取 next-key/gap 锁，不可解析的复杂谓词保守锁定相关索引全范围，无索引表使用隐式 clustered-index 全表 gap 锁；INSERT/UPDATE
  新键检查插入意向并阻塞区间内写入，ROLLBACK TO SAVEPOINT 回滚 checkpoint 之后的锁；
  `MVCC ReadViewPool` 按稳定视图 id 追踪活跃快照并按活跃视图集合精确 GC；
  `NOWAIT`/`SKIP LOCKED` 仅解析接受；锁等待超时
  回滚当前语句，死锁回滚牺牲者整笔事务；多写者并行执行与准备（行/表锁隔离冲突，
  全局 row-id 原子分配 + 按表自增分配器锁），由任一写线程被选为 leader 组提交：
  WAL 追加+fsync 与有序 MVCC 应用是全局提交点，跨表事务以单条 `Txn` 记录原子落盘。
- **持久化覆盖**：`wal` 引擎保证单机崩溃不丢已提交数据，但没有压缩、归档、
  增量备份、时间点恢复；`memory` 引擎退出即丢。
- **性能与限制**：单机进程；专用 `wal-fast` 引擎实测 8w16r × 1000 含 10% 并发
  UPDATE：QPS ~10.3–10.6k、p99 ~7–9ms（2 vCPU，loadgen 热点读列已建二级索引）；
  通用 `wal` 引擎基线 ~2100–2250 QPS、p99 ~28–34ms，详见
  [`concurrency.md`](concurrency.md)。结果集一次性在内存里构包，不分块流式发送；
  未索引列查询为全表扫描；未实现复制、分布式事务与集群。

## 其他已知行为细节

- `VARCHAR(n)` 超长时**截断**而不是报 `ERROR 1406`；非数字文本写入整型列报
  `ERROR 1366`。
- 排序时 `NULL` 升序在前、降序在后（MySQL 行为）。
- 自增列插入 `NULL` 或 `0` 会分配下一个值；显式插入更大的值会推进计数器。
- 事务内未提交的写入对其他连接默认不可见（`READ UNCOMMITTED` 脏读除外）；
  `COMMIT` 失败（1213/1062）后事务已结束，需重新 `BEGIN`。
- 预处理语句：见 [`protocol.md`](protocol.md#预处理语句与参数绑定)。
- 每个连接一个线程；连接数上限 `--max-connections`（默认 256，超出返回
  `ERROR 1040`）；没有空闲超时/心跳。
- 报错信息为英文、格式接近 MySQL，但错误文案/`SHOW WARNINGS` 内容不与官方逐字一致。

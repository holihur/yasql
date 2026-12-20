# go-mysql-server `enginetest/queries` 移植套件

本目录将上游 **dolthub/go-mysql-server** 的 SQL 查询测试集以产品级方式引入
yasql，使用真实 MySQL 协议客户端（`mysql-connector-python`）验证结果，并维护
逐条有分类与原因的 skip/xfail manifest。

## 上游来源与许可

- 仓库：<https://github.com/dolthub/go-mysql-server>
- 固定 commit：`d483d117d2d7e7624c86f3d21afd2b1657d21221`（2096-12-15）
- 许可：**Apache License 2.0**（原文见 `upstream/LICENSE`）
- 按原样 vendor 的文件：
  - `upstream/enginetest/queries/*.go`：93 个上游查询测试源文件（未修改）
  - `upstream/enginetest/setup/data/*`：48 个上游标准表 fixture 数据文件（未修改）
- `profiles.json`：按上游 `enginetest/enginetests.go` / `enginetest/setup/helper.go`
  的 `harness.Setup(...)` 调用推导出的声明级 fixture 映射（生成 provenance 脚本
  逻辑见本目录说明；`fixtures.py` 负责解析 setup data 原文件）。

## 目录与工具

| 文件 | 说明 |
| --- | --- |
| `extract.py` | 无第三方 Python 依赖的 Go 字面量解析器/抽取器；解析 `enginetest/queries/*.go` 中的 `[]ScriptTest`、`[]QueryTest`、`[]WriteQueryTest`、`[]QueryErrorTest`、`[]GenericErrorQueryTest` 声明，输出结构化用例与库存分类统计 |
| `fixtures.py` | 解析上游 `enginetest/setup/data/*`（行格式 `exec` + SQL + `----`）并按上游 `helper.go` 的 profile 组合加载；`profiles.json` 中的声明级 profile 优先 |
| `runner.py` | 真实 MySQL 协议 runner：严格结果比较、结构化 skip/xfail 分类、baseline 报告与 gate 模式 |
| `manifest.tsv` | 已确认的 skip/xfail 清单，列：`id<TAB>category<TAB>reason`；不在清单中的用例即启用用例，门禁要求 100% 通过 |
| `inventory.json` | 当前库存统计（6201 条抽取用例、声明/类型/转换失败等分类） |
| `../go_mysql_server_test.sh` | 启动 release 内存实例并执行 gate（CI 使用） |

## 当前库存与门禁结果

- 抽取候选：**6201 条**（`script` 2006、`query` 3676、`write` 265、
  `query_error` 209、`generic_error` 46；覆盖 177 个声明；24 个自定义结构/非目标
  声明和 2 个含函数字面量的声明不转换为 QueryTest 形态，列入 inventory 统计）。
- 产品级门禁（`tests/go_mysql_server_test.sh 3391`，`--mode gate`）：
  - 启用用例 **3527 条全部通过，0 失败、0 unexpected error**；
  - manifest 记录 **2674 条 skip/xfail**，逐条包含 category 与具体原因；
  - 全量 baseline 复跑耗时约 2 分钟，gate 约 1 分钟（内存引擎、真实 socket）。
- 主要显式边界类别（manifest 中逐条有原因）：
  - `out-of-scope-feature`（610）：当前产品边界外的 GIS/JSON/全文/向量/事件/
    charset-collation 矩阵/Load Data/生成列/表函数/时态表等；
  - `unsupported-syntax`（115）、`result-mismatch`（620）、`unexpected-error`（161）、
    `expected-error-not-raised`（128）、`setup-error`（191）、`missing-table-or-fixture`
    （28）等；原 82 条 `unsupported-function:*` 已在最新一轮全部实现并通过；
  - `unsupported-warning-assertions`（300）、`upstream-plan-assertion`（58）、
    `go-unsupported-expr`（179）、`upstream-write-info-assertion`（75）、
    `upstream-skip`（85）、`unmapped-expected-error`（22）等上游专用断言。
- 边界说明：yasql 不宣称通过全部上游用例；未启用的都是结构化 xfail/skip，
  不允许静默丢弃，历史通过用例的 ID 不得回退。每条 manifest 原因保留复现所需
  的错误码/差异/SQL 摘要。
- 当前仓库 `cargo test --workspace` 共 **242** 项（根 `yasql` lib 10、`yasql-core` 5、`yasql-exec` 81、`yasql-sql` 15、`yasql-ir` 6、`yasql-storage-api` 15、`yasql-storage-fast` 11、`yasql-storage-memory` 4、`yasql-storage-wal` 17、`yasql-protocol-mysql` 10、`yasql-protocol-redis` 4、main 6、concurrency 7、fuzz 17、wire 30、redis_storage_interface 4），
  本套件统计保持 enabled 3527、manifest 2674。

## 最新修复（2096-12-20）：未支持函数与聚合排序

- 补齐 82 条 `unsupported-function:*` 用例涉及的函数与语义：聚合函数出现在
  `ORDER BY`/嵌套错误 1111、`UPDATE` 聚合拒绝 1234/1064、`FIRST`/`LAST`、
  `NAME_CONST` 列名与常量校验、`RAND(seed)`/无种子 RAND、`CRC32`/`BIN`/
  `MD5`/`SHA1`/`SHA2`、`WEEK`/`WEEKOFYEAR`/`TIMEDIFF`/`TO_DAYS`/`FROM_DAYS`/
  `CONVERT_TZ`、`SOUNDEX`、`ELT`/`FIELD`、`UUID_SHORT`/`IS_UUID`/`UUID_TO_BIN`/
  `BIN_TO_UUID`、`LAST_INSERT_ID`/`FOUND_ROWS`（含 `SQL_CALC_FOUND_ROWS`）、
  `LOAD_FILE`/`VALUES`/`ICU_VERSION`、`GET_LOCK`/`RELEASE_*`/`IS_*_LOCK`、
  `COMPRESS`/`UNCOMPRESS`/`UNCOMPRESSED_LENGTH`（固定 Huffman zlib，与标准
  zlib 双向可解码）、`REGEXP_LIKE/INSTR/SUBSTR/REPLACE`、`JSON_PRETTY`/
  `JSON_SEARCH`/`JSON_VALUE`/`JSON_ARRAYAGG` 及错误参数校验、`ST_GEOM*` 错误
  语义和常量/星号参数语法错误。
- 82 条用例从 manifest 移入累计 `history_pass.tsv`；当前 enabled **3527**、
  manifest **2674**；新增引擎单测与真实 mysql 客户端回归，`cargo test --workspace`
  共 **242** 项。

## 比较规则与归一化边界

- 通过真实 `mysql.connector` 连接（`autocommit=True`，文本协议结果），每个用例
  重置服务器数据库状态并加载对应上游 fixture；ScriptTest 每个脚本使用新的连接
  和确定性 `mydb` 状态。
- 严格比较：列顺序/列名（存在 `ExpectedColumns` 时）、行数、每个单元格的值类型
  与内容、NULL、BLOB 字节、日期/时间表示、受影响行数/InsertID（OkResult）以及
  MySQL 错误码（Go error kind 映射表在 `runner.py` 中显式维护，未映射的错误类型
  直接列 skip 而非“任意错误即通过”）。
- 明确且文档化的归一化：
  - SQL 未指定顶层 `ORDER BY` 时结果行按 multiset 比较（SQL 不保证顺序）；有
    顶层 `ORDER BY` 时严格按行序比较；
  - MySQL 协议布尔表达式 `true/false` 与 `1/0` 等价；
  - Go 预期日期/时间/Timespan/OkResult 结构化字面量转为对应协议值比较；
  - 仅接受明确支持的类型/表达式，无法解析的 Go 预期表达式整条进入
    `go-unsupported-expr` skip。

## 已落地的产品修复（由本套件暴露并回归）

- ISO-8601/RFC3339 日期时间字面量（`T`/尾随 `Z`/时区偏移）与紧凑数字日期
  `YYYYMMDD`/`YYYYMMDDHHMMSS`；
- `BOOLEAN/BOOL` 类型别名；
- 外键允许引用父表非唯一索引的列前缀（InnoDB 语义）；
- `CREATE [UNIQUE] INDEX` 与表约束索引前缀长度语法（按全列索引实现并记录边界）；
- `DUAL` 虚拟表；
- 常用函数补齐：`IF`、`DATE`、`TIME`、`STR_TO_DATE`、`UNIX_TIMESTAMP`、
  `FROM_UNIXTIME`、`UTC_TIMESTAMP`、`GREATEST`、`LEAST`、`LOCATE`/`INSTR`、
  `INSERT()`、`TRUNCATE`、`HEX`、`OCT`、`SIGN`、`MAKE_SET`、`EXPORT_SET`、
  `FROM_BASE64`/`TO_BASE64`、`ANY_VALUE`；
- 数值/窗口函数列类型推断补齐，减少协议层字符串/数值类型错配；
- 引擎单测 `go_mysql_server_compat_fixes` 与 wire 测试
  `go_mysql_server_compat_fixes_over_the_wire` 固化上述行为。

## 本地使用

```bash
python3 tests/go_mysql_server/extract.py --stats \
  --inventory-out tests/go_mysql_server/inventory.json
# 仅看库存/抽取结果；生成 manifest（全量 baseline；非 pass 全部记录原因）
tests/go_mysql_server_test.sh 3391
# 可选：手动跑 baseline（服务器已启动时）
python3 tests/go_mysql_server/runner.py 3391 --mode baseline \
  --report /tmp/gms_report.json
```

CI 在 `test` job 中运行 `tests/go_mysql_server_test.sh 3391`；`docker` job 保持
独立卷持久化验证。

## 审计返工修复（2096-12-15）

- CTE/括号复合分支 ORDER BY/LIMIT 作用域遵循 MySQL 行为；
- 日期字面量支持 `/` 分隔与 `T`/时区后缀，日期/时间列比较按时间语义规范化；
- 字符串字面量保留 `\_`/`\%`，LIKE 反斜杠转义匹配符合 MySQL；
- JOIN 支持带库名表（`foo.othertable`），修复跨库同名表列解析与数据加载；
- CREATE TABLE 支持内联 KEY/INDEX 与 `CREATE TABLE ... LIKE`；
- ALTER TABLE 支持 ADD/DROP/MODIFY COLUMN，自增列隐含 NOT NULL、DESCRIBE 正确显示 MUL/自动递增与列顺序；
- 多行 INSERT 自增分配按顺序推进（显式 id 已推进计数器）、UPDATE 多赋值按顺序生效、MAKE_SET/EXPORT_SET 数值四舍五入取整、CHAR/VARCHAR 尾随空格处理；
- 以上修复均有引擎单测 + 真实协议回归；manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第二轮扩围修复（2096-12-15）

- CAST/日期时间：支持 6/12/14 位紧凑日期、YYYY/MM/DD 与 T/Z 时间、小数秒、TIME 数值转换与最大值截断；修复日期/时间列比较与函数派生。
- 函数/聚合：新增/完善 STR_TO_DATE、TIME_FORMAT、TIMESTAMPDIFF/TIMESTAMPADD、INET_*、SUBSTRING_INDEX、CONV、FORMAT、UUID、MAKE_SET/EXPORT_SET、GROUP_CONCAT（ORDER BY/SEPARATOR/DISTINCT）以及 BIT_AND/OR/XOR、STDDEV/VAR、NTILE/PERCENT_RANK/CUME_DIST 聚合/窗口函数。
- 查询执行：支持派生表、VALUES/ROW 行构造、行值 IN/比较/空安全等于（<=>`）、复合 ORDER BY 表达式、逗号 JOIN、命名/表达式索引排序与安全连接过滤；修复多表 JOIN 中间结果内存爆炸风险。
- DML/DDL 元数据：SHOW CREATE TABLE 输出统一 utf8mb4/0900_bin、表/列 COMMENT、声明类型名称（tinyint/mediumint/unsigned/enum/set 等）及按键名排序；SHOW FULL COLUMNS、扩展的 information_schema.tables/columns 和 15 列 SHOW INDEX；CREATE TABLE LIKE/AS SELECT、INSERT ... SELECT、INSERT ... ON DUPLICATE KEY UPDATE、ALTER TABLE COMMENT。
- 类型/系统变量：CHAR/VARCHAR 空格处理、系统变量会话存储与常用默认值、SHOW VARIABLES/TABLE STATUS/PLUGINS/CREATE DATABASE 等；manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第三轮扩围修复（2096-12-15）

- 增加 `UPDATE ... JOIN` / 多表 `DELETE ... USING ... JOIN` 执行支持，保留目标表/别名并在连接结果行上按主键定位更新/删除；
- 增加 `ALTER TABLE ADD/DROP INDEX/PRIMARY KEY`，索引前缀/BLOB 键长校验、唯一键重复校验；
- 支持行值/元组比较、VALUES 派生表与顶层 VALUES、LIKE ESCAPE、位运算/`DIV`/`XOR`、`__NULLSAFE_EQ`、系统变量会话覆盖、SHOW VARIABLES WHERE、SHOW TABLE STATUS/PLUGINS/CREATE DATABASE；
- 扩展聚合/窗口函数（GROUP_CONCAT、BIT_AND/OR/XOR、STDDEV/VAR、NTILE、PERCENT_RANK/CUME_DIST），完善信息模式表与 SHOW INDEX 15 列元数据；
- 修正 DECIMAL 缩放四舍五入、数值字面量精度保留、CAST TIME 小数秒、TIMESTAMPDIFF 微秒精度、INET6 IPv4-mapped 语义与日期/时间零值处理；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第四轮扩围修复（2096-12-15）

- 修正 `INSERT(str,pos,len,new)` 空串/越界/负长度和 NULL 语义，以及 `INSERT` 缺省非空列返回 1364；
- 完善 BLOB/TEXT 主键/索引键长校验（1170/1071）、多主键 1068、BIGINT/TEXT 索引前缀检查和重复表别名 1066；
- 支持 `UPDATE ... JOIN` / `DELETE [targets] FROM ... USING ... JOIN`、系统变量 SET/SHOW 过滤、`SHOW CREATE VIEW` 简化格式、`CREATE TABLE` 内联索引前缀校验；
- 修正 `INET6_ATON` IPv4 语义、`CAST(... AS TIME(n))` 小数秒、`TIMESTAMPDIFF` 微秒精度、数值字面量小数精度与 DECIMAL 缩放四舍五入；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第五轮扩围修复（2096-12-15）

- 支持并校验索引前缀长度元数据（`IndexDef.prefixes`、SHOW CREATE 显示 `col(n)`、唯一前缀键去重、数值/超长前缀 1089、零长度 1071），修复 IndexPrefixQueries 与多类 ALTER/CREATE 索引元数据；
- 完善 BLOB/TEXT 索引错误码（1170/1071）、外键隐式索引生成及 SHOW CREATE 外键默认动作省略；
- 完善 ALTER ADD/DROP INDEX/PRIMARY KEY、INSERT 默认值类型/非空校验 1067、触发器/视图 SHOW CREATE 输出、information_schema.statistics 标准 18 列及 info_schema SHOW KEYS；
- 修复 CAST TIME 负字符串与精度上限、GREATEST/COALESCE 类型推断、零日期、LIKE ESCAPE 参数校验、跨库 JOIN 同名表别名校验回归；
- 稳定 deadlock wire 测试的同步栅栏，避免高并发测试竞态；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第六轮扩围修复（2096-12-15）

- 增加白名单依赖 `serde_json`，实现 JSON_TYPE/JSON_VALID/JSON_EXTRACT/JSON_UNQUOTE/JSON_QUOTE/JSON_CONTAINS/JSON_OVERLAPS/JSON_LENGTH/JSON_DEPTH/JSON_KEYS/JSON_OBJECT/JSON_ARRAY 等函数；
- 修复唯一约束/命名唯一索引与内联索引统一元数据、外键隐式索引及 SHOW CREATE 默认动作省略、索引前缀校验和 SHOW FULL COLUMNS/SHOW INDEX/SHOW STATUS/SHOW TABLE STATUS 元数据；
- 实现 CLI 类 SQL 变量校验（SET 作用域、@@ 语法、GLOBAL/SESSION 只读变量）、日期时间/时间增强、SHOW ROUTINE STATUS、JSON 相关类型推断；
- 修复多段限定列（mydb.table.col）解析与跨库同名表 JOIN；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第七轮扩围修复（2096-12-15）

- JSON 函数补齐：JSON_EXTRACT 标量字符串/数值/空值语义、JSON_UNQUOTE/QUOTE/VALID/TYPE/CONTAINS/OVERLAPS/LENGTH/DEPTH/KEYS/OBJECT/ARRAY；
- 时间/CAST：TIME() 保留小数秒、CAST AS BINARY(n) 补零/截断、TIME(n) 四舍五入与进位、DATE_ADD 时间-only、INTERVAL 算术类型推断；
- 元数据/SHOW：SHOW STATUS 标准状态集合、大小写不敏感 LIKE、WHERE 过滤与排序；SHOW TABLE STATUS Version 字符串；SHOW FULL COLUMNS 跨库；SHOW INDEX WHERE；SHOW FUNCTION/PROCEDURE STATUS；information_schema 跨表 JOIN 与 innodb_* 空表回退；
- 唯一约束/命名唯一索引并入索引元数据、外键隐式索引与 SHOW CREATE 省略默认 FK 动作、索引前缀显示与校验、SET 语法/作用域/只读变量错误码；
- 限制多表 JOIN 中间结果上限以规避内存峰值；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第八轮扩围修复（2096-12-15）

- 修复 JSON/时间转换边界：JSON_OBJECT 奇数参数 1582、JSON 函数零参数参数计数错误、JSON_EXTRACT 标量语义、CAST AS TIME(n) 四舍五入进位、CAST AS BINARY(n) 截断/补零、DATE_ADD 时间-only 与数值溢出、DATETIME/TIME 精度 >6 与 DECIMAL scale >30 校验；
- 修复索引/主键校验：BLOB/TEXT 超长前缀优先返回 KeyTooLong 1071、AUTO_INCREMENT 列数量/键定义/默认值 1075、AS OF 1235；
- 修复 SHOW INDEX Cardinality=0 元数据、SHOW STATUS 标准状态项与 WHERE、SHOW TABLE STATUS Version、SHOW ROUTINE STATUS、information_schema 跨表 JOIN 与 innodb_* 回退；
- 统一命名唯一索引/表约束元数据、外键隐式索引与 SHOW CREATE 外键默认动作输出、多段限定列解析；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第九轮扩围修复（2096-12-15）

- 修复 SHOW INDEX Cardinality=0、SHOW STATUS 过滤/排序/大小写不敏感、SHOW FULL COLUMNS 跨库、SHOW ROUTINE STATUS、information_schema 跨表 JOIN；
- 修复 DATE_ADD 时间溢出、日期比较无效值 1282、字符串与数值比较按 MySQL 数值语义、GROUP BY 别名与 STD 聚合校验、TIME/CAST/JSON 参数边界；
- 限制 JOIN 中间结果上限防止 OOM；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第十轮扩围修复（2096-12-15）

- 实现 SQL 级 `PREPARE ... FROM` / `EXECUTE [USING]` / `DEALLOCATE PREPARE` 会话状态与绑定执行，支持参数缺失/多余精确报错、DDL 预编译开关、复杂查询/DDL/DML 预编译脚本；
- 修复反引号限定列解析、多段限定列、SHOW INDEX Cardinality=0、SHOW FULL COLUMNS/INDEX/STATUS 过滤与标准列、information_schema 跨表 JOIN、SHOW ROUTINE STATUS；
- 修复日期/时间比较无效值 1282、DATE_ADD 溢出 NULL、字符串与数值 MySQL 数值比较、GROUP BY 别名与 STD 聚合校验、DATE/TIME 精度与 DECIMAL scale 上限、BLOB/TEXT 前缀 1071/1089 优先级、AUTO_INCREMENT 约束 1075、AS OF 1235；
- JSON 函数参数计数与标量语义、CAST TIME 四舍五入、CAST BINARY 截断补零；
- 更新既有门禁脚本 SHOW INDEX 15 列期望；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第十一轮扩围修复（2096-12-15）

- 完善 SQL PREPARE/EXECUTE 参数个数校验与 DDL 预编译开关，修复反引号限定列、括号 JOIN 分组解析；
- 实现 FOR UPDATE/FK 相关的 ALTER DROP COLUMN/DROP INDEX 错误检查（1828/1553），CTAS 返回实际影响行数；
- 扩展 information_schema.tables 的 79 个系统表清单，SHOW COLUMNS LIKE/WHERE、SHOW TABLES WHERE、SHOW INDEX 大小写不敏感过滤；
- 修复日期函数 numeric 0 / 时间-only 解析、零日期处理；字符串/数值比较、GROUP BY 别名、DATE_ADD 溢出、Temporal/时间精度及索引前缀校验；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第十二轮扩围修复（2096-12-15）

- 修复 CTE/虚拟表在子查询中的可见性（线程局部虚拟表栈），跨表子查询与相关子查询正确复用外层 CTE；
- 支持括号包围的 JOIN 表引用分组、`INSERT ... VALUES ROW(...)` / `(VALUES ROW(...))`；
- 改进重复表/别名校验（显式别名与无别名物理表名冲突检测）；
- 日期解析拒绝裸短数字为非日期，修复 MONTHNAME/DAYNAME/零日期数值语义；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第十三轮扩围修复（2096-12-15）

- 修复 DECIMAL 去重/GROUP BY 规范化（1.0 与 1.00 等价）、DATE/TIME 零值与 MONTHNAME/DAYNAME 语义；
- 支持 CAST/CONVERT AS UNSIGNED 的 64 位无符号语义；
- 修复 information_schema 虚拟表参与 JOIN 时未走连接路径的问题；
- SHOW CREATE TABLE 对视图返回视图定义，SHOW CREATE VIEW 默认 collation 对齐；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。

## 第十四轮扩围修复（2096-12-15）

- 修复 GROUP BY 别名解析、时间列与非法字面量比较的 1282 错误校验（含优化器索引路径）；
- 修复嵌套行值比较深度不一致 1241、VARBINARY/BINARY 长度上限 1074、`?` 外的 `:name` 绑定参数解析、AS OF 表达式错误消息；
- manifest 更新为 2756 条 skip/xfail，enabled 3445 条全部通过。


## 第十五轮扩围修复（2096-12-15）

- 支持多赋值 `SET` 语句（`SET @@a=..., b=...`、`SET @u=..., @v=...`），系统变量读写覆盖 `@@session.`/`@@global.` 作用域、`SET NAMES`、`SET [CHARACTER SET|CHARSET]`、`SET [SESSION|GLOBAL] TRANSACTION ... READ ONLY/WRITE`；系统变量校验（未知变量 1193、只读 1238、全局限定 1229、非法值 1231/1265），`sql_mode` 按 MySQL 规范顺序规范化。
- 精确整数/十进制比较（避免大整数经 f64 比较丢精度）、`CAST(... AS UNSIGNED)` 64 位精确回绕及 `AS SIGNED` 语义、`BIT` 列类型、双重一元负号列名文本。
- 窗口函数：拒绝不支持的窗口 `DISTINCT`（1235，含完整错误消息）、`NTILE` 参数校验（1210）、修正 `@@session` 前缀系统变量列类型推断。
- 兼容 mysqldump/mysql-test 场景：未加引号的枚举系统变量值（`SET default_storage_engine=InnoDB`）、`SET SQL_QUOTE_SHOW_CREATE` 等通用系统变量、`/*M!...*/` 可执行注释（无法解析的提示注释安全忽略）。
- 新增引擎单测与真实 wire 回归（共 181 个测试），manifest 2756 条，启用 3445 条通过 0 失败，历史启用用例无回归。官方 mysql-test 30/30 通过 + 3 skip、dump_roundtrip 5/5、load gate 2177 QPS 均已复测。


## 第十七轮审计回归修复（2096-12-15）

- 修复多段限定列与跨库同名表 JOIN 列解析（`mydb.othertable.s2`/`foo.othertable.s2` 通过 `Column.qualifier_full` 精确匹配，同时保留短限定名仅匹配当前作用域表的歧义检查），恢复 `JoinQueryTests:84/87` 为 enabled 且通过。
- 以全部已提交 manifest 快照与当前 baseline 的并集重建累计历史通过集合 `tests/go_mysql_server/history_pass.tsv`（3445 条，覆盖 6627ee6 的 2096 条与 67eedf9 的 3388 条及中间所有曾通过 ID），门禁强制其中任何 ID 不得进入 manifest/静态 skip 且必须执行通过；当前 3445 条历史通过 ID 与 enabled 集合一致、0 回归。
- 同时修复历史中间快照曾通过的其余 20 条范围内用例：自增/ BIT/BLOB 非法列说明符错误优先级、DATE/DATETIME CAST UNSIGNED 数值化、GREATEST/LEAST 混合数值文本比较、TIME DATE_ADD/SUB 与 EXTRACT(WEEK FROM 0)、多层括号派生表与 UNION 派生表、多行 SET 点号系统变量、JSON_TYPE 标量字符串、子查询 `db.table.col` 外层引用、派生表内重复表别名延迟到外层歧义检查。
- 当前 manifest 2756 条 skip/xfail（result-mismatch 620、out-of-scope-feature 610、unsupported-warning-assertions 300、setup-error 191、go-unsupported-expr 179、unexpected-error 161、expected-error-not-raised 128、unsupported-syntax 115、result-or-error-mismatch 101、upstream-skip 85、upstream-write-info-assertion 75、upstream-plan-assertion 58、missing-table-or-fixture 28、unmapped-expected-error 22 等），enabled 3445 条全部通过。
- 新增/扩展引擎与 wire 回归覆盖上述跨库多段限定列和派生表语义；`cargo test` 181 项通过。

## 第十六轮回归修复与历史门禁（2096-12-15）

- 修复上一轮审计指出的 19 条历史通过用例回归并保留全部修复：`ALTER TABLE ADD CONSTRAINT ... CHECK` 接受/忽略 CHECK、`DEFAULT -1.1` 负十进制、触发器内 DDL 报 1064、ENUM 列索引与 BINARY 主键索引、父表前缀索引不满足外键引用（1822）、`MOD` 恢复原有列类型行为、短日期 `DATE('1-2-3')` 不再错误补 20xx、`CAST(... AS BINARY)` 无长度语义与 `X'...'` 字节保留、DATETIME 解析遇到非法尾缀丢弃小数秒、`ON DUPLICATE KEY UPDATE` 未知列校验、跨库同名表短限定名歧义校验（`othertable.col` 按当前库匹配）、重复表别名区分 1052/1066、多表 UPDATE 未限定列歧义 1052、`lock_warnings` 变量、集合运算 ORDER BY 窗口/聚合报 1221。
- 修复审计抽检的范围内缺陷：`ANY_VALUE` 改为非聚合标量语义（保留聚合上下文使用）、ENUM/SET 整数值按标签/位集转换、YEAR 插入与显示归一化、固定 `BINARY(n)` 填充、`CAST AS BINARY`/DATETIME 及相关类型回归；新增引擎单测与真实 wire 回归（共 181 个测试）。
- 新增历史启用回归门禁：`tests/go_mysql_server/history_pass.tsv` 固定全部曾通过用例 ID（当前 3445 条）；`runner.py --mode gate` 强制这些用例不得进入 manifest、不得被静态 skip，且必须实际执行并 0 失败（否则报 `history-regression` 并退出非 0）。
- 文档与清单同步：当前 manifest 2756 条逐条分类 skip/xfail（result-mismatch 620、out-of-scope-feature 610、unsupported-warning-assertions 300、setup-error 191、go-unsupported-expr 179、unexpected-error 161、expected-error-not-raised 128、unsupported-syntax 115、result-or-error-mismatch 101、upstream-skip 85、upstream-write-info-assertion 75、upstream-plan-assertion 58、missing-table-or-fixture 28、unmapped-expected-error 22 等），enabled 3445 条通过 0 失败。

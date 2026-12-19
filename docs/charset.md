# 字符集与排序规则支持矩阵

## 已实现

### 核心编解码与目录

- 目录：41 个 MySQL 字符集条目（38 个支持 + 3 个明确不支持），collation 元数据来自 `scripts/mysql8_collations.tsv`（MySQL 8.0.30 元数据快照 + PAD_ATTRIBUTE 规则列），生成脚本 `scripts/gen_charset_tables.py`，静态表位于 `crates/yasql-core/src/charset/tables/`。
- 支持的 38 个字符集：
  `utf8mb4`, `utf8mb3`/`utf8`（别名）, `ascii`, `binary`, `latin1`, `gbk`, `gb2312`, `gb18030`, `big5`, `sjis`, `ujis`, `eucjpms`, `euckr`, `cp1250`, `cp1251`, `cp1256`, `cp1257`, `cp850`, `cp852`, `cp866`, `cp932`, `koi8r`, `koi8u`, `latin2`, `latin5`, `latin7`, `macroman`, `macce`, `greek`, `hebrew`, `tis620`, `armscii8`, `ucs2`, `utf16`, `utf16le`, `utf32`, `geostd8`, `hp8`。
- 编码支持：
  - UTF-8/UTF-16/UTF-16LE/UCS-2/UTF-32/Binary 算法实现；其余字符集使用仓库内静态映射表，支持 `decode_bytes` / `encode_string` / `convert_bytes`。
  - `binary` 使用 0..=255 字符映射实现字节无损往返；`VARCHAR/ TEXT` 的 `CHARACTER SET binary` 存储也保留全部 256 字节（`X'00FF'`/`0xFF` 不再经 lossy UTF-8 替换），BLOB 继续使用 `Value::Bytes`。
  - 列值写入按列字符集校验可表示性：`gbk` 列拒绝 `😀`（错误 1366），`Value::Bytes` 按目标列字符集解码/校验；`CHAR` 保留 MySQL 尾空格裁剪语义，`VARCHAR` 保留尾空格（配合 NO PAD/PAD SPACE 唯一键）。
  - 标量 `CHARSET`/`COLLATION` 对 BLOB/二进制列为 `binary`/`binary`；`CHAR_LENGTH` 按字符计数；`LENGTH` 与 `HEX` 按表达式/列的字符集编码后字节计数（`SET NAMES gbk` 下 `LENGTH('中文')=4`，`HEX(gbk 列)` 返回 `D6D0CEC4`，binary 列返回原始字节十六进制）。
  - 列级 DDL 校验：同一列 `CHARACTER SET`/`COLLATE`（任意顺序、CREATE/ALTER MODIFY）不匹配报 1253，未知/未支持字符集报 1115、未知/未支持 collation 报 1273，不落库矛盾元数据；库/表级同样校验。
  - `CONVERT(... USING cs)`、`CAST(... AS CHAR CHARACTER SET cs)`、`_charset'...'` 保存目标字符集元数据：`CHARSET()`/`COLLATION()` 返回真实目标（如 `_gbk'abc'` 为 `gbk`/`gbk_chinese_ci`，`CAST(... AS CHAR CHARACTER SET latin1)` 为 `latin1`/`latin1_swedish_ci`）；非法字节/不可表示字符按 1366/1115/1273 报错。
  - 非法 UTF/单/多字节序列返回 `InvalidBytes`，不可表示字符返回 `Unrepresentable`；未支持字符集（`dec8`/`keybcs2`/`swe7`）返回 `UnsupportedCharset`。
- 核心 API：`yasql_core::charset::{find_charset, find_collation, decode_bytes, encode_string, convert_bytes, compare_collation, collation_key, normalize_collation, like_match_collation}`；`compare_collation` 支持大小写/重音折叠、PAD SPACE/NO PAD 与主流 collation 比较；`like_match_collation` 支持 `%`/`_`/转义并按 collation 归一化。

### Collation 与索引/执行语义

- 目录支持 79 个 collation（含 `utf8mb4_bin`/`utf8mb4_0900_bin`/`utf8mb4_general_ci`/`utf8mb4_0900_ai_ci`/`utf8mb4_unicode_ci`、`utf8mb3_general_ci`/`utf8mb3_bin`、`latin1_swedish_ci`/`latin1_bin`、`ascii_general_ci`/`ascii_bin`、`binary`、`gbk_chinese_ci`/`gbk_bin` 等）；`utf8mb4_bin`/`latin1_bin` 等 legacy `_bin` 为 `PAD SPACE`，`_0900_*` 与 `binary` 为 `NO PAD`，并反映到 `SHOW COLLATION.Pad_attribute` 与比较/唯一键（`'a ' = 'a'` 在 `utf8mb4_bin` 成立、在 `utf8mb4_0900_bin` 不成立）。
- 表达式：`=` `<>` `<` `<=` `>` `>=`、`LIKE`、`BETWEEN`、`IN`、`CASE` 操作数、`COLLATE` 显式覆盖、混合不兼容 collation 报 1267、`ORDER BY`（含表达式与显式 `COLLATE`）、`GROUP BY`、`DISTINCT`、窗口分区与窗口 `ORDER BY`/peer 判定、`JOIN ON` 均使用 collation 语义；coercibility 规则：显式 `COLLATE`/`CONVERT` 目标为 0/2，列与字符串派生表达式（`UPPER/LOWER/CONCAT/TRIM/SUBSTRING/...` 继承字符串参数最低 coercibility）为 2，字面量为 4，同 coercibility 混合不同 collation 报 1267；排序/分组/去重/窗口排序键按 collation 归一化。
- 存储索引：Memory State 与 FastWal/fast_state 的唯一键/主键/唯一索引、二级索引、范围/等值/排序扫描与 TOP-K 使用列 collation；`CREATE UNIQUE INDEX ... (v(n))` 及表内 `KEY (v(n))` 支持前缀截断键与唯一前缀冲突检测（按字符集字符边界截断后再按 collation 归一化）；查询规划器对带前缀的索引保守走全表扫描/过滤以保证完整值语义，唯一性由存储层前缀键强制执行。

### 元数据、存储与协议

- 元数据：`SHOW CHARACTER SET`、`SHOW COLLATION`、`information_schema.character_sets/collations/collation_character_set_applicability`；`SET NAMES`/`SET CHARACTER SET` 校验与默认 collation（1115/1253/1273）；`SET character_set_*`/`collation_*` 逐项校验并联动配对（未知/未支持 1115/1273，不污染会话，DEFAULT 可重置）；`SET NAMES DEFAULT`/`SET CHARACTER SET DEFAULT` 使用当前库默认值，`SET CHARACTER SET cs` 的 client/results 取目标字符集、connection/collation 取当前库默认值；`USE db` 刷新 `character_set_database`/`collation_database`；服务端/连接/库默认统一为 `utf8mb4`/`utf8mb4_0900_bin`（目录默认标记仍为 `utf8mb4_0900_ai_ci`；兼容 mtr/go-mysql-server 门禁）；`SHOW CREATE TABLE` 输出与表默认不同的列级 `CHARACTER SET`/`COLLATE`；`SHOW FULL COLUMNS`/`SHOW TABLE STATUS` 使用真实列/schema collation；库级 `CREATE DATABASE DEFAULT CHARACTER SET/COLLATE`（校验、`SHOW CREATE DATABASE`、`information_schema.schemata`、建表继承）、表级/列级 `DEFAULT CHARSET/COLLATE` 与 `SHOW CREATE TABLE`/`information_schema.columns` 元数据（`SHOW CREATE TABLE` 回显与表默认不同的列级 `CHARACTER SET`/`COLLATE`）。
- 持久化：`Column`/`TableSchema`/数据库 charset/collation 写入 memory/wal/wal-fast 的 WAL/snapshot/checkpoint 并恢复；旧 WAL/snapshot schema 与 `CreateDatabase` 记录无扩展标记时按旧格式解码并使用默认值；WAL/FastWal 重启、`kill -9` 后非 UTF-8 字符集值与元数据恢复已验证。
- MySQL 协议：握手解析客户端 charset/collation 并设置 `character_set_*`/`collation_*`；`COM_QUERY`/`COM_STMT_PREPARE` 按客户端字符集解码 SQL；`COM_STMT_EXECUTE` 字符串参数按客户端字符集解码；结果值与结果集列名/标签均按 `character_set_results` 编码（例如 `SET NAMES gbk`/gbk 握手时中文列名的列定义 name 字节为 GBK，utf8mb4 连接为 UTF-8）；列定义 charset id 按结果字符集（gbk=28、utf8mb4=255，binary/BLOB=63、数值=63）而不是硬编码 33，二进制列使用 binary 编码/原始字节输出。
- PostgreSQL/Redis 协议仍走统一 IR/存储路径并通过 `tests/pg_redis_test.sh` 回归。

### 测试覆盖

- 单元测试：目录数量/ID/默认值/别名、38 字符集矩阵（算法字符集 + 所有静态表单字节编码往返/重新解码、非法字节拒绝、binary 256 字节无损）、多字节/Unicode/单字节样本、collation 大小写/重音/PAD/NO PAD/LIKE/错误路径；执行层元数据/DDL/SET NAMES/COLLATE 1267/排序/GROUP BY/DISTINCT/窗口/`CHARSET`/`COLLATION`/`HEX`/`LENGTH`/binary/前缀唯一键；存储层 schema/数据库字符集 WAL/snapshot 往返与旧格式兼容、Memory/FastWal 重启恢复。当前总计 236 项测试。
- 真实客户端：`tests/charset_test.sh` 使用 mysql-connector-python 覆盖 8 个字符集（utf8mb4/gbk/big5/sjis/euckr/cp1251/latin1/ascii）预编译参数、字面量、结果转码、元数据/错误，与原始协议字段 charset id/字节断言，并在 `kill -9` 后重启验证持久化。

## 尚未实现 / 明确边界

- 未实现 3 个字符集：`dec8`, `keybcs2`, `swe7`（本机 Python/iconv 均无可靠映射，目录标记 `supported=false`，编解码返回 `UnsupportedCharset`，DDL/SET NAMES/_charset 报 1115）。
- 未实现 MySQL 8 全部 200+ collation 的严格 UCA/语言 tailoring 权重；当前仅支持目录中标记 `supported=true` 的 79 个主流/默认/bin collation，使用自研规则（casefold + 常见 Latin 重音剥离 + PAD/NO PAD + 字节/码点比较），不等价于 MySQL 内部 UCA 权重表。明确边界示例：`gbk_chinese_ci` 按码点而非 MySQL 拼音权重比较（`'阿' < '中'` 不保证与 MySQL 相同）；`utf8mb4_unicode_ci` 不实现 `ß = ss`、`æ = ae` 等 UCA 展开；`latin1_swedish_ci` 使用通用 Latin 折叠而非完整瑞典语 tailoring。未支持 collation 返回 `UnsupportedCollation`/`UnknownCollation`，不静默按 binary/UTF-8 回退。
- `eucjpms` 映射由离线 EUC-JP（`euc_jp`）数据生成，MS 扩展边界以已提交静态表为准；`latin1` 使用 ISO-8859-1 字节映射（Python offline codec），与 MySQL latin1 对 0x80–0x9F 的历史映射可能存在差异。
- 前缀索引已实现存储键截断/唯一前缀校验，但查询优化器为正确性对带前缀索引保守使用扫描（未实现前缀索引范围/覆盖扫描优化）。
- `JOIN` 的索引顺序/哈希连接未单独按 collation 重写，`ON` 表达式走通用比较（显式不同 collation 报 1267，已验证）；复杂聚合（如 `GROUP_CONCAT` 内部排序）未全部按 collation 归一化；`ORDER BY` 表达式/显式 `COLLATE` 与窗口 `ORDER BY`/peer 判定已按 collation 归一化。
- `ucs2`/`utf16`/`utf32` 等宽字符协议传输目前按内部 Unicode 字符串经连接 charset 编码；真实 mysql-connector 回归覆盖 8 个常见字符集，未对全部 38 字符集建立客户端矩阵。
- 已执行门禁：`cargo test --workspace` 236 项、clippy、error-analysis feature、policy、`generate_compat --check`；`tests/charset_test.sh`（含 kill -9 重启）、`tests/pg_redis_test.sh`、wal/wal-fast `recovery_drill`、`kill9_load`、`schema_objects`、`isolation_locks`、`foreign_keys`、`multidb_permissions`、`shutdown`、`fast_wal_cross_db`、`fast_wal_parallel_ack`、`indexes`、`joins_subquery`；3 次 `tests/load.sh 3360` 结果与原始日志见 `docs/perf/README.md` 与 `docs/perf/charset_*`。

## 静态表来源与复现

- 目录快照：`scripts/mysql8_collations.tsv`（从已安装 mysql-connector-python 的 MySQL 8.0.30 元数据离线提取 id/charset/name/default；第 5 列 PAD_ATTRIBUTE 按 MySQL 8 规则标注：`_0900_*` 与 `binary` 为 NO PAD，其余 legacy collation 为 PAD SPACE）。
- 生成命令：`python3 scripts/gen_charset_tables.py`（使用 Python 标准库 codecs、离线 iconv 对 4 个单字节字符集映射；不引入运行时依赖）。
- 重音剥离表由离线 Unicode NFD 数据生成到 `crates/yasql-core/src/charset/accent.rs`。

# 字符集与排序规则支持矩阵

## 已实现

### 核心编解码与目录

- 目录：41 个 MySQL 字符集条目（38 个支持 + 3 个明确不支持），collation 元数据来自 `scripts/mysql8_collations.tsv`（MySQL 8.0.30 元数据快照），生成脚本 `scripts/gen_charset_tables.py`，静态表位于 `crates/yasql-core/src/charset/tables/`。
- 支持的 38 个字符集：
  `utf8mb4`, `utf8mb3`/`utf8`（别名）, `ascii`, `binary`, `latin1`, `gbk`, `gb2312`, `gb18030`, `big5`, `sjis`, `ujis`, `eucjpms`, `euckr`, `cp1250`, `cp1251`, `cp1256`, `cp1257`, `cp850`, `cp852`, `cp866`, `cp932`, `koi8r`, `koi8u`, `latin2`, `latin5`, `latin7`, `macroman`, `macce`, `greek`, `hebrew`, `tis620`, `armscii8`, `ucs2`, `utf16`, `utf16le`, `utf32`, `geostd8`, `hp8`。
- 编码支持：
  - UTF-8/UTF-16/UTF-16LE/UCS-2/UTF-32/Binary 算法实现；`CHAR_LENGTH` 按字符计数，`LENGTH` 按表达式/连接字符集字节边界计数（`SET NAMES gbk` 下 `LENGTH('中文')=4`）；
  - 其余字符集使用仓库内静态映射表，支持 `decode_bytes` / `encode_string` / `convert_bytes`；
  - `binary` 通过 0..=255 字符映射实现字节无损往返；BLOB 继续使用 `Value::Bytes`；
  - 非法 UTF/单/多字节序列返回 `InvalidBytes`，不可表示字符返回 `Unrepresentable`。
- 核心 API：`yasql_core::charset::{find_charset, find_collation, decode_bytes, encode_string, convert_bytes, compare_collation, collation_key, like_match_collation}`；`compare_collation` 支持大小写/重音折叠、PAD SPACE/NO PAD 与主流 collation 比较；`like_match_collation` 支持 `%`/`_`/转义并按 collation 归一化。
- 单元测试：目录数量/ID/默认值/别名、38 字符集 ASCII roundtrip、binary 256 字节无损、多字节/Unicode/单字节代表样本、非法输入、collation 大小写/重音/PAD/LIKE 与错误路径；另有执行层元数据/DDL/SET NAMES/COLLATE 1267/排序/GROUP BY/DISTINCT、存储层 schema 字符集 WAL/snapshot 往返与旧记录兼容回归；当前总计 211 项测试。

## 尚未实现 / 明确边界

- 未实现 3 个字符集：`dec8`, `keybcs2`, `swe7`（本机 Python/iconv 均无可靠映射，目录标记 `supported=false`，编解码返回 `UnsupportedCharset`）。
- 未实现 MySQL 8 全部 200+ collation 的严格 UCA/语言 tailoring 权重；当前仅支持目录中标记 `supported=true` 的 79 个主流/默认/bin collation，使用自研规则（casefold + 常见 Latin 重音剥离 + PAD/NO PAD + 字节/码点比较），不等价于 MySQL 内部 UCA 权重表。未支持 collation 返回 `UnsupportedCollation`/`UnknownCollation`，不静默按 binary/UTF-8 回退。
- `eucjpms` 映射由离线 EUC-JP（`euc_jp`）数据生成，MS 扩展边界以已提交静态表为准。
- `latin1` 使用 ISO-8859-1 字节映射（Python offline codec），与 MySQL latin1 对 0x80–0x9F 的历史映射可能存在差异。
- **已接入**：`SHOW CHARACTER SET`、`SHOW COLLATION`、`information_schema.character_sets/collations/collation_character_set_applicability`、`SET NAMES` 校验/默认 collation（错误 1115/1253/1273）、库级 `CREATE DATABASE DEFAULT CHARACTER SET/COLLATE` 校验与持久化（`SHOW CREATE DATABASE`/`information_schema.schemata`/建表继承）、列级 `COLLATE` 与表级 `DEFAULT CHARSET/COLLATE` 解析并写入 `Column`/`TableSchema`/WAL/snapshot、`SHOW CREATE TABLE`/`information_schema` 元数据、MySQL 协议列 charset ID、握手 collation 映射与客户端 SQL 解码、预编译字符串参数按客户端字符集解码、结果集按 `character_set_results` 编码、表达式 `=`/比较/`BETWEEN`/`IN`/`CASE`/`LIKE`/`ORDER BY`/`GROUP BY`/`DISTINCT`/窗口分区、`COLLATE` 表达式与 1267 混合 collation、Memory State 与 FastWal/fast_state 唯一键/二级索引/范围查找/TOP-K 按列 collation、旧 WAL/snapshot schema/数据库记录兼容（无扩展标记时按旧格式解码并采用默认字符集）。
- **仍未完成（边界）**：
  - 未实现 MySQL 8 全部 200+ collation 的严格 UCA/语言 tailoring；未支持和未在目录中标记 `supported=true` 的 collation 直接报错，不静默回退。
  - 前缀索引长度仍按既有解析规则接受并作为全列索引处理（非 MySQL 前缀截断语义）；前缀索引的独立截断/唯一性语义未实现。
  - `JOIN` 的索引顺序/哈希连接未单独按 collation 重写，`ON` 表达式走通用比较（显式不同 collation 报 1267，已验证）；复杂聚合 DISTINCT/窗口排序内部未全部按 collation 归一化（窗口分区已归一化）。
  - `ucs2`/`utf16`/`utf32` 等宽字符协议传输目前按内部 Unicode 字符串经连接 charset 编码；真实 mysql-connector 回归覆盖 8 个常见字符集，未对全部 38 字符集建立客户端全矩阵。
  - 已完成门禁：`cargo test --workspace` 211 项、clippy、error-analysis feature、policy、`generate_compat --check`；`tests/charset_test.sh`（真实 mysql-connector 8 字符集 + 重启持久化）、`tests/pg_redis_test.sh`、wal/wal-fast `recovery_drill`（各 12 passed）、`kill9_load`、`schema_objects`、`isolation_locks`、`foreign_keys`、`multidb_permissions`、`shutdown`、`fast_wal_cross_db`、`fast_wal_parallel_ack`、`indexes`、`joins_subquery` 均通过；连续 3 次 `tests/load.sh 3360` = 13846.1 / 13965.3 / 14253.2 QPS（中位 13965.3，p99 1.76–2.03ms），原始日志归档 `docs/perf/charset_*`。

## 静态表来源与复现

- 目录快照：`scripts/mysql8_collations.tsv`（从已安装 mysql-connector-python 的 MySQL 8.0.30 元数据离线提取，仅事实性名称/ID/默认标记）。
- 生成命令：`python3 scripts/gen_charset_tables.py`（使用 Python 标准库 codecs、离线 iconv 对 4 个单字节字符集映射；不引入运行时依赖）。
- 重音剥离表由离线 Unicode NFD 数据生成到 `crates/yasql-core/src/charset/accent.rs`。

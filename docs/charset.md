# 字符集与排序规则支持矩阵

## 已实现

### 核心编解码与目录

- 目录：41 个 MySQL 字符集条目（38 个支持 + 3 个明确不支持），collation 元数据来自 `scripts/mysql8_collations.tsv`（MySQL 8.0.30 元数据快照），生成脚本 `scripts/gen_charset_tables.py`，静态表位于 `crates/yasql-core/src/charset/tables/`。
- 支持的 38 个字符集：
  `utf8mb4`, `utf8mb3`/`utf8`（别名）, `ascii`, `binary`, `latin1`, `gbk`, `gb2312`, `gb18030`, `big5`, `sjis`, `ujis`, `eucjpms`, `euckr`, `cp1250`, `cp1251`, `cp1256`, `cp1257`, `cp850`, `cp852`, `cp866`, `cp932`, `koi8r`, `koi8u`, `latin2`, `latin5`, `latin7`, `macroman`, `macce`, `greek`, `hebrew`, `tis620`, `armscii8`, `ucs2`, `utf16`, `utf16le`, `utf32`, `geostd8`, `hp8`。
- 编码支持：
  - UTF-8/UTF-16/UTF-16LE/UCS-2/UTF-32/Binary 算法实现；
  - 其余字符集使用仓库内静态映射表，支持 `decode_bytes` / `encode_string` / `convert_bytes`；
  - `binary` 通过 0..=255 字符映射实现字节无损往返；BLOB 继续使用 `Value::Bytes`；
  - 非法 UTF/单/多字节序列返回 `InvalidBytes`，不可表示字符返回 `Unrepresentable`。
- 核心 API：`yasql_core::charset::{find_charset, find_collation, decode_bytes, encode_string, convert_bytes, compare_collation, collation_key, like_match_collation}`；`compare_collation` 支持大小写/重音折叠、PAD SPACE/NO PAD 与主流 collation 比较；`like_match_collation` 支持 `%`/`_`/转义并按 collation 归一化。
- 单元测试：目录数量/ID/默认值/别名、38 字符集 ASCII roundtrip、binary 256 字节无损、多字节/Unicode/单字节代表样本、非法输入、collation 大小写/重音/PAD/LIKE 与错误路径（当前 4 项，总计 207 项测试）。

## 尚未实现 / 明确边界

- 未实现 3 个字符集：`dec8`, `keybcs2`, `swe7`（本机 Python/iconv 均无可靠映射，目录标记 `supported=false`，编解码返回 `UnsupportedCharset`）。
- 未实现 MySQL 8 全部 200+ collation 的严格 UCA/语言 tailoring 权重；当前仅支持目录中标记 `supported=true` 的 79 个主流/默认/bin collation，使用自研规则（casefold + 常见 Latin 重音剥离 + PAD/NO PAD + 字节/码点比较），不等价于 MySQL 内部 UCA 权重表。未支持 collation 返回 `UnsupportedCollation`/`UnknownCollation`，不静默按 binary/UTF-8 回退。
- `eucjpms` 映射由离线 EUC-JP（`euc_jp`）数据生成，MS 扩展边界以已提交静态表为准。
- `latin1` 使用 ISO-8859-1 字节映射（Python offline codec），与 MySQL latin1 对 0x80–0x9F 的历史映射可能存在差异。
- **已接入**：`SHOW CHARACTER SET`、`SHOW COLLATION`、`information_schema.character_sets/collations/collation_character_set_applicability`、`SET NAMES` 校验/默认 collation（错误 1115/1253/1273）、列级 `COLLATE` 与表级 `DEFAULT CHARSET/COLLATE` 解析并写入 `Column`/`TableSchema`/WAL/snapshot、`SHOW CREATE TABLE`/`information_schema` 元数据、MySQL 协议列 charset ID、表达式 `=`/比较、`LIKE` 与简单结果集 `ORDER BY` 使用列 collation 已接入。
- **仍未完成**：FastWal 状态与范围/二级索引、GROUP BY/DISTINCT/JOIN/前缀索引按 collation 执行、MySQL 协议握手/结果按连接 charset 转码、非 UTF-8 原始字节经所有存储/协议路径无损、旧 WAL/snapshot 字符集字段兼容、真实客户端字符集全矩阵测试与性能/恢复门禁复测。

## 静态表来源与复现

- 目录快照：`scripts/mysql8_collations.tsv`（从已安装 mysql-connector-python 的 MySQL 8.0.30 元数据离线提取，仅事实性名称/ID/默认标记）。
- 生成命令：`python3 scripts/gen_charset_tables.py`（使用 Python 标准库 codecs、离线 iconv 对 4 个单字节字符集映射；不引入运行时依赖）。
- 重音剥离表由离线 Unicode NFD 数据生成到 `crates/yasql-core/src/charset/accent.rs`。

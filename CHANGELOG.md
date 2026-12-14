# Changelog

## 1.0.0

单机 MySQL 协议兼容数据库的第一个可交付版本。

### 存储与持久化
- 可插拔 `Storage` 抽象 + `memory` / `wal` 两套引擎（同一套 conformance 测试）。
- WAL：帧格式（magic + 长度 + CRC32）、每次提交 fsync、快照 checkpoint、启动重放、
  撕裂尾部截断、幂等重放。`kill -9` 不丢已提交数据。

### 事务与约束
- `BEGIN` / `COMMIT` / `ROLLBACK`：副本 + 差异提交、未提交隔离、提交时复检唯一键。
- `PRIMARY KEY` / `UNIQUE`（含复合、NULL 不冲突）返回 `ERROR 1062`；`NOT NULL` 1048。
- 主键/唯一键哈希等值与有序范围索引；`EXPLAIN` 显示 `const`/`range`/`ALL`；
  `SHOW INDEX`、`SHOW STATUS(rows_scanned)`。

### SQL
- DISTINCT、CASE、CAST、字符串/数值/日期函数。
- 聚合 `COUNT/SUM/AVG/MIN/MAX` + `GROUP BY` / `HAVING` / `COUNT(DISTINCT x)`。
- `INNER` / `LEFT JOIN`（别名、`ON`、限定列、歧义 1052）。
- `IN (SELECT ...)`、`EXISTS (...)`、标量子查询（相关子查询明确 1235）。

### 类型与协议
- `DECIMAL(p,s)`（i128 定点）、`DATE` / `DATETIME` / `TIME`（二进制打包），
  `BLOB`/`TEXT`，配合 mysql-connector 验证可还原。
- 预处理语句：`COM_STMT_PREPARE` 解析一次，`EXECUTE` 直接绑定 AST（无字面量拼接）。
- SSLRequest → rustls TLS 1.2/1.3（`--tls-cert/--tls-key`）。
- 多库隔离（`USE`、`db.table`、`SHOW DATABASES`）与 `information_schema`
  （tables / columns / schemata / statistics / table_constraints / key_column_usage 等）。

### 运维
- `--config` 配置文件；stderr JSON 日志（`query_error`、`slow_query`）。
- `SHUTDOWN` / `COM_SHUTDOWN` 优雅关闭：checkpoint 后以退出码 0 结束。
- `SIGTERM` / `SIGINT` / `SIGHUP`（libc sigaction，handler 仅置原子标志）：
  与 `SHUTDOWN` 同一关闭路径，退出码 0。
- mysqldump 兼容导出与导入（版本化注释、`ALTER ... DISABLE KEYS` 等）。

### 测试与门禁
- `cargo test` 128 项；17 个确定性 fuzz 目标；协议级 wire 测试。
- `tests/recovery_drill.sh`、`tests/interop.sh`、`tests/mtr_subset.sh`（33 例）、
  `tests/shutdown_test.sh`、`tests/dump_roundtrip.sh`。
- GitHub Actions CI（测试 + 全部脚本 + Docker 构建）与多阶段 Dockerfile。

### 已知限制
见 README「不支持项」：复制/集群、binlog、外键/视图/触发器/存储过程、CTE/窗口函数、
`JOIN ... USING`、相关子查询、`CREATE INDEX`、压缩协议、与 MySQL 持平的性能、
非 Linux 平台。

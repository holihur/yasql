# SQLancer 本地持续差分测试

本仓库把 [SQLancer v2.0.0](https://github.com/sqlancer/sqlancer) 的 MySQL provider（`TLP_WHERE` / `PQS` oracle）
作为**本地持续优化工具**接入：不修改 GitHub Actions（不占用 CI 时间），通过固定版本 jar + 固定依赖
SHA-256、mise 管理 Java 工具链、脚本多轮/多种子运行来持续发现语义问题，再固化为 Rust 回归测试。

## 工具链（mise）

项目根目录 `.mise.toml` 固定 SQLancer 所需 Java 版本：

```bash
mise trust .mise.toml
mise install        # 安装 java 21.0.2（首次）
mise exec -- java -version
```

`tests/sqlancer_test.sh` 优先使用 `mise exec -- java`；若 mise 不可用会明确 warning 并回退系统 `java`。

## 运行

```bash
# 快速烟雾（默认 1 轮 30s，debug 二进制自动构建）
tests/sqlancer_test.sh 3422

# 持续 fuzz：多轮/多种子/多线程（种子递增），日志写入 target/sqlancer/logs
SQLANCER_ROUNDS=10 SQLANCER_SECONDS=60 SQLANCER_THREADS=2 tests/sqlancer_test.sh 3422

# 也可指定 release 二进制与 oracle
YASQL_BIN=target/release/yasql SQLANCER_ORACLE=TLP_WHERE tests/sqlancer_test.sh 3422
```

脚本行为：
- 从 GitHub release 下载 `sqlancer-2.0.0.jar`，并从 Maven Central 下载最小 JDBC/运行时依赖到
  `target/sqlancer/lib/`，按 `SHA256SUMS` 校验；不使用 maven/gradle 或 Python 包。
- 启动隔离的 `yasql` 实例（默认 `--storage memory`，临时 data-dir），等待端口就绪后执行
  SQLancer MySQL provider，退出码非 0 或出现内部错误 1105 时失败并打印生成 SQL 复现日志。
- 支持环境变量：`SQLANCER_ROUNDS`、`SQLANCER_SECONDS`、`SQLANCER_THREADS`、`SQLANCER_DBS`、
  `SQLANCER_ORACLE`（`TLP_WHERE`/`PQS`）、`SQLANCER_SEED`、`SQLANCER_CACHE`、`SQLANCER_LOG_DIR`、
  `YASQL_BIN`、`YASQL_STORAGE`。
- SQLancer 自身详细 SQL 日志位于 `target/sqlancer/logs/mysql/`（例如 `database0-cur.log`），
  脚本摘要位于 `target/sqlancer/logs/round*_seed*.log`。

## 当前接入结果

- `SQLANCER_ROUNDS=1 SQLANCER_SECONDS=20 SQLANCER_SEED=1`：约 2996 queries，99% successful statements，0 anomalies。
- `SQLANCER_ROUNDS=2 SQLANCER_SECONDS=15 SQLANCER_SEED=1`：seed1 2083 queries / seed2 1985 queries，均 PASS。
- 已修复并在 `crates/yasql-exec/src/engine/tests/part3.rs::sqlancer_compatibility_regressions` 固化回归：
  - MySQL Connector/J 初始化变量：`license`、`performance_schema`、`query_cache_type`（并修正字符串变量的协议类型推导）。
  - SQLancer `MySQLSetGenerator` 的全部 `SET GLOBAL/SESSION` 变量（含 `concurrent_insert`）白名单与通用存储。
  - `INSERT`/`UPDATE`/`DELETE` 多修饰符（`HIGH_PRIORITY IGNORE`、`LOW_PRIORITY QUICK IGNORE` 等）。
  - 列选项 `STORAGE DISK/MEMORY`、`COLUMN_FORMAT FIXED/DYNAMIC/DEFAULT`。
  - `IS UNKNOWN`/`IS NOT UNKNOWN` 与 `BIT_COUNT()`。
  - `DROP INDEX` 解析 MySQL 自动命名的内联/表级 `UNIQUE` 约束名。
  - **真实语义 bug**：快速谓词/通用 WHERE 的三值逻辑（`NULL` / `NOT NULL` / `col IS UNKNOWN` 的 TLP 拆分区不重不漏）。

## 持续改进流程

1. 跑多轮 SQLancer（如上）；若失败，从 `target/sqlancer/logs/mysql/*-cur.log` 或 stdout 中取最小复现 SQL。
2. 修复 Rust 产品代码（解析器/执行器/存储等），不修改 SQLancer 期望、不跳过/屏蔽生成器。
3. 在已有单元测试中追加最小回归断言（当前集中在 `sqlancer_compatibility_regressions`）；保持 `cargo test --workspace` 全绿。
4. 重跑 `tests/sqlancer_test.sh` 多个 seed/round，归档摘要；再提交。

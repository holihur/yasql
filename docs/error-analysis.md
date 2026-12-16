# 编译期错误收集与分析（`error-analysis` Cargo feature）

错误收集分析是**编译期配置**，不是运行时 CLI/配置文件开关。默认构建关闭：所有采集
入口编译为空操作（no-op），不分配全局状态、不增加运行时开销；启用后在同一进程内
线程安全地汇总 SQL 错误与分类分析结果。

## 开启与构建

```bash
# 默认构建：关闭，零采集开销
cargo build --release --locked

# 启用编译期错误收集分析
cargo build --release --locked --features error-analysis

# 两种构建的测试与 lint
cargo test --locked
cargo test --locked --features error-analysis
cargo clippy --all-targets --locked -- -D warnings
cargo clippy --all-targets --locked --features error-analysis -- -D warnings
```

Cargo.toml 中对应配置：

```toml
[features]
default = []
error-analysis = []
```

## 采集范围

启用后自动记录：

- `COM_QUERY` 执行返回的 SQL 错误（`query_error` 路径，含 SQL/数据库名）；
- 预处理 `COM_STMT_PREPARE` / `COM_STMT_EXECUTE` 绑定或执行错误；
- `COM_INIT_DB`（`USE`）错误；
- 握手认证失败（`1045`）。

每条记录保存：错误码 `code`、SQLSTATE `state`、`message`、`category`、`severity`、
`hint`、`db`、`sql`、计数与最近样本环形缓冲。内存统计为**进程级、仅内存**：
重启后清空，不写 WAL/快照、不做持久化。

## 分析规则

`analyze(code, state, message)` 将错误归一为类别、严重级别与处理提示，例如：

| 类别 `category` | 典型错误码 | 提示方向 |
| --- | --- | --- |
| `auth` | 1044/1045/1141/1142/1227/1396 | 检查账号口令、用户/来源与 GRANT 权限 |
| `config` | 1193/1228/1229/1231/1238/1265 | 检查系统变量名、作用域与合法取值 |
| `syntax` | 1064/1065/1149 | 检查 SQL 语法与报错 token |
| `name_resolution` | 1046/1049/1050/1051/1052/1054/1060/1061/1066/1068/1072/1091/1146/1304/1305/1353/1359/1360/1462 | 检查库/表/列/别名/函数名与当前库 |
| `constraint` | 1048/1062/1063/1067/1071/1075/1089/1136/1170/1215/1216/1217/1451/1452/1701/1822/1826/1830/3730 | 检查 NOT NULL/唯一键/主键/索引/外键约束与列类型 |
| `data` | 1264/1292/1364/1366/1406 | 检查值类型、范围、精度/scale、日期时间格式 |
| `lock` / `deadlock` / `transaction` | 1205 / 1213 / 1568 | 缩短事务、调整锁超时/锁顺序、不要事务中改隔离级别 |
| `unsupported` | 1221/1235/3593 | 属于当前兼容边界外特性 |
| `resource` | 1040 | 连接数上限，调整 `--max-connections` 或降低并发 |
| `other` | 未归类错误 | 根据 SQLSTATE/消息进一步排查 |

## 查看统计结果

启用 feature 后，`SHOW STATUS` 额外追加以下行（默认构建不含这些行）：

- `Error_analysis_enabled = ON`（关闭构建不追加行，用库 API `ENABLED` 可查询常量）
- `Error_total`：累计错误总数
- `Error_unique_codes`：出现过的错误码种类数
- `Error_recent_samples`：最近样本数量（上限 200）
- `Error_category_<category>`：按类别计数（如 `Error_category_constraint`）
- `Error_code_<code>`：按 4 位零填充错误码计数（如 `Error_code_1062`）

查询示例：

```sql
SHOW STATUS WHERE Variable_name LIKE 'Error%';
SHOW STATUS WHERE Variable_name = 'Error_total';
```

JSON 日志（stderr）：

- `query_error` 事件在启用 feature 时追加 `category`、`severity`、`hint` 字段；
  `code/state/message/db/sql` 字段默认构建已有；
- 优雅关闭（`serve` 退出路径）会写一条 `level=info`、`event=error_analysis_summary`
  的 JSON 摘要（`total`、`unique_codes`、`top_code`、`top_code_count`、`categories`、
  `recent_samples`），受 `--log-level` 过滤。

库 API（`yasql::error_analysis`）：

- `ENABLED: bool`：编译期 feature 状态；
- `analyze(code, state, message) -> ErrorAnalysis { category, severity, hint }`；
- `record(code, state, message, db, sql)`：手动记录错误；
- `reset()`：清空统计（测试/维护用）；
- `status_rows() -> Vec<(String, String)>`：`SHOW STATUS` 同源数据；
- `summary_fields()`：关闭摘要字段；
- `snapshot_json()`：完整结构化快照（总数、按错误码/类别/SQLSTATE 分布、最近样本）。

## 与日志滚动的关系

启用 `--log-file` 时 `query_error` / `error_analysis_summary` 与其它 JSON 事件统一写入
该文件，并受 `--log-max-size` / `--log-rotate-secs` / `--log-keep-files` 控制的内置
滚动管理（见 [`docs/operations.md`](operations.md#内置日志滚动log-file)）。滚动不会
清空内存统计（`Error_total` 等仍为进程内累计）；重启进程会重置统计。默认未设置
`--log-file` 时仍写 stderr，无内置滚动。

## 隐私与限制

- `message` 与 `sql` 原文会保存在内存最近样本并被 JSON 日志记录（各截断到 512 字符）；
  不要在 SQL 中写明文密码等敏感字面量，并限制日志/内存转储访问权限。
- 统计为进程级全局（非按会话/连接），不落盘、不跨重启、无时间窗口/直方图；
  当前 `SELECT @@...`/SQL 不能访问 `snapshot_json`，请用 `SHOW STATUS`、JSON 日志或
  Rust 库 API。
- 默认构建完全关闭；开启需重新编译，不能通过运行时参数绕过编译期配置。

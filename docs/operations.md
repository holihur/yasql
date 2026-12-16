# 运维、部署与性能基线

## 命令行选项

| 选项 | 说明 | 默认值 |
| --- | --- | --- |
| `-h, --host <ADDR>` | 监听地址 | `127.0.0.1` |
| `-P, --port <PORT>` | 监听端口 | `3306` |
| `-u, --user <NAME>` | 接受的用户名 | `root` |
| `-p, --password <PASS>` | 期望密码；空表示仅接受空密码响应/空口令 scramble（不支持任意密码） | 空 |
| `--storage <KIND>` | 存储引擎：`memory`（易失）/ `wal`（崩溃安全） | `memory` |
| `--data-dir <PATH>` | `wal` 引擎的数据目录 | `./data` |
| `--tls-cert <PEM>` | 证书链（PEM）；与 `--tls-key` 同时给出才启用 TLS | 未启用 |
| `--tls-key <PEM>` | 私钥（PEM） | 未启用 |
| `--config <FILE>` | key=value 配置文件（CLI 参数优先） | 无 |
| `--log-level <LVL>` | `error` / `warn` / `info` / `debug` | `info` |
| `--slow-query-ms <N>` | 慢查询阈值（毫秒，0=关闭） | `0` |
| `--max-connections <N>` | 并发连接上限，超出返回 `ERROR 1040` | `256` |
| `--help` / `--version` | 帮助 / 版本 | |

## 配置文件

`--config FILE` 读取 `key = value`（也接受 `key: value`）的简单配置；`#` / `;` 开头
与 `[...]` 行被忽略；键名大小写不敏感且 `_` 归一为 `-`。**CLI 参数覆盖配置文件**
（文件作为默认值先加载，再应用命令行）。

支持的键：`host`、`port`、`user`、`password`、`storage`、`data-dir`、`tls-cert`、
`tls-key`、`log-level`、`slow-query-ms`（别名 `slow-query`）、`max-connections`
（别名 `max-conn`）。

```ini
# yasql.conf
port = 3399
host = 127.0.0.1
storage = wal
data_dir = /tmp/yasql-data
slow_query_ms = 25
log-level = warn
max_connections = 128
```

```bash
./target/release/yasql --config yasql.conf
```

## 日志

结构化 JSON 行写到 stderr：

- `query_error`（level `error`）：字段 `code`、`state`、`message`、`db`、`sql`；
  编译期启用 `error-analysis` feature（`--features error-analysis`）时额外输出
  `category`/`severity`/`hint`，并在优雅关闭时输出 `error_analysis_summary`（info）。
- `slow_query`（level `warn`，`--slow-query-ms > 0` 且执行耗时 ≥ 阈值）：字段
  `ms`、`db`、`sql`。
- 级别过滤由 `--log-level` 控制：当前 JSON stderr 事件为 `error`（`query_error`）与
  `warn`（`slow_query`），`info`/`debug` 作为阈值接受并保留；启动/关闭信息直接写到
  stdout，不受 `--log-level` 过滤。

## 优雅关闭与信号

- `SHUTDOWN` / `COM_SHUTDOWN`：停止接受新连接、关闭连接、checkpoint（写快照 +
  清空 WAL）后以 **退出码 0** 结束。
- `SIGTERM` / `SIGINT` / `SIGHUP`：`build.rs` 编译链接的 C 桩（`src/signal_helper.c`）
  handler 只创建 `/tmp/yasql-shutdown-<pid>` 标志文件；`src/signals.rs` 用安全
  `std::fs` 轮询，accept 循环 ≤20ms 内进入与 `SHUTDOWN` 相同的关闭路径，退出码 0。
- `kill -9` 无法捕获：已提交数据靠 WAL fsync 保证不丢；重启时重放 WAL、截断撕裂尾部。
- `tests/shutdown_test.sh` 覆盖 SHUTDOWN/SIGTERM/重启一致性；`tests/recovery_drill.sh`
  覆盖 `kill -9` 与撕裂尾部。

## 备份与恢复

- **逻辑备份**：`mysqldump` 直接可用（`--skip-ssl --no-tablespaces --skip-lock-tables`），
  导出→导入由 `tests/dump_roundtrip.sh` 验证逐行一致。
- **物理备份**：停服后复制整个 `--data-dir`（`wal.log` + `snapshot.dat`）；停服时
  checkpoint 完成后的副本可直接启动（重放 WAL + 截断撕裂尾部）。运行中直接复制
  文件不保证快照与 WAL 一致，不推荐作为备份方式。
- **checkpoint**：`SHUTDOWN`/SIGTERM 会折叠 WAL 写快照；正常停机后再复制目录最小。
- **限制**：没有增量备份/时间点恢复，也没有在线热备。

## 部署

**二进制**

```bash
cargo build --release
./target/release/yasql --storage wal --data-dir /var/lib/yasql
```

**Docker**（当前发布镜像仅 **Linux amd64**；镜像内必须监听 0.0.0.0，发布时仍建议只绑本机）

```bash
docker build -t yasql:1.0.0 .
docker run -d --name yasql \
  -p 127.0.0.1:3306:3306 \
  -v yasql-data:/data \
  yasql:1.0.0

# 或使用 GitHub Release 发布的 GHCR 镜像（tag 发布时推送）
docker pull ghcr.io/holihur/yasql:<version>
docker run --rm -p 127.0.0.1:3306:3306 -v yasql-data:/data ghcr.io/holihur/yasql:<version>
```

GitHub Release 的分发资产（Linux 二进制 tarball、`SHA256SUMS`、SBOM）与版本/升级
策略见 [`docs/release.md`](release.md)。错误收集/分析为编译期 Cargo feature，默认关闭；
启用方式、采集范围、`SHOW STATUS` 行与隐私边界见 [`docs/error-analysis.md`](error-analysis.md)。

镜像为多阶段构建（`rust:1-bookworm` → `debian:bookworm-slim`），以 uid 10001 的
`yasql` 用户运行，`/data` 是卷，默认参数 `--storage wal --data-dir /data`。
Docker 构建与卷持久化验证由 CI 的 `docker` job 执行（见 [`testing.md`](testing.md#ci)）。

## 性能基线与压测门禁

`tests/load.sh`（默认 **QPS ≥ 2000、p99 ≤ 60ms、0 错误**）跑 8 写 16 读 × 1000 条
（24000 语句，WAL 引擎）；写者每 10 条夹 1 条 `UPDATE ctr SET n = n + 1 WHERE id = 1`
（共 800 条并发更新），结束后 loadgen 校验计数器等于更新总数，丢失更新会让门禁失败。
本机（2 vCPU、ext4、fdatasync ~2.25ms）实测：

| 指标 | 值 |
| --- | --- |
| QPS | ~2100–2250（含 10% UPDATE 共享计数器，loadgen 热点读列已建二级索引，行/表锁已启用） |
| p50 | ~4.0 ms |
| p95 | ~16.8 ms |
| p99 | ~28–34 ms |
| 错误 | 0 |
| 无丢失更新校验 | `verify updates=800 counter=800 ok` |
| wal_records / wal_syncs | ~8001 / ~1500 |

历史：锁内 fsync 303 QPS / p99 306ms → fsync 移出锁 455 / 97ms → 单 applier 组提交 1555 /
43.8ms → MVCC + 融合自增插入 + 过滤下推历史无 UPDATE 混合基线 ~2819 / 28ms →
索引+隔离级别/行锁+多写者 leader 组提交（10% UPDATE 混合）~2100–2250 / ~28–34ms。

隔离场景：只写 8×1000 ≈ 2100 QPS（fsync 受限）；空/小表只读 16×1000 ≈ 11k QPS；
8000 行表只读在未建索引时 ≈ 460 QPS（全表扫描）；loadgen 为 `w` 建二级索引后热点读走索引路径。

**10k QPS 在本机不可达**（2 vCPU 且客户端与服务端共享；8 同步写者 × 2.25ms fsync
的绝对写上限 ≈ 3555/s；24000 语句 10k QPS 需要 2.4s，等于零 CPU 与零调度损耗；
叠加客户端共享 CPU 与并发调度开销）。完整推导与并发模型见
[`concurrency.md`](concurrency.md)。再往上需要结构性功能：流式扫描/过滤/top-K
下推（不克隆命中行）、有界提交队列（满载拒绝/排队，ER 1203）、连接超时、
`SHUTDOWN` 先排空队列再 checkpoint。

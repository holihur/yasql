# 运维、部署与性能基线

## 命令行选项

| 选项 | 说明 | 默认值 |
| --- | --- | --- |
| `-h, --host <ADDR>` | 监听地址 | `127.0.0.1` |
| `-P, --port <PORT>` | 监听端口 | `3306` |
| `-u, --user <NAME>` | 接受的用户名 | `root` |
| `-p, --password <PASS>` | 期望密码；空表示仅接受空密码响应/空口令 scramble（不支持任意密码） | 空 |
| `--storage <KIND>` | 存储引擎：`memory`（易失）/ `wal`（通用崩溃安全）/ `wal-fast`（专用高吞吐 WAL） | `memory` |
| `--data-dir <PATH>` | `wal` 引擎的数据目录 | `./data` |
| `--tls-cert <PEM>` | 证书链（PEM）；与 `--tls-key` 同时给出才启用 TLS | 未启用 |
| `--tls-key <PEM>` | 私钥（PEM） | 未启用 |
| `--config <FILE>` | key=value 配置文件（CLI 参数优先） | 无 |
| `--log-level <LVL>` | `error` / `warn` / `info` / `debug` | `info` |
| `--log-file <PATH>` | JSON 事件日志文件；设置后启用内置滚动（未设置写 stderr，不内置滚动） | 未设置 |
| `--log-max-size <SZ>` | 按大小滚动阈值（字节，支持 `B/K/KB/M/MB/G/GB`；0 关闭） | `10485760`（10MB） |
| `--log-rotate-secs <N>` | 按时间间隔滚动秒数（0 关闭） | `86400` |
| `--log-keep-files <N>` | 保留的历史滚动文件数 | `7` |
| `--slow-query-ms <N>` | 慢查询阈值（毫秒，0=关闭） | `0` |
| `--max-connections <N>` | 并发连接上限，超出返回 `ERROR 1040` | `256` |
| `--daemon` | 后台守护进程模式：父进程等待监听端口就绪后返回；子进程 `setsid` 脱离会话（无 Rust `unsafe`），stdout/stderr 重定向到 `--log-file` 或 `/dev/null` | 关闭 |
| `--pid-file <PATH>` | PID 文件；监听端口绑定/存储打开后写入，优雅退出时删除；`--daemon` 缺省为 `data-dir/yasql.pid`（非 memory）或 `/tmp/yasql-<port>.pid` | 无 |
| `--help` / `--version` | 帮助 / 版本 | |


## 字符集与会话默认值

CLI 没有新增字符集选项；默认服务端/连接/库字符集与 collation 为 `utf8mb4` /
`utf8mb4_0900_bin`，每条连接由握手 charset/collation 独立设置
`character_set_client/connection/results` 与 `collation_connection`，不共享可变状态。
`SET NAMES`/`SET CHARACTER SET`/`SET character_set_*`/`collation_*` 在 `SET` 时校验
（未知/未支持字符集 1115、collation 1273、不匹配 1253），支持 `DEFAULT` 重置与
`USE db` 后刷新 `character_set_database`/`collation_database`；表/库/列 charset 与
collation 随 WAL/快照/checkpoint 持久化。完整支持矩阵与未实现边界见
[`charset.md`](charset.md)。

## 配置文件

`--config FILE` 读取 `key = value`（也接受 `key: value`）的简单配置；`#` / `;` 开头
与 `[...]` 行被忽略；键名大小写不敏感且 `_` 归一为 `-`。**CLI 参数覆盖配置文件**
（文件作为默认值先加载，再应用命令行）。

支持的键：`host`、`port`、`user`、`password`、`storage`、`data-dir`、`tls-cert`、
`tls-key`、`log-level`、`log-file`、`log-max-size`、`log-rotate-secs`（别名
`log-rotate-seconds`）、`log-keep-files`（别名 `log-keep`）、`slow-query-ms`
（别名 `slow-query`）、`max-connections`（别名 `max-conn`）、`daemon`
（`true/false`）、`pid-file`（别名 `pid_file`）。

```ini
# yasql.conf
port = 3399
host = 127.0.0.1
storage = wal
data_dir = /tmp/yasql-data
slow_query_ms = 25
log-level = warn
max_connections = 128
log_file = /var/log/yasql/events.jsonl
log_max_size = 10MB
log_rotate_secs = 86400
log_keep_files = 7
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
- 级别过滤由 `--log-level` 控制：当前 JSON 事件为 `error`（`query_error`）与
  `warn`（`slow_query`），`info`/`debug` 作为阈值接受并保留（启用 `error-analysis`
  时另有 `info` 的 `error_analysis_summary`）；启动/关闭控制台信息直接写到 stdout，
  不受 `--log-level` 过滤。未设置 `--log-file` 时 JSON 事件写 stderr；设置后只写该
  滚动文件（不再重复写 stderr），控制台输出仍走 stdout/stderr。

## 内置日志滚动（`--log-file`）

- 只对 `--log-file` 指定的结构化 JSON 事件生效：按 **大小** 与 **时间** 两个条件
  在每次写日志前检查，任一触发即滚动；默认 `10MB` 或 `86400s`（每天），两者均可通过
  `--log-max-size 0` / `--log-rotate-secs 0` 单独关闭；`--log-keep-files` 保留最近
  N 个历史文件（默认 7；0 表示不保留历史文件）。`--log-max-size` 支持纯字节数或
  `K/KB/M/MB/G/GB` 后缀（1024 进制，也接受小写）。
- 历史文件名格式：`<stem>-YYYYMMDD-HHMMSS-NNN.<ext>`（UTC 时间 + 三位序号防同秒冲突；
  无扩展名时省略 `.<ext>`）；滚动采用同目录 `rename` 后重新打开活动文件，每行写入后
  `flush`，不 `fsync`。超过保留数量时按文件名从旧到新删除（忽略非匹配文件）。
- 启动时自动创建父目录并打开/校验日志文件；路径不可写或不存在会导致启动失败，不会
  静默丢弃日志。写入失败回退到 stderr 输出并带 `yasql: cannot write log file` 前缀。
- 该功能只滚动 JSON 日志文件；控制台 stdout/stderr 若由 shell 重定向到文件，仍需使用
  外部 logrotate 或另行管理。时间滚动是自上次打开/滚动起的间隔，不是日历零点；且只在
  有下一条日志写入时触发检查（空闲时不会定时轮转）。日志/历史文件不含自动压缩。
- `--log-file` 与编译期 `error-analysis` feature 可独立使用。

## 守护进程与系统服务

### 后台守护进程（`--daemon`）

```bash
# 后台运行；父进程在监听端口就绪后退出并打印 pid
./target/release/yasql --daemon --storage wal --data-dir /var/lib/yasql \
  --log-file /var/log/yasql/yasql.log --pid-file /run/yasql/yasql.pid
```

- 父进程通过安全 `std::process::Command` 重新执行自身子进程并设置内部环境变量；
  C 构造桩在子进程入口调用 `setsid()`（不引入 Rust `unsafe`），stdin/stdout/stderr
  重定向到 `--log-file`（未设置时为 `/dev/null`）。推荐始终为 daemon 配置
  `--log-file`；启动/错误信息会写入该文件，结构化 JSON 事件也使用同一路径。
- 子进程在 MySQL/PG/Redis 监听端口、存储后端和 TLS 初始化成功后才写 PID 文件；
  父进程等待 PID 文件出现且子进程存活，因此端口被占用/初始化失败会返回非 0。
  PID 文件默认规则：显式 `--pid-file` 优先；否则 `--storage wal|wal-fast` 且有
  `--data-dir` 时为 `<data-dir>/yasql.pid`；否则 `/tmp/yasql-<port>.pid`。
- 重复启动检测：PID 文件指向存活进程时拒绝启动并返回错误；过期 PID 文件自动清理。
- `SIGTERM`/`SIGINT`/`SIGHUP` 走与前台相同的优雅关闭路径，checkpoint 完成并删除
  PID 文件后退出；`kill -9` 保留 WAL 持久性保证，但 PID 文件可能残留，下次启动会
  自动判断为过期。
- systemd 服务单元直接以前台模式（`Type=simple`）运行，不需要 `--daemon`；推荐生产
  部署优先使用 systemd 托管而非手工 daemon。

### 安装/卸载 systemd 系统服务

仓库提供 `scripts/yasql-service.sh`（发布包 tarball / Release 资产内同名脚本；
也可直接下载运行）：

```bash
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/yasql-service.sh -o /tmp/yasql-service.sh
sudo bash /tmp/yasql-service.sh install --bin /usr/local/bin/yasql --redis-port 6379

# 系统服务（root；默认安装 /etc/systemd/system/yasql.service，运行用户 yasql，数据 /var/lib/yasql）
sudo ./scripts/yasql-service.sh install --bin /usr/local/bin/yasql --redis-port 6379
sudo ./scripts/yasql-service.sh status
sudo ./scripts/yasql-service.sh restart
sudo ./scripts/yasql-service.sh uninstall            # 默认保留 /var/lib/yasql
sudo ./scripts/yasql-service.sh uninstall --purge    # 同时删除服务 WorkingDirectory 数据目录

# 用户服务（非 root 默认 user scope；安装到 ~/.config/systemd/user/yasql.service）
./scripts/yasql-service.sh install --scope user --bin ~/.local/bin/yasql \
  --data-dir ~/.local/share/yasql --no-start
systemctl --user daemon-reload
systemctl --user enable --now yasql.service
```

- 支持的动作：`install`、`uninstall`、`start`、`stop`、`restart`、`status`。
- 常用选项：`--scope system|user`、`--name NAME`、`--bin PATH`、`--data-dir DIR`、
  `--config FILE`、`--run-user USER`（system scope，默认 `yasql`，root 且缺少该
  用户时会创建系统用户）、`--storage KIND`、`--host/--port/--pg-port/--redis-port`、
  `--unit-dir DIR`（打包/测试时覆盖单元目录）、`--no-start`（只写/删单元文件，
  不调用 `systemctl`）、`--purge`、`--dry-run`（仅打印单元/计划）。
- 未指定 `--config` 时生成的 `ExecStart` 为 `<bin> --storage wal --data-dir <DIR>`
  加显式端口/监听参数；指定 `--config FILE` 时优先传 `--config`，仅把显式传入的
  `--storage/--data-dir/--host/--port/...` 作为 CLI 覆盖项追加。
- 系统服务默认 `Restart=on-failure`、`LimitNOFILE=65536`、`KillSignal=SIGTERM`、
  `WorkingDirectory=<data-dir>`；日志由 systemd journal 收集（也可在 `--config` 中
  配置 `--log-file`）。`uninstall` 默认不删除数据目录，只有显式 `--purge` 才清理。
- 用户服务如需开机未登录也运行，可执行 `loginctl enable-linger "$USER"`；无
  systemd 的环境中脚本仍可用 `--no-start` / `--dry-run` 生成或检查单元文件。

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

## 数据库与 Redis 协议端口

默认只启用 MySQL 兼容端口（`--port`）。可选协议默认关闭（`0`）：

- `--pg-port <PORT>`：PostgreSQL wire v3；支持 Startup、Cleartext 密码认证（空密码直接信任）、SSLRequest 拒绝、Simple Query 与基础 Extended Query（Parse/Bind/Describe/Execute/Sync），SQL 经 parser → `yasql-ir` 编译缓存 → VM → 存储层执行。
- `--redis-port <PORT>`：Redis 8.0 standalone 兼容（RESP2/RESP3）：真实 Redis 8.0.0 元数据快照（`COMMAND COUNT=265`、`COMMAND LIST=394`）与完整 arity/flags/子命令/key_specs/文档、String/Bitmap/HLL、Key/Expire、Hash（含字段级 TTL 与 Redis 8 `HGETEX`/`HSETEX`）、List、Set、ZSet、Geo、Stream、`SORT`/`DUMP`/`RESTORE`、多 DB `SELECT`/`MOVE`/`COPY`/`SWAPDB`、`MULTI/EXEC/WATCH`、Pub/Sub、阻塞命令、主动过期与 `maxmemory` 淘汰、`CLIENT/COMMAND/INFO/CONFIG/ACL/MEMORY/SLOWLOG/LATENCY` 等；Lua 5.1 `EVAL`/`EVALSHA`/`SCRIPT`/`FUNCTION` 与 `cjson/bit/cmsgpack/struct` 经 `mlua` 运行，脚本缓存与 SHA-1 由 `IrRuntime` 管理。Redis 适配器只使用 `yasql-storage-api` 的通用 `KvStorage` 隐藏表 `yasql.__yasql_kv_v2`（`kv_apply` 原子批次、行游标扫描、savepoint、过期回收），随 `memory`/`wal`/`wal-fast` 持久化/恢复。
- 配置键：`pg_port`、`redis_port`；示例：`yasql --storage wal --data-dir /data --pg-port 5432 --redis-port 6379`。
- 真实协议回归：`tests/pg_redis_test.sh`（三个引擎的 Redis/PG、认证、事务/PubSub/阻塞/Lua/行为门禁、WAL kill -9 后 KV/表数据恢复）；Redis 8.0 客户端兼容门禁：`bash tests/redis_compat_test.sh`（真实 8.0 元数据快照逐项匹配（265 顶层 / 394 命令名）、368 条安全命令可执行探针、官方测试子集、真实 `redis-server` RESP2/RESP3 差分、`redis-cli`/`redis-benchmark`、三引擎回归与 asynq v0.25.1 Go 客户端套件），细节与已声明的边界见 [`docs/redis_compat.md`](redis_compat.md)。

## 存储 workspace 结构

`Cargo.toml` 定义 workspace：`crates/yasql-core`、`crates/yasql-storage-api`、
`crates/yasql-storage-memory`、`crates/yasql-storage-wal`、`crates/yasql-storage-fast`。
根 `yasql` crate 默认 features `storage-memory`/`storage-wal`/`storage-fast-wal` 全部开启，
因此既有 `--storage memory|wal|wal-fast` 启动方式和所有门禁命令保持不变；
构建/测试可使用 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings`。

## 性能基线与压测门禁

`tests/load.sh`（默认 **QPS ≥ 10000、p99 ≤ 60ms、0 错误**）跑 8 写 16 读 × 1000 条
（24000 语句，专用 `wal-fast` 引擎）；写者每 10 条夹 1 条 `UPDATE ctr SET n = n + 1 WHERE id = 1`
（共 800 条并发更新），结束后 loadgen 校验计数器等于更新总数，丢失更新会让门禁失败。
本机（2 vCPU、ext4）实测：

| 指标 | 值 |
| --- | --- |
| QPS | ~12.8–13.8k（最终版并行 ACK + CPU 亲和/RT 调度；含 10% UPDATE 共享计数器） |
| p50 | ~0.41 ms |
| p95 | ~1.65 ms |
| p99 | ~1.89–2.23 ms |
| 错误 | 0 |
| 无丢失更新校验 | `verify updates=800 counter=800 ok` |

历史：锁内 fsync 303 QPS / p99 306ms → fsync 移出锁 455 / 97ms → 单 applier 组提交 1555 /
43.8ms → MVCC + 融合自增插入 + 过滤下推历史无 UPDATE 混合基线 ~2819 / 28ms →
索引+隔离级别/行锁+多写者 leader 组提交（10% UPDATE 混合）~2100–2250 / ~28–34ms →
专用 `wal-fast` 引擎（稀疏预分配 WAL、提交线程组提交、deferred OK/ERR ack、二级索引按主键 Top-K、
增量 UPDATE、快速 INSERT/SELECT/UPDATE 路径、KeyKey 内联键与线程本地元数据缓存）
~12.8–13.8k / ~1.89–2.23ms（最终连续 3 次门禁复跑：13645.8 / 13791.4 / 12783.1 QPS，
p99 2068 / 1890 / 2233 us；含 10% UPDATE，并行 ACK + CPU 亲和/RT 调度，均 0 错误且
`verify updates=800 counter=800 ok`；较基线中位 11131.7 提升 +22.6%；原始门禁日志归档
在 `docs/perf/`，含同调度基线参考与 `scripts/sched_exec.sh` 自动回退说明）。

隔离场景（`wal-fast`）：只写 8×1000 ≈ 4.4–4.7k QPS（受 fsync/组提交轮次限制）；
只读 16×1000 ≈ 17–20k QPS；8000 行表只读在热点列 `w` 建二级索引后走索引 Top-K。

10k QPS 门禁在 2 vCPU 上通过专用引擎达成；第二轮优化后最终中位 **13645.8 QPS**
（p99 ~1.89–2.23ms，较基线 +22.6%）；通用 `wal` 引擎仍保留原有通用实现与
~2100–2250 QPS 基线。优化前 profiling/CPU/锁等待基线（服务端 CPU、batch/fsync 计数、读路径 ~1.5ms CPU/query、
`fdatasync` 基准）见 [`concurrency.md`](concurrency.md#性能剖析与-cpu--锁等待基线优化前可复核)；
完整推导、架构与并发模型见 [`concurrency.md`](concurrency.md)；
后续可继续做流式扫描/过滤/top-K 下推、`Arc<State>` 快照读、有界提交队列
（满载拒绝/排队，ER 1203）、连接超时与 `SHUTDOWN` 排空等结构性优化。

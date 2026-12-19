# Redis 8.0 客户端兼容目标与现状

## 验收基线

- 上游版本：`redis/redis` tag **8.0.0**（命令元数据 `src/commands/*.json` 与官方
  `tests/` 中客户端可观察语义作为兼容基线）。
- 纳入：Redis 8.0 standalone 核心 server 命令、RESP2/RESP3、Lua 5.1
  `EVAL`/`EVALSHA`/`FUNCTION` 脚本、事务 `MULTI/EXEC/WATCH`、Pub/Sub、阻塞命令、
  核心数据类型（String/Bitmap/HLL、Key/Expire、Hash、List、Set、ZSet、Geo、Stream）、
  WAL 持久化（`wal`/`wal-fast`）与重启恢复。
- 不纳入：Redis 8.0 内置模块命令（JSON/Query/TimeSeries/概率结构等）、
  `MODULE LOAD`、Cluster/Sentinel/主从复制多节点协议；客户端连接 standalone 时对
  相关命令按官方未启用语义返回错误。
- 依赖：经用户批准引入纯 Rust 侧白名单依赖 `mlua`（vendored Lua 5.1），用于 Redis
  脚本；仓库自有代码继续保持零 `unsafe`。

## 当前已实现（持续迭代中）

- 事务/PubSub/阻塞/过期与 Lua：`MULTI`/`EXEC`/`DISCARD`/`WATCH`/`UNWATCH`；
  `SUBSCRIBE`/`PSUBSCRIBE`/`SSUBSCRIBE`/`PUBLISH`/`SPUBLISH`/`PUBSUB` 与跨连接消息
  推送；`BLPOP`/`BRPOP`/`BLMOVE`/`BRPOPLPUSH`/`BLMPOP`/`BZPOPMIN`/`BZPOPMAX`/
  `BZMPOP`/`XREAD`/`XREADGROUP BLOCK`；100ms 后台主动过期与惰性过期；Lua 5.1
  `EVAL`/`EVALSHA`/`SCRIPT` + `cjson`/`bit`、`redis.call/pcall/error_reply/status_reply/sha1hex`。
- 协议/命令框架：RESP2 + RESP3 编解码（Map/Set/Bool/Double/Null/Push/BigNumber）、
  `HELLO 2|3`、全 405 条 Redis 8.0 命令元数据注册表与 arity/未知命令/子命令错误、
  `COMMAND`/`COUNT`/`INFO`/`DOCS`/`LIST`/`GETKEYS`、`CLIENT` 常用子命令、
  `INFO` 分节、`CONFIG GET/SET`、`MODULE LIST`、`TIME`、`RESET`、多 DB `SELECT`
  （0..15）与 `FLUSHDB/FLUSHALL` 选项校验；基础数据命令：
  `PING/ECHO/SET/GET/DEL/EXISTS/TTL/EXPIRE/INCR/DECR`、Hash/Set/List 基础操作、
  `TYPE/KEYS/SCAN/DBSIZE` 等。
- Lua 脚本：`EVAL`/`EVAL_RO`/`EVALSHA`/`EVALSHA_RO`、
  `SCRIPT LOAD/EXISTS/FLUSH/KILL/DEBUG`；`redis.call`/`redis.pcall`/
  `error_reply`/`status_reply`/`sha1hex`/`log`、`KEYS`/`ARGV`；嵌套命令经
  `yasql-ir` KV VM 执行，脚本缓存（SHA-1）按 `IrRuntime` 生命周期管理。
- 存储：Redis 适配器只依赖 `yasql-storage-api` 的通用 KV 接口（`KvStorage`）：
  隐藏表 `yasql.__yasql_kv_v2` 以复合主键 `(ns,k)` 保存二进制键/值与可空绝对过期
  时间；`kv_apply` 通过 `Storage::commit_txn` 提交原子多键批次，`kv_scan` 提供有序
  游标分页，`kv_flush/kv_clear/kv_purge_expired` 提供命名空间清理与过期回收。
  `memory`/`wal`/`wal-fast` 共用 conformance 与重开测试，`kill -9` 后 KV 恢复由
  `tests/pg_redis_test.sh` 覆盖；Redis 协议 crate 不依赖具体存储引擎实现。

## 待补齐（按里程碑）

1. 协议/命令框架：RESP3、`HELLO`、完整 arity/子命令/错误文本、`CLIENT/COMMAND/INFO`、
   多 DB `SELECT`、真游标 `SCAN`、主动过期。
2. 全部核心类型命令与高效数据结构编码（当前集合整值重写，需改为增量持久化模型）。
3. 事务、Pub/Sub、阻塞命令、过期/淘汰策略、监控/运维命令。
4. 官方测试集客户端可观察子集 + 真实客户端（redis-py/go-redis/node-redis/Jedis 等）
   + 官方 `redis-server 8.0` 协议差分门禁。

## 验证命令

```bash
bash tests/redis_compat_test.sh
bash tests/pg_redis_test.sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash tests/repo_policy_check.sh
python3 scripts/generate_compat.py --check
python3 scripts/generate_orm_report.py --check
```

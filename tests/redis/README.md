# Redis 8.0 兼容元数据、行为与真实客户端门禁

- `commands_8.0_full.json` 是从真实 `redis-server` 8.0.0（`redis/redis` tag `8.0.0`，
  commit `e91a340e241cf0abe3c6a0c254214fbe4aa1d95f`）采集的 RESP3 类型化元数据快照：
  `COMMAND`（265 顶层命令 + 嵌套子命令）、`COMMAND DOCS`、`COMMAND LIST`（394 命令名）、
  `ACL CAT` 与各 ACL 类别映射；不复制上游实现源码。
- `help_8.0.json` 是从同一真实 Redis 8.0.0 实例采集的 `HELP` 子命令输出（13 个命令容器家族，RESP 简单字符串数组），用于 `CLIENT/COMMAND/ACL/PUBSUB/CONFIG/FUNCTION/SCRIPT/XINFO/XGROUP/OBJECT/... HELP` 的官方输出对齐。
- `commands_8.0.tsv` 是该快照的紧凑投影（394 行，供 `yasql-ir` 校验 arity/容器）；
  `scripts/extract_redis_commands.py` 仍可从 Redis 源码 `src/commands/*.json` 生成源码事实清单。
- 运行时/单测通过 `yasql-protocol-redis` 的 `commands` 模块读取完整 JSON 快照，覆盖
  `COMMAND COUNT/LIST/INFO/DOCS/GETKEYS/GETKEYSANDFLAGS`、嵌套子命令/key_specs/flags、
  ACL 类别、arity 校验、未知命令/子命令错误与 RESP2/RESP3 编码。

## 验证脚本

- `tests/redis_compat_test.sh`：总门禁
  - `tests/redis_command_probe.py`：对快照中 368 条安全命令/子命令逐条真实调用，发现
    任何 `not implemented`/`unknown command` 即失败（其余排除的 12 个内置 Vector Set
    模块 `V*` 命令、危险/阻塞/流式/状态类命令由行为、事务、PubSub 与阻塞套件覆盖；
    `V*` 按 Boundaries 明确不纳入行为范围但保留真实 8.0 元数据）。
  - `tests/redis_official_subset.py`：适配自官方 Redis 8.0.0 测试组
    （`type/string|hash|list|set|zset|bitops|stream.tcl`、`expire.tcl`、`script.tcl`、
    `multi.tcl`、`protocol.tcl`）的客户端可观察子集。
  - `tests/redis_differential.py`：临时启动真实 `redis-server`（优先 Redis 8.0，回退 7.x），
    对同一组命令在 RESP2 与 RESP3 下比较返回类型与值（含 Map/Set/Double/PairMap、Lua
    `setresp`、事务、排序、Stream、ACL 鉴权、FUNCTION/Lua 错误、严格整数解析、LCS IDX、
    CLIENT 校验与 XINFO/过期语义等）。
  - 真实客户端：`redis-cli`（RESP2/RESP3/`--pipe`）、`redis-benchmark`。
  - `tests/pg_redis_interop.py`：三引擎（`memory`/`wal`/`wal-fast`）协议、行为与
    `kill -9` 恢复回归。
  - `tests/redis_asynq_test.sh`：外部 asynq `v0.25.1`（commit
    `489e21920b92ae6acfc19c54de91166e56817620`）Go 客户端套件，使用真实 go-redis/v9
    执行队列 Lua 脚本、事务、阻塞弹出与调度回归（临时克隆到 `mktemp` 目录，不提交源码）。
- `tests/redis_behavior_interop.py`：键空间 DB 语义、RESP3 类型、`WATCH` 修改后还原、
  `MULTI/EXEC` overlay 原子提交、`CONFIG`/`INFO`/`maxmemory` 驱逐与 OOM、Lua
  `cjson`/`bit`/`cmsgpack`/`struct`/`setresp`、`FUNCTION`/`FCALL`、HLL 精度与
  `PFDEBUG`、`SORT BY/GET/STORE`、真实游标 `SCAN`、`CLIENT`/`COMMAND`/`MEMORY`/`ACL`
  与管理命令。
- `tests/redis_data_interop.py` / `tests/redis_tx_pubsub_interop.py`：全数据类型、
  事务/PubSub/阻塞/主动过期与 `kill -9` 跨类型恢复。
- 通用存储接口 conformance 与 Redis 适配器单测：`tests/redis_storage_interface_it.rs`
  及三引擎 `run_kv_conformance`（原子批次、条件写、游标扫描、savepoint 恢复、过期清理）。
- 完整范围、已知边界与统计见 `docs/redis_compat.md`；测试清单见 `docs/testing.md`。

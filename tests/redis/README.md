# Redis 8.0 兼容元数据与协议回归

- `commands_8.0.tsv` 是从 `redis/redis` tag `8.0.0`（commit
  `e91a340e241cf0abe3c6a0c254214fbe4aa1d95f`）的 `src/commands/*.json`
  提取的命令事实清单（名称、arity、flags、group、ACL 分类、key 范围、摘要等）；
  不复制上游实现源码。
- 重新生成：
  ```bash
  python3 scripts/extract_redis_commands.py /path/to/redis-8.0.0 > tests/redis/commands_8.0.tsv
  ```
- 运行时/单测通过 `yasql-protocol-redis` 的 `commands` 模块读取该清单，覆盖
  `COMMAND`/`COMMAND COUNT`/`COMMAND INFO`/`DOCS`/`LIST`/`GETKEYS`、arity 校验、
  未知命令/子命令错误与 RESP2/RESP3 编码。
- 协议回归见 `tests/pg_redis_interop.py`：HELLO 2/3、CLIENT、COMMAND、INFO、
  CONFIG、MODULE LIST、TIME、多 DB SELECT、RESET 与 Lua 脚本。

- `tests/redis_compat_test.sh` 是总门禁：验证 Redis 8.0.0 命令元数据
  `COMMAND COUNT/LIST/INFO/DOCS` 与 TSV 100% 对应、Redis 协议 crate 不依赖
  具体存储引擎，并用真实 `redis-cli`（RESP2/RESP3/`--pipe`）与
  `redis-benchmark` 连接临时 yasql；随后运行 `tests/pg_redis_interop.py`
  （memory/wal/wal-fast 三引擎、事务/PubSub/阻塞/主动过期/Lua、`kill -9`）。
- `tests/redis_data_interop.py` / `tests/redis_tx_pubsub_interop.py` 为真实
  RESP 客户端数据/事务回归，由 `tests/pg_redis_interop.py` 在三引擎执行。

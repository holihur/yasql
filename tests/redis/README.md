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

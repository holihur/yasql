# PG / Redis 协议原始输出

可复现命令（先 `cargo build` 或设置 `YASQL_BIN`）：

```bash
cargo build
YASQL_BIN=target/debug/yasql python3 tests/pg_redis_interop.py | tee docs/protocol/pg_redis_interop.log
# 或
bash tests/pg_redis_test.sh
```

脚本覆盖：PostgreSQL wire v3（SSLRequest 返回 N、Startup、cleartext 密码认证、Simple Query、Extended Parse/Bind/Describe/Execute/Sync、参数绑定/类型/NULL、错误路径）、Redis RESP2（AUTH、首批字符串/哈希/集合/列表/TTL 命令、错误响应、并发 INCR/SET/GET）、三引擎（memory/wal/wal-fast）以及 WAL 引擎 `kill -9` 重启后的 KV 与 SQL 表数据恢复。

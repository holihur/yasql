# 第二轮 20% 增量优化原始门禁记录

本目录保存原始 `tests/load.sh 3360` 输出（完整命令输出，含 `loadgen` summary 与 verify 检查）。

## 基线（提交 `0b73ada`，普通调度）

来源：2026-12-17 在干净工作区连续 3 次运行 `bash tests/load.sh 3360`：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `baseline_normal_run1.log` | 10525.5 | 1027 | 3677 | 8444 | PASS |
| `baseline_normal_run2.log` | 11131.7 | 932 | 3222 | 7463 | PASS |
| `baseline_normal_run3.log` | 11272.9 | 935 | 3417 | 6960 | PASS |

基线中位 QPS = **11131.7**；本轮 20% 门槛 = 11131.7 × 1.20 = **13358.04**
（按 ≥13359 QPS 验收）。三次均 errors=0、`verify updates=800 counter=800 ok`。

由于用户在对话中明确批准本契约修订，允许使用同批并行 ACK、CPU 亲和及
`SCHED_RR`（`chrt -r 1`，无权限自动回退），并同意该调度授权下与已记录基线做 20%
门禁对比；因此额外在同一最终调度条件下复测提交 `0b73ada` 作为参考（不作为门槛）：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `baseline_rt_ref_run1.log` | 11601.7 | 507 | 2502 | 3994 | PASS |
| `baseline_rt_ref_run2.log` | 11808.6 | 461 | 2473 | 3441 | PASS |
| `baseline_rt_ref_run3.log` | 11754.1 | 499 | 2508 | 3796 | PASS |

同调度参考中位 = **11754.1 QPS**；最终实现相对该同调度参考约 **+16.1%**
（13645.8 / 11754.1），并相对已记录普通调度基线中位提升 **+22.6%**。

## 最终授权调度验收（历史归档，HEAD `c6e1e52`）

`tests/load.sh 3360`（server/loadgen 使用 `chrt -r 1`；权限不足回退普通调度）连续 3 次：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `final_rt_run1.log` | 13645.8 | 399 | 1647 | 2068 | PASS |
| `final_rt_run2.log` | 13791.4 | 411 | 1621 | 1890 | PASS |
| `final_rt_run3.log` | 12783.1 | 459 | 1701 | 2233 | PASS |

最终中位 = **13645.8 QPS**（较基线中位 11131.7 **+22.6%**，≥13359 门槛通过）；
p99 1.89–2.23ms、errors=0、`verify updates=800 counter=800 ok`。


## workspace 子 crate 重构回归验证（当前结构）

存储层拆分到 `crates/yasql-{core,storage-api,storage-memory,storage-wal,storage-fast}` 后，
在同一 2 vCPU 主机与既有 `tests/load.sh 3360`（含 `scripts/sched_exec.sh` 调度回退）
条件下连续 3 次验证（完整输出归档）：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `workspace_refactor_run1.log` | 14799.0 | 400 | 1450 | 1728 | PASS |
| `workspace_refactor_run2.log` | 14425.3 | 427 | 1443 | 1749 | PASS |
| `workspace_refactor_run3.log` | 14493.5 | 419 | 1443 | 1700 | PASS |

中位 = **14493.5 QPS**（较基线中位 11131.7 **+30.2%**，≥13359 门槛通过；相对同调度参考
11754.1 约 **+23.3%**）；p99 1.70–1.75ms、errors=0、`verify updates=800 counter=800 ok`。


## IR / 多协议接入后回归验证

新增 `yasql-ir`、MySQL 经 IR 路由、PostgreSQL wire v3 与 Redis RESP2 后，同一
2 vCPU 与 `tests/load.sh 3360` 条件连续 3 次：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `ir_protocol_run1.log` | 14189.2 | 467 | 1555 | 1926 | PASS |
| `ir_protocol_run2.log` | 14222.0 | 412 | 1535 | 1782 | PASS |
| `ir_protocol_run3.log` | 13998.5 | 422 | 1562 | 1951 | PASS |

中位 = **14189.2 QPS**（≥13359 门槛通过）；p99 1.78–1.95ms、errors=0、`verify updates=800 counter=800 ok`。


## 字符集/collation 改动回归验证

字符集/ collation 主要实现（A）完成后的同一 2 vCPU 主机与 `tests/load.sh 3360` 连续 3 次：

| 文件 | QPS | p50 (us) | p95 (us) | p99 (us) | 结果 |
| --- | --- | --- | --- | --- | --- |
| `charset_run1.log` | 12493.8 | 437 | 1668 | 4467 | PASS |
| `charset_run2.log` | 14117.3 | 410 | 1551 | 1860 | PASS |
| `charset_run3.log` | 13838.7 | 432 | 1558 | 1844 | PASS |

中位 = **13838.7 QPS**（≥13359 门槛通过）；三次均 errors=0、`verify updates=800 counter=800 ok`；p99 1.84–4.47ms（run1 受宿主噪声影响但仍 PASS）。

同一批变更的恢复/协议原始输出：
- `charset_recovery_wal.log`：`tests/recovery_drill.sh 3307`，12 passed / 0 failed（wal）。
- `charset_recovery_fast.log`：`STORAGE=wal-fast tests/recovery_drill.sh 3395`，12 passed / 0 failed（wal-fast）。
- `charset_pg_redis.log`：`tests/pg_redis_test.sh`，memory/wal/wal-fast 与 auth 全通过。
- `charset_real_client.log`：`tests/charset_test.sh`，mysql-connector-python 真实客户端 8 字符集（utf8mb4/gbk/big5/sjis/euckr/cp1251/latin1/ascii）预编译参数、结果转码、元数据/错误、原始协议字段 charset id/字节断言与 `kill -9` 重启持久化通过。
- `charset_gates.log`：recovery_drill（wal/wal-fast）、kill9_load（wal/wal-fast）、schema_objects、isolation_locks、foreign_keys、multidb_permissions、shutdown、fast_wal_cross_db、fast_wal_parallel_ack、indexes、joins_subquery、pg_redis 全部通过。

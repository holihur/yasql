# 测试、门禁与 CI

## 测试清单

`cargo test` 共 **141** 项：

| 测试 | 内容 |
| --- | --- |
| lib 单元测试（102） | 存储 conformance/恢复/撕裂尾部/幂等重放/自增、MVCC 快照与 GC、事务提交/冲突、SQL 解析与执行（聚合/JOIN/子查询/函数/类型/DECIMAL/日期）、索引与 EXPLAIN、绑定参数、协议编解码、TLS 等 |
| `src/main.rs`（6） | CLI 参数、配置文件默认值与 CLI 覆盖 |
| `tests/wire_it.rs`（12） | 手写 std 客户端的协议级集成测试：握手、查询、错误、预处理、`autocommit=0` 回滚、TLS、多语句等 |
| `tests/concurrency_it.rs`（4） | 并发不变量：唯一键唯一赢家、自增唯一、读一致、并发 UPDATE 无丢失更新（内存 + WAL） |
| `tests/fuzz_it.rs`（17） | 确定性 fuzz 目标（解析/绑定/二进制参数/协议/WAL 解码等，种子可复现） |

脚本与真实驱动门禁（脚本自行启动/关闭实例，退出码非 0 即失败）：

| 脚本 | 验证内容 | 参考结果 |
| --- | --- | --- |
| `tests/recovery_drill.sh 3307` | 3 轮 `kill -9` / 撕裂尾部 / 重启后行数与内容一致 / 幂等重放 | 12/12 |
| `tests/kill9_load.sh 3370` | 并发写入时随机 `kill -9`，重启后已 ack 数据不丢、无重复/损坏 | 7/7 |
| `tests/interop.sh 3306` | 真实 mysql/mariadb 客户端：类型、事务、DDL、TLS 等 | 23/23 |
| `tests/mtr_subset.sh 3340` | mtr 形态用例（33 例）diff `.result` | 33/33，skip 0 |
| `tests/shutdown_test.sh 3331` | `SHUTDOWN` / SIGTERM 优雅关闭、退出码 0、checkpoint 后重启一致 | 13/13 |
| `tests/dump_roundtrip.sh 3350 3351` | mysqldump 导出 → 新实例导入 → 逐行比对 | 5/5 |
| `tests/load.sh 3360` | 8 写 16 读 × 1000（写者混入 10% UPDATE 共享计数器）：0 错误、无丢失更新、QPS ≥ 2000、p99 ≤ 60ms | PASS（~2240 / ~30ms，verify updates=800 counter=800 ok） |
| `python3 tests/driver_interop.py <port>` | mysql-connector-python：文本 + 预处理二进制协议、错误恢复 | 全过 |
| `python3 tests/sqlalchemy_interop.py <port>` | SQLAlchemy：DDL、事务/回滚、反射、DECIMAL/Numeric | 全过 |

其他：

```bash
cargo bench                             # 协议编解码 / 词法语法 / 引擎 / 存储原语
YASQL_FUZZ_ITERS=200000 cargo test --test fuzz_it   # 放大 fuzz 轮次
cargo llvm-cov --lib --tests            # 覆盖率（需 cargo-llvm-cov）
```

## mysql-test 子集与偏差声明

`tests/mtr_subset.sh` 是 mtr 形态的 runner：每个 `tests/mtr/<name>.test` 是纯 SQL
脚本，`<name>.result` 是期望输出；runner 用真实客户端 `--batch --force` 执行并
diff（归一化行号等易变输出），门禁为 100% 通过、skip ≤20%、用例 ≥30。当前
**33 例、33/33 通过、0 skip**。

**偏差必须明确**：这些用例是**按 yasql 支持面自撰**的 mtr 格式文件，**不是**
MySQL 官方 `mysql-test/t` 原文，也没有 diff 官方 `.result`。原因：

- 官方 802 个 `.test` 里最小的一批几乎全部依赖 `--source include/have_*.inc`
  与平台/管理环境（如 `admin_interface.test`、`mysqld--help-win.test`）；
- 官方 `.result` 依赖 `SHOW WARNINGS` 码表、collation/字符集、逐字错误文案等
  本引擎未实现的行为；
- 尝试抓取候选文件时网络不可靠（6 个候选中 5 个超时）。

因此 t6 的"官方原文 ≥30 例 + 官方 `.result` diff"契约未满足；当前交付是自撰
mtr 形态回归套件，已在本文档与 CHANGELOG 中如实记录，未静默降级。

## CI

`.github/workflows/ci.yml` 两个 job：

- `test`：`cargo build --release`、`cargo test`、Clippy（非阻断）、
  `recovery_drill.sh`、`kill9_load.sh`、`interop.sh`、`mtr_subset.sh`、
  `shutdown_test.sh`、`dump_roundtrip.sh`、`load.sh`，以及真实驱动
  `driver_interop.py` + `sqlalchemy_interop.py`；
- `docker`：`docker build` → 带卷 `docker run` → kill/重启验证卷持久化。

本机不启动 Docker 容器，Docker 验证由 GitHub Actions 首次运行时产出。

## 失败排查

- 脚本失败时会自行输出失败断言与差异；端口被占用时先 `pkill -x yasql`。
- `SHUTDOWN` / SIGTERM 关闭后检查数据目录：`snapshot.dat` 存在且 `wal.log` 为空
  （checkpoint 成功）。
- 恢复演练失败时保留 `--data-dir` 现场可手动重启重放 WAL 复查。

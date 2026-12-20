# AI 原生迭代模型

本文档描述 yasql 的开发迭代方式。目标是让每一轮改动更快闭环、证据可机读、
回归自动兜底，而不是依赖“长实现 → 全量漫游 → 人工审计”的旧节奏。

## 为什么旧方式跟不上 AI

旧方式的问题：

- 一次改很多点，再跑 100 秒全量门禁 + 人工核对文档，反馈周期长；
- 失败信息散落在终端输出里，缺少机器可读分诊与优先级；
- 文档数字、兼容矩阵、manifest 依赖手工同步，容易漂移；
- 人工审计才发现“历史通过用例被塞进 skip”，没有自动历史门禁；
- 验证入口不统一，不知道最小快照测试/全量门禁何时该跑。

AI 的优势是快速生成候选与批量改写，但必须配合**短反馈+硬不变量+自动证据**，
否则只会更快地产生大规模漂移。

## 新迭代模型：四层闭环

### 1. 机器可读待办层（Triage）

- 单一事实源：`tests/go_mysql_server/manifest.tsv`（逐条分类+原因）、
  `history_pass.tsv`（累计历史通过 ID）、`inventory.json`（库存）、
  `COMPATIBILITY.md`（从上述文件+源码测试数自动生成）。
- 用分诊命令把 2674 条 skip/xfail 归并为可执行工作包：
  ```bash
  python3 scripts/iterate.py triage --top 20
  ```
  输出类别分布与按规范化失败模式聚合的 Top 组，AI 每次只取一个内聚工作包
  （一个文件/声明/文件系列），避免跨模块大杂烩。

### 2. 秒级定向评测层（Targeted Eval）

- `scripts/iterate.py cases` 自动起停隔离内存实例，只跑选定 case/decl/file，
  真实 MySQL 协议客户端严格比较，输出 JSON report、失败摘要与分阶段耗时。
  默认使用 `target/debug/yasql`，避免每次小改动都触发带 fat LTO 的 release 构建；
  发布/性能验证再显式传 `--profile release`：
  ```bash
  python3 scripts/iterate.py cases --file function_queries.go --build   # debug 构建，秒级反馈
  python3 scripts/iterate.py cases --id queries.go:QueryTests:638 --reuse-server
  python3 scripts/iterate.py cases --stop-server
  python3 scripts/iterate.py cases --profile release --build --id queries.go:QueryTests:638
  python3 scripts/iterate.py cases --id queries.go:QueryTests:638 --timing-json /tmp/case-timing.json
  ```
  `--reuse-server` 复用同一个 memory 实例，仅首次支付启动/编译成本；runner 会在
  每个 case/group 前重置 fixture 状态。每次输出包含 `build/server_start/cases/total`
  耗时，可用 `--timing-json` 落成机器可读指标。
- 修复必须同时落两层回归：
  - 引擎/存储层单测：`src/sql/engine/tests.rs`（或 storage conformance）；
  - 真实协议/客户端回归：`tests/wire_it.rs` 或对应 `tests/*interop*.py` 门禁。
- 任何“让用例变绿”的修改都必须是产品语义修复：不得放宽比较器、扩大归一化、
  删除测试、或把已启用/历史通过 ID 移入 manifest。

### 3. 快速验证层（Fast Verify）

一个批次内每次改动后运行（通常数秒到数十秒）：

```bash
# 只测受改动影响的 workspace crate（含反向依赖；仅文档/脚本变更时只跑 policy）
python3 scripts/iterate.py verify --changed origin/main

# 批次边界或提交前再跑完整快速验证
cargo test --workspace -q
cargo clippy --workspace --all-targets -- -D warnings
bash tests/repo_policy_check.sh
```

`verify --changed [REF]` 通过 `git diff` + `cargo metadata` 映射改动文件到所属
crate 及其反向依赖，避免只改一个 crate 也重复跑全部 workspace 测试；策略/生成文档
检查仍每次执行。需要完整证据时不要传 `--changed`。

`repo_policy_check.sh` 将硬约束前置为自动检查：

- 零 Rust `unsafe`；
- Cargo 直接依赖白名单；
- 上游 provenance commit hash 在所有文档/代码一致；
- 不跟踪 `__pycache__`/`.pyc`；
- `COMPATIBILITY.md` 未过期（`generate_compat.py --check`）；
- 发布/许可文档齐全。

### 4. 全量门禁 + CI 终审层（Full Gate / CI）

只在批次边界或 push 前运行：

```bash
python3 scripts/iterate.py verify   # cargo test + clippy + policy
python3 scripts/iterate.py gate     # 全量 go-mysql-server gate (~100s)
```

CI（`.github/workflows/ci.yml`）运行全部既有门禁（WAL 恢复、kill -9、真实客户端、
TLS、mtr 子集、gms gate、shutdown、mysqldump、load、驱动、Docker 卷持久化）。
CI 将原先串行的 `test` 链拆成 `rust` / `protocol_interop` / `wal_durability` /
`wal_sql` / `fast_wal` / `gates` 并行作业，`rust` 只构建一次 release 二进制与
`loadgen` 并上传 artifact，其余作业设置 `YASQL_SKIP_BUILD=1` 复用 artifact，不再
重复执行 release 构建；聚合作业 `test` 仍要求所有作业成功。本地/CI 执行脚本时
设置 `YASQL_SKIP_BUILD=1` 可跳过脚本内的重复 `cargo build --release`，用于复用
已经构建好的二进制；默认不跳过，保持手工运行脚本的自包含行为。
`tests/go_mysql_server/history_pass.tsv` 在 `--mode gate` 下强制历史 ID 不得进入
manifest、不得被静态 skip 且必须实际执行通过，否则以 `history-regression` 失败。

## 并行与协作

- **worktree/agent 并行**：互不冲突的模块（如函数语义 vs 索引/存储修复）可在独立
  worktree/分支并行开发，各自用定向评测闭环。
- **共享文件串行**：`manifest.tsv`、`history_pass.tsv`、`COMPATIBILITY.md`、
  `CHANGELOG.md` 由整合者统一更新或串行编辑，避免并发改写冲突。
- **同仓库规范**：`AGENTS.md` 是给 AI agent 的硬契约；`CONTRIBUTING.md` 面向人类
  贡献者；两者共享同一套门禁命令与不变量。

## 自动化文档与发布

- 兼容矩阵：`scripts/generate_compat.py` 从实时 manifest/history/库存/源码测试数
  生成根目录 `COMPATIBILITY.md`，CI `--check` 防漂移。
- 发布：`release.yml` 在 `v*` tag 自动测试、打包 Linux 二进制、生成 `SHA256SUMS`
  与 CycloneDX SBOM、发布 GitHub Release 与 GHCR Linux amd64 镜像；当前**仅提供
  Linux 版本**。
- 安全：`SECURITY.md` + `docs/security.md` 定义私密报告、默认安全行为、威胁模型、
  部署加固与边界；漏洞修复通过正常门禁合并并更新 CHANGELOG。

## 指标与复盘

每轮批次记录四个指标，保持迭代速度可度量：

1. **Cycle time**：从 triage 选组到 targeted cases 全绿的时间；
2. **First-pass rate**：定向修复一次通过率（失败原因归类）；
3. **Regression count**：历史通过/既有门禁回归数（必须为 0）；
4. **Token/tool cost**：是否因缺少定向反馈而重复全量扫描（目标逐轮下降）；
5. **Time-to-first-feedback**：`cases`/`verify` 的 `--timing-json` 中的 `total` 与
   `build/server_start/cases` 分阶段耗时；
6. **Gate-run count**：单个修复平均触发完整 gate 的次数，批次边界之外应保持为 0。

复盘只做三件事：更新 `AGENTS.md`/脚本减少人工步骤、把新边界加入 manifest 分类与
`COMPATIBILITY.md`、删除已修复的 skip。禁止用“扩大 skip”当作迭代优化成果。

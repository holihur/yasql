# AGENTS.md — AI-native iteration contract

This repository is developed with AI coding agents. Follow this fast, evidence-driven
loop instead of long manual sweeps and post-hoc audits.

## Fast loop (default)

1. **Triage machine-readable state first**
   ```bash
   python3 scripts/iterate.py triage --top 20
   ```
   Pick one coherent group (one declaration/file/category). Do not pick a random
   broad rewrite.
2. **Start targeted red/green evaluation**
   ```bash
   python3 scripts/iterate.py cases --file function_queries.go --decl function_queries.go:FunctionQueryTests --build
   # or one case (default debug binary; add --reuse-server for repeated runs):
   python3 scripts/iterate.py cases --id queries.go:QueryTests:638 --reuse-server
   ```
   The helper starts an isolated memory server, runs only selected cases with the
   real MySQL-protocol runner, prints the exact diff/error and phase timings.
   `--build` builds the selected profile (default `debug`; use `--profile release`
   for release/perf checks). `--stop-server` stops a reused server.
3. **Fix product code** (not the comparator, not by widening skip lists). Add the
   smallest engine unit regression in `src/sql/engine/tests.rs` and a wire/real-client
   regression in `tests/wire_it.rs` or an existing interop script.
4. **Fast verify after each batch** (seconds–minute):
   ```bash
   python3 scripts/iterate.py verify --changed origin/main   # affected crates + policy
   # full fast verify at batch boundary / before push:
   cargo test -q
   cargo clippy --all-targets -- -D warnings
   bash tests/repo_policy_check.sh
   ```
   For a repaired gms case, re-run the targeted `iterate.py cases ...` until green.
5. **Update generated/shared artifacts**
   - Remove fixed cases from `tests/go_mysql_server/manifest.tsv`; never add an
     enabled/historical case to skip/xfail.
   - Refresh `COMPATIBILITY.md` with `python3 scripts/generate_compat.py`.
   - Sync any affected current-stat docs (`README.md`, `README.en.md`,
     `docs/testing.md`, `docs/architecture.md`, `CHANGELOG.md`,
     `tests/go_mysql_server/README.md`). Historical snapshots stay historical.
6. **Run the full gate only at batch boundaries / before push**
   ```bash
   python3 scripts/iterate.py verify    # test + clippy + policy
   python3 scripts/iterate.py gate      # full 6201-case gate (~100s)
   ```
   CI (`test` + `docker`) is the final independent verifier; don't repeat a full
   gate for docs-only edits if `repo_policy_check.sh` and generated checks pass.

## Hard invariants

- Zero Rust `unsafe`; direct dependencies only `rustls`, `rustls-pemfile`, `serde`,
  `serde_json`, `mio`, and `mlua` (Redis Lua 5.1 scripting). No Go toolchain or extra Python packages.
- WAL `fdatasync` before ACK stays intact; never trade crash safety for throughput.
- Never weaken/delete existing tests or gates; never mask SQL differences with broad
  normalization or by moving enabled cases into `manifest.tsv`.
- `tests/go_mysql_server/history_pass.tsv` is cumulative: historical IDs must stay
  enabled and passing. Fix root causes in product code.
- Upstream vendor files under `tests/go_mysql_server/upstream/` stay byte-identical.
- Release artifacts are Linux-only for now; update `docs/release.md` if that changes.
- Docs are primarily Chinese (`README.en.md` is the English entry); keep stats in sync
  with `COMPATIBILITY.md`, which is generated and CI-verified.

## Parallel work / worktrees

Independent modules (e.g. one SQL function family vs. a storage/index fix) can be
developed in separate git worktrees/agent sessions. Keep shared files
(`manifest.tsv`, `history_pass.tsv`, `COMPATIBILITY.md`, `CHANGELOG.md`) owned by the
integrator or serialize their edits to avoid merge conflicts. Each session must leave
a reproducible targeted command and pass/fail report in its PR summary.

## Definition of done

- Targeted cases are green; new unit + wire/real-client regressions exist.
- `cargo test --workspace` (213 tests at time of writing across root + 12 workspace member crates), `cargo clippy --workspace --all-targets -- -D warnings`, `repo_policy_check.sh` pass.
- Protocol frontends (MySQL/PostgreSQL/Redis) must execute through `crates/yasql-ir`; safe JIT is IR→bytecode/plan cache only (no native JIT, no new external deps, no `unsafe`).
- Storage engine crates (`yasql-storage-memory`, `yasql-storage-wal`, `yasql-storage-fast`) may depend only on `yasql-core` + `yasql-storage-api`, never on each other; `fast_wal` and `fast_state` stay together.
- No historical pass ID regressed; manifest entries each have a concrete category/reason.
- `COMPATIBILITY.md` regenerated; docs/release/security/provenance consistent.
- Commit/push with concise summary, then confirm GitHub Actions `test` + `docker`.

## 字符集/collation

- 支持矩阵、已实现/未实现边界、静态表来源与复现命令见 `docs/charset.md`；改动画像/元数据/协议/collation 行为时同步 `docs/charset.md` 与 `docs/sql.md`，并运行 `bash tests/charset_test.sh`（需本机 mysql-connector-python）与相关门禁。
- DDL 的库/表/列 `CHARACTER SET`/`COLLATE` 必须保持配对一致并报 1115/1253/1273；未支持字符集/collation 不得静默回退。

## SQLancer（本地持续改进）

- 运行 `tests/sqlancer_test.sh [port]`（首次 `mise trust .mise.toml && mise install` 固定 Java 21.0.2）；脚本固定 SQLancer v2.0.0 jar/依赖 SHA-256，支持 `SQLANCER_ROUNDS`/`SQLANCER_SECONDS`/`SQLANCER_SEED`/`SQLANCER_ORACLE`。不接入 GitHub CI。
- SQLancer 发现的最小复现修复后，必须固化断言到 `crates/yasql-exec/src/engine/tests/part3.rs::sqlancer_compatibility_regressions`（或对应模块单测），并同步测试统计/文档。

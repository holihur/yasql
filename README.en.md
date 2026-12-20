# yasql 1.0.0

[English](README.en.md) | [中文](README.md)

[![CI](https://github.com/holihur/yasql/actions/workflows/ci.yml/badge.svg)](https://github.com/holihur/yasql/actions/workflows/ci.yml)
[![coverage](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2Fholihur%2Fyasql%2Fbadge%2Fcoverage.json&v=2)](https://github.com/holihur/yasql/actions/workflows/coverage.yml)

[Coverage report](https://github.com/holihur/yasql/blob/badge/index.md) · [coverage workflow](https://github.com/holihur/yasql/actions/workflows/coverage.yml)

A **single-node MySQL-protocol-compatible SQL server** written in Rust. The core
(storage engines, WAL, MVCC, indexes, SQL lexer/parser/executor, MySQL protocol,
SHA-1 authentication) is implemented in this repository. Third-party Rust crates
are limited to the audited allow-list `rustls`, `rustls-pemfile`, `serde_json` and
`mlua` (Redis Lua 5.1 scripts) (with their locked transitive dependencies); there is **no Rust `unsafe` code**
(POSIX signal registration uses a tiny C stub compiled by `build.rs`).

> **Scope:** yasql is a focused, crash-safe single-node SQL server for local
> development, CI/test databases, embedded scenarios and protocol/engine
> experimentation. It is **not** a drop-in replacement for a full production
> MySQL cluster. See [COMPATIBILITY.md](COMPATIBILITY.md) for the capability
> matrix and explicit non-goals (replication/binlog, distributed transactions,
> full MySQL 200+ collation UCA language tailoring matrix, GIS, fulltext, vector, events, etc.); implemented 38 charsets/79 mainstream collations and boundaries are listed in [docs/charset.md](docs/charset.md).

## Quick start (Linux)

### One-click install (Linux x86_64)

No clone or build required. The installer downloads the GitHub Release tarball,
verifies it against `SHA256SUMS`, installs `yasql`, and prints its version:

```bash
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh
```

Install a specific version or choose the destination (defaults to `/usr/local/bin`
when writable or running as root, otherwise `~/.local/bin`):

```bash
# specific release
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh -s -- --version v1.0.0

# custom directory
curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | YASQL_INSTALL_DIR="$HOME/.local/bin" sh

# or run the in-repo script directly
YASQL_VERSION=v1.0.0 YASQL_INSTALL_DIR="$HOME/.local/bin" ./scripts/install.sh
```

Only Linux x86_64 artifacts are currently published. The script uses `curl` or
`wget`, verifies the `SHA256SUMS` entry, installs atomically, runs
`yasql --version`, and prints a `PATH` hint if needed. Override defaults with
`YASQL_VERSION`, `YASQL_INSTALL_DIR`, `YASQL_REPO`, or `YASQL_BASE_URL` (mirror).

### Daemon and system service

```bash
# Background daemon (parent returns after listeners are ready)
./target/release/yasql --daemon --storage wal --data-dir ./data \
  --log-file ./yasql.log --pid-file ./yasql.pid

# Install as a systemd system/user service
sudo ./scripts/yasql-service.sh install --bin /usr/local/bin/yasql --redis-port 6379
sudo ./scripts/yasql-service.sh status
sudo ./scripts/yasql-service.sh uninstall        # keeps data unless --purge is passed
```

The service helper supports `install` / `uninstall` / `start` / `stop` / `restart` /
`status`, `--scope system|user`, `--config FILE`, `--run-user USER`, `--data-dir DIR`,
and more; see [`docs/operations.md`](docs/operations.md#守护进程与系统服务).

### Build from source

```bash
cargo build --release
./target/release/yasql                         # 127.0.0.1:3306, root, empty password, memory storage
./target/release/yasql --storage wal --data-dir ./data
./target/release/yasql --storage wal-fast --data-dir ./data   # specialized high-throughput WAL engine
./target/release/yasql --user alice --password 'strong-secret'
./target/release/yasql --tls-cert server.crt --tls-key server.key

mysql -h 127.0.0.1 -P 3306 -u root -e \
  "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(32)); \
   INSERT INTO t VALUES (1,'a'),(2,'b'); SELECT * FROM t ORDER BY id;"
```

Default `root` with an empty password is for local development only. For any
shared or production-like deployment, set a non-empty password, restrict network
access and enable TLS. See [SECURITY.md](SECURITY.md) and
[docs/security.md](docs/security.md).

### Published builds (Linux only for now)

Prebuilt artifacts and container images are currently provided **for Linux only**:

- GitHub Releases: Linux binary tarball (`yasql-<version>-linux-x86_64.tar.gz`)
  with `SHA256SUMS` and an SBOM (`sbom.cdx.json`).
- Docker image: Linux `amd64`, non-root user, persistent volume at `/data`,
  published to GHCR on tagged releases (`ghcr.io/<owner>/yasql`).
- macOS and Windows binaries are not provided at this time; source builds may
  work, but are outside the current release promise.

See [docs/release.md](docs/release.md) for versioning, artifacts, upgrade and
rollback policy.

## Features

- **Durability:** `wal` engine appends CRC32-framed WAL records and calls
  `fdatasync` before ACK; group commit batches fsyncs. Crash recovery truncates
  torn tails, replays idempotently and supports checkpoints. `memory` engine is
  volatile for tests.
- **Transactions & concurrency:** `BEGIN`/`COMMIT`/`ROLLBACK`, MVCC snapshots,
  `READ UNCOMMITTED`/`READ COMMITTED`/`REPEATABLE READ`/`SERIALIZABLE`,
  `SELECT ... FOR UPDATE`/`FOR SHARE`, row/table locks, `1205` lock timeout,
  `1213`/`40001` deadlock detection, leader-elected multi-writer group commit.
- **SQL:** aggregates + `GROUP BY`/`HAVING`, `DISTINCT`, `CASE`/`CAST`,
  string/numeric/date/JSON functions, `INNER/LEFT/RIGHT/NATURAL/USING JOIN`,
  scalar/correlated subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `WITH [RECURSIVE]`
  CTEs, window functions, real `DECIMAL`/`DATE`/`DATETIME`/`TIME`/`BLOB` types.
- **Constraints & indexes:** PRIMARY KEY, UNIQUE, NOT NULL, AUTO_INCREMENT,
  composite/prefix/secondary indexes, cost-based access path selection, covering
  index, index condition pushdown, index-order scans, `EXPLAIN`, `rows_scanned`,
  foreign keys with cascades and metadata.
- **Metadata & privileges:** multi-database catalog, `information_schema`,
  CREATE USER / GRANT / REVOKE / SHOW GRANTS, SHOW TABLES/INDEX/COLUMNS/CREATE/
  VARIABLES/STATUS.
- **Stored objects:** views, triggers, stored procedures/functions, user variables.
- **Operations:** config file, structured JSON events (`query_error` /
  `slow_query`; SQL text is included, avoid sensitive literals or restrict log
  access), optional `--log-file` with built-in size + time rotation
  (`--log-max-size`, `--log-rotate-secs`, `--log-keep-files`),
  `SHUTDOWN`/SIGTERM/SIGINT/SIGHUP graceful shutdown, `mysqldump`
  export/import round-trip. Optional **compile-time** `error-analysis` Cargo
  feature (off by default; `cargo build --release --features error-analysis`)
  collects bounded error statistics/analysis into `SHOW STATUS`, enriched logs
  and the `yasql::error_analysis` library API; see
  [docs/error-analysis.md](docs/error-analysis.md).
- **Protocol:** handshake v10, `mysql_native_password`, text/binary result sets,
  multi-statements, binary prepared statements with AST-level binding, rustls
  TLS 1.2/1.3.

## IR and multi-protocol entry points

`crates/yasql-ir` provides a protocol-independent IR, safe JIT-style plan compilation/cache (no `unsafe`, no new external dependencies) and VM. MySQL, PostgreSQL (`--pg-port`, default 0=disabled) and Redis (`--redis-port`, default 0=disabled) all execute through the IR layer while the storage layer owns data and persistence. The Redis 8.0 standalone compatibility layer runs over the generic `yasql-storage-api` KV interface on `memory`/`wal`/`wal-fast`, covering RESP2/RESP3, core data types, transactions/Pub/Sub/blocking, expiry/eviction and Lua 5.1/`FUNCTION`; scope, compatibility gates and explicit boundaries are documented in [`docs/redis_compat.md`](docs/redis_compat.md). See `docs/architecture.md` and `docs/operations.md`.

## Storage workspace layout

The storage layer is split into workspace sub-crates: `crates/yasql-core` (shared types),
`crates/yasql-storage-api` (Storage trait, schemas/index/key validation, locks, shared MVCC
State, general WAL record codec and conformance), `crates/yasql-storage-memory` (`memory`),
`crates/yasql-storage-wal` (`wal`) and `crates/yasql-storage-fast` (`wal-fast` + `fast_state`).
Engine crates depend only on `yasql-core` + `yasql-storage-api` and never on each other;
the root crate composes them with default features `storage-memory`, `storage-wal` and
`storage-fast-wal` and dispatches by `StorageKind`, preserving `--storage memory|wal|wal-fast`
behavior and durability/ACK semantics. See [docs/architecture.md](docs/architecture.md).

## Status & limitations

- Character sets/collations: 38 MySQL charsets (UTF-8/16/32, GBK/GB18030/Big5, SJIS/UJIS/CP932/EUC-JP/MS/EUC-KR, single-byte families and `binary`) and 79 mainstream collations are implemented (catalog/persistence/protocol/index/prefix index/collation comparisons); `dec8`/`keybcs2`/`swe7`, strict UCA language tailoring and the remaining 200+ collations are explicit boundaries/errors. Full matrix and reproducible commands: [docs/charset.md](docs/charset.md).

- Deployment scope: single-node process. The specialized `wal-fast` engine's
  measured baseline (8 writers / 16 readers × 1000, 10% concurrent UPDATE,
  2 vCPU) is now **~12.8–13.8k QPS with p99 ~1.89–2.23 ms** after the second optimization round
(same-batch parallel ACKs, CPU affinity/RT scheduling with automatic fallback); the generic `wal` engine's
  baseline is ~2100–2250 QPS with p99 ~28–34 ms. WAL append+fsync and ordered
  MVCC apply remain the global commit point.
- Not supported: replication/binlog/GTID, distributed transactions, clustering/
  sharding, the full MySQL 200+ collation/UCA tailoring matrix (implemented 38 charsets/79 mainstream collations and explicit boundaries: [docs/charset.md](docs/charset.md)), GIS/spatial, fulltext, vector,
  events, `LOAD DATA`, generated columns, Go-harness-only plan assertions.
- Local differential fuzzing: [docs/sqlancer.md](docs/sqlancer.md) documents the pinned SQLancer v2.0.0 MySQL-provider harness (`tests/sqlancer_test.sh`, mise-managed Java) and regression fixes; it is a local continuous-improvement tool, not a GitHub Actions gate.
- SQL support is a curated MySQL subset; unsupported cases are tracked
  individually with reasons in the compatibility report and manifest rather than
  silently ignored. See [COMPATIBILITY.md](COMPATIBILITY.md),
  [docs/charset.md](docs/charset.md), [docs/sql.md](docs/sql.md), and [docs/protocol.md](docs/protocol.md).

## Compatibility & testing

- Upstream compatibility suite: unmodified `dolthub/go-mysql-server`
  `enginetest/queries` files pinned at commit
  `d483d117d2d7e7624c86f3d21afd2b1657d21221` (Apache-2.0), plus upstream setup
  fixtures. The real `mysql-connector-python` runner uses strict comparison of
  column names/order, typed row values, NULL/BLOB/temporal values, error codes,
  affected rows and insert IDs.
- Current coverage: **242** Rust tests (`cargo test --workspace`, including protocol, fuzz and
  concurrency suites), and **3527 enabled / 0 failing** of **6201** upstream
  candidates with **2674** individually classified skip/xfail entries and a
  cumulative **3527-ID historical-pass regression gate**.
- Gates include cargo test, clippy `-D warnings`, crash recovery, kill -9
  durability, real mysql/mariadb client interop, TLS, views/triggers/routines (both `wal` and `wal-fast` crash-recovery drills),
  joins/subqueries, foreign keys (both engines), indexes/optimizer/EXPLAIN,
  databases/users/permissions, isolation/locks/deadlocks, self-authored +
  official mysql-test subset, go-mysql-server gate, graceful shutdown,
  mysqldump round-trip, load gate, real drivers (mysql-connector + SQLAlchemy)
  and Docker volume persistence in GitHub Actions.
- ORM compatibility quality matrix/report: [docs/orm_compatibility.md](docs/orm_compatibility.md)
  and machine-readable `reports/orm_compatibility.{json,tsv}` cover real MySQL
  protocol gates for GORM (upstream full suite), XORM (Go), go-sql-driver/mysql,
  SQLAlchemy (Python), Prisma (Node.js/TypeScript), Hibernate ORM (Java), and Laravel Eloquent (PHP), all
  against ephemeral `--storage memory` instances (see `tests/orm/run_*.sh`).
- Weekly ORM CI: `.github/workflows/orm-weekly.yml` runs Sunday 03:00 UTC and
  `workflow_dispatch`, keeps cloned ORM suites/dependencies/caches/logs under
  `RUNNER_TEMP`, cleans them up on exit, verifies/regenerates the report, uploads
  artifacts, and commits refreshed report files when allowed.

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash tests/repo_policy_check.sh
python3 scripts/generate_compat.py --check
tests/go_mysql_server_test.sh 3391
```

## Documentation

- [COMPATIBILITY.md](COMPATIBILITY.md) — auto-generated compatibility matrix and
  boundary summary.
- [docs/architecture.md](docs/architecture.md) — components, storage/WAL, MVCC,
  read/write paths, dependency and upstream-suite architecture.
- [docs/sql.md](docs/sql.md) — SQL/type/function/transaction support and limits.
- [docs/protocol.md](docs/protocol.md) — protocol/auth/TLS/prepared statements.
- [docs/operations.md](docs/operations.md) — CLI/config/logging/backup/Docker/load.
- [docs/security.md](docs/security.md) — threat model and hardening checklist.
- [docs/release.md](docs/release.md) — versioning, release artifacts, upgrade
  and rollback policy.
- [docs/testing.md](docs/testing.md) — detailed test and gate inventory (Chinese).
- [docs/orm_compatibility.md](docs/orm_compatibility.md) — real-client ORM compatibility quality matrix (GORM/XORM/go-sql-driver/mysql/SQLAlchemy/Prisma/Hibernate/Laravel) and weekly CI report.
- [docs/iteration-model.md](docs/iteration-model.md) / [AGENTS.md](AGENTS.md) — AI-native iteration model and fast triage/targeted-eval helper (`scripts/iterate.py`).
- [docs/error-analysis.md](docs/error-analysis.md) — compile-time `error-analysis` Cargo feature: bounded error collection, classification hints, `SHOW STATUS` rows, logs and library API.
- [CHANGELOG.md](CHANGELOG.md) — release history.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) and
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Security issues should be reported
privately via GitHub Security Advisories, not public issues. Please keep Rust
`unsafe` at zero, respect the dependency allow-list, preserve WAL durability and
existing gates, and never mask enabled upstream cases by moving them into the
skip/xfail manifest.

## License

Project code is MIT-licensed (see [LICENSE](LICENSE)). Vendored upstream test
fixtures are Apache-2.0; see [NOTICE](NOTICE) and
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

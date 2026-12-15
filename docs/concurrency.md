# Concurrency: current state and the product-ready target

## Today (v1.0.0 + MVCC + fused auto-insert + filter pushdown)

* one thread per connection, `--max-connections` cap (ERR 1040 on overflow);
* **MVCC storage**: rows and unique/range indexes are versioned by commit
  timestamp. Transactions read at a snapshot taken at `BEGIN` (or the first
  statement of an implicit `autocommit=0` transaction); autocommit statements
  read the latest committed state. `COMMIT` does first-committer-wins
  conflict detection (`ERROR 1213` / SQLSTATE 40001), re-checks unique keys
  against the latest committed state (1062), and applies all ops at one
  timestamp. Old versions are pruned by GC once no active snapshot needs them;
* **single applier + group commit**: the applier thread batches queued commits
  (with a ~250 us coalescing window), validates the batch (including unique
  keys created earlier in the same batch), appends all records and `fsync`s
  once, then applies and acknowledges. `fsync` never runs under the state lock;
* **fused auto-increment insert**: `Storage::insert_auto` assigns auto IDs and
  writes the row in one `Insert` WAL record / one client round trip (instead of
  `AllocateIds` + `Insert` with two fsync-batches);
* **transaction commit** is one atomic `WalRecord::Txn` frame;
* **read path**: indexed equality/range lookups; full scans push simple
  predicates into the storage layer (`scan_filtered_at`) and compile
  column/literal comparisons once (`FastPred`); `ORDER BY ... LIMIT` uses
  partial selection (top-K) and projects only the surviving rows.

### Measured (2 vCPU VM, ext4 on /dev/vda3, `fsync` ~= 2.25 ms)

8 writers + 16 readers x 1000 statements, WAL engine:

| metric | value |
| --- | --- |
| QPS | ~2819 |
| p50 | ~3.9 ms |
| p95 | ~18.6 ms |
| p99 | ~28.0 ms |
| errors | 0 |
| wal_records / wal_syncs | 8001 / ~1500 |
| rows_scanned (matched rows returned) | ~0.9 M |

Isolated runs on the same box:

* writers only (8 x 1000): ~2100 QPS, ~180 us server CPU per insert, fsync-bound
  (~1370 syncs x ~2.9 ms including the coalescing wait);
* readers only on an empty/small table (16 x 1000): ~11k QPS;
* readers only on the 8000-row table: ~460 QPS. 90 % of read statements are
  `SELECT v FROM load WHERE w = ? ORDER BY id DESC LIMIT 5`; `w` is not
  indexed, so each scans 8000 rows, filters ~1000 and keeps 5.

History: initial (fsync inside the state lock) 303 QPS / p99 306 ms; P1a
(fsync out of the lock) 455 / 97 ms; S2 group commit 1555 / 43.8 ms; MVCC +
fused insert + scan pushdown ~2819 / 28 ms. `tests/load.sh` gates QPS >= 2000
and p99 <= 60 ms.

### Why 10k QPS is not reachable on this test box

* the VM has **2 vCPU**, shared by the server and the `loadgen` client
  (~49 threads / ~24 connections in the mixed run);
* measured `fsync` latency is **~2.25 ms**. With 8 synchronous writers the
  write ceiling is `8 / 0.00225 s ~= 3555` inserts/s; the 8000 inserts alone
  have an fsync floor of **2.25 s**;
* 24000 statements at 10k QPS would need the whole run to finish in **2.4 s**
  — essentially the I/O floor with zero CPU, scheduling and reader cost;
* the benchmark's read workload is 90 % unindexed full scans: on the 8000-row
  table the server burns ~3.7 ms CPU per read query (measured 59 s CPU for
  16000 reads), so readers alone floor the CPU well before 10k QPS.

Reaching meaningfully more on this hardware requires structural engine work,
not tuning: a streaming scan API (filter + top-K inside storage without
cloning matched rows) and/or non-unique secondary indexes (`CREATE INDEX`).

## Target

### S1. Operation log instead of live mutation (done)
Each statement produces an `Op` (`CreateTable`, `DropTable`, `Truncate`,
`Insert{rows}`, `Update{changes}`, `Delete{ids}`, `AllocateIds`). Validation and
application become separate functions over `State`, so they can run in
different places.

### S2. Single applier + group commit (done)
A dedicated applier thread owns the WAL file:

1. drain a batch of queued commits (bounded, e.g. 256);
2. validate the batch in log order against the live state **and** the keys
   created earlier in the same batch (intra-batch unique checks);
3. append every record of the batch, then **one** `fsync`;
4. apply the batch to memory in the same order, publish a new snapshot,
   acknowledge every waiting caller.

Invariants:

* log order == apply order == ack order;
* a caller is acknowledged only after its record is `fsync`ed;
* intra-batch duplicates are rejected exactly like cross-batch ones;
* crash mid-batch loses only unacknowledged transactions, and replay of the
  durable prefix reproduces the acknowledged state.

### S3. Snapshot reads (MVCC done; lock-free `Arc<State>` swap still future)
`state: RwLock<Arc<State>>`; the applier mutates a private `State` and swaps the
`Arc` per table (copy-on-write of the touched table only). Readers clone the
`Arc` under a short lock and then read lock-free — never blocked by `fsync`.

### S4. Finer-grained writes (future)
Per-table write locks (independent tables commit in parallel); row-level locks
and MVCC after that.

### S5. Backpressure (partially: --max-connections; future: queue caps/timeouts)
Bounded commit queue (reject/queue with ER 1203), connection timeouts,
`SHUTDOWN` draining the queue before checkpoint.

## Admission tests (must all pass before "product ready")

| test | target |
| --- | --- |
| `tests/load.sh` 8w16r x 1000 | QPS >= 2000, p99 <= 60 ms, 0 errors (measured ~2819 / ~28 ms) |
| same, with readers only | p99 a few ms, no writer starvation |
| `tests/recovery_drill.sh` | 12/12 (kill -9 at random points during batches) |
| concurrent unique-key hammer | no duplicates, `ERROR 1062` for every conflict, including intra-batch |
| ordered commit test | ack order, log order and state order agree under contention |

## Non-goals

Replication, distributed transactions, columnar execution, and matching MySQL's
optimizer. "Product ready" here means: correct under crashes and concurrency,
bounded resources, documented limits — not MySQL-level throughput.

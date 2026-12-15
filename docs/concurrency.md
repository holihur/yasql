# Concurrency: current state and the product-ready target

## Today (v1.0.0 + P1a + S2 group commit)

* one thread per connection, `--max-connections` cap (ERR 1040 on overflow);
* one process-wide `RwLock<State>` plus a commit mutex: the commit mutex
  serialises validate -> append+fsync -> apply -> ack, but the state lock is
  held only for the (millisecond) validation and apply phases, **never across
  `fsync`**;
* readers take the read lock briefly, so they no longer queue behind a
  writer's `fsync`;
* transactions materialise touched tables on first use (per-transaction
  snapshot), commit diffs against that snapshot.

Measured (8 writers + 16 readers x 1000 statements, WAL engine):

| metric | value |
| --- | --- |
| QPS | ~1555 |
| p50 | ~8.2 ms |
| p95 | ~29.8 ms |
| p99 | ~43.8 ms |
| errors | 0 |

(P1a with per-commit fsync: 455 / 3.2 / 66 / 97; before P1a: 303 / 54 / 200 / 306.)

S2 (single applier, batch validation incl. intra-batch unique keys, one fsync
per batch, apply in log order, ack after fsync) is in. p99 meets the 50 ms
target; QPS is 1555 vs the 2000 target. Writes are still globally serialised
(no table/row locks), and reads still take the state lock (no snapshot reads).
Calling it "production OLTP" waits for S3/S4 and the QPS target.

## Target

### S1. Operation log instead of live mutation
Each statement produces an `Op` (`CreateTable`, `DropTable`, `Truncate`,
`Insert{rows}`, `Update{changes}`, `Delete{ids}`, `AllocateIds`). Validation and
application become separate functions over `State`, so they can run in
different places.

### S2. Single applier + group commit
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

### S3. Snapshot reads
`state: RwLock<Arc<State>>`; the applier mutates a private `State` and swaps the
`Arc` per table (copy-on-write of the touched table only). Readers clone the
`Arc` under a short lock and then read lock-free — never blocked by `fsync`.

### S4. Finer-grained writes
Per-table write locks (independent tables commit in parallel); row-level locks
and MVCC after that.

### S5. Backpressure
Bounded commit queue (reject/queue with ER 1203), connection timeouts,
`SHUTDOWN` draining the queue before checkpoint.

## Admission tests (must all pass before "product ready")

| test | target |
| --- | --- |
| `tests/load.sh` 8w16r x 1000 | QPS >= 2000, p99 <= 50 ms, 0 errors |
| same, with readers only | p99 a few ms, no writer starvation |
| `tests/recovery_drill.sh` | 12/12 (kill -9 at random points during batches) |
| concurrent unique-key hammer | no duplicates, `ERROR 1062` for every conflict, including intra-batch |
| ordered commit test | ack order, log order and state order agree under contention |

## Non-goals

Replication, distributed transactions, columnar execution, and matching MySQL's
optimizer. "Product ready" here means: correct under crashes and concurrency,
bounded resources, documented limits — not MySQL-level throughput.

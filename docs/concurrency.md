# Concurrency: current state and the product-ready target

## Today (v1.0.0)

* one thread per connection, `--max-connections` cap (ERR 1040 on overflow);
* one process-wide `RwLock<State>`; write path appends the WAL record and
  `fsync`s **inside the write lock**, then mutates memory and acknowledges;
* readers take the read lock, so they queue behind a writer's `fsync`;
* transactions materialise touched tables on first use (per-transaction
  snapshot), commit diffs against that snapshot.

Measured (8 writers + 16 readers x 1000 statements, WAL engine):

| metric | value |
| --- | --- |
| QPS | ~303 |
| p50 | ~54 ms |
| p95 | ~200 ms |
| p99 | ~306 ms |
| errors | 0 |

This is a single-node, low-concurrency design. Calling it "production OLTP"
would be dishonest.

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

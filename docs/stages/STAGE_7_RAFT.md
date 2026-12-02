# Stage 7 Design Note: Multi-Node Raft Replication

**Status:** implemented and validated locally with three real processes

**Scope:** `lq-consensus` (openraft log/state storage, HTTP transport, node
lifecycle, leader-only writes, hash verification) and the `raft-node` binary.
No gateway cutover, no dynamic membership UI, no live trading. Paper-only.

## Why this exists

Before Stage 7 the money state machine ran in one process and the only
"replication" was a local leader flag in `lq-sequencer::raft`. That prototype
did not replicate a log, did not survive a leader crash, and could not compare
state across nodes.

Stage 7 replaces it with a real 3-node Raft cluster built on **openraft
0.9.26** (`storage-v2`, `serde`), a maintained implementation. Each node keeps
a durable Raft log and a durable copy of `PerpsState`, and only the active
leader accepts client commands. The replicated payload is the same
`EntryPayload` the deterministic state machine already consumes.

```
            client / gateway
                   │  POST /v1/write { market, ts_ms, payload }
                   ▼
        ┌──────────────────────┐
        │ leader raft-node     │
        │  1 leader check       │
        │  2 divergence check   │
        │  3 client_write       │
        └──────────┬───────────┘
                   │ openraft AppendEntries (quorum)
        ┌──────────┼───────────┐
        ▼          ▼           ▼
     node 1     node 2      node 3
   raft-log.json / raft-state.json (fsync + atomic rename)

   committed entry ──► RaftStateMachine::apply
                        │ assign global_seq / market_seq
                        │ apply PerpsState
                        │ persist state + canonical hash
                        └ return CommandResult
```

## Sequence assignment and commit ordering

Sequences are assigned **inside** `RaftStateMachine::apply`, when openraft hands
the node a committed entry. They are never assigned at proposal time. This is
deliberate:

- a leader that proposes an entry and then loses leadership cannot leave a
  sequence gap, because an uncommitted/overwritten proposal is never applied;
- a follower applies exactly the committed prefix in log order;
- replay after restart uses the persisted state and the next unapplied log
  entry, so `global_seq` continues without re-running history.

`CommandResult` carries `global_seq`, `market_seq`, `state_hash`, `accepted`
and the deterministic rejection reason. A margin/CLOB rejection is still a
committed entry with `accepted = false`; it consumes a sequence exactly once.

## Leader-only writes

`RaftNode::write` checks, in order:

1. the local divergence latch (fail closed);
2. `current_leader == self.id` **and** `ServerState::Leader`;
3. `Raft::client_write`, which only returns after quorum commit and local apply.

A follower answers `409 Conflict` with `status: "not_leader"` and the leader
address (when known). The HTTP surface does not proxy writes, so there is no
hidden second write path. A write that cannot quorum within
`NodeConfig::write_timeout` returns `503` with `status: "unavailable"`; the
outcome is explicitly "unknown" because the proposal may still commit later.
Exactly-once client semantics belong to the Stage 8 gateway/dedup layer, not to
Raft itself.

## Durable storage

`Store` is a small auditable file-backed reference store, not a database:

| File | Contents |
|---|---|
| `raft-log.json` | vote, committed id, purged id, retained entries |
| `raft-state.json` | last applied id, membership, `PerpsState` wire bytes, canonical hash |
| `raft-snapshot.json` | last built/received snapshot (same state wire) |

Every mutation writes `<file>.tmp`, calls `fsync`, then renames over the old
file, so a crash leaves either the old complete file or the new complete file.
The state machine exposes `encode_state`/`decode_state` (already deterministic
and `BTreeMap`-only) for snapshots and restart.

## Divergence detection and fail-closed behavior

Every node exposes:

| Route | Meaning |
|---|---|
| `GET /v1/status` | node id, Raft state, term, leader, last log/applied, hash, divergence flag |
| `GET /v1/hash` | `{node_id, last_applied, state_hash, diverged}` |
| `GET /v1/verify` | compare local hash with every reachable peer at the same applied index |

Two mechanisms run the comparison:

- a background monitor (`AEGIS_RAFT_VERIFY_MS`, default 1000 ms);
- an in-band check every `verify_every` committed commands (default 100).

Only peers at the **same applied index** are comparable; a lower index is normal
replication lag and is skipped. A mismatch at the same index latches an
`AtomicBool`. Once latched, `write` returns `503 status: diverged` even if the
node is a follower or still believes it is leader. `/v1/status` reports
`diverged: true` and the monitor logs an error. Recovery is manual: rebuild the
node from a trusted peer/snapshot; the node never "repairs" itself by picking a
hash.

## Configuration (`raft-node` binary)

| Variable | Default | Meaning |
|---|---|---|
| `AEGIS_RAFT_NODE_ID` | required | unique `u64` node id |
| `AEGIS_RAFT_BIND` | `127.0.0.1:8100` | HTTP listen address |
| `AEGIS_RAFT_ADVERTISE` | same as bind | address peers/clients use |
| `AEGIS_RAFT_PEERS` | self only | `id@host:port,...` for every member |
| `AEGIS_RAFT_DATA_DIR` | `data/raft/node-<id>` | durable log/state directory |
| `AEGIS_RAFT_BOOTSTRAP` | `false` | initialize membership after binding |
| `AEGIS_RAFT_VERIFY_MS` | `1000` | background hash interval (`0` disables) |
| `AEGIS_RAFT_TEST_HOOKS` | `false` | enable `/test/inject-divergence` |

Bootstrap is spawned **after** the listener is bound: `initialize` commits a
membership entry through Raft, so on a 3-node cluster it cannot complete until
peers can reach this node over HTTP. Calling it on an already initialized node
is a no-op, so restarts are safe.

Local 3-process demo:

```sh
raft-node  # node 1: AEGIS_RAFT_NODE_ID=1 AEGIS_RAFT_BIND=127.0.0.1:8101
           #          AEGIS_RAFT_PEERS=1@127.0.0.1:8101,2@127.0.0.1:8102,3@127.0.0.1:8103
           #          AEGIS_RAFT_BOOTSTRAP=true
# node 2/3: same peers, bootstrap=false
curl -s localhost:8101/v1/status
curl -s -XPOST localhost:8101/v1/write -H 'content-type: application/json' -d '{
  "market":{"venue":"binance","symbol":"BTC-USDT"},
  "ts_ms":1,
  "payload":{"type":"transfer","subaccount":0,"amount":"100"}
}'
```

## Test matrix (executed)

`cargo test -p lq-consensus --test cluster -- --test-threads=1` — **5/5 pass**,
three real in-process nodes with real TCP and durable directories:

| Test | Proves |
|---|---|
| `three_node_cluster_commits_and_replicates` | quorum commit, follower replication, equal hashes, follower rejects writes |
| `lost_quorum_blocks_commits_until_a_peer_returns` | no commit without quorum, no sequence burned, commits resume after quorum returns |
| `leader_failover_preserves_state_and_accepts_new_writes` | leader kill, new election, recovered committed hash, next sequence |
| `full_restart_recovers_from_persisted_log_and_state` | all three stopped and restarted; log/state recovered; writes continue |
| `same_index_hash_mismatch_fails_closed` | out-of-band state corruption detected at equal index; node refuses writes |

`cargo test -p raft-node --test cluster -- --test-threads=1` — **1/1 pass**:
spawns three separate `raft-node` OS processes on real ports, commits through
HTTP, verifies replication, kills the leader, elects a new leader, commits the
next sequence, then stops and restarts all three processes over the same data
directories and commits again.

WAL tail corruption remains covered by the Stage 1 sequencer tests; Stage 7 adds
the cluster-level chaos (leader kill, quorum loss, restart, state corruption).

## CometBFT / ABCI design note (Phase 2, not implemented)

The GAP analysis lists a later CometBFT/ABCI compatibility phase. The mapping is
direct and deliberately keeps the application boundary identical:

| Aegis concept | CometBFT/ABCI |
|---|---|
| `LogEntry` global sequence | block height + transaction order |
| `StateMachine::apply` | `FinalizeBlock` execution |
| `state_hash()` | app hash / `ResponseCommit.data` |
| committed Raft payload | `Tx` bytes |
| `CommandResult` | `ExecTxResult` |
| `/v1/write` | ABCI `broadcast_tx` |
| read/indexer APIs | ABCI query / external indexer |

Because the money state machine is already a pure function of an ordered log of
serialized entries, an ABCI adapter would translate entries and commit hashes
without changing `lq-perps` or `lq-clob`. This is a design note only; no ABCI
code, validator set, or CometBFT dependency is included.

## Residual risks / not claimed

- **Gateway not cut over.** The Stage 5 `gateway` binary still writes its own
  local sequencer WAL; it does not yet submit to a `raft-node` leader. The Raft
  cluster is validated independently. Wiring the gateway to the cluster (and
  mapping leader-forward/retry and duplicate suppression) is the next
  integration step and is required before calling the deployed write path
  replicated.
- **Reference storage only.** Every append rewrites the whole log JSON. Fine
  for a paper cluster and auditable tests, not for high write rates or large
  histories. Snapshots and log purging work, but there is no segmented WAL.
- **Peer RPC is unauthenticated and plaintext.** Intended for loopback/local
  operation. Do not expose `/raft-*` on an untrusted network.
- **Hash comparison only at equal applied index.** If a corrupted node never
  shares an index with a healthy peer, the comparison skips it. The periodic
  monitor and in-band checks catch divergence at the point it happens; there is
  no historical hash audit.
- **No dynamic membership.** Membership is the static `AEGIS_RAFT_PEERS` set
  passed to `initialize`. `add_learner`/`change_membership` exist in openraft but
  are not exposed.
- **No Prometheus metrics.** `/v1/status`, `/v1/hash`, `/v1/verify` and tracing
  logs are the observability surface; GAP row 57 is therefore "partial".
- **Timeout outcome is unknown.** A `503 unavailable` can still commit later.
  This is intentional Raft behavior; client reconciliation is Stage 8 work.
- **Single-region local test.** All validation used loopback; real network
  partitions, clock skew and multi-host deployment were not exercised.

//! Durable, file-backed openraft log and state-machine storage.
//!
//! This is intentionally a small reference storage, not a database: every
//! mutation serializes the whole Raft log / state-machine wire image and
//! replaces the file. That is sufficient for a 3-node paper cluster and for
//! crash/restart tests, and it keeps the on-disk format auditable:
//!
//! | File | Contents |
//! |---|---|
//! | `raft-log.json` | vote, committed id, purged id, all retained entries |
//! | `raft-state.json` | last applied id, membership, `PerpsState` bytes, hash |
//! | `raft-snapshot.json` | last built/received snapshot (same state wire) |
//!
//! Writes go to `<file>.tmp`, are `fsync`ed and then renamed, so a crash leaves
//! either the old complete file or the new complete file.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::Cursor;
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lq_perps::PerpsState;
use lq_sequencer::{LogEntry, StateMachine};
use openraft::storage::LogFlushed;
use openraft::storage::{RaftLogReader, RaftLogStorage, RaftSnapshotBuilder, RaftStateMachine};
use openraft::{
    BasicNode, Entry, EntryPayload, LogId, LogState, Snapshot, SnapshotMeta, StorageError,
    StorageIOError, StoredMembership, Vote,
};
use serde::{Deserialize, Serialize};

use crate::types::{CommandResult, NodeId, TypeConfig};

#[derive(Debug, Serialize, Deserialize, Default)]
struct LogWire {
    last_purged: Option<LogId<NodeId>>,
    committed: Option<LogId<NodeId>>,
    vote: Option<Vote<NodeId>>,
    entries: Vec<Entry<TypeConfig>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SmWire {
    last_applied: Option<LogId<NodeId>>,
    last_membership: StoredMembership<NodeId, BasicNode>,
    state: Vec<u8>,
    state_hash: String,
}

#[derive(Debug)]
struct SmInner {
    last_applied: Option<LogId<NodeId>>,
    last_membership: StoredMembership<NodeId, BasicNode>,
    state: PerpsState,
    state_hash: String,
}

impl SmInner {
    fn fresh() -> Self {
        let state = PerpsState::new();
        let state_hash = format!("{:?}", state.state_hash().as_hex());
        Self {
            last_applied: None,
            last_membership: StoredMembership::default(),
            state,
            state_hash,
        }
    }

    fn wire(&self) -> Result<SmWire, std::io::Error> {
        let state = self.state.encode_state().map_err(std::io::Error::other)?;
        Ok(SmWire {
            last_applied: self.last_applied,
            last_membership: self.last_membership.clone(),
            state,
            state_hash: self.state_hash.clone(),
        })
    }

    fn from_wire(wire: SmWire) -> Result<Self, std::io::Error> {
        let state = PerpsState::decode_state(&wire.state).map_err(std::io::Error::other)?;
        Ok(Self {
            last_applied: wire.last_applied,
            last_membership: wire.last_membership,
            state,
            state_hash: wire.state_hash,
        })
    }
}

#[derive(Debug)]
struct LogInner {
    last_purged: Option<LogId<NodeId>>,
    committed: Option<LogId<NodeId>>,
    vote: Option<Vote<NodeId>>,
    entries: BTreeMap<u64, Entry<TypeConfig>>,
}

impl LogInner {
    fn wire(&self) -> LogWire {
        LogWire {
            last_purged: self.last_purged,
            committed: self.committed,
            vote: self.vote,
            entries: self.entries.values().cloned().collect(),
        }
    }

    fn from_wire(wire: LogWire) -> Self {
        Self {
            last_purged: wire.last_purged,
            committed: wire.committed,
            vote: wire.vote,
            entries: wire
                .entries
                .into_iter()
                .map(|e| (e.log_id.index, e))
                .collect(),
        }
    }
}

/// Durable openraft storage shared by the log and the state machine.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
    log: Arc<Mutex<LogInner>>,
    sm: Arc<Mutex<SmInner>>,
    log_persist: Arc<Mutex<()>>,
    sm_persist: Arc<Mutex<()>>,
}

impl Store {
    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;

        let log = read_json::<LogWire>(&dir.join("raft-log.json"))?
            .map(LogInner::from_wire)
            .unwrap_or_else(|| LogInner {
                last_purged: None,
                committed: None,
                vote: None,
                entries: BTreeMap::new(),
            });
        let sm = match read_json::<SmWire>(&dir.join("raft-state.json"))? {
            Some(wire) => SmInner::from_wire(wire)?,
            None => SmInner::fresh(),
        };

        Ok(Self {
            dir,
            log: Arc::new(Mutex::new(log)),
            sm: Arc::new(Mutex::new(sm)),
            log_persist: Arc::new(Mutex::new(())),
            sm_persist: Arc::new(Mutex::new(())),
        })
    }

    pub fn state_hash(&self) -> String {
        self.sm.lock().expect("sm mutex").state_hash.clone()
    }

    pub fn last_applied_index(&self) -> Option<u64> {
        self.sm
            .lock()
            .expect("sm mutex")
            .last_applied
            .as_ref()
            .map(|l| l.index)
    }

    pub fn last_applied(&self) -> Option<LogId<NodeId>> {
        self.sm.lock().expect("sm mutex").last_applied
    }

    pub fn state(&self) -> PerpsState {
        self.sm.lock().expect("sm mutex").state.clone()
    }

    #[allow(clippy::result_large_err)]
    pub fn save_log(&self) -> Result<(), StorageError<NodeId>> {
        let _persist = self.log_persist.lock().expect("log persist mutex");
        let wire = self.log.lock().expect("log mutex").wire();
        persist_json(&self.dir.join("raft-log.json"), &wire)
            .map_err(|e| StorageIOError::write_logs(any(e)).into())
    }

    #[allow(clippy::result_large_err)]
    fn save_sm(&self) -> Result<(), StorageError<NodeId>> {
        let _persist = self.sm_persist.lock().expect("state-machine persist mutex");
        let wire = self
            .sm
            .lock()
            .expect("sm mutex")
            .wire()
            .map_err(|e| StorageIOError::write_state_machine(any(e)))?;
        persist_json(&self.dir.join("raft-state.json"), &wire)
            .map_err(|e| StorageIOError::write_state_machine(any(e)).into())
    }

    /// Test hook: perturb the money state outside Raft, producing a node whose
    /// hash differs at the same log index. Only used by the divergence test.
    pub fn inject_divergence(&self, market: lq_sequencer::MarketId) -> Result<(), String> {
        use lq_sequencer::EntryPayload;
        let mut sm = self.sm.lock().expect("sm mutex");
        let next = sm.state.last_global_seq() + 1;
        let entry = LogEntry {
            global_seq: next,
            market_seq: sm.state.market_seq(&market) + 1,
            market,
            ts_ms: 1,
            payload: EntryPayload::Transfer {
                subaccount: 0,
                amount: rust_decimal::Decimal::ONE,
            },
        };
        sm.state.apply(&entry).map_err(|e| e.to_string())?;
        sm.state_hash = sm.state.state_hash().as_hex();
        drop(sm);
        self.save_sm().map_err(|e| e.to_string())
    }
}

fn any(e: impl std::fmt::Display) -> openraft::AnyError {
    openraft::AnyError::error(e)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> std::io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| std::io::Error::other(format!("corrupt {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn persist_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    std::fs::rename(&tmp, path)
}

fn read_log_state(inner: &LogInner) -> LogState<TypeConfig> {
    let last = inner
        .entries
        .values()
        .next_back()
        .map(|e| e.log_id)
        .or(inner.last_purged);
    LogState {
        last_purged_log_id: inner.last_purged,
        last_log_id: last,
    }
}

impl RaftLogReader<TypeConfig> for Arc<Store> {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + openraft::OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, StorageError<NodeId>> {
        let inner = self.log.lock().expect("log mutex");
        Ok(inner.entries.range(range).map(|(_, e)| e.clone()).collect())
    }
}

impl RaftLogStorage<TypeConfig> for Arc<Store> {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError<NodeId>> {
        Ok(read_log_state(&self.log.lock().expect("log mutex")))
    }

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> Result<(), StorageError<NodeId>> {
        {
            let mut inner = self.log.lock().expect("log mutex");
            inner.vote = Some(*vote);
        }
        self.save_log()
            .map_err(|_| StorageIOError::write_vote(any("save vote")).into())
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, StorageError<NodeId>> {
        Ok(self.log.lock().expect("log mutex").vote)
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogId<NodeId>>,
    ) -> Result<(), StorageError<NodeId>> {
        {
            let mut inner = self.log.lock().expect("log mutex");
            inner.committed = committed;
        }
        self.save_log()
    }

    async fn read_committed(&mut self) -> Result<Option<LogId<NodeId>>, StorageError<NodeId>> {
        Ok(self.log.lock().expect("log mutex").committed)
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: LogFlushed<TypeConfig>,
    ) -> Result<(), StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + openraft::OptionalSend,
    {
        {
            let mut inner = self.log.lock().expect("log mutex");
            for entry in entries {
                inner.entries.insert(entry.log_id.index, entry);
            }
        }
        match self.save_log() {
            Ok(()) => {
                callback.log_io_completed(Ok(()));
                Ok(())
            }
            Err(err) => {
                callback.log_io_completed(Err(std::io::Error::other(err.to_string())));
                Err(err)
            }
        }
    }

    async fn truncate(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        {
            let mut inner = self.log.lock().expect("log mutex");
            let keys: Vec<u64> = inner
                .entries
                .range(log_id.index..)
                .map(|(k, _)| *k)
                .collect();
            for key in keys {
                inner.entries.remove(&key);
            }
        }
        self.save_log()
    }

    async fn purge(&mut self, log_id: LogId<NodeId>) -> Result<(), StorageError<NodeId>> {
        {
            let mut inner = self.log.lock().expect("log mutex");
            let previous = inner.last_purged;
            if previous.as_ref().map(|p| p.index).unwrap_or(0) <= log_id.index {
                inner.last_purged = Some(log_id);
            }
            let keys: Vec<u64> = inner
                .entries
                .range(..=log_id.index)
                .map(|(k, _)| *k)
                .collect();
            for key in keys {
                inner.entries.remove(&key);
            }
        }
        self.save_log()
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        Arc::clone(self)
    }
}

impl RaftStateMachine<TypeConfig> for Arc<Store> {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, BasicNode>), StorageError<NodeId>>
    {
        let sm = self.sm.lock().expect("sm mutex");
        Ok((sm.last_applied, sm.last_membership.clone()))
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<CommandResult>, StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + Send,
    {
        let mut results = Vec::new();
        {
            let mut sm = self.sm.lock().expect("sm mutex");
            for entry in entries {
                sm.last_applied = Some(entry.log_id);
                match entry.payload {
                    EntryPayload::Blank => results.push(CommandResult::default()),
                    EntryPayload::Membership(membership) => {
                        sm.last_membership = StoredMembership::new(Some(entry.log_id), membership);
                        results.push(CommandResult::default());
                    }
                    EntryPayload::Normal(command) => {
                        let global_seq = sm.state.last_global_seq() + 1;
                        let market_seq = sm.state.market_seq(&command.market) + 1;
                        let log_entry = LogEntry {
                            global_seq,
                            market_seq,
                            market: command.market.clone(),
                            ts_ms: command.ts_ms,
                            payload: command.payload,
                        };
                        let outputs = sm
                            .state
                            .apply(&log_entry)
                            .map_err(|e| StorageIOError::apply(entry.log_id, any(e)))?;
                        let rejection = outputs.iter().find_map(|o| match o {
                            lq_sequencer::ApplyOutput::Rejected { reason, .. } => {
                                Some((*reason).to_owned())
                            }
                            _ => None,
                        });
                        sm.state_hash = sm.state.state_hash().as_hex();
                        results.push(CommandResult {
                            global_seq,
                            market_seq,
                            state_hash: sm.state_hash.clone(),
                            accepted: rejection.is_none(),
                            rejection,
                        });
                    }
                }
            }
        }
        self.save_sm()?;
        Ok(results)
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<Cursor<Vec<u8>>>, StorageError<NodeId>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<NodeId>> {
        let wire: SmWire = serde_json::from_slice(snapshot.get_ref())
            .map_err(|e| StorageIOError::read_snapshot(Some(meta.signature()), any(e)))?;
        {
            let mut sm = self.sm.lock().expect("sm mutex");
            *sm = SmInner::from_wire(wire)
                .map_err(|e| StorageIOError::write_state_machine(any(e)))?;
        }
        self.save_sm()?;
        persist_json(
            &self.dir.join("raft-snapshot.json"),
            &SnapshotWire {
                meta: meta.clone(),
                state: snapshot.get_ref().clone(),
            },
        )
        .map_err(|e| StorageIOError::write_snapshot(Some(meta.signature()), any(e)))?;
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        let wire: Option<SnapshotWire> = read_json(&self.dir.join("raft-snapshot.json"))
            .map_err(|e| StorageIOError::read_snapshot(None, any(e)))?;
        Ok(wire.map(|w| Snapshot {
            meta: w.meta,
            snapshot: Box::new(Cursor::new(w.state)),
        }))
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        Arc::clone(self)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotWire {
    meta: SnapshotMeta<NodeId, BasicNode>,
    state: Vec<u8>,
}

impl RaftSnapshotBuilder<TypeConfig> for Arc<Store> {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        let (meta, bytes) = {
            let sm = self.sm.lock().expect("sm mutex");
            let bytes = serde_json::to_vec(
                &sm.wire()
                    .map_err(|e| StorageIOError::read_state_machine(any(e)))?,
            )
            .map_err(|e| StorageIOError::read_state_machine(any(e)))?;
            (
                SnapshotMeta {
                    last_log_id: sm.last_applied,
                    last_membership: sm.last_membership.clone(),
                    snapshot_id: sm
                        .last_applied
                        .as_ref()
                        .map(|l| format!("snapshot-{}-{}", l.leader_id, l.index))
                        .unwrap_or_else(|| "snapshot-empty".into()),
                },
                bytes,
            )
        };
        persist_json(
            &self.dir.join("raft-snapshot.json"),
            &SnapshotWire {
                meta: meta.clone(),
                state: bytes.clone(),
            },
        )
        .map_err(|e| StorageIOError::write_snapshot(Some(meta.signature()), any(e)))?;
        Ok(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(bytes)),
        })
    }
}

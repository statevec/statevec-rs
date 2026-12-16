//! One upstream deposit per batch on the installed Bank stream 9.
//! See the cluster client guide for the journal, process restart and acknowledgement.
use serde::{Deserialize, Serialize};
use statevec_ingress_client::{
    BatchBackground, BatchClientSettings, BatchEvent, BatchProgress, BatchRetryConfig,
    BatchTerminal, ClientError, ClientStreamBatch, Command, CommitOutcome, DeploymentIdentity, Digest32,
    EngineCommandPayload, EntryBinding, EntryDigest, InputRef, MemberResult, ReadBackground,
    ReadClientSettings, ReadEvent, ReadKey, ReadSession, StreamCursor, SubmitReceipt, WriterJournal, encode_runtime_binary_command_payload,
};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::num::{NonZeroU64, NonZeroU128};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const COMMANDS_PER_BATCH: u32 = 1;
const FRAME_BYTES: u32 = 2 * 1024 * 1024;
const DISCOVERY_RETRY_MS: u64 = 25;
const OPERATION_TIMEOUT_MS: u64 = 1_000;
const BATCH_LIFETIME_MS: u64 = 20_000;
const UNAVAILABLE_REPLIES_PER_PEER: u32 = 20;
// Leave time to return and persist a terminal after the SDK's batch lifetime.
const WRITER_TIMEOUT: Duration = Duration::from_secs(25);
const OPEN_TIMEOUT_MS: u64 = 10_000;
const STREAM_ID: u32 = 9;

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Identity {
    cluster_identity: String,
    genesis_identity: String,
    execution_lineage: String,
}

impl Identity {
    fn digests(&self) -> io::Result<DeploymentIdentity> {
        fn digest(text: &str) -> io::Result<Digest32> {
            if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other("deployment identity must contain 64 hexadecimal digits"));
            }
            let mut bytes = [0; 32];
            for (position, byte) in bytes.iter_mut().enumerate() {
                let start = 2 * position;
                *byte = u8::from_str_radix(&text[start..start + 2], 16).map_err(io::Error::other)?;
            }
            Ok(Digest32::new(bytes))
        }
        Ok(DeploymentIdentity::new(digest(&self.cluster_identity)?, digest(&self.genesis_identity)?, digest(&self.execution_lineage)?))
    }
}

#[derive(Deserialize)]
struct Deployment {
    identity: Identity,
    endpoints: Vec<(u64, SocketAddr)>,
    #[serde(rename = "raft_tick_ms")]
    raft_tick_millis: NonZeroU64,
    max_outcome_bytes: u32,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct SavedCommit {
    index: NonZeroU64,
    term: NonZeroU64,
    digest: EntryDigest,
}

impl SavedCommit {
    fn binding(&self) -> EntryBinding {
        EntryBinding { index: self.index, term: self.term, digest: self.digest }
    }
}

impl From<EntryBinding> for SavedCommit {
    fn from(entry: EntryBinding) -> Self {
        Self { index: entry.index, term: entry.term, digest: entry.digest }
    }
}

/// The batch the writer has sent or is about to send, not yet known applied.
#[derive(Deserialize, Serialize)]
struct Original {
    first: InputRef,
    command: EngineCommandPayload,
    committed: Option<SavedCommit>,
}

impl Original {
    fn observe_commit(&mut self, entry: EntryBinding) -> io::Result<bool> {
        if let Some(known) = &self.committed {
            if known.binding() != entry {
                return Err(io::Error::other("commit binding changed"));
            }
            return Ok(false);
        }
        self.committed = Some(entry.into());
        Ok(true)
    }
}

/// A batch known applied: the cursor is already past it. Its business
/// result still awaits the upstream, which releases the next deposit by an
/// `ack` of the result or, without an exact result, a `resolve` receipt.
#[derive(Deserialize, Serialize)]
struct AppliedOriginal {
    first: InputRef,
    command: EngineCommandPayload,
    entry: SavedCommit,
    /// `None` when the exact result was no longer available.
    result: Option<CommitOutcome>,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct BusinessReceipt {
    identity: Identity,
    input: InputRef,
    entry: SavedCommit,
    upstream_receipt: String,
}

/// The next sequence and applied floor saved for this writer's stream 9.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedCursor {
    next_sequence: u64,
    floor: u64,
}

impl SavedCursor {
    fn restore(self, identity: DeploymentIdentity) -> io::Result<StreamCursor> {
        StreamCursor::restore(
            identity.genesis_identity(),
            STREAM_ID,
            self.next_sequence,
            self.floor,
        )
        .map_err(session_error)
    }
}

impl From<StreamCursor> for SavedCursor {
    fn from(cursor: StreamCursor) -> Self {
        Self { next_sequence: cursor.next_sequence(), floor: cursor.floor() }
    }
}

#[derive(Deserialize, Serialize)]
struct Journal {
    identity: Identity,
    cursor: SavedCursor,
    pending: Option<Original>,
    applied: Option<AppliedOriginal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reconciliation: Option<BusinessReceipt>,
}

impl Journal {
    fn save(&self, directory: &Path) -> io::Result<()> {
        let mut file = NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(directory.join("writer.json")).map_err(|e| e.error)?;
        File::open(directory)?.sync_all()
    }

    fn keep_commit(&mut self, directory: &Path, entry: EntryBinding) -> io::Result<()> {
        let original = self.pending.as_mut().ok_or_else(|| io::Error::other("missing saved batch"))?;
        if original.observe_commit(entry)? {
            self.save(directory)?;
        }
        Ok(())
    }

    /// The pending batch is applied at `entry`: in one durable replacement
    /// the cursor moves past it and the original waits for its business
    /// result, so a crash cannot resend it or lose it.
    fn applied(
        &mut self,
        directory: &Path,
        cursor: StreamCursor,
        entry: EntryBinding,
        result: Option<CommitOutcome>,
    ) -> io::Result<()> {
        let mut original = self.pending.take().ok_or_else(|| io::Error::other("missing saved batch"))?;
        if let Err(changed) = original.observe_commit(entry) {
            self.pending = Some(original);
            return Err(changed);
        }
        let Original { first, command, .. } = original;
        self.applied = Some(AppliedOriginal { first, command, entry: entry.into(), result });
        self.cursor = cursor.into();
        self.save(directory)
    }

    /// Hand the applied batch's business result to the upstream. An exact
    /// result needs its `ack`; without one the upstream verifies the batch and
    /// returns a receipt through `resolve`.
    fn release(
        &mut self,
        directory: &Path,
        read_acknowledgement: impl FnOnce(&mut String) -> io::Result<usize>,
    ) -> io::Result<()> {
        let applied = self
            .applied
            .as_ref()
            .ok_or_else(|| io::Error::other("no applied batch awaits its result"))?;
        let sequence = applied.first.client_seq;
        let Some(outcome) = &applied.result else {
            let request = BusinessReceipt {
                identity: self.identity.clone(),
                input: applied.first.clone(),
                entry: SavedCommit::from(applied.entry.binding()),
                upstream_receipt: String::new(),
            };
            println!("{}", serde_json::json!({ "needs_reconciliation": request }));
            return Err(io::Error::other(
                "batch applied; verify its business result and use resolve with the upstream receipt",
            ));
        };
        println!("{}", serde_json::json!({"applied":outcome, "sequence":sequence}));
        io::stdout().flush()?;
        // The upstream consumer explicitly acknowledges the result before the
        // next deposit is released.
        let mut reply = String::new();
        read_acknowledgement(&mut reply)?;
        if reply.trim_end() != format!("ack {sequence}") {
            return Err(io::Error::other("upstream acknowledgement missing; the applied result awaits it"));
        }
        self.applied = None;
        self.save(directory)?;
        println!("{}", serde_json::json!({"cursor":sequence}));
        Ok(())
    }

    fn resolve(&mut self, directory: &Path, receipt: BusinessReceipt) -> io::Result<()> {
        if receipt.upstream_receipt.trim().is_empty() || receipt.identity.digests()? != self.identity.digests()? {
            return Err(io::Error::other("a receipt for this deployment with an upstream reference is required"));
        }
        if self.applied.is_none() && self.last_reconciliation.as_ref() == Some(&receipt) {
            return Ok(());
        }
        let applied = self
            .applied
            .as_ref()
            .ok_or_else(|| io::Error::other("no applied batch to resolve"))?;
        if receipt.input.stream_id != STREAM_ID
            || applied.first != receipt.input
            || applied.result.is_some()
            || applied.entry != receipt.entry
        {
            return Err(io::Error::other("receipt must match the applied batch with an unavailable exact result"));
        }
        self.last_reconciliation = Some(receipt);
        self.applied = None;
        self.save(directory)
    }
}

fn number(value: &str) -> io::Result<u64> {
    value.parse().map_err(io::Error::other)
}

#[derive(Debug)]
struct SessionError(Arc<ClientError>);

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "bank session: {:?}", self.0)
    }
}

impl std::error::Error for SessionError {}

fn session_error(cause: impl Into<Arc<ClientError>>) -> io::Error {
    io::Error::other(SessionError(cause.into()))
}

fn deposit(sequence: u64, account: u64, amount: u64) -> io::Result<Original> {
    let payload = [account.to_le_bytes(), amount.to_le_bytes()].concat();
    let command = encode_runtime_binary_command_payload(&Command::new(1, sequence, 0, payload))
        .map_err(io::Error::other)?;
    Ok(Original {
        first: InputRef { stream_id: STREAM_ID, client_seq: sequence, request_id: None },
        command,
        committed: None,
    })
}

fn drive(
    config: &Deployment,
    directory: &Path,
    journal: &mut Journal,
    recover: bool,
    read_account: Option<u64>,
    read_acknowledgement: impl FnOnce(&mut String) -> io::Result<usize>,
) -> io::Result<()> {
    let original = journal.pending.as_ref().ok_or_else(|| io::Error::other("no pending batch to recover"))?;
    let first = original.first.clone();
    let sequence = first.client_seq;
    if first.stream_id != STREAM_ID || journal.cursor.next_sequence != sequence {
        return Err(io::Error::other("saved batch does not follow the durable cursor on stream 9"));
    }
    let committed = original.committed.as_ref().map(SavedCommit::binding);
    let batch = ClientStreamBatch::try_new(
        first.clone(),
        vec![original.command.clone()],
        FRAME_BYTES as usize,
        COMMANDS_PER_BATCH as usize,
    )
    .map_err(|(cause, _, _)| io::Error::other(cause))?;
    let identity = config.identity.digests()?;
    let cursor = journal.cursor.restore(journal.identity.digests()?)?;
    let settings = BatchClientSettings::new(
        identity, incarnation()?, cursor, config.endpoints.clone(), COMMANDS_PER_BATCH,
        FRAME_BYTES, config.max_outcome_bytes, UNAVAILABLE_REPLIES_PER_PEER,
    )
    .with_retry(BatchRetryConfig::for_raft_tick(DISCOVERY_RETRY_MS, config.raft_tick_millis))
    .with_operation_millis(OPERATION_TIMEOUT_MS)
    .with_lifetime_millis(BATCH_LIFETIME_MS);
    let deadline = Instant::now() + WRITER_TIMEOUT;
    let client = if recover {
        let pending = WriterJournal::ready(cursor).begin_batch(batch).map_err(session_error)?;
        BatchBackground::recover(settings, Some(journal.identity.digests()?), &pending, committed, deadline)
            .map_err(session_error)?.0
    } else {
        let client = BatchBackground::open(settings).map_err(session_error)?;
        client.submit_until(batch, deadline).map_err(|refused| session_error(refused.reason))?;
        client
    };
    let terminal = loop {
        let event = client.wait_event_until(deadline).map_err(session_error)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "writer deadline; original remains pending"))?;
        match event {
            BatchEvent::Progress(BatchProgress::Problem { cause, .. }) => {
                eprintln!("{}", session_error(cause));
                client.request_stop();
            }
            BatchEvent::Progress(BatchProgress::CommittedAwaitingApply { entry, .. }) => {
                journal.keep_commit(directory, entry)?;
            }
            BatchEvent::Terminal(terminal) => break terminal,
            _ => {}
        }
    };
    let (entry, result, problem) = match terminal {
        BatchTerminal::Applied { entry, ref results, ref problem, .. } => {
            let result = match results.as_slice() {
                [MemberResult::Outcome(outcome)] => Some(outcome.clone()),
                [MemberResult::Unavailable { .. }] => None,
                _ => return Err(io::Error::other("expected one member result for this deposit")),
            };
            (entry, result, problem)
        }
        BatchTerminal::ExactAppliedResultUnavailable { binding, ref problem, .. } => {
            let entry = EntryBinding {
                index: NonZeroU64::new(binding.raft_index()).ok_or_else(|| io::Error::other("zero applied index"))?,
                term: NonZeroU64::new(binding.raft_term()).ok_or_else(|| io::Error::other("zero applied term"))?,
                digest: binding.entry_digest(),
            };
            (entry, None, problem)
        }
        BatchTerminal::OutcomeUnknown { committed, cause, .. } => {
            if let Some(entry) = committed { journal.keep_commit(directory, entry)?; }
            return Err(session_error(cause));
        }
        terminal => return Err(io::Error::other(format!("cursor retained: {terminal:?}"))),
    };
    journal.applied(directory, client.cursor().map_err(session_error)?, entry, result)?;
    if let Some(cause) = problem {
        eprintln!("{}", session_error(Arc::clone(cause)));
    }
    if let (Some(account), Some(receipt)) = (read_account, terminal.receipt()) {
        read_after_deposit(config, account, &receipt)?;
    }
    journal.release(directory, read_acknowledgement)
}

fn read_after_deposit(config: &Deployment, account: u64, receipt: &SubmitReceipt<'_>) -> io::Result<()> {
    let reader = open_reader(config)?;
    // The installed Bank schema declares Account kind 1 with account_id as its u64 unique key 0.
    let key = ReadKey::UniqueKey { kind: 1, uk_id: 0, key: account.to_be_bytes().to_vec() };
    let until = Instant::now() + Duration::from_millis(OPEN_TIMEOUT_MS);
    let handle = reader.read_keys(vec![key], Some(receipt), OPEN_TIMEOUT_MS)
        .map_err(|refused| session_error(refused.reason))?;
    match reader.wait_event_until(until).map_err(session_error)? {
        Some(ReadEvent::Answered { handle: observed, answer, .. }) if observed == handle => {
            let [record] = answer.records.as_slice() else { return Err(io::Error::other("expected one account")); };
            println!("{}", serde_json::json!({"account": account, "applied_tx_seq": answer.applied_tx_seq,
                "record": record.as_ref().map(|r| &r.data)}));
            Ok(())
        }
        event => Err(io::Error::other(format!("applied deposit's account read did not complete: {event:?}"))),
    }
}

fn incarnation() -> io::Result<NonZeroU128> {
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    NonZeroU128::new(u128::from_le_bytes(nonce)).ok_or_else(|| io::Error::other("zero incarnation"))
}

fn open_reader(config: &Deployment) -> io::Result<ReadBackground> {
    let settings = ReadClientSettings::new(
        config.identity.digests()?,
        incarnation()?,
        config.endpoints.clone(),
        FRAME_BYTES,
        ReadSession::Independent,
    )
    .with_retry_millis(DISCOVERY_RETRY_MS)
    .with_operation_millis(OPERATION_TIMEOUT_MS);
    ReadBackground::open(settings).map_err(session_error)
}

/// Open stream 9 for its first writer on a voter with applied genesis.
fn open_new(config: &Deployment) -> io::Result<StreamCursor> {
    let deadline = Instant::now() + Duration::from_millis(OPEN_TIMEOUT_MS);
    let reader = open_reader(config)?;
    reader.try_start_stream(STREAM_ID, OPEN_TIMEOUT_MS).map_err(session_error)?;
    let event = reader.wait_event_until(deadline).map_err(session_error)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "stream open deadline"))?;
    match event {
        ReadEvent::StreamStarted { cursor, .. } => Ok(cursor),
        ReadEvent::StreamInUse { .. } => Err(io::Error::other("stream 9 is already active; resume its writer from its journal")),
        event => Err(io::Error::other(format!("stream 9 was not opened: {event:?}"))),
    }
}

fn run(args: &[String], read_acknowledgement: impl FnOnce(&mut String) -> io::Result<usize>) -> io::Result<ExitCode> {
    let [action, config, directory, tail @ ..] = args else { return Err(io::Error::other("use init, submit, submit-and-read, recover or resolve with CONFIG DIR")); };
    let config: Deployment = serde_json::from_reader(File::open(config)?)?;
    let identity = config.identity.digests()?;
    let directory = Path::new(directory);
    if action == "init" && tail.is_empty() {
        // Opening reads applied state only, so a refused init leaves nothing
        // behind; the directory then claims the journal.
        let cursor = open_new(&config)?.into();
        fs::create_dir(directory)?;
        Journal { identity: config.identity, cursor, pending: None, applied: None, last_reconciliation: None }
            .save(directory)?;
        let parent = directory.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        return Ok(ExitCode::SUCCESS);
    }
    let lock = File::options().write(true).create(true).truncate(false).open(directory.join("writer.lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    // Without a readable journal this writer's progress is unknown: recover
    // the journal, never open the stream again.
    let mut journal: Journal = serde_json::from_reader(File::open(directory.join("writer.json"))?)
        .map_err(|cause| io::Error::other(format!("writer journal needs recovery: {cause}")))?;
    if journal.identity.digests()? != identity {
        eprintln!("saved_deployment_mismatch");
        return Ok(ExitCode::from(4));
    }
    match (action.as_str(), tail) {
        ("submit" | "submit-and-read", [sequence, account, amount]) => {
            let sequence = number(sequence)?;
            let account = number(account)?;
            // The upstream releases the next deposit only after the last
            // applied one's business result.
            if journal.pending.is_some() || journal.applied.is_some() || journal.cursor.next_sequence != sequence {
                return Err(io::Error::other("submit requires the next sequence and no pending or applied batch"));
            }
            journal.pending = Some(deposit(sequence, account, number(amount)?)?);
            journal.save(directory)?;
            drive(&config, directory, &mut journal, false, (action == "submit-and-read").then_some(account), read_acknowledgement)?;
        }
        // A batch known applied needs only its business result, never the cluster.
        ("recover", []) if journal.applied.is_some() => journal.release(directory, read_acknowledgement)?,
        ("recover", []) => drive(&config, directory, &mut journal, true, None, read_acknowledgement)?,
        ("resolve", [receipt]) => {
            journal.resolve(directory, serde_json::from_reader(File::open(receipt)?)?)?;
            println!("{}", serde_json::json!({ "cursor": journal.cursor.next_sequence.saturating_sub(1) }));
        }
        _ => return Err(io::Error::other("expected init CONFIG DIR, submit or submit-and-read CONFIG DIR SEQ ACCOUNT AMOUNT, recover CONFIG DIR, or resolve CONFIG DIR RECEIPT.json")),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    run(&args, |reply| io::stdin().read_line(reply)).unwrap_or_else(|error| {
        eprintln!("{error}");
        ExitCode::FAILURE
    })
}

#[cfg(all(test, unix))]
#[path = "bank_writer/recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use test_case::test_case;

    fn pending_deposit() -> (Journal, EntryBinding) {
        let journal = Journal {
            identity: Identity {
                cluster_identity: "01".repeat(32),
                genesis_identity: "02".repeat(32),
                execution_lineage: "03".repeat(32),
            },
            cursor: SavedCursor { next_sequence: 1, floor: 5 },
            pending: Some(deposit(1, 7, 10).unwrap()),
            applied: None,
            last_reconciliation: None,
        };
        let entry = EntryBinding {
            index: NonZeroU64::new(8).unwrap(),
            term: NonZeroU64::new(3).unwrap(),
            digest: EntryDigest::from_encoded_entry(b"first applied deposit"),
        };
        (journal, entry)
    }

    #[test_case(0; "first generation")]
    #[test_case(4; "stream reopened after removal")]
    fn a_journal_with_the_retired_cursor_layout_cannot_resume(generation: u64) {
        let (journal, _) = pending_deposit();
        let mut saved = serde_json::to_value(journal).unwrap();
        saved["cursor"] = serde_json::json!({"generation": generation, "next_sequence": 1, "floor": 5});

        assert!(serde_json::from_value::<Journal>(saved).is_err(), "retired cursor accepted for a pending deposit");
    }

    /// The client's cursor after consuming the deposit's applied terminal.
    fn past(journal: &Journal, entry: EntryBinding) -> StreamCursor {
        let genesis = journal.identity.digests().unwrap().genesis_identity();
        StreamCursor::restore(genesis, STREAM_ID, 2, entry.index.get()).unwrap()
    }

    fn receipt(journal: &Journal, entry: EntryBinding) -> BusinessReceipt {
        BusinessReceipt {
            identity: journal.identity.clone(),
            input: journal.applied.as_ref().unwrap().first.clone(),
            entry: entry.into(),
            upstream_receipt: "bank-ledger/confirmed-decision-41".into(),
        }
    }

    fn reopen(path: &Path) -> Journal {
        serde_json::from_reader(File::open(path).unwrap()).unwrap()
    }

    // Execution progress and the business result are separate: once applied,
    // the cursor is past the batch in the same save that keeps the original
    // for the upstream, and a receipt later releases only the business slot.
    #[test]
    fn an_applied_batch_moves_the_cursor_and_waits_for_its_business_result() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("writer.json");
        let (mut journal, entry) = pending_deposit();
        journal.save(tmp.path()).unwrap();

        journal.applied(tmp.path(), past(&journal, entry), entry, None).unwrap();

        let saved = reopen(&path);
        assert_eq!(saved.cursor, SavedCursor { next_sequence: 2, floor: 8 });
        assert!(saved.pending.is_none());
        let applied = saved.applied.as_ref().expect("the original waits for its business result");
        assert_eq!((applied.first.client_seq, applied.entry.binding(), applied.result.is_none()), (1, entry, true));
        assert!(
            journal
                .release(tmp.path(), |_| panic!("no exact result to acknowledge"))
                .is_err()
        );
        assert_eq!(reopen(&path).cursor, saved.cursor);

        let evidence = serde_json::to_vec(&receipt(&journal, entry)).unwrap();
        let resolve = || serde_json::from_slice(&evidence).unwrap();
        journal.resolve(tmp.path(), resolve()).unwrap();
        let released = fs::read(&path).unwrap();
        let mut reopened = reopen(&path);
        assert_eq!(reopened.cursor, SavedCursor { next_sequence: 2, floor: 8 });
        assert!(reopened.pending.is_none() && reopened.applied.is_none());
        assert_eq!(reopened.last_reconciliation.as_ref().unwrap().upstream_receipt, "bank-ledger/confirmed-decision-41");
        reopened.resolve(tmp.path(), resolve()).unwrap();
        assert_eq!(fs::read(path).unwrap(), released, "the same receipt again changes nothing");
    }

    #[test]
    fn an_applied_batch_with_another_commit_binding_stays_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut journal, entry) = pending_deposit();
        journal.keep_commit(tmp.path(), entry).unwrap();
        let path = tmp.path().join("writer.json");
        let pending = fs::read(&path).unwrap();
        let other = EntryBinding { index: NonZeroU64::new(9).unwrap(), ..entry };

        assert!(journal.applied(tmp.path(), past(&journal, other), other, None).is_err());

        assert_eq!(fs::read(path).unwrap(), pending);
        assert!(journal.pending.is_some() && journal.applied.is_none());
    }

    #[test_case("/identity/cluster_identity", serde_json::json!("ff".repeat(32)); "other deployment")]
    #[test_case("/input/stream_id", serde_json::json!(10); "other stream")]
    #[test_case("/input/client_seq", serde_json::json!(2); "other sequence")]
    #[test_case("/entry/index", serde_json::json!(9); "other index")]
    #[test_case("/entry/term", serde_json::json!(4); "other term")]
    #[test_case("/entry/digest/0", serde_json::json!(255); "other digest")]
    #[test_case("/upstream_receipt", serde_json::json!("  "); "missing business receipt")]
    fn evidence_for_another_deposit_keeps_the_applied_original(field: &str, replacement: serde_json::Value) {
        let tmp = tempfile::tempdir().unwrap();
        let (mut journal, entry) = pending_deposit();
        journal.applied(tmp.path(), past(&journal, entry), entry, None).unwrap();
        let path = tmp.path().join("writer.json");
        let applied = fs::read(&path).unwrap();
        let mut evidence = serde_json::to_value(receipt(&journal, entry)).unwrap();
        let original = evidence.pointer_mut(field).unwrap();
        assert_ne!(*original, replacement);
        *original = replacement;
        assert!(journal.resolve(tmp.path(), serde_json::from_value(evidence).unwrap()).is_err());
        assert_eq!(fs::read(path).unwrap(), applied);
    }

    #[test_case("cluster_identity"; "cluster")]
    #[test_case("genesis_identity"; "genesis")]
    #[test_case("execution_lineage"; "lineage")]
    fn a_foreign_original_is_retained_before_connecting(field: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join("writer");
        let config = tmp.path().join("deployment.json");
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut deployment = serde_json::json!({
            "identity": {"cluster_identity":"01".repeat(32), "genesis_identity":"02".repeat(32),
                         "execution_lineage":"03".repeat(32)},
            "endpoints":[[1,socket.local_addr().unwrap()]], "raft_tick_ms":15, "max_outcome_bytes":256
        });
        let invoke = |action: &str| {
            let args = [action.to_owned(), config.display().to_string(), directory.display().to_string()];
            run(&args, |_| panic!("foreign journal cannot reach upstream acknowledgement"))
        };
        fs::write(&config, serde_json::to_vec(&deployment).unwrap()).unwrap();
        fs::create_dir(&directory).unwrap();
        let path = directory.join("writer.json");
        let (journal, _) = pending_deposit();
        journal.save(&directory).unwrap();
        let original = fs::read(&path).unwrap();

        deployment["identity"][field] = "04".repeat(32).into();
        fs::write(&config, serde_json::to_vec(&deployment).unwrap()).unwrap();
        assert_eq!(invoke("recover").unwrap(), ExitCode::from(4));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(socket.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        deployment["identity"].as_object_mut().unwrap().remove(field);
        fs::write(&config, serde_json::to_vec(&deployment).unwrap()).unwrap();
        assert!(invoke("recover").is_err());
        assert_eq!(fs::read(path).unwrap(), original);
        assert_eq!(socket.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}

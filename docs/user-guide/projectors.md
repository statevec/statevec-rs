# Projectors

A projector builds an application read model from committed transactions. It
can maintain query tables, aggregates or a historical event view. Depend on
`statevec-projector-api` from the same release or Git revision as the other
StateVec libraries.

The [glossary](../glossary.md) defines the data and control terms used below.

Import the business callbacks, delivery and acknowledgement types with
`use statevec_projector_api::prelude::*;`. Name additional types such as
`plugin::DeliveryLimits` where they are used. Implement
`ProjectorModule` (`SUPPORTED_HISTORY_MODES`, `decoder_idl`, `configure`),
`ConfiguredProjector::prepare`, and `PreparedProjector` (`start_request`,
`delivery_limits`, built with `DeliveryLimits::new`, and `run`). Export with
`statevec_projector_api::export_projector_plugin!`. Run receives a scoped `ProjectorIo` on the SDK
worker, separate from the engine thread. `ProjectorIo` and its source cannot leave that
thread. Its source, control and scoped services remain borrowed until actual joins
complete. Attachment, process startup and
durable history recovery stay with the native host.

Every plugin exports its own bounded decoder IDL, including the default Exact
mode. Return immutable bytes generated from the schema the plugin was built
against, for example by retaining `registry().to_idl_json()` in a `OnceLock`.
The host validates this IDL before configure; it never labels a plugin with the
genesis Core's schema. Inspection reports `schema_binding.mode` and
`schema_binding.decoder_identity`.

The host checks the source and target schemas for entries and the frozen
schema for latest-state delivery. A mismatch stops the hosting learner and
preserves its durable offset. Before images use the source schema and after
images use the target schema.

`SchemaCompatibility::Exact` requires matching portable identities.
An explicit `ProjectorModule::SCHEMA_COMPATIBILITY = SchemaCompatibility::Additive`
permits additive evolution: existing fields, keys, commands, events and enum
domains remain readable, added fields occupy proven zero bytes, and every
source-to-target transition is forward compatible. Unknown kinds must be handled
explicitly by the consumer. This does not migrate its application database.
Native custom key encoders have no equivalence witness and are refused by this
policy; loaded registries use the host's generic encoders. Exact's portable
fingerprint intentionally omits semantic annotations, while Additive compares
them, so equal identities can pass Exact and fail Additive, including after a
revert or a same-version package replacement. Restarting with the
same fixed schema and offset does not repair a mismatch. Stop and remove the
attachment to recover Core-only service; do not reset an offset or switch to
latest-state while retaining an incompatible decoder.

Removing the attachment also removes its continuous-offset constraint on Core
checkpoint selection. A later Core checkpoint may advance beyond the saved
projector offset P; reattaching that old offset to the advanced root then refuses
with `RestoreBeforeEngineBase`. Core-only catch-up is not a promise that the old
continuous projector can be attached again. Preserve a compatible checkpoint and
its replay material before detaching if that history must remain recoverable;
otherwise plan an explicit read-model rebuild/migration with a compatible decoder.
Do not reset P or change the projector ID to imply that missing history was consumed.

The host looks up `statevec_projector_api::plugin::ffi::PROJECTOR_ENTRY_SYMBOL`
and reads the binary ABI major from the table header. The RC2 SDK declares
Rust 1.91 as its minimum and pins Rust 1.92 for workspace builds.

At the raw C boundary, Additive (`0x100`) belongs only in the plugin's
`provided_caps`. It is a decoder declaration, not a host interface to request
in `required_caps`; the host rejects that placement. The Rust exporter sets
the bit from `ProjectorModule::SCHEMA_COMPATIBILITY` in the provided set only.

`TxView::source_schema_identity()` describes before-images; `schema_identity()`
describes after-images and events. `SnapshotInfo::schema_identity` and
`EngineQueryResult::schema_identity()` describe the actual frozen/read state.
The query's schema stays with its stamped result even if a newer activation
occurs before the consumer polls it. Exact history checks the attachment base;
latest-state checks only the source frozen after replay, not an unconsumed base.

An additive activation can emit a new event without changing any records.
Inspect its target schema and handle the unknown event kind explicitly; an empty
record delta is not an empty transaction. A T decoder may resume a saved S
offset when the additive relation holds, using the same application-store
idempotency and durable-report procedure. Its newly added fields read as zero
in S rows. Latest-state still enumerates every kind to EOF before confirming
its cut, including kinds that an older decoder treats as opaque.

Preserve old command and event definitions, including their payload versions,
when extending a schema. A new module version must not silently replace those
definitions. The paired Bank additive fixture composes them from the source
schema and adds only new definitions. This is schema compatibility evidence,
not an automatic migration of a Projector's application database.

## Consume complete Raft entries

`ProjectorSource` returns a `RaftEntryDelivery`. Its `view()` exposes ordered transaction
views, each with its actual result, events and record changes.
An output includes the schema identity, replicated transaction time, every event,
and complete record data without allocator headers: Insert carries `after`,
Update carries `before` and `after`, and Delete carries `before`. Event ordinals
and transaction order matter. Images describe the individual transaction, not
the whole entry. Repeated writes to a row expose one net change; the next
successful transaction sees that result as its before value. Rejected writes
and a create-then-delete within one transaction expose no record change.

For a WebSocket view, compare the typed fields of Update's before/after and
send only changed fields. You do not need a duplicate model merely to recover
the old value. The application still owns subscription baselines, ordering and
resynchronization after reconnect; before/after alone is not a reliable network
delivery protocol. Latest-state rebuild enumerates current records only, then
its incremental Raft entries use the same before/after contract.

Apply each complete entry atomically in your read model before coalescing rows.
An empty entry still advances the source position. A rejected transaction has
empty output. Client replies can omit events and do not replace this stream.

For an audit, `position.frontier` pairs the applied transaction sequence with
its 32-byte chain hash. To compare it with a transaction result from the same
history and sequence, read `result.tx_chain_hash.bytes()`.

The live/replay context is diagnostic. Use your stored source position to avoid
applying an already covered entry twice. Committed batch reference times can
be zero and can repeat. They are non-decreasing in Raft log order, including
when replayed after a leader change.

```rust
use statevec_projector_api::plugin::{RaftEntryView, ProjectorError};

fn event_count(entry: &RaftEntryView<'_>) -> Result<usize, ProjectorError> {
    (0..entry.tx_count()).try_fold(0, |count, i| Ok(count + entry.tx(i)?.event_count()))
}
```

The bounded receiver reports empty and disconnected separately. A full channel
holds up further apply on the attached source. Dequeuing frees capacity but does
not acknowledge a durable projector checkpoint.

## Keep the entry token with your durable model

`entry.token()` returns a `RaftEntryToken`. Keep it with the model version it
describes. `entry.view().position()` exposes source metadata for inspection, but
those readable fields cannot reconstruct a token. For a
continuous-history source, `token.offset()` returns `Some(ConsumeOffset)` with
these four fields; latest-state tokens return `None`. A continuous consumer
must handle `None` as a mode mismatch; never replace it with a zero offset or
interpret it as a request to initialize history.

The stored continuous offset is:

```rust
use statevec_projector_api::ConsumeOffset;
let offset = ConsumeOffset {
    cluster_id: "ab".repeat(32),
    projector_id: "trading-history".into(),
    raft_term: 7,
    raft_index: 42,
};
let bytes = offset.encode_properties()?;
assert_eq!(ConsumeOffset::decode_properties(&bytes)?, offset);
# Ok::<(), statevec_projector_api::ConsumeOffsetError>(())
```

`cluster_id` is the source's 64 lowercase hex digits. `projector_id` is your
case-sensitive logical consumer name (1–128 UTF-8 bytes, no C0/DEL/C1 control
characters). It is not a peer ID or an implicit file path. Both coordinates are
nonzero `u64` values for the last completely consumed Raft entry, including an
empty barrier. Custom stores must preserve the entire integer range.

The SDK codec uses bounded UTF-8 properties, not JSON:

```text
format_type=statevec.consume-offset
format_version=1
cluster_id=abababababababababababababababababababababababababababababababab
projector_id=trading-history
raft_term=7
raft_index=42
```

Each line, including the last, ends with LF. The `format_type` and
`format_version` lines come first, in that order. A file written before the
rename (`format=` and `version=` lines) returns `RenamedEnvelope`. A missing or incorrect format returns
`FormatUnsupported`. A missing or malformed version returns `PropertySyntax`
at line 2. A valid version number other than 1 returns `VersionUnsupported`.
The following four fields may be read in any order, once each. The reader splits at
the first equals sign and preserves values literally: spaces, equals signs,
quotes, backslashes and Unicode in a valid projector ID are not trimmed or
unescaped. There are no comments, blank lines, continuation lines, CRLF or BOM.
Coordinates use decimal ASCII digits without signs or leading zeroes.
Missing/unknown/duplicate fields, invalid identities, overflow and inputs over
1024 bytes are typed errors that do not echo input values. This is a fixed
format, not the Java Properties grammar. The old JSON codec methods
and JSON-specific error type are removed; application configuration/output JSON
remains application-owned.

Save your effects and offset together in a database transaction when possible.
If you use separate stores, save effects first and make replay idempotent.
After that durability boundary, call `token.declare_durable()` and submit the
`DurableOffsetReport` through `control.report_durable_offset`. None of receiving an entry,
dropping it, encoding/saving its offset or obtaining a token automatically
acknowledges it. The native owner validates the offer; it does not persist a
second consumer offset. Latest-state declaration returns the local
`NotContinuousHistory` error, without a host call or failure latch. The report
is an immutable Copy value of your declaration, not proof of persistence or
exclusive ownership. Only the reply establishes the owner's acceptance.

`Offer::Queued` means queued, not accepted: poll for
`ReplyPoll::Ready(ControlDecision::Accepted)` or an explicit Rejected cause.
An unsuccessful queue offer preserves the caller's report. Losing a reply does
not undo acceptance. Re-offer the exact token if needed; do not
change identity to manufacture a new attempt.

When reopening, use `plugin::StartRequest::Continuous { offset }` with metadata
decoded from your actual durable store. Only confirmed absence means `None`;
read/corruption errors must not become a fresh start. The runtime checks source
IDs and joins the actual committed term/index through checkpoint restore or
replay. It does not certify the contents of your business database. A stored
offset is not a live publication token.

The cluster ID is deterministically derived from cluster configuration. Creating
a different cluster with exactly the same configuration can reuse that ID; an
old store's term/index may coincidentally match. Do not reuse a disaster-recovery
offset for unrelated history: the four fields deliberately omit a content hash.

## Plugin vocabulary

The safe Rust API exposes `RaftEntryDelivery`, `RaftEntryToken` and
`SnapshotReader` under `statevec_projector_api::plugin`. Configured `HistoryMode` selects
`Continuous` or `LatestState`; `SupportedHistoryModes::Both` advertises both
capabilities but does not run both modes together. Each configured attachment selects one mode.

`EngineCheckpointPolicy::min_capture_residence_ms` is the engine's delay after
adopting a selected checkpoint before successor capture, not an application
publication interval. A leader whose selected checkpoint predates its own
admission replaces it without that delay, since no member can install it.
Native configuration keeps its existing spelling.
`ProjectorStatus::Active { engine_checkpoint_blocked_at, .. }` observes a verified engine candidate
waiting for durable coverage; it grants no selection authority.

Use `PendingDurableOffset` to retain one exact report through queue pressure and
unknown replies. Each `progress()` polls at most once and offers at most once;
disconnection drops the old reply before retry. Accepted clears the declaration;
Rejected, Closed and call failures remain explicit terminal outcomes and retain
it. Same-index/same-term retry is native-idempotent within the live attachment;
later progress or another term may still reject. The helper does no persistence,
status polling or scheduling. The application decides whether OwnerNotRunning
during its own stop is expected. `PendingSnapshotConfirmation` uses the same
private mechanics for a different fact: EOF plus installed baseline, not durable P.

A newer host can return an `Unrecognized` engine query rejection, control
rejection or Projector status. The SDK delivers it as an ordinary operation
result with the observed code. Unknown control rejections and statuses also
retain their two raw values. A rejected report or confirmation leaves the
original available for application disposition. Only an accepted reply
confirms the operation. `ProjectorStatus`, `ProjectorControlRejection`,
`EngineQueryRejection`, `HistoryMode`, `StartInstruction` and `StartRequest`
are `#[non_exhaustive]`: a match in your crate needs a wildcard arm. `Delivery`,
`ControlDecision`, `ReplyPoll` and `ControlProgress` are matched exhaustively.

## Borrowed entry and Snapshot delivery

The `plugin` module also provides a scoped borrower for a native Projector host
table. `ProjectorIo::split()` separates `source`, `control`, `services` and
`stop`. `source.try_next()` / `next_timeout()` return a `Delivery`:
`RaftEntry(RaftEntryDelivery)`, `Snapshot(SnapshotReader)`, `Empty`, `TimedOut`,
`Stop` or `Disconnected`. `entry.view()` exposes ordered transactions,
borrowed events and record changes without copying their payloads. Views cannot
outlive the entry; releasing the entry does not save or acknowledge an offset.

For continuous history, obtain the `Some(offset)` from
`entry.token().offset()`. After saving your effects and that offset, offer the token's
`declare_durable()` value with `control.report_durable_offset()`. `OwnerQueueFull`,
`Closed` and `ReplyCapacityExhausted` (four live replies) mean the request
was not queued. If it was queued, check the reply to see whether the node
accepted it.
A `ReplyHandle` polls without blocking; dropping a pending reply does not cancel
the submitted operation. Control and reply handles may move to scoped services
created with `services.spawn()`, not to unscoped threads or static storage. All
those services are joined before the enclosing host borrow ends.

A queued status offer returns `ReplyHandle<'_, ProjectorStatus>`. A queued
durable-offset report or snapshot confirmation returns `ReplyHandle<'_, ControlDecision>`.
Call `poll()` for the corresponding `ReplyPoll<T>`.

### Engine queries

A host can also answer lookups against the engine. It then passes the
`SvProjectorHostQuery` table and provides `ENGINE_QUERY_CAPABILITY`; otherwise
`control.engine_query_supported()` is false and `offer_engine_query()` returns
`Unsupported`. The official node passes it only when its configuration sets
`projector_plugin.engine_query` to `true`; without it the plugin receives the
base release table. A query is a batch of up to `MAX_ENGINE_QUERY_KEYS` keys, each an
`EngineQueryKey::UniqueKey { kind, uk_id, key }` or `EngineQueryKey::SysId { kind, sys_id }`.
`key` is the encoded unique key, as `SchemaRegistry::encode_unique_keys` produces it from
a record with those fields set. A system-id lookup matches only a live record of
that kind.

The handle polls like a control reply. `Ready` gives the engine's Raft position and
frontier and one optional `EngineRecordView` per key, in request order; the record
bytes stay borrowed until the handle is dropped. The whole batch is read from one
engine state between applied entries. That state is never older than the entries
already delivered to this projector when it offered the query, but it may be ahead
of the entries it has consumed. It is not refreshed while the answer waits for a
poll. Compare `position()` with your own model before combining the two.

`Rejected` refuses the whole batch with one `EngineQueryRejection`:

- from the lookup: `UnknownKind`, `UnknownUniqueKey`, `ReplyTooLarge` (above
  `MAX_ENGINE_QUERY_RECORD_BYTES` of records), or `EngineUnavailable`;
- from the node, before any lookup: `OwnerFatal`, `OwnerDraining`,
  `RecoveryPending` (initial replay is not finished), `ProjectorRebuilding`
  (this projector's latest-state rebuild, or the state at its offset, is not
  yet acknowledged), or
  `NotYetVisible` (no entry applied yet). `Unsupported`, `SnapshotInstalling`
  and `Busy` are the node's own checks, which an attached projector with a
  correct host does not meet.

`Disconnected` means the host dropped the query.

A host holds at most `MAX_ENGINE_QUERIES_IN_FLIGHT` (4) queries for its projector,
from the offer until the node answers. Dropping a pending handle frees one of the
scope's four handles, but its query still counts until it is answered; an offer
beyond the bound is `OwnerQueueFull`. A query waiting for an answer does not hold
back delivery: the node still answers it while this projector has not consumed
its delivered entries.

For latest-state initialization, and for the
[state at a continuous Projector's offset](#restore-current-state-at-your-offset),
the first source delivery is a `SnapshotReader`.
`info()` gives the exact frozen baseline and live-record count. `next_record()`
lends one record, returns `Progress` for a bounded scan quantum, or returns `End`
only after the real complete scan. Neither an error nor `Stop` is EOF. Borrowed
bytes must end before another read; the snapshot reader cannot move between threads.
After `End`, `finish()` releases the native snapshot reader and yields a `SnapshotToken`.
Install the complete in-memory model before `control.offer_snapshot_confirmation(&token)`;
Accepted permits ordered delivery from S+1. No offset file or database is read
or written by this path. Dropping an unfinished snapshot reader cannot grant readiness;
an explicit model/read/service failure retains precedence over abandonment.

## Restore current state at your offset

On a restart from its saved offset P, a continuous-history Projector normally
receives the entries after the engine's checkpoint, and drops those up to P.
It must therefore already hold every current record at P, typically as a copy
in its own store. A Projector that keeps only what it derives from history,
such as candles, rolling windows or an event log, can instead ask for the
engine's state at P once per restart, and keep no record copy.

**Opt in.** Set `ProjectorModule::USES_CONTINUOUS_STATE`. The exporter then
requires `CONTINUOUS_STATE_CAPABILITY`, so only a host that offers it loads
the package; an older host refuses it at load, before configure. This pins
only the learner that hosts the Projector to such a host, never the voters.

**Ask in `start_request`.**

- With no saved offset, return `StartRequest::Continuous { offset: None }`.
  The Projector starts from the first entry and builds its records from the
  entries, like any continuous-history Projector.
- With a saved offset P, return `StartRequest::ContinuousWithState { offset: P }`.
  The start instruction is then `StartInstruction::ContinuousState { target: P }`.

The SDK binds the start to this request. A start instruction that does not
answer it, such as entries for a state request or the state at another
index, refuses the start with `BindingMismatch` before `run`.

**Read the state, then confirm it.**

- The first delivery is a `Delivery::Snapshot`. Compare its `info().position`
  with your saved offset, at least its term and index, and also
  `position.frontier` if you keep the applied tx seq and chain hash. Stop on
  any difference.
- Read with `next_record()` until `End`, as for a latest-state rebuild, and
  install every record in your model.
- `finish()` then yields a `SnapshotToken`. Offer it with
  `control.offer_snapshot_confirmation`, and retain it in a
  `PendingSnapshotConfirmation` through queue pressure and lost replies.

Until the host accepts the confirmation, the Projector is not serving:

- `report_durable_offset` is rejected with `RebuildNotComplete`;
- engine queries refuse with `RecoveryPending` or `ProjectorRebuilding`;
- no engine checkpoint is selected on this learner.

A stop, an abandoned reader, a failed read or a wrong token confirms
nothing, and the next start asks again from the same P.

Confirmation is idempotent. For the rest of the attachment, offering the
token for the confirmed state again returns Accepted and changes nothing.
This holds after later offsets were accepted, and when no entry has followed
P. A token from another attachment or history mode is rejected.

**Entries follow from P + 1.** No entry at or below P arrives; treat one as an
error. Report durable offsets for the entries after P as any
continuous-history Projector does.

**Persist at P without a report.** After the confirmation you may write your
own store at P, for example to rewrite an older store format, or to save work
that completed with no new entry. Report no offset for it: the durable offset
is already P, and the first entry token arrives with P + 1.

**The read holds up the learner.** A restart has two phases before the
confirmation:

1. Replaying: the engine applies the entries from its checkpoint up to P,
   with no Projector output.
2. Reading: apply stops at P while the Projector reads the state. It resumes
   at P + 1 after the confirmation.

While the learner is still replaying to the commit it knew when it opened,
it handles no leader message in either phase. This is the case whenever P is
below that commit. A slow read then delays this learner's replication as
well, and under the default WAL cleanup the voters keep the history it has
not matched. Read the state promptly, without waiting on external I/O for
each record. Operators see the phase, the records read and the time in each
phase with `sv-admin query-observations --group projector`, and also with
`query-wal-retention` once the replay to that commit is finished.

## Export a configured continuous-history worker

Implement `ProjectorModule` to check configuration, `ConfiguredProjector` to
prepare application resources, and `PreparedProjector` to report the actual
recovery offset and consume Raft entries in `run`. Export the module with
`statevec_projector_api::export_projector_plugin!`. The generated release table
owns configure/prepare/start, failure observation, explicit stop, actual worker
and scoped-service joins, and explicit destruction. A failed thread spawn leaves
the prepared value with its caller; a successful spawn transfers it once.

The table also declares the package's name and revision, which a running
learner reports in its `projector` observation's `package` row. By default
they are your crate's Cargo `name` and `version`. Give either explicitly, for
example to add the source revision:

```rust,ignore
statevec_projector_api::export_projector_plugin!(Module, revision = "0.1.0+bf8eda8");
statevec_projector_api::export_projector_plugin!(Module, name = "market-data", revision = "0.1.0+bf8eda8");
```

A name is at most 128 bytes and a revision at most 4096, with no NUL; a longer
label fails the build. The labels are for operators: the artifact digest still
identifies the package.

A package built with this SDK loads only on a host of `1.0.0-rc.2` or later,
and that host refuses a package built before it: rebuild the Projector when
you upgrade its learner, and change both in one restart.

The [projector_delivery example](../../demo/projector-examples/examples/projector_delivery.rs)
exports such a module as a cdylib using only public
SDK crates, alongside a low-level transport conformance probe. Its temporary JSON
report proves loaded delivery; it is not a durable business database or an offset
store. The configured example never offers a checkpoint and reports no recovery
offset; only the separate transport probe sends a synthetic fixture acknowledgement.
Your application must persist effects and the complete offset at its own durability
boundary before offering a checkpoint, and load that offset on restart. The
node starts the configured Projector on its learner and waits for its worker
to exit during shutdown.

## Log from a Projector

Log with the standard `log` macros. The SDK re-exports the crate, so a
Projector needs no dependency of its own:

```rust,ignore
use statevec_projector_api::log;

log::warn!("sink write failed at offset {offset}, attempt {attempt}");
log::debug!("upsert account {id}");
```

Lines from `configure`, `prepare`, `run`, your own threads and your
dependencies reach the learner's Projector log, `projector.log` in the
node's `projector_log.dir`, with the package's declared name. The node's
`projector_log.level` decides what is written; a record above it is never
formatted, even if your code raises `log::set_max_level`. A message is cut
at 4 KiB. Keep per-entry lines at `debug`: at `info` they fill the log at
the learner's apply rate and rotate rarer warnings away.

- **No logger of your own.** The SDK installs the Projector's logger before
  any of your code runs. Do not install another: its `set_logger` fails and
  has no effect. A call that panics on that failure, such as
  `env_logger::init()`, fails `configure` and stops the node.
- **Delivered again, logged again.** A line is written each time its code
  runs. A learner that restarts delivers again from your durable offset, so
  the lines for entries after it appear twice. Your durable offset, not the
  log, says what was applied.
- **Lossy.** Lines are queued without waiting; a full queue drops them and
  counts the loss. Never make a decision from the log.

## When the sink fails

An error returned from `run`, or a return before a stop was requested, stops
the learner's node. While a
continuous-history learner is stopped, every voter keeps the WAL the learner
has not replicated, so a long downstream outage ends with full voter disks.

Retry a transient sink error inside `run`, with a bounded backoff, and keep
checking `ProjectorStop::is_stopping` between attempts so that an explicit
stop still joins. Return an error only for one that cannot clear, such as a
corrupt store or a model that no longer matches the entries.

While the Projector retries, the learner keeps replicating and the voters
keep cleaning their WAL. The learner applies nothing new, captures no
checkpoint and keeps its own WAL, which grows with the lag. Its applied
index stops, so Commit / apply stall can name its apply frontier, and a
requested checkpoint raises Checkpoint blocked, each against its own window.
Projector lag compares the learner's applied index with the Projector's
durable index, which stop together, so it need not fire. Watch the
learner's WAL free space. Size the learner's WAL filesystem for the longest
sink outage the deployment tolerates, and tell the operator that budget:
the cluster's WAL cleanup guide sizes the voters for a stopped learner.

## Persist an offset in a file

On Unix, `FileOffsetStore::initialize(directory)` explicitly creates one directory
under an existing parent and syncs both. `FileOffsetStore::open(path, cluster_id,
projector_id)` opens that directory, acquires a nonblocking exclusive writer lock
on the stable `<filename>.lock` sidecar, and validates any existing offset. Before
returning an existing selection, it syncs that same file and its opened directory;
either failure refuses open, releases writer ownership and preserves the bytes.
This confirmation must precede handing an offset to native recovery: native may
accept the restored prefix without waiting for a new entry or report. Leave
the lock file in place. Its lifetime is independent of atomic offset replacement.
The helper refuses competing writers, symlinks/non-regular selected files,
corruption and namespace mismatch; only positive absence returns `None`.

`load()` reads the selected file. `persist_offset(&offset)` writes the
release-1 envelope, syncs the file, atomically replaces it and syncs the
directory before success. Exact duplicate saves are idempotent; a backwards
index or conflicting term at the same index refuses. A failed save requires
closing/reopening and inspecting the actual selection; it may contain the old
or new offset. Successful reopen re-establishes file/directory durability, not
business effects or atomicity across stores. No file/host operation runs implicitly
from Drop.

The envelope starts with ASCII `SVPJOFFS` and a little-endian `u32` body
length. The body contains the 32-byte cluster identity, a one-byte length
and the UTF-8 Projector ID (1 to 128 bytes), then the Raft term and index as
little-endian `u64` values. A 32-byte SHA-256 digest of the header and body
ends the file. A complete older magic such as `SVPOFF02` returns
`OffsetFileError::InvalidMagic` with the observed bytes. Keep the original
offset file until the application has migrated its durable effects and offset
together. Applications that store the four fields directly in a database use
their existing database representation.

An abrupt process exit before replacement can leave `.sv-offset-<pid>-<n>`
temporaries. They are never selected or adopted on reopen. The helper removes
its own unselected temporary on ordinary failure, but does not scan/delete
orphans: another offset writer may share the directory. Operators may remove
confirmed leftovers only while all writers using that directory are stopped;
leave selected offset files and stable `.lock` sidecars intact.

Persist business effects first, then call `persist_offset`, then submit the real
entry's `declare_durable()` value with `report_durable_offset`. Reporting only queues
host validation and requires its reply; it does not write your offset. DB users
may store the four fields directly in the transaction containing their effects.
The file helper stores no business model and makes no cross-store atomicity claim.

## Install and admit a Projector learner

Use the bundle's `examples/profiles/projector-learner/learner.json` and the
[Linux installation guide](linux-installation.md). Build the Projector
`cdylib` for the learner's GNU/Linux target with the matching SDK. Install
the `.so` at its configured path, readable by the service account, and give
that account write access to the Projector's own database or offset directory.
Projectors are attached by file and digest. The `sv-package pack` and
`verify` commands apply to Core packages.

Set `projector_plugin` in the learner's Node JSON. Keep `id` and
`projector_id` stable for the same attachment. Fill in the absolute `path`
and `config_path`, the native `target`, and `sha256` as `0x` followed by
the 64 digits from `sha256sum` on the installed library. Use
`recovery_mode: "continuous-history"` for the history example and leave
`engine_query` false unless the plugin needs that interface. Give the learner
its own routes and roots. Provision and bind the cluster's required Core
packages in its Core store. Omit `initial_voters` and `stream_count` from a
joining learner's configuration. The exported genesis supplies both.

1. Install the complete routes including the new learner and verify the
   loaded version on every running member. Set `VOTER_JSON` to an existing
   voter's configuration and `GENESIS_RECORD` to a new file. Export on
   that voter, with read access to its existing roots. Copy the resulting
   file unchanged to the learner.

   ```sh
   (set -C; sv-node export-genesis "$VOTER_JSON" > "$GENESIS_RECORD")
   ```

   RC2's usage message omits `export-genesis` and `sv-node --help` exits
   2 with an invocation failure. Run the command as shown.
2. On the learner, set `GENESIS_RECORD` to the copied file and
   `LEARNER_JSON` to its configured template. Inspect with that genesis
   record, then start in a supervised session.

   ```sh
   sv-node inspect --deployment --genesis-record "$GENESIS_RECORD" "$LEARNER_JSON"
   sv-node fresh --deployment --genesis-record "$GENESIS_RECORD" "$LEARNER_JSON"
   ```

   Without `--genesis-record`, `inspect` on the learner template fails
   with `InitialVotersRequired`. Plain `fresh --deployment` is likewise
   refused for a joining learner because it attempts to create a history.
   Read the join request ID from the fresh output, `query-self-description`,
   or `sv-node inspect --root "$LEARNER_JSON"` after the root is created.
3. For a fresh continuous-history learner, stage its endpoint and run
   [check-projector-join](administration.md#check-a-fresh-projector-before-admission)
   from the leader. This verifies the required history and cleanup
   prerequisites. After a pass, run the same-bundle Admin on the leader:

   ```sh
   sv-admin --admin-addr "$LEADER" add-member --peer-id "$LEARNER_ID" \
     --cluster-identity "$CLUSTER_HEX" --expected-peer "$LEADER_ID" \
     --target-admin "$LEARNER_ADMIN" --expected-join-request-id "$JOIN_ID" --intent "$JOIN_INTENT"
   ```

4. Keep that original intent for reconciliation. Confirm the learner in
   `query-membership` and check the `projector` observations for startup and
   durable progress. Use `existing` for subsequent starts on the same roots.

## Rebuild a shadow Projector

Use a separate learner, attachment and empty Projector store to rebuild a
continuous-history read model beside the serving deployment.

1. Choose a comparison watermark in the current history. Keep the complete
   prefix from index 1 available on the voters. Use the endpoint and cleanup
   precautions under [fresh Projector admission](administration.md#check-a-fresh-projector-before-admission).
   If the prefix is gone, use the
   [upstream replay procedure](linux-installation.md#rebuild-a-shadow-cluster-from-an-upstream-log)
   for an independent history.
2. Prepare a decoder compatible with every schema in that prefix. The Bank
   rehearsal used an Exact binding. Install and admit a fresh learner using
   the procedure above. Start from an empty store and observe that it begins
   at index 1.
3. At the watermark, wait for the learner's durable offset to cover the
   intended applied index. Compare the rebuilt records and ordered events
   with the independently expected values at the same frontier. For a small
   known key set, inspect the members with `query-records` and confirm
   their reported frontiers before comparing the rows.
4. Keep readers on the existing read model until the shadow model passes
   comparison. Keep the old model and its offset available during the switch.

## Durable history reference consumer

Build the [history example](../../demo/projector-examples/examples/projector_history.rs)
with `cargo build -p statevec-projector-examples --example projector_history`.
Its decoder uses the [installed Bank schema](../../crates/statevec/examples/core_bank/schema.rs)
with 128-byte Account slots, command kind 1 for Deposit and kind 2 for Transfer.
An Account has 104 data bytes after the 24-byte engine header.
Use this Core with the [single-stream writer](cluster-client.md#run-the-bank-writer).
Build the reference example from the full SDK tree. For a standalone
`cdylib`, copy `projector_history.rs` and its `projector_history/` directory.
Copy the matching Bank `schema.rs` beside `plugin.rs` and change its
`#[path]` include to `"schema.rs"`. Add `statevec` and
`statevec-projector-api` from the matching SDK, `serde` with `derive`,
`serde_json`, `sha2`, `libc`, and `rusqlite` with `bundled` (0.41.1 in
RC2). If keeping the reference tests, add `test-case` and `tempfile` as
development dependencies. Follow the
[application lockfile procedure](statevec-business-development/references/integration-and-testing.md#dependencies).

Its configuration object accepts `database_path` and optional `offset_path` and
`status_path`, with relative paths resolved against the configuration directory.
With no offset_path it commits events, current record images and the four
ConsumeOffset fields in one SQLite transaction (`WAL`, `synchronous=FULL`). With
an offset_path it commits idempotent DB effects first, then calls the default
file store. One stable DB writer lock covers the attachment; the application
owns its table/key organization. Inspect parses paths but opens no DB/store.

Recovery loads the actual selected offset; replay verifies exact previously
stored entries without repeating effects. New Update/Delete images check the
existing model against `before`. Whole-entry saves include empty barriers.
The consumer reports only after commit/save, retains the exact publication
through queue pressure/lost replies, and polls control/status during finite
idle waits. Optional status_path is an observation stream of `ready <host-prefix>
<model-prefix>`; it has no authority over either prefix. A DB commit without an
offset-file save can leave the model ahead; it becomes ready only after native
replay catches up and confirms that model prefix. All u64 coordinates use
eight-byte big-endian DB blobs to avoid SQLite's signed-integer limitation.

This example defines one local business schema, not a generic distributed DB
lease, fencing or exactly-once protocol. Use a stopped, consistent business
backup and an offset that retained native history can still validate.
Custom DB/Redis recovery must establish its backend's durability before returning
an offset, not just read a visible value after an ambiguous I/O error. SQLite WAL
recovery and sync-error/crash combinations belong to the application's SQLite
storage contract; the file helper's sync tests do not qualify those combinations.

## Durable history from the state at its offset

The [history state example](../../demo/projector-examples/examples/projector_history_state.rs)
is the same consumer with the state option. Build it with
`cargo build -p statevec-projector-examples --example projector_history_state`.
It sets `ProjectorModule::USES_CONTINUOUS_STATE`, so only a host that offers
`CONTINUOUS_STATE_CAPABILITY` loads it; an older host refuses it at load,
before configure. Its configuration object is the same.

Its store keeps no record images: it has no `records` table, the current
records live in memory, and each kept entry is the SHA-256 digest of its body,
which still tells an exact replay from a different entry. The events stay as
the history consumer writes them. An empty store asks for `Continuous { offset: None }`
and builds the records from the first entry. A store with a saved offset P asks
for `ContinuousWithState { offset: P }`. The host replays the engine to P
without delivering those entries, then lends the state at P. The consumer
checks the state's term and index against P, installs every record and
confirms the state, retaining the token through queue pressure and lost
replies. Entries then follow from P + 1; an entry at or below P stops it.
Update and Delete images still check `before`, now against the installed
records. A store that also holds the applied tx seq and chain hash of P
compares those too.

Opening a history example store drops its `records` table, replaces each kept
body with its digest and marks the store as namespace version 2, in one
transaction. The saved offset must name a kept entry first: otherwise the open
refuses with code 1006 and changes nothing, so the history example still opens
the store. After the change the history example refuses that store, so the
change is one way. SQLite reuses the pages it frees; until then they may still
hold the old bytes, and a `VACUUM` of the stopped store removes them.

## Latest-state reference consumer

Build the [latest-state example](../../demo/projector-examples/examples/projector_latest.rs)
with `cargo build -p statevec-projector-examples --example projector_latest`.
Its strict configuration object is `{"report_path":"updates.jsonl"}`. Relative
paths resolve against the configuration directory. This latest-only consumer
starts with an empty private model on every invocation, enumerates the actual
state source through EOF, emits a complete `reset`, then confirms the source's
rebuild token. Only after confirmation does it consume and emit ordered `delta`
rows, checking each Update/Delete against the model's `before` image. Record
IDs, revisions and Raft indices are decimal strings to preserve all u64 values.

The append-only report is subscriber output, never a recovery store: it is
never read, has no offset/manifest, and is not fsynced as durability evidence.
Each invocation emits a newline separator before its new reset, without reading
old output. Output readers ignore empty lines, discard any prior partial row and
resynchronize at reset, replacing the previous model. `ready` marks confirmation of the reset's native baseline,
not persistence. There is no continuous-history fallback or cache selection.
For WebSocket use, replace the report writer with your subscription transport
and encode schema-specific field deltas from before/after. Client reset, delivery
and reconnect semantics remain the application's responsibility; this example
does not implement a network protocol or promise exactly-once delivery.

The official Node selects this path with
`"recovery_mode":"latest-state-only"`. Its inspect command checks the selected
mode's capability without opening the report or preparing a model. The learner,
`operator_cleanup` WAL retention and enabled checkpoint-policy requirements still apply.
Continuous-history export and explicit Unix file offset storage remain separate
paths. Build host and SDK from the paired revisions.

This SDK contains no projector database, network
subscription protocol, or Raft implementation. Local substitutes may implement
the interfaces for business tests; they cannot manufacture the production
runtime's token or publication types.

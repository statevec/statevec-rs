# Cluster client

Use `statevec-ingress-client` to submit batches and read current records.
The [Bank writer](#run-the-bank-writer) is a runnable example that submits
a deposit and recovers it after a restart.

Pin all StateVec dependencies to the SDK tag for the Node release you deploy.
For RC2, use the [matching public SDK source](README.md#obtain-and-verify-the-sdk).

```toml
[dependencies]
statevec-ingress-client = { git = "https://github.com/statevec/statevec-rs.git", tag = "v1.0.0-rc.2" }
```

For staged inputs, use paths into the separately verified SDK. If your
application defines a schema with SDK macros, depend on `statevec` from the
same SDK. Follow the [lockfile procedure](statevec-business-development/references/integration-and-testing.md#dependencies)
for an external application. RC2 writers adopt `StreamCursor` and use fresh
RC2 deployments when coming from RC1.

In rc.2, applications that assembled a foreground TCP worker can use
`BatchBackground::open` or `ReadBackground::open`. They run the connection
and deliver events through `wait_event_until`. For a custom transport, the
foreground owners and their driver interfaces live in `statevec_ingress_client::manual`.

## Prepare and submit

1. Give one writer exclusive use of a stream and
   [start it](#start-a-writer) with its `StreamCursor`. Create a
   writer with `BatchBackground::open(settings)`. Give
   `BatchClientSettings::new` a
   `DeploymentIdentity::new(cluster_identity, genesis_identity, execution_lineage)`,
   a fresh session incarnation, the cursor and configured voter endpoints.
   Use the deployment's command, frame and outcome limits and pass its Raft
   tick to `BatchRetryConfig::for_raft_tick`. A leader accepts new batches up to
   its `leader_batch_max_commands` limit (default and maximum 1,024). If voters
   have different limits, size new batches for the smallest one so that they
   also fit after a leader change.
2. Build each command with your application's schema. Encode it with
   `statevec_ingress_client::encode_runtime_binary_command_payload` and pass
   the ordered payloads and first input to `ClientStreamBatch::try_new`.
   One batch occupies consecutive sequences on one stream. Before writing the
   journal, call `statevec_ingress_client::check_batch_size(&batch, maximum_commands, maximum_frame_bytes)`
   with the writer's limits. It checks the complete request size offline. Save the
   [original batch and deployment identities](#recover-a-saved-batch-after-a-writer-restart)
   before the first send.
3. Call `writer.submit_until(batch, deadline)`. It waits for connection
   readiness until the absolute `Instant` and returns the complete batch on local
   refusal. `AdmissionDeadlineExpired` means the writer accepted nothing. The
   application still owns the original and can offer it again. Consume progress
   and the terminal with `writer.wait_event_until(deadline)` or async
   `writer.next_event().await`. If the wait expires, the writer still owns its
   admitted batch. Each writer holds one batch at a time.

### Start a writer

A `StreamCursor` binds a writer to its genesis and stream. It carries the next
sequence and a progress floor, the highest applied Raft index the writer has
observed for that stream. The SDK never stores it. Save it
in the writer's journal. After consuming each `Applied` or
`ExactAppliedResultUnavailable` terminal, replace the pending original with
`client.cursor()` and the applied batch in one durable write. The stream
cursor tracks execution. Your application decides separately when the
batch's business result lets it release the next input.

A writer starts in exactly one of two ways:

- **Start a new stream** on a number allocated exclusively to this writer.
  Call `try_start_stream(stream_id, timeout_millis)`. A member observing next
  sequence 1 returns `StreamStarted`. Persist its cursor before sending.
  `StreamInUse` carries the observed next sequence and the applied index.
  A lagging member can still see sequence 1. The deployment owns allocation.
  Stream 0 is the operator's: the SDK refuses it with `InvalidStream`
  before sending, here, in `try_read_recovery_position` and in
  `StreamCursor::restore`. The last stream, `stream_count - 1`, belongs to
  the scheduler. The SDK cannot tell it from a business stream, so the
  member answers `StreamStatusRefused` with `Unauthorized`, for a start and
  for a recovery position read alike.
- **Resume** from the journal with `StreamCursor::restore(genesis_identity,
  stream_id, next_sequence, floor)`. A missing or
  unreadable journal is a [journal recovery](#if-the-writer-journal-is-lost)
  problem. Never open the stream again to replace it.

Submit and Reconcile use client ingress for business streams and the admin
operator endpoint for the operator stream. The SDK builds no operator-stream
batch; those go through `sv-admin operator-stream`
([administration](administration.md)). Sending either operation to the
wrong endpoint returns `Unauthorized`, including when the batch has already
applied. A refusal describes that attempt. To resolve an earlier submission,
reconcile the journaled original through its stream's endpoint.

A member below a writer's applied floor gives a retryable unavailable reply
to stream status, Submit and Reconcile. The SDK tries another voter within
the request deadline. The fixed IDs run from 0 through `stream_count - 1`.
Business writers use 1 through `stream_count - 2`; the last ID belongs to
the cluster's due-task scheduler, and either endpoint answers `Unauthorized`
for it. A decodable number outside this history's range receives
`StreamOutOfRange`.
The wire accepts numbers up to 127.

Set the deployment retry policy with `with_retry`. The default interval is
100 ms (1–60,000 ms), and handover retries default to 5 ms, capped at four
Raft ticks. Without `with_retry`, the client assumes a 15 ms Raft tick.
`with_operation_millis` defaults to 5,000 ms (1–300,000 ms).
`with_lifetime_millis` defaults to 120,000 ms (2 ms–24 hours). A batch
lifetime must cover the operation and exceed the retry interval. Supply
1–32 endpoints and an unavailable-reply limit of 1–1,024: how many
consecutive replies without progress the client accepts from one voter
before it tries the next.

### Routing after a silent connection

The SDK retries a pending batch and looks for a new leader among the voter
addresses you supplied. Let it finish within the batch lifetime. If that
lifetime expires, recover the original batch at its original sequence.
Repeated connection failures also warrant checking the deployed SDK version,
frame limits and voter addresses. A node accepts at most 32 ingress
connections across all clients and closes any further one at once.

`BatchRetryConfig::routing_poll_millis` sets how long the SDK waits for a
silent reply before checking another voter. The default is 150 ms and the
supported range is 50–500 ms. Each pending batch gets at most four checks in
total. A reply on the batch's connection pauses the checks, and a later
request that gets no reply within the interval resumes them with the checks
left. After the fourth check, the batch waits for its reply or its
`operation_millis` deadline. A reply slower than the interval can spend a
check, and each check opens a connection, so set the interval above your
usual reply time. `route_discovery()` reports how often the client looked
and found a successor. After membership changes, follow the
[endpoint handoff](#move-the-writer-to-a-replacement-voter).

## Outcomes and recovery

`IngressAdmitted` reports receipt. `CommittedAwaitingApply` confirms
commitment. Save the entry binding when you see the commit or the applied
result. Once a batch is applied, its stream cursor moves on. Advance the
upstream position only after recording the business result.

| Terminal result | What the writer should do |
| --- | --- |
| `Applied` | Inspect every `MemberResult`. An `Outcome` carries the runtime's `system_code`, the Core's `business_code` and the returned events. Reconcile any `Unavailable` member before acknowledging it upstream. |
| `ExactAppliedResultUnavailable` | The batch was applied. Keep its binding and original input, then [reconcile the missing business result](#resolve-a-deposit-whose-exact-result-is-unavailable). |
| `NotAdmitted` | The SDK established that the batch was not admitted. Use the returned original and cause to decide how to proceed. |
| `OutcomeUnknown` | Execution is still possible. Keep the returned original and any known commit binding, then recover at the same sequence. |

You can split an oversized batch once the SDK returns `NotAdmitted` with
`TooLarge`. This requires a definite refusal of the batch in this session:
every send before it was answered with an explicit `NotReady` or `Busy`
refusal, which the node gives only to an attempt it did not admit. After a
lost or unanswered reply, or an import, an earlier send may have succeeded.
Keep the original batch and sequence until you know the outcome.

For example, the installed Bank returns `(system_code, business_code) = (0, 4)`
when a deposit exceeds its balance limit. The rejection consumes the sequence,
leaves the balance unchanged and emits no events.

A disconnect, timeout or local stop can leave a write uncertain. If a
`Problem` reports a suspended submission such as `CoreNotPrepared`,
`CoreRuntimeFailure` or an `Unrecognized` refusal, retain the original and
any known commit binding. Check the reported condition before recovering
at the same sequence. The Bank writer prints the cause, stops its client
and records any known commitment from the returned terminal.

### Recover a saved batch after a writer restart

Before submitting, persist the writer's cursor, the exact encoded commands
in order, and the three identities supplied to `BatchClientSettings::new`. Save
any known commit binding with the same original. The batch itself carries
no deployment identity.

| Saved identity | What to compare |
| --- | --- |
| `cluster_identity` | The cluster derived from its name and configured `genesis_config_hash`. Each new history, including a rebuild, needs a newly generated hash; `sv-local init` generates one. |
| `genesis_identity` | The genesis record, including the initial voters and fixed stream count. |
| `execution_lineage` | The execution family and original engine genesis, including the initial Core. An InPlace upgrade preserves this value. |

1. Take exclusive ownership of the stream. Compare all three saved identities
   with the intended deployment. Obtain them from a known member with
   [`sv-admin query-selected-checkpoint`](administration.md#compare-cmdonly-replicas).
   If any is missing or differs, keep the original and cursor and stop before
   contacting ingress. A rebuilt cluster can have the same stream numbers.
2. Restore the cursor in the session settings and decode the saved
   `WriterJournal`. Call `BatchBackground::recover(settings, saved_deployment,
   &journal, committed, deadline)`. It checks all three identities before
   connecting, validates the cursor and admits the original under one owner
   lock. Its next sequence must equal the journal's, and its applied index
   must cover the journal floor. Pass the saved binding or `None` when
   commitment is unknown. The first business request queries the original
   first. With no saved commitment, a correlated `RetryableNext` lets the
   client submit those same bytes. A smaller send limit still
   allows recovery up to the release ceiling of 2048 commands. Configure frame
   capacity for the original batch and its largest possible reply. On an open
   session, `resume_journal` checks the saved deployment before waiting for a
   connection. `InvalidIdentity` requires checking the saved deployment.
   `AdmissionDeadlineExpired` leaves the journal available for another local attempt.
3. Resume driving the client. On an applied terminal, save the advanced
   cursor with the applied batch, then record its business result upstream.

#### Run the Bank writer

The [single-stream writer](../../crates/statevec-ingress-client/examples/bank_writer.rs)
uses the [installed Bank Core](../../crates/statevec/examples/core_bank/schema.rs)
and fixes its stream to 9. Set `SDK` to the verified SDK root and choose an
absolute target directory for the example. Build it as an SDK workspace
example. For an external binary, bring over its main source and its
`bank_writer/` directory if keeping the tests. The example uses
`statevec-ingress-client`, `serde` with `derive`, `serde_json` and `tempfile`.
Use the Bank schema's generated `Deposit` payload builder in an application.
The example's raw bytes demonstrate only the installed Bank's fixed
little-endian account and amount payload.

```sh
cargo +1.92.0 build --manifest-path "$SDK/Cargo.toml" --locked --release \
  --target-dir "$WRITER_TARGET_DIR" -p statevec-ingress-client --example bank_writer
writer="$WRITER_TARGET_DIR/release/examples/bank_writer"
```

Prepare a deployment file independently of the writer journal. Use the
`sv-admin` from the node's release bundle. The example below uses the
bundle's default single-voter setup and `jq` to read Admin JSON. For an installed three-voter cluster,
set `admin_addr` to a known member's admin address. In
`endpoints`, list each voter's ID and **client** address, for example
`[[1,"192.0.2.11:19120"],[2,"192.0.2.12:19120"],[3,"192.0.2.13:19120"]]`.
Set `raft_tick_ms` to the deployment's configured tick.

```sh
admin_addr=127.0.0.1:24103
endpoints='[[1,"127.0.0.1:24100"]]'
raft_tick_ms=15

sv-admin --admin-addr "$admin_addr" \
  query-selected-checkpoint > member.json
jq -e --argjson endpoints "$endpoints" --argjson tick "$raft_tick_ms" \
  'select(.category == "selected_checkpoint" and .checkpoint.cluster_identity
     and .checkpoint.genesis_identity and .checkpoint.execution_lineage) |
   {identity: (.checkpoint | {cluster_identity,genesis_identity,execution_lineage}),
    endpoints: $endpoints, raft_tick_ms: $tick, max_outcome_bytes: 256}' \
  member.json > deployment.json
"$writer" init deployment.json writer-state
"$writer" submit deployment.json writer-state 1 7 10
```

To read the credited account on a voter as part of this example, use
`submit-and-read` in place of `submit` for that sequence. Enable voter reads
in the deployment. The writer saves the applied deposit, its result when
available, and the advanced cursor before sending the account read. It prints
the read transaction sequence and the account record bytes. If the read fails
or the process stops while waiting, `recover` presents the saved result for
acknowledgement. A deposit whose exact result was already unavailable follows
the [reconciliation procedure](#resolve-a-deposit-whose-exact-result-is-unavailable).

`stream_count` is sealed in genesis and defaults to 64. Stream 0 belongs to
the operator, stream `stream_count - 1` to the scheduler, and streams 1
through `stream_count - 2` to business writers. `query-streams` shows current
positions without identifying the scheduler role. Confirm that stream 9 is
in the business range and assigned exclusively to this example. If using a
different stream, update the example's `STREAM_ID` before building and start
with a new journal for that stream.

`init` opens the example's stream on a voter and creates the journal with the returned
cursor. It refuses a stream that is already live and then creates no journal.
Run it once per allocated stream; later commands resume from the journal.

This deposits 10 into account 7 at upstream sequence 1. Once the deposit is
applied, the writer atomically replaces the pending original. The cursor
moves past sequence 1, with the batch's Raft index as its floor. The applied
deposit and its exact result stay in the journal for the upstream. The
writer then prints the result and waits on standard input. Enter `ack 1`
after the upstream consumer accepts the result. Until then `submit` refuses
the next sequence. To practice writer recovery, stop the writer after it
prints the applied result and before entering `ack 1`. Then resume from
that journal.

```sh
"$writer" recover deployment.json writer-state
# After inspecting the saved result, enter: ack 1
"$writer" submit deployment.json writer-state 2 8 20
# After inspecting the result, enter: ack 2
```

For an applied deposit, `recover` prints the saved result without
contacting the cluster. For a pending deposit, its first request is
`Reconcile` with the saved original, even when the journal contains no
commit binding. Only a matching `RetryableNext` lets the writer send that
original again, and only when it has no saved binding. If the serving
node has restarted or the original reply is no longer available, the writer
prints `needs_reconciliation`. Use the
[reconciliation procedure](#resolve-a-deposit-whose-exact-result-is-unavailable)
before submitting the next sequence. Keep the journal across writer restarts.
A second process on the same filesystem
must obtain the journal lock. Fence the old writer separately when moving
hosts. A different deployment identity stops recovery before a connection
opens.

#### Move the writer to a replacement voter

After the operators confirm the new membership, stop the old writer and
wait for it to release the journal lock. Check the three deployment
identities, replace the retired voter's ID and ingress address in
`deployment.json`, and install the updated file atomically.

Start a fresh client and driver with that file. Run `recover` for any
pending or applied deposit and settle its result before submitting the next
upstream position. With no deposit in the journal, continue at the cursor's
next sequence.

#### Resolve a deposit whose exact result is unavailable

`ExactAppliedResultUnavailable` or an applied `MemberResult::Unavailable`
proves that the deposit was processed. Its business outcome could have
been a rejection. The writer moves its cursor past the deposit and keeps
the deposit with its applied binding in the same journal update. It then
prints a JSON object named `needs_reconciliation` and exits with status 1.
Capture that object again with the same journal.

```sh
"$writer" recover deployment.json writer-state > pending-result.json
```

Find the original business decision in the upstream ledger, or use a
continuous Projector that recorded the result for this entry. For a
rejected deposit that emitted no events, look up the recorded result code.
Match the deployment, stream, sequence and entry to the original deposit.
A current balance alone cannot identify which deposit changed it. Persist
the acceptance or rejection upstream and obtain its durable receipt reference.
Leave the deposit unresolved if the evidence is insufficient.

```sh
jq --arg ref "$upstream_receipt" \
  '.needs_reconciliation | .upstream_receipt = $ref' \
  pending-result.json > receipt.json
"$writer" resolve deployment.json writer-state receipt.json
```

`resolve` checks the receipt against the saved applied binding. It
records the receipt reference and releases the next sequence in one local
journal update. Repeating the same receipt is safe.
This command opens no connection and submits no deposit. An uncertain
outcome or a commit awaiting apply still requires `recover`.

The writer reads only journals whose `cursor` holds a stream cursor
(`next_sequence` and `floor`) beside `pending` and `applied`.
The writer refuses earlier numeric cursors and development journals with a
generation field before connecting. Finish outstanding batches on the old history before moving to a fresh genesis.
Start each new journal on its allocated numeric stream.

#### If the writer journal is lost

Stop the old writer and retain the upstream business ledger. Read the applied
position with `try_read_recovery_position(stream_id, min_applied, timeout_millis)`.
The first read may use zero. Its `RecoveryPosition` carries the observed next
sequence and Raft index. Use it only to journal a fresh recovery marker. The
writer can resume business after persisting the exact marker's applied binding
and the following cursor. Reconcile the lost business result separately.

Read the stream position from ingress. Use `RecoveryMarker::generate` once
and persist `WriterJournal::marker_attempt` before sending the marker. Restart from
`WriterJournal::decode` and import the saved original with `resume`.
A conflict can come from an uncommitted suffix. Keep the same bytes if
the applied stream position has not moved. If it has moved, reconcile
the old attempt again at the new floor. Supply that proof to
`WriterJournal::displaced` and persist the returned attempt before sending
it. On exact application, persist the result of `WriterJournal::applied`
before releasing the business queue. A recovery marker advances the
transaction sequence and offset with empty business output.

The application owns durable storage. Keep the writer's business queue closed
until the new `Ready` is durably published. The SDK manages the in-memory session. The application releases its queue after its own storage sync completes.

Store the bytes from `WriterJournal::encode()` together with business metadata
in one atomic replacement. Flush the new file, rename it over the old one, and
sync the containing directory. On restart, bound the file read to one byte
above the deployment's journal size limit and reject excess bytes. Pass the
selected image, the total byte limit and the command limit to
`WriterJournal::decode_with_limits` before connecting. `Ready` accepts a new business batch, `PendingBatch` retains the
complete business original, and `PendingMarker` retains the exact marker and
its floor. `resume` reconciles both kinds of pending journal before its
first possible resubmission. The lower-level `try_import` can immediately
submit an ordinary reconstructed batch when its commitment is unknown.

On conflict, read the position again at or above the journaled floor. If the
sequence advanced, use `delivery_settings` with that position and reconcile
the **old** original. A matching terminal completes the recovery. Only
`MarkerDisplaced` evidence for that original and floor can move the same
marker to the new sequence through `displaced`. Persist the replacement
before its first send. `applied` produces the first Ready with the marker's
binding. An inconclusive observation keeps the original on disk.

## Direct reads

Direct reads are disabled by default (`"serve_client_reads": "off"`). Set
`follower_only` on a voter to use `ReadBackground` for occasional point
lookups while it follows; `always` also serves them while it leads. Each answer reflects that voter's applied state and
may lag the leader. Use a [Projector](projectors.md)
for sustained queries or a full read model. If that service is down, keep
its query traffic off voters so writes can continue.

- Pass the writer's deployment identities, the voter endpoints and the deployed frame
  limit to `ReadClientSettings::new`. Open the reader with `ReadBackground::open(settings)`
  and call `read_keys(keys, None, timeout_millis)`.
  The timeout is a relative lifetime in milliseconds for this read. Pass an
  absolute `Instant` to `wait_event_until` when waiting for its outcome.
- A `ReadQuery` holds up to 256 keys in request order, by `sys_id` or
  unique key. A unique key can occupy up to 1024 bytes. An answer carries
  up to 1 MiB of record bytes and one optional record per key.
  `typed_record::<R>` decodes a found record using the generated type.
- To read your own write, take `terminal.receipt()`, then call
  `reader.read_keys(keys, Some(&receipt), timeout_millis)` on a
  `ReadBackground::open(settings)` from the same deployment. The read covers
  the last business transaction even if the written batch's precise results
  have expired. The receipt borrows the available results. Both refused and
  uncertain writes return `None`. To keep the floor for later reads too,
  use `ReadSession::Floor` and `observe_write(receipt.applied_tx_seq())`.
- During catch-up or load, the SDK can try another configured voter within
  the read's deadline. `DeadlineExceeded` carries the last refusal, if any.
  For `ReadsDisabled`, check the voter configuration. For a size, key,
  deployment or protocol refusal, check the request and deployment before
  retrying. Resolve a pending write through the write client.

# Integration, Testing and Change Policy

## Dependencies

Application code depends on `statevec`. Local tests add `statevec-test`.
Pin every StateVec dependency to the GitHub tag that matches the host release.
For `1.0.0-rc.2`, use these entries in your application's `Cargo.toml`.

```toml
[dependencies]
statevec = { git = "https://github.com/statevec/statevec-rs.git", tag = "v1.0.0-rc.2" }

[dev-dependencies]
statevec-test = { git = "https://github.com/statevec/statevec-rs.git", tag = "v1.0.0-rc.2" }
```

For a staged candidate, use paths into its separately exported and
[verified SDK tree](../../README.md#obtain-and-verify-the-sdk). Set all SDK
paths to that same tree. Use the matching Node distribution for loaded tests.

An external application's manifest needs its own lockfile. When creating
one, seed the application's workspace root with the reviewed SDK `Cargo.lock`
and run Cargo once without `--locked` to resolve the application manifest.
Use `--offline` if both sets of dependencies are already cached.

```sh
cp "$SDK/Cargo.lock" "$APP/Cargo.lock"  # for a new workspace with no lockfile
cargo check --manifest-path "$APP/Cargo.toml" --offline
# Review the resulting $APP/Cargo.lock before accepting it.
cargo check --manifest-path "$APP/Cargo.toml" --locked --offline
```

Review any new packages and version or source changes against the SDK lock.
The app may need additional dependencies and Git-based StateVec entries.
Preserve the reviewed versions and sources of shared third-party packages
or review the resolution changes explicitly. Keep an existing application
lockfile and review its changes instead of overwriting it. Cache the resulting
graph with `cargo fetch --locked` before moving the application offline,
commit its lockfile, then use `--locked` in CI.

## Local execution

The local engine uses ordinary Rust collections. It supports typed access,
multiple unique keys, index-prefix counts and captured events. A transaction
sees its own writes; an error discards that transaction's records, key changes,
allocated ids and events.

Use `TestHost::transaction` to preserve your application's typed errors.
`TestHost::for_plugin` is a convenience wrapper for the public plugin callback;
that callback returns `RuntimePluginError`, so it does not preserve your
application error enum.

The following test uses the Bank example in `demo/bank/src/lib.rs`.

```rust
use bank::{Account, BankError, BankRuntime, Deposit, Withdraw, registry};
use statevec::{Command, CommandSchema, GeneratedCommandAccess};
use statevec_test::TestHost;

#[test]
fn withdrawal_is_refused_without_changing_state() {
    let runtime = BankRuntime;
    let mut engine = TestHost::new(registry());

    let deposit = Command::new(
        Deposit::KIND, 1, 0,
        Deposit::builder().set_account_id(42).set_amount(100).build().unwrap(),
    );
    engine.transaction(|tx| runtime.dispatch(tx, &deposit)).unwrap();
    let events_before = engine.events().to_vec();

    let withdrawal = Command::new(
        Withdraw::KIND, 2, 0,
        Withdraw::builder().set_account_id(42).set_amount(150).build().unwrap(),
    );
    let error = engine.transaction(|tx| runtime.dispatch(tx, &withdrawal)).unwrap_err();

    assert_eq!(error, BankError::InsufficientFunds);
    assert_eq!(error.rejection_code().unwrap().get(), 1);
    assert_eq!(engine.expect::<Account, _>(Account::unique_key(42), |r| r.total_credit()), 100);
    assert_eq!(engine.events(), events_before);
}
```

See the executable tests in `demo/bank/tests/local_runtime.rs`. From the SDK
checkout, run:

```sh
cargo nextest run --locked -p bank -p flight-booking -p statevec-test
```

### Due callbacks and scheduling

The test host has no scheduler and no `FireDue` entry. Test the callback's
business logic as ordinary transaction code: keep it in a function generic over
`TypedTxContext`, as `release_hold` in
[business-logic.md](business-logic.md#due-callbacks), and call it in
`TestHost::transaction_at` with the trigger time you want. Delete the row in
the same transaction first, as the engine does, and assert the records and
events afterwards. Candidate rules and refusal codes are tested the same way.

Test scheduling itself, the trigger order, pacing and recovery, on a local
cluster with `sv-local` and the exported Core. The `node` section of the
profile accepts `scheduler_min_interval_ms` and
`scheduler_max_backoff_ms`; `sv-admin query-scheduler` reports the head
and the frontier, and committed history shows each fired row once. The
loadable example `crates/statevec/examples/core_booking/` declares two
schedule tables and a callback.

### Calling transaction helpers

`statevec::prelude::*` imports both `TypedTxContext` and
`RuntimeHostContextExt`. `TestHost` implements both interfaces, so calling
`engine.create_typed(...)` directly with those imports is ambiguous. Shared
handlers bounded by `Tx: TypedTxContext` select the typed interface, as in the
Bank example above. For fixture setup on a concrete `TestHost`, name the trait:

```rust
use bank::{Account, registry};
use statevec::prelude::*;
use statevec_test::TestHost;

let mut engine = TestHost::new(registry());
engine.transaction(|tx| {
    TypedTxContext::create_typed::<Account, _>(tx, |record| {
        record.init_account_id(42).set_total_credit(100).set_total_debit(0);
    })
}).unwrap();
```

Use the same explicit-trait form for other overlapping helpers, such as
`update_typed_by_unique_key`. Prefer `TypedTxContext` for code shared with business
handlers; `RuntimeHostContextExt` provides the plugin-host helpers.

Cover success, each business refusal, missing and duplicate records, arithmetic
boundaries and malformed payloads. Assert the resulting records and events,
including preservation of the previous state when a command fails.

The local engine has no WAL, checkpoints, result-chain evidence, network or
Raft. Its allocation and performance differ from the production engine.
Production fail-stop, recovery and durability require platform tests.

## Commands and time

Use generated builders and handle their `Result`. Then construct a
`statevec::Command` with its kind, external sequence, client-provided reference
time and payload.

External command time is in microseconds. The host separately supplies the
transaction reference time in nanoseconds, read through `tx.ref_tx_time_ns()`.
In local tests, pass that input explicitly:

```rust
use statevec::prelude::*;
use statevec_test::TestHost;

let mut engine = TestHost::new(SchemaRegistry::with_records(Version::new(1, 0), &[]));
assert_eq!(engine.ref_tx_time_ns(), Err(ReferenceTimeUnavailable));
assert_eq!(engine.transaction_at(0, |tx| tx.ref_tx_time_ns()), Ok(0));
assert_eq!(engine.transaction_at(90, |tx| tx.ref_tx_time_ns()), Ok(90));
assert_eq!(engine.transaction_at(5, |tx| tx.ref_tx_time_ns()), Ok(5));
assert_eq!(engine.ref_tx_time_ns(), Err(ReferenceTimeUnavailable));
```

The executable context tests in `crates/statevec-test/tests/reference_time.rs`
also drive generated handlers and check rollback. `transaction_at(time_ns, f)`
retains your typed error. `PluginTestHost::run_at::<CommandType>(time_ns, payload)`
sets the same input while calling the bound plugin. Configure the independent
external time with `with_ref_ext_time_us(time_us)`.

Plain `transaction` and `run` provide no transaction time. This also applies to
an untimed transaction nested inside a timed one. A nested timed call uses its
own supplied value. Every call restores the outer value on success, error or
panic; it never leaves a time for the next call to inherit. The production
platform binds time into replicated input; business code must not read a local
clock.

The flight-booking command helper prints `kind:payload_hex` for inspecting
generated payloads. Submission to a production cluster uses the platform
client and its request format.

## Production integration

### Transaction position

`TypedTxContext::tx_seq()` exposes the executing transaction's replicated
position. It increases within one execution lineage, including deterministic
refusals, and replay reproduces it. Positions need not be dense and are not
globally unique across independent clusters.

`TestHost` assigns a position to each `transaction` or `transaction_at` call,
starting at 1; `set_next_tx_seq` changes the next fixture position between calls.
Rollback or panic preserves consumed positions. Nested calls restore the outer
position and time, and later calls do not reuse a nested call's position.
Outside a transaction the accessor returns `TxPositionUnavailable`.

Custom raw hosts may provide `tx_seq_raw`; its default reports unavailability.
Direct typed hosts use `tx_seq`. In a Core plugin, `PluginTx` supplies the
host's position.

### Runtime binding

Keep schema and handlers in the application library. Shared handlers accept
`TypedTxContext`; the production adapter supplies its transaction context,
error mapping and runtime binding.

Build a dynamic Core using the public plugin ABI. The platform owns
node assembly, execution profile construction, Raft, storage and
engine-worker lifecycle.

Implement `CoreModule`, `ConfiguredCore` and `CoreRuntime` from
`statevec_api::plugin`. Parse immutable configuration in `configure` and
report the schema and configured execution revision with `CoreMetadata`.
Export from the final `cdylib` with `statevec_api::export_core_plugin!` using
`panic = "unwind"`. See `crates/statevec/examples/core_bank.rs` and
`docs/user-guide/core-plugins.md` for the working example and package declaration.

Generate the declaration with `statevec_frame::core_declaration` using the
configured schema, execution revision and invariants flag. Build the Core for
the Node's target with `tools/sv-core-check/sv-core-build` from the matching
SDK. Run `sv-package pack` with the binary in the matching Linux bundle. On
the target architecture, `sv-package verify` loads the Core and checks its
configured version. Use a fresh local cluster to
exercise initialization, schema-invalid input, candidate-rule rollback and
the client-visible outcome when applicable. The public launcher instructions
are in the [Linux guide](../../linux-installation.md#run-a-local-trial).
Use CrossCheck for RC2 design-partner trials as described in the Core guide.

### Writer and read model

For network writes, use `statevec-ingress-client` and keep one writer per
stream. Save the exact batch and deployment identity before sending. If a
result is uncertain, recover the original at the same sequence. Inspect each
member's outcome before recording upstream progress. See
`docs/user-guide/cluster-client.md` for the Bank writer and recovery examples.

Use a Projector for a durable application read model. Commit its model
changes and offset together before acknowledging the offset to the host.
Export the decoder's own IDL and choose a recovery model and schema
compatibility policy. See `docs/user-guide/projectors.md`.

## Custom transaction contexts

- Implement `ref_tx_time_ns_raw(&self) -> Result<u64, ReferenceTimeUnavailable>`
  for `TxReadContext` and `RuntimeHostContext`.
- A direct `TypedTxContext` implementation must implement `ref_tx_time_ns` with
  the same return type. Existing blanket bridges forward to the raw method.
- Return the call's explicit input, or `Err(ReferenceTimeUnavailable)` if the
  context cannot supply it. The method has no default implementation.
- Use `PluginTestHost::with_ref_ext_time_us` for external time and
  `run_at`/`transaction_at` for transaction reference time.
- Direct `TypedTxContext` implementations also implement `resolve_typed_unique_key`,
  `update_typed` and `delete_typed` for record handles. Blanket raw-context
  implementations forward to the existing key and record operations.

The custom host example in `crates/statevec-api/tests/test_runtime_context.rs`
implements explicit unavailability.

## Schema and behavior changes

Schema kinds, field layouts, keys, enum discriminants and schema versions feed
the schema identity. A different business outcome, refusal code or event needs
a different execution revision even when the schema is unchanged.

The schema identity, configured execution revision and rule-dispatch flag
derive Core version V. Keep the old package available for history that was
written under its V. InPlace activation keeps the cluster's execution
lineage. When rebuilding with stricter SDK preflight, use a new revision
if the older Core could accept inputs the new check refuses.

InPlace keeps record sizes and retained row layouts. Added record fields must
fit checked-zero space and accept an all-zero value. A migration callback can
read retained source rows and emit events. Prepare and test the target
against representative existing data, including new index or unique-key
constraints. `RevertPrevious` reactivates the previous compatible Core over
the current data. Test whether the older logic accepts rows written by the
newer version. See the initialization and migration section in
`docs/user-guide/core-plugins.md`.

If a cluster has attached Projectors, check the actual source and target
schemas with their decoder policy. `Exact` requires matching identities.
`SchemaCompatibility::Additive` also requires preserving the existing
command and event definitions, keys, active fields and enum domains. Keep
payload versions for definitions retained by the new module, as in
`crates/statevec/examples/core_bank_additive.rs`. A field retirement can
pass Core InPlace validation and still stop an attached Additive Projector.
Handle unknown kinds and plan the read model's own compatibility or migration.
Follow `docs/user-guide/projectors.md` for offset recovery and rebuild.

// Copyright 2026 Jumpex Technology.
// SPDX-License-Identifier: Apache-2.0

//! Simplified in-memory execution engine for local business tests.
//!
//! Records, unique keys and emitted events live in ordinary Rust collections.
//! Business handlers can use the typed transaction traits directly, or run
//! through [`statevec_api::RuntimePlugin`]. Transactions restore their prior
//! state on errors and unwind. Production durability, replication, recovery
//! and scheduling are supplied by the platform runtime.
//!
//! TestHost behaviors that are not part of the public runtime contract:
//!
//! - system ids start at `1` and increment by `1`;
//! - [`TestHost::record_keys`] returns keys in sorted [`RecordKey`] order;
//! - events are returned in emission order with no transaction sequence frame;
//! - host storage errors panic in high-level test helpers, while a real runtime
//!   may surface host failures differently.
//!
//! Tests should assert on domain-level facts, such as record fields, event
//! payloads, and typed business rejections.

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use statevec_api::{
    BusinessInvariantReadContext, CanonicalIndexCount, InvariantReadContextExt, RecordKey, ReferenceTimeUnavailable,
    RuntimeCommandRef, RuntimeHostContext, RuntimeHostContextExt, RuntimeHostError, RuntimePlugin, RuntimePluginError,
    TxPositionUnavailable, TxReadContext, TxSysIdCreateContext, TxUniqueKeyContext, TxWriteContext,
};
use statevec_model::SchemaRegistry;
use statevec_model::command::GeneratedCommandAccess;
use statevec_model::event::GeneratedEventAccess;
use statevec_model::record::{GeneratedRecordAccess, RecordKind, SysId};

/// Event payload captured by [`TestHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestEvent {
    /// Stable event kind from the domain schema.
    pub event_kind: statevec_model::EventKind,
    /// Encoded event payload bytes.
    pub payload: Vec<u8>,
}

/// Typed borrowed view over one captured event payload.
#[derive(Debug, Clone, Copy)]
pub struct TypedEventView<'a, E> {
    payload: &'a [u8],
    _marker: PhantomData<E>,
}

impl<'a, E> TypedEventView<'a, E>
where
    E: GeneratedEventAccess,
{
    /// Returns the encoded event payload bytes.
    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Reads this event through its generated typed accessor.
    pub fn read<T>(&self, f: impl FnOnce(E::Access<'_>) -> T) -> T {
        f(E::wrap(self.payload))
    }
}

/// A [`TestHost`] with a plugin bound to it.
///
/// This is the ergonomic API for most business tests. It owns the plugin,
/// assigns `ext_seq` automatically, and lets commands be run by command type so
/// tests do not repeat `KIND` values by hand.
#[derive(Debug, Clone)]
pub struct PluginTestHost<P> {
    inner: TestHost,
    plugin: P,
    next_ext_seq: u64,
    ref_ext_time_us: u64,
}

impl<P> PluginTestHost<P>
where
    P: RuntimePlugin,
{
    /// Sets the reference external time used by subsequent [`run`](Self::run)
    /// calls.
    pub fn with_ref_ext_time_us(mut self, ref_ext_time_us: u64) -> Self {
        self.ref_ext_time_us = ref_ext_time_us;
        self
    }

    /// Sets the next source sequence used by subsequent [`run`](Self::run)
    /// calls.
    pub fn with_starting_ext_seq(mut self, ext_seq: u64) -> Self {
        self.next_ext_seq = ext_seq;
        self
    }

    /// Returns the bound plugin.
    pub fn plugin(&self) -> &P {
        &self.plugin
    }

    /// Returns the underlying low-level test host.
    pub fn inner(&self) -> &TestHost {
        &self.inner
    }

    /// Returns the underlying low-level test host mutably.
    pub fn inner_mut(&mut self) -> &mut TestHost {
        &mut self.inner
    }

    /// Consumes this wrapper and returns the underlying low-level host.
    pub fn into_inner(self) -> TestHost {
        self.inner
    }

    /// Runs one typed command payload.
    ///
    /// The command kind comes from `C::KIND`, `ext_seq` increments
    /// automatically, and the external time uses [`Self::with_ref_ext_time_us`].
    /// Transaction reference time is unavailable; use [`Self::run_at`] to supply it.
    pub fn run<C>(&mut self, payload: impl AsRef<[u8]>) -> Result<(), RuntimePluginError>
    where
        C: GeneratedCommandAccess,
    {
        let ext_seq = self.next_ext_seq;
        self.next_ext_seq = self
            .next_ext_seq
            .checked_add(1)
            .ok_or_else(|| RuntimePluginError::new("test source sequence exhausted"))?;
        self.run_scoped::<C>(ext_seq, self.ref_ext_time_us, None, payload.as_ref())
    }

    /// Runs a typed command with an explicit transaction reference time in
    /// nanoseconds, independent of the envelope's external time in microseconds.
    ///
    /// This supplies time through the in-memory test host. The V1 plugin ABI
    /// has no time callback; its host adapter returns `ReferenceTimeUnavailable`.
    pub fn run_at<C>(&mut self, ref_tx_time_ns: u64, payload: impl AsRef<[u8]>) -> Result<(), RuntimePluginError>
    where
        C: GeneratedCommandAccess,
    {
        let ext_seq = self.next_ext_seq;
        self.next_ext_seq = self
            .next_ext_seq
            .checked_add(1)
            .ok_or_else(|| RuntimePluginError::new("test source sequence exhausted"))?;
        self.run_scoped::<C>(ext_seq, self.ref_ext_time_us, Some(ref_tx_time_ns), payload.as_ref())
    }

    /// Runs one typed command payload with explicit envelope fields and no
    /// transaction reference time.
    pub fn run_with_envelope<C>(
        &mut self,
        ext_seq: u64,
        ref_ext_time_us: u64,
        payload: impl AsRef<[u8]>,
    ) -> Result<(), RuntimePluginError>
    where
        C: GeneratedCommandAccess,
    {
        self.run_scoped::<C>(ext_seq, ref_ext_time_us, None, payload.as_ref())
    }

    fn run_scoped<C>(
        &mut self,
        ext_seq: u64,
        ref_ext_time_us: u64,
        ref_tx_time_ns: Option<u64>,
        payload: &[u8],
    ) -> Result<(), RuntimePluginError>
    where
        C: GeneratedCommandAccess,
    {
        C::validate_payload(payload)
            .map_err(|error| RuntimePluginError::new(format!("invalid command payload: {error:?}")))?;
        let command = RuntimeCommandRef::new(C::KIND, ext_seq, ref_ext_time_us, payload);
        self.inner
            .transaction_with_time(ref_tx_time_ns, |host| self.plugin.run_tx(host, &command))
    }

    /// Runs business invariant validation through the bound plugin.
    pub fn validate_invariants(&self) -> Result<(), String> {
        self.plugin.validate_business_invariants(&self.inner)
    }
}

impl<P> Deref for PluginTestHost<P> {
    type Target = TestHost;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<P> DerefMut for PluginTestHost<P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Minimal in-memory host context for plugin unit tests.
///
/// `TestHost` implements both [`RuntimeHostContext`] and
/// [`BusinessInvariantReadContext`]. It uses the supplied [`SchemaRegistry`] to size
/// new records and maintain unique-key lookup indexes.
#[derive(Debug, Clone)]
pub struct TestHost {
    registry: SchemaRegistry,
    ref_tx_time_ns: Option<u64>,
    tx_seq: Option<u64>,
    next_tx_seq: u64,
    next_sys_id: SysId,
    records: BTreeMap<RecordKey, Vec<u8>>,
    uk_index: BTreeMap<(RecordKind, u8, Vec<u8>), SysId>,
    allocated_ids: BTreeSet<SysId>,
    events: Vec<TestEvent>,
    debug_logs: Vec<String>,
}

impl TestHost {
    /// Creates an empty test host for a domain schema registry.
    pub fn new(registry: SchemaRegistry) -> Self {
        Self {
            registry,
            ref_tx_time_ns: None,
            tx_seq: None,
            next_tx_seq: 1,
            next_sys_id: 1,
            records: BTreeMap::new(),
            uk_index: BTreeMap::new(),
            allocated_ids: BTreeSet::new(),
            events: Vec::new(),
            debug_logs: Vec::new(),
        }
    }

    /// Creates a plugin-bound test host.
    pub fn for_plugin<P>(plugin: P) -> PluginTestHost<P>
    where
        P: RuntimePlugin,
    {
        PluginTestHost { inner: Self::new(plugin.schema_registry()), plugin, next_ext_seq: 1, ref_ext_time_us: 0 }
    }

    /// Returns the schema registry used by this host.
    pub fn schema_registry(&self) -> &SchemaRegistry {
        &self.registry
    }

    /// Sets the next fixture transaction position. Call only between transactions.
    /// Every transaction, including a rolled-back one, consumes one position.
    pub fn set_next_tx_seq(&mut self, tx_seq: u64) {
        assert!(self.tx_seq.is_none(), "cannot reset an active transaction position");
        self.next_tx_seq = tx_seq;
    }

    /// Returns the number of materialized records.
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    /// Returns captured events in emission order.
    pub fn events(&self) -> &[TestEvent] {
        &self.events
    }

    /// Removes and returns captured events.
    pub fn take_events(&mut self) -> Vec<TestEvent> {
        std::mem::take(&mut self.events)
    }

    /// Clears captured events.
    pub fn clear_events(&mut self) {
        self.events.clear();
    }

    /// Returns the `sv_debug!` lines of every transaction in order, including
    /// those of refused and failed transactions. A node writes only the
    /// lines of a result it installs: a batch that is not installed loses
    /// the lines of all its members.
    pub fn debug_logs(&self) -> &[String] {
        &self.debug_logs
    }

    /// Runs one command transaction against a plugin.
    pub fn run_tx(
        &mut self,
        plugin: &dyn RuntimePlugin,
        command: &dyn statevec_api::RuntimeCommandEnvelope,
    ) -> Result<(), RuntimePluginError> {
        self.transaction(|host| plugin.run_tx(host, command))
    }

    /// Runs one encoded command payload against a plugin.
    pub fn run_command_payload(
        &mut self,
        plugin: &dyn RuntimePlugin,
        command_kind: statevec_model::CommandKind,
        ext_seq: u64,
        ref_ext_time_us: u64,
        payload: &[u8],
    ) -> Result<(), RuntimePluginError> {
        let command = RuntimeCommandRef::new(command_kind, ext_seq, ref_ext_time_us, payload);
        self.run_tx(plugin, &command)
    }

    /// Runs a plugin's business invariant validation against this host.
    pub fn validate_business_invariants(&self, plugin: &dyn RuntimePlugin) -> Result<(), String> {
        plugin.validate_business_invariants(self)
    }

    /// Reads a generated record by unique-key bytes.
    ///
    /// This high-level helper panics on host implementation errors and returns
    /// `None` only when the record is absent. Prefer this method in business
    /// tests over the `_raw` trait methods.
    pub fn read<R, T>(&self, uk: impl AsRef<[u8]>, f: impl FnOnce(R::Access<'_>) -> T) -> Option<T>
    where
        R: GeneratedRecordAccess,
    {
        self.read_typed_by_unique_key::<R, _, _, _>(uk, f)
            .expect("test host failed to read record by unique key")
    }

    /// Reads a generated record by unique-key bytes or panics when absent.
    pub fn expect<R, T>(&self, uk: impl AsRef<[u8]>, f: impl FnOnce(R::Access<'_>) -> T) -> T
    where
        R: GeneratedRecordAccess,
    {
        self.read::<R, T>(uk, f).expect("expected record to exist in test host")
    }

    /// Counts records of one generated record type.
    pub fn count<R>(&self) -> usize
    where
        R: GeneratedRecordAccess,
    {
        self.records.keys().filter(|key| key.kind == R::KIND).count()
    }

    /// Reads all records of one generated record type in system id order.
    pub fn all<R, T>(&self, f: impl Fn(R::Access<'_>) -> T) -> Vec<T>
    where
        R: GeneratedRecordAccess,
    {
        self.record_keys(R::KIND)
            .into_iter()
            .filter_map(|key| {
                self.read_typed::<R, _, _>(key.sys_id, &f)
                    .expect("test host failed to read record by system id")
            })
            .collect()
    }

    /// Reads a generated record by system id.
    pub fn read_typed<R, T, F>(&self, sys_id: SysId, f: F) -> Result<Option<T>, RuntimeHostError>
    where
        R: GeneratedRecordAccess,
        F: FnOnce(R::Access<'_>) -> T,
    {
        RuntimeHostContextExt::with_read_typed::<R, T, F>(self, sys_id, f)
    }

    /// Reads a generated record by unique-key bytes.
    pub fn read_typed_by_unique_key<R, P, T, F>(&self, uk: P, f: F) -> Result<Option<T>, RuntimeHostError>
    where
        R: GeneratedRecordAccess,
        P: AsRef<[u8]>,
        F: FnOnce(R::Access<'_>) -> T,
    {
        RuntimeHostContextExt::with_read_typed_by_unique_key::<R, P, T, F>(self, uk, f)
    }

    /// Reads an emitted generated event by index.
    pub fn read_event<E, T, F>(&self, index: usize, f: F) -> Option<T>
    where
        E: GeneratedEventAccess,
        F: FnOnce(E::Access<'_>) -> T,
    {
        let event = self.events.get(index)?;
        if event.event_kind != E::KIND {
            return None;
        }
        Some(f(E::wrap(&event.payload)))
    }

    /// Returns captured events of one generated event type.
    pub fn events_of<E>(&self) -> Vec<TypedEventView<'_, E>>
    where
        E: GeneratedEventAccess,
    {
        self.events
            .iter()
            .filter(|event| event.event_kind == E::KIND)
            .map(|event| TypedEventView { payload: event.payload.as_slice(), _marker: PhantomData })
            .collect()
    }

    /// Returns the last captured event of one generated event type.
    pub fn last_event_of<E>(&self) -> Option<TypedEventView<'_, E>>
    where
        E: GeneratedEventAccess,
    {
        self.events
            .iter()
            .rev()
            .find(|event| event.event_kind == E::KIND)
            .map(|event| TypedEventView { payload: event.payload.as_slice(), _marker: PhantomData })
    }

    /// Counts captured events of one generated event type.
    pub fn count_events_of<E>(&self) -> usize
    where
        E: GeneratedEventAccess,
    {
        self.events.iter().filter(|event| event.event_kind == E::KIND).count()
    }

    /// Finds a captured event of one type matching a predicate, or panics.
    pub fn expect_event<E, F>(&self, predicate: F) -> TypedEventView<'_, E>
    where
        E: GeneratedEventAccess,
        F: for<'p> Fn(E::Access<'p>) -> bool,
    {
        self.events_of::<E>()
            .into_iter()
            .find(|event| predicate(E::wrap(event.payload)))
            .expect("expected matching event in test host")
    }

    fn validate_index_query(&self, kind: RecordKind, index: u8, bound_len: usize) -> Result<(), RuntimeHostError> {
        statevec_model::registry::IndexBoundLength::check(bound_len as u64)
            .map_err(|e| RuntimeHostError::new(format!("index bound length {} exceeds {}", e.actual, e.maximum)))?;
        self.registry.require_canonical_index(kind, index).map_err(|error| {
            use statevec_model::registry::IndexDeclarationError::*;
            RuntimeHostError::new(match error {
                UnknownKind { kind } => format!("unknown record kind {kind}"),
                UnknownIndex { kind, index } => format!("unknown canonical index {index} for kind {kind}"),
            })
        })
    }

    fn index_entries(
        &self,
        kind: RecordKind,
        index: u8,
    ) -> impl Iterator<Item = (statevec_model::KeyBytes, SysId)> + '_ {
        self.records
            .iter()
            .filter(move |(key, _)| key.kind == kind)
            .filter_map(move |(key, data)| {
                self.registry
                    .encode_canonical_index(kind, index, data)
                    .map(|encoded| (encoded, key.sys_id))
            })
    }

    /// Iterates visible record keys for one record kind.
    pub fn record_keys(&self, kind: RecordKind) -> Vec<RecordKey> {
        self.records.keys().copied().filter(|key| key.kind == kind).collect()
    }

    fn record_len(&self, record_kind: RecordKind) -> Result<usize, RuntimeHostError> {
        let Some(def) = self.registry.try_get(record_kind) else {
            return Err(RuntimeHostError::new(format!("unknown record kind {record_kind}")));
        };
        Ok(def.data_size as usize)
    }

    fn encode_unique_keys(&self, kind: RecordKind, data: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, RuntimeHostError> {
        let definition = self
            .registry
            .try_get(kind)
            .ok_or_else(|| RuntimeHostError::new(format!("unknown record kind {kind}")))?;
        if data.len() != definition.data_size as usize {
            return Err(RuntimeHostError::new("record length does not match schema"));
        }
        self.registry
            .validate_record_unused_bytes(definition.kind, data)
            .expect("registered record kind")
            .map_err(|error| RuntimeHostError::new(format!("invalid reserved bytes: {error:?}")))?;
        if definition.unique_keys.is_empty() {
            return Ok(Vec::new());
        }
        self.registry
            .encode_unique_keys(kind, data)
            .map(|keys| keys.into_iter().map(|key| (key.unique_key_id, key.bytes.to_vec())).collect())
            .ok_or_else(|| RuntimeHostError::new("cannot encode unique keys"))
    }

    fn resolve_unique_key(&self, kind: RecordKind, uk: &[u8]) -> Option<RecordKey> {
        self.uk_index
            .get(&(kind, 0, uk.to_vec()))
            .copied()
            .map(|sys_id| RecordKey { kind, sys_id })
    }

    /// Runs a business operation with rollback of records, keys, ids and events
    /// on an error or unwind. No persistence or replication is involved.
    pub fn transaction<T, E>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<T, E> {
        self.transaction_with_time(None, operation)
    }

    /// Runs a transaction with an explicit reference time in nanoseconds.
    /// Nested calls restore the outer time on success, error or unwind. An
    /// untimed [`Self::transaction`] always enters with time unavailable.
    pub fn transaction_at<T, E>(
        &mut self,
        ref_tx_time_ns: u64,
        operation: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.transaction_with_time(Some(ref_tx_time_ns), operation)
    }

    fn restore_keeping_debug_lines(&mut self, before: Self) {
        let next_tx_seq = self.next_tx_seq;
        let debug_logs = std::mem::take(&mut self.debug_logs);
        *self = before;
        self.next_tx_seq = next_tx_seq;
        self.debug_logs = debug_logs;
    }

    fn transaction_with_time<T, E>(
        &mut self,
        ref_tx_time_ns: Option<u64>,
        operation: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let tx_seq = self.next_tx_seq;
        self.next_tx_seq = tx_seq.checked_add(1).expect("test transaction positions exhausted");
        let before = self.clone();
        self.ref_tx_time_ns = ref_tx_time_ns;
        self.tx_seq = Some(tx_seq);
        match catch_unwind(AssertUnwindSafe(|| operation(self))) {
            Ok(Ok(value)) => {
                self.ref_tx_time_ns = before.ref_tx_time_ns;
                self.tx_seq = before.tx_seq;
                Ok(value)
            }
            // A refused or failed transaction rolls back its effects but keeps
            // its debug lines: they explain the refusal.
            Ok(Err(error)) => {
                self.restore_keeping_debug_lines(before);
                Err(error)
            }
            Err(panic) => {
                self.restore_keeping_debug_lines(before);
                resume_unwind(panic)
            }
        }
    }

    /// Reads through a specific unique key, including secondary keys.
    pub fn read_by_unique_key_id<R, T>(
        &self,
        id: u8,
        uk: impl AsRef<[u8]>,
        read: impl FnOnce(R::Access<'_>) -> T,
    ) -> Option<T>
    where
        R: GeneratedRecordAccess,
    {
        let sys_id =
            TxUniqueKeyContext::resolve_unique_key_id(self, R::KIND, id, uk.as_ref()).expect("test key lookup");
        sys_id.and_then(|sys_id| self.read_typed::<R, _, _>(sys_id, read).expect("test record lookup"))
    }
}

impl RuntimeHostContext for TestHost {
    fn last_index_in_range_raw(
        &self,
        kind: RecordKind,
        index: u8,
        start: &[u8],
        end: &[u8],
    ) -> Result<statevec_api::IndexRangeEdge, RuntimeHostError> {
        TxReadContext::last_index_in_range_raw(self, kind, index, start, end)
    }
    fn first_index_in_range_raw(
        &self,
        kind: RecordKind,
        index: u8,
        start: &[u8],
        end: &[u8],
    ) -> Result<statevec_api::IndexRangeEdge, RuntimeHostError> {
        TxReadContext::first_index_in_range_raw(self, kind, index, start, end)
    }
    fn index_neighbor_raw(
        &self,
        kind: RecordKind,
        index: u8,
        key: &[u8],
        direction: statevec_api::IndexKeyDirection,
    ) -> Result<statevec_api::IndexNeighbor, RuntimeHostError> {
        TxReadContext::index_neighbor_raw(self, kind, index, key, direction)
    }
    fn ref_tx_time_ns_raw(&self) -> Result<u64, ReferenceTimeUnavailable> {
        self.ref_tx_time_ns.ok_or(ReferenceTimeUnavailable)
    }

    fn tx_seq_raw(&self) -> Result<u64, TxPositionUnavailable> {
        self.tx_seq.ok_or(TxPositionUnavailable)
    }

    fn with_read_typed_raw(
        &self,
        record_kind: RecordKind,
        sys_id: SysId,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, RuntimeHostError> {
        let key = RecordKey { kind: record_kind, sys_id };
        let Some(data) = self.records.get(&key) else {
            return Ok(false);
        };
        f(data);
        Ok(true)
    }

    fn with_read_typed_by_unique_key_raw(
        &self,
        record_kind: RecordKind,
        uk: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, RuntimeHostError> {
        let Some(key) = self.resolve_unique_key(record_kind, uk) else {
            return Ok(false);
        };
        let Some(data) = self.records.get(&key) else {
            return Ok(false);
        };
        f(data);
        Ok(true)
    }

    fn create_typed_raw(
        &mut self,
        record_kind: RecordKind,
        init: &mut dyn FnMut(&mut [u8]),
    ) -> Result<RecordKey, RuntimeHostError> {
        let mut data = vec![0u8; self.record_len(record_kind)?];
        init(&mut data);

        TxWriteContext::create_raw(self, record_kind, data)
    }

    fn update_typed_by_unique_key_raw(
        &mut self,
        record_kind: RecordKind,
        uk: &[u8],
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<bool, RuntimeHostError> {
        let Some(key) = self.resolve_unique_key(record_kind, uk) else {
            return Ok(false);
        };

        TxWriteContext::update_raw(self, key, |data| f(data)).map(|result| result.is_some())
    }

    fn delete_by_unique_key_raw(&mut self, record_kind: RecordKind, uk: &[u8]) -> Result<bool, RuntimeHostError> {
        let Some(key) = self.resolve_unique_key(record_kind, uk) else {
            return Ok(false);
        };
        TxWriteContext::delete_raw(self, key)
    }

    fn emit_typed_event_raw(
        &mut self,
        event_kind: statevec_model::EventKind,
        payload: &[u8],
    ) -> Result<(), RuntimeHostError> {
        self.events.push(TestEvent { event_kind, payload: payload.to_vec() });
        Ok(())
    }

    fn for_each_record_key_raw(&self, kind: RecordKind, f: &mut dyn FnMut(RecordKey)) -> Result<(), RuntimeHostError> {
        for key in self.records.keys().copied().filter(|key| key.kind == kind) {
            f(key);
        }
        Ok(())
    }

    fn count_index_prefix_capped_raw(
        &self,
        kind: RecordKind,
        index_id: u8,
        prefix: &[u8],
        cap: usize,
    ) -> Result<CanonicalIndexCount, RuntimeHostError> {
        TxReadContext::count_index_prefix_capped_raw(self, kind, index_id, prefix, cap)
    }

    fn __sv_debug(&mut self, line: statevec_api::debug_line::DebugLineFormat<'_>) {
        TxWriteContext::__sv_debug(self, line);
    }
}

impl TxReadContext for TestHost {
    fn index_neighbor_raw(
        &self,
        kind: RecordKind,
        index: u8,
        key: &[u8],
        direction: statevec_api::IndexKeyDirection,
    ) -> Result<statevec_api::IndexNeighbor, Self::Error> {
        self.validate_index_query(kind, index, key.len())?;
        let entries = self.index_entries(kind, index);
        let selected = match direction {
            statevec_api::IndexKeyDirection::Previous => entries.filter(|(k, _)| k.as_slice() < key).max(),
            statevec_api::IndexKeyDirection::Next => entries.filter(|(k, _)| k.as_slice() > key).min(),
        };
        if selected
            .as_ref()
            .is_some_and(|(key, _)| key.len() > statevec_model::MAX_CANONICAL_INDEX_KEY_BYTES)
        {
            return Err(RuntimeHostError::new("encoded index neighbor exceeds the canonical key limit"));
        }
        Ok(selected.map_or(statevec_api::IndexNeighbor::Empty, |(key, sys_id)| statevec_api::IndexNeighbor::Found {
            key,
            sys_id,
        }))
    }
    fn first_index_in_range_raw(
        &self,
        kind: RecordKind,
        index: u8,
        start: &[u8],
        end: &[u8],
    ) -> Result<statevec_api::IndexRangeEdge, Self::Error> {
        self.validate_index_query(kind, index, start.len().max(end.len()))?;
        let first = self
            .index_entries(kind, index)
            .filter(|(k, _)| start <= k.as_slice() && k.as_slice() <= end)
            .min();
        Ok(first.map_or(statevec_api::IndexRangeEdge::Empty, |(_, id)| statevec_api::IndexRangeEdge::Found(id)))
    }
    fn last_index_in_range_raw(
        &self,
        kind: RecordKind,
        index: u8,
        start: &[u8],
        end: &[u8],
    ) -> Result<statevec_api::IndexRangeEdge, Self::Error> {
        self.validate_index_query(kind, index, start.len().max(end.len()))?;
        let last = self
            .index_entries(kind, index)
            .filter(|(k, _)| start <= k.as_slice() && k.as_slice() <= end)
            .max();
        Ok(last.map_or(statevec_api::IndexRangeEdge::Empty, |(_, id)| statevec_api::IndexRangeEdge::Found(id)))
    }
    type Error = RuntimeHostError;

    fn ref_tx_time_ns_raw(&self) -> Result<u64, ReferenceTimeUnavailable> {
        self.ref_tx_time_ns.ok_or(ReferenceTimeUnavailable)
    }

    fn tx_seq_raw(&self) -> Result<u64, TxPositionUnavailable> {
        self.tx_seq.ok_or(TxPositionUnavailable)
    }

    fn with_read_raw<T>(&self, key: RecordKey, read: impl FnOnce(&[u8]) -> T) -> Result<Option<T>, Self::Error> {
        Ok(self.records.get(&key).map(|data| read(data)))
    }

    fn for_each_record_key(&self, kind: RecordKind, visit: &mut dyn FnMut(RecordKey)) -> Result<(), Self::Error> {
        RuntimeHostContext::for_each_record_key_raw(self, kind, visit)
    }

    fn count_index_prefix_capped_raw(
        &self,
        kind: RecordKind,
        index_id: u8,
        prefix: &[u8],
        cap: usize,
    ) -> Result<CanonicalIndexCount, Self::Error> {
        self.validate_index_query(kind, index_id, prefix.len())?;
        if cap == 0 {
            return Ok(CanonicalIndexCount::AtLeast(0));
        }
        let mut count = 0;
        // A small test engine derives index entries from the records rather
        // than maintaining the production engine's ordered index structures.
        for (key, data) in &self.records {
            if key.kind != kind {
                continue;
            }
            let index = self
                .registry
                .encode_canonical_index(kind, index_id, data)
                .ok_or_else(|| RuntimeHostError::new("cannot encode canonical index"))?;
            if index.starts_with(prefix) {
                count += 1;
                if count == cap {
                    return Ok(CanonicalIndexCount::AtLeast(cap));
                }
            }
        }
        Ok(CanonicalIndexCount::Exact(count))
    }

    fn scan_index_prefix_capped_raw(
        &self,
        kind: RecordKind,
        index_id: u8,
        prefix: &[u8],
        cap: usize,
        visit: &mut dyn FnMut(RecordKey),
    ) -> Result<CanonicalIndexCount, Self::Error> {
        self.validate_index_query(kind, index_id, prefix.len())?;
        let mut matches = Vec::new();
        for (key, data) in &self.records {
            if key.kind != kind {
                continue;
            }
            let index = self
                .registry
                .encode_canonical_index(kind, index_id, data)
                .ok_or_else(|| RuntimeHostError::new("cannot encode canonical index"))?;
            if index.starts_with(prefix) {
                matches.push((index, *key));
            }
        }
        // The production engine orders entries by encoded key, then sys id.
        matches.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.sys_id.cmp(&right.1.sys_id)));
        let count = matches.len().min(cap);
        for (_, key) in matches.into_iter().take(cap) {
            visit(key);
        }
        Ok(if count >= cap { CanonicalIndexCount::AtLeast(cap) } else { CanonicalIndexCount::Exact(count) })
    }
}

impl TxUniqueKeyContext for TestHost {
    fn resolve_unique_key(&self, kind: RecordKind, uk: &[u8]) -> Result<Option<SysId>, Self::Error> {
        self.resolve_unique_key_id(kind, 0, uk)
    }

    fn resolve_unique_key_id(&self, kind: RecordKind, id: u8, uk: &[u8]) -> Result<Option<SysId>, Self::Error> {
        let definition = self
            .registry
            .try_get(kind)
            .ok_or_else(|| RuntimeHostError::new(format!("unknown record kind {kind}")))?;
        if !definition.unique_keys.iter().any(|key| key.id == id) {
            return Err(RuntimeHostError::new("unknown unique-key id"));
        }
        Ok(self.uk_index.get(&(kind, id, uk.to_vec())).copied())
    }
}

impl TxWriteContext for TestHost {
    fn create_raw(&mut self, kind: RecordKind, data: Vec<u8>) -> Result<RecordKey, Self::Error> {
        self.create_with_sys_id_raw(kind, self.next_sys_id, data)
    }

    fn update_raw<T>(&mut self, key: RecordKey, update: impl FnOnce(&mut [u8]) -> T) -> Result<Option<T>, Self::Error> {
        let Some(before) = self.records.get(&key) else {
            return Ok(None);
        };
        let mut after = before.clone();
        let result = update(&mut after);
        self.encode_unique_keys(key.kind, &after)?;
        let definition = self.registry.try_get(key.kind).expect("registered record");
        for field in definition.fields.iter().filter(|field| field.immutable) {
            let start = field.offset as usize;
            let end = start + field.len as usize;
            if before[start..end] != after[start..end] {
                return Err(RuntimeHostError::new(format!("immutable field {} changed", field.name)));
            }
        }
        self.records.insert(key, after);
        Ok(Some(result))
    }

    fn delete_raw(&mut self, key: RecordKey) -> Result<bool, Self::Error> {
        let Some(data) = self.records.get(&key) else {
            return Ok(false);
        };
        let keys = self.encode_unique_keys(key.kind, data)?;
        for (id, bytes) in keys {
            self.uk_index.remove(&(key.kind, id, bytes));
        }
        self.records.remove(&key);
        Ok(true)
    }

    fn emit_event_raw(&mut self, event_kind: statevec_model::EventKind, payload: Vec<u8>) -> Result<(), Self::Error> {
        self.events.push(TestEvent { event_kind, payload });
        Ok(())
    }

    /// Always captures, cut and isolated as on a node; a line whose
    /// formatting failed is lost there too.
    fn __sv_debug(&mut self, line: statevec_api::debug_line::DebugLineFormat<'_>) {
        let line = statevec_api::debug_line::format_line(line);
        if !line.failed() {
            self.debug_logs.push(line.text().to_owned());
        }
    }
}

impl TxSysIdCreateContext for TestHost {
    fn create_with_sys_id_raw(
        &mut self,
        kind: RecordKind,
        sys_id: SysId,
        data: Vec<u8>,
    ) -> Result<RecordKey, Self::Error> {
        if sys_id == 0 || self.allocated_ids.contains(&sys_id) {
            return Err(RuntimeHostError::new("system id is zero or already used"));
        }
        let next = sys_id
            .checked_add(1)
            .ok_or_else(|| RuntimeHostError::new("system id exhausted"))?;
        let keys = self.encode_unique_keys(kind, &data)?;
        for (id, bytes) in &keys {
            if self.uk_index.contains_key(&(kind, *id, bytes.clone())) {
                return Err(RuntimeHostError::new(format!("duplicate unique key {id} for record kind {kind}")));
            }
        }
        let key = RecordKey { kind, sys_id };
        for (id, bytes) in keys {
            self.uk_index.insert((kind, id, bytes), sys_id);
        }
        self.records.insert(key, data);
        self.allocated_ids.insert(sys_id);
        self.next_sys_id = self.next_sys_id.max(next);
        Ok(key)
    }
}

impl BusinessInvariantReadContext for TestHost {
    fn with_read_typed_raw(
        &self,
        record_kind: RecordKind,
        sys_id: SysId,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, RuntimeHostError> {
        RuntimeHostContext::with_read_typed_raw(self, record_kind, sys_id, f)
    }

    fn with_read_typed_by_unique_key_raw(
        &self,
        record_kind: RecordKind,
        uk: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, RuntimeHostError> {
        RuntimeHostContext::with_read_typed_by_unique_key_raw(self, record_kind, uk, f)
    }

    fn for_each_record_key_raw(&self, kind: RecordKind, f: &mut dyn FnMut(RecordKey)) -> Result<(), RuntimeHostError> {
        RuntimeHostContext::for_each_record_key_raw(self, kind, f)
    }
}

/// Reads a generated record from any invariant context by unique-key bytes.
pub fn read_invariant_by_unique_key<C, R, P, T, F>(ctx: &C, uk: P, f: F) -> Result<Option<T>, RuntimeHostError>
where
    C: BusinessInvariantReadContext + ?Sized,
    R: GeneratedRecordAccess,
    P: AsRef<[u8]>,
    F: FnOnce(R::Access<'_>) -> T,
{
    InvariantReadContextExt::with_read_typed_by_unique_key::<R, P, T, F>(ctx, uk, f)
}

#[cfg(test)]
mod ut_record_handles;
#[cfg(test)]
mod ut_transaction_position;

#[cfg(test)]
mod tests {
    use super::*;
    use statevec_api::{RuntimeCommandEnvelope, RuntimeHostContextExt};
    use statevec_macros::{command, event, record, schema_module};
    use statevec_model::{EventSchema, GeneratedEventAccess, RecordSchema};

    #[schema_module(version = "1.0")]
    mod schema {
        use super::*;
        #[record(kind = 1, record_len = 64, unique_key(id = 0, fields = [asset_id]))]
        pub struct Asset {
            #[field(index = 1, immutable)]
            pub asset_id: u64,
            #[field(index = 2)]
            pub precision: u8,
        }
        #[event(kind = 1)]
        pub struct AssetCreated {
            #[field(index = 1)]
            pub asset_id: u64,
        }
        #[command(kind = 9)]
        pub struct AssetCommand {
            #[field(index = 1)]
            pub asset_id: u64,
        }
    }
    use schema::*;

    #[record(
        kind = 2, record_len = 128,
        unique_key(id = 0, name = "by_item", fields = [item_id]),
        unique_key(id = 1, name = "by_external", fields = [external_id]),
        index(id = 0, name = "by_owner_status", fields = [owner, status])
    )]
    pub struct Item {
        #[field(index = 1, immutable)]
        pub item_id: u64,
        #[field(index = 2, immutable)]
        pub external_id: u64,
        #[field(index = 3)]
        pub owner: u64,
        #[field(index = 4)]
        pub status: u8,
    }

    fn item_host() -> TestHost {
        TestHost::new(SchemaRegistry::with_records(statevec_model::Version::new(1, 0), &[*Item::definition()]))
    }

    /// A generic handler bounded only by `TypedTxContext`.
    fn log_limit<Tx: statevec_api::TypedTxContext + ?Sized>(tx: &mut Tx, limit: u64) {
        statevec_api::sv_debug!(tx, "limit {limit}");
    }

    #[test]
    fn sv_debug_lines_are_kept_through_both_paths_and_a_refusal() {
        let mut host = item_host();
        // The native path: `TestHost` is a raw transaction context.
        log_limit(&mut host, 1);
        // The plugin bridge: the same handler on `dyn RuntimeHostContext`.
        let refused: Result<(), ()> = host.transaction(|tx| {
            create_item(tx, 1, 101, 7);
            log_limit(tx as &mut dyn RuntimeHostContext, 2);
            Err(())
        });
        assert!(refused.is_err());
        assert_eq!(host.record_count(), 0, "the refusal rolled back its record");
        assert_eq!(host.debug_logs(), ["limit 1", "limit 2"], "and kept its line");
    }

    #[test]
    fn prefix_count_and_scan_distinguish_invalid_queries_from_longer_prefixes() {
        let definition = statevec_model::RecordDefinition {
            canonical_indexes: &[statevec_model::CanonicalIndexDefinition {
                id: 0,
                name: "by_owner",
                fields: &["owner"],
                encode: None,
            }],
            ..*Item::definition()
        };
        let mut host = TestHost::new(SchemaRegistry::with_records(statevec_model::Version::new(1, 0), &[definition]));
        let row = create_item(&mut host, 1, 101, 7);
        let key = 7u64.to_be_bytes();
        let mut longer = key.to_vec();
        longer.push(0);
        for (prefix, expected) in [(key.as_slice(), Some(row)), (longer.as_slice(), None), (&[0; 64], None)] {
            let mut visits = Vec::new();
            let count = TxReadContext::count_index_prefix_capped_raw(&host, Item::KIND, 0, prefix, 2).unwrap();
            let scan =
                TxReadContext::scan_index_prefix_capped_raw(&host, Item::KIND, 0, prefix, 2, &mut |k| visits.push(k))
                    .unwrap();
            assert_eq!(count, CanonicalIndexCount::Exact(usize::from(expected.is_some())));
            assert_eq!(scan, count);
            assert_eq!(visits.as_slice(), expected.as_slice());
        }
        for (kind, index, prefix) in [(Item::KIND, 0, &[0; 65][..]), (Item::KIND, 99, &[]), (99, 0, &[])] {
            assert!(TxReadContext::count_index_prefix_capped_raw(&host, kind, index, prefix, 0).is_err());
            assert!(
                TxReadContext::scan_index_prefix_capped_raw(&host, kind, index, prefix, 0, &mut |_| panic!(
                    "invalid query visited a record"
                ))
                .is_err()
            );
        }
    }

    fn create_item(host: &mut TestHost, item_id: u64, external_id: u64, owner: u64) -> RecordKey {
        RuntimeHostContextExt::create_typed::<Item, _>(host, |item| {
            item.init_item_id(item_id)
                .init_external_id(external_id)
                .set_owner(owner)
                .set_status(1);
        })
        .unwrap()
    }

    #[test]
    fn secondary_unique_key_conflict_preserves_indexes_and_id_allocation() {
        let mut host = item_host();
        let first = create_item(&mut host, 1, 101, 7);

        let error = RuntimeHostContextExt::create_typed::<Item, _>(&mut host, |item| {
            item.init_item_id(2).init_external_id(101).set_owner(8).set_status(1);
        })
        .unwrap_err();

        assert!(error.message.contains("duplicate unique key 1"), "{error:?}");
        assert_eq!(host.record_count(), 1);
        assert_eq!(host.read::<Item, _>(Item::unique_key(2), |_| ()), None);
        assert_eq!(
            host.read_by_unique_key_id::<Item, _>(1, Item::unique_key_by_external(101), |item| item.item_id()),
            Some(1)
        );
        let second = create_item(&mut host, 2, 102, 8);
        assert_eq!(second.sys_id, first.sys_id + 1);

        assert!(TxWriteContext::delete_raw(&mut host, first).unwrap());
        assert_eq!(host.read_by_unique_key_id::<Item, _>(1, Item::unique_key_by_external(101), |_| ()), None);
    }

    #[test]
    fn transaction_error_restores_records_secondary_keys_events_and_ids() {
        let mut host = item_host();
        let first = create_item(&mut host, 1, 101, 7);

        let result = host.transaction(|tx| {
            create_item(tx, 2, 102, 8);
            RuntimeHostContext::emit_typed_event_raw(tx, 1, b"provisional")?;
            Err::<(), _>(RuntimeHostError::new("business refused"))
        });

        assert_eq!(result.unwrap_err().message, "business refused");
        assert_eq!(host.record_count(), 1);
        assert_eq!(host.read_by_unique_key_id::<Item, _>(1, Item::unique_key_by_external(102), |_| ()), None);
        assert!(host.events().is_empty());
        let next = create_item(&mut host, 3, 102, 9);
        assert_eq!(next.sys_id, first.sys_id + 1);
    }

    #[test]
    fn index_count_observes_provisional_updates_and_transaction_rollback() {
        let mut host = item_host();
        create_item(&mut host, 1, 101, 7);
        let second = create_item(&mut host, 2, 102, 8);
        let prefix = Item::index_by_owner_status_prefix1(7);

        let result = host.transaction(|tx| {
            TxWriteContext::update_raw(tx, second, |data| {
                Item::wrap_update(data).set_owner(7);
            })?;
            assert_eq!(
                TxReadContext::count_index_prefix_capped_raw(tx, Item::KIND, 0, &prefix, 2)?,
                CanonicalIndexCount::AtLeast(2)
            );
            Err::<(), _>(RuntimeHostError::new("discard update"))
        });

        assert!(result.is_err());
        assert_eq!(
            TxReadContext::count_index_prefix_capped_raw(&host, Item::KIND, 0, &prefix, 2).unwrap(),
            CanonicalIndexCount::Exact(1)
        );
        assert_eq!(host.expect::<Item, _>(Item::unique_key(2), |item| item.owner()), 8);
    }

    #[test]
    fn typed_neighbors_skip_equal_composite_keys_on_the_runtime_host_bridge() {
        use statevec_api::{
            IndexNeighbor::{Empty, Found},
            TypedTxContext,
        };
        let mut host = item_host();
        let low = create_item(&mut host, 1, 101, 2);
        create_item(&mut host, 2, 102, 7);
        let high_id = create_item(&mut host, 3, 103, 7);
        let bridge: &mut dyn RuntimeHostContext = &mut host;
        let anchor = Item::index_by_owner_status_prefix1(7);
        assert_eq!(
            bridge.prev_index_key::<Item>(0, &anchor).unwrap(),
            Found { key: Item::index_by_owner_status(2, 1), sys_id: low.sys_id }
        );
        assert_eq!(
            bridge.next_index_key::<Item>(0, &anchor).unwrap(),
            Found { key: Item::index_by_owner_status(7, 1), sys_id: 2 }
        );
        let after = Item::index_by_owner_status_prefix1(8);
        assert_eq!(
            bridge.prev_index_key::<Item>(0, &after).unwrap(),
            Found { key: Item::index_by_owner_status(7, 1), sys_id: high_id.sys_id }
        );
        assert_eq!(bridge.next_index_key::<Item>(0, &after).unwrap(), Empty);
    }

    #[test]
    fn range_and_neighbor_queries_agree_through_the_dynamic_host() {
        use statevec_api::{
            IndexRangeEdge::{Empty, Found},
            TypedTxContext,
        };
        let mut host = item_host();
        let first = create_item(&mut host, 1, 101, 7);
        let last = create_item(&mut host, 2, 102, 7);
        let exact = Item::index_by_owner_status(7, 1);
        let maximum = [255; statevec_model::MAX_CANONICAL_INDEX_KEY_BYTES];
        let oversized = [255; statevec_model::MAX_CANONICAL_INDEX_KEY_BYTES + 1];
        assert_eq!(host.first_index_in_range::<Item>(0, &exact, &exact).unwrap(), Found(first.sys_id));
        assert_eq!(host.last_index_in_range::<Item>(0, &exact, &maximum).unwrap(), Found(last.sys_id));
        let bridge: &mut dyn RuntimeHostContext = &mut host;
        assert_eq!(bridge.first_index_in_range::<Item>(0, &exact, &exact).unwrap(), Found(first.sys_id));
        assert_eq!(bridge.last_index_in_range::<Item>(0, &exact, &maximum).unwrap(), Found(last.sys_id));
        assert_eq!(bridge.last_index_in_range::<Item>(0, &maximum, &[]).unwrap(), Empty);
        assert!(bridge.last_index_in_range::<Item>(0, &[], &oversized).is_err());
        assert!(bridge.first_index_in_range::<Item>(0, &oversized, &[]).is_err());
        assert!(bridge.prev_index_key::<Item>(99, &exact).is_err());
        assert!(bridge.next_index_key::<Item>(99, &exact).is_err());
        assert!(bridge.last_index_in_range::<Item>(99, &maximum, &[]).is_err());
    }

    #[test]
    fn index_scan_visits_one_prefix_in_index_order_up_to_its_cap() {
        let mut host = item_host();
        let first = create_item(&mut host, 1, 101, 7);
        create_item(&mut host, 2, 102, 8);
        let third = create_item(&mut host, 3, 103, 7);
        let prefix = Item::index_by_owner_status_prefix1(7);
        let scan = |host: &TestHost, cap| {
            let mut keys = Vec::new();
            let count = TxReadContext::scan_index_prefix_capped_raw(host, Item::KIND, 0, &prefix, cap, &mut |key| {
                keys.push(key)
            })
            .unwrap();
            (count, keys)
        };
        assert_eq!(scan(&host, 3), (CanonicalIndexCount::Exact(2), vec![first, third]));
        assert_eq!(scan(&host, 2), (CanonicalIndexCount::AtLeast(2), vec![first, third]));
        assert_eq!(scan(&host, 1), (CanonicalIndexCount::AtLeast(1), vec![first]));
        assert!(TxReadContext::scan_index_prefix_capped_raw(&host, Item::KIND, 9, &prefix, 1, &mut |_| ()).is_err());
    }

    #[test]
    fn transaction_unwind_restores_state_before_propagating_the_panic() {
        let mut host = item_host();
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _: Result<(), ()> = host.transaction(|tx| {
                create_item(tx, 1, 101, 7);
                panic!("handler failed");
            });
        }));

        assert!(panic.is_err());
        assert_eq!(host.record_count(), 0);
        assert_eq!(host.read_by_unique_key_id::<Item, _>(1, Item::unique_key_by_external(101), |_| ()), None);
        assert_eq!(create_item(&mut host, 2, 101, 7).sys_id, 1);
    }

    #[test]
    fn typed_plugin_run_checks_payload_before_invoking_the_plugin() {
        let mut host = TestHost::for_plugin(EchoPlugin);
        let result = host.run_with_envelope::<AssetCommand>(1, 0, [0; 7]);

        assert!(result.is_err());
        assert!(host.events().is_empty());
        assert!(host.debug_logs().is_empty());
    }

    #[test]
    fn create_read_update_and_delete_record_by_unique_key() {
        let mut host = TestHost::new(registry());

        let key = host
            .create_typed::<Asset, _>(|asset| {
                asset.init_asset_id(42).set_precision(6);
            })
            .unwrap();
        assert_eq!(key.sys_id, 1);

        let asset = host
            .read_typed_by_unique_key::<Asset, _, _, _>(Asset::unique_key(42), |asset| {
                (asset.asset_id(), asset.precision())
            })
            .unwrap();
        assert_eq!(asset, Some((42, 6)));

        let updated = host
            .update_typed_by_unique_key::<Asset, _, _, _>(Asset::unique_key(42), |asset| {
                asset.set_precision(8);
                8
            })
            .unwrap();
        assert_eq!(updated, Some(8));
        assert_eq!(host.read_typed::<Asset, _, _>(key.sys_id, |asset| asset.precision()).unwrap(), Some(8));

        assert!(host.delete_by_unique_key::<Asset, _>(Asset::unique_key(42)).unwrap());
        assert_eq!(host.record_count(), 0);
    }

    #[test]
    fn duplicate_unique_key_is_rejected() {
        let mut host = TestHost::new(registry());
        host.create_typed::<Asset, _>(|asset| {
            asset.init_asset_id(42).set_precision(6);
        })
        .unwrap();

        let err = host
            .create_typed::<Asset, _>(|asset| {
                asset.init_asset_id(42).set_precision(8);
            })
            .unwrap_err();
        assert!(err.message.contains("duplicate unique key"));
        assert_eq!(host.record_count(), 1);
    }

    #[test]
    fn immutable_key_change_does_not_commit_partial_update() {
        let mut host = TestHost::new(registry());
        host.create_typed::<Asset, _>(|asset| {
            asset.init_asset_id(1).set_precision(6);
        })
        .unwrap();
        host.create_typed::<Asset, _>(|asset| {
            asset.init_asset_id(2).set_precision(8);
        })
        .unwrap();

        let err = RuntimeHostContext::update_typed_by_unique_key_raw(
            &mut host,
            Asset::KIND,
            Asset::unique_key(1).as_slice(),
            &mut |data| {
                data[0..8].copy_from_slice(&2u64.to_le_bytes());
                data[8] = 9;
            },
        )
        .unwrap_err();

        assert!(err.message.contains("immutable field"));
        let asset = host
            .read_typed_by_unique_key::<Asset, _, _, _>(Asset::unique_key(1), |asset| {
                (asset.asset_id(), asset.precision())
            })
            .unwrap();
        assert_eq!(asset, Some((1, 6)));
    }

    #[test]
    fn captures_and_reads_typed_events() {
        let mut host = TestHost::new(registry());
        let payload = AssetCreated::builder().set_asset_id(7).build().expect("fixed-width payload");

        RuntimeHostContextExt::emit_typed_event::<AssetCreated>(&mut host, payload).unwrap();

        assert_eq!(host.events().len(), 1);
        assert_eq!(host.read_event::<AssetCreated, _, _>(0, |event| event.asset_id()), Some(7));
    }

    #[test]
    fn invariant_context_can_iterate_and_read_records() {
        let mut host = TestHost::new(registry());
        host.create_typed::<Asset, _>(|asset| {
            asset.init_asset_id(42).set_precision(6);
        })
        .unwrap();

        let mut keys = Vec::new();
        BusinessInvariantReadContext::for_each_record_key_raw(&host, Asset::KIND, &mut |key| {
            keys.push(key);
        })
        .unwrap();

        assert_eq!(keys.len(), 1);
        let precision =
            read_invariant_by_unique_key::<_, Asset, _, _, _>(&host, Asset::unique_key(42), |asset| asset.precision())
                .unwrap();
        assert_eq!(precision, Some(6));
    }

    struct EchoPlugin;

    impl RuntimePlugin for EchoPlugin {
        fn name(&self) -> &'static str {
            "echo"
        }

        fn schema_registry(&self) -> SchemaRegistry {
            registry()
        }

        fn run_tx(
            &self,
            tx: &mut dyn RuntimeHostContext,
            command: &dyn RuntimeCommandEnvelope,
        ) -> Result<(), RuntimePluginError> {
            statevec_api::sv_debug!(tx, "command_kind={}", command.command_kind());
            tx.emit_typed_event_raw(AssetCreated::KIND, command.payload())
                .map_err(|err| RuntimePluginError::new(err.message))
        }

        fn validate_business_invariants(&self, ctx: &dyn BusinessInvariantReadContext) -> Result<(), String> {
            let mut count = 0;
            ctx.for_each_record_key_raw(Asset::KIND, &mut |_| {
                count += 1;
            })
            .map_err(|err| err.message)?;
            if count == 0 { Err("expected at least one asset".to_string()) } else { Ok(()) }
        }
    }

    #[test]
    fn can_run_plugin_command_payload_and_validate_invariants() {
        let mut host = TestHost::for_plugin(EchoPlugin);

        host.create_typed::<Asset, _>(|asset| {
            asset.init_asset_id(42).set_precision(6);
        })
        .unwrap();
        let payload = 42u64.to_le_bytes();

        host.run_with_envelope::<AssetCommand>(10, 11, payload).unwrap();

        assert_eq!(host.debug_logs(), &["command_kind=9".to_string()]);
        assert_eq!(
            host.last_event_of::<AssetCreated>()
                .map(|event| event.read(|event| event.asset_id())),
            Some(42)
        );
        assert!(host.expect_event::<AssetCreated, _>(|event| event.asset_id() == 42).payload() == payload);
        host.validate_invariants().unwrap();
    }
}

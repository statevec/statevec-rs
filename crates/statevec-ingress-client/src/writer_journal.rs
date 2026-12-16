//! The bytes an application atomically replaces before sending a writer's next original.
use crate::{
    AppliedStreamBatchBinding, BatchClient, BatchClientSettings, BatchHandle, BatchTerminal, ClientError,
    ClientStreamBatch, DeploymentIdentity, Digest32, EntryBinding, MemberResult, RecoveryPosition, StreamCursor,
};
use statevec_frame::recovery_marker::RecoveryMarker;
use statevec_frame::wire::{HEADER_BYTES, WireFormat};
use std::net::SocketAddr;
use std::num::NonZeroU128;

const JOURNAL: WireFormat = WireFormat { magic: *b"SVWJ", number: 1, kinds: &[1, 2, 3] };
const MAX_COMMANDS: usize = statevec_frame::release::BATCH_COMMAND_CEILING as usize;
const MAX_BODY: usize = u32::MAX as usize;

/// The first Ready after a marker includes its exact applied binding. A pending
/// phase contains the one original that startup must reconcile.
#[derive(Debug)]
pub enum WriterJournal {
    #[non_exhaustive]
    Ready { cursor: StreamCursor, recovered_by: Option<AppliedStreamBatchBinding> },
    #[non_exhaustive]
    PendingBatch { cursor: StreamCursor, original: ClientStreamBatch },
    #[non_exhaustive]
    PendingMarker { genesis_identity: Digest32, marker: RecoveryMarker, attempt: ClientStreamBatch, floor: u64 },
}

/// Evidence from a matching Reconcile at its requested floor. Only the ingress
/// owner constructs it, after matching the current connection and request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkerDisplacement {
    genesis_identity: Digest32,
    intent: statevec_frame::ClientStreamBatchCommitment,
    floor: u64,
    applied_index: u64,
}

impl MarkerDisplacement {
    pub(crate) fn observed(handle: BatchHandle, floor: u64, applied_index: u64) -> Self {
        Self { genesis_identity: handle.context.genesis_identity, intent: handle.intent, floor, applied_index }
    }
}

impl WriterJournal {
    pub fn ready(cursor: StreamCursor) -> Self {
        Self::Ready { cursor, recovered_by: None }
    }

    /// A new business original. Persist the returned phase before its first send.
    pub fn begin_batch(&self, original: ClientStreamBatch) -> Result<Self, ClientError> {
        let Self::Ready { .. } = self else { return Err(ClientError::InvalidWriterJournal) };
        let journal = Self::PendingBatch { cursor: self.checked_cursor()?, original };
        journal.checked_cursor()?;
        Ok(journal)
    }

    /// The deployment has stopped the old writer and explicitly declared journal loss.
    pub fn marker_attempt(
        genesis_identity: Digest32,
        marker: RecoveryMarker,
        position: &RecoveryPosition,
    ) -> Result<Self, ClientError> {
        if genesis_identity != position.genesis_identity() {
            return Err(ClientError::ForeignCursor);
        }
        let cursor = StreamCursor::restore(
            genesis_identity,
            position.stream_id(),
            position.next_sequence(),
            position.applied_index(),
        )?;
        Self::at_marker_cursor(cursor, marker)
    }

    fn at_marker_cursor(cursor: StreamCursor, marker: RecoveryMarker) -> Result<Self, ClientError> {
        let command = marker
            .command(cursor.next_sequence())
            .map_err(|source| ClientError::JournalMarker { source })?;
        let attempt = ClientStreamBatch::try_new(cursor.next_input(), vec![command], MAX_BODY, 1)
            .map_err(|(source, _, _)| ClientError::JournalBatch { source })?;
        Ok(Self::PendingMarker { genesis_identity: cursor.genesis_identity(), marker, attempt, floor: cursor.floor() })
    }

    fn checked_cursor(&self) -> Result<StreamCursor, ClientError> {
        match self {
            Self::Ready { cursor, recovered_by } => {
                if recovered_by.is_some_and(|binding| {
                    binding.intent().count() != 1 || binding.intent().stream_id() != cursor.stream_id()
                        || binding.intent().next_sequence() != cursor.next_sequence() || binding.raft_index() > cursor.floor()
                }) {
                    return Err(ClientError::InvalidWriterJournal);
                }
                Ok(*cursor)
            }
            Self::PendingBatch { cursor, original } => {
                if original.first_input() != &cursor.next_input()
                    || original.commands().iter().any(|member| statevec_frame::command::has_recovery_marker_kind(&member.payload_bytes)) {
                    return Err(ClientError::InvalidWriterJournal);
                }
                Ok(*cursor)
            }
            Self::PendingMarker { genesis_identity, marker, attempt, floor } => {
                let first = attempt.first_input();
                let cursor = StreamCursor::restore(*genesis_identity, first.stream_id, first.client_seq, *floor)?;
                let command = marker.command(first.client_seq).map_err(|source| ClientError::JournalMarker { source })?;
                if first != &cursor.next_input() || attempt.commands() != [command] {
                    return Err(ClientError::InvalidWriterJournal);
                }
                Ok(cursor)
            }
        }
    }

    fn pending(&self) -> Result<(StreamCursor, &ClientStreamBatch), ClientError> {
        let original = match self {
            Self::Ready { .. } => return Err(ClientError::InvalidWriterJournal),
            Self::PendingBatch { original, .. } => original,
            Self::PendingMarker { attempt, .. } => attempt,
        };
        Ok((self.checked_cursor()?, original))
    }

    /// Configure delivery of the saved original. A higher observed position raises
    /// only the reconciliation floor. Its sequence cannot replace the saved attempt.
    pub fn delivery_settings(
        &self,
        identity: DeploymentIdentity,
        incarnation: NonZeroU128,
        endpoints: Vec<(u64, SocketAddr)>,
        maximum_commands: u32,
        maximum_frame_bytes: u32,
        maximum_outcome_bytes: u32,
        unavailable_reply_limit: u32,
        recheck: Option<&RecoveryPosition>,
    ) -> Result<BatchClientSettings, ClientError> {
        let (mut cursor, _) = self.pending()?;
        if identity.genesis_identity() != cursor.genesis_identity() {
            return Err(ClientError::ForeignCursor);
        }
        if let Some(position) = recheck {
            if !matches!(self, Self::PendingMarker { .. })
                || position.genesis_identity() != cursor.genesis_identity()
                || position.stream_id() != cursor.stream_id()
                || position.next_sequence() < cursor.next_sequence()
                || position.applied_index() < cursor.floor()
            {
                return Err(ClientError::InvalidWriterJournal);
            }
            cursor = StreamCursor::restore(
                cursor.genesis_identity(),
                cursor.stream_id(),
                cursor.next_sequence(),
                position.applied_index(),
            )?;
        }
        Ok(BatchClientSettings::new(
            identity,
            incarnation,
            cursor,
            endpoints,
            maximum_commands,
            maximum_frame_bytes,
            maximum_outcome_bytes,
            unavailable_reply_limit,
        ))
    }

    /// Reconcile the exact durable original. The journal retains custody if delivery fails.
    pub fn resume(
        &self,
        client: &mut BatchClient,
        committed: Option<EntryBinding>,
    ) -> Result<BatchHandle, ClientError> {
        let (cursor, original) = self.pending()?;
        let session = client.cursor();
        if session.genesis_identity() != cursor.genesis_identity()
            || session.stream_id() != cursor.stream_id()
            || session.next_sequence() != cursor.next_sequence()
            || session.floor() < cursor.floor()
        {
            return Err(ClientError::InvalidWriterJournal);
        }
        let original = ClientStreamBatch::try_new(original.first_input().clone(), original.commands().to_vec(), MAX_BODY, MAX_COMMANDS)
            .map_err(|(source, _, _)| ClientError::JournalBatch { source })?;
        client.try_resume(original, committed).map_err(|refused| refused.reason)
    }

    /// Persist the returned Ready before the next business original. An
    /// inconclusive result leaves this journal in the same pending phase.
    pub fn applied(&self, terminal: &BatchTerminal) -> Result<Self, ClientError> {
        let (cursor, original) = self.pending()?;
        let handle = terminal.handle();
        if handle.context.genesis_identity != cursor.genesis_identity() || handle.intent != original.commitment_v1() {
            return Err(ClientError::InvalidWriterJournal);
        }
        let marker = matches!(self, Self::PendingMarker { .. });
        let (index, recovered_by) = match terminal {
            BatchTerminal::Applied { entry, results, .. } => {
                let binding = if marker {
                    let [MemberResult::Outcome(outcome)] = results.as_slice() else {
                        return Err(ClientError::MarkerBindingRequired);
                    };
                    if outcome.raft_index != entry.index.get() || outcome.raft_term != entry.term.get() {
                        return Err(ClientError::InvalidWriterJournal);
                    }
                    Some(
                        AppliedStreamBatchBinding::new(
                            handle.intent,
                            entry.index.get(),
                            entry.term.get(),
                            entry.digest,
                            outcome.tx_seq,
                            Digest32::new(outcome.tx_chain_hash),
                        )
                        .map_err(|source| ClientError::JournalBinding { source })?,
                    )
                } else {
                    None
                };
                (entry.index.get(), binding)
            }
            BatchTerminal::ExactAppliedResultUnavailable { binding, .. } => {
                if binding.intent() != handle.intent { return Err(ClientError::InvalidWriterJournal); }
                (binding.raft_index(), marker.then_some(*binding))
            }
            BatchTerminal::OutcomeUnknown { .. } | BatchTerminal::NotAdmitted { .. } => {
                return Err(ClientError::InvalidWriterJournal);
            }
        };
        let cursor = StreamCursor::restore(
            cursor.genesis_identity(),
            cursor.stream_id(),
            original.next_sequence(),
            cursor.floor().max(index),
        )?;
        Ok(Self::Ready { cursor, recovered_by })
    }

    /// Replace the attempt only after an applied status has advanced and the
    /// old exact marker has been reconciled at or above that status's index.
    pub fn displaced(&self, position: &RecoveryPosition, proof: &MarkerDisplacement) -> Result<Self, ClientError> {
        let Self::PendingMarker { genesis_identity, marker, attempt, floor } = self else {
            return Err(ClientError::InvalidWriterJournal);
        };
        let first = attempt.first_input();
        if position.genesis_identity() != *genesis_identity
            || position.stream_id() != first.stream_id
            || position.applied_index() < *floor
            || position.next_sequence() <= first.client_seq
            || proof.genesis_identity != *genesis_identity
            || proof.intent != attempt.commitment_v1()
            || proof.floor < position.applied_index()
            || proof.applied_index < proof.floor
        {
            return Err(ClientError::InvalidWriterJournal);
        }
        let cursor = StreamCursor::restore(*genesis_identity, first.stream_id, position.next_sequence(), proof.applied_index)?;
        Self::at_marker_cursor(cursor, *marker)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ClientError> {
        let cursor = self.checked_cursor()?;
        let kind = match self {
            Self::Ready { .. } => 1,
            Self::PendingBatch { .. } => 2,
            Self::PendingMarker { .. } => 3,
        };
        let mut bytes = vec![0; HEADER_BYTES];
        bytes.extend_from_slice(&cursor.genesis_identity().bytes());
        bytes.extend_from_slice(&cursor.stream_id().to_le_bytes());
        bytes.extend_from_slice(&cursor.next_sequence().to_le_bytes());
        bytes.extend_from_slice(&cursor.floor().to_le_bytes());
        match self {
            Self::Ready { recovered_by, .. } => {
                if let Some(binding) = recovered_by {
                    bytes.extend_from_slice(&binding.encode_v1());
                }
            }
            Self::PendingBatch { original, .. } => original
                .append_v1(&mut bytes, MAX_BODY, MAX_COMMANDS)
                .map_err(|source| ClientError::JournalBatch { source })?,
            Self::PendingMarker { marker, attempt, .. } => {
                bytes.extend_from_slice(&marker.encode());
                attempt
                    .append_v1(&mut bytes, MAX_BODY, 1)
                    .map_err(|source| ClientError::JournalBatch { source })?;
            }
        }
        let header = JOURNAL
            .encode(kind, &bytes[HEADER_BYTES..], MAX_BODY)
            .map_err(|source| ClientError::JournalFrame { source })?;
        bytes[..HEADER_BYTES].copy_from_slice(&header);
        Ok(bytes)
    }

    /// Decode an image using the release format limits.
    pub fn decode(bytes: &[u8]) -> Result<Self, ClientError> {
        Self::decode_with_limits(bytes, MAX_BODY.saturating_add(HEADER_BYTES), MAX_COMMANDS)
    }

    /// Decode one whole journal within this deployment's total byte and command limits.
    /// Bound the file read as well when the storage layer supplies the input buffer.
    pub fn decode_with_limits(
        bytes: &[u8],
        maximum_journal_bytes: usize,
        maximum_commands: usize,
    ) -> Result<Self, ClientError> {
        let body_limit = maximum_journal_bytes.checked_sub(HEADER_BYTES).ok_or(ClientError::InvalidLimit)?;
        if !(1..=MAX_COMMANDS).contains(&maximum_commands) {
            return Err(ClientError::InvalidLimit);
        }
        if bytes.len() > maximum_journal_bytes {
            return Err(ClientError::JournalFrame { source: statevec_frame::wire::WireError::BodyTooLarge {
                observed: bytes.len() - HEADER_BYTES, limit: body_limit,
            } });
        }
        let (kind, body) = JOURNAL
            .decode_exact(bytes, body_limit.min(MAX_BODY))
            .map_err(|source| ClientError::JournalFrame { source })?;
        let (prefix, data) = body.split_at_checked(52).ok_or(ClientError::InvalidWriterJournal)?;
        let genesis = Digest32::new(prefix[..32].try_into().expect("fixed journal identity"));
        let id = u32::from_le_bytes(prefix[32..36].try_into().expect("fixed stream"));
        let next = u64::from_le_bytes(prefix[36..44].try_into().expect("fixed sequence"));
        let floor = u64::from_le_bytes(prefix[44..52].try_into().expect("fixed floor"));
        let cursor = StreamCursor::restore(genesis, id, next, floor)?;
        let journal = match kind {
            1 if data.is_empty() => Self::ready(cursor),
            1 => {
                let binding = AppliedStreamBatchBinding::decode_v1(data, 1).map_err(|source| ClientError::JournalBinding { source })?;
                Self::Ready { cursor, recovered_by: Some(binding) }
            }
            2 => {
                let original = ClientStreamBatch::decode_v1(data, data.len(), maximum_commands).map_err(|source| ClientError::JournalBatch { source })?;
                Self::PendingBatch { cursor, original }
            }
            3 => {
                let (id_bytes, original) = data.split_at_checked(17).ok_or(ClientError::InvalidWriterJournal)?;
                let marker = RecoveryMarker::decode(id_bytes).map_err(|source| ClientError::JournalMarker { source })?;
                let attempt = ClientStreamBatch::decode_v1(original, original.len(), 1).map_err(|source| ClientError::JournalBatch { source })?;
                if attempt.first_input() != &cursor.next_input() { return Err(ClientError::InvalidWriterJournal); }
                Self::PendingMarker { genesis_identity: genesis, marker, attempt, floor }
            }
            _ => return Err(ClientError::InvalidWriterJournal),
        };
        journal.checked_cursor()?;
        Ok(journal)
    }
}

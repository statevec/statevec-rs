use super::{ClientError, ClientStreamBatch, Digest32, InputRef, RequestContext, StreamPosition};

/// The stream, next sequence and minimum applied Raft index saved by the writer.
/// The application journals the cursor with its pending original and advances
/// it atomically when it knows the batch applied.
///
/// Start a newly allocated stream with `IngressReadOwner::try_start_stream`.
/// Restore a persisted cursor to resume a writer. Journal loss requires a
/// recovery marker before any further business submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamCursor {
    genesis_identity: Digest32,
    stream_id: statevec_frame::StreamId,
    next_sequence: u64,
    floor: u64,
}

impl StreamCursor {
    /// Restore a cursor the application saved. `floor` is the highest Raft
    /// index at which the writer saw its stream applied, or the open's floor.
    pub fn restore(
        genesis_identity: Digest32,
        stream_id: u32,
        next_sequence: u64,
        floor: u64,
    ) -> Result<Self, ClientError> {
        if genesis_identity.bytes() == [0; 32] {
            return Err(ClientError::InvalidIdentity);
        }
        let stream_id = statevec_frame::StreamId::business(stream_id).ok_or(ClientError::InvalidStream)?;
        if next_sequence == 0 {
            return Err(ClientError::InvalidStream);
        }
        Ok(Self { genesis_identity, stream_id, next_sequence, floor })
    }

    /// The cursor a saved Submit was sent under: its genesis, its first input
    /// and its stream position.
    pub fn of_saved_submit(
        context: &RequestContext,
        position: StreamPosition,
        batch: &ClientStreamBatch,
    ) -> Result<Self, ClientError> {
        let first = batch.first_input();
        Self::restore(
            context.genesis_identity,
            first.stream_id,
            first.client_seq,
            position.floor,
        )
    }

    pub(crate) fn opened(
        genesis_identity: Digest32,
        stream_id: statevec_frame::StreamId,
        floor: u64,
    ) -> Self {
        Self { genesis_identity, stream_id, next_sequence: 1, floor }
    }

    pub const fn genesis_identity(self) -> Digest32 {
        self.genesis_identity
    }

    pub const fn stream_id(self) -> u32 {
        self.stream_id.get()
    }

    /// The first sequence of the writer's next batch.
    pub const fn next_sequence(self) -> u64 {
        self.next_sequence
    }

    /// The least applied Raft index a node must have reached to answer this writer.
    pub const fn floor(self) -> u64 {
        self.floor
    }

    /// The first input of the writer's next batch.
    pub fn next_input(self) -> InputRef {
        InputRef {
            stream_id: self.stream_id.get(),
            client_seq: self.next_sequence,
            request_id: None,
        }
    }
}

/// The applied position observed by a recovery read, scoped to one history and stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPosition {
    genesis_identity: Digest32,
    stream_id: statevec_frame::StreamId,
    next_sequence: u64,
    applied_index: u64,
}

impl RecoveryPosition {
    pub(crate) fn observed(
        genesis_identity: Digest32, stream_id: statevec_frame::StreamId, next_sequence: u64, applied_index: u64,
    ) -> Self {
        Self { genesis_identity, stream_id, next_sequence, applied_index }
    }

    pub const fn genesis_identity(self) -> Digest32 { self.genesis_identity }
    pub const fn stream_id(self) -> u32 { self.stream_id.get() }
    pub const fn next_sequence(self) -> u64 { self.next_sequence }
    pub const fn applied_index(self) -> u64 { self.applied_index }
}

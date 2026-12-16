//! Build a configured Projector: configure -> prepare -> run.
//!
//! Start with [`plugin::ProjectorModule`], [`plugin::ConfiguredProjector`]
//! and [`plugin::PreparedProjector`]. The SDK runs the prepared plugin on its
//! worker with borrowed [`plugin::ProjectorIo`] and joins scoped services.
//! Receiving a complete entry gives a source token, not proof of durability.
//! Persist effects and offset, declare that fact with [`plugin::RaftEntryToken::declare_durable`],
//! then wait for the separate owner decision through [`plugin::PendingDurableOffset`].
//! Latest-state instead enumerates a frozen baseline and confirms its installation.
//! Source attachment, replication, replay and checkpoint selection stay native.
//! [`ConsumeOffset`] supplies a bounded four-field UTF-8 properties codec. On Unix,
//! [`FileOffsetStore`] persists it explicitly; applications report durability
//! separately through [`plugin::ProjectorControlPort::report_durable_offset`].
//! Raw adapters use [`plugin::ffi`].
//!
//! ```
//! use statevec_projector_api::plugin::RaftEntryView;
//! fn transactions(entry: &RaftEntryView<'_>) -> usize { entry.tx_count() }
//! ```
//!
//! A readable source position cannot acknowledge durable work.
//!
//! ```compile_fail,E0308
//! use statevec_projector_api::{SourcePosition, plugin::ProjectorControlPort};
//! fn acknowledge_from_metadata(control: &ProjectorControlPort<'_>, position: SourcePosition) {
//!     control.report_durable_offset(&position);
//! }
//! ```
//!
//! Whole-entry consumption includes empty progress barriers. Receiving an entry
//! does not acknowledge durable processing. Save business effects and the
//! complete offset before declaring its token durable.

mod types;
mod offset;
#[cfg(unix)]
mod offset_file;
pub mod plugin;
/// Types used by application Projectors to configure, receive and confirm work.
pub mod prelude {
    pub use crate::{ConsumeOffset, HistoryMode, SupportedHistoryModes};
    pub use crate::plugin::{
        ConfigureError, ConfiguredProjector, ControlDecision, ControlProgress, Delivery, Offer,
        PendingDurableOffset, PendingSnapshotConfirmation, PreparedProjector, ProjectorConfig,
        ProjectorError, ProjectorIo, ProjectorModule, ProjectorPrepare, SchemaCompatibility, SourceIdentity,
        StartRequest,
    };
}
/// The `log` crate a Projector logs with. The SDK installs the plugin's
/// logger before any author code runs; records reach the node's Projector
/// log. Do not install another logger: its `set_logger` fails.
pub use log;

#[cfg(unix)]
pub use offset_file::{FileOffsetStore, OffsetFileError, OffsetStoreError, OffsetStoreOperation};

pub use offset::{
    ConsumeOffset, ConsumeOffsetError, MAX_OFFSET_PROPERTIES_BYTES, MAX_PROJECTOR_ID_BYTES,
    OffsetField, ProjectorId,
};

pub use types::{
    AppliedBatchIdentity, AppliedTxProgress, HistoryMode, ProjectedEvent, ProjectionContext, ProjectionManifest,
    ProjectorControlRejection, ProjectorStatus, RecordDelta, SourcePosition, StartInstruction, SupportedHistoryModes,
    TxDelta, TxResult,
};
#[doc(inline)]
pub use statevec_frame::read_protocol::ReadLimits;
#[doc(inline)]
pub use statevec_frame::{Digest32, TxChainHash, TxSeq};

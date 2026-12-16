//! Durable public-SDK reference plugin. SQLite mode commits effects and the
//! four offset fields together; file mode uses idempotent DB effects then the
//! default offset file. All control work progresses during idle waits.
#[allow(dead_code, unused_imports)]
#[path = "../../../../crates/statevec/examples/core_bank/schema.rs"]
mod bank_decoder;
use statevec_projector_api::plugin::{StartRequest, *};
use statevec_projector_api::{ProjectorStatus, StartInstruction};
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;
#[path = "store.rs"]
pub(crate) mod store;

pub struct History;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    database_path: PathBuf,
    #[serde(default)]
    offset_path: Option<PathBuf>,
    #[serde(default)]
    status_path: Option<PathBuf>,
    /// Set by the module, never by the configuration.
    #[serde(skip, default = "stored")]
    records: store::Records,
}
fn stored() -> store::Records {
    store::Records::Stored
}
pub struct Prepared {
    store: store::HistoryStore,
    restored: Option<statevec_projector_api::ConsumeOffset>,
    status: Option<std::fs::File>,
    records: store::Records,
}
impl ProjectorModule for History {
    fn decoder_idl() -> &'static [u8] {
        bank_decoder::decoder_idl()
    }
    const SUPPORTED_HISTORY_MODES: SupportedHistoryModes = SupportedHistoryModes::Continuous;
    type Configured = Config;
    fn configure(&self, input: ProjectorConfig<'_>) -> Result<Config, ConfigureError> {
        let config = Config::parse(input, false)?;
        statevec_projector_api::log::info!("configured, database {}", config.database_path.display());
        Ok(config)
    }
}
impl Config {
    /// `lends_state`: the module opts in to the state at its offset and
    /// keeps no record copy (`store::Records::Lent`).
    pub(crate) fn parse(input: ProjectorConfig<'_>, lends_state: bool) -> Result<Config, ConfigureError> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = Config;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("history configuration object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Config, M::Error> {
                serde::Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        let mut decoder = serde_json::Deserializer::from_slice(input.bytes);
        let mut config: Config = serde::Deserializer::deserialize_map(&mut decoder, Object)
            .map_err(|_| ConfigureError::Invalid { code: 1 })?;
        decoder.end().map_err(|_| ConfigureError::Invalid { code: 1 })?;
        for path in std::iter::once(&mut config.database_path)
            .chain(config.offset_path.iter_mut())
            .chain(config.status_path.iter_mut())
        {
            if path.as_os_str().is_empty() {
                return Err(ConfigureError::Invalid { code: 2 });
            }
            if path.is_relative() {
                *path = input.base_dir.join(&*path);
            }
        }
        config.records = if lends_state { store::Records::Lent } else { store::Records::Stored };
        Ok(config)
    }
}
impl ConfiguredProjector for Config {
    type Prepared = Prepared;
    fn prepare(&self, context: ProjectorPrepare<'_>) -> Result<Prepared, ProjectorError> {
        let mut store = store::HistoryStore::open(
            &self.database_path,
            self.offset_path.as_deref(),
            context.cluster_id,
            context.projector_id,
            self.records,
        )
        .map_err(|e| e.failure(ProjectorIoStage::StoreOpen))?;
        let restored = store.load().map_err(|e| e.failure(ProjectorIoStage::StoreRead))?;
        match &restored {
            Some(offset) => statevec_projector_api::log::info!("resuming after durable offset {}", offset.raft_index),
            None => statevec_projector_api::log::info!("starting from genesis"),
        }
        let status = self
            .status_path
            .as_ref()
            .map(std::fs::File::create)
            .transpose()
            .map_err(|e| store::Error::Io(e).failure(ProjectorIoStage::StoreOpen))?;
        Ok(Prepared { store, restored, status, records: self.records })
    }
}

fn progress_report<'io>(
    control: &ProjectorControlPort<'io>,
    report: &mut Option<(PendingDurableOffset<'io>, u64)>,
    stop: &ProjectorStop<'io>,
) -> Result<(), ProjectorError> {
    let Some((pending, raft_index)) = report else {
        return Ok(());
    };
    match pending.progress(control)? {
        ControlProgress::Pending => (),
        ControlProgress::Accepted => {
            // A restarted learner delivers again from its durable offset, so
            // an entry after the last accepted report may be logged twice.
            // Per entry, so `debug`: `info` stays for configure, prepare and
            // resume.
            statevec_projector_api::log::debug!("durable offset {raft_index} accepted");
            *report = None;
        }
        ControlProgress::Rejected(statevec_projector_api::ProjectorControlRejection::OwnerNotRunning)
            if stop.is_stopping()? =>
        {
            *report = None
        }
        ControlProgress::Rejected(_) => return Err(ProjectorError::Application { code: 1101 }),
        ControlProgress::Closed if stop.is_stopping()? => (),
        ControlProgress::Closed => return Err(ProjectorError::Application { code: 1102 }),
    }
    Ok(())
}
const fn failure(code: u32) -> ProjectorError {
    ProjectorError::Application { code }
}
impl Prepared {
    /// Reads the engine state at the saved offset P in place of the entries
    /// up to it, then confirms it. False: the worker is stopping, and nothing
    /// was confirmed. The store saves no part of the state.
    fn install_state(
        &mut self,
        source: &mut ProjectorSource<'_>,
        control: &ProjectorControlPort<'_>,
        stop: &ProjectorStop<'_>,
    ) -> Result<bool, ProjectorError> {
        let restored = self.restored.as_ref().ok_or(failure(1104))?;
        let token = loop {
            match source.next_timeout(Duration::from_millis(10))? {
                Delivery::Snapshot(mut snapshot) => {
                    // The store holds term and index; one that also holds the
                    // applied tx seq and chain hash compares those too.
                    let at = snapshot.info().position;
                    if (at.raft_index, at.raft_term) != (restored.raft_index, restored.raft_term) {
                        return Err(failure(1105));
                    }
                    loop {
                        match snapshot.next_record()? {
                            SnapshotRead::Record(record) => self
                                .store
                                .install(record.key.kind, record.key.sys_id, record.revision, record.bytes)
                                .map_err(|e| e.failure(ProjectorIoStage::StoreWrite))?,
                            SnapshotRead::Progress => (),
                            SnapshotRead::End => break,
                            SnapshotRead::Stop => return Ok(false),
                        }
                    }
                    break snapshot.finish()?;
                }
                Delivery::Empty | Delivery::TimedOut => (),
                Delivery::Stop => return Ok(false),
                Delivery::Disconnected if stop.is_stopping()? => return Ok(false),
                _ => return Err(failure(1104)),
            }
        };
        // A lost reply keeps this token; a repeated offer is accepted again.
        let mut pending = PendingSnapshotConfirmation::new(token);
        loop {
            if stop.is_stopping()? {
                return Ok(false);
            }
            match pending.progress(control)? {
                ControlProgress::Accepted => return Ok(true),
                ControlProgress::Pending => (),
                ControlProgress::Rejected(_) | ControlProgress::Closed if stop.is_stopping()? => return Ok(false),
                ControlProgress::Rejected(_) => return Err(failure(1101)),
                ControlProgress::Closed => return Err(failure(1102)),
            }
            std::thread::park_timeout(Duration::from_millis(10));
        }
    }
}
impl PreparedProjector for Prepared {
    fn start_request(&self) -> StartRequest {
        match (self.records, self.restored.clone()) {
            (store::Records::Lent, Some(offset)) => StartRequest::ContinuousWithState { offset },
            (_, offset) => StartRequest::Continuous { offset },
        }
    }
    fn delivery_limits(&self) -> DeliveryLimits {
        DeliveryLimits::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::new(1024 * 1024).unwrap())
    }
    fn run(mut self, io: ProjectorIo<'_>) -> Result<(), ProjectorError> {
        let instruction = io.start_instruction();
        let ProjectorIoParts { mut source, control, stop, .. } = io.split();
        // The start matches the request: the state comes first, then P + 1.
        let lent_at = match instruction {
            StartInstruction::ContinuousState { target } => {
                if !self.install_state(&mut source, &control, &stop)? {
                    return Ok(());
                }
                Some(target)
            }
            _ => None,
        };
        let mut report = None;
        let mut status_reply: Option<ReplyHandle<'_, ProjectorStatus>> = None;
        let mut observed = None;
        loop {
            if stop.is_stopping()? {
                return Ok(());
            }
            progress_report(&control, &mut report, &stop)?;
            // Poll status even without a entry, and during hot delivery.
            if let Some(reply) = &mut status_reply {
                match reply.poll()? {
                    ReplyPoll::Ready(value) => {
                        let model_index =
                            self.store.model_index().map_err(|e| e.failure(ProjectorIoStage::StoreRead))?;
                        if let ProjectorStatus::Active { durable_raft_index, .. } = value {
                            if durable_raft_index >= model_index && observed != Some(durable_raft_index) {
                                if let Some(file) = &mut self.status {
                                    writeln!(file, "ready {durable_raft_index} {model_index}")
                                        .and_then(|()| file.flush())
                                        .map_err(|e| store::Error::Io(e).failure(ProjectorIoStage::StoreWrite))?;
                                }
                                observed = Some(durable_raft_index);
                            }
                        }
                        status_reply = None;
                    }
                    ReplyPoll::Disconnected => status_reply = None,
                    ReplyPoll::Pending => (),
                }
            }
            if status_reply.is_none() {
                match control.offer_status()? {
                    Offer::Queued(reply) => status_reply = Some(reply),
                    Offer::OwnerQueueFull | Offer::ReplyCapacityExhausted => (),
                    Offer::Closed if stop.is_stopping()? => return Ok(()),
                    Offer::Closed => return Err(ProjectorError::Application { code: 1102 }),
                }
            }
            if report.is_some() {
                std::thread::park_timeout(Duration::from_millis(10));
                continue;
            }
            match source.next_timeout(Duration::from_millis(10))? {
                Delivery::RaftEntry(delivery) => {
                    let token = delivery.token();
                    let entry = store::Entry::read(
                        delivery.view(),
                        token.offset().ok_or(ProjectorError::Application { code: 1103 })?,
                    )?;
                    if lent_at.is_some_and(|p| entry.offset.raft_index <= p) {
                        return Err(failure(1104));
                    }
                    self.store
                        .commit_entry(&entry)
                        .map_err(|e| e.failure(ProjectorIoStage::StoreWrite))?;
                    // No automatic ACK: this assertion follows confirmed save.
                    let restored = self.restored.as_ref().map_or(0, |p| p.raft_index);
                    if entry.offset.raft_index >= restored {
                        let durable = token
                            .declare_durable()
                            .map_err(|_| ProjectorError::Application { code: 1103 })?;
                        statevec_projector_api::log::debug!("reporting durable offset {}", entry.offset.raft_index);
                        report = Some((PendingDurableOffset::new(durable), entry.offset.raft_index));
                    }
                }
                Delivery::Empty | Delivery::TimedOut => (),
                Delivery::Snapshot(_) => return Err(ProjectorError::AbiContract(ProjectorAbiError::InvalidHandle)),
                Delivery::Stop => return Ok(()),
                Delivery::Disconnected => {
                    if stop.is_stopping()? {
                        return Ok(());
                    }
                    return Err(ProjectorError::Application { code: 1103 });
                }
            }
        }
    }
}

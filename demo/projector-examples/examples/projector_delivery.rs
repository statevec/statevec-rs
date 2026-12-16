//! Configured Bank Projector that writes a report for a bounded prefix of history.
#[allow(dead_code, unused_imports)]
#[path = "../../../crates/statevec/examples/core_bank/schema.rs"]
mod bank_decoder;
#[path = "projector_delivery/report.rs"]
mod report;
use report::{consume, Report};
use statevec_projector_api::plugin::*;

/// A runnable public-author example. Its report is a conformance observation,
/// not a durable business store/offset implementation. It exits after a bounded
/// input prefix so the loaded test can examine actual worker retirement.
struct DeliveryModule;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveryConfig { report_path: std::path::PathBuf, frames: u64 }
struct PreparedDelivery { file: std::fs::File, frames: u64 }
impl ProjectorModule for DeliveryModule {
    fn decoder_idl() -> &'static [u8] { bank_decoder::decoder_idl() }
    const SUPPORTED_HISTORY_MODES: SupportedHistoryModes = SupportedHistoryModes::Continuous;
    type Configured = DeliveryConfig;
    fn configure(&self, input: ProjectorConfig<'_>) -> Result<DeliveryConfig, ConfigureError> {
        let mut parsed: DeliveryConfig = serde_json::from_slice(input.bytes).map_err(|_| ConfigureError::Invalid { code: 1 })?;
        if parsed.frames == 0 { return Err(ConfigureError::Invalid { code: 2 }); }
        if parsed.report_path.is_relative() { parsed.report_path = input.base_dir.join(&parsed.report_path); }
        Ok(parsed)
    }
}
impl ConfiguredProjector for DeliveryConfig {
    type Prepared = PreparedDelivery;
    fn prepare(&self, context: ProjectorPrepare<'_>) -> Result<PreparedDelivery, ProjectorError> {
        if context.history_mode != statevec_projector_api::plugin::HistoryMode::Continuous {
            return Err(ProjectorError::Application { code: 1 });
        }
        let file = std::fs::File::create(&self.report_path).map_err(|e| io_failure(e, ProjectorIoStage::StoreOpen))?;
        Ok(PreparedDelivery { file, frames: self.frames })
    }
}
impl PreparedProjector for PreparedDelivery {
    fn start_request(&self) -> statevec_projector_api::plugin::StartRequest { statevec_projector_api::plugin::StartRequest::Continuous { offset: None } }
    fn delivery_limits(&self) -> DeliveryLimits {
        DeliveryLimits::new(std::num::NonZeroUsize::new(1).unwrap(), std::num::NonZeroUsize::new(1024 * 1024).unwrap())
    }
    fn run(mut self, io: ProjectorIo<'_>) -> Result<(), ProjectorError> {
        use std::io::Write;
        let mut report = Report::default();
        let _cut = consume(io.split(), self.frames, &mut report)?;
        // Writing a report does not establish durable effects plus an offset.
        // Do not call report_durable_offset: start_request() truthfully reports None.
        let bytes = serde_json::to_vec(&report).map_err(|_| ProjectorError::Application { code: 7 })?;
        self.file.write_all(&bytes).map_err(|e| io_failure(e, ProjectorIoStage::StoreWrite))
    }
}
fn io_failure(e: std::io::Error, stage: ProjectorIoStage) -> ProjectorError {
    ProjectorError::Io { stage, kind: ProjectorIoKind::from_io(e.kind()), os_code: e.raw_os_error() }
}
statevec_projector_api::export_projector_plugin!(DeliveryModule);

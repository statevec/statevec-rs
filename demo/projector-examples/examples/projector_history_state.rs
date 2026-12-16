//! The history reference consumer with the state option. It keeps no copy of
//! the records: a start from a saved offset reads the engine state that the
//! host lends at that offset, and entries follow from the next index. Only a
//! host that offers `CONTINUOUS_STATE_CAPABILITY` loads it.
#![cfg(unix)]
#[path = "projector_history/plugin.rs"]
mod plugin;
use plugin::{Config, History};
use statevec_projector_api::plugin::*;

pub struct HistoryState;
impl ProjectorModule for HistoryState {
    fn decoder_idl() -> &'static [u8] {
        History::decoder_idl()
    }
    const SUPPORTED_HISTORY_MODES: SupportedHistoryModes = SupportedHistoryModes::Continuous;
    const USES_CONTINUOUS_STATE: bool = true;
    type Configured = Config;
    fn configure(&self, input: ProjectorConfig<'_>) -> Result<Config, ConfigureError> {
        Config::parse(input, true)
    }
}
statevec_projector_api::export_projector_plugin!(HistoryState);

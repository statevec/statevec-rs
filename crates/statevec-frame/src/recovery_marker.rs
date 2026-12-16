//! A host command that establishes a new writer cursor without invoking Core.

use crate::command::{CommandDecoder, CommandPayloadError, encode_envelope};
use crate::{ClientStreamBatch, EngineCommandPayload};

pub use statevec_model::command::RECOVERY_MARKER_COMMAND_KIND;
const TAG: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryMarker([u8; 16]);

impl RecoveryMarker {
    pub const fn from_id(id: [u8; 16]) -> Self {
        Self(id)
    }

    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut id = [0; 16];
        getrandom::fill(&mut id)?;
        Ok(Self(id))
    }

    pub const fn id(self) -> [u8; 16] {
        self.0
    }

    pub fn encode(self) -> [u8; 17] {
        let mut bytes = [TAG; 17];
        bytes[1..].copy_from_slice(&self.0);
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CommandPayloadError> {
        let [TAG, id @ ..] = bytes else { return Err(CommandPayloadError::InvalidRecoveryMarker) };
        id.try_into().map(Self).map_err(|_| CommandPayloadError::InvalidRecoveryMarker)
    }

    pub fn command(self, sequence: u64) -> Result<EngineCommandPayload, CommandPayloadError> {
        encode_envelope(RECOVERY_MARKER_COMMAND_KIND, sequence, 0, &self.encode())
    }
}

/// Ordinary payloads remain opaque at admission. A reserved envelope must
/// describe exactly one recovery attempt on the submitting business stream.
pub fn valid_submission(batch: &ClientStreamBatch) -> bool {
    batch.commands().iter().all(|command| {
        if !crate::command::has_recovery_marker_kind(&command.payload_bytes) {
            return true;
        }
        batch.commands().len() == 1 && !batch.first_input().is_operator()
            && CommandDecoder.decode_envelope(command).is_ok_and(|envelope| envelope.ext_seq == batch.first_input().client_seq)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InputRef;
    use test_case::test_case;

    #[test]
    fn exact_marker_bytes_bind_the_attempt_to_the_stream_and_sequence() {
        let marker = RecoveryMarker::from_id([0xa5; 16]);
        let mut expected = [0xa5; 17];
        expected[0] = 1;
        assert_eq!(marker.encode(), expected);
        assert_eq!(RecoveryMarker::decode(&expected), Ok(marker));
        for size in 0..17 {
            assert_eq!(RecoveryMarker::decode(&expected[..size]), Err(CommandPayloadError::InvalidRecoveryMarker));
        }
        assert_eq!(RecoveryMarker::decode(&[1; 18]), Err(CommandPayloadError::InvalidRecoveryMarker));
        expected[0] = 0;
        assert_eq!(RecoveryMarker::decode(&expected), Err(CommandPayloadError::InvalidRecoveryMarker));
    }

    #[test_case(1, 5, 1, true; "ordinary_single_marker")]
    #[test_case(0, 5, 1, false; "operator")]
    #[test_case(1, 4, 1, false; "wrong_envelope_sequence")]
    #[test_case(1, 5, 2, false; "multiple_markers")]
    fn admission_checks_the_whole_marker_batch(stream_id: u32, sequence: u64, count: usize, accepted: bool) {
        let marker = RecoveryMarker::from_id([0x11; 16]);
        let input = InputRef { stream_id, client_seq: 5, request_id: None };
        let batch = ClientStreamBatch::try_new(input, vec![marker.command(sequence).unwrap(); count], 512, 2).unwrap();
        assert_eq!(valid_submission(&batch), accepted);
    }
}

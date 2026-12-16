//! Checksummed status of a fixed business stream at one member's applied index.
use super::{
    FrameError, PREFIX_BYTES, ReplyObservation, append_context, finish_frame, reply, start_frame, take, take_context,
    verified_body,
};
pub use statevec_frame::stream_batch_protocol::{StreamStatusAnswer, StreamStatusReply, StreamStatusRequest};

pub(super) const OPEN: u16 = 8;
pub(super) const OPEN_REPLY: u16 = 9;
const STREAM_BYTES: usize = 4;
pub(super) const REQUEST_BYTES: usize = PREFIX_BYTES + STREAM_BYTES + 8;
pub(super) const REPLY_BYTES: usize =
    PREFIX_BYTES + STREAM_BYTES + statevec_frame::stream_batch_protocol::REPLY_OBSERVATION_BYTES + 2 + 8;
/// Every open-stream reply has this exact size, header included: a client's
/// frame limit must admit it before the open is sent.
pub const STREAM_STATUS_REPLY_BYTES: usize = REPLY_BYTES;

pub fn encode_stream_status_request(request: &StreamStatusRequest, maximum: usize) -> Result<Vec<u8>, FrameError> {
    let mut bytes = start_frame(REQUEST_BYTES, maximum)?;
    append_context(&mut bytes, &request.context);
    bytes.extend_from_slice(&request.stream_id.get().to_le_bytes());
    bytes.extend_from_slice(&request.min_applied.to_le_bytes());
    finish_frame(bytes, OPEN)
}

pub fn decode_stream_status_request(bytes: &[u8], maximum: usize) -> Result<StreamStatusRequest, FrameError> {
    let (_, body) = verified_body(bytes, maximum, &[OPEN])?;
    open_request_body(body)
}

pub(super) fn open_request_body(mut body: &[u8]) -> Result<StreamStatusRequest, FrameError> {
    let context = take_context(&mut body)?;
    let stream_id = statevec_frame::StreamId::new(u32::from_le_bytes(take(&mut body)?))
        .ok_or(FrameError::InvalidStreamId)?;
    let min_applied = u64::from_le_bytes(take(&mut body)?);
    if !body.is_empty() {
        return Err(FrameError::InvalidLength);
    }
    Ok(StreamStatusRequest { context, stream_id, min_applied })
}

pub fn encode_stream_status_reply(reply: &StreamStatusReply, maximum: usize) -> Result<Vec<u8>, FrameError> {
    check_open_observation(reply.answer, reply.observation)?;
    let (tag, value, next) = match reply.answer {
        StreamStatusAnswer::Status { next_sequence: 0 } => return Err(FrameError::InvalidStreamStatusAnswer),
        StreamStatusAnswer::Status { next_sequence } => (1, 0, next_sequence),
        StreamStatusAnswer::Unavailable => (3, 0, 0),
        StreamStatusAnswer::Refused(reason) => (4, reply::refusal_tag(reason)?, 0),
    };
    let mut bytes = start_frame(REPLY_BYTES, maximum)?;
    append_context(&mut bytes, &reply.context);
    bytes.extend_from_slice(&reply.stream_id.get().to_le_bytes());
    reply::append_observation(&mut bytes, reply.observation)?;
    bytes.extend_from_slice(&next.to_le_bytes());
    bytes.extend_from_slice(&[tag, value]);
    finish_frame(bytes, OPEN_REPLY)
}

/// Whether `bytes` are one checksummed open-stream reply envelope. It
/// chooses a decoder for a connection that carries several reply kinds;
/// the decoder still checks the body.
pub fn is_stream_status_reply(bytes: &[u8]) -> bool {
    let format = statevec_frame::wire::WireFormat { kinds: &[OPEN_REPLY], ..super::INGRESS };
    format.decode_exact(bytes, bytes.len()).is_ok()
}

pub fn decode_stream_status_reply(bytes: &[u8], maximum: usize) -> Result<StreamStatusReply, FrameError> {
    let (_, body) = verified_body(bytes, maximum, &[OPEN_REPLY])?;
    open_reply_body(body)
}

pub(super) fn open_reply_body(mut body: &[u8]) -> Result<StreamStatusReply, FrameError> {
    let context = take_context(&mut body)?;
    let stream_id = statevec_frame::StreamId::new(u32::from_le_bytes(take(&mut body)?))
        .ok_or(FrameError::InvalidStreamId)?;
    let observation = reply::take_observation(&mut body)?;
    let next = u64::from_le_bytes(take(&mut body)?);
    let [tag, value] = take(&mut body)?;
    let answer = match (tag, value, next) {
        (1, 0, 1..) => StreamStatusAnswer::Status { next_sequence: next },
        (3, 0, 0) => StreamStatusAnswer::Unavailable,
        (4, code, 0) => StreamStatusAnswer::Refused(reply::take_refusal(code)?),
        _ => return Err(FrameError::InvalidStreamStatusAnswer),
    };
    if !body.is_empty() {
        return Err(FrameError::InvalidLength);
    }
    check_open_observation(answer, observation)?;
    Ok(StreamStatusReply { context, stream_id, observation, answer })
}

/// An applied answer names the state it was read from; an unavailable one
/// names why, and only an applied answer is free of an unavailable reason.
fn check_open_observation(answer: StreamStatusAnswer, observation: Option<ReplyObservation>) -> Result<(), FrameError> {
    let valid = match answer {
        StreamStatusAnswer::Status { .. } => {
            observation.is_some_and(|observed| observed.unavailable_reason().is_none())
        }
        StreamStatusAnswer::Unavailable => observation.is_some_and(|observed| observed.unavailable_reason().is_some()),
        StreamStatusAnswer::Refused(_) => observation.is_none_or(|observed| observed.unavailable_reason().is_none()),
    };
    if valid { Ok(()) } else { Err(FrameError::InvalidReplyObservation) }
}

#[cfg(test)]
#[path = "ut_stream_batch_open.rs"]
mod tests;

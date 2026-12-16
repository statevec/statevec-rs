use super::super::{
    FrameReader, IngressUnavailableReason, ReadProgress, RequestContext, StreamDirection, StreamFrame, finish_frame,
};
use super::*;
use statevec_frame::Digest32;
use statevec_frame::stream_batch_protocol::BatchSubmitRefusal;
use std::io;
use std::num::{NonZeroU64, NonZeroU128};
use test_case::test_case;

const FRAME_LIMIT: usize = 4096;

fn context() -> RequestContext {
    RequestContext {
        cluster_identity: Digest32::new([1; 32]),
        genesis_identity: Digest32::new([2; 32]),
        execution_lineage: Digest32::new([3; 32]),
        session_incarnation: NonZeroU128::new(4).unwrap(),
        request_id: NonZeroU64::new(5).unwrap(),
    }
}

fn applied_at(index: u64) -> ReplyObservation {
    ReplyObservation::new(3, index, 3, NonZeroU64::new(2), None).unwrap()
}

fn unavailable(reason: IngressUnavailableReason) -> ReplyObservation {
    ReplyObservation::new(3, 50, 3, None, Some(reason)).unwrap()
}

fn reply(observation: Option<ReplyObservation>, answer: StreamStatusAnswer) -> StreamStatusReply {
    StreamStatusReply { context: context(), stream_id: statevec_frame::StreamId::new(9).unwrap(), observation, answer }
}

#[test]
fn an_open_request_round_trips_with_its_floor() {
    let request = StreamStatusRequest { context: context(), stream_id: statevec_frame::StreamId::new(9).unwrap(), min_applied: 70 };
    let bytes = encode_stream_status_request(&request, FRAME_LIMIT).unwrap();
    assert_eq!(bytes.len(), REQUEST_BYTES);
    assert_eq!(decode_stream_status_request(&bytes, FRAME_LIMIT), Ok(request));
    assert!(decode_stream_status_reply(&bytes, FRAME_LIMIT).is_err(), "a request is not a reply");
}

#[test_case(Some(applied_at(12)), StreamStatusAnswer::Status { next_sequence: 1 }; "unused stream")]
#[test_case(Some(applied_at(12)), StreamStatusAnswer::Status { next_sequence: 2 }; "already active")]
#[test_case(Some(unavailable(IngressUnavailableReason::BelowStreamFloor)), StreamStatusAnswer::Unavailable; "below floor")]
#[test_case(None, StreamStatusAnswer::Refused(BatchSubmitRefusal::InvalidInput); "refused unobserved")]
#[test_case(Some(applied_at(12)), StreamStatusAnswer::Refused(BatchSubmitRefusal::IncompatibleContext); "refused observed")]
fn an_open_reply_round_trips(observation: Option<ReplyObservation>, answer: StreamStatusAnswer) {
    let reply = reply(observation, answer);
    let bytes = encode_stream_status_reply(&reply, FRAME_LIMIT).unwrap();
    assert_eq!(bytes.len(), REPLY_BYTES);
    assert_eq!(decode_stream_status_reply(&bytes, FRAME_LIMIT), Ok(reply));
}

/// A valid reply carrying `observation`, whose answer a test may overwrite.
fn carrier(observation: Option<ReplyObservation>) -> Vec<u8> {
    let answer = match observation {
        None => StreamStatusAnswer::Refused(BatchSubmitRefusal::Busy),
        Some(observed) if observed.unavailable_reason().is_some() => StreamStatusAnswer::Unavailable,
        Some(_) => StreamStatusAnswer::Status { next_sequence: 1 },
    };
    encode_stream_status_reply(&reply(observation, answer), FRAME_LIMIT).unwrap()
}

fn with_answer(mut bytes: Vec<u8>, tag: u8, value: u8) -> Vec<u8> {
    let at = bytes.len() - 2;
    bytes[at-8..at].copy_from_slice(&u64::from(tag == 1).to_le_bytes());
    bytes[at..].copy_from_slice(&[tag, value]);
    finish_frame(bytes, OPEN_REPLY).unwrap()
}

// Each answer carries exactly the observation its meaning needs: an applied
// answer names the state it read, an unavailable one names why. The encoder
// and the decoder hold both sides to it.
#[test_case(None, StreamStatusAnswer::Status { next_sequence: 1 }, 1, 0; "opened without its applied state")]
#[test_case(Some(unavailable(IngressUnavailableReason::NotLeader)), StreamStatusAnswer::Status { next_sequence: 2 }, 1, 0; "active while unavailable")]
#[test_case(Some(applied_at(12)), StreamStatusAnswer::Unavailable, 3, 0; "unavailable without a reason")]
#[test_case(None, StreamStatusAnswer::Unavailable, 3, 0; "unavailable unobserved")]
#[test_case(Some(unavailable(IngressUnavailableReason::Draining)), StreamStatusAnswer::Refused(BatchSubmitRefusal::Busy), 4, 2; "refused with a reason")]
fn an_answer_without_its_observation_is_refused(
    observation: Option<ReplyObservation>,
    answer: StreamStatusAnswer,
    tag: u8,
    value: u8,
) {
    assert_eq!(
        encode_stream_status_reply(&reply(observation, answer), FRAME_LIMIT),
        Err(FrameError::InvalidReplyObservation)
    );
    let bytes = with_answer(carrier(observation), tag, value);
    assert_eq!(decode_stream_status_reply(&bytes, FRAME_LIMIT), Err(FrameError::InvalidReplyObservation));
}

#[test_case(0, 0, FrameError::InvalidStreamStatusAnswer; "no answer")]
#[test_case(1, 1, FrameError::InvalidStreamStatusAnswer; "opened with a value")]
#[test_case(2, 1, FrameError::InvalidStreamStatusAnswer; "active with a value")]
#[test_case(3, 1, FrameError::InvalidStreamStatusAnswer; "unavailable with a value")]
#[test_case(4, 0, FrameError::UnsupportedRefusal { observed: 0 }; "refusal code zero")]
#[test_case(5, 0, FrameError::InvalidStreamStatusAnswer; "unassigned answer")]
fn an_unassigned_answer_is_refused(tag: u8, value: u8, expected: FrameError) {
    let bytes = with_answer(carrier(Some(applied_at(12))), tag, value);
    assert_eq!(decode_stream_status_reply(&bytes, FRAME_LIMIT), Err(expected));
}

#[test]
fn an_open_reply_with_trailing_bytes_is_refused() {
    let mut bytes = carrier(Some(applied_at(1)));
    bytes.push(0);
    let bytes = finish_frame(bytes, OPEN_REPLY).unwrap();
    assert_eq!(decode_stream_status_reply(&bytes, FRAME_LIMIT), Err(FrameError::InvalidLength));
}

#[test]
fn opens_travel_only_in_their_direction() {
    let request = StreamStatusRequest { context: context(), stream_id: statevec_frame::StreamId::new(9).unwrap(), min_applied: 0 };
    let reply = reply(Some(applied_at(12)), StreamStatusAnswer::Status { next_sequence: 1 });
    let request_bytes = encode_stream_status_request(&request, FRAME_LIMIT).unwrap();
    let reply_bytes = encode_stream_status_reply(&reply, FRAME_LIMIT).unwrap();
    // One read per poll: header, then body.
    let read = |reader: &mut FrameReader, bytes: &[u8]| {
        let mut wire = io::Cursor::new(bytes.to_vec());
        (0..4)
            .map(|_| reader.poll_request(&mut wire))
            .find(|polled| !matches!(polled, Ok(ReadProgress::Runnable)))
            .unwrap()
    };

    let mut host = FrameReader::new(StreamDirection::Requests, FRAME_LIMIT, 1).unwrap();
    assert_eq!(read(&mut host, &request_bytes).unwrap(), ReadProgress::Frame(StreamFrame::StreamStatus(request)));
    let mut host = FrameReader::new(StreamDirection::Requests, FRAME_LIMIT, 1).unwrap();
    assert!(!matches!(read(&mut host, &reply_bytes), Ok(ReadProgress::Frame(StreamFrame::StreamStatusReply(_)))));

    let mut client = FrameReader::read_replies(FRAME_LIMIT).unwrap();
    assert_eq!(read(&mut client, &reply_bytes).unwrap(), ReadProgress::Frame(StreamFrame::StreamStatusReply(reply)));
    let mut batch_client = FrameReader::batch_replies(FRAME_LIMIT, 1).unwrap();
    assert!(read(&mut batch_client, &reply_bytes).is_err());
}

#[test]
fn every_open_reply_has_its_published_size() {
    let applied =
        encode_stream_status_reply(&reply(Some(applied_at(12)), StreamStatusAnswer::Status { next_sequence: 1 }), FRAME_LIMIT);
    let refused =
        encode_stream_status_reply(&reply(None, StreamStatusAnswer::Refused(BatchSubmitRefusal::Busy)), FRAME_LIMIT);
    assert_eq!((applied.unwrap().len(), refused.unwrap().len()), (STREAM_STATUS_REPLY_BYTES, STREAM_STATUS_REPLY_BYTES));
    let short = encode_stream_status_reply(
        &reply(None, StreamStatusAnswer::Refused(BatchSubmitRefusal::Busy)),
        STREAM_STATUS_REPLY_BYTES - 1,
    );
    assert!(short.is_err(), "a smaller limit cannot carry it");
}

#[test_case(1, 0; "zero status sequence")]
#[test_case(3, 1; "unavailability with a sequence")]
#[test_case(4, 1; "refusal with a sequence")]
fn status_sequence_belongs_only_to_an_applied_answer(tag: u8, next_sequence: u64) {
    let mut bytes = carrier(Some(applied_at(1)));
    let at = bytes.len() - 10;
    bytes[at..at + 8].copy_from_slice(&next_sequence.to_le_bytes());
    bytes[at + 8] = tag;
    let bytes = finish_frame(bytes, OPEN_REPLY).unwrap();
    assert_eq!(decode_stream_status_reply(&bytes, FRAME_LIMIT), Err(FrameError::InvalidStreamStatusAnswer));
}

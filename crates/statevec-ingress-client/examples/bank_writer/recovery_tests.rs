use super::*;
use statevec_ingress_api::stream_batch::{
    BatchSubmitRefusal, HEADER_BYTES, StreamStatusAnswer, StreamStatusReply, Reply, ReplyBinding, ReplyDisposition,
    ReplyObservation, Request, StreamPosition, decode_stream_status_request, decode_request, encode_stream_status_reply,
    encode_reply, request_frame_len,
};
use statevec_frame::outcome::CommitOutcome;
use std::fmt::Write as _;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;
use test_case::test_case;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DepositStart {
    New,
    NewWithRead,
    NewWithRefusedRead,
    Pending,
    PendingAtNextSequence,
    KnownCommit,
}

const PEER_TIMEOUT: Duration = Duration::from_secs(3);

fn sample_path(variable: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).unwrap_or_else(|| panic!("release corpus test requires {variable}")))
}

fn frozen_entry() -> EntryBinding {
    // SHA-256 of the fixture entry "first applied deposit".
    EntryBinding {
        index: NonZeroU64::new(8).unwrap(),
        term: NonZeroU64::new(3).unwrap(),
        digest: EntryDigest::from_untrusted_wire([
            135, 251, 224, 133, 170, 197, 210, 184, 145, 87, 242, 143, 107, 197, 18, 60,
            51, 8, 250, 34, 93, 26, 94, 135, 85, 89, 94, 47, 251, 49, 191, 99,
        ]),
    }
}

fn accept_peer(listener: TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + PEER_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((peer, _)) => {
                peer.set_nonblocking(false).unwrap();
                peer.set_read_timeout(Some(PEER_TIMEOUT)).unwrap();
                peer.set_write_timeout(Some(PEER_TIMEOUT)).unwrap();
                return peer;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::park_timeout(Duration::from_millis(10));
            }
            Err(error) => panic!("writer did not connect to the recovery endpoint: {error}"),
        }
    }
}

fn read_frame(peer: &mut TcpStream) -> Vec<u8> {
    let mut header = [0; HEADER_BYTES];
    peer.read_exact(&mut header).expect("read request header");
    let frame_len = request_frame_len(&header, FRAME_BYTES as usize).expect("bounded request frame");
    let mut frame = header.to_vec();
    frame.resize(frame_len, 0);
    peer.read_exact(&mut frame[HEADER_BYTES..]).expect("read request body");
    frame
}

fn read_recovery_request(peer: &mut TcpStream) -> Request {
    decode_request(&read_frame(peer), FRAME_BYTES as usize, COMMANDS_PER_BATCH as usize)
        .expect("decode recovery request with ingress codec")
}

/// A journal with this pending original and cursor, beside a deployment whose
/// one endpoint is `listener`. Returns the journal directory and the config.
fn writer_at(
    directory: &Path,
    identity: &Identity,
    cursor: SavedCursor,
    pending: Option<Original>,
    listener: &TcpListener,
) -> PathBuf {
    Journal { identity: identity.clone(), cursor, pending, applied: None, last_reconciliation: None }
        .save(directory)
        .unwrap();
    deployment_at(directory, identity, listener)
}

fn deployment_at(directory: &Path, identity: &Identity, listener: &TcpListener) -> PathBuf {
    let config = directory.join("deployment.json");
    let deployment = serde_json::json!({
        "identity": identity,
        "endpoints": [[1, listener.local_addr().unwrap()]],
        "raft_tick_ms": 15,
        "max_outcome_bytes": 256,
    });
    fs::write(&config, serde_json::to_vec(&deployment).unwrap()).unwrap();
    config
}

fn test_identity() -> Identity {
    Identity {
        cluster_identity: "01".repeat(32),
        genesis_identity: "02".repeat(32),
        execution_lineage: "03".repeat(32),
    }
}

fn applied_outcome(entry: EntryBinding) -> CommitOutcome {
    CommitOutcome {
        applied_by: 1,
        tx_seq: 13,
        tx_id: [4; 32],
        tx_chain_hash: [5; 32],
        raft_index: entry.index.get(),
        raft_term: entry.term.get(),
        system_code: 0,
        business_code: 0,
        emitted_event_count: 0,
        inline_events: Vec::new(),
        inline_events_truncated: false,
    }
}

fn assert_saved_deposit(journal: Journal, entry: EntryBinding) {
    assert!(journal.pending.is_none(), "the journal still records the applied deposit as pending");
    assert_eq!(journal.cursor, SavedCursor { next_sequence: 2, floor: 8 });
    let applied = journal.applied.expect("the exact deposit result awaits upstream acknowledgement");
    assert_eq!((applied.entry.binding(), applied.result), (entry, Some(applied_outcome(entry))));
}

fn answer_deposit(
    listener: TcpListener, entry: EntryBinding, start: DepositStart, journal_path: &Path,
) -> (Request, Option<Request>) {
    let mut peer = accept_peer(listener.try_clone().unwrap());
    let first = read_recovery_request(&mut peer);
    let observation = ReplyObservation::new(entry.term.get(), entry.index.get(), entry.term.get(), None, None).unwrap();
    let next = if start == DepositStart::PendingAtNextSequence && matches!(first, Request::Reconcile { .. }) {
        let reply = Reply {
            binding: ReplyBinding::for_request(&first),
            observation: Some(observation),
            disposition: ReplyDisposition::RetryableNext,
        };
        peer.write_all(&encode_reply(&reply, FRAME_BYTES as usize, COMMANDS_PER_BATCH as usize).unwrap()).unwrap();
        Some(read_recovery_request(&mut peer))
    } else {
        None
    };
    let request = next.as_ref().unwrap_or(&first);
    let outcome = applied_outcome(entry);
    let reply = Reply {
        binding: ReplyBinding::for_request(request),
        observation: Some(observation),
        disposition: ReplyDisposition::Completed { entry, results: vec![MemberResult::Outcome(outcome)] },
    };
    let bytes = encode_reply(&reply, FRAME_BYTES as usize, COMMANDS_PER_BATCH as usize).expect("encode completed reply");
    peer.write_all(&bytes).expect("return the frozen commit binding");
    if matches!(start, DepositStart::NewWithRead | DepositStart::NewWithRefusedRead) {
        use statevec_ingress_api::stream_batch::{ReadRecordRef, ReadReplyBody, decode_read_request, encode_read_reply};
        use statevec_ingress_client::{ReadObservation, ReadRefusal, ReadRole};
        let mut reader = accept_peer(listener);
        let read = decode_read_request(&read_frame(&mut reader), FRAME_BYTES as usize, statevec_ingress_client::CLIENT_READ_LIMITS).unwrap();
        assert_eq!(read.keys, [ReadKey::UniqueKey { kind: 1, uk_id: 0, key: 7u64.to_be_bytes().to_vec() }]);
        assert_eq!(read.min_applied_tx_seq, Some(13), "business transaction 13 at Raft index 8");
        let journal_before_reply = serde_json::from_reader(File::open(journal_path).unwrap()).unwrap();
        let observed = ReadObservation::new(3, 8, 3, 8, None, ReadRole::Follower).unwrap();
        let records = [Some(ReadRecordRef { kind: 1, sys_id: 42, revision: 1, data: &[0; 128] })];
        let (observation, body) = if start == DepositStart::NewWithRefusedRead {
            (None, ReadReplyBody::Refused(ReadRefusal::IncompatibleContext))
        } else {
            (Some(observed), ReadReplyBody::Answered { applied_tx_seq: 13, tx_chain_hash: Digest32::new([5; 32]), records: &records })
        };
        reader.write_all(&encode_read_reply(&read.context, observation, body, FRAME_BYTES as usize).unwrap()).unwrap();
        assert_saved_deposit(journal_before_reply, entry);
    }
    assert_eq!(peer.read(&mut [0]).expect("writer must finish after Completed"), 0, "a completed deposit is final");
    (first, next)
}

#[test_case("STATEVEC_BANK_WRITER_JOURNAL"; "canonical")]
#[test_case("STATEVEC_BANK_WRITER_EXTENDED_JOURNAL"; "extended")]
#[ignore = "requires runtime release-1 corpus paths"]
fn a_retired_writer_journal_cannot_resume_a_numeric_stream(sample: &str) {
    let journal_bytes = fs::read(sample_path(sample)).unwrap();
    let frozen: serde_json::Value = serde_json::from_slice(&journal_bytes).unwrap();
    assert!(serde_json::from_value::<Original>(frozen["pending"].clone()).is_err());
    let identity: Identity = serde_json::from_value(frozen["identity"].clone()).unwrap();
    let hex = fs::read_to_string(sample_path("STATEVEC_BANK_WRITER_COMMITMENT")).unwrap();
    let commitment: Vec<_> = (0..hex.trim().len()).step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at+2], 16).unwrap()).collect();
    assert_eq!(statevec_frame::ClientStreamBatchCommitment::decode_v1(&commitment, 1),
        Err(statevec_frame::ClientStreamBatchError::InvalidLength));
    let directory = tempfile::tempdir().unwrap();
    let journal_path = directory.path().join("writer.json");
    fs::write(&journal_path, &journal_bytes).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = deployment_at(directory.path(), &identity, &listener);
    let args = ["recover".to_owned(), config.display().to_string(), directory.path().display().to_string()];
    let refused = run(&args, |_| panic!("a journal without a cursor cannot reach upstream")).unwrap_err();
    assert!(refused.to_string().contains("writer journal needs recovery"), "{refused}");
    assert_eq!(fs::read(&journal_path).unwrap(), journal_bytes);
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);

}

#[test_case(DepositStart::New; "new deposit")]
#[test_case(DepositStart::NewWithRead; "read the deposited account using the applied receipt")]
#[test_case(DepositStart::NewWithRefusedRead; "a refused account read preserves the applied deposit")]
#[test_case(DepositStart::Pending; "pending without a saved binding")]
#[test_case(DepositStart::PendingAtNextSequence; "retryable next permits the same pending original")]
#[test_case(DepositStart::KnownCommit; "known binding")]
fn a_saved_deposit_reconciles_and_a_new_deposit_submits_its_exact_original(start: DepositStart) {
    let directory = tempfile::tempdir().unwrap();
    let journal_path = directory.path().join("writer.json");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let identity = test_identity();
    let entry = frozen_entry();
    let mut original = deposit(1, 7, 10).unwrap();
    if start == DepositStart::KnownCommit {
        original.committed = Some(entry.into());
    }
    let cursor = SavedCursor { next_sequence: 1, floor: 6 };
    let new = matches!(start, DepositStart::New | DepositStart::NewWithRead | DepositStart::NewWithRefusedRead);
    let pending = (!new).then_some(original);
    let config = writer_at(directory.path(), &identity, cursor, pending, &listener);
    let action = match start {
        DepositStart::New => "submit",
        DepositStart::NewWithRead | DepositStart::NewWithRefusedRead => "submit-and-read",
        _ => "recover",
    };
    let mut args = vec![action.to_owned(), config.display().to_string(), directory.path().display().to_string()];
    if new {
        args.extend(["1", "7", "10"].map(str::to_owned));
    }
    let mut requested_acknowledgement = false;
    let (result, (request, next)) = thread::scope(|scope| {
        let endpoint = scope.spawn(|| answer_deposit(listener, entry, start, &journal_path));
        let result = run(&args, |_| {
            requested_acknowledgement = true;
            Ok(0)
        });
        (result, endpoint.join().unwrap())
    });

    assert_eq!(matches!(request, Request::Submit { .. }), new,
        "only a new upstream deposit may start with Submit; first frame for {start:?}: {request:?}");
    if start == DepositStart::PendingAtNextSequence {
        let Some(Request::Submit { batch, .. }) = next else { panic!("RetryableNext permits one submission") };
        assert_eq!(&batch, request.batch(), "the permitted submission carries the exact saved original");
    } else {
        assert!(next.is_none());
    }
    assert_eq!(request.position(), StreamPosition { floor: 6 });
    let mut commitment = String::new();
    for byte in request.batch().commitment_v1().encode_v1() {
        write!(commitment, "{byte:02x}").unwrap();
    }
    // Independent SHA-256 over the numeric-stream deposit.
    assert_eq!(commitment, "09000000010000000000000001000000b74a8b5f538ef9c2562853a746dd374d4e88164d52a83c013460c23239d19026");

    assert_eq!(requested_acknowledgement, start != DepositStart::NewWithRefusedRead, "upstream boundary: {result:?}");
    assert!(result.is_err(), "the applied deposit still awaits acknowledgement");
    let recovered = serde_json::from_reader(File::open(&journal_path).unwrap()).unwrap();
    assert_saved_deposit(recovered, entry);
}

// The upstream releases the next deposit. Until it acknowledges the applied
// result, `submit` is refused and `recover` hands back the saved result
// without asking the cluster again.
#[test]
fn an_applied_result_is_released_by_its_acknowledgement_without_the_cluster() {
    let directory = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let entry = frozen_entry();
    let original = deposit(1, 7, 10).unwrap();
    let config = writer_at(
        directory.path(),
        &test_identity(),
        SavedCursor { next_sequence: 2, floor: 8 },
        None,
        &listener,
    );
    let journal_path = directory.path().join("writer.json");
    let mut journal: Journal = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    journal.applied = Some(AppliedOriginal {
        first: original.first,
        command: original.command,
        entry: entry.into(),
        result: Some(applied_outcome(entry)),
    });
    journal.save(directory.path()).unwrap();
    let awaiting = fs::read(&journal_path).unwrap();
    let invoke = |tail: &[&str], acknowledgement: &'static str| {
        let mut args = vec![String::new(), config.display().to_string(), directory.path().display().to_string()];
        args[0] = tail[0].to_owned();
        args.extend(tail[1..].iter().map(|arg| (*arg).to_owned()));
        run(&args, |reply| {
            reply.push_str(acknowledgement);
            Ok(acknowledgement.len())
        })
    };

    assert!(invoke(&["submit", "2", "7", "10"], "").is_err(), "the next deposit waits for the upstream");
    assert!(invoke(&["recover"], "").is_err(), "no acknowledgement");
    assert_eq!(fs::read(&journal_path).unwrap(), awaiting);
    assert_eq!(invoke(&["recover"], "ack 1\n").unwrap(), ExitCode::SUCCESS);

    let released: Journal = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(released.cursor, SavedCursor { next_sequence: 2, floor: 8 });
    assert!(released.pending.is_none() && released.applied.is_none());
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock, "the cluster was never asked");
}

#[test_case(None; "prior result uncertain")]
#[test_case(Some(frozen_entry()); "commit binding already known")]
fn suspended_writer_stops_and_retains_its_journal(committed: Option<EntryBinding>) {
    let directory = tempfile::tempdir().unwrap();
    let mut original = deposit(1, 128, 255).unwrap();
    original.committed = committed.map(SavedCommit::from);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The writer has already observed index 6 applied.
    let cursor = SavedCursor { next_sequence: 1, floor: 6 };
    let config = writer_at(directory.path(), &test_identity(), cursor, Some(original), &listener);
    let journal_path = directory.path().join("writer.json");
    let original_journal = fs::read(&journal_path).unwrap();
    let args = ["recover".to_owned(), config.display().to_string(), directory.path().display().to_string()];

    let result = thread::scope(|scope| {
        let endpoint = scope.spawn(move || {
            let mut peer = accept_peer(listener);
            let request = read_recovery_request(&mut peer);
            // Recovery carries the pending original's saved floor.
            assert_eq!(request.position(), StreamPosition { floor: 6 });
            let refusal = Reply {
                binding: ReplyBinding::for_request(&request),
                observation: None,
                disposition: ReplyDisposition::Refused(BatchSubmitRefusal::Unrecognized { observed: u8::MAX }),
            };
            peer.write_all(&encode_reply(&refusal, FRAME_BYTES as usize, COMMANDS_PER_BATCH as usize).unwrap())
                .expect("send the correlated future refusal");
            assert_eq!(
                peer.read(&mut [0]).expect("writer must stop within the peer timeout"),
                0,
                "the suspended writer closes its socket without another request"
            );
            request
        });
        let result = run(&args, |_| panic!("a suspended writer cannot acknowledge an outcome"));
        let request = endpoint.join().unwrap();
        assert!(matches!(request, Request::Reconcile { .. }), "recovery starts with Reconcile: {request:?}");
        result
    });

    let failure = result.expect_err("the suspended writer must exit with an error");
    assert!(matches!(
        failure.get_ref().and_then(|cause| cause.downcast_ref::<SessionError>()),
        Some(SessionError(cause)) if matches!(**cause, ClientError::Stopped)
    ));
    assert_eq!(fs::read(&journal_path).unwrap(), original_journal);
}

/// Answer one open of stream 9 from a node that applied index 12.
fn answer_open(listener: TcpListener, answer: StreamStatusAnswer) {
    let mut peer = accept_peer(listener);
    let request = decode_stream_status_request(&read_frame(&mut peer), FRAME_BYTES as usize).expect("an open request");
    assert_eq!((request.stream_id.get(), request.min_applied), (9, 0), "open_new asks any node");
    let reply = StreamStatusReply {
        context: request.context,
        stream_id: request.stream_id,
        observation: Some(ReplyObservation::new(3, 12, 3, None, None).unwrap()),
        answer,
    };
    peer.write_all(&encode_stream_status_reply(&reply, FRAME_BYTES as usize).unwrap())
        .expect("answer the open");
}

#[test]
fn init_opens_the_stream_and_saves_its_cursor_before_any_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = deployment_at(tmp.path(), &test_identity(), &listener);
    let directory = tmp.path().join("writer");
    let args = ["init".to_owned(), config.display().to_string(), directory.display().to_string()];
    let result = thread::scope(|scope| {
        let endpoint = scope.spawn(move || answer_open(listener, StreamStatusAnswer::Status { next_sequence: 1 }));
        let result = run(&args, |_| panic!("init sends no batch"));
        endpoint.join().unwrap();
        result
    });
    assert_eq!(result.unwrap(), ExitCode::SUCCESS);
    let journal: Journal = serde_json::from_reader(File::open(directory.join("writer.json")).unwrap()).unwrap();
    assert_eq!(journal.cursor, SavedCursor { next_sequence: 1, floor: 12 });
    assert!(journal.pending.is_none());
}

#[test]
fn init_of_a_live_stream_writes_no_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = deployment_at(tmp.path(), &test_identity(), &listener);
    let directory = tmp.path().join("writer");
    let args = ["init".to_owned(), config.display().to_string(), directory.display().to_string()];
    let result = thread::scope(|scope| {
        let endpoint = scope.spawn(move || answer_open(listener, StreamStatusAnswer::Status { next_sequence: 2 }));
        let result = run(&args, |_| panic!("init sends no batch"));
        endpoint.join().unwrap();
        result
    });
    let refused = result.unwrap_err();
    assert!(refused.to_string().contains("stream 9 is already active"), "{refused}");
    assert!(!directory.exists(), "a refused open leaves no journal to resume");
}

#[test]
fn a_missing_journal_is_not_replaced_by_an_open() {
    let tmp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let config = deployment_at(tmp.path(), &test_identity(), &listener);
    let directory = tmp.path().join("writer");
    fs::create_dir(&directory).unwrap();
    for action in ["recover", "submit"] {
        let mut args = vec![action.to_owned(), config.display().to_string(), directory.display().to_string()];
        if action == "submit" {
            args.extend(["1", "7", "10"].map(str::to_owned));
        }
        assert!(run(&args, |_| panic!("no journal, no batch")).is_err(), "{action}");
    }
    assert!(!directory.join("writer.json").exists());
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
}

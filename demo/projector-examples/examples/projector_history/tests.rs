use super::plugin::store;
use std::path::PathBuf;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use store::{Change, ConsumeOffsetFields, Entry, Event, HistoryStore};
use test_case::test_case;

fn entry(index: u64, before: Option<&[u8]>, after: &[u8]) -> Entry {
    Entry {
        offset: ConsumeOffsetFields {
            cluster_id: "ab".repeat(32),
            projector_id: "history".into(),
            raft_term: 9,
            raft_index: index,
        },
        events: vec![Event {
            tx_seq: index,
            tx_ordinal: 0,
            event_ordinal: 0,
            event_seq: 1,
            ref_tx_time_ns: 100,
            kind: 1,
            payload: after.to_vec(),
        }],
        changes: vec![Change {
            kind: 1,
            sys_id: 7,
            revision: index,
            before: before.map(Vec::from),
            after: Some(after.to_vec()),
        }],
    }
}
fn open(path: &Path, file: bool) -> HistoryStore {
    HistoryStore::open(
        path,
        file.then(|| path.with_extension("offset")).as_deref(),
        &"ab".repeat(32),
        "history",
        store::Records::Stored,
    )
    .unwrap()
}
fn open_lent(path: &Path, file: bool) -> HistoryStore {
    lent(path, file).unwrap()
}
fn lent(path: &Path, file: bool) -> Result<HistoryStore, store::Error> {
    HistoryStore::open(
        path,
        file.then(|| path.with_extension("offset")).as_deref(),
        &"ab".repeat(32),
        "history",
        store::Records::Lent,
    )
}
/// The table names and the namespace version.
fn layout(store: &HistoryStore) -> (Vec<String>, u32) {
    let tables = store
        .database
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let version = store
        .database
        .query_row("SELECT version FROM namespace", [], |r| r.get(0))
        .unwrap();
    (tables, version)
}
fn lent_tables() -> Vec<String> {
    ["consumer", "entries", "events", "namespace"].map(String::from).to_vec()
}
fn events(store: &HistoryStore) -> Vec<Vec<u8>> {
    store
        .database
        .prepare("SELECT payload FROM events ORDER BY raft_index,tx_ordinal,event_ordinal")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
fn bodies(store: &HistoryStore) -> Vec<Vec<u8>> {
    store
        .database
        .prepare("SELECT body FROM entries ORDER BY raft_index")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
fn record(store: &HistoryStore) -> Vec<u8> {
    store
        .database
        .query_row("SELECT value FROM records WHERE kind=1", [], |r| r.get(0))
        .unwrap()
}

#[test_case(false; "atomic_db_offset")]
#[test_case(true; "default_file_after_effects")]
fn restored_consumer_replays_idempotently_and_applies_the_next_update(file: bool) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let first = entry(1, None, b"a");
    let second = entry(2, Some(b"a"), b"b");
    let mut store = open(&path, file);
    assert!(store.load().unwrap().is_none());
    store.commit_entry(&first).unwrap();
    store.commit_entry(&second).unwrap();
    drop(store);
    let mut restored = open(&path, file);
    assert_eq!(restored.load().unwrap(), Some(second.offset()));
    restored.commit_entry(&first).unwrap();
    assert_eq!(
        restored.load().unwrap(), Some(second.offset()),
        "replaying below P cannot temporarily regress the saved offset"
    );
    assert_eq!(record(&restored), b"b");
    restored.commit_entry(&second).unwrap();
    assert_eq!(events(&restored), [b"a".to_vec(), b"b".to_vec()]);
    restored.commit_entry(&entry(3, Some(b"b"), b"c")).unwrap();
    assert_eq!(record(&restored), b"c");
    assert_eq!(
        events(&restored),
        [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]
    );
    assert_eq!(restored.load().unwrap().unwrap().raft_index, 3);
}

#[test]
fn reopening_an_older_business_backup_refuses_the_newer_file_offset() {
    use statevec_projector_api::plugin::{ProjectorError, ProjectorIoStage};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let backup = root.path().join("stopped-backup.sqlite");
    let first = entry(1, None, b"a");
    let second = entry(2, Some(b"a"), b"b");
    let mut store = open(&path, true);
    store.commit_entry(&first).unwrap();
    drop(store); // Close SQLite's WAL before copying a stopped business backup.
    std::fs::copy(&path, &backup).unwrap();
    let mut store = open(&path, true);
    store.commit_entry(&second).unwrap();
    drop(store);
    let offset_bytes = std::fs::read(path.with_extension("offset")).unwrap();

    std::fs::copy(&backup, &path).unwrap();
    let error = match HistoryStore::open(
        &path,
        Some(&path.with_extension("offset")),
        &"ab".repeat(32),
        "history",
        store::Records::Stored,
    ) {
        Err(error) => error,
        Ok(_) => panic!("offset P must not authorize recovery from a business backup below P"),
    };
    assert!(matches!(error, store::Error::MissingEffects));
    assert!(matches!(
        error.failure(ProjectorIoStage::StoreOpen),
        ProjectorError::Application { code: 1006 }
    ));
    assert_eq!(
        std::fs::read(path.with_extension("offset")).unwrap(), offset_bytes
    );
    let database = rusqlite::Connection::open_with_flags(
        &path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    let model: Vec<u8> = database
        .query_row("SELECT value FROM records WHERE kind=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(model, b"a", "refusal must not repair or reset the business backup");
}

#[test]
fn failed_model_update_rolls_back_effects_and_offset_together() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open(&path, false);
    store.commit_entry(&entry(1, None, b"a")).unwrap();
    let wrong = entry(2, Some(b"wrong"), b"b");
    assert!(matches!(
        store.commit_entry(&wrong),
        Err(store::Error::ModelMismatch)
    ));
    assert_eq!(events(&store), [b"a".to_vec()]);
    assert_eq!(record(&store), b"a");
    assert_eq!(store.load().unwrap().unwrap().raft_index, 1);
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
}

#[test_case(false; "db_transaction_requires_effects")]
#[test_case(true; "file_save_requires_effects")]
fn consumer_cannot_persist_a_position_before_its_business_effects(file: bool) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open(&path, file);
    let offset = entry(1, None, b"a").offset();
    if file {
        assert!(matches!(
            store.persist_model_offset(&offset),
            Err(store::Error::MissingEffects)
        ));
    } else {
        let tx = store.database.transaction().unwrap();
        assert!(matches!(
            HistoryStore::stage_offset(&tx, &offset),
            Err(store::Error::MissingEffects)
        ));
    }
    assert_eq!(store.load().unwrap(), None);
    assert!(events(&store).is_empty());
}

#[test]
fn database_preserves_full_u64_positions_and_refuses_other_namespaces() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut value = entry(u64::MAX, None, b"max");
    value.offset.raft_term = u64::MAX;
    let mut store = open(&path, false);
    store.commit_entry(&value).unwrap();
    drop(store);
    let mut reopened = open(&path, false);
    assert_eq!(reopened.load().unwrap(), Some(value.offset()));
    assert_eq!(reopened.model_index().unwrap(), u64::MAX);
    drop(reopened);
    assert!(matches!(
        HistoryStore::open(&path, None, &"ab".repeat(32), "other", store::Records::Stored),
        Err(store::Error::Namespace)
    ));
    assert_eq!(open(&path, false).load().unwrap(), Some(value.offset()));
}

#[derive(Clone, Copy)]
enum Cut {
    BeforeCommit,
    AfterCommit,
    BeforeFileSave,
}
struct Process(Option<Child>);
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test_case(Cut::BeforeCommit; "kill_with_uncommitted_effects_and_offset")]
#[test_case(Cut::AfterCommit; "kill_after_atomic_commit_before_host_report")]
#[test_case(Cut::BeforeFileSave; "kill_after_effects_before_file_offset")]
fn process_crash_recovers_the_actual_database_and_next_business_result(cut: Cut) {
    let file = matches!(cut, Cut::BeforeFileSave);
    if let Some(path) = std::env::var_os("SV_HISTORY_CRASH_CHILD") {
        let path = PathBuf::from(path);
        let mut store = open(&path, file);
        store.commit_entry(&entry(1, None, b"a")).unwrap();
        let second = entry(2, Some(b"a"), b"b");
        let tx = store
            .database
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        HistoryStore::stage_effects(&tx, &second, true).unwrap();
        if !file {
            HistoryStore::stage_offset(&tx, &second.offset()).unwrap();
        }
        if !matches!(cut, Cut::BeforeCommit) {
            tx.commit().unwrap();
        }
        std::fs::write(path.with_extension("ready"), b"at actual transaction cut").unwrap();
        loop {
            std::thread::park();
        }
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env("SV_HISTORY_CRASH_CHILD", &path)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut child = Process(Some(child));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.with_extension("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "child must reach the real DB cut"
        );
        assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(1));
    }
    child.0.as_mut().unwrap().kill().unwrap();
    assert!(!child.0.take().unwrap().wait().unwrap().success());
    let mut restored = open(&path, file);
    let expected = if matches!(cut, Cut::AfterCommit) {
        2
    } else {
        1
    };
    assert_eq!(restored.load().unwrap().unwrap().raft_index, expected);
    let effects = if matches!(cut, Cut::BeforeCommit) {
        vec![b"a".to_vec()]
    } else {
        vec![b"a".to_vec(), b"b".to_vec()]
    };
    assert_eq!(events(&restored), effects);
    restored.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    restored.commit_entry(&entry(3, Some(b"b"), b"c")).unwrap();
    assert_eq!(
        events(&restored),
        [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]
    );
    assert_eq!(record(&restored), b"c");
}

#[test_case(false; "atomic_db_offset")]
#[test_case(true; "default_file_after_effects")]
fn a_lent_store_keeps_no_records_and_checks_changes_against_the_installed_state(file: bool) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open_lent(&path, file);
    assert_eq!(layout(&store), (lent_tables(), 2));
    // An empty store starts from the first entry with no records.
    store.commit_entry(&entry(1, None, b"a")).unwrap();
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    assert_eq!(store.lent_record(1, 7), Some(&b"b"[..]));
    drop(store);

    let mut store = open_lent(&path, file);
    assert_eq!(store.load().unwrap(), Some(entry(2, None, b"").offset()));
    assert_eq!(store.lent_record(1, 7), None, "a reopened store holds no record until the host lends them");
    store.install(1, 7, 2, b"b").unwrap();
    assert!(matches!(store.install(1, 7, 2, b"b"), Err(store::Error::Conflict)));
    assert!(matches!(store.commit_entry(&entry(3, Some(b"a"), b"c")), Err(store::Error::ModelMismatch)));
    assert_eq!(events(&store), [b"a".to_vec(), b"b".to_vec()], "a refused change writes nothing");
    assert_eq!(store.load().unwrap().unwrap().raft_index, 2);
    assert_eq!(store.lent_record(1, 7), Some(&b"b"[..]));
    // Each change is checked after the earlier ones of its entry.
    let mut third = entry(3, Some(b"b"), b"c");
    third
        .changes
        .push(store::Change { kind: 1, sys_id: 8, revision: 3, before: None, after: Some(b"x".to_vec()) });
    third
        .changes
        .push(store::Change { kind: 1, sys_id: 8, revision: 3, before: Some(b"x".to_vec()), after: None });
    store.commit_entry(&third).unwrap();
    assert_eq!((store.lent_record(1, 7), store.lent_record(1, 8)), (Some(&b"c"[..]), None));
    assert_eq!(store.load().unwrap().unwrap().raft_index, 3);
    assert_eq!(layout(&store), (lent_tables(), 2));
}

#[test_case(false; "atomic_db_offset")]
#[test_case(true; "default_file_after_effects")]
fn an_entry_kept_above_the_lent_state_still_updates_the_records(file: bool) {
    // File mode keeps effects above the saved offset after a crash; the host
    // lends the state at the offset and delivers that entry again.
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open_lent(&path, file);
    store.commit_entry(&entry(1, None, b"a")).unwrap();
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    drop(store);
    let mut store = open_lent(&path, file);
    store.install(1, 7, 1, b"a").unwrap();
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    assert_eq!(store.lent_record(1, 7), Some(&b"b"[..]));
    store.commit_entry(&entry(3, Some(b"b"), b"c")).unwrap();
    assert_eq!(events(&store), [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
}

#[test]
fn a_lent_open_drops_the_records_of_a_stored_store_which_then_refuses_it() {
    use statevec_projector_api::plugin::{ProjectorError, ProjectorIoStage};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open(&path, false);
    store.commit_entry(&entry(1, None, b"a")).unwrap();
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    let (mut tables, version) = layout(&store);
    assert_eq!(version, 1);
    tables.retain(|name| name != "records");
    assert_eq!(tables, lent_tables());
    drop(store);

    let mut store = open_lent(&path, false);
    assert_eq!(layout(&store), (lent_tables(), 2));
    assert_eq!(store.load().unwrap().unwrap().raft_index, 2);
    assert_eq!(events(&store), [b"a".to_vec(), b"b".to_vec()]);
    drop(store);
    for _ in 0..2 {
        let refused = match HistoryStore::open(&path, None, &"ab".repeat(32), "history", store::Records::Stored) {
            Err(error) => error,
            Ok(_) => panic!("a stored open must not read a store without its records"),
        };
        assert!(matches!(refused.failure(ProjectorIoStage::StoreOpen), ProjectorError::Application { code: 1005 }));
    }
    assert_eq!(layout(&open_lent(&path, false)), (lent_tables(), 2));
    assert!(lent(&path, false).is_ok());
}

// A lent open checks the saved offset before it changes anything. Here the
// offset file runs one entry ahead of the stored store: the refused open
// leaves its table, bodies and version, and the stored open still works.
#[test]
fn a_refused_lent_open_leaves_the_stored_store_as_it_was() {
    use statevec_projector_api::plugin::{ProjectorError, ProjectorIoStage};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let mut store = open(&path, true);
    store.commit_entry(&entry(1, None, b"a")).unwrap();
    store.commit_entry(&entry(2, Some(b"a"), b"b")).unwrap();
    let before = (layout(&store), bodies(&store));
    drop(store);
    let ahead = root.path().join("ahead.offset");
    std::fs::copy(path.with_extension("offset"), &ahead).unwrap();
    statevec_projector_api::FileOffsetStore::open(&ahead, &"ab".repeat(32), "history")
        .unwrap()
        .persist_offset(&entry(3, Some(b"b"), b"c").offset())
        .unwrap();
    for _ in 0..2 {
        let refused = match HistoryStore::open(&path, Some(&ahead), &"ab".repeat(32), "history", store::Records::Lent) {
            Err(error) => error,
            Ok(_) => panic!("an offset without its entry must not open"),
        };
        assert!(matches!(refused.failure(ProjectorIoStage::StoreOpen), ProjectorError::Application { code: 1006 }));
    }
    let mut store = open(&path, true);
    assert_eq!((layout(&store), bodies(&store)), before);
    assert_eq!(record(&store), b"b");
    assert_eq!(store.load().unwrap().unwrap().raft_index, 2);
    store.commit_entry(&entry(3, Some(b"b"), b"c")).unwrap();
}

// A lent store keeps no record image: each kept entry is the digest of its
// body. An upgrade turns the stored bodies into the same digests, so either
// store still accepts an exact replay and refuses a different entry.
#[test_case(false; "lent_from_empty")]
#[test_case(true; "upgraded_from_stored")]
fn a_lent_store_keeps_each_entry_as_a_digest_that_detects_a_replay(upgraded: bool) {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite");
    let first = entry(1, None, b"image-one");
    let body = serde_json::to_vec(&first).unwrap();
    let mut store = if upgraded { open(&path, false) } else { open_lent(&path, false) };
    store.commit_entry(&first).unwrap();
    if upgraded {
        assert_eq!(bodies(&store), [body.clone()]);
    }
    drop(store);
    // Each lent open starts with no records in memory, as before the state
    // at a saved offset is installed.
    let mut store = open_lent(&path, false);
    assert_eq!(bodies(&store), [Sha256::digest(&body).to_vec()]);
    store.commit_entry(&first).unwrap();
    assert_eq!(events(&store), [b"image-one".to_vec()], "an exact replay writes nothing");
    drop(store);
    let other = open_lent(&path, false).commit_entry(&entry(1, None, b"image-other"));
    assert!(matches!(other, Err(store::Error::Conflict)), "{other:?}");
}

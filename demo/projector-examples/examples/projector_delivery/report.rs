//! Consume a bounded prefix of Bank history and summarize its business results.
use sha2::{Digest, Sha256};
use statevec_projector_api::plugin::*;

#[repr(C)]
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Report {
    pub frames: u64,
    pub empty: u64,
    pub replay: u64,
    pub transactions: u64,
    pub events: u64,
    pub changes: u64,
    pub mode_checks: u64,
    pub last_index: u64,
    pub last_term: u64,
    pub last_tx_seq: u64,
    pub chain: [u8; 32],
    pub digest: [u8; 32],
}

pub(super) fn consume(
    parts: ProjectorIoParts<'_>,
    count: u64,
    result: &mut Report,
) -> Result<RaftEntryToken, ProjectorError> {
    let ProjectorIoParts { mut source, control: _, services, stop: _, .. } = parts;
    // An actual scoped borrower is joined before its context can retire.
    services.spawn(|stop| {
        while !stop.is_stopping()? {
            std::thread::park_timeout(std::time::Duration::from_micros(200));
        }
        Ok(())
    })?;
    let mut hash = Sha256::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut latest = None;
    while result.frames < count {
        if std::time::Instant::now() >= deadline {
            return Err(ProjectorError::Application { code: 900 });
        }
        match source.next_timeout(std::time::Duration::from_millis(2))? {
            Delivery::RaftEntry(entry) => {
                let view = entry.view();
                result.frames += 1;
                result.empty += u64::from(view.tx_count() == 0);
                result.replay += u64::from(view.context() == statevec_projector_api::ProjectionContext::Replay);
                let position = view.position();
                result.last_index = position.raft_index;
                result.last_term = position.raft_term;
                result.last_tx_seq = position.frontier.applied_tx_seq;
                result.chain = position.frontier.tx_chain_hash;
                for index in 0..view.tx_count() {
                    let tx = view.tx(index)?;
                    let r = tx.result();
                    result.transactions += 1;
                    hash.update(r.tx_seq.to_le_bytes());
                    hash.update(r.ordinal.to_le_bytes());
                    hash.update(r.tx_id.bytes());
                    hash.update(r.tx_chain_hash.bytes());
                    hash.update([r.result_digest_profile]);
                    hash.update(r.result_digest);
                    hash.update(r.system_code.to_le_bytes());
                    hash.update(r.business_code.to_le_bytes());
                    let s = tx.schema_identity();
                    hash.update([s.schema_version.main(), s.schema_version.minor()]);
                    hash.update(s.types_schema_fingerprint);
                    hash.update(s.record_schema_fingerprint);
                    hash.update(s.command_schema_fingerprint);
                    hash.update(s.event_schema_fingerprint);
                    hash.update(tx.ref_tx_time_ns().to_le_bytes());
                    for index in 0..tx.event_count() {
                        let event = tx.event(index)?;
                        result.events += 1;
                        hash.update(event.event_seq.to_le_bytes());
                        hash.update(event.event_kind.to_le_bytes());
                        hash.update((event.payload.len() as u64).to_le_bytes());
                        hash.update(event.payload);
                    }
                    for index in 0..tx.record_delta_count() {
                        result.changes += 1;
                        let (tag, key, revision, before, after) = match tx.record_delta(index)? {
                            RecordDeltaView::Insert { key, revision, after } => (0u8, key, revision, &[][..], after),
                            RecordDeltaView::Update { key, revision, before, after } => {
                                (1, key, revision, before, after)
                            }
                            RecordDeltaView::Delete { key, revision, before } => (2, key, revision, before, &[][..]),
                        };
                        hash.update([tag]);
                        hash.update(key.kind.to_le_bytes());
                        hash.update(key.sys_id.to_le_bytes());
                        hash.update(revision.to_le_bytes());
                        hash.update((before.len() as u64).to_le_bytes());
                        hash.update(before);
                        hash.update((after.len() as u64).to_le_bytes());
                        hash.update(after);
                    }
                }
                latest = Some(entry.token());
            }
            Delivery::Empty | Delivery::TimedOut => {}
            Delivery::Stop | Delivery::Disconnected | Delivery::Snapshot(_) => {
                return Err(ProjectorError::Application { code: 901 });
            }
        }
    }
    result.digest = hash.finalize().into();
    latest.ok_or(ProjectorError::Application { code: 902 })
}

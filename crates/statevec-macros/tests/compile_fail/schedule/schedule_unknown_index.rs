use statevec_macros::record;

#[record(kind = 1, record_len = 64, index(id = 0, name = "due", fields = [due_at_ms]), schedule(index = "expiry"))]
pub struct UnknownScheduleIndex {
    #[field(index = 1)]
    pub due_at_ms: u64,
}

fn main() {}

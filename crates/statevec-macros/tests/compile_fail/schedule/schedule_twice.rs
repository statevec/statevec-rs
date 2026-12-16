use statevec_macros::record;

#[record(
    kind = 1,
    record_len = 64,
    index(id = 0, name = "due", fields = [due_at_ms]),
    index(id = 1, name = "expiry", fields = [expires_at_ms]),
    schedule(index = "due"),
    schedule(index = "expiry")
)]
pub struct TwoBindings {
    #[field(index = 1)]
    pub due_at_ms: u64,
    #[field(index = 2)]
    pub expires_at_ms: u64,
}

fn main() {}

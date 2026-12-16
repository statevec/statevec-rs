use statevec_macros::record;

#[record(kind = 1, record_len = 64, index(id = 0, name = "due", fields = [due_at_ms, order_id]), schedule(index = "due"))]
pub struct TwoFieldScheduleIndex {
    #[field(index = 1)]
    pub order_id: u64,
    #[field(index = 2)]
    pub due_at_ms: u64,
}

fn main() {}

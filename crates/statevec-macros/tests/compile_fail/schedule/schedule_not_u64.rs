use statevec_macros::record;

#[record(kind = 1, record_len = 64, index(id = 0, name = "due", fields = [due_at_s]), schedule(index = "due"))]
pub struct NarrowScheduleField {
    #[field(index = 1)]
    pub due_at_s: u32,
}

fn main() {}

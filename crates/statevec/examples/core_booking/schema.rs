use statevec::prelude::*;

#[schema_module(version = "1.0")]
pub mod booking {
    use super::*;
    /// A seat. `order_id` names the order holding or owning it, 0 when free.
    #[record(kind = 1, record_len = 64, unique_key(id = 0, fields = [seat_id]))]
    pub struct Seat {
        #[field(index = 1, immutable = true)]
        pub seat_id: u64,
        #[field(index = 2)]
        pub order_id: u64,
    }
    /// An order holds its seat until it is paid or its hold expires.
    #[record(kind = 2, record_len = 64, unique_key(id = 0, fields = [order_id]))]
    pub struct Order {
        #[field(index = 1, immutable = true)]
        pub order_id: u64,
        #[field(index = 2, immutable = true)]
        pub seat_id: u64,
        #[field(index = 3)]
        pub paid: u64,
    }
    /// The deadline of an unpaid order. When it fires, the order is cancelled
    /// and the seat freed. Fields 3 to 6 are test probes the callback obeys.
    #[record(
        kind = 3,
        record_len = 80,
        unique_key(id = 0, fields = [order_id]),
        index(id = 0, name = "due", fields = [due_at_ms]),
        schedule(index = "due")
    )]
    pub struct HoldExpiry {
        #[field(index = 1, immutable = true)]
        pub order_id: u64,
        #[field(index = 2)]
        pub due_at_ms: u64,
        /// Refuse with this business code after emitting the release event.
        #[field(index = 3)]
        pub refuse_code: u64,
        /// Insert a reminder with this deadline, which may already be due.
        #[field(index = 4)]
        pub repeat_at_ms: u64,
        /// Panic when the trigger's reference time is exactly this.
        #[field(index = 5)]
        pub panic_at_ns: u64,
        /// Cancel the order but keep the seat held, which the rules refuse.
        #[field(index = 6)]
        pub keep_seat: u64,
    }
    /// A second schedule table: a reminder about an order, any number per
    /// order. Fields 3 to 5 are the same probes as on a hold.
    #[record(kind = 4, record_len = 80, index(id = 0, name = "due", fields = [due_at_ms]), schedule(index = "due"))]
    pub struct Reminder {
        #[field(index = 1)]
        pub order_id: u64,
        #[field(index = 2)]
        pub due_at_ms: u64,
        #[field(index = 3)]
        pub refuse_code: u64,
        #[field(index = 4)]
        pub repeat_at_ms: u64,
        #[field(index = 5)]
        pub panic_at_ns: u64,
    }
    #[command(kind = 1)]
    pub struct Hold {
        #[field(index = 1)]
        pub order_id: u64,
        #[field(index = 2)]
        pub seat_id: u64,
        #[field(index = 3)]
        pub due_at_ms: u64,
        #[field(index = 4)]
        pub refuse_code: u64,
        #[field(index = 5)]
        pub repeat_at_ms: u64,
        #[field(index = 6)]
        pub panic_at_ns: u64,
        #[field(index = 7)]
        pub keep_seat: u64,
    }
    #[command(kind = 2)]
    pub struct Pay {
        #[field(index = 1)]
        pub order_id: u64,
    }
    /// Moves an unpaid order's deadline.
    #[command(kind = 3)]
    pub struct Move {
        #[field(index = 1)]
        pub order_id: u64,
        #[field(index = 2)]
        pub due_at_ms: u64,
    }
    #[command(kind = 4)]
    pub struct Remind {
        #[field(index = 1)]
        pub order_id: u64,
        #[field(index = 2)]
        pub due_at_ms: u64,
        #[field(index = 3)]
        pub refuse_code: u64,
        #[field(index = 4)]
        pub repeat_at_ms: u64,
        #[field(index = 5)]
        pub panic_at_ns: u64,
    }
    /// Reports an order's hold row as the handler reads it.
    #[command(kind = 5)]
    pub struct Inspect {
        #[field(index = 1)]
        pub order_id: u64,
    }
    /// One fired schedule row: its key and the bytes the callback received.
    #[event(kind = 1)]
    pub struct Released {
        #[field(index = 1)]
        pub row_kind: u64,
        #[field(index = 2)]
        pub row_sys_id: u64,
        #[field(index = 3)]
        pub due_at_ms: u64,
        #[field(index = 4)]
        pub fired_at_ns: u64,
        #[field(index = 5)]
        pub row: FixedBytes<56>,
    }
    #[event(kind = 2)]
    pub struct Inspected {
        #[field(index = 1)]
        pub order_id: u64,
        /// 1 when the hold row exists in the handler's read view.
        #[field(index = 2)]
        pub held: u64,
        #[field(index = 3)]
        pub due_at_ms: u64,
    }
}
pub use booking::*;

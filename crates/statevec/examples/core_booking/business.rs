//! Booking semantics: an unpaid order holds a seat until its hold expires.
//! The engine fires due rows of both schedule tables through `run_due`.
use super::booking::*;
use statevec::api::plugin::*;
use statevec::prelude::*;

// Business codes of this example's revision: 1 seat or order taken, 2 unknown
// or settled order, 3 the hold rules. A row's `refuse_code` names any other.
pub const TAKEN: u16 = 1;
pub const UNKNOWN_ORDER: u16 = 2;
pub const RULES: u16 = 3;

fn reject(code: u16) -> CoreTxError {
    CoreTxError::Rejected(BusinessRejectCode::new(code).expect("example rejection code"))
}

pub struct Module;
pub struct Configured(SchemaRegistry);
pub struct Runtime;

impl CoreModule for Module {
    type Configured = Configured;
    fn configure(&self, config: CoreConfig<'_>) -> Result<Configured, ConfigureError> {
        if !config.bytes.is_empty() {
            return Err(ConfigureError::Invalid { code: 1 });
        }
        Ok(Configured(registry()))
    }
}
impl ConfiguredCore for Configured {
    type Runtime = Runtime;
    fn metadata(&self) -> CoreMetadata<'_> {
        CoreMetadata::new("core-booking", "core-booking-v1", &self.0)
    }
    fn create_instance(&self) -> Result<Runtime, CoreCreateError> {
        Ok(Runtime)
    }
}

/// The probes a fired row carries.
struct Probes {
    order_id: u64,
    refuse_code: u64,
    repeat_at_ms: u64,
    panic_at_ns: u64,
}

impl Runtime {
    fn hold(tx: &mut PluginTx<'_>, payload: &[u8]) -> Result<(), CoreTxError> {
        let input = Hold::wrap(payload);
        let (order_id, seat_id) = (input.order_id(), input.seat_id());
        let holder =
            tx.with_read_typed_by_unique_key::<Seat, _, _, _>(Seat::unique_key(seat_id), |seat| seat.order_id())?;
        let ordered = tx
            .with_read_typed_by_unique_key::<Order, _, _, _>(Order::unique_key(order_id), |_| ())?
            .is_some();
        if holder.is_some_and(|holder| holder != 0) || ordered || order_id == 0 {
            return Err(reject(TAKEN));
        }
        if holder.is_some() {
            tx.update_typed_by_unique_key::<Seat, _, _, _>(Seat::unique_key(seat_id), |seat| {
                seat.set_order_id(order_id);
            })?;
        } else {
            tx.create_typed::<Seat, _>(|seat| {
                seat.init_seat_id(seat_id).set_order_id(order_id);
            })?;
        }
        tx.create_typed::<Order, _>(|order| {
            order.init_order_id(order_id).init_seat_id(seat_id);
        })?;
        tx.create_typed::<HoldExpiry, _>(|row| {
            row.init_order_id(order_id)
                .set_due_at_ms(input.due_at_ms())
                .set_refuse_code(input.refuse_code())
                .set_repeat_at_ms(input.repeat_at_ms())
                .set_panic_at_ns(input.panic_at_ns())
                .set_keep_seat(input.keep_seat());
        })?;
        Ok(())
    }

    fn pay(tx: &mut PluginTx<'_>, order_id: u64) -> Result<(), CoreTxError> {
        let paid = tx.update_typed_by_unique_key::<Order, _, _, _>(Order::unique_key(order_id), |order| {
            let unpaid = order.paid() == 0;
            order.set_paid(1);
            unpaid
        })?;
        if paid != Some(true) {
            return Err(reject(UNKNOWN_ORDER));
        }
        tx.delete_by_unique_key::<HoldExpiry, _>(HoldExpiry::unique_key(order_id))?;
        Ok(())
    }

    fn release(tx: &mut PluginTx<'_>, due: &DueRecordRef<'_>) -> Result<(), CoreTxError> {
        let fired_at_ns = tx.ref_tx_time_ns()?;
        let probes = if due.kind() == HoldExpiry::KIND {
            let row = HoldExpiry::wrap(due.data());
            let order_id = row.order_id();
            let seat_id = tx
                .with_read_typed_by_unique_key::<Order, _, _, _>(Order::unique_key(order_id), |order| order.seat_id())?
                .ok_or_else(|| reject(RULES))?;
            tx.delete_by_unique_key::<Order, _>(Order::unique_key(order_id))?;
            if row.keep_seat() == 0 {
                tx.update_typed_by_unique_key::<Seat, _, _, _>(Seat::unique_key(seat_id), |seat| {
                    seat.set_order_id(0);
                })?;
            }
            Probes {
                order_id,
                refuse_code: row.refuse_code(),
                repeat_at_ms: row.repeat_at_ms(),
                panic_at_ns: row.panic_at_ns(),
            }
        } else {
            let row = Reminder::wrap(due.data());
            Probes {
                order_id: row.order_id(),
                refuse_code: row.refuse_code(),
                repeat_at_ms: row.repeat_at_ms(),
                panic_at_ns: row.panic_at_ns(),
            }
        };
        tx.emit_typed_event::<Released>(
            Released::builder()
                .set_row_kind(u64::from(due.kind()))
                .set_row_sys_id(due.key().sys_id)
                .set_due_at_ms(due.due_at_ms())
                .set_fired_at_ns(fired_at_ns)
                .set_row(FixedBytes::new(due.data()).expect("a schedule row fits the event"))
                .build()
                .expect("fixed fields"),
        )?;
        if probes.repeat_at_ms != 0 {
            tx.create_typed::<Reminder, _>(|row| {
                row.set_order_id(probes.order_id).set_due_at_ms(probes.repeat_at_ms);
            })?;
        }
        if probes.panic_at_ns == fired_at_ns {
            panic!("the row asked run_due to panic at {fired_at_ns} ns");
        }
        match u16::try_from(probes.refuse_code) {
            Ok(0) => Ok(()),
            Ok(code) => Err(reject(code)),
            Err(_) => Err(reject(RULES)),
        }
    }

    /// An unpaid order has its hold row and its seat; a seat names an order
    /// for that seat; a hold row names an unpaid order.
    fn rules(&self, view: &dyn CandidateRead) -> Result<(), CoreTxError> {
        let mut orders = Vec::new();
        let mut seats = Vec::new();
        view.for_each_change(&mut |change| {
            let (key, data) = match change {
                CandidateChange::New { key, after } | CandidateChange::Update { key, after, .. } => (key, after),
                CandidateChange::Delete { key, before } => (key, before),
            };
            match key.kind {
                Order::KIND => {
                    let order = Order::wrap(data);
                    orders.push(order.order_id());
                    seats.push(order.seat_id());
                }
                HoldExpiry::KIND => orders.push(HoldExpiry::wrap(data).order_id()),
                Seat::KIND => seats.push(Seat::wrap(data).seat_id()),
                _ => {}
            }
        })?;
        let unique = |kind, key: &[u8]| view.resolve_unique_key_after(kind, 0, key);
        let read = |kind, key: &[u8], visit: &mut dyn FnMut(&[u8])| match unique(kind, key)? {
            Some(sys_id) => view.read_after(RecordKey { kind, sys_id }, visit),
            None => Ok(false),
        };
        for order_id in orders {
            let mut order = None;
            read(Order::KIND, &Order::unique_key(order_id), &mut |data| {
                let row = Order::wrap(data);
                order = Some((row.seat_id(), row.paid() != 0));
            })?;
            let held = unique(HoldExpiry::KIND, &HoldExpiry::unique_key(order_id))?.is_some();
            let consistent = match order {
                None => !held,
                Some((seat_id, paid)) => {
                    let mut holder = None;
                    read(Seat::KIND, &Seat::unique_key(seat_id), &mut |data| {
                        holder = Some(Seat::wrap(data).order_id())
                    })?;
                    held != paid && holder == Some(order_id)
                }
            };
            if !consistent {
                return Err(reject(RULES));
            }
        }
        for seat_id in seats {
            let mut holder = 0;
            read(Seat::KIND, &Seat::unique_key(seat_id), &mut |data| holder = Seat::wrap(data).order_id())?;
            if holder == 0 {
                continue;
            }
            let mut owned = false;
            read(Order::KIND, &Order::unique_key(holder), &mut |data| owned = Order::wrap(data).seat_id() == seat_id)?;
            if !owned {
                return Err(reject(RULES));
            }
        }
        Ok(())
    }
}

impl CoreRuntime for Runtime {
    const TX_INVARIANTS: Option<TxInvariantHook<Self>> = Some(Self::rules);
    const DUE: Option<DueHook<Self>> = Some(|_, tx, due| Self::release(tx, due));
    fn initialize_core(&self, _: &mut PluginTx<'_>, _: &[u8]) -> Result<(), CoreTxError> {
        Ok(())
    }
    fn migrate(&self, _: &mut MigrationTx<'_>, _: CoreVersion, _: &[u8]) -> Result<(), CoreTxError> {
        Err(reject(UNKNOWN_ORDER))
    }
    fn preflight_command(&self, command: &RuntimeCommandRef<'_>) -> Result<(), statevec::model::CommandSchemaError> {
        match command.command_kind() {
            Hold::KIND => Hold::validate_payload(command.payload()),
            Pay::KIND => Pay::validate_payload(command.payload()),
            Move::KIND => Move::validate_payload(command.payload()),
            Remind::KIND => Remind::validate_payload(command.payload()),
            Inspect::KIND => Inspect::validate_payload(command.payload()),
            kind => Err(statevec::model::CommandSchemaError::UnsupportedKind { kind }),
        }
    }
    fn run_tx(&self, tx: &mut PluginTx<'_>, command: &RuntimeCommandRef<'_>) -> Result<(), CoreTxError> {
        match command.command_kind() {
            Hold::KIND => Self::hold(tx, command.payload()),
            Pay::KIND => Self::pay(tx, Pay::wrap(command.payload()).order_id()),
            Move::KIND => {
                let input = Move::wrap(command.payload());
                let moved = tx.update_typed_by_unique_key::<HoldExpiry, _, _, _>(
                    HoldExpiry::unique_key(input.order_id()),
                    |row| {
                        row.set_due_at_ms(input.due_at_ms());
                    },
                )?;
                moved.ok_or_else(|| reject(UNKNOWN_ORDER))
            }
            Remind::KIND => {
                let input = Remind::wrap(command.payload());
                tx.create_typed::<Reminder, _>(|row| {
                    row.set_order_id(input.order_id())
                        .set_due_at_ms(input.due_at_ms())
                        .set_refuse_code(input.refuse_code())
                        .set_repeat_at_ms(input.repeat_at_ms())
                        .set_panic_at_ns(input.panic_at_ns());
                })?;
                Ok(())
            }
            Inspect::KIND => {
                let order_id = Inspect::wrap(command.payload()).order_id();
                let due = tx
                    .with_read_typed_by_unique_key::<HoldExpiry, _, _, _>(HoldExpiry::unique_key(order_id), |row| {
                        row.due_at_ms()
                    })?;
                tx.emit_typed_event::<Inspected>(
                    Inspected::builder()
                        .set_order_id(order_id)
                        .set_held(u64::from(due.is_some()))
                        .set_due_at_ms(due.unwrap_or(0))
                        .build()
                        .expect("fixed fields"),
                )?;
                Ok(())
            }
            kind => Err(CoreTxError::Execution(CoreExecutionError::Schema(CoreSchemaError::UnsupportedKind { kind }))),
        }
    }
}

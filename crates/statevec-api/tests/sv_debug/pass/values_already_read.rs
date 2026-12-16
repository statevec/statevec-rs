use statevec_api::{TypedTxContext, sv_debug};

fn check<Tx: TypedTxContext + ?Sized>(tx: &mut Tx, limit: u64) {
    let time = tx.ref_tx_time_ns();
    sv_debug!(tx, "limit {limit} at {time:?}");
    // The transaction stays usable after the line.
    let _ = tx.ref_tx_time_ns();
}

fn main() {
    let _ = check::<dyn statevec_api::RuntimeHostContext>;
}

use statevec_api::{TypedTxContext, sv_debug};

fn read_in_line<Tx: TypedTxContext + ?Sized>(tx: &mut Tx) {
    sv_debug!(tx, "{:?}", tx.ref_tx_time_ns());
}

fn main() {}

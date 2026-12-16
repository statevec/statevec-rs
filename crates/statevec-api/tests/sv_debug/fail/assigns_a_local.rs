use statevec_api::{TypedTxContext, sv_debug};

fn count<Tx: TypedTxContext + ?Sized>(tx: &mut Tx) {
    let mut n = 0;
    sv_debug!(tx, "{}", { n += 1; n });
}

fn main() {}

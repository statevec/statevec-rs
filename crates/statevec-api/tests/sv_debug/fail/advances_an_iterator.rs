use statevec_api::{TypedTxContext, sv_debug};

fn advance<Tx: TypedTxContext + ?Sized>(tx: &mut Tx, values: Vec<u32>) {
    let mut it = values.into_iter();
    sv_debug!(tx, "{:?}", it.next());
}

fn main() {}

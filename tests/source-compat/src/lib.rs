use statevec::prelude::*;

#[schema_module(version = "1.0")]
pub mod schema {
    use super::*;

    #[record(kind = 1, record_len = 64, unique_key(id = 0, fields = [order_id]),
             index(id = 0, name = "by_account", fields = [account]))]
    pub struct Order {
        #[field(index = 1, immutable = true)]
        pub order_id: u64,
        #[field(index = 2, immutable = true)]
        pub account: u64,
    }

    #[command(kind = 1)]
    pub struct Ping {
        #[field(index = 1)]
        pub value: u64,
    }
}

// Raw adapters also depend on the public names of the callback tables.
// A later SDK can extend a table after its existing fields.
pub mod tables {
    pub use statevec_api::plugin::ffi::{SvCandidate, SvCore, SvMigration, SvTx};
    pub use statevec_projector_api::plugin::ffi::{SvEngineQueryHost, SvProjector, SvProjectorHost, SvProjectorHostQuery};
}

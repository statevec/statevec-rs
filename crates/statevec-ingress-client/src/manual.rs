//! Applications can open SDK-driven sessions with `BatchBackground` and `ReadBackground`.
pub use super::client::{
    BatchClient, BatchConnectIo, BatchDriverStep, BatchDriverWorker, BatchTcpWorker, batch_monotonic_now,
};
#[doc(hidden)]
pub use super::client::{BatchIoWorker, ClientEvent, ClientResult, DrivenClient};
pub use super::read::IngressReadOwner;
pub use statevec_ingress_api::stream_batch::RouteObservation;

/// Cumulative routing discovery activity of one batch client. Use it to see
/// how often slow replies start discovery and how often a successor is found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteDiscoveryCounts {
    /// Probe connections started after a silent exchange.
    pub visits: u64,
    /// Visits that found a writable successor for the pending batch.
    pub successors: u64,
}

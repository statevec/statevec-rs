use crate::{BatchTerminal, DeploymentIdentity, MemberResult};

/// The applied part of a completed write. The transaction sequence is the
/// minimum for a subsequent business read in this deployment.
#[derive(Debug)]
pub struct SubmitReceipt<'a> {
    pub(crate) deployment: DeploymentIdentity,
    tx_seq: u64,
    results: Option<&'a [MemberResult]>,
}

impl<'a> SubmitReceipt<'a> {
    /// Results for the original batch, in command order. An expired result
    /// still has a confirmed transaction sequence.
    pub fn results(&self) -> Option<&'a [MemberResult]> {
        self.results
    }

    pub fn applied_tx_seq(&self) -> u64 {
        self.tx_seq
    }
}

impl BatchTerminal {
    /// Both applied dispositions provide a read floor. A refused or uncertain
    /// original has no application receipt and retains its recovery semantics.
    pub fn receipt(&self) -> Option<SubmitReceipt<'_>> {
        let (tx_seq, results) = match self {
            Self::Applied { results, .. } => (results.last()?.tx_seq(), Some(results.as_slice())),
            Self::ExactAppliedResultUnavailable { binding, .. } => (binding.engine_end_tx_seq(), None),
            Self::NotAdmitted { .. } | Self::OutcomeUnknown { .. } => return None,
        };
        let context = self.handle().context;
        Some(SubmitReceipt {
            deployment: DeploymentIdentity::new(context.cluster_identity, context.genesis_identity, context.execution_lineage),
            tx_seq,
            results,
        })
    }
}

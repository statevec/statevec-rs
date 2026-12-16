use crate::release::{DECLARATION_FORMAT, MAX_CORE_REVISION_BYTES, PROTOCOL_NUMBER};
use serde::Serialize;
use statevec_model::SchemaIdentity;

/// The execution revision must be nonempty, at most 4096 UTF-8 bytes and free of NUL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidExecutionRevision;

impl InvalidExecutionRevision {
    /// Check the execution revision accepted by declaration writers and readers.
    pub fn check(revision: &str) -> Result<(), Self> {
        if revision.is_empty() || revision.contains('\0') || revision.len() > MAX_CORE_REVISION_BYTES {
            return Err(Self);
        }
        Ok(())
    }
}

impl std::fmt::Display for InvalidExecutionRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("expected 1 to 4096 UTF-8 bytes with no NUL in the Core execution revision")
    }
}

impl std::error::Error for InvalidExecutionRevision {}

/// Build the JSON-serializable declaration used by `sv-package pack`.
/// Pass the registry's identity and the revision and invariants returned by the configured Core.
pub fn core_declaration(
    schema: SchemaIdentity,
    execution_revision: &str,
    has_tx_invariants: bool,
) -> Result<impl Serialize + '_, InvalidExecutionRevision> {
    InvalidExecutionRevision::check(execution_revision)?;
    #[derive(Serialize)]
    struct Schema {
        version: String,
        types: String,
        records: String,
        commands: String,
        events: String,
    }
    #[derive(Serialize)]
    struct Declaration<'a> {
        format_type: &'static str,
        format_version: u16,
        schema_identity: Schema,
        execution_revision: &'a str,
        has_tx_invariants: bool,
    }
    Ok(Declaration {
        format_type: DECLARATION_FORMAT,
        format_version: PROTOCOL_NUMBER,
        schema_identity: Schema {
            version: hex(&schema.schema_version.to_bytes()),
            types: hex(&schema.types_schema_fingerprint),
            records: hex(&schema.record_schema_fingerprint),
            commands: hex(&schema.command_schema_fingerprint),
            events: hex(&schema.event_schema_fingerprint),
        },
        execution_revision,
        has_tx_invariants,
    })
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|&b| [char::from(DIGITS[usize::from(b >> 4)]), char::from(DIGITS[usize::from(b & 15)])]).collect()
}

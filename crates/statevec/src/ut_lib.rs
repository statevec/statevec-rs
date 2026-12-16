use super::*;

#[derive(EnumU8)]
#[repr(u8)]
enum Side {
    Buy = 1,
    Sell = 2,
}

#[schema_module(version = "1.0")]
mod schema {
    use super::*;

    #[record(kind = 1, record_len = 64, unique_key(id = 0, fields = [id]))]
    pub struct Order {
        #[field(index = 1, immutable)]
        pub id: u64,
        #[field(index = 2, enum_u8)]
        pub side: Side,
    }

    #[command(kind = 1)]
    pub struct PlaceOrder {
        #[field(index = 1)]
        pub id: u64,
    }

    #[event(kind = 1)]
    pub struct OrderPlaced {
        #[field(index = 1)]
        pub id: u64,
    }
}

#[test]
fn prelude_exposes_public_model_api_and_macros() {
    assert_eq!(schema::SCHEMA_VERSION, Version::new(1, 0));
    let identity: SchemaIdentity = schema::schema_identity();
    assert_eq!(identity.schema_version, schema::SCHEMA_VERSION);
}

#[allow(dead_code)]
#[path = "../examples/core_bank/schema.rs"]
mod bank_example;

/// A schema without a schedule binding keeps its release IDL bytes and
/// identity. Answers computed at 766e948b4, before bindings existed.
#[test]
fn bank_example_without_a_binding_keeps_its_idl_and_identity() {
    let registry = bank_example::registry();
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let identity = registry.identity();
    assert!(registry.schedule_bindings().is_empty());
    assert_eq!(
        hex(&registry.canonical_idl_sha256()),
        "6e25d498d34d475949cb83c0ee8a92b08cd73e198344bfe375220bee55b16f7e"
    );
    assert_eq!(
        [
            hex(&identity.schema_version.to_bytes()),
            hex(&identity.types_schema_fingerprint),
            hex(&identity.record_schema_fingerprint),
            hex(&identity.command_schema_fingerprint),
            hex(&identity.event_schema_fingerprint),
        ],
        [
            "0100",
            "25232284e49cf2cbe49cf2cb25232284",
            "26db02242b73aa67e7e8ca0dda898159",
            "c68f42ae230bfd605f68963eb80c9da2",
            "701d3e09a2fb257c05c287f2bf2a95c8",
        ]
    );
}

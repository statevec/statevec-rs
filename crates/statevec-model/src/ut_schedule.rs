// Copyright 2026 Jumpex Technology.
// SPDX-License-Identifier: Apache-2.0

//! Schedule bindings on hand-built definitions: registry validation, the IDL
//! round trip and the schema identity. The macro path is in statevec-macros.

use crate::idl::SchemaIdlError;
use crate::{
    CanonicalIndexDefinition, FieldDefinition, FieldLocation, FieldType, KeyBytes, RecordDefinition, ScheduleBinding,
    ScheduleBindingError, ScheduleDefinition, SchemaRegistry, Version,
};
use test_case::test_case;

const fn field(name: &'static str, field_index: u32, offset: u32, ty: FieldType, len: u32) -> FieldDefinition {
    FieldDefinition {
        name,
        field_index,
        offset,
        ty,
        len,
        rust_type_name: if len == 8 { "u64" } else { "u32" },
        enum_type_name: None,
        decimal_scale: None,
        semantic: None,
        immutable: false,
    }
}

const FIELDS: &[FieldDefinition] = &[
    field("order_id", 1, 0, FieldType::U64, 8),
    field("due_at_ms", 2, 8, FieldType::U64, 8),
    field("created_at_ms", 3, 16, FieldType::U64, 8),
    field("attempts", 4, 24, FieldType::U32, 4),
];
const DUE_LOCATION: FieldLocation = FieldLocation { field_index: 2, offset: 8, len: 8 };
const CREATED_LOCATION: FieldLocation = FieldLocation { field_index: 3, offset: 16, len: 8 };

const fn index(id: u8, name: &'static str, fields: &'static [&'static str]) -> CanonicalIndexDefinition {
    CanonicalIndexDefinition { id, name, encode: None, fields }
}

/// The hand-written encoder the contract warns about: little-endian bytes put
/// 256 before 255, unlike the standard big-endian encoding.
fn little_endian_due(data: &[u8]) -> KeyBytes {
    KeyBytes::from_slice(&data[8..16])
}

const TWO_INDEXES: &[CanonicalIndexDefinition] =
    &[index(0, "due", &["due_at_ms"]), index(1, "created", &["created_at_ms"])];
const TWO_FIELD_INDEX: &[CanonicalIndexDefinition] = &[index(0, "due", &["due_at_ms", "order_id"])];
const U32_INDEX: &[CanonicalIndexDefinition] = &[index(0, "attempts", &["attempts"])];
const NATIVE_INDEX: &[CanonicalIndexDefinition] =
    &[CanonicalIndexDefinition { encode: Some(little_endian_due), ..index(0, "due", &["due_at_ms"]) }];

const fn bound(index_id: u8) -> Option<ScheduleDefinition> {
    Some(ScheduleDefinition { index_id })
}

const DEADLINE: RecordDefinition = RecordDefinition {
    kind: 3,
    name: "OrderDeadline",
    data_size: 32,
    version: 1,
    unique_keys: &[],
    canonical_indexes: TWO_INDEXES,
    fields: FIELDS,
    reserved_fields: &[],
    schedule: bound(0),
};

fn registry(records: &[RecordDefinition]) -> Result<SchemaRegistry, SchemaIdlError> {
    SchemaRegistry::try_new(Version::new(1, 0), records, &[], &[], &[])
}

#[test]
fn bindings_resolve_to_the_deadline_field_in_kind_order() {
    let hold = RecordDefinition { kind: 1, name: "Hold", schedule: bound(1), ..DEADLINE };
    let ordinary = RecordDefinition { kind: 2, name: "Order", schedule: None, ..DEADLINE };

    let registry = registry(&[DEADLINE, ordinary, hold]).unwrap();

    assert_eq!(
        registry.schedule_bindings(),
        [
            ScheduleBinding { kind: 1, index_id: 1, due_field: CREATED_LOCATION },
            ScheduleBinding { kind: 3, index_id: 0, due_field: DUE_LOCATION },
        ]
    );
}

// INV-CN-SCHEDULE-SELECTION: the binding is sealed on one u64 canonical index
// with the standard encoding. Two bindings on one record cannot be expressed:
// the definition holds one, the IDL object one key, and the macro refuses a
// second attribute.
#[test_case(TWO_INDEXES, 2, ScheduleBindingError::UnknownIndex; "missing_index")]
#[test_case(TWO_FIELD_INDEX, 0, ScheduleBindingError::FieldCount { count: 2 }; "index_with_two_fields")]
#[test_case(U32_INDEX, 0, ScheduleBindingError::FieldType { ty: FieldType::U32 }; "non_u64_field")]
#[test_case(NATIVE_INDEX, 0, ScheduleBindingError::NativeEncoder; "native_encoder")]
fn registry_build_refuses_an_invalid_binding(
    canonical_indexes: &'static [CanonicalIndexDefinition],
    index_id: u8,
    reason: ScheduleBindingError,
) {
    let record = RecordDefinition { canonical_indexes, schedule: bound(index_id), ..DEADLINE };
    assert_eq!(registry(&[record]).unwrap_err(), SchemaIdlError::ScheduleBinding { kind: 3, reason });
}

#[test]
fn idl_round_trip_keeps_the_binding_and_the_identity() {
    let native = registry(&[DEADLINE]).unwrap();
    let json = native.to_idl_json();
    let document: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(document["records"][0]["schedule"], serde_json::json!({ "index": "due" }));

    let imported = SchemaRegistry::from_idl_json(&json).unwrap();

    assert_eq!(imported.schedule_bindings(), native.schedule_bindings());
    assert_eq!(imported.try_get(3).unwrap().schedule, bound(0));
    assert_eq!(imported.identity(), native.identity());
    assert_eq!(imported.to_canonical_idl_bytes(), native.to_canonical_idl_bytes());
}

#[test]
fn idl_binding_must_name_a_declared_index() {
    let json = registry(&[DEADLINE]).unwrap().to_idl_json();
    let renamed = json.replacen(r#""index": "due""#, r#""index": "expiry""#, 1);
    assert_ne!(renamed, json, "fixture names the schedule index once in the IDL text");

    assert_eq!(
        SchemaRegistry::from_idl_json(&renamed).unwrap_err(),
        SchemaIdlError::ScheduleBinding { kind: 3, reason: ScheduleBindingError::UnknownIndex }
    );
}

#[test_case(&[RecordDefinition { schedule: None, ..DEADLINE }], &[DEADLINE]; "added_or_removed")]
#[test_case(&[DEADLINE], &[RecordDefinition { schedule: bound(1), ..DEADLINE }]; "moved_to_another_index")]
#[test_case(
    &[DEADLINE, RecordDefinition { kind: 1, name: "Hold", schedule: None, ..DEADLINE }],
    &[RecordDefinition { schedule: None, ..DEADLINE }, RecordDefinition { kind: 1, name: "Hold", ..DEADLINE }];
    "moved_to_another_record"
)]
fn binding_changes_change_only_the_record_fingerprint(before: &[RecordDefinition], after: &[RecordDefinition]) {
    let (before, after) = (registry(before).unwrap().identity(), registry(after).unwrap().identity());
    assert_ne!(before.record_schema_fingerprint, after.record_schema_fingerprint);
    assert_eq!(
        (before.schema_version, before.command_schema_fingerprint, before.event_schema_fingerprint),
        (after.schema_version, after.command_schema_fingerprint, after.event_schema_fingerprint)
    );
}

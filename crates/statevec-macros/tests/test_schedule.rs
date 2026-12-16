// Copyright 2026 Jumpex Technology.
// SPDX-License-Identifier: Apache-2.0

//! A schedule binding declared through `#[record]`. The invalid forms are
//! compile-fail cases under `compile_fail/schedule`.
use statevec::macros::{record, schema_module};
use statevec_model::{KeyBytes, RecordSchema, SchemaRegistry};
use test_case::test_case;

#[schema_module(version = "1.0")]
mod booking {
    use super::*;

    #[record(kind = 3, record_len = 64,
        unique_key(id = 0, fields = [order_id]),
        index(id = 0, name = "by_reason", fields = [reason]),
        index(id = 1, name = "due", fields = [due_at_ms]),
        schedule(index = "due"))]
    pub struct OrderDeadline {
        #[field(index = 1, immutable = true)]
        pub order_id: u64,
        #[field(index = 2)]
        pub reason: u8,
        #[field(index = 3)]
        pub due_at_ms: u64,
    }
}

use booking::OrderDeadline;

fn due_offset() -> u32 {
    OrderDeadline::definition().field_by_name("due_at_ms").unwrap().offset
}

#[test]
fn declared_schedule_names_the_due_index() {
    let definition = OrderDeadline::definition();
    let schedule = definition.schedule.expect("OrderDeadline declares a schedule");
    let index = definition
        .canonical_indexes
        .iter()
        .find(|index| index.id == schedule.index_id)
        .unwrap();
    assert_eq!(index.name, "due");
    assert_eq!(index.fields, ["due_at_ms"]);
}

fn due_key(registry: &SchemaRegistry, due_at_ms: u64) -> KeyBytes {
    let mut data = vec![0; OrderDeadline::definition().data_size as usize];
    let offset = due_offset() as usize;
    data[offset..offset + 8].copy_from_slice(&due_at_ms.to_le_bytes());
    registry.encode_canonical_index(OrderDeadline::KIND, 1, &data).unwrap()
}

/// A little-endian encoder would put 256 (`00 01 ..`) before 255 (`ff 00 ..`);
/// the standard encoding orders them numerically on every registry path.
#[test_case(booking::registry(); "native_schema")]
#[test_case(SchemaRegistry::with_records(booking::SCHEMA_VERSION, &[*OrderDeadline::definition()]); "rebuilt_registry")]
#[test_case(SchemaRegistry::from_idl_json(&booking::registry().to_idl_json()).unwrap(); "imported_from_idl")]
fn deadlines_255_and_256_order_numerically(registry: SchemaRegistry) {
    assert!(due_key(&registry, 255) < due_key(&registry, 256));
    assert_eq!(due_key(&registry, 256).as_slice(), due_key(&booking::registry(), 256).as_slice());
    assert_eq!(registry.schedule_bindings(), booking::registry().schedule_bindings());
    assert_eq!(registry.identity(), booking::registry().identity());
}

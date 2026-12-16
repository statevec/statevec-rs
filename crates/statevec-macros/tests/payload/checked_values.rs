use super::*;
use test_case::test_case;

#[statevec::macros::record(kind = 35, record_len = 64)]
struct CheckedRecord {
    #[field(index = 1, enum_u8)]
    status: FillStatus,
    #[field(index = 2)]
    symbol: FixedBytes<4>,
}

#[test_case(true; "record_enum_value")]
#[test_case(false; "record_fixed_bytes_length")]
fn readonly_record_checked_constructor_also_rejects_invalid_values(invalid_enum: bool) {
    let mut bytes = vec![0; CheckedRecordAccess::LEN];
    bytes[0] = if invalid_enum { 99 } else { 1 };
    bytes[1] = if invalid_enum { 0 } else { 5 };
    assert_eq!(
        CheckedRecordAccess::try_new(&bytes).err(),
        Some(if invalid_enum {
            statevec_model::AccessError { required: 0, actual: 99 }
        } else {
            statevec_model::AccessError { required: 5, actual: 4 }
        }),
        "readonly record try_new must validate getter inputs"
    );

    bytes[0] = 1;
    bytes[1] = 4;
    bytes[3..7].copy_from_slice(b"ABCD");
    let view = CheckedRecordAccess::try_new(&bytes).unwrap();
    assert_eq!(view.status(), FillStatus::Accepted);
    assert_eq!(view.status_raw(), 1);
    assert_eq!(view.symbol().as_slice(), b"ABCD");
}

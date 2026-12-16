use super::{
    BTreeMap, DENSE_RECORD_KINDS, EnumDefinition, FieldDefinition, FieldType, RecordDefinition, RecordKind,
    RecordValueError,
};

#[derive(Debug, Clone)]
pub(super) struct ValueChecks {
    dense: Box<[Option<Plan>]>,
    sparse: BTreeMap<RecordKind, Plan>,
}

impl ValueChecks {
    pub(super) fn new(
        records: &BTreeMap<RecordKind, RecordDefinition>,
        enums: &BTreeMap<&'static str, EnumDefinition>,
        dense_len: usize,
    ) -> Self {
        let mut dense = vec![None; dense_len].into_boxed_slice();
        let mut sparse = BTreeMap::new();
        for (&kind, definition) in records {
            let rules = definition
                .fields
                .iter()
                .filter_map(|field| Rule::compile(definition, field, enums))
                .collect();
            let plan = Plan { fields: definition.fields, size: definition.data_size, rules };
            if usize::from(kind) < DENSE_RECORD_KINDS {
                dense[usize::from(kind)] = Some(plan);
            } else {
                sparse.insert(kind, plan);
            }
        }
        Self { dense, sparse }
    }

    pub(super) fn for_definition(&self, def: &RecordDefinition) -> Option<&Plan> {
        let kind = usize::from(def.kind);
        let plan =
            if kind < DENSE_RECORD_KINDS { self.dense.get(kind)?.as_ref()? } else { self.sparse.get(&def.kind)? };
        // The public validator also accepts definitions supplied independently of registration.
        (plan.size == def.data_size && std::ptr::eq(plan.fields, def.fields)).then_some(plan)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Plan {
    fields: &'static [FieldDefinition],
    size: u32,
    rules: Box<[Rule]>,
}

#[derive(Debug, Clone)]
enum Rule {
    Enum { offset: usize, field_index: u32, allowed: [u64; 4] },
    Bytes { offset: usize, field_index: u32, capacity: u32 },
    Error(RecordValueError),
}

impl Rule {
    fn compile(
        def: &RecordDefinition,
        field: &FieldDefinition,
        enums: &BTreeMap<&'static str, EnumDefinition>,
    ) -> Option<Self> {
        let kind = def.kind;
        let field_index = field.field_index;
        let offset = field.offset as usize;
        let layout =
            || Self::Error(RecordValueError::FieldLayout { kind, field_index, offset: field.offset, len: field.len });
        match field.ty {
            FieldType::EnumU8 => {
                if field.len != 1 || field.offset >= def.data_size {
                    return Some(layout());
                }
                let Some(variants) = field.enum_type_name.and_then(|name| enums.get(name)) else {
                    return Some(Self::Error(RecordValueError::MissingDefinition { kind, field_index }));
                };
                let mut allowed = [0; 4];
                for variant in variants.variants {
                    let value = usize::from(variant.discriminant);
                    allowed[value / 64] |= 1u64 << (value % 64);
                }
                Some(Self::Enum { offset, field_index, allowed })
            }
            FieldType::FixedBytes => {
                let Some(capacity) = field.len.checked_sub(2) else { return Some(layout()) };
                if field.offset.checked_add(field.len).is_none_or(|end| end > def.data_size) {
                    return Some(layout());
                }
                Some(Self::Bytes { offset, field_index, capacity })
            }
            _ => None,
        }
    }
}

impl Plan {
    pub(super) fn validate(&self, kind: RecordKind, data: &[u8]) -> Result<(), RecordValueError> {
        for rule in &self.rules {
            match rule {
                Rule::Enum { offset, field_index, allowed } => {
                    let value = data[*offset];
                    if allowed[usize::from(value / 64)] & (1u64 << (value % 64)) == 0 {
                        return Err(RecordValueError::InvalidValue { kind, field_index: *field_index, value });
                    }
                }
                Rule::Bytes { offset, field_index, capacity } => {
                    let len = u16::from_le_bytes([data[*offset], data[*offset + 1]]);
                    if u32::from(len) > *capacity {
                        return Err(RecordValueError::FixedBytesLength {
                            kind,
                            field_index: *field_index,
                            len,
                            capacity: *capacity,
                        });
                    }
                }
                Rule::Error(error) => return Err(error.clone()),
            }
        }
        Ok(())
    }
}

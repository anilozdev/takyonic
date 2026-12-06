//! 5,120 deterministic byte mutations over a valid all-field-type record.
//!
//! Every mutant is passed through `RecordView::new` and every typed accessor.
//! A panic, out-of-bounds slice, or arithmetic overflow fails the test.

use std::error::Error;

use takyonic_core::{
    Decimal, Mutator, MutationOp, RecordEncoder, RecordId, RecordView, TableId, Timestamp, Value,
};

fn seed() -> Result<Vec<u8>, Box<dyn Error>> {
    let record_id = RecordId::new(TableId::new(7), b"key-1");
    let mut encoder = RecordEncoder::new();
    encoder.push_null()?;
    encoder.push_bool(true)?;
    encoder.push_int64(i64::MIN)?;
    encoder.push_float64(-1.5)?;
    encoder.push_decimal(Decimal::new(-12_345, 3)?)?;
    encoder.push_str("héllo ✓")?;
    encoder.push_bytes(&[0, 1, 0xFF, 42])?;
    encoder.push_timestamp(Timestamp::from_nanos(-7_000_000_000))?;
    encoder.push_record_id(&record_id.as_ref())?;
    encoder.push_vector(&[1.0, -2.5, 3.25, 4.0])?;
    Ok(encoder.finish()?)
}

fn visit(bytes: &[u8]) {
    if let Ok(view) = RecordView::new(bytes) {
        for index in 0..view.len() {
            if let Ok(field) = view.get(index) {
                match field {
                    takyonic_core::FieldValue::String(text) => {
                        let _ = text.chars().count();
                    }
                    takyonic_core::FieldValue::Bytes(raw) => {
                        let _ = raw.len();
                    }
                    takyonic_core::FieldValue::Vector(vector) => {
                        for value in vector.iter() {
                            let _ = value.is_finite();
                        }
                    }
                    takyonic_core::FieldValue::RecordId(id) => {
                        let _ = id.key_bytes().len();
                    }
                    _ => {}
                }
            }
        }
    }
    // Unaligned sub-slices must be rejected, never panic.
    if bytes.len() > 2 {
        let _ = RecordView::new(&bytes[1..]);
        let _ = RecordView::new(&bytes[2..bytes.len() - 1]);
    }
}

#[test]
fn record_view_survives_5120_mutations() -> Result<(), Box<dyn Error>> {
    let original = seed()?;
    assert!(RecordView::new(&original).is_ok());
    let mut mutator = Mutator::new(0x5245_434F_5244_5631);
    for case in 0..5120 {
        let bytes = mutator.mutate(&original, case);
        visit(&bytes);
    }
    Ok(())
}

#[test]
fn record_view_survives_explicit_boundary_injections() -> Result<(), Box<dyn Error>> {
    let original = seed()?;
    for op in [
        MutationOp::Truncate,
        MutationOp::BitFlip,
        MutationOp::ByteOverwrite,
        MutationOp::Insert,
        MutationOp::Delete,
        MutationOp::Splice,
        MutationOp::Boundary,
        MutationOp::Adversarial,
    ] {
        let mut mutator = Mutator::new(0x424F_554E_4441_5259);
        for _ in 0..128 {
            let mut bytes = original.clone();
            mutator.apply(&mut bytes, op);
            visit(&bytes);
        }
    }
    Ok(())
}

#[test]
fn empty_and_tiny_slices_are_rejected_without_panics() {
    let mut buffer = [0_u8; 32];
    for len in 0..buffer.len() {
        let _ = RecordView::new(&buffer[..len]);
    }
    let mut mutator = Mutator::new(11);
    for value in takyonic_core::BOUNDARY_VALUES {
        for width in [1_usize, 2, 4, 8] {
            for offset in 0..8 {
                buffer.fill(0);
                for index in 0..width.min(buffer.len() - offset) {
                    buffer[offset + index] = (value >> (8 * index)) as u8;
                }
                visit(&buffer);
                let mutated = mutator.mutate(&buffer[..16], 2);
                visit(&mutated);
            }
        }
    }
    let _ = Value::Int64(0);
}

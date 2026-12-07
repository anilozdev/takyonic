//! End-to-end checks of the public Phase 1 API from outside the crate.

use std::str::FromStr;

use takyonic_core::{
    Arena, Decimal, FieldValue, QueryArena, RecordEncoder, RecordId, RecordIdRef, RecordView,
    SchemaMode, TableId, TakyonicError, Timestamp, Value, VectorRef,
};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[test]
fn encode_and_borrow_decode_through_public_api() -> BoxResult<()> {
    let id = RecordId::new(TableId::new(3), b"order:17");
    let decimal = Decimal::new(1999, 2)?;
    let timestamp = Timestamp::from_millis(1_700_000_000_000)?;

    let mut encoder = RecordEncoder::with_capacity(128, 4);
    encoder
        .push_str("alice")?
        .push_record_id(&id.as_ref())?
        .push_decimal(decimal)?
        .push_timestamp(timestamp)?;
    let bytes = encoder.finish()?;
    let view = RecordView::new(&bytes)?;

    assert_eq!(view.len(), 4);
    assert_eq!(view.get(0)?.as_str(), Some("alice"));
    assert_eq!(
        view.get(1)?,
        FieldValue::RecordId(RecordIdRef::new(TableId::new(3), b"order:17"))
    );
    assert_eq!(view.get(2)?, FieldValue::Decimal(decimal));
    assert_eq!(view.get(3)?, FieldValue::Timestamp(timestamp));

    let owned: Vec<Value> = view
        .iter()
        .map(|field| field.map(|field| field.to_owned()))
        .collect::<takyonic_core::Result<_>>()?;
    assert_eq!(
        owned,
        vec![
            Value::String("alice".to_owned()),
            Value::RecordId(id),
            Value::Decimal(decimal),
            Value::Timestamp(timestamp),
        ]
    );
    Ok(())
}

#[test]
fn record_id_keys_and_vectors_are_deterministic() -> BoxResult<()> {
    let id = RecordId::new(TableId::new(9), b"k");
    assert_eq!(id.encode_key()?, vec![0, 0, 0, 9, 0, 0, 0, 1, b'k']);

    let values = [1.0_f32, 2.0, 3.5];
    let mut encoder = RecordEncoder::new();
    encoder.push_vector(&values)?;
    let bytes = encoder.finish()?;
    let view = RecordView::new(&bytes)?;
    let expected_bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    match view.get(0)? {
        FieldValue::Vector(vector) => {
            assert_eq!(vector, VectorRef::new(&expected_bytes, 3));
            assert_eq!(vector.get(2), Some(3.5));
        }
        other => return Err(format!("expected vector, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn corruption_and_schema_modes_are_reported() -> BoxResult<()> {
    let mut encoder = RecordEncoder::new();
    encoder.push_int64(1)?;
    let bytes = encoder.finish()?;
    let mut truncated = bytes.clone();
    truncated.pop();
    assert!(matches!(
        RecordView::new(&truncated),
        Err(TakyonicError::LengthMismatch { .. })
    ));
    assert_eq!(SchemaMode::from_str("strict")?, SchemaMode::Strict);
    assert!(SchemaMode::from_str("invalid").is_err());
    Ok(())
}

#[test]
fn arena_and_query_arena_share_reset_semantics() {
    let mut arena: QueryArena = Arena::with_chunk_capacity(2);
    let first = arena.alloc(10_u64);
    let second = arena.alloc(20_u64);
    assert_eq!(arena.get(first), Some(&10));
    assert_eq!(arena.get_mut(second), Some(&mut 20));
    arena.reset();
    assert!(arena.is_empty());
    assert!(arena.get(first).is_none());

    let reused = arena.alloc(String::from("query"));
    assert_eq!(arena.get(reused).map(String::as_str), Some("query"));
}

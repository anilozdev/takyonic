//! Field-name/value row encoding on top of the core zero-copy record format.
//!
//! Each logical field is stored as two consecutive record fields:
//! `[name: String][value: typed]`. This keeps field names addressable by
//! `RecordView` without a separately deserialised row object.

use takyonic_core::{FieldValue, RecordEncoder, RecordView, Value};

use crate::error::{QueryError, Result};

/// Encodes named values into the TQL row record layout.
pub fn encode_row(fields: &[(String, Value)]) -> Result<Vec<u8>> {
    let mut encoder = RecordEncoder::new();
    for (name, value) in fields {
        encoder.push_str(name)?;
        encoder.push(value)?;
    }
    let bytes = encoder.finish()?;
    Ok(bytes)
}

/// Zero-copy view over a TQL row record.
pub struct RowView<'a> {
    view: RecordView<'a>,
}

impl<'a> RowView<'a> {
    /// Validates `bytes` as a TQL row record.
    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        let view = RecordView::new(bytes)?;
        if view.len() % 2 != 0 {
            return Err(QueryError::Semantic {
                message: "row record has an unmatched field name".to_owned(),
            });
        }
        Ok(Self { view })
    }

    /// Number of named fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.view.len() / 2
    }

    /// Returns `true` when the row has no fields.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrows the value of `name` directly from the backing bytes.
    pub fn get(&self, name: &str) -> Result<Option<FieldValue<'a>>> {
        let mut index = 0;
        while index < self.view.len() {
            let field_name = self.view.get(index)?;
            let Some(stored) = field_name.as_str() else {
                return Err(QueryError::Semantic {
                    message: "row field name is not a string".to_owned(),
                });
            };
            let value = self.view.get(index + 1)?;
            if stored == name {
                return Ok(Some(value));
            }
            index += 2;
        }
        Ok(None)
    }

    /// Materialises all fields (only used when a query actually needs them).
    pub fn fields(&self) -> Result<Vec<(String, Value)>> {
        let mut out = Vec::with_capacity(self.len());
        let mut index = 0;
        while index < self.view.len() {
            let name = match self.view.get(index)? {
                FieldValue::String(name) => name.to_owned(),
                _ => {
                    return Err(QueryError::Semantic {
                        message: "row field name is not a string".to_owned(),
                    })
                }
            };
            out.push((name, self.view.get(index + 1)?.to_owned()));
            index += 2;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_round_trip_and_zero_copy_lookup() -> Result<()> {
        let fields = vec![
            ("name".to_owned(), Value::from("alice")),
            ("age".to_owned(), Value::Int64(30)),
            ("active".to_owned(), Value::Bool(true)),
        ];
        let bytes = encode_row(&fields)?;
        let row = RowView::new(&bytes)?;
        assert_eq!(row.len(), 3);
        assert_eq!(
            row.get("name")?.and_then(|value| value.as_str()),
            Some("alice")
        );
        assert_eq!(row.get("age")?, Some(FieldValue::Int64(30)));
        assert_eq!(row.get("missing")?, None);
        assert_eq!(row.fields()?, fields);

        let mut bad = bytes.clone();
        bad.pop();
        assert!(RowView::new(&bad).is_err());
        Ok(())
    }
}

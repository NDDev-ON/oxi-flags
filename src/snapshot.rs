//! What a program knows about its keys at one moment, and how a key is answered from it.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::catalogue::{Catalogue, ValueError};
use crate::table::{Cell, TableReading};
use crate::value::{FlagType, FlagValue};

/// A row of the table that the key file of this program does not take: its key is not in the
/// file, or its value is of another type or outside the limits. Such a row is not applied, the
/// default of the key holds, and the row is named here and in one warning.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Misfit {
    /// The number of the change.
    pub change: i64,
    /// The key the row names.
    pub key: String,
    /// The value the row holds. A value that this program cannot read stands here as its text.
    pub value: Value,
    /// Why the row is not applied.
    pub problem: ValueError,
}

impl Serialize for Misfit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Shape<'a> {
            change: i64,
            key: &'a str,
            value: &'a Value,
            code: &'static str,
            detail: String,
        }
        Shape {
            change: self.change,
            key: &self.key,
            value: &self.value,
            code: self.problem.code(),
            detail: self.problem.to_string(),
        }
        .serialize(serializer)
    }
}

/// A stored value with the number of the change that set it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Stored {
    pub value: FlagValue,
    pub change: i64,
}

/// Where an answer comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The default of the key file: no change is stored, or the newest one gave the default back.
    Default,
    /// The change of this number.
    Change(i64),
}

/// The answer to one key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Resolution {
    pub value: FlagValue,
    pub source: Source,
}

/// Why a key has no answer. Both are faults of the caller, not states of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveError {
    UnknownKey,
    AnotherType,
}

/// Everything a program knows about its keys at one moment.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Snapshot {
    values: HashMap<String, Stored>,
    misfits: Vec<Misfit>,
    last_change: i64,
    stale: bool,
}

impl Snapshot {
    /// Reads the rows against the key file. A row that does not fit is set aside, never applied.
    pub(crate) fn from_reading(catalogue: &Catalogue, reading: &TableReading) -> Self {
        let mut snapshot = Self {
            last_change: reading.last_change,
            ..Self::default()
        };
        for row in &reading.rows {
            let (shown, read) = match &row.value {
                None => continue,
                Some(Cell::Json(json)) => (json.clone(), catalogue.value_from_json(&row.key, json)),
                // One cell that cannot be read is the fault of its key. The other keys are read.
                Some(Cell::Unreadable { text, why }) => (
                    Value::String(text.clone()),
                    Err(ValueError::Unreadable {
                        key: row.key.clone(),
                        why: why.clone(),
                    }),
                ),
            };
            match read {
                Ok(value) => {
                    snapshot.values.insert(
                        row.key.clone(),
                        Stored {
                            value,
                            change: row.change,
                        },
                    );
                }
                Err(problem) => snapshot.misfits.push(Misfit {
                    change: row.change,
                    key: row.key.clone(),
                    value: shown,
                    problem,
                }),
            }
        }
        snapshot
    }

    /// The same values, marked as possibly out of date.
    pub(crate) fn gone_stale(&self) -> Self {
        Self {
            stale: true,
            ..self.clone()
        }
    }

    pub(crate) const fn is_stale(&self) -> bool {
        self.stale
    }

    pub(crate) const fn last_change(&self) -> i64 {
        self.last_change
    }

    pub(crate) fn misfits(&self) -> &[Misfit] {
        &self.misfits
    }

    /// The stored value of a key, when the newest row of the key holds one that fits.
    pub(crate) fn stored_value(&self, key: &str) -> Option<&FlagValue> {
        self.values.get(key).map(|stored| &stored.value)
    }

    /// Answers a key of the key file with its stored value or its default.
    pub(crate) fn resolve(
        &self,
        catalogue: &Catalogue,
        key: &str,
        expected: FlagType,
    ) -> Result<Resolution, ResolveError> {
        let definition = catalogue.get(key).ok_or(ResolveError::UnknownKey)?;
        if definition.flag_type() != expected {
            return Err(ResolveError::AnotherType);
        }
        Ok(match self.values.get(key) {
            Some(stored) => Resolution {
                value: stored.value.clone(),
                source: Source::Change(stored.change),
            },
            None => Resolution {
                value: definition.default().clone(),
                source: Source::Default,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::table::ValueRow;

    fn catalogue() -> Catalogue {
        Catalogue::parse(include_str!("../tests/fixtures/flags.json")).unwrap()
    }

    fn row(change: i64, key: &str, value: Option<Value>) -> ValueRow {
        ValueRow {
            change,
            key: key.to_owned(),
            value: value.map(Cell::Json),
        }
    }

    #[test]
    fn a_key_without_a_row_answers_its_default() {
        let snapshot = Snapshot::from_reading(&catalogue(), &TableReading::default());
        assert_eq!(
            snapshot.resolve(&catalogue(), "api.accept-writes", FlagType::Boolean),
            Ok(Resolution {
                value: FlagValue::Boolean(true),
                source: Source::Default,
            })
        );
        assert_eq!(snapshot.last_change(), 0);
    }

    #[test]
    fn a_stored_value_answers_with_the_number_of_its_change() {
        let reading = TableReading {
            rows: vec![
                row(4, "api.accept-writes", Some(json!(false))),
                row(7, "orders.page-size", None),
            ],
            last_change: 7,
        };
        let snapshot = Snapshot::from_reading(&catalogue(), &reading);
        assert_eq!(
            snapshot.resolve(&catalogue(), "api.accept-writes", FlagType::Boolean),
            Ok(Resolution {
                value: FlagValue::Boolean(false),
                source: Source::Change(4),
            })
        );
        assert_eq!(
            snapshot
                .resolve(&catalogue(), "orders.page-size", FlagType::Integer)
                .unwrap()
                .source,
            Source::Default,
            "a row without a value gives the default back"
        );
        assert_eq!(snapshot.last_change(), 7);
    }

    #[test]
    fn the_newest_row_of_a_key_is_its_stored_value() {
        let reading = TableReading {
            rows: vec![
                row(4, "api.accept-writes", Some(json!(false))),
                row(7, "orders.page-size", None),
            ],
            last_change: 7,
        };
        let snapshot = Snapshot::from_reading(&catalogue(), &reading);

        assert_eq!(
            snapshot.stored_value("api.accept-writes"),
            Some(&FlagValue::Boolean(false))
        );
        assert_eq!(
            snapshot.stored_value("orders.page-size"),
            None,
            "a row without a value gives the default back"
        );
        assert_eq!(snapshot.stored_value("orders.confirmation"), None);
        assert_eq!(snapshot.last_change(), 7);
        assert!(snapshot.misfits().is_empty());
    }

    #[test]
    fn a_cell_that_cannot_be_read_is_a_misfit_of_its_key_and_the_others_are_read() {
        let unreadable = ValueRow {
            change: 5,
            key: "orders.page-size".to_owned(),
            value: Some(Cell::Unreadable {
                text: "1".to_owned() + &"0".repeat(400),
                why: "number out of range".to_owned(),
            }),
        };
        let reading = TableReading {
            rows: vec![row(4, "api.accept-writes", Some(json!(false))), unreadable],
            last_change: 5,
        };
        let snapshot = Snapshot::from_reading(&catalogue(), &reading);

        assert_eq!(
            snapshot.stored_value("api.accept-writes"),
            Some(&FlagValue::Boolean(false))
        );
        assert_eq!(snapshot.stored_value("orders.page-size"), None);
        let [misfit] = snapshot.misfits() else {
            panic!("one misfit, got {:?}", snapshot.misfits());
        };
        assert_eq!(misfit.problem.code(), "flags.unreadable_value");
        assert_eq!(
            misfit.problem.to_string(),
            "the stored value of the key `orders.page-size` cannot be read: number out of range"
        );
        assert_eq!(misfit.value.as_str().map(str::len), Some(401));
    }

    #[test]
    fn a_row_that_does_not_fit_is_set_aside_and_the_default_holds() {
        let reading = TableReading {
            rows: vec![
                row(1, "orders.page-size", Some(json!("many"))),
                row(2, "orders.discount-share", Some(json!(7))),
                row(3, "orders.gone", Some(json!(true))),
            ],
            last_change: 3,
        };
        let snapshot = Snapshot::from_reading(&catalogue(), &reading);

        assert_eq!(
            snapshot
                .resolve(&catalogue(), "orders.page-size", FlagType::Integer)
                .unwrap()
                .value,
            FlagValue::Integer(50)
        );
        let codes: Vec<(i64, &str)> = snapshot
            .misfits()
            .iter()
            .map(|misfit| (misfit.change, misfit.problem.code()))
            .collect();
        assert_eq!(
            codes,
            [
                (1, "flags.wrong_type"),
                (2, "flags.outside_limits"),
                (3, "flags.unknown_key")
            ]
        );
        assert_eq!(
            serde_json::to_value(&snapshot.misfits()[0]).unwrap(),
            json!({
                "change": 1,
                "key": "orders.page-size",
                "value": "many",
                "code": "flags.wrong_type",
                "detail": "the key `orders.page-size` takes a value of the type integer, and `\"many\"` is none"
            })
        );
    }

    #[test]
    fn a_stale_snapshot_keeps_its_values_and_says_so() {
        let reading = TableReading {
            rows: vec![row(4, "api.accept-writes", Some(json!(false)))],
            last_change: 4,
        };
        let stale = Snapshot::from_reading(&catalogue(), &reading).gone_stale();
        assert!(stale.is_stale());
        assert_eq!(
            stale.resolve(&catalogue(), "api.accept-writes", FlagType::Boolean),
            Ok(Resolution {
                value: FlagValue::Boolean(false),
                source: Source::Change(4),
            })
        );
    }

    #[test]
    fn a_key_outside_the_file_or_of_another_type_has_no_answer() {
        let snapshot = Snapshot::default();
        assert_eq!(
            snapshot.resolve(&catalogue(), "orders.gone", FlagType::Boolean),
            Err(ResolveError::UnknownKey)
        );
        assert_eq!(
            snapshot.resolve(&catalogue(), "api.accept-writes", FlagType::Integer),
            Err(ResolveError::AnotherType)
        );
    }
}

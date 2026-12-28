//! The type of a key and one value of it.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The type of a key, in the words of the manifest of the standard.
///
/// The standard also knows `object`. It stays out: nobody can check what such a value holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum FlagType {
    Boolean,
    Integer,
    Float,
    String,
}

impl FlagType {
    /// The word of the manifest.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::String => "string",
        }
    }

    /// Reads the word of the manifest.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "boolean" => Some(Self::Boolean),
            "integer" => Some(Self::Integer),
            "float" => Some(Self::Float),
            "string" => Some(Self::String),
            _ => None,
        }
    }
}

impl fmt::Display for FlagType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One value of a key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum FlagValue {
    Boolean(bool),
    Integer(i64),
    Float(f64),
    String(String),
}

impl FlagValue {
    /// The type this value has.
    #[must_use]
    pub const fn flag_type(&self) -> FlagType {
        match self {
            Self::Boolean(_) => FlagType::Boolean,
            Self::Integer(_) => FlagType::Integer,
            Self::Float(_) => FlagType::Float,
            Self::String(_) => FlagType::String,
        }
    }

    /// Reads a JSON value as `expected`. JSON has one kind of number, so a float key takes a
    /// whole number too. An integer key takes no fraction.
    #[must_use]
    pub fn from_json(expected: FlagType, json: &Value) -> Option<Self> {
        match expected {
            FlagType::Boolean => json.as_bool().map(Self::Boolean),
            FlagType::Integer => json.as_i64().map(Self::Integer),
            FlagType::Float => json
                .as_f64()
                .filter(|number| number.is_finite())
                .map(Self::Float),
            FlagType::String => json.as_str().map(|text| Self::String(text.to_owned())),
        }
    }

    /// Reads what an operator typed as `expected`: `true` or `false`, a number, or the text itself.
    #[must_use]
    pub fn from_text(expected: FlagType, text: &str) -> Option<Self> {
        match expected {
            FlagType::Boolean => text.parse().ok().map(Self::Boolean),
            FlagType::Integer => text.parse().ok().map(Self::Integer),
            FlagType::Float => text
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .map(Self::Float),
            FlagType::String => Some(Self::String(text.to_owned())),
        }
    }

    /// The value as JSON, as the table keeps it. A number that is no number has no JSON form.
    #[must_use]
    pub fn to_json(&self) -> Option<Value> {
        match self {
            Self::Boolean(value) => Some(Value::Bool(*value)),
            Self::Integer(value) => Some(Value::Number((*value).into())),
            Self::Float(value) => serde_json::Number::from_f64(*value).map(Value::Number),
            Self::String(value) => Some(Value::String(value.clone())),
        }
    }
}

impl fmt::Display for FlagValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boolean(value) => write!(f, "{value}"),
            Self::Integer(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::String(value) => f.write_str(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_json_value_is_read_by_the_type_of_its_key() {
        assert_eq!(
            FlagValue::from_json(FlagType::Boolean, &json!(false)),
            Some(FlagValue::Boolean(false))
        );
        assert_eq!(
            FlagValue::from_json(FlagType::Integer, &json!(50)),
            Some(FlagValue::Integer(50))
        );
        assert_eq!(
            FlagValue::from_json(FlagType::Float, &json!(1)),
            Some(FlagValue::Float(1.0))
        );
        assert_eq!(
            FlagValue::from_json(FlagType::String, &json!("auto")),
            Some(FlagValue::String("auto".to_owned()))
        );
    }

    #[test]
    fn a_json_value_of_another_type_is_not_read() {
        assert_eq!(
            FlagValue::from_json(FlagType::Boolean, &json!("true")),
            None
        );
        assert_eq!(FlagValue::from_json(FlagType::Integer, &json!(1.5)), None);
        assert_eq!(FlagValue::from_json(FlagType::Float, &json!("1.5")), None);
        assert_eq!(FlagValue::from_json(FlagType::String, &json!(1)), None);
        assert_eq!(FlagValue::from_json(FlagType::Boolean, &json!(null)), None);
        assert_eq!(FlagValue::from_json(FlagType::String, &json!({})), None);
    }

    #[test]
    fn what_an_operator_types_is_read_by_the_type_of_the_key() {
        assert_eq!(
            FlagValue::from_text(FlagType::Boolean, "false"),
            Some(FlagValue::Boolean(false))
        );
        assert_eq!(FlagValue::from_text(FlagType::Boolean, "no"), None);
        assert_eq!(
            FlagValue::from_text(FlagType::Integer, "-3"),
            Some(FlagValue::Integer(-3))
        );
        assert_eq!(FlagValue::from_text(FlagType::Integer, "3.0"), None);
        assert_eq!(
            FlagValue::from_text(FlagType::Float, "0.25"),
            Some(FlagValue::Float(0.25))
        );
        assert_eq!(FlagValue::from_text(FlagType::Float, "NaN"), None);
        assert_eq!(FlagValue::from_text(FlagType::Float, "inf"), None);
        assert_eq!(
            FlagValue::from_text(FlagType::String, "true"),
            Some(FlagValue::String("true".to_owned()))
        );
    }

    #[test]
    fn a_value_goes_to_json_and_back() {
        for value in [
            FlagValue::Boolean(true),
            FlagValue::Integer(i64::MIN),
            FlagValue::Float(0.25),
            FlagValue::String("manual".to_owned()),
        ] {
            let json = value.to_json().unwrap();
            assert_eq!(
                FlagValue::from_json(value.flag_type(), &json),
                Some(value.clone())
            );
            assert_eq!(serde_json::to_value(&value).unwrap(), json);
        }
        assert_eq!(FlagValue::Float(f64::NAN).to_json(), None);
    }
}

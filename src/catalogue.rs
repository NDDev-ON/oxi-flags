//! The key file of a project: which keys exist, of which type, with which default and limits.
//!
//! The file has the manifest format of the OpenFeature CLI (`flags`, and per key `flagType`,
//! `defaultValue`, `description`). That format forbids no further field of a key, and ours are
//! `owner`, `allowedValues`, `minimum`, `maximum` and `removeWith`.
//!
//! The same reading serves the build of a project and its running programs, so a file that builds
//! is a file that starts.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde_json::Value;

use crate::value::{FlagType, FlagValue};

/// The longest name a key may have.
pub const KEY_MAX_LENGTH: usize = 64;

/// The rule of a key name, for the text of a refusal.
const KEY_RULE: &str = "two or more words joined by dots, each word made of parts joined by single hyphens, each part a lowercase letter followed by lowercase letters and digits";

/// The value a string key may not list, because its type could not be named.
const RESERVED_VALUE: &str = "self";

/// Why a key file was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CatalogueError {
    #[error("the key file is not a manifest of flags: {0}")]
    Shape(String),
    #[error(
        "the key `{key}` has no valid name: a name is {}, at most {} characters",
        KEY_RULE,
        KEY_MAX_LENGTH
    )]
    KeyName { key: String },
    #[error("the keys `{first}` and `{second}` would both become the method `{method}`")]
    SameMethod {
        first: String,
        second: String,
        method: String,
    },
    #[error(
        "the key `{key}` has the type `object`: a value nobody can check is no flag, use boolean, integer, float or string"
    )]
    ObjectType { key: String },
    #[error(
        "the key `{key}` has the unknown type `{given}`: use boolean, integer, float or string"
    )]
    UnknownType { key: String, given: String },
    #[error("the key `{key}` has no `{field}`")]
    Missing { key: String, field: &'static str },
    #[error("the default of the key `{key}` must be of the type {expected}, and `{given}` is not")]
    DefaultType {
        key: String,
        expected: FlagType,
        given: String,
    },
    #[error("the default `{given}` of the key `{key}` is outside its limits: it takes {limits}")]
    DefaultOutside {
        key: String,
        given: String,
        limits: String,
    },
    #[error("the limits of the key `{key}` are wrong: {problem}")]
    Limits { key: String, problem: String },
    #[error("the `{field}` of the key `{key}` cannot stand in generated code: {problem}")]
    Text {
        key: String,
        field: &'static str,
        problem: &'static str,
    },
}

/// Why a value was refused for a key.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ValueError {
    #[error("the key `{key}` is not in the key file")]
    UnknownKey { key: String },
    #[error("the key `{key}` takes a value of the type {expected}, and `{given}` is none")]
    WrongType {
        key: String,
        expected: FlagType,
        given: String,
    },
    #[error("the key `{key}` takes {limits}, and `{given}` is outside")]
    OutsideLimits {
        key: String,
        limits: String,
        given: String,
    },
    /// The table holds a value for the key that this program cannot read, such as a number
    /// beyond the range of a JSON reader. A change of the key replaces it.
    #[error("the stored value of the key `{key}` cannot be read: {why}")]
    Unreadable { key: String, why: String },
}

impl ValueError {
    /// The stable code of this refusal.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnknownKey { .. } => "flags.unknown_key",
            Self::WrongType { .. } => "flags.wrong_type",
            Self::OutsideLimits { .. } => "flags.outside_limits",
            Self::Unreadable { .. } => "flags.unreadable_value",
        }
    }

    /// The key the refusal is about.
    #[must_use]
    pub fn key(&self) -> &str {
        match self {
            Self::UnknownKey { key }
            | Self::WrongType { key, .. }
            | Self::OutsideLimits { key, .. }
            | Self::Unreadable { key, .. } => key,
        }
    }
}

/// Which values a key takes beside its type.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Limits {
    /// Every value of the type.
    Open,
    /// A whole number between the bounds, both included.
    Integer {
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    /// A number between the bounds, both included.
    Float {
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    /// One of the listed texts.
    OneOf(Vec<String>),
}

impl Limits {
    /// Whether `value` lies inside. A value of another type than the limits lies outside.
    #[must_use]
    pub fn allows(&self, value: &FlagValue) -> bool {
        match (self, value) {
            (Self::Open, _) => true,
            (Self::Integer { minimum, maximum }, FlagValue::Integer(value)) => {
                minimum.is_none_or(|bound| *value >= bound)
                    && maximum.is_none_or(|bound| *value <= bound)
            }
            (Self::Float { minimum, maximum }, FlagValue::Float(value)) => {
                minimum.is_none_or(|bound| *value >= bound)
                    && maximum.is_none_or(|bound| *value <= bound)
            }
            (Self::OneOf(allowed), FlagValue::String(value)) => allowed.contains(value),
            _ => false,
        }
    }
}

impl fmt::Display for Limits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn bounds<T: fmt::Display>(
            f: &mut fmt::Formatter<'_>,
            kind: &str,
            minimum: Option<&T>,
            maximum: Option<&T>,
        ) -> fmt::Result {
            match (minimum, maximum) {
                (Some(minimum), Some(maximum)) => write!(f, "{kind} from {minimum} to {maximum}"),
                (Some(minimum), None) => write!(f, "{kind} of at least {minimum}"),
                (None, Some(maximum)) => write!(f, "{kind} of at most {maximum}"),
                (None, None) => write!(f, "any {kind}"),
            }
        }
        match self {
            Self::Open => f.write_str("any value of its type"),
            Self::Integer { minimum, maximum } => {
                bounds(f, "a whole number", minimum.as_ref(), maximum.as_ref())
            }
            Self::Float { minimum, maximum } => {
                bounds(f, "a number", minimum.as_ref(), maximum.as_ref())
            }
            Self::OneOf(allowed) => write!(f, "one of {}", allowed.join(", ")),
        }
    }
}

/// One key of the key file.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyDefinition {
    name: String,
    default: FlagValue,
    description: String,
    owner: String,
    limits: Limits,
    remove_with: Option<String>,
}

impl KeyDefinition {
    /// The name of the key, as code and commands write it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The type of the key.
    #[must_use]
    pub const fn flag_type(&self) -> FlagType {
        self.default.flag_type()
    }

    /// The value that holds while no change is stored.
    #[must_use]
    pub const fn default(&self) -> &FlagValue {
        &self.default
    }

    /// What the key switches.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The place in the project that reads the key.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Which values the key takes beside its type.
    #[must_use]
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The issue with which the key is meant to go away, when it is meant to.
    #[must_use]
    pub fn remove_with(&self) -> Option<&str> {
        self.remove_with.as_deref()
    }

    /// The name of the typed method of this key.
    #[must_use]
    pub fn method_name(&self) -> String {
        method_name(&self.name)
    }

    fn from_raw(name: String, raw: RawKey) -> Result<Self, CatalogueError> {
        let method = method_name(&name);
        if method.starts_with("into_") || method.starts_with("from_") {
            return Err(CatalogueError::Text {
                key: name,
                field: "name",
                problem: "a generated method starting with `into_` or `from_` conflicts with Rust self-convention lints",
            });
        }
        let flag_type = match raw.flag_type.as_str() {
            "object" => return Err(CatalogueError::ObjectType { key: name }),
            word => match FlagType::from_word(word) {
                Some(flag_type) => flag_type,
                None => {
                    return Err(CatalogueError::UnknownType {
                        key: name,
                        given: raw.flag_type,
                    });
                }
            },
        };
        let description = description(&name, &raw.description)?;
        let owner = one_line(&name, "owner", &raw.owner)?;
        let remove_with = match raw.remove_with {
            Some(text) => Some(one_line(&name, "removeWith", &text)?),
            None => None,
        };
        let limits = limits_from_raw(
            &name,
            flag_type,
            raw.allowed_values,
            raw.minimum.as_ref(),
            raw.maximum.as_ref(),
        )?;
        let Some(default) = FlagValue::from_json(flag_type, &raw.default_value) else {
            return Err(CatalogueError::DefaultType {
                key: name,
                expected: flag_type,
                given: raw.default_value.to_string(),
            });
        };
        if !limits.allows(&default) {
            return Err(CatalogueError::DefaultOutside {
                key: name,
                given: default.to_string(),
                limits: limits.to_string(),
            });
        }
        Ok(Self {
            name,
            default,
            description,
            owner,
            limits,
            remove_with,
        })
    }
}

/// The keys of a project, as its key file declares them.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalogue {
    keys: BTreeMap<String, KeyDefinition>,
}

impl Catalogue {
    /// Reads and checks a key file. The first fault ends the reading with a text that names the
    /// key and the fault.
    pub fn parse(manifest: &str) -> Result<Self, CatalogueError> {
        let raw: RawManifest = serde_json::from_str(manifest)
            .map_err(|error| CatalogueError::Shape(error.to_string()))?;
        let mut keys = BTreeMap::new();
        let mut methods: BTreeMap<String, String> = BTreeMap::new();
        for (name, raw_key) in raw.flags.0 {
            if !is_key_name(&name) {
                return Err(CatalogueError::KeyName { key: name });
            }
            let method = method_name(&name);
            if let Some(first) = methods.insert(method.clone(), name.clone()) {
                return Err(CatalogueError::SameMethod {
                    first,
                    second: name,
                    method,
                });
            }
            let definition = KeyDefinition::from_raw(name.clone(), raw_key)?;
            keys.insert(name, definition);
        }
        Ok(Self { keys })
    }

    /// The key of this name.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&KeyDefinition> {
        self.keys.get(key)
    }

    /// Every key, in the order of the names.
    pub fn keys(&self) -> impl Iterator<Item = &KeyDefinition> {
        self.keys.values()
    }

    /// How many keys the file declares.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the file declares no key.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Checks a value against the type and the limits of its key.
    pub fn check(&self, key: &str, value: &FlagValue) -> Result<(), ValueError> {
        let definition = self.known(key)?;
        // A number that is no number has no place in the table, whatever the limits say.
        if value.flag_type() != definition.flag_type() || value.to_json().is_none() {
            return Err(ValueError::WrongType {
                key: key.to_owned(),
                expected: definition.flag_type(),
                given: value.to_string(),
            });
        }
        if !definition.limits.allows(value) {
            return Err(ValueError::OutsideLimits {
                key: key.to_owned(),
                limits: definition.limits.to_string(),
                given: value.to_string(),
            });
        }
        Ok(())
    }

    /// Reads what an operator typed as a value of `key`, and checks it.
    pub fn value_from_text(&self, key: &str, text: &str) -> Result<FlagValue, ValueError> {
        let definition = self.known(key)?;
        let Some(value) = FlagValue::from_text(definition.flag_type(), text) else {
            return Err(ValueError::WrongType {
                key: key.to_owned(),
                expected: definition.flag_type(),
                given: text.to_owned(),
            });
        };
        self.check(key, &value)?;
        Ok(value)
    }

    /// Reads a value of the table as a value of `key`, and checks it.
    pub fn value_from_json(&self, key: &str, json: &Value) -> Result<FlagValue, ValueError> {
        let definition = self.known(key)?;
        let Some(value) = FlagValue::from_json(definition.flag_type(), json) else {
            return Err(ValueError::WrongType {
                key: key.to_owned(),
                expected: definition.flag_type(),
                given: json.to_string(),
            });
        };
        self.check(key, &value)?;
        Ok(value)
    }

    fn known(&self, key: &str) -> Result<&KeyDefinition, ValueError> {
        self.get(key).ok_or_else(|| ValueError::UnknownKey {
            key: key.to_owned(),
        })
    }
}

/// The name of the typed method of a key: its parts joined by underscores.
pub(crate) fn method_name(key: &str) -> String {
    key.replace(['.', '-'], "_")
}

/// Parts joined by single hyphens, each a lowercase letter followed by lowercase letters and
/// digits. A word of a key name has this form, and so has a value a string key lists.
pub(crate) fn is_word(text: &str) -> bool {
    text.split('-').all(|part| {
        let mut characters = part.chars();
        characters
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
            && characters.all(|next| next.is_ascii_lowercase() || next.is_ascii_digit())
    })
}

/// The part that three or more values all begin with, or all end with. The generator turns the
/// values into the names of an enum, and Clippy refuses an enum whose names all begin or end
/// alike, in code that nobody may edit.
fn shared_part(values: &[String]) -> Option<&str> {
    const FROM: usize = 3;
    if values.len() < FROM {
        return None;
    }
    let all_share = |part_of: fn(&str) -> Option<&str>| {
        let shared = part_of(values.first()?)?;
        values
            .iter()
            .all(|value| part_of(value) == Some(shared))
            .then_some(shared)
    };
    all_share(|value| value.split('-').next())
        .or_else(|| all_share(|value| value.rsplit('-').next()))
}

fn is_key_name(key: &str) -> bool {
    key.len() <= KEY_MAX_LENGTH && key.split('.').count() >= 2 && key.split('.').all(is_word)
}

fn required(key: &str, field: &'static str, text: &str) -> Result<String, CatalogueError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(CatalogueError::Missing {
            key: key.to_owned(),
            field,
        });
    }
    Ok(text.to_owned())
}

/// A short field of a key: one line without a control character. The generator writes it into a
/// comment of one line, and a line break inside would turn the rest of the text into code.
fn one_line(key: &str, field: &'static str, text: &str) -> Result<String, CatalogueError> {
    let text = required(key, field, text)?;
    if text.chars().any(char::is_control) {
        return Err(CatalogueError::Text {
            key: key.to_owned(),
            field,
            problem: "it is one line and holds no control character",
        });
    }
    Ok(text)
}

fn has_doctest_block_marker(line: &str) -> bool {
    let mut rest = line;
    loop {
        if rest.starts_with("```") || rest.starts_with("~~~") {
            return true;
        }
        let after_marker = if let Some(after) = rest.strip_prefix('>') {
            after
        } else if let Some(after) = rest
            .strip_prefix('-')
            .or_else(|| rest.strip_prefix('*'))
            .or_else(|| rest.strip_prefix('+'))
            .filter(|after| after.starts_with(' '))
        {
            after
        } else {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0
                && rest[digits..].starts_with(['.', ')'])
                && rest[digits + 1..].starts_with(' ')
            {
                &rest[digits + 1..]
            } else {
                return false;
            }
        };
        let spaces = after_marker.bytes().take_while(|&b| b == b' ').count();
        if spaces >= 4 {
            return true;
        }
        rest = &after_marker[spaces..];
    }
}

/// The description of a key: lines of plain text. The generator writes each line into the
/// documentation of the method, where an indented line or a fenced block would be taken for a code
/// example and compiled. So every line is trimmed, and a line that opens a fenced or nested
/// indented code block is refused.
fn description(key: &str, text: &str) -> Result<String, CatalogueError> {
    let text = required(key, "description", text)?;
    let wrong = |problem| CatalogueError::Text {
        key: key.to_owned(),
        field: "description",
        problem,
    };
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.chars().any(char::is_control) {
            return Err(wrong("it holds no control character beside the line break"));
        }
        if has_doctest_block_marker(line) {
            return Err(wrong("it holds no fenced or indented code block"));
        }
        lines.push(line);
    }
    Ok(lines.join("\n"))
}

fn limits_from_raw(
    key: &str,
    flag_type: FlagType,
    allowed_values: Option<Vec<String>>,
    minimum: Option<&Value>,
    maximum: Option<&Value>,
) -> Result<Limits, CatalogueError> {
    let wrong = |problem: String| CatalogueError::Limits {
        key: key.to_owned(),
        problem,
    };
    let has_bounds = minimum.is_some() || maximum.is_some();
    match flag_type {
        FlagType::Boolean => {
            if allowed_values.is_some() || has_bounds {
                return Err(wrong("a boolean has no limits".to_owned()));
            }
            Ok(Limits::Open)
        }
        FlagType::Integer => {
            if allowed_values.is_some() {
                return Err(wrong(
                    "`allowedValues` belongs to a string, an integer has `minimum` and `maximum`"
                        .to_owned(),
                ));
            }
            let bound = |field: &str, value: Option<&Value>| match value {
                None => Ok(None),
                Some(value) => value
                    .as_i64()
                    .map(Some)
                    .ok_or_else(|| wrong(format!("`{field}` must be a whole number"))),
            };
            let minimum = bound("minimum", minimum)?;
            let maximum = bound("maximum", maximum)?;
            if let (Some(minimum), Some(maximum)) = (minimum, maximum)
                && minimum > maximum
            {
                return Err(wrong("`minimum` is above `maximum`".to_owned()));
            }
            Ok(match (minimum, maximum) {
                (None, None) => Limits::Open,
                _ => Limits::Integer { minimum, maximum },
            })
        }
        FlagType::Float => {
            if allowed_values.is_some() {
                return Err(wrong(
                    "`allowedValues` belongs to a string, a float has `minimum` and `maximum`"
                        .to_owned(),
                ));
            }
            let bound = |field: &str, value: Option<&Value>| match value {
                None => Ok(None),
                Some(value) => value
                    .as_f64()
                    .filter(|number| number.is_finite())
                    .map(Some)
                    .ok_or_else(|| wrong(format!("`{field}` must be a number"))),
            };
            let minimum = bound("minimum", minimum)?;
            let maximum = bound("maximum", maximum)?;
            if let (Some(minimum), Some(maximum)) = (minimum, maximum)
                && minimum > maximum
            {
                return Err(wrong("`minimum` is above `maximum`".to_owned()));
            }
            Ok(match (minimum, maximum) {
                (None, None) => Limits::Open,
                _ => Limits::Float { minimum, maximum },
            })
        }
        FlagType::String => {
            if has_bounds {
                return Err(wrong(
                    "`minimum` and `maximum` belong to a number, a string has `allowedValues`"
                        .to_owned(),
                ));
            }
            let Some(allowed) = allowed_values.filter(|allowed| !allowed.is_empty()) else {
                return Err(wrong(
                    "a string lists its `allowedValues`: a free text nobody can check is no flag"
                        .to_owned(),
                ));
            };
            for (position, value) in allowed.iter().enumerate() {
                if !is_word(value) || value == RESERVED_VALUE {
                    return Err(wrong(format!(
                        "the value `{value}` cannot be named in code: a value is parts joined by single hyphens, each a lowercase letter followed by lowercase letters and digits, and not `{RESERVED_VALUE}`"
                    )));
                }
                if allowed[..position].contains(value) {
                    return Err(wrong(format!("the value `{value}` stands twice")));
                }
            }
            if let Some(shared) = shared_part(&allowed) {
                return Err(wrong(format!(
                    "every value begins or ends with `{shared}`: say it once, in the name of the key"
                )));
            }
            Ok(Limits::OneOf(allowed))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    #[serde(rename = "$schema", default)]
    _schema: Option<String>,
    flags: RawKeys,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawKey {
    flag_type: String,
    default_value: Value,
    #[serde(default)]
    description: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    allowed_values: Option<Vec<String>>,
    #[serde(default)]
    minimum: Option<Value>,
    #[serde(default)]
    maximum: Option<Value>,
    #[serde(default)]
    remove_with: Option<String>,
}

/// The table `flags` of the file. A plain map would keep the last of two entries with one name
/// and say nothing; here the second one ends the reading.
struct RawKeys(BTreeMap<String, RawKey>);

impl<'de> Deserialize<'de> for RawKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeysVisitor;

        impl<'de> Visitor<'de> for KeysVisitor {
            type Value = RawKeys;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a table of keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut keys = BTreeMap::new();
                while let Some((name, key)) = map.next_entry::<String, RawKey>()? {
                    if keys.contains_key(&name) {
                        return Err(A::Error::custom(format!("the key `{name}` stands twice")));
                    }
                    keys.insert(name, key);
                }
                Ok(RawKeys(keys))
            }
        }

        deserializer.deserialize_map(KeysVisitor)
    }
}

#[cfg(test)]
mod tests;

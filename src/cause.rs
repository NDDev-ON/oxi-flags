//! Validated tenant and write-cause value types for flag evaluations and append-only changes.
//!
//! Every write to `flags.changes` carries a [`FlagCause`] naming who writes ([`FlagActor`]),
//! because of which request ([`FlagRequestId`]), and what operation ran ([`FlagAction`]). The same
//! three values are also installed as transaction-local PostgreSQL settings (`app.actor`,
//! `app.request_id`, `app.action` by default, configurable via [`CauseSettings`]) so audit triggers
//! or downstream hooks can observe them without coupling to a specific application framework.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use uuid::{NonNilUuid, Uuid};

/// Why a tenant key, cause field, or PostgreSQL setting name was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CauseError {
    /// A tenant key string did not match the canonical 36-character hyphenated UUID form.
    #[error("tenant key must be a 36-character hyphenated UUID")]
    MalformedTenantKey,
    /// A tenant key was the all-zero nil UUID.
    #[error("tenant key must not be the nil UUID")]
    NilTenantKey,
    /// An actor string was empty, too long, contained control characters, or had leading/trailing
    /// whitespace.
    #[error(
        "actor must be 1 to {} bytes without control characters or surrounding whitespace",
        FlagActor::MAX_LENGTH
    )]
    InvalidActor,
    /// A system actor name was not a valid lowercase identifier within the actor length limit.
    #[error(
        "system actor name must start with a lowercase ASCII letter, contain only lowercase ASCII letters, digits, `_`, or `-`, and fit within {} bytes with its `system:` prefix",
        FlagActor::MAX_LENGTH
    )]
    InvalidSystemName,
    /// A request id was empty, longer than [`FlagRequestId::MAX_LENGTH`], or contained forbidden
    /// characters.
    #[error(
        "request id must be 1 to {} ASCII characters from A-Z, a-z, 0-9, `.`, `_`, or `-`",
        FlagRequestId::MAX_LENGTH
    )]
    InvalidRequestId,
    /// An action slug did not have the form `<part>.<verb>` within [`FlagAction::MAX_LENGTH`].
    #[error(
        "action must be `<part>.<verb>` in lowercase ASCII words, at most {} bytes",
        FlagAction::MAX_LENGTH
    )]
    InvalidAction,
    /// A custom PostgreSQL GUC setting name was invalid or duplicated across the three fields.
    #[error(
        "PostgreSQL setting names must be distinct `<prefix>.<name>` lowercase identifiers with at most 63 bytes per part"
    )]
    InvalidSettingName,
}

/// A validated non-nil tenant identifier passed to [`FlagStore::for_tenant`](crate::FlagStore::for_tenant).
///
/// It preserves canonical 36-character lowercase hyphenated UUID formatting (RFC 9562), refuses
/// the nil UUID, and converts cleanly to and from [`Uuid`] so callers can bridge their own domain
/// tenant identifier types without generics.
///
/// ```
/// use oxi_flags::TenantKey;
///
/// let tenant = TenantKey::new_v7();
/// assert_eq!(TenantKey::parse_str(&tenant.to_string()), Ok(tenant));
/// assert_eq!(TenantKey::parse_str(&tenant.to_string().to_uppercase()), Ok(tenant));
/// assert!(TenantKey::from_uuid(uuid::Uuid::nil()).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantKey(NonNilUuid);

impl TenantKey {
    /// Canonical hyphenated UUID regular expression. The nil UUID matches this syntax and is still
    /// rejected by [`Self::parse_str`] and [`Self::from_uuid`].
    pub const PATTERN: &'static str = "^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$";

    /// Generates a new time-ordered UUIDv7 tenant key.
    #[must_use]
    pub fn new_v7() -> Self {
        loop {
            if let Some(id) = NonNilUuid::new(Uuid::now_v7()) {
                return Self(id);
            }
        }
    }

    /// Wraps an existing UUID, refusing the nil UUID.
    pub fn from_uuid(id: Uuid) -> Result<Self, CauseError> {
        NonNilUuid::new(id)
            .map(Self)
            .ok_or(CauseError::NilTenantKey)
    }

    /// Parses a 36-character hyphenated UUID (letters of either case) and refuses the nil UUID.
    pub fn parse_str(text: &str) -> Result<Self, CauseError> {
        let bytes = text.as_bytes();
        let hyphens = [8, 13, 18, 23];
        let shaped = bytes.len() == 36
            && bytes.iter().enumerate().all(|(index, byte)| {
                if hyphens.contains(&index) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            });
        if !shaped {
            return Err(CauseError::MalformedTenantKey);
        }
        let parsed = Uuid::try_parse(text).map_err(|_| CauseError::MalformedTenantKey)?;
        Self::from_uuid(parsed)
    }

    /// Returns the underlying [`Uuid`].
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0.get()
    }
}

impl fmt::Display for TenantKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.0.get().as_hyphenated(), f)
    }
}

impl FromStr for TenantKey {
    type Err = CauseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse_str(text)
    }
}

impl TryFrom<Uuid> for TenantKey {
    type Error = CauseError;

    fn try_from(id: Uuid) -> Result<Self, Self::Error> {
        Self::from_uuid(id)
    }
}

impl From<TenantKey> for Uuid {
    fn from(key: TenantKey) -> Self {
        key.0.get()
    }
}

impl Serialize for TenantKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TenantKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse_str(&text).map_err(de::Error::custom)
    }
}

/// Who wrote a change: a validated, non-empty, control-character-free identifier of at most
/// [`Self::MAX_LENGTH`] bytes.
///
/// Programs acting by themselves typically construct `system:<name>` via [`FlagActor::system`],
/// and person-backed actors typically use `person:<uuid>` via [`FlagActor::person`]. Any other
/// validated identifier up to 128 bytes is accepted through [`FlagActor::parse`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlagActor(String);

impl FlagActor {
    /// Maximum length in bytes, matching the `changes_actor_length` SQL constraint.
    pub const MAX_LENGTH: usize = 128;

    const SYSTEM_PREFIX: &'static str = "system:";
    const PERSON_PREFIX: &'static str = "person:";

    /// Validates whether `text` is a valid actor identifier.
    #[must_use]
    pub fn is_valid(text: &str) -> bool {
        !text.is_empty()
            && text.len() <= Self::MAX_LENGTH
            && text.trim() == text
            && !text.chars().any(char::is_control)
    }

    /// Parses and validates an actor identifier.
    pub fn parse(text: &str) -> Result<Self, CauseError> {
        if Self::is_valid(text) {
            Ok(Self(text.to_owned()))
        } else {
            Err(CauseError::InvalidActor)
        }
    }

    /// Builds a `system:<name>` actor for a program acting by itself (e.g. `FlagActor::system("worker")`).
    pub fn system(name: &str) -> Result<Self, CauseError> {
        if !is_system_name(name) || Self::SYSTEM_PREFIX.len() + name.len() > Self::MAX_LENGTH {
            return Err(CauseError::InvalidSystemName);
        }
        Ok(Self(format!("{}{name}", Self::SYSTEM_PREFIX)))
    }

    /// Builds a `person:<uuid>` actor from a non-nil UUID.
    pub fn person(id: Uuid) -> Result<Self, CauseError> {
        if id.is_nil() {
            return Err(CauseError::InvalidActor);
        }
        Ok(Self(format!(
            "{}{}",
            Self::PERSON_PREFIX,
            id.as_hyphenated()
        )))
    }

    /// Returns the actor text as recorded in PostgreSQL.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FlagActor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FlagActor {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FlagActor {
    type Err = CauseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl TryFrom<&str> for FlagActor {
    type Error = CauseError;

    fn try_from(text: &str) -> Result<Self, Self::Error> {
        Self::parse(text)
    }
}

impl TryFrom<String> for FlagActor {
    type Error = CauseError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&text) {
            Ok(Self(text))
        } else {
            Err(CauseError::InvalidActor)
        }
    }
}

impl Serialize for FlagActor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FlagActor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::try_from(text).map_err(de::Error::custom)
    }
}

/// The request identifier that caused a flag change: 1 to [`Self::MAX_LENGTH`] ASCII bytes from
/// `A-Z`, `a-z`, `0-9`, `.`, `_`, `-`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlagRequestId(String);

impl FlagRequestId {
    /// Maximum length in bytes, matching the `changes_request_id_length` SQL constraint.
    pub const MAX_LENGTH: usize = 64;

    /// Regular expression describing valid request identifiers.
    pub const PATTERN: &'static str = "^[A-Za-z0-9._-]{1,64}$";

    /// Checks whether `text` is a valid request identifier.
    #[must_use]
    pub const fn is_valid(text: &str) -> bool {
        let bytes = text.as_bytes();
        if bytes.is_empty() || bytes.len() > Self::MAX_LENGTH {
            return false;
        }
        let mut at = 0;
        while at < bytes.len() {
            let byte = bytes[at];
            if !(byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_' || byte == b'-') {
                return false;
            }
            at += 1;
        }
        true
    }

    /// Parses and validates an incoming request identifier.
    pub fn parse(text: &str) -> Result<Self, CauseError> {
        if Self::is_valid(text) {
            Ok(Self(text.to_owned()))
        } else {
            Err(CauseError::InvalidRequestId)
        }
    }

    /// Generates a new 32-character lowercase hexadecimal request identifier for background or CLI
    /// work that did not originate from an inbound request.
    #[must_use]
    pub fn generate() -> Self {
        Self(Uuid::new_v4().simple().to_string())
    }

    /// Returns the request identifier text as recorded in PostgreSQL.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FlagRequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FlagRequestId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FlagRequestId {
    type Err = CauseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl TryFrom<&str> for FlagRequestId {
    type Error = CauseError;

    fn try_from(text: &str) -> Result<Self, Self::Error> {
        Self::parse(text)
    }
}

impl TryFrom<String> for FlagRequestId {
    type Error = CauseError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&text) {
            Ok(Self(text))
        } else {
            Err(CauseError::InvalidRequestId)
        }
    }
}

impl Serialize for FlagRequestId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FlagRequestId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::try_from(text).map_err(de::Error::custom)
    }
}

/// What operation ran: `<part>.<verb>` in lowercase ASCII words, at most [`Self::MAX_LENGTH`]
/// bytes (for example `flags.set` or `flags.unset`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlagAction(Cow<'static, str>);

impl FlagAction {
    /// Maximum length in bytes, matching the `changes_action_length` SQL constraint.
    pub const MAX_LENGTH: usize = 64;

    /// Regular expression describing valid action slugs.
    pub const PATTERN: &'static str = "^[a-z][a-z0-9_]*\\.[a-z][a-z0-9_]*$";

    /// Checks whether `text` is a valid dot-separated action slug.
    #[must_use]
    pub const fn is_valid(text: &str) -> bool {
        text.len() <= Self::MAX_LENGTH && is_dotted_word(text)
    }

    /// Parses and validates an action slug.
    pub fn parse(text: &str) -> Result<Self, CauseError> {
        if Self::is_valid(text) {
            Ok(Self(Cow::Owned(text.to_owned())))
        } else {
            Err(CauseError::InvalidAction)
        }
    }

    /// Constructs a validated static action in `const` contexts, returning `None` if invalid.
    #[must_use]
    pub const fn from_static(text: &'static str) -> Option<Self> {
        if Self::is_valid(text) {
            Some(Self(Cow::Borrowed(text)))
        } else {
            None
        }
    }

    /// Internal constructor for crate-verified static action constants.
    pub(crate) const fn from_valid_static(text: &'static str) -> Self {
        Self(Cow::Borrowed(text))
    }

    /// Returns the action text as recorded in PostgreSQL.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the `<part>` before the dot.
    #[must_use]
    pub fn part(&self) -> &str {
        self.halves().0
    }

    /// Returns the `<verb>` after the dot.
    #[must_use]
    pub fn verb(&self) -> &str {
        self.halves().1
    }

    fn halves(&self) -> (&str, &str) {
        self.0.split_once('.').unwrap_or((&self.0, ""))
    }
}

impl fmt::Display for FlagAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for FlagAction {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for FlagAction {
    type Err = CauseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl TryFrom<&str> for FlagAction {
    type Error = CauseError;

    fn try_from(text: &str) -> Result<Self, Self::Error> {
        Self::parse(text)
    }
}

impl TryFrom<String> for FlagAction {
    type Error = CauseError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if Self::is_valid(&text) {
            Ok(Self(Cow::Owned(text)))
        } else {
            Err(CauseError::InvalidAction)
        }
    }
}

impl Serialize for FlagAction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FlagAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::try_from(text).map_err(de::Error::custom)
    }
}

/// The three transaction-local PostgreSQL GUC setting names installed while a flag change executes.
///
/// Defaults to `app.actor`, `app.request_id`, and `app.action`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CauseSettings {
    actor: Cow<'static, str>,
    request_id: Cow<'static, str>,
    action: Cow<'static, str>,
}

impl CauseSettings {
    /// Default PostgreSQL setting names (`app.actor`, `app.request_id`, `app.action`).
    pub const DEFAULT: Self = Self {
        actor: Cow::Borrowed(FlagCause::DEFAULT_ACTOR_SETTING),
        request_id: Cow::Borrowed(FlagCause::DEFAULT_REQUEST_ID_SETTING),
        action: Cow::Borrowed(FlagCause::DEFAULT_ACTION_SETTING),
    };

    /// Creates custom PostgreSQL GUC names, verifying that all three are distinct valid
    /// `<prefix>.<name>` identifiers.
    pub fn new(
        actor: impl Into<Cow<'static, str>>,
        request_id: impl Into<Cow<'static, str>>,
        action: impl Into<Cow<'static, str>>,
    ) -> Result<Self, CauseError> {
        let actor = actor.into();
        let request_id = request_id.into();
        let action = action.into();
        if !is_setting_name(&actor)
            || !is_setting_name(&request_id)
            || !is_setting_name(&action)
            || actor == request_id
            || actor == action
            || request_id == action
        {
            return Err(CauseError::InvalidSettingName);
        }
        Ok(Self {
            actor,
            request_id,
            action,
        })
    }

    /// Setting name carrying [`FlagCause::actor`].
    #[must_use]
    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// Setting name carrying [`FlagCause::request_id`].
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Setting name carrying [`FlagCause::action`].
    #[must_use]
    pub fn action(&self) -> &str {
        &self.action
    }
}

impl Default for CauseSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Who wrote a change, because of which request, and doing what.
///
/// Every write to `flags.changes` requires a `FlagCause`: there is no default and no partial
/// builder. While the write transaction executes, [`Self::settings`] supplies the three
/// transaction-local PostgreSQL configuration parameters (`app.actor`, `app.request_id`,
/// `app.action` by default).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlagCause {
    actor: FlagActor,
    request_id: FlagRequestId,
    action: FlagAction,
    #[serde(skip, default)]
    setting_names: CauseSettings,
}

impl FlagCause {
    /// Maximum length of the `actor` column in `flags.changes`.
    pub const MAX_ACTOR_LEN: usize = FlagActor::MAX_LENGTH;

    /// Maximum length of the `request_id` column in `flags.changes`.
    pub const MAX_REQUEST_ID_LEN: usize = FlagRequestId::MAX_LENGTH;

    /// Maximum length of the `action` column in `flags.changes`.
    pub const MAX_ACTION_LEN: usize = FlagAction::MAX_LENGTH;

    /// Default PostgreSQL transaction-local setting name for [`Self::actor`].
    pub const DEFAULT_ACTOR_SETTING: &'static str = "app.actor";

    /// Default PostgreSQL transaction-local setting name for [`Self::request_id`].
    pub const DEFAULT_REQUEST_ID_SETTING: &'static str = "app.request_id";

    /// Default PostgreSQL transaction-local setting name for [`Self::action`].
    pub const DEFAULT_ACTION_SETTING: &'static str = "app.action";

    /// Creates a new cause with default PostgreSQL setting names (`app.actor`, `app.request_id`,
    /// `app.action`).
    #[must_use]
    pub const fn new(actor: FlagActor, request_id: FlagRequestId, action: FlagAction) -> Self {
        Self {
            actor,
            request_id,
            action,
            setting_names: CauseSettings::DEFAULT,
        }
    }

    /// Who writes.
    #[must_use]
    pub const fn actor(&self) -> &FlagActor {
        &self.actor
    }

    /// Because of which request.
    #[must_use]
    pub const fn request_id(&self) -> &FlagRequestId {
        &self.request_id
    }

    /// Doing what.
    #[must_use]
    pub const fn action(&self) -> &FlagAction {
        &self.action
    }

    /// PostgreSQL setting names installed for this cause.
    #[must_use]
    pub const fn setting_names(&self) -> &CauseSettings {
        &self.setting_names
    }

    /// Returns a clone of this cause performing `action`, preserving actor, request id, and
    /// setting names.
    #[must_use]
    pub fn with_action(&self, action: FlagAction) -> Self {
        Self {
            action,
            ..self.clone()
        }
    }

    /// Configures custom PostgreSQL transaction-local setting names for this cause.
    #[must_use]
    pub fn with_settings(mut self, setting_names: CauseSettings) -> Self {
        self.setting_names = setting_names;
        self
    }

    /// Returns the three `(setting_name, value)` pairs for PostgreSQL `set_config`.
    #[must_use]
    pub fn settings(&self) -> [(&str, &str); 3] {
        [
            (self.setting_names.actor(), self.actor.as_str()),
            (self.setting_names.request_id(), self.request_id.as_str()),
            (self.setting_names.action(), self.action.as_str()),
        ]
    }
}

const fn is_ascii_word(bytes: &[u8], from: usize, end: usize) -> bool {
    if from >= end || !bytes[from].is_ascii_lowercase() {
        return false;
    }
    let mut at = from;
    while at < end {
        let byte = bytes[at];
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_') {
            return false;
        }
        at += 1;
    }
    true
}

const fn is_dotted_word(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut dot = 0;
    while dot < bytes.len() && bytes[dot] != b'.' {
        dot += 1;
    }
    dot < bytes.len() && is_ascii_word(bytes, 0, dot) && is_ascii_word(bytes, dot + 1, bytes.len())
}

const fn is_setting_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut dot = 0;
    while dot < bytes.len() && bytes[dot] != b'.' {
        dot += 1;
    }
    let right_len = bytes.len().saturating_sub(dot + 1);
    dot > 0
        && dot <= 63
        && right_len > 0
        && right_len <= 63
        && dot < bytes.len()
        && is_ascii_word(bytes, 0, dot)
        && is_ascii_word(bytes, dot + 1, bytes.len())
}

const fn is_system_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-') {
            return false;
        }
        at += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{ACTION_SET, ACTION_UNSET};

    #[test]
    fn tenant_key_validates_strict_hyphenated_non_nil_uuid() {
        let key = TenantKey::new_v7();
        let text = key.to_string();
        assert_eq!(text.len(), 36);
        assert_eq!(TenantKey::parse_str(&text), Ok(key));
        assert_eq!(TenantKey::parse_str(&text.to_uppercase()), Ok(key));
        assert_eq!(TenantKey::try_from(key.as_uuid()), Ok(key));
        assert_eq!(Uuid::from(key), key.as_uuid());

        assert_eq!(
            TenantKey::from_uuid(Uuid::nil()),
            Err(CauseError::NilTenantKey)
        );
        assert_eq!(
            TenantKey::parse_str("00000000-0000-0000-0000-000000000000"),
            Err(CauseError::NilTenantKey)
        );
        assert_eq!(
            TenantKey::parse_str(&key.as_uuid().simple().to_string()),
            Err(CauseError::MalformedTenantKey)
        );
        assert_eq!(
            TenantKey::parse_str(&format!("{{{text}}}")),
            Err(CauseError::MalformedTenantKey)
        );

        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(serde_json::from_str::<TenantKey>(&json).unwrap(), key);
    }

    #[test]
    fn actor_enforces_length_and_character_rules() {
        assert_eq!(
            FlagActor::system("worker").unwrap().as_str(),
            "system:worker"
        );
        assert_eq!(
            FlagActor::system("night-watch").unwrap().as_str(),
            "system:night-watch"
        );
        assert!(FlagActor::system("").is_err());
        assert!(FlagActor::system("Worker").is_err());
        assert!(FlagActor::system("a b").is_err());
        assert!(FlagActor::system(&"w".repeat(122)).is_err());
        assert!(FlagActor::system(&"w".repeat(121)).is_ok());

        let person_id = Uuid::now_v7();
        let person = FlagActor::person(person_id).unwrap();
        assert_eq!(person.as_str(), format!("person:{person_id}"));
        assert!(FlagActor::person(Uuid::nil()).is_err());

        assert!(FlagActor::parse("").is_err());
        assert!(FlagActor::parse("   ").is_err());
        assert!(FlagActor::parse(" system:worker").is_err());
        assert!(FlagActor::parse("system:worker\n").is_err());
        assert!(FlagActor::parse("system:\u{0}worker").is_err());
        assert!(FlagActor::parse(&"a".repeat(FlagActor::MAX_LENGTH)).is_ok());
        assert!(FlagActor::parse(&"a".repeat(FlagActor::MAX_LENGTH + 1)).is_err());
    }

    #[test]
    fn request_id_and_action_validate_strictly() {
        let generated = FlagRequestId::generate();
        assert_eq!(generated.as_str().len(), 32);
        assert!(FlagRequestId::is_valid(generated.as_str()));
        assert!(FlagRequestId::parse(&"r".repeat(FlagRequestId::MAX_LENGTH)).is_ok());
        assert!(FlagRequestId::parse(&"r".repeat(FlagRequestId::MAX_LENGTH + 1)).is_err());
        assert!(FlagRequestId::parse("").is_err());
        assert!(FlagRequestId::parse("has space").is_err());
        assert!(FlagRequestId::parse("bad/char").is_err());

        assert!(FlagAction::is_valid(ACTION_SET.as_str()));
        assert!(FlagAction::is_valid(ACTION_UNSET.as_str()));
        assert_eq!(FlagAction::from_static("flags.set"), Some(ACTION_SET));
        assert_eq!(FlagAction::from_static("flags.unset"), Some(ACTION_UNSET));
        assert_eq!(FlagAction::from_static("Invalid"), None);
        assert_eq!(ACTION_SET.part(), "flags");
        assert_eq!(ACTION_SET.verb(), "set");

        let exact = format!("{}.{}", "a".repeat(31), "b".repeat(32));
        assert_eq!(exact.len(), FlagAction::MAX_LENGTH);
        assert!(FlagAction::parse(&exact).is_ok());
        assert!(FlagAction::parse(&format!("{exact}c")).is_err());
        assert!(FlagAction::parse("flags").is_err());
        assert!(FlagAction::parse("flags.set.more").is_err());
        assert!(FlagAction::parse("Flags.set").is_err());
    }

    #[test]
    fn flag_cause_settings_and_serialization() {
        assert_eq!(FlagCause::MAX_ACTOR_LEN, 128);
        assert_eq!(FlagCause::MAX_REQUEST_ID_LEN, 64);
        assert_eq!(FlagCause::MAX_ACTION_LEN, 64);

        let cause = FlagCause::new(
            FlagActor::system("worker").unwrap(),
            FlagRequestId::parse("req-1").unwrap(),
            ACTION_SET,
        );
        assert_eq!(
            cause.settings(),
            [
                ("app.actor", "system:worker"),
                ("app.request_id", "req-1"),
                ("app.action", "flags.set"),
            ]
        );

        let custom = CauseSettings::new("audit.actor", "audit.req", "audit.op").unwrap();
        let customized = cause.clone().with_settings(custom);
        assert_eq!(
            customized.settings(),
            [
                ("audit.actor", "system:worker"),
                ("audit.req", "req-1"),
                ("audit.op", "flags.set"),
            ]
        );
        assert!(CauseSettings::new("no_dot", "audit.req", "audit.op").is_err());
        assert!(CauseSettings::new("audit.same", "audit.same", "audit.op").is_err());
        assert!(CauseSettings::new("Audit.bad", "audit.req", "audit.op").is_err());

        let json = serde_json::to_string(&cause).unwrap();
        assert_eq!(serde_json::from_str::<FlagCause>(&json).unwrap(), cause);

        // Objects carrying a tenant_id are rejected rather than silently stripped.
        let with_tenant = serde_json::json!({
            "tenant_id": TenantKey::new_v7(),
            "actor": "system:worker",
            "request_id": "req-1",
            "action": "flags.set"
        });
        assert!(serde_json::from_value::<FlagCause>(with_tenant).is_err());
    }
}

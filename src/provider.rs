//! The provider that answers the official OpenFeature SDK from the memory of the store.
//!
//! Every answer of a store goes through the official client and this provider, whatever features
//! are on. The feature `sdk` makes this module public, for code that holds an API or a client of
//! the SDK of its own. **What the feature opens follows the version of the SDK**, a 0.x library:
//! when this crate moves to the next version of the SDK, the types below change with it. So the
//! feature stands outside the promise that this crate only grows, and a project that turns it on
//! ties itself to the version of the SDK that this crate is built on.
//!
//! This file is the only place of the crate, and so of a project, that implements a trait of the
//! SDK. The trait is declared with an attribute macro that turns every `async fn` into a function
//! returning a boxed future. The provider writes that form out by hand: its answers come from
//! memory, so nothing waits, and the projects that use this crate keep the macro out of their own
//! code.

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

/// The official OpenFeature SDK, in the version this crate is built on. Code that registers
/// [`FlagsProvider`] with an API of its own names the SDK through here, so that the version
/// stands in one manifest.
#[cfg(feature = "sdk")]
pub use open_feature;

use crate::catalogue::Catalogue;
use crate::refresh::Feed;
use crate::snapshot::{ResolveError, Source};
use crate::value::{FlagType, FlagValue};
use open_feature::provider::{
    FeatureProvider, ProviderMetadata, ProviderStatus, ResolutionDetails,
};
use open_feature::{
    EvaluationContext, EvaluationError, EvaluationErrorCode, EvaluationReason, EvaluationResult,
    FlagMetadata, StructValue,
};

/// The name the provider gives itself to the SDK.
pub const PROVIDER_NAME: &str = "oxi-flags";

/// The reason of an answer that may be out of date, in the word of the standard. The SDK has no
/// variant of its own for it.
pub const REASON_STALE: &str = "STALE";

/// The entry of the flag metadata that carries the number of the change an answer comes from.
pub const METADATA_CHANGE: &str = "change";

/// The provider of a [`FlagStore`](crate::FlagStore) for the official OpenFeature SDK.
///
/// It answers the keys of the key file: a stored value with the reason `STATIC` and the number of
/// its change, the default of the file with the reason `DEFAULT`, and either with the reason
/// `STALE` while the table cannot be read. A key outside the file is `FLAG_NOT_FOUND`, a key asked
/// as another type `TYPE_MISMATCH`. No key is a structure.
///
/// The evaluation context is taken and not yet used: every value holds for the whole product.
#[derive(Debug, Clone)]
pub struct FlagsProvider {
    metadata: ProviderMetadata,
    catalogue: Arc<Catalogue>,
    feed: Feed,
}

impl FlagsProvider {
    pub(crate) fn new(catalogue: Arc<Catalogue>, feed: Feed) -> Self {
        Self {
            metadata: ProviderMetadata::new(PROVIDER_NAME),
            catalogue,
            feed,
        }
    }

    fn resolve<T>(
        &self,
        flag_key: &str,
        expected: FlagType,
        pick: impl FnOnce(FlagValue) -> Option<T>,
    ) -> EvaluationResult<ResolutionDetails<T>> {
        let current = self.feed.current();
        let resolution = current
            .snapshot
            .resolve(&self.catalogue, flag_key, expected)
            .map_err(|error| refusal(error, flag_key))?;
        let Some(value) = pick(resolution.value) else {
            return Err(refusal(ResolveError::AnotherType, flag_key));
        };

        let mut details = ResolutionDetails::new(value);
        details.reason = Some(match (current.stale, resolution.source) {
            (true, _) => EvaluationReason::Other(REASON_STALE.to_owned()),
            (false, Source::Change(_)) => EvaluationReason::Static,
            (false, Source::Default) => EvaluationReason::Default,
        });
        if let Source::Change(change) = resolution.source {
            details.flag_metadata =
                Some(FlagMetadata::default().with_value(METADATA_CHANGE, change));
        }
        Ok(details)
    }
}

fn refusal(error: ResolveError, flag_key: &str) -> EvaluationError {
    let (code, message) = match error {
        ResolveError::UnknownKey => (
            EvaluationErrorCode::FlagNotFound,
            format!("the key `{flag_key}` is not in the key file"),
        ),
        ResolveError::AnotherType => (
            EvaluationErrorCode::TypeMismatch,
            format!("the key `{flag_key}` is of another type"),
        ),
    };
    EvaluationError::builder()
        .code(code)
        .message(message)
        .build()
}

/// What a resolving method of the trait returns once its attribute macro is written out.
type Answer<'a, T> =
    Pin<Box<dyn Future<Output = EvaluationResult<ResolutionDetails<T>>> + Send + 'a>>;

impl FeatureProvider for FlagsProvider {
    fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
    }

    fn status(&self) -> ProviderStatus {
        if self.feed.current().stale {
            ProviderStatus::STALE
        } else {
            ProviderStatus::Ready
        }
    }

    fn resolve_bool_value<'s, 'k, 'c, 'a>(
        &'s self,
        flag_key: &'k str,
        _evaluation_context: &'c EvaluationContext,
    ) -> Answer<'a, bool>
    where
        's: 'a,
        'k: 'a,
        'c: 'a,
        Self: 'a,
    {
        Box::pin(ready(self.resolve(
            flag_key,
            FlagType::Boolean,
            |value| match value {
                FlagValue::Boolean(value) => Some(value),
                _ => None,
            },
        )))
    }

    fn resolve_int_value<'s, 'k, 'c, 'a>(
        &'s self,
        flag_key: &'k str,
        _evaluation_context: &'c EvaluationContext,
    ) -> Answer<'a, i64>
    where
        's: 'a,
        'k: 'a,
        'c: 'a,
        Self: 'a,
    {
        Box::pin(ready(self.resolve(
            flag_key,
            FlagType::Integer,
            |value| match value {
                FlagValue::Integer(value) => Some(value),
                _ => None,
            },
        )))
    }

    fn resolve_float_value<'s, 'k, 'c, 'a>(
        &'s self,
        flag_key: &'k str,
        _evaluation_context: &'c EvaluationContext,
    ) -> Answer<'a, f64>
    where
        's: 'a,
        'k: 'a,
        'c: 'a,
        Self: 'a,
    {
        Box::pin(ready(self.resolve(
            flag_key,
            FlagType::Float,
            |value| match value {
                FlagValue::Float(value) => Some(value),
                _ => None,
            },
        )))
    }

    fn resolve_string_value<'s, 'k, 'c, 'a>(
        &'s self,
        flag_key: &'k str,
        _evaluation_context: &'c EvaluationContext,
    ) -> Answer<'a, String>
    where
        's: 'a,
        'k: 'a,
        'c: 'a,
        Self: 'a,
    {
        Box::pin(ready(self.resolve(
            flag_key,
            FlagType::String,
            |value| match value {
                FlagValue::String(value) => Some(value),
                _ => None,
            },
        )))
    }

    fn resolve_struct_value<'s, 'k, 'c, 'a>(
        &'s self,
        flag_key: &'k str,
        _evaluation_context: &'c EvaluationContext,
    ) -> Answer<'a, StructValue>
    where
        's: 'a,
        'k: 'a,
        'c: 'a,
        Self: 'a,
    {
        // A key file has no type `object`, so a known key is of another type and an unknown one
        // is not found.
        let error = if self.catalogue.get(flag_key).is_some() {
            ResolveError::AnotherType
        } else {
            ResolveError::UnknownKey
        };
        Box::pin(ready(Err(refusal(error, flag_key))))
    }
}

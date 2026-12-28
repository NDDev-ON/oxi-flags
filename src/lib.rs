#![forbid(unsafe_code)]

//! Flags by the OpenFeature standard: a key file, typed methods, and append-only values in
//! PostgreSQL.
//!
//! A flag is a key with a value that an operator or automation changes in a running product by one
//! command, without a release. The key chooses between behaviours that are already written and
//! released.
//!
//! - **The keys of a project stand in one file**, `flags.json`, in the manifest format of the
//!   OpenFeature CLI ([`catalogue`]). The build turns every key into a typed method
//!   (`codegen`, feature `build`), so code that asks for a key outside the file does not compile.
//! - **Every answer comes through the official OpenFeature SDK**, with a provider of this crate.
//!   No other crate of a project sees the SDK, unless it turns the feature `sdk` on.
//! - **The values live in one table that only grows** (`migrate`). A change is a new row with
//!   who wrote it, because of which request, doing what, who asked and why, so a change without a
//!   record cannot exist (`changes`, and the commands `list`, `set`, `unset`, `history` of the
//!   feature `command`).
//! - **Every program keeps all values in memory and reads the table again every two seconds**
//!   (`FlagStore`). Asking for a flag never touches the database. When the table cannot be
//!   read, the last known values stay, and the store says since when.
//! - **One value holds for the whole product.** Code that knows its tenant asks on its behalf
//!   (`FlagStore::for_tenant`), so a value per tenant later changes no caller.
//!
//! # Features
//!
//! Nothing is on by default.
//!
//! | Feature | Brings | For |
//! | --- | --- | --- |
//! | `build` | the generator of the typed methods; no database, no runtime | the build script of the crate that holds the key file |
//! | `store` | the store, the table, the validated cause/tenant types, the changes | every program that asks for flags |
//! | `command` | the four commands as a clap subcommand | the worker or CLI |
//! | `sdk` | the provider and the SDK itself in the public interface | code that holds a client of the SDK of its own |
//!
//! The names of `store` and of the features above it stand below as plain words and not as
//! links, because they are not there in every build.
//!
//! # What can grow
//!
//! The crate only grows: a later release adds and does not take away. So its public enums can
//! gain a variant and the records it gives back can gain a field, and code outside the crate
//! says what it does with a variant it does not know and builds none of the records itself:
//!
//! ```compile_fail
//! fn word(flag_type: oxi_flags::FlagType) -> &'static str {
//!     match flag_type {
//!         oxi_flags::FlagType::Boolean => "boolean",
//!         oxi_flags::FlagType::Integer => "integer",
//!         oxi_flags::FlagType::Float => "float",
//!         oxi_flags::FlagType::String => "string",
//!     }
//! }
//! ```
//!
//! # In a project
//!
//! The crate that holds `flags.json` names this crate twice, so that its build script compiles
//! the generator and nothing of the database:
//!
//! ```toml
//! [dependencies]
//! oxi-flags = { version = "0.1", features = ["store"] }
//!
//! [build-dependencies]
//! oxi-flags = { version = "0.1", features = ["build"] }
//! ```
//!
//! Its `build.rs` is one call, and its `src/lib.rs` takes the result in:
//!
//! ```text
//! // build.rs
//! fn main() -> std::process::ExitCode {
//!     oxi_flags::codegen::build_script("flags.json")
//! }
//!
//! // src/lib.rs
//! oxi_flags::include_flags!();
//! ```
//!
//! A program then reads a key by its method:
//!
//! ```text
//! let flags = ProjectFlags::connect(StoreOptions::new(reader_address)).await?;
//! if !flags.for_tenant(tenant).api_accept_writes().await {
//!     // answer that writing is paused
//! }
//! ```
//!
//! # What holds, and where it ends
//!
//! - **About two seconds.** A change that is committed reaches a running program after at most
//!   the wait between two readings, two seconds, and the time of one reading.
//! - **The store needs a connection of its own to the server.** It takes a role and a read-only
//!   mode for the whole session. Behind a pooler that shares server connections between
//!   transactions it does not work.
//! - **No program rewrites the record, and its owner does not by mistake.** No program gets the
//!   right to change or delete, and a trigger refuses the same to the owner of the table and to a
//!   superuser. Whoever owns the table can still take the trigger away on purpose.
//! - **Durable replay workflows** (such as Temporal) must decide the same way on every replay, so
//!   read a flag in an activity or before starting the workflow, never inside deterministic
//!   workflow code.

pub mod catalogue;
pub mod value;

#[cfg(feature = "build")]
pub mod codegen;

#[cfg(feature = "store")]
pub mod cause;
#[cfg(feature = "store")]
pub mod changes;
#[cfg(feature = "store")]
mod error;
#[cfg(feature = "store")]
pub mod migrate;
#[cfg(all(feature = "store", not(feature = "sdk")))]
mod provider;
#[cfg(feature = "sdk")]
pub mod provider;
#[cfg(feature = "store")]
mod refresh;
#[cfg(feature = "store")]
mod snapshot;
#[cfg(feature = "store")]
mod store;
#[cfg(feature = "store")]
mod table;

#[cfg(feature = "command")]
pub mod command;

pub use catalogue::{Catalogue, CatalogueError, KeyDefinition, Limits, ValueError};
pub use value::{FlagType, FlagValue};

#[cfg(feature = "store")]
pub use cause::{
    CauseError, CauseSettings, FlagAction, FlagActor, FlagCause, FlagRequestId, TenantKey,
};
#[cfg(feature = "store")]
pub use error::{ChangeField, FlagsError, FlagsErrorKind};
#[cfg(feature = "store")]
pub use refresh::APPLICATION_NAME;
#[cfg(feature = "store")]
pub use snapshot::Misfit;
#[cfg(feature = "store")]
pub use store::{
    FlagStore, FlagView, Key, READ_TIMEOUT, REFRESH_INTERVAL, STALE_REMINDER, START_TIMEOUT,
    StateChanges, StoreOptions, StoreState,
};

/// The name of the file the generator writes into `OUT_DIR`. One place for the generator and for
/// [`include_flags!`].
#[doc(hidden)]
#[macro_export]
macro_rules! generated_file_name {
    () => {
        "flags.rs"
    };
}

/// Takes the typed methods in that the build script of this crate wrote from its key file.
///
/// It stands once, at the top of the crate that holds the key file, and brings `ProjectFlags`,
/// `Flags`, `catalogue()` and, when the file has string keys, the module `values`.
#[macro_export]
macro_rules! include_flags {
    () => {
        include!(concat!(
            env!("OUT_DIR"),
            "/",
            $crate::generated_file_name!()
        ));
    };
}

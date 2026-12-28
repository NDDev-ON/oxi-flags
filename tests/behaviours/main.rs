//! The behaviours of the flags on a real PostgreSQL 19, through the official OpenFeature SDK.
//!
//! No part of this crate is replaced by a stand-in: every test starts a server of its own, runs
//! the migration of the crate on it and reads and changes the flags as the programs of a project
//! do. The typed methods are the checked-in file the generator writes for `fixtures/flags.json`.

mod changing;
mod commands;
mod hardening;
mod migrating;
mod misfits;
mod outage;
mod reading;
mod support;

/// The generated code of a project whose key file is `fixtures/flags.json`.
mod typed {
    include!("../fixtures/flags.rs");
}

use oxi_flags::changes::{self, Applied, Author, ChangeRequest};
use oxi_flags::{Catalogue, FlagAction, FlagActor, FlagCause, FlagRequestId};
use sqlx::Connection as _;

use support::{Login, Postgres, TestResult};

/// The program the tests name as the one that writes a change, as the record shows it.
const TEST_ACTOR: &str = "system:worker";

/// The same program as a validated actor.
fn worker() -> FlagActor {
    FlagActor::system("worker").expect("valid test system actor")
}

/// The request the tests name as the one a change belongs to.
const TEST_REQUEST: &str = "test-request-0412";

/// Who the tests name as the author of a change.
const TEST_AUTHOR: &str = "agent:test";

/// Why, in the words the tests record.
const TEST_REASON: &str = "a test of the flags";

/// The keys of the tests, as the generated code of a project reads them.
fn keys() -> TestResult<Catalogue> {
    Ok(typed::catalogue()?)
}

/// The cause the tests give a change: the worker, one request, and an action of the caller that
/// the change replaces by its own.
fn cause() -> TestResult<FlagCause> {
    Ok(FlagCause::new(
        worker(),
        FlagRequestId::parse(TEST_REQUEST)?,
        FlagAction::parse("tests.change")?,
    ))
}

/// A change as a test asks for it: the key, and the value an operator would type. No value takes
/// the stored one away.
fn request(key: &str, value: Option<&str>) -> TestResult<ChangeRequest> {
    let author = Author::new(TEST_AUTHOR);
    Ok(match value {
        Some(text) => {
            let value = keys()?.value_from_text(key, text)?;
            ChangeRequest::set(key, value, &cause()?, author, TEST_REASON)
        }
        None => ChangeRequest::unset(key, &cause()?, author, TEST_REASON),
    })
}

/// Changes a key as the worker of a project does: on a connection of the system role.
async fn set(postgres: &Postgres, key: &str, value: &str) -> TestResult<Applied> {
    let mut sys = postgres.connect(Login::Sys).await?;
    let applied = changes::change(&mut sys, &keys()?, &request(key, Some(value))?).await?;
    sys.close().await?;
    Ok(applied)
}

//! The commands of the flags, for the worker or operator CLI of a project.
//!
//! A CLI embeds [`FlagsCommand`] into its own subcommands and hands it to [`Commands`], which
//! knows the keys of the project and under which actor the program writes:
//!
//! ```text
//! worker flags list
//! worker flags set api.accept-writes false --by agent:night-watch --reason "repairing double orders, #412"
//! worker flags unset api.accept-writes --by agent:night-watch --reason "repaired, #412"
//! worker flags history api.accept-writes
//! ```
//!
//! Whoever runs them is an operator, an agent, or automation, so the result is one JSON object on
//! the first writer, and a refusal is one on the second: `code`, `detail` and `params`. A command
//! ends in one of three ways:
//!
//! | Exit code | Meaning | What is written |
//! | --- | --- | --- |
//! | 0 | done | the result, as JSON, on the first writer |
//! | 1 | refused, or failed | the refusal, as JSON, on the second writer |
//! | 2 | the command line itself is wrong | the text of clap, by the worker's own parser, before this crate runs |
//!
//! After `flags.unconfirmed` the change may be recorded: read `history` before a repeat.
//!
//! A change records two names. The actor is the program that writes, which the worker says once
//! when it makes [`Commands`]. `--by` is whoever asked for the change, in its own words.

use std::io::Write;
use std::process::ExitCode;

use clap::Subcommand;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use crate::catalogue::Catalogue;
use crate::cause::{CauseSettings, FlagAction, FlagActor, FlagCause, FlagRequestId};
use crate::changes::{
    self, ACTION_SET, ACTION_UNSET, Applied, Author, ChangeRequest, HISTORY_LIMIT,
    HISTORY_LIMIT_MAX, History, Listing,
};
use crate::error::FlagsError;
use crate::value::FlagValue;

/// The commands of the flags of a product.
#[derive(Debug, Clone, PartialEq, Subcommand)]
#[non_exhaustive]
pub enum FlagsCommand {
    /// Every key of the key file with its value, its last change, and the rows that fit no key.
    List,
    /// Give a key a value for the whole product. Running programs have it within about two seconds.
    #[non_exhaustive]
    Set {
        /// The key, as the key file names it.
        key: String,
        /// The value: `true` or `false`, a number, or one of the listed texts.
        #[arg(allow_negative_numbers = true)]
        value: String,
        /// Who asks for the change, in its own words.
        #[arg(long)]
        by: Author,
        /// Why. It is recorded with the change.
        #[arg(long)]
        reason: String,
        /// The value the key must have right now, or nothing is changed.
        #[arg(long, allow_negative_numbers = true)]
        expect: Option<String>,
        /// The number of the request this change belongs to, when the caller has one. Without it
        /// the change gets a number of its own.
        #[arg(long)]
        request_id: Option<FlagRequestId>,
    },
    /// Take the stored value away, so that the default of the key file holds again. It also puts
    /// a key to rest that has left the key file while the table still holds a value for it.
    #[non_exhaustive]
    Unset {
        /// The key, as the key file names it.
        key: String,
        /// Who asks for the change, in its own words.
        #[arg(long)]
        by: Author,
        /// Why. It is recorded with the change.
        #[arg(long)]
        reason: String,
        /// The value the key must have right now, or nothing is changed.
        #[arg(long, allow_negative_numbers = true)]
        expect: Option<String>,
        /// The number of the request this change belongs to, when the caller has one. Without it
        /// the change gets a number of its own.
        #[arg(long)]
        request_id: Option<FlagRequestId>,
    },
    /// The recorded changes, newest first, of one key or of all.
    #[non_exhaustive]
    History {
        /// The key. Without it: the changes of every key.
        key: Option<String>,
        /// How many changes at most.
        #[arg(
            long,
            default_value_t = HISTORY_LIMIT,
            value_parser = clap::value_parser!(u32).range(1..=i64::from(HISTORY_LIMIT_MAX))
        )]
        limit: u32,
    },
}

/// What a command gives back.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Report {
    Listing(Listing),
    Applied(Applied),
    History(History),
}

/// A refusal, in the shape a caller reads.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Refusal {
    /// The stable code, as [`FlagsError::code`] gives it.
    pub code: &'static str,
    /// The text for a developer or an operator.
    pub detail: String,
    /// The parts a program may act on.
    pub params: Map<String, Value>,
}

impl From<&FlagsError> for Refusal {
    fn from(error: &FlagsError) -> Self {
        Self {
            code: error.code(),
            detail: error.to_string(),
            params: error.params(),
        }
    }
}

/// The commands of the flags in one program: the keys of its project, and the actor under which
/// the program writes.
///
/// A worker makes it once. What a later release needs to know about the program comes in as one
/// more method here, so no caller of [`Commands::execute`] changes.
#[derive(Debug, Clone)]
pub struct Commands<'a> {
    catalogue: &'a Catalogue,
    actor: FlagActor,
    setting_names: CauseSettings,
}

impl<'a> Commands<'a> {
    /// The commands over these keys, written by this actor (for example
    /// [`FlagActor::system("worker")`](FlagActor::system)).
    #[must_use]
    pub const fn new(catalogue: &'a Catalogue, actor: FlagActor) -> Self {
        Self {
            catalogue,
            actor,
            setting_names: CauseSettings::DEFAULT,
        }
    }

    /// Overrides the PostgreSQL transaction-local GUC names installed during `set` and `unset`.
    #[must_use]
    pub fn with_cause_settings(mut self, setting_names: CauseSettings) -> Self {
        self.setting_names = setting_names;
        self
    }

    /// Runs one command on the connection that may add rows.
    pub async fn run(
        &self,
        command: &FlagsCommand,
        connection: &mut PgConnection,
    ) -> Result<Report, FlagsError> {
        match command {
            FlagsCommand::List => Ok(Report::Listing(
                changes::list(connection, self.catalogue).await?,
            )),
            FlagsCommand::Set {
                key,
                value,
                by,
                reason,
                expect,
                request_id,
            } => {
                let value = self.catalogue.value_from_text(key, value)?;
                let cause = self.cause(request_id.as_ref(), ACTION_SET);
                let request = ChangeRequest::set(key, value, &cause, by.clone(), reason);
                self.change(request, key, expect.as_deref(), connection)
                    .await
            }
            FlagsCommand::Unset {
                key,
                by,
                reason,
                expect,
                request_id,
            } => {
                let cause = self.cause(request_id.as_ref(), ACTION_UNSET);
                let request = ChangeRequest::unset(key, &cause, by.clone(), reason);
                self.change(request, key, expect.as_deref(), connection)
                    .await
            }
            FlagsCommand::History { key, limit } => Ok(Report::History(
                changes::history(connection, key.as_deref(), *limit).await?,
            )),
        }
    }

    /// The whole of a command for the `main` of a worker: runs it and writes the JSON of the
    /// result to `out`, or the JSON of the refusal to `refusals`.
    pub async fn execute(
        &self,
        command: &FlagsCommand,
        connection: &mut PgConnection,
        out: &mut impl Write,
        refusals: &mut impl Write,
    ) -> ExitCode {
        let written = match self.run(command, connection).await {
            Ok(report) => write_json(out, &report).map(|()| ExitCode::SUCCESS),
            Err(error) => write_json(refusals, &Refusal::from(&error)).map(|()| ExitCode::FAILURE),
        };
        // A result that could not be written is a failure of the command: its caller got nothing.
        written.unwrap_or(ExitCode::FAILURE)
    }

    async fn change(
        &self,
        request: ChangeRequest,
        key: &str,
        expect: Option<&str>,
        connection: &mut PgConnection,
    ) -> Result<Report, FlagsError> {
        let request = match self.expected(key, expect)? {
            Some(value) => request.expecting(value),
            None => request,
        };
        let applied = changes::change(connection, self.catalogue, &request).await?;
        Ok(Report::Applied(applied))
    }

    /// The cause of one change: this program, and the request the caller named or a new number.
    fn cause(&self, request_id: Option<&FlagRequestId>, action: FlagAction) -> FlagCause {
        let request_id = request_id.map_or_else(FlagRequestId::generate, FlagRequestId::clone);
        FlagCause::new(self.actor.clone(), request_id, action)
            .with_settings(self.setting_names.clone())
    }

    fn expected(&self, key: &str, expect: Option<&str>) -> Result<Option<FlagValue>, FlagsError> {
        Ok(match expect {
            Some(text) => Some(self.catalogue.value_from_text(key, text)?),
            None => None,
        })
    }
}

fn write_json(writer: &mut impl Write, document: &impl Serialize) -> std::io::Result<()> {
    serde_json::to_writer_pretty(&mut *writer, document)?;
    writeln!(writer)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct Worker {
        #[command(subcommand)]
        command: FlagsCommand,
    }

    fn parse(line: &[&str]) -> Result<FlagsCommand, clap::Error> {
        Worker::try_parse_from(std::iter::once(&"worker").chain(line)).map(|worker| worker.command)
    }

    #[test]
    fn the_four_commands_are_read_from_a_command_line() {
        assert_eq!(parse(&["list"]).unwrap(), FlagsCommand::List);
        assert_eq!(
            parse(&[
                "set",
                "api.accept-writes",
                "false",
                "--by",
                "agent:night-watch",
                "--reason",
                "repairing double orders, #412",
                "--expect",
                "true",
                "--request-id",
                "night-watch-0412"
            ])
            .unwrap(),
            FlagsCommand::Set {
                key: "api.accept-writes".to_owned(),
                value: "false".to_owned(),
                by: Author::new("agent:night-watch"),
                reason: "repairing double orders, #412".to_owned(),
                expect: Some("true".to_owned()),
                request_id: Some(FlagRequestId::parse("night-watch-0412").unwrap()),
            }
        );
        assert_eq!(
            parse(&[
                "unset",
                "api.accept-writes",
                "--by",
                "agent:night-watch",
                "--reason",
                "repaired"
            ])
            .unwrap(),
            FlagsCommand::Unset {
                key: "api.accept-writes".to_owned(),
                by: Author::new("agent:night-watch"),
                reason: "repaired".to_owned(),
                expect: None,
                request_id: None,
            }
        );
        assert_eq!(
            parse(&["history"]).unwrap(),
            FlagsCommand::History {
                key: None,
                limit: HISTORY_LIMIT
            }
        );
        assert_eq!(
            parse(&["history", "orders.page-size", "--limit", "3"]).unwrap(),
            FlagsCommand::History {
                key: Some("orders.page-size".to_owned()),
                limit: 3
            }
        );
    }

    #[test]
    fn a_change_without_author_or_reason_is_not_a_command() {
        for line in [
            &["set", "api.accept-writes", "false", "--reason", "why"][..],
            &["set", "api.accept-writes", "false", "--by", "who"][..],
            &["unset", "api.accept-writes", "--reason", "why"][..],
            &["unset", "api.accept-writes", "--by", "who"][..],
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{line:?}"
            );
        }
    }

    #[test]
    fn a_change_that_names_no_request_gets_a_number_of_its_own() {
        let catalogue = Catalogue::parse(r#"{"flags": {}}"#).unwrap();
        let worker = FlagActor::system("worker").unwrap();
        let commands = Commands::new(&catalogue, worker.clone());

        let request = FlagRequestId::parse("night-watch-0412").unwrap();
        let named = commands.cause(Some(&request), ACTION_SET);
        assert_eq!(named.actor(), &worker);
        assert_eq!(named.request_id(), &request);
        assert_eq!(named.action(), &ACTION_SET);

        let first = commands.cause(None, ACTION_UNSET);
        let second = commands.cause(None, ACTION_UNSET);
        assert_eq!(first.actor().as_str(), "system:worker");
        assert_eq!(first.request_id().as_str().len(), 32);
        assert_ne!(first.request_id(), second.request_id());
    }

    #[test]
    fn an_invalid_request_id_is_refused_by_the_parser() {
        let error = parse(&[
            "set",
            "api.accept-writes",
            "false",
            "--by",
            "agent:night-watch",
            "--reason",
            "why",
            "--request-id",
            "a request with spaces",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn a_refusal_carries_code_detail_and_params() {
        let error = FlagsError::Expectation {
            key: "api.accept-writes".to_owned(),
            expected: "true".to_owned(),
            actual: "false".to_owned(),
        };
        let mut written = Vec::new();
        write_json(&mut written, &Refusal::from(&error)).unwrap();
        let document: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(
            document,
            serde_json::json!({
                "code": "flags.expectation_failed",
                "detail": "`api.accept-writes` is `false` and not `true`: another change came first",
                "params": { "key": "api.accept-writes", "expected": "true", "actual": "false" }
            })
        );
    }
}

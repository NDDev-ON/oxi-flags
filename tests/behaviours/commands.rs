//! The commands `list`, `set`, `unset`, `history`, as the worker of a project runs them.

use std::process::ExitCode;

use clap::Parser;
use oxi_flags::command::{Commands, FlagsCommand};
use serde_json::{Value, json};
use sqlx::Connection as _;

use crate::support::{ARRIVAL_LIMIT, Login, Postgres, TestResult, wait_for};
use crate::typed::ProjectFlags;
use crate::{TEST_ACTOR, keys};

const BY: &str = "agent:night-watch";
const WHY: &str = "repairing double orders, #412";

/// The worker of a project, reduced to the commands of the flags.
#[derive(Debug, Parser)]
#[command(name = "worker")]
struct Worker {
    #[command(subcommand)]
    command: WorkerCommand,
}

#[derive(Debug, clap::Subcommand)]
enum WorkerCommand {
    /// The flags of the product.
    Flags {
        #[command(subcommand)]
        command: FlagsCommand,
    },
}

/// What one run of the worker wrote and how it ended.
struct Run {
    succeeded: bool,
    out: Value,
    refusal: Value,
}

/// Runs one command line of the worker on the connection of the system role.
async fn worker(postgres: &Postgres, line: &[&str]) -> TestResult<Run> {
    let WorkerCommand::Flags { command } =
        Worker::try_parse_from(["worker", "flags"].iter().chain(line))?.command;
    let mut sys = postgres.connect(Login::Sys).await?;
    let (mut out, mut refusals) = (Vec::new(), Vec::new());
    let keys = keys()?;
    let code = Commands::new(&keys, crate::worker())
        .execute(&command, &mut sys, &mut out, &mut refusals)
        .await;
    sys.close().await?;
    let document = |written: &[u8]| match written {
        [] => Ok(Value::Null),
        written => serde_json::from_slice(written),
    };
    Ok(Run {
        // An exit code can only be compared through its debug form.
        succeeded: format!("{code:?}") == format!("{:?}", ExitCode::SUCCESS),
        out: document(&out)?,
        refusal: document(&refusals)?,
    })
}

/// The four commands change a key and show the record, each as one JSON document.
#[tokio::test]
async fn the_commands_change_a_key_and_show_the_record() -> TestResult {
    let postgres = Postgres::migrated().await?;

    let set = worker(
        &postgres,
        &[
            "set",
            "api.accept-writes",
            "false",
            "--by",
            BY,
            "--reason",
            WHY,
            "--expect",
            "true",
            "--request-id",
            "night-watch-0412",
        ],
    )
    .await?;
    assert!(set.succeeded, "{}", set.refusal);
    assert_eq!(set.refusal, Value::Null);
    assert_eq!(set.out["key"], "api.accept-writes");
    assert_eq!(set.out["old"], true);
    assert_eq!(set.out["new"], false);
    let change = set.out["change"]
        .as_i64()
        .ok_or("the result names no change")?;

    let list = worker(&postgres, &["list"]).await?;
    assert!(list.succeeded);
    assert_eq!(list.out["last_change"], change);
    assert_eq!(list.out["misfits"], json!([]));
    let writes = &list.out["keys"][0];
    assert_eq!(writes["key"], "api.accept-writes");
    assert_eq!(writes["type"], "boolean");
    assert_eq!(writes["value"], false);
    assert_eq!(writes["source"], "stored");
    assert_eq!(writes["default"], true);
    assert_eq!(writes["changed"]["changed_by"], BY);
    assert_eq!(writes["changed"]["reason"], WHY);
    // The cause of the change: the worker wrote it, under the number its caller gave.
    assert_eq!(writes["changed"]["actor"], TEST_ACTOR);
    assert_eq!(writes["changed"]["request_id"], "night-watch-0412");
    assert_eq!(writes["changed"]["action"], "flags.set");
    assert_eq!(list.out["keys"][1]["changed"], Value::Null);
    assert_eq!(list.out["keys"][2]["remove_with"], "#412");

    let unset = worker(
        &postgres,
        &[
            "unset",
            "api.accept-writes",
            "--by",
            BY,
            "--reason",
            "repaired, #412",
        ],
    )
    .await?;
    assert!(unset.succeeded, "{}", unset.refusal);
    assert_eq!(
        (&unset.out["old"], &unset.out["new"]),
        (&json!(false), &json!(true))
    );

    let history = worker(&postgres, &["history", "api.accept-writes"]).await?;
    assert!(history.succeeded);
    // Every command writes one object, so that something can stand beside the list later.
    assert_eq!(history.out["limit"], 50);
    let records = history.out["changes"]
        .as_array()
        .ok_or("the history has no list of changes")?;
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0]["value"],
        Value::Null,
        "the newest change gave the default back"
    );
    assert_eq!(records[0]["previous"], false);
    assert_eq!(records[0]["reason"], "repaired, #412");
    assert_eq!(records[0]["actor"], TEST_ACTOR);
    assert_eq!(records[0]["action"], "flags.unset");
    // The caller of `unset` named no request, so the change got a number of its own.
    let own_number = records[0]["request_id"]
        .as_str()
        .ok_or("the change names no request")?;
    assert_eq!(own_number.len(), 32, "{own_number}");
    assert_ne!(own_number, "night-watch-0412");
    assert_eq!(records[1]["value"], false);
    assert_eq!(records[1]["previous"], Value::Null);
    assert_eq!(records[1]["changed_by"], BY);
    let newest = worker(&postgres, &["history", "--limit", "1"]).await?;
    assert_eq!(newest.out["changes"].as_array().map(Vec::len), Some(1));
    Ok(())
}

/// A refused command writes one document with code, detail and params, and stores nothing.
#[tokio::test]
async fn a_refused_command_says_why_in_one_document() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let who = ["--by", BY, "--reason", "a test of the refusals"];

    let cases: [(&[&str], &str, Value); 5] = [
        (
            &["set", "orders.no-such-key", "1"],
            "flags.unknown_key",
            json!({ "key": "orders.no-such-key" }),
        ),
        (
            &["set", "api.accept-writes", "off"],
            "flags.wrong_type",
            json!({ "key": "api.accept-writes" }),
        ),
        (
            &["set", "orders.page-size", "501"],
            "flags.outside_limits",
            json!({ "key": "orders.page-size" }),
        ),
        (
            &["set", "orders.page-size", "20", "--expect", "49"],
            "flags.expectation_failed",
            json!({ "key": "orders.page-size", "expected": "49", "actual": "50" }),
        ),
        (
            &["unset", "orders.no-such-key"],
            "flags.unknown_key",
            json!({ "key": "orders.no-such-key" }),
        ),
    ];
    for (line, code, params) in cases {
        let line: Vec<&str> = line.iter().chain(&who).copied().collect();
        let run = worker(&postgres, &line).await?;
        assert!(!run.succeeded, "{line:?}");
        assert_eq!(run.out, Value::Null, "{line:?}");
        assert_eq!(run.refusal["code"], code, "{line:?}");
        assert_eq!(run.refusal["params"], params, "{line:?}");
        assert!(
            run.refusal["detail"]
                .as_str()
                .is_some_and(|detail| !detail.is_empty())
        );
    }

    let short = worker(
        &postgres,
        &[
            "set",
            "api.accept-writes",
            "false",
            "--by",
            "x",
            "--reason",
            "a test of the refusals",
        ],
    )
    .await?;
    assert!(!short.succeeded);
    assert_eq!(short.refusal["code"], "flags.change_refused");
    assert_eq!(short.refusal["params"], json!({ "field": "changed_by" }));

    assert_eq!(
        worker(&postgres, &["history"]).await?.out["changes"],
        json!([]),
        "nothing was stored"
    );
    Ok(())
}

/// One command changes what a running program does: the number of the change it prints is what
/// its caller waits for, to know that a program has it.
#[tokio::test]
async fn one_command_changes_what_a_running_program_does() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let flags = ProjectFlags::connect(postgres.reader()).await?;
    assert!(flags.product().api_accept_writes().await);

    let set = worker(
        &postgres,
        &[
            "set",
            "api.accept-writes",
            "false",
            "--by",
            BY,
            "--reason",
            WHY,
        ],
    )
    .await?;
    assert!(set.succeeded, "{}", set.refusal);
    let change = set.out["change"]
        .as_i64()
        .ok_or("the result names no change")?;

    wait_for(
        flags.store(),
        "the change of the command",
        ARRIVAL_LIMIT,
        |state| state.last_change >= change,
    )
    .await?;
    assert!(!flags.product().api_accept_writes().await);

    flags.store().shutdown().await;
    Ok(())
}

/// A writer that takes nothing, as a closed pipe does.
struct Closed;

impl std::io::Write for Closed {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A command whose result cannot be written has failed for its caller, whatever it did: the caller
/// got nothing. Its exit says so, and the change it made stands in the history.
#[tokio::test]
async fn a_command_whose_result_cannot_be_written_fails() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let keys = keys()?;
    let commands = Commands::new(&keys, crate::worker());
    let WorkerCommand::Flags { command } = Worker::try_parse_from([
        "worker",
        "flags",
        "set",
        "api.accept-writes",
        "false",
        "--by",
        BY,
        "--reason",
        WHY,
    ])?
    .command;

    let mut sys = postgres.connect(Login::Sys).await?;
    let mut refusals = Vec::new();
    let code = commands
        .execute(&command, &mut sys, &mut Closed, &mut refusals)
        .await;
    sys.close().await?;
    assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::FAILURE));

    let history = worker(&postgres, &["history", "api.accept-writes"]).await?;
    assert_eq!(history.out["changes"].as_array().map(Vec::len), Some(1));
    Ok(())
}

/// The command line itself is refused by the parser of the worker, before this crate runs: with
/// the exit code 2 of clap and its text, and nothing is changed. A value below zero is no option.
#[tokio::test]
async fn a_wrong_command_line_ends_with_the_code_of_the_parser() -> TestResult {
    for line in [
        &[
            "flags",
            "set",
            "api.accept-writes",
            "false",
            "--reason",
            WHY,
        ][..],
        &[
            "flags",
            "set",
            "api.accept-writes",
            "false",
            "--by",
            BY,
            "--reason",
            WHY,
            "--loud",
        ][..],
        &["flags", "history", "--limit", "4000000000"][..],
        &["flags", "history", "--limit", "0"][..],
    ] {
        let refused = Worker::try_parse_from(std::iter::once(&"worker").chain(line))
            .err()
            .ok_or_else(|| format!("{line:?} was taken as a command"))?;
        assert_eq!(refused.exit_code(), 2, "{line:?}");
    }

    let negative = Worker::try_parse_from([
        "worker",
        "flags",
        "set",
        "orders.offset",
        "-5",
        "--by",
        BY,
        "--reason",
        WHY,
        "--expect",
        "-3",
    ])?;
    let WorkerCommand::Flags { command } = negative.command;
    assert!(
        format!("{command:?}").contains("value: \"-5\"")
            && format!("{command:?}").contains("expect: Some(\"-3\")"),
        "{command:?}"
    );
    Ok(())
}

/// A key that has left the key file is put to rest by the same command that takes any stored
/// value away.
#[tokio::test]
async fn unset_puts_a_key_to_rest_that_left_the_key_file() -> TestResult {
    let postgres = Postgres::migrated().await?;
    let mut sys = postgres.connect(Login::Sys).await?;
    sqlx::query(
        "INSERT INTO flags.changes (flag_key, value, actor, request_id, action, changed_by, reason)
         VALUES ('orders.left-the-file', 'true', $1, 'an-earlier-release', 'flags.set', $2, $3)",
    )
    .bind(TEST_ACTOR)
    .bind(BY)
    .bind(WHY)
    .execute(&mut sys)
    .await?;
    sys.close().await?;
    assert_eq!(
        worker(&postgres, &["list"]).await?.out["misfits"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let rest = worker(
        &postgres,
        &[
            "unset",
            "orders.left-the-file",
            "--by",
            BY,
            "--reason",
            "the key left the file",
        ],
    )
    .await?;
    assert!(rest.succeeded, "{}", rest.refusal);
    assert_eq!(rest.out["old"], Value::Null);
    assert_eq!(rest.out["new"], Value::Null);
    assert_eq!(
        worker(&postgres, &["list"]).await?.out["misfits"],
        json!([])
    );
    Ok(())
}

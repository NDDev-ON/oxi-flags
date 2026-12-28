//! A PostgreSQL 19 of its own for one test, with the roles a project gives its programs, and a
//! piece of network between a program and that server which a test can break.
//!
//! The container publishes no port on the host: the test asks Docker for the container's own
//! address. It is named uniquely, removed when it stops, and stopped by that name when the test
//! ends. Nothing a test does to it stops its own clock, so a run that was killed leaves a
//! container for three minutes at most and none for good.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use oxi_flags::migrate::{Access, migrate};
use oxi_flags::{FlagStore, REFRESH_INTERVAL, StoreOptions, StoreState};
use sqlx::{AssertSqlSafe, Connection as _, PgConnection};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use uuid::Uuid;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const IMAGE: &str = "postgres:19-alpine";
const IMAGE_ENV: &str = "OXI_FLAGS_TEST_IMAGE";
const DATABASE: &str = "flags_test";
const POSTGRES_PORT: u16 = 5432;
/// The server ends by itself after this time, whatever became of the test. No test runs as long.
const CONTAINER_LIFETIME_SECONDS: &str = "180";
const READY_WITHIN: Duration = Duration::from_secs(60);

/// How long one reading may take in a test before the test calls the promise broken.
pub const READING_TIME: Duration = Duration::from_secs(1);

/// The promise of the crate: a committed change reaches a running program after at most the wait
/// between two readings and the time of one reading. A change that takes longer fails the test.
pub const ARRIVAL_LIMIT: Duration = REFRESH_INTERVAL.saturating_add(READING_TIME);

/// The time limit the tests of an outage give one reading, instead of the five seconds of a
/// product, so that they need not wait as long.
pub const SHORT_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a program with [`SHORT_READ_TIMEOUT`] may take to notice that the table cannot be
/// read, or that it can be read again: the wait for the next reading, the time that reading may
/// take, and the time of one reading more for a slow host.
pub const OUTAGE_LIMIT: Duration = REFRESH_INTERVAL
    .saturating_add(SHORT_READ_TIMEOUT)
    .saturating_add(READING_TIME);

/// The logins of a test database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    /// The superuser the image creates. No program of a product has it.
    Bootstrap,
    /// Owns the schema and runs the migration.
    Migrator,
    /// The API: reads the flags.
    App,
    /// The worker: reads the flags and adds changes.
    Sys,
    /// A login with no right on any table, which takes [`READER_ROLE`].
    Bare,
}

impl Login {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::Migrator => "test_migrator",
            Self::App => "test_app",
            Self::Sys => "test_sys",
            Self::Bare => "test_bare",
        }
    }
}

/// A role without a login that may read the flags, for [`Login::Bare`].
pub const READER_ROLE: &str = "test_flags_reader";

pub struct Postgres {
    container: String,
    address: String,
    password: String,
}

impl Postgres {
    /// Starts a server with the logins of a project and no schema of the flags.
    pub async fn start() -> TestResult<Self> {
        let image = std::env::var(IMAGE_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| IMAGE.to_owned());
        let container = format!("oxi-flags-test-{}", Uuid::new_v4().simple());
        let password = Uuid::new_v4().simple().to_string();
        let run = Command::new("docker")
            .env("POSTGRES_PASSWORD", &password)
            .args(["run", "-d", "--rm", "--name", &container])
            .args(["--label", "oxi-flags-test=1"])
            .args(["--tmpfs", "/var/lib/postgresql/data:rw,size=256m"])
            .args(["-e", "PGDATA=/var/lib/postgresql/data"])
            .args(["-e", "POSTGRES_PASSWORD"])
            .args(["-e", &format!("POSTGRES_USER={}", Login::Bootstrap.name())])
            .args(["-e", &format!("POSTGRES_DB={DATABASE}")])
            .arg(&image)
            .args(["timeout", "-s", "INT", CONTAINER_LIFETIME_SECONDS])
            .args(["docker-entrypoint.sh", "postgres"])
            .output()?;
        if !run.status.success() {
            return Err(format!("docker run: {}", String::from_utf8_lossy(&run.stderr)).into());
        }
        // From here on the container is stopped when this value is dropped.
        let mut postgres = Self {
            container,
            address: String::new(),
            password,
        };
        let inspect = Command::new("docker")
            .args(["inspect", "-f"])
            .arg("{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}")
            .arg(&postgres.container)
            .output()?;
        let address = String::from_utf8_lossy(&inspect.stdout).trim().to_owned();
        if !inspect.status.success() || address.is_empty() {
            return Err(format!(
                "docker inspect gave no address: {}",
                String::from_utf8_lossy(&inspect.stderr)
            )
            .into());
        }
        postgres.address = format!("{address}:{POSTGRES_PORT}");

        let mut bootstrap = postgres.wait_until_ready().await?;
        for login in [Login::Migrator, Login::App, Login::Sys, Login::Bare] {
            postgres
                .run_as_bootstrap(
                    &mut bootstrap,
                    format!(
                        "CREATE ROLE {} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE PASSWORD '{}'",
                        login.name(),
                        postgres.password
                    ),
                )
                .await?;
        }
        for statement in [
            format!(
                "GRANT CREATE ON DATABASE {DATABASE} TO {}",
                Login::Migrator.name()
            ),
            format!(
                "CREATE ROLE {READER_ROLE} NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE"
            ),
            format!(
                "GRANT {READER_ROLE} TO {} WITH INHERIT FALSE, SET TRUE, ADMIN FALSE",
                Login::Bare.name()
            ),
        ] {
            postgres.run_as_bootstrap(&mut bootstrap, statement).await?;
        }
        bootstrap.close().await?;
        Ok(postgres)
    }

    /// Starts a server and brings the schema of the flags up, as a project does: the API reads,
    /// the worker reads and adds, and the bare login reads through its role.
    pub async fn migrated() -> TestResult<Self> {
        let postgres = Self::start().await?;
        postgres.migrate().await?;
        Ok(postgres)
    }

    /// Runs the migration of this crate with the roles of a project.
    pub async fn migrate(&self) -> TestResult {
        let mut migrator = self.connect(Login::Migrator).await?;
        migrate(&mut migrator, &Self::access()).await?;
        migrator.close().await?;
        Ok(())
    }

    pub fn access() -> Access {
        Access::new()
            .reader(Login::App.name())
            .reader(READER_ROLE)
            .writer(Login::Sys.name())
    }

    pub fn address_of(&self, login: Login) -> String {
        self.address_at(&self.address, login)
    }

    fn address_at(&self, host_and_port: &str, login: Login) -> String {
        format!(
            "postgres://{}:{}@{host_and_port}/{DATABASE}",
            login.name(),
            self.password
        )
    }

    pub async fn connect(&self, login: Login) -> TestResult<PgConnection> {
        Ok(PgConnection::connect(&self.address_of(login)).await?)
    }

    /// The options of a program that reads the flags as the API of a project does.
    pub fn reader(&self) -> StoreOptions {
        StoreOptions::new(self.address_of(Login::App))
    }

    /// Runs one statement as the superuser of the image.
    pub async fn as_bootstrap(&self, statement: impl Into<String>) -> TestResult {
        let mut bootstrap = self.connect(Login::Bootstrap).await?;
        self.run_as_bootstrap(&mut bootstrap, statement.into())
            .await?;
        bootstrap.close().await?;
        Ok(())
    }

    async fn run_as_bootstrap(
        &self,
        bootstrap: &mut PgConnection,
        statement: String,
    ) -> TestResult {
        sqlx::query(AssertSqlSafe(statement))
            .execute(bootstrap)
            .await?;
        Ok(())
    }

    async fn wait_until_ready(&self) -> TestResult<PgConnection> {
        let address = self.address_of(Login::Bootstrap);
        let deadline = Instant::now() + READY_WITHIN;
        loop {
            match PgConnection::connect(&address).await {
                Ok(connection) => return Ok(connection),
                Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                Err(error) => {
                    return Err(
                        format!("{IMAGE} was not ready within {READY_WITHIN:?}: {error}").into(),
                    );
                }
            }
        }
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["stop", "-t", "2", &self.container])
            .output();
    }
}

/// What a [`Line`] does with the bytes that reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Passing {
    /// Every byte goes on.
    Everything,
    /// No byte goes on, in either direction, and no connection is closed: a server that does not
    /// answer, or a network that swallows what it is given.
    Nothing,
    /// Every byte goes on until a program sends its commit. The commit reaches the server, and
    /// the answer never comes back: the connection is cut.
    UntilTheCommit,
}

/// A piece of network between a program and the server of a test, inside the test itself. It
/// passes every byte until the test tells it otherwise, and it is gone with the test: nothing of
/// it stays on the host when a run is killed.
///
/// It is no stand-in for the server. The real PostgreSQL answers; the line only decides which
/// bytes arrive.
pub struct Line {
    port: u16,
    passing: watch::Sender<Passing>,
    accepting: tokio::task::JoinHandle<()>,
}

impl Line {
    /// Opens a line to the server of the test, on a port of the loopback that the system picks.
    pub async fn to(postgres: &Postgres) -> TestResult<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let (passing, watched) = watch::channel(Passing::Everything);
        let server = postgres.address.clone();
        let accepting = tokio::spawn(async move {
            while let Ok((program, _)) = listener.accept().await {
                tokio::spawn(carry(program, server.clone(), watched.clone()));
            }
        });
        Ok(Self {
            port,
            passing,
            accepting,
        })
    }

    /// The address of the database for a program that reaches it over this line.
    pub fn address_of(&self, postgres: &Postgres, login: Login) -> String {
        postgres.address_at(&format!("127.0.0.1:{}", self.port), login)
    }

    /// From now on no byte arrives, and no connection is closed.
    pub fn go_silent(&self) {
        self.passing.send_replace(Passing::Nothing);
    }

    /// From now on every byte arrives again.
    pub fn pass_again(&self) {
        self.passing.send_replace(Passing::Everything);
    }

    /// The next commit reaches the server, and its answer does not come back.
    pub fn cut_at_the_commit(&self) {
        self.passing.send_replace(Passing::UntilTheCommit);
    }

    /// Takes the line down: whoever connects now is refused.
    pub async fn take_down(self) {
        self.accepting.abort();
        // The listener is dropped with its task; waiting for the task makes that certain.
        let _ = self.accepting.await;
    }
}

/// Carries the bytes of one connection both ways, as the line is told to.
async fn carry(program: TcpStream, server: String, mut passing: watch::Receiver<Passing>) {
    let Ok(server) = TcpStream::connect(&server).await else {
        return;
    };
    let (mut from_program, mut to_program) = program.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let cut = Arc::new(AtomicBool::new(false));

    let mut passing_back = passing.clone();
    let cut_back = Arc::clone(&cut);
    let back = tokio::spawn(async move {
        let mut bytes = vec![0_u8; 16 * 1024];
        while let Ok(count @ 1..) = from_server.read(&mut bytes).await {
            if wait_while_silent(&mut passing_back).await.is_err()
                || cut_back.load(Ordering::SeqCst)
                || to_program.write_all(&bytes[..count]).await.is_err()
            {
                break;
            }
        }
        // Dropping the half that writes to the program ends its connection.
    });

    let mut bytes = vec![0_u8; 16 * 1024];
    while let Ok(count @ 1..) = from_program.read(&mut bytes).await {
        if wait_while_silent(&mut passing).await.is_err() {
            break;
        }
        let commit = *passing.borrow() == Passing::UntilTheCommit
            && bytes[..count].windows(6).any(|window| window == b"COMMIT");
        if commit {
            // First nothing comes back any more, then the commit goes to the server.
            cut.store(true, Ordering::SeqCst);
        }
        if to_server.write_all(&bytes[..count]).await.is_err() {
            break;
        }
        if commit {
            // The server answers the commit; the other half reads that answer, drops it and
            // ends the connection of the program.
            let _ = back.await;
            return;
        }
    }
    back.abort();
}

/// Holds the bytes of a connection back while the line is silent.
async fn wait_while_silent(passing: &mut watch::Receiver<Passing>) -> Result<(), ()> {
    passing
        .wait_for(|passing| *passing != Passing::Nothing)
        .await
        .map(|_| ())
        .map_err(|_| ())
}

/// Waits until the store reports a state that fulfils `condition`, and fails after `limit`.
pub async fn wait_for(
    store: &FlagStore,
    what: &str,
    limit: Duration,
    condition: impl Fn(&StoreState) -> bool,
) -> TestResult<StoreState> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let state = store.state();
        if condition(&state) {
            return Ok(state);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "{what} did not happen within {limit:?}; the store says {state:?}"
            )
            .into());
        }
        // The state also changes with time alone, when no reading comes back, so the store is
        // asked again and not only told to wake the test.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The names of the log events of one test, in the order they were written.
#[derive(Clone, Default)]
pub struct EventNames(Arc<Mutex<Vec<&'static str>>>);

impl EventNames {
    /// Records the events of this thread until the guard is dropped. The tests run on the thread
    /// of their runtime, so the reading of a store writes its events here too.
    pub fn record() -> (Self, tracing::subscriber::DefaultGuard) {
        let names = Self::default();
        let subscriber = tracing_subscriber::registry().with(names.clone());
        (names, tracing::subscriber::set_default(subscriber))
    }

    pub fn count(&self, name: &str) -> usize {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|recorded| **recorded == name)
            .count()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for EventNames {
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.metadata().name());
    }
}

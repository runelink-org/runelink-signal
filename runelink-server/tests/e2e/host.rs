use std::{
    fs::{self, File},
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{self, Child, Command},
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::Duration,
};

use reqwest::Url;
use runelink_client::requests;
use runelink_types::{Host, UserRef};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use tokio::{runtime::Runtime, time};
use uuid::Uuid;

use crate::TIMEOUT;

pub const MAX_ASSET_BYTES: u64 = 60_000;
pub const MAX_DAILY_UPLOAD_BYTES: u64 = 100_000;

/// A loopback port that is free, and stays so until something uses it, or while
/// it restarts. Systems give connections higher ports than these, other tests
/// get other ones, and other test runs start elsewhere.
pub fn free_port() -> u16 {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    loop {
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let offset = (process::id() * 100 + count) % 20_000;
        let port = (12_000 + offset) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A `runelink-server` process that runs one host on a free loopback port,
/// with a new database. Dropping it, even in a panic, stops the process and
/// deletes the database.
pub struct TestHost {
    pub host: Host,
    database: String,
    /// Holds the host's config, keys, and log.
    dir: PathBuf,
    /// More environment variables for the process.
    env: Vec<(String, String)>,
    process: Option<Child>,
}

impl TestHost {
    pub async fn start() -> Self {
        Self::start_with(|_, _| String::new(), Vec::new()).await
    }

    /// Starts a host that only these users may use, given its name.
    pub async fn start_limited(
        allowed_users: impl FnOnce(&Host) -> Vec<UserRef>,
    ) -> Self {
        Self::start_with(
            |host, _| {
                let users = allowed_users(host)
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                format!("allowed_users = {users:?}\n")
            },
            Vec::new(),
        )
        .await
    }

    /// Starts a host with more settings, given its name and directory, and
    /// environment variables.
    pub async fn start_with(
        settings: impl FnOnce(&Host, &Path) -> String,
        env: Vec<(String, String)>,
    ) -> Self {
        let port = free_port();
        let database = format!("runelink_e2e_{}", Uuid::new_v4().simple());
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&database);
        // Created first, so that it cleans up if anything below panics
        let mut host = Self {
            host: Host::parse(&format!("127.0.0.1:{port}")).unwrap(),
            database,
            dir,
            env,
            process: None,
        };
        let sql = format!("CREATE DATABASE {}", host.database);
        execute(&postgres_url(), sql).await;
        fs::create_dir_all(&host.dir).unwrap();
        let database_url = host.database_url();
        let database_url = database_url.as_str();
        let key_dir = host.dir.join("keys");
        let asset_dir = host.asset_dir();
        let settings = settings(&host.host, &host.dir);
        fs::write(
            host.dir.join("config.toml"),
            format!(
                "[[hosts]]\n\
                 public_host = \"127.0.0.1\"\n\
                 public_port = {port}\n\
                 bind_host = \"127.0.0.1\"\n\
                 secure = false\n\
                 database_url = {database_url:?}\n\
                 key_dir = {key_dir:?}\n\
                 asset_dir = {asset_dir:?}\n\
                 max_asset_bytes = {MAX_ASSET_BYTES}\n\
                 max_daily_upload_bytes = {MAX_DAILY_UPLOAD_BYTES}\n\
                 min_free_disk_bytes = 0\n\
                 {settings}"
            ),
        )
        .unwrap();
        host.run().await;
        host
    }

    fn database_url(&self) -> Url {
        let mut url = postgres_url();
        url.set_path(&self.database);
        url
    }

    /// Changes the host's database, for what users can't do or wait for.
    pub async fn execute(&self, sql: &str) {
        execute(&self.database_url(), sql.into()).await;
    }

    /// Where the host stores files.
    pub fn asset_dir(&self) -> PathBuf {
        self.dir.join("assets")
    }

    /// Adds to the host's config, for when it runs again.
    pub fn add_config(&self, config: &str) {
        let mut file = File::options()
            .append(true)
            .open(self.dir.join("config.toml"))
            .unwrap();
        file.write_all(config.as_bytes()).unwrap();
    }

    /// Runs `runelink-server` with the host's config, writing to its log.
    pub fn command(&self) -> Command {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.dir.join("log"))
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_runelink-server"));
        command
            .env("RUNELINK_CONFIG", self.dir.join("config.toml"))
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        command
    }

    /// Runs the host's process, again if it was killed, until it is ready.
    pub async fn run(&mut self) {
        assert!(self.process.is_none(), "the host is already running");
        let process = self.command().spawn().unwrap();
        let process = self.process.insert(process);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let api_url = self.host.api_url(false);
        time::timeout(TIMEOUT, async {
            while requests::ping(&client, &api_url).await.is_err() {
                if let Some(status) = process.try_wait().unwrap() {
                    panic!("the host stopped while starting: {status}");
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the host didn't start in time");
    }

    /// Restarts the host with its config changed.
    pub async fn restart_with(
        &mut self,
        change: impl FnOnce(String) -> String,
    ) {
        self.kill();
        self.change_config(change);
        self.run().await;
    }

    /// Changes the config, which the host reads when it starts.
    pub fn change_config(&self, change: impl FnOnce(String) -> String) {
        let path = self.dir.join("config.toml");
        let config = fs::read_to_string(&path).unwrap();
        fs::write(path, change(config)).unwrap();
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What the host has logged so far.
    pub fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }

    /// Connects to the host's database.
    pub async fn connect_database(&self) -> PgConnection {
        PgConnection::connect(self.database_url().as_str())
            .await
            .unwrap()
    }

    /// Asks the process to stop, and waits until it has.
    pub fn stop(&mut self) {
        use rustix::process::{Pid, Signal, kill_process};

        let mut process = self.process.take().expect("the host runs");
        let id = Pid::from_raw(process.id() as i32).unwrap();
        kill_process(id, Signal::TERM).unwrap();
        process.wait().unwrap();
    }

    /// Stops the process at once, as a crash would.
    pub fn kill(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.kill().unwrap();
            process.wait().unwrap();
        }
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.kill();
        if thread::panicking() {
            eprintln!("Log of {}:\n{}", self.host, self.log());
        }
        let _ = fs::remove_dir_all(&self.dir);
        let sql =
            format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database);
        // The test's own runtime can't be blocked on here
        let dropped = thread::spawn(|| {
            let url = postgres_url();
            Runtime::new().unwrap().block_on(execute(&url, sql));
        })
        .join();
        // A second panic would abort before other hosts clean up
        if !thread::panicking() {
            dropped.expect("the test database should be dropped");
        }
    }
}

/// The Postgres server that `DATABASE_URL` names, in the environment or
/// `runelink-server/.env`.
fn postgres_url() -> Url {
    dotenvy::var("DATABASE_URL")
        .expect("set DATABASE_URL to a Postgres server for the test databases")
        .parse()
        .expect("DATABASE_URL should be a URL")
}

async fn execute(database_url: &Url, sql: String) {
    time::timeout(TIMEOUT, async {
        let mut connection = PgConnection::connect(database_url.as_str())
            .await
            .expect("end-to-end tests need the Postgres at DATABASE_URL");
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut connection)
            .await
            .unwrap();
    })
    .await
    .expect("Postgres didn't respond in time");
}

//! Keeps signal-cli running.

use std::{
    fs,
    io::{self, Write},
    process::Stdio,
    time::Duration,
};

use tokio::{
    process::{Child, Command},
    time::{self, Instant},
};

use super::{Client, Config};

/// The version that this was written against and tested with.
const TESTED_VERSION: &str = "0.14.11";

const CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// signal-cli connects to Signal for each account before it answers.
const START_TIMEOUT: Duration = Duration::from_secs(90);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(15);
/// How long signal-cli may fail to answer before it is replaced.
const HANG_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const MIN_RESTART_DELAY: Duration = Duration::from_secs(1);
const MAX_RESTART_DELAY: Duration = Duration::from_secs(60);

/// Runs signal-cli, starting it again whenever it stops, until the client is
/// told to stop.
pub async fn run(config: &Config, client: &Client) {
    let mut delay = MIN_RESTART_DELAY;
    loop {
        let started = Instant::now();
        let reason = run_once(config, client).await;
        if client.is_stopping() {
            return;
        }
        if started.elapsed() > MAX_RESTART_DELAY {
            delay = MIN_RESTART_DELAY;
        }
        log::warn!("{reason}. Starting signal-cli again in {delay:?}");
        tokio::select! {
            () = time::sleep(delay) => {}
            () = client.stopping() => return,
        }
        delay = (delay * 2).min(MAX_RESTART_DELAY);
    }
}

/// Runs signal-cli until it stops or has to, returning why.
async fn run_once(config: &Config, client: &Client) -> String {
    let mut process = match Process::find_or_start(config, client).await {
        Ok(process) => process,
        Err(reason) => return reason,
    };
    let reason = tokio::select! {
        reason = process.run(client) => reason,
        () = client.stopping() => "This host stops".into(),
    };
    client.is_up.send_replace(false);
    process.stop().await;
    reason
}

/// A signal-cli daemon of this host.
pub enum Process {
    Started(Child),
    /// One that outlived a crash of this host, by its ID.
    Found(u32),
}

impl Process {
    /// One that outlived a crash still has the events that arrived since, so
    /// it is used rather than replaced.
    pub async fn find_or_start(
        config: &Config,
        client: &Client,
    ) -> Result<Self, String> {
        claim_data_dir(config)?;
        let arguments = arguments(config);
        if let Some((id, command_line)) = find_daemon(config) {
            let mut found = Self::Found(id);
            if command_line.ends_with(&arguments) {
                log::info!("Using the signal-cli that is already running");
                return Ok(found);
            }
            log::info!("Replacing a signal-cli that has other settings");
            found.stop().await;
        }
        // It could be someone else's, with their account
        if client.check().await {
            return Err(format!(
                "Something else uses port {}, which has to be for this host's \
                 signal-cli only",
                config.port
            ));
        }
        check_data_dir(config);
        Command::new(&config.command)
            .args(arguments)
            // Or else Java can't use files with other characters in their names
            .env("LC_ALL", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map(Self::Started)
            .map_err(|error| {
                format!(
                    "Couldn't run signal-cli at `{}`: {error}",
                    config.command.display()
                )
            })
    }

    /// Wait for it to answer, unless it stops or takes too long.
    pub async fn wait_until_up(
        &mut self,
        client: &Client,
    ) -> Result<(), String> {
        let up = time::timeout(START_TIMEOUT, async {
            while !client.check().await {
                time::sleep(CHECK_INTERVAL).await;
            }
        });
        tokio::select! {
            reason = self.wait() => Err(reason),
            up = up => up.map_err(|_| "signal-cli didn't start in time".into()),
        }
    }

    /// Returns why it stopped or has to.
    async fn run(&mut self, client: &Client) -> String {
        if let Err(reason) = self.wait_until_up(client).await {
            return reason;
        }
        match client.version().await {
            Ok(version) if version.starts_with(TESTED_VERSION) => {
                log::info!("signal-cli is running");
            }
            Ok(version) => log::warn!(
                "signal-cli {version} is running, but this host was only \
                 tested with {TESTED_VERSION}"
            ),
            Err(error) => return error.to_string(),
        }
        client.is_up.send_replace(true);
        tokio::select! {
            reason = self.wait() => reason,
            () = hangs(client) => "signal-cli stopped answering".into(),
            () = client.restart.notified() => {
                "signal-cli has to load the account again".into()
            }
        }
    }

    /// Wait for it to stop, returning how it did.
    async fn wait(&mut self) -> String {
        match self {
            Self::Started(child) => match child.wait().await {
                Ok(status) => format!("signal-cli stopped ({status})"),
                Err(error) => format!("Lost track of signal-cli: {error}"),
            },
            Self::Found(id) => {
                while command_line(*id).is_some() {
                    time::sleep(CHECK_INTERVAL).await;
                }
                "signal-cli stopped".into()
            }
        }
    }

    /// Stop it, which lets it finish what it is doing first.
    pub async fn stop(&mut self) {
        let id = match self {
            Self::Started(child) => child.id(),
            Self::Found(id) => Some(*id),
        };
        // It was waited for already
        let Some(id) = id else { return };
        end_process(id, false);
        if time::timeout(STOP_TIMEOUT, self.wait()).await.is_err() {
            match self {
                Self::Started(child) => {
                    let _ = child.start_kill();
                }
                Self::Found(id) => end_process(*id, true),
            }
            self.wait().await;
        }
    }
}

/// Returns once signal-cli hasn't answered for a while.
async fn hangs(client: &Client) {
    let mut last_answer = Instant::now();
    while last_answer.elapsed() < HANG_TIMEOUT {
        time::sleep(HEALTH_CHECK_INTERVAL).await;
        if client.accounts().await.is_ok() {
            last_answer = Instant::now();
        }
    }
}

/// Only ever names the data directory, so that nobody else on the machine
/// learns the account from the list of processes.
fn arguments(config: &Config) -> Vec<String> {
    [
        "--scrub-log",
        "--data-dir",
        &config.data_dir.to_string_lossy(),
        // Messages for someone whose safety number changed then fail, until
        // the new one is trusted
        "--trust-new-identities",
        "on-first-use",
        "daemon",
        "--http",
        &format!("127.0.0.1:{}", config.port),
        // So that messages stay with Signal while nobody reads the events
        "--receive-mode",
        "on-connection",
        "--no-receive-stdout",
        "--ignore-avatars",
        "--ignore-stickers",
        "--ignore-stories",
    ]
    .map(String::from)
    .into()
}

/// This user's signal-cli daemon for the data directory, if one runs, with its
/// command line. Only Linux tells, so elsewhere one that outlived a crash has
/// to be stopped by hand.
fn find_daemon(config: &Config) -> Option<(u32, Vec<String>)> {
    let data_dir = config.data_dir.to_string_lossy();
    fs::read_dir("/proc").ok()?.find_map(|entry| {
        let id = entry.ok()?.file_name().to_str()?.parse().ok()?;
        let command_line = command_line(id)?;
        let has_data_dir = command_line
            .windows(2)
            .any(|pair| pair[0] == "--data-dir" && pair[1] == data_dir);
        let is_daemon = command_line.iter().any(|part| part == "daemon");
        (has_data_dir && is_daemon).then_some((id, command_line))
    })
}

/// A running process's command line, if it is this user's.
fn command_line(id: u32) -> Option<Vec<String>> {
    // Other users' processes don't show this
    fs::read_link(format!("/proc/{id}/exe")).ok()?;
    let command_line = fs::read(format!("/proc/{id}/cmdline")).ok()?;
    let command_line = String::from_utf8_lossy(&command_line);
    let parts = command_line.trim_end_matches('\0').split('\0');
    Some(parts.map(String::from).collect())
}

/// Keep other hosts from using the data directory, as they would show the
/// account's messages to their own user.
fn claim_data_dir(config: &Config) -> Result<(), String> {
    let path = config.data_dir.join("runelink-host");
    let claim = || {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.recursive(true).create(&config.data_dir)?;
        match fs::File::create_new(&path) {
            Ok(mut file) => file.write_all(config.host.as_str().as_bytes())?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        fs::read_to_string(&path)
    };
    match claim() {
        Ok(host) if host == config.host.as_str() => Ok(()),
        Ok(host) => Err(format!(
            "signal.data_dir is used by the host {host} already, so choose \
             another one. If that was this host's name before, delete `{}`",
            path.display()
        )),
        Err(error) => {
            Err(format!("Couldn't use `{}`: {error}", path.display()))
        }
    }
}

fn check_data_dir(config: &Config) {
    #[cfg(unix)]
    if let Ok(metadata) = fs::metadata(&config.data_dir)
        && std::os::unix::fs::PermissionsExt::mode(&metadata.permissions())
            & 0o077
            != 0
    {
        log::warn!(
            "Other users of this machine may be able to read the Signal \
             account's keys. Only let your own user into `{}`, such as with \
             `chmod 700`.",
            config.data_dir.display()
        );
    }
}

/// Ask a process to end, or make it.
#[cfg(unix)]
fn end_process(id: u32, forcibly: bool) {
    use rustix::process::{Pid, Signal, kill_process};

    let signal = if forcibly { Signal::KILL } else { Signal::TERM };
    if let Some(id) = Pid::from_raw(id as i32)
        && let Err(error) = kill_process(id, signal)
    {
        log::debug!("Couldn't end signal-cli: {error}");
    }
}

/// Elsewhere, only processes that this one started can be ended.
#[cfg(not(unix))]
fn end_process(_id: u32, _forcibly: bool) {}

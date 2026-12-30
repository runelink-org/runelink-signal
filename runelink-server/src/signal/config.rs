//! The `[hosts.signal]` table of a host's config.

use std::{path::PathBuf, sync::Arc};

use runelink_types::{Host, UserRef};
use serde::Deserialize;
use tokio::sync::Notify;

use super::cli;
use crate::config::parse_user;

/// How this host connects to Signal.
#[derive(Clone, Debug)]
pub struct SignalConfig {
    /// The person whose Signal account it is, on their home host.
    pub user: UserRef,
    pub cli: cli::Config,
    /// Told when there is something new to send, or it can be sent again.
    pub outbox: Arc<Notify>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct RawSignalConfig {
    user: String,
    #[serde(default = "default_command")]
    command: PathBuf,
    data_dir: PathBuf,
    #[serde(default = "default_port")]
    port: u16,
}

fn default_command() -> PathBuf {
    "signal-cli".into()
}

fn default_port() -> u16 {
    7583
}

impl RawSignalConfig {
    /// Check the settings of this host, given whether it is limited to some
    /// users already.
    pub fn validate(
        self,
        host: &Host,
        is_limited: bool,
    ) -> Result<SignalConfig, String> {
        if is_limited {
            return Err(
                "a host with a signal section only lets that user use \
                        it, so allowed_users can't be set too"
                    .into(),
            );
        }
        let user = parse_user(&self.user).ok_or_else(|| {
            format!("`{}` in signal.user isn't `name@host`", self.user)
        })?;
        if user.host == *host {
            return Err("signal.user must be a user of another host".into());
        }
        Ok(SignalConfig {
            user,
            cli: cli::Config {
                host: host.clone(),
                command: self.command,
                data_dir: self.data_dir,
                port: self.port,
            },
            outbox: Arc::default(),
        })
    }
}

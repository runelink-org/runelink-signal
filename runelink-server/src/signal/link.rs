//! Links this host to the person's Signal account from the terminal.

use std::io::{self, Write};

use qrcode::{QrCode, render::unicode};
use reqwest::StatusCode;
use runelink_client::{Error, requests};

use super::{
    Aci, SignalConfig,
    cli::{Client, Process},
};
use crate::{db::DbPool, queries};

/// What the account is linked to shows on the phone.
const DEVICE_NAME: &str = "Runelink";

type LinkResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Show a code to scan with the phone, wait until it is scanned, and store
/// which account it was, which is then the only one that this host uses.
/// `secure` is whether other hosts are reached over HTTPS.
pub async fn link(
    pool: &DbPool,
    config: &SignalConfig,
    secure: bool,
) -> LinkResult<()> {
    let user = &config.user;
    let http = reqwest::Client::new();
    let home = user.host.api_url(secure);
    match requests::users::fetch_by_ref(&http, &home, None, user.clone()).await
    {
        Ok(_) => {}
        // One that is limited to some users doesn't tell others who is there
        Err(Error::Status(StatusCode::UNAUTHORIZED, _)) => println!(
            "Couldn't check that {user} exists, since {home} is limited to \
             some users. Make sure that the name is right, and that its \
             allowed_users also has a user of this host, or it won't let this \
             host connect.\n",
            home = user.host,
        ),
        Err(error) => {
            return Err(
                format!("Couldn't find signal.user {user}: {error}").into()
            );
        }
    }
    println!(
        "This links a Signal account to this host, for {user}.\n\n\
         Signal's encryption ends here. This host stores the messages, and \
         sends them to {home}. Whoever runs {home} can read them like any \
         other messages there, and can also write to anyone in Signal as you. \
         Only go on if that is you or someone you trust, and are fine with \
         that for everyone who writes to you.\n",
        user = config.user,
        home = config.user.host,
    );
    let client = Client::new(config.cli.port)?;
    // Used if this host is running already
    let mut process = Process::find_or_start(&config.cli, &client).await?;
    let linked = match process.wait_until_up(&client).await {
        Ok(()) => link_with(&client, pool, config).await,
        Err(reason) => Err(reason.into()),
    };
    if let Process::Started(_) = process {
        process.stop().await;
    }
    linked
}

async fn link_with(
    client: &Client,
    pool: &DbPool,
    config: &SignalConfig,
) -> LinkResult<()> {
    let stored = queries::signal::find_account(pool).await?;
    let stored = stored.map(|account| account.aci);
    let accounts = client.accounts().await?;
    let aci = match (stored, accounts.as_slice()) {
        (Some(stored), accounts) if accounts.contains(&stored) => {
            println!("The account is linked already.");
            return Ok(());
        }
        // Linked before, but then this was interrupted
        (None, [aci]) => {
            confirm(&format!(
                "`{}` already has a linked Signal account. Is it that of {}?",
                config.cli.data_dir.display(),
                config.user
            ))?;
            *aci
        }
        _ => scan(client).await?,
    };
    match stored {
        Some(stored) if stored != aci => {
            return Err("This host was linked to another Signal account \
                        before, so it doesn't use this one. Remove it from \
                        the linked devices on the phone. To change accounts, \
                        start over with a new database and data_dir."
                .into());
        }
        Some(_) => {}
        None => {
            queries::signal::insert_account(pool, aci, &config.user).await?;
        }
    }
    println!(
        "\nThe account is linked. Its messages arrive while this host runs."
    );
    Ok(())
}

fn confirm(question: &str) -> LinkResult<()> {
    print!("{question} [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim().eq_ignore_ascii_case("y") {
        Ok(())
    } else {
        Err("Choose another data_dir to link another account.".into())
    }
}

async fn scan(client: &Client) -> LinkResult<Aci> {
    loop {
        let uri = client.start_link().await?;
        let code = QrCode::new(&uri)?
            .render::<unicode::Dense1x2>()
            // Terminals usually have light text on a dark background
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .build();
        println!(
            "{code}\n\nOn your phone, open Signal's settings, then Linked \
             devices, and scan this code. Press Ctrl+C to stop."
        );
        if let Some(aci) = client.finish_link(&uri, DEVICE_NAME).await? {
            return Ok(aci);
        }
        println!("\nNobody scanned that code in time, so here is a new one.");
    }
}

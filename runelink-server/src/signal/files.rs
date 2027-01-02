//! Moves files between signal-cli and this host's asset storage.
//!
//! signal-cli downloads whatever comes with a message before this host hears of
//! it, also what isn't shown here, such as the previews of links. That is
//! deleted after a while, as forwarded messages can share a file. Only view-once
//! media is deleted as soon as the message is stored.

use std::{
    io::{self, ErrorKind},
    path::{self, Path, PathBuf},
    time::Duration,
};

use runelink_types::{
    UserRef,
    asset::{
        Asset, AssetId, DEFAULT_CONTENT_TYPE, MAX_ATTACHMENTS, NewAsset,
        is_file_name,
    },
    channel::TextChannelId,
    message::MessageIdempotencyKey,
};
use tokio::{fs, time::sleep};

use super::{RETRY_DELAY, Signal, cli::File};
use crate::{
    asset_storage::{remove_file, storage_error},
    error::{ApiError, ApiResult},
    ops,
    state::AppState,
};

/// How often to look for old downloads, and how old those are.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// How often to try storing a file.
const MAX_ATTEMPTS: u32 = 3;

/// Store files from Signal for a new message. Returns their IDs, and the lines
/// that stand for those that couldn't be stored.
pub async fn import(
    state: &AppState,
    signal: &Signal,
    text_channel_id: TextChannelId,
    author: &UserRef,
    files: &[File],
) -> (Vec<AssetId>, Vec<&'static str>) {
    let mut asset_ids = Vec::new();
    let mut missing = Vec::new();
    for file in files {
        if asset_ids.len() == MAX_ATTACHMENTS {
            missing.push(file.placeholder);
            continue;
        }
        let import = import_file(state, signal, text_channel_id, author, file);
        let imported = tokio::select! {
            biased;
            // There is only time to store texts
            () = signal.cli.stopping() => None,
            imported = import => imported,
        };
        match imported {
            Some(asset_id) => asset_ids.push(asset_id),
            None => missing.push(file.placeholder),
        }
    }
    (asset_ids, missing)
}

async fn import_file(
    state: &AppState,
    signal: &Signal,
    text_channel_id: TextChannelId,
    author: &UserRef,
    file: &File,
) -> Option<AssetId> {
    for attempt in 1.. {
        let error = match try_import(
            state,
            signal,
            text_channel_id,
            author,
            file,
        )
        .await
        {
            Ok(asset_id) => return Some(asset_id),
            Err(error) => error,
        };
        log::warn!("Couldn't store a file from Signal: {error}");
        let is_final = matches!(
            error,
            ApiError::NotFound
                | ApiError::BadRequest(_)
                | ApiError::Conflict(_)
        );
        if is_final || attempt == MAX_ATTEMPTS {
            break;
        }
        sleep(RETRY_DELAY).await;
    }
    None
}

async fn try_import(
    state: &AppState,
    signal: &Signal,
    text_channel_id: TextChannelId,
    author: &UserRef,
    file: &File,
) -> ApiResult<AssetId> {
    let path = file
        .id
        .as_deref()
        .and_then(|id| signal.config.cli.download(id));
    let opened = fs::File::open(path.ok_or(ApiError::NotFound)?)
        .await
        .map_err(|error| match error.kind() {
            // signal-cli couldn't download it
            ErrorKind::NotFound => ApiError::NotFound,
            _ => storage_error(error),
        })?;
    let size = opened.metadata().await.map_err(storage_error)?.len();
    let mut new_asset = NewAsset {
        name: file.name.clone(),
        content_type: file.content_type.clone(),
        size,
    };
    // The sender can choose anything
    if !is_file_name(&new_asset.name) {
        new_asset.name = "file".into();
    }
    if new_asset.validate().is_err() {
        new_asset.content_type = DEFAULT_CONTENT_TYPE.into();
    }
    ops::assets::import(state, text_channel_id, author, &new_asset, opened)
        .await
}

/// Delete what signal-cli downloaded, along with the previews of it.
pub async fn discard(signal: &Signal, ids: &[String]) {
    for id in ids
        .iter()
        .flat_map(|id| [id.clone(), format!("{id}.preview")])
    {
        if let Some(path) = signal.config.cli.download(&id) {
            // Logs why it fails, and then it is swept up later
            let _ = remove_file(&path).await;
        }
    }
}

/// Delete old downloads of signal-cli.
pub async fn sweep(signal: &Signal) {
    if let Err(error) = sweep_dir(&signal.config.cli.downloads()).await
        && error.kind() != ErrorKind::NotFound
    {
        log::error!("Couldn't delete old downloads of signal-cli: {error}");
    }
}

async fn sweep_dir(dir: &Path) -> io::Result<()> {
    let mut files = fs::read_dir(dir).await?;
    while let Some(file) = files.next_entry().await? {
        // signal-cli can rename it meanwhile
        let modified = file.metadata().await.and_then(|it| it.modified());
        let age = modified.map(|time| time.elapsed().unwrap_or_default());
        if age.is_ok_and(|age| age > SWEEP_INTERVAL) {
            // Logs why it fails
            let _ = remove_file(&file.path()).await;
        }
    }
    Ok(())
}

/// Files for signal-cli to send, which are deleted when this is dropped.
#[derive(Debug, Default)]
pub struct Outgoing {
    dir: Option<PathBuf>,
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Copy the files of a message to where signal-cli can read them, under their
/// names, since that is what it sends them with.
pub async fn export(
    state: &AppState,
    signal: &Signal,
    id: MessageIdempotencyKey,
    assets: &[Asset],
) -> ApiResult<Outgoing> {
    let mut outgoing = Outgoing::default();
    if assets.is_empty() {
        return Ok(outgoing);
    }
    // signal-cli may run in another directory
    let dir = path::absolute(signal.config.cli.outgoing().join(id.to_string()))
        .map_err(storage_error)?;
    outgoing.dir = Some(dir.clone());
    for asset in assets {
        let dir = dir.join(asset.id.to_string());
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        let created = builder.recursive(true).create(&dir).await;
        created.map_err(storage_error)?;
        let path = dir.join(&asset.name);
        state.asset_storage.copy_to(asset, &path).await?;
        outgoing.paths.push(path);
        outgoing.bytes += asset.size;
    }
    Ok(outgoing)
}

/// Delete what was left to send when this host stopped.
pub fn clear_outgoing(signal: &Signal) {
    let _ = std::fs::remove_dir_all(signal.config.cli.outgoing());
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[tokio::test]
    async fn only_old_downloads_are_deleted() {
        let dir = std::env::temp_dir().join(AssetId::new().to_string());
        std::fs::create_dir(&dir).unwrap();
        for (name, age) in
            [("old", SWEEP_INTERVAL * 2), ("new", Duration::ZERO)]
        {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        }
        sweep_dir(&dir).await.unwrap();
        assert!(!dir.join("old").exists());
        assert!(dir.join("new").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

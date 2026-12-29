use crate::{
    Args,
    network::{Mode, Network},
    resume::Destination,
    setup,
    transfer::Transfer,
};
use anyhow::{Context, Result, bail, ensure};
use indicatif::BinaryBytes;
use librqbit::{AddTorrent, AddTorrentOptions, Magnet, Session, storage::StorageFactoryExt};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use url::Url;

pub async fn run(args: Args) -> Result<()> {
    let mut input = String::new();
    let uri = if args.input.as_os_str() == "-" {
        io::stdin().read_line(&mut input)?;
        input.trim()
    } else {
        args.input.to_str().context("expected a magnet link")?
    };
    ensure!(uri.starts_with("magnet:?"), "expected a quoted magnet link");
    let magnet = Magnet::parse(uri)?;
    let hash = magnet.as_id20().context("expected a v1 magnet")?;
    let url = Url::parse(uri)?;
    let timeout = Duration::from_secs(args.timeout.unwrap_or(300));
    let network = tokio::time::timeout(timeout, Network::receiver(&args, &url))
        .await
        .context("Timed out resolving direct peers. Check DNS or use an IP address.")??;
    let parent = args.output.unwrap_or_else(|| PathBuf::from("."));
    let session = network
        .start_session(args.port, !magnet.trackers.is_empty(), parent.clone())
        .await?;
    // Strip all discovery parameters from peer links, including appended trackers.
    let link = if network.mode != Mode::Public {
        format!("magnet:?xt=urn:btih:{}", hash.as_string())
    } else {
        uri.to_owned()
    };
    let result = tokio::select! {
        r = receive(&session, link, network, &parent, timeout, args.resume) => r,
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("download cancelled; any partial files were kept")),
    };
    session.stop().await;
    println!("{}", result?.display());
    Ok(())
}

fn check_component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains(['/', '\\', ':', '\0'])
            && !name.ends_with(['.', ' ']),
        "unsupported path component: {name:?}"
    );
    Ok(())
}

async fn receive(
    session: &Arc<Session>,
    link: String,
    network: Network,
    parent: &Path,
    timeout: Duration,
    resume: bool,
) -> Result<PathBuf> {
    let meta = setup::metadata(
        session,
        link,
        network.peers,
        network.mode == Mode::Lan,
        timeout,
    )
    .await?;
    let name = meta.info.name().context("missing directory name")?;
    check_component(&name)?;
    for file in meta.info.iter_file_details() {
        ensure!(!file.attrs().symlink, "symlinks are not supported");
        for part in file.filename.iter_components() {
            check_component(&part)?;
        }
    }
    let dest = parent.join(name.as_ref());
    let name = name.into_owned();
    let total = meta.info.lengths().total_length();
    let path = dest.clone();
    let cancel = session.cancellation_token().clone();
    let storage = tokio::task::spawn_blocking(move || {
        Destination::open(path, meta.info, &meta.info_hash.0, resume, cancel)
    })
    .await??;
    eprintln!("Downloading into {dest:?}");
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(meta.torrent_bytes),
            Some(AddTorrentOptions {
                sub_folder: Some(name),
                storage_factory: Some(storage.clone().boxed()),
                paused: true,
                initial_peers: Some(meta.seen_peers),
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .context("could not start download")?;
    handle.wait_until_initialized().await?;
    let initial = handle.stats();
    if resume {
        eprintln!(
            "Reused {} verified • {} remaining",
            BinaryBytes(initial.progress_bytes),
            BinaryBytes(total - initial.progress_bytes)
        );
    }
    if !initial.finished {
        session.unpause(&handle).await?;
    }
    let mut wait = setup::PayloadWait::default();
    let status = Transfer::receiving(total);
    let mut timer = tokio::time::interval(Duration::from_millis(200));
    loop {
        timer.tick().await;
        let stats = handle.stats();
        if let Some(err) = &stats.error {
            bail!("{err}")
        }
        if stats.finished {
            let files = storage.clone();
            tokio::task::spawn_blocking(move || files.verify()).await??;
            storage.finish()?;
            status.finish(&stats);
            break;
        }
        wait.check(
            stats.live.as_ref().map(|live| live.snapshot.fetched_bytes),
            timeout,
        )?;
        status.update(&stats);
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_names_must_be_single_components() {
        assert!(check_component("A & B").is_ok());
        for name in ["", ".", "..", "a/b", "a\\b", "C:out", ".. ", "bad\0name"] {
            assert!(check_component(name).is_err(), "{name:?}");
        }
    }
}

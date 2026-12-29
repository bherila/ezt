use crate::{Args, lan_interface, source, start_session};
use anyhow::{Context, Result, bail, ensure};
use indicatif::ProgressBar;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Magnet, Session};
use std::{
    fs, io,
    net::SocketAddrV4,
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
    let mut magnet = Magnet::parse(uri)?;
    let hash = magnet.as_id20().context("expected a v1 magnet")?;
    let url = Url::parse(uri)?;
    let mut peers = url
        .query_pairs()
        .filter(|(k, _)| k == "x.pe")
        .map(|(_, v)| v.parse::<SocketAddrV4>());
    let peer = peers
        .next()
        .transpose()
        .context("invalid IPv4 peer address")?;
    ensure!(peers.next().is_none(), "expected only one direct peer");
    // A pasted LAN link must never fall back to public discovery, even if
    // a tracker parameter is appended. Check the address before metadata I/O.
    let lan = if args.lan || peer.is_some() {
        let addr = peer.context("--lan requires an x.pe address from an ezt --lan sender")?;
        ensure!(addr.port() != 0, "missing peer port");
        magnet.trackers.clear();
        Some(lan_interface(args.bind, Some(*addr.ip()))?)
    } else {
        None
    };
    let parent = args.output.unwrap_or_else(|| PathBuf::from("."));
    let session = start_session(
        lan.as_ref(),
        args.port,
        !magnet.trackers.is_empty(),
        parent.clone(),
    )
    .await?;
    // Keep tracker query parameters escaped exactly as supplied.
    let link = if lan.is_some() {
        format!("magnet:?xt=urn:btih:{}", hash.as_string())
    } else {
        uri.to_owned()
    };
    let result = tokio::select! {
        r = receive(&session, link, peer, &parent) => r,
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
    peer: Option<SocketAddrV4>,
    parent: &Path,
) -> Result<PathBuf> {
    let spinner = ProgressBar::new_spinner();
    spinner.set_message("Finding peers and fetching metadata");
    spinner.enable_steady_tick(Duration::from_millis(100));
    let response = session
        .add_torrent(
            AddTorrent::from_url(link),
            Some(AddTorrentOptions {
                list_only: true,
                initial_peers: peer.map(|p| vec![p.into()]),
                ..Default::default()
            }),
        )
        .await?;
    spinner.finish_and_clear();
    let AddTorrentResponse::ListOnly(meta) = response else {
        bail!("missing torrent metadata")
    };
    let name = meta.info.name().context("missing directory name")?;
    check_component(&name)?;
    for file in meta.info.iter_file_details() {
        ensure!(!file.attrs().symlink, "symlinks are not supported");
        for part in file.filename.iter_components() {
            check_component(&part)?;
        }
    }
    let dest = parent.join(name.as_ref());
    fs::create_dir_all(parent)?;
    fs::create_dir(&dest)
        .with_context(|| format!("cannot create {dest:?}; choose an unused destination with -o"))?;
    eprintln!("Downloading into {dest:?}");
    let total = meta.info.iter_file_lengths().sum();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(meta.torrent_bytes),
            Some(AddTorrentOptions {
                sub_folder: Some(name.into_owned()),
                initial_peers: Some(meta.seen_peers),
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .context("could not start download")?;
    let bar = source::progress("Receiving", total);
    let mut timer = tokio::time::interval(Duration::from_millis(200));
    loop {
        timer.tick().await;
        let stats = handle.stats();
        if let Some(err) = stats.error {
            bail!("{err}")
        }
        bar.set_position(stats.progress_bytes);
        if stats.finished {
            break;
        }
    }
    bar.finish_and_clear();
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

mod download;
mod network;
mod resume;
mod setup;
mod source;
mod transfer;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use librqbit::{AddTorrent, AddTorrentOptions, storage::StorageFactoryExt};
use network::{Mode, Network};
use source::Source;
use std::{env, io::Write, net::IpAddr, path::PathBuf, time::Duration};
use transfer::Transfer;
use url::Url;

/// Seed a directory until Ctrl-C, or download a quoted magnet and exit.
/// Includes hidden files. Public DHT unless using a tracker, --lan or --direct.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory to send, quoted magnet to receive, or - to read a magnet from stdin.
    #[arg(value_name = "DIRECTORY_OR_MAGNET")]
    input: PathBuf,
    /// Require a magnet (also detected automatically).
    #[arg(short, long)]
    download: bool,
    /// Continue a matching interrupted download in its original directory.
    #[arg(long)]
    resume: bool,
    /// Parent directory for downloads (default: current directory).
    #[arg(short, long, value_name = "DIR")]
    output: Option<PathBuf>,
    /// Time limit per download setup stage, through first file data (default: 300).
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    timeout: Option<u64>,
    /// Print just the raw magnet instead of a download command when sending.
    #[arg(long, conflicts_with = "download")]
    magnet: bool,
    /// Only accept this LAN's peers. Ignore EZT_TRACKER and disable DHT.
    #[arg(long, group = "peer_mode")]
    lan: bool,
    /// Allow routed peers without trackers or DHT. Advertise usable addresses when sending.
    #[arg(long, group = "peer_mode")]
    direct: bool,
    /// Select a local IPv4 or IPv6 listening address for --lan or --direct.
    #[arg(long, requires = "peer_mode", value_name = "IP")]
    bind: Option<IpAddr>,
    /// TCP port for peers (default: choose a free port).
    #[arg(long, default_value_t = 0)]
    port: u16,
}

fn tracker() -> Result<Option<String>> {
    let Some(value) = env::var_os("EZT_TRACKER") else {
        return Ok(None);
    };
    let raw = value.to_str().context("EZT_TRACKER must be UTF-8")?.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let url = Url::parse(raw).context("invalid EZT_TRACKER URL")?;
    ensure!(
        url.host().is_some()
            && matches!(url.scheme(), "http" | "https" | "udp")
            && (url.scheme() != "udp" || url.port().is_some()),
        "expected an HTTP(S) tracker or udp://host:port/announce"
    );
    Ok(Some(url.into()))
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.download
        || args.input.as_os_str() == "-"
        || args.input.to_string_lossy().starts_with("magnet:")
    {
        ensure!(!args.magnet, "--magnet is only for sending");
        return tokio::runtime::Runtime::new()?.block_on(download::run(args));
    }
    ensure!(args.timeout.is_none(), "--timeout is only for downloads");
    ensure!(!args.resume, "--resume is only for downloads");
    ensure!(args.output.is_none(), "--output is only for downloads");
    let network = Network::sender(&args)?;
    let tracker = if network.mode == Mode::Public {
        tracker()?
    } else {
        None
    };
    let root = args.input.canonicalize().context("cannot open directory")?;
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .context("select a named directory with a UTF-8 name")?;
    eprintln!("Scanning {name:?} (including hidden files)");
    let source = Source::scan(&root)?;
    let torrent = source.torrent(name, tracker.as_deref())?;
    tokio::runtime::Runtime::new()?.block_on(serve(
        source,
        name,
        torrent,
        tracker,
        network,
        args.port,
        args.magnet,
    ))
}

async fn serve(
    source: Source,
    name: &str,
    torrent: Vec<u8>,
    tracker: Option<String>,
    network: Network,
    port: u16,
    raw_magnet: bool,
) -> Result<()> {
    let session = network
        .start_session(port, tracker.is_some(), PathBuf::new())
        .await?;
    let addr = session.listen_addr().context("missing peer listener")?;
    let bar = source::progress("Verifying", source.total);
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(torrent),
            Some(AddTorrentOptions {
                storage_factory: Some(source.boxed()),
                overwrite: true,
                paused: true,
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .context("could not load torrent")?;
    let mut timer = tokio::time::interval(Duration::from_millis(150));
    let ready = handle.wait_until_initialized();
    tokio::pin!(ready);
    loop {
        tokio::select! {
            result = &mut ready => { result?; break; }
            _ = timer.tick() => bar.set_position(handle.stats().progress_bytes),
        }
    }
    bar.finish_and_clear();
    ensure!(
        handle.stats().finished,
        "source changed during verification; run ezt again"
    );
    session.unpause(&handle).await?;
    let mut magnet = Url::parse(&format!(
        "magnet:?xt=urn:btih:{}",
        handle.info_hash().as_string()
    ))?;
    magnet.query_pairs_mut().append_pair("dn", name);
    if let Some(t) = tracker {
        magnet.query_pairs_mut().append_pair("tr", &t);
    }
    let mut magnet = magnet.as_str().replace('+', "%20");
    network.append_peers(&mut magnet, addr.port());
    eprintln!("Seeding on {addr} • Ctrl-C to stop");
    if raw_magnet {
        println!("{magnet}");
    } else {
        // Names and tracker URLs above are percent-encoded before quoting.
        let flags = network.mode.flag();
        eprintln!("Run on the receiving machine:");
        println!("ezt --download{flags} '{magnet}'");
    }
    std::io::stdout().flush()?;
    let status = Transfer::sending(handle.stats().total_bytes);
    let mut refresh = tokio::time::interval(Duration::from_millis(400));
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut stop => { result?; break; }
            _ = refresh.tick() => {
                let stats = handle.stats();
                if let Some(error) = &stats.error { bail!("{error}") }
                status.update(&stats);
            }
        }
    }
    let stats = handle.stats();
    session.stop().await;
    status.finish(&stats);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit::storage::TorrentStorage;
    use std::fs;

    #[test]
    fn empty_directory_or_zero_bytes_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Source::scan(dir.path()).is_err());
        fs::write(dir.path().join("empty"), []).unwrap();
        assert!(Source::scan(dir.path()).is_err());
    }

    #[test]
    fn seed_is_read_only_even_when_source_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("file");
        fs::write(&path, b"original")?;
        let source = Source::scan(dir.path())?;
        assert!(source.pwrite_all(0, 0, b"data").is_err());
        assert!(source.ensure_file_length(0, 0).is_err());
        assert!(source.remove_file(0, &path).is_err());
        assert_eq!(fs::read(&path)?, b"original");
        fs::write(path, b"changed")?;
        assert!(source.torrent("test", None).is_err());
        Ok(())
    }

    #[test]
    fn exact_piece_then_empty_file_has_one_hash() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("a"), vec![42; 256 * 1024])?;
        fs::write(dir.path().join("z"), [])?;
        let torrent = Source::scan(dir.path())?.torrent("test", None)?;
        assert!(torrent.windows(11).any(|w| w == b"6:pieces20:"));
        Ok(())
    }
}

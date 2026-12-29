mod download;
mod setup;
mod source;
mod transfer;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use if_addrs::{IfAddr, Ifv4Addr};
use librqbit::{
    AddTorrent, AddTorrentOptions, DhtSessionConfig, ListenerOptions, Session, SessionOptions,
    storage::StorageFactoryExt,
};
use source::Source;
use std::{env, io::Write, net::Ipv4Addr, path::PathBuf, time::Duration};
use tempfile::NamedTempFile;
use transfer::Transfer;
use url::Url;

/// Seed a directory until Ctrl-C, or download a quoted magnet and exit.
/// Includes hidden files. Public DHT unless a tracker or LAN mode is used.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory to send, quoted magnet to receive, or - to read a magnet from stdin.
    #[arg(value_name = "DIRECTORY_OR_MAGNET")]
    input: PathBuf,
    /// Require a magnet (also detected automatically).
    #[arg(short, long)]
    download: bool,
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
    #[arg(long)]
    lan: bool,
    /// Select a local IPv4 address (useful with multiple LANs or a VPN).
    #[arg(long, requires = "lan")]
    bind: Option<Ipv4Addr>,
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

fn lan_interface(bind: Option<Ipv4Addr>, peer: Option<Ipv4Addr>) -> Result<Ifv4Addr> {
    let interfaces = if_addrs::get_if_addrs()?;
    let mut candidates = interfaces.into_iter().filter_map(|i| match i.addr {
        IfAddr::V4(v)
            if bind.is_none_or(|ip| ip == v.ip)
                && peer.is_none_or(|p| (p & v.netmask) == (v.ip & v.netmask))
                && (v.ip.is_private()
                    || v.ip.is_link_local()
                    || ((bind.is_some() || peer.is_some()) && v.ip.is_loopback())) =>
        {
            Some(v)
        }
        _ => None,
    });
    let first = candidates
        .next()
        .context("no matching private IPv4 address; check --bind")?;
    if candidates.next().is_some() {
        bail!(
            "multiple LAN addresses; select one with --lan --bind {}",
            first.ip
        );
    }
    Ok(first)
}

fn subnet(ip: Ipv4Addr, mask: Ipv4Addr) -> Result<(Ipv4Addr, Ipv4Addr)> {
    let start = ip & mask;
    let end = ip | !mask;
    ensure!(
        mask.to_bits().leading_ones() == mask.to_bits().count_ones()
            && ((start.is_private() && end.is_private())
                || (start.is_link_local() && end.is_link_local())
                || (start.is_loopback() && end.is_loopback())),
        "refusing non-local subnet"
    );
    Ok((start, end))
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
    ensure!(args.output.is_none(), "--output is only for downloads");
    let lan = args
        .lan
        .then(|| lan_interface(args.bind, None))
        .transpose()?;
    let tracker = if args.lan { None } else { tracker()? };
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
        lan,
        args.port,
        args.magnet,
    ))
}

async fn start_session(
    lan: Option<&Ifv4Addr>,
    port: u16,
    has_tracker: bool,
    output: PathBuf,
) -> Result<std::sync::Arc<Session>> {
    let mut opts = SessionOptions {
        dht: (lan.is_none() && !has_tracker).then(|| DhtSessionConfig {
            persistence: None,
            ..Default::default()
        }),
        disable_trackers: !has_tracker,
        disable_local_service_discovery: true,
        ipv4_only: true,
        ..Default::default()
    };
    // rqbit reads its peer allowlist from a URL during session startup.
    let mut list = None;
    let ip = if let Some(v) = lan {
        let (start, end) = subnet(v.ip, v.netmask)?;
        let mut f = NamedTempFile::new()?;
        writeln!(f, "lan:{start}-{end}")?;
        opts.allowlist_url = Some(
            Url::from_file_path(f.path())
                .map_err(|_| anyhow::anyhow!("invalid temp path"))?
                .into(),
        );
        list = Some(f);
        eprintln!("LAN only • {start} – {end}");
        v.ip
    } else {
        eprintln!(
            "{}",
            if has_tracker {
                "Tracker • the magnet includes your tracker URL"
            } else {
                "Public DHT • share only public data"
            }
        );
        Ipv4Addr::UNSPECIFIED
    };
    opts.listen = Some(ListenerOptions {
        listen_addr: (ip, port).into(),
        ipv4_only: true,
        ..Default::default()
    });
    let session = Session::new_with_opts(output, opts).await?;
    drop(list);
    Ok(session)
}

async fn serve(
    source: Source,
    name: &str,
    torrent: Vec<u8>,
    tracker: Option<String>,
    lan: Option<Ifv4Addr>,
    port: u16,
    raw_magnet: bool,
) -> Result<()> {
    let session = start_session(lan.as_ref(), port, tracker.is_some(), PathBuf::new()).await?;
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
    // libtorrent expects a literal address separator in x.pe.
    let mut magnet = magnet.as_str().replace('+', "%20");
    if lan.is_some() {
        magnet.push_str(&format!("&x.pe={addr}"));
    }
    eprintln!("Seeding on {addr} • Ctrl-C to stop");
    if raw_magnet {
        println!("{magnet}");
    } else {
        // Names and tracker URLs above are percent-encoded before quoting.
        let flags = if lan.is_some() { " --lan" } else { "" };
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
    fn subnet_rejects_public_and_malformed_ranges() {
        let ip = Ipv4Addr::new(192, 168, 5, 13);
        assert_eq!(
            subnet(ip, Ipv4Addr::new(255, 255, 255, 0)).unwrap(),
            (
                Ipv4Addr::new(192, 168, 5, 0),
                Ipv4Addr::new(192, 168, 5, 255)
            )
        );
        for mask in [[255, 0, 0, 0], [0, 0, 0, 0], [255, 255, 0, 255]] {
            assert!(subnet(ip, mask.into()).is_err());
        }
        assert!(subnet([203, 0, 113, 5].into(), [255, 255, 255, 0].into()).is_err());
    }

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

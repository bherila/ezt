use crate::Args;
use anyhow::{Context, Result, ensure};
use if_addrs::{IfAddr, Interface};
use librqbit::{DhtSessionConfig, ListenerOptions, Session, SessionOptions};
use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tempfile::NamedTempFile;
use url::Url;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Public,
    Lan,
    Direct,
}

impl Mode {
    pub fn flag(self) -> &'static str {
        match self {
            Self::Public => "",
            Self::Lan => " --lan",
            Self::Direct => " --direct",
        }
    }
}

pub struct Network {
    pub mode: Mode,
    pub peers: Vec<SocketAddr>,
    listen: SocketAddr,
    advertise: Vec<IpAddr>,
    allow: Vec<(IpAddr, IpAddr)>,
}

impl Network {
    pub fn sender(args: &Args) -> Result<Self> {
        Self::select(args, Vec::new(), if_addrs::get_if_addrs()?)
    }

    pub async fn receiver(args: &Args, url: &Url, timeout: Duration) -> Result<Self> {
        let mut peers = Vec::new();
        let mut names = Vec::new();
        for (_, hint) in url.query_pairs().filter(|(k, _)| k == "x.pe") {
            if let Ok(addr) = hint.parse::<SocketAddr>() {
                ensure!(
                    !hint.contains('%') && addr.port() != 0 && usable(addr.ip()),
                    "invalid x.pe address or port"
                );
                peers.push(addr);
            } else {
                // Never resolve names (or risk a DNS query) for implicit LAN links.
                ensure!(
                    args.direct,
                    "expected an IPv4:port or [IPv6]:port x.pe address; hostnames require --direct"
                );
                let (host, port) = hint.rsplit_once(':').context("missing x.pe port")?;
                let port = port.parse::<u16>().context("invalid x.pe port")?;
                ensure!(
                    port != 0
                        && !host.is_empty()
                        && host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b)),
                    "invalid x.pe hostname or port"
                );
                names.push((host.to_owned(), port));
            }
        }
        if !names.is_empty() {
            eprintln!("Setup • resolving direct peer names");
            // System DNS may outlive the deadline. Use one independent worker
            // so a blocked lookup cannot hold up Tokio runtime shutdown.
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            std::thread::Builder::new().spawn(move || {
                for (host, port) in names {
                    if tx.is_closed() {
                        break;
                    }
                    match (host.as_str(), port).to_socket_addrs() {
                        Ok(addrs) => {
                            if tx.blocking_send(addrs.collect()).is_err() {
                                break;
                            }
                        }
                        Err(e) => eprintln!("Cannot resolve {host}: {e}"),
                    }
                }
            })?;
            collect_addresses(rx, &mut peers, timeout).await?;
        }
        ensure!(
            !peers.is_empty() || !(args.lan || args.direct),
            "--lan and --direct require a usable x.pe address"
        );
        // Metadata connections are made before rqbit applies its allowlist.
        // Only pass addresses that have already satisfied the selected policy.
        Self::select(args, peers, if_addrs::get_if_addrs()?)
    }

    fn select(args: &Args, peers: Vec<SocketAddr>, mut interfaces: Vec<Interface>) -> Result<Self> {
        interfaces.retain(|i| {
            i.is_oper_up() && usable(i.ip()) && args.bind.is_none_or(|ip| ip == i.ip())
        });
        if args.direct {
            let ips = interfaces.iter().map(Interface::ip).collect();
            return Self::direct(args.bind, ips, peers);
        }
        if args.lan || !peers.is_empty() {
            return Self::lan(args.bind, interfaces, peers);
        }
        let ips: Vec<_> = interfaces.iter().map(Interface::ip).collect();
        Ok(Self {
            mode: Mode::Public,
            listen: SocketAddr::new(wildcard(&ips), 0),
            peers,
            advertise: vec![],
            allow: vec![],
        })
    }

    fn direct(
        bind: Option<IpAddr>,
        mut ips: Vec<IpAddr>,
        mut peers: Vec<SocketAddr>,
    ) -> Result<Self> {
        ips.sort_unstable();
        ips.dedup();
        let mut allow = Vec::new();
        let mut advertise = Vec::new();
        // Link-local IPv6 needs a receiver-local zone. Use --lan for those addresses.
        ips.retain(|ip| !needs_zone(*ip));
        if peers.is_empty() {
            if bind.is_none() {
                ips.retain(|ip| !ip.is_loopback());
            }
            ensure!(
                !ips.is_empty(),
                "no usable direct address; check --bind or use --lan for link-local IPv6"
            );
            advertise.clone_from(&ips);
        } else {
            peers.retain(|peer| {
                !needs_zone(peer.ip())
                    && ips.iter().any(|ip| {
                        ip.is_ipv4() == peer.is_ipv4()
                            && (peer.ip().is_loopback() || !ip.is_loopback())
                    })
            });
            ensure!(
                !peers.is_empty(),
                "no compatible route to any x.pe address; check IPv4/IPv6 and --bind, or use --lan for link-local IPv6"
            );
            allow.extend(peers.iter().map(|p| (p.ip(), p.ip())));
        }
        let listen = SocketAddr::new(
            if ips.len() == 1 {
                ips[0]
            } else {
                wildcard(&ips)
            },
            0,
        );
        Ok(Self {
            mode: Mode::Direct,
            peers,
            listen,
            advertise,
            allow,
        })
    }

    fn lan(
        bind: Option<IpAddr>,
        interfaces: Vec<Interface>,
        mut peers: Vec<SocketAddr>,
    ) -> Result<Self> {
        let mut candidates = interfaces
            .iter()
            .filter_map(|i| {
                let ip = i.ip();
                if bind.is_none() && peers.is_empty() && ip.is_loopback() {
                    return None;
                }
                let (start, end) = subnet(&i.addr)?;
                peers
                    .iter()
                    .all(|p| (start..=end).contains(&p.ip()))
                    .then_some((i, start, end))
            })
            .collect::<Vec<_>>();
        // Prefer a normal LAN address on machines that also have a link-local address.
        if candidates.iter().any(|(i, _, _)| !needs_zone(i.ip())) {
            candidates.retain(|(i, _, _)| !needs_zone(i.ip()));
        }
        // Keep the existing IPv4 default on a single dual-stack LAN interface.
        if candidates.iter().any(|(i, _, _)| i.ip().is_ipv4())
            && candidates
                .iter()
                .all(|(i, _, _)| i.name == candidates[0].0.name)
        {
            candidates.retain(|(i, _, _)| i.ip().is_ipv4());
        }
        let &(interface, start, end) = candidates.first().context(
            "no matching local subnet; check --bind or explicitly use --direct for routed peers",
        )?;
        let ip = interface.ip();
        ensure!(
            candidates.len() == 1,
            "multiple LAN addresses; select one with --lan --bind {ip}"
        );
        let listen = scoped(ip, 0, interface.index)?;
        for peer in &mut peers {
            *peer = scoped(peer.ip(), peer.port(), interface.index)?;
        }
        Ok(Self {
            mode: Mode::Lan,
            peers,
            listen,
            advertise: vec![ip],
            allow: vec![(start, end)],
        })
    }

    pub fn append_peers(&self, magnet: &mut String, port: u16) {
        for ip in &self.advertise {
            // Keep the separators literal for libtorrent. A zone ID is local to this machine.
            magnet.push_str(&format!("&x.pe={}", SocketAddr::new(*ip, port)));
        }
    }

    pub async fn start_session(
        &self,
        port: u16,
        has_tracker: bool,
        output: PathBuf,
    ) -> Result<Arc<Session>> {
        let public = self.mode == Mode::Public;
        let ipv4_only = self.listen.is_ipv4();
        let mut listen_addr = self.listen;
        listen_addr.set_port(port);
        let mut opts = SessionOptions {
            dht: (public && !has_tracker).then(|| DhtSessionConfig {
                persistence: None,
                ..Default::default()
            }),
            disable_trackers: !public || !has_tracker,
            disable_local_service_discovery: true,
            ipv4_only,
            listen: Some(ListenerOptions {
                listen_addr,
                ipv4_only,
                ..Default::default()
            }),
            ..Default::default()
        };
        // rqbit reads inclusive IP ranges from a URL during session startup.
        let mut list = None;
        if !self.allow.is_empty() {
            let mut file = NamedTempFile::new()?;
            for (start, end) in &self.allow {
                writeln!(file, "peer:{start}-{end}")?;
            }
            opts.allowlist_url = Some(
                Url::from_file_path(file.path())
                    .map_err(|_| anyhow::anyhow!("invalid temp path"))?
                    .into(),
            );
            list = Some(file);
        }
        match self.mode {
            Mode::Lan => {
                let (start, end) = self.allow[0];
                eprintln!("LAN only • {start} – {end}");
            }
            Mode::Direct => eprintln!("Direct peers • trackers and DHT disabled"),
            Mode::Public if has_tracker => {
                eprintln!("Tracker • the magnet includes your tracker URL")
            }
            Mode::Public => eprintln!("Public DHT • share only public data"),
        }
        let session = Session::new_with_opts(output, opts).await?;
        drop(list);
        Ok(session)
    }
}

async fn collect_addresses(
    mut rx: tokio::sync::mpsc::Receiver<Vec<SocketAddr>>,
    peers: &mut Vec<SocketAddr>,
    timeout: Duration,
) -> Result<()> {
    let resolve = async {
        while let Some(addrs) = rx.recv().await {
            peers.extend(addrs.into_iter().filter(|a| usable(a.ip())));
        }
    };
    if tokio::time::timeout(timeout, resolve).await.is_err() {
        ensure!(
            !peers.is_empty(),
            "Timed out resolving direct peers. Check DNS or use an IP address."
        );
        eprintln!("DNS timed out. Trying the available peer addresses.");
    }
    Ok(())
}

fn wildcard(ips: &[IpAddr]) -> IpAddr {
    if ips.iter().any(IpAddr::is_ipv6) {
        Ipv6Addr::UNSPECIFIED.into()
    } else {
        Ipv4Addr::UNSPECIFIED.into()
    }
}

fn usable(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && ip == ip.to_canonical()
        && !matches!(ip, IpAddr::V4(v) if v.is_broadcast())
}

fn needs_zone(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local())
}

fn scoped(ip: IpAddr, port: u16, index: Option<u32>) -> Result<SocketAddr> {
    let mut addr = SocketAddr::new(ip, port);
    if let SocketAddr::V6(v6) = &mut addr
        && v6.ip().is_unicast_link_local()
    {
        v6.set_scope_id(index.context("missing IPv6 link-local interface index")?);
    }
    Ok(addr)
}

fn subnet(addr: &IfAddr) -> Option<(IpAddr, IpAddr)> {
    match addr {
        IfAddr::V4(v) => {
            let mask = v.netmask.to_bits();
            let start = v.ip & v.netmask;
            let end = v.ip | !v.netmask;
            (mask.leading_ones() == mask.count_ones()
                && ((start.is_private() && end.is_private())
                    || (start.is_link_local() && end.is_link_local())
                    || (start.is_loopback() && end.is_loopback())))
            .then_some((start.into(), end.into()))
        }
        IfAddr::V6(v) => {
            let mask = v.netmask.to_bits();
            let start = v.ip & v.netmask;
            let end = v.ip | !v.netmask;
            (mask.leading_ones() == mask.count_ones()
                && ((start.is_unique_local() && end.is_unique_local())
                    || (start.is_unicast_link_local() && end.is_unicast_link_local())
                    || (start.is_loopback() && end.is_loopback())))
            .then_some((start.into(), end.into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use if_addrs::{IfOperStatus, Ifv4Addr, Ifv6Addr};

    fn interface(ip: &str, mask: &str) -> Interface {
        let addr = match ip.parse().unwrap() {
            IpAddr::V4(ip) => IfAddr::V4(Ifv4Addr {
                ip,
                netmask: mask.parse().unwrap(),
                prefixlen: 24,
                broadcast: None,
            }),
            IpAddr::V6(ip) => IfAddr::V6(Ifv6Addr {
                ip,
                netmask: mask.parse().unwrap(),
                prefixlen: 64,
                broadcast: None,
            }),
        };
        Interface {
            name: "test".into(),
            addr,
            index: Some(42),
            oper_status: IfOperStatus::Up,
            #[cfg(windows)]
            adapter_name: String::new(),
        }
    }

    #[test]
    fn subnet_rejects_public_and_malformed_ranges() {
        for (ip, mask, start, end) in [
            (
                "192.168.5.13",
                "255.255.255.0",
                "192.168.5.0",
                "192.168.5.255",
            ),
            (
                "fd01::1",
                "ffff:ffff:ffff:ffff::",
                "fd01::",
                "fd01::ffff:ffff:ffff:ffff",
            ),
        ] {
            assert_eq!(
                subnet(&interface(ip, mask).addr),
                Some((start.parse().unwrap(), end.parse().unwrap()))
            );
        }
        for (ip, mask) in [
            ("192.168.5.13", "255.0.0.0"),
            ("192.168.5.13", "0.0.0.0"),
            ("192.168.5.13", "255.255.0.255"),
            ("203.0.113.5", "255.255.255.0"),
            ("2001:db8::1", "ffff:ffff:ffff:ffff::"),
            ("fd01::1", "ffff:0:ffff::"),
            ("fd01::1", "f000::"),
        ] {
            assert_eq!(subnet(&interface(ip, mask).addr), None);
        }
    }

    #[test]
    fn routed_and_multiple_interfaces_require_explicit_choices() -> Result<()> {
        let v4 = interface("10.0.0.1", "255.255.255.0");
        let v6 = interface("fd01::1", "ffff:ffff:ffff:ffff::");
        let nics = vec![v4, v6];
        let lan = Args::try_parse_from(["ezt", "--lan", "folder"])?;
        let local = Network::select(&lan, vec![], nics.clone())?;
        assert_eq!(local.listen, "10.0.0.1:0".parse()?);
        let mut multiple = nics.clone();
        multiple[1].name = "vpn".into();
        assert!(Network::select(&lan, vec![], multiple).is_err());
        let implicit = Args::try_parse_from(["ezt", "magnet:"])?;
        let routed = vec!["10.0.1.1:5000".parse()?, "[fd02::1]:5000".parse()?];
        assert!(Network::select(&implicit, routed.clone(), nics.clone()).is_err());
        let direct = Args::try_parse_from(["ezt", "--direct", "folder"])?;
        let sender = Network::select(&direct, vec![], nics.clone())?;
        assert_eq!(sender.listen, "[::]:0".parse()?);
        let mut link = String::new();
        sender.append_peers(&mut link, 5000);
        assert_eq!(link, "&x.pe=10.0.0.1:5000&x.pe=[fd01::1]:5000");
        let receiver = Network::select(&direct, routed.clone(), nics)?;
        assert_eq!(receiver.peers, routed);
        Ok(())
    }

    // Synthetic interfaces don't exercise if-addrs' feature-gated filtering.
    #[cfg(target_os = "linux")]
    #[test]
    fn enumeration_includes_kernel_link_local_addresses() -> Result<()> {
        let Ok(addresses) = std::fs::read_to_string("/proc/net/if_inet6") else {
            return Ok(());
        };
        if addresses.lines().any(|line| line.starts_with("fe80")) {
            assert!(if_addrs::get_if_addrs()?.iter().any(|i| needs_zone(i.ip())));
        }
        Ok(())
    }

    #[test]
    fn link_local_zone_is_only_used_on_this_machine() -> Result<()> {
        let args = Args::try_parse_from(["ezt", "--lan", "folder"])?;
        let nic = interface("fe80::1", "ffff:ffff:ffff:ffff::");
        let network = Network::select(&args, vec!["[fe80::2]:1000".parse()?], vec![nic])?;
        assert_eq!(network.listen, "[fe80::1%42]:0".parse()?);
        assert_eq!(network.peers[0], "[fe80::2%42]:1000".parse()?);
        let mut link = String::new();
        network.append_peers(&mut link, 1000);
        assert_eq!(link, "&x.pe=[fe80::1]:1000");
        Ok(())
    }

    #[tokio::test]
    async fn slow_dns_keeps_other_peer_hints() -> Result<()> {
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let literal = "[::1]:123".parse()?;
        let mut peers = vec![literal];
        collect_addresses(rx, &mut peers, Duration::ZERO).await?;
        assert_eq!(peers, vec![literal]);
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        assert!(
            collect_addresses(rx, &mut Vec::new(), Duration::ZERO)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn direct_disables_dht_and_pins_peer_ips() -> Result<()> {
        let args = Args::try_parse_from(["ezt", "--direct", "magnet:"])?;
        let url = Url::parse("magnet:?x.pe=%5B::1%5D%3A42&x.pe=127.0.0.1:43")?;
        let network = Network::receiver(&args, &url, Duration::from_secs(1)).await?;
        let session = network.start_session(0, false, PathBuf::new()).await?;
        assert!(session.get_dht().is_none());
        let allowed = session.allowlist.as_ref().unwrap();
        assert!(allowed.has("127.0.0.1".parse()?));
        assert!(allowed.has("::1".parse()?));
        assert!(!allowed.has("127.0.0.2".parse()?));
        assert!(!allowed.has("::2".parse()?));
        let port = session.listen_addr().unwrap().port();
        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await?;
        session.stop().await;
        Ok(())
    }
}

//! Receiver setup. One torrent per session, so outgoing peer connection
//! counters during magnet resolution belong to this download.
use anyhow::{Context, Result, bail};
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, ListOnlyResponse, Session};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::time::Instant;

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Dht,
    Tracker,
    Connecting { lan: bool },
    Metadata,
    Payload,
}

impl Stage {
    fn description(self) -> &'static str {
        match self {
            Self::Dht => "looking for peers on the DHT",
            Self::Tracker => "looking for peers via the tracker",
            Self::Connecting { .. } => "connecting to a peer",
            Self::Metadata => "waiting for torrent metadata after a TCP connection",
            Self::Payload => "waiting for the first file data",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Dht => {
                "Keep the sender running and check that both networks allow DHT traffic over UDP."
            }
            Self::Tracker => {
                "Check that the sender is running and both machines can reach the tracker in the magnet."
            }
            Self::Connecting { lan: true } => {
                "Check that the sender is running on the same LAN, Wi-Fi isolation is off and the sender's firewall allows the TCP port."
            }
            Self::Connecting { lan: false } => {
                "Check the sender's address and TCP port. Both machines need a compatible route (IPv4 or IPv6). Check the sender's firewall and any port forwarding."
            }
            Self::Metadata => {
                "Check that the peer is still seeding this magnet and supports metadata exchange."
            }
            Self::Payload => {
                "Keep the sender running and check that a seed with the missing pieces is reachable on its TCP port."
            }
        }
    }

    fn check_timeout(self, elapsed: Duration, timeout: Duration) -> Result<()> {
        if elapsed >= timeout {
            bail!(
                "Timed out after {}s while {}. {}",
                timeout.as_secs(),
                self.description(),
                self.hint()
            )
        }
        Ok(())
    }
}

// rqbit resolves the magnet in a single future. A transport connection
// alone does not establish a BitTorrent handshake or a usable seed.
fn stage(session: &Session, known_peer: bool, lan: bool) -> Stage {
    let tcp = session.stats_snapshot().connections.tcp;
    if tcp.v4.successes > 0 || tcp.v6.successes > 0 {
        Stage::Metadata
    } else if known_peer || tcp.v4.attempts > 0 || tcp.v6.attempts > 0 {
        Stage::Connecting { lan }
    } else if session.get_dht().is_some() {
        Stage::Dht
    } else {
        Stage::Tracker
    }
}

pub async fn metadata(
    session: &Arc<Session>,
    link: String,
    peers: Vec<SocketAddr>,
    lan: bool,
    timeout: Duration,
) -> Result<ListOnlyResponse> {
    let known_peer = !peers.is_empty();
    let resolve = session.add_torrent(
        AddTorrent::from_url(link),
        Some(AddTorrentOptions {
            list_only: true,
            initial_peers: Some(peers),
            ..Default::default()
        }),
    );
    tokio::pin!(resolve);
    let mut current = stage(session, known_peer, lan);
    let mut started = Instant::now();
    eprintln!("Setup • {}", current.description());
    let mut timer = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            result = &mut resolve => {
                let response = result.with_context(|| {
                    let failed = stage(session, known_peer, lan);
                    format!("Failed while {}. {}", failed.description(), failed.hint())
                })?;
                let AddTorrentResponse::ListOnly(meta) = response else {
                    bail!("missing torrent metadata")
                };
                return Ok(meta);
            }
            _ = timer.tick() => {
                let next = stage(session, known_peer, lan);
                if current != next {
                    current = next;
                    started = Instant::now();
                    eprintln!("Setup • {}", current.description());
                }
                current.check_timeout(started.elapsed(), timeout)?;
            }
        }
    }
}

#[derive(Default)]
pub struct PayloadWait {
    started: Option<Instant>,
}

impl PayloadWait {
    // No live stats during file initialization / resume checks. Once even
    // one chunk arrives, setup is over, regardless of verification speed.
    pub fn check(&mut self, received: Option<u64>, timeout: Duration) -> Result<()> {
        if received != Some(0) {
            self.started = None;
            return Ok(());
        }
        let started = self.started.get_or_insert_with(|| {
            eprintln!("Setup • {}", Stage::Payload.description());
            Instant::now()
        });
        Stage::Payload.check_timeout(started.elapsed(), timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_only_applies_while_live_and_waiting_for_first_bytes() -> Result<()> {
        let timeout = Duration::from_secs(1);
        let mut wait = PayloadWait::default();
        wait.check(None, timeout)?;
        assert!(wait.started.is_none());
        wait.check(Some(0), timeout)?;
        *wait.started.as_mut().unwrap() -= timeout;
        let err = wait.check(Some(0), timeout).unwrap_err();
        assert!(err.to_string().contains("first file data"));
        wait.check(Some(1), timeout)?;
        Ok(())
    }
}

//! Live torrent payload counters shared by the sender and receiver.
use indicatif::{BinaryBytes, ProgressBar, ProgressStyle};
use librqbit::TorrentStats;

pub struct Transfer {
    bar: ProgressBar,
    receiving: bool,
}

impl Transfer {
    pub fn sending(total: u64) -> Self {
        // Uploaded bytes can exceed the source size or be split across peers.
        // Only the receiver can display a meaningful completion percentage.
        Self::new(total, false)
    }

    pub fn receiving(total: u64) -> Self {
        Self::new(total, true)
    }

    fn new(total: u64, receiving: bool) -> Self {
        let template = if receiving {
            "{spinner:.cyan} {prefix:.bold}  {elapsed_precise}  •  {bytes} / {total_bytes} verified\n  [{wide_bar:.cyan/blue}] {percent:>3}%\n{msg}"
        } else {
            "{spinner:.green} {prefix:.bold}  {elapsed_precise}  •  {total_bytes} shared\n{msg}"
        };
        let bar = ProgressBar::new(total);
        bar.set_style(
            ProgressStyle::with_template(template)
                .unwrap()
                .progress_chars("=> "),
        );
        bar.set_prefix(if receiving { "Receiving" } else { "Seeding" });
        Self { bar, receiving }
    }

    pub fn update(&self, stats: &TorrentStats) {
        if self.receiving {
            self.bar.set_position(stats.progress_bytes);
        }
        let Some(live) = &stats.live else {
            self.bar.set_message("  Preparing files…");
            return;
        };
        let peers = &live.snapshot.peer_stats;
        let eta = if self.receiving {
            live.time_remaining
                .as_ref()
                .map(|d| format!("  •  ETA {d}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        self.bar.set_message(format!(
            "  Peers  {} connected  •  {} connecting  •  {} seen{eta}\n{}\n{}",
            peers.live,
            peers.connecting,
            peers.seen,
            row(
                "↓ Down",
                live.download_speed.as_bytes(),
                live.snapshot.fetched_bytes,
                "received"
            ),
            row(
                "↑ Up",
                live.upload_speed.as_bytes(),
                stats.uploaded_bytes,
                "sent"
            ),
        ));
        self.bar.tick();
    }

    pub fn finish(self, stats: &TorrentStats) {
        self.bar.finish_and_clear();
        let received = stats
            .live
            .as_ref()
            .map_or(0, |live| live.snapshot.fetched_bytes);
        eprintln!(
            "{} • {} received • {} sent",
            if self.receiving {
                "Download verified"
            } else {
                "Stopped"
            },
            BinaryBytes(received),
            BinaryBytes(stats.uploaded_bytes)
        );
    }
}

fn row(label: &str, speed: u64, bytes: u64, direction: &str) -> String {
    format!(
        "  {label:<6} {:>14}  •  {} {direction}",
        format!("{}/s", BinaryBytes(speed)),
        BinaryBytes(bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rates_and_totals_use_binary_units() {
        let line = row("↑ Up", 1536 * 1024, 3 * 1024 * 1024 * 1024, "sent");
        assert!(line.contains("1.50 MiB/s"));
        assert!(line.contains("3.00 GiB sent"));
        assert!(row("↓ Down", 0, 512, "received").contains("0 B/s  •  512 B received"));
    }
}

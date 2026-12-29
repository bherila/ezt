# ezt

Share a directory for as long as a terminal is open. Run one executable on
the sending machine, paste its magnet link into a BitTorrent client on the
other machine, and press **Ctrl-C** when the copy finishes.

## Get the executable

Download the artifact for your machine from a successful [Build](https://github.com/bherila/ezt/actions/workflows/build.yml)
run and unzip it. On macOS or Linux, run `chmod +x ezt` after extraction.
On Windows, use `.\ezt.exe` in PowerShell. No daemon or Rust installation
is needed to run it.

## On the same network

```sh
./ezt --lan ~/Photos
```

LAN mode puts the sender's IPv4 address and TCP port in the magnet as
`x.pe`. It ignores `EZT_TRACKER`, disables DHT and multicast discovery,
binds to the chosen local address, and filters incoming and outgoing peers
to that interface's subnet. If you have multiple private addresses, pick
one with `--lan --bind 192.168.1.20`. Allow incoming TCP in your firewall.
If your client ignores `x.pe`, add the printed address and port as a peer.

**LAN mode limits the sender.** Before opening the magnet, disable DHT,
peer exchange and public trackers in your receiving client too. A receiver
can otherwise announce the hash or share its copy outside your LAN.
This is ordinary BitTorrent, with no authentication or confidentiality.
Only share data you're comfortable making available to peers.

## Across networks

```sh
./ezt ~/Photos
```

By default, ezt announces on the **public DHT**. Discovery can take a few
minutes. To use a tracker instead, set `EZT_TRACKER` to an HTTP, HTTPS or
UDP announce URL. The full URL is part of the magnet, so avoid private
passkeys. The receiver controls its own discovery settings.

```sh
EZT_TRACKER=https://tracker.example.test/announce ./ezt --port 51413 ~/Photos
```

A tracker helps peers find each other. It doesn't relay files. If the sender
is behind NAT, forward the chosen TCP port or use a reachable network.
ezt uses IPv4 and doesn't configure your router.

## What gets shared

- Regular files, **including hidden files**, recursively. Check for secrets
  before starting. Symlinks inside the directory, special files and empty
  directories are skipped. Names must be UTF-8. Permissions aren't copied.
- The sender reads the files once to build a v1 torrent in memory and again
  to verify it. Keep them unchanged until the transfer finishes.
- Progress and upload statistics go to stderr. Only the magnet goes to
  stdout, so `./ezt --lan ~/Photos > link.txt` works. Keep that file outside
  the shared tree.
- Ctrl-C stops this seed. Files already copied to other peers stay with them.

## Build and test

With stable Rust, run `cargo build --release --locked` and `cargo test --locked`.
The executable is in `target/release`. The optional interoperability test uses
a separate client and a local HTTP tracker on loopback.

```sh
uv run --python 3.13 --with libtorrent==2.1.3 tests/transfer.py target/release/ezt
```

MIT licensed. Dependencies retain their own licenses.

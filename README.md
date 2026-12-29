# ezt

Share a directory for as long as a terminal is open. Run one executable on
the sending machine, paste the printed download command on the receiving
machine, and press **Ctrl-C** on the sender when the copy finishes.
You can also use another BitTorrent client.

## Get the executable

Download the executable for your machine from the [latest release](https://github.com/bherila/ezt/releases/latest).
On macOS or Linux, rename it to `ezt` and run `chmod +x ezt`. On Windows,
rename it to `ezt.exe`. No daemon or Rust installation is needed.

| System | Download |
| --- | --- |
| macOS, Apple Silicon | [ezt-macos-arm64](https://github.com/bherila/ezt/releases/latest/download/ezt-macos-arm64) |
| macOS, Intel | [ezt-macos-x86_64](https://github.com/bherila/ezt/releases/latest/download/ezt-macos-x86_64) |
| Linux, Intel or AMD 64-bit | [ezt-linux-x86_64](https://github.com/bherila/ezt/releases/latest/download/ezt-linux-x86_64) |
| Linux, ARM64 | [ezt-linux-arm64](https://github.com/bherila/ezt/releases/latest/download/ezt-linux-arm64) |
| Windows, Intel or AMD 64-bit | [ezt-windows-x86_64.exe](https://github.com/bherila/ezt/releases/latest/download/ezt-windows-x86_64.exe) |

## Send and receive on the same network

### macOS and Linux

Run this on the sender.

```sh
./ezt --lan ~/Photos
```

Copy the printed `ezt --download --lan 'magnet:…'` command to the receiver.
If ezt is in the current directory instead of on your PATH, use `./ezt`
or `.\ezt.exe` in place of `ezt`. Keep the quotes around the link so the
shell preserves the ampersands. Append `-o ~/Downloads` to choose a location.

Both examples below download the same LAN link.

```sh
./ezt 'magnet:?xt=...' -o ~/Downloads
./ezt --download --lan -o ~/Downloads 'magnet:?xt=...'
```

The receiver creates `~/Downloads/Photos`, shows progress, prints the path
and exits after verifying the pieces. Without `-o` it uses the current
directory. It refuses to overwrite an existing folder. Ctrl-C leaves
partial files in place. Choose a new destination to retry.

### Live transfer display

Both terminals show elapsed time, connected peers, current speeds and
cumulative payload bytes. The receiver also shows verified progress and
an ETA when available. For example, partway through a download you might see

```text
⠋ Receiving  00:00:32  •  768.00 MiB / 1.00 GiB verified
  [==============================>         ]  75%
  Peers  1 connected  •  0 connecting  •  1 seen  •  ETA 00:00:10
  ↓ Down    25.60 MiB/s  •  768.00 MiB received
  ↑ Up            0 B/s  •  0 B sent
```

A sender can upload the same pieces to several clients. Its total sent
can exceed the folder size. Wait for **Download verified** on the receiver
before stopping the sender.

### Windows PowerShell

```powershell
# Sender
.\ezt.exe --lan "$HOME\Pictures\Trip photos"

# Receiver on a different machine
.\ezt.exe --download 'magnet:?xt=...' -o "$HOME\Downloads"
```

You can mix operating systems. Replace the entire example magnet with the
one printed by the sender, keeping the quotes.

### Save the magnet to a file

```sh
# Sender
./ezt --lan --magnet ~/Photos > link.txt

# Receiver, after copying link.txt to this machine
./ezt -o ~/Downloads - < link.txt
```

In PowerShell, use `Get-Content .\link.txt | .\ezt.exe -o "$HOME\Downloads" -`.

Only open links you trust. Downloads can contact trackers supplied in the
link and use disk space for the entire directory.

### Combining flags

You can combine `--lan`, `--bind` and `--port` on either machine.
Use the local address of **that machine** for `--bind`, which requires
`--lan`. Each side chooses its own listening port. The magnet carries the
sender's port.

```sh
./ezt --lan --bind 192.168.1.20 --port 51413 ~/Photos
./ezt -d --lan --bind 192.168.1.21 --port 51414 -o ~/Downloads 'magnet:?xt=...'
```

LAN mode puts the sender's IPv4 address and TCP port in the magnet as
`x.pe`. It ignores `EZT_TRACKER`, disables DHT and multicast discovery,
binds to the chosen local address, and filters incoming and outgoing peers
to that interface's subnet. If you have multiple private addresses, pick
one with `--lan --bind 192.168.1.20`. Allow incoming TCP in your firewall.
If your client ignores `x.pe`, add the printed address and port as a peer.

**ezt automatically uses LAN mode on receipt of a direct peer link.**
Explicit `--lan` also rejects magnets missing that peer. If using another
client, disable DHT, peer exchange and public trackers before opening a
LAN link. A receiver can otherwise announce the hash or share its copy outside your LAN.
This is ordinary BitTorrent, with no authentication or confidentiality.
Only share data you're comfortable making available to peers.

## Across networks

```sh
# Sender using the public DHT
./ezt ~/Photos

# Receiver
./ezt 'magnet:?xt=...' -o ~/Downloads
```

By default, ezt announces on the **public DHT**. Discovery can take a few
minutes. To use a tracker instead, set `EZT_TRACKER` to an HTTP, HTTPS or
UDP announce URL. The full URL is part of the magnet, so avoid private
passkeys. The ezt receiver uses the tracker in the magnet when present
and otherwise uses DHT for non-LAN magnets. It ignores its own
`EZT_TRACKER` setting.

```sh
# Sender with your own tracker URL and a fixed incoming port
EZT_TRACKER=https://tracker.example.test/announce ./ezt --port 51413 ~/Photos

# Receiver uses the tracker embedded in the magnet
./ezt -d 'magnet:?xt=...' -o ~/Downloads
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
- Progress goes to stderr. The sender prints the download command to stdout.
  Add `--magnet` in any mode to get the raw link for other clients. Keep
  any saved link outside the shared tree.
- Ctrl-C stops this seed. Files already copied to other peers stay with them.

## Build and test

With stable Rust, run `cargo build --release --locked` and `cargo test --locked`.
The executable is in `target/release`. The optional interoperability test uses
a separate client and a local HTTP tracker on loopback.

```sh
python3 tests/roundtrip.py target/release/ezt
uv run --python 3.13 --with libtorrent==2.1.3 tests/transfer.py target/release/ezt
```

MIT licensed. Dependencies retain their own licenses.

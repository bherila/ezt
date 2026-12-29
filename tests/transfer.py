"""Offline interoperability check. Run with uv run --with libtorrent ..."""
import http.server
import os
from pathlib import Path
import queue
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlsplit

import libtorrent as lt


class Tracker(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        query = parse_qs(urlsplit(self.path).query)
        self.server.announces.put(query)
        port = self.server.seed_port
        peers = b""
        if port and query.get("test") == ["a&b"] and query.get("key2") == ["ok"]:
            peers = bytes([127, 0, 0, 1]) + struct.pack(">H", port)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(f"d8:intervali300e5:peers{len(peers)}:".encode() + peers + b"e")

    def log_message(self, *args):
        pass


def check(binary, root, tracker, peer):
    src = root / "Test & sample"
    (src / "nested").mkdir(parents=True)
    for name, size in [("first", 111), ("nested/café", 600000), ("zero", 0)]:
        (src / name).write_bytes(os.urandom(size))
    if os.name != "nt":
        (src / "link").symlink_to(root / "outside")
        (root / "outside").write_text("excluded")
    args = []
    if peer:
        mode = "--lan" if peer == "127.0.0.1" else "--direct"
        args = ["--magnet", mode, "--bind", peer]
    url = f"http://127.0.0.1:{tracker.server_port}/announce?test=a%26b&key2=ok"
    with subprocess.Popen(
        [binary, *args, src], stdout=subprocess.PIPE, text=True,
        env=dict(os.environ, EZT_TRACKER=url),
    ) as proc:
        try:
            command = proc.stdout.readline().strip()
            magnet = command if peer else shlex.split(command)[-1]
            assert magnet.startswith("magnet:?xt=urn:btih:"), magnet
            params = lt.parse_magnet_uri(magnet)
            if not peer:
                assert shlex.split(command) == ["ezt", "--download", magnet]
                assert params.trackers == [url], params.trackers
                announce = tracker.announces.get(timeout=20)
                assert announce["left"] == ["0"], announce["left"]
                tracker.seed_port = int(announce["port"][0])
                assert tracker.seed_port > 0
                dest = root / "tracker-copy"
                subprocess.run([binary, *shlex.split(command)[1:], "-o", dest], check=True, timeout=30)
                for name in ["first", "nested/café", "zero"]:
                    assert (dest / src.name / name).read_bytes() == (src / name).read_bytes()
                return
            assert not params.trackers and len(params.peers) == 1
            assert params.peers[0][0] == peer, params.peers
            endpoint = f"[{peer}]" if ":" in peer else peer
            assert f"&x.pe={endpoint}:{params.peers[0][1]}" in magnet
            session = lt.session(dict(
                enable_dht=False, enable_lsd=False, enable_upnp=False,
                enable_natpmp=False, listen_interfaces=f"{endpoint}:0",
            ))
            dest = root / "received"
            params.save_path = str(dest)
            handle = session.add_torrent(params)
            for _ in range(200):
                if handle.status().is_seeding:
                    break
                time.sleep(0.1)
            assert handle.status().is_seeding, handle.status().state
            assert tracker.announces.empty()
            for name in ["first", "nested/café", "zero"]:
                assert (dest / src.name / name).read_bytes() == (src / name).read_bytes()
            assert not (dest / src.name / "link").exists()
            session.remove_torrent(handle)
        finally:
            if proc.poll() is None:
                if os.name == "nt":
                    proc.terminate()
                else:
                    proc.send_signal(signal.SIGINT)
                    assert proc.wait(timeout=10) == 0


with http.server.HTTPServer(("127.0.0.1", 0), Tracker) as server:
    server.announces = queue.Queue()
    server.seed_port = None
    threading.Thread(target=server.serve_forever, daemon=True).start()
    for peer in ("127.0.0.1", "::1", None):
        with tempfile.TemporaryDirectory() as tmp:
            check(sys.argv[1], Path(tmp), server, peer)
    server.shutdown()
print("IPv4 LAN, direct IPv6 and HTTP tracker passed")

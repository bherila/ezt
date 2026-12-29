"""Exercise receiver setup failures using only loopback sockets."""
import http.server
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading


class Tracker(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests += 1
        peers = self.server.peers
        self.send_response(200)
        self.end_headers()
        self.wfile.write(f"d8:intervali300e5:peers{len(peers)}:".encode() + peers + b"e")

    def log_message(self, *args):
        pass


def check(magnet, *expected):
    with tempfile.TemporaryDirectory() as tmp:
        result = subprocess.run([sys.argv[1], "--timeout", "1", "-o", tmp, magnet],
                                timeout=10, capture_output=True, text=True, encoding="utf-8")
        assert result.returncode and not result.stdout, result
        for message in expected:
            assert message in result.stderr, result.stderr
        assert not list(Path(tmp).iterdir())


with http.server.HTTPServer(("127.0.0.1", 0), Tracker) as tracker, socket.socket() as peer:
    tracker.requests = 0
    tracker.peers = b""
    threading.Thread(target=tracker.serve_forever, daemon=True).start()
    magnet = "magnet:?xt=urn:btih:" + "a" * 40
    magnet += f"&tr=http://127.0.0.1:{tracker.server_port}/announce"
    check(magnet, "Timed out", "looking for peers via the tracker", "reach the tracker")
    assert tracker.requests

    # A tracker can supply an address where nobody is listening.
    peer.bind(("127.0.0.1", 0))
    port = peer.getsockname()[1]
    tracker.peers = socket.inet_aton("127.0.0.1") + struct.pack(">H", port)
    check(magnet, "Timed out", "connecting to a peer", "firewall")

    # A direct LAN link must ignore the tracker on both failure paths.
    before = tracker.requests
    lan = magnet + f"&x.pe=127.0.0.1:{port}"
    check(lan, "connecting to a peer", "same LAN")
    peer.listen()
    check(lan, "Timed out", "waiting for torrent metadata", "metadata exchange")
    assert tracker.requests == before
    tracker.shutdown()

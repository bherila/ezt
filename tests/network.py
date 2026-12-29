"""Offline IPv4, IPv6, and mixed-family direct peer transfers."""
from contextlib import contextmanager
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile

binary = sys.argv[1]
env = dict(os.environ, EZT_TRACKER="invalid", NO_PROXY="*", no_proxy="*")


@contextmanager
def seed(source, mode, ip):
    with subprocess.Popen([binary, mode, "--bind", ip, source], env=env,
                          stdout=subprocess.PIPE, text=True) as sender:
        try:
            command = shlex.split(sender.stdout.readline())
            assert command[:3] == ["ezt", "--download", mode], command
            magnet = command[3]
            literal = f"[{ip}]" if ":" in ip else ip
            assert magnet.count("&x.pe=") == 1 and f"&x.pe={literal}:" in magnet, magnet
            assert "&tr=" not in magnet
            yield magnet
        finally:
            sender.terminate()


def receive(output, *args, error=None):
    result = subprocess.run([binary, "-o", output, *args], timeout=20,
                            env=env, capture_output=True, text=True, encoding="utf-8")
    assert "Public DHT" not in result.stderr, result.stderr
    if error is not None:
        assert result.returncode and error in result.stderr, result.stderr
        assert not output.exists()
    else:
        assert result.returncode == 0, result.stderr
        assert (output / "sample" / "data").read_bytes() == payload


with tempfile.TemporaryDirectory() as tmp, socket.socket() as tracker, socket.socket() as closed:
    root = Path(tmp)
    source = root / "sample"
    source.mkdir()
    payload = os.urandom(300000)
    (source / "data").write_bytes(payload)

    # Keep an unused peer port reserved but not listening. An appended tracker
    # must receive no connection, even when all peer hints fail.
    closed.bind(("127.0.0.1", 0))
    unreachable = f"&x.pe=127.0.0.1:{closed.getsockname()[1]}"
    tracker.bind(("127.0.0.1", 0))
    tracker.listen()
    announce = f"&tr=http://127.0.0.1:{tracker.getsockname()[1]}/announce"

    with seed(source, "--direct", "127.0.0.1") as magnet:
        receive(root / "v4", "--direct", "--bind", "127.0.0.1", magnet + announce)
        receive(root / "hostname", "--direct", magnet.replace("127.0.0.1", "localhost"))
        receive(root / "bad", magnet + "&x.pe=[2001:db8::1]:80", error="--direct")
        base = magnet.split("&x.pe=")[0]
        receive(root / "bad", "--direct", base + announce, error="x.pe")
        receive(root / "bad", "--direct", "--timeout", "1", base + unreachable + announce,
                error="firewall")

    with seed(source, "--lan", "::1") as magnet:
        receive(root / "lan6", magnet + announce)

    with seed(source, "--direct", "::1") as magnet:
        receive(root / "v6", "--direct", "--bind", "::1", magnet)
        receive(root / "bad", "--direct", "--bind", "127.0.0.1", magnet,
                error="no compatible route")
        mixed = magnet.replace("&x.pe=", unreachable + "&x.pe=")
        receive(root / "mixed", "--direct", mixed + announce)

    tracker.setblocking(False)
    try:
        tracker.accept()
    except BlockingIOError:
        pass
    else:
        raise AssertionError("unexpected tracker connection")

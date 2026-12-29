"""Exercise a hard-killed receiver and a new IPv6 connection to the same torrent."""
from contextlib import contextmanager
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

BINARY = sys.argv[1]
PIECE = 256 * 1024


@contextmanager
def seed(src, ip='127.0.0.1'):
    with subprocess.Popen([BINARY, "--direct", "--bind", ip, "--magnet", src],
                          stdout=subprocess.PIPE, text=True) as sender:
        try:
            link = sender.stdout.readline().strip()
            assert ip in link and "x.pe=" in link
            yield link
        finally:
            sender.terminate()


def interrupt(command, partial, data):
    with subprocess.Popen(command, stdout=subprocess.PIPE) as receiver:
        try:
            # Wait for one whole non-zero piece, regardless of download order.
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline and receiver.poll() is None:
                if partial.is_file():
                    with partial.open("rb") as f:
                        for start in range(0, len(data) - PIECE, PIECE):
                            f.seek(start)
                            if f.read(32) == data[start:start + 32]:
                                f.seek(start)
                                if f.read(PIECE) == data[start:start + PIECE]:
                                    receiver.kill()
                                    stdout, _ = receiver.communicate(timeout=10)
                                    assert receiver.returncode and not stdout
                                    return
                time.sleep(0.002)
            raise AssertionError("receiver did not leave a complete piece")
        finally:
            receiver.kill()


def reject(command, message):
    result = subprocess.run(command, capture_output=True, timeout=30)
    assert result.returncode and not result.stdout and message in result.stderr, result
    assert b"Download verified" not in result.stderr


def resume(root):
    src = root / "files"
    out = root / "out"
    dest = out / src.name
    first = dest / "first"
    src.mkdir()
    data = os.urandom(32 * 1024 * 1024 + 137)
    (src / "first").write_bytes(data)
    (src / "nested").mkdir()
    (src / "nested" / "tail").write_bytes(os.urandom(9999))
    (src / "zero").touch()
    command = [BINARY, "--direct", "-o", out]
    with seed(src) as link:
        interrupt([*command, link], first, data)
    assert first.read_bytes() != data
    extra = dest / "keep"
    extra.write_bytes(b"unrelated")
    marker = dest / ".ezt-resume"
    assert marker.is_file()
    retry = [*command, "--resume"]
    with (src / "first").open("r+b") as f:
        f.write(bytes([data[0] ^ 1]))
    with seed(src) as other:
        reject([*retry, other], b"different torrent")
    with (src / "first").open("r+b") as f:
        f.write(data[:1])

    with seed(src, "::1") as fresh:
        reject([*command, fresh], b"unused destination")
        with first.open("r+b") as f:
            original = f.read(8)
            f.seek(0)
            f.write(b"my edits")
        changed = first.read_bytes()
        reject([*retry, fresh], b"content changed")
        assert first.read_bytes() == changed
        with first.open("r+b") as f:
            f.write(original)
        result = subprocess.run([*retry, fresh], capture_output=True, timeout=60)
        assert result.returncode == 0, result.stderr
        assert re.search(rb"Reused [1-9].* verified .* [1-9].* remaining", result.stderr), result
        assert b"Download verified" in result.stderr
        assert Path(os.fsdecode(result.stdout).strip()) == dest
        assert not marker.exists()
        assert first.read_bytes() == data
        assert (dest / "nested" / "tail").read_bytes() == (src / "nested" / "tail").read_bytes()
        assert (dest / "zero").read_bytes() == b""
        reject([*retry, fresh], b"resume record")
        assert extra.read_bytes() == b"unrelated"


with tempfile.TemporaryDirectory() as directory:
    resume(Path(directory))

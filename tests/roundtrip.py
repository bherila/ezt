"""Run two copies of ezt without public discovery or external services."""
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile


def transfer(binary, root):
    src = root / "A & B's $photos"
    (src / "nested").mkdir(parents=True)
    files = {"first": os.urandom(81), "nested/café": os.urandom(620000), "zero": b""}
    for name, data in files.items():
        (src / name).write_bytes(data)
    flags = ["--lan", "--port", "0", "--bind", "127.0.0.1"]
    env = dict(os.environ, EZT_TRACKER="invalid")
    with subprocess.Popen([binary, src, *flags], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, encoding="utf-8", env=env) as sender:
        try:
            magnet = sender.stdout.readline().strip()
            assert "x.pe=127.0.0.1:" in magnet
            command = next(line for line in sender.stderr if line.startswith("ezt --download"))
            assert shlex.split(command) == ["ezt", "--download", "--lan", magnet]
            stripped = magnet.split("&x.pe=")[0]
            rejected = subprocess.run([binary, "--lan", stripped], timeout=5,
                                      capture_output=True, env=env)
            assert rejected.returncode and b"x.pe" in rejected.stderr
            for i, args in enumerate([shlex.split(command)[1:], [magnet], ["--download", "-", *flags]]):
                output = root / str(i)
                cmd = [binary, *args, "-o", output]
                subprocess.run(cmd, input=magnet + "\n", text=True, env=env,
                               timeout=30, check=True)
                for name, data in files.items():
                    assert (output / src.name / name).read_bytes() == data
            existing = output / src.name / "first"
            existing.write_bytes(b"keep")
            result = subprocess.run([binary, magnet, "-o", output], timeout=20,
                                    capture_output=True, env=env)
            assert result.returncode != 0 and b"unused destination" in result.stderr
            assert existing.read_bytes() == b"keep"
        finally:
            sender.terminate()


with tempfile.TemporaryDirectory() as tmp:
    transfer(sys.argv[1], Path(tmp))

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
    # Every piece has data but most blocks can remain sparse.
    sparse = src / "sparse"
    with sparse.open("wb") as f:
        for piece in range(8):
            f.seek(piece * 262144)
            f.write(b"x")
        f.truncate(8 * 262144)
    flags = ["--lan", "--port", "0", "--bind", "127.0.0.1"]
    env = dict(os.environ, EZT_TRACKER="invalid")
    with subprocess.Popen([binary, src, *flags], stdout=subprocess.PIPE,
                          text=True, encoding="utf-8", env=env) as sender:
        try:
            command = sender.stdout.readline().strip()
            magnet = shlex.split(command)[-1]
            assert "x.pe=127.0.0.1:" in magnet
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
                copy = output / src.name / sparse.name
                assert copy.read_bytes() == sparse.read_bytes()
                if os.name == "posix" and sparse.stat().st_blocks * 512 < sparse.stat().st_size // 2:
                    assert copy.stat().st_blocks * 512 < copy.stat().st_size // 2
                if os.name == "nt" and os.getenv("GITHUB_ACTIONS"):
                    import stat
                    assert copy.stat().st_file_attributes & stat.FILE_ATTRIBUTE_SPARSE_FILE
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

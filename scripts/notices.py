"""Collect dependency notices next to the standalone executable in CI."""
import json
from pathlib import Path
import subprocess

packages = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--format-version", "1"]
))["packages"]
texts = {}
for package in packages:
    name = package["name"]
    license_id = package["license"]
    if license_id == "MIT OR Apache-2.0 OR LGPL-2.1-or-later":
        license_id = "MIT"
    if not license_id or "GPL" in license_id:
        raise SystemExit(f"Review license for {name}: {license_id}")
    label = f"{name} {package['version']} ({license_id})"
    print(label)
    for path in sorted(Path(package["manifest_path"]).parent.iterdir()):
        if not path.name.upper().startswith(("LICENSE", "COPYING", "NOTICE")):
            continue
        if path.is_file() and "GPL" not in path.name.upper():
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            texts.setdefault(text, []).append(label)

for text, names in texts.items():
    print("\n---\n", *names, "", text, sep="\n")

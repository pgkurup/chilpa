#!/usr/bin/env python3
"""I download the pinned packaging tools and verify every payload."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
from release_platform import architecture


def verify(path, name, expected):
    with path.open("rb") as payload:
        digest = hashlib.file_digest(payload, "sha256").hexdigest()
    if digest != expected:
        raise SystemExit(f"The checksum for {name} differs from tools.lock.json; I refuse to run it.")
    return digest


parser = argparse.ArgumentParser()
parser.add_argument("directory", type=Path)
parser.add_argument("--arch", choices=("x86_64", "aarch64"), default=architecture())
parser.add_argument("--public", action="store_true", help="Download public release assets with curl instead of gh.")
args = parser.parse_args()
root = Path(__file__).resolve().parents[1]
tools = json.loads((root / "packaging/linux/tools.lock.json").read_text())[args.arch]
args.directory.mkdir(parents=True, exist_ok=True)
for name, tool in tools.items():
    path = args.directory / tool["asset"]
    if not path.exists():
        with tempfile.TemporaryDirectory(dir=args.directory) as directory:
            download = Path(directory) / path.name
            if args.public:
                url = f"https://github.com/{tool['repository']}/releases/download/{tool['tag']}/{tool['asset']}"
                subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location", "--retry", "3",
                                "--output", str(download), url], check=True)
            else:
                subprocess.run(["gh", "release", "download", tool["tag"], "--repo", tool["repository"],
                                "--pattern", tool["asset"], "--dir", directory], check=True)
            digest = verify(download, name, tool["sha256"])
            download.replace(path)
    else:
        digest = verify(path, name, tool["sha256"])
    path.chmod(0o755)
    if "executable" in tool:
        with tarfile.open(path) as archive:
            member = archive.getmember(tool["executable"])
            if not member.isfile():
                raise SystemExit("The packaging archive must contain a regular executable.")
            executable = args.directory / tool["executable"]
            with archive.extractfile(member) as source, executable.open("wb") as destination:
                destination.write(source.read())
            executable.chmod(0o755)
    print(f"Verified {name}: {digest}")

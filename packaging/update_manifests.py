#!/usr/bin/env python3
"""Writes the version and the SHA-256 values of a release into the package manifests.

    python3 packaging/update_manifests.py v0.3.0 SHA256SUMS.txt

A fork that publishes its own releases names its repository with
`--repo owner/name`, so the manifests download its archives.

Use SHA256SUMS.txt from the GitHub Release to replace the placeholder hashes.
The file has one "<sha256>  <archive name>" line for each archive. The script changes
packaging/homebrew/weavon.rb and packaging/scoop/weavon.json. It changes
no file when an archive of the release has no checksum.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

PACKAGING = Path(__file__).resolve().parent
REPO = "weavon/weavon"
HOMEBREW_TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
)
SCOOP_TARGET = "x86_64-pc-windows-msvc"
TAG = re.compile(r"v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)")
HASH = re.compile(r"[0-9a-f]{64}")


class ManifestError(Exception):
    """An input or a manifest that the script cannot use."""


def archive_name(tag: str, target: str) -> str:
    extension = "zip" if "windows" in target else "tar.gz"
    return f"weavon-{tag}-{target}.{extension}"


def read_sums(text: str) -> dict[str, str]:
    """Returns the hash of each archive name in a SHA256SUMS.txt text."""
    sums = {}
    for number, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        parts = line.split()
        if len(parts) != 2 or not HASH.fullmatch(parts[0].lower()):
            raise ManifestError(f"line {number} of the checksum file does not have the form '<sha256>  <name>'")
        sums[parts[1].lstrip("*")] = parts[0].lower()
    return sums


def wanted_hashes(tag: str, sums: dict[str, str]) -> dict[str, str]:
    """Returns the hash of each target, or raises with each missing archive."""
    targets = (*HOMEBREW_TARGETS, SCOOP_TARGET)
    missing = [archive_name(tag, t) for t in targets if archive_name(tag, t) not in sums]
    if missing:
        raise ManifestError("the checksum file has no line for " + ", ".join(missing))
    return {t: sums[archive_name(tag, t)] for t in targets}


def releases(repo: str) -> str:
    """Returns the download URL of the releases of a GitHub repository."""
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
        raise ManifestError(f"Use a repository such as weavon/weavon. Received {repo!r}.")
    return f"https://github.com/{repo}/releases/download"


def update_formula(text: str, tag: str, hashes: dict[str, str], repo: str = REPO) -> str:
    version = tag[1:]
    text, count = re.subn(r'^(\s*version ")[^"]*(")', rf"\g<1>{version}\g<2>", text, count=1, flags=re.M)
    if count != 1:
        raise ManifestError("the Homebrew formula has no version line")
    for target in HOMEBREW_TARGETS:
        pattern = re.compile(
            r'^(\s*url ")[^"]*-' + re.escape(target) + r'\.tar\.gz(")\n(\s*sha256 ")[^"]*(")',
            re.M,
        )
        url = f"{releases(repo)}/{tag}/{archive_name(tag, target)}"
        text, count = pattern.subn(
            lambda m: f"{m[1]}{url}{m[2]}\n{m[3]}{hashes[target]}{m[4]}", text
        )
        if count != 1:
            raise ManifestError(f"the Homebrew formula has no url and sha256 lines for {target}")
    return text


def update_scoop(text: str, tag: str, hashes: dict[str, str], repo: str = REPO) -> str:
    manifest = json.loads(text)
    try:
        arch = manifest["architecture"]["64bit"]
    except (KeyError, TypeError):
        raise ManifestError("the Scoop manifest has no architecture.64bit object") from None
    name = archive_name(tag, SCOOP_TARGET)
    manifest["version"] = tag[1:]
    arch["url"] = f"{releases(repo)}/{tag}/{name}"
    # Scoop looks for newer releases, and downloads them, in the same repository.
    manifest["checkver"] = {"github": f"https://github.com/{repo}"}
    try:
        auto = manifest["autoupdate"]["architecture"]["64bit"]
    except (KeyError, TypeError):
        raise ManifestError("the Scoop manifest has no autoupdate.architecture.64bit object") from None
    auto["url"] = f"{releases(repo)}/v$version/weavon-v$version-{SCOOP_TARGET}.zip"
    arch["hash"] = hashes[SCOOP_TARGET]
    arch["extract_dir"] = name.removesuffix(".zip")
    return json.dumps(manifest, indent=4, ensure_ascii=False) + "\n"


def update(tag: str, sums_text: str, packaging: Path = PACKAGING, repo: str = REPO) -> list[Path]:
    """Updates both manifests in `packaging` and returns their paths."""
    if not TAG.fullmatch(tag):
        raise ManifestError(f"Use a release tag such as v0.3.0. Received {tag!r}.")
    hashes = wanted_hashes(tag, read_sums(sums_text))
    formula = packaging / "homebrew" / "weavon.rb"
    scoop = packaging / "scoop" / "weavon.json"
    # Make both texts first, so an error changes no file.
    new_formula = update_formula(formula.read_text(encoding="utf-8"), tag, hashes, repo)
    new_scoop = update_scoop(scoop.read_text(encoding="utf-8"), tag, hashes, repo)
    formula.write_text(new_formula, encoding="utf-8")
    scoop.write_text(new_scoop, encoding="utf-8")
    return [formula, scoop]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Write the release hashes into the package manifests.")
    parser.add_argument("tag", help="the release tag, for example v0.3.0")
    parser.add_argument("sums", type=Path, help="the SHA256SUMS.txt file of the release")
    parser.add_argument("--repo", default=REPO, help="the GitHub repository of the release (default: %(default)s)")
    parser.add_argument("--packaging-dir", type=Path, default=PACKAGING, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    try:
        sums_text = args.sums.read_text(encoding="utf-8")
        paths = update(args.tag, sums_text, args.packaging_dir, args.repo)
    except (ManifestError, OSError, json.JSONDecodeError) as error:
        print(f"update_manifests: error: {error}", file=sys.stderr)
        return 1
    for path in paths:
        print(f"updated {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

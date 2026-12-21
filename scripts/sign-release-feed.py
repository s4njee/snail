#!/usr/bin/env python3
"""Build the exact Ed25519 envelope accepted by Snail, without publishing it."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
from urllib.parse import quote, urlsplit

PLATFORMS = {"macos-aarch64": ".dmg", "macos-x86_64": ".dmg",
             "linux-aarch64": ".AppImage", "linux-x86_64": ".AppImage",
             "windows-x86_64": ".exe"}
KEY_PREFIX = bytes.fromhex("302a300506032b6570032100")


def public_key(private_key):
    raw = subprocess.check_output(
        ["openssl", "pkey", "-in", str(private_key), "-pubout", "-outform", "DER"])
    if len(raw) != len(KEY_PREFIX) + 32 or not raw.startswith(KEY_PREFIX):
        raise ValueError("The publishing key must be Ed25519")
    return raw[len(KEY_PREFIX):].hex()


def https_url(value):
    url = urlsplit(value)
    if url.scheme != "https" or not url.hostname or url.username or url.password or url.fragment:
        raise ValueError("Release URLs must use HTTPS without credentials or fragments")
    return value


def artifact(path, suffix, base):
    if path.suffix != suffix or not path.is_file():
        raise ValueError(f"Missing or mismatched artifact: {path}")
    with path.open("rb") as data:
        digest = hashlib.file_digest(data, "sha256").hexdigest()
    size = path.stat().st_size
    if not 0 < size <= 500 * 1024 * 1024:
        raise ValueError(f"Artifact is outside the supported size range: {path.name}")
    return {"url": f"{base.rstrip('/')}/{quote(path.name)}", "sha256": digest, "bytes": size}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--key", type=Path, required=True)
    parser.add_argument("--print-public-key", action="store_true")
    parser.add_argument("--public-key", help="Hex key baked into the binaries")
    parser.add_argument("--version")
    parser.add_argument("--notes", type=Path)
    parser.add_argument("--release-url")
    parser.add_argument("--asset-base")
    parser.add_argument("--artifact", action="append", default=[], metavar="PLATFORM=PATH")
    parser.add_argument("--days", type=int, default=180)
    parser.add_argument("--output", type=Path, default=Path("snail-update.json"))
    args = parser.parse_args()
    key = public_key(args.key)
    if args.print_public_key:
        print(key)
        return
    if not all((args.public_key, args.version, args.notes, args.release_url, args.asset_base, args.artifact)):
        parser.error("Signing requires the embedded public key, version, notes, release URL, asset base, and at least one artifact.")
    if args.public_key.lower() != key:
        parser.error("The supplied private key does not match the key baked into the binaries.")
    if not re.fullmatch(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[\w.-]+)?(?:\+[\w.-]+)?", args.version, re.ASCII):
        parser.error("Use a SemVer release version.")
    if not 1 <= args.days <= 365:
        parser.error("The feed expiration must be between 1 and 365 days.")
    asset_base = https_url(args.asset_base)
    if urlsplit(asset_base).query:
        parser.error("The asset base cannot contain a query.")
    notes = args.notes.read_text(encoding="utf-8")
    if "\0" in notes or len(notes.encode("utf-8")) > 24 * 1024:
        parser.error("Release notes must be valid text no larger than 24 KB.")
    artifacts = {}
    for item in args.artifact:
        platform, sep, filename = item.partition("=")
        if not sep or platform not in PLATFORMS or platform in artifacts:
            parser.error(f"Unknown or repeated update platform: {platform}")
        artifacts[platform] = artifact(Path(filename), PLATFORMS[platform], asset_base)
    now = int(time.time())
    manifest = {
        "app": "dev.snail.app", "version": args.version, "published": now,
        "expires": now + args.days * 86400, "release_url": https_url(args.release_url),
        "notes": notes, "artifacts": artifacts,
    }
    payload = json.dumps(manifest, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode()
    with tempfile.TemporaryDirectory(prefix="snail-sign-") as work:
        unsigned = Path(work) / "payload.json"
        unsigned.write_bytes(payload)
        signature = subprocess.check_output([
            "openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(args.key), "-in", str(unsigned),
        ])
    if len(signature) != 64:
        raise ValueError("Unexpected Ed25519 signature size")
    envelope = {"payload": base64.b64encode(payload).decode(), "signature": base64.b64encode(signature).decode()}
    with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent, delete=False, encoding="utf-8") as temp:
        json.dump(envelope, temp, separators=(",", ":"))
        temp.write("\n")
    os.replace(temp.name, args.output)
    print(args.output)


if __name__ == "__main__":
    main()

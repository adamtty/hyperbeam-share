#!/usr/bin/env python3
"""Writes the license texts of every Rust crate linked into the app, for the bundle and the release.

Usage: scripts/third-party-licenses.py OUT_FILE   (run from the checkout, after `cargo build`)

The crates are the app's normal dependencies for the macOS target, with features resolved as the
build resolves them (`cargo tree`): build-time-only crates (build scripts' dependencies) and optional
ones no enabled feature pulls in aren't in the app, so they're left out. Each
crate's own license, notice and copyright files are copied as published on crates.io; identical
texts are written once, with every crate that uses them. A crate published without any such file
gets the MIT text, which all of them offer, with the authors it names.

The output depends only on Cargo.lock and the crate sources it pins, so every build of a commit
writes the same file (the reproducible-build check compares it like everything else).
"""

import json
import os
import re
import subprocess
import sys

TARGET = "aarch64-apple-darwin"
APP = "hyperbeam-share"
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)", re.IGNORECASE)

MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software
and associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""


def cargo(*args):
    return subprocess.run(["cargo", *args, "--locked", "--offline"], check=True, capture_output=True, text=True).stdout


def linked_crates():
    """The registry crates the app links: its normal (not build or dev) dependencies, features resolved."""
    tree = cargo("tree", "-p", APP, "-e", "normal", "--target", TARGET, "--prefix", "none", "--format", "{p}")
    linked = set()
    for line in tree.splitlines():
        name, version = line.split()[:2]
        linked.add((name, version.removeprefix("v")))
    meta = json.loads(cargo("metadata", "--format-version", "1", "--filter-platform", TARGET))
    crates = [p for p in meta["packages"] if p["source"] is not None and (p["name"], p["version"]) in linked]
    return sorted(crates, key=lambda p: (p["name"], p["version"]))


def license_texts(crate):
    """The crate's license files as (file name, text), or the MIT text if it has none."""
    folder = os.path.dirname(crate["manifest_path"])
    names = sorted(f for f in os.listdir(folder) if LICENSE_FILE.match(f) and os.path.isfile(os.path.join(folder, f)))
    if os.path.isdir(os.path.join(folder, "LICENSES")):  # the REUSE layout
        names += sorted("LICENSES/" + f for f in os.listdir(os.path.join(folder, "LICENSES")))
    texts = []
    for name in names:
        with open(os.path.join(folder, name), encoding="utf-8", errors="replace") as f:
            texts.append((name, f.read().replace("\r\n", "\n").strip()))
    if texts:
        return texts
    if "MIT" not in re.split(r"[^A-Za-z0-9.-]+", crate["license"] or ""):
        sys.exit(f"{crate['name']} {crate['version']} has no license file and doesn't offer MIT ({crate['license']})")
    authors = ", ".join(crate["authors"]) or f"the {crate['name']} developers"
    return [("MIT (no license file published; the crate is offered under MIT)", f"Copyright (c) {authors}\n\n{MIT}")]


def main():
    out = sys.argv[1]
    crates = linked_crates()

    # each distinct text once, with the crates (and their file names) that carry it, in crate order
    groups = {}
    for crate in crates:
        for name, text in license_texts(crate):
            groups.setdefault(text, []).append(f"{crate['name']} {crate['version']} ({name})")

    with open(out, "w", encoding="utf-8") as f:
        f.write(
            "Third-party licenses: Hyperbeam Share\n\n"
            "The app is built from the Rust crates below, each used under the license named. Their license,\n"
            "notice and copyright texts follow, each written once with the crates that carry it. The bundled\n"
            "ffmpeg, ffprobe and cloudflared are described in THIRD_PARTY_NOTICES.md.\n\n"
        )
        for crate in crates:
            f.write(f"  {crate['name']} {crate['version']}: {crate['license']}\n")
        for text, users in groups.items():
            f.write("\n" + "=" * 100 + "\n")
            f.write("".join(f"{u}\n" for u in users))
            f.write("-" * 100 + "\n\n" + text + "\n")
    print(f"{out}: {len(crates)} crates, {len(groups)} distinct license texts")


if __name__ == "__main__":
    main()

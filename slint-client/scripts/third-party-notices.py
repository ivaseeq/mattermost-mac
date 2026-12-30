#!/usr/bin/env python3
"""Collect original notices from the locked default-feature Postroom runtime graph."""

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile

CLIENT = Path(__file__).resolve().parents[1]
LICENSES = CLIENT / "licenses"
TARGETS = ("aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
PACKAGE = re.compile(r"([\w-]+) v([0-9][\w.+-]*)(?: \((.+)\))?")
NOTICE = re.compile(r"(?:licen[cs]es?|copying|notice|copyright|unlicense)(?:$|[-_.])", re.I)
SLINT_LICENSE = "LicenseRef-Slint-Royalty-free-2.0"
SLINT_PACKAGES = {
    "slint", "i-slint-common", "i-slint-core", "i-slint-backend-selector",
    "i-slint-backend-winit", "i-slint-renderer-femtovg", "i-slint-renderer-software",
}


def scalar_fields(section, names):
    # Cargo emits single-line basic strings for these fields in published
    # manifests and Cargo.lock. Avoid requiring tomllib on packaging hosts.
    return {
        key: json.loads(value)
        for key, value in re.findall(r'(?m)^(\w[\w-]*)\s*=\s*("(?:[^"\\]|\\.)*")\s*$', section)
        if key in names
    }


def locked_packages():
    text = (CLIENT / "Cargo.lock").read_text(encoding="utf-8")
    result = {}
    for section in re.split(r"(?m)^\[\[package\]\]\s*$", text)[1:]:
        fields = scalar_fields(section, {"name", "version", "source", "checksum"})
        key = fields["name"], fields["version"]
        if key in result:
            raise ValueError(f"ambiguous locked source for {key[0]} {key[1]}")
        result[key] = fields
    return result


def runtime_graph(target):
    # Match the packaging workflow's default-feature --bin postroom build.
    # Proc macros and build/test tools execute during the build, not in the app.
    command = [
        "cargo", "tree", "--manifest-path", str(CLIENT / "Cargo.toml"),
        "--locked", "--offline", "--target", target, "--package", "postroom",
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--color", "never",
        "--format", "{p} | {l}",
    ]
    graph = {}
    for line in subprocess.check_output(command, text=True, encoding="utf-8").splitlines():
        record = line[:-4] if line.endswith(" (*)") else line
        package, separator, license_name = record.partition(" | ")
        match = PACKAGE.fullmatch(package)
        if not separator or not match:
            raise ValueError("unrecognized cargo tree package record")
        name, version, source = match.groups()
        if source:
            workspace = {
                "postroom": CLIENT,
                "local-state": CLIENT / "crates/local-state",
                "mm-client": CLIENT / "crates/mm-client",
            }
            if name not in workspace or Path(source).resolve() != workspace[name].resolve():
                raise ValueError(f"{name} {version}: unapproved non-registry dependency")
        else:
            key = name, version
            if graph.setdefault(key, license_name) != license_name:
                raise ValueError(f"{name} {version}: inconsistent Cargo license declarations")
    if not graph:
        raise ValueError("cargo tree returned no registry dependencies")
    return graph


def digest(data):
    return hashlib.sha256(data).hexdigest()


def original_archive(cache, label, checksum):
    if not re.fullmatch(r"[0-9a-f]{64}", checksum):
        raise ValueError("invalid locked registry checksum")
    archives = sorted(cache.glob(f"*/{label}.crate"))
    if not archives:
        raise ValueError("pinned registry archive missing from the offline Cargo cache")
    valid = [path for path in archives if digest(path.read_bytes()) == checksum]
    if not valid:
        raise ValueError("registry archive SHA-256 differs from Cargo.lock")
    return valid[0]


def supplied_notices(label, source_revision, license_name, repository, supplements):
    # Some crates omit their workspace license from the published archive.
    entry = supplements.get(label)
    if entry is None:
        return {}
    if (not re.fullmatch(r"[0-9a-f]{40}", source_revision)
            or entry["revision"] != source_revision or entry["license"] != license_name):
        raise ValueError("supplemental notice revision or license differs from the pinned crate")
    repository = re.sub(r"^http://", "https://", repository).rstrip("/")
    if not re.fullmatch(r"https://[^\s]+", repository):
        raise ValueError("supplemental notices require the published upstream repository")
    kind = entry.get("kind", "notice")
    if kind not in ("notice", "declaration"):
        raise ValueError("invalid supplemental notice type")
    texts = {}
    for source, expected in sorted(entry["files"].items()):
        prefix = f"{repository}/blob/{source_revision}/"
        if (not source.startswith(prefix) or not source[len(prefix):]
                or any(part in {".", ".."} for part in source[len(prefix):].split("/"))):
            raise ValueError("supplemental notice source must identify the pinned upstream file")
        if not re.fullmatch(r"[0-9a-f]{64}", expected):
            raise ValueError("invalid supplemental notice SHA-256")
        path = LICENSES / "upstream" / "texts" / (expected + ".txt")
        if path.is_symlink() or not path.is_file():
            raise ValueError("supplemental notice must be a regular file")
        data = path.read_bytes()
        if not data.strip() or digest(data) != expected:
            raise ValueError(f"{source}: supplemental notice is empty or its SHA-256 differs")
        if kind == "declaration":
            if (source != prefix + "Cargo.toml"
                    or scalar_fields(data.decode("utf-8"), {"license"}).get("license") != license_name):
                raise ValueError("upstream declaration must match the published Cargo license")
            source += " (upstream declaration only)"
        texts[source] = data
    if not texts:
        raise ValueError("supplemental notice manifest has no files")
    return texts


def collect(archive, label, name, version, graph_license, supplements):
    with tarfile.open(archive, "r:gz") as crate:
        files = {
            member.name[len(label) + 1:]: member
            for member in crate if member.isfile() and member.name.startswith(f"{label}/")
        }
        if "Cargo.toml" not in files:
            raise ValueError("published manifest missing")
        manifest = crate.extractfile(files["Cargo.toml"]).read().decode("utf-8")
        package = re.split(r"(?m)^\[", manifest.split("[package]\n", 1)[-1], maxsplit=1)[0]
        fields = scalar_fields(package, {"name", "version", "license", "license-file", "repository"})
        if (fields.get("name"), fields.get("version")) != (name, version):
            raise ValueError("published manifest differs from the locked package ID")
        license_name = fields.get("license", "")
        license_file = fields.get("license-file")
        if license_name != graph_license or not (license_name or license_file):
            raise ValueError(f"license mismatch: Cargo reports {graph_license!r}, "
                             f"archive reports {license_name!r}")
        if license_file and license_file not in files:
            raise ValueError("declared license-file is absent from its registry archive")
        notices = {}
        for filename, member in sorted(files.items()):
            path = PurePosixPath(filename)
            if filename != license_file and not NOTICE.match(path.name):
                continue
            if ".." in path.parts or path.is_absolute():
                raise ValueError("unsafe notice path in registry archive")
            data = crate.extractfile(member).read()
            if not data.strip():
                raise ValueError(f"{filename}: original notice is empty")
            notices[filename] = data

        if name in SLINT_PACKAGES:
            if version != "1.19.1" or SLINT_LICENSE not in license_name.split(" OR "):
                raise ValueError("Slint license/version differs from the bundled license selection")
            notice = LICENSES / (SLINT_LICENSE + ".md")
            notices[notice.name] = notice.read_bytes()
        vcs = files.get(".cargo_vcs_info.json")
        revision = json.load(crate.extractfile(vcs)).get("git", {}).get("sha1", "") if vcs else ""
        notices.update(supplied_notices(label, revision, license_name,
                                        fields.get("repository", ""), supplements))
        if not notices:
            raise ValueError(f"original notice missing (declared {license_name!r}); "
                             "provide upstream text for this exact published revision")
        return license_name or f"license-file: {license_file}", notices


def bundle(target, cache):
    locked = locked_packages()
    manifest = LICENSES / "upstream" / "manifest.json"
    supplements = json.loads(manifest.read_text(encoding="utf-8"))
    entries = []
    texts = defaultdict(list)
    originals = {}
    errors = []
    for (name, version), graph_license in sorted(runtime_graph(target).items()):
        label = f"{name}-{version}"
        try:
            fields = locked.get((name, version), {})
            if fields.get("source") != REGISTRY:
                raise ValueError("not locked to the crates.io registry")
            checksum = fields.get("checksum", "")
            archive = original_archive(cache, label, checksum)
            license_name, notices = collect(archive, label, name, version, graph_license, supplements)
            entries.append(f"{label} | {license_name} | https://crates.io/crates/{name}/{version}"
                           f" | crate SHA-256: {checksum}")
            for filename, data in notices.items():
                key = digest(data)
                originals[key] = data
                texts[key].append(f"{label}: {filename}")
        except (OSError, KeyError, ValueError, tarfile.TarError) as error:
            errors.append(f"{label}: {error}")
    if errors:
        raise ValueError("\n".join(errors))
    header = [
        "Postroom third-party notices", f"Target: {target}",
        "Scope: locked normal Rust dependencies with default features.",
        "Operating-system libraries are supplied by the platform.",
        "Identical notices are grouped. License expressions identify upstream options.",
        "", *entries, "",
    ]
    payload = bytearray("\n".join(header).encode("utf-8"))
    for key in sorted(texts):
        heading = ["", "================================================================", *texts[key], ""]
        payload.extend("\n".join(heading).encode("utf-8") + b"\n")
        payload.extend(originals[key] + b"\n")
    return bytes(payload)


def verify(target, path):
    pinned = json.loads((LICENSES / "notices-sha256.json").read_text(encoding="utf-8"))
    expected = pinned[target]
    if not isinstance(expected, str) or not re.fullmatch(r"[0-9a-f]{64}", expected):
        raise ValueError("invalid pinned notice SHA-256")
    actual = digest(path.read_bytes())
    if actual != expected:
        raise ValueError(f"packaged notices SHA-256 differs: expected {expected}, found {actual}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=TARGETS)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--output", type=Path, help="write the deterministic notice bundle")
    mode.add_argument("--check", type=Path, help="verify an existing file against its pinned SHA-256 without Cargo")
    args = parser.parse_args()
    try:
        if args.output is not None:
            cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
            args.output.write_bytes(bundle(args.target, cargo_home / "registry/cache"))
        else:
            verify(args.target, args.check)
    except (OSError, KeyError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"Notices ({args.target}): {error}\n")


if __name__ == "__main__":
    main()

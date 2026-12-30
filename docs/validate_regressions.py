#!/usr/bin/env python3
"""Check regression definitions or a macOS Apple Silicon candidate receipt."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

DOCS = Path(__file__).resolve().parent
ROOT = DOCS.parent
COVERAGE_DOCS = ROOT / "slint-client" / "docs"
sys.path.insert(0, str(COVERAGE_DOCS))

from validate_coverage import ACTION_FIELDS, SLUG, read_rows, validate_link

REGISTRY = DOCS / "regressions.tsv"
FIELDS = ("id", "actions", "origins", "postroom_status", "reference", "mode", "replay")
POSTROOM_STATUSES = {"open", "partial", "verified", "external-analogue"}
ISSUE = re.compile(r"https://github\.com/[\w.-]+/[\w.-]+/issues/[1-9][0-9]*")
SHA = re.compile(r"[0-9a-f]{40}")
DIGEST = re.compile(r"[0-9a-f]{64}")
TEST_PREFIX = "controller::send_tests::"
TEST_SOURCE = "slint-client/src/controller_send_test.rs"
TARGET = "macos-arm64"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def test_selectors(cases, source):
    for case in cases.values():
        if case["mode"] == "test":
            selector = case["replay"]
            name = selector.removeprefix(TEST_PREFIX)
            require(
                selector.startswith(TEST_PREFIX)
                and re.fullmatch(r"[a-z][a-z0-9_]*", name)
                and re.search(rf"^\s*(?:async )?fn {name}\(", source, re.M),
                f"{case['id']}: missing exact controller test {selector}",
            )


def load_registry():
    actions = {row["id"] for row in read_rows(COVERAGE_DOCS / "coverage-matrix.tsv", ACTION_FIELDS)}
    cases = {}
    seen_origins = set()
    seen_replays = set()
    for row in read_rows(REGISTRY, FIELDS):
        key = row["id"]
        require(SLUG.fullmatch(key), f"invalid regression ID {key}")
        linked_actions = row["actions"].split(",")
        require(
            set(linked_actions) <= actions and len(set(linked_actions)) == len(linked_actions),
            f"{key}: unknown or duplicate action",
        )
        origins = row["origins"].split(",")
        if origins != ["local"]:
            for origin in origins:
                require(ISSUE.fullmatch(origin), f"{key}: invalid GitHub issue link")
                require(origin not in seen_origins, f"{key}: duplicate issue link {origin}")
                seen_origins.add(origin)
        require(row["postroom_status"] in POSTROOM_STATUSES, f"{key}: invalid Postroom status")
        validate_link(os.path.relpath(ROOT / row["reference"], COVERAGE_DOCS))
        require(row["mode"] in ("package", "test"), f"{key}: invalid replay mode")
        require(row["replay"] not in seen_replays, f"{key}: duplicate replay")
        seen_replays.add(row["replay"])
        cases[key] = row
    require(cases, "empty regression registry")
    test_selectors(cases, (ROOT / TEST_SOURCE).read_text(encoding="utf-8"))
    return cases


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate receipt field {key}")
        result[key] = value
    return result


def require_fields(obj, fields, label):
    require(isinstance(obj, dict) and obj.keys() == set(fields.split()), f"{label}: unexpected fields")


def passing_receipt(receipt, label):
    require(receipt["status"] == "pass", f"{label}: expected a stable pass")
    for field in ("by", "evidence"):
        value = receipt[field]
        require(
            isinstance(value, str) and value and value == value.strip(),
            f"{label}: missing {field}",
        )


def check_receipt(receipt, cases, revision, package, registry_digest):
    require_fields(receipt, "revision target package_sha256 registry_sha256 runs review", "receipt")
    require(receipt["revision"] == revision, "receipt belongs to another revision")
    require(receipt["target"] == TARGET, f"receipt target must be {TARGET}")
    require(receipt["package_sha256"] == package, "receipt belongs to another package")
    require(receipt["registry_sha256"] == registry_digest, "receipt belongs to another registry")

    runs = receipt["runs"]
    require(isinstance(runs, dict), "runs must be keyed by regression ID")
    missing = cases.keys() - runs.keys()
    unexpected = runs.keys() - cases.keys()
    require(not missing, f"missing runs: {', '.join(sorted(missing))}")
    require(not unexpected, f"unknown runs: {', '.join(sorted(unexpected))}")
    runners = set()
    for key, case in cases.items():
        run = runs[key]
        fields = "status by evidence revision"
        if case["mode"] == "package":
            fields += " package_sha256"
        require_fields(run, fields, key)
        passing_receipt(run, key)
        require(run["revision"] == revision, f"{key}: stale run")
        if case["mode"] == "package":
            require(run["package_sha256"] == package, f"{key}: wrong package")
        runners.add(run["by"].casefold())

    review = receipt["review"]
    require_fields(review, "status by evidence revision package_sha256", "review")
    passing_receipt(review, "review")
    require(review["by"].casefold() not in runners, "reviewer must be independent of all runners")
    require(review["revision"] == revision, "review: stale revision")
    require(review["package_sha256"] == package, "review: wrong package")


def candidate_git(*args):
    result = subprocess.run(
        ["git", "-C", str(ROOT), *args], text=True, capture_output=True, check=False
    )
    require(result.returncode == 0, "could not read the exact candidate from local Git")
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true", help="validate registry structure and references")
    mode.add_argument("--candidate", metavar="FULL_SHA", help=f"check a {TARGET} candidate")
    parser.add_argument("--package-sha256", help="expected SHA-256 from the candidate archive")
    parser.add_argument("--results", type=Path, help="receipt path outside this checkout")
    args = parser.parse_args()
    if args.check and (args.results is not None or args.package_sha256 is not None):
        parser.error("--results and --package-sha256 require --candidate")
    if args.candidate is not None:
        if not SHA.fullmatch(args.candidate):
            parser.error("--candidate requires a full lowercase Git SHA")
        if args.results is None or not DIGEST.fullmatch(args.package_sha256 or ""):
            parser.error("--candidate requires --results and a full lowercase --package-sha256")

    try:
        cases = load_registry()
        if args.candidate:
            results = args.results.resolve()
            require(not results.is_relative_to(ROOT), "--results must be outside this checkout")
            require(candidate_git("cat-file", "-t", args.candidate).strip() == "commit",
                    "--candidate must identify a local commit")
            test_selectors(cases, candidate_git("show", f"{args.candidate}:{TEST_SOURCE}"))
            receipt = json.loads(results.read_text(encoding="utf-8"), object_pairs_hook=unique_object)
            check_receipt(receipt, cases, args.candidate, args.package_sha256,
                          hashlib.sha256(REGISTRY.read_bytes()).hexdigest())
    except (OSError, ValueError) as error:
        parser.exit(1, f"Regression check failed: {error}\n")

    if args.check:
        print(f"Validated {len(cases)} regression definitions")
    else:
        print(f"Accepted receipt for {len(cases)} regressions and independent review on {args.candidate}")


if __name__ == "__main__":
    main()

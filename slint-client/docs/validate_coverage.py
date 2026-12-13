#!/usr/bin/env python3
"""Validate the Postroom action matrix and render its coverage report."""

import argparse
import csv
import re
import sys
from dataclasses import dataclass
from pathlib import Path

DOCS = Path(__file__).resolve().parent
ROOT = DOCS.parents[1]
LEVELS = ("implementation", "ui", "server", "package", "review")
GROUPS = {
    "F01": "Identity and session",
    "F02": "Navigation, reading and history",
    "F03": "Send, reply and recover",
    "F04": "Unread, live events and access loss",
    "F05": "Workspace organization and membership",
    "F06": "Message operations",
    "F07": "Find, mentions and thread inbox",
    "F08": "Rich editor, content and files",
    "F09": "Specialized sends",
    "F10": "Account settings, accessibility and localization",
    "D01": "Workspaces and state",
    "D02": "Deep links, callbacks and external navigation",
    "D03": "Notifications and Dock",
    "D04": "History, windows and keyboard",
    "D05": "Files and desktop settings",
    "D06": "Install, trust and diagnostics",
    "E01": "Per-workspace capability discovery",
    "E02": "Plugin surfaces and custom builds",
    "E03": "Calls, products and deployed plugins",
    "E04": "Commands, webhooks, bots and administration",
    "E05": "Quarantine and moderation",
    "E06": "Enterprise identity and access",
    "E07": "Connected workspaces, retention and compliance",
}
ACTION_FIELDS = ("id", "action", "acceptance", "references", *LEVELS)
EVIDENCE_FIELDS = ("id", "levels", "revision", "path", "note")
REVISION = re.compile(r"[0-9a-f]{7,40}")
SLUG = re.compile(r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*")
ACTION_ID = re.compile(r"([FDE][0-9]{2})\.([a-z0-9-]+)")
REPORT = DOCS / "coverage-report.md"
DEFAULT_REVISION = "48e707cbb089c095f8fc978b15f7032d3c5f2fdc"


@dataclass(frozen=True)
class Evidence:
    levels: frozenset[str]
    revision: str
    path: str
    note: str


def read_rows(path, columns):
    with path.open(encoding="utf-8", newline="") as stream:
        reader = csv.DictReader(stream, delimiter="\t", quoting=csv.QUOTE_NONE)
        if tuple(reader.fieldnames or ()) != columns:
            raise ValueError(f"{path.name}: expected columns {', '.join(columns)}")
        seen = set()
        for row in reader:
            if None in row or any(not cell or cell != cell.strip() for cell in row.values()):
                raise ValueError(f"{path.name}:{reader.line_num}: empty, padded or extra field")
            key = row["id"]
            if key in seen:
                raise ValueError(f"{path.name}:{reader.line_num}: duplicate ID {key}")
            seen.add(key)
            yield row


def validate_link(link):
    name, sep, anchor = link.partition("#")
    path = (DOCS / name).resolve()
    if not name or not path.is_relative_to(ROOT) or not path.is_file():
        raise ValueError(f"missing or out-of-repository evidence file {link}")
    if sep:
        headings = re.findall(r"^#{1,6} (.+?) *#*$", path.read_text(encoding="utf-8"), re.M)
        anchors = {
            re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-")
            for heading in headings
        }
        if anchor not in anchors:
            raise ValueError(f"unknown heading {link}")


def load_evidence():
    sources = {}
    for row in read_rows(DOCS / "coverage-evidence.tsv", EVIDENCE_FIELDS):
        key = row["id"]
        declared = row["levels"].split(",")
        levels = frozenset(declared)
        if not SLUG.fullmatch(key) or len(levels) != len(declared):
            raise ValueError(f"invalid evidence ID or repeated level in {key}")
        if levels != {"reference"} and not levels.issubset(LEVELS):
            raise ValueError(f"invalid evidence levels for {key}")
        if row["revision"] != "-" and not REVISION.fullmatch(row["revision"]):
            raise ValueError(f"invalid revision for {key}")
        validate_link(row["path"])
        sources[key] = Evidence(levels, row["revision"], row["path"], row["note"])
    return sources


def check_status(value, level, evidence, revision):
    status, separator, detail = value.partition(":")
    if status == "open" and not separator:
        return status
    if status == "na" and level in {"ui", "server"} and detail:
        return status
    allowed = {"partial", "pass"}
    allowed.add("present" if level in {"implementation", "ui"} else "observed")
    if status not in allowed or detail not in evidence:
        raise ValueError(f"invalid {level} status or missing evidence in {value!r}")
    source = evidence[detail]
    if level not in source.levels:
        raise ValueError(f"{detail} is not evidence for {level}")
    if status == "pass" and source.revision != revision:
        raise ValueError(f"{detail} does not verify candidate {revision} for {level}")
    return status


def load_matrix(evidence, revision):
    by_group = {group: [] for group in GROUPS}
    used = set()
    action_ids = set()
    for row in read_rows(DOCS / "coverage-matrix.tsv", ACTION_FIELDS):
        action_id = row["id"]
        match = ACTION_ID.fullmatch(action_id)
        if not match or match[1] not in GROUPS or not SLUG.fullmatch(match[2]):
            raise ValueError(f"unknown group or invalid action ID {action_id}")
        references = row["references"].split(",")
        if len(references) != len(set(references)) or any(
            ref not in evidence or evidence[ref].levels != {"reference"}
            for ref in references
        ):
            raise ValueError(f"{action_id}: invalid or duplicate reference evidence")
        used.update(references)
        try:
            statuses = {
                level: check_status(row[level], level, evidence, revision) for level in LEVELS
            }
        except ValueError as error:
            raise ValueError(f"{action_id}: {error}") from error
        used.update(row[level].partition(":")[2] for level in LEVELS
                    if statuses[level] not in {"na", "open"})
        by_group[match[1]].append(statuses)
        action_ids.add(action_id)
    if missing := [group for group, rows in by_group.items() if not rows]:
        raise ValueError(f"groups without actions: {', '.join(missing)}")
    return by_group, used, action_ids


def check_legacy_links(action_ids):
    legacy = (ROOT / "docs" / "legacy-migration.md").read_text(encoding="utf-8")
    citations = set(re.findall(r"`([FDE][0-9]{2}\.[a-z0-9-]+)`", legacy))
    if missing := citations - action_ids:
        raise ValueError(f"unknown action IDs in legacy audit: {', '.join(sorted(missing))}")


def render_report(groups, evidence, used, revision):
    all_rows = [row for rows in groups.values() for row in rows]
    lines = [
        "# Postroom coverage report",
        "",
        "Generated by `validate_coverage.py --write`. [Action data](coverage-matrix.tsv) · "
        "[Status definitions](coverage.md#verification-levels).",
        "",
        f"Source revision assessed locally: `{revision}`.",
        "",
        "Each cell counts applicable actions. Partial and earlier observations are tracked "
        "independently of passes on this candidate.",
        "",
        "| Verification level | Applicable | Implementation present | Earlier observation | "
        "Partial | Open | Candidate pass |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for level in LEVELS:
        values = [row[level] for row in all_rows]
        applicable = len(values) - values.count("na")
        counts = " | ".join(str(values.count(status)) for status in
                            ("present", "observed", "partial", "open", "pass"))
        label = "UI" if level == "ui" else level.title()
        lines.append(f"| {label} | {applicable} | {counts} |")

    lines.extend([
        "",
        "| Group | Actions | Verified at every applicable level |",
        "| --- | ---: | ---: |",
    ])
    confirmed_total = 0
    for group, rows in groups.items():
        confirmed = sum(all(status in {"na", "pass"} for status in row.values()) for row in rows)
        confirmed_total += confirmed
        lines.append(f"| {group} · {GROUPS[group]} | {len(rows)} | {confirmed} |")
    percent = 100 * confirmed_total / len(all_rows)
    lines.append(f"| **Total** | **{len(all_rows)}** | **{confirmed_total} ({percent:.1f}%)** |")
    lines.extend(["", "## Evidence cited in the matrix", ""])
    for key, source in evidence.items():
        if key in used:
            lines.append(f"- `{key}` · {source.note} [Source]({source.path})")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--revision", default=DEFAULT_REVISION,
                        help="source revision assessed by the report")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="fail if the checked-in report is stale")
    mode.add_argument("--write", action="store_true", help="refresh the checked-in report")
    args = parser.parse_args()
    try:
        if not REVISION.fullmatch(args.revision):
            raise ValueError("expected an abbreviated or full Git commit ID for --revision")
        evidence = load_evidence()
        groups, used, action_ids = load_matrix(evidence, args.revision)
        check_legacy_links(action_ids)
        report = render_report(groups, evidence, used, args.revision)
        if args.write:
            REPORT.write_text(report, encoding="utf-8")
        elif args.check:
            if REPORT.read_text(encoding="utf-8") != report:
                raise ValueError(f"{REPORT.name} is stale; rerun with --write")
        else:
            print(report, end="")
    except (OSError, ValueError) as error:
        parser.exit(1, f"coverage: {error}\n")
    if args.check or args.write:
        print(f"Validated {sum(map(len, groups.values()))} actions in {len(groups)} groups")


if __name__ == "__main__":
    main()

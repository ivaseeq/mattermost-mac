#!/usr/bin/env python3
"""Check Postroom's single-line Slint messages against its Russian PO catalog."""

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path
from string import Formatter

CLIENT = Path(__file__).resolve().parents[1]
QUOTED = r'"(?:[^"\\\r\n]|\\[^\r\n])*"'
SLINT_TOKEN = re.compile(
    rf'(?P<skip>\s+|//[^\n]*|/\*[\s\S]*?\*/)|(?P<string>{QUOTED})|@tr\b|\S'
)
PO_FIELD = re.compile(
    rf'^\s*(msgid_plural|msgid|msgstr(?:\[\d+\])?)\s+({QUOTED})\s*$'
)
HEADER_LINE = re.compile(rf'^\s*({QUOTED})\s*$')
RUSSIAN_FORMS = ("msgstr[0]", "msgstr[1]", "msgstr[2]")


def decode(literal, location):
    try:
        return json.loads(literal)
    except json.JSONDecodeError as error:
        raise ValueError(f"{location}: invalid string escape: {error.msg}") from error


def slint_messages(path):
    source = path.read_text(encoding="utf-8")
    tokens = [match for match in SLINT_TOKEN.finditer(source) if match.lastgroup != "skip"]
    for index, token in enumerate(tokens):
        if token.group() != "@tr":
            continue
        line = source.count("\n", 0, token.start()) + 1
        location = f"{path}:{line}"
        following = tokens[index + 1:index + 6]
        if (len(following) < 3 or following[0].group() != "("
                or following[1].lastgroup != "string"):
            raise ValueError(f"{location}: expected @tr with a quoted message ID")
        msgid = decode(following[1].group(), location)
        plural = None
        separator = following[2].group()
        if separator == "|":
            if (len(following) < 5 or following[3].lastgroup != "string"
                    or following[4].group() != "%"):
                raise ValueError(f"{location}: expected a quoted plural followed by %")
            plural = decode(following[3].group(), location)
        elif separator not in {")", ","}:
            raise ValueError(f"{location}: expected ), a format argument, or a plural in @tr")
        if not msgid.strip() or (plural is not None and not plural.strip()):
            raise ValueError(f"{location}: empty @tr message ID")
        yield msgid, plural, location


def po_entries(path):
    fields = {}
    start = None
    fuzzy = False
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            if stripped.startswith("#,"):
                fuzzy |= "fuzzy" in {flag.strip() for flag in stripped[2:].split(",")}
            continue
        location = f"{path}:{number}"
        match = PO_FIELD.fullmatch(line)
        if match:
            field, literal = match.groups()
            if field == "msgid":
                if fields:
                    yield fields, start
                fields = {}
                start = location
                if fuzzy:
                    fields["fuzzy"] = True
                fuzzy = False
            elif "msgid" not in fields:
                raise ValueError(f"{location}: {field} precedes its msgid")
            if field in fields:
                raise ValueError(f"{location}: duplicate {field}")
            fields[field] = decode(literal, location)
        elif (fields.get("msgid") == "" and "msgstr" in fields
              and (continuation := HEADER_LINE.fullmatch(line))):
            fields["msgstr"] += decode(continuation[1], location)
        else:
            raise ValueError(f"{location}: expected a single-line PO field or header continuation")
    if fields:
        yield fields, start


def placeholders(message):
    return Counter(
        (field, conversion, spec)
        for _, field, spec, conversion in Formatter().parse(message)
        if field is not None
    )


def validate_entry(fields, location, errors):
    msgid = fields["msgid"]
    label = f"{location}: {msgid!r}"
    if fields.get("fuzzy"):
        errors.append(f"{label}: fuzzy entry is not a usable translation")
    translations = {key for key in fields if key.startswith("msgstr")}
    if msgid == "":
        if translations != {"msgstr"} or "msgid_plural" in fields:
            errors.append(f"{location}: invalid PO header")
        else:
            forms = re.findall(r"^Plural-Forms:\s*(.*)$", fields["msgstr"], re.M)
            if forms and (
                len(forms) != 1
                or not re.fullmatch(r"nplurals\s*=\s*3\s*;\s*plural\s*=\s*[^;]+;\s*", forms[0])
            ):
                errors.append(f"{location}: Russian Plural-Forms must declare nplurals=3 and a plural expression")
        return

    plural = fields.get("msgid_plural")
    expected = RUSSIAN_FORMS if plural is not None else ("msgstr",)
    if translations != set(expected):
        actual = ", ".join(sorted(translations)) or "none"
        errors.append(f"{label}: expected {', '.join(expected)}; found {actual}")
    if plural is not None and not plural.strip():
        errors.append(f"{label}: empty msgid_plural")

    for index, field in enumerate(expected):
        if field not in fields:
            continue
        translation = fields[field]
        if not translation.strip():
            errors.append(f"{label}: empty {field}")
            continue
        source = msgid if index == 0 else plural
        try:
            if placeholders(source) != placeholders(translation):
                errors.append(f"{label}: {field} placeholders differ from {source!r}")
        except ValueError as error:
            errors.append(f"{label}: invalid braces in the source or {field}: {error}")


def check(ui_dir, catalog):
    errors = []
    entries = {}
    for fields, location in po_entries(catalog):
        msgid = fields["msgid"]
        if msgid in entries:
            errors.append(f"{location}: duplicate msgid {msgid!r} (first at {entries[msgid][1]})")
        else:
            entries[msgid] = fields, location
        validate_entry(fields, location, errors)

    sources = {}
    for path in sorted(ui_dir.rglob("*.slint")):
        for msgid, plural, location in slint_messages(path):
            if msgid in sources:
                previous_plural, previous_location = sources[msgid]
                if plural != previous_plural:
                    errors.append(f"{location}: conflicting @tr forms for {msgid!r} "
                                  f"(first at {previous_location})")
            else:
                sources[msgid] = plural, location

    if not sources:
        errors.append(f"{ui_dir}: no @tr messages found")
    for msgid, (plural, location) in sources.items():
        if msgid not in entries:
            errors.append(f"{location}: missing Russian translation for {msgid!r}")
        elif entries[msgid][0].get("msgid_plural") != plural:
            errors.append(f"{location}: msgid_plural for {msgid!r} does not match @tr ({plural!r})")
    return len(sources), errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ui-dir", type=Path, default=CLIENT / "ui")
    parser.add_argument("--catalog", type=Path,
                        default=CLIENT / "translations/ru/LC_MESSAGES/postroom.po")
    args = parser.parse_args()
    try:
        count, errors = check(args.ui_dir, args.catalog)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
    if errors:
        parser.exit(1, "\n".join(errors) + "\n")
    print(f"Checked {count} Slint message IDs against the Russian catalog.")


if __name__ == "__main__":
    main()

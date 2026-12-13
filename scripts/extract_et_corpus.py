#!/usr/bin/env python3
"""Extract the regex corpus in corpus/et-open/ from the ET Open Suricata rules.

ET Open (https://rules.emergingthreats.net/open/), maintained by Proofpoint,
is a production IDS rule set whose Suricata rules match traffic with `pcre`
keywords.  This script reads every `pcre` keyword of the rules in the pinned
ruleset tarball and writes one JSON record per distinct pattern to
`patterns.jsonl`, with the rules that use it, plus a `source.json` manifest
and the upstream license files.  Each pattern is translated from PCRE, as
Suricata runs it, to the regex-syntax dialect (`ids_pcre.translate`); a pattern that
needs a PCRE feature regex-syntax lacks is kept with the reason instead.
The translation is shared with the Snort corpus (`ids_pcre.py`).

    python3 scripts/extract_et_corpus.py           # regenerate the corpus
    python3 scripts/extract_et_corpus.py --check   # fail if it is stale
    python3 scripts/extract_et_corpus.py --source emerging.rules.tar.gz

ET serves only its current ruleset, so the pinned one is downloaded from a
Wayback Machine snapshot (`SNAPSHOT_URL`), or read from a local copy given
with `--source`, and checked against `SHA256`.  To
move to a newer ruleset, archive it there, change the pinned values and
regenerate.  The output is deterministic for a given tarball.  Standard
library only, Python 3.11+.
"""

import argparse
import io
import re
import sys
import tarfile
from pathlib import Path

sys.dont_write_bytecode = True  # no scripts/__pycache__ from importing ids_pcre
sys.path.insert(0, str(Path(__file__).resolve().parent))
from ids_pcre import (  # noqa: E402
    ParseError,
    build_records,
    counts,
    load_tarball,
    logical_lines,
    manifest_json,
    parse_pcre,
    patterns_jsonl,
    self_test,
    split_options,
    write_or_check,
)

ORIGINAL_URL = "https://rules.emergingthreats.net/open/suricata-7.0.3/emerging.rules.tar.gz"
SNAPSHOT_TIMESTAMP = "20261213201752"
# `id_` makes the Wayback Machine serve the archived bytes unchanged.
SNAPSHOT_URL = f"https://web.archive.org/web/{SNAPSHOT_TIMESTAMP}id_/{ORIGINAL_URL}"
VERSION = 11355  # the ruleset's version.txt, archived next to the tarball
RELEASED = "2026-12-11"  # Last-Modified of the tarball
SHA256 = "85526cefc252b3d0739e7113522b7edcf57d52257dc884e2dba4a2eb6d4a6ef2"
SCHEMA_VERSION = 1
ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = ROOT / "corpus" / "et-open"

# Rules ET has taken out of service.  They are shipped, disabled, for reference.
SKIPPED_FILES = ("emerging-deleted.rules", "emerging-retired.rules")
# The sid range the bundled LICENSE puts under ET's BSD license.  Rules with
# other sids (GPLv2, ET Pro) would need their own license; fail on them.
BSD_SIDS = range(2000000, 2800000)
ACTIONS = ("alert", "drop", "pass", "reject", "rejectsrc", "rejectdst", "rejectboth")
# Content inspection keywords that set the buffer the following keywords
# run on, besides the dotted ones (`http.uri`, `file.data`, ...).
LEGACY_STICKY_BUFFERS = ("file_data", "pkt_data", "base64_data", "dce_stub_data", "dns_query")


def extract_rules(files):
    """Return one dict per pcre keyword, in file order.

    `files` maps a rules file name to its text, decoded as latin-1 so that
    each character of a pattern is one byte, as PCRE without UTF mode reads it.
    """
    keywords = []
    for name in sorted(files):
        if name in SKIPPED_FILES:
            continue
        for line_no, line in logical_lines(files[name]):
            text = line.strip()
            enabled = not text.startswith("#")
            text = text.lstrip("#").strip()
            if not re.match(rf"({'|'.join(ACTIONS)})\s", text):
                continue
            open_paren = text.find("(")
            if open_paren < 0 or not text.endswith(")"):
                if enabled:
                    sys.exit(f"{name}:{line_no}: rule without an option list")
                continue  # a comment that starts like a rule
            header = text[:open_paren].split()
            try:
                options = split_options(text[open_paren + 1 : -1])
            except ParseError as err:
                if enabled:
                    sys.exit(f"{name}:{line_no}: {err}")
                continue
            sid = rev = msg = None
            buffer = None
            found = []
            for option in options:
                key, sep, value = option.partition(":")
                key, value = key.strip(), value.strip()
                if key == "sid":
                    sid = int(value)
                elif key == "rev":
                    rev = int(value)
                elif key == "msg":
                    msg = value.strip('"').encode("latin-1").decode("utf-8", "replace")
                elif key == "pcre":
                    try:
                        negated, pcre, flags = parse_pcre(value)
                    except ParseError as err:
                        sys.exit(f"{name}:{line_no}: {err}")
                    found.append((negated, pcre, flags, buffer))
                elif not sep and ("." in key or key in LEGACY_STICKY_BUFFERS):
                    buffer = None if key == "pkt_data" else key
            if not found:
                continue
            if sid is None:
                sys.exit(f"{name}:{line_no}: rule without a sid")
            if sid not in BSD_SIDS:
                sys.exit(f"{name}:{line_no}: sid {sid} is outside the BSD-licensed range")
            for index, (negated, pcre, flags, buf) in enumerate(found):
                keywords.append(
                    {
                        "sid": sid,
                        "rev": rev,
                        "pcre_index": index,
                        "file": f"rules/{name}",
                        "line": line_no,
                        "enabled": enabled,
                        "action": header[0],
                        "proto": header[1] if len(header) > 1 else None,
                        "negated": negated,
                        "flags": flags,
                        "buffer": buf,
                        "msg": msg,
                        "_pcre": pcre,
                    }
                )
    return keywords


def render(records, licenses, sha256):
    """Return {file name: content} for the corpus directory."""
    manifest = {
        "schema_version": SCHEMA_VERSION,
        "source": {
            "name": "ET Open (Proofpoint Emerging Threats Open ruleset), Suricata 7.0.3",
            "url": ORIGINAL_URL,
            "snapshot": SNAPSHOT_URL,
            "sha256": sha256,
            "version": VERSION,
            "released": RELEASED,
            "license": "BSD-3-Clause (sids 2000000-2799999)",
            "rules_glob": "rules/*.rules",
            "skipped_files": [f"rules/{f}" for f in SKIPPED_FILES],
        },
        "extractor": "scripts/extract_et_corpus.py",
        "counts": {
            "rules": len({r["sid"] for rec in records for r in rec["rules"]}),
            **counts(records),
        },
    }
    return {
        "patterns.jsonl": patterns_jsonl(records),
        "source.json": manifest_json(manifest),
        **licenses,
    }


def read_tarball(data):
    """({rules file name: text}, {license file name: text}) from the tarball."""
    files, licenses = {}, {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        for member in tar.getmembers():
            if not member.isfile():
                continue
            name = member.name.removeprefix("rules/")
            if "/" in name:
                continue
            content = tar.extractfile(member).read()
            if name.endswith(".rules"):
                files[name] = content.decode("latin-1")
            elif name in ("LICENSE", "BSD-License.txt"):
                licenses[name] = content.decode("utf-8")
    if set(licenses) != {"LICENSE", "BSD-License.txt"}:
        sys.exit("the tarball has no rules/LICENSE or rules/BSD-License.txt")
    return files, licenses


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--source", type=Path, help="the pinned tarball, instead of downloading it")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="output directory")
    parser.add_argument("--check", action="store_true", help="compare with the output directory, write nothing")
    args = parser.parse_args()

    self_test()
    data = load_tarball(args.source, SNAPSHOT_URL, SHA256)
    files, licenses = read_tarball(data)
    files = render(build_records(extract_rules(files)), licenses, SHA256)
    write_or_check(files, args.out, args.check, sys.argv[0])


if __name__ == "__main__":
    main()

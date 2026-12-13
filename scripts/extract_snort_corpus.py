#!/usr/bin/env python3
"""Extract the regex corpus in corpus/snort-community/ from the Snort 3 Community Rules.

The Snort 3 Community Rules (https://www.snort.org/downloads), maintained by
Cisco Talos, are the free, GPLv2 part of the Snort rule sets.  This script
reads every `pcre` keyword of the rules in the pinned tarball and writes one
JSON record per distinct pattern to `patterns.jsonl`, with the rules that
use it, plus a `source.json` manifest and the upstream LICENSE and AUTHORS.
Each pattern is translated from PCRE to the regex-syntax dialect as for the
ET Open corpus (`ids_pcre.translate`); a pattern that needs a PCRE feature
regex-syntax lacks is kept with the reason instead.

    python3 scripts/extract_snort_corpus.py           # regenerate the corpus
    python3 scripts/extract_snort_corpus.py --check   # fail if it is stale
    python3 scripts/extract_snort_corpus.py --source snort3-community-rules.tar.gz

snort.org serves only the current release, through a short-lived signed S3
link, so the pinned one is downloaded from its Wayback Machine capture
(`SNAPSHOT_URL`: the release URL at the capture time, which replays the
captured redirect to the captured S3 object), or read from a local copy
given with `--source`, and checked against `SHA256`.  To move to a newer
release, archive it (https://web.archive.org/save/ + `URL`), change the
pinned values and regenerate.  The output is deterministic for a given
tarball.  Standard library only,
Python 3.11+.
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

URL = "https://www.snort.org/downloads/community/snort3-community-rules.tar.gz"
SNAPSHOT_TIMESTAMP = "20261213214138"
# `id_` makes the Wayback Machine serve the archived bytes unchanged.  The
# signed S3 link the release URL redirected to is not written here: it
# carries snort.org's AWS access key id, which secret scanners flag.
SNAPSHOT_URL = f"https://web.archive.org/web/{SNAPSHOT_TIMESTAMP}id_/{URL}"
RELEASED = "2026-12-11"  # the dates of the files in the tarball
SHA256 = "3e208f1d0f7c9ad5203c4b50cd04c3dc6d42beda03b304dc3c4adb90ce939f62"
SCHEMA_VERSION = 1
ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = ROOT / "corpus" / "snort-community"
PREFIX = "snort3-community-rules/"

ACTIONS = ("alert", "block", "drop", "log", "pass", "react", "reject", "rewrite")
# Every option without a value in these rules is a sticky buffer
# (`http_uri;`, `file_data;`, `pkt_data;`, ...); these also take a field.
BUFFERS_WITH_FIELDS = (
    "http_header", "http_raw_header", "http_uri", "http_raw_uri", "http_trailer",
    "http_raw_trailer", "http_cookie", "http_raw_cookie", "http_param",
)


def extract_rules(files):
    """Return one dict per pcre keyword, in file order.

    `files` maps a rules file name to its text, decoded as latin-1 so that
    each character of a pattern is one byte, as PCRE without UTF mode reads it.
    """
    keywords = []
    for name in sorted(files):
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
            gid, sid, rev, msg, service = 1, None, None, None, None
            buffer = None
            found = []
            for option in options:
                key, sep, value = option.partition(":")
                key, value = key.strip(), value.strip()
                if key == "gid":
                    gid = int(value)
                elif key == "sid":
                    sid = int(value)
                elif key == "rev":
                    rev = int(value)
                elif key == "msg":
                    msg = value.strip('"').encode("latin-1").decode("utf-8", "replace")
                elif key == "service":
                    service = [s.strip() for s in value.split(",")]
                elif key == "pcre":
                    try:
                        negated, pcre, flags = parse_pcre(value)
                    except ParseError as err:
                        sys.exit(f"{name}:{line_no}: {err}")
                    found.append((negated, pcre, flags, buffer))
                elif not sep:
                    buffer = None if key == "pkt_data" else key
                elif key in BUFFERS_WITH_FIELDS:
                    buffer = f"{key}:{value}"
            if not found:
                continue
            if sid is None:
                sys.exit(f"{name}:{line_no}: rule without a sid")
            for index, (negated, pcre, flags, buf) in enumerate(found):
                keywords.append(
                    {
                        "gid": gid,
                        "sid": sid,
                        "rev": rev,
                        "pcre_index": index,
                        "file": name,
                        "line": line_no,
                        "enabled": enabled,
                        "action": header[0],
                        "proto": header[1] if len(header) > 1 else None,
                        "negated": negated,
                        "flags": flags,
                        "buffer": buf,
                        "service": service,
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
            "name": "Snort 3 Community Rules (Cisco Talos)",
            "url": URL,
            "snapshot": SNAPSHOT_URL,
            "sha256": sha256,
            "released": RELEASED,
            "license": "GPL-2.0",
            "rules_glob": f"{PREFIX}*.rules",
        },
        "extractor": "scripts/extract_snort_corpus.py",
        "counts": {
            "rules": len({(r["gid"], r["sid"]) for rec in records for r in rec["rules"]}),
            **counts(records),
        },
    }
    return {
        "patterns.jsonl": patterns_jsonl(records),
        "source.json": manifest_json(manifest),
        **licenses,
    }


def read_tarball(data):
    """({rules file path: text}, {license file name: text}) from the tarball."""
    files, licenses = {}, {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        for member in tar.getmembers():
            if not member.isfile() or not member.name.startswith(PREFIX):
                continue
            name = member.name.removeprefix(PREFIX)
            if "/" in name:
                continue
            content = tar.extractfile(member).read()
            if name.endswith(".rules"):
                files[member.name] = content.decode("latin-1")
            elif name in ("LICENSE", "AUTHORS"):
                licenses[name] = content.decode("utf-8")
    if set(licenses) != {"LICENSE", "AUTHORS"} or not files:
        sys.exit(f"the tarball has no {PREFIX}LICENSE, AUTHORS or *.rules")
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

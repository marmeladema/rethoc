#!/usr/bin/env python3
"""Extract the regex corpus in corpus/owasp-crs/ from the OWASP CRS rules.

The OWASP Core Rule Set (https://github.com/coreruleset/coreruleset) is a
production WAF rule set whose rules match HTTP traffic with `@rx` regular
expressions.  This script reads every `SecRule` with an `@rx` or `!@rx`
operator in the CRS `rules/*.conf` files and writes one JSON record per rule
to `patterns.jsonl`, plus a `source.json` manifest naming the CRS release and
commit it came from and the upstream `LICENSE` (Apache-2.0).  Byte escapes
are rewritten so that regex-syntax reads them as PCRE does (`byte_escapes`).

    python3 scripts/extract_crs_corpus.py               # regenerate the corpus
    python3 scripts/extract_crs_corpus.py --check       # fail if it is stale
    python3 scripts/extract_crs_corpus.py --ref v4.32.0 # move to another release
    python3 scripts/extract_crs_corpus.py --source ~/crs  # use a local checkout

Without `--source`, the release is shallow-cloned into a temporary directory.
The output is deterministic for a given CRS commit: it carries no dates, so
`--check` can compare it byte for byte.  Standard library only, Python 3.11+.
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_URL = "https://github.com/coreruleset/coreruleset"
DEFAULT_REF = "v4.31.0"
SCHEMA_VERSION = 1
ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = ROOT / "corpus" / "owasp-crs"


class ParseError(Exception):
    pass


def logical_lines(text):
    """Yield (first line number, line) with backslash-newline continuations joined."""
    buf = []
    start = None
    for number, line in enumerate(text.splitlines(), 1):
        if start is None:
            start = number
        if line.endswith("\\"):
            buf.append(line[:-1])
            continue
        buf.append(line)
        yield start, "".join(buf)
        buf = []
        start = None
    if buf:
        yield start, "".join(buf)


def split_args(line):
    """Split a directive line into words as Apache's ap_getword_conf does.

    A double- or single-quoted word ends at its closing quote; inside it a
    backslash followed by the quote or by a backslash stands for that
    character, and any other backslash is kept.
    """
    words = []
    i, n = 0, len(line)
    while True:
        while i < n and line[i].isspace():
            i += 1
        if i >= n:
            return words
        quote = line[i] if line[i] in "\"'" else None
        if quote is None:
            j = i
            while j < n and not line[j].isspace():
                j += 1
            words.append(line[i:j])
            i = j
            continue
        out = []
        j = i + 1
        while j < n and line[j] != quote:
            if line[j] == "\\" and j + 1 < n and line[j + 1] in (quote, "\\"):
                j += 1
            out.append(line[j])
            j += 1
        if j >= n:
            raise ParseError(f"unterminated {quote} quote")
        words.append("".join(out))
        i = j + 1


def split_actions(text):
    """Split a SecRule action list into (name, value or None) pairs.

    Actions are separated by commas; a value may be single-quoted, in which
    case `\\'` stands for a quote and commas inside it do not separate.
    """
    actions = []
    i, n = 0, len(text)
    while i < n:
        while i < n and (text[i].isspace() or text[i] == ","):
            i += 1
        if i >= n:
            break
        j = i
        while j < n and text[j] not in ":,":
            j += 1
        name = text[i:j].strip()
        value = None
        if j < n and text[j] == ":":
            j += 1
            while j < n and text[j].isspace():
                j += 1
            if j < n and text[j] == "'":
                out = []
                j += 1
                while j < n and text[j] != "'":
                    if text[j] == "\\" and j + 1 < n and text[j + 1] == "'":
                        j += 1
                    out.append(text[j])
                    j += 1
                if j >= n:
                    raise ParseError(f"unterminated quote in action {name!r}")
                value = "".join(out)
                j += 1
            else:
                k = j
                while k < n and text[k] != ",":
                    k += 1
                value = text[j:k].strip()
                j = k
        actions.append((name, value))
        i = j
    return actions


def parse_operator(text):
    """Return (negated, operator name, argument) for a SecRule operator."""
    negated = text.startswith("!")
    if negated:
        text = text[1:]
    if not text.startswith("@"):
        # An operator without a name is a regex.
        return negated, "rx", text
    name, _, arg = text[1:].partition(" ")
    return negated, name, arg.lstrip(" ")


def byte_escapes(pattern):
    """Return `pattern` with its byte escapes written so regex-syntax agrees.

    ModSecurity runs PCRE without UTF mode, where `\\xNN` and `\\x{NN}` are
    both the byte NN.  regex-syntax without Unicode reads only `\\xNN` as a
    byte and `\\x{NN}` as the code point U+00NN: rejected in a class, UTF-8
    encoded outside.  Rewrite every `\\x{NN}` as `\\xNN`, which means the
    same byte to both.  Anything that cannot be rewritten this way (a brace
    escape above 0xff, a raw non-ASCII character) is an error.
    """
    out = []
    i, n = 0, len(pattern)
    while i < n:
        c = pattern[i]
        if ord(c) > 0x7F:
            raise ParseError(f"raw non-ASCII character {c!r} at offset {i}")
        if c != "\\" or i + 1 >= n:
            out.append(c)
            i += 1
            continue
        if pattern.startswith("x{", i + 1):
            end = pattern.find("}", i + 3)
            digits = pattern[i + 3 : end] if end != -1 else ""
            if not re.fullmatch(r"[0-9A-Fa-f]+", digits):
                raise ParseError(f"malformed \\x{{...}} escape at offset {i}")
            value = int(digits, 16)
            if value > 0xFF:
                raise ParseError(f"\\x{{{digits}}} at offset {i} is not a byte")
            out.append(f"\\x{value:02x}")
            i = end + 1
            continue
        # Any other escape, `\\` included, is copied with the character it escapes.
        out.append(pattern[i : i + 2])
        i += 2
    return "".join(out)


def extract_rules(crs_root):
    """Return the @rx records of every rules/*.conf file, in file order."""
    records = []
    rules_dir = crs_root / "rules"
    for conf in sorted(rules_dir.glob("*.conf")):
        rel = conf.relative_to(crs_root).as_posix()
        text = conf.read_text(encoding="utf-8")
        chain = None  # the head rule while its chain continues
        for line_no, line in logical_lines(text):
            stripped = line.strip()
            if not stripped.startswith("SecRule") or not re.match(r"SecRule\s", stripped):
                continue
            try:
                words = split_args(stripped)
                if len(words) not in (3, 4) or words[0] != "SecRule":
                    raise ParseError(f"expected 2 or 3 arguments, got {len(words) - 1}")
                variables, operator = words[1], words[2]
                actions = split_actions(words[3]) if len(words) == 4 else []
            except ParseError as err:
                sys.exit(f"{rel}:{line_no}: {err}")
            names = [name for name, _ in actions]
            values = {}
            for name, value in actions:
                values.setdefault(name, []).append(value)

            if chain is None:
                if "id" not in values:
                    sys.exit(f"{rel}:{line_no}: rule without an id outside a chain")
                head = {
                    "id": int(values["id"][0]),
                    "phase": values.get("phase", [None])[0],
                    "severity": values.get("severity", [None])[0],
                    "msg": values.get("msg", [None])[0],
                    "tags": values.get("tag", []),
                }
                chain = {"head": head, "index": 0}
            else:
                chain["index"] += 1
            head = chain["head"]
            chain_index = chain["index"]
            if "chain" not in names:
                chain = None

            negated, op_name, argument = parse_operator(operator)
            if op_name != "rx":
                continue
            try:
                pattern = byte_escapes(argument)
            except ParseError as err:
                sys.exit(f"{rel}:{line_no}: {err}")
            paranoia = [
                int(t.split("/", 1)[1])
                for t in head["tags"]
                if re.fullmatch(r"paranoia-level/\d+", t)
            ]
            assembly = crs_root / "regex-assembly" / (
                f"{head['id']}.ra" if chain_index == 0 else f"{head['id']}-chain{chain_index}.ra"
            )
            records.append(
                {
                    "id": head["id"],
                    "chain_index": chain_index,
                    "file": rel,
                    "line": line_no,
                    "negated": negated,
                    "pattern": pattern,
                    "has_macro": "%{" in pattern,
                    "variables": variables,
                    "transformations": [v for n, v in actions if n == "t"],
                    "multi_match": "multiMatch" in names,
                    "capture": "capture" in names,
                    "phase": head["phase"],
                    "paranoia_level": paranoia[0] if paranoia else None,
                    "severity": head["severity"],
                    "msg": head["msg"],
                    "tags": head["tags"],
                    "regex_assembly": (
                        assembly.relative_to(crs_root).as_posix() if assembly.exists() else None
                    ),
                }
            )
        if chain is not None:
            sys.exit(f"{rel}: chain of rule {chain['head']['id']} not terminated")
    return records


def git(crs_root, *args):
    return subprocess.run(
        ["git", "-C", str(crs_root), *args], check=True, capture_output=True, text=True
    ).stdout.strip()


def render(crs_root, ref, records):
    """Return {file name: content} for the corpus directory."""
    commit = git(crs_root, "rev-parse", "HEAD")
    patterns = "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in records)
    manifest = {
        "schema_version": SCHEMA_VERSION,
        "source": {
            "name": "OWASP CRS (Core Rule Set)",
            "repository": REPO_URL,
            "ref": ref,
            "commit": commit,
            "license": "Apache-2.0",
            "rules_glob": "rules/*.conf",
        },
        "extractor": "scripts/extract_crs_corpus.py",
        "counts": {
            "records": len(records),
            "unique_patterns": len({r["pattern"] for r in records}),
            "negated": sum(r["negated"] for r in records),
            "chained": sum(r["chain_index"] > 0 for r in records),
            "with_macro": sum(r["has_macro"] for r in records),
            "case_insensitive_prefix": sum(r["pattern"].startswith("(?i)") for r in records),
            "by_paranoia_level": {
                str(pl): sum(r["paranoia_level"] == pl for r in records)
                for pl in sorted({r["paranoia_level"] for r in records}, key=lambda p: p or 0)
            },
            "by_file": {
                f: sum(r["file"] == f for r in records)
                for f in sorted({r["file"] for r in records})
            },
        },
    }
    return {
        "patterns.jsonl": patterns,
        "source.json": json.dumps(manifest, indent=2, ensure_ascii=False) + "\n",
        "LICENSE": (crs_root / "LICENSE").read_text(encoding="utf-8"),
    }


def clone(ref, dest):
    subprocess.run(
        ["git", "-c", "advice.detachedHead=false", "clone", "--quiet", "--depth", "1",
         "--branch", ref, REPO_URL, str(dest)],
        check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--ref", default=DEFAULT_REF, help=f"CRS tag or branch (default {DEFAULT_REF})")
    parser.add_argument("--source", type=Path, help="existing CRS git checkout at --ref, instead of cloning")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help="output directory")
    parser.add_argument("--check", action="store_true", help="compare with the output directory, write nothing")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="crs-") as tmp:
        crs_root = args.source
        if crs_root is None:
            crs_root = Path(tmp) / "crs"
            clone(args.ref, crs_root)
        files = render(crs_root, args.ref, extract_rules(crs_root))

    if args.check:
        stale = [
            name for name, content in files.items()
            if not (args.out / name).is_file()
            or (args.out / name).read_text(encoding="utf-8") != content
        ]
        if stale:
            sys.exit(f"stale: {', '.join(stale)} in {args.out}; rerun {sys.argv[0]} without --check")
        print(f"{args.out}: up to date")
        return

    args.out.mkdir(parents=True, exist_ok=True)
    for name, content in files.items():
        (args.out / name).write_text(content, encoding="utf-8")
    counts = json.loads(files["source.json"])["counts"]
    print(f"{args.out}: {counts['records']} records, {counts['unique_patterns']} unique patterns")


if __name__ == "__main__":
    main()

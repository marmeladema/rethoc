"""PCRE patterns of IDS rules (Suricata, Snort 3) for the regex corpora.

Shared by `extract_et_corpus.py` and `extract_snort_corpus.py`: parsing the
`pcre` keyword of a rule, translating its pattern from PCRE2 without UTF
mode, as both engines run it, to the regex-syntax dialect (`translate`),
grouping the keywords into corpus records and writing or checking the
corpus files.  Standard library only, Python 3.11+.
"""

import hashlib
import json
import re
import sys
import urllib.request

# pcre modifiers that change the regex, in both engines.  The others name the
# buffer the pattern runs on (Suricata's U, H, P, ...) or how (R: relative to
# the previous content match, O: no match limit).
REGEX_MODIFIERS = "AEGimsx"


class ParseError(Exception):
    pass


class Unsupported(Exception):
    """A PCRE construct with no regex-syntax equivalent; `reason` names it."""

    def __init__(self, reason):
        super().__init__(reason)
        self.reason = reason


# ---------------------------------------------------------------------------
# PCRE to regex-syntax
# ---------------------------------------------------------------------------

HEX = "0123456789abcdefABCDEF"
OCT = "01234567"
# Suricata and Snort 3 use PCRE2 without UTF mode, with the default
# character tables and LF as newline: \v and \h are byte sets, \R a
# newline sequence.
VSPACE = r"\x0a-\x0d\x85"
HSPACE = r"\x09\x20\xa0"
# Escapes regex-syntax reads as PCRE does, outside and inside a class.
SAME_ESCAPES = set("dDsSwWtnrfa")
SAME_ESCAPES_OUTSIDE = set("bBAz")
# regex-syntax class set operators; doubled, PCRE reads them as two members.
SET_OPERATORS = "&-~"


def byte(value):
    return f"\\x{value:02x}"


def literal(c):
    """`c`, one byte as a latin-1 character, as a regex-syntax literal."""
    if ord(c) > 0x7F:
        return byte(ord(c))
    if c.isalnum() or c in " _\"'%,/:;=@!`":
        return c
    if c.isprintable():
        return "\\" + c
    return byte(ord(c))


class Translator:
    """Translate one PCRE pattern; see `translate`."""

    def __init__(self, pcre, modifiers):
        self.p = pcre
        self.i = 0
        self.out = []
        self.rewrites = set()
        self.extended = "x" in modifiers
        # A `$` outside a class while `m` may be off: PCRE also matches it
        # before a final newline, regex-syntax only at the end.
        self.multiline = "m" in modifiers
        self.dollar_end_only = "E" in modifiers
        self.end_anchor = False
        self.groups = count_groups(pcre)

    def fail(self, reason):
        raise Unsupported(reason)

    def peek(self, k=0):
        j = self.i + k
        return self.p[j] if j < len(self.p) else ""

    def run(self):
        while self.i < len(self.p):
            c = self.p[self.i]
            if c == "\\":
                self.escape_outside()
            elif c == "[":
                self.char_class()
            elif c == "(":
                self.group_open()
            elif c == "{":
                self.brace()
            elif c in "*+?":
                self.out.append(c)
                self.i += 1
                self.quantifier_suffix()
            elif c in "|)^$.":
                if c == "$" and not self.multiline and not self.dollar_end_only:
                    self.end_anchor = True
                self.out.append(c)
                self.i += 1
            elif c == "#" and self.extended:
                self.fail("extended_mode")
            else:
                self.out.append(byte(ord(c)) if ord(c) > 0x7F else c)
                self.i += 1
        return "".join(self.out)

    def quantifier_suffix(self):
        """After a quantifier: `?` (lazy) is the same, `+` (possessive) is not."""
        if self.peek() == "?":
            self.out.append("?")
            self.i += 1
        elif self.peek() == "+":
            self.fail("possessive_quantifier")

    def brace(self):
        """`{`: a quantifier as PCRE2 10.43 and later read it, else a literal."""
        m = re.compile(r"\{\s*(\d*)\s*(?:(,)\s*(\d*)\s*)?\}").match(self.p, self.i)
        if m and (m.group(1) or m.group(3)):
            low, comma, high = m.group(1), m.group(2), m.group(3)
            if not low:
                low = "0"
                self.rewrites.add("quantifier_without_minimum")
            text = "{" + low + ("," + high if comma else "") + "}"
            if text != m.group(0) and m.group(1):
                self.rewrites.add("quantifier_spaces")
            self.out.append(text)
            self.i = m.end()
            self.quantifier_suffix()
        else:
            self.rewrites.add("literal_brace")
            self.out.append("\\{")
            self.i += 1

    def group_open(self):
        p, i = self.p, self.i
        if p.startswith("(*", i):
            self.fail("backtracking_verb")
        if not p.startswith("(?", i):
            self.out.append("(")
            self.i += 1
            return
        rest = p[i + 2 :]
        if rest.startswith("#"):
            end = p.find(")", i)
            if end < 0:
                self.fail("invalid")
            self.rewrites.add("comment_group")
            self.i = end + 1
            return
        for prefix, reason in (
            ("=", "lookaround"),
            ("!", "lookaround"),
            ("<=", "lookaround"),
            ("<!", "lookaround"),
            (">", "atomic_group"),
            ("|", "branch_reset"),
            ("(", "conditional"),
            ("P=", "backreference"),
            ("P>", "recursion"),
            ("&", "recursion"),
            ("R", "recursion"),
        ):
            if rest.startswith(prefix):
                self.fail(reason)
        if re.match(r"[+-]?\d", rest):
            self.fail("recursion")
        m = re.match(r"(?:P?<([A-Za-z_]\w*)>|'([A-Za-z_]\w*)')", rest)
        if m:
            name = m.group(1) or m.group(2)
            if m.group(2):
                self.rewrites.add("quoted_group_name")
            self.out.append(f"(?P<{name}>" if m.group(2) else "(?" + m.group(0))
            self.i += 2 + m.end()
            return
        m = re.match(r"([A-Za-z^-]*)([:)])", rest)
        if not m:
            self.fail("invalid")
        flags, end = m.group(1), m.group(2)
        if flags.startswith("^") or set(flags) - set("imsxU-"):
            self.fail("inline_flag")
        if "x" in flags.split("-")[0]:
            self.extended = True
        if "m" in flags:
            self.multiline = True  # an approximation: scopes are not tracked
        self.out.append("(?" + flags + end)
        self.i += 2 + m.end()

    def escape_outside(self):
        p, i = self.p, self.i
        if i + 1 >= len(p):
            self.fail("invalid")
        c = p[i + 1]
        if c in SAME_ESCAPES or c in SAME_ESCAPES_OUTSIDE:
            self.out.append("\\" + c)
            self.i += 2
        elif c in "<>":
            # regex-syntax reads \< and \> as word boundaries; PCRE as < and >.
            self.rewrites.add("angle_bracket_escape")
            self.out.append(c)
            self.i += 2
        elif c in "vV":
            self.rewrites.add("vertical_space")
            self.out.append(("[" if c == "v" else "[^") + VSPACE + "]")
            self.i += 2
        elif c in "hH":
            self.rewrites.add("horizontal_space")
            self.out.append(("[" if c == "h" else "[^") + HSPACE + "]")
            self.i += 2
        elif c == "R":
            self.rewrites.add("newline_sequence")
            self.out.append(r"(?:\x0d\x0a|[" + VSPACE + "])")
            self.i += 2
        elif c == "N" and p[i + 2 : i + 3] != "{":
            self.rewrites.add("not_newline")
            self.out.append(r"[^\n]")
            self.i += 2
        elif c == "Q":
            self.quoted(in_class=False)
        elif c == "E":
            self.i += 2
        elif c in "123456789" and self.is_backreference(i + 1):
            self.fail("backreference")
        elif c in "gk":
            self.fail("backreference")
        elif c in "ZGKXCpPN":
            self.fail({"Z": "end_before_newline", "G": "match_start", "K": "match_reset",
                       "p": "unicode_property", "P": "unicode_property"}.get(c, "pcre_escape"))
        else:
            value = self.byte_escape(i)
            if value is not None:
                self.out.append(self.byte_text(i, value))
                self.i = value[1]
            elif c.isalnum():
                self.fail("pcre_escape")
            else:
                self.out.append(literal(c) if ord(c) > 0x7F else "\\" + c)
                self.i += 2

    def byte_text(self, i, value):
        """The regex-syntax text of the byte escape at `i`: kept when it is
        already `\\xHH`, else rewritten as one."""
        text = self.p[i : value[1]]
        if re.fullmatch(r"\\x[0-9a-fA-F]{2}", text):
            return text
        self.rewrites.add("byte_escape")
        return byte(value[0])

    def is_backreference(self, j):
        """`\\N...` at `j`: PCRE reads it as a backreference unless N >= 10
        and the pattern has fewer groups, then as octal."""
        digits = re.match(r"\d+", self.p[j:]).group(0)
        return int(digits) < 10 or int(digits) <= self.groups

    def byte_escape(self, i):
        """(byte, end) for a PCRE escape at `i` denoting one byte, else None."""
        p = self.p
        c = p[i + 1]
        if c == "x":
            if p.startswith("{", i + 2):
                end = p.find("}", i + 3)
                digits = p[i + 3 : end] if end > 0 else ""
                if not digits or set(digits) - set(HEX):
                    self.fail("invalid")
                if int(digits, 16) > 0xFF:
                    self.fail("invalid")
                return int(digits, 16), end + 1
            m = re.match(r"[0-9a-fA-F]{0,2}", p[i + 2 :])
            return int(m.group(0) or "0", 16), i + 2 + m.end()
        if c == "o" and p.startswith("{", i + 2):
            end = p.find("}", i + 3)
            digits = p[i + 3 : end] if end > 0 else ""
            if not digits or set(digits) - set(OCT) or int(digits, 8) > 0xFF:
                self.fail("invalid")
            return int(digits, 8), end + 1
        if c in OCT:
            m = re.match(r"[0-7]{1,3}", p[i + 1 :])
            value = int(m.group(0), 8)
            if value > 0xFF:
                self.fail("invalid")
            return value, i + 1 + m.end()
        if c == "e":
            return 0x1B, i + 2
        if c == "c":
            if i + 2 >= len(p) or not 0x20 <= ord(p[i + 2]) <= 0x7E:
                self.fail("invalid")
            return ord(p[i + 2].upper()) ^ 0x40, i + 3
        return None

    def quoted(self, in_class):
        """`\\Q...\\E`: every character literal."""
        end = self.p.find("\\E", self.i + 2)
        text = self.p[self.i + 2 :] if end < 0 else self.p[self.i + 2 : end]
        self.rewrites.add("quoted_literal")
        for c in text:
            self.out.append(class_literal(c) if in_class else literal(c))
        self.i = len(self.p) if end < 0 else end + 2

    def char_class(self):
        """A bracketed class.  Members are collected as (kind, text) where
        kind is "lit" for a single literal character, then joined so that
        regex-syntax's nested classes and set operators cannot appear."""
        p = self.p
        self.i += 1
        members = []
        head = "["
        if self.peek() == "^":
            head += "^"
            self.i += 1
        if self.peek() == "]":
            members.append(("lit", "]"))
            self.i += 1
        while True:
            if self.i >= len(p):
                self.fail("invalid")
            c = p[self.i]
            if c == "]":
                self.i += 1
                break
            if c == "[":
                m = re.compile(r"\[:\^?[a-z]+:\]").match(p, self.i)
                if m:
                    members.append(("posix", m.group(0)))
                    self.i = m.end()
                    continue
                self.rewrites.add("class_bracket")
                members.append(("lit", "["))
                self.i += 1
            elif c == "\\":
                members.append(self.escape_inside())
            elif (
                c == "-"
                and members
                and members[-1][0] in ("lit", "byte")
                and not (len(members) >= 2 and members[-2][0] == "range")
            ):
                # A `-` after a literal that does not end a range is a range.
                members.append(("range", "-"))
                self.i += 1
            else:
                if c.isspace() and self.extended:
                    self.fail("extended_mode")
                members.append(("lit", c))
                self.i += 1
        self.out.append(head + self.join_class(members, head == "[^") + "]")

    def escape_inside(self):
        p, i = self.p, self.i
        if i + 1 >= len(p):
            self.fail("invalid")
        c = p[i + 1]
        if c in SAME_ESCAPES:
            self.i += 2
            return ("set", "\\" + c)
        if c == "b":
            self.rewrites.add("class_backspace")
            self.i += 2
            return ("byte", byte(8))
        if c in "<>":
            self.rewrites.add("angle_bracket_escape")
            self.i += 2
            return ("lit", c)
        if c in "vVhH":
            self.rewrites.add("vertical_space" if c in "vV" else "horizontal_space")
            body = VSPACE if c in "vV" else HSPACE
            self.i += 2
            return ("set", body if c.islower() else "[^" + body + "]")
        if c == "Q":
            end = p.find("\\E", i + 2)
            text = p[i + 2 :] if end < 0 else p[i + 2 : end]
            self.rewrites.add("quoted_literal")
            self.i = len(p) if end < 0 else end + 2
            return ("set", "".join(class_literal(ch) for ch in text))
        if c == "E":
            self.i += 2
            return ("set", "")
        value = self.byte_escape(i)
        if value is not None:
            text = self.byte_text(i, value)
            self.i = value[1]
            return ("byte", text)
        if c.isalnum():
            # \N, \R, \B, \A, \z, \Z, \G, \p, ... are errors or not supported
            # in a class.
            self.fail("unicode_property" if c in "pP" else "pcre_escape")
        self.i += 2
        return ("lit", c)

    def join_class(self, members, negated):
        """Write class members so regex-syntax reads them as PCRE does.

        Literals are written bare where regex-syntax reads them as PCRE
        does.  `[` would open a nested class, a `^` first would negate, and
        two bare `&`, `-` or `~` in a row are a set operator (`[a&&b]`, an
        intersection; `[+--]`, a difference): the literal one is escaped.
        """
        out = []  # [text, kind]
        last = len(members) - 1
        for k, (kind, text) in enumerate(members):
            if kind == "range":
                nxt = members[k + 1] if k < last else None
                if nxt is None or nxt[0] not in ("lit", "byte"):
                    out.append([r"\-", "lit"])  # not a range after all: a member
                else:
                    out.append(["-", "range"])
            elif kind == "lit":
                if ord(text) > 0x7F or not text.isprintable():
                    out.append([byte(ord(text)), "byte"])
                elif text in "[]\\" or text == "^" and k == 0 and not negated or text == "-" and 0 < k < last:
                    out.append(["\\" + text, "lit"])
                else:
                    out.append([text, "lit"])
            else:
                out.append([text, kind])
        for k in range(len(out) - 1):
            a, b = out[k], out[k + 1]
            if a[0] == b[0] and a[0] in SET_OPERATORS:
                target = a if b[1] == "range" else b
                target[0] = "\\" + target[0]
                self.rewrites.add("class_set_operator")
        return "".join(text for text, _ in out)


def class_literal(c):
    """`c` as a member of a regex-syntax class."""
    if ord(c) > 0x7F or not c.isprintable():
        return byte(ord(c))
    if c in "[]\\^-&~":
        return "\\" + c
    return c


def count_groups(pcre):
    """The number of capture groups, for telling backreferences from octal."""
    n = 0
    i = 0
    in_class = False
    while i < len(pcre):
        c = pcre[i]
        if c == "\\":
            i += 2
            continue
        if in_class:
            in_class = c != "]"
        elif c == "[":
            in_class = True
            if pcre[i + 1 : i + 2] == "^":
                i += 1
            if pcre[i + 1 : i + 2] == "]":
                i += 1
        elif c == "(" and (pcre[i + 1 : i + 2] != "?" or re.match(r"\?(P?<\w|')", pcre[i + 1 :])):
            n += 1
        i += 1
    return n


def translate(pcre, modifiers):
    """Return (pattern, rewrites, end_anchor) for a rule's pcre and its regex modifiers.

    `pcre` is the text between the slashes, `modifiers` the subset of
    REGEX_MODIFIERS after them.  The pattern means to regex-syntax (bytes:
    `unicode(false)`, `utf8(false)`) what `pcre` means to PCRE2 without UTF
    mode, except that `$` does not match before a final newline (see the
    corpus READMEs); `end_anchor` tells whether the pattern has such a `$`.
    `rewrites` names what had to change.  Raises Unsupported.
    """
    t = Translator(pcre, modifiers)
    body = t.run()
    inline = "".join(f for f in "imsx" if f in modifiers) + ("U" if "G" in modifiers else "")
    pattern = (f"(?{inline})" if inline else "") + (
        rf"\A(?:{body})" if "A" in modifiers else body
    )
    return pattern, sorted(t.rewrites), t.end_anchor


SELF_TEST = [
    # (pcre, modifiers, expected pattern or Unsupported reason, rewrites)
    (r"\<a href\>", "", "<a href>", ["angle_bracket_escape"]),
    (r"[\x22\x27\<]hr[\>]", "", r"[\x22\x27<]hr[>]", ["angle_bracket_escape"]),
    (r"a\vb\h", "", r"a[\x0a-\x0d\x85]b[\x09\x20\xa0]", ["horizontal_space", "vertical_space"]),
    (r"[\v]", "", r"[\x0a-\x0d\x85]", ["vertical_space"]),
    (r"[+--]", "", r"[+-\-]", ["class_set_operator"]),
    (r"[--/]", "", r"[\--/]", ["class_set_operator"]),
    (r"[a&&b~~c]", "", r"[a&\&b~\~c]", ["class_set_operator"]),
    (r"[a-z-]x[-a][a-c-e]", "", r"[a-z-]x[-a][a-c\-e]", []),
    (r"[\^a][^^]", "", r"[\^a][^^]", []),
    (r"[[]x[]a]", "", r"[\[]x[\]a]", ["class_bracket"]),
    (r"[[:alpha:]_]", "", r"[[:alpha:]_]", []),
    (r"[\b]", "", r"[\x08]", ["class_backspace"]),
    (r"a{,4096}b{2, 5}c{", "", r"a{0,4096}b{2,5}c\{", ["literal_brace", "quantifier_spaces", "quantifier_without_minimum"]),
    (r"x{1}{2}", "", r"x{1}{2}", []),
    (r"\x{e2}\xA\x\x0D", "", r"\xe2\x0a\x00\x0D", ["byte_escape"]),
    (r"\e\cA\0\012", "", r"\x1b\x01\x00\x0a", ["byte_escape"]),
    (r"\Qa.b\E+", "", r"a\.b+", ["quoted_literal"]),
    (r"(?#note)a", "", "a", ["comment_group"]),
    (r"(?'n'a)(?<m>b)(?P<o>c)", "", r"(?P<n>a)(?<m>b)(?P<o>c)", ["quoted_group_name"]),
    ("\xe9[\xe9]", "", r"\xe9[\xe9]", []),
    (r"\/\;\"", "i", r"(?i)\/\;\"", []),
    ("ab", "AGs", r"(?sU)\A(?:ab)", []),
    (r"a$", "", "a$", []),
    (r"a$", "E", "a$", []),
    (r"(?=a)", "", Unsupported("lookaround"), None),
    (r"(?<!a)", "", Unsupported("lookaround"), None),
    (r"(a)\1", "", Unsupported("backreference"), None),
    (r"(?P<a>x)(?P=a)", "", Unsupported("backreference"), None),
    (r"a++", "", Unsupported("possessive_quantifier"), None),
    (r"a{2}+", "", Unsupported("possessive_quantifier"), None),
    (r"a+?b", "", "a+?b", []),
    (r"(?>a)", "", Unsupported("atomic_group"), None),
    (r"a\Z", "", Unsupported("end_before_newline"), None),
    (r"[\w", "", Unsupported("invalid"), None),
]


def self_test():
    for pcre, modifiers, expected, rewrites in SELF_TEST:
        try:
            got = translate(pcre, modifiers)[:2]
        except Unsupported as err:
            got = ("unsupported", err.reason)
        want = (
            ("unsupported", expected.reason)
            if isinstance(expected, Unsupported)
            else (expected, rewrites)
        )
        if got != want:
            sys.exit(f"self-test: translate({pcre!r}, {modifiers!r}) = {got!r}, want {want!r}")


# ---------------------------------------------------------------------------
# Rules
# ---------------------------------------------------------------------------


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


def split_options(body):
    """Split a rule's option list at each `;` not escaped by a backslash,
    as Suricata and Snort do (quotes do not protect a `;`)."""
    options, buf, i = [], [], 0
    while i < len(body):
        c = body[i]
        if c == "\\" and i + 1 < len(body):
            buf.append(body[i : i + 2])
            i += 2
            continue
        if c == ";":
            options.append("".join(buf).strip())
            buf = []
        else:
            buf.append(c)
        i += 1
    if "".join(buf).strip():
        raise ParseError("option list does not end with ';'")
    return [o for o in options if o]


def parse_pcre(value):
    """(negated, pcre, flags) for the value of a `pcre` keyword."""
    negated = value.startswith("!")
    if negated:
        value = value[1:].lstrip()
    if len(value) < 2 or value[0] != '"' or value[-1] != '"':
        raise ParseError(f"pcre value is not quoted: {value[:60]!r}")
    value = value[1:-1]
    if value.startswith("!"):
        negated, value = True, value[1:]
    end = value.rfind("/")
    if not value.startswith("/") or end == 0:
        raise ParseError(f"pcre value is not /.../flags: {value[:60]!r}")
    flags = value[end + 1 :]
    if not re.fullmatch(r"[A-Za-z]*", flags):
        raise ParseError(f"pcre flags {flags!r}")
    return negated, value[1:end], flags


# ---------------------------------------------------------------------------
# Records and corpus files
# ---------------------------------------------------------------------------


def build_records(keywords):
    """Group the keywords by (pcre, regex modifiers), in first-use order."""
    records = {}
    for kw in keywords:
        pcre = kw.pop("_pcre")
        modifiers = "".join(f for f in REGEX_MODIFIERS if f in kw["flags"])
        key = (pcre, modifiers)
        if key not in records:
            try:
                pattern, rewrites, end_anchor = translate(pcre, modifiers)
                unsupported = None
            except Unsupported as err:
                pattern, rewrites, end_anchor, unsupported = None, [], False, err.reason
            records[key] = {
                "pattern": pattern,
                "unsupported": unsupported,
                "pcre": pcre,
                "modifiers": modifiers,
                "rewrites": rewrites,
                "end_anchor": end_anchor,
                "rules": [],
            }
        records[key]["rules"].append(kw)
    return list(records.values())


def tally(values):
    counts = {}
    for v in values:
        counts[v] = counts.get(v, 0) + 1
    return dict(sorted(counts.items(), key=lambda kv: (-kv[1], str(kv[0]))))


def counts(records):
    """The pattern counts of a corpus manifest, for any rule source."""
    rules = [r for rec in records for r in rec["rules"]]
    supported = [rec for rec in records if rec["pattern"] is not None]
    return {
        "pcre_keywords": len(rules),
        "enabled_keywords": sum(r["enabled"] for r in rules),
        "negated_keywords": sum(r["negated"] for r in rules),
        "records": len(records),
        "supported_records": len(supported),
        "unique_patterns": len({rec["pattern"] for rec in supported}),
        "unsupported": tally(rec["unsupported"] for rec in records if rec["unsupported"]),
        "rewrites": tally(rw for rec in records for rw in rec["rewrites"]),
        "end_anchor": sum(rec["end_anchor"] for rec in records),
        "modifiers": tally(f for rec in records for f in rec["modifiers"]),
        "flags_by_keyword": tally(f for r in rules for f in r["flags"]),
        "buffers_by_keyword": tally(r["buffer"] or "(none)" for r in rules),
        "by_file": {
            f: sum(r["file"] == f for r in rules) for f in sorted({r["file"] for r in rules})
        },
    }


def patterns_jsonl(records):
    return "".join(json.dumps(rec, ensure_ascii=False) + "\n" for rec in records)


def manifest_json(manifest):
    return json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"


def write_or_check(files, out, check, script):
    """Write {file name: content} to `out`, or with `check` fail if it differs."""
    if check:
        stale = [
            name for name, content in files.items()
            if not (out / name).is_file() or (out / name).read_text(encoding="utf-8") != content
        ]
        if stale:
            sys.exit(f"stale: {', '.join(stale)} in {out}; rerun {script} without --check")
        print(f"{out}: up to date")
        return
    out.mkdir(parents=True, exist_ok=True)
    for name, content in files.items():
        (out / name).write_text(content, encoding="utf-8")
    c = json.loads(files["source.json"])["counts"]
    print(
        f"{out}: {c['pcre_keywords']} pcre keywords, {c['records']} records, "
        f"{c['supported_records']} translated"
    )


# ---------------------------------------------------------------------------
# Pinned sources
# ---------------------------------------------------------------------------


def fetch(url):
    request = urllib.request.Request(url, headers={"User-Agent": "rethoc-corpus-extractor"})
    with urllib.request.urlopen(request, timeout=300) as response:
        return response.read()


def load_tarball(source, url, sha256):
    """The bytes of the pinned tarball, checked against `sha256`: read from
    `source` (--source) when given, else downloaded from `url`."""
    if source is not None:
        data, origin = source.read_bytes(), str(source)
    else:
        try:
            data, origin = fetch(url), url
        except OSError as err:
            sys.exit(f"cannot download {url} ({err}); pass --source with a local copy")
    got = hashlib.sha256(data).hexdigest()
    if got != sha256:
        hint = "" if source is not None else "; pass --source with a local copy"
        sys.exit(f"{origin}: sha256 {got}, want {sha256}: not the pinned tarball{hint}")
    return data

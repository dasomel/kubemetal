"""Secrets left in values that are not a plain word or a plainly quoted string (#406, D71): the
verifier's own copy of src-tauri/src/services/support_bundle/structured.rs, which states the rule.
Both run structured_cases.json. Stdlib only."""
import json
import re
import string

from userinfo_leaks import MASK

SPACE = " \t\n\r\x0c"  # Rust is_ascii_whitespace
STOPS = SPACE + ",;&|>)]}"
ALNUM = frozenset(string.ascii_letters + string.digits)
KEY = re.compile(r"[A-Za-z0-9_.\-]+")
BACKSLASHES = re.compile(r"\\*")
IDENT = re.compile(r"[A-Za-z0-9_.:]*")
PAIR = re.compile(r"[A-Za-z0-9_.\-]+[=:]")
# The writer's key list; test_key_terms_match_the_redactor keeps the two equal.
TERMS = ("password", "passwd", "secret", "apikey", "accesskey", "credential", "privatekey",
         "clientkeydata", "clientcertificatedata", "certificateauthoritydata", "authorization",
         "cookie", "passphrase", "dockerconfigjson", "signingkey", "encryptionkey")
EXACT = ("pwd", "pass", "auth", "session", "xamzsignature")
NOT_KEYS = ("monkey", "keyboardkey", "hotkey", "sortkey", "primarykey")
# What a value can show without showing anything of a secret.
PUNCTUATION = frozenset(SPACE + "\"'\\,;:()[]{}<>=&")


def sensitive_key(key):
    normalized = "".join(c for c in key if c in ALNUM).lower()
    lower = key.lower()
    token = any(
        end == len(key) or key[end] not in ALNUM or key[end] in string.ascii_uppercase
        for end in (m.end() for m in re.finditer("token", lower)))
    return (any(term in normalized for term in TERMS) or token or normalized in EXACT
            or normalized.endswith("pass")
            or (normalized.endswith("key") and normalized not in NOT_KEYS))


def _run(line, at):
    return BACKSLASHES.match(line, at).end() - at


def _quote_at(line, at):
    """(quote, backslashes before it, length) of the quote written at `at`, or None."""
    run = _run(line, at)
    nxt = line[at + run:at + run + 1]
    if nxt in ('"', "'"):
        return nxt, run, run + 1
    if run % 2 == 1 and line.startswith("u0022", at + run):
        return '"', run, run + 5
    return None


def _closing(line, at, quote, run):
    while at < len(line):
        found = _quote_at(line, at)
        if found:
            other, escapes, length = found
            if other == quote and escapes % (2 * run + 2) == run:
                return at + escapes - run, at + length
            at += length
        else:
            at += max(_run(line, at), 1)
    return None


def _balanced(line, at):
    depth = 0
    while at < len(line):
        found = _quote_at(line, at)
        if found:
            quote, run, length = found
            closed = _closing(line, at + length, quote, run)
            if closed is None:
                return None
            at = closed[1]
            continue
        if line[at] in "([{":
            depth += 1
        elif line[at] in ")]}":
            depth -= 1
            if depth == 0:
                return at
        at += max(_run(line, at), 1)
    return None


def _skip_space(line, at):
    while at < len(line) and line[at] in SPACE:
        at += 1
    return at


def _opener(line, at):
    end = IDENT.match(line, at + (line[at] == "&")).end()
    nxt = _skip_space(line, end)
    if line[nxt:nxt + 1] == "{":
        return nxt
    return end if line[end:end + 1] in ("(", "[") else None


def _stops(c):
    return c in STOPS


def _attached(line, at, quote, run):
    """Where a value ends that goes on after its closing quote, as shell words are joined."""
    while at < len(line):
        found = _quote_at(line, at)
        if not found:
            if _stops(line[at]):
                break
            at += max(_run(line, at), 1)
            continue
        other, escapes, length = found
        if escapes > run:
            at += length
            continue
        after = line[at + length:at + length + 1]
        if escapes < run or (other != quote and (not after or _stops(after))):
            break
        closed = _closing(line, at + length, other, escapes)
        at = closed[1] if closed else len(line)
    return at


def _plain(line, start):
    at = start
    while at < len(line) and line[at] not in SPACE:
        if line[at] in ",;&" and PAIR.match(line, at + 1):
            break
        found = _quote_at(line, at)
        if found:
            after = line[at + found[2]:at + found[2] + 1]
            if not after or _stops(after):
                break
            at += found[2]
            continue
        at += max(_run(line, at), 1)
    end = at
    while line[end - 1] in ",;&)]}" and not line.endswith(MASK, 0, end):
        end -= 1
    return at, end


def spans(line):
    """(start, end) of the value of every sensitive key that the line rule would hide."""
    containers = [(line.find(open_), line.rfind(close)) for open_, close in (("map[", "]"), ("{", "}"))]
    written = len(line.rstrip(SPACE))
    found = []
    resume = 0
    for match in KEY.finditer(line):
        start, at = match.span()
        if start < resume:
            # Inside what is already hidden: only a key that reaches past it is looked at.
            if at <= resume:
                continue
            start = resume
        if start > 0 and line[start - 1] == "\\" and line.startswith("u0022", start, at):
            start += 5
        if not sensitive_key(line[start:at]):
            continue
        quote = _quote_at(line, at)
        closed = at + quote[2] if quote else None
        colon = _skip_space(line, at if closed is None else closed)
        if line[colon:colon + 1] not in (":", "="):
            continue
        value = _skip_space(line, colon + 1)
        if line[value:max(value, written)] in ("", "|", ">"):
            continue
        if line.startswith(MASK, value):
            nxt, end = _plain(line, value + len(MASK))
            found.append((value, end))
            resume = max(at, nxt)
            continue
        opened = value
        while opened < value + 2 and line[opened:opened + 1] and line[opened] in string.ascii_letters:
            opened += 1
        quoted = _quote_at(line, opened)
        if quoted:
            mark, run, length = quoted
            token = line[opened:opened + length]
            if (closed is None and line.endswith(token, 0, start)
                    and not line.endswith("\\", 0, start - length)):
                continue
            closing = _closing(line, opened + length, mark, run)
            end, nxt = closing if closing else (len(line), len(line))
            begin = opened + length
            if closing:
                nxt = _attached(line, closing[1], mark, run)
                if nxt > closing[1]:
                    begin, end = opened, nxt
            # A shell ends '...' at the first ', backslash or not; this only ever hides further.
            if mark == "'" and run == 0:
                shell = line.find("'", opened + length) + 1
                if shell and line[shell:shell + 1] in ('"', "\\"):
                    further = _attached(line, shell, mark, run)
                    if further > nxt:
                        begin, end, nxt = opened, further, further
            span = (begin, end)
        elif (bracket := _opener(line, value)) is not None:
            close = _balanced(line, bracket)
            if close is None:
                span, nxt = (bracket + 1, len(line)), len(line)
            else:
                nxt, end = _plain(line, close)
                span = (bracket + 1, max(end, close))
        else:
            nxt, end = _plain(line, value)
            go = next((last for first, last in containers if 0 <= first < start), None)
            if go is not None and colon == at and value == colon + 1 and line[colon] == ":":
                end = nxt = max(go if go > value else len(line), end)
            span = (value, end)
        if span[1] > span[0]:
            found.append(span)
        resume = max(at, nxt)
    return found


def _leaks(line):
    return any(not PUNCTUATION.issuperset(line[start:end].replace(MASK, ""))
               for start, end in spans(line))


class Pairs(list):
    """An object as written: a repeated key hides none of its values."""


def _json_leaks(value):
    """Walked as redact_json walks it: what follows a sensitive name must be exactly the mask."""
    if isinstance(value, str):
        return _leaks(value)
    if isinstance(value, Pairs):
        return any(_leaks(key) or (item != MASK if sensitive_key(key) else _json_leaks(item))
                   for key, item in value)
    if not isinstance(value, list):
        return False
    mask_next = False
    for item in value:
        if mask_next:
            mask_next = False
            if item != MASK:
                return True
            continue
        if isinstance(item, str) and item.startswith("--"):
            key, equals, given = item[2:].partition("=")
            if sensitive_key(key):
                if equals and given != MASK:
                    return True
                mask_next = not equals
        if _json_leaks(item):
            return True
    return False


def leaking_lines(text):
    """Numbers of the lines that still hold such a secret. A JSON line is read value by value,
    as the writer redacts it."""
    for number, line in enumerate(text.split("\n"), 1):
        if line.lstrip().startswith(("{", "[")):
            try:
                if _json_leaks(json.loads(line, object_pairs_hook=Pairs)):
                    yield number
                continue
            except (ValueError, RecursionError):
                pass
        if _leaks(line):
            yield number

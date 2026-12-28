"""Passwords left inside addresses (#404, D72): the verifier's own copy of the rule in
src-tauri/src/services/support_bundle/userinfo.rs. Both run userinfo_cases.json. Stdlib only."""
import json
import re
import string
from bisect import bisect_left

MASK = "[REDACTED]"
SPACED_REACH = 128  # bytes, as in the writer
NOT_SPACE = "\x1c\x1d\x1e\x1f"  # str.isspace() accepts these, Rust does not
SCHEME_CHARS = frozenset(string.ascii_letters + string.digits + "+.-")
DIGITS = re.compile(r"[0-9]*")
DIGEST = re.compile(r"sha(256|512):[0-9a-fA-F]{32}")
SCOPE = re.compile(r"[a-z0-9_\-]+")
IPV4_PART = re.compile(r"\+?[0-9]+")
TIME_CHARS = "0123456789TZ:.,+-"
TIME_WORD, HOST_NAME = 48, 260  # as in the writer
TIME = re.compile(r"(?:.{4}-.{2}-.{2}T)?[0-9]{1,2}:[0-9]{2}(?::[0-9]{2}(?:[.,][0-9]+)?)?"
                  r"(?:Z|[+-](?=[0-9:]{4})[0-9]+(?::[0-9]+)*)?")
SOURCES = ("js", "jsx", "mjs", "cjs", "ts", "tsx", "py", "rs", "go")
WORD_BREAKS = "\"'=([{,;<"


def _space(c):
    return c.isspace() and c not in NOT_SPACE


def _slashes(rest):
    if rest.startswith("//"):
        return 2
    return 4 if rest.startswith("\\/\\/") else None


def _scheme_start(line, colon):
    start = colon
    while start > 0 and line[start - 1] in SCHEME_CHARS:
        start -= 1
    return start if start < colon and line[start].isascii() and line[start].isalpha() else None


def _run(line, start, allowed):
    end = start
    while end < len(line) and (line[end].isalnum() or line[end] in allowed):
        end += 1
    return end


def _digits(line, start):
    return DIGITS.match(line, start).end() - start


def _name_at(line, pos):
    """Whether this "@" is part of a name that no address without a scheme ends at."""
    end = _run(line, pos + 1, ".-_")
    host = line[pos + 1:end]
    scope = (pos > 0 and (line[pos - 1] == "/" or _space(line[pos - 1]))
             and (line.startswith("/", end) or line.startswith("\\/", end))
             and host != "localhost" and SCOPE.fullmatch(host) is not None)
    host = host.rstrip(".")
    version = "." in host and len(host.split(".")) != 4 and all(c in "0123456789." for c in host)
    return bool(DIGEST.match(line, pos + 1)) or scope or version


def _host_port(line, start):
    end = _run(line, start, ".-_[]")
    if line[end:end + 1] != ":" or not _digits(line, end + 1):
        return end - start
    return end + 1 + _digits(line, end + 1) - start


def _ends_authority(c):
    return _space(c) or c in "/?#\"'"


def _authority(line, start):
    """("host", length) with nothing to hide, ("unsure", 0) for dotted.name:123, else
    ("userinfo", 0)."""
    # A comma separates only when no "@" is left before the address ends.
    mark = start  # the first "@" or end after the comma last looked at

    def next_at(i):
        nonlocal mark
        if mark < i:
            mark = i
            while mark < len(line) and line[mark] != "@" and not _ends_authority(line[mark]):
                mark += 1
        return line[mark:mark + 1] == "@"

    end = start
    while end < len(line):
        c = line[end]
        if (_ends_authority(c) or line.startswith("\\/", end)
                or (c == "," and not next_at(end + 1))):
            break
        end += 1
    text = line[start:end]
    if "@" in text:
        return "userinfo", 0
    host, colon, port = text.rpartition(":")
    if not colon or (host.startswith("[") and "]" not in host):
        return "host", _host_port(line, start)
    if not port or any(c not in "0123456789" for c in port):
        return "userinfo", 0
    parts = host.split(".")
    ipv4 = len(parts) == 4 and all(IPV4_PART.fullmatch(n) and int(n) < 256 for n in parts)
    if ipv4 or host == "localhost" or host.startswith("["):
        return "host", _host_port(line, start)
    return ("unsure" if "." in host else "userinfo"), 0


def _is_time(line, colon):
    start = colon
    while start > max(0, colon - TIME_WORD) and line[start - 1] in TIME_CHARS:
        start -= 1
    end = colon
    while end < min(len(line), colon + TIME_WORD) and line[end] in TIME_CHARS:
        end += 1
    if colon - start == TIME_WORD or end - colon == TIME_WORD:
        return False
    opens = start == 0 or _space(line[start - 1]) or line[start - 1] in "\"'=[("
    closes = end == len(line) or _space(line[end]) or line[end] in "\"'])"
    return opens and closes and TIME.fullmatch(line[start:end].rstrip(":,.")) is not None


def _is_position(name, line, start):
    file = name.rstrip("0123456789")
    if file.endswith(":"):
        name = file[:-1]
    digits = _digits(line, start)
    if not digits or not name.endswith(tuple("." + kind for kind in SOURCES)):
        return False
    end = start + digits
    if line[end:end + 1] == ":":
        end += 1 + _digits(line, end + 1)
    nxt = line[end:end + 1]
    return nxt in ("", ")", ":") or _space(nxt)


def _after_mask(line, colon):
    """The host:port that follows a mask the writer's rule left."""
    end = colon
    while end > max(0, colon - HOST_NAME) and line[end - 1].isascii() and (line[end - 1].isalnum() or line[end - 1] in ".-_[:]"):
        end -= 1
    digits = _digits(line, colon + 1)
    nxt = line[colon + 1 + digits:colon + 2 + digits]
    return (end > 0 and line[end - 1] == "@" and line.endswith(MASK, 0, end - 1)
            and digits > 0 and not (nxt.isalnum() or nxt == "@"))


def _is_json_key(line, colon):
    if not line.endswith('"', 0, colon) or line[colon + 1:colon + 2] != '"':
        return False
    opened = line.rfind('"', 0, colon - 1)
    return opened >= 0 and line[:opened].rstrip().endswith(("{", ","))


def spans(line):
    """(start, end) of every userinfo in the line."""
    positions = [m.start() for m in re.finditer("@", line)]
    if not positions:
        return []
    count = len(positions)
    named = [_name_at(line, p) for p in positions]
    next_plain = [None] * (count + 1)
    last_plain = [None] * (count + 1)
    for i in range(count - 1, -1, -1):
        next_plain[i] = next_plain[i + 1] if named[i] else i
    for i in range(count):
        last_plain[i + 1] = last_plain[i] if named[i] else i
    spaces = [i for i, c in enumerate(line) if _space(c)]

    def space_after(pos):
        i = bisect_left(spaces, pos)
        return spaces[i] if i < len(spaces) else len(line) + 1

    def reach_from(colon):
        """The index SPACED_REACH bytes of UTF-8 after the colon, as the writer counts."""
        far, used = colon, 0
        while far < len(line) and used < SPACED_REACH:
            used += len(line[far].encode("utf-8", "surrogatepass"))
            far += 1
        return far if used >= SPACED_REACH else len(line) + 1

    found = []
    name = resume = scanned = 0
    for match in re.finditer(":", line):
        i = match.start()
        for j in range(scanned, i):
            if _space(line[j]) or line[j] in WORD_BREAKS:
                name = j + 1
        scanned = i
        if i < resume:
            continue
        length = _slashes(line[i + 1:i + 5])
        if length is not None and _scheme_start(line, i) is not None:
            start, scheme = i + 1 + length, True
            kind, skip = _authority(line, start)
            if kind == "host":
                resume = start + skip
                continue
            bounded = kind == "unsure"
        else:
            nxt = line[i + 1:i + 2]
            word = line[min(name, i):i]
            if (nxt == "" or _space(nxt) or _is_json_key(line, i) or _is_time(line, i)
                    or _is_position(word, line, i + 1) or _after_mask(line, i)):
                continue
            start, scheme, bounded = min(max(name, resume), i), False, True
        low = bisect_left(positions, i + 2)
        first = (low if low < count else None) if scheme else next_plain[low]
        if first is None:
            continue
        reach = max(space_after(i + 1), reach_from(i))
        if bounded and positions[first] >= reach:
            continue
        until = bisect_left(positions, reach)
        within = (until - 1 if until else None) if scheme else last_plain[until]
        last = first
        while (last + 1 < count and (scheme or not named[last + 1])
               and space_after(positions[last]) > positions[last + 1]):
            last += 1
        end = positions[last if within is None else max(last, within)]
        if end <= start:
            continue
        found.append((start, end))
        resume = end
    return found


def mask(line):
    out, copied = [], 0
    for start, end in spans(line):
        out.append(line[copied:start] + MASK)
        copied = end
    return "".join(out) + line[copied:]


# One name, then only masks and what stands between them: another rule masked the same text.
MASKED = re.compile(r"""(?:[^\s:=\0]*[:=])?[\s\[\]"';,]*\0[\0\s\[\]"';,]*""")


def _leaks(line):
    return any(not MASKED.fullmatch(line[start:end].replace(MASK, "\0"))
               for start, end in spans(line))


def _strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)
    elif isinstance(value, dict):
        for key, item in value.items():
            yield key
            yield from _strings(item)


def leaking_lines(text):
    """Numbers of the lines that still hold a userinfo. A JSON line is read value by value, as
    the writer redacts it."""
    for number, line in enumerate(text.split("\n"), 1):
        if "@" not in line and "\\u0040" not in line:
            continue
        values = [line]
        if line.lstrip().startswith(("{", "[")):
            try:
                values = list(_strings(json.loads(line)))
            except (ValueError, RecursionError):
                pass
        if any(_leaks(value) for value in values):
            yield number

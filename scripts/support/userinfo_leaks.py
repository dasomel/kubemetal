"""Passwords left inside addresses (#404, D72): the verifier's own copy of the rule in
src-tauri/src/services/support_bundle/userinfo.rs. Both run userinfo_cases.json. Stdlib only."""
import json
import re
from bisect import bisect_left

MASK = "[REDACTED]"
SPACED_REACH = 128  # bytes, as in the writer
NOT_SPACE = "\x1c\x1d\x1e\x1f"  # str.isspace() accepts these, Rust does not
SCHEME = re.compile(r"[A-Za-z0-9+.\-]*\Z")
DIGITS = re.compile(r"[0-9]*")
DIGEST = re.compile(r"sha(256|512):([\[.]|[0-9a-fA-F]{32})")
FIELD_BORDER = re.compile(r'"(?=,"|:")')
WORD_BREAKS = "\"'=([{,;<"


def _space(c):
    return c.isspace() and c not in NOT_SPACE


def _slashes(rest):
    if rest.startswith("//"):
        return 2
    return 4 if rest.startswith("\\/\\/") else None


def _scheme_start(line, colon):
    low = max(0, colon - 64)
    start = low + SCHEME.search(line[low:colon]).start()
    return start if start < colon and line[start].isascii() and line[start].isalpha() else None


def _run(line, start, allowed):
    end = start
    while end < len(line) and (line[end].isalnum() or line[end] in allowed):
        end += 1
    return end


def _digits(line, start):
    return DIGITS.match(line, start).end() - start


def _at(line, pos):
    """(never an end of an address, reads as an e-mail address after a space)."""
    end = _run(line, pos + 1, ".-_")
    host = line[pos + 1:end].rstrip(".")
    port = line[end:end + 1] == ":" and _digits(line, end + 1) > 0
    path = line.startswith("/", end) or line.startswith("\\/", end)
    opens = pos == 0 or line[pos - 1] in "/\"'(= \t" or line[max(0, pos - 4):pos] == "npm:"
    scope = opens and path and host != "" and "." not in host and host != "localhost"
    version = "." in host and len(host.split(".")) != 4 and all(c in "0123456789." for c in host)
    never = bool(DIGEST.match(line, pos + 1)) or scope or version
    email = "." in host and any(c.isalpha() for c in host) and not port and not path
    return never, email


def _host_port(line, start):
    end = _run(line, start, ".-_[]")
    if line[end:end + 1] != ":" or not _digits(line, end + 1):
        return end - start
    return end + 1 + _digits(line, end + 1) - start


def _authority(line, start):
    """'host' (nothing to hide), 'unsure' (name:123) or 'userinfo'."""
    end = start
    while end < len(line) and not (_space(line[end]) or line[end] in "/\\?#\"',"):
        end += 1
    text = line[start:end]
    if "@" in text:
        return "userinfo"
    host, colon, port = text.rpartition(":")
    if not colon or "]" in port:
        return "host"
    if port and all(c in "0123456789" for c in port):
        return "host" if "." in host or host == "localhost" or host.startswith("[") else "unsure"
    return "userinfo"


POSIX_CLASS = re.compile(r"[a-z]+:\]")
POSIX_OPEN = re.compile(r"\[:[a-z]*\Z")


def _time_or_position(line, colon):
    before = 0
    while before < colon and line[colon - before - 1] in "0123456789":
        before += 1
    after = _digits(line, colon + 1)
    nxt = line[colon + 1 + after:colon + 2 + after]
    time = (1 <= before <= 2 and (colon == before or line[colon - before - 1] in "T \":+-")
            and after == 2 and (not (nxt.isascii() and nxt.isalnum()) or nxt == "Z"))
    position = after > 0 and (nxt in (")", "]")
                              or (nxt == ":" and _digits(line, colon + after + 2) > 0))
    return time or position


def _is_port(name, line, start):
    digits = _digits(line, start)
    nxt = line[start + digits:start + digits + 1]
    if "@" in name:
        return digits > 0 and nxt != "@"
    host = "." in name or name == "localhost" or (name != "" and all(c in "0123456789" for c in name))
    return digits > 0 and (nxt == "" or _space(nxt) or nxt == ",") and host


def spans(line):
    """(start, end) of every userinfo in the line."""
    positions = [m.start() for m in re.finditer("@", line)]
    if not positions:
        return []
    ats = [_at(line, p) for p in positions]
    count = len(ats)
    ends = [None] * (count + 1)
    next_end = [None] * (count + 1)
    next_any = [None] * (count + 1)
    for i, (never, email) in enumerate(ats):
        ends[i + 1] = ends[i] if never or email else i
    for i in range(count - 1, -1, -1):
        never, email = ats[i]
        next_any[i] = next_any[i + 1] if never else i
        next_end[i] = next_end[i + 1] if never or email else i
    spaces = [i for i, c in enumerate(line) if _space(c)]
    colons = [m.start() for m in re.finditer(":", line)]
    others = []
    for colon in colons:
        if _slashes(line[colon + 1:colon + 5]) is None:
            continue
        start = _scheme_start(line, colon)
        if start and (_space(line[start - 1]) or line[start - 1] in ",;|"):
            others.append(start)
    obj = line.find('{"')
    borders = [] if obj < 0 else [m.start() for m in FIELD_BORDER.finditer(line, obj)]

    def first_after(values, pos):
        i = bisect_left(values, pos)
        return values[i] if i < len(values) else len(line) + 1

    found = []
    name = resume = scanned = 0
    for i in colons:
        for j in range(scanned, i):
            if _space(line[j]) or line[j] in WORD_BREAKS:
                name = j + 1
        scanned = i
        if i < resume:
            continue
        length = _slashes(line[i + 1:i + 5])
        if length is not None and _scheme_start(line, i) is None:
            length = None
        if length is not None:
            start = i + 1 + length
            kind = _authority(line, start)
            if kind == "host":
                resume = start + _host_port(line, start)
                continue
            strict = kind == "userinfo"
        else:
            nxt = line[i + 1:i + 2]
            quoted_key = i > 0 and line[i - 1] in "\"'" and nxt in ('"', "'")
            word = line[min(name, i):i]
            posix_class = ((i > 0 and line[i - 1] == "[" and POSIX_CLASS.match(line, i + 1))
                           or (nxt == "]" and POSIX_OPEN.search(line[max(0, i - 16):i])))
            if (nxt == "" or _space(nxt) or quoted_key or posix_class or _time_or_position(line, i)
                    or _is_port(word, line, i + 1) or word in ("mailto", "sip", "xmpp")):
                continue
            start, strict = min(max(name, resume), i), False
        low = bisect_left(positions, i + 2)
        border = first_after(borders, i + 1)
        space = first_after(spaces, i + 1)
        reach = border
        if not strict:
            far, used = i, 0
            while far < len(line) and used <= SPACED_REACH:
                used += len(line[far].encode("utf-8", "surrogatepass"))
                far += 1
            reach = min(border, max(space, far - 1 if used > SPACED_REACH else len(line) + 1))
        first = next_any[low]
        if first is None or not (strict or not ats[first][1] or positions[first] < space):
            first = next_end[low]
        if first is None or positions[first] >= reach:
            continue
        limit = min(reach, first_after(others, positions[first]))
        until = bisect_left(positions, limit)
        last = first
        while (last + 1 < until and not ats[last + 1][0]
               and first_after(spaces, positions[last]) > positions[last + 1]):
            last += 1
        if ends[until] is not None:
            last = max(last, ends[until])
        at = positions[last]
        if at <= start:
            continue
        found.append((start, at))
        resume = at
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

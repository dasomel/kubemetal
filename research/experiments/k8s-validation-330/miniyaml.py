"""Parser for the block-style YAML subset that `kubectl kustomize` emits (stdlib only).

Anything outside that subset raises, so a case can never be half-read.
"""
import re


def scalar(text):
    text = text.strip()
    if text in ("null", "~", ""):
        return None
    if text in ("true", "false"):
        return text == "true"
    if text == "{}":
        return {}
    if text == "[]":
        return []
    if len(text) > 1 and text[0] == text[-1] and text[0] in "\"'":
        return text[1:-1]
    if re.fullmatch(r"-?\d+", text):
        return int(text)
    if text[0] in "{[&*>":
        raise ValueError(f"unsupported YAML: {text!r}")
    return text


KEY = re.compile(r"^([^\s\"'#-][^:]*|\"[^\"]*\"|'[^']*'):(?:\s+(.*))?$")


def _indent(line):
    return len(line) - len(line.lstrip(" "))


def _skip(lines, i):
    while i < len(lines) and (not lines[i].strip() or lines[i].lstrip().startswith("#")):
        i += 1
    return i


def _block(lines, i, indent):
    """Parse the mapping or list whose first line is lines[i] at column `indent`."""
    if lines[i].lstrip().startswith("- "):
        items = []
        while i < len(lines) and _indent(lines[i]) == indent and lines[i].lstrip().startswith("- "):
            rest = lines[i].lstrip()[2:]
            if KEY.match(rest):
                lines[i] = " " * (indent + 2) + rest
                value, i = _block(lines, i, indent + 2)
            elif rest.rstrip() in ("|", "|-"):
                value, i = _literal(lines, i + 1, indent, rest.rstrip())
            else:
                value, i = scalar(rest), i + 1
            items.append(value)
            i = _skip(lines, i)
        return items, i
    mapping = {}
    while i < len(lines) and _indent(lines[i]) == indent and not lines[i].lstrip().startswith("- "):
        match = KEY.match(lines[i].strip())
        if not match:
            raise ValueError(f"unsupported YAML line: {lines[i]!r}")
        key, rest = match.group(1).strip("\"'"), (match.group(2) or "").strip()
        if key in mapping:
            raise ValueError(f"duplicate key: {key}")
        if rest in ("|", "|-"):
            mapping[key], i = _literal(lines, i + 1, indent, rest)
        elif rest:
            mapping[key], i = scalar(rest), i + 1
        else:
            i = _skip(lines, i + 1)
            nested = i < len(lines) and (
                _indent(lines[i]) > indent
                or (_indent(lines[i]) == indent and lines[i].lstrip().startswith("- "))
            )
            mapping[key], i = _block(lines, i, _indent(lines[i])) if nested else (None, i)
        i = _skip(lines, i)
    return mapping, i


def _literal(lines, i, indent, style):
    body = []
    while i < len(lines) and (not lines[i].strip() or _indent(lines[i]) > indent):
        body.append(lines[i])
        i += 1
    width = min((_indent(x) for x in body if x.strip()), default=0)
    text = "\n".join(x[width:] for x in body).rstrip("\n")
    return text + ("\n" if style == "|" else ""), i


def load_all(text):
    """Return [(first_line, last_line, document)] with 1-based line numbers."""
    lines = text.split("\n")
    bounds = [-1] + [n for n, x in enumerate(lines) if x.rstrip() == "---"] + [len(lines)]
    result = []
    for start, end in zip(bounds, bounds[1:]):
        chunk = lines[start + 1 : end]
        first = _skip(chunk, 0)
        if first == len(chunk):
            continue
        document, stop = _block(chunk, first, _indent(chunk[first]))
        if _skip(chunk, stop) != len(chunk):
            raise ValueError(f"unparsed YAML at line {start + 2 + stop}")
        result.append((start + 2, end, document))
    return result

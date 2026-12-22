"""The part of YAML that Kubernetes manifests use, stdlib only (D67).

Anything outside it (anchors, aliases, tags, multi-line plain or quoted scalars, multi-line
flow collections, document end markers, block indentation indicators, duplicate keys) raises
YamlError, so a manifest is never half-read. Scalars are read as `kubectl` reads them (YAML
1.1 booleans, 0755 octal) or refused where YAML versions disagree.
"""
import json
import re

_BOOLS = {word: value for value, words in ((True, "true yes on y"), (False, "false no off n"))
          for base in words.split() for word in (base, base.title(), base.upper())}
_NULLS = {"", "~", "null", "Null", "NULL"}
_KEY = re.compile(r"""^("(?:[^"\\]|\\.)*"|'(?:[^']|'')*'|[^\s"'\[\]{}#&*!|>%@`-][^#]*?|-[^\s#][^#]*?)"""
                  r":(?:\s+(.*))?$")
# Numbers to some parser: exponents, leading zeros, 0o/0b, digit separators, signs, inf, nan.
_AMBIGUOUS = re.compile(r"[-+]?(0[box][0-9a-fA-F_]+|(\d[\d_]*(\.[\d_]*)?|\.\d+)([eE][-+]?\d+)?"
                        r"|\.(inf|Inf|INF)|\.(nan|NaN|NAN))")
_BLOCK = re.compile(r"^([|>])([+-]?)\s*(?:#.*)?$")


class YamlError(ValueError):
  pass


def _indent(line):
  return len(line) - len(line.lstrip(" "))


def _is_item(text):
  return text == "-" or text.startswith("- ")


def _strip_comment(text):
  if not text.lstrip().startswith(('"', "'", "[", "{")):
    # Quotes inside a plain scalar do not protect a " #".
    return re.split(r"(?:^|[ \t])#", text, maxsplit=1)[0].rstrip()
  quote = None
  i = 0
  while i < len(text):
    char = text[i]
    if quote:
      if char == "\\" and quote == '"':
        i += 1
      elif char == quote:
        quote = None
    elif char in "\"'" and (i == 0 or text[i - 1] in " [{,:"):
      quote = char
    elif char == "#" and (i == 0 or text[i - 1] in " \t"):
      return text[:i].rstrip()
    i += 1
  return text.rstrip()


def _plain(text):
  if text in _NULLS:
    return None
  if text in _BOOLS:
    return _BOOLS[text]
  if re.fullmatch(r"-?(0|[1-9]\d*)", text):
    return int(text)
  if re.fullmatch(r"0[0-7]+", text):
    return int(text, 8)
  if re.fullmatch(r"0x[0-9a-fA-F]+", text):
    return int(text, 16)
  if re.fullmatch(r"-?(\d+\.\d+|\.\d+)", text):
    return float(text)
  if _AMBIGUOUS.fullmatch(text):
    raise YamlError(f"ambiguous number, quote it or write it in decimal: {text}")
  return text


def _key(word):
  """An unquoted key that is not read as a string (on:, null:, 08:) would be renamed."""
  if not isinstance(_plain(word), (str, int)) or isinstance(_plain(word), bool):
    raise YamlError(f"ambiguous key, quote it: {word}")
  return word


def _quoted(text, i):
  """Return (value, end) of the quoted scalar starting at text[i]."""
  pattern = r'"(?:[^"\\]|\\.)*"' if text[i] == '"' else r"'(?:[^']|'')*'"
  match = re.compile(pattern).match(text, i)
  if not match:
    raise YamlError(f"unterminated quoted scalar: {text!r}")
  if text[i] == "'":
    return match[0][1:-1].replace("''", "'"), match.end()
  try:
    return json.loads(match[0]), match.end()
  except ValueError:
    raise YamlError(f"unsupported escape: {match[0]}") from None


def _flow(text, i, stop):
  """Return (value, end) of the node at text[i] inside a flow collection or a whole line."""
  while i < len(text) and text[i] == " ":
    i += 1
  if i >= len(text):
    raise YamlError(f"unterminated flow collection: {text!r}")
  char = text[i]
  if char in "\"'":
    return _quoted(text, i)
  if char in "[{":
    close = "]" if char == "[" else "}"
    result = [] if char == "[" else {}
    i += 1
    while True:
      while i < len(text) and text[i] == " ":
        i += 1
      if i < len(text) and text[i] == close:
        return result, i + 1
      start = i
      value, i = _flow(text, i, ",]}" if char == "[" else ",}:")
      if char == "{" and text[start] not in "\"'[{":
        value = _key(text[start:i].strip())
      if char == "[":
        result.append(value)
      else:
        item = None
        if i < len(text) and text[i] == ":":
          item, i = _flow(text, i + 1, ",}")
        if value in result:
          raise YamlError(f"duplicate key: {value}")
        result[str(value)] = item
      while i < len(text) and text[i] == " ":
        i += 1
      if i < len(text) and text[i] == ",":
        i += 1
      elif i >= len(text) or text[i] != close:
        raise YamlError(f"unterminated flow collection: {text!r}")
  # In a flow key "a:b" is one scalar: only ": " or a trailing ":" separates.
  separator = re.compile(r":(?=[\s,}\]]|$)|[,}]" if ":" in stop else f"[{re.escape(stop)}]")
  found = separator.search(text, i) if stop else None
  end = found.start() if found else len(text)
  word = text[i:end].strip()
  if not word or word[0] in "&*!|>%@`" or word.startswith("? "):
    raise YamlError(f"unsupported YAML: {text!r}")
  return _plain(word), end


def _scalar(text):
  text = _strip_comment(text).strip()
  if not text:
    return None
  if text[0] in "\"'[{":
    value, end = _flow(text, 0, "")
    if text[end:].strip():
      raise YamlError(f"text after value: {text!r}")
    return value
  if text[0] in "&*!|>%@`" or text.startswith("? ") or ": " in text or text.endswith(":"):
    raise YamlError(f"unsupported YAML: {text!r}")
  return _plain(text)


class _Document:
  def __init__(self, lines):
    self.lines = lines
    self.at = 0

  def peek(self):
    """Indent and content of the next line that is not blank or a comment, else None."""
    while self.at < len(self.lines):
      line = self.lines[self.at]
      content = line.strip()
      if content and not content.startswith("#"):
        if line.lstrip(" ").startswith("\t"):
          raise YamlError(f"tab indentation: {line!r}")
        return _indent(line), content
      self.at += 1
    return None

  def node(self, parent):
    """Parse the value that follows a key or a dash at column `parent`."""
    head = self.peek()
    if head and (head[0] > parent):
      return self.block(head[0])
    return None

  def block(self, indent):
    _, content = self.peek()
    if _is_item(content):
      return self.sequence(indent)
    if _KEY.match(content):
      return self.mapping(indent)
    self.at += 1
    return _scalar(content)

  def sequence(self, indent):
    items = []
    while (head := self.peek()) and head[0] == indent and _is_item(head[1]):
      rest = head[1][1:].lstrip(" ")
      column = indent + len(head[1]) - len(rest)
      if not rest or rest.startswith("#"):
        self.at += 1
        items.append(self.node(indent))
      elif _BLOCK.match(rest):
        self.at += 1
        items.append(self.literal(indent, rest))
      elif _is_item(rest) or _KEY.match(rest):
        self.lines[self.at] = " " * column + rest
        items.append(self.block(column))
      else:
        self.at += 1
        items.append(_scalar(rest))
    return items

  def mapping(self, indent):
    result = {}
    while (head := self.peek()) and head[0] == indent and not _is_item(head[1]):
      match = _KEY.match(head[1])
      if not match:
        raise YamlError(f"unsupported YAML line: {head[1]!r}")
      key, rest = match[1], (match[2] or "").strip()
      key = _quoted(key, 0)[0] if key[0] in "\"'" else _key(key)
      if key == "<<" or key.startswith("? "):
        raise YamlError(f"unsupported YAML key: {key}")
      if key in result:
        raise YamlError(f"duplicate key: {key}")
      self.at += 1
      if _BLOCK.match(rest):
        result[key] = self.literal(indent, rest)
      elif rest and not rest.startswith("#"):
        result[key] = _scalar(rest)
      else:
        after = self.peek()
        same = after and after[0] == indent and _is_item(after[1])
        result[key] = self.sequence(indent) if same else self.node(indent)
    return result

  def literal(self, parent, header):
    style, chomp = _BLOCK.match(header).groups()
    body = []
    while self.at < len(self.lines):
      line = self.lines[self.at]
      if line.strip() and _indent(line) <= parent:
        break
      body.append(line)
      self.at += 1
    width = next((_indent(line) for line in body if line.strip()), 0)
    if any(line.strip() and _indent(line) < width for line in body):
      raise YamlError("bad indentation in block scalar")
    text = "\n".join(line[width:] for line in body)
    stripped = text.rstrip("\n")
    if style == ">" and re.search(r"(?m)^([ \t]|$)", stripped):
      raise YamlError("folded block with blank or more-indented lines; use a literal block")
    if style == ">":
      stripped = re.sub(r"(?<=[^\n])\n(?=[^\n \t])", " ", stripped)
    if chomp == "-" or not stripped:
      return stripped
    if chomp == "+":
      return stripped + text[len(text.rstrip("\n")):] + "\n"
    return stripped + "\n"


def load_all(text):
  """Return the documents of a YAML stream, skipping empty ones."""
  chunks = [[]]
  for line in text.lstrip("\ufeff").splitlines():
    if re.match(r"^---(\s+#.*)?\s*$", line):
      chunks.append([])
    elif re.match(r"^(---|\.\.\.|%)", line):
      raise YamlError(f"unsupported document marker: {line!r}")
    else:
      chunks[-1].append(line)
  documents = []
  for lines in chunks:
    document = _Document(lines)
    head = document.peek()
    if head is None:
      continue
    value = document.block(head[0])
    if (left := document.peek()) is not None:
      raise YamlError(f"unparsed YAML: {left[1]!r}")
    documents.append(value)
  return documents

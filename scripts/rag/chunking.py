"""Opt-in heading-aware Markdown chunker (issue #38). Stdlib only, deterministic.

The default fixed-size `chunk_text` in rag_host.py is untouched; this module is only
used when `--chunking heading` is requested.

Decisions
- D-H1: only ATX headings (`#`..`######`, up to 3 leading spaces) start a section.
  Setext headings (`Title` + `===`/`---`) are NOT recognised: the `---` underline is
  indistinguishable from a horizontal rule or a table delimiter without lookahead
  heuristics, and a wrong guess silently mis-splits. Setext titles stay body text.
- D-H2: fenced code blocks are atomic. A single one larger than the size budget is
  emitted whole (over budget) rather than split; embedding models truncate, a half code
  block is worse than an oversized chunk. Every other oversized section is split to the
  same max size as the fixed chunker.
- D-H2a (amends D-H2 for tables): an over-budget pipe table is split between rows, and
  each piece repeats the table's header + delimiter rows so it is still a readable table.
  A whole-table chunk could be ~100k chars (the docs/03 decision registry), which BM25's
  length normalisation buries and every embedding window truncates. A single row that
  alone exceeds the budget is split like a plain paragraph; the header is not repeated
  there, but each continuation piece is prefixed with the row's first cell (`| D26 |`,
  up to 40 chars) so it still names its row. If no row fits, the header is emitted once
  as its own piece rather than dropped. A header longer than half the budget is not
  repeated (it stays a plain first row). A table that fits the budget is kept whole.
- D-H3: the heading path is stored in the chunk text as a `[A > B]` first line (not a
  new field), so the LanceDB / FTS5 schema is unchanged and the path is searchable.
  The prefix counts against `chunk_size`.
- D-H4: a section shorter than `chunk_size // 4` is merged with the following
  section(s) while the result still fits; the later heading line is kept inline.
"""

import re

_HEADING = re.compile(r"^ {0,3}(#{1,6})(?:[ \t]+(.*?))?[ \t]*$")
_CLOSING_HASHES = re.compile(r"[ \t]+#+$")
_FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})")


def _parse_sections(text):
    """Return [(path_tuple, heading_line, blocks)]; blocks are atomic text units."""
    sections = []
    stack = []  # [(level, title)]
    path, heading_line, blocks = (), "", []
    para, table = [], []
    fence = None  # (char, length, lines) while inside a fenced block

    def flush_para():
        if para:
            blocks.append("\n".join(para))
            para.clear()

    def flush_table():
        if table:
            blocks.append("\n".join(table))
            table.clear()

    def close_section():
        flush_para()
        flush_table()
        sections.append((path, heading_line, list(blocks)))
        blocks.clear()

    for line in text.splitlines():
        if fence is not None:
            fence[2].append(line)
            m = _FENCE.match(line)
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= fence[1] \
                    and not line.strip()[len(m.group(1)):].strip():
                blocks.append("\n".join(fence[2]))
                fence = None
            continue
        m = _FENCE.match(line)
        if m:
            flush_para()
            flush_table()
            fence = (m.group(1)[0], len(m.group(1)), [line])
            continue
        m = _HEADING.match(line)
        if m:
            close_section()
            level = len(m.group(1))
            title = _CLOSING_HASHES.sub("", (m.group(2) or "").strip()).strip()
            while stack and stack[-1][0] >= level:
                stack.pop()
            if title:
                stack.append((level, title))
            path = tuple(t for _, t in stack)
            heading_line = line.strip()
            continue
        if line.lstrip().startswith("|"):
            flush_para()
            table.append(line)
        elif not line.strip():
            flush_para()
            flush_table()
        else:
            flush_table()
            para.append(line)
    if fence is not None:  # unterminated fence: keep it as one block to the end
        blocks.append("\n".join(fence[2]))
    close_section()
    return sections


def _prefix(path, chunk_size):
    if not path:
        return ""
    label = " > ".join(path)
    limit = max(chunk_size // 4, 8)
    if len(label) > limit:
        label = "…" + label[-(limit - 1):]
    return f"[{label}]\n"


def _split_plain(block, budget, overlap, *, strip=True):
    """Split an oversized plain paragraph with the fixed chunker's windowing."""
    pieces, start = [], 0
    step = max(budget - min(overlap, budget // 2), 1)
    while start < len(block):
        piece = block[start:start + budget]
        if strip:
            piece = piece.strip()
        if piece:
            pieces.append(piece)
        if start + budget >= len(block):
            break
        start += step
    return pieces


def _is_fence(block):
    return _FENCE.match(block.split("\n", 1)[0]) is not None


def _is_table(block):
    return block.lstrip().startswith("|")


def _is_delimiter_row(line):
    cells = set(line.strip())
    return "-" in cells and cells <= set("|:- \t")


_ROW_LABEL = re.compile(r"^\s*\|[^|\n]{1,40}\|")


def _split_long_row(row, budget, overlap):
    """Split one over-budget row like plain text; later pieces keep the row's first cell.

    Without it, the second piece of the `| D26 | ... |` registry row would no longer
    say which decision it belongs to.
    """
    m = _ROW_LABEL.match(row)
    label = m.group(0).strip() if m else ""
    if not label or len(label) + 1 > budget // 4:
        return _split_plain(row, budget, overlap)
    first = _split_plain(row, budget, overlap)[0]
    # Continue where the plain splitter's second window would start (keeps the overlap);
    # labelled pieces get a budget reduced by the label so none exceeds the cap.
    step = max(budget - min(overlap, budget // 2), 1)
    rest = row[step:]
    tail = _split_plain(rest, budget - len(label) - 1, overlap) if rest.strip() else []
    return [first] + [f"{label} {piece}" for piece in tail]


def _split_table(block, budget, overlap):
    """D-H2a: split an over-budget pipe table between rows, repeating its header."""
    lines = block.split("\n")
    if len(lines) >= 2 and _is_delimiter_row(lines[1]):
        header, rows = "\n".join(lines[:2]), lines[2:]
    else:
        header, rows = "", lines
    # A header that leaves no room for rows is not repeated.
    if len(header) + 1 > budget // 2:
        header, rows = "", lines
    head = len(header) + 1 if header else 0
    pieces, current = [], []
    header_emitted = False

    def flush():
        nonlocal header_emitted
        if current:
            pieces.append("\n".join(([header] if header else []) + current))
            header_emitted = True
            current.clear()

    for row in rows:
        size = head + sum(len(r) + 1 for r in current) + len(row)
        if current and size > budget:
            flush()
        if head + len(row) > budget:
            flush()
            if header and not header_emitted:
                # Every row so far was over budget: the header would otherwise be lost.
                pieces.append(header)
                header_emitted = True
            pieces.extend(_split_long_row(row, budget, overlap))
            continue
        current.append(row)
    flush()
    return pieces


def _pack(blocks, budget, overlap):
    """Greedy-pack blocks into texts of at most `budget` chars (fences may exceed)."""
    out, current = [], ""
    for block in blocks:
        if len(block) <= budget or _is_fence(block):
            pieces = [block]
        elif _is_table(block):
            pieces = _split_table(block, budget, overlap)
        else:
            pieces = _split_plain(block, budget, overlap)
        for piece in pieces:
            if current and len(current) + 2 + len(piece) > budget:
                out.append(current)
                current = ""
            current = f"{current}\n\n{piece}" if current else piece
    if current:
        out.append(current)
    return out


def chunk_markdown_headings(text: str, chunk_size: int = 500, overlap: int = 50):
    """Heading-aware chunking; same signature and size cap as `chunk_text`."""
    min_size = chunk_size // 4
    result = []
    pending = None  # (path, body) tiny single-chunk section awaiting a merge

    def emit(path, body):
        body = body.strip()
        if body:
            result.append(_prefix(path, chunk_size) + body)

    for path, heading_line, blocks in _parse_sections(text):
        budget = max(chunk_size - len(_prefix(path, chunk_size)), 1)
        texts = _pack(blocks, budget, overlap)
        if not texts:
            continue  # empty section: its title still lives in descendants' paths
        first_path = path
        if pending is not None:
            p_path, p_body = pending
            merged = f"{p_body}\n\n{heading_line}\n{texts[0]}" if heading_line else f"{p_body}\n\n{texts[0]}"
            if len(merged) <= max(chunk_size - len(_prefix(p_path, chunk_size)), 1):
                texts[0] = merged
                # D-H5: only the merged chunk inherits the pending path; keeping
                # later chunks under their own section avoids false provenance.
                # Cost: one local path; remove when tiny-section merging is removed.
                first_path = p_path
                pending = None
            else:
                emit(p_path, p_body)
                pending = None
        if len(texts) == 1 and len(texts[0]) < min_size:
            pending = (first_path, texts[0])
            continue
        for index, body in enumerate(texts):
            emit(first_path if index == 0 else path, body)
    if pending is not None:
        emit(*pending)
    return result

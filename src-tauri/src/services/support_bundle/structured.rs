//! #406 (D71): values after a sensitive key that are not a plain word or a plainly quoted
//! string. It only adds ranges to the union the line rules mask, so it cannot reveal anything.
//! `scripts/support/structured_leaks.py` is the verifier's copy; both run
//! `scripts/support/structured_cases.json`.
//!
//! After `key` (its quote may be escaped any number of times, or written `\u0022`) and `:`/`=`:
//! - a quote at escape depth `n`, also behind up to two letters (`b'`, `rb"`), runs to the next quote at depth `n`,
//!   and on over what is glued to it (`'a'\''b'`, `"a"b`);
//! - `(`, `[`, `{`, also behind a name (`Some(`, `map[`, `&{`, `Creds {`), runs to the
//!   balanced closer, quotes skipped;
//! - anything else runs to the next space; a `, ; &` ends it only before another `name=` or
//!   `name:`, and a quote only before a space, a separator or a closer;
//! - `key:value` with no space inside `map[` or `{` (Go `%v`, `%+v`) runs to the last closer,
//!   because a space there may belong to the value.
//!
//! A value without its closer runs to the end of the line. Behind `[REDACTED]`, what is glued to
//! the mask is hidden.
//!
//! Limits: an unquoted value with a space outside Go containers keeps what follows the space
//! (prose cannot be told from it); one holding `,name=` or `,name:` keeps that tail; a value
//! split over lines, base64, and `key => value` or `("key", "value")` pairs are not read.

use super::redact::{sensitive_key, MASK};

/// The quote written at `at`: which one, how many backslashes escape it, and its length.
fn quote_at(bytes: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let run = backslashes(bytes, at);
    let rest = &bytes[at + run..];
    match rest.first() {
        Some(&quote @ (b'"' | b'\'')) => Some((quote, run, run + 1)),
        // An even run is a literal backslash before the text `u0022`.
        _ if run % 2 == 1 && rest.starts_with(b"u0022") => Some((b'"', run, run + 5)),
        _ => None,
    }
}

fn backslashes(bytes: &[u8], at: usize) -> usize {
    bytes[at..].iter().take_while(|&&b| b == b'\\').count()
}

/// Where the string opened by `quote` at depth `run` ends: the content end and the position
/// after the closing quote. A literal backslash in the content adds `2 * (run + 1)`.
fn closing(bytes: &[u8], mut at: usize, quote: u8, run: usize) -> Option<(usize, usize)> {
    while at < bytes.len() {
        match quote_at(bytes, at) {
            Some((found, escapes, len)) => {
                if found == quote && escapes % (2 * run + 2) == run {
                    return Some((at + escapes - run, at + len));
                }
                at += len;
            }
            None => at += backslashes(bytes, at).max(1),
        }
    }
    None
}

/// The closer of the bracket at `at`.
fn balanced(bytes: &[u8], mut at: usize) -> Option<usize> {
    let mut depth = 0usize;
    while at < bytes.len() {
        if let Some((quote, run, len)) = quote_at(bytes, at) {
            at = closing(bytes, at + len, quote, run)?.1;
            continue;
        }
        match bytes[at] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += backslashes(bytes, at).max(1);
    }
    None
}

/// The bracket that opens a structured value starting at `at`.
fn opener(bytes: &[u8], at: usize) -> Option<usize> {
    let mut end = at + usize::from(bytes[at] == b'&');
    while bytes
        .get(end)
        .is_some_and(|&b| b.is_ascii_alphanumeric() || b"_.:".contains(&b))
    {
        end += 1;
    }
    let next = skip_space(bytes, end);
    if bytes.get(next) == Some(&b'{') {
        return Some(next);
    }
    matches!(bytes.get(end), Some(b'(' | b'[')).then_some(end)
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// What ends a value that goes on with nothing in between: space, a separator or a closer.
fn stops(b: u8) -> bool {
    b.is_ascii_whitespace() || b",;&|>)]}".contains(&b)
}

/// Where a value ends that goes on after its closing quote, as shell words are joined
/// (`'a'\''b'`, `'a'"'"'b'`, `"a"b`): more quoted parts, escaped quotes and anything else glued.
fn attached(bytes: &[u8], mut at: usize, quote: u8, run: usize) -> usize {
    while at < bytes.len() {
        match quote_at(bytes, at) {
            Some((_, escapes, len)) if escapes > run => at += len,
            // A shallower quote, or another quote before a stop, closes what is around the value.
            Some((found, escapes, len))
                if escapes < run
                    || found != quote && bytes.get(at + len).is_none_or(|&b| stops(b)) =>
            {
                break;
            }
            Some((found, escapes, len)) => {
                at = closing(bytes, at + len, found, escapes).map_or(bytes.len(), |end| end.1);
            }
            None if stops(bytes[at]) => break,
            None => at += backslashes(bytes, at).max(1),
        }
    }
    at
}

/// `name=` or `name:` at `at`.
fn starts_pair(bytes: &[u8], at: usize) -> bool {
    let name = bytes[at..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        .count();
    name > 0 && matches!(bytes.get(at + name), Some(b'=' | b':'))
}

/// An unquoted value from `at`: where the scan stopped, and where the value ends once the
/// punctuation that trails it is left out.
fn plain(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut at = start;
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() {
        if b",;&".contains(&bytes[at]) && starts_pair(bytes, at + 1) {
            break;
        }
        if let Some((_, _, len)) = quote_at(bytes, at) {
            if bytes.get(at + len).is_none_or(|&b| stops(b)) {
                break;
            }
            at += len;
            continue;
        }
        at += backslashes(bytes, at).max(1);
    }
    let mut end = at;
    // The separator before a value is not in this set, so this stops inside the line.
    while b",;&)]}".contains(&bytes[end - 1]) && !bytes[..end].ends_with(MASK.as_bytes()) {
        end -= 1;
    }
    (at, end)
}

/// The byte ranges of `line` that hold the value of a sensitive key.
pub(super) fn spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let is_key = |b: &u8| b.is_ascii_alphanumeric() || b"_-.".contains(b);
    // The closer of a Go `map[...]` or `{...}` around a field, looked up once per line.
    let containers =
        [("map[", ']'), ("{", '}')].map(|(open, close)| (line.find(open), line.rfind(close)));
    let written = line
        .trim_end_matches(|c: char| c.is_ascii_whitespace())
        .len();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !is_key(&bytes[at]) {
            at += 1;
            continue;
        }
        let mut start = at;
        while bytes.get(at).is_some_and(is_key) {
            at += 1;
        }
        // `\u0022auth`: the letters of the escaped quote are not part of the name.
        if start > 0 && bytes[start - 1] == b'\\' && line[start..at].starts_with("u0022") {
            start += 5;
        }
        if !sensitive_key(&line[start..at]) {
            continue;
        }
        let closed = quote_at(bytes, at).map(|(_, _, len)| at + len);
        let mut value = skip_space(bytes, closed.unwrap_or(at));
        if !matches!(bytes.get(value), Some(b':' | b'=')) {
            continue;
        }
        let colon = value;
        value = skip_space(bytes, value + 1);
        let rest = &line[value..];
        // Nothing, or a YAML block marker.
        if matches!(&line[value..written.max(value)], "" | "|" | ">") {
            continue;
        }
        // Text already masked: only what is glued to the mask is left to hide.
        if rest.starts_with(MASK) {
            // With nothing glued on, this masks the mask.
            let (next, end) = plain(bytes, value + MASK.len());
            found.push((value, end));
            at = at.max(next);
            continue;
        }
        // `b'`, `rb"`, `f"`: up to two letters may stand before the quote.
        let open = value
            + bytes[value..]
                .iter()
                .take(2)
                .take_while(|b| b.is_ascii_alphabetic())
                .count();
        let (from, to, next) = if let Some((quote, run, len)) = quote_at(bytes, open) {
            // `-H "Authorization:" …`: the quote that opened the phrase closes it here.
            let before = &bytes[..start];
            let token = &bytes[open..open + len];
            if closed.is_none()
                && before.ends_with(token)
                && !before[..before.len() - len].ends_with(b"\\")
            {
                continue;
            }
            let (mut from, mut to, mut next) = match closing(bytes, open + len, quote, run) {
                // With more glued on, the opening quote is hidden too: none is left unpaired.
                Some((end, after)) => match attached(bytes, after, quote, run) {
                    next if next > after => (open, next, next),
                    next => (open + len, end, next),
                },
                None => (open + len, bytes.len(), bytes.len()),
            };
            // A shell ends `'…'` at the first `'`, backslash or not (`'a\'"'"'b'`). Python does
            // not (`b'a\'"b'`), so this reading only ever hides further.
            if quote == b'\'' && run == 0 {
                let shell = bytes[open + len..].iter().position(|&b| b == b'\'');
                let shell = shell.map(|found| open + len + found + 1);
                if let Some(after) = shell.filter(|&at| matches!(bytes.get(at), Some(b'"' | b'\\')))
                {
                    let further = attached(bytes, after, quote, run);
                    if further > next {
                        (from, to, next) = (open, further, further);
                    }
                }
            }
            (from, to, next)
        } else if let Some(open) = opener(bytes, value) {
            match balanced(bytes, open) {
                // What is glued behind the closer is part of the value too.
                Some(close) => {
                    let (next, end) = plain(bytes, close);
                    (open + 1, end.max(close), next)
                }
                None => (open + 1, bytes.len(), bytes.len()),
            }
        } else {
            let (next, end) = plain(bytes, value);
            let go = containers
                .iter()
                .find(|(open, _)| open.is_some_and(|open| open < start))
                .filter(|_| colon == at && value == colon + 1)
                .filter(|_| bytes[colon] == b':');
            match go {
                Some(&(_, close)) => {
                    let close = close.filter(|&close| close > value).unwrap_or(bytes.len());
                    let to = close.max(end);
                    (value, to, to)
                }
                None => (value, end, next),
            }
        };
        if to > from {
            found.push((from, to));
        }
        // Keys inside what is hidden need no look of their own, which keeps the cost linear.
        at = at.max(next);
    }
    found
}

//! #404 (D71): the one rule for passwords written inside addresses, used by the support bundle
//! and by error lines shown on screen. `scripts/support/verify_support_bundle.py` applies the
//! same rule to a finished bundle; both run `scripts/support/userinfo_cases.json`.
//!
//! An address starts at `scheme://` or, without a scheme, at `name:password`, and ends at an
//! `@`. A password may hold anything but a line break, so no space, quote or `/` ends it: all
//! from the start to the last `@` of the line is hidden. Where a readable line and a possible
//! password cannot be told apart, it is hidden.
//!
//! A scheme is read wherever it stands, also inside what an earlier `name:value` took. A run that
//! holds a letter but does not begin with one (`9http:`, `ESC[32mhttp:`) is a scheme or a user
//! name, so it is read as both.
//!
//! Every exception, and the password that makes it leak:
//! - (the bytes hidden are the union with every other rule's, all reading the line as written,
//!   so no rule takes a key or an `@` away from another);
//! - `scheme://host` without `@` or colon before `/ ? # "`, space or a separating comma:
//!   none, a password needs a colon.
//! - `scheme://` followed by an IPv4 address, `localhost` or `[IPv6]` and a numeric port: a
//!   password beginning with digits and `/ ? #`, space or quote, for a user with such a name.
//! - The same with a dotted name is not an exception: `http://first.last:12/x@h` is hidden.
//!   With a dotted name an `@` beyond a space is only followed [`SPACED_REACH`] bytes.
//! - Without a scheme only (none of these applies after `scheme://`):
//!   - `@sha256:`/`@sha512:` with 32 hex digits: a password ending before a host `sha256`;
//!   - `@scope/` after `/` or a space: a password ending in `/` or a space, before a
//!     lower-case host without a dot that is followed by a path;
//!   - `@1.2.3`: none, that is not a host (an IPv4 address has four parts);
//!   - `12:30`, `T12:30:01+09:00` as a whole word: the password `30` of a user `12`, followed
//!     by a space;
//!   - `name.js:12:5`: digits followed by `)` or a space, for a user named like a source file;
//!   - `name: value` (space after the colon): a password beginning with a space;
//!   - `{"key":"` or `,"key":"`: a password beginning with a quote, in exactly this shape;
//!   - `@` more than [`SPACED_REACH`] bytes from the colon and beyond a space: a longer
//!     password with a space in it.
//! - `[REDACTED]@host:port` is not a `name:value`: only text this rule already masked.
//! - a percent-encoded URL (`http%3A%2F%2Fu%3Apw%40host`, `http%3A//…`, encoded once or twice)
//!   is seen only with its encoded `:` and two slashes. Not seen: a userinfo encoded without a
//!   scheme; three or more encodings; a value whose `%40` is encoded further than the `:` and
//!   slashes allow for; one whose encoder left a space, `"`, `&`, `#` or `<` raw (that ends the
//!   value); base64 or any other encoding;
//! - not seen at all: `token@host` (no colon, no scheme); a raw line break in a password; the
//!   `\u002f` and `\u0040` escapes in a JSON fragment that is not a whole JSON line.
//!
//! Also passing an exception above: `alice://1#pw@h` (user `alice`, password `//1#pw`, reads as
//! a URL whose host is `1`), and `7:90 -pw@h` (a numeric user and a password beginning with two
//! digits, or two digits and `Z`, then a space, a quote, `]` or `)`: read as a time).

use super::redact::MASK;

/// Without a scheme, how far a password with a space in it is followed. A `name:value` early in
/// a long line must not hide everything up to some `@` far behind it.
const SPACED_REACH: usize = 128;
/// The longest clock time or host name looked at around a colon, so that no line costs more
/// than its length.
const TIME_WORD: usize = 48;
const HOST_NAME: usize = 260;

fn scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

/// Length of `//` or its JSON spelling `\/\/` at the start of `rest`.
fn slashes(rest: &[u8]) -> Option<usize> {
    if rest.starts_with(b"//") {
        Some(2)
    } else {
        rest.starts_with(br"\/\/").then_some(4)
    }
}

/// Whether the colon at `colon` follows a scheme name, and if so whether that begins with a
/// letter. A digit or a colour code (`ESC[32m`) may be glued in front, so one letter anywhere in
/// the run is enough; such a run may also be a user name.
fn after_scheme(bytes: &[u8], colon: usize) -> Option<bool> {
    let mut start = colon;
    while start > 0 && scheme_char(bytes[start - 1]) {
        start -= 1;
    }
    bytes[start..colon]
        .iter()
        .any(u8::is_ascii_alphabetic)
        .then(|| bytes[start].is_ascii_alphabetic())
}

/// Whether the `@` at `pos` is part of a name that no address without a scheme ends at.
fn is_name_at(line: &str, pos: usize) -> bool {
    let rest = &line[pos + 1..];
    let digest = ["sha256:", "sha512:"].iter().any(|prefix| {
        rest.strip_prefix(prefix)
            .is_some_and(|hex| hex.bytes().take_while(u8::is_ascii_hexdigit).count() >= 32)
    });
    let host_len = rest
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .unwrap_or(rest.len());
    let (host, after) = rest.split_at(host_len);
    // `@scope/name`, at the start of a path segment or a word.
    let scope = line[..pos]
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '/' | ' ' | '\t'))
        && (after.starts_with('/') || after.starts_with(r"\/"))
        && !host.is_empty()
        && host != "localhost"
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    // `@4.17.21`: a version, not a host.
    let host = host.trim_end_matches('.');
    let version = host.contains('.')
        && host.split('.').count() != 4
        && host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    digest || scope || version
}

/// Length of an encoded `://` at the start of `rest`: the colon encoded once or twice, each
/// slash raw (Python's `quote` leaves it) or encoded at either depth.
fn encoded_marker(rest: &str) -> Option<usize> {
    let one = |at: usize, forms: &[&str]| {
        let form = forms.iter().find(|form| rest[at..].starts_with(*form))?;
        Some(at + form.len())
    };
    let slashes = ["/", "%2f", "%252f"];
    one(one(one(0, &["%3a", "%253a"])?, &slashes)?, &slashes)
}

/// The userinfo of a percent-encoded URL (`http%3A%2F%2Fu%3Apw%40host`), as a query parameter
/// carries it: from the `//` to the last encoded `@` before the value ends. No common encoder
/// leaves what ends a value here raw; `encodeURIComponent` does leave `'`.
fn encoded_spans(line: &str, found: &mut Vec<(usize, usize)>) {
    if !line.contains("%40") && !line.contains("%2540") {
        return;
    }
    let lower = line.to_ascii_lowercase();
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '&' | '#' | '<');
    let mut from = 0;
    // One span per value: the first marker's covers those of any later one.
    for value in lower.split_inclusive(ends) {
        let start = value
            .match_indices('%')
            .find_map(|(at, _)| Some(at + encoded_marker(&value[at..])?));
        if let Some(start) = start {
            let rest = &value[start..];
            let at = rest.rfind("%40").max(rest.rfind("%2540"));
            if let Some(at) = at.filter(|&at| at > 0) {
                found.push((from + start, from + start + at));
            }
        }
        from += value.len();
    }
}

/// What follows `scheme://`.
enum Authority {
    /// A host, with or without a port: nothing to hide.
    Host(usize),
    /// `dotted.name:123`: a host and port, or a password that begins with digits.
    Unsure,
    Userinfo,
}

fn authority(rest: &str) -> Authority {
    let ends = |c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'');
    // A comma ends one address of a list, not a password: it separates only when no `@` is left
    // before the address ends (the `//` of a following address ends it).
    let mut end = rest.len();
    // The first `@` or end after the comma last looked at: one pass over the authority.
    let mut mark = None;
    for (i, c) in rest.char_indices() {
        let escaped_slash = c == '\\' && rest[i + 1..].starts_with('/');
        let mut separates = || {
            if mark.is_none_or(|(at, _)| at <= i) {
                mark = Some(rest[i + 1..].find(|c: char| c == '@' || ends(c)).map_or(
                    (rest.len(), false),
                    |found| {
                        let at = i + 1 + found;
                        (at, rest.as_bytes()[at] == b'@')
                    },
                ));
            }
            !mark.is_some_and(|(_, is_at)| is_at)
        };
        if ends(c) || escaped_slash || c == ',' && separates() {
            end = i;
            break;
        }
    }
    let text = &rest[..end];
    if text.contains('@') {
        return Authority::Userinfo;
    }
    let (host, port) = match text.rsplit_once(':') {
        // The colon of `[::1]` itself has the closing bracket after it.
        Some((host, port)) if !(host.starts_with('[') && !host.contains(']')) => (host, Some(port)),
        _ => (text, None),
    };
    let Some(port) = port else {
        return Authority::Host(host_port(rest));
    };
    // Only digits up to the end are a port. Nothing means `name:` before `/`, a password.
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Authority::Userinfo;
    }
    let ipv4 = host.split('.').count() == 4 && host.split('.').all(|n| n.parse::<u8>().is_ok());
    if ipv4 || host == "localhost" || host.starts_with('[') {
        Authority::Host(host_port(rest))
    } else if host.contains('.') {
        Authority::Unsure
    } else {
        Authority::Userinfo
    }
}

/// Length of the `host:port` that `rest` begins with.
fn host_port(rest: &str) -> usize {
    let host = rest
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']')))
        .unwrap_or(rest.len());
    let Some(port) = rest[host..].strip_prefix(':') else {
        return host;
    };
    match port.bytes().take_while(u8::is_ascii_digit).count() {
        0 => host,
        digits => host + 1 + digits,
    }
}

/// The colon at `colon` belongs to a clock time written as a word of its own.
fn is_time(line: &str, colon: usize) -> bool {
    let bytes = line.as_bytes();
    let part = |b: &u8| b.is_ascii_digit() || b"TZ:.,+-".contains(b);
    let back = bytes[..colon].iter().rev().take(TIME_WORD);
    let start = colon - back.take_while(|b| part(b)).count();
    let forward = bytes[colon..].iter().take(TIME_WORD);
    let end = colon + forward.take_while(|b| part(b)).count();
    if colon - start == TIME_WORD || end - colon == TIME_WORD {
        return false;
    }
    let opens = line[..start]
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '[' | '('));
    let closes = line[end..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | ']' | ')'));
    if !opens || !closes {
        return false;
    }
    // `[date[T]]h:mm[:ss[.fraction]][Z|+hh:mm]`
    let mut word = line[start..end].trim_end_matches([':', ',', '.']);
    let date = word.as_bytes();
    if date.len() > 10 && date[4] == b'-' && date[7] == b'-' && date[10] == b'T' {
        word = &word[11..];
    }
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let (clock, zone) = match word.find(['Z', '+', '-']) {
        Some(i) => word.split_at(i),
        None => (word, ""),
    };
    let zone_ok =
        zone.is_empty() || zone == "Z" || zone[1..].len() >= 4 && zone[1..].split(':').all(digits);
    let fields: Vec<&str> = clock.split(':').collect();
    zone_ok
        && (2..=3).contains(&fields.len())
        && (1..=2).contains(&fields[0].len())
        && digits(fields[0])
        && fields[1].len() == 2
        && digits(fields[1])
        && fields.get(2).is_none_or(|s| {
            let (seconds, fraction) = s.split_once(['.', ',']).unwrap_or((s, "0"));
            seconds.len() == 2 && digits(seconds) && digits(fraction)
        })
}

/// `name.js:12:5` and `name.py:12)`: a position in a source file.
fn is_position(name: &str, rest: &str) -> bool {
    const SOURCES: [&str; 9] = ["js", "jsx", "mjs", "cjs", "ts", "tsx", "py", "rs", "go"];
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    // At the column colon, the name still ends in the line number.
    let file = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let name = file.strip_suffix(':').unwrap_or(name);
    let source = |kind: &&str| {
        name.strip_suffix(kind)
            .is_some_and(|stem| stem.ends_with('.'))
    };
    let line = digits(rest);
    if line == 0 || !SOURCES.iter().any(source) {
        return false;
    }
    let mut after = &rest[line..];
    if let Some(column) = after.strip_prefix(':') {
        after = &column[digits(column)..];
    }
    after
        .chars()
        .next()
        .is_none_or(|c| c == ')' || c == ':' || c.is_whitespace())
}

/// The `host:port` that follows a mask this rule wrote, up to the colon at `colon`.
fn after_mask(line: &str, colon: usize) -> bool {
    let part = |b: &u8| b.is_ascii_alphanumeric() || b".-_[:]".contains(b);
    let back = line.as_bytes()[..colon].iter().rev().take(HOST_NAME);
    let host = &line[..colon - back.take_while(|b| part(b)).count()];
    let port = &line[colon + 1..];
    let digits = port.bytes().take_while(u8::is_ascii_digit).count();
    host.ends_with('@')
        && host[..host.len() - 1].ends_with(MASK)
        && digits > 0
        && !port[digits..].starts_with(|c: char| c.is_alphanumeric() || c == '@')
}

/// `{"key":"` or `,"key":"` at the colon: a JSON field, not `name:password`.
fn is_json_key(line: &str, colon: usize) -> bool {
    let Some(key) = line[..colon].strip_suffix('"') else {
        return false;
    };
    let Some(open) = key.rfind('"') else {
        return false;
    };
    key[..open].trim_end().ends_with(['{', ',']) && line[colon + 1..].starts_with('"')
}

/// The byte ranges of `line` that are a userinfo. They may overlap; `masked` joins them.
pub(super) fn spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let ats: Vec<usize> = line.match_indices('@').map(|(pos, _)| pos).collect();
    let mut found = Vec::new();
    encoded_spans(line, &mut found);
    if ats.is_empty() {
        return found;
    }
    let named: Vec<bool> = ats.iter().map(|&pos| is_name_at(line, pos)).collect();
    // The first `@` from index `i`, and the last before it, that end an address without a
    // scheme. The tables keep the cost of a long line linear.
    let mut next_plain = vec![None; ats.len() + 1];
    let mut last_plain = vec![None; ats.len() + 1];
    for i in (0..ats.len()).rev() {
        next_plain[i] = if named[i] { next_plain[i + 1] } else { Some(i) };
    }
    for i in 0..ats.len() {
        last_plain[i + 1] = if named[i] { last_plain[i] } else { Some(i) };
    }
    let mut next_named = vec![ats.len(); ats.len() + 1];
    for i in (0..ats.len()).rev() {
        next_named[i] = if named[i] { i } else { next_named[i + 1] };
    }
    let spaces: Vec<usize> = line
        .char_indices()
        .filter(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i)
        .collect();
    let space_after = |pos: usize| {
        spaces
            .get(spaces.partition_point(|&p| p < pos))
            .copied()
            .unwrap_or(usize::MAX)
    };

    // Only text after a mask can hold what `after_mask` looks for.
    let first_mask = line.find(MASK).unwrap_or(usize::MAX);

    // Where the name before a colon begins: after the last character that separates words.
    let mut name = 0;
    // Nothing before this starts an address: it was masked, or is a host and port.
    let mut resume = 0;
    for (i, c) in line.char_indices() {
        if c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '(' | '[' | '{' | ',' | ';' | '<') {
            name = i + c.len_utf8();
            continue;
        }
        if c != ':' {
            continue;
        }
        // A password is not empty: the first `@` that could end it. Cheap, so before all else.
        let from = ats.partition_point(|&pos| pos <= i + 1);
        let Some(&nearest) = ats.get(from) else {
            break;
        };
        let space = space_after(i + 1);
        let reach = space.max(i.saturating_add(SPACED_REACH));
        // Two readings. As `scheme://`, wherever it stands: its rules are stricter. As
        // `name:password`, unless what stands before is certainly a scheme or already taken.
        let scheme_at = slashes(&bytes[i + 1..]).zip(after_scheme(bytes, i));
        let as_name = i >= resume && !scheme_at.is_some_and(|(_, letter_first)| letter_first);
        // The scheme reading moves `resume` only where a scheme certainly begins a new address,
        // so it can add ranges and never stops a later name from being read.
        let moves = i >= resume && scheme_at.is_some_and(|(_, letter_first)| letter_first);
        // The name is read first: it sees `resume` as it was.
        for length in [
            as_name.then_some(None),
            scheme_at.map(|(length, _)| Some(length)),
        ]
        .into_iter()
        .flatten()
        {
            // `scheme`: after `scheme://`. `bounded`: an `@` beyond a space is followed only so far.
            let (start, scheme, bounded) = match length {
                Some(length) => {
                    let start = i + 1 + length;
                    match authority(&line[start..]) {
                        Authority::Host(skip) => {
                            if moves {
                                resume = resume.max(start + skip);
                            }
                            continue;
                        }
                        Authority::Unsure => (start, true, true),
                        Authority::Userinfo => (start, true, false),
                    }
                }
                None => {
                    let word = &line[name.min(i)..i];
                    if nearest >= reach
                        || line[i + 1..].chars().next().is_none_or(char::is_whitespace)
                        || is_json_key(line, i)
                        || is_time(line, i)
                        || is_position(word, &line[i + 1..])
                        || i > first_mask && after_mask(line, i)
                    {
                        continue;
                    }
                    (name.max(resume).min(i), false, true)
                }
            };
            let first = if scheme {
                (from < ats.len()).then_some(from)
            } else {
                next_plain[from]
            };
            let Some(first) = first else {
                continue;
            };
            if bounded && ats[first] >= reach {
                continue;
            }
            // The last `@` within reach, and every further one with no space before it.
            let until = ats.partition_point(|&pos| pos < reach);
            let within = if scheme {
                until.checked_sub(1)
            } else {
                last_plain[until]
            };
            let space = space_after(ats[first]);
            let mut chain = ats.partition_point(|&pos| pos < space);
            if !scheme {
                chain = chain.min(next_named[first + 1]);
            }
            let last = chain - 1;
            let end = ats[within.map_or(last, |w| w.max(last))];
            if end <= start {
                continue;
            }
            found.push((start, end));
            if !scheme || moves {
                resume = resume.max(end);
            }
        }
    }
    found
}

/// The userinfo of every URL authority as written. In a serialized JSON line an escape such as
/// `\n` is two ordinary characters of the authority, which reading the decoded string misses.
pub(super) fn authority_spans(line: &str) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (colon, _) in line.match_indices("://") {
        if after_scheme(line.as_bytes(), colon).is_none() {
            continue;
        }
        let start = colon + 3;
        let rest = &line[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\''))
            .unwrap_or(rest.len());
        if let Some(at) = rest[..end].rfind('@').filter(|&at| at > 0) {
            found.push((start, start + at));
        }
    }
    found
}

/// `spans` for the string literals of one serialized JSON line, so that no mask crosses the
/// structure. The rule reads each string as written text, escapes undone.
pub(super) fn json_spans(json: &str) -> Vec<(usize, usize)> {
    literal_spans(json, spans)
}

/// `rule` run on every string literal of a serialized JSON line, escapes undone, with its ranges
/// given where they are written.
pub(super) fn literal_spans(
    json: &str,
    rule: fn(&str) -> Vec<(usize, usize)>,
) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut chars = json.char_indices();
    while let Some((_, quote)) = chars.next() {
        if quote != '"' {
            continue;
        }
        let mut text = String::new();
        // For every byte of `text`, where in `json` its character was written.
        let mut written = Vec::new();
        while let Some((at, c)) = chars.next() {
            let c = match c {
                '"' => {
                    written.push(at);
                    break;
                }
                '\\' => match chars.next() {
                    Some((_, 'n')) => '\n',
                    Some((_, 't')) => '\t',
                    Some((_, 'r')) => '\r',
                    Some((_, 'b')) => '\u{8}',
                    Some((_, 'f')) => '\u{c}',
                    Some((_, 'u')) => {
                        let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                        u32::from_str_radix(&hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .unwrap_or('\u{fffd}')
                    }
                    Some((_, other)) => other,
                    None => break,
                },
                c => c,
            };
            text.push(c);
            written.resize(text.len(), at);
        }
        for (start, end) in rule(&text) {
            found.push((written[start], written[end]));
        }
    }
    found
}

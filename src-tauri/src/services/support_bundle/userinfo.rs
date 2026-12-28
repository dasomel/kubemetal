//! #404 (D71): the one rule for passwords written inside addresses, used by the support bundle
//! and by error lines shown on screen. `scripts/support/verify_support_bundle.py` applies the
//! same rule to a finished bundle; both run `scripts/support/userinfo_cases.json`.
//!
//! An address starts at `scheme://` or, without a scheme, at `name:password`, and ends at an
//! `@`. A password may hold anything but a line break, so no space, quote or `/` ends it: all
//! from the start to the last `@` that can end an address is hidden.
//!
//! Known limits (not decidable from one line, or rare enough to prefer a readable log):
//! - a password with a raw line break;
//! - `token@host` without a scheme or a colon;
//! - without a scheme, a password with a space before a dotted host that has neither port nor
//!   path reads as an e-mail address;
//! - `http://name.dot:123/...@host` and `localhost` read as a host and port;
//! - without a scheme, a password with a space whose `@` is over 128 bytes from the colon;
//! - `name: password@host` (space after the colon) reads as `key: value`;
//! - a password that looks like a line number (`:12)`) or a time;
//! - on a line with `{"`, a password holding `","` or `":"`;
//! - a password holding `@` and later ` scheme://` reads as two addresses of a list.

use super::redact::MASK;

/// Without a scheme, how far a password with a space in it is followed. A `name:value` early in
/// a long line must not hide everything up to some `@` far behind it.
const SPACED_REACH: usize = 128;

/// One `@` of the line.
struct At {
    pos: usize,
    /// `@sha256:...` of an image, or an npm `@scope/`: never the end of an address.
    never: bool,
    /// Dotted host without port or path: after a space it is an e-mail address, not the end.
    email: bool,
}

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

/// Whether the colon at `colon` follows a scheme name.
fn after_scheme(bytes: &[u8], colon: usize) -> Option<usize> {
    let mut start = colon;
    while start > 0 && scheme_char(bytes[start - 1]) {
        start -= 1;
    }
    (start < colon && bytes[start].is_ascii_alphabetic()).then_some(start)
}

fn at_sign(line: &str, pos: usize) -> At {
    let bytes = line.as_bytes();
    let rest = &line[pos + 1..];
    // Also a pattern for one, as admission policies write it (`@sha256:[0-9a-f]{64}`).
    let digest = ["sha256:", "sha512:"].iter().any(|prefix| {
        rest.strip_prefix(prefix).is_some_and(|hex| {
            hex.starts_with(['[', '.'])
                || hex.bytes().take_while(u8::is_ascii_hexdigit).count() >= 32
        })
    });
    let host_len = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '.' || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let host = rest[..host_len].trim_end_matches('.');
    let after = &rest.as_bytes()[host_len..];
    let port = after.first() == Some(&b':') && after.get(1).is_some_and(u8::is_ascii_digit);
    let path = after.starts_with(b"/") || after.starts_with(br"\/");
    // `@scope/name`: no dot in the scope, and it starts a word or a path segment.
    let opens = pos == 0
        || matches!(
            bytes[pos - 1],
            b'/' | b'"' | b'\'' | b'(' | b'=' | b' ' | b'\t'
        )
        || line[..pos].ends_with("npm:");
    let scope = opens && path && !host.is_empty() && !host.contains('.') && host != "localhost";
    // `@4.17.21`: a version, not a host (an IPv4 address has four parts).
    let version = host.contains('.')
        && host.split('.').count() != 4
        && host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    At {
        pos,
        never: digest || scope || version,
        email: host.contains('.') && host.chars().any(char::is_alphabetic) && !port && !path,
    }
}

/// Whether `scheme://` here is certainly followed by a host and no userinfo, and if it is not,
/// whether its userinfo may be read without the e-mail exception.
enum Authority {
    /// Nothing to hide.
    Host,
    /// `name:123`: a host and port, or a password that begins with digits.
    Unsure,
    Userinfo,
}

fn authority(rest: &str) -> Authority {
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '"' | '\'' | ','))
        .unwrap_or(rest.len());
    let text = &rest[..end];
    if text.contains('@') {
        return Authority::Userinfo;
    }
    let (host, port) = match text.rfind(':') {
        Some(colon) if !text[colon..].contains(']') => (&text[..colon], Some(&text[colon + 1..])),
        _ => (text, None),
    };
    match port {
        None => Authority::Host,
        Some(port) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            if host.contains('.') || host == "localhost" || host.starts_with('[') {
                Authority::Host
            } else {
                Authority::Unsure
            }
        }
        Some(_) => Authority::Userinfo,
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

/// Either colon of `[:space:]` in a regular expression.
fn is_posix_class(before: &str, rest: &str) -> bool {
    let name = |text: &str| text.bytes().take_while(u8::is_ascii_lowercase).count();
    let opening = before.ends_with('[') && name(rest) > 0 && rest[name(rest)..].starts_with(":]");
    let closing = rest.starts_with(']')
        && before
            .trim_end_matches(|c: char| c.is_ascii_lowercase())
            .ends_with("[:");
    opening || closing
}

/// `12:30`, `T12:30:01` and `a.js:12)`: a time or a position in a file, not a password.
fn is_time_or_position(bytes: &[u8], colon: usize) -> bool {
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let before = bytes[..colon]
        .iter()
        .rev()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let after = digits(colon + 1);
    let next = bytes.get(colon + 1 + after);
    let time = (1..=2).contains(&before)
        && (colon == before
            || matches!(
                bytes[colon - before - 1],
                b'T' | b' ' | b'"' | b':' | b'+' | b'-'
            ))
        && after == 2
        && next.is_none_or(|b| !b.is_ascii_alphanumeric() || *b == b'Z');
    let position = after > 0
        && match next {
            Some(b')' | b']') => true,
            Some(b':') => digits(colon + after + 2) > 0,
            _ => false,
        };
    time || position
}

/// `127.0.0.1:5001 ` and the `5001:5000 ` of a port mapping: no user is named like that. Nor is
/// the `@host:port` an address leaves behind once it is masked.
fn is_port(name: &str, rest: &str) -> bool {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if name.contains('@') {
        return digits > 0 && !rest[digits..].starts_with('@');
    }
    let ends = rest[digits..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || c == ',');
    let host = name.contains('.')
        || name == "localhost"
        || !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
    digits > 0 && ends && host
}

/// The line with every userinfo replaced by the mask.
pub(super) fn mask(line: &str) -> String {
    let bytes = line.as_bytes();
    let ats: Vec<At> = line
        .match_indices('@')
        .map(|(pos, _)| at_sign(line, pos))
        .collect();
    if ats.is_empty() {
        return line.into();
    }
    // `ends[i]`: the index of the last usable `@` before index `i`, e-mails left out.
    let mut ends = vec![None; ats.len() + 1];
    for (i, at) in ats.iter().enumerate() {
        ends[i + 1] = if at.never || at.email {
            ends[i]
        } else {
            Some(i)
        };
    }
    // The first `@` from index `i` that can end an address, with and without e-mails. Both
    // tables keep the cost of a long line linear.
    let mut next_end = vec![None; ats.len() + 1];
    let mut next_any = vec![None; ats.len() + 1];
    for (i, at) in ats.iter().enumerate().rev() {
        next_any[i] = if at.never { next_any[i + 1] } else { Some(i) };
        next_end[i] = if at.never || at.email {
            next_end[i + 1]
        } else {
            Some(i)
        };
    }
    let spaces: Vec<usize> = line
        .char_indices()
        .filter(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i)
        .collect();
    // A further address in a list, and the field borders of JSON embedded in a log line.
    let mut others = Vec::new();
    let mut borders = Vec::new();
    for (colon, _) in line.match_indices(':') {
        if slashes(&bytes[colon + 1..]).is_some() {
            if let Some(start) = after_scheme(bytes, colon) {
                if line[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, ',' | ';' | '|'))
                {
                    others.push(start);
                }
            }
        }
    }
    if let Some(object) = line.find("{\"") {
        for (i, _) in line[object..].match_indices('"') {
            let i = object + i;
            let next = &bytes[i + 1..];
            if next.starts_with(b",\"") || next.starts_with(b":\"") {
                borders.push(i);
            }
        }
    }
    let first_after = |list: &[usize], pos: usize| {
        list.get(list.partition_point(|&p| p < pos))
            .copied()
            .unwrap_or(usize::MAX)
    };

    let mut out = String::with_capacity(line.len());
    let mut copied = 0;
    // Where the name before a colon begins: after the last character that separates words.
    let mut name = 0;
    // Nothing before this starts an address: it was masked, or is a host and port.
    let mut resume = 0;
    for (i, c) in line.char_indices() {
        if c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '(' | '[' | '{' | ',' | ';' | '<') {
            name = i + c.len_utf8();
            continue;
        }
        if c != ':' || i < resume {
            continue;
        }
        let scheme = slashes(&bytes[i + 1..]).filter(|_| after_scheme(bytes, i).is_some());
        let (start, strict) = match scheme {
            Some(length) => {
                let start = i + 1 + length;
                match authority(&line[start..]) {
                    Authority::Host => {
                        resume = start + host_port(&line[start..]);
                        continue;
                    }
                    Authority::Unsure => (start, false),
                    Authority::Userinfo => (start, true),
                }
            }
            None => {
                let next = line[i + 1..].chars().next();
                let quoted_key = i > 0
                    && matches!(bytes[i - 1], b'"' | b'\'')
                    && matches!(next, Some('"' | '\''));
                if next.is_none_or(char::is_whitespace)
                    || quoted_key
                    || is_posix_class(&line[..i], &line[i + 1..])
                    || is_time_or_position(bytes, i)
                    || is_port(&line[name.min(i)..i], &line[i + 1..])
                    || matches!(&line[name.min(i)..i], "mailto" | "sip" | "xmpp")
                {
                    continue;
                }
                (name.max(resume).min(i), false)
            }
        };
        // A password is not empty.
        let from = ats.partition_point(|at| at.pos <= i + 1);
        let border = first_after(&borders, i + 1);
        let space = first_after(&spaces, i + 1);
        let reach = if strict {
            border
        } else {
            border.min(space.max(i.saturating_add(SPACED_REACH)))
        };
        let first = next_any[from]
            .filter(|&any: &usize| strict || !ats[any].email || ats[any].pos < space)
            .or(next_end[from]);
        let Some(first) = first.filter(|&first| ats[first].pos < reach) else {
            continue;
        };
        let limit = reach.min(first_after(&others, ats[first].pos));
        let until = ats.partition_point(|at| at.pos < limit);
        // The password goes on through every `@` without a space since the accepted one, and
        // to the last `@` of the address that is not an e-mail.
        let mut last = first;
        while last + 1 < until
            && !ats[last + 1].never
            && first_after(&spaces, ats[last].pos) > ats[last + 1].pos
        {
            last += 1;
        }
        if let Some(end) = ends[until] {
            last = last.max(end);
        }
        let at = ats[last].pos;
        if at <= start {
            continue;
        }
        out.push_str(&line[copied..start]);
        out.push_str(MASK);
        copied = at;
        resume = at;
    }
    out.push_str(&line[copied..]);
    out
}

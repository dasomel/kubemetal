//! #406: no part of a secret in a structured value survives, and the log stays readable.
use super::redact::redact_text;

#[derive(serde::Deserialize)]
struct Cases {
    keep: Vec<String>,
    mask: Vec<(String, String)>,
    matrix: Matrix,
    rule: Vec<(String, String)>,
}

#[derive(serde::Deserialize)]
struct Matrix {
    keys: Vec<String>,
    forms: Vec<(String, String)>,
    passwords: Vec<(String, String)>,
}

fn cases() -> Cases {
    serde_json::from_str(include_str!(
        "../../../../scripts/support/structured_cases.json"
    ))
    .unwrap()
}

fn quoted(text: &str) -> String {
    serde_json::Value::String(text.into()).to_string()
}

fn escaped(text: &str, quote: char) -> String {
    text.replace('\\', "\\\\")
        .replace(quote, &format!("\\{quote}"))
}

fn written(form: &str, key: &str, password: &str) -> String {
    let shell = |apostrophe: &str| format!("'{}'", password.replace('\'', apostrophe));
    form.replace("%k", key)
        .replace("%h", &shell("'\"'\"'"))
        .replace("%b", &shell("'\\''"))
        .replace("%d", &escaped(password, '"'))
        .replace("%s", &escaped(password, '\''))
        .replace("%p", password)
}

/// Plain, escaped once to three times in a log line and in a JSON line, and `\u0022`.
fn contexts(value: &str) -> Vec<(&'static str, String)> {
    let mut lines = vec![
        ("log", format!("2026-12-28 WARN {value} then retry 3")),
        ("yaml", format!("  {value}")),
        ("json", format!("{{\"msg\":{},\"n\":1}}", quoted(value))),
    ];
    let mut inner = value.to_string();
    for name in ["escaped-1", "escaped-2", "escaped-3"] {
        inner = quoted(&inner);
        lines.push((name, format!("WARN got {inner} then retry 3")));
        lines.push((name, format!("{{\"msg\":{},\"n\":1}}", quoted(&inner))));
    }
    // Every `"` of the content written `\u0022`, a literal backslash left as it was.
    let unicode = quoted(value)
        .split("\\\\")
        .map(|part| part.replace("\\\"", "\\u0022"))
        .collect::<Vec<_>>()
        .join("\\\\");
    lines.push(("u0022", format!("WARN got {unicode} then retry 3")));
    lines.push(("u0022", format!("{{\"msg\":{unicode},\"n\":1}}")));
    lines
}

/// The documented limit: an unquoted value outside a Go container ends at a space, and holds
/// no quote that a space or punctuation follows.
fn is_limit(form: &str, password: &str) -> bool {
    form.starts_with("plain") && password.contains(' ')
}

#[test]
fn the_matrix_leaks_nothing() {
    let matrix = cases().matrix;
    let mut leaks = Vec::new();
    let mut cells = 0;
    for key in &matrix.keys {
        for (form, template) in &matrix.forms {
            for (shape, password) in &matrix.passwords {
                if is_limit(form, password) {
                    continue;
                }
                for (context, line) in contexts(&written(template, key, password)) {
                    cells += 1;
                    let out = redact_text(&line, None);
                    let bad_json = line.starts_with('{')
                        && serde_json::from_str::<serde_json::Value>(&out).is_err();
                    if out.contains("Zq") || bad_json {
                        leaks.push(format!("{key} {form} {shape} {context}: {line} -> {out}"));
                    }
                }
            }
        }
    }
    println!("{} of {cells} cells leak", leaks.len());
    assert!(
        leaks.is_empty(),
        "{} of {cells} cells leak, e.g. {:#?}",
        leaks.len(),
        &leaks[..leaks.len().min(8)]
    );
}

/// Where the value's end is unambiguous, what follows it stays.
#[test]
fn text_after_the_value_stays() {
    let matrix = cases().matrix;
    for (form, template) in &matrix.forms {
        for password in ["ZqaZqb", "Zqa,Zqb"] {
            let line = format!(
                "WARN {} then retry 3",
                written(template, "password", password)
            );
            let out = redact_text(&line, None);
            assert!(out.ends_with(" then retry 3"), "{form}: {line} -> {out}");
        }
    }
}

#[test]
fn exact_outputs() {
    let cases = cases();
    let mut wrong = Vec::new();
    for (line, want) in cases
        .keep
        .iter()
        .map(|line| (line, line))
        .chain(cases.mask.iter().map(|(line, want)| (line, want)))
    {
        let out = redact_text(line, None);
        if &out != want {
            wrong.push(format!("{line}  =>  {out}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What this rule alone hides, the same rows for the verifier's copy.
#[test]
fn the_rule_hides_exactly_these_ranges() {
    let mut wrong = Vec::new();
    for (line, want) in cases().rule {
        let mut out = line.clone();
        for (start, end) in super::structured::spans(&line).into_iter().rev() {
            out.replace_range(start..end, "[REDACTED]");
        }
        if out != want {
            wrong.push(format!("{line}  =>  {out}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn random_values_neither_panic_nor_leak_nor_break_json() {
    const PIECES: [&str; 24] = [
        " ", ",", ";", "&", "'", "\"", "\\", "(", ")", "[", "]", "{", "}", ":", "=", "u0022", "b",
        "한", "🙂", "a", "1", ".", "|", "\u{a0}",
    ];
    let mut seed: u64 = 406;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as usize % below
    };
    let matrix = cases().matrix;
    for _ in 0..20_000 {
        let mut mix = || {
            let count = next(9);
            (0..count)
                .map(|_| PIECES[next(PIECES.len())])
                .collect::<String>()
        };
        let (before, middle, after) = (mix(), mix(), mix());
        redact_text(&format!("{before}password={middle}{after}"), None);
        redact_text(&format!("{before}{middle}{after}"), None);
        redact_text(
            &format!("{{\"a\":{},\"token: \":[1,{after:?}]}}", quoted(&before)),
            None,
        );
        let (form, template) = &matrix.forms[next(matrix.forms.len())];
        // A quoted form holds any password; `%p` forms only what has no space or quote.
        if template.contains("%p") {
            continue;
        }
        let password = format!("Zqa{middle}Zqb");
        for (context, line) in contexts(&written(template, "password", &password)) {
            let out = redact_text(&line, None);
            assert!(!out.contains("Zq"), "{form} {context}: {line:?} -> {out:?}");
            if line.starts_with('{') {
                serde_json::from_str::<serde_json::Value>(&out).expect(&line);
            }
        }
    }
}

#[test]
fn structured_cost_is_bounded() {
    for unit in [
        "password=(",
        "password=((",
        "password=()",
        "password=\"\" ",
        "password=\\\"a",
        "password=\\\\\\\"",
        "\\",
        "\\u0022",
        "\\\\\"password\\\\\":",
        "password=a,a",
        "password=a,",
        "password=,a=",
        "password:a ",
        "{password:a ",
        "map[password:",
        "token: Some(",
        "\"token: \",1,",
        "key=b'",
        "pass:aaaaaaaa",
        "password=&&&&",
        "password='a'\\''",
        "password=\"a\"b",
        "password='\\' ",
        "password=[REDACTED]",
        "password=[REDACTED]'x ",
    ] {
        let line = unit.repeat((64 * 1024 - 16) / unit.len());
        for text in [
            format!("{line}\n").repeat(16),
            format!("x={{ {line}\n").repeat(16),
            format!("{{\"m\":{}}}\n", quoted(&line[..line.len() / 3])).repeat(16),
        ] {
            let start = std::time::Instant::now();
            redact_text(&text, None);
            let spent = start.elapsed();
            println!("{unit:?}: {} KiB in {spent:?}", text.len() / 1024);
            assert!(spent.as_secs() < 10, "{unit:?}: {spent:?}");
        }
    }
}

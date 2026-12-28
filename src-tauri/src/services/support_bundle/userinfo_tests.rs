//! #404: no part of a password in an address survives the redactor, and the log stays readable.
use super::redact::redact_text;

/// Every password has `Zq1` and `Zq2` on the two sides of what is special about it.
const PASSWORDS: [(&str, &str); 14] = [
    ("plain", "Zq1xxZq2"),
    ("space", "Zq1 Zq2"),
    ("quote", "Zq1\"Zq2"),
    ("escaped-quote", "Zq1\\\"Zq2"),
    ("apostrophe", "Zq1'Zq2"),
    ("at", "Zq1@Zq2"),
    ("slash", "Zq1/Zq2"),
    ("scheme-marker", "Zq1://Zq2"),
    ("question", "Zq1?Zq2"),
    ("hash", "Zq1#Zq2"),
    ("colon-space", "Zq1: Zq2"),
    ("percent", "Zq1%40Zq2"),
    ("multi-byte", "Zq1\u{a0}한글\u{3000}Zq2"),
    ("digits-first", "90210/Zq1Zq2"),
];
const SCHEMES: [&str; 4] = ["http://", "https://", "socks5://", ""];
const USERS: [&str; 2] = ["alice", ""];
const CONTEXTS: [&str; 7] = ["log", "json", "json-slash", "yaml", "env", "shell", "list"];

fn json_string(text: &str) -> String {
    serde_json::Value::String(text.into()).to_string()
}

fn place(context: &str, addresses: &[String]) -> String {
    let all = addresses.join(if context == "list" { "," } else { " then " });
    match context {
        "log" => format!("2026-12-28 12:30:01 WARN connecting via {all} failed"),
        "json" => format!("{{\"proxy\":{},\"n\":1}}", json_string(&all)),
        "json-slash" => format!(
            "{{\"proxy\":{},\"n\":1}}",
            json_string(&all).replace('/', "\\/")
        ),
        "yaml" => format!("  proxy: {all}"),
        "env" => format!("export HTTPS_PROXY=\"{}\"", all.replace('"', "\\\"")),
        "shell" => format!(
            "curl -x '{}' https://example.com",
            all.replace('\'', "'\\''")
        ),
        _ => format!("endpoints={all},http://other.corp:80"),
    }
}

fn is_json(context: &str) -> bool {
    context.starts_with("json")
}

#[test]
fn the_matrix_leaks_nothing() {
    let mut leaks = Vec::new();
    let mut cells = 0;
    for (shape, password) in PASSWORDS {
        for scheme in SCHEMES {
            for user in USERS {
                for context in CONTEXTS {
                    for times in [1, 2] {
                        cells += 1;
                        let address = format!("{scheme}{user}:{password}@proxy.corp:3128");
                        let line = place(context, &vec![address; times]);
                        let out = redact_text(&line, None);
                        let bad_json = is_json(context)
                            && serde_json::from_str::<serde_json::Value>(&out).is_err();
                        if out.contains("Zq1")
                            || out.contains("Zq2")
                            || !user.is_empty() && out.contains(user)
                            || bad_json
                        {
                            leaks.push(format!("{shape} {scheme}{user} {context} x{times}: {out}"));
                        } else {
                            assert!(out.contains("@proxy.corp:3128"), "{line} -> {out}");
                            assert_eq!(redact_text(&out, None), out, "not stable: {line}");
                        }
                    }
                }
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "{} of {cells} cells leak, e.g. {:#?}",
        leaks.len(),
        &leaks[..leaks.len().min(8)]
    );
}

#[test]
fn other_host_forms_leak_nothing() {
    for (shape, password) in PASSWORDS {
        for address in [
            format!("http://alice:{password}@db.example.com"),
            format!("http://alice:{password}@[::1]:5432/db"),
            format!("alice:{password}@cache:6379"),
            format!("alice:{password}@10.0.0.7"),
            format!("alice:{password}@db.example.com:5432"),
            format!("alice:{password}@db.example.com/mlflow"),
        ] {
            let line = format!("connect {address} refused");
            let out = redact_text(&line, None);
            assert!(
                !out.contains("Zq1") && !out.contains("Zq2"),
                "{shape}: {line} -> {out}"
            );
        }
    }
}

#[derive(serde::Deserialize)]
struct Cases {
    keep: Vec<String>,
    mask: Vec<(String, String)>,
    matrix: Matrix,
}

#[derive(serde::Deserialize)]
struct Matrix {
    passwords: Vec<String>,
    schemes: Vec<String>,
    users: Vec<String>,
    hosts: Vec<String>,
    ports: Vec<String>,
    glued_keys: Vec<String>,
    glued_values: Vec<String>,
}

fn cases() -> Cases {
    serde_json::from_str(include_str!(
        "../../../../scripts/support/userinfo_cases.json"
    ))
    .unwrap()
}

#[test]
fn what_is_not_a_password_stays_readable() {
    let mut changed = Vec::new();
    for line in cases().keep {
        let out = redact_text(&line, None);
        // A JSON line is written back by serde, which may reorder its keys.
        let same = match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(value) => serde_json::from_str::<serde_json::Value>(&out).unwrap() == value,
            Err(_) => out == line,
        };
        if !same {
            changed.push(format!("{line}  =>  {out}"));
        }
    }
    assert!(changed.is_empty(), "{changed:#?}");
}

#[test]
fn only_the_userinfo_is_masked() {
    for (input, want) in cases().mask {
        assert_eq!(redact_text(&input, None), want, "{input}");
    }
}

/// Every user name shape with every host shape and password, in a log line and a JSON value.
#[test]
fn users_and_hosts_leak_nothing() {
    let matrix = cases().matrix;
    let mut leaks = Vec::new();
    let mut cells = 0;
    for password in &matrix.passwords {
        for scheme in &matrix.schemes {
            for user in &matrix.users {
                for host in &matrix.hosts {
                    for port in &matrix.ports {
                        let address = format!("{scheme}{user}:{password}@{host}{port}");
                        for line in [
                            format!("connect {address} refused"),
                            format!("{{\"proxy\":{}}}", json_string(&address)),
                        ] {
                            cells += 1;
                            let out = redact_text(&line, None);
                            if out.contains("Zq1") || out.contains("Zq2") {
                                leaks.push(format!("{line} -> {out}"));
                            } else if line.starts_with('{') {
                                serde_json::from_str::<serde_json::Value>(&out).expect(&line);
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "{} of {cells} cells leak, e.g. {:#?}",
        leaks.len(),
        &leaks[..leaks.len().min(8)]
    );
}

/// A secret key glued to its value: the address rule must not take the key from the key rule.
#[test]
fn glued_keys_leak_nothing() {
    let matrix = cases().matrix;
    for key in &matrix.glued_keys {
        for separator in [":", "="] {
            for value in &matrix.glued_values {
                let line = format!("{key}{separator}{value}");
                let out = redact_text(&line, None);
                assert!(
                    !out.contains("Zq1") && !out.contains("Zq2"),
                    "{line} -> {out}"
                );
            }
        }
    }
}

/// `main_hidden.json` is what the redactor of 753c7e8 (before #404) hid in generated lines:
/// the markers `Q<n>q` that were gone from its output. None of them may show again.
#[test]
fn what_was_hidden_before_stays_hidden() {
    let rows: Vec<(String, Vec<String>)> =
        serde_json::from_str(include_str!("main_hidden.json")).unwrap();
    assert!(rows.len() > 500, "{}", rows.len());
    for (input, hidden) in rows {
        let out = redact_text(&input, None);
        for marker in hidden {
            assert!(!out.contains(&marker), "{marker}: {input:?} -> {out:?}");
        }
    }
}

/// What an encoder leaves as written, and whether it writes a space as `+`:
/// `encodeURIComponent`, Python `quote` (default `safe`), `quote_plus`, Go `QueryEscape`.
const ENCODERS: [(&str, &str, bool); 4] = [
    ("encodeURIComponent", "-_.!~*'()", false),
    ("quote", "-_.~/", false),
    ("quote_plus", "-_.~", true),
    ("QueryEscape", "-_.~", true),
];

fn encode(text: &str, safe: &str, plus: bool) -> String {
    text.bytes()
        .map(|b| match b {
            b' ' if plus => "+".into(),
            _ if b.is_ascii_alphanumeric() || safe.contains(b as char) => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Addresses as a query parameter carries them, encoded once and twice.
#[test]
fn encoded_addresses_leak_nothing() {
    let matrix = cases().matrix;
    let mut leaks = Vec::new();
    let mut cells = 0;
    for password in &matrix.passwords {
        for scheme in matrix.schemes.iter().filter(|s| !s.is_empty()) {
            for user in &matrix.users {
                for host in &matrix.hosts {
                    let address = format!("{scheme}{user}:{password}@{host}:3128/x");
                    for (first, safe, plus) in ENCODERS {
                        let once = encode(&address, safe, plus);
                        let mut values = vec![(first.to_string(), once.clone())];
                        for (second, safe, plus) in ENCODERS {
                            values.push((format!("{first} {second}"), encode(&once, safe, plus)));
                        }
                        for (how, value) in values {
                            cells += 1;
                            let out = redact_text(&format!("GET /cb?to={value}&n=1"), None);
                            if out.contains("Zq1") || out.contains("Zq2") {
                                leaks.push(format!("{how}: {value} -> {out}"));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "{} of {cells} cells leak, e.g. {:#?}",
        leaks.len(),
        &leaks[..leaks.len().min(6)]
    );
}

/// Only a password with a space is bounded: a long token as a password is not.
#[test]
fn a_long_password_without_a_space_is_masked() {
    let token = format!("Zq1{}Zq2", "x".repeat(4000));
    for line in [
        format!("oauth2:{token}@git.example.com"),
        format!("https://u:{token} {token}@git.example.com"),
    ] {
        let out = redact_text(&line, None);
        assert!(!out.contains("Zq"), "{out}");
    }
}

/// Another rule must not remove the `@` and leave what stood before it.
#[test]
fn other_rules_cannot_uncover_a_password() {
    for line in [
        "http://alice:Zq1 token=Zq2@proxy:1",
        "http://alice:Zq1 password: Zq2@proxy:1",
        "alice:Zq1 Bearer Zq2@proxy:1",
        "Authorization: http://alice:Zq1,Zq2@proxy:1",
        "{\"password\":1,\"u\":\"http://alice:Zq1;Zq2@h\"}",
        "{\"http://alice:Zq1Zq2@h\":1}",
    ] {
        let out = redact_text(line, None);
        assert!(
            !out.contains("Zq1") && !out.contains("Zq2"),
            "{line} -> {out}"
        );
    }
}

#[test]
fn random_mixes_neither_panic_nor_leak_nor_break_json() {
    const PIECES: [&str; 22] = [
        "\u{a0}", "\u{3000}", ":", "@", "\"", "://", "한", "é", "🙂", " ", "\\", "/", "'", "%",
        "=", "a", "?", "#", ",", "{", "}", "1",
    ];
    // A fixed linear congruential generator: the same inputs on every run.
    let mut seed: u64 = 404;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as usize % below
    };
    let mut mix = || {
        (0..next(9))
            .map(|_| PIECES[next(PIECES.len())])
            .collect::<String>()
    };
    for round in 0..20_000 {
        let scheme = if round % 2 == 0 { "http://" } else { "" };
        let url = format!("{scheme}alice:Zq1{}Zq2@h:1", mix());
        let line = format!("error {} {url} {}", mix(), mix());
        // `{"` marks embedded JSON, whose fields are not crossed (a documented limit).
        if !line.contains("{\"") {
            let out = redact_text(&line, None);
            assert!(
                !out.contains("Zq1") && !out.contains("Zq2"),
                "{line:?} -> {out:?}"
            );
        }
        if url.contains("{\"") {
            continue;
        }
        let json = serde_json::json!({ "a": url, "b": mix() }).to_string();
        let out = redact_text(&json, None);
        assert!(
            !out.contains("Zq1") && !out.contains("Zq2"),
            "{json} -> {out}"
        );
        serde_json::from_str::<serde_json::Value>(&out).expect(&json);
    }
    for _ in 0..20_000 {
        redact_text(&format!("{}{}{}", mix(), mix(), mix()), None);
    }
}

#[test]
fn address_cost_is_bounded() {
    // `head` + `unit` repeated + `tail`, each on lines of 64 KiB.
    let long = [
        ("a://u:", ",", "@h"),
        ("", "1:", "@h"),
        ("", "1:1", "@h"),
        ("", "a:1", "@h"),
        ("x@", "a:1", "@h"),
        // No `@` after the colons: every one of them is looked at.
        ("@ ", "1:", ""),
        ("@ ", "1:1", ""),
        ("@ ", "a:1", ""),
        ("x@y ", "a:", ""),
        ("@ a://u:", ",", ""),
        // The only `@` is out of reach: the costliest way to fail.
        ("", "1:", " x@h"),
        ("", "1:1", " x@h"),
        ("", "a:1", " x@h"),
        ("", "a://u:1,", " x@h"),
        // The only `@` can end nothing, so every colon runs every exception.
        ("", "1:1", "/@s/"),
        ("", "a:", "/@s/"),
        // Every scheme is looked at, also inside what an earlier name already took.
        ("x:y ", "a://b:c@", "h"),
        // Encoded schemes without an end between them.
        ("%40 ", "%3a%2f%2f", ""),
    ];
    for (head, unit, tail) in long {
        let body = unit.repeat((64 * 1024 - 16) / unit.len());
        let text = format!("{head}{body}{tail}\n").repeat(16);
        let start = std::time::Instant::now();
        redact_text(&text, None);
        let spent = start.elapsed();
        println!("{head}{unit:?}…{tail}: 1 MiB in {spent:?}");
        assert!(spent.as_secs() < 10, "{head}{unit:?}{tail}: {spent:?}");
    }
    for unit in [
        "a:b @x.com ",
        "a://",
        "a:",
        "@",
        "a:b@",
        "x:y@h http://",
        "{\"a:\",",
        "1:",
    ] {
        let line = unit.repeat(64 * 1024 / unit.len());
        let text = format!("{line}\n").repeat(16);
        let start = std::time::Instant::now();
        redact_text(&text, None);
        let spent = start.elapsed();
        println!("{unit:?}: 1 MiB in {spent:?}");
        assert!(spent.as_secs() < 10, "{unit:?}: {spent:?}");
    }
}

/// Review of ca0fcba: four ways a password still came out. `Zq` marks what must be hidden.
#[test]
fn review_bypasses() {
    let mut leaks = Vec::new();
    for line in [
        // 1: the address rule ran first and took the key away from the key rule.
        "password:P@Zq1w0rd",
        "token:a@Zq1",
        "Cookie:sid=a@b; x=Zq1",
        "a:b Cookie: sid=1@h; x=Zq1",
        // 2: exceptions applied inside a URL.
        "postgres://u:Zq1Zq2==@postgres/db",
        // 3: a comma ended the authority.
        "http://first.last:Zq1,Zq2@host",
        "http://first.last:9021,Zq1@host",
        // 4: an e-mail user with a digit-first password read as host and port.
        "me@corp.com:8080Zq1@proxy",
        // Found by comparing with the redactor before #404.
        "secret: \\/Bearer |Bearer Zq1",
        "curl -H 'Authorization: Basic\n  u:Zq1'Zq2@h",
        "{\"m\":\"http://Zq1\\n@scope/\"}",
        "http://first.last:/Zq1@host",
        "http://alice:?Zq1@host",
    ] {
        let out = redact_text(line, None);
        if out.contains("Zq") {
            leaks.push(format!("{line} -> {out}"));
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
}

/// The reach of a password with a space: an `@` 127 bytes from the colon ends it, one at 128
/// does not, also behind an `@` that is part of a name.
#[test]
fn the_reach_of_a_spaced_password_is_exact() {
    let at = |head: &str, offset: usize| {
        let colon = head.find(':').unwrap();
        format!("{head}{}@h", "x".repeat(colon + offset - head.len()))
    };
    assert_eq!(redact_text(&at("u:Zq ", 127), None), "[REDACTED]@h");
    for line in [at("u:Zq ", 128), at("u:Zq /@s/ ", 128)] {
        assert_eq!(redact_text(&line, None), line);
    }
    // A second `@` at 128, beyond a space, is out of reach too.
    let line = at("u:Zq a@b ", 128);
    assert!(
        redact_text(&line, None).starts_with("[REDACTED]@b x"),
        "{line}"
    );
}

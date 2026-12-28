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
}

fn cases() -> Cases {
    serde_json::from_str(include_str!(
        "../../../../scripts/support/userinfo_cases.json"
    ))
    .unwrap()
}

#[test]
fn what_is_not_a_password_stays_readable() {
    for line in cases().keep {
        let out = redact_text(&line, None);
        // A JSON line is written back by serde, which may reorder its keys.
        match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(value) => assert_eq!(
                serde_json::from_str::<serde_json::Value>(&out).unwrap(),
                value
            ),
            Err(_) => assert_eq!(out, line),
        }
    }
}

#[test]
fn only_the_userinfo_is_masked() {
    for (input, want) in cases().mask {
        assert_eq!(redact_text(&input, None), want, "{input}");
    }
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

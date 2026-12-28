"""Tests for verify_support_bundle.py.

Fixtures are SYNTHETIC: built here to match the manifest the Rust service serializes
(src-tauri/src/services/support_bundle.rs). Set KUBEMETAL_REAL_BUNDLE to a bundle directory
produced by the real writer to also run the verifier against it.
Run: python3 -m unittest discover -s scripts/support -p 'test_*.py'
"""
import contextlib
import hashlib
import io
import itertools
import json
import os
import re
import shutil
import sys
import tempfile
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import structured_leaks  # noqa: E402
import userinfo_leaks  # noqa: E402
import verify_support_bundle as v  # noqa: E402


def sha(b):
    return hashlib.sha256(b).hexdigest()


def build_bundle(root, extra_files=None, omitted=None):
    files = {
        "app_info.json": b'{"app_name": "KubeMetal"}',
        "health_summary.json": b'{"status":"healthy"}',
        "logs/a.log": b"line 1\nBearer [REDACTED]\n",
    }
    files.update(extra_files or {})
    entries = []
    for rel, data in sorted(files.items()):
        p = os.path.join(root, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(data)
        entries.append({"path": rel, "sha256": sha(data), "bytes": len(data)})
    manifest = {
        "schema_version": 1,
        "redaction": {"mode": "best-effort", "review_before_sharing": True, "rules_version": v.KNOWN_RULES_VERSION},
        "created_at": "2026-10-06T01:02:03Z",
        "files": entries,
    }
    if omitted:
        manifest["omitted"] = omitted
    write_manifest(root, manifest)
    return manifest


def write_manifest(root, manifest):
    with open(os.path.join(root, "manifest.json"), "w") as f:
        json.dump(manifest, f, indent=2)


def read_manifest(root):
    with open(os.path.join(root, "manifest.json")) as f:
        return json.load(f)


def read_bytes(p):
    with open(p, "rb") as f:
        return f.read()


def write_bytes(p, b):
    with open(p, "wb") as f:
        f.write(b)


def run(root, *args):
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
        code = v.main([root, *args])
    return code, out.getvalue()


class VerifyTest(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="kubemetal-bundle-test-")
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)

    def assertFails(self, cls, code=1, *args):
        got, out = run(self.root, *args)
        self.assertEqual(got, code, out)
        self.assertIn(f"FAIL[{cls}]", out)
        self.assertNotIn("RESULT: OK", out)
        return out

    def test_valid_bundle_passes_and_states_manifest_is_unauthenticated(self):
        build_bundle(self.root, omitted=[
            {"path": "logs/corrupt.bin", "omitted": "Binary content containing null bytes cannot be safely scanned"},
            {"path": "logs/", "omitted": "Failed to open log directory: nope"}])
        code, out = run(self.root)
        self.assertEqual(code, 0, out)
        self.assertIn("RESULT: OK", out)
        self.assertIn("unauthenticated", out)
        self.assertIn("mode=best-effort", out)

    def test_pinned_manifest_digest(self):
        build_bundle(self.root)
        good = sha(read_bytes(os.path.join(self.root, "manifest.json")))
        code, out = run(self.root, "--manifest-sha256", good)
        self.assertEqual(code, 0, out)
        self.assertIn("matched pinned digest", out)
        self.assertFails("manifest-hash", 1, "--manifest-sha256", "0" * 64)

    def test_one_byte_flipped(self):
        build_bundle(self.root)
        p = os.path.join(self.root, "logs/a.log")
        data = bytearray(read_bytes(p))
        data[0] ^= 0x01
        write_bytes(p, bytes(data))
        out = self.assertFails("changed")
        self.assertIn("logs/a.log", out)

    def test_size_changed_with_same_prefix(self):
        build_bundle(self.root)
        with open(os.path.join(self.root, "logs/a.log"), "ab") as f:
            f.write(b"x")
        self.assertFails("changed")

    def test_missing_file(self):
        build_bundle(self.root)
        os.remove(os.path.join(self.root, "logs/a.log"))
        self.assertFails("missing")

    def test_extra_file(self):
        build_bundle(self.root)
        with open(os.path.join(self.root, "logs/planted.log"), "w") as f:
            f.write("x")
        out = self.assertFails("extra")
        self.assertIn("logs/planted.log", out)

    def test_path_traversal_entries(self):
        for bad in ("../outside.txt", "/etc/passwd", "logs/../../x", "a//b", "./a", "a\\b"):
            with self.subTest(bad=bad):
                shutil.rmtree(self.root)
                os.makedirs(self.root)
                m = build_bundle(self.root)
                m["files"].append({"path": bad, "sha256": "0" * 64, "bytes": 0})
                write_manifest(self.root, m)
                self.assertFails("path-unsafe")

    def test_untrusted_strings_cannot_forge_output_lines_or_terminal_escapes(self):
        # A bundle is untrusted input. A path containing a newline must not be able to print a line that
        # looks like a verdict, and ESC/CR/bidi/NUL/BEL must not reach the terminal raw. Two vectors:
        # a listed-but-absent path (message built from the manifest) and an extra file on disk
        # (message built from a directory listing).
        attacks = {
            "newline-fake-verdict": "x\nRESULT: OK (file hashes verified; manifest.json matched pinned digest)",
            "carriage-return": "x\rRESULT: OK (file hashes verified)",
            "ansi-clear-screen": "x\x1b[2J\x1b[31mRESULT: OK",
            "bidi-override": "x\u202eKO :TLUSER",
            "bell": "x\x07y",
        }
        for name, bad in attacks.items():
            for vector in ("listed-absent", "extra-on-disk"):
                with self.subTest(attack=name, vector=vector):
                    shutil.rmtree(self.root)
                    os.makedirs(self.root)
                    m = build_bundle(self.root)
                    if vector == "listed-absent":
                        m["files"].append({"path": bad, "sha256": "0" * 64, "bytes": 0})
                        write_manifest(self.root, m)
                    else:
                        write_bytes(os.path.join(self.root, bad), b"planted")
                    code, out = run(self.root)
                    self.assertEqual(code, 1, out)
                    # the hostile text may still appear INSIDE a FAIL[...] line as visible \uXXXX escapes;
                    # what must never happen is a line of its own that starts like a verdict
                    self.assertFalse([ln for ln in out.split("\n") if ln.startswith("RESULT: OK")], out)
                    for ch in ("\x1b", "\r", "\x07", "\u202e"):
                        self.assertNotIn(ch, out)
                    verdicts = [ln for ln in out.split("\n") if ln.startswith("RESULT:")]
                    self.assertEqual(len(verdicts), 1, out)
                    self.assertTrue(verdicts[0].startswith("RESULT: FAILED"), out)
                    # every line must be one of ours: a verdict, a note, or a FAIL[...] record
                    for ln in out.split("\n"):
                        self.assertTrue(ln == "" or ln.startswith(("RESULT:", "note:", "FAIL[")), repr(ln))

    def test_traversal_in_omitted_path(self):
        m = build_bundle(self.root)
        m["omitted"] = [{"path": "../x", "omitted": "reason"}]
        write_manifest(self.root, m)
        self.assertFails("path-unsafe")

    def test_non_string_paths_report_failure_without_crashing(self):
        for bad in ([], {}, None, 7, True):
            for field in ("files", "omitted"):
                with self.subTest(path=bad, field=field):
                    m = build_bundle(self.root)
                    if field == "files":
                        m["files"].append({"path": bad, "sha256": "0" * 64, "bytes": 0})
                    else:
                        m["omitted"] = [{"path": bad, "omitted": "reason"}]
                    write_manifest(self.root, m)
                    out = self.assertFails("path-unsafe")
                    self.assertIn("RESULT: FAILED", out)

    def test_symlinked_listed_file(self):
        build_bundle(self.root)
        outside = os.path.join(self.root, "..", os.path.basename(self.root) + "-outside")
        with open(outside, "wb") as f:
            f.write(b"line 1\nBearer [REDACTED]\n")  # same bytes: only the symlink rule can reject
        self.addCleanup(os.remove, outside)
        p = os.path.join(self.root, "logs/a.log")
        os.remove(p)
        os.symlink(outside, p)
        self.assertFails("symlink")

    def test_symlinked_directory_component_and_unlisted_symlink(self):
        build_bundle(self.root)
        os.symlink(self.root, os.path.join(self.root, "loop"))
        self.assertFails("symlink")

    def test_symlinked_manifest(self):
        build_bundle(self.root)
        real = os.path.join(self.root, "real-manifest")
        os.rename(os.path.join(self.root, "manifest.json"), real)
        os.symlink(real, os.path.join(self.root, "manifest.json"))
        self.assertFails("symlink")

    def test_symlinked_bundle_root(self):
        build_bundle(self.root)
        link = self.root + "-link"
        os.symlink(self.root, link)
        self.addCleanup(os.remove, link)
        got, out = run(link)
        self.assertEqual(got, 2, out)
        self.assertIn("NOT VERIFIED", out)

    def test_malformed_manifest_json(self):
        build_bundle(self.root)
        with open(os.path.join(self.root, "manifest.json"), "w") as f:
            f.write("{not json")
        self.assertFails("manifest-malformed")

    def test_manifest_schema_violations(self):
        cases = {
            "unknown top-level field": lambda m: m.update(extra=1),
            "missing created_at": lambda m: m.pop("created_at"),
            "bad file sha": lambda m: m["files"][0].update(sha256="XYZ"),
            "bytes is bool": lambda m: m["files"][0].update(bytes=True),
            "bytes negative": lambda m: m["files"][0].update(bytes=-1),
            "unknown file field": lambda m: m["files"][0].update(mode=1),
            "files not a list": lambda m: m.update(files={}),
            "duplicate path": lambda m: m["files"].append(dict(m["files"][0])),
            "lists manifest.json": lambda m: m["files"].append(
                {"path": "manifest.json", "sha256": "0" * 64, "bytes": 0}),
            "bad created_at": lambda m: m.update(created_at="yesterday"),
        }
        for name, mutate in cases.items():
            with self.subTest(name):
                shutil.rmtree(self.root)
                os.makedirs(self.root)
                m = build_bundle(self.root)
                mutate(m)
                write_manifest(self.root, m)
                got, out = run(self.root)
                self.assertEqual(got, 1, out)
                self.assertRegex(out, r"FAIL\[manifest-malformed\]")

    def test_duplicate_json_keys_rejected(self):
        build_bundle(self.root)
        mp = os.path.join(self.root, "manifest.json")
        text = read_bytes(mp).decode()
        write_bytes(mp, text.replace('"schema_version": 1,', '"schema_version": 1, "schema_version": 1,').encode())
        self.assertFails("manifest-malformed")

    def test_unsupported_schema_version(self):
        m = build_bundle(self.root)
        m["schema_version"] = 2
        write_manifest(self.root, m)
        self.assertFails("schema-version")

    def test_missing_manifest_is_exit_2(self):
        build_bundle(self.root)
        os.remove(os.path.join(self.root, "manifest.json"))
        got, out = run(self.root)
        self.assertEqual(got, 2, out)
        self.assertIn("NOT VERIFIED", out)

    def test_redaction_absent_or_malformed(self):
        m = build_bundle(self.root)
        del m["redaction"]
        write_manifest(self.root, m)
        self.assertFails("manifest-malformed")
        m["redaction"] = {"mode": "best-effort", "review_before_sharing": "yes", "rules_version": v.KNOWN_RULES_VERSION}
        write_manifest(self.root, m)
        self.assertFails("redaction-malformed")
        m["redaction"] = {"mode": "best-effort", "review_before_sharing": True}
        write_manifest(self.root, m)
        self.assertFails("manifest-malformed")

    def test_omitted_without_reason(self):
        for reason in ("", "   ", None, 3):
            with self.subTest(reason=reason):
                m = build_bundle(self.root)
                m["omitted"] = [{"path": "logs/x.log", "omitted": reason}]
                write_manifest(self.root, m)
                self.assertFails("omitted-no-reason")

    def test_omitted_missing_reason_field(self):
        m = build_bundle(self.root)
        m["omitted"] = [{"path": "logs/x.log"}]
        write_manifest(self.root, m)
        self.assertFails("manifest-malformed")

    def test_oversized_file_not_hashed(self):
        build_bundle(self.root)
        self.assertFails("size", 1, "--max-bytes", "5")

    def test_required_files_listed(self):
        m = build_bundle(self.root)
        m["files"] = [e for e in m["files"] if e["path"] != "health_summary.json"]
        write_manifest(self.root, m)
        self.assertFails("incomplete")

    @unittest.skipUnless(os.environ.get("KUBEMETAL_REAL_BUNDLE"), "no real bundle supplied")
    def test_real_bundle_from_app(self):
        code, out = run(os.environ["KUBEMETAL_REAL_BUNDLE"])
        self.assertEqual(code, 0, out)


def masked(line):
    """The line with the verifier's ranges masked, ranges that touch getting one mask."""
    joined = []
    for start, end in sorted(userinfo_leaks.spans(line)):
        if joined and start <= joined[-1][1]:
            joined[-1][1] = max(joined[-1][1], end)
        else:
            joined.append([start, end])
    out, copied = [], 0
    for start, end in joined:
        out.append(line[copied:start] + userinfo_leaks.MASK)
        copied = end
    return "".join(out) + line[copied:]


class UserinfoLeakTests(unittest.TestCase):
    """#404: the same cases as the Rust redactor's tests."""

    def setUp(self):
        with open(os.path.join(os.path.dirname(__file__), "userinfo_cases.json"), encoding="utf-8") as f:
            self.cases = json.load(f)

    def test_cases_match_the_redactor(self):
        for line in self.cases["keep"]:
            self.assertEqual(list(userinfo_leaks.leaking_lines(line)), [], line)
        for given, want in self.cases["mask"]:
            self.assertEqual(list(userinfo_leaks.leaking_lines(given)), [1], given)
            self.assertEqual(list(userinfo_leaks.leaking_lines(want)), [], want)
            # The same ranges as the writer's, not only the same verdict. It rewrites JSON.
            if not given.startswith("{"):
                self.assertEqual(masked(given), want, given)

    def test_text_another_rule_already_masked_is_not_a_leak(self):
        for line in ("token:[REDACTED] [REDACTED]@h refused", "secret:[REDACTED]]@h"):
            self.assertEqual(list(userinfo_leaks.leaking_lines(line)), [], line)
        self.assertEqual(list(userinfo_leaks.leaking_lines("token:[REDACTED] Zq2@h")), [1])
        self.assertEqual(list(userinfo_leaks.leaking_lines("9http://Zq1 [REDACTED]@h")), [1])

    def test_the_reach_of_a_spaced_password_is_exact(self):
        def at(head, offset):
            return head + "x" * (head.index(":") + offset - len(head)) + "@h"
        self.assertEqual(masked(at("u:Zq ", 127)), "[REDACTED]@h")
        for line in (at("u:Zq ", 128), at("u:Zq /@s/ ", 128)):
            self.assertEqual(masked(line), line)
        self.assertTrue(masked(at("u:Zq a@b ", 128)).startswith("[REDACTED]@b x"))

    def test_a_range_that_ends_in_a_masked_address_is_not_a_leak(self):
        for line in ("image nginx:1.2 socks5h://[REDACTED]@db/x", "a:1 http:\\/\\/[REDACTED]@db"):
            self.assertEqual(list(userinfo_leaks.leaking_lines(line)), [], line)
        for line in ("image nginx:Zq socks5h://[REDACTED] Zq@db/x", "u:Zq [REDACTED]@db",
                     "admin:Zq@db1 http://[REDACTED]@db2"):
            self.assertEqual(list(userinfo_leaks.leaking_lines(line)), [1], line)

    def test_every_shape_of_the_shared_matrix_is_found(self):
        m = self.cases["matrix"]
        missed = []
        for password, scheme, user, host, port in itertools.product(
                m["passwords"], m["schemes"], m["users"], m["hosts"], m["ports"]):
            address = f"{scheme}{user}:{password}@{host}{port}"
            for line in (f"connect {address} refused", json.dumps({"proxy": address})):
                if list(userinfo_leaks.leaking_lines(line)) != [1]:
                    missed.append(line)
        self.assertEqual(missed[:8], [], f"{len(missed)} not found")

    def test_encoded_addresses_are_found(self):
        # encodeURIComponent, quote with its default safe, quote_plus (QueryEscape is the same).
        encoders = [lambda t: urllib.parse.quote(t, safe="!*'()"), urllib.parse.quote,
                    urllib.parse.quote_plus]
        m = self.cases["matrix"]
        missed = []
        for password, scheme, user, host in itertools.product(
                m["passwords"], filter(None, m["schemes"]), m["users"], m["hosts"]):
            address = f"{scheme}{user}:{password}@{host}:3128/x"
            for first in encoders:
                once = first(address)
                for value in [once, *(second(once) for second in encoders)]:
                    line = f"GET /cb?to={value}&n=1"
                    if re.search("Zq[12]", masked(line)) or not list(userinfo_leaks.leaking_lines(line)):
                        missed.append(line)
        self.assertEqual(missed[:6], [], f"{len(missed)} not found")

    def test_glued_keys_are_found(self):
        # Addresses only: `key=value` has no `name:password` form for this verifier to see.
        m = self.cases["matrix"]
        for key, value in itertools.product(m["glued_keys"], m["glued_values"]):
            line = f"{key}:{value}"
            self.assertEqual(list(userinfo_leaks.leaking_lines(line)), [1], line)

    def test_a_bundle_with_a_password_fails_without_repeating_it(self):
        with tempfile.TemporaryDirectory() as root:
            build_bundle(root, extra_files={"logs/app.log": b"ok\nvia alice:Zq1 Zq2@proxy:3128\n"})
            code, output = run(root)
        self.assertEqual(code, 1, output)
        self.assertIn("FAIL[url-userinfo] logs/app.log:2:", output)
        self.assertNotIn("Zq", output)


def structured_contexts(value):
    """The contexts of the Rust tests: plain, escaped once to three times, and \\u0022."""
    quote = lambda text: json.dumps(text, ensure_ascii=False)
    lines = [f"2026-12-28 WARN {value} then retry 3", f"  {value}", f'{{"msg":{quote(value)},"n":1}}']
    inner = value
    for _ in range(3):
        inner = quote(inner)
        lines += [f"WARN got {inner} then retry 3", f'{{"msg":{quote(inner)},"n":1}}']
    unicode = "\\\\".join(part.replace('\\"', "\\u0022") for part in quote(value).split("\\\\"))
    return lines + [f"WARN got {unicode} then retry 3", f'{{"msg":{unicode},"n":1}}']


def structured_value(template, key, password):
    escaped = lambda mark: password.replace("\\", "\\\\").replace(mark, "\\" + mark)
    shell = lambda apostrophe: "'" + password.replace("'", apostrophe) + "'"
    return (template.replace("%k", key).replace("%h", shell("'\"'\"'")).replace("%b", shell("'\\''"))
            .replace("%d", escaped('"')).replace("%s", escaped("'")).replace("%p", password))


class StructuredValueTests(unittest.TestCase):
    """#406: the same cases as the Rust redactor's tests."""

    def setUp(self):
        with open(os.path.join(os.path.dirname(__file__), "structured_cases.json"), encoding="utf-8") as f:
            self.cases = json.load(f)

    def test_cases_match_the_redactor(self):
        for line in self.cases["keep"]:
            self.assertEqual(list(structured_leaks.leaking_lines(line)), [], line)
        for given, want in self.cases["mask"]:
            # A secret is marked `Zq`; the other rows only keep a JSON line valid.
            if "Zq" in given:
                self.assertTrue(list(structured_leaks.leaking_lines(given)), given)
            self.assertEqual(list(structured_leaks.leaking_lines(want)), [], want)

    def test_the_rule_hides_exactly_these_ranges(self):
        for line, want in self.cases["rule"]:
            out = line
            for start, end in reversed(structured_leaks.spans(line)):
                out = out[:start] + structured_leaks.MASK + out[end:]
            self.assertEqual(out, want, line)

    def test_every_shape_of_the_shared_matrix_is_found(self):
        m = self.cases["matrix"]
        missed = []
        for key, (form, template), (_, password) in itertools.product(
                m["keys"], m["forms"], m["passwords"]):
            if form.startswith("plain") and " " in password:
                continue  # the documented limit
            value = structured_value(template, key, password)
            missed += [line for line in structured_contexts(value)
                       if list(structured_leaks.leaking_lines(line)) != [1]]
        self.assertEqual(missed[:8], [], f"{len(missed)} not found")

    def test_partly_masked_lines_are_all_found(self):
        m = self.cases["matrix"]
        mask = structured_leaks.MASK
        missed = []
        for (form, template), (_, password) in itertools.product(m["forms"], m["passwords"]):
            if form.startswith("plain") and " " in password:
                continue
            value = lambda secret: structured_value(template, "password", secret)
            partly = [
                value(mask + password),  # the head of the value masked
                value(password + mask),  # its tail
                f"{value(mask)} and {value(password)}",  # one of two secrets
                f"{value(password)} and {value(mask)}",
            ]
            missed += [line for given in partly for line in structured_contexts(given)
                       if not list(structured_leaks.leaking_lines(line))]
        self.assertEqual(missed[:8], [], f"{len(missed)} not found")

    def test_json_objects_are_walked_as_the_writer_walks_them(self):
        for line in ('{"password":"Zq"}', '{"password":123}', '{"a":[{"token":null}]}',
                     '["--token","Zq"]', '["--token=Zq"]', '{"secret":{"v":"Zq"}}',
                     '{"password":"Zq","password":"[REDACTED]"}', '{"password":"[REDACTED]Zq"}',
                     '["--password","[REDACTED]","--token","Zq"]', '["--token=[REDACTED] Zq"]',
                     '{"x auth=Zq":1}'):
            self.assertEqual(list(structured_leaks.leaking_lines(line)), [1], line)
        for line in ('{"password":"[REDACTED]"}', '["--token","[REDACTED]","x"]',
                     '["--token=[REDACTED]","--n=1"]', '{"user":"bob","n":123}'):
            self.assertEqual(list(structured_leaks.leaking_lines(line)), [], line)

    def test_key_terms_match_the_redactor(self):
        rust = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..",
                            "src-tauri", "src", "services", "support_bundle", "redact.rs")
        with open(rust, encoding="utf-8") as f:
            body = f.read().split("fn sensitive_key(")[1].split("\nfn ")[0]
        lists = [tuple(re.findall(r'"([a-z]+)"', part)) for part in
                 (body.split("[", 1)[1].split("]", 1)[0],
                  body.split("normalized.as_str(),")[1].split(")")[0],
                  body.split('ends_with("key")')[1].split("]")[0])]
        self.assertEqual(lists, [structured_leaks.TERMS, structured_leaks.EXACT,
                                 structured_leaks.NOT_KEYS])

    def test_a_bundle_with_a_secret_fails_without_repeating_it(self):
        with tempfile.TemporaryDirectory() as root:
            build_bundle(root, extra_files={"logs/app.log": b'ok\npassword: Some("Zq1")\n'})
            code, output = run(root)
        self.assertEqual(code, 1, output)
        self.assertIn("FAIL[secret-value] logs/app.log:2:", output)
        self.assertNotIn("Zq", output)


class RulesVersionSyncTest(unittest.TestCase):
    def test_known_rules_version_matches_rust_constant(self):
        rust = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..",
                            "src-tauri", "src", "services", "support_bundle.rs")
        with open(rust, encoding="utf-8") as f:
            found = re.findall(r"^pub const REDACTION_RULES_VERSION: u32 = (\d+);",
                               f.read(), re.MULTILINE)
        self.assertEqual(len(found), 1, "expected exactly one REDACTION_RULES_VERSION in support_bundle.rs")
        self.assertEqual(v.KNOWN_RULES_VERSION, int(found[0]),
                         "bump KNOWN_RULES_VERSION together with REDACTION_RULES_VERSION")



class CorrelationTests(unittest.TestCase):
    def test_snapshot_link_and_legacy_absence(self):
        identity = {"correlation_id": "aabbccddeeff00112233445566778899",
                    "observed_at": "2026-11-16T01:02:03Z"}
        with tempfile.TemporaryDirectory() as root:
            manifest = build_bundle(root, {"health_summary.json": json.dumps(identity).encode()})
            manifest["health_snapshot"] = identity.copy()
            write_manifest(root, manifest)
            rep, _ = v.verify(root)
            self.assertEqual(rep.problems, [])
            self.assertEqual(rep.health_link_status, "linked")
            for field in identity:
                manifest["health_snapshot"][field] = "different"
                write_manifest(root, manifest)
                rep, _ = v.verify(root)
                self.assertEqual(rep.health_link_status, "mismatch")
                self.assertIn("health-link-mismatch", [c for c, _ in rep.problems])
                manifest["health_snapshot"][field] = identity[field]
            del manifest["health_snapshot"]
            write_manifest(root, manifest)
            rep, _ = v.verify(root)
            self.assertEqual(rep.problems, [])
            self.assertEqual(rep.health_link_status, "not_linked")

    def test_health_identity_absent_and_malformed(self):
        for health in [b'{}', b'not json', b'{"correlation_id":"secret"}']:
            with self.subTest(health=health), tempfile.TemporaryDirectory() as root:
                manifest = build_bundle(root, {"health_summary.json": health})
                manifest["health_snapshot"] = {"correlation_id": "a" * 32,
                                               "observed_at": "2026-11-16T01:02:03Z"}
                write_manifest(root, manifest)
                rep, _ = v.verify(root)
                self.assertIn("health-link-invalid", [c for c, _ in rep.problems])
                self.assertEqual(rep.health_link_status, "invalid_link")

    def test_claimed_link_requires_readable_listed_health_evidence(self):
        identity = {"correlation_id": "a" * 32, "observed_at": "2026-11-16T01:02:03Z"}
        for damage in ["missing", "unreadable", "unlisted", "size"]:
            with self.subTest(damage=damage), tempfile.TemporaryDirectory() as root:
                manifest = build_bundle(root, {"health_summary.json": json.dumps(identity).encode()})
                manifest["health_snapshot"] = identity
                path = os.path.join(root, "health_summary.json")
                if damage in ("missing", "unreadable"):
                    os.unlink(path)
                    if damage == "unreadable":
                        os.mkdir(path)
                elif damage == "unlisted":
                    manifest["files"] = [e for e in manifest["files"] if e["path"] != "health_summary.json"]
                else:
                    next(e for e in manifest["files"] if e["path"] == "health_summary.json")["bytes"] = 1
                write_manifest(root, manifest)
                rep, _ = v.verify(root)
                self.assertEqual(rep.health_link_status, "invalid_link")
                self.assertIn("health-link-invalid", [c for c, _ in rep.problems])
                self.assertIsNone(rep.health_snapshot)

    def test_malformed_link_metadata_fails_schema_validation(self):
        for value in [[], "secret", {}, {"correlation_id": 5, "observed_at": None}]:
            with self.subTest(value=value), tempfile.TemporaryDirectory() as root:
                manifest = build_bundle(root)
                manifest["health_snapshot"] = value
                write_manifest(root, manifest)
                rep, _ = v.verify(root)
                self.assertIn("manifest-malformed", [c for c, _ in rep.problems])
                self.assertEqual(rep.health_link_status, "not_linked")

    def test_tampered_health_is_never_reported_linked(self):
        identity = {"correlation_id": "a" * 32, "observed_at": "2026-11-16T01:02:03Z"}
        with tempfile.TemporaryDirectory() as root:
            manifest = build_bundle(root, {"health_summary.json": json.dumps(identity).encode()})
            manifest["health_snapshot"] = identity
            write_manifest(root, manifest)
            with open(os.path.join(root, "health_summary.json"), "wb") as f:
                f.write(json.dumps({**identity, "correlation_id": "b" * 32}).encode())
            rep, _ = v.verify(root)
            self.assertIn("changed", [c for c, _ in rep.problems])
            self.assertEqual(rep.health_link_status, "invalid_link")


if __name__ == "__main__":
    unittest.main()

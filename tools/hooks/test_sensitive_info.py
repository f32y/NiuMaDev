#!/usr/bin/env python3
"""Unit tests for tools/hooks/sensitive_info.py."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

HOOKS_DIR = Path(__file__).resolve().parent
if str(HOOKS_DIR) not in sys.path:
    sys.path.insert(0, str(HOOKS_DIR))

import sensitive_info as mod  # noqa: E402

EMPTY_CONTEXT = mod.ScanContext()


def make_entry(
    text: str, file_path: str = "crates/app/src/sample.rs", line: int = 1
) -> mod.TextEntry:
    return mod.TextEntry(file_path=file_path, line=line, text=text)


class SensitiveInfoTests(unittest.TestCase):
    def test_blocks_sensitive_filenames_while_allowing_examples_and_source(self) -> None:
        blocked = mod.check_sensitive_file_paths(
            [
                ".env",
                "apps/.env.local",
                "certs/server.pem",
                "apple/AuthKey.p8",
                "signing/cert.p12",
                "ssh/id_ed25519",
                ".dev.vars",
                "mobile/ios/Config/Local.xcconfig",
                ".secrets/token.txt",
                "mobile/GoogleService-Info.plist",
            ]
        )
        self.assertEqual(len(blocked), 10)

        allowed = mod.check_sensitive_file_paths(
            [
                ".env.example",
                ".env.template",
                "mobile/ios/Config/Local.xcconfig.example",
                "crates/storage/src/secret_cipher.rs",
            ]
        )
        self.assertEqual(allowed, [])

    def test_skips_vendored_trees_lockfiles_and_binaries(self) -> None:
        self.assertTrue(mod.should_scan_file_content("crates/app/src/main.rs"))
        self.assertTrue(
            mod.should_scan_file_content("crates/remote_core/tests/noise_ik.json")
        )
        self.assertFalse(
            mod.should_scan_file_content("third_party/libghostty-vt-sys/foo.c")
        )
        self.assertFalse(mod.should_scan_file_content("Cargo.lock"))
        self.assertFalse(mod.should_scan_file_content("pnpm-lock.yaml"))
        self.assertFalse(mod.should_scan_file_content("assets/app-icon.png"))
        self.assertFalse(mod.should_scan_file_content("lib/sample.a"))
        self.assertFalse(mod.should_scan_file_content("lib/sample.lib"))

    def test_parses_only_added_lines_with_exact_line_numbers(self) -> None:
        diff = "\n".join(
            [
                "diff --git a/src/a.rs b/src/a.rs",
                "--- a/src/a.rs",
                "+++ b/src/a.rs",
                "@@ -4,1 +10,2 @@",
                "-let old_line = 1;",
                "+let first_added = 1;",
                "+let second_added = 2;",
                "diff --git a/src/removed.rs b/src/removed.rs",
                "--- a/src/removed.rs",
                "+++ /dev/null",
                "@@ -1,1 +0,0 @@",
                "-removed",
            ]
        )
        self.assertEqual(
            mod.parse_staged_added_lines(diff),
            [
                mod.TextEntry(
                    file_path="src/a.rs", line=10, text="let first_added = 1;"
                ),
                mod.TextEntry(
                    file_path="src/a.rs", line=11, text="let second_added = 2;"
                ),
            ],
        )

    def test_strips_git_comments_and_scissors_from_commit_messages(self) -> None:
        message = "\n".join(
            [
                "feat(remote): update transport",
                "",
                "Add retry backoff.",
                "# Please enter the commit message",
                "# ------------------------ >8 ------------------------",
                "diff --git a/foo b/foo",
                "+secret line below cut marker",
            ]
        )
        self.assertEqual(
            mod.strip_commit_message_comments(message),
            [
                mod.TextEntry(
                    file_path="COMMIT_EDITMSG",
                    line=1,
                    text="feat(remote): update transport",
                ),
                mod.TextEntry(file_path="COMMIT_EDITMSG", line=2, text=""),
                mod.TextEntry(
                    file_path="COMMIT_EDITMSG", line=3, text="Add retry backoff."
                ),
            ],
        )

    def test_detects_keys_tokens_jwts_url_credentials_and_cloudflare_ids(self) -> None:
        private_key_line = " ".join(["-----BEGIN", "RSA PRIVATE KEY-----"])
        github_token = "_".join(["ghp", "1234567890abcdef1234567890abcdef1234"])
        anthropic_token = "-".join(["sk", "ant", "api03", "abcdefghijklmnop123456"])
        aws_key = "".join(["AKIA", "IOSFODNN7EXAMPLE"])
        jwt = ".".join(
            [
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
                "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
                "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            ]
        )
        basic_auth_url = "".join(
            ["https://", "admin", ":", "s3cr3tp4ss", "@internal.example"]
        )
        cf_id = f'account_id = "{"a1b2c3d4" * 4}"'

        findings = mod.scan_entries(
            [
                make_entry(private_key_line, "src/a.rs", 1),
                make_entry(f'let t = "{github_token}";', "src/a.rs", 2),
                make_entry(f'let k = "{anthropic_token}";', "src/a.rs", 3),
                make_entry(f'let aws = "{aws_key}";', "src/a.rs", 4),
                make_entry(f'let j = "{jwt}";', "src/a.rs", 5),
                make_entry(f'let u = "{basic_auth_url}";', "src/a.rs", 6),
                make_entry(cf_id, "wrangler.toml", 7),
            ],
            EMPTY_CONTEXT,
        )
        self.assertEqual(
            [item.rule for item in findings],
            [
                "private-key",
                "secret-token",
                "secret-token",
                "secret-token",
                "secret-token",
                "url-credentials",
                "cloudflare-id",
            ],
        )

        safe = mod.scan_entries(
            [
                make_entry('let token = "sk-ant-super-secret";'),
                make_entry('let tpl = "https://${USER}:${PASS}@example.com";'),
            ],
            EMPTY_CONTEXT,
        )
        self.assertEqual(safe, [])

    def test_blocks_public_ipv4_while_allowing_private_loopback_rfc5737_and_versions(
        self,
    ) -> None:
        self.assertTrue(mod.is_allowed_ipv4(127, 0, 0))
        self.assertTrue(mod.is_allowed_ipv4(10, 0, 0))
        self.assertTrue(mod.is_allowed_ipv4(172, 16, 0))
        self.assertTrue(mod.is_allowed_ipv4(192, 168, 1))
        self.assertTrue(mod.is_allowed_ipv4(192, 0, 2))
        self.assertTrue(mod.is_allowed_ipv4(198, 51, 100))
        self.assertTrue(mod.is_allowed_ipv4(203, 0, 113))
        self.assertTrue(mod.is_allowed_ipv4(198, 18, 0))
        self.assertFalse(mod.is_allowed_ipv4(198, 51, 101))

        public_ip = ".".join(["198", "51", "101", "42"])
        findings = mod.scan_entries(
            [make_entry(f'let host = "{public_ip}:47470";')], EMPTY_CONTEXT
        )
        self.assertEqual(len(findings), 1)
        self.assertEqual(findings[0].rule, "public-ip")

        svg_coords = ".".join(["3", "5", "7", "7"])
        safe = mod.scan_entries(
            [
                make_entry('let local = "127.0.0.1:8787";'),
                make_entry('let lan = "192.168.1.42:47470";'),
                make_entry('let doc = "198.51.100.7:47470";'),
                make_entry("// RFC 8410 X25519 (OID 1.3.101.110)"),
                make_entry('let tag = "v1.2.0.1";'),
                make_entry(f'<path d="M1 2 {svg_coords} 8" />', "assets/icon.svg", 1),
            ],
            EMPTY_CONTEXT,
        )
        self.assertEqual(safe, [])

    def test_blocks_personal_profiles_and_non_generic_windows_drives(self) -> None:
        win_user = "\\".join(["C:", "Users", "jdoe", "repo"])
        mac_user = "/".join(["", "Users", "jdoe", "code"])
        non_generic_c = "\\".join(["C:", "Personal", "Notes"])
        other_drive = "\\".join(["E:", "unity", "proj", "trunk"])

        findings = mod.scan_entries(
            [
                make_entry(f'let a = "{win_user}";', "src/t.rs", 1),
                make_entry(f'let b = "{mac_user}";', "src/t.rs", 2),
                make_entry(f'let c = "{non_generic_c}";', "src/t.rs", 3),
                make_entry(f'let d = "{other_drive}";', "src/t.rs", 4),
            ],
            EMPTY_CONTEXT,
        )
        self.assertEqual(
            [item.rule for item in findings],
            [
                "personal-path:home-user",
                "personal-path:home-user",
                "personal-path:windows-drive",
                "personal-path:windows-drive",
            ],
        )

        safe = mod.scan_entries(
            [
                make_entry('let a = "C:\\\\Users\\\\alice\\\\.claude-work";'),
                make_entry('let b = "/Users/dev/project";'),
                make_entry('let c = "C:\\\\Projects\\\\NiuMaDev";'),
                make_entry('let d = "C:\\\\NodeJS\\\\node_modules\\\\pkg";'),
                make_entry('let e = "D:\\\\projects\\\\demo\\\\app";'),
                make_entry('let f = "C:\\\\Windows\\\\System32\\\\cmd.exe";'),
                make_entry("// Strips leading slash on /C:/... placeholders"),
            ],
            EMPTY_CONTEXT,
        )
        self.assertEqual(safe, [])

    def test_derives_dynamic_identity_and_local_deny_rules(self) -> None:
        fake_user = "".join(["j", "smith", "99"])
        fake_host = "-".join(["CORP", "WS", "42"])
        fake_parent = "/".join(["", "srv", "-".join(["my", "vault"])])
        fake_repo = "/".join([fake_parent, "NiuMaDev"])
        dynamic_rules = mod.build_dynamic_identity_rules(
            username=fake_user,
            hostname=fake_host,
            homedir="\\".join(["C:", "Users", fake_user]),
            repo_root=fake_repo,
        )

        secret_brand = " ".join(["Acme", "Secret", "Device"])
        deny_rules = mod.compile_deny_terms(
            [
                "# comment line",
                "",
                secret_brand,
                "re:internal-[0-9]{4}",
                "re:[invalid-regex",
            ]
        )

        context = mod.ScanContext(dynamic_rules=dynamic_rules, deny_rules=deny_rules)
        munged_path = "-".join(["C--Users", fake_user, "Temp"])
        findings = mod.scan_entries(
            [
                make_entry(f'path: "{munged_path}"', "src/a.rs", 1),
                make_entry(f'host: "{fake_host}"', "src/a.rs", 2),
                make_entry(f'cwd: "{fake_parent}/NiuMaDev"', "src/a.rs", 3),
                make_entry(f'deviceName: "{secret_brand}"', "src/a.rs", 4),
                make_entry('code: "internal-2048"', "src/a.rs", 5),
            ],
            context,
        )
        self.assertEqual(
            [item.rule for item in findings],
            [
                "local-identity:username",
                "local-identity:hostname",
                "local-identity:repo-parent",
                "local-deny-term",
                "local-deny-term",
            ],
        )

    def test_decodes_readable_hex_payloads_to_catch_hidden_data(self) -> None:
        secret_label = " ".join(["Private", "Owner", "Phone"])
        payload = json.dumps({"deviceName": secret_label, "platform": "ios"})
        payload_hex = payload.encode("utf-8").hex()
        context = mod.ScanContext(deny_rules=mod.compile_deny_terms([secret_label]))

        findings = mod.scan_entries(
            [
                make_entry(
                    f'"msg1PayloadHex": "{payload_hex}"',
                    "tests/remote-test-vectors/noise-ik.json",
                    9,
                )
            ],
            context,
        )
        self.assertEqual(len(findings), 1)
        self.assertEqual(findings[0].rule, "encoded-hex:local-deny-term")

    def test_redacts_sensitive_values_before_printing(self) -> None:
        self.assertEqual(mod.redact_match("short"), "****")
        self.assertEqual(mod.redact_match("abcdefghijklmnop"), "abcd...op")

    def test_commit_msg_mode_accepts_clean_message_and_rejects_public_ip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            clean_file = Path(tmp) / "clean.txt"
            clean_file.write_text("chore(hooks): add python scanner\n", encoding="utf-8")
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                code = mod.main(["sensitive_info.py", "--commit-msg", str(clean_file)])
            self.assertEqual(code, 0)
            self.assertEqual(stderr.getvalue(), "")

            bad_ip = ".".join(["198", "51", "101", "99"])
            bad_file = Path(tmp) / "bad.txt"
            bad_file.write_text(f"fix(net): dial {bad_ip}\n", encoding="utf-8")
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                code = mod.main(["sensitive_info.py", "--commit-msg", str(bad_file)])
            self.assertEqual(code, 1)
            self.assertIn("[public-ip]", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()

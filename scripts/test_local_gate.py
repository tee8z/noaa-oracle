"""Verify scripts/local-gate.sh scoping and fail-closed fallbacks without invoking Nix/Cargo."""

import os
from pathlib import Path
import shlex
import stat
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("local-gate.sh")
REPO_ROOT = SCRIPT.parent.parent

ORDER_UP_VARS = (
    "ORDER_UP_TIER",
    "ORDER_UP_PACKAGES",
    "ORDER_UP_CARGO_P_ARGS",
    "ORDER_UP_NEXTEST_FILTER",
    "ORDER_UP_CHANGED_FILES",
    "ORDER_UP_CRAP_SCOPE",
    "ORDER_UP_SCOPE_JSON",
    "LOCAL_GATE_DRY_RUN",
)

FMT_CMD = ["cargo", "fmt", "--all", "--check"]
NIX_EVAL_CMD = ["nix", "flake", "check", "--no-build", "--no-update-lock-file"]
FUZZ_CMD = [
    "nix",
    "develop",
    ".#fuzz",
    "--no-update-lock-file",
    "--command",
    "bash",
    "scripts/fuzz/fuzz.sh",
    "check",
]
FULL_CLIPPY = [
    "cargo",
    "clippy",
    "--locked",
    "--workspace",
    "--all-targets",
    "--",
    "-D",
    "warnings",
]
MACHETE_CMD = ["cargo", "machete", "--with-metadata"]
FULL_PROPTEST = [
    "env",
    "PROPTEST_CASES=256",
    "cargo",
    "test",
    "--locked",
    "--workspace",
    "--test",
    "properties",
]
FULL_NEXTEST = ["cargo", "nextest", "run", "--workspace", "--locked", "--no-tests=fail"]
FULL_DOCTEST = ["cargo", "test", "--workspace", "--locked", "--doc"]
UI_UNIT = ["bash", "-lc", "node --test e2e/unit/*.test.js"]
GATE_TESTS = ["python3", "-B", "-m", "unittest", "discover", "-s", "scripts", "-p", "test_local_gate.py", "-v"]


class LocalGateScopingTest(unittest.TestCase):
    def run_gate(self, *args, env_overrides=None, in_nix_shell=True, expect_rc=0):
        env = {k: v for k, v in os.environ.items() if k not in ORDER_UP_VARS}
        if in_nix_shell:
            env["IN_NIX_SHELL"] = "impure"
        else:
            env.pop("IN_NIX_SHELL", None)
        if env_overrides:
            env.update(env_overrides)
        proc = subprocess.run(
            ["bash", str(SCRIPT), "--dry-run", *args],
            cwd=REPO_ROOT,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(
            proc.returncode,
            expect_rc,
            f"local-gate.sh returned rc={proc.returncode} (expected {expect_rc})\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}",
        )
        cmds = [
            shlex.split(line.removeprefix("[dry-run] "))
            for line in proc.stdout.splitlines()
            if line.startswith("[dry-run] ")
        ]
        return proc.stdout, proc.stderr, cmds

    def test_standalone_runs_full_workspace_omnibus(self):
        _, _, cmds = self.run_gate()
        self.assertEqual(
            cmds,
            [
                FMT_CMD,
                NIX_EVAL_CMD,
                FUZZ_CMD,
                FULL_CLIPPY,
                MACHETE_CMD,
                FULL_PROPTEST,
                FULL_NEXTEST,
                FULL_DOCTEST,
                UI_UNIT,
                GATE_TESTS,
            ],
        )

    def test_full_scheduled_prerelease_extended_and_unknown_tiers_run_full_omnibus(self):
        for tier in ("full", "scheduled", "pre-release", "extended", "unknown-tier"):
            with self.subTest(tier=tier):
                _, _, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": tier,
                        "ORDER_UP_PACKAGES": "oracle",
                        "ORDER_UP_CARGO_P_ARGS": "-p oracle",
                        "ORDER_UP_NEXTEST_FILTER": "test(templates::)",
                        "ORDER_UP_CHANGED_FILES": "docs/quality.md",
                    }
                )
                self.assertEqual(
                    cmds,
                    [
                        FMT_CMD,
                        NIX_EVAL_CMD,
                        FUZZ_CMD,
                        FULL_CLIPPY,
                        MACHETE_CMD,
                        FULL_PROPTEST,
                        FULL_NEXTEST,
                        FULL_DOCTEST,
                        UI_UNIT,
                        GATE_TESTS,
                    ],
                )

    def test_daemon_change_scopes_to_daemon_and_oracle_rdep_and_skips_ui_and_nix(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "daemon oracle",
                "ORDER_UP_CARGO_P_ARGS": "-p daemon -p oracle",
                "ORDER_UP_CHANGED_FILES": "crates/daemon/src/backfill.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                FMT_CMD,
                FUZZ_CMD,
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "daemon",
                    "-p",
                    "oracle",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                MACHETE_CMD,
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "daemon",
                    "-p",
                    "oracle",
                    "--test",
                    "properties",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "daemon",
                    "-p",
                    "oracle",
                    "--no-tests=fail",
                ],
                ["cargo", "test", "--locked", "-p", "daemon", "-p", "oracle", "--doc"],
            ],
        )
        self.assertIn("nix-eval: skipping (no matching changed files)", stdout)
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)
        self.assertIn("gate-tests: skipping (no matching changed files)", stdout)

    def test_oracle_weather_change_scopes_to_weather_web_and_oracle_and_skips_ui_and_nix(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "oracle-weather oracle-web oracle",
                "ORDER_UP_CARGO_P_ARGS": "-p oracle-weather -p oracle-web -p oracle",
                "ORDER_UP_CHANGED_FILES": "crates/oracle-weather/src/weather_data.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                FMT_CMD,
                FUZZ_CMD,
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "oracle-weather",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                MACHETE_CMD,
                [
                    "env",
                    "PROPTEST_CASES=256",
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "oracle",
                    "--test",
                    "properties",
                ],
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "oracle-weather",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "oracle-weather",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--doc",
                ],
            ],
        )
        self.assertIn("nix-eval: skipping (no matching changed files)", stdout)
        self.assertIn("ui-unit: skipping (no matching changed files)", stdout)
        self.assertIn("gate-tests: skipping (no matching changed files)", stdout)

    def test_oracle_web_template_scopes_to_web_and_oracle_runs_ui_unit_and_skips_fuzz_proptest(self):
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "oracle-web oracle",
                "ORDER_UP_CARGO_P_ARGS": "-p oracle-web -p oracle",
                "ORDER_UP_CHANGED_FILES": "crates/oracle-web/src/templates/pages/events.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                FMT_CMD,
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                MACHETE_CMD,
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--doc",
                ],
                UI_UNIT,
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)
        self.assertIn("nix-eval: skipping (no matching changed files)", stdout)
        self.assertIn("gate-tests: skipping (no matching changed files)", stdout)

    def test_oracle_web_template_with_explicit_nextest_filter_narrows_and_skips_oracle_doctests(self):
        web_filter = "test(templates::) or test(routes::) or test(ui_fragments::)"
        stdout, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "oracle-web oracle",
                "ORDER_UP_CARGO_P_ARGS": "-p oracle-web -p oracle",
                "ORDER_UP_NEXTEST_FILTER": web_filter,
                "ORDER_UP_CHANGED_FILES": "crates/oracle-web/src/templates/pages/events.rs",
            }
        )
        self.assertEqual(
            cmds,
            [
                FMT_CMD,
                [
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                MACHETE_CMD,
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "oracle-web",
                    "-p",
                    "oracle",
                    "--no-tests=fail",
                    "-E",
                    web_filter,
                ],
                ["cargo", "test", "--locked", "-p", "oracle-web", "--doc"],
                UI_UNIT,
            ],
        )
        self.assertIn("fuzz: skipping (no matching changed files)", stdout)
        self.assertIn("proptest: skipping (no matching changed files)", stdout)

    def test_oracle_web_helper_route_allows_filter_and_keeps_fuzz_proptest(self):
        web_filter = (
            "test(templates::) or test(routes::) or test(ui_fragments::) "
            "or test(warming::) or test(startup::lifecycle_tests::)"
        )
        for path in (
            "crates/oracle-web/src/routes/forecast.rs",
            "crates/oracle-web/src/routes/htmx.rs",
            "crates/oracle-web/src/routes/local_day.rs",
        ):
            with self.subTest(path=path):
                stdout, stderr, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "oracle-web oracle",
                        "ORDER_UP_NEXTEST_FILTER": web_filter,
                        "ORDER_UP_CHANGED_FILES": path,
                    }
                )
                self.assertEqual(stderr, "")
                self.assertEqual(
                    cmds,
                    [
                        FMT_CMD,
                        FUZZ_CMD,
                        [
                            "cargo",
                            "clippy",
                            "--locked",
                            "-p",
                            "oracle-web",
                            "-p",
                            "oracle",
                            "--all-targets",
                            "--",
                            "-D",
                            "warnings",
                        ],
                        MACHETE_CMD,
                        [
                            "env",
                            "PROPTEST_CASES=256",
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "oracle",
                            "--test",
                            "properties",
                        ],
                        [
                            "cargo",
                            "nextest",
                            "run",
                            "--locked",
                            "-p",
                            "oracle-web",
                            "-p",
                            "oracle",
                            "--no-tests=fail",
                            "-E",
                            web_filter,
                        ],
                        ["cargo", "test", "--locked", "-p", "oracle-web", "--doc"],
                    ],
                )
                self.assertIn("ui-unit: skipping (no matching changed files)", stdout)

    def test_mixed_oracle_web_and_daemon_retains_daemon_doctests_under_filter(self):
        mixed_filter = "package(daemon) or (package(oracle) and (test(templates::)))"
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "daemon oracle",
                "ORDER_UP_NEXTEST_FILTER": mixed_filter,
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "daemon",
                    "-p",
                    "oracle",
                    "--no-tests=fail",
                    "-E",
                    mixed_filter,
                ],
                ["cargo", "test", "--locked", "-p", "daemon", "--doc"],
            ],
        )

    def test_protected_and_operator_or_csp_ui_routes_fail_closed_to_full_oracle(self):
        for path in (
            "crates/oracle/src/auth.rs",
            "crates/oracle/src/signing.rs",
            "crates/oracle/src/database/events.rs",
            "crates/oracle/src/routes/files/upload.rs",
            "crates/oracle-weather/src/weather_data.rs",
            "crates/oracle-web/src/routes/dashboard.rs",
            "crates/oracle-web/src/routes/events.rs",
            "crates/oracle-web/src/routes/event_detail.rs",
            "crates/oracle-web/src/routes/fragments.rs",
            "crates/oracle-web/src/routes/weather.rs",
            "crates/oracle-web/src/routes/docs.rs",
            "crates/oracle-web/src/routes/raw_data.rs",
            "crates/oracle-web/src/routes/policy.rs",
            "crates/oracle-web/src/routes/mod.rs",
        ):
            with self.subTest(path=path):
                # Even if a stale/misconfigured ORDER_UP_NEXTEST_FILTER is present,
                # local-gate.sh refuses to narrow non-oracle-web paths and runs full oracle.
                _, stderr, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "oracle",
                        "ORDER_UP_NEXTEST_FILTER": "test(templates::)",
                        "ORDER_UP_CHANGED_FILES": path,
                    }
                )
                self.assertIn("ignoring ORDER_UP_NEXTEST_FILTER", stderr)
                self.assertEqual(
                    cmds,
                    [
                        FMT_CMD,
                        FUZZ_CMD,
                        [
                            "cargo",
                            "clippy",
                            "--locked",
                            "-p",
                            "oracle",
                            "--all-targets",
                            "--",
                            "-D",
                            "warnings",
                        ],
                        MACHETE_CMD,
                        [
                            "env",
                            "PROPTEST_CASES=256",
                            "cargo",
                            "test",
                            "--locked",
                            "-p",
                            "oracle",
                            "--test",
                            "properties",
                        ],
                        ["cargo", "nextest", "run", "--locked", "-p", "oracle", "--no-tests=fail"],
                        ["cargo", "test", "--locked", "-p", "oracle", "--doc"],
                    ],
                )

    def test_cargo_p_args_fallback_supports_short_and_long_forms_and_deduplicates(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "-p noaa-oracle-core --package=daemon --package noaa-oracle-core",
            },
        )
        self.assertEqual(
            cmds,
            [
                [
                    "cargo",
                    "nextest",
                    "run",
                    "--locked",
                    "-p",
                    "noaa-oracle-core",
                    "-p",
                    "daemon",
                    "--no-tests=fail",
                ],
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "noaa-oracle-core",
                    "-p",
                    "daemon",
                    "--doc",
                ],
            ],
        )

    def test_explicit_root_anchored_docs_only_skips_all_whole_gate_phases(self):
        for path in ("docs/quality.md", "README.md", "LICENSE", ".gitignore"):
            with self.subTest(path=path):
                _, _, cmds = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": path,
                    }
                )
                self.assertEqual(cmds, [])

    def test_e2e_unit_only_runs_only_ui_unit(self):
        _, _, cmds = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "e2e/unit/weather.test.js",
            }
        )
        self.assertEqual(cmds, [UI_UNIT])

    def test_gate_tests_phase_runs_directly(self):
        _, _, cmds = self.run_gate("--factory-phase", "gate-tests")
        self.assertEqual(cmds, [GATE_TESTS])

    def test_factory_phase_never_reskips_selected_phase(self):
        # Even if ORDER_UP_CHANGED_FILES only lists a docs file or template,
        # --factory-phase must never re-skip a phase explicitly selected by Order Up.
        _, _, cmds_fuzz = self.run_gate(
            "--factory-phase",
            "fuzz",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "oracle-web oracle",
                "ORDER_UP_CHANGED_FILES": "crates/oracle-web/src/templates/pages/events.rs",
            },
        )
        self.assertEqual(cmds_fuzz, [FUZZ_CMD])

        _, _, cmds_clippy = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "docs/quality.md",
            },
        )
        self.assertEqual(cmds_clippy, [FULL_CLIPPY])

        _, _, cmds_machete = self.run_gate(
            "--factory-phase",
            "machete",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "docs/quality.md",
            },
        )
        self.assertEqual(cmds_machete, [MACHETE_CMD])

        _, _, cmds_tests = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "docs/quality.md",
            },
        )
        self.assertEqual(cmds_tests, [FULL_NEXTEST, FULL_DOCTEST])

    def test_unmatched_non_doc_or_nested_md_or_escalated_paths_fail_closed(self):
        for path in (
            "AGENTS.md",
            "docs/AGENTS.md",
            "crates/oracle/AGENTS.md",
            "config/README.md",
            "config/oracle.example.toml",
            "deploy/helm/noaa-oracle/Chart.yaml",
            "scripts/local-gate.sh",
            ".github/workflows/ci.yml",
            "crates/core/src/shef.rs",
            "crates/oracle/Cargo.toml",
            "crates/oracle-weather/Cargo.toml",
            "crates/oracle-web/Cargo.toml",
            "crates/oracle-web/build.rs",
            "crates/oracle-web/vendor/htmx/4.0.0/htmx.min.js",
            "crates/oracle/migrations/20261213000001_streak_events.sql",
        ):
            with self.subTest(path=path):
                _, _, cmds_clippy = self.run_gate(
                    "--factory-phase",
                    "clippy",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": path,
                    },
                )
                self.assertEqual(cmds_clippy, [FULL_CLIPPY])

                _, _, cmds_all = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": path,
                    }
                )
                self.assertIn(NIX_EVAL_CMD, cmds_all)
                self.assertIn(FULL_CLIPPY, cmds_all)
                self.assertIn(MACHETE_CMD, cmds_all)
                self.assertIn(FULL_NEXTEST, cmds_all)
                self.assertIn(FULL_PROPTEST, cmds_all)
                self.assertIn(GATE_TESTS, cmds_all)

        # Nested markdown inside a crate is NOT on the root-anchored non-Rust allowlist
        # and fails closed to full workspace Rust checks when packages are empty.
        _, _, cmds_crate_md = self.run_gate(
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CHANGED_FILES": "crates/oracle/README.md",
            }
        )
        self.assertEqual(
            cmds_crate_md,
            [
                FMT_CMD,
                FUZZ_CMD,
                FULL_CLIPPY,
                MACHETE_CMD,
                FULL_PROPTEST,
                FULL_NEXTEST,
                FULL_DOCTEST,
            ],
        )

    def test_truncated_escalated_or_malformed_scope_json_fails_closed(self):
        for scope_json in (
            '{"tier":"scoped","truncated":true}',
            '{"tier":"scoped","truncated":"yes"}',
            '{"tier":"scoped","escalated":true}',
            '{"tier":"scoped","escalated":"yes"}',
            "{not-valid-json",
            "[]",
        ):
            with self.subTest(scope_json=scope_json):
                _, stderr, cmds = self.run_gate(
                    "--factory-phase",
                    "tests",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "oracle",
                        "ORDER_UP_NEXTEST_FILTER": "test(templates::)",
                        "ORDER_UP_CHANGED_FILES": "docs/quality.md",
                        "ORDER_UP_SCOPE_JSON": scope_json,
                    },
                )
                self.assertIn("failing closed to full workspace", stderr)
                self.assertEqual(cmds, [FULL_NEXTEST, FULL_DOCTEST])

        # Valid untruncated non-escalated scope JSON allows scoping
        _, stderr_ok, cmds_ok = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "daemon",
                "ORDER_UP_SCOPE_JSON": '{"tier":"scoped","escalated":false}',
            },
        )
        self.assertEqual(stderr_ok, "")
        self.assertEqual(
            cmds_ok,
            [
                ["cargo", "nextest", "run", "--locked", "-p", "daemon", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "daemon", "--doc"],
            ],
        )

    def test_path_traversal_or_unsafe_paths_in_changed_files_fail_closed(self):
        for bad_path in (
            "docs/../crates/oracle/src/auth.rs",
            "e2e/../Cargo.toml",
            "../README.md",
            "docs/..",
            "..",
            "crates/oracle-web/src/templates/../../port.rs",
            "/etc/passwd",
            "docs\\quality.md",
        ):
            with self.subTest(bad_path=bad_path):
                # Whole-gate must fail closed to full omnibus (never skip Rust/nix/gate-tests).
                _, _, cmds_all = self.run_gate(
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_CHANGED_FILES": bad_path,
                    }
                )
                self.assertIn(NIX_EVAL_CMD, cmds_all)
                self.assertIn(FULL_CLIPPY, cmds_all)
                self.assertIn(FULL_NEXTEST, cmds_all)
                self.assertIn(FULL_DOCTEST, cmds_all)
                self.assertIn(GATE_TESTS, cmds_all)

                # Traversal path inside crates/oracle-web/src/templates/... must also reject virtual filter.
                _, stderr_t, cmds_t = self.run_gate(
                    "--factory-phase",
                    "tests",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "oracle",
                        "ORDER_UP_NEXTEST_FILTER": "test(templates::)",
                        "ORDER_UP_CHANGED_FILES": bad_path,
                    },
                )
                self.assertIn("ignoring ORDER_UP_NEXTEST_FILTER", stderr_t)
                self.assertEqual(
                    cmds_t,
                    [
                        ["cargo", "nextest", "run", "--locked", "-p", "oracle", "--no-tests=fail"],
                        ["cargo", "test", "--locked", "-p", "oracle", "--doc"],
                    ],
                )

    def test_ambient_local_gate_dry_run_env_is_ignored(self):
        # Ambient LOCAL_GATE_DRY_RUN=1 without CLI --dry-run must NOT short-circuit
        # to a dry-run no-op exit 0. Verify with an isolated stub `cargo` binary.
        with tempfile.TemporaryDirectory(prefix="local-gate-stub-") as tmp:
            stub_cargo = Path(tmp) / "cargo"
            stub_cargo.write_text("#!/usr/bin/env bash\necho stub-cargo-executed\nexit 42\n")
            stub_cargo.chmod(stub_cargo.stat().st_mode | stat.S_IXUSR)
            env = {k: v for k, v in os.environ.items() if k not in ORDER_UP_VARS}
            env["IN_NIX_SHELL"] = "impure"
            env["LOCAL_GATE_DRY_RUN"] = "1"
            env["PATH"] = f"{tmp}:{env.get('PATH', '')}"
            proc = subprocess.run(
                ["bash", str(SCRIPT), "--factory-phase", "format"],
                cwd=REPO_ROOT,
                env=env,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 42, f"stdout={proc.stdout}\nstderr={proc.stderr}")
            self.assertIn("stub-cargo-executed", proc.stdout)
            self.assertNotIn("[dry-run]", proc.stdout)

    def test_multiline_or_cr_packages_and_non_workspace_package_fail_closed(self):
        for env_overrides in (
            {"ORDER_UP_TIER": "scoped", "ORDER_UP_PACKAGES": "oracle\ndaemon"},
            {"ORDER_UP_TIER": "scoped", "ORDER_UP_PACKAGES": "oracle\rdaemon"},
            {"ORDER_UP_TIER": "scoped", "ORDER_UP_CARGO_P_ARGS": "-p oracle\n-p daemon"},
            {"ORDER_UP_TIER": "scoped", "ORDER_UP_CARGO_P_ARGS": "-p oracle\r-p daemon"},
            {
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "serde",
                "ORDER_UP_CHANGED_FILES": "docs/quality.md",
            },
            {
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "   ",
                "ORDER_UP_CHANGED_FILES": "docs/quality.md",
            },
            {
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "--all-features",
            },
            {
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_CARGO_P_ARGS": "-p",
            },
        ):
            with self.subTest(env_overrides=env_overrides):
                _, _, cmds = self.run_gate("--factory-phase", "tests", env_overrides=env_overrides)
                self.assertEqual(cmds, [FULL_NEXTEST, FULL_DOCTEST])

    def test_whitespace_only_and_unsafe_nextest_filter_handling(self):
        # Whitespace-only filter is treated as unset without warning (runs unfiltered + doctests)
        _, stderr_ws, cmds_ws = self.run_gate(
            "--factory-phase",
            "tests",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "oracle",
                "ORDER_UP_NEXTEST_FILTER": "   \t  ",
            },
        )
        self.assertEqual(stderr_ws, "")
        self.assertEqual(
            cmds_ws,
            [
                ["cargo", "nextest", "run", "--locked", "-p", "oracle", "--no-tests=fail"],
                ["cargo", "test", "--locked", "-p", "oracle", "--doc"],
            ],
        )

        # Unsafe leading '-' and multiline/CR filters warn and run unfiltered package tests + doctests
        for bad_filter, expected_warn in (
            ("  --workspace", "ignoring unsafe ORDER_UP_NEXTEST_FILTER"),
            ("test(templates::)\ntest(routes::)", "ignoring multiline ORDER_UP_NEXTEST_FILTER"),
            ("test(templates::)\rtest(routes::)", "ignoring multiline ORDER_UP_NEXTEST_FILTER"),
        ):
            with self.subTest(bad_filter=bad_filter):
                _, stderr_bad, cmds_bad = self.run_gate(
                    "--factory-phase",
                    "tests",
                    env_overrides={
                        "ORDER_UP_TIER": "scoped",
                        "ORDER_UP_PACKAGES": "oracle",
                        "ORDER_UP_NEXTEST_FILTER": bad_filter,
                    },
                )
                self.assertIn(expected_warn, stderr_bad)
                self.assertEqual(
                    cmds_bad,
                    [
                        ["cargo", "nextest", "run", "--locked", "-p", "oracle", "--no-tests=fail"],
                        ["cargo", "test", "--locked", "-p", "oracle", "--doc"],
                    ],
                )

    def test_invalid_cli_args_fail_with_exit_2(self):
        self.run_gate("--unknown-flag", expect_rc=2)
        self.run_gate("--factory-phase", expect_rc=2)
        self.run_gate("--factory-phase", "nonexistent", expect_rc=2)

    def test_wraps_commands_in_nix_develop_outside_nix_shell(self):
        _, _, cmds = self.run_gate(
            "--factory-phase",
            "clippy",
            env_overrides={
                "ORDER_UP_TIER": "scoped",
                "ORDER_UP_PACKAGES": "daemon",
            },
            in_nix_shell=False,
        )
        self.assertEqual(
            cmds,
            [
                [
                    "nix",
                    "develop",
                    "--no-update-lock-file",
                    "--command",
                    "cargo",
                    "clippy",
                    "--locked",
                    "-p",
                    "daemon",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ],
        )


if __name__ == "__main__":
    unittest.main()

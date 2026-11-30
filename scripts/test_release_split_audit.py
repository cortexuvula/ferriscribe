#!/usr/bin/env python3
"""Regression tests for scripts/release-split-audit.py module-ancestry resolution.

Run:  PYTHONDONTWRITEBYTECODE=1 python3 -m unittest scripts/test_release_split_audit.py

(`PYTHONDONTWRITEBYTECODE=1` keeps `scripts/__pycache__/` — which this
Rust/Node repository does not ignore — out of the working tree, so the
audit generator's fail-closed "unclassified path" check is not tripped by
test by-products.)

Covers review finding R3 (kanban t_896e316f): the generator used to look for
`mod X;` only in `foo/mod.rs` / `lib.rs` / `main.rs` and only by file stem, so
every `.rs` descendant of a module laid out as `foo.rs` + `foo/` — and every
`#[path = "…"]` alias — was reported as "not declared under a gated module"
and classified as accepted work. These tests pin the Rust 2018 rules the
generator now implements:

  * `foo/child.rs` is declared by `mod child;` in `foo.rs` (sibling root);
  * `foo/sub/mod.rs` is declared by `mod sub;` in `foo`'s module root;
  * `#[path = "X"] mod name;` binds by RESOLVED PATH, not by stem, and may be
    written in any file of the same package (never across packages);
  * the gate may sit any number of ancestors up (chain walk);
  * a module plain `cargo test` compiles (`cfg(any(test, feature))`) is test
    infrastructure, not dormant Stage-19 code;
  * a file reachable through ANY ungated declaration chain is not dormant.

StaticMappings and UnknownPathFailClosed (plan t_3bdce427, implementation
t_92fafbae) pin the exact-string static mapping rules at
release-split-audit.py:802-850 and the fail-closed unknown-path refusal
in main() (:1038-1040): exit 2, every unknown path listed exactly once on
stderr, stdout empty, nothing written to --out, and an existing --out
left byte-for-byte untouched. README.md, the RUSTSEC exception note and
scripts/audit-0429-guard.mjs would be SILENTLY reclassified as
stage17-18 / frontend-or-doc through the extension fallback if their rule
were deleted, so every positive assertion pins category AND evidence.kind.

CfgLiteralDecoys (PR #182, review t_add41b23) pins the two guards at
release-split-audit.py:392-395 (#[cfg attribute) and :426-427 (cfg!
macro): cfg-looking text that occurs only inside a string or a comment
has no bracket to balance, and the pre-fix matcher crashed on it.
"""
from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parent
_spec = importlib.util.spec_from_file_location("release_split_audit", HERE / "release-split-audit.py")
assert _spec is not None and _spec.loader is not None
audit = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(audit)

GATE = '#[cfg(feature = "synthetic-native")]'
SRC = "crate/src"


def write(root: pathlib.Path, rel: str, text: str) -> None:
    p = root / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def build_fixture(root: pathlib.Path) -> None:
    """A package that mirrors the layouts found in src-tauri (and the traps)."""
    write(root, "crate/Cargo.toml", '[package]\nname = "crate"\n')
    write(
        root,
        f"{SRC}/lib.rs",
        f"""//! crate root
{GATE}
pub mod synthetic_native;
mod accepted;
#[cfg(any(test, feature = "synthetic-native"))]
mod testonly;
#[cfg(test)]
mod e1b_tests;
""",
    )
    # `foo.rs` + `foo/` layout: the module root sits NEXT TO the directory.
    write(
        root,
        f"{SRC}/synthetic_native.rs",
        "//! Stage19 module root — carries no cfg of its own.\npub mod backup;\npub mod runtime;\npub mod sub;\n",
    )
    write(root, f"{SRC}/synthetic_native/runtime.rs", "pub fn probe() {}\n")
    # `#[path]` alias: module name (`qualification`) != file stem.
    write(
        root,
        f"{SRC}/synthetic_native/backup.rs",
        '#[path = "backup_qualification.rs"]\npub(crate) mod qualification;\n',
    )
    write(root, f"{SRC}/synthetic_native/backup_qualification.rs", "pub fn q() {}\n")
    # `mod.rs` layout nested inside the gated module.
    write(root, f"{SRC}/synthetic_native/sub/mod.rs", "mod child;\n")
    write(root, f"{SRC}/synthetic_native/sub/child.rs", "pub fn c() {}\n")
    # Accepted: ungated, with a #[path] alias of its own, plus an inline
    # module block whose #[path] follows a different rule and must be ignored.
    write(
        root,
        f"{SRC}/accepted.rs",
        '// accepted\n#[path = "accepted_alias.rs"]\nmod alias;\nmod inline {\n    #[path = "inline_only.rs"]\n    mod inner;\n}\n',
    )
    write(root, f"{SRC}/accepted_alias.rs", "pub fn a() {}\n")
    write(root, f"{SRC}/inline_only.rs", "pub fn i() {}\n")
    # Compiled by plain `cargo test`: test infrastructure, NOT dormant.
    write(root, f"{SRC}/testonly.rs", "pub fn t() {}\n")
    write(root, f"{SRC}/e1b_tests.rs", '#[path = "e1b_fixtures.rs"]\nmod fixtures;\n')
    write(root, f"{SRC}/e1b_fixtures.rs", "pub fn f() {}\n")


class ModuleAncestry(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="split-audit-test-"))
        build_fixture(self.tmp)
        self.root = self.tmp.resolve()

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_sibling_module_root_resolves_declaration(self) -> None:
        # `synthetic_native/runtime.rs` is declared in `synthetic_native.rs`,
        # not in `synthetic_native/mod.rs` (which does not exist).
        self.assertEqual(
            audit.module_declaration_site(self.root, f"{SRC}/synthetic_native/runtime.rs"),
            (f"{SRC}/synthetic_native.rs", 3, "pub mod runtime;"),
        )
        self.assertEqual(
            audit.module_declaration_site(self.root, f"{SRC}/synthetic_native.rs"),
            (f"{SRC}/lib.rs", 3, "pub mod synthetic_native;"),
        )

    def test_path_attribute_alias_resolves_by_resolved_path(self) -> None:
        # Module name `qualification` != file stem `backup_qualification`: a
        # stem lookup can never find this; the resolved #[path] does.
        site = audit.module_declaration_site(self.root, f"{SRC}/synthetic_native/backup_qualification.rs")
        self.assertEqual(site[:2], (f"{SRC}/synthetic_native/backup.rs", 2))
        self.assertIn("mod qualification;", site[2])
        self.assertIn('#[path = "backup_qualification.rs"] at line 1', site[2])

    def test_mod_rs_layout_resolves_to_the_parent_module_root(self) -> None:
        self.assertEqual(
            audit.module_declaration_site(self.root, f"{SRC}/synthetic_native/sub/child.rs"),
            (f"{SRC}/synthetic_native/sub/mod.rs", 1, "mod child;"),
        )
        # `sub/mod.rs` is module `sub`, declared in `synthetic_native.rs` —
        # NOT in a hypothetical `sub/sub.rs` next to it.
        self.assertEqual(
            audit.module_declaration_site(self.root, f"{SRC}/synthetic_native/sub/mod.rs"),
            (f"{SRC}/synthetic_native.rs", 4, "pub mod sub;"),
        )

    def test_crate_root_has_no_declaration(self) -> None:
        self.assertIsNone(audit.module_declaration_site(self.root, f"{SRC}/lib.rs"))

    def test_path_attribute_inside_inline_module_is_not_misresolved(self) -> None:
        # `inline_only.rs` is referenced only from inside `mod inline {}`;
        # the generator must not resolve it to the top-level file.
        self.assertIsNone(audit.module_declaration_site(self.root, f"{SRC}/inline_only.rs"))
        self.assertEqual(len(audit.path_attr_declarations((self.root / SRC / "accepted.rs").read_text())), 1)

    def test_transitive_guard_finds_the_lib_gate_for_every_descendant(self) -> None:
        expected_gate = f'{SRC}/lib.rs:2 #[cfg(feature = "synthetic-native")]'
        for rel, chain_len in (
            ("synthetic_native.rs", 1),
            ("synthetic_native/runtime.rs", 2),
            ("synthetic_native/backup.rs", 2),
            ("synthetic_native/backup_qualification.rs", 3),
            ("synthetic_native/sub/mod.rs", 2),
            ("synthetic_native/sub/child.rs", 3),
        ):
            path = f"{SRC}/{rel}"
            with self.subTest(path=path):
                g = audit.gated_declaration_guard(self.root, path)
                self.assertIsNotNone(g, f"{path} must resolve to the lib.rs gate")
                self.assertEqual(g["gate"], expected_gate)
                self.assertEqual(len(g["chain"]), chain_len)
                self.assertEqual(g["chain"][0]["module"], path)
                self.assertEqual(g["chain"][-1]["declared_at"], f"{SRC}/lib.rs:3")
                self.assertEqual(g["guard"].startswith("transitive:"), chain_len > 1)
                self.assertNotIn("alternate_declaration_chains", g)

    def test_ungated_and_test_only_modules_are_not_dormant(self) -> None:
        for rel in (
            "accepted.rs",
            "accepted_alias.rs",
            "testonly.rs",  # cfg(any(test, feature)): compiled by plain cargo test
            "e1b_tests.rs",  # cfg(test)
            "e1b_fixtures.rs",
            "inline_only.rs",
            "lib.rs",
        ):
            path = f"{SRC}/{rel}"
            with self.subTest(path=path):
                self.assertIsNone(audit.gated_declaration_guard(self.root, path), f"{path} must not be reported as gated")

    def test_file_reachable_through_an_ungated_chain_is_not_dormant(self) -> None:
        # Alias the same gated-descendant file from an UNGATED module in the
        # same package: it is now compiled in default builds, so no
        # chain-based dormancy claim may stand.
        write(
            self.root,
            f"{SRC}/accepted.rs",
            f'// accepted\n#[path = "accepted_alias.rs"]\nmod alias;\n#[path = "synthetic_native/runtime.rs"]\nmod reachable;\n',
        )
        self.assertIsNone(audit.gated_declaration_guard(self.root, f"{SRC}/synthetic_native/runtime.rs"))
        sites = audit.module_declaration_sites(self.root, f"{SRC}/synthetic_native/runtime.rs")
        self.assertEqual({s[0] for s in sites}, {f"{SRC}/synthetic_native.rs", f"{SRC}/accepted.rs"})

    def test_multiple_gated_chains_are_all_reported(self) -> None:
        write(
            self.root,
            f"{SRC}/synthetic_native/backup.rs",
            '#[path = "backup_qualification.rs"]\npub(crate) mod qualification;\n#[path = "runtime.rs"]\npub(crate) mod runtime_again;\n',
        )
        g = audit.gated_declaration_guard(self.root, f"{SRC}/synthetic_native/runtime.rs")
        self.assertIsNotNone(g)
        self.assertEqual(g["alternate_declaration_chains"], 1)
        self.assertEqual(len(g["alternate_gates"]), 1)

    def test_alias_in_another_package_is_ignored(self) -> None:
        # A `#[path]` cannot cross a package boundary, so an alias written in
        # a sibling package must not make the gated descendant look reachable.
        write(self.root, "other/Cargo.toml", '[package]\nname = "other"\n')
        write(self.root, "other/src/lib.rs", f'#[path = "../../{SRC}/synthetic_native/runtime.rs"]\nmod cross;\n')
        path = f"{SRC}/synthetic_native/runtime.rs"
        g = audit.gated_declaration_guard(self.root, path)
        self.assertIsNotNone(g)
        self.assertNotIn("alternate_declaration_chains", g)
        self.assertEqual([s[0] for s in audit.module_declaration_sites(self.root, path)], [f"{SRC}/synthetic_native.rs"])
        self.assertEqual(audit._package_root(self.root, path), self.root / "crate")
        self.assertEqual(audit._package_root(self.root, "other/src/lib.rs"), self.root / "other")


class Classification(unittest.TestCase):
    """classify_rust() must use the chain, not only the file's own text."""

    def setUp(self) -> None:
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="split-audit-test-"))
        build_fixture(self.tmp)
        self.root = self.tmp.resolve()

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_added_descendants_are_dormant_with_chain_evidence(self) -> None:
        for rel in ("synthetic_native/runtime.rs", "synthetic_native/backup_qualification.rs", "synthetic_native/sub/child.rs"):
            path = f"{SRC}/{rel}"
            with self.subTest(path=path):
                res = audit.classify_rust(self.root, "HEAD", path, "added")
                self.assertEqual(res["category"], "stage19-dormant")
                self.assertEqual(res["evidence"]["gating"], "module-declaration")
                self.assertEqual(res["evidence"]["gate"], f'{SRC}/lib.rs:2 #[cfg(feature = "synthetic-native")]')
                self.assertTrue(res["evidence"]["guard"].startswith("transitive:"))
                self.assertIn("synthetic_native", res["evidence"]["review"])

    def test_added_ungated_files_stay_accepted(self) -> None:
        for rel in ("accepted.rs", "accepted_alias.rs", "testonly.rs", "e1b_fixtures.rs"):
            path = f"{SRC}/{rel}"
            with self.subTest(path=path):
                res = audit.classify_rust(self.root, "HEAD", path, "added")
                self.assertEqual(res["category"], "stage17-18", res["evidence"])

    def test_descendants_carry_no_feature_token_of_their_own(self) -> None:
        # The whole point of R3: no `synthetic-native` token anywhere in the
        # file, yet it is absent from default builds.
        for rel in ("synthetic_native/runtime.rs", "synthetic_native/backup_qualification.rs", "synthetic_native/sub/child.rs"):
            self.assertNotIn(audit.FEATURE, (self.root / SRC / rel).read_text())

    @unittest.skipUnless(shutil.which("git"), "git not available")
    def test_modified_gated_module_is_dormant(self) -> None:
        # A file that is itself a gated module stays dormant even when it is
        # MODIFIED (the old code only consulted the chain for added files).
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)
        subprocess.run(["git", "-C", str(self.root), "add", "-A"], check=True)
        subprocess.run(
            ["git", "-C", str(self.root), "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "base"],
            check=True,
        )
        write(self.root, f"{SRC}/synthetic_native/runtime.rs", "pub fn probe() {}\npub fn added_later() {}\n")
        write(self.root, f"{SRC}/accepted.rs", '// accepted\n#[path = "accepted_alias.rs"]\nmod alias;\nmod inline {\n    #[path = "inline_only.rs"]\n    mod inner;\n}\n')
        res = audit.classify_rust(self.root, "HEAD", f"{SRC}/synthetic_native/runtime.rs", "modified")
        self.assertEqual(res["category"], "stage19-dormant")
        self.assertEqual(res["evidence"]["gating"], "module-declaration")
        res = audit.classify_rust(self.root, "HEAD", f"{SRC}/accepted.rs", "modified")
        self.assertEqual(res["category"], "stage17-18")


class CfgLiteralDecoys(unittest.TestCase):
    """Guards at release-split-audit.py:392-395 and :426-427 (PR #182).

    `#[cfg(` and `cfg!(` found by the ATTR/MACRO regexes can occur only
    inside a string literal or a comment. blank_non_code() blanks those
    bytes in `clean` while keeping every offset, so there is no bracket
    at that offset to balance. Without the `clean[open_idx] != "("`
    guard, match_bracket() is called on a blanked offset, where
    `pairs[stack[-1]]` raises KeyError(' ') at the first closing bracket
    of the ENCLOSING function — the pre-fix crash on real fixture code.
    Every decoy below sits inside `fn fixture_builder() { ... }` with its
    real closing brace, so removing the guard reproduces that crash, and
    a genuine synthetic-native gate on the following line must still be
    reported: exactly one region, of the right kind, at the right line,
    with the right predicate.
    """

    MARKER = '#[cfg(feature = "synthetic-native")]'
    MACRO_MARKER = 'cfg!(feature = "synthetic-native")'

    def decoy_literals(self, marker: str) -> tuple[tuple[str, str], ...]:
        return (
            ("normal-string", '"' + marker.replace('"', '\\"') + '"'),
            ("raw-string", 'r###"' + marker + '"###'),
            ("byte-string", 'b"' + marker.replace('"', '\\"') + '"'),
            ("raw-byte-string", 'br###"' + marker + '"###'),
            # The line-comment literal keeps its trailing newline, so the
            # enclosing `}` stays on a later line and remains code.
            ("line-comment", '0; // ' + marker + '\n'),
            ("nested-block-comment", '0; /* outer /* ' + marker + ' */ end */'),
        )

    def check_decoys(self, kind: str, marker: str, gate: str) -> None:
        for label, literal in self.decoy_literals(marker):
            with self.subTest(decoy=label):
                prefix = 'fn fixture_builder() { let _fixture = ' + literal + '; }\n'
                regions = audit.gated_regions(prefix + gate)
                self.assertEqual(len(regions), 1, "exactly the genuine following gate may be reported")
                self.assertEqual(regions[0]["kind"], kind)
                self.assertEqual(regions[0]["start_line"], prefix.count("\n") + 1)
                self.assertEqual(regions[0]["predicate"], 'feature = "synthetic-native"')

    def test_cfg_attribute_decoys_do_not_crash_or_hide_the_real_gate(self) -> None:
        self.check_decoys("attribute", self.MARKER, self.MARKER + "\nfn genuine() {}\n")

    def test_cfg_macro_decoys_do_not_crash_or_hide_the_real_gate(self) -> None:
        self.check_decoys(
            "cfg!-macro",
            self.MACRO_MARKER,
            'fn genuine() { if cfg!(feature = "synthetic-native") { synthetic(); } }\n',
        )


class RealRepository(unittest.TestCase):
    """Golden check against this branch's actual Stage-19 layout."""

    def setUp(self) -> None:
        self.root = REPO
        if not (REPO / "src-tauri/src/synthetic_native.rs").is_file():
            self.skipTest("src-tauri/src/synthetic_native.rs not present on this checkout")  # foreman:allow — conditional skip only when the checkout lacks the file

    def test_every_synthetic_native_descendant_resolves_to_the_lib_gate(self) -> None:
        children = sorted((REPO / "src-tauri/src/synthetic_native").glob("*.rs"))
        self.assertEqual(len(children), 15, "inventory changed — update the release audit + notes")
        for child in children:
            rel = str(child.relative_to(REPO))
            with self.subTest(path=rel):
                g = audit.gated_declaration_guard(self.root, rel)
                self.assertIsNotNone(g)
                self.assertEqual(g["gate"], 'src-tauri/src/lib.rs:37 #[cfg(feature = "synthetic-native")]')
                res = audit.classify_rust(self.root, "master", rel, "added")
                self.assertEqual(res["category"], "stage19-dormant")
                self.assertEqual(res["evidence"]["gating"], "module-declaration")

    def test_backup_qualification_goes_through_the_path_alias(self) -> None:
        sites = audit.module_declaration_sites(self.root, "src-tauri/src/synthetic_native/backup_qualification.rs")
        self.assertEqual(len(sites), 1)
        self.assertEqual(sites[0][:2], ("src-tauri/src/synthetic_native/backup.rs", 4))
        self.assertIn('#[path = "backup_qualification.rs"] at line 3', sites[0][2])

    def test_accepted_path_aliases_are_not_gated(self) -> None:
        for rel in ("src-tauri/src/edit_frontier.rs", "src-tauri/src/edit_frontier_tests.rs"):
            with self.subTest(path=rel):
                self.assertIsNone(audit.gated_declaration_guard(self.root, rel))

    def test_package_root_scoping(self) -> None:
        self.assertEqual(audit._package_root(self.root, "src-tauri/src/synthetic_native/runtime.rs"), REPO / "src-tauri")
        self.assertEqual(audit._package_root(self.root, "crates/backup/src/main.rs"), REPO / "crates/backup")
        self.assertEqual(
            audit._package_root(self.root, "vendor/tauri-plugin-single-instance-stage19/src/lib.rs"),
            REPO / "vendor/tauri-plugin-single-instance-stage19",
        )


# ---------------------------------------------------------------------------
# Static mapping rules and the fail-closed unknown-path refusal (plan
# t_3bdce427). The 0.86.0 split audit is a GENERATED artefact, not a
# frozen one: `python3 scripts/release-split-audit.py --base 82ddba78
# --out docs/release-0.86.0-split-audit.json`, run LAST, on a clean tree,
# after every change to the rules, the generator, this file, or any other
# audited path. PR #182 regenerated it at this branch's head (classifier
# fix 0a753331): the 244 entries of the previous snapshot — bound to
# c90ebac7, the audited post-merge master of PR #153, where all 244
# matched — carry over with unchanged categories, and the 20 paths on
# which tag v0.86.0 (9ba056c8) diverged from that snapshot now match this
# source head instead. The tag itself is untouched; a future release
# re-cut must regenerate the audit again before any owner-authorized tag
# operation.
# ---------------------------------------------------------------------------

# (path, category, evidence kind) for the three mapping families under test.
# Every release-maintenance path below is in the base-to-head diff, so the
# regenerated docs/release-0.86.0-split-audit.json carries an entry for it
# and StaticMappings ties the committed audit to these rules exactly.
EXACT_RULED_PATHS = (
    (".github/workflows/audit.yml", "release-meta", "release-maintenance"),
    (".github/workflows/ci.yml", "release-meta", "release-maintenance"),
    # Newly covered by the PR #182 regeneration: release.yml changed on
    # master after base 82ddba78, and probe-keyring.yml is a new workflow.
    (".github/workflows/release.yml", "release-meta", "release-maintenance"),
    (".github/workflows/probe-keyring.yml", "release-meta", "release-maintenance"),
    # No-emit typechecking of the root Node/Vite/Vitest configs — gate
    # maintenance, not product code.
    ("tsconfig.node.json", "release-meta", "release-maintenance"),
    # Silent-drift paths: without the rule, the extension fallback would
    # reclassify these as stage17-18 / frontend-or-doc with no error.
    ("README.md", "release-meta", "release-maintenance"),
    ("docs/security/RUSTSEC-2026-0429-exception.md", "release-meta", "release-maintenance"),
    ("scripts/audit-0429-guard.mjs", "release-meta", "release-maintenance"),
    ("package-lock.json", "release-meta", "npm-lockfile"),
    ("scripts/transcript-layout/verify.py", "stage17-18", "frontend-test-harness"),
)

# Neighbouring paths with static rules of their own: pinning them preserves
# the surrounding categories and the dormant guarantees.
NEIGHBOURING_RULED_PATHS = (
    ("package.json", "release-meta", "version-carrier"),
    ("src-tauri/tauri.conf.json", "release-meta", "version-carrier"),
    ("scripts/release-split-audit.py", "release-meta", "release-artefact"),
    ("CHANGELOG.md", "release-meta", "release-artefact"),
    ("docs/release-0.86.0.md", "release-meta", "release-artefact"),
    ("scripts/test_release_split_audit.py", "release-meta", "release-artefact-test"),
    ("Cargo.toml", "shared", "cargo-manifest"),
    ("Cargo.lock", "shared", "cargo-manifest"),
    ("src-tauri/Cargo.toml", "shared", "cargo-manifest"),
    ("src-tauri/src/synthetic_native.sb", "stage19-dormant", "data-file"),
    ("src-tauri/tauri.synthetic.conf.json", "stage19-dormant", "alternate-tauri-config"),
    ("src-tauri/synthetic/tauri.conf.json", "stage19-dormant", "alternate-tauri-config"),
    ("vendor/tauri-plugin-single-instance-stage19/src/lib.rs", "stage19-dormant", "optional-dependency"),
)

# Adjacent paths with NO rule and NO extension fallback: main() must collect
# them as UNCLASSIFIED and refuse. scripts/transcript-layout/index.html is a
# real tracked harness file with no rule on purpose — a future edit to it
# fails closed; that is correct behaviour, pinned here, not "fixed".
ADJACENT_UNKNOWN_PATHS = (
    ".github/workflows/audit.yaml",  # .yaml spelling
    ".github/workflows/probe-keyring.yaml",  # .yaml spelling of a newly ruled path
    ".github/workflows/nightly.yml",  # new workflow in the same directory
    ".github/workflows/CI.yml",  # case variant
    ".github/dependabot.yml",  # parent directory
    "src-tauri/package-lock.json",  # nested lockfile
    "npm-shrinkwrap.json",  # sibling npm lock format
    "package-lock.json.bak",  # suffix trap
    "tsconfig.node.json.bak",  # suffix trap on the newly ruled path
    "scripts/transcript-layout/verify_helpers.py",  # new .py beside verify.py
    "scripts/verify.py",  # same name, wrong directory
    "scripts/transcript-layout/index.html",  # tracked file, no rule by design
    "scripts/__pycache__/release-split-audit.cpython-39.pyc",  # real by-product
    "docs/security/RUSTSEC-2026-0429-exception.md.orig",  # suffix trap
)

# Adjacent paths with no static rule that DO take the extension fallback:
# they must not inherit the neighbouring exact-path rules. The end-to-end
# category (stage17-18 / frontend-or-doc) is asserted by
# UnknownPathFailClosed. The root "readme.md" case-variant of README.md is
# asserted only here: on the case-insensitive filesystems macOS uses by
# default it is the SAME file as README.md, so it can never appear as a
# separate untracked path in a git working-tree fixture.
FALLBACK_NEIGHBOUR_PATHS = (
    "docs/README.md",
    "readme.md",
    "docs/security/RUSTSEC-2026-0430-exception.md",
    "scripts/audit-0429-guard.test.mjs",
    "scripts/transcript-layout/README.md",
    "scripts/transcript-layout/vite.config.ts",
)
# Subset realizable as separate files on a case-insensitive filesystem.
FALLBACK_NEIGHBOUR_FILE_PATHS = tuple(
    p for p in FALLBACK_NEIGHBOUR_PATHS if p != "readme.md"
)

# Unknown probes for the refusal cases: several at once, one per adjacency
# family, including the __pycache__ by-product.
REFUSAL_PROBE_PATHS = (
    ".github/workflows/audit.yaml",
    ".github/workflows/probe-keyring.yaml",
    "src-tauri/package-lock.json",
    "tsconfig.node.json.bak",
    "scripts/transcript-layout/verify_helpers.py",
    "scripts/transcript-layout/index.html",
    "scripts/__pycache__/release-split-audit.cpython-39.pyc",
)


def hermetic_env() -> dict:
    """Subprocess env with no bytecode and no machine-level git config.

    A user-level ignore list (e.g. a global __pycache__ entry) would make
    `git ls-files --others --exclude-standard` silently drop the
    __pycache__ probe path — the exact by-product that must fail closed.
    """
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_SYSTEM"] = os.devnull
    return env


class StaticMappings(unittest.TestCase):
    """Pin the exact-path static rules (release-split-audit.py:798-819).

    static_rule_for() is consulted before the .rs/.inc dispatch and before
    the .ts/.svelte/.css/.md/.mjs extension fallback, so these rules are
    pure exact-string matches. Assert BOTH category and evidence.kind:
    README.md, the RUSTSEC exception note and audit-0429-guard.mjs do not
    fail closed if their rule is deleted — the fallback silently
    reclassifies them as stage17-18 / frontend-or-doc.
    """

    def test_release_maintenance_rule_matches_the_exact_paths(self) -> None:
        for path, category, kind in EXACT_RULED_PATHS:
            if kind != "release-maintenance":
                continue
            with self.subTest(path=path):
                rule = audit.static_rule_for(path)
                self.assertIsNotNone(rule, f"{path} lost its static rule")
                self.assertEqual(rule[0], category)
                self.assertEqual(rule[1]["kind"], kind)
                self.assertTrue(rule[1]["detail"])
                self.assertNotEqual(rule[0], "stage19-dormant")  # P16

    def test_npm_lockfile_rule_is_the_root_lockfile_only(self) -> None:
        rule = audit.static_rule_for("package-lock.json")
        self.assertIsNotNone(rule)
        self.assertEqual(rule[0], "release-meta")
        self.assertEqual(rule[1]["kind"], "npm-lockfile")
        self.assertTrue(rule[1]["detail"])
        self.assertNotEqual(rule[0], "stage19-dormant")  # P16

    def test_transcript_layout_rule_covers_only_verify_py(self) -> None:
        rule = audit.static_rule_for("scripts/transcript-layout/verify.py")
        self.assertIsNotNone(rule)
        self.assertEqual(rule[0], "stage17-18")
        self.assertEqual(rule[1]["kind"], "frontend-test-harness")
        self.assertTrue(rule[1]["detail"])
        self.assertNotEqual(rule[0], "stage19-dormant")  # P16

    def test_neighbouring_rules_keep_their_categories(self) -> None:
        for path, category, kind in NEIGHBOURING_RULED_PATHS:
            with self.subTest(path=path):
                rule = audit.static_rule_for(path)
                self.assertIsNotNone(rule, f"{path} lost its static rule")
                self.assertEqual(rule[0], category)
                self.assertEqual(rule[1]["kind"], kind)

    def test_adjacent_unknown_paths_have_no_rule_and_no_fallback(self) -> None:
        for path in ADJACENT_UNKNOWN_PATHS:
            with self.subTest(path=path):
                self.assertIsNone(audit.static_rule_for(path), f"{path} must not match a static rule")
                # main() dispatch order: static rule -> classify_rust
                # (.rs/.inc) -> extension fallback -> UNCLASSIFIED. With no
                # rule and neither suffix family, these must fail closed.
                self.assertFalse(path.endswith((".rs", ".inc")))
                self.assertFalse(path.endswith((".ts", ".svelte", ".css", ".md", ".mjs")))

    def test_adjacent_fallback_paths_do_not_inherit_the_rules(self) -> None:
        for path in FALLBACK_NEIGHBOUR_PATHS:
            with self.subTest(path=path):
                self.assertIsNone(audit.static_rule_for(path), f"{path} must not inherit the exact-path rule")
                self.assertTrue(
                    path.endswith((".ts", ".svelte", ".css", ".md", ".mjs")),
                    "fallback neighbour must actually take the extension fallback",
                )

    def test_committed_release_audit_matches_the_static_rules(self) -> None:
        # G1: the permanent tie between the rules and the generated
        # artefact — any future rule edit forces an explicit audit
        # regeneration decision. The 0.86.0 audit is regenerated at this
        # branch's head (PR #182, classifier fix 0a753331) over base
        # 82ddba78: the 244 categories of the previous c90ebac7-bound
        # snapshot carry over unchanged, and the 20 paths on which tag
        # v0.86.0 diverged from that snapshot now match this source head.
        # Regeneration is the LAST step, after every change to the rules,
        # the generator, this file, or any audited path is committed on a
        # clean tree; never hand-edit the JSON.
        audit_json = REPO / "docs/release-0.86.0-split-audit.json"
        if not audit_json.is_file():
            self.skipTest("docs/release-0.86.0-split-audit.json not present on this checkout")  # foreman:allow — conditional skip only when the checkout lacks the audit artefact
        doc = json.loads(audit_json.read_text())
        by_kind = {}
        for entry in doc["files"]:
            rule = audit.static_rule_for(entry["path"])
            if rule is None:
                continue
            with self.subTest(path=entry["path"]):
                self.assertEqual((entry["category"], entry["evidence"]), rule)
            by_kind.setdefault(rule[1]["kind"], set()).add(entry["path"])
        # Every release-maintenance rule has an audited entry: the
        # base-to-head diff covers all eight paths, including release.yml
        # (changed on master after the base) and the PR #182 additions
        # probe-keyring.yml and tsconfig.node.json.
        self.assertEqual(
            by_kind.get("release-maintenance"),
            {p for p, _c, k in EXACT_RULED_PATHS if k == "release-maintenance"},
        )
        self.assertEqual(by_kind.get("npm-lockfile"), {"package-lock.json"})
        self.assertEqual(by_kind.get("frontend-test-harness"), {"scripts/transcript-layout/verify.py"})
        counts = doc["counts"]
        self.assertEqual(
            (counts["files"], counts["stage17-18"], counts["stage19-dormant"], counts["shared"], counts["release-meta"]),
            (263, 185, 41, 22, 15),
            "the 0.86.0 audit is the regenerated snapshot of this head over base 82ddba78 "
            "(244 carried categories + every path landed since, none lost); the four paths over the "
            "259 of the pre-merge snapshot are two sharing source modules (src/auth_proxy.rs, "
            "src/orchestrator.rs) and two integration tests (tests/auth_proxy.rs, "
            "tests/orchestrator_e2e.rs) that the pulled-forward master brought in via PR "
            "#179/#180 (auth_proxy.rs and both test files) and PR #183 (orchestrator.rs), all "
            "stage17-18. A counts change here is an explicit "
            "release decision that must regenerate the audit",
        )


def build_split_audit_repo(root: pathlib.Path) -> None:
    """A minimal git repository the generator runs against end to end.

    Everything main() and feature_gate_evidence() read on the success path
    is committed as a base: the workspace manifest with its `exclude`
    line, the four feature manifests, package.json, and placeholder
    versions of the exact-mapped paths, so later modifications show up as
    'modified' relative to the base commit.
    """
    write(root, "Cargo.toml", '[workspace]\nexclude = ["vendor/example"]\n')
    write(
        root,
        "src-tauri/Cargo.toml",
        "[features]\ndefault = []\nsynthetic-native = []\n\n[dependencies]\n"
        'stage19-single-instance = { path = "../vendor/example", optional = true }\n',
    )
    write(root, "crates/db/Cargo.toml", "[features]\nsynthetic-native = []\n")
    write(root, "crates/security/Cargo.toml", "[features]\ndefault = []\n")
    write(root, "crates/backup/Cargo.toml", "[features]\nsynthetic-native = []\n")
    write(root, "package.json", '{\n  "name": "fixture",\n  "version": "0.86.0"\n}\n')
    for path, _category, _kind in EXACT_RULED_PATHS:
        write(root, path, f"base placeholder for {path}\n")
    env = hermetic_env()
    subprocess.run(["git", "init", "-q"], cwd=root, check=True, env=env)
    subprocess.run(["git", "-C", str(root), "add", "-A"], check=True, env=env)
    subprocess.run(
        ["git", "-C", str(root), "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "base"],
        check=True,
        env=env,
    )


@unittest.skipUnless(shutil.which("git"), "git not available")
class UnknownPathFailClosed(unittest.TestCase):
    """End-to-end: unknown paths abort generation, fail closed.

    Pins the refusal at release-split-audit.py:1038-1040 (receipt
    44-postmerge-unknown-path-refusal): exit code 2, `UNCLASSIFIED paths:`
    on stderr with every unknown path exactly once on a two-space-indented
    line, stdout empty, no --out created (the refusal precedes the write
    at :1087-1089), and a pre-existing repo-relative --out left byte-for-byte
    untouched. main() excludes os.path.normpath(--out) from the scan while
    writing to root / args.out, so the fixture must pass a REPO-RELATIVE
    --out, exactly like the real invocation.
    """

    OUT_REL = "docs/test-audit.json"

    def setUp(self) -> None:
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="split-audit-failclosed-"))
        build_split_audit_repo(self.tmp)
        self.root = self.tmp.resolve()

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_generator(self) -> subprocess.CompletedProcess:
        return subprocess.run(
            [
                sys.executable,
                str(HERE / "release-split-audit.py"),
                "--root",
                str(self.root),
                "--base",
                "HEAD",
                "--out",
                self.OUT_REL,
            ],
            cwd=str(self.root),
            capture_output=True,
            text=True,
            env=hermetic_env(),
        )

    def apply_success_path_changes(self) -> None:
        # E1 setup: modify every exact-mapped path (committed in the base)
        # and add the extension-fallback neighbours (untracked).
        for path, _category, _kind in EXACT_RULED_PATHS:
            write(self.root, path, f"modified placeholder for {path}\n")
        for path in FALLBACK_NEIGHBOUR_FILE_PATHS:
            write(self.root, path, f"neighbour placeholder for {path}\n")

    def add_refusal_probes(self) -> None:
        for path in REFUSAL_PROBE_PATHS:
            write(self.root, path, f"unclassified probe for {path}\n")

    def refusal_paths(self, proc: subprocess.CompletedProcess) -> list:
        self.assertTrue(proc.stderr, "the refusal must list the unknown paths on stderr")
        lines = proc.stderr.splitlines()
        self.assertEqual(lines[0], "UNCLASSIFIED paths:", proc.stderr)
        listed = []
        for ln in lines[1:]:
            self.assertTrue(ln.startswith("  "), f"unknown paths must be two-space indented: {ln!r}")
            listed.append(ln[2:])
        return listed

    def test_success_path_classifies_every_mapped_and_fallback_path(self) -> None:
        # E1: exact rules and extension fallback both classify, no
        # UNCLASSIFIED anywhere, and the audit is written.
        self.apply_success_path_changes()
        proc = self.run_generator()
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stderr, "")
        out = self.root / self.OUT_REL
        self.assertTrue(out.is_file(), "the audit must be written on the success path")
        doc = json.loads(out.read_text())
        entries = {e["path"]: e for e in doc["files"]}
        self.assertEqual(
            sorted(entries),
            sorted([p for p, _c, _k in EXACT_RULED_PATHS] + list(FALLBACK_NEIGHBOUR_FILE_PATHS)),
            "exactly the modified mapped paths plus the added fallback neighbours",
        )
        for path, category, kind in EXACT_RULED_PATHS:
            with self.subTest(path=path):
                entry = entries[path]
                self.assertEqual(entry["status"], "modified")
                self.assertEqual(entry["category"], category)
                self.assertEqual(entry["evidence"]["kind"], kind)
        for path in FALLBACK_NEIGHBOUR_FILE_PATHS:
            with self.subTest(path=path):
                entry = entries[path]
                self.assertEqual(entry["status"], "added")
                self.assertEqual(entry["category"], "stage17-18")
                self.assertEqual(entry["evidence"]["kind"], "frontend-or-doc")
        for entry in doc["files"]:
            self.assertNotEqual(entry["category"], "UNCLASSIFIED")

    def test_unknown_paths_abort_generation_fail_closed(self) -> None:
        # E2: several unknown paths at once — all listed exactly once,
        # nothing written, stdout empty, exit 2.
        self.apply_success_path_changes()
        self.add_refusal_probes()
        proc = self.run_generator()
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(proc.stdout, "")
        self.assertFalse((self.root / self.OUT_REL).exists(), "no --out may be created on refusal")
        listed = self.refusal_paths(proc)
        self.assertEqual(len(listed), len(set(listed)), "each unknown path appears exactly once")
        self.assertEqual(set(listed), set(REFUSAL_PROBE_PATHS))
        known = {p for p, _c, _k in EXACT_RULED_PATHS} | set(FALLBACK_NEIGHBOUR_FILE_PATHS)
        self.assertFalse(set(listed) & known, "no mapped or fallback path may be refused")

    def test_existing_out_file_is_left_untouched_on_refusal(self) -> None:
        # E3: a pre-existing untracked --out (repo-relative) must not be
        # truncated or overwritten and must not itself be scanned as an
        # unknown .json path: main() excludes os.path.normpath(--out)
        # before classification.
        self.apply_success_path_changes()
        self.add_refusal_probes()
        out = self.root / self.OUT_REL
        out.parent.mkdir(parents=True, exist_ok=True)
        sentinel = b"pre-existing audit bytes \xef\xbb\xbf must not change"
        out.write_bytes(sentinel)
        proc = self.run_generator()
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(proc.stdout, "")
        self.assertEqual(out.read_bytes(), sentinel, "the refusal must happen before --out is opened")
        listed = self.refusal_paths(proc)
        self.assertEqual(set(listed), set(REFUSAL_PROBE_PATHS))
        self.assertNotIn(self.OUT_REL, listed, "repo-relative --out must be excluded from the scan")


if __name__ == "__main__":
    unittest.main()

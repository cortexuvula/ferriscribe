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
"""
from __future__ import annotations

import importlib.util
import pathlib
import shutil
import subprocess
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


if __name__ == "__main__":
    unittest.main()

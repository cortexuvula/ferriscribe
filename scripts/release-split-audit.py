#!/usr/bin/env python3
"""Release-split audit for the FerriScribe DB-safety branch (kanban t_896e316f).

Classifies EVERY path that differs from <base> (modified tracked files plus
untracked, non-ignored files) into one of:

  stage17-18       accepted DB-safety work; no Stage-19 gating involved
  stage19-dormant  every changed line sits behind the off-by-default
                   `synthetic-native` feature (attribute-gated, a `cfg!`
                   macro branch, a module declared — directly or through
                   any number of ancestors — under such a gate, an
                   optional dependency, a data/alternate config file only the
                   synthetic harness reads, or a move-only cfg(not(...)) re-wrap)
  shared           accepted-work file that ALSO carries synthetic-native-gated
                   additions, or a build manifest both graphs depend on
  release-meta     version bump, release notes, this audit, its generator,
                   regression tests and CI/security maintenance (not product code)

Each entry carries per-file gating evidence and a sha256 of the working-tree
bytes, so a reviewer can bind the audit to the exact content under review.
A path with no applicable rule aborts the run: nothing is left unclassified.

Usage:
  python3 scripts/release-split-audit.py --base master \\
      --out docs/release-0.86.0-split-audit.json [--receipts DIR]

--receipts (optional) embeds the verification runner's receipts: for every
`NN-name.cmd` file (line 1 = exit code, line 2 = exact command) the audit
records the command, exit code and the sha256/size of `NN-name.log`.
"""
from __future__ import annotations

import argparse
import bisect
import datetime
import hashlib
import json
import os
import re
import subprocess
import sys
from pathlib import Path

FEATURE = "synthetic-native"
CATEGORIES = ("stage17-18", "stage19-dormant", "shared", "release-meta")

# --------------------------------------------------------------------------
# git helpers
# --------------------------------------------------------------------------


def git(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=root, check=True, capture_output=True, text=True
    ).stdout


def changed_files(root: Path, base: str) -> list[tuple[str, str]]:
    """[(path, 'modified' | 'added'), ...] for every file that differs from base.

    `status` is relative to <base>, not to the index: a path absent from the
    base tree is 'added' whether it is still untracked or already committed."""
    in_base = set(git(root, "ls-tree", "-r", "--name-only", base).splitlines())
    modified = [p for p in git(root, "diff", "--name-only", base).splitlines() if p]
    untracked = [p for p in git(root, "ls-files", "--others", "--exclude-standard").splitlines() if p]
    seen: dict[str, str] = {}
    for p in modified + untracked:
        seen[p] = "added" if p not in in_base else "modified"
    return sorted(seen.items())


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# --------------------------------------------------------------------------
# Rust source lexer: blank out comments and string/char literals while keeping
# every offset, so bracket matching can run on the result. Line numbers map 1:1.
# --------------------------------------------------------------------------

_RAW_STR = re.compile(r'(?:b?r)(#*)"')
_RAW_IDENT = re.compile(r"r#[A-Za-z_]")


def blank_non_code(src: str) -> str:
    out = list(src)
    n = len(src)
    i = 0

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = src[i]
        prev = src[i - 1] if i else ""
        after_ident = prev.isalnum() or prev == "_"
        if c == "/" and not after_ident and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
            continue
        if c == "/" and not after_ident and src.startswith("/*", i):
            depth = 1
            j = i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
            continue
        m = _RAW_STR.match(src, i)
        if m and not after_ident:
            close = '"' + m.group(1)
            k = src.find(close, m.end())
            k = n if k < 0 else k + len(close)
            blank(i, k)
            i = k
            continue
        if c == "r" and not after_ident and _RAW_IDENT.match(src, i):
            i += 2
            continue
        if c == "b" and not after_ident and src.startswith('b"', i):
            j = i + 2
            while j < n and src[j] != '"':
                if src[j] == "\\":
                    j += 1
                j += 1
            j = min(j + 1, n)
            blank(i, j)
            i = j
            continue
        if c == '"' and not after_ident:
            j = i + 1
            while j < n and src[j] != '"':
                if src[j] == "\\":
                    j += 1
                j += 1
            j = min(j + 1, n)
            blank(i, j)
            i = j
            continue
        if c == "'" and not after_ident:
            if i + 1 < n and src[i + 1] == "\\":
                j = src.find("'", i + 2)
                j = n if j < 0 else j + 1
                blank(i, j)
                i = j
                continue
            if i + 2 < n and src[i + 2] == "'":
                blank(i, i + 3)
                i += 3
                continue
            i += 1  # lifetime or loop label
            continue
        if c == "b" and not after_ident and src.startswith("b'", i) and i + 3 < n and src[i + 3] == "'":
            blank(i, i + 4)
            i += 4
            continue
        i += 1
    return "".join(out)


class Lines:
    def __init__(self, text: str) -> None:
        self.starts = [0] + [m.end() for m in re.finditer(r"\n", text)]
        self.text = text
        self.count = len(self.starts)

    def of(self, offset: int) -> int:
        return bisect.bisect_right(self.starts, offset)

    def line(self, no: int) -> str:
        if no < 1 or no > self.count:
            return ""
        a = self.starts[no - 1]
        b = self.starts[no] if no < self.count else len(self.text)
        return self.text[a:b].rstrip("\n")


def match_bracket(clean: str, open_idx: int) -> int | None:
    """Index of the bracket closing clean[open_idx] ('(', '[' or '{'), or None."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    stack = [clean[open_idx]]
    i = open_idx + 1
    n = len(clean)
    while i < n and stack:
        ch = clean[i]
        if ch in pairs:
            stack.append(ch)
        elif ch in ")]}":
            if not stack or pairs[stack[-1]] != ch:
                return None
            stack.pop()
            if not stack:
                return i
        i += 1
    return None


def skip_trivia(clean: str, pos: int) -> int:
    """Skip whitespace, comments, doc comments and further attributes."""
    n = len(clean)
    while pos < n:
        while pos < n and clean[pos].isspace():
            pos += 1
        if clean.startswith("//", pos):
            j = clean.find("\n", pos)
            pos = n if j < 0 else j
            continue
        if clean.startswith("/*", pos):
            j = clean.find("*/", pos)
            pos = n if j < 0 else j + 2
            continue
        if clean.startswith("#[", pos):
            j = match_bracket(clean, pos + 1)
            if j is None:
                return n
            pos = j + 1
            continue
        return pos
    return pos


DECL_ITEM_KEYWORDS = re.compile(r"\b(fn|impl|trait|struct|enum|union|mod|use|type|const|static|extern|crate|macro_rules)\b")
BLOCK_STMT_KEYWORDS = re.compile(r"^(if|match|loop|while|for|unsafe)\b")


def item_end(clean: str, start: int) -> int:
    """Offset just past the item that begins at `start` (an attribute's owner)."""
    n = len(clean)
    j = start
    shape = None
    while j < n:
        ch = clean[j]
        if ch in "([":
            k = match_bracket(clean, j)
            if k is None:
                return n
            j = k + 1
            continue
        if ch == "{":
            shape = "block"
            break
        if ch == ";":
            shape = "semi"
            break
        if ch == ",":
            shape = "comma"
            break
        if clean.startswith("=>", j):
            shape = "arrow"
            break
        j += 1
    if shape is None:
        return n
    if shape == "semi" or shape == "comma":
        return j + 1
    if shape == "arrow":
        # match arm: a block arm runs to its closing brace, else to the next `,`
        q = j + 2
        while q < n:
            ch = clean[q]
            if ch in "([":
                k = match_bracket(clean, q)
                if k is None:
                    return n
                q = k + 1
                continue
            if ch == "{":
                k = match_bracket(clean, q)
                return n if k is None else k + 1
            if ch == ",":
                return q + 1
            q += 1
        return n
    head = clean[start:j]
    is_decl = DECL_ITEM_KEYWORDS.search(head) is not None
    k = match_bracket(clean, j)
    if k is None:
        return n
    end = k + 1
    if is_decl or BLOCK_STMT_KEYWORDS.match(clean[start:].lstrip()):
        return end
    # expression statement such as `let x = if cfg!(..) {A} else {B};`
    after = skip_trivia(clean, end)
    if after < n and clean.startswith("else", after):
        while after < n and clean.startswith("else", after):
            p = skip_trivia(clean, after + 4)
            if p < n and clean.startswith("if", p):
                q = p
                while q < n and clean[q] != "{":
                    if clean[q] == ";":
                        return end
                    q += 1
                b = match_bracket(clean, q)
                if b is None:
                    return n
                end = b + 1
            else:
                b = match_bracket(clean, p)
                if b is None:
                    return n
                end = b + 1
            after = skip_trivia(clean, end)
        if after < n and clean[after] == ";":
            end = after + 1
    return end


# --------------------------------------------------------------------------
# cfg predicate evaluation (only what this codebase uses)
# --------------------------------------------------------------------------


def split_top(s: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    cur: list[str] = []
    for ch in s:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
    if cur:
        parts.append("".join(cur))
    return [p for p in (x.strip() for x in parts) if p]


def eval_cfg(pred: str, env: dict) -> object:
    """Evaluate a cfg predicate; returns True/False/None (unknown atom)."""
    pred = pred.strip()
    m = re.match(r"^(not|all|any)\s*\((.*)\)$", pred, re.S)
    if m:
        fn, inner = m.group(1), m.group(2)
        vals = [eval_cfg(p, env) for p in split_top(inner)]
        if fn == "not":
            return None if vals[0] is None else (not vals[0])
        if fn == "all":
            if any(v is False for v in vals):
                return False
            return None if any(v is None for v in vals) else True
        if any(v is True for v in vals):
            return True
        return None if any(v is None for v in vals) else False
    m = re.match(r'^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*"([^"]*)"$', pred)
    if m:
        key, want = m.groups()
        if key == "feature":
            return env.get(want)
        if key == "target_os":
            return env.get("target_os") == want
        if key == "target_family":
            return env.get("target_family") == want
        return None
    if re.match(r"^[A-Za-z_][A-Za-z0-9_]*$", pred):
        return env.get(pred)
    return None


DEFAULT_ENV = {"test": False, "unix": True, "target_os": "macos", "target_family": "unix", "debug_assertions": True, FEATURE: False}
TEST_ENV = dict(DEFAULT_ENV, test=True)

# --------------------------------------------------------------------------
# gating regions of one Rust file
# --------------------------------------------------------------------------

ATTR = re.compile(r"#\[\s*!?cfg\s*\(")
MACRO = re.compile(r"cfg!\s*\(")


def gated_regions(src: str) -> list[dict]:
    """Regions of `src` whose compilation depends on the synthetic-native feature."""
    clean = blank_non_code(src)
    lines = Lines(src)
    regions: list[dict] = []
    for m in ATTR.finditer(src):
        open_idx = m.end() - 1  # the '(' of cfg(
        if clean[open_idx] != "(":
            # The `#[cfg(` text only occurs inside a string/comment (blanked in
            # `clean`), so there is no bracket here to balance.
            continue
        close = match_bracket(clean, open_idx)
        if close is None:
            continue
        pred = src[open_idx + 1 : close]
        if FEATURE not in pred:
            continue
        inner_attr = src.startswith("#![", m.start())
        attr_close = match_bracket(clean, src.index("[", m.start()))
        if attr_close is None:
            continue
        item_start = skip_trivia(clean, attr_close + 1)
        end = item_end(clean, item_start)
        default_val = eval_cfg(pred, DEFAULT_ENV)
        test_val = eval_cfg(pred, TEST_ENV)
        end_line = lines.of(end - 1) if end > item_start else lines.of(item_start)
        regions.append(
            {
                "kind": "attribute",
                "predicate": re.sub(r"\s+", " ", pred.strip()),
                "compiles_default": default_val,
                "compiles_test": test_val,
                "start_line": lines.of(m.start()),
                "attribute_end_line": lines.of(attr_close),
                "end_line": end_line,
                "owner": lines.line(lines.of(item_start)).strip()[:120],
                "inner_attribute": inner_attr,
            }
        )
    for m in MACRO.finditer(src):
        open_idx = m.end() - 1
        if clean[open_idx] != "(":
            continue
        close = match_bracket(clean, open_idx)
        if close is None:
            continue
        args = src[open_idx + 1 : close]
        if FEATURE not in args:
            continue
        j = close + 1
        n = len(clean)
        end = min(close + 1, n)
        while j < n:
            ch = clean[j]
            if ch in "([":
                k = match_bracket(clean, j)
                if k is None:
                    j = n
                    break
                j = k + 1
                continue
            if ch == "{":
                k = match_bracket(clean, j)
                end = n if k is None else k + 1
                break
            if ch in ";,":
                end = j + 1
                break
            if clean.startswith("=>", j):
                q = j + 2
                end = n
                while q < n:
                    ch2 = clean[q]
                    if ch2 in "([":
                        k = match_bracket(clean, q)
                        if k is None:
                            break
                        q = k + 1
                        continue
                    if ch2 == "{":
                        k = match_bracket(clean, q)
                        end = n if k is None else k + 1
                        break
                    if ch2 == ",":
                        end = q + 1
                        break
                    q += 1
                break
            j += 1
        start_line = lines.of(m.start())
        line_text = lines.line(start_line)
        if re.match(r"^\s*(pub\s+)?let\b", line_text):
            # `let x = if cfg!(..) {A} else {B};` — the whole statement is the restructure
            q = end
            while q < n:
                ch = clean[q]
                if ch == ";":
                    end = q + 1
                    break
                if ch in "([":
                    k = match_bracket(clean, q)
                    if k is None:
                        break
                    q = k + 1
                    continue
                if ch == "{":
                    k = match_bracket(clean, q)
                    if k is None:
                        break
                    end = k + 1
                    q = k + 1
                    continue
                q += 1
        regions.append(
            {
                "kind": "cfg!-macro",
                "predicate": re.sub(r"\s+", " ", args.strip()),
                "compiles_default": None,  # branch is compiled but constant-false
                "start_line": start_line,
                "end_line": lines.of(end - 1),
                "owner": line_text.strip()[:120],
            }
        )
    regions.sort(key=lambda r: (r["start_line"], r["end_line"]))
    return regions


# --------------------------------------------------------------------------
# diff parsing
# --------------------------------------------------------------------------

HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def diff_lines(root: Path, base: str, path: str) -> tuple[list[int], list[str]]:
    """(added new-file line numbers, removed line texts) for a modified file."""
    out = git(root, "diff", "-U0", "--no-color", base, "--", path)
    added: list[int] = []
    removed: list[str] = []
    new_no = 0
    for line in out.splitlines():
        h = HUNK.match(line)
        if h:
            new_no = int(h.group(3))
            continue
        if line.startswith(("+++", "---", "diff ", "index ")):
            continue
        if line.startswith("+"):
            added.append(new_no)
            new_no += 1
        elif line.startswith("-"):
            removed.append(line[1:])
        elif line.startswith(" "):
            new_no += 1
    return added, removed


def norm(s: str) -> str:
    return re.sub(r"\s+", " ", s.strip())


def is_comment_only(s: str) -> bool:
    t = s.strip()
    return t == "" or t.startswith(("//", "/*", "*")) or t.endswith("*/")


# --------------------------------------------------------------------------
# module-declaration lookup for Rust files
#
# A source file is compiled only if some ancestor declares it as a module,
# so the gate that makes a file dormant may sit any number of levels up.
# Rust 2018 module rules:
#   * `foo.rs` + `foo/` directory: `foo/child.rs` is declared by `mod child;`
#     in `foo.rs` (NOT in `foo/mod.rs` — the two layouts are exclusive);
#     `foo/mod.rs` is declared by `mod foo;` in the directory above.
#   * `#[path = "X"] mod name;` binds module `name` to file X. At the top
#     level of the declaring file, X resolves relative to that file's own
#     directory; the file name then has nothing to do with the module name,
#     so aliases are looked up by RESOLVED PATH, not by stem. (Attributes
#     inside an inline `mod x { … }` block follow a different rule and are
#     ignored — this codebase has none.)
# --------------------------------------------------------------------------

MOD_DECL = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")
PATH_ATTR_CLEAN = re.compile(r"#\[\s*path\s*=\s*\]")  # string literal is blanked in `clean`
PATH_ATTR_SRC = re.compile(r'#\[\s*path\s*=\s*"([^"]*)"\s*\]')


def _module_roots(root: Path, path: str) -> list[Path]:
    """Files that may declare `path` as a module BY NAME (Rust 2018 rules)."""
    p = Path(path)
    here = root / p.parent
    if p.name == "mod.rs":
        # `X/sub/mod.rs` is module `sub`, declared in `sub`'s PARENT module
        # root: `X/mod.rs` or `X.rs` (sitting next to `X/`), or the crate
        # root when `X` is the crate directory.
        above = here.parent
        return [above / "mod.rs", above.parent / f"{above.name}.rs", above / "lib.rs", above / "main.rs"]
    roots = [here / "mod.rs"]
    if p.parent.name:  # `foo/child.rs` -> `foo.rs` sitting next to the `foo/` directory
        roots.append(here.parent / f"{p.parent.name}.rs")
    roots += [here / "lib.rs", here / "main.rs"]
    return roots


def _existing(cands: list[Path], *exclude: Path) -> list[Path]:
    out: list[Path] = []
    for c in cands:
        if c in exclude or c in out or not c.is_file():
            continue
        out.append(c)
    return out


def _read(pp: Path) -> str | None:
    try:
        return pp.read_text(errors="replace")
    except OSError:
        return None


def _package_root(root: Path, path: str) -> Path:
    """Nearest ancestor directory of `path` (never above `root`) holding a Cargo.toml."""
    d = (root / Path(path)).parent
    while True:
        if (d / "Cargo.toml").is_file():
            return d
        if d == root or root not in d.parents:
            return root
        d = d.parent


def path_attr_declarations(text: str) -> list[tuple[int, int, str, str]]:
    """(attr_line, mod_line, path_literal, module_name) for every top-level
    `#[path = "…"] mod name;` in `text`."""
    clean = blank_non_code(text)
    lines = Lines(text)
    found: list[tuple[int, int, str, str]] = []
    for m in PATH_ATTR_CLEAN.finditer(clean):
        depth = clean.count("{", 0, m.start()) - clean.count("}", 0, m.start())
        if depth != 0:
            continue  # inside an inline module block: different resolution rule
        src = PATH_ATTR_SRC.match(text, m.start())
        if not src:
            continue
        attr_close = match_bracket(clean, text.index("[", m.start()))
        if attr_close is None:
            continue
        item = skip_trivia(clean, attr_close + 1)
        dm = MOD_DECL.match(clean[item:])
        if not dm:
            continue
        found.append((lines.of(m.start()), lines.of(item), src.group(1), dm.group(1)))
    return found


_SKIP_DIRS = {"target", "node_modules", ".git"}
_PATH_ATTR_HINT = re.compile(r"#\[\s*path\b")
_PATH_INDEX: dict[str, dict[str, list[tuple[str, int, str]]]] = {}


def path_alias_index(root: Path, path: str) -> dict[str, list[tuple[str, int, str]]]:
    """resolved file -> [(declaring file, mod line, shown text)] for every
    top-level `#[path = "…"] mod …;` in the package containing `path`.

    A `#[path]` alias may be written in ANY file of the package and point at
    any file (the literal resolves relative to the declaring file), so alias
    lookup cannot be restricted to the target's own directory."""
    pkg = _package_root(root, path)
    key = str(pkg)
    cached = _PATH_INDEX.get(key)
    if cached is not None:
        return cached
    index: dict[str, list[tuple[str, int, str]]] = {}
    for rs in sorted(pkg.rglob("*.rs")):
        if any(part in _SKIP_DIRS for part in rs.relative_to(pkg).parts[:-1]):
            continue
        text = _read(rs)
        if text is None or not _PATH_ATTR_HINT.search(text):
            continue
        lines = Lines(text)
        rel = str(rs.relative_to(root))
        for attr_line, mod_line, literal, _name in path_attr_declarations(text):
            target = os.path.normpath(os.path.join(str(rs.parent), literal))
            shown = f'{lines.line(mod_line).strip()}  (#[path = "{literal}"] at line {attr_line})'
            index.setdefault(target, []).append((rel, mod_line, shown))
    _PATH_INDEX[key] = index
    return index


def module_declaration_sites(root: Path, path: str) -> list[tuple[str, int, str]]:
    """Every `mod X;` that declares `path`: (declaring_file, line, line_text).

    Name-based matches come from the module roots of `path`; `#[path]`
    aliases come from the package-wide alias index, matched by resolved
    path (the module name then has nothing to do with the file stem)."""
    p = Path(path)
    full = root / p
    roots = _existing(_module_roots(root, path), full)
    sites: list[tuple[str, int, str]] = []
    if p.name not in ("lib.rs", "main.rs"):
        name = p.parent.name if p.name == "mod.rs" else p.stem
        pat = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+" + re.escape(name) + r"\s*;", re.M)
        for pp in roots:
            text = _read(pp)
            if text is None:
                continue
            m = pat.search(text)
            if m:
                sites.append((str(pp.relative_to(root)), text.count("\n", 0, m.start()) + 1, m.group(0).strip()))
    for site in path_alias_index(root, path).get(os.path.normpath(str(full)), []):
        if site not in sites:
            sites.append(site)
    return sites


def module_declaration_site(root: Path, path: str) -> tuple[str, int, str] | None:
    """First `mod X;` that declares `path`, or None (crate root / orphan)."""
    sites = module_declaration_sites(root, path)
    return sites[0] if sites else None


def gated_declaration_guard(root: Path, path: str, _seen: set[str] | None = None) -> dict | None:
    """If `path` is a module declared (directly or transitively) under a
    synthetic-native gate, say where.

    Walks path -> declaring file -> its declaring file -> … and reports the
    gate only when EVERY declaration chain of `path` ends in an attribute
    region that compiles neither under default features nor under `cfg(test)`
    (a module plain `cargo test` compiles is test infrastructure, not
    dormant code). A file reachable through any ungated chain is not dormant.
    """
    seen = _seen if _seen is not None else set()
    if path in seen:
        return None  # declaration cycle: treat as unguarded (conservative)
    seen = set(seen)
    seen.add(path)
    sites = module_declaration_sites(root, path)
    if not sites:
        return None
    resolved: list[dict] = []
    for parent, ln, text in sites:
        step = {"module": path, "declared_at": f"{parent}:{ln}", "declaration": text}
        pregions = gated_regions((root / parent).read_text(errors="replace"))
        guard = next(
            (
                r
                for r in pregions
                if r["kind"] == "attribute"
                and r["start_line"] <= ln <= r["end_line"]
                and r.get("compiles_default") is False
                and r.get("compiles_test") is False
            ),
            None,
        )
        if guard:
            gate = f"{parent}:{guard['start_line']} #[cfg({guard['predicate']})]"
            resolved.append({"gate": gate, "chain": [step], "gate_predicate": guard["predicate"]})
            continue
        upstream = gated_declaration_guard(root, parent, seen)
        if upstream is None:
            return None  # an ungated declaration chain reaches this file
        resolved.append({"gate": upstream["gate"], "chain": [step, *upstream["chain"]], "gate_predicate": upstream.get("gate_predicate")})
    first = resolved[0]
    out = {
        "declared_at": first["chain"][0]["declared_at"],
        "declaration": first["chain"][0]["declaration"],
        "guard": first["gate"] if len(first["chain"]) == 1 else f"transitive: {first['gate']}",
        "gate": first["gate"],
        "gate_predicate": first.get("gate_predicate"),
        "chain": first["chain"],
    }
    if len(resolved) > 1:
        out["alternate_declaration_chains"] = len(resolved) - 1
        out["alternate_gates"] = [r["gate"] for r in resolved[1:]]
    return out


# --------------------------------------------------------------------------
# static rules for non-Rust paths
# --------------------------------------------------------------------------

MANIFEST_NOTE = {
    "Cargo.toml": "workspace manifest: adds `exclude = [\"vendor/tauri-plugin-single-instance-stage19\"]` (the optional Stage-19 dependency is not a workspace member); accepted advisory clearance also raises rust-version to 1.89 and rusqlite to 0.42 (SQLCipher 4.20.0 / SQLite 3.54.1)",
    "crates/db/Cargo.toml": "manifest: declares `[features] synthetic-native = []` (default = []) next to the accepted custody/pool dependency additions (sha2, fs2, libc, rusqlite `hooks` for the Stage10 C2 test mechanism); advisory clearance aligns r2d2_sqlite 0.37 with rusqlite 0.42",
    "crates/security/Cargo.toml": "manifest: adds `[features] default = []` / `synthetic-native = []` only",
    "crates/backup/Cargo.toml": "manifest: adds `synthetic-verifier = []` and `synthetic-native = [medical-security/synthetic-native, medical-db/synthetic-native]` (both off by default) next to the accepted verifier binaries and dependencies (fs2, rcgen, tokio-rustls, rustls-pemfile); advisory clearance raises rust-version to 1.89",
    "crates/processing/Cargo.toml": "manifest: the synthetic PDF fixture builder's `[dev-dependencies]` lopdf 0.42 -> 0.47, pinned level with the runtime parser's lopdf (via the pdf-extract fork pin) so the tree carries one lopdf beside printpdf's; no product-code or Stage-19 gating change",
    "src-tauri/Cargo.toml": "manifest: `[features] default = []`; `synthetic-native = [custom-protocol, medical-*/synthetic-native, dep:stage19-single-instance]`; line 75 declares the optional path dependency `stage19-single-instance` -> vendor/tauri-plugin-single-instance-stage19; version carrier 0.85.1 -> 0.86.0",
    "Cargo.lock": "lockfile: new accepted dependencies, the optional stage19-single-instance path package, the rust-medical-assistant 0.86.0 version bump, and reviewed dependency/advisory updates including rusqlite 0.42 / libsqlite3-sys 0.40 / quinn-udp 0.5.16",
}

STATIC_RULES: dict[str, tuple[str, dict]] = {
    "src-tauri/src/synthetic_native.sb": (
        "stage19-dormant",
        {
            "kind": "data-file",
            "detail": "sandbox-exec profile for the synthetic native launch; include_str!'d only from synthetic_native-gated modules (crates/backup/src/synthetic_native.rs:192,407; src-tauri/src/synthetic_native/runtime.rs:112) and the ops harness. Never read by default builds. Pinned by the Stage-19 lane (sha256 1d351bf6…) — committed byte-for-byte, untouched.",
        },
    ),
    "src-tauri/tauri.synthetic.conf.json": (
        "stage19-dormant",
        {
            "kind": "alternate-tauri-config",
            "detail": "alternate Tauri config (identifier com.ferriscribe.synthetic.db-safety.stage19) consumed only through `tauri build --config` by the synthetic harness; not referenced anywhere in the default build graph. Version string bumped 0.85.1→0.86.0 so a synthetic binary cannot report a stale version.",
        },
    ),
    "src-tauri/synthetic/tauri.conf.json": (
        "stage19-dormant",
        {
            "kind": "alternate-tauri-config",
            "detail": "alternate Tauri config consumed only by `tauri::generate_context!(\"synthetic/tauri.conf.json\")` at src-tauri/src/lib.rs:931 (inside `#[cfg(feature = \"synthetic-native\")]`) and synthetic_native/probe.rs:191. Version string bumped 0.85.1→0.86.0.",
        },
    ),
}


def static_rule_for(path: str) -> tuple[str, dict] | None:
    if path in STATIC_RULES:
        return STATIC_RULES[path]
    if path in (
        ".github/workflows/audit.yml",
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
        ".github/workflows/probe-keyring.yml",
        "README.md",
        "docs/security/RUSTSEC-2026-0429-exception.md",
        "scripts/audit-0429-guard.mjs",
        "tsconfig.node.json",
    ):
        return (
            "release-meta",
            {"kind": "release-maintenance", "detail": "reviewed CI, release documentation or advisory-clearance maintenance; no Stage-19 product code"},
        )
    if path == "package-lock.json":
        return (
            "release-meta",
            {"kind": "npm-lockfile", "detail": "npm-managed dependency updates and root version alignment to 0.86.0; not a check-version-sync carrier; never hand-edited"},
        )
    if path == "scripts/transcript-layout/verify.py":
        return (
            "stage17-18",
            {"kind": "frontend-test-harness", "detail": "synthetic rendered-UI acceptance harness for the accepted stages; no Stage-19 gating or Rust product code"},
        )
    if path in ("package.json", "src-tauri/tauri.conf.json"):
        return (
            "release-meta",
            {"kind": "version-carrier", "detail": "application version carrier (scripts/check-version-sync.mjs); 0.85.1 → 0.86.0"},
        )
    if path in MANIFEST_NOTE:
        return ("shared", {"kind": "cargo-manifest", "detail": MANIFEST_NOTE[path]})
    if path.startswith("vendor/tauri-plugin-single-instance-stage19/"):
        return (
            "stage19-dormant",
            {
                "kind": "optional-dependency",
                "declared": "src-tauri/Cargo.toml:75 (optional = true, features = [\"synthetic-native\"])",
                "enabled_by": "src-tauri/Cargo.toml:22 synthetic-native = […, \"dep:stage19-single-instance\"]",
                "workspace": "Cargo.toml:2 exclude = [\"vendor/tauri-plugin-single-instance-stage19\"]",
                "detail": "vendored crates.io package (tauri-plugin-single-instance 2.5.4 with the Stage-19 synthetic-native feature); compiled only when the tauri crate is built with --features synthetic-native",
            },
        )
    if path.startswith("docs/release-0.86.0") or path in ("CHANGELOG.md", "scripts/release-split-audit.py", "scripts/test_release_split_audit.py"):
        kind = "release-artefact-test" if path.endswith("test_release_split_audit.py") else "release-artefact"
        return ("release-meta", {"kind": kind, "detail": "release split artefact (notes / audit / generator / generator regression tests)"})
    return None


# --------------------------------------------------------------------------
# classification
# --------------------------------------------------------------------------


def classify_rust(root: Path, base: str, path: str, status: str) -> dict:
    src = (root / path).read_text(errors="replace")
    lines = Lines(src)
    regions = gated_regions(src)
    regions_summary = [
        {k: r.get(k) for k in ("kind", "predicate", "compiles_default", "start_line", "end_line", "owner")}
        for r in regions
    ]
    unknown = [r["predicate"] for r in regions if r["kind"] == "attribute" and r.get("compiles_default") is None]
    if status == "modified":
        added, removed = diff_lines(root, base, path)
    else:
        added = list(range(1, lines.count + 1))
        removed = []
    removed_norm = {norm(x) for x in removed}
    enabled = [r for r in regions if r["kind"] == "cfg!-macro" or r.get("compiles_default") is not True]
    disabled = [r for r in regions if r["kind"] == "attribute" and r.get("compiles_default") is True]
    attribute_lines = set()
    for r in regions:
        if r["kind"] == "attribute":
            attribute_lines.update(range(r["start_line"], r.get("attribute_end_line", r["start_line"]) + 1))

    def in_regions(ln: int, rs: list[dict]) -> bool:
        return any(r["start_line"] <= ln <= r["end_line"] for r in rs)

    m = {"added": len(added), "removed": len(removed), "added_in_enabled_gates": 0, "added_in_cfg_not_regions": 0, "added_outside_gates": 0, "attribute_lines": 0, "substantive_default_path_changes": 0}
    substantive: list[str] = []
    for ln in added:
        text = lines.line(ln)
        if in_regions(ln, enabled):
            m["added_in_enabled_gates"] += 1
            continue
        if ln in attribute_lines:
            m["attribute_lines"] += 1
            continue
        if in_regions(ln, disabled):
            m["added_in_cfg_not_regions"] += 1
        else:
            m["added_outside_gates"] += 1
        # default-build content: a pure re-indentation of a removed line is a move;
        # blank and comment-only lines are not behaviour
        if is_comment_only(text):
            continue
        if norm(text) and norm(text) not in removed_norm:
            m["substantive_default_path_changes"] += 1
            if len(substantive) < 12:
                substantive.append(f"{ln}: {text.strip()[:110]}")
    evidence: dict = {"kind": "rust-source", "synthetic_native_regions": regions_summary, "unknown_predicates": unknown, "metrics": m}
    has_token = FEATURE in src
    # Module ancestry applies to every Rust file, token or not, added or
    # modified: a file declared (transitively) under a synthetic-native gate
    # is absent from default AND test builds whatever it contains.
    guard = gated_declaration_guard(root, path)
    if not has_token:
        if guard:
            return {"category": "stage19-dormant", "evidence": {**evidence, "gating": "module-declaration", **guard, "review": DORMANT_DESCENDANT_REVIEW}}
        if status == "modified":
            return {"category": "stage17-18", "evidence": {**evidence, "gating": "none — file does not mention synthetic-native and is not declared under a gated module; every change is accepted work"}}
        return {"category": "stage17-18", "evidence": {**evidence, "gating": "none — added file does not mention synthetic-native and is not declared under a gated module"}}
    inner = [r for r in regions if r.get("inner_attribute")]
    if inner:
        return {"category": "stage19-dormant", "evidence": {**evidence, "gating": "inner-attribute", "guard": f"{inner[0]['start_line']}: #![cfg({inner[0]['predicate']})]"}}
    if guard:
        return {"category": "stage19-dormant", "evidence": {**evidence, "gating": "module-declaration", **guard, "review": DORMANT_DESCENDANT_REVIEW}}
    if status == "added":
        if m["substantive_default_path_changes"] == 0:
            return {"category": "stage19-dormant", "evidence": {**evidence, "gating": "every line of the added file sits inside a synthetic-native gate or a cfg! macro site"}}
        return {"category": "shared", "evidence": {**evidence, "gating": "mixed — accepted-work file that also carries synthetic-native-gated items", "default_path_change_examples": substantive, "review": SHARED_REVIEWS.get(path)}}
    if m["substantive_default_path_changes"] == 0:
        gating = "every added line is inside a synthetic-native gate or a cfg! macro site"
        if m["added_in_cfg_not_regions"] > 0 or m["added_outside_gates"] > 0:
            gating = "pure re-gating: the added attribute/comment lines plus gated additions; every added line outside a gate is a re-indentation of a removed line (default-build content unchanged)"
        return {"category": "stage19-dormant", "evidence": {**evidence, "gating": gating, "review": DORMANT_REVIEWS.get(path)}}
    return {"category": "shared", "evidence": {**evidence, "gating": "mixed — accepted-work changes on the default path plus synthetic-native-gated additions (statement-level probes / alternate data-dir / restart paths)", "default_path_change_examples": substantive, "review": SHARED_REVIEWS.get(path)}}


DORMANT_DESCENDANT_REVIEW = (
    "Stage-19 source that exists only as a descendant of the `synthetic_native` module: it carries no cfg attribute of its own "
    "because the whole module is declared under #[cfg(feature = \"synthetic-native\")] in src-tauri/src/lib.rs (see `chain`). "
    "Absent from default builds and from plain `cargo test`; compiled only with --features synthetic-native."
)


# Line-by-line reading of every synthetic-native hunk in the shared and re-gated
# files (done by the release-split author, run 3405). The non-gated changes in the
# shared files are attributed to the accepted stages by provenance, not re-reviewed here.
DORMANT_REVIEWS: dict[str, str] = {
    "crates/security/src/machine_id.rs": "The only change is `let raw = if cfg!(feature = \"synthetic-native\") { \"FERRISCRIBE-STAGE19-SYNTHETIC-MACHINE\" } else { raw_machine_id()? };` — the default branch is master's expression verbatim; the cfg! is constant-false in default builds.",
    "src-tauri/src/main.rs": "Two gated `if` statements (`synthetic_native::launch::prepare()` admission refusal and `ownership::record_ocr_entry()` refusal) — compiled only with --features synthetic-native; the default `main` is master's.",
    "src-tauri/src/commands/screenshot_ocr.rs": "Pure re-gating of notify_desktop / spawn_notification / applescript_escape: the cfg predicates gain `not(feature = \"synthetic-native\")` and a synthetic no-op notify_desktop is added. On a default macOS build the compiled set is identical to master (real notify_desktop, osascript spawn_notification, applescript_escape). Only two comment lines were added outside the attributes.",
}
SHARED_REVIEWS: dict[str, str] = {
    "crates/security/src/keychain.rs": "Outside the gates: the Stage12 D2 `delete_secret` API (accepted). Gated: SYNTHETIC_OS_ATTEMPTS static/accessor/refuse fn; `cfg!(feature = \"synthetic-native\")` added to the two existing test-harness conditions (constant-false in default builds); `refuse_synthetic_os_access();` statements; the `None if cfg!(feature)` sentinel arm.",
    "crates/db/src/ownership.rs": "Accepted DB-07 data-directory ownership lease module. The only gated item is `qualification_descriptor()` (line 122, `#[cfg(all(unix, feature = \"synthetic-native\"))]`), absent from default builds.",
    "crates/backup/src/job.rs": "Accepted Stage07 B2b2 remote-retention job work. Gated: `target_drill_staging` re-route (251) and `before_target_drill` fault arming (791), both `#[cfg(all(unix, feature = \"synthetic-native\"))]` statements.",
    "crates/backup/src/lib.rs": "Accepted backup library additions (verifier, restore_flow, retention, source_remote, coverage…). Gated: the `pub mod synthetic_native;` declaration (44, `#[cfg(all(unix, feature = \"synthetic-native\"))]`).",
    "crates/backup/src/main.rs": "Accepted CLI / restore-flow work. Gated: `main()` is split — the synthetic build runs `synthetic_native::prepare` first and otherwise returns early; the default build is exactly `run_cli(&args)`, the original body moved verbatim into `fn run_cli`. Restore resolver: default = `restore_flow::default_live_dir_check` (1009), synthetic = `synthetic_native::live_dir` (1007).",
    "src-tauri/src/lib.rs": "Accepted: edit_coordinator/cleanup_drain modules, ownership-lease initialization, command registrations. Gated: `pub mod synthetic_native` (37), `extern crate self as rust_medical_assistant_lib` (41), `use stage19_single_instance as tauri_plugin_single_instance` (43 — the production plugin name resolves to the vendored crate only in synthetic builds), log_dir alternate (100/102: default branch byte-identical to master), 32 `stage19_*` invoke-handler entries (613–687), shutdown/ownership statements, `register_updater` (default build registers the updater plugin exactly as master did inline), `app_context_for_runtime` (default = `generate_context!()`), and the single-instance OCR delegation body (default branch = the original two statements, re-indented inside `#[cfg(not(feature))] { }`).",
    "src-tauri/src/state.rs": "Accepted: `canonical_data_dir()`, `PRIMARY_ACCOUNT`, ownership-aware initialization. Gated: the synthetic `canonical_data_dir` branch (804); the default branch is `dirs::data_dir()…/rust-medical-assistant`.",
    "src-tauri/src/commands/quit.rs": "Accepted: retry-draft barrier and settle sequencing. Gated: `synthetic_native::shutdown::{track,terminal,event}` statements only (371, 506, 741, 761).",
    "src-tauri/src/commands/restart.rs": "Accepted: `try_mark_quitting`, `RETRY_DRAFTS_UNPERSISTED` barrier (`persist_all_retry_drafts`), pending-edit snapshot semantics, `edit_barrier::prepare_restart` frontier. Gated: `synthetic_prepare_restart` fn (463) and the synthetic `let frontier = synthetic_prepare_restart(&app)` alternative (499); the default build takes `edit_barrier::prepare_restart(&app, &state)` (497).",
    "src-tauri/src/commands/edit_barrier.rs": "Accepted Stage 16/17 close/quit/restart barrier. Gated: two `synthetic_native::shutdown::event` statements (43, 139).",
    "src-tauri/src/commands/generation/mod.rs": "Accepted E2 generation changes. Gated: `pub(crate) mod stage19;` (31).",
    "src-tauri/src/edit_coordinator.rs": "Accepted E1/E2 edit coordinator. One `#[cfg(any(test, feature = \"synthetic-native\"))]` test-only constructor (596) — compiled by `cargo test` as test infrastructure, never by default builds.",
    "src-tauri/src/sharing_vocab_api/mobile.rs": "Accepted: producer admission on authenticated mobile PUT. Gated: `synthetic_native::mobile::handler_entered` statement (965).",
    "src-tauri/src/sharing_vocab_api/mod.rs": "Accepted router assembly changes. Gated: the `stage19_router` fn (217).",
    "src-tauri/src/sweeps.rs": "Accepted Stage10 C2 cleanup-drain sweep. Gated: `synthetic_native::backup::after_purge_commit` statement (580).",
}

DOC_NOTES: dict[str, str] = {
    "docs/stage16-e1c.md": "HISTORICAL candidate record (Stage16 E1c wiring round, 2026-11-12): its header says INCOMPLETE / 'do not approve or ship this source' because the rich-editor reactive loop was still failing AT THAT ROUND. Later Stage 17/18 rounds repaired and accepted the editor wiring (sealed rendered-UI acceptance). Kept verbatim as campaign evidence; it does not describe the shipped state.",
}


# --------------------------------------------------------------------------
# main
# --------------------------------------------------------------------------


def feature_gate_evidence(root: Path) -> list[dict]:
    out = []
    for rel in ("src-tauri/Cargo.toml", "crates/db/Cargo.toml", "crates/security/Cargo.toml", "crates/backup/Cargo.toml"):
        text = (root / rel).read_text()
        default_line = feature_line = None
        in_features = False
        for i, ln in enumerate(text.splitlines(), 1):
            s = ln.strip()
            if s.startswith("[features]"):
                in_features = True
                continue
            if in_features and s.startswith("["):
                break
            if in_features:
                if re.match(r"^default\s*=", s):
                    default_line = f"{rel}:{i} {s}"
                if s.startswith(FEATURE + " ") or s.startswith(FEATURE + "="):
                    feature_line = f"{rel}:{i} {s}"
        out.append({"manifest": rel, "default": default_line, "feature": feature_line})
        if default_line is None:
            out[-1]["default_note"] = "no `default` key in [features]: cargo's implicit default feature set is empty, so the feature is off unless requested with --features"
    tauri = (root / "src-tauri/Cargo.toml").read_text().splitlines()
    dep = next((f"src-tauri/Cargo.toml:{i} {s.strip()}" for i, s in enumerate(tauri, 1) if s.startswith("stage19-single-instance")), None)
    ws = (root / "Cargo.toml").read_text().splitlines()
    excl = next((f"Cargo.toml:{i} {s.strip()}" for i, s in enumerate(ws, 1) if s.startswith("exclude")), None)
    return out + [{"optional_dependency": dep}, {"workspace_exclude": excl}]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--receipts", default=None)
    ap.add_argument("--root", default=".")
    args = ap.parse_args()
    root = Path(args.root).resolve()

    base_sha = git(root, "rev-parse", args.base).strip()
    files = changed_files(root, args.base)
    out_rel = os.path.normpath(args.out)
    files = [(p, s) for p, s in files if os.path.normpath(p) != out_rel]
    entries = []
    unclassified = []
    for path, status in files:
        full = root / path
        entry = {"path": path, "status": status, "sha256": sha256_file(full) if full.is_file() else None, "bytes": full.stat().st_size if full.is_file() else None}
        rule = static_rule_for(path)
        if rule:
            entry["category"], entry["evidence"] = rule
        elif path.endswith((".rs", ".inc")):
            res = classify_rust(root, args.base, path, status)
            entry["category"], entry["evidence"] = res["category"], res["evidence"]
        elif path.endswith((".ts", ".svelte", ".css", ".md", ".mjs")):
            entry["category"] = "stage17-18"
            entry["evidence"] = {"kind": "frontend-or-doc", "gating": "n/a — frontend/UI/test fixture or documentation from the accepted stages; never compiled into the Rust default graph"}
            if path in DOC_NOTES:
                entry["evidence"]["note"] = DOC_NOTES[path]
        else:
            unclassified.append(path)
            entry["category"] = "UNCLASSIFIED"
        entries.append(entry)
    if unclassified:
        print("UNCLASSIFIED paths:", *unclassified, sep="\n  ", file=sys.stderr)
        return 2
    entries.sort(key=lambda e: e["path"])
    counts = {c: sum(1 for e in entries if e["category"] == c) for c in CATEGORIES}
    tree_digest = hashlib.sha256("".join(f"{e['path']}\0{e['sha256']}\n" for e in entries).encode()).hexdigest()
    status_entries = len([l for l in git(root, "status", "--short").splitlines() if l.strip()])

    verification: list[dict] | None = None
    verification_env: list[str] | None = None
    if args.receipts:
        rdir = Path(args.receipts)
        verification = []
        for cmd in sorted(rdir.glob("*.cmd")):
            lines = cmd.read_text().splitlines()
            name = cmd.name[: -len(".cmd")]
            log = rdir / f"{name}.log"
            verification.append(
                {
                    "step": name,
                    "command": lines[1] if len(lines) > 1 else "",
                    "exit_code": int(lines[0]) if lines and lines[0].strip().lstrip("-").isdigit() else None,
                    "log_sha256": sha256_file(log) if log.exists() else None,
                    "log_bytes": log.stat().st_size if log.exists() else None,
                }
            )
        env = rdir / "00-env.txt"
        verification_env = env.read_text().splitlines() if env.exists() else []

    doc = {
        "schema": "ferriscribe-release-split-audit/v1",
        "generated_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "generator": "python3 scripts/release-split-audit.py --base %s --out %s%s" % (args.base, args.out, (" --receipts " + args.receipts) if args.receipts else ""),
        "branch": git(root, "branch", "--show-current").strip(),
        "base": {"ref": args.base, "commit": base_sha},
        "version": json.loads((root / "package.json").read_text())["version"],
        "counts": {"git_status_entries": status_entries, "files": len(entries), "modified": sum(1 for e in entries if e["status"] == "modified"), "added": sum(1 for e in entries if e["status"] == "added"), **counts},
        "tree_digest_sha256": tree_digest,
        "self": {"path": out_rel, "note": "this audit file is excluded from `files` (it cannot carry its own digest); it is a release-meta path"},
        "feature_gates": feature_gate_evidence(root),
        "categories": {
            "stage17-18": "accepted DB-safety work with no Stage-19 gating",
            "stage19-dormant": "every changed line is inert in default builds: behind #[cfg(feature = \"synthetic-native\")], a cfg! macro branch that is constant-false, a module declared (directly or through any number of ancestors) under such a gate, an optional dependency, an alternate config only the synthetic harness loads, or a move-only #[cfg(not(feature = \"synthetic-native\"))] re-wrap of the original code",
            "shared": "accepted-work file that also carries synthetic-native-gated statement-level probes/alternate paths, or a cargo manifest/lockfile both graphs depend on",
            "release-meta": "version carriers, release notes, CHANGELOG, this audit, its generator, regression tests, npm lockfile and CI/security maintenance (not product code)",
        },
        "verification": {"env": verification_env, "steps": verification},
        "files": entries,
    }
    out = root / args.out
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(doc, indent=2) + "\n")
    print(json.dumps(doc["counts"]))
    for e in entries:
        if e["category"] == "shared" and e["path"].endswith(".rs"):
            print("shared:", e["path"], json.dumps(e["evidence"].get("metrics")))
    return 0


if __name__ == "__main__":
    sys.exit(main())

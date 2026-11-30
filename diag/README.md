# diag/ — Windows loader-entrypoint diagnostics (kanban t_c34d0c71)

Owned diagnostic assets for the FerriScribe Windows lib-test loader failure:

- Hosted Windows runs `46356532719`/job `141641821690` (PR155 `63431242`) and
  `46356528385`/job `141641806873` (PR154 `1487d49e`) both compile and LINK
  `target\debug\build\rust-medical-assistant\<hash>\out\rust_medical_assistant_lib-<hash>.exe`,
  then exit `0xC0000139` (STATUS_ENTRYPOINT_NOT_FOUND) at process start —
  before the harness prints `running N tests`, so zero geometry executes.
- The parent card froze PR154/PR155; this branch never touches them.

## Contents

- `ldprobe.rs` — standalone Windows loader probe (plain `rustc`, no crates):
  parses the target PE's static + delay-load import directories, then, from a
  process whose application directory IS the target's directory, calls
  `LoadLibraryExW(name, 0, 0)` for each imported DLL (the exact resolution the
  loader performs) and `GetProcAddress` for every imported name/ordinal. A
  failed load is reported with the loader's own error (126 = module not found,
  127 = entry point not found = the NTSTATUS above); failing chains are drilled
  recursively by replaying the documented search order. Also dumps the
  embedded RT_MANIFEST and the load-config `DependentLoadFlags`.
- `../.github/workflows/loader-diag.yml` — matrix over three exact refs:
  `1487d49e` (PR154 head), `63431242` (PR155 head), and
  `221b69b2` = `5e2b14fd` (PR154's base, xcap 0.4.1) + ONLY the
  Codie-approved cfg unit `8375b737` cherry-picked, so the baseline links the
  Windows lib test without pulling in xcap 0.9.8. That third leg separates
  "inherited from the pre-xcap-0.9 graph" from "introduced by the migration".

## Parser validation (off-Windows, before any push)

Cross-checked against `llvm-objdump -p` on this machine:
- `webview2-com-sys-0.39.1/x64/WebView2Loader.dll` (MSVC, PE32+): 1 static
  import DLL (KERNEL32, 86 functions) + 2 delay-load DLLs — matches the
  image's import and delay-import directories (0x60 = 3 descriptors).
- cross-compiled `x86_64-pc-windows-gnu` Rust exe: 14 import DLLs / 197
  functions — exactly the 14 `DLL Name` entries llvm-objdump prints
  (incl. `api-ms-win-crt-*`, `bcryptprimitives.dll`).
- Type-checks clean for `x86_64-pc-windows-msvc` (zero warnings).

## Output contract

`--json` writes one JSON document: PE header facts, every import entry
(load_ok / error / resolved path / missing export names / drilldown
children), the manifest text, and a summary naming the first missing export.
Text output is the same information, line-oriented.

Paths, versions, hashes, error codes and import/export tables only — no
environment dumps, no tokens.

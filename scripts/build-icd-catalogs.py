#!/usr/bin/env python3
"""Reproducibly build offline gzipped ICD-10-CM and WHO ICD-11 MMS catalogs.

Downloads the pinned official CDC/CMS FY2026 ICD-10-CM and WHO ICD-11 MMS
2025-01 release archives, verifies their exact SHA-256 checksums, and emits
deterministic gzipped JSON catalogs (`mtime=0`, sorted entries/keys) under
`crates/core/data/`.

Sources & Licensing:
- ICD-10-CM (FY2026): US CDC / NCHS / CMS — Public Domain (US Government work).
- ICD-11 MMS (2025-01): World Health Organization — CC BY-ND 3.0 IGO.
  Retains verbatim official WHO codes, unmodified official titles (with only
  SimpleTabulation leading `- ` tree-indent markers stripped), and official
  WHO Foundation/Linearization URIs per WHO ICD-11 License §§1.2.2(c)–1.2.4.
"""

from __future__ import annotations

import csv
import gzip
import hashlib
import io
import json
import pathlib
import re
import sys
import urllib.request
import zipfile
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "crates" / "core" / "data"

ICD10_SOURCE = {
    "name": "CDC/CMS ICD-10-CM FY2026",
    "release": "FY2026",
    "license": "Public Domain (U.S. Government Work — CDC/NCHS/CMS)",
    "url": "https://ftp.cdc.gov/pub/Health_Statistics/NCHS/Publications/ICD10CM/2026/icd10cm-Code%20Descriptions-2026.zip",
    "sha256": "a852eb91b3344ae38476e63816976ee1eeb94dcced7151118324f060e8499f88",
    "member": "icd10cm-order-2026.txt",
}

ICD11_SOURCE = {
    "name": "WHO ICD-11 MMS (Mortality and Morbidity Statistics) 2025-01",
    "release": "2025-01",
    "license": "CC BY-ND 3.0 IGO (World Health Organization)",
    "url": "https://icdcdn.who.int/static/releasefiles/2025-01/SimpleTabulation-ICD-11-MMS-en.zip",
    "sha256": "2290f36f24ed16e73e1b9e06fb394c6343ad7ad74b2032629fe33f00f26447eb",
    "member": "SimpleTabulation-ICD-11-MMS-en.txt",
}

ICD10_CHAPTERS: list[tuple[str, str, str]] = [
    ("A00", "B99", "A00-B99 Certain infectious and parasitic diseases"),
    ("C00", "D49", "C00-D49 Neoplasms"),
    ("D50", "D89", "D50-D89 Diseases of the blood and immune mechanism"),
    ("E00", "E89", "E00-E89 Endocrine, nutritional and metabolic diseases"),
    ("F01", "F99", "F01-F99 Mental, behavioral and neurodevelopmental disorders"),
    ("G00", "G99", "G00-G99 Diseases of the nervous system"),
    ("H00", "H59", "H00-H59 Diseases of the eye and adnexa"),
    ("H60", "H95", "H60-H95 Diseases of the ear and mastoid process"),
    ("I00", "I99", "I00-I99 Diseases of the circulatory system"),
    ("J00", "J99", "J00-J99 Diseases of the respiratory system"),
    ("K00", "K95", "K00-K95 Diseases of the digestive system"),
    ("L00", "L99", "L00-L99 Diseases of the skin and subcutaneous tissue"),
    ("M00", "M99", "M00-M99 Diseases of the musculoskeletal system and connective tissue"),
    ("N00", "N99", "N00-N99 Diseases of the genitourinary system"),
    ("O00", "O9A", "O00-O9A Pregnancy, childbirth and the puerperium"),
    ("P00", "P96", "P00-P96 Certain conditions originating in the perinatal period"),
    ("Q00", "Q99", "Q00-Q99 Congenital malformations, deformations and chromosomal abnormalities"),
    ("R00", "R99", "R00-R99 Symptoms, signs and abnormal clinical and laboratory findings"),
    ("S00", "T88", "S00-T88 Injury, poisoning and certain other consequences of external causes"),
    ("U00", "U85", "U00-U85 Codes for special purposes"),
    ("V00", "Y99", "V00-Y99 External causes of morbidity"),
    ("Z00", "Z99", "Z00-Z99 Factors influencing health status and contact with health services"),
]


def fetch_verified(url: str, expected_sha256: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "FerriScribe-ICD-Catalog-Builder/1.0"})
    with urllib.request.urlopen(req, timeout=60) as resp:
        raw = resp.read()
    actual = hashlib.sha256(raw).hexdigest()
    if actual != expected_sha256:
        raise RuntimeError(
            f"SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
        )
    return raw


def format_icd10_code(raw_code: str) -> str:
    code = raw_code.strip().upper()
    if len(code) > 3 and "." not in code:
        return f"{code[:3]}.{code[3:]}"
    return code


def icd10_category(code: str) -> str:
    prefix = code[:3]
    for lo, hi, label in ICD10_CHAPTERS:
        if lo <= prefix <= hi:
            return label
    return "Other ICD-10-CM"


def build_icd10(raw_zip: bytes) -> dict[str, Any]:
    entries: list[dict[str, Any]] = []
    seen: set[str] = set()
    with zipfile.ZipFile(io.BytesIO(raw_zip)) as zf:
        with zf.open(ICD10_SOURCE["member"]) as f:
            for raw_line in io.TextIOWrapper(f, encoding="utf-8", errors="replace"):
                line = raw_line.rstrip("\r\n")
                if len(line) < 78:
                    continue
                raw_code = line[6:13].strip()
                billable_flag = line[14:15]
                long_desc = line[77:].strip()
                if billable_flag != "1" or not raw_code or not long_desc:
                    continue
                code = format_icd10_code(raw_code)
                if code in seen:
                    continue
                seen.add(code)
                entries.append(
                    {
                        "code": code,
                        "description": long_desc,
                        "category": icd10_category(code),
                    }
                )
    entries.sort(key=lambda e: e["code"])
    return {
        "metadata": {
            "system": "icd10",
            "source": ICD10_SOURCE["name"],
            "release": ICD10_SOURCE["release"],
            "license": ICD10_SOURCE["license"],
            "url": ICD10_SOURCE["url"],
            "source_sha256": ICD10_SOURCE["sha256"],
            "count": len(entries),
        },
        "codes": entries,
    }


def strip_who_indent(title: str) -> str:
    # SimpleTabulation prefixes hierarchy depth with repeated "- " markers.
    return re.sub(r"^(?:-\s+)+", "", title.strip()).strip()


def build_icd11(raw_zip: bytes) -> dict[str, Any]:
    entries: list[dict[str, Any]] = []
    seen: set[str] = set()
    chapter_titles: dict[str, str] = {}

    with zipfile.ZipFile(io.BytesIO(raw_zip)) as zf:
        with zf.open(ICD11_SOURCE["member"]) as f:
            reader = csv.DictReader(
                io.TextIOWrapper(f, encoding="utf-8-sig"), delimiter="\t"
            )
            rows = list(reader)

    for row in rows:
        if (row.get("ClassKind") or "").strip().lower() == "chapter":
            ch_no = (row.get("ChapterNo") or "").strip()
            ch_title = strip_who_indent(row.get("Title") or "")
            if ch_no and ch_title:
                chapter_titles[ch_no] = f"Chapter {ch_no}: {ch_title}"

    for row in rows:
        code = (row.get("Code") or "").strip().upper()
        if not code or code in seen:
            continue
        title = strip_who_indent(row.get("Title") or "")
        if not title:
            continue
        uri = (
            (row.get("Foundation URI") or "").strip()
            or (row.get("Linearization URI") or "").strip()
        )
        if not uri:
            raise RuntimeError(f"WHO ICD-11 code {code} is missing an official URI")
        ch_no = (row.get("ChapterNo") or "").strip()
        is_extension = ch_no == "X" or code.startswith("X")
        category = chapter_titles.get(ch_no, f"Chapter {ch_no}" if ch_no else "ICD-11 MMS")
        seen.add(code)
        entry: dict[str, Any] = {
            "code": code,
            "description": title,
            "category": category,
            "uri": uri,
        }
        if is_extension:
            entry["is_extension"] = True
        entries.append(entry)

    entries.sort(key=lambda e: e["code"])
    return {
        "metadata": {
            "system": "icd11",
            "source": ICD11_SOURCE["name"],
            "release": ICD11_SOURCE["release"],
            "license": ICD11_SOURCE["license"],
            "url": ICD11_SOURCE["url"],
            "source_sha256": ICD11_SOURCE["sha256"],
            "count": len(entries),
        },
        "codes": entries,
    }


def write_deterministic_gzip(path: pathlib.Path, payload: dict[str, Any]) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = json.dumps(payload, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode(
        "utf-8"
    )
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, compresslevel=9, mtime=0) as gz:
        gz.write(raw)
    data = buf.getvalue()
    path.write_bytes(data)
    return len(data)


def main() -> int:
    print("Fetching CDC/CMS FY2026 ICD-10-CM...")
    icd10_zip = fetch_verified(ICD10_SOURCE["url"], ICD10_SOURCE["sha256"])
    icd10_payload = build_icd10(icd10_zip)
    icd10_out = OUT_DIR / "icd10cm_codes.json.gz"
    icd10_bytes = write_deterministic_gzip(icd10_out, icd10_payload)
    print(
        f"Wrote {icd10_out.relative_to(ROOT)}: {icd10_payload['metadata']['count']} codes, "
        f"{icd10_bytes / (1024 * 1024):.2f} MiB gzipped"
    )

    print("Fetching WHO ICD-11 MMS 2025-01...")
    icd11_zip = fetch_verified(ICD11_SOURCE["url"], ICD11_SOURCE["sha256"])
    icd11_payload = build_icd11(icd11_zip)
    icd11_out = OUT_DIR / "icd11_mms_codes.json.gz"
    icd11_bytes = write_deterministic_gzip(icd11_out, icd11_payload)
    ext_count = sum(1 for e in icd11_payload["codes"] if e.get("is_extension"))
    stem_count = len(icd11_payload["codes"]) - ext_count
    print(
        f"Wrote {icd11_out.relative_to(ROOT)}: {len(icd11_payload['codes'])} codes "
        f"({stem_count} stems, {ext_count} extensions), {icd11_bytes / (1024 * 1024):.2f} MiB gzipped"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())

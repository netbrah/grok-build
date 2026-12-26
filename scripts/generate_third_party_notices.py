#!/usr/bin/env python3
"""Regenerate or verify THIRD-PARTY-NOTICES offline. See scripts/notices/README.md."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib


ROOT = Path(__file__).resolve().parents[1]
DATA = ROOT / "scripts/notices"
OUTPUT = ROOT / "THIRD-PARTY-NOTICES"
WRITE = "python3 scripts/generate_third_party_notices.py --write"
RULE = "-" * 80
SECTION = "=" * 80
TEXT_RULE = "#" * 80
LICENSE = ("license", "licence", "unlicense", "copying")
NOTICE = ("notice", "copyright", "third_party", "third-party", "thirdpartynotices")
HEADING = re.compile(rf"^{RULE}\n([\w-]+ \d[\w.+-]*)\n{RULE}$", re.M)
COPYRIGHT = re.compile(
    r"^(?:(?:portions? |\(c\) )?copyright\s+(?:\(c\)|©|\d{4})|\(c\) \d{4}|© \d{4}|copyleft )",
    re.I,
)


def locked_packages():
    with (ROOT / "Cargo.lock").open("rb") as lock:
        expected = {
            (p["name"], p["version"], p["source"])
            for p in tomllib.load(lock)["package"] if "source" in p
        }
    result = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--all-features", "--format-version", "1"],
        cwd=ROOT,
    )
    packages = {
        (p["name"], p["version"], p["source"]): p
        for p in json.loads(result)["packages"] if p["source"] is not None
    }
    if expected != packages.keys():
        missing = sorted(expected - packages.keys())
        extra = sorted(packages.keys() - expected)
        raise ValueError(f"Cargo.lock vs metadata: missing {missing}, unexpected {extra}")
    if len({key[:2] for key in expected}) != len(expected):
        raise ValueError("Cargo.lock has multiple sources for the same name and version")
    return [packages[key] for key in sorted(expected)]


def read_text(path):
    # Text mode would silently normalize the upstream license's line endings.
    text = path.read_bytes().decode("utf-8")
    if not text.strip():
        raise ValueError(f"empty notice: {path.name}")
    return text


def credits(text):
    lines = [raw.lstrip(" \t>*/!#").removesuffix("*/").strip() for raw in text.splitlines()]
    for i, line in enumerate(lines):
        if not COPYRIGHT.match(line) or re.search(r"\byear\b|\[yyyy\]", line, re.I):
            continue
        # Wrapped attributions can span several source comment lines.
        while i + 1 < len(lines) and lines[i + 1] and (
            line.endswith((" at", " in", ". All")) or line.count("(") > line.count(")")
        ):
            i += 1
            line += " " + lines[i]
        line = re.sub(r"\.\s+See the\b.*", ".", line)
        # Keep the full upstream notice in Part II, without copying contact fields here.
        yield re.sub(r"\s*[(<]?[^\s()<>]*@[^\s()<>]+[>)]?", "", line).rstrip(" ,")


def documents(package, header):
    root = Path(package["manifest_path"]).parent
    licenses, notices = {}, {}
    holders = set()
    for base, dirs, files in os.walk(root):
        directory = Path(base)
        if directory != root and "Cargo.toml" in files:
            dirs.clear()
            continue
        dirs[:] = [d for d in dirs if d not in (".git", "target")]
        for name in files:
            lower = name.lower()
            path = directory / name
            if lower.endswith(".rs") or lower.startswith("readme"):
                # Some crates (e.g. nucleo) credit authors only in source headers.
                with path.open("rb") as file:
                    holders.update(credits(file.read(4096).decode("utf-8", errors="ignore")))
                continue
            relative = path.relative_to(root)
            # A license directory can also contain files named MIT.txt, etc.
            in_bundle = relative.parts[0].lower().startswith(LICENSE)
            if not (in_bundle or lower.startswith(LICENSE + NOTICE)):
                continue
            docs = licenses if in_bundle else notices
            docs[relative.as_posix()] = read_text(path)
    if package["license_file"]:
        path = root / package["license_file"]
        licenses[path.relative_to(root).as_posix()] = read_text(path)
    if header:
        lines = read_text(root / header["file"]).splitlines(keepends=True)
        licenses[header["file"] + " (header)"] = "".join(lines[:header["lines"]])
    for text in licenses.values():
        holders.update(credits(text))
    for name, text in notices.items():
        if name.lower().startswith(("copyright", "notice")):
            holders.update(credits(text))
    return licenses, notices, sorted(holders)


def election(expression):
    # Cargo's legacy slash is OR. Never reduce an AND or a parenthesized expression.
    if " AND " in expression or "(" in expression:
        return expression
    choices = re.split(r" OR |\s*/\s*", expression)
    for choice in ("MIT", "BSD-2-Clause", "BSD-3-Clause", "Apache-2.0"):
        if choice in choices:
            return choice
    return expression


def attribution(package, holders):
    if holders:
        return "\n  ".join(holders)
    authors = [author.split("<")[0].strip() for author in package["authors"]]
    names = "; ".join(name for name in authors if name and "@" not in name)
    return f"Package authors (Cargo.toml): {names}" if names else "See the package source for attribution."


def references(documents, texts):
    for filename, text in sorted(documents.items()):
        label = texts.setdefault(text, f"[{hashlib.sha256(text.encode()).hexdigest()[:16]}]")
        yield f"{filename}: {label}"


def entry(package, overrides, texts):
    name, version = package["name"], package["version"]
    heading = f"{name} {version}"
    if not package["license"] and not package["license_file"]:
        raise ValueError(f"{heading}: no license or license-file in manifest")
    expression = package["license"] or "LicenseRef-" + name
    selected = election(expression)
    source = package["source"]
    url = package["repository"] or package["homepage"] or f"https://crates.io/crates/{name}/{version}"
    lines = [RULE, heading, RULE, f"Source:  {url}"]
    if source.startswith("git+"):
        lines.append(f"Locked source: {source}")
    declaration = f"  (upstream declares: {expression})" if selected != expression else ""
    licenses, notices, holders = documents(package, overrides.get("header", {}).pop(heading, None))
    lines += [
        f"License: {selected}{declaration}",
        "",
        "Copyright notice:",
        "  " + attribution(package, holders),
        "",
        f"License text: see Part II — {selected}",
    ]
    notes = []
    if not licenses:
        if overrides["missing"].pop(heading, None) != selected or selected not in texts.values():
            raise ValueError(f"{heading}: missing license file; review scripts/notices/overrides.toml")
        notes.append(f"No packaged license file; using the standard {selected} text from Part II.")
    supplement = overrides.get("supplement", {}).pop(heading, None)
    if supplement:
        label = supplement["license"]
        if label not in texts.values() or label not in re.split(r"[\s/()]+", expression):
            raise ValueError(f"{heading}: invalid supplemental license {label}")
        notes.append(f"{supplement['reason']} See Part II — {label}.")
    if selected != expression:
        notes.append(f"For this distribution, the selected alternative is {selected}.")
    if "MPL-2.0" in expression:
        location = source if source.startswith("git+") else f"https://crates.io/crates/{name}/{version}"
        notes.append(f"MPL-covered files remain under MPL-2.0. Source: {location}")
    if "libgit2/COPYING" in notices:
        notes.append("The bundled libgit2 C library is GPL-2.0 with a linking exception; see libgit2/COPYING.")
    lines.extend("  " + ref for ref in references(licenses, texts))
    notes.extend(references(notices, texts))
    lines += ["", "Additional requirements / notices:"]
    lines.extend("  " + note for note in notes or ["No separate notice supplied."])
    return "\n".join(lines)


def generate(packages):
    with (DATA / "overrides.toml").open("rb") as file:
        overrides = tomllib.load(file)
    texts = {read_text(ROOT / "LICENSE"): "Apache-2.0"}
    for path in sorted(DATA.glob("*.txt")):
        if path.name != "additional.txt":
            texts[read_text(path)] = path.stem
    parts = [f"""THIRD-PARTY NOTICES
Generated from Cargo.lock. Regenerate: {WRITE}
Run cargo fetch --locked first if dependencies are not cached.

Part I covers all locked registry and git packages, not just a particular build.
File references in brackets identify exact texts in Part II by SHA-256 prefix.
Named standard texts supply missing terms only where indicated. Additional
notices include bundled components and do not change the crate's license.

{SECTION}
PART I — PER-PACKAGE ENTRIES
{SECTION}"""]
    parts.extend(entry(package, overrides, texts) for package in packages)
    unused = sorted(key for group in overrides.values() for key in group)
    if unused:
        raise ValueError("unused notice overrides: " + ", ".join(unused))
    parts.append(read_text(DATA / "additional.txt").rstrip())
    parts.append(f"{SECTION}\nPART II — LICENSE TEXTS\n{SECTION}")
    if len(set(texts.values())) != len(texts):
        raise ValueError("ambiguous Part II label")
    for text, label in sorted(texts.items(), key=lambda pair: pair[1]):
        parts.append(f"{TEXT_RULE}\n# {label}\n{TEXT_RULE}\n\n{text}")
    return "\n\n".join(parts).encode()


def report_drift(packages, current, expected):
    part_one = current.decode(errors="replace").partition("PART II — LICENSE TEXTS")[0]
    actual = set(HEADING.findall(part_one))
    wanted = {f"{p['name']} {p['version']}" for p in packages}
    for label, diff in (("missing", wanted - actual), ("stale", actual - wanted)):
        if diff:
            sample = ", ".join(sorted(diff)[:10])
            more = f" ... ({len(diff)} total)" if len(diff) > 10 else ""
            print(f"{label}: {sample}{more}", file=sys.stderr)
    offset = next(
        (i for i, (a, b) in enumerate(zip(current, expected)) if a != b),
        min(len(current), len(expected)),
    )
    line = current.count(b"\n", 0, offset) + 1
    print(f"{OUTPUT.name}: first difference at line {line}. Run {WRITE}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument("--write", action="store_true", help="regenerate the notices")
    modes.add_argument("--check", action="store_true", help="fail on drift without writing")
    args = parser.parse_args()
    try:
        packages = locked_packages()
        expected = generate(packages)
        if args.write:
            OUTPUT.write_bytes(expected)
        else:
            current = OUTPUT.read_bytes() if OUTPUT.exists() else b""
            if current != expected:
                report_drift(packages, current, expected)
                return 1
    except subprocess.CalledProcessError:
        print("Offline cargo metadata failed. Run cargo fetch --locked first.", file=sys.stderr)
        return 2
    except (OSError, ValueError, KeyError) as error:
        print(f"{OUTPUT.name}: {error}", file=sys.stderr)
        return 2
    print(f"{OUTPUT.name}: {'wrote' if args.write else 'verified'} {len(packages)} packages")
    return 0


if __name__ == "__main__":
    sys.exit(main())

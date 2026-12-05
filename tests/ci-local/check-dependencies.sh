#!/usr/bin/env bash
# Verifies requirements X1 and X7 on the resolved dependency graph relative to BASE_REF:
# 1. Every package added or changed in Cargo.lock relative to BASE_REF must match an explicit,
#    reviewed entry (name, version, source, checksum) in dependency-allowlist.tsv, and every
#    allowlisted entry must match the lockfile. Lockfiles are read by a single strict parser that
#    accepts only Cargo's canonical Cargo.lock layout and fails on any unrecognized syntax.
# 2. Workspace lints still forbid `unsafe_code` and no `unsafe` block/fn was added in `crates/`.
#
# Requirements: bash, git, python3 (3.8+, standard library only).
# Usage: check-dependencies.sh [base_ref [lockfile_path]]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BASE_REF="${1:-upstream/master}"
LOCKFILE_PATH="${2:-}"
ALLOWLIST_PATH="${SCRIPT_DIR}/dependency-allowlist.tsv"

cd "${REPO_ROOT}"

python3 - "$BASE_REF" "$ALLOWLIST_PATH" "$LOCKFILE_PATH" <<'PY'
import re
import subprocess
import sys

base_ref = sys.argv[1]
allowlist_path = sys.argv[2]
lockfile_path = sys.argv[3]

PKG_FIELD_RE = re.compile(r'^(name|version|source|checksum) = "([^\x00-\x1f"\\]*)"$')
TOP_VERSION_RE = re.compile(r'^version = [0-9]+$')
DEP_ITEM_RE = re.compile(r'^ "([^\x00-\x1f"\\]+)",$')


def parse_lock_packages(text, label):
    """Strictly parse Cargo's canonical Cargo.lock layout into (name, version, source, checksum).

    Any TOML construct outside Cargo's exact canonical lockfile format (single quotes, escapes,
    inline tables, comments inside package blocks, unknown tables/keys, duplicate fields/entries,
    missing name/version, or unclosed lists) raises ValueError so the check fails rather than
    silently skipping an entry.
    """
    pkgs = set()
    state = "top"
    seen_top_version = False
    current = None

    def finish_pkg(lineno):
        if "name" not in current or "version" not in current:
            raise ValueError(f"{label}:{lineno}: [[package]] missing required name or version")
        if not current["name"] or not current["version"]:
            raise ValueError(f"{label}:{lineno}: [[package]] has empty name or version")
        entry = (
            current["name"],
            current["version"],
            current.get("source", ""),
            current.get("checksum", ""),
        )
        if entry in pkgs:
            raise ValueError(
                f"{label}:{lineno}: duplicate [[package]] entry {entry[0]} {entry[1]}"
            )
        pkgs.add(entry)

    lines = text.replace("\r\n", "\n").split("\n")
    for lineno, line in enumerate(lines, 1):
        if state == "top":
            if line == "" or line.startswith("#"):
                continue
            if TOP_VERSION_RE.fullmatch(line):
                if seen_top_version:
                    raise ValueError(f"{label}:{lineno}: duplicate top-level version field")
                seen_top_version = True
                continue
            if line == "[[package]]":
                current = {}
                state = "pkg"
                continue
            raise ValueError(f"{label}:{lineno}: unexpected line outside [[package]]: {line!r}")

        if state == "pkg":
            if line == "":
                continue
            if line == "[[package]]":
                finish_pkg(lineno)
                current = {}
                continue
            if line == "dependencies = [":
                if "dependencies" in current:
                    raise ValueError(f"{label}:{lineno}: duplicate dependencies field")
                current["dependencies"] = True
                state = "deps"
                continue
            m = PKG_FIELD_RE.fullmatch(line)
            if m:
                key, val = m.group(1), m.group(2)
                if key in current:
                    raise ValueError(f"{label}:{lineno}: duplicate {key!r} field")
                current[key] = val
                continue
            raise ValueError(
                f"{label}:{lineno}: unsupported or non-canonical line in [[package]]: {line!r}"
            )

        # state == "deps"
        if line == "]":
            state = "pkg"
            continue
        if DEP_ITEM_RE.fullmatch(line):
            continue
        raise ValueError(f"{label}:{lineno}: unexpected line in dependencies list: {line!r}")

    if state == "deps":
        raise ValueError(f"{label}:{len(lines)}: unclosed dependencies list at EOF")
    if state == "pkg":
        finish_pkg(len(lines))
    if not pkgs:
        raise ValueError(f"{label}: no [[package]] entries found")
    return pkgs

def load_allowlist(path):
    entries = set()
    errors = []
    with open(path, "r", encoding="utf-8") as fh:
        for lineno, raw in enumerate(fh, 1):
            line = raw.rstrip("\r\n")
            if not line or line.startswith("#"):
                continue
            parts = line.split("\t")
            if len(parts) != 4:
                errors.append(f"{path}:{lineno}: expected 4 tab-separated fields, got {len(parts)}")
                continue
            entry = tuple(parts)
            if entry in entries:
                errors.append(f"{path}:{lineno}: duplicate allowlist entry: {entry[0]} {entry[1]}")
                continue
            entries.add(entry)
    return entries, errors

base_text = subprocess.check_output(["git", "show", f"{base_ref}:Cargo.lock"], text=True)
if lockfile_path:
    with open(lockfile_path, "r", encoding="utf-8") as fh:
        head_text = fh.read()
else:
    head_text = subprocess.check_output(["git", "show", "HEAD:Cargo.lock"], text=True)

try:
    base_pkgs = parse_lock_packages(base_text, f"{base_ref}:Cargo.lock")
    head_pkgs = parse_lock_packages(head_text, lockfile_path or "HEAD:Cargo.lock")
except ValueError as exc:
    print("FAIL:")
    print(f"  - {exc}")
    sys.exit(1)
added_or_changed = head_pkgs - base_pkgs
removed = base_pkgs - head_pkgs

allowlist, errors = load_allowlist(allowlist_path)

print(f"=== Cargo.lock diff relative to {base_ref}")
print(f"Added or changed ({len(added_or_changed)}):")
for name, ver, source, checksum in sorted(added_or_changed):
    print(f"  + {name} {ver} ({source or 'local'}, {checksum[:12] or 'no-checksum'})")
print(f"Removed ({len(removed)}):")
for name, ver, source, checksum in sorted(removed):
    print(f"  - {name} {ver}")

unexpected = sorted(added_or_changed - allowlist)
missing_or_mismatched = sorted(allowlist - added_or_changed)

for name, ver, source, checksum in unexpected:
    errors.append(
        f"unreviewed added/changed package in Cargo.lock: "
        f"{name} {ver} source={source!r} checksum={checksum!r}"
    )

for name, ver, source, checksum in missing_or_mismatched:
    errors.append(
        f"allowlisted package missing or identity differs in Cargo.lock: "
        f"{name} {ver} source={source!r} checksum={checksum!r}"
    )

# Check workspace unsafe_code = "forbid" lint.
with open("Cargo.toml", "r", encoding="utf-8") as fh:
    root_toml = fh.read()
if not re.search(r'(?m)^\s*unsafe_code\s*=\s*"forbid"\s*$', root_toml):
    errors.append('root Cargo.toml missing `unsafe_code = "forbid"`')

# Check no `unsafe` added in crates/ (excluding rustyprint-ffi which already had C ABI at v1.2.0).
diff = subprocess.check_output(
    ["git", "diff", f"{base_ref}..HEAD", "--", "crates/", ":(exclude)crates/rustyprint-ffi"],
    text=True,
)
for line in diff.splitlines():
    if line.startswith("+") and not line.startswith("+++"):
        code = line[1:].split("//")[0]
        if re.search(r'\bunsafe\b', code):
            errors.append(f"added `unsafe` token in crates/: {line.strip()}")

if errors:
    print("FAIL:")
    for err in errors:
        print(f"  - {err}")
    sys.exit(1)

print(
    f"DEPENDENCY CHECK PASSED: all {len(added_or_changed)} added/changed packages match "
    f"reviewed allowlist (name, version, source, checksum); zero unsafe added"
)
PY

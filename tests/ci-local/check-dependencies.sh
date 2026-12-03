#!/usr/bin/env bash
# Verifies requirements X1 and X7 on the resolved dependency graph relative to v1.2.0:
# 1. Every package added or changed in Cargo.lock relative to BASE_REF must match an explicit,
#    reviewed entry (name, version, source, checksum) in dependency-allowlist.tsv, and every
#    allowlisted entry must match the lockfile.
# 2. Workspace lints still forbid `unsafe_code` and no `unsafe` block/fn was added in `crates/`.
#
# Usage: check-dependencies.sh [base_ref [lockfile_path]]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BASE_REF="${1:-v1.2.0}"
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

def parse_lock_packages(text):
    """Parse [[package]] tables into (name, version, source, checksum) tuples."""
    try:
        import tomllib
    except ImportError:
        tomllib = None
    if tomllib is not None:
        data = tomllib.loads(text)
        return {
            (
                p["name"],
                p["version"],
                p.get("source", ""),
                p.get("checksum", ""),
            )
            for p in data.get("package", [])
        }
    pkgs = set()
    current = None
    in_pkg = False
    for raw in text.splitlines():
        line = raw.strip()
        if line == "[[package]]":
            if current is not None and "name" in current and "version" in current:
                pkgs.add((
                    current["name"],
                    current["version"],
                    current.get("source", ""),
                    current.get("checksum", ""),
                ))
            current = {}
            in_pkg = True
            continue
        if line.startswith("[") and line != "[[package]]":
            if current is not None and "name" in current and "version" in current:
                pkgs.add((
                    current["name"],
                    current["version"],
                    current.get("source", ""),
                    current.get("checksum", ""),
                ))
            current = None
            in_pkg = False
            continue
        if not in_pkg or current is None:
            continue
        for key in ("name", "version", "source", "checksum"):
            m = re.match(rf'^{key}\s*=\s*"([^"]*)"$', line)
            if m:
                current[key] = m.group(1)
                break
    if current is not None and "name" in current and "version" in current:
        pkgs.add((
            current["name"],
            current["version"],
            current.get("source", ""),
            current.get("checksum", ""),
        ))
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

base_pkgs = parse_lock_packages(base_text)
head_pkgs = parse_lock_packages(head_text)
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

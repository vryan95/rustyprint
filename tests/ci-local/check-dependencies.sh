#!/usr/bin/env bash
# Verifies requirements X1 and X7 on the resolved dependency graph relative to v1.2.0:
# 1. No network client crate has been added to Cargo.lock.
# 2. No native-code or FFI binding crate (`*-sys`, `cc`, `cmake`, `bindgen`, etc.) has been
#    added to Cargo.lock, and cached manifests for added crates declare no `links` key or
#    build script compiling native code.
# 3. Workspace lints still forbid `unsafe_code` and no `unsafe` block/fn was added in `crates/`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BASE_REF="${1:-v1.2.0}"

cd "${REPO_ROOT}"

python3 - "$BASE_REF" <<'PY'
import glob
import os
import re
import subprocess
import sys

base_ref = sys.argv[1]

def lock_packages(ref):
    text = subprocess.check_output(["git", "show", f"{ref}:Cargo.lock"], text=True)
    pkgs = set()
    name = None
    for line in text.splitlines():
        m = re.match(r'^name = "(.+)"$', line)
        if m:
            name = m.group(1)
            continue
        m2 = re.match(r'^version = "(.+)"$', line)
        if m2 and name is not None:
            pkgs.add((name, m2.group(1)))
            name = None
    return pkgs

base_pkgs = lock_packages(base_ref)
head_pkgs = lock_packages("HEAD")
added = sorted(head_pkgs - base_pkgs)
removed = sorted(base_pkgs - head_pkgs)

print(f"=== Cargo.lock diff relative to {base_ref}")
print(f"Added ({len(added)}):")
for name, ver in added:
    print(f"  + {name} {ver}")
print(f"Removed ({len(removed)}):")
for name, ver in removed:
    print(f"  - {name} {ver}")

forbidden_network = {
    "reqwest", "hyper", "hyper-util", "curl", "surf", "isahc", "attohttpc",
    "minreq", "ureq", "h2", "h3", "quinn", "rustls", "native-tls", "openssl",
    "tokio-rustls", "tungstenite", "http-body", "reqwest-middleware",
}
forbidden_native = {
    "cc", "cmake", "pkg-config", "bindgen", "cxx", "cxx-build", "libc",
    "winapi", "windows-sys", "core-foundation-sys", "vcpkg", "autotools",
}

errors = []
cargo_src = os.path.expanduser("~/.cargo/registry/src")

for name, ver in added:
    if name in forbidden_network:
        errors.append(f"forbidden network client crate added: {name} {ver}")
    if name in forbidden_native or name.endswith("-sys"):
        errors.append(f"forbidden native/FFI crate added: {name} {ver}")
    # Inspect cached crate Cargo.toml if available.
    matches = glob.glob(os.path.join(cargo_src, "*", f"{name}-{ver}", "Cargo.toml"))
    if matches:
        with open(matches[0], "r", encoding="utf-8") as fh:
            manifest = fh.read()
        if re.search(r'(?m)^links\s*=', manifest):
            errors.append(f"added crate declares native `links`: {name} {ver}")
        build_rs = os.path.join(os.path.dirname(matches[0]), "build.rs")
        if os.path.exists(build_rs):
            with open(build_rs, "r", encoding="utf-8") as bfh:
                bsrc = bfh.read()
            if re.search(r'rustc-link-lib|rustc-link-search|\bcc::|\bcmake::|\bpkg_config::|\bbindgen::|Command::new', bsrc):
                errors.append(f"added crate build.rs compiles/links native code: {name} {ver}")
            else:
                print(f"  note: {name} {ver} has pure-Rust cfg/version-check build.rs (no native code)")

# Check workspace unsafe_code = "forbid" lint.
with open("Cargo.toml", "r", encoding="utf-8") as fh:
    root_toml = fh.read()
if 'unsafe_code = "forbid"' not in root_toml:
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

print("DEPENDENCY CHECK PASSED: zero network clients, zero native/FFI crates, zero unsafe added")
PY

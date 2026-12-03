#!/usr/bin/env bash
# Runs the Linux jobs of .github/workflows/ci.yml (and the Linux x86_64 release builds of
# .github/workflows/release.yml) locally in Docker containers. The checkout is mounted read-only
# and copied into the container, so it is never modified.
#
# Usage:
#   tests/ci-local/run-ci.sh build               # build every image
#   tests/ci-local/run-ci.sh <job> [<job> ...]   # run jobs in order
#   tests/ci-local/run-ci.sh all                 # every ci.yml job below
#
# ci.yml jobs (linux/arm64 unless noted):
#   checks, test-arm64, test-amd64 (linux/amd64, emulated), dependencies,
#   image (server built by zigbuild for x86_64 musl; image run under linux/amd64 emulation),
#   ruby-3.2, ruby-4.0, ruby-demo, dotnet, dotnet-demo, node-22, node-24, node-demo
# release.yml:
#   release-linux-x86_64  (zigbuild of the x86_64 glibc 2.17 and musl targets; each CLI is run
#                          under linux/amd64 emulation)
#
# Set CARGO_BUILD_JOBS to limit parallel compiler and linker processes when the Docker VM is
# short of memory (linkers killed with signal 9).
#
# Cargo caches live in named Docker volumes (rustyprint-ci-*); remove them with
# `docker volume rm` to start cold. Run jobs one at a time: the arm64 jobs share a registry
# volume.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
RUST_TOOLCHAIN="1.98"

# debian:trixie-slim (multi-arch index), for running the release binaries.
RUN_BASE="debian@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0"
# Multi-arch indexes. The `ruby` jobs ask setup-ruby for "3.2" and "4.0", which resolve to the
# newest patch release: ruby:3.2.11 and ruby:4.0.10. The `ruby-demo` job uses the version in
# demos/rails/.ruby-version, ruby:4.0.6; the job checks that the two agree.
RUBY_32_IMAGE="ruby@sha256:84184c9e2c368885a1d0c93ad1953c33d81081058d274b87b4aa6f3e209e5d16"
RUBY_40_IMAGE="ruby@sha256:34cb94836236c710488cf96895df06baedd934d4b313a164d26854794d5912d9"
RUBY_DEMO_IMAGE="ruby@sha256:58479f164d5947f852da27a4436c89bb986a811f959c40552bc7f6ccaabcc9c9"

REGISTRY_ARM64_VOL="rustyprint-ci-registry-arm64"
REGISTRY_AMD64_VOL="rustyprint-ci-registry-amd64"
TARGET_ARM64_VOL="rustyprint-ci-target-arm64"
TARGET_AMD64_VOL="rustyprint-ci-target-amd64"

build_images() {
  local b=(docker build --progress=plain)
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.rust" \
    -t rustyprint-ci-rust:arm64 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/amd64 -f "${SCRIPT_DIR}/Dockerfile.rust" \
    -t rustyprint-ci-rust:amd64 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.deny" \
    -t rustyprint-ci-deny:arm64 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.zigbuild" \
    -t rustyprint-ci-zigbuild:arm64 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.dotnet" \
    -t rustyprint-ci-dotnet:arm64 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.node" \
    --build-arg NODE_VERSION=v22.23.5 \
    --build-arg NODE_SHA256=2babb9eb5264860d540849f4b064a6fbdebcdc323657d9d382ce23d313fd5e09 \
    -t rustyprint-ci-node:22 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.node" \
    --build-arg NODE_VERSION=v24.23.0 \
    --build-arg NODE_SHA256=2887a787e600588c0bac69748f8544b5627aff1e6957634225e6f59940297d7b \
    -t rustyprint-ci-node:24 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.ruby" \
    --build-arg RUBY_IMAGE="${RUBY_32_IMAGE}" -t rustyprint-ci-ruby:3.2 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.ruby" \
    --build-arg RUBY_IMAGE="${RUBY_40_IMAGE}" -t rustyprint-ci-ruby:4.0 "${SCRIPT_DIR}"
  "${b[@]}" --platform linux/arm64 -f "${SCRIPT_DIR}/Dockerfile.ruby" \
    --build-arg RUBY_IMAGE="${RUBY_DEMO_IMAGE}" -t rustyprint-ci-ruby:demo "${SCRIPT_DIR}"
}

# Copies the read-only checkout at /src to a writable /work, without build output.
STAGE_CMD='mkdir -p /work && tar -C /src --exclude=./.git --exclude=./target \
  --exclude=./docker/bin --exclude=./docker/licenses --exclude=node_modules -cf - . \
  | tar -C /work -xf - && cd /work'

# run_in_container <platform> <image> <command> [extra docker args...]
run_in_container() {
  local platform="$1" image="$2" cmd="$3"
  shift 3
  local registry_vol="${REGISTRY_ARM64_VOL}" target_vol="${TARGET_ARM64_VOL}"
  if [ "${platform}" = linux/amd64 ]; then
    registry_vol="${REGISTRY_AMD64_VOL}"
    target_vol="${TARGET_AMD64_VOL}"
  fi
  docker run --rm \
    --platform "${platform}" \
    -v "${REPO_ROOT}:/src:ro" \
    -v "${registry_vol}:/usr/local/cargo/registry" \
    -v "${target_vol}:/cargo-target" \
    -e CARGO_TARGET_DIR=/cargo-target \
    -e CARGO_TERM_COLOR=never \
    -e RUST_TOOLCHAIN="${RUST_TOOLCHAIN}" \
    ${CARGO_BUILD_JOBS:+-e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS}"} \
    ${@+"$@"} \
    "${image}" \
    bash -euo pipefail -c "${STAGE_CMD} && ${cmd}"
}

job_checks() {
  run_in_container linux/arm64 rustyprint-ci-rust:arm64 '
    workspace=$(sed -n "s/^rust-version = \"\(.*\)\"/\1/p" Cargo.toml)
    if [ "$workspace" != "$RUST_TOOLCHAIN" ]; then
      echo "Cargo.toml has rust-version $workspace, but CI uses $RUST_TOOLCHAIN" >&2
      exit 1
    fi
    pinned=$(sed -n "s/^channel = \"\(.*\)\"/\1/p" rust-toolchain.toml)
    if [ "$pinned" != "$RUST_TOOLCHAIN" ]; then
      echo "rust-toolchain.toml pins $pinned, but CI uses $RUST_TOOLCHAIN" >&2
      exit 1
    fi
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
  '
}

job_test() {
  local platform="$1" image="$2"
  run_in_container "${platform}" "${image}" '
    uname -m
    cargo test --workspace --locked
  '
}

job_dependencies() {
  run_in_container linux/arm64 rustyprint-ci-deny:arm64 '
    cargo deny --version
    cargo deny check advisories bans licenses sources
  '
}

job_image() {
  local stage cname="rustyprint-ci-server-$$"
  stage="$(mktemp -d)"
  trap 'docker rm -f "'"${cname}"'" >/dev/null 2>&1 || true; rm -rf "'"${stage}"'"' EXIT

  run_in_container linux/arm64 rustyprint-ci-zigbuild:arm64 '
    cargo zigbuild --release --locked -p rustyprint-server --target x86_64-unknown-linux-musl
    mkdir -p /stage/bin/amd64 /stage/licenses
    cp /cargo-target/x86_64-unknown-linux-musl/release/rustyprint-server /stage/bin/amd64/
    cp LICENSE-MIT LICENSE-APACHE fonts/OFL.txt /stage/licenses/
    cp docker/server.Dockerfile /stage/server.Dockerfile
  ' -v "${stage}:/stage"

  docker build --quiet --platform linux/amd64 -f "${stage}/server.Dockerfile" \
    -t rustyprint-server:ci-local "${stage}"
  docker run -d --platform linux/amd64 --name "${cname}" -p 127.0.0.1::8080 \
    rustyprint-server:ci-local >/dev/null
  local port
  port="$(docker port "${cname}" 8080/tcp | head -n 1 | awk -F: '{print $NF}')"

  # The workflow's loop: 50 polls 0.2 s apart, then the POST whether or not health answered.
  local poll ready=0
  for poll in $(seq 1 50); do
    if curl -sf "http://127.0.0.1:${port}/healthz" >/dev/null; then ready=1; break; fi
    sleep 0.2
  done
  if [ "${ready}" -eq 1 ]; then
    echo "health passed on poll ${poll}"
  else
    echo "health did not pass in 50 polls"
  fi
  curl -sf -H 'Content-Type: application/json' -d '{"html": "<h1>Hello</h1>"}' \
    -o "${stage}/hello.pdf" "http://127.0.0.1:${port}/v1/pdf" \
    || { docker logs "${cname}" >&2; return 1; }
  head -c 5 "${stage}/hello.pdf" | grep -q '%PDF-'
  echo "server rendered $(wc -c < "${stage}/hello.pdf") bytes"
  docker stop "${cname}" >/dev/null
  docker logs "${cname}"
}

job_ruby() {
  run_in_container linux/arm64 "rustyprint-ci-ruby:$1" '
    ruby --version
    cd bindings/ruby
    bundle install --jobs 4
    bundle exec rake
  '
}

# The seven pages the demo jobs fetch from their servers.
DEMO_PATHS='/samples/invoice.pdf /samples/report.pdf /samples/report-ar.pdf /samples/report-zh.pdf /samples/letter.pdf /invoices/2026-0412.pdf /invoices/2026-0413.pdf'

# fetch_demo_pages <port> <server log>, as a shell snippet for the container.
fetch_demo_pages() {
  printf '%s' '
    for _ in $(seq 1 60); do curl -sf -o /dev/null localhost:'"$1"'/up && break; sleep 1; done
    for path in '"${DEMO_PATHS}"'; do
      curl -sf -o out.pdf "localhost:'"$1"'$path" && head -c 5 out.pdf | grep -q "%PDF-" \
        || { echo "$path did not render" >&2; cat '"$2"' >&2; exit 1; }
      echo "$path: $(wc -c < out.pdf) bytes"
    done'
}

job_ruby_demo() {
  run_in_container linux/arm64 rustyprint-ci-ruby:demo '
    want=$(cat demos/rails/.ruby-version)
    have="ruby-$(ruby -e "print RUBY_VERSION")"
    if [ "$have" != "$want" ]; then
      echo "the image has $have, but demos/rails/.ruby-version asks for $want" >&2
      exit 1
    fi
    cargo build --release --locked -p rustyprint-ffi
    export RUSTYPRINT_LIBRARY=/cargo-target/release/librustyprint_ffi.so
    cd demos/rails
    ruby --version
    # As setup-ruby does with bundler-cache and a committed lockfile: install the Bundler named
    # under BUNDLED WITH and install in deployment mode, which fails if Gemfile.lock is stale
    # instead of rewriting it. Set through the environment, so no Bundler config file is written.
    locked=$(sed -n "/^BUNDLED WITH$/{n;s/^ *//p;}" Gemfile.lock)
    if [ -z "$locked" ]; then
      echo "demos/rails/Gemfile.lock names no Bundler version" >&2
      exit 1
    fi
    gem install bundler --no-document -v "$locked"
    export BUNDLER_VERSION="$locked" BUNDLE_DEPLOYMENT=true
    bundle --version
    bundle install --jobs 4
    cmp Gemfile.lock /src/demos/rails/Gemfile.lock
    bin/rails test
    bin/rails samples:render
    bin/rails server -p 3000 > log/server.log 2>&1 &
    '"$(fetch_demo_pages 3000 log/server.log)"'
  '
}

job_dotnet() {
  run_in_container linux/arm64 rustyprint-ci-dotnet:arm64 '
    dotnet --list-sdks
    cd bindings/dotnet
    dotnet format Rustyprint.slnx --verify-no-changes
    dotnet test
    dotnet pack src/Rustyprint -c Release -o artifacts
  '
}

job_dotnet_demo() {
  run_in_container linux/arm64 rustyprint-ci-dotnet:arm64 '
    cd demos/dotnet
    dotnet format RustyprintDemo.slnx --verify-no-changes
    dotnet test
    dotnet run --project RustyprintDemo --no-build -- render-samples
    dotnet run --project RustyprintDemo --no-build --urls http://localhost:5000 > server.log 2>&1 &
    '"$(fetch_demo_pages 5000 server.log)"'
  '
}

job_node() {
  run_in_container linux/arm64 "rustyprint-ci-node:$1" '
    node --version
    cd bindings/node
    npm ci
    npm test
    npm run check-types
  '
}

job_node_demo() {
  run_in_container linux/arm64 rustyprint-ci-node:24 '
    cargo build --release --locked -p rustyprint-ffi
    export RUSTYPRINT_LIBRARY=/cargo-target/release/librustyprint_ffi.so
    (cd bindings/node && npm ci)
    cd demos/node
    npm ci
    npm test
    npm run render-samples
    PORT=3000 npm start > server.log 2>&1 &
    '"$(fetch_demo_pages 3000 server.log)"'
  '
}

# The `build` step of release.yml for the two x86_64 Linux targets, then each CLI is run as the
# workflow's "Try the program" step does, under linux/amd64 emulation.
job_release_linux_x86_64() {
  local out
  out="$(mktemp -d)"
  trap 'rm -rf "'"${out}"'"' EXIT
  run_in_container linux/arm64 rustyprint-ci-zigbuild:arm64 '
    zig version
    cargo-zigbuild --version
    cargo zigbuild --release --locked -p rustyprint-cli -p rustyprint-ffi --target x86_64-unknown-linux-gnu.2.17
    cargo zigbuild --release --locked -p rustyprint-cli -p rustyprint-server --target x86_64-unknown-linux-musl
    for t in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl; do
      mkdir -p /out/$t
      cp /cargo-target/$t/release/rustyprint /out/$t/
    done
  ' -v "${out}:/out"
  local t
  for t in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl; do
    echo "--- ${t}: $(wc -c < "${out}/${t}/rustyprint") bytes"
    docker run --rm --platform linux/amd64 --network=none -v "${out}/${t}:/bin-under-test:ro" \
      "${RUN_BASE}" sh -euc '
        uname -m
        /bin-under-test/rustyprint --version
        cd /tmp && echo "<h1>Hello</h1>" | /bin-under-test/rustyprint - -o hello.pdf
        head -c 5 hello.pdf | grep -q "%PDF-"
        echo "rendered $(wc -c < hello.pdf) bytes"
        if command -v ldd >/dev/null; then ldd /bin-under-test/rustyprint || true; fi'
  done
}

run_job() {
  case "$1" in
    checks) job_checks ;;
    test-arm64) job_test linux/arm64 rustyprint-ci-rust:arm64 ;;
    test-amd64) job_test linux/amd64 rustyprint-ci-rust:amd64 ;;
    dependencies) job_dependencies ;;
    image) job_image ;;
    ruby-3.2) job_ruby 3.2 ;;
    ruby-4.0) job_ruby 4.0 ;;
    ruby-demo) job_ruby_demo ;;
    dotnet) job_dotnet ;;
    dotnet-demo) job_dotnet_demo ;;
    node-22) job_node 22 ;;
    node-24) job_node 24 ;;
    node-demo) job_node_demo ;;
    release-linux-x86_64) job_release_linux_x86_64 ;;
    *) echo "unknown job: $1" >&2; return 2 ;;
  esac
}

if [ "$#" -eq 0 ]; then
  echo "usage: $0 build | all | <job> [<job> ...]" >&2
  exit 2
fi
if [ "$1" = build ]; then
  build_images
  exit 0
fi

jobs=("$@")
if [ "$1" = all ]; then
  jobs=(checks test-arm64 test-amd64 dependencies image ruby-3.2 ruby-4.0 ruby-demo
    dotnet dotnet-demo node-22 node-24 node-demo)
fi

overall=0
for job in "${jobs[@]}"; do
  echo "=== ci-local: start ${job}"
  start="$(date +%s)"
  # Each job runs in a subshell with errexit, so any failing command fails the job.
  set +e
  (set -e; run_job "${job}")
  rc=$?
  set -e
  elapsed=$(($(date +%s) - start))
  if [ "${rc}" -eq 0 ]; then
    echo "=== ci-local: PASS ${job} (${elapsed}s)"
  else
    echo "=== ci-local: FAIL ${job} (exit ${rc}, ${elapsed}s)"
    overall=1
  fi
done
exit "${overall}"

#!/usr/bin/env bash
# Proves under Linux `strace -f -yy` that SVG content never attempts a network connection
# and never opens a sentinel file or any file outside the recorded clean-render baseline.
#
# Uses the existing `rustyprint-ci-rust:arm64` image and cargo volumes from Phase 3a.
# Usage: tests/ci-local/strace-svg-io.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
IMAGE="${CI_RUST_ARM64_IMAGE:-rustyprint-ci-rust:arm64}"

read -r -a extra <<< "${CI_TRACE_EXTRA_FLAGS:-}"
TRACE_FLAGS=(--platform linux/arm64 ${extra[@]+"${extra[@]}"})
TRACE_SET='trace=network,file,chdir,fchdir'

echo "docker run flags: ${TRACE_FLAGS[*]}"
echo "strace options: -f -yy -s 256 -e ${TRACE_SET}"

docker run --rm "${TRACE_FLAGS[@]}" \
  -v "${REPO_ROOT}:/src:ro" \
  -v rustyprint-ci-registry-arm64:/usr/local/cargo/registry \
  -v rustyprint-ci-target-arm64:/cargo-target \
  -e CARGO_TARGET_DIR=/cargo-target -e CARGO_TERM_COLOR=never -e TRACE_SET="${TRACE_SET}" \
  "${IMAGE}" bash -euo pipefail -c '
mkdir -p /work && tar -C /src --exclude=./.git --exclude=./target -cf - . | tar -C /work -xf -
cd /work
cargo build --release --locked -p rustyprint-cli 2>&1 | tail -n 1
cp /cargo-target/release/rustyprint /usr/local/bin/rustyprint

# 1. Start a local TCP listener on 127.0.0.1:0 that logs every connection.
cat > /tmp/listener.c << "EOF"
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    int srv = socket(AF_INET, SOCK_STREAM, 0);
    if (srv < 0) return 1;
    int one = 1;
    setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons(0);
    inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
    if (bind(srv, (struct sockaddr *)&addr, sizeof addr) < 0) return 2;
    socklen_t len = sizeof addr;
    if (getsockname(srv, (struct sockaddr *)&addr, &len) < 0) return 3;
    if (listen(srv, 16) < 0) return 4;

    FILE *pf = fopen("/tmp/listener.port", "w");
    if (!pf) return 5;
    fprintf(pf, "%u\n", (unsigned)ntohs(addr.sin_port));
    fclose(pf);

    const char *resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    for (;;) {
        int cli = accept(srv, NULL, NULL);
        if (cli < 0) break;
        FILE *hf = fopen("/tmp/listener.hits", "a");
        if (hf) {
            fputs("hit\n", hf);
            fclose(hf);
        }
        (void)write(cli, resp, strlen(resp));
        close(cli);
    }
    return 0;
}
EOF
cc -O2 -Wall -Wextra /tmp/listener.c -o /tmp/listener
: > /tmp/listener.hits
/tmp/listener &
LISTENER_PID=$!
trap "kill $LISTENER_PID 2>/dev/null || true" EXIT
for _ in $(seq 1 50); do
    [ -s /tmp/listener.port ] && break
    sleep 0.05
done
PORT="$(cat /tmp/listener.port)"
echo "local listener on 127.0.0.1:${PORT}"

# 2. Create a valid 1x1 PNG sentinel file OUTSIDE /render/assets.
printf "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYPgPAAEDAQAIicLsAAAAAElFTkSuQmCC" \
  | base64 -d > /tmp/svg-io-sentinel.png

mkdir -p /render/assets
cd /render

# 3. Positive controls: prove strace captures network (open, closed, DNS) and sentinel opens.
echo "=== positive control: network (open port, closed port, DNS)"
printf "<!doctype html><img src=\"http://127.0.0.1:%s/p.png\"><img src=\"http://127.0.0.1:1/q.png\"><img src=\"http://probe.invalid/r.png\">\n" "$PORT" > pos-net.html
strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/pos-net.log \
  rustyprint pos-net.html -o pos-net.pdf --allow-host 127.0.0.1 --allow-host probe.invalid --allow-http 2>/tmp/pos-net.err || true
grep -qE "connect\(.*htons\(${PORT}\).*127\.0\.0\.1" /tmp/pos-net.log || { echo "FAIL: open-port connect not seen"; exit 1; }
grep -qE "connect\(.*htons\(1\).*127\.0\.0\.1" /tmp/pos-net.log || { echo "FAIL: closed-port connect not seen"; exit 1; }
grep -qE "(connect\(.*htons\(53\)|(sendto|sendmsg|sendmmsg)\(.*probe)" /tmp/pos-net.log || { echo "FAIL: DNS lookup not seen"; exit 1; }
[ -s /tmp/listener.hits ] || { echo "FAIL: listener recorded no hit on positive control"; exit 1; }
echo "positive control (network): PASS (open connect, ECONNREFUSED, DNS, listener hit all observed)"

echo "=== positive control: sentinel file open"
printf "<!doctype html><img src=\"svg-io-sentinel.png\">\n" > pos-file.html
strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/pos-file.log \
  rustyprint pos-file.html -o pos-file.pdf --assets /tmp 2>/tmp/pos-file.err
grep -qE "openat\(.*svg-io-sentinel\.png" /tmp/pos-file.log || { echo "FAIL: sentinel openat not seen"; exit 1; }
echo "positive control (sentinel file): PASS (openat of /tmp/svg-io-sentinel.png observed)"

# Reset listener hits before running negative SVG cases.
: > /tmp/listener.hits

# Helper to verify a single SVG case under strict allowlist.
# Pass `expect_warning=warn` (default) for negative cases or `clean` for clean valid cases.
check_trace() {
  local label="$1"
  local expect_warning="${2:-warn}"
  local trace_log="/tmp/case.log"
  local err_log="/tmp/case.err"

  if ! head -c 5 /render/out.pdf | grep -q "%PDF-"; then
    echo "FAIL [$label]: output is not a PDF"
    exit 1
  fi
  if [ "$expect_warning" = "warn" ]; then
    if [ ! -s "$err_log" ]; then
      echo "FAIL [$label]: expected a warning on stderr, got none"
      exit 1
    fi
  else
    if [ -s "$err_log" ]; then
      echo "FAIL [$label]: expected no warnings on stderr, got:"
      cat "$err_log"
      exit 1
    fi
  fi

  local body
  body="$(sed -E "s/^[0-9]+ +//" "$trace_log")"

  # Check zero network syscalls.
  if printf "%s\n" "$body" | grep -qE "^(socket\(AF_INET6?,|connect\(|sendto\(|sendmsg\(|sendmmsg\()"; then
    echo "FAIL [$label]: unexpected network syscall:"
    printf "%s\n" "$body" | grep -E "^(socket\(AF_INET6?,|connect\(|sendto\(|sendmsg\(|sendmmsg\()"
    exit 1
  fi

  # Check zero sentinel references anywhere in trace.
  if printf "%s\n" "$body" | grep -q "svg-io-sentinel"; then
    echo "FAIL [$label]: sentinel path appeared in trace:"
    printf "%s\n" "$body" | grep "svg-io-sentinel"
    exit 1
  fi

  # Check strict file allowlist against the recorded Phase 3a baseline.
  local file_lines
  file_lines="$(printf "%s\n" "$body" \
    | grep -E "^(open|openat|openat2|stat|lstat|fstatat|newfstatat|statx|access|faccessat|faccessat2|readlink|readlinkat|execve|chdir|fchdir)\(" \
    | sed -E "s/^([a-z_0-9]+)\(((AT_FDCWD|[0-9]+)<([^>]*)>, )?(\"[^\"]*\")?.*= (-?[0-9]+|0x[0-9a-f]+)(<[^>]*>)?( ([A-Z]+))?.*/\1 at=\4 \5/" \
    | sed -E "s/ at=[^ ]* (\"\/)/ \1/; s/ at= / /" \
    | sed -E "s#/proc/[0-9]+/#/proc/<pid>/#g" \
    | sort -u)"

  local bad
  bad="$(printf "%s\n" "$file_lines" | grep -vE \
    "^execve \"/usr/local/bin/rustyprint\"$|^faccessat \"/etc/ld\.so\.preload\"$|^openat \"/etc/ld\.so\.cache\"$|^openat \"(/usr)?/lib/aarch64-linux-gnu/[^\"]+\"$|^openat \"/proc/(self|<pid>)/[^\"]+\"$|^openat \"/proc/sys/vm/overcommit_memory\"$|^openat \"/sys/fs/cgroup/[^\"]+\"$|^statx \"/sys/fs/cgroup/[^\"]+\"$|^statx at=/proc/<pid>/cgroup \"\"$|^statx at=/sys/fs/cgroup/[^\"]+ \"\"$|^statx at=/render/in\.html \"\"$|^statx at=/render/assets/case\.svg \"\"$|^(openat|statx) at=/render \"in\.html\"$|^(openat|statx) at=/render \"out\.pdf\"$|^(openat|statx) \"/render/assets/case\.svg\"$|^(openat|statx) at=/render \"/render/assets/case\.svg\"$|^(openat|statx) \"/render/assets\"$|^(statx|faccessat) \"/render/assets/case\.svg\"$" || true)"

  if [ -n "$bad" ]; then
    echo "FAIL [$label]: file syscall outside allowlisted baseline:"
    printf "%s\n" "$bad"
    exit 1
  fi
}

run_svg_file_case() {
  local label="$1"
  local svg_content="$2"
  local expect_warning="${3:-warn}"
  printf "%s" "$svg_content" > /render/assets/case.svg
  printf "<!doctype html><img src=\"case.svg\"><p>ok</p>\n" > /render/in.html
  rm -f /render/out.pdf
  strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/case.log \
    rustyprint in.html -o out.pdf --assets /render/assets \
      --allow-host 127.0.0.1 --allow-host probe.invalid --allow-http 2>/tmp/case.err
  check_trace "$label" "$expect_warning"
  echo "  PASS: $label"
}

run_inline_case() {
  local label="$1"
  local html_content="$2"
  printf "%s" "$html_content" > /render/in.html
  rm -f /render/out.pdf
  strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/case.log \
    rustyprint in.html -o out.pdf --assets /render/assets \
      --allow-host 127.0.0.1 --allow-host probe.invalid --allow-http 2>/tmp/case.err
  check_trace "$label"
  echo "  PASS: $label"
}

echo "=== negative SVG cases (external references: http, https, protocol-relative)"
for scheme_spec in \
  "http|http://127.0.0.1:${PORT}/leak" \
  "https|https://probe.invalid/leak" \
  "proto|//127.0.0.1:${PORT}/leak"; do
  sname="${scheme_spec%%|*}"
  base="${scheme_spec#*|}"

  run_svg_file_case "ext-image-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"40\" height=\"20\"><image href=\"${base}.png\" width=\"20\" height=\"20\"/><image xlink:href=\"${base}-xl.png\" width=\"20\" height=\"20\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-use-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"40\" height=\"20\"><use href=\"${base}.svg#s\"/><use xlink:href=\"${base}.svg#s2\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-feimage-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><defs><filter id=\"f\"><feImage href=\"${base}.png\"/></filter></defs><rect width=\"20\" height=\"20\" filter=\"url(#f)\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-link-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><a href=\"${base}.html\"><rect width=\"20\" height=\"20\" fill=\"#DD2211\"/></a><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-style-url-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style><![CDATA[.x{fill:url(${base}.svg#p)}]]></style><rect class=\"x\" style=\"filter:url(${base}.svg#f)\" width=\"20\" height=\"20\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-import-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"20\"><style>@import url(\"${base}.css\");</style><rect width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-font-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"20\"><style>@font-face{font-family:E;src:url(\"${base}.woff2\");}</style><text x=\"1\" y=\"12\" font-family=\"E\">A</text></svg>"

  run_svg_file_case "ext-pi-${sname}" \
    "<?xml version=\"1.0\"?><?xml-stylesheet type=\"text/css\" href=\"${base}.css\"?><svg xmlns=\"http://www.w3.org/2000/svg\" width=\"20\" height=\"20\"><rect width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

  run_svg_file_case "ext-pres-url-${sname}" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><rect width=\"20\" height=\"20\" fill=\"url(${base}.svg#p)\" filter=\"url(${base}.svg#f)\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"
done

run_svg_file_case "file-foreign-object" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><foreignObject width=\"20\" height=\"20\"><div xmlns=\"http://www.w3.org/1999/xhtml\"><link rel=\"stylesheet\" href=\"http://127.0.0.1:${PORT}/fo-file.css\"/><img src=\"/tmp/svg-io-sentinel.png\"/></div></foreignObject><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"

echo "=== negative SVG cases (file references to sentinel)"
for file_spec in \
  "file-abs|/tmp/svg-io-sentinel.png" \
  "file-parent|../../../tmp/svg-io-sentinel.png" \
  "file-url|file:///tmp/svg-io-sentinel.png" \
  "file-pct-abs|%2Ftmp%2Fsvg-io-sentinel.png" \
  "file-pct-parent|..%2F..%2F..%2Ftmp%2Fsvg-io-sentinel.png" \
  "file-pct-url|file:///%74mp/svg-io-sentinel.png"; do
  fname="${file_spec%%|*}"
  fhref="${file_spec#*|}"
  run_svg_file_case "$fname" \
    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><image href=\"${fhref}\" width=\"20\" height=\"20\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg>"
done

echo "=== negative SVG cases (ignored @font-face sources and system-font requests)"
run_svg_file_case "font-file-abs" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"/tmp/svg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F, Arial, DejaVu Sans\">A</text></svg>"

run_svg_file_case "font-file-parent" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"../../../tmp/svg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-file-url" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"file:///tmp/svg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-pct-abs" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"%2Ftmp%2Fsvg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-pct-parent" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"..%2F..%2F..%2Ftmp%2Fsvg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-pct-url" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"file:///%74mp/svg-io-sentinel.png\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-local" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:local(\"DejaVu Sans\"), local(\"Noto Sans\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-unsupported-format" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"data:font/ttf;base64,AAAA\") format(\"svg\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

run_svg_file_case "font-corrupt-data" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"data:font/ttf;base64,AAAA\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg>"

echo "=== clean SVG case (valid data: @font-face + system font fallback, 0 warnings, 0 font-dir opens)"
DATA_FONT_SVG="$(cat /work/tests/svg-ref/capability/data-font-face.svg)"
run_svg_file_case "font-valid-data-clean" "$DATA_FONT_SVG" "clean"
run_svg_file_case "font-system-fallback-clean" \
  "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"120\" height=\"40\"><text x=\"5\" y=\"25\" font-family=\"Arial, Helvetica, DejaVu Sans, Liberation Sans\" font-size=\"16\">Hello</text></svg>" \
  "clean"

echo "=== negative inline <svg> and <foreignObject> cases"
run_inline_case "inline-ext-http" \
  "<!doctype html><svg width=\"40\" height=\"20\"><image href=\"http://127.0.0.1:${PORT}/inline.png\" width=\"20\" height=\"20\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg><p>ok</p>"

run_inline_case "inline-file-sentinel" \
  "<!doctype html><svg width=\"40\" height=\"20\"><image href=\"/tmp/svg-io-sentinel.png\" width=\"20\" height=\"20\"/><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg><p>ok</p>"

run_inline_case "inline-ext-font" \
  "<!doctype html><svg width=\"40\" height=\"20\"><style>@font-face{font-family:F;src:url(\"http://127.0.0.1:${PORT}/inline.woff2\"),url(\"/tmp/svg-io-sentinel.png\"),local(\"Arial\");}</style><text x=\"1\" y=\"14\" font-family=\"F\">A</text></svg><p>ok</p>"

run_inline_case "inline-foreign-object" \
  "<!doctype html><html><head><style>body:has(.foreign-marker) p { background-image: url(\"http://127.0.0.1:${PORT}/has.png\"); }</style></head><body><svg width=\"40\" height=\"20\"><foreignObject width=\"20\" height=\"20\"><base href=\"http://127.0.0.1:${PORT}/\"><link rel=\"stylesheet\" href=\"http://127.0.0.1:${PORT}/fo.css\"><style>@import url(\"http://127.0.0.1:${PORT}/fo-imp.css\");</style><img src=\"http://127.0.0.1:${PORT}/fo.png\"><img src=\"/tmp/svg-io-sentinel.png\"><span class=\"foreign-marker\">x</span></foreignObject><rect x=\"20\" width=\"20\" height=\"20\" fill=\"#1F4E9C\"/></svg><p>ok</p></body></html>"

if [ -s /tmp/listener.hits ]; then
  echo "FAIL: local listener received connections during negative SVG cases:"
  cat /tmp/listener.hits
  exit 1
fi

echo "ALL 49 STRACE SVG I/O CASES PASSED (0 network syscalls, 0 sentinel opens, 0 non-baseline file accesses, 0 listener hits)"
'

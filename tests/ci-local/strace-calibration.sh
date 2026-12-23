#!/usr/bin/env bash
# Shows that `strace -f` can trace processes in a linux/arm64 container on this host, then
# records the file and network syscalls a clean render by the CLI makes.
#
# 1. Positive control: a small C program opens a known file, makes a TCP connect to a closed
#    local port and resolves a hostname. The trace must show the openat, the connect and the
#    DNS query being sent; the script fails otherwise.
# 2. Baseline: the CLI, built for linux/arm64 from this checkout, renders a trivial HTML file
#    under strace -yy. The script prints every distinct file and network syscall, naming the
#    target of each fd argument, and fails if the render creates an AF_INET/AF_INET6 socket or
#    sends anything over the network.
#
# Usage: tests/ci-local/strace-calibration.sh   (needs rustyprint-ci-rust:arm64; see run-ci.sh)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
IMAGE="${CI_RUST_ARM64_IMAGE:-rustyprint-ci-rust:arm64}"

# The docker run flags strace needs. Measured on Docker 29 with a 6.12 kernel: Docker's default
# seccomp profile and default capabilities allow `strace -f` of a child (and even attaching to
# a process as root), so no extra flag is needed. If another Docker host refuses ptrace
# ("Operation not permitted"), set CI_TRACE_EXTRA_FLAGS, for example to
# "--cap-add=SYS_PTRACE" and, if that is not enough, "--security-opt seccomp=unconfined".
read -r -a extra <<< "${CI_TRACE_EXTRA_FLAGS:-}"
TRACE_FLAGS=(--platform linux/arm64 ${extra[@]+"${extra[@]}"})
TRACE_SET='trace=network,file,chdir,fchdir'

echo "docker run flags: ${TRACE_FLAGS[*]}"
echo "strace options: -f -yy -s 256 -e ${TRACE_SET}"

echo "=== positive control"
docker run --rm "${TRACE_FLAGS[@]}" -e TRACE_SET="${TRACE_SET}" "${IMAGE}" bash -euo pipefail -c '
cat > /tmp/control.c << "EOF"
#include <arpa/inet.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    /* A known file. */
    int fd = open("/tmp/trace-sentinel.txt", O_RDONLY);
    if (fd >= 0) {
        char buf[16];
        (void)read(fd, buf, sizeof buf);
        close(fd);
    }
    /* A TCP connect to a closed local port. */
    int sock = socket(AF_INET, SOCK_STREAM, 0);
    if (sock >= 0) {
        struct sockaddr_in addr;
        memset(&addr, 0, sizeof addr);
        addr.sin_family = AF_INET;
        addr.sin_port = htons(1);
        inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
        (void)connect(sock, (struct sockaddr *)&addr, sizeof addr);
        close(sock);
    }
    /* A DNS lookup of a name that cannot resolve. */
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo("trace-control.invalid", "80", &hints, &res) == 0 && res != NULL) {
        freeaddrinfo(res);
    }
    return 0;
}
EOF
printf "sentinel\n" > /tmp/trace-sentinel.txt
cc -O2 -Wall -Wextra /tmp/control.c -o /tmp/control
strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/trace.log /tmp/control
echo "--- openat of the known file"
grep -E "openat\(.*\"/tmp/trace-sentinel\.txt\"" /tmp/trace.log
echo "--- connect to the closed port"
grep -E "connect\(.*sin_port=htons\(1\).*127\.0\.0\.1.*ECONNREFUSED" /tmp/trace.log
echo "--- DNS query sent (to port 53)"
grep -E "connect\(.*htons\(53\)" /tmp/trace.log
grep -E "(sendto|sendmsg|sendmmsg)\(.*trace-control" /tmp/trace.log
echo "positive control: PASS"
'

echo "=== baseline: clean render by the CLI"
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
mkdir -p /render && cd /render
printf "<!doctype html><title>t</title><h1>Hello</h1><p>Plain text.</p>\n" > in.html
strace -f -yy -s 256 -e "$TRACE_SET" -o /tmp/trace.log rustyprint in.html -o out.pdf
head -c 5 out.pdf | grep -q "%PDF-"
echo "rendered $(wc -c < out.pdf) bytes; $(wc -l < /tmp/trace.log) trace lines"
body() { sed -E "s/^[0-9]+ +//" /tmp/trace.log; }
echo "--- syscall counts"
body | grep -oE "^[a-z_0-9]+\(" | tr -d "(" | sort | uniq -c
echo "--- distinct file syscalls (syscall, at=<directory fd target>, first path argument, result)"
# -yy prints each fd argument as fd<path>. For a relative or empty path the target of the
# directory fd argument is shown as at=<path>; with an empty path (AT_EMPTY_PATH) that target is
# the object the call acts on. Process IDs in /proc paths are replaced by <pid>.
body | grep -E "^(open|openat|openat2|stat|lstat|fstatat|newfstatat|statx|access|faccessat|faccessat2|readlink|readlinkat|execve|chdir|fchdir|unlink|unlinkat|rename|renameat|renameat2|mkdir|mkdirat)\(" \
  | sed -E "s/^([a-z_0-9]+)\(((AT_FDCWD|[0-9]+)<([^>]*)>, )?(\"[^\"]*\")?.*= (-?[0-9]+|0x[0-9a-f]+)(<[^>]*>)?( ([A-Z]+))?.*/\1 at=\4 \5 \6 \9/" \
  | sed -E "s/ at=[^ ]* (\"\/)/ \1/; s/ at= / /" \
  | sed -E "s/ [0-9]+ $/ ok/; s/ 0x[0-9a-f]+ $/ ok/; s/ -1 ([A-Z]+)$/ \1/" \
  | sed -E "s#/proc/[0-9]+/#/proc/<pid>/#g" | sort -u
echo "--- network syscalls"
body | grep -E "^(socket|socketpair|connect|bind|listen|accept|accept4|sendto|sendmsg|sendmmsg|recvfrom|recvmsg|getsockname|getpeername|setsockopt|getsockopt|shutdown)\(" || echo "(none)"
if body | grep -qE "^socket\(AF_INET6?," || body | grep -qE "^(connect|sendto|sendmsg|sendmmsg)\("; then
  echo "baseline: FAIL (the clean render used the network)"
  exit 1
fi
echo "baseline: PASS (no AF_INET/AF_INET6 socket, connect or send)"
'

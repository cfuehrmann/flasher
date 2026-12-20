#!/usr/bin/env bash
# Refuse a flasher artifact that the target host could not load.
#
# The risky step in this project is not the compile, it is the move: the
# artifact is built on a development machine (newer libraries) and only ever
# exercised on the server. A linkage mismatch therefore surfaces as a service
# that will not start — after the swap, with downtime — instead of as a build
# error. This guard asserts two independent axes against the real target,
# over BOTH shipped binaries (bin/flasher and bin/flasher-migrate):
#
#   1. every soname in the binaries' NEEDED lists resolves on the target.
#      This is the axis that caught the OpenSSL 3 -> 4 SONAME change: an
#      artifact needing `libssl.so.4` passes a glibc check and still cannot
#      start on Ubuntu 24.04 (issue #146). webauthn-rs 0.6 removed the
#      OpenSSL dependency (pure-Rust crypto-glue), so a current artifact
#      needs no libssl/libcrypto at all — see crates/flasher-auth.
#   2. the newest GLIBC_* symbol version the binaries need is not newer
#      than the target's glibc, which catches a newer toolchain on the
#      build machine.
#   3. the binaries' ELF file format matches the target architecture
#      (objdump -f), and the target sonames are filtered by the host's
#      ABI tag so a wrong-arch library cannot satisfy the soname check.
#
# Usage:
#   deploy/preflight.sh <flasher-artifact.tar.gz> [--host HOST]
#
# Override the host with --host or FLASHER_HOST (default hetzner-wg).
# Exit: 0 the artifact can run on the host, 1 it cannot or cannot be
# verified, 2 usage error / invalid artifact.
#
# One SSH connection per host per run: ufw on the server rate-limits new
# connections (`22/tcp LIMIT`), so this shares the ControlMaster socket with
# deploy/build-artifact.sh.
set -euo pipefail

host=${FLASHER_HOST:-hetzner-wg}
artifact=

usage() {
    sed -n '2,33p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
    case $1 in
        --host) host=${2:?--host needs a value}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "unknown argument: $1" >&2; exit 2 ;;
        *) artifact=$1; shift ;;
    esac
done

if [[ -z $artifact ]]; then
    echo "usage: $0 <flasher-artifact.tar.gz> [--host HOST]" >&2
    exit 2
fi
if [[ ! -f $artifact ]]; then
    echo "ERROR: no such artifact: $artifact" >&2
    exit 2
fi
if ! command -v objdump >/dev/null 2>&1; then
    echo "ERROR: objdump (binutils) is needed to read the binaries' NEEDED lists." >&2
    exit 2
fi
entries=$(tar -tzf "$artifact")
if grep -Eq '(^/|(^|/)\.\.(/|$))' <<<"$entries"; then
    echo "ERROR: unsafe path in $artifact" >&2
    exit 2
fi

SSH_OPTS=(-o BatchMode=yes -o ControlMaster=auto
          -o "ControlPath=$HOME/.ssh/cm-%r@%h-%p" -o ControlPersist=60)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
if ! tar -xzf "$artifact" -C "$work"; then
    echo "ERROR: cannot extract $artifact" >&2
    exit 2
fi
binaries=("$work/bin/flasher" "$work/bin/flasher-migrate")
for bin in "${binaries[@]}"; do
    if [[ ! -f $bin ]]; then
        echo "ERROR: $artifact has no ${bin#"$work"/}" >&2
        exit 2
    fi
done
if [[ ! -f $work/MANIFEST ]]; then
    echo "ERROR: $artifact has no MANIFEST" >&2
    exit 2
fi
rev=$(sed -n 's/^rev=//p' "$work/MANIFEST" | head -1)
tree=$(sed -n 's/^tree=//p' "$work/MANIFEST" | head -1)
if [[ -z $rev ]]; then
    echo "ERROR: $artifact has a MANIFEST without rev=" >&2
    exit 2
fi

# Ask the target for its glibc version, architecture and every library soname
# it can load for that architecture, in one round trip. A heredoc keeps the
# remote script free of nested quoting. The ldconfig entries are filtered by
# the host's ABI tag (x86_64 -> x86-64, aarch64 -> AArch64) so a wrong-arch
# library in a multiarch cache cannot satisfy the soname check; ld-linux
# sonames encode their architecture in the name, so they always match.
if ! report=$(ssh "${SSH_OPTS[@]}" "$host" bash -s <<'REMOTE'
glibc=$(ldd --version | head -1 | sed -n 's/.* \([0-9][0-9.]*\)$/\1/p')
printf 'glibc %s\n' "$glibc"
arch=$(uname -m)
printf 'arch %s\n' "$arch"
case "$arch" in
    x86_64) abi='x86-64' ;;
    aarch64|arm64) abi='AArch64' ;;
    *) abi='' ;;
esac
ldconfig -p 2>/dev/null | awk -v abi="$abi" '
    /=>/ {
        soname = $1
        if (abi == "") { print "lib " soname; next }
        if (soname ~ /^ld-linux-.*\.so\./) { print "lib " soname; next }
        if (index($0, "," abi ")") || index($0, "(" abi ")") || index($0, "," abi ",") || index($0, "(" abi ",")) { print "lib " soname; next }
        if (index($0, "(") == 0) { print "lib " soname }
    }
'
REMOTE
); then
    echo "ERROR: cannot query $host (ssh failed); refusing to ship unverified." >&2
    exit 1
fi

target_glibc=$(printf '%s\n' "$report" | sed -n 's/^glibc //p' | head -1)
target_arch=$(printf '%s\n' "$report" | sed -n 's/^arch //p' | head -1)
target_libs=$(printf '%s\n' "$report" | sed -n 's/^lib //p')
if [[ -z $target_glibc || -z $target_arch || -z $target_libs ]]; then
    echo "ERROR: could not read glibc/libraries from $host; refusing to ship unverified." >&2
    exit 1
fi

case "$target_arch" in
    x86_64) expected_elf='elf64-x86-64' ;;
    aarch64|arm64) expected_elf='elf64-littleaarch64' ;;
    *) expected_elf='' ;;
esac
if [[ -z $expected_elf ]]; then
    echo "ERROR: unknown target architecture '$target_arch' on $host; refusing to ship unverified." >&2
    exit 1
fi
for bin in "${binaries[@]}"; do
    elf_format=$(objdump -f "$bin" | sed -n 's/.*file format //p')
    if [[ $elf_format != "$expected_elf" ]]; then
        echo "ERROR: ${bin#"$work"/} is '$elf_format' but $host ($target_arch) needs '$expected_elf'." >&2
        echo "       Build for the target architecture, or wait for CI-built artifacts (issue #143)." >&2
        exit 1
    fi
done

needed=
for bin in "${binaries[@]}"; do
    bin_needed=$(objdump -p "$bin" | sed -n 's/^ *NEEDED *//p' | sort -u)
    if [[ -z $bin_needed ]]; then
        echo "ERROR: $bin has no NEEDED entries; refusing to ship an artifact whose linkage cannot be checked." >&2
        exit 1
    fi
    needed=$(printf '%s\n%s\n' "$needed" "$bin_needed" | sed '/^$/d' | sort -u)
done

missing=()
while IFS= read -r soname; do
    [[ -z $soname ]] && continue
    grep -qxF -- "$soname" <<<"$target_libs" || missing+=("$soname")
done <<<"$needed"

need_glibc=$(for bin in "${binaries[@]}"; do
    objdump -T "$bin" 2>/dev/null | sed -n 's/.*GLIBC_\([0-9.]*\).*/\1/p'
done | sort -uV | tail -1)
glibc_ok=1
if [[ -n $need_glibc ]] && [[ $need_glibc != "$(printf '%s\n%s\n' "$need_glibc" "$target_glibc" | sort -V | head -1)" ]]; then
    glibc_ok=0
fi

echo "preflight: artifact ${rev:-unknown}${tree:+ (tree $tree)} -> $host" >&2
echo "preflight: arch $target_arch (ELF $expected_elf)" >&2
echo "preflight: glibc needed ${need_glibc:-unknown}, target $target_glibc" >&2
echo "preflight: $(wc -l <<<"$needed") needed sonames, ${#missing[@]} missing" >&2

status=0
if [[ ${#missing[@]} -gt 0 ]]; then
    echo "ERROR: $host cannot load: ${missing[*]}" >&2
    echo "       The artifact links shared libraries the target does not have (issue #146)." >&2
    echo "       Current builds use webauthn-rs 0.6 with pure-Rust crypto-glue and need no" >&2
    echo "       libssl/libcrypto (see crates/flasher-auth); a missing soname here means the" >&2
    echo "       build host linked a newer system library. Build in an environment matching" >&2
    echo "       the target's libraries, or wait for CI-built artifacts (issue #143)." >&2
    status=1
fi
if [[ $glibc_ok = 0 ]]; then
    echo "ERROR: artifact needs glibc $need_glibc but $host has $target_glibc." >&2
    echo "       Build in an environment with glibc <= $target_glibc" >&2
    echo "       (container or older toolchain chain), or deploy the source build." >&2
    status=1
fi

if [[ $status = 0 ]]; then
    echo "preflight: ok" >&2
fi
exit "$status"

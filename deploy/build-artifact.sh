#!/usr/bin/env bash
# Build a deployable flasher artifact and (with --ship) install it on the server.
#
# The server has no Rust/Trunk toolchain by design: builds happen here, on a
# developer machine, and only the binaries + frontend are shipped.
#
# Usage (from anywhere inside the repository):
#   deploy/build-artifact.sh                 # build, leave the artifact in /tmp
#   deploy/build-artifact.sh --check         # build, then preflight against the host
#   deploy/build-artifact.sh --ship          # build, preflight, scp, run the server updater
#
# Overrides: FLASHER_HOST (default hetzner-wg), FLASHER_ARTIFACT_DIR (default /tmp).
#
# deploy/preflight.sh runs before shipping (and for --check): it refuses an
# artifact whose binaries need a shared library the target does not have
# (an OpenSSL 4 build asked for libssl.so.4 on an OpenSSL 3 server,
# issue #146), or a glibc newer than the target's. `--check` runs the same
# preflight without uploading, so the guard itself can be exercised locally.
# `--ship` refuses a dirty working tree: MANIFEST rev= would not describe
# the binary built from uncommitted changes.
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
host=${FLASHER_HOST:-hetzner-wg}
out=${FLASHER_ARTIFACT_DIR:-/tmp}
ship=0
check=0

while [[ $# -gt 0 ]]; do
    case $1 in
        --ship) ship=1; shift ;;
        --check) check=1; shift ;;
        --host) host=${2:?--host needs a value}; shift 2 ;;
        --out) out=${2:?--out needs a value}; shift 2 ;;
        -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

# One TCP connection per host per run: ufw on the server rate-limits new SSH
# connections (`22/tcp LIMIT`), and a deploy would otherwise trip it.
SSH_OPTS=(-o BatchMode=yes -o ControlMaster=auto
          -o "ControlPath=$HOME/.ssh/cm-%r@%h-%p" -o ControlPersist=60)

cd "$root"
rev=$(git rev-parse --short HEAD)
tree=clean
if [[ -n $(git status --porcelain) ]]; then
    tree=dirty
fi
if [[ $tree = dirty && $ship = 1 ]]; then
    echo "ERROR: refusing --ship from a dirty tree: MANIFEST rev=$rev would not describe the binary." >&2
    echo "       Commit or stash the changes, or build without --ship." >&2
    exit 1
fi
if [[ $tree = dirty ]]; then
    echo "WARNING: working tree is dirty; MANIFEST records rev=$rev tree=dirty" >&2
fi

echo "building flasher (rev $rev)"
cargo build --locked --release -p flasher-server -p flasher-migrate
(cd frontends/leptos && env -u NO_COLOR trunk build --release --locked)
"$root/scripts/precompress-dist"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
install -d "$stage/bin" "$stage/dist"
install -m755 target/release/flasher "$stage/bin/flasher"
install -m755 target/release/flasher-migrate "$stage/bin/flasher-migrate"
rsync -a --chmod=D755,F644 frontends/leptos/dist/ "$stage/dist/"
need=$(for b in "$stage/bin/flasher" "$stage/bin/flasher-migrate"; do
    objdump -T "$b" 2>/dev/null | sed -n 's/.*GLIBC_\([0-9.]*\).*/\1/p'
done | sort -uV | tail -1)
{
    echo "app=flasher"
    echo "rev=$rev"
    echo "tree=$tree"
    echo "built=$(date -Is)"
    echo "builder=$(hostname)"
    echo "glibc_max=$need"
} > "$stage/MANIFEST"

artifact="$out/flasher-artifact-$rev.tar.gz"
tar -czf "$artifact" -C "$stage" MANIFEST bin dist
sha=$(sha256sum "$artifact" | cut -d' ' -f1)
echo "artifact: $artifact"
echo "sha256:   $sha"
echo "glibc needed: ${need:-unknown}"

if [[ $ship = 0 && $check = 0 ]]; then
    echo
    echo "to deploy: scp $artifact $host:/tmp/ && ssh $host 'sudo /opt/flasher/update.sh --artifact /tmp/$(basename "$artifact")'"
    exit 0
fi

# Same guard for --check and --ship, so `--check` proves the real ship path.
"$root/deploy/preflight.sh" "$artifact" --host "$host"

if [[ $ship = 0 ]]; then
    echo "preflight passed; not shipping (--check)"
    exit 0
fi

remote=/tmp/$(basename "$artifact")
scp "${SSH_OPTS[@]}" -q "$artifact" "$host:$remote"
echo "uploaded to $host:$remote"
# The updater runs as root, so this step is interactive: after the sudoers
# narrowing on the server, sudo prompts once for that host's password.
ssh -t -o BatchMode=no "$host" "sha256sum '$remote' | grep -q '$sha' && sudo /opt/flasher/update.sh --artifact '$remote' && rm -f '$remote'"
echo "deployed flasher $rev"

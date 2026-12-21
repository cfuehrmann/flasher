#!/usr/bin/env bash
# flasher updater — install a prebuilt artifact, restart, health-gate.
# Installed at /opt/flasher/update.sh (see deploy/DEPLOY.md).
#
# NORMAL DEPLOYMENT — the build happens on a developer machine
# (deploy/build-artifact.sh --ship); this host needs no Rust/Trunk toolchain:
#
#   sudo /opt/flasher/update.sh --artifact /tmp/flasher-artifact-<rev>.tar.gz
#
# Artifact contents:
#   MANIFEST               app=flasher, rev=<git rev>, tree=<clean|dirty>,
#                          built=<date>, builder=<host>, glibc_max=<version>
#   bin/flasher            the server binary
#   bin/flasher-migrate    the migration binary
#   dist/                  the built Leptos frontend
#
# Source deployments are fallback-only: they rebuild in place, need a
# toolchain on this host, and are not how production is deployed:
#   update.sh              git pull --ff-only from origin, then build
#
# Transactional rollback: once the current release is snapshotted into
# $APP/.prev, any failure while swapping binaries/dist, restarting the
# service, or passing the health gate — as well as SIGHUP/SIGINT/SIGTERM —
# restores the complete previous release (or removes newly installed files on
# a first-ever deploy) and exits non-zero. The database is NEVER restored
# automatically.
#
# Optional overrides (honored ONLY when running non-root, e.g. the test
# harness; root/production ignores them and locks PATH to production paths):
#   FLASHER_APP_DIR             ($APP, default /opt/flasher)
#   FLASHER_SRC_DIR             (default $FLASHER_APP_DIR/src)
#   FLASHER_SYSTEMCTL_BIN       (default systemctl)
#   FLASHER_JOURNALCTL_BIN      (default journalctl)
#   FLASHER_CURL_BIN            (default curl)
#   FLASHER_HEALTH_URL          (default http://127.0.0.1:3000/api/health)
#   FLASHER_ROOT_URL            (default http://127.0.0.1:3000/)
#   FLASHER_HEALTH_ATTEMPTS     (default 30)
#   FLASHER_HEALTH_INTERVAL     (default 1 second)
set -Eeuo pipefail

if [[ ${EUID:-$(id -u)} -eq 0 ]]; then
    # Production runs as root via sudo: ignore untrusted FLASHER_* overrides
    # and use only the locked system PATH plus fixed production paths.
    PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
    export PATH
    APP=/opt/flasher
    SRC=$APP/src
    SYSTEMCTL=/usr/bin/systemctl
    JOURNALCTL=/usr/bin/journalctl
    CURL=/usr/bin/curl
    HEALTH_URL=http://127.0.0.1:3000/api/health
    ROOT_URL=http://127.0.0.1:3000/
    HEALTH_ATTEMPTS=30
    HEALTH_INTERVAL=1
else
    APP=${FLASHER_APP_DIR:-/opt/flasher}
    SRC=${FLASHER_SRC_DIR:-$APP/src}
    SYSTEMCTL=${FLASHER_SYSTEMCTL_BIN:-systemctl}
    JOURNALCTL=${FLASHER_JOURNALCTL_BIN:-journalctl}
    CURL=${FLASHER_CURL_BIN:-curl}
    HEALTH_URL=${FLASHER_HEALTH_URL:-http://127.0.0.1:3000/api/health}
    ROOT_URL=${FLASHER_ROOT_URL:-http://127.0.0.1:3000/}
    HEALTH_ATTEMPTS=${FLASHER_HEALTH_ATTEMPTS:-30}
    HEALTH_INTERVAL=${FLASHER_HEALTH_INTERVAL:-1}
fi

ARTIFACT=
if [[ ${1:-} == --artifact ]]; then
    ARTIFACT=${2:-}
    if [[ -z $ARTIFACT || ! -f $ARTIFACT ]]; then
        echo "usage: $0 --artifact <flasher-artifact.tar.gz>" >&2
        exit 2
    fi
    shift 2
fi

revision=unknown
src_bin='' src_migrate='' src_dist=''
work=
ROLLBACK_ARMED=0
DEPLOY_SUCCEEDED=0

# shellcheck disable=SC2329 # invoked via EXIT trap
rollback() {
    if [[ ${ROLLBACK_ARMED:-0} -ne 1 || ${DEPLOY_SUCCEEDED:-0} -eq 1 ]]; then
        return 0
    fi
    ROLLBACK_ARMED=0
    local rollback_failed=0
    local had_previous_flasher=0
    if [[ -f $APP/.prev/flasher ]]; then
        had_previous_flasher=1
    fi
    if [[ $had_previous_flasher -eq 1 ]]; then
        echo "ERROR: deployment failed; rolling back to previous release (binaries + dist only)" >&2
    else
        echo "ERROR: deployment failed; cleaning up failed first deploy (binaries + dist only)" >&2
    fi
    for f in flasher flasher-migrate; do
        if [[ -f $APP/.prev/$f ]]; then
            if ! cp -a "$APP/.prev/$f" "$APP/$f"; then
                echo "ERROR: failed to restore $APP/$f" >&2
                rollback_failed=1
            fi
        elif ! rm -rf "${APP:?}/$f"; then
            echo "ERROR: failed to remove newly installed $APP/$f" >&2
            rollback_failed=1
        fi
    done
    if [[ -d $APP/.prev/dist ]]; then
        if ! rm -rf "$APP/dist" || ! cp -a "$APP/.prev/dist" "$APP/dist"; then
            echo "ERROR: failed to restore $APP/dist" >&2
            rollback_failed=1
        fi
    elif ! rm -rf "${APP:?}/dist"; then
        echo "ERROR: failed to remove newly installed $APP/dist" >&2
        rollback_failed=1
    fi
    rm -rf "$APP/.flasher.new" "$APP/.flasher-migrate.new" "$APP/.dist.new" "$APP/dist.old" || true
    if [[ $rollback_failed -ne 0 ]]; then
        echo "ERROR: rollback could not restore every file; inspect $APP/.prev" >&2
    else
        rmdir "$APP/.prev" 2>/dev/null || true
    fi
    if [[ $had_previous_flasher -eq 1 ]]; then
        if "$SYSTEMCTL" restart flasher; then
            echo "rolled back to previous release" >&2
        else
            echo "WARNING: previous release files restored but '$SYSTEMCTL restart flasher' failed" >&2
        fi
    else
        echo "cleaned up failed first deploy (no previous flasher binary; service not restarted)" >&2
    fi
    echo "NOTE: rollback does not restore the database; restore a backup explicitly if a schema migration must be undone" >&2
}

# shellcheck disable=SC2329 # invoked via EXIT trap
on_exit() {
    local status=$?
    set +e
    trap '' HUP INT TERM
    if [[ ${ROLLBACK_ARMED:-0} -eq 1 && ${DEPLOY_SUCCEEDED:-0} -ne 1 ]]; then
        rollback
    fi
    if [[ ${DEPLOY_SUCCEEDED:-0} -ne 1 ]]; then
        rm -rf "$APP/.flasher.new" "$APP/.flasher-migrate.new" "$APP/.dist.new" || true
    fi
    if [[ -n ${work:-} ]]; then
        rm -rf "$work"
    fi
    exit "$status"
}
trap on_exit EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ -n $ARTIFACT ]]; then
    work=$(mktemp -d)
    if tar -tzf "$ARTIFACT" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
        echo "ERROR: unsafe path in $ARTIFACT" >&2
        exit 1
    fi
    tar -xzf "$ARTIFACT" -C "$work"
    if [[ ! -f $work/MANIFEST || ! -x $work/bin/flasher || ! -x $work/bin/flasher-migrate || ! -d $work/dist ]]; then
        echo "ERROR: $ARTIFACT is not a flasher artifact (need MANIFEST, bin/flasher, bin/flasher-migrate, dist/)" >&2
        exit 1
    fi
    revision=$(sed -n 's/^rev=//p' "$work/MANIFEST" | head -1)
    revision=${revision:-unknown}
    src_bin=$work/bin/flasher
    src_migrate=$work/bin/flasher-migrate
    src_dist=$work/dist
    echo "artifact $ARTIFACT (rev $revision)"
else
    if ! command -v cargo >/dev/null 2>&1; then
        echo "ERROR: no Rust toolchain on this host." >&2
        echo "       Production deploys install a prebuilt artifact instead:" >&2
        echo "         deploy/build-artifact.sh --ship    (on a developer machine)" >&2
        exit 1
    fi
    self_path=$0
    if [[ $self_path != /* ]]; then
        self_path=$(CDPATH='' cd -- "$(dirname -- "$self_path")" && pwd)/$(basename -- "$self_path")
    fi
    cd "$SRC"
    # The checkout may be owned by a different user than the one running this
    # script (e.g. cloned by root at install time). Accept this exact path.
    git config --global --add safe.directory "$SRC" 2>/dev/null || true
    old=$(git rev-parse --short HEAD)
    git pull --ff-only
    revision=$(git rev-parse --short HEAD)
    echo "updating $old -> $revision"
    # The installed script is $0, not the checkout's copy. If the pull changed
    # $SRC/deploy/update.sh, re-exec that copy so the source build uses the
    # updated updater instead of continuing with the old content.
    src_update=$PWD/deploy/update.sh
    if [[ -f $src_update ]] && ! cmp -s "$src_update" "$self_path"; then
        echo "update.sh changed; restarting with $src_update"
        exec bash "$src_update" "$@"
    fi
    cargo build --release -p flasher-server -p flasher-migrate
    (cd frontends/leptos && env -u NO_COLOR trunk build --release)
    src_bin=$SRC/target/release/flasher
    src_migrate=$SRC/target/release/flasher-migrate
    src_dist=$SRC/frontends/leptos/dist
fi

# Stage everything, keep the current release for rollback, then swap.
install -m755 "$src_bin" "$APP/.flasher.new"
install -m755 "$src_migrate" "$APP/.flasher-migrate.new"
rm -rf "$APP/.dist.new"
rsync -a --chmod=D755,F644 "$src_dist/" "$APP/.dist.new/"

rm -rf "$APP/.prev"
install -d "$APP/.prev"
for f in flasher flasher-migrate; do
    [[ -f $APP/$f ]] && cp -a "$APP/$f" "$APP/.prev/$f"
done
[[ -d $APP/dist ]] && cp -a "$APP/dist" "$APP/.prev/dist"

# Arm rollback immediately before the first live-tree mutation. Any failure
# or SIGHUP/SIGINT/SIGTERM from here until success restores the complete
# previous binaries + dist (or removes them on a first-ever deploy) and exits
# non-zero through the EXIT handler.
ROLLBACK_ARMED=1

mv -f "$APP/.flasher.new" "$APP/flasher"
mv -f "$APP/.flasher-migrate.new" "$APP/flasher-migrate"
rm -rf "$APP/dist.old"
if [[ -d $APP/dist ]]; then mv "$APP/dist" "$APP/dist.old"; fi
mv "$APP/.dist.new" "$APP/dist"

"$SYSTEMCTL" restart flasher

health_check() {
    "$CURL" -fsS --max-time 5 "$HEALTH_URL" >/dev/null 2>&1 || return 1
    local body
    body=$("$CURL" -fsS --max-time 5 "$ROOT_URL" 2>/dev/null) || return 1
    [[ $body == *"<title>Flasher</title>"* ]] || return 1
}

# Health gate: both /api/health and the served app root must succeed.
healthy=0
for ((attempt = 1; attempt <= HEALTH_ATTEMPTS; attempt++)); do
    if health_check; then
        healthy=1
        break
    fi
    if (( attempt < HEALTH_ATTEMPTS )); then
        sleep "$HEALTH_INTERVAL"
    fi
done

if [[ $healthy -ne 1 ]]; then
    echo "ERROR: flasher did not become healthy after restart; rolling back" >&2
    "$JOURNALCTL" -u flasher -n 30 --no-pager >&2 || true
    exit 1
fi

DEPLOY_SUCCEEDED=1
ROLLBACK_ARMED=0
rm -rf "$APP/dist.old" || true
echo "flasher $revision is up"
exit 0

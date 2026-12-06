#!/usr/bin/env bash
# install-drivers.sh: run ON the S.A.W. brain, as root. Installs the driver
# spawner and the instrument drivers, then prints the six driver_* lines that
# each saw.toml entry needs (#534, #586).
#
# Usage:
#   sudo ./install-drivers.sh [--dry-run] [--repo DIR] BIN_DIR
#
#   BIN_DIR     a folder holding the release binaries saw-driver-spawn,
#               saw-driver-launch, saw-driver-owon-xdm and
#               saw-driver-sysfs-sensors (the CI artifact
#               saw-mvp-bins-aarch64-<sha>, or target/release after a build
#               on the brain)
#   --repo DIR  the sawbones-labs checkout the manifests and the unit come
#               from (default: two folders up from this script)
#   --dry-run   print what would be done and the driver_* lines for the
#               files as they are now; change nothing; root not needed
#
# What it does:
#   1. Checks the four binaries and the two manifests exist, and that each
#      manifest's driver name and version follow the patterns sawd accepts
#      ([a-z0-9_.] and [0-9a-z.+-], 1 to 32 bytes), so the path cannot leave
#      the drivers folder.
#   2. Makes the user saw-driver (its own group, no other) if it is missing,
#      and refuses if it is in any other group.
#   3. Installs saw-driver-spawn and saw-driver-launch to /usr/local/bin and
#      saw-driver-spawn.service to /etc/systemd/system, then enables and
#      starts it (it needs the sawbones user from the kit README, step 6).
#   4. Installs each driver as
#      /usr/local/lib/sawbones/drivers/<name>/<version>/<binary> (0755) and
#      manifest.json (0644), every folder root's and 0755, so only root can
#      change what is admitted.
#   5. Prints, for each driver, the six lines to paste into the instrument's
#      [[instrument]] entry in /etc/sawbones/saw.toml, with the SHA-256 of the
#      installed files. sawd hashes the same files at start and at reload and
#      refuses a mismatch.
#
# It never edits saw.toml, never signs anything, and starts no driver: sawd
# starts a driver only when a signed or unsigned configuration names it.
# Running it again replaces the files with the same or newer ones; a driver
# whose bytes changed gets new hashes, so the configuration must change too.

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd -P)
REPO="$SCRIPT_DIR/../.."
DRY_RUN=0
DRIVERS_ROOT=/usr/local/lib/sawbones/drivers

die() {
    printf 'install-drivers: %s\n' "$1" >&2
    exit 1
}

usage() {
    sed -n '6,20p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
}

while [ $# -gt 0 ]; do
    case $1 in
        --dry-run) DRY_RUN=1; shift ;;
        --repo) [ $# -ge 2 ] || usage; REPO=$2; shift 2 ;;
        -h|--help) usage ;;
        --*) usage ;;
        *) break ;;
    esac
done
[ $# -eq 1 ] || usage
BIN_DIR=$1

[ -d "$BIN_DIR" ] || die "BIN_DIR is not a folder: $BIN_DIR"
[ -d "$REPO/crates" ] || die "no crates/ in $REPO: pass the checkout with --repo"
REPO=$(cd "$REPO" && pwd -P)
if [ "$DRY_RUN" = 0 ] && [ "$(id -u)" != 0 ]; then
    die "run as root (sudo), or with --dry-run"
fi

# run CMD...: do it, or print it in a dry run.
run() {
    if [ "$DRY_RUN" = 1 ]; then
        printf 'would run: %s\n' "$*"
    else
        "$@"
    fi
}

# The drivers this brain uses today: binary name and the crate that holds its
# manifest.
DRIVERS="saw-driver-owon-xdm saw-driver-sysfs-sensors saw-driver-brain saw-driver-ld2410 saw-driver-serial-tap saw-driver-pinecil saw-driver-netcheck"

for b in saw-driver-spawn saw-driver-launch $DRIVERS; do
    if [ ! -f "$BIN_DIR/$b" ] || [ -L "$BIN_DIR/$b" ]; then
        die "$b missing from $BIN_DIR (or a link)"
    fi
done
UNIT="$REPO/deploy/brain/saw-driver-spawn.service"
[ -f "$UNIT" ] || die "saw-driver-spawn.service not found under $REPO/deploy/brain"

# manifest_field FILE FIELD: driver.name or driver.version from a manifest.
manifest_field() {
    python3 -I -c 'import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))["driver"][sys.argv[2]]
if not isinstance(d, str):
    sys.exit("not a string")
print(d)' "$1" "$2"
}

for b in $DRIVERS; do
    m="$REPO/crates/$b/manifest.json"
    [ -f "$m" ] || die "manifest missing: $m"
    name=$(manifest_field "$m" name) || die "$m: no driver.name"
    version=$(manifest_field "$m" version) || die "$m: no driver.version"
    if ! [[ "$name" =~ ^[a-z0-9_.]{1,32}$ ]] || [ "$name" = . ] || [ "$name" = .. ]; then
        die "$m: driver name '$name' is not [a-z0-9_.]{1,32}"
    fi
    if ! [[ "$version" =~ ^[0-9a-z.+-]{1,32}$ ]] || [ "$version" = . ] || [ "$version" = .. ]; then
        die "$m: driver version '$version' is not [0-9a-z.+-]{1,32}"
    fi
done

# ---- the driver user and the spawner -----------------------------------------

if ! id saw-driver >/dev/null 2>&1; then
    run useradd --system --no-create-home --shell /usr/sbin/nologin --user-group saw-driver
elif [ "$(id -Gn saw-driver)" != saw-driver ]; then
    die "saw-driver is in other groups ($(id -Gn saw-driver)); it must have its own group only"
fi
if ! id sawbones >/dev/null 2>&1; then
    printf 'install-drivers: note: the sawbones user does not exist yet; make it first (kit README, step 6), or the spawner will not start\n' >&2
fi

run install -o root -g root -m 0755 "$BIN_DIR/saw-driver-spawn" "$BIN_DIR/saw-driver-launch" /usr/local/bin/
run install -o root -g root -m 0644 "$UNIT" /etc/systemd/system/saw-driver-spawn.service
run systemctl daemon-reload
run systemctl enable saw-driver-spawn
run systemctl restart saw-driver-spawn

# ---- the drivers ----------------------------------------------------------------

run install -d -o root -g root -m 0755 /usr/local/lib/sawbones "$DRIVERS_ROOT"
# for_entries BINARY: which [[instrument]] entries take that driver's lines.
for_entries() {
    case $1 in
        saw-driver-owon-xdm) printf 'the xdm1241 meter entry' ;;
        saw-driver-sysfs-sensors) printf 'km003c, sht45, ds18b20, dht22 and accel entries' ;;
        saw-driver-brain) printf 'the brain entry' ;;
        saw-driver-ld2410) printf 'the ld2410 radar entry' ;;
        saw-driver-serial-tap) printf 'serial tap entries' ;;
        saw-driver-pinecil) printf 'the pinecil entry' ;;
        saw-driver-netcheck) printf 'the netcheck entry' ;;
        *) printf 'its entries' ;;
    esac
}

TOML=''
for b in $DRIVERS; do
    m="$REPO/crates/$b/manifest.json"
    name=$(manifest_field "$m" name)
    version=$(manifest_field "$m" version)
    dir="$DRIVERS_ROOT/$name/$version"
    run install -d -o root -g root -m 0755 "$DRIVERS_ROOT/$name" "$dir"
    run install -o root -g root -m 0755 "$BIN_DIR/$b" "$dir/$b"
    run install -o root -g root -m 0644 "$m" "$dir/manifest.json"
    if [ "$DRY_RUN" = 1 ]; then
        exe_sum=$(sha256sum "$BIN_DIR/$b" | cut -d' ' -f1)
        man_sum=$(sha256sum "$m" | cut -d' ' -f1)
    else
        exe_sum=$(sha256sum "$dir/$b" | cut -d' ' -f1)
        man_sum=$(sha256sum "$dir/manifest.json" | cut -d' ' -f1)
    fi
    TOML="$TOML
# $b: for $(for_entries "$b")
driver = \"$name\"
driver_version = \"$version\"
driver_exe = \"$dir/$b\"
driver_exe_sha256 = \"$exe_sum\"
driver_manifest = \"$dir/manifest.json\"
driver_manifest_sha256 = \"$man_sum\"
"
done

printf '\nPaste these into the matching [[instrument]] entries of /etc/sawbones/saw.toml:\n%s' "$TOML"
if [ "$DRY_RUN" = 0 ]; then
    printf '\nSpawner: %s\n' "$(systemctl is-active saw-driver-spawn || true)"
    printf 'Next: ./spawner-checks.sh, then restart sawd (sudo systemctl restart sawd).\n'
fi

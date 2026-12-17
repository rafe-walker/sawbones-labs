#!/usr/bin/env bash
# regression_534_sawd_links_no_instrument_crate (#534, migration step 9)
#
# Every instrument is a separate driver program; the daemon (sawd, crate
# sawbones-mvp-host) carries no instrument code in its default build. This
# check walks sawd's normal dependency tree with default features and fails
# if any crate from this workspace is not on the core allow-list below. A new
# instrument crate therefore fails by default until someone decides, in a
# reviewed change to this protected file, that it is core.
#
# It also proves it can see an instrument: with `in-process-meter` (the sim
# and test build) the same walk must find the meter crate.
#
# Same file, same reason (#534): the release sawd must require static drivers.
# The cargo feature `dynamic-drivers` makes admission accept dynamically linked
# drivers and is for test builds only (turned on by dev-dependencies). The
# release build (`cargo build --release -p sawbones-mvp-host --bin sawd`, as
# ci/saw_mvp_bins.py runs it) must not have it: the feature walk of that build
# must not list it, and must list it when asked for it (self-test).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# Workspace crates sawd may link. Generic plumbing only: no crate here may
# speak to one instrument model or family.
core=(
  mws-engine
  sawbones-capture
  sawbones-devargs
  sawbones-driver-host
  sawbones-driver-protocol
  sawbones-export
  sawbones-instrument
  sawbones-interlock
  sawbones-isolation
  sawbones-joint
  sawbones-mcp
  sawbones-modbus-encode
  sawbones-module-protocol
  sawbones-mvp-host
  sawbones-policy
  sawbones-reading
  sawbones-serial
  sawbones-sim-modules
  sawbones-supervisor
  sawbones-telemetry
  sawbones-usb
)

# Workspace crate names (path dependencies), from the lock-free metadata.
mapfile -t workspace < <(cargo metadata --format-version 1 --no-deps --locked \
  | python3 -I -c 'import json,sys; [print(p["name"]) for p in json.load(sys.stdin)["packages"]]')

tree() {
  cargo tree --locked -p sawbones-mvp-host -e normal --target all --prefix none -f '{p}' "$@" \
    | awk '{print $1}' | sort -u
}

in_list() {
  local needle="$1"; shift
  local x
  for x in "$@"; do [ "$x" = "$needle" ] && return 0; done
  return 1
}

# mapfile hides a failing command, so check that each walk saw something.
if [ "${#workspace[@]}" -lt 2 ] || ! in_list sawbones-mvp-host "${workspace[@]}"; then
  echo "::error::cargo metadata gave no usable workspace list; the check cannot run."
  exit 1
fi

status=0
mapfile -t linked < <(tree)
if ! in_list sawbones-mvp-host "${linked[@]}"; then
  echo "::error::cargo tree gave no usable dependency list for sawd; the check cannot run."
  exit 1
fi
for c in "${linked[@]}"; do
  if in_list "$c" "${workspace[@]}" && ! in_list "$c" "${core[@]}"; then
    echo "::error::sawd's default build links workspace crate '$c', which is not on the core allow-list in ci/check_sawd_no_instruments.sh. Instruments run as driver programs (#534); put instrument code in a driver, or, if '$c' really is core, add it here in a reviewed change."
    status=1
  fi
done

# sawd must build sawbones-driver-host with default-features = false (#586):
# the defaults carry the sim driver and `direct-spawn` (a driver started as a
# plain child of the daemon, with no spawner, user or cgroup), which are for
# tests only. Read the features cargo resolved for it in sawd's own tree.
mapfile -t host_features < <(cargo tree --locked -p sawbones-mvp-host -e normal --target all \
  --prefix none -f '{p} [{f}]' | grep '^sawbones-driver-host ' | sort -u)
if [ "${#host_features[@]}" -ne 1 ]; then
  echo "::error::cargo tree did not give exactly one sawbones-driver-host line (${#host_features[@]}); the feature check cannot run."
  exit 1
fi
if [[ "${host_features[0]}" =~ (sim-driver|direct-spawn|owon-tests|sensors-tests|radar-tests|tap-tests|iron-tests|brain-tests|net-tests) ]]; then
  echo "::error::sawd links sawbones-driver-host with a test feature (${host_features[0]}). sawbones-mvp-host must keep it at default-features = false (#586)."
  status=1
fi

# The check must be able to fail: the sim build links the meter crate.
mapfile -t sim < <(tree --features in-process-meter)
for want in sawbones-xdm1241 sawbones-sysfs-sensors sawbones-ld2410 sawbones-serial-tap sawbones-pinecil sawbones-brain sawbones-netcheck; do
  if ! in_list "$want" "${sim[@]}"; then
    echo "::error::self-test: the in-process-meter build should link $want but the walk did not see it; the check is blind."
    status=1
  fi
done

features() {
  cargo tree --locked -p sawbones-mvp-host -e normal,build --target all --prefix none -f '{p} [{f}]' "$@"
}
release_features="$(features --no-default-features)"
asked_features="$(features --no-default-features --features dynamic-drivers)"
if grep -q 'dynamic-drivers' <<<"$release_features"; then
  echo "::error::the release build of sawd (no dev-dependencies, no features) turns on the cargo feature 'dynamic-drivers', so it would admit dynamically linked drivers. Only test builds may enable it (#534)."
  status=1
fi
if ! grep -q 'dynamic-drivers' <<<"$asked_features"; then
  echo "::error::self-test: asking for 'dynamic-drivers' did not show it in the feature walk; the check is blind."
  status=1
fi

if [ "$status" -eq 0 ]; then
  echo "sawd's default build links ${#linked[@]} crates; every workspace crate among them is core."
fi
exit "$status"

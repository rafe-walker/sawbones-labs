#!/usr/bin/env bash
# spawner-checks.sh: run ON the S.A.W. brain, after install-drivers.sh. Prints
# the driver spawner checks from #586 as a markdown table, one stable KEY per
# row, like arrival-checks.sh: pass, fail, not present, or needs a human.
#
# Read-only: it reads /sys/fs/cgroup, /proc, `systemctl show` and
# `systemd-analyze`, and changes nothing. It starts no driver and talks to no
# instrument. Run it with sudo so it can read the spawner's /proc status.
# The DRIVER_* rows need a driver running: start sawd with the meter's
# driver_* lines in saw.toml first, then run this again.
#
# Usage:  sudo ./spawner-checks.sh
# Optional: SAWBONES_CGROUP=/path/to/fake/cgroup SAWBONES_PROC=/path/to/proc
#           SAWBONES_KERNEL=6.12.47 for testing against a fake tree.

set -uo pipefail

CG=${SAWBONES_CGROUP:-/sys/fs/cgroup}
PROC=${SAWBONES_PROC:-/proc}
KERNEL=${SAWBONES_KERNEL:-$(uname -r)}
UNIT=saw-driver-spawn
# CAP_CHOWN (0), CAP_KILL (5), CAP_SETGID (6) and CAP_SETUID (7): the unit's
# CapabilityBoundingSet, as /proc/<pid>/status prints it.
WANT_CAPS=00000000000000e1

row() {
    local detail=${4//|/\/}
    printf '| %s | %s | %s | %s |\n' "$1" "$2" "$3" "$detail"
}

read_first() {
    local line=''
    if [ -r "$1" ]; then IFS= read -r line <"$1" || true; fi
    printf '%s' "$line"
}

# status_field PID FIELD: one field of /proc/PID/status, or empty.
status_field() {
    awk -v f="$2:" '$1 == f { print $2; exit }' "$PROC/$1/status" 2>/dev/null
}

# has_words "LIST" WORD...: true if every WORD is in the space-separated LIST.
has_words() {
    local list=" $1 " w
    shift
    for w in "$@"; do
        case $list in *" $w "*) ;; *) return 1 ;; esac
    done
}

printf '| Key | Check | Result | Detail |\n'
printf '| --- | --- | --- | --- |\n'

# 1. The memory, pids and cpu controllers exist at all (Raspberry Pi kernels
#    can turn memory off from the device tree; prepare-sd.sh adds
#    cgroup_enable=memory to cmdline.txt).
controllers=$(read_first "$CG/cgroup.controllers")
if [ -z "$controllers" ]; then
    row SPAWN_CONTROLLERS "cgroup v2 with memory, pids and cpu controllers" fail "no $CG/cgroup.controllers: not cgroup v2?"
elif has_words "$controllers" memory pids cpu; then
    row SPAWN_CONTROLLERS "cgroup v2 with memory, pids and cpu controllers" pass "$controllers"
else
    row SPAWN_CONTROLLERS "cgroup v2 with memory, pids and cpu controllers" fail "have: $controllers; memory off? check /proc/cmdline for cgroup_enable=memory"
fi

# 2. The spawner service runs.
state=$(systemctl is-active "$UNIT" 2>/dev/null || true)
if [ "$state" = active ]; then
    row SPAWN_ACTIVE "saw-driver-spawn.service is active" pass "active"
else
    row SPAWN_ACTIVE "saw-driver-spawn.service is active" fail "${state:-unknown}; journalctl -u $UNIT"
fi

pid=$(systemctl show -p MainPID --value "$UNIT" 2>/dev/null || true)
group=$(systemctl show -p ControlGroup --value "$UNIT" 2>/dev/null || true)

# 3. Delegation: the service's group hands memory, pids and cpu to its
#    children (Delegate= and DelegateSubgroup= in the unit).
if [ -z "$group" ]; then
    row SPAWN_DELEGATE "Service group delegates memory, pids and cpu" "not present" "the service has no control group (not running?)"
else
    sub=$(read_first "$CG$group/cgroup.subtree_control")
    if has_words "$sub" memory pids cpu; then
        row SPAWN_DELEGATE "Service group delegates memory, pids and cpu" pass "$group: $sub"
    else
        row SPAWN_DELEGATE "Service group delegates memory, pids and cpu" fail "$group subtree_control: ${sub:-empty}; journalctl -u $UNIT for 'cannot enable the cgroup controllers'"
    fi
fi

# 4. cgroup.kill (Linux 5.14 and later): killing a driver kills its whole group.
k_major=${KERNEL%%.*}
k_rest=${KERNEL#*.}
k_minor=${k_rest%%[!0-9]*}
if [ -n "$group" ] && [ -e "$CG$group/cgroup.kill" ]; then
    row SPAWN_CGROUP_KILL "cgroup.kill exists (kernel 5.14 or later)" pass "kernel $KERNEL"
elif [[ "$k_major" =~ ^[0-9]+$ ]] && [[ "$k_minor" =~ ^[0-9]+$ ]] \
    && { [ "$k_major" -lt 5 ] || { [ "$k_major" -eq 5 ] && [ "$k_minor" -lt 14 ]; }; }; then
    row SPAWN_CGROUP_KILL "cgroup.kill exists (kernel 5.14 or later)" fail "kernel $KERNEL is older than 5.14"
else
    row SPAWN_CGROUP_KILL "cgroup.kill exists (kernel 5.14 or later)" "not present" "no cgroup.kill under ${group:-the service group}; kernel $KERNEL"
fi

# 5. The spawner's capabilities: exactly the four, and no new privileges.
if [ -n "$pid" ] && [ "$pid" != 0 ] && [ -r "$PROC/$pid/status" ]; then
    bnd=$(status_field "$pid" CapBnd)
    eff=$(status_field "$pid" CapEff)
    nnp=$(status_field "$pid" NoNewPrivs)
    # CapEff too (#629): with the right bounding set but no setuid in the
    # effective set the launcher cannot drop to saw-driver (it exits 78).
    if [ "$bnd" = "$WANT_CAPS" ] && [ "$eff" = "$WANT_CAPS" ] && [ "$nnp" = 1 ]; then
        row SPAWN_CAPS "Spawner holds only chown, kill, setgid, setuid (bounding and effective); no new privileges" pass "CapBnd $bnd, CapEff $eff, NoNewPrivs $nnp"
    else
        row SPAWN_CAPS "Spawner holds only chown, kill, setgid, setuid (bounding and effective); no new privileges" fail "CapBnd ${bnd:-?}, CapEff ${eff:-?} (want $WANT_CAPS for both; capsh --decode=VALUE), NoNewPrivs ${nnp:-?}"
    fi
else
    row SPAWN_CAPS "Spawner holds only chown, kill, setgid, setuid (bounding and effective); no new privileges" "not present" "no main process to read (run with sudo, service active?)"
fi

# 6. The socket: root's 0711 folder, a 0600 socket owned by the daemon's user.
d=/run/saw-driver-spawn
if [ -d "$d" ] && [ -S "$d/spawn.sock" ]; then
    dperm=$(stat -c '%U %a' "$d")
    sperm=$(stat -c '%U %a' "$d/spawn.sock")
    if [ "$dperm" = "root 711" ] && [ "$sperm" = "sawbones 600" ]; then
        row SPAWN_SOCKET "Spawner socket: folder root 0711, socket sawbones 0600" pass "$dperm; $sperm"
    else
        row SPAWN_SOCKET "Spawner socket: folder root 0711, socket sawbones 0600" fail "folder $dperm; socket $sperm"
    fi
else
    row SPAWN_SOCKET "Spawner socket: folder root 0711, socket sawbones 0600" "not present" "no $d/spawn.sock"
fi

# 7. The driver user: exists, not root, its own group only.
if id saw-driver >/dev/null 2>&1; then
    uid=$(id -u saw-driver)
    groups=$(id -Gn saw-driver)
    if [ "$uid" != 0 ] && [ "$groups" = saw-driver ] && [ "$uid" != "$(id -u sawbones 2>/dev/null || echo none)" ]; then
        row SPAWN_USER "User saw-driver: not root, not sawbones, own group only" pass "uid $uid, groups $groups"
    else
        row SPAWN_USER "User saw-driver: not root, not sawbones, own group only" fail "uid $uid, groups $groups"
    fi
else
    row SPAWN_USER "User saw-driver: not root, not sawbones, own group only" fail "no saw-driver user (install-drivers.sh makes it)"
fi

# 8. prlimit64: the launcher sets RLIMIT_CORE to 0 before its seccomp filters,
#    and a refusal stops the driver. The unit denies ~@resources and others;
#    prlimit64 (and setrlimit) must not be in a denied set on this systemd.
#    The sets come from the installed unit's SystemCallFilter=~ line, so
#    they cannot drift from it. A positive control (@known must list
#    prlimit64, and every set must print something) stops an empty or failed
#    systemd-analyze from reading as a pass.
PR_ROW="prlimit64 is not in a set the unit denies"
sets=$(systemctl cat --no-pager "$UNIT" 2>/dev/null \
    | sed -n 's/^SystemCallFilter=~//p' | tr ' ' '\n' | grep '^@' | sort -u | tr '\n' ' ')
[ -n "$sets" ] || sets='@resources @mount @swap @reboot @raw-io @module @debug'
sdver=$(systemd-analyze --version 2>/dev/null | awk 'NR == 1 { print $2 }')
if ! command -v systemd-analyze >/dev/null 2>&1; then
    row SPAWN_PRLIMIT "$PR_ROW" "not present" "no systemd-analyze"
elif ! systemd-analyze syscall-filter --no-pager @known 2>/dev/null | grep -qw 'prlimit64'; then
    row SPAWN_PRLIMIT "$PR_ROW" fail "systemd $sdver: syscall-filter @known does not list prlimit64, so its sets cannot be trusted"
else
    denied=''
    unknown=''
    for set in $sets; do
        out=$(systemd-analyze syscall-filter --no-pager "$set" 2>/dev/null)
        if [ -z "$out" ]; then
            unknown="$unknown $set"
        elif printf '%s\n' "$out" | grep -qw 'prlimit64'; then
            denied="$denied $set"
        fi
    done
    if [ -n "$denied" ]; then
        row SPAWN_PRLIMIT "$PR_ROW" fail "systemd $sdver puts prlimit64 in:$denied; the launcher's RLIMIT_CORE call will be refused"
    elif [ -n "$unknown" ]; then
        row SPAWN_PRLIMIT "$PR_ROW" fail "systemd $sdver printed nothing for:$unknown"
    else
        row SPAWN_PRLIMIT "$PR_ROW" pass "systemd $sdver; checked $sets"
    fi
fi

# 8b. Every syscall the launcher needs before its own filters (#629): the
#    launcher and the drivers inherit the unit's SystemCallFilter, so each
#    must be in the allow list (its sets expanded on this systemd) and in no
#    deny entry. seccomp(2) is in @sandbox, which is in neither
#    @system-service nor @privileged: a unit without it refuses every driver
#    (launcher exit 74). Same positive control as 8.
SC_ROW="the launcher's syscalls (seccomp, setresuid, setresgid, setgroups, prlimit64) are allowed by the unit"
need='seccomp setresuid setresgid setgroups prlimit64'
filters=$(systemctl cat --no-pager "$UNIT" 2>/dev/null | sed -n 's/^SystemCallFilter=//p')
SEEN_SETS=' '
expand() { # expand TOKEN...: syscall names; sets, and the sets inside them, expanded by systemd-analyze
    local t inner
    for t in "$@"; do
        case $t in
            @*)
                case $SEEN_SETS in *" $t "*) continue ;; esac
                SEEN_SETS="$SEEN_SETS$t "
                inner=$(SYSTEMD_COLORS=0 systemd-analyze syscall-filter --no-pager "$t" 2>/dev/null \
                    | sed 's/\x1b\[[0-9;]*m//g' | sed -n '2,$s/^ *\([@a-z0-9_-]*\)$/\1/p')
                # shellcheck disable=SC2086 # one token per word
                expand $inner
                ;;
            *) printf '%s\n' "$t" ;;
        esac
    done
}
if ! command -v systemd-analyze >/dev/null 2>&1; then
    row SPAWN_SYSCALLS "$SC_ROW" "not present" "no systemd-analyze"
elif [ -z "$filters" ]; then
    row SPAWN_SYSCALLS "$SC_ROW" "not present" "no SystemCallFilter= read from the installed unit (run with sudo; is the unit installed?)"
elif ! { SEEN_SETS=' '; expand @known; } | grep -qx 'seccomp'; then
    row SPAWN_SYSCALLS "$SC_ROW" fail "systemd $sdver: syscall-filter @known does not list seccomp, so its sets cannot be trusted"
else
    allow_tokens=$(printf '%s\n' "$filters" | grep -v '^~' | tr ' ' '\n')
    deny_tokens=$(printf '%s\n' "$filters" | sed -n 's/^~//p' | tr ' ' '\n')
    SEEN_SETS=' '
    # shellcheck disable=SC2086 # one token per word is intended
    allow=$(expand $allow_tokens | sort -u)
    SEEN_SETS=' '
    # shellcheck disable=SC2086
    deny=$(expand $deny_tokens | sort -u)
    missing=''
    denied2=''
    for c in $need; do
        if [ -n "$allow" ] && ! printf '%s\n' "$allow" | grep -qx "$c"; then missing="$missing $c"; fi
        if printf '%s\n' "$deny" | grep -qx "$c"; then denied2="$denied2 $c"; fi
    done
    if [ -n "$missing$denied2" ]; then
        row SPAWN_SYSCALLS "$SC_ROW" fail "systemd $sdver: not allowed:${missing:- none}; denied:${denied2:- none} (add them to the unit's SystemCallFilter)"
    else
        row SPAWN_SYSCALLS "$SC_ROW" pass "systemd $sdver; all of: $need"
    fi
fi

# 9. The sandbox score, for a person to read.
score=$(systemd-analyze security --no-pager "$UNIT" 2>/dev/null | tail -n 1)
row SPAWN_SECURITY "systemd-analyze security saw-driver-spawn" "needs a human" "${score:-not available}"

# 10. A running driver: user saw-driver, no capabilities, no new privileges,
#     both seccomp filters on, in a child group of the spawner's.
dpids=$(pgrep -u saw-driver 2>/dev/null || true)
if [ -z "$dpids" ]; then
    row DRIVER_RUNNING "A driver runs as saw-driver, CapEff 0, NoNewPrivs 1, Seccomp 2" "not present" "no process of saw-driver: put the meter's driver_* lines in saw.toml and restart sawd"
else
    bad=''
    seen=''
    for p in $dpids; do
        eff=$(status_field "$p" CapEff)
        prm=$(status_field "$p" CapPrm)
        nnp=$(status_field "$p" NoNewPrivs)
        sec=$(status_field "$p" Seccomp)
        grp=$(status_field "$p" Groups)
        cg=$(awk -F: '$1 == "0" { print $3; exit }' "$PROC/$p/cgroup" 2>/dev/null)
        seen="$seen $p:${cg##*/}"
        if [ "$eff" != 0000000000000000 ] || [ "$prm" != 0000000000000000 ] || [ "$nnp" != 1 ] \
            || [ "$sec" != 2 ] || [ -n "$grp" ] || [ -z "$group" ] || [ "${cg#"$group"/}" = "$cg" ]; then
            bad="$bad $p(CapEff ${eff:-?} CapPrm ${prm:-?} NoNewPrivs ${nnp:-?} Seccomp ${sec:-?} Groups '${grp}' cgroup ${cg:-?})"
        fi
    done
    if [ -z "$bad" ]; then
        row DRIVER_RUNNING "A driver runs as saw-driver, CapEff 0, NoNewPrivs 1, Seccomp 2" pass "pid:group$seen"
    else
        row DRIVER_RUNNING "A driver runs as saw-driver, CapEff 0, NoNewPrivs 1, Seccomp 2" fail "$bad"
    fi
fi

# 11. Whole-group kill: a person stops sawd and checks no driver is left.
row DRIVER_KILLED "Stopping sawd leaves no saw-driver process" "needs a human" "sudo systemctl stop sawd; sleep 2; pgrep -u saw-driver (prints nothing); sudo systemctl start sawd"

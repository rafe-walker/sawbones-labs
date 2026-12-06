//! What the launcher does as root when the spawner asks it to switch users
//! (#534, step 2a): wait for its cgroup, then drop to the driver user and
//! check that the drop happened. Pure parsers are here so they can be tested
//! without root.

/// The ids of a process, as `/proc/<pid>/status` lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Creds {
    /// Real, effective, saved and filesystem user ids.
    pub uids: [u32; 4],
    /// Real, effective, saved and filesystem group ids.
    pub gids: [u32; 4],
    /// Supplementary groups.
    pub groups: Vec<u32>,
    /// Effective capability set, as the hex text the kernel prints.
    pub cap_eff: String,
    /// Permitted capability set.
    pub cap_prm: String,
    /// Inheritable capability set.
    pub cap_inh: String,
    /// Ambient capability set.
    pub cap_amb: String,
    /// `NoNewPrivs:` value (1 once `no_new_privs` is set).
    pub no_new_privs: String,
}

fn four(text: &str) -> Option<[u32; 4]> {
    let v: Vec<u32> = text
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    v.try_into().ok()
}

/// Reads the ids and capability sets out of `/proc/<pid>/status` text.
pub fn parse_creds(status: &str) -> Option<Creds> {
    let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name));
    Some(Creds {
        uids: four(field("Uid:")?)?,
        gids: four(field("Gid:")?)?,
        groups: field("Groups:")?
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?,
        cap_eff: field("CapEff:")?.trim().to_owned(),
        cap_prm: field("CapPrm:")?.trim().to_owned(),
        cap_inh: field("CapInh:")?.trim().to_owned(),
        cap_amb: field("CapAmb:")?.trim().to_owned(),
        no_new_privs: field("NoNewPrivs:")?.trim().to_owned(),
    })
}

/// Whether `creds` is exactly the driver user: every id equal to `uid` and
/// `gid`, no supplementary groups, no capabilities (effective, permitted,
/// inheritable or ambient), and `no_new_privs` set. Checked from the status,
/// not assumed from kernel rules (#634).
pub fn is_driver_user(creds: &Creds, uid: u32, gid: u32) -> bool {
    let zero = |s: &str| !s.is_empty() && s.bytes().all(|b| b == b'0');
    creds.uids.iter().all(|u| *u == uid)
        && creds.gids.iter().all(|g| *g == gid)
        && creds.groups.is_empty()
        && zero(&creds.cap_eff)
        && zero(&creds.cap_prm)
        && zero(&creds.cap_inh)
        && zero(&creds.cap_amb)
        && creds.no_new_privs == "1"
}

/// Whether a `/proc/self/cgroup` text (cgroup v2: `0::/path`) says the
/// process is in the group whose last path component is `leaf`.
pub fn in_cgroup(text: &str, leaf: &str) -> bool {
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .is_some_and(|path| path.trim_end().rsplit('/').next() == Some(leaf))
}

/// Waits (up to two seconds) until this process is in the cgroup `leaf`.
#[cfg(target_os = "linux")]
pub fn wait_for_cgroup(leaf: &str) -> bool {
    for _ in 0..200 {
        if std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|t| in_cgroup(&t, leaf)) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// Why [`drop_to`] failed, one variant per step, so the launcher can pick
/// its exit code without reading text (#634).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropError {
    /// Clearing the ambient or inheritable capability set failed (#652).
    ClearCaps(String),
    /// `setgroups` failed.
    Setgroups(String),
    /// `setgid` failed.
    Setgid(String),
    /// `setuid` failed.
    Setuid(String),
    /// The calls worked but the process is not exactly the driver user (or
    /// its status could not be read).
    NotDriverUser(String),
}

impl DropError {
    /// The launcher's exit code: 79 clearing capabilities, 76 setgroups, 77
    /// setgid, 78 setuid, 73 the check after.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::ClearCaps(_) => 79,
            Self::Setgroups(_) => 76,
            Self::Setgid(_) => 77,
            Self::Setuid(_) => 78,
            Self::NotDriverUser(_) => 73,
        }
    }
}

impl std::fmt::Display for DropError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClearCaps(e) => write!(f, "clearing capabilities: {e}"),
            Self::Setgroups(e) => write!(f, "setgroups: {e}"),
            Self::Setgid(e) => write!(f, "setgid: {e}"),
            Self::Setuid(e) => write!(f, "setuid: {e}"),
            Self::NotDriverUser(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DropError {}

/// Empties the ambient and inheritable capability sets of this thread,
/// keeping permitted and effective (the drop still needs `CAP_SETUID` and
/// `CAP_SETGID`; `setresuid` clears them).
#[cfg(target_os = "linux")]
fn clear_inherited_caps() -> rustix::io::Result<()> {
    use rustix::thread::{
        capabilities, clear_ambient_capability_set, set_capabilities, CapabilitySet,
    };
    clear_ambient_capability_set()?;
    let mut sets = capabilities(None)?;
    sets.inheritable = CapabilitySet::empty();
    set_capabilities(None, sets)
}

/// Drops to `uid` and `gid` with no supplementary groups, then reads
/// `/proc/self/status` to confirm. The launcher is single threaded, so the
/// per-thread calls cover the whole process.
///
/// # Errors
///
/// A failed call, or a status that is not exactly the driver user.
#[cfg(target_os = "linux")]
pub fn drop_to(uid: u32, gid: u32) -> Result<(), DropError> {
    use rustix::thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid};
    let (u, g) = (
        rustix::process::Uid::from_raw(uid),
        rustix::process::Gid::from_raw(gid),
    );
    // The spawner runs with ambient capabilities (systemd puts them in the
    // inheritable set too). setresuid to a non-root user clears permitted,
    // effective and ambient, but the kernel keeps the inheritable set, so
    // clear ambient and inheritable here, while still root (#652).
    clear_inherited_caps().map_err(|e| DropError::ClearCaps(e.to_string()))?;
    // Groups first, then the group, then the user: after the user changes,
    // the process may no longer change the others.
    set_thread_groups(&[]).map_err(|e| DropError::Setgroups(e.to_string()))?;
    set_thread_res_gid(g, g, g).map_err(|e| DropError::Setgid(e.to_string()))?;
    set_thread_res_uid(u, u, u).map_err(|e| DropError::Setuid(e.to_string()))?;
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| DropError::NotDriverUser(e.to_string()))?;
    match parse_creds(&status) {
        Some(c) if is_driver_user(&c, uid, gid) => Ok(()),
        _ => Err(DropError::NotDriverUser(
            "the process is not exactly the driver user after the drop".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\tx\nUid:\t990\t990\t990\t990\nGid:\t989\t989\t989\t989\nGroups:\t\nCapInh:\t0000000000000000\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\nCapBnd:\t000001ffffffffff\nCapAmb:\t0000000000000000\nNoNewPrivs:\t1\n";

    #[test]
    fn the_driver_user_is_recognised_and_nothing_less() {
        let c = parse_creds(STATUS).unwrap();
        assert!(is_driver_user(&c, 990, 989));
        assert!(!is_driver_user(&c, 991, 989));
        assert!(!is_driver_user(&c, 990, 988));
        for (from, to) in [
            ("Uid:\t990\t990\t990\t990", "Uid:\t990\t0\t990\t990"),
            ("Uid:\t990\t990\t990\t990", "Uid:\t990\t990\t0\t990"),
            ("Gid:\t989\t989\t989\t989", "Gid:\t989\t989\t989\t0"),
            ("Groups:\t", "Groups:\t0 "),
            ("CapEff:\t0000000000000000", "CapEff:\t0000000000000040"),
            ("CapPrm:\t0000000000000000", "CapPrm:\t000001ffffffffff"),
            ("CapInh:\t0000000000000000", "CapInh:\t0000000000000001"),
            ("CapAmb:\t0000000000000000", "CapAmb:\t0000000000000001"),
            ("CapAmb:\t0000000000000000", "CapAmb:\t"),
            ("NoNewPrivs:\t1", "NoNewPrivs:\t0"),
        ] {
            let c = parse_creds(&STATUS.replace(from, to)).unwrap();
            assert!(!is_driver_user(&c, 990, 989), "{to}");
        }
        // A status with no CapAmb, CapInh or NoNewPrivs line is not read.
        for gone in ["CapInh:", "CapAmb:", "NoNewPrivs:"] {
            let cut: String = STATUS
                .lines()
                .filter(|l| !l.starts_with(gone))
                .map(|l| format!("{l}\n"))
                .collect();
            assert!(parse_creds(&cut).is_none(), "{gone}");
        }
        assert!(parse_creds("Uid:\t1\n").is_none());
        assert!(parse_creds(&STATUS.replace("Groups:\t", "Groups:\tx")).is_none());
    }

    /// #652: lowering the ambient and inheritable sets needs no privilege,
    /// so this runs as the runner user. After it both sets read as zero in
    /// the process status, the same text the check after the drop reads.
    /// (The real case, a spawner with ambient capabilities under systemd, is
    /// the install-to-working job.)
    #[cfg(target_os = "linux")]
    #[test]
    fn regression_652_inherited_capabilities_are_cleared_before_the_drop() {
        std::thread::spawn(|| {
            clear_inherited_caps().expect("clearing needs no privilege");
            let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
            let c = parse_creds(&status).unwrap();
            assert!(c.cap_inh.bytes().all(|b| b == b'0'), "{}", c.cap_inh);
            assert!(c.cap_amb.bytes().all(|b| b == b'0'), "{}", c.cap_amb);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn drop_errors_map_to_their_exit_codes_and_say_the_step() {
        let e = |v: DropError| (v.exit_code(), v.to_string());
        assert_eq!(
            e(DropError::Setgroups("EPERM".into())),
            (76, "setgroups: EPERM".into())
        );
        assert_eq!(
            e(DropError::Setgid("EPERM".into())),
            (77, "setgid: EPERM".into())
        );
        assert_eq!(
            e(DropError::Setuid("EPERM".into())),
            (78, "setuid: EPERM".into())
        );
        assert_eq!(e(DropError::NotDriverUser("no".into())), (73, "no".into()));
        assert_eq!(
            e(DropError::ClearCaps("EPERM".into())),
            (79, "clearing capabilities: EPERM".into())
        );
    }

    #[test]
    fn the_cgroup_leaf_is_read_from_the_last_component() {
        assert!(in_cgroup(
            "0::/system.slice/s.service/driver-1-0\n",
            "driver-1-0"
        ));
        assert!(!in_cgroup(
            "0::/system.slice/s.service/driver-1-0\n",
            "driver-1"
        ));
        assert!(!in_cgroup(
            "0::/system.slice/s.service/spawner\n",
            "driver-1-0"
        ));
        assert!(
            !in_cgroup("1:name=x:/driver-1-0\n", "driver-1-0"),
            "v1 lines do not count"
        );
        assert!(!in_cgroup("", "driver-1-0"));
    }
}

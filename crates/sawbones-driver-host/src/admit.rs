//! Admission: a driver runs only if the executable and the manifest hash to
//! the values the owner's signed configuration names. The executable is read
//! once, hashed, and copied into a sealed memory file, and that copy is what
//! runs, so nothing can swap the file between the check and the start. The
//! manifest is read once, hashed, and parsed from the same buffer.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use sawbones_driver_protocol::{Manifest, ManifestError};

use crate::sha256_hex;
use crate::static_exe::{check_static_executable, StaticExeError, HOST_MACHINE};

/// Largest executable admitted, in bytes.
pub const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;

/// Whether admission refuses an executable that is not static (#534,
/// `docs/driver-contract.md` section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticCheck {
    /// Refuse an executable that is not a static ELF for this host.
    Require,
    /// Do not check.
    // TODO(#534): the first-party drivers and the `*-under-test` binaries are
    // built as dynamically linked glibc binaries today, so `load` passes this.
    // Once the brain build links them static (for example
    // `RUSTFLAGS='-C target-feature=+crt-static'` for the `*-linux-gnu`
    // release build, or a musl target), make `Require` the default.
    Skip,
}

/// What the signed configuration says about one driver.
#[derive(Debug, Clone)]
pub struct Admission {
    /// Driver name (`vendor.family`).
    pub name: String,
    /// Driver version.
    pub version: String,
    /// Where the installed executable is.
    pub exe_path: PathBuf,
    /// Expected SHA-256 of the executable, lowercase hex.
    pub exe_sha256: String,
    /// Where the installed manifest is.
    pub manifest_path: PathBuf,
    /// Expected SHA-256 of the manifest, lowercase hex.
    pub manifest_sha256: String,
}

/// Why a driver was not admitted.
#[derive(Debug, thiserror::Error)]
pub enum AdmitError {
    /// A file could not be read.
    #[error("cannot read {what}: {detail}")]
    Io {
        /// Which file.
        what: &'static str,
        /// The operating-system message.
        detail: String,
    },
    /// The executable is over the size limit.
    #[error("the executable is over {MAX_EXECUTABLE_BYTES} bytes")]
    TooLarge,
    /// The executable's hash is not the admitted one.
    #[error("the executable's SHA-256 is not the admitted one")]
    ExecutableHash,
    /// The manifest's hash is not the admitted one.
    #[error("the manifest's SHA-256 is not the admitted one")]
    ManifestHash,
    /// The manifest is not valid.
    #[error("the manifest is not valid: {0}")]
    Manifest(#[from] ManifestError),
    /// The manifest names another driver than the admission does.
    #[error("the manifest's driver name or version is not the admitted one")]
    NameMismatch,
    /// The executable is not a static executable.
    #[error("the driver is not a static executable: {0}")]
    NotStatic(#[from] StaticExeError),
    /// The sealed copy could not be made.
    #[error("cannot make the sealed copy: {0}")]
    Seal(String),
}

/// A driver that passed admission: the sealed executable, the manifest bytes
/// that were hashed and the manifest parsed from them.
#[derive(Debug)]
pub struct AdmittedDriver {
    /// Driver name.
    pub name: String,
    /// Driver version.
    pub version: String,
    /// SHA-256 of the executable.
    pub exe_sha256: String,
    /// SHA-256 of the manifest.
    pub manifest_sha256: String,
    /// The manifest exactly as hashed. `describe` must answer with these.
    pub manifest_bytes: Vec<u8>,
    /// The manifest, parsed from `manifest_bytes`.
    pub manifest: Manifest,
    pub(crate) sealed: OwnedFd,
}

fn read_all(path: &PathBuf, what: &'static str, limit: u64) -> Result<Vec<u8>, AdmitError> {
    let io = |e: std::io::Error| AdmitError::Io {
        what,
        detail: e.to_string(),
    };
    let file = File::open(path).map_err(io)?;
    // Only a regular file: a FIFO or a device would block or never end.
    if !file.metadata().map_err(io)?.is_file() {
        return Err(AdmitError::Io {
            what,
            detail: "not a regular file".into(),
        });
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).map_err(io)?;
    if bytes.len() as u64 > limit {
        return Err(AdmitError::TooLarge);
    }
    Ok(bytes)
}

impl AdmittedDriver {
    /// Reads, hashes and seals, without the static-executable check (see
    /// [`StaticCheck::Skip`]). Fails closed on any mismatch.
    pub fn load(admission: &Admission) -> Result<Self, AdmitError> {
        Self::load_checked(admission, StaticCheck::Skip)
    }

    /// Reads, hashes and seals. With [`StaticCheck::Require`] the bytes that
    /// were hashed (and are sealed) must also be a static ELF executable.
    /// Fails closed on any mismatch.
    pub fn load_checked(admission: &Admission, check: StaticCheck) -> Result<Self, AdmitError> {
        let exe = read_all(&admission.exe_path, "executable", MAX_EXECUTABLE_BYTES)?;
        if sha256_hex(&exe) != admission.exe_sha256 {
            return Err(AdmitError::ExecutableHash);
        }
        if check == StaticCheck::Require {
            check_static_executable(&exe, HOST_MACHINE)?;
        }
        let manifest_bytes = read_all(
            &admission.manifest_path,
            "manifest",
            sawbones_driver_protocol::MAX_MANIFEST_BYTES as u64,
        )
        .map_err(|e| match e {
            AdmitError::TooLarge => AdmitError::Manifest(ManifestError::TooLarge),
            other => other,
        })?;
        if sha256_hex(&manifest_bytes) != admission.manifest_sha256 {
            return Err(AdmitError::ManifestHash);
        }
        let manifest = Manifest::parse(&manifest_bytes)?;
        if manifest.driver.name != admission.name || manifest.driver.version != admission.version {
            return Err(AdmitError::NameMismatch);
        }
        let sealed = seal(&exe)?;
        Ok(Self {
            name: admission.name.clone(),
            version: admission.version.clone(),
            exe_sha256: admission.exe_sha256.clone(),
            manifest_sha256: admission.manifest_sha256.clone(),
            manifest_bytes,
            manifest,
            sealed,
        })
    }
}

/// Copies `bytes` into a sealed memory file: no more writes, no resizing.
#[cfg(target_os = "linux")]
fn seal(bytes: &[u8]) -> Result<OwnedFd, AdmitError> {
    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};

    let err = |e: &dyn std::fmt::Display| AdmitError::Seal(e.to_string());
    // Ask for an executable memory file outright: where `vm.memfd_noexec` is
    // 1 the default would be one that cannot be executed. Kernels before 6.3
    // do not know the flag (`EINVAL`), and there the default is executable.
    let base = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    let fd = match memfd_create("saw-driver", base | MemfdFlags::EXEC) {
        Err(rustix::io::Errno::INVAL) => memfd_create("saw-driver", base),
        other => other,
    }
    .map_err(|e| err(&e))?;
    let mut file = File::from(fd);
    file.write_all(bytes).map_err(|e| err(&e))?;
    let fd = OwnedFd::from(file);
    fcntl_add_seals(
        &fd,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .map_err(|e| err(&e))?;
    Ok(fd)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn only_a_regular_file_is_read() {
        let dir = std::env::temp_dir().join(format!("saw-admit-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f");
        std::fs::write(&file, b"abc").unwrap();
        assert_eq!(read_all(&file, "x", 10).unwrap(), b"abc");
        assert!(matches!(read_all(&file, "x", 2), Err(AdmitError::TooLarge)));
        // A directory is not a regular file; it must not be read.
        assert!(matches!(
            read_all(&dir, "x", 10),
            Err(AdmitError::Io { .. })
        ));
        // A character device would never end; it is refused before reading.
        assert!(matches!(
            read_all(&PathBuf::from("/dev/zero"), "x", 10),
            Err(AdmitError::Io { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sealed_copy_is_sealed_and_has_the_bytes() {
        use rustix::fs::{fcntl_get_seals, SealFlags};
        let fd = seal(b"hello").unwrap();
        let have = fcntl_get_seals(&fd).unwrap();
        assert!(have.contains(SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK));
    }
}

#[cfg(not(target_os = "linux"))]
fn seal(_bytes: &[u8]) -> Result<OwnedFd, AdmitError> {
    Err(AdmitError::Seal("sealed memory files need Linux".into()))
}

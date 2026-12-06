//! The static-executable check (#534, `docs/driver-contract.md` section 5).
//!
//! A dynamically linked driver would load an interpreter (`ld.so`) and shared
//! libraries from the filesystem at exec time, and none of those bytes are
//! covered by the SHA-256 the signed configuration names. So admission can
//! refuse an executable that is not static. This is a small, dependency-free
//! reader of the ELF header and program headers, run on the exact bytes that
//! were hashed. Everything is bounds-checked; any doubt is a refusal.
//!
//! Allowed: an `ET_EXEC` or `ET_DYN` file for the host's machine, with no
//! `PT_INTERP` segment and no `DT_NEEDED` entry in its `PT_DYNAMIC` segment
//! (a static-pie has a `PT_DYNAMIC` segment and no `DT_NEEDED`).

/// `e_machine` of the machine this build runs on; 0 (`EM_NONE`, never admitted)
/// where the host is not one the project builds for.
#[cfg(target_arch = "x86_64")]
pub const HOST_MACHINE: u16 = 62;
/// `e_machine` of the machine this build runs on.
#[cfg(target_arch = "aarch64")]
pub const HOST_MACHINE: u16 = 183;
/// `e_machine` of the machine this build runs on.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub const HOST_MACHINE: u16 = 0;

/// Why an executable is not a static one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StaticExeError {
    /// Not an ELF file.
    #[error("it is not an ELF file")]
    NotElf,
    /// A header or table runs past the end of the file, or is malformed.
    #[error("its ELF headers are truncated or malformed")]
    Malformed,
    /// Neither 32-bit nor 64-bit ELF.
    #[error("its ELF class is not 32-bit or 64-bit")]
    BadClass,
    /// Neither little nor big endian.
    #[error("its ELF byte order is not little or big endian")]
    BadEndian,
    /// Not an executable or position-independent executable.
    #[error("its ELF type {0} is not an executable")]
    BadType(u16),
    /// Built for another machine.
    #[error("it is built for machine {found}, not this host's {expected}")]
    WrongMachine {
        /// `e_machine` of the file.
        found: u16,
        /// `e_machine` of the host.
        expected: u16,
    },
    /// Has a `PT_INTERP` program header.
    #[error("it has an interpreter")]
    HasInterpreter,
    /// Its dynamic section lists shared libraries.
    #[error("it needs shared libraries")]
    NeedsLibraries,
}

const PT_INTERP: u32 = 3;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;

struct Reader<'a> {
    b: &'a [u8],
    big: bool,
}

impl Reader<'_> {
    fn bytes<const N: usize>(&self, at: u64) -> Result<[u8; N], StaticExeError> {
        let at = usize::try_from(at).map_err(|_| StaticExeError::Malformed)?;
        let end = at.checked_add(N).ok_or(StaticExeError::Malformed)?;
        self.b
            .get(at..end)
            .and_then(|s| s.try_into().ok())
            .ok_or(StaticExeError::Malformed)
    }
    fn u16(&self, at: u64) -> Result<u16, StaticExeError> {
        let a = self.bytes::<2>(at)?;
        Ok(if self.big {
            u16::from_be_bytes(a)
        } else {
            u16::from_le_bytes(a)
        })
    }
    fn u32(&self, at: u64) -> Result<u32, StaticExeError> {
        let a = self.bytes::<4>(at)?;
        Ok(if self.big {
            u32::from_be_bytes(a)
        } else {
            u32::from_le_bytes(a)
        })
    }
    fn u64(&self, at: u64) -> Result<u64, StaticExeError> {
        let a = self.bytes::<8>(at)?;
        Ok(if self.big {
            u64::from_be_bytes(a)
        } else {
            u64::from_le_bytes(a)
        })
    }
}

/// Checks that `bytes` is a static executable for machine `expected_machine`.
///
/// # Errors
///
/// [`StaticExeError`] for the first reason found.
pub fn check_static_executable(bytes: &[u8], expected_machine: u16) -> Result<(), StaticExeError> {
    if bytes.get(..4) != Some(b"\x7fELF".as_slice()) {
        return Err(StaticExeError::NotElf);
    }
    let wide = match bytes.get(4) {
        Some(1) => false,
        Some(2) => true,
        Some(_) => return Err(StaticExeError::BadClass),
        None => return Err(StaticExeError::Malformed),
    };
    let big = match bytes.get(5) {
        Some(1) => false,
        Some(2) => true,
        Some(_) => return Err(StaticExeError::BadEndian),
        None => return Err(StaticExeError::Malformed),
    };
    // Both machines a driver can be admitted for are 64-bit little-endian;
    // a header that says otherwise would be read here in a layout the
    // kernel does not use, so it is refused before any field is read.
    if matches!(expected_machine, 62 | 183) && (!wide || big) {
        return Err(StaticExeError::BadClass);
    }
    let r = Reader { b: bytes, big };
    let e_type = r.u16(16)?;
    if e_type != 2 && e_type != 3 {
        return Err(StaticExeError::BadType(e_type));
    }
    let machine = r.u16(18)?;
    if machine != expected_machine {
        return Err(StaticExeError::WrongMachine {
            found: machine,
            expected: expected_machine,
        });
    }
    let (phoff, phentsize, phnum, min_ent) = if wide {
        (r.u64(32)?, r.u16(54)?, r.u16(56)?, 56u64)
    } else {
        (u64::from(r.u32(28)?), r.u16(42)?, r.u16(44)?, 32u64)
    };
    // 0xffff means "see section 0", and no program header table is not a
    // program the kernel can run: both are refused.
    if phnum == 0 || phnum == 0xffff || u64::from(phentsize) < min_ent {
        return Err(StaticExeError::Malformed);
    }
    let table = u64::from(phentsize) * u64::from(phnum);
    let table_end = phoff.checked_add(table).ok_or(StaticExeError::Malformed)?;
    if table_end > bytes.len() as u64 {
        return Err(StaticExeError::Malformed);
    }
    let mut dynamics: Vec<(u64, u64)> = Vec::new();
    for i in 0..u64::from(phnum) {
        let ph = phoff + i * u64::from(phentsize);
        let p_type = r.u32(ph)?;
        if p_type == PT_INTERP {
            return Err(StaticExeError::HasInterpreter);
        }
        if p_type == PT_DYNAMIC {
            let (off, size) = if wide {
                (r.u64(ph + 8)?, r.u64(ph + 32)?)
            } else {
                (u64::from(r.u32(ph + 4)?), u64::from(r.u32(ph + 16)?))
            };
            dynamics.push((off, size));
        }
    }
    let entry: u64 = if wide { 16 } else { 8 };
    for (off, size) in dynamics {
        let end = off.checked_add(size).ok_or(StaticExeError::Malformed)?;
        if end > bytes.len() as u64 {
            return Err(StaticExeError::Malformed);
        }
        let mut at = off;
        while at + entry <= end {
            let tag = if wide {
                r.u64(at)?
            } else {
                u64::from(r.u32(at)?)
            };
            if tag == DT_NULL {
                break;
            }
            if tag == DT_NEEDED {
                return Err(StaticExeError::NeedsLibraries);
            }
            at += entry;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const X86: u16 = 62;

    /// A minimal 64-bit little-endian ELF: header, then one program header
    /// per `(p_type, offset, filesz)`, then `tail`.
    fn elf64(e_type: u16, machine: u16, phs: &[(u32, u64, u64)], tail: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[6] = 1;
        b[16..18].copy_from_slice(&e_type.to_le_bytes());
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&(phs.len() as u16).to_le_bytes());
        for (t, off, sz) in phs {
            let mut p = [0u8; 56];
            p[..4].copy_from_slice(&t.to_le_bytes());
            p[8..16].copy_from_slice(&off.to_le_bytes());
            p[32..40].copy_from_slice(&sz.to_le_bytes());
            b.extend_from_slice(&p);
        }
        b.extend_from_slice(tail);
        b
    }

    fn dyn_entries(entries: &[(u64, u64)]) -> Vec<u8> {
        let mut v = Vec::new();
        for (t, x) in entries {
            v.extend_from_slice(&t.to_le_bytes());
            v.extend_from_slice(&x.to_le_bytes());
        }
        v
    }

    #[test]
    fn regression_534_static_driver_exec_is_ok() {
        let b = elf64(2, X86, &[(1, 0, 0)], &[]);
        assert_eq!(check_static_executable(&b, X86), Ok(()));
    }

    #[test]
    fn regression_534_static_driver_static_pie_is_ok() {
        // PT_DYNAMIC with relocation tags only, no DT_NEEDED.
        let d = dyn_entries(&[(7, 0), (8, 0), (0, 0)]);
        let b = elf64(3, X86, &[(2, 120, d.len() as u64)], &d);
        assert_eq!(check_static_executable(&b, X86), Ok(()));
    }

    #[test]
    fn regression_534_static_driver_interpreter_refused() {
        let b = elf64(3, X86, &[(3, 0, 0), (1, 0, 0)], &[]);
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::HasInterpreter)
        );
    }

    #[test]
    fn regression_534_static_driver_needed_library_refused() {
        let d = dyn_entries(&[(7, 0), (1, 1), (0, 0)]);
        let b = elf64(3, X86, &[(2, 120, d.len() as u64)], &d);
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::NeedsLibraries)
        );
    }

    #[test]
    fn regression_534_static_driver_truncated_refused() {
        let b = elf64(2, X86, &[(1, 0, 0)], &[]);
        for n in [5, 17, 40, 63, 64, 100] {
            assert!(check_static_executable(&b[..n], X86).is_err(), "len {n}");
        }
        assert_eq!(
            check_static_executable(&[], X86),
            Err(StaticExeError::NotElf)
        );
        // A dynamic segment that runs past the end of the file.
        let b = elf64(3, X86, &[(2, 120, 4096)], &[0; 16]);
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::Malformed)
        );
    }

    #[test]
    fn regression_534_static_driver_bad_magic_refused() {
        let mut b = elf64(2, X86, &[(1, 0, 0)], &[]);
        b[1] = b'X';
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::NotElf)
        );
        assert_eq!(
            check_static_executable(b"#!/bin/sh\necho hi\n", X86),
            Err(StaticExeError::NotElf)
        );
        // A relocatable object is not an executable.
        let b = elf64(1, X86, &[(1, 0, 0)], &[]);
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::BadType(1))
        );
    }

    #[test]
    fn regression_534_static_driver_wrong_machine_refused() {
        let b = elf64(2, 40, &[(1, 0, 0)], &[]);
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::WrongMachine {
                found: 40,
                expected: X86
            })
        );
        // An unsupported host (machine 0) admits nothing.
        let b = elf64(2, 0, &[(1, 0, 0)], &[]);
        assert!(check_static_executable(&b, 183).is_err());
    }

    #[test]
    fn regression_534_static_driver_program_header_table_out_of_bounds_refused() {
        let mut b = elf64(2, X86, &[(1, 0, 0)], &[]);
        // Table offset past the end.
        b[32..40].copy_from_slice(&0xffff_ffff_ffff_fff0u64.to_le_bytes());
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::Malformed)
        );
        // More entries than the file holds.
        let mut b = elf64(2, X86, &[(1, 0, 0)], &[]);
        b[56..58].copy_from_slice(&40u16.to_le_bytes());
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::Malformed)
        );
        // An entry size too small to hold a header.
        let mut b = elf64(2, X86, &[(1, 0, 0)], &[]);
        b[54..56].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(
            check_static_executable(&b, X86),
            Err(StaticExeError::Malformed)
        );
    }

    #[test]
    fn regression_534_static_driver_a_32_bit_header_for_a_64_bit_host_is_refused() {
        for (class, endian) in [(1u8, 1u8), (2, 2), (1, 2)] {
            let mut b = vec![0u8; 64];
            b[..4].copy_from_slice(b"\x7fELF");
            b[4] = class;
            b[5] = endian;
            b[16..18].copy_from_slice(&2u16.to_le_bytes());
            b[18..20].copy_from_slice(&62u16.to_le_bytes());
            assert_eq!(
                check_static_executable(&b, 62),
                Err(StaticExeError::BadClass),
                "class {class} endian {endian}"
            );
        }
    }

    #[test]
    fn regression_534_static_driver_big_endian_32_bit() {
        // 32-bit big-endian, PT_DYNAMIC holding a DT_NEEDED.
        let mut b = vec![0u8; 52];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 1;
        b[5] = 2;
        b[16..18].copy_from_slice(&2u16.to_be_bytes());
        b[18..20].copy_from_slice(&8u16.to_be_bytes());
        b[28..32].copy_from_slice(&52u32.to_be_bytes());
        b[42..44].copy_from_slice(&32u16.to_be_bytes());
        b[44..46].copy_from_slice(&1u16.to_be_bytes());
        let mut p = [0u8; 32];
        p[..4].copy_from_slice(&2u32.to_be_bytes());
        p[4..8].copy_from_slice(&84u32.to_be_bytes());
        p[16..20].copy_from_slice(&16u32.to_be_bytes());
        b.extend_from_slice(&p);
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            check_static_executable(&b, 8),
            Err(StaticExeError::NeedsLibraries)
        );
    }
}

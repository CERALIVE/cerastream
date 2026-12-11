//! A filter for the single stock video4linux2 plugin load, not for scanning.

use std::io;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(super) fn install() -> io::Result<()> {
    use libc::{sock_filter, sock_fprog};
    use std::mem::offset_of;

    const LD_WORD: u16 = 0x20;
    const JEQ: u16 = 0x15;
    const AND: u16 = 0x54;
    const RET: u16 = 0x06;
    const ERRNO: u32 = 0x0005_0000;
    const ALLOW: u32 = 0x7fff_0000;
    const NR: u32 = offset_of!(libc::seccomp_data, nr) as u32;
    const ARCH: u32 = offset_of!(libc::seccomp_data, arch) as u32;
    const ARGS: u32 = offset_of!(libc::seccomp_data, args) as u32;
    #[cfg(target_arch = "x86_64")]
    const NATIVE: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const NATIVE: u32 = 0xc000_00b7;

    const fn op(code: u16, k: u32) -> sock_filter {
        sock_filter {
            code,
            jt: 0,
            jf: 0,
            k,
        }
    }
    const fn branch(value: u32, no: u8) -> sock_filter {
        sock_filter {
            code: JEQ,
            jt: 0,
            jf: no,
            k: value,
        }
    }
    // No new thread, subprocess or GLib pool can inherit this filter. For the
    // two open ABIs match the access mode, not libc's incidental flag bits.
    let mut filter = [
        op(LD_WORD, ARCH),
        sock_filter {
            code: JEQ,
            jt: 1,
            jf: 0,
            k: NATIVE,
        },
        op(RET, ERRNO | libc::EPERM as u32),
        op(LD_WORD, NR),
        branch(libc::SYS_clone as u32, 1),
        op(RET, ERRNO | libc::EPERM as u32),
        branch(libc::SYS_clone3 as u32, 1),
        op(RET, ERRNO | libc::EPERM as u32),
        #[cfg(target_arch = "x86_64")]
        branch(libc::SYS_fork as u32, 1),
        #[cfg(target_arch = "x86_64")]
        op(RET, ERRNO | libc::EPERM as u32),
        #[cfg(target_arch = "x86_64")]
        branch(libc::SYS_vfork as u32, 1),
        #[cfg(target_arch = "x86_64")]
        op(RET, ERRNO | libc::EPERM as u32),
        branch(libc::SYS_openat2 as u32, 1),
        op(RET, ERRNO | libc::ENOSYS as u32),
        branch(libc::SYS_openat as u32, 4),
        op(LD_WORD, ARGS + 16),
        op(AND, libc::O_ACCMODE as u32),
        branch(libc::O_RDWR as u32, 1),
        op(RET, ERRNO | libc::EACCES as u32),
        #[cfg(target_arch = "x86_64")]
        op(LD_WORD, NR),
        #[cfg(target_arch = "x86_64")]
        branch(libc::SYS_open as u32, 4),
        #[cfg(target_arch = "x86_64")]
        op(LD_WORD, ARGS + 8),
        #[cfg(target_arch = "x86_64")]
        op(AND, libc::O_ACCMODE as u32),
        #[cfg(target_arch = "x86_64")]
        branch(libc::O_RDWR as u32, 1),
        #[cfg(target_arch = "x86_64")]
        op(RET, ERRNO | libc::EACCES as u32),
        op(RET, ALLOW),
    ];
    let prog = sock_fprog {
        len: u16::try_from(filter.len()).map_err(io::Error::other)?,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: prctl takes integer arguments for this operation, with unused args zero.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel copies this valid, initialized program during the call.
    // Zero flags deliberately omit TSYNC: the filter belongs to this thread only.
    if unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &raw const prog,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(super) fn install() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "V4L2 probe filter architecture",
    ))
}

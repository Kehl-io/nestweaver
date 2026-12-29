//! File descriptors allowed to cross the CLI-to-daemon boundary.

use std::io;
use std::os::fd::RawFd;

/// Close caller-owned descriptors other than stdio and the candidate spawn
/// lock. The daemon still has to verify and adopt that lock before using it.
///
/// # Safety
///
/// Call only in the newly executed CLI, while single-threaded and before any
/// non-stdio descriptors are owned by application code.
pub(crate) unsafe fn close_inherited_descriptors(handoff: Option<RawFd>) -> io::Result<()> {
    let handoff = handoff.filter(|&fd| fd >= 3);

    #[cfg(target_os = "linux")]
    {
        // Use the syscall to retain compatibility with older glibc. Fall
        // back to enumeration when the kernel or a sandbox rejects it.
        let close_range = |first: libc::c_uint, last: libc::c_uint| {
            // SAFETY: the startup caller guarantees exclusive access to the
            // descriptor table. The ranges exclude stdio and the handoff.
            unsafe { libc::syscall(libc::SYS_close_range, first, last, 0u32) == 0 }
        };
        let closed = match handoff.map(|fd| fd as libc::c_uint) {
            Some(fd) => {
                (fd == 3 || close_range(3, fd - 1)) && close_range(fd + 1, libc::c_uint::MAX)
            }
            None => close_range(3, libc::c_uint::MAX),
        };
        if closed {
            return Ok(());
        }
    }

    for fd in open_descriptors()? {
        if fd < 3 || handoff == Some(fd) {
            continue;
        }
        // SAFETY: these are inherited descriptors without Rust owners. The
        // descriptor snapshot has finished and no other thread can recycle
        // entries. On Linux the snapshot includes its now-closed directory.
        if unsafe { libc::close(fd) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_descriptors() -> io::Result<Vec<RawFd>> {
    let mut descriptors = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            descriptors.push(fd);
        }
    }
    Ok(descriptors)
}

#[cfg(target_os = "macos")]
fn open_descriptors() -> io::Result<Vec<RawFd>> {
    use std::mem::{MaybeUninit, size_of};

    // Unlike /dev/fd, libproc inventories all descriptor types. A null
    // buffer requests the byte capacity for this process's descriptor table.
    // SAFETY: getpid has no pointer arguments or preconditions.
    let pid = unsafe { libc::getpid() };
    // SAFETY: the sizing call accepts a null buffer with zero length.
    let capacity =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if capacity <= 0 {
        return Err(io::Error::last_os_error());
    }
    let entry_size = size_of::<libc::proc_fdinfo>();
    let mut entries =
        vec![MaybeUninit::<libc::proc_fdinfo>::uninit(); capacity as usize / entry_size];
    let buffer_size = (entries.len() * entry_size) as libc::c_int;
    // SAFETY: the buffer is aligned for proc_fdinfo and sized in bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            entries.as_mut_ptr().cast(),
            buffer_size,
        )
    };
    if written <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(entries
        .into_iter()
        .take(written as usize / entry_size)
        // SAFETY: libproc initialized these complete records.
        .map(|entry| unsafe { entry.assume_init().proc_fd })
        .collect())
}

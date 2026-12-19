// SPDX-License-Identifier: Apache-2.0
//! The engine's kernel objects by kind, for the handles line every 30 s (lane E: the handle growth per site load).
//! Always: the open P.I.P.S. descriptors by kind (a socket holds 3 kernel handles, a file 1-2).
//! With the `neodiag` feature (gl17-diag; a diagnostic build): live P.I.P.S. mutexes, condvars, semaphores and mappings
//! and the threads made. The build renames every call in libwebengine.a (Mesa included) to `pthread_mutex_init` & co.
//! to the `neodiag_*` wrappers here, and this module's `real_*` calls to the real names
//! (`objcopy --redefine-syms=neodiag.syms`; one pass, no chaining). Without that step the EXE doesn't link (`real_*`
//! unresolved).

/// The open descriptors: (all, sockets, pipes, files, other). P.I.P.S. hands out the lowest free number, so the scan
/// stops after 256 closed ones in a row.
fn fds() -> [u32; 5] {
    let mut n = [0u32; 5];
    let (mut fd, mut closed) = (0, 0);
    while closed < 256 {
        // SAFETY: a zeroed stat is a valid out-buffer for fstat
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat writes st; any descriptor number may be asked
        if unsafe { libc::fstat(fd, &mut st) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF)
        {
            closed += 1;
        } else {
            closed = 0;
            n[0] += 1;
            n[match st.st_mode & libc::S_IFMT {
                libc::S_IFSOCK => 1,
                libc::S_IFIFO => 2,
                libc::S_IFREG => 3,
                _ => 4,
            }] += 1;
        }
        fd += 1;
    }
    n
}

/// The handles line (every 30 s, with the heap's).
pub(crate) fn line() -> String {
    #[cfg(gles)]
    let handles = crate::gles::handles();
    #[cfg(not(gles))]
    let handles = -1;
    let [all, sock, pipe, file, other] = fds();
    #[allow(unused_mut)]
    let mut s =
        format!("handles {handles} fds {all} (sock {sock} pipe {pipe} file {file} other {other})");
    #[cfg(feature = "neodiag")]
    s.push_str(&format!(
        " mutexes {} conds {} sems {} maps {} ({} KB) threads made {}",
        wrap::MUTEXES.load(wrap::Relaxed),
        wrap::CONDS.load(wrap::Relaxed),
        wrap::SEMS.load(wrap::Relaxed),
        wrap::MAPS.load(wrap::Relaxed),
        wrap::MAP_KB.load(wrap::Relaxed),
        wrap::THREADS.load(wrap::Relaxed)
    ));
    s
}

#[cfg(feature = "neodiag")]
mod wrap {
    use std::ffi::{c_int, c_void};
    pub(super) use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

    /// Live P.I.P.S. mutexes (each an RFastLock and an RSemaphore), condition variables, semaphores and mappings (each
    /// an RChunk), the mapped KB, and the threads made so far.
    pub(super) static MUTEXES: AtomicI32 = AtomicI32::new(0);
    pub(super) static CONDS: AtomicI32 = AtomicI32::new(0);
    pub(super) static SEMS: AtomicI32 = AtomicI32::new(0);
    pub(super) static MAPS: AtomicI32 = AtomicI32::new(0);
    pub(super) static MAP_KB: AtomicI32 = AtomicI32::new(0);
    pub(super) static THREADS: AtomicI32 = AtomicI32::new(0);

    unsafe extern "C" {
        fn real_pthread_mutex_init(m: *mut c_void, a: *const c_void) -> c_int;
        fn real_pthread_mutex_destroy(m: *mut c_void) -> c_int;
        fn real_pthread_cond_init(c: *mut c_void, a: *const c_void) -> c_int;
        fn real_pthread_cond_destroy(c: *mut c_void) -> c_int;
        fn real_sem_init(s: *mut c_void, shared: c_int, value: u32) -> c_int;
        fn real_sem_destroy(s: *mut c_void) -> c_int;
        fn real_mmap(
            a: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            off: i64,
        ) -> *mut c_void;
        fn real_munmap(a: *mut c_void, len: usize) -> c_int;
        fn real_pthread_create(
            t: *mut c_void,
            a: *const c_void,
            f: *mut c_void,
            arg: *mut c_void,
        ) -> c_int;
    }

    fn count(n: &AtomicI32, r: c_int, by: i32) -> c_int {
        if r == 0 {
            n.fetch_add(by, Relaxed);
        }
        r
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_pthread_mutex_init(m: *mut c_void, a: *const c_void) -> c_int {
        // SAFETY: the caller's arguments, passed on
        count(&MUTEXES, unsafe { real_pthread_mutex_init(m, a) }, 1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_pthread_mutex_destroy(m: *mut c_void) -> c_int {
        // SAFETY: as above
        count(&MUTEXES, unsafe { real_pthread_mutex_destroy(m) }, -1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_pthread_cond_init(c: *mut c_void, a: *const c_void) -> c_int {
        // SAFETY: as above
        count(&CONDS, unsafe { real_pthread_cond_init(c, a) }, 1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_pthread_cond_destroy(c: *mut c_void) -> c_int {
        // SAFETY: as above
        count(&CONDS, unsafe { real_pthread_cond_destroy(c) }, -1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_sem_init(s: *mut c_void, shared: c_int, value: u32) -> c_int {
        // SAFETY: as above
        count(&SEMS, unsafe { real_sem_init(s, shared, value) }, 1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_sem_destroy(s: *mut c_void) -> c_int {
        // SAFETY: as above
        count(&SEMS, unsafe { real_sem_destroy(s) }, -1)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_mmap(
        a: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void {
        // SAFETY: as above
        let p = unsafe { real_mmap(a, len, prot, flags, fd, off) };
        if p as isize != -1 {
            MAPS.fetch_add(1, Relaxed);
            MAP_KB.fetch_add((len / 1024) as i32, Relaxed);
        }
        p
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_munmap(a: *mut c_void, len: usize) -> c_int {
        // SAFETY: as above
        let r = unsafe { real_munmap(a, len) };
        if r == 0 {
            MAPS.fetch_sub(1, Relaxed);
            MAP_KB.fetch_sub((len / 1024) as i32, Relaxed);
        }
        r
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn neodiag_pthread_create(
        t: *mut c_void,
        a: *const c_void,
        f: *mut c_void,
        arg: *mut c_void,
    ) -> c_int {
        // SAFETY: as above
        count(&THREADS, unsafe { real_pthread_create(t, a, f, arg) }, 1)
    }
}

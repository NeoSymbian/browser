// SPDX-License-Identifier: Apache-2.0
//! gl17-diag (a diagnostic build, not for release): the kernel objects the engine makes through P.I.P.S., by kind.
//! The build renames every call in libwebengine.a to `pthread_mutex_init` & co. to the `neodiag_*` wrappers here, and
//! this module's `real_*` calls to the real names (`objcopy --redefine-syms=neodiag.syms`; one pass, no chaining).
//! Without that step the engine doesn't link (`real_*` unresolved): build this branch only through the gl17 script.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

/// Live P.I.P.S. mutexes (each an RFastLock and an RSemaphore), condition variables, semaphores and mappings (each
/// an RChunk), the mapped KB, and the threads made so far.
static MUTEXES: AtomicI32 = AtomicI32::new(0);
static CONDS: AtomicI32 = AtomicI32::new(0);
static SEMS: AtomicI32 = AtomicI32::new(0);
static MAPS: AtomicI32 = AtomicI32::new(0);
static MAP_KB: AtomicI32 = AtomicI32::new(0);
static THREADS: AtomicI32 = AtomicI32::new(0);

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

/// The counts for the 2 s line.
pub(crate) fn line() -> String {
    format!(
        "mutexes {} conds {} sems {} maps {} ({} KB) threads made {}",
        MUTEXES.load(Relaxed),
        CONDS.load(Relaxed),
        SEMS.load(Relaxed),
        MAPS.load(Relaxed),
        MAP_KB.load(Relaxed),
        THREADS.load(Relaxed)
    )
}

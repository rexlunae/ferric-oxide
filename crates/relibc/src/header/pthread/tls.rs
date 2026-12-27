// FIXME(andypython): remove this when #![allow(warnings, unused_variables)] is
// dropped from src/lib.rs.
#![warn(warnings, unused_variables)]

use super::{c_int, c_void, pthread_key_t};

// TODO: Hashmap?
use alloc::{collections::BTreeMap, vec::Vec};

use core::{
    cell::{Cell, RefCell},
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    header::{errno::EINVAL, limits::PTHREAD_DESTRUCTOR_ITERATIONS},
    sync::Mutex,
};

type Dtor = Option<extern "C" fn(value: *mut c_void)>;

struct Record {
    data: *mut c_void,
}

#[thread_local]
static VALUES: RefCell<BTreeMap<pthread_key_t, Record>> = RefCell::new(BTreeMap::new());
#[thread_local]
static REMAINING_DTOR_PASSES: Cell<i64> = Cell::new(PTHREAD_DESTRUCTOR_ITERATIONS);
static KEYS: Mutex<BTreeMap<pthread_key_t, Dtor>> = Mutex::new(BTreeMap::new());
static NEXTKEY: AtomicUsize = AtomicUsize::new(1);

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/pthread_getspecific.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_getspecific(key: pthread_key_t) -> *mut c_void {
    // According to POSIX (issue 8): Calling [`pthread_getspecific`] with a key
    // that has been deleted with [`pthread_key_delete`] or not obtained from
    // [`pthread_key_create`] results in undefined behaviour. Therefore, we only
    // do this check when debug assertions are explicitly enabled to avoid
    // acquiring the global [`KEYS`] lock when it is not necessary.
    debug_assert!(KEYS.lock().contains_key(&key));
    VALUES
        .borrow_mut()
        .get(&key)
        .map(|record| record.data)
        .unwrap_or(ptr::null_mut())
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/pthread_setspecific.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int {
    if !KEYS.lock().contains_key(&key) {
        // We don't have to return anything, but it's not less expensive to ignore it.
        //println!("Invalid key for pthread_setspecific key {:#0x} value {:p}", key, value);
        return EINVAL;
    }

    let mut guard = VALUES.borrow_mut();

    let record = guard.entry(key).or_insert(Record {
        data: core::ptr::null_mut(),
    });
    //println!("Valid key for pthread_setspecific key {:#0x} value {:p} (was {:p})", key, value, record.data);

    record.data = value.cast_mut();
    0
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/pthread_key_create.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_key_create(
    key_ptr: *mut pthread_key_t,
    destructor: Dtor,
) -> c_int {
    let key = NEXTKEY.fetch_add(1, Ordering::SeqCst) as pthread_key_t;

    // TODO
    //if key >= PTHREAD_KEYS_MAX {
    //}

    KEYS.lock().insert(key, destructor);

    unsafe { key_ptr.write(key) };
    0
}

/// See <https://pubs.opengroup.org/onlinepubs/9799919799/functions/pthread_key_delete.html>.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_key_delete(key: pthread_key_t) -> c_int {
    if KEYS.lock().remove(&key).is_none() {
        // We don't have to return anything, but it's not less expensive to ignore it.
        return EINVAL;
    }

    // POSIX recommends to return EINVAL if the value does not "refers"
    // to this key, but we do not map VALUES back to KEYS
    VALUES.borrow_mut().remove(&key);

    0
}

/// Runs pending non-null pthread key destructors for the calling thread,
/// sharing the [`PTHREAD_DESTRUCTOR_ITERATIONS`] budget across initial exit,
/// late dependency finalizers, and any recursive `pthread_exit`.
///
/// The budget decrements before invoking the first destructor in a pass so
/// recursive `pthread_exit` cannot exceed the iteration bound, and once
/// exhausted no later recursive exit will call into an already-unmapped
/// library.
pub(crate) unsafe fn run_pending_destructors() {
    while REMAINING_DTOR_PASSES.get() > 0 {
        let mut any_run = false;
        let dtors = {
            let keys = KEYS.lock();
            keys.iter()
                .filter_map(|(&key, &dtor)| dtor.map(|dtor| (key, dtor)))
                .collect::<Vec<_>>()
        };

        // According to POSIX (issue 8): There is no specific order in which we
        // have to run the destructors.
        for (key, dtor) in dtors {
            let mut values = VALUES.borrow_mut();
            if let Some(record) = values.get_mut(&key) {
                let val = record.data;
                if val.is_null() {
                    continue;
                }
                record.data = ptr::null_mut();
                drop(values);
                if !any_run {
                    any_run = true;
                    REMAINING_DTOR_PASSES.set(REMAINING_DTOR_PASSES.get() - 1);
                }
                dtor(val);
            }
        }

        if !any_run {
            break;
        }
    }
}

/// Runs every non-null pthread key destructor for the calling thread, up to
/// `PTHREAD_DESTRUCTOR_ITERATIONS` passes.
///
/// This is the last destructor pass of thread exit. Once it finishes, any
/// loader unload batches deferred during thread exit are announced and unmapped
/// (see `release_deferred_exit_unloads`). Cleanup handlers and key destructors
/// that ran earlier may execute code in those libraries, so the release waits
/// until no destructor pass remains.
pub(crate) unsafe fn run_all_destructors() {
    unsafe {
        run_pending_destructors();
    }

    // According to POSIX (issue 8): If even after
    // [`PTHREAD_DESTRUCTOR_ITERATIONS`] iterations there are still some
    // non-NULL values with associated destructors, the behaviour is
    // implementation-defined. We can choose to stop calling them or continue
    // calling them until none are left. Both musl and glibc choose to stop
    // calling them so we do the same.

    // Thread-exit ordering: no library may be unmapped while a cleanup handler
    // or pthread key destructor that can execute its code remains. The cleanup
    // stack ran before this function and the key destructor passes above just
    // finished, so any unload batches deferred on this thread (a finalizer that
    // called `pthread_exit`, or a destructor that called `dlclose`) can now be
    // detached, unmapped, and balanced.
    unsafe {
        crate::ld_so::linker::release_deferred_exit_unloads();
    }
}

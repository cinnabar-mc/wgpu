use parking_lot::lock_api::{GetThreadId, RawMutex, ReentrantMutex, ReentrantMutexGuard};

/// Waits for other threads but rejects nested guards, which would unbind the outer context.
///
/// The [`RawMutex`] bound leaves out timed locks: a slow driver must not look like a deadlock.
#[track_caller]
pub(super) fn lock_context<R: RawMutex, G: GetThreadId, T>(
    context: &ReentrantMutex<R, G, T>,
) -> ReentrantMutexGuard<'_, R, G, T> {
    assert!(
        !context.is_owned_by_current_thread(),
        "recursive WGL context lock"
    );
    context.lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{
        cell::Cell,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::thread;

    /// Counts calls to `lock` and has no timed lock.
    struct CountingMutex {
        raw: parking_lot::RawMutex,
        locks: AtomicUsize,
    }

    unsafe impl RawMutex for CountingMutex {
        const INIT: Self = Self {
            raw: parking_lot::RawMutex::INIT,
            locks: AtomicUsize::new(0),
        };
        type GuardMarker = <parking_lot::RawMutex as RawMutex>::GuardMarker;

        fn lock(&self) {
            self.locks.fetch_add(1, Ordering::SeqCst);
            self.raw.lock();
        }

        fn try_lock(&self) -> bool {
            self.raw.try_lock()
        }

        unsafe fn unlock(&self) {
            unsafe { self.raw.unlock() }
        }
    }

    type Context<T> = ReentrantMutex<CountingMutex, parking_lot::RawThreadId, T>;

    #[test]
    fn waiter_blocks_without_a_timeout_until_the_owner_finishes() {
        let context = Context::new(Cell::new(false));
        thread::scope(|scope| {
            let owner = lock_context(&context);
            let other = &context;
            let waiter = scope.spawn(move || lock_context(other).get());
            while unsafe { context.raw() }.locks.load(Ordering::SeqCst) < 2 {
                assert!(!waiter.is_finished(), "the waiter did not block");
                thread::yield_now();
            }
            owner.set(true);
            drop(owner);
            assert!(waiter.join().unwrap());
        });
    }

    #[test]
    #[should_panic(expected = "recursive WGL context lock")]
    fn recursive_lock_is_rejected() {
        let context = Context::new(());
        let _owner = lock_context(&context);
        let _nested = lock_context(&context);
    }
}

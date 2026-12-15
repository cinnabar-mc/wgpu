use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

/// Waits for other threads but rejects nested guards, which would unbind the outer context.
#[track_caller]
pub(super) fn lock_context<T>(context: &ReentrantMutex<T>) -> ReentrantMutexGuard<'_, T> {
    assert!(
        !context.is_owned_by_current_thread(),
        "recursive WGL context lock"
    );
    context.lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use std::{
        sync::mpsc::{channel, RecvTimeoutError},
        thread,
    };

    #[test]
    fn slow_owner_releases_context_to_waiter() {
        let context = ReentrantMutex::new(());
        thread::scope(|scope| {
            let owner = lock_context(&context);
            let (ready, started) = channel();
            let (done, acquired) = channel();
            let other = &context;
            let waiter = scope.spawn(move || {
                ready.send(()).unwrap();
                let _guard = lock_context(other);
                done.send(()).unwrap();
            });
            started.recv().unwrap();
            let result = acquired.recv_timeout(Duration::from_millis(1250));
            drop(owner);
            waiter.join().unwrap();
            assert_eq!(result, Err(RecvTimeoutError::Timeout));
            acquired.recv().unwrap();
        });
    }

    #[test]
    #[should_panic(expected = "recursive WGL context lock")]
    fn recursive_lock_is_rejected() {
        let context = ReentrantMutex::new(());
        let _owner = lock_context(&context);
        let _nested = lock_context(&context);
    }
}

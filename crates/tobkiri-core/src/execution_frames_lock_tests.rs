use super::*;

#[test]
fn cleanup_contention_requires_actual_own_mutex_would_block() {
    let lock = Mutex::new(());
    let guard = lock.lock().unwrap();
    assert!(matches!(
        cleanup_lifecycle_lock(&lock),
        Err(CoreCleanupLifecycleError::BusyBeforeCallback)
    ));
    drop(guard);
    assert!(cleanup_lifecycle_lock(&lock).is_ok());
}

#[test]
fn poisoned_cleanup_mutex_is_uncertain_never_retryable_busy() {
    let lock = Mutex::new(());
    let poisoned = std::panic::catch_unwind(|| {
        let _guard = lock.lock().unwrap();
        panic!("fixture cleanup mutex poison");
    });
    assert!(poisoned.is_err());
    assert!(
        matches!(cleanup_lifecycle_lock(&lock), Err(CoreCleanupLifecycleError::Uncertain(error)) if error.code == "unavailable")
    );
}

#[test]
fn preparation_lock_classifies_only_actual_own_mutex_contention() {
    let lock = Mutex::new(());
    let guard = lock.lock().unwrap();
    assert!(matches!(
        preparation_lock(&lock),
        Err(CorePreparationError::BusyBeforeMutation)
    ));
    drop(guard);
    assert!(preparation_lock(&lock).is_ok());
    let poisoned = Mutex::new(());
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = poisoned.lock().unwrap();
            panic!("fixture preparation mutex poison");
        })
        .is_err()
    );
    assert!(
        matches!(preparation_lock(&poisoned), Err(CorePreparationError::Uncertain(error)) if error.code == "unavailable")
    );
}

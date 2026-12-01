//! Real Core source lifecycle observations, without physical-completion claims.
//! Registered as a child of execution_frames so private source identity remains
//! test-visible without constructing any substitute provider/frame proof.
use super::*;
use crate::test_support::RuntimeFixture;
use crate::{Session, UiAttachment, UiCallResult};
use tobkiri_canon::{CanonValue, ids::OpName};
use tobkiri_wasm::{CleanupLifecycleAttempt, ProviderFrame};

const GENERATION: u64 = 7;

async fn real_ui_stream() -> (RuntimeFixture, Session, UiAttachment, u64) {
    let fixture = RuntimeFixture::new(&["fixture"], true).await;
    let session = fixture.session().await;
    session.bind_ui_generation(GENERATION).unwrap();
    let attachment = session
        .ui_attachments()
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let envelope = session
        .ui_invoke_received_with_cancel(
            &attachment.session,
            &attachment.host_session,
            GENERATION,
            &attachment.receiver,
            tobkiri_canon::ids::ShapeRef::parse("local.fixture.input@1.0").unwrap(),
            OpName::parse("stream").unwrap(),
            &CanonValue::Obj(BTreeMap::new()),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let handle = match serde_json::from_slice::<UiCallResult>(envelope.as_bytes()).unwrap() {
        UiCallResult::Stream { handle } => handle,
        _ => panic!("real fixture did not open a stream"),
    };
    (fixture, session, attachment, handle)
}

fn actual_source(factory: &ExecutionFactory) -> Arc<CoreProviderFrame> {
    let frames = factory.provider.auth.live_provider_frames.lock().unwrap();
    let mut sources = frames
        .values()
        .filter_map(Weak::upgrade)
        .filter(|frame| matches!(frame.state.origin, ReachedOrigin::HandleSource(_)));
    let source = sources
        .next()
        .expect("actual Core HandleSource frame retained by stream");
    assert!(
        sources.next().is_none(),
        "fixture opened exactly one physical source"
    );
    source
}

#[tokio::test]
async fn accepted_manual_intent_is_visible_on_real_source_before_original_token_wake() {
    let (_fixture, session, attachment, handle) = real_ui_stream().await;
    let factory = session.stage3_execution_factory_for_test();
    let source = actual_source(&factory);
    let operation = session.stage3_ui_operation_for_test(handle);
    assert!(!operation.token.is_cancelled());
    assert!(!source.context().cancel().is_cancelled());
    operation.accept(StreamCloseReason::Manual);
    let mut calls = 0;
    let attempt = source.try_cleanup_lifecycle(&mut |snapshot| {
        calls += 1;
        assert!(snapshot.live);
        assert_eq!(snapshot.requested, Some(StreamCloseReason::Manual));
        assert!(snapshot.shutdown_scope.is_none());
        assert!(
            !operation.token.is_cancelled(),
            "acceptance must precede wake"
        );
        assert!(!source.context().cancel().is_cancelled());
        Ok(())
    });
    assert_eq!(attempt, CleanupLifecycleAttempt::Selected);
    assert_eq!(calls, 1);
    operation.flush().unwrap();
    assert!(operation.token.is_cancelled());
    session
        .ui_stream_cancel(&attachment.session, handle)
        .await
        .unwrap();
}

#[tokio::test]
async fn real_factory_shutdown_reports_only_its_original_native_identity() {
    let (_fixture, session, attachment, handle) = real_ui_stream().await;
    let factory = session.stage3_execution_factory_for_test();
    let source = actual_source(&factory);
    let operation = session.stage3_ui_operation_for_test(handle);
    factory.provider.begin_shutdown();
    let mut calls = 0;
    let attempt = source.try_cleanup_lifecycle(&mut |snapshot| {
        calls += 1;
        assert!(snapshot.live);
        assert!(snapshot.closing);
        assert_eq!(snapshot.requested, Some(StreamCloseReason::Shutdown));
        assert_eq!(snapshot.shutdown_scope.as_ref(), Some(&factory.identity));
        assert!(
            !operation.token.is_cancelled(),
            "shutdown metadata is not a wake receipt"
        );
        Ok(())
    });
    assert_eq!(attempt, CleanupLifecycleAttempt::Selected);
    assert_eq!(calls, 1);
    session
        .ui_stream_cancel(&attachment.session, handle)
        .await
        .unwrap();
}

#[tokio::test]
async fn real_source_admission_contention_never_enters_observer_callback() {
    let (_fixture, session, attachment, handle) = real_ui_stream().await;
    let factory = session.stage3_execution_factory_for_test();
    let source = actual_source(&factory);
    let held = factory.provider.auth.admission.lock().unwrap();
    let mut calls = 0;
    assert_eq!(
        source.try_cleanup_lifecycle(&mut |_| {
            calls += 1;
            Ok(())
        }),
        CleanupLifecycleAttempt::RetryableBusyBeforeCallback
    );
    assert_eq!(calls, 0);
    drop(held);
    assert_eq!(
        source.try_cleanup_lifecycle(&mut |_| {
            calls += 1;
            Ok(())
        }),
        CleanupLifecycleAttempt::Selected
    );
    assert_eq!(calls, 1);
    session
        .ui_stream_cancel(&attachment.session, handle)
        .await
        .unwrap();
}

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
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = lock.lock().unwrap();
            panic!("fixture cleanup mutex poison");
        })
        .is_err()
    );
    assert!(matches!(cleanup_lifecycle_lock(&lock),
        Err(CoreCleanupLifecycleError::Uncertain(error)) if error.code == "unavailable"));
}

/// Acceptance for the next real native binding. This deliberately supplies no
/// fixture companion: an absent production binding must fail at the boundary.
#[tokio::test]
async fn actual_stream_close_control_is_bound_before_manual_intent_wakes_source() {
    let (_fixture, session, attachment, handle) = real_ui_stream().await;
    let factory = session.stage3_execution_factory_for_test();
    let source = actual_source(&factory);
    let operation = session.stage3_ui_operation_for_test(handle);
    let bound = source
        .cleanup_control()
        .expect("actual native close control must be bound before UI exposure");
    let exposed = session
        .stage4_stream_close_control_for_test(handle)
        .expect("registered source must expose its original native close control");
    assert!(
        Arc::ptr_eq(&bound, &exposed),
        "Core and UI source must share one actual control"
    );
    assert!(!operation.token.is_cancelled());
    assert!(!source.context().cancel().is_cancelled());
    operation.accept(StreamCloseReason::Manual);
    let mut calls = 0;
    assert_eq!(
        source.try_cleanup_lifecycle(&mut |snapshot| {
            calls += 1;
            assert!(snapshot.live);
            assert_eq!(snapshot.requested, Some(StreamCloseReason::Manual));
            assert!(snapshot.shutdown_scope.is_none());
            assert!(
                !operation.token.is_cancelled(),
                "native intent precedes its original wake"
            );
            assert!(!source.context().cancel().is_cancelled());
            Ok(())
        }),
        CleanupLifecycleAttempt::Selected
    );
    assert_eq!(calls, 1);
    // This is notification only. No audit ACK, Store destruction, physical
    // completion or positive Gate cause is inferred from flush returning Ok.
    operation.flush().unwrap();
    assert!(operation.token.is_cancelled());
    session
        .ui_stream_cancel(&attachment.session, handle)
        .await
        .unwrap();
}

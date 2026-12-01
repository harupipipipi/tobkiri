use super::*;
use tobkiri_flow::{
    FlowNodeKind, FlowNodePosition, FrameContinuation, OverlayPosition, OverlayTransition,
};
use tobkiri_gate::{AllocationReason, CompiledActivation, ControlReservation};

#[derive(Debug)]
struct CompletionTrace {
    owner: CodeOwner,
    principal: Principal,
    code: CodeLocation,
    step: Option<String>,
    deadline: Instant,
}

struct RecordingFrame {
    inner: ControlHandle<dyn ActiveCodeFrame>,
    completions: Arc<Mutex<Vec<CompletionTrace>>>,
}

fn recording_frame(
    inner: ControlHandle<dyn ActiveCodeFrame>,
    completions: Arc<Mutex<Vec<CompletionTrace>>>,
) -> Result<ControlHandle<dyn ActiveCodeFrame>, StepError> {
    let bytes = u64::try_from(ControlHandle::<RecordingFrame>::storage_bytes::<
        ControlReservation,
    >())
    .unwrap();
    let reservation = inner
        .context()
        .control()
        .reserve(ControlKind::Frame, bytes)
        .map_err(|_| StepError::new("limit-exceeded", "fixture frame capacity exhausted"))?;
    ControlHandle::try_new_precharged(RecordingFrame { inner, completions }, reservation)
        .map(|frame| frame.project(|frame| frame as &dyn ActiveCodeFrame))
        .map_err(|_| StepError::new("limit-exceeded", "fixture frame allocation failed"))
}

// Record only successfully reached returns while retaining the original
// compiler-verifying fixture frame and its prepaid ownership at every boundary.
impl ActiveCodeFrame for RecordingFrame {
    fn context(&self) -> &CallCx {
        self.inner.context()
    }

    fn code_owner(&self) -> &CodeOwner {
        self.inner.code_owner()
    }

    fn reach_node(
        &self,
        cx: &CallCx,
        position: FlowNodePosition<'_>,
    ) -> Result<ReachedNode, StepError> {
        let completion = (position.kind == FlowNodeKind::FlowReturn).then(|| CompletionTrace {
            owner: self.inner.code_owner().clone(),
            principal: cx.principal().clone(),
            code: position.code.clone(),
            step: position.step.and_then(|step| step.id.clone()),
            deadline: cx.deadline(),
        });
        let node = self.inner.reach_node(cx, position)?;
        if let Some(completion) = completion {
            self.completions.lock().unwrap().push(completion);
        }
        Ok(node)
    }

    fn budget_at_reached_node(
        &self,
        cx: &CallCx,
        node: &ReachedNode,
        reason: AllocationReason,
    ) -> Result<Arc<dyn AllocationBudget>, StepError> {
        self.inner.budget_at_reached_node(cx, node, reason)
    }

    fn retire_node(&self, node: &ReachedNode) {
        self.inner.retire_node(node);
    }

    fn compiled_activation(
        &self,
        cx: &CallCx,
        node: &ReachedNode,
        arguments_digest: &Digest,
        target: &FrozenTarget,
    ) -> Result<CompiledActivation, StepError> {
        self.inner
            .compiled_activation(cx, node, arguments_digest, target)
    }

    fn enter_verified_overlay(
        &self,
        cx: &CallCx,
        caller_node: &ReachedNode,
        position: OverlayPosition<'_>,
    ) -> Result<OverlayTransition, StepError> {
        let transition = self
            .inner
            .enter_verified_overlay(cx, caller_node, position)?;
        Ok(OverlayTransition {
            frame: recording_frame(transition.frame, self.completions.clone())?,
            continuation: transition.continuation,
        })
    }

    fn resume_captured_base(
        &self,
        cx: &CallCx,
        overlay_node: &ReachedNode,
        continuation: &FrameContinuation,
    ) -> Result<ControlHandle<dyn ActiveCodeFrame>, StepError> {
        recording_frame(
            self.inner
                .resume_captured_base(cx, overlay_node, continuation)?,
            self.completions.clone(),
        )
    }

    fn identity(&self) -> Digest {
        self.inner.identity()
    }
}

fn recorded_run(
    engine: &FlowEngine,
    cx: CallCx,
    plan: ResolvedFlow,
    bounds: LoopLimits,
    completions: Arc<Mutex<Vec<CompletionTrace>>>,
) -> Result<tobkiri_flow::RunHandle, StepError> {
    let profile = support::compiled_profile(std::slice::from_ref(&plan));
    let key = support::flow_key(&profile, &plan);
    let flow = support::flow_handle(&profile, &key, cx.control());
    let frame = recording_frame(support::active_frame(&cx, &flow), completions)?;
    engine.run(frame, flow, owned(CanonValue::Null), bounds)
}

fn next_step() -> Step {
    step(
        "next",
        StepKind::Next(Next {
            args: value("\"next-result\""),
        }),
        None,
    )
}

fn named_overlay(id: &str, body: Vec<Step>, before: Option<&str>) -> ResolvedOverlay {
    let mut resolved = overlay(body);
    resolved.document.id = id.into();
    resolved.document.order.before = before.into_iter().map(str::to_owned).collect();
    let encoded = serde_json::to_vec(&resolved.document).unwrap();
    let canonical = tobkiri_canon::parse(&encoded, tobkiri_canon::Variant::StrictV1).unwrap();
    resolved.ast_hash =
        tobkiri_canon::digest(&canonical, tobkiri_canon::Variant::StrictV1).unwrap();
    resolved
}

#[tokio::test]
async fn overlay_fallthrough_preserves_next_value_and_base_provenance_after_post_processing() {
    for post_processing in [false, true] {
        let fake = Arc::new(Fake::default());
        let completions = Arc::new(Mutex::new(Vec::new()));
        let mut body = vec![next_step()];
        if post_processing {
            body.push(call("after", "echo", value("\"post-result\""), None));
        }
        let mut plan = flow(vec![call("base", "echo", value("\"$input\""), None)]);
        plan.ordered_overlays
            .insert("base".into(), vec![overlay(body)]);
        let cx = context();
        let deadline = cx.deadline();
        let (result, events) = finish(recorded_run(
            &FlowEngine::new(fake.clone(), Arc::new(Journal::default())),
            cx,
            plan,
            limits(),
            completions.clone(),
        ))
        .await;

        assert_eq!(canonical(&result.unwrap()), value("\"next-result\""));
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            RunEventKind::StepValue { step, value: output }
                if step == "base" && canonical(output) == value("\"next-result\"")
        )));
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), if post_processing { 2 } else { 1 });
        assert_eq!(canonical(&calls[0].1), value("\"next-result\""));
        assert!(matches!(calls[0].2, Principal::Pack { .. }));
        if post_processing {
            assert_eq!(canonical(&calls[1].1), value("\"post-result\""));
            assert!(matches!(calls[1].2, Principal::User));
        }
        assert!(calls.iter().all(|call| call.3 == deadline));
        let completions = completions.lock().unwrap();
        assert_eq!(completions.len(), 1);
        let completion = &completions[0];
        assert!(matches!(completion.owner, CodeOwner::Pack { .. }));
        assert!(matches!(completion.principal, Principal::Pack { .. }));
        assert_eq!(completion.code, CodeLocation::Flow);
        assert_eq!(completion.step.as_deref(), Some("base"));
        assert_eq!(completion.deadline, deadline);
    }
}

#[tokio::test]
async fn outer_overlay_fallthrough_preserves_inner_explicit_return_and_its_provenance() {
    let fake = Arc::new(Fake::default());
    let completions = Arc::new(Mutex::new(Vec::new()));
    let mut plan = flow(vec![call("base", "echo", CanonValue::Null, None)]);
    plan.ordered_overlays.insert(
        "base".into(),
        vec![
            named_overlay(
                "outer",
                vec![
                    next_step(),
                    call("after", "echo", CanonValue::Bool(false), None),
                ],
                Some("user:inner"),
            ),
            named_overlay(
                "inner",
                vec![
                    next_step(),
                    step(
                        "replace",
                        StepKind::Return(value("{\"ok\":\"inner-result\"}")),
                        None,
                    ),
                ],
                None,
            ),
        ],
    );
    let (result, _) = finish(recorded_run(
        &FlowEngine::new(fake.clone(), Arc::new(Journal::default())),
        context(),
        plan,
        limits(),
        completions.clone(),
    ))
    .await;

    assert_eq!(canonical(&result.unwrap()), value("\"inner-result\""));
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(matches!(calls[0].2, Principal::Pack { .. }));
    assert!(matches!(calls[1].2, Principal::User));
    let completions = completions.lock().unwrap();
    assert_eq!(completions.len(), 1);
    let completion = &completions[0];
    assert_eq!(completion.owner, CodeOwner::User);
    assert!(matches!(completion.principal, Principal::User));
    assert_eq!(
        completion.code,
        CodeLocation::UserOverlay {
            id: "user:inner".into()
        }
    );
    assert_eq!(completion.step.as_deref(), Some("replace"));
}

#[tokio::test]
async fn failed_next_preserves_fail_and_continue_error_policy() {
    for continued in [false, true] {
        let fake = Arc::new(Fake::default());
        let completions = Arc::new(Mutex::new(Vec::new()));
        let mut plan = flow(vec![call("base", "fail", CanonValue::Null, None)]);
        if continued {
            plan.document.on_error.default = ErrorAction::Continue;
        }
        plan.ordered_overlays.insert(
            "base".into(),
            vec![overlay(vec![
                next_step(),
                call("after", "echo", value("\"continued\""), None),
            ])],
        );
        let (result, events) = finish(recorded_run(
            &FlowEngine::new(fake.clone(), Arc::new(Journal::default())),
            context(),
            plan,
            limits(),
            completions.clone(),
        ))
        .await;

        assert!(events.iter().any(|event| matches!(
            &event.kind,
            RunEventKind::StepFailed { step, error, continued: actual }
                if step == "next" && error.code == "unavailable" && *actual == continued
        )));
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), if continued { 2 } else { 1 });
        assert_eq!(calls[0].0, "fail");
        let completions = completions.lock().unwrap();
        if continued {
            assert_eq!(canonical(&result.unwrap()), value("\"continued\""));
            assert_eq!(completions.len(), 1);
            assert_eq!(completions[0].owner, CodeOwner::User);
            assert_eq!(completions[0].step.as_deref(), Some("after"));
        } else {
            assert_eq!(result.unwrap_err().code, "unavailable");
            assert!(completions.is_empty());
        }
    }
}

#[tokio::test]
async fn overlay_without_next_or_return_still_deletes_the_original_result() {
    let fake = Arc::new(Fake::default());
    let completions = Arc::new(Mutex::new(Vec::new()));
    let mut plan = flow(vec![call("base", "echo", value("\"base-result\""), None)]);
    plan.ordered_overlays.insert(
        "base".into(),
        vec![overlay(vec![call(
            "after",
            "echo",
            CanonValue::Bool(true),
            None,
        )])],
    );
    let (result, _) = finish(recorded_run(
        &FlowEngine::new(fake.clone(), Arc::new(Journal::default())),
        context(),
        plan,
        limits(),
        completions,
    ))
    .await;

    assert_eq!(canonical(&result.unwrap()), CanonValue::Null);
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(canonical(&calls[0].1), CanonValue::Bool(true));
    assert!(matches!(calls[0].2, Principal::User));
}

#[tokio::test]
async fn cached_next_does_not_hide_post_processing_failure_or_cost_limit() {
    for (operation, bounds, expected_error, expected_calls) in [
        ("fail", limits(), "unavailable", 2),
        (
            "echo",
            LoopLimits {
                max_cost_units: 1,
                ..limits()
            },
            "limit-exceeded",
            1,
        ),
    ] {
        let fake = Arc::new(Fake::default());
        let completions = Arc::new(Mutex::new(Vec::new()));
        let mut plan = flow(vec![call("base", "echo", CanonValue::Null, None)]);
        plan.ordered_overlays.insert(
            "base".into(),
            vec![overlay(vec![
                next_step(),
                call("after", operation, CanonValue::Null, None),
            ])],
        );
        let (result, events) = finish(recorded_run(
            &FlowEngine::new(fake.clone(), Arc::new(Journal::default())),
            support::root_context(bounds.clone()),
            plan,
            bounds,
            completions.clone(),
        ))
        .await;

        assert_eq!(result.unwrap_err().code, expected_error);
        assert_eq!(fake.calls.lock().unwrap().len(), expected_calls);
        assert!(completions.lock().unwrap().is_empty());
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            RunEventKind::StepFailed { step, error, continued: false }
                if step == "after" && error.code == expected_error
        )));
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            RunEventKind::Failed { error } if error.code == expected_error
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, RunEventKind::Completed { .. }))
        );
    }
}

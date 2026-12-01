use crate::engine::RunCompletion;
use crate::{
    CoreStream, RunEvent, RunEventKind, RunHandle, RunTaskCompletion, StepError,
    StreamCloseControl, StreamCloseReason, StreamSource, StreamTerminal,
};
use async_trait::async_trait;
use std::sync::Arc;
use tobkiri_canon::{AllocationBudget, AllocationError, CoreBuffer, CoreRef, CoreValue};
use tokio::sync::{mpsc, oneshot};

impl RunHandle {
    /// Convert one real engine run into a funded CoreValue event-frame stream.
    pub fn into_stream(self) -> CoreStream {
        CoreStream::new(RunStream {
            events: self.events,
            result: Some(self.result.into_receiver()),
            completion: None,
            task_completion: self.task_completion,
            generation_bound: self.generation_bound,
            physical_completion: None,
            close_control: self.close_control,
            stream_budget: self.stream_budget,
            event_budget: self.event_budget,
            max_batch_bytes: self.max_batch_bytes,
            terminal_seen: false,
            terminal_outcome: None,
            ended: false,
            pending_batch: None,
            pending_batch_offset: 0,
            pending_event: None,
            empty_value: None,
            empty_buffer: None,
        })
    }
}
struct RunStream {
    events: mpsc::Receiver<RunEvent>,
    result: Option<oneshot::Receiver<Result<RunCompletion, StepError>>>,
    completion: Option<Result<(), StepError>>,
    task_completion: Arc<dyn RunTaskCompletion>,
    generation_bound: bool,
    physical_completion: Option<Result<(), StepError>>,
    close_control: Arc<dyn StreamCloseControl>,
    stream_budget: Arc<dyn AllocationBudget>,
    event_budget: Arc<dyn AllocationBudget>,
    max_batch_bytes: u64,
    terminal_seen: bool,
    terminal_outcome: Option<StreamTerminal>,
    ended: bool,
    pending_batch: Option<CoreValue>,
    pending_batch_offset: usize,
    pending_event: Option<RunEvent>,
    empty_value: Option<CoreValue>,
    empty_buffer: Option<CoreBuffer>,
}
fn allocation(error: AllocationError) -> StepError {
    StepError::new(
        match error {
            AllocationError::Limit | AllocationError::Overflow | AllocationError::Depth => {
                "limit-exceeded"
            }
            AllocationError::Invalid => "invalid",
            _ => "unavailable",
        },
        "run event batch allocation failed",
    )
}
#[async_trait]
impl StreamSource for RunStream {
    async fn pull(&mut self, max: u32) -> Result<CoreValue, StepError> {
        let (batch, pending_offset) = self.next_batch_candidate(max).await?;
        self.commit_pending_batch(pending_offset);
        Ok(batch)
    }

    async fn pull_final(&mut self, max: u32) -> Result<CoreBuffer, StepError> {
        let (batch, pending_offset) = self.next_batch_candidate(max).await?;
        let is_end = matches!(batch.inspect(), CoreRef::Arr(values) if values.is_empty());
        if is_end && let Some(buffer) = self.empty_buffer.as_ref().map(CoreBuffer::share) {
            self.commit_pending_batch(pending_offset);
            return Ok(buffer);
        }
        let buffer = match batch.encode_guest(&self.stream_budget) {
            Ok(buffer) => buffer,
            Err(AllocationError::Limit | AllocationError::Overflow | AllocationError::Depth) => {
                if pending_offset.is_none() {
                    self.pending_batch = Some(batch);
                    self.pending_batch_offset = 0;
                }
                return Err(StepError::new(
                    "batch-too-large",
                    "run event batch is waiting for bounded transport capacity",
                ));
            }
            Err(error) => return Err(allocation(error)),
        };
        if buffer.len() as u64 > self.max_batch_bytes {
            if pending_offset.is_none() {
                self.pending_batch = Some(batch);
                self.pending_batch_offset = 0;
            }
            return Err(StepError::new(
                "batch-too-large",
                "run event batch exceeds the bounded transport size",
            ));
        }
        if is_end {
            self.empty_buffer = Some(buffer.share());
        }
        self.commit_pending_batch(pending_offset);
        Ok(buffer)
    }

    fn cancel(&mut self) {
        self.events.close();
        let _ = self.close_control.record_close(StreamCloseReason::Unknown);
        self.ended = true;
        self.pending_batch = None;
        self.pending_batch_offset = 0;
        self.pending_event = None;
    }

    fn terminal_outcome(&self) -> Option<StreamTerminal> {
        self.terminal_outcome
    }

    fn close_control(&self) -> Option<Arc<dyn StreamCloseControl>> {
        Some(self.close_control.clone())
    }

    fn physical_completion(&self) -> Option<crate::StreamPhysicalCompletion> {
        Some(crate::StreamPhysicalCompletion::from_task(
            self.task_completion.clone(),
        ))
    }

    async fn close(&mut self) -> Result<(), StepError> {
        self.cancel();
        match self.await_completion().await {
            // Cancellation is a run result, not a cleanup failure, once the
            // same interpreter has actually released its execution custody.
            Err(error) if error.code == "cancelled" => Ok(()),
            result => result,
        }
    }
}

impl RunStream {
    async fn await_completion(&mut self) -> Result<(), StepError> {
        let completion = match &self.completion {
            Some(completion) => completion.clone(),
            None => {
                // Keep the original receiver through an abandoned await.
                let result = match self.result.as_mut() {
                    Some(result) => result
                        .await
                        .map_err(|_| StepError::new("internal", "Flow completion channel closed"))
                        .and_then(|completion| completion.map(|_| ())),
                    None => Err(StepError::new("internal", "Flow completion proof missing")),
                };
                self.result.take();
                self.completion = Some(result.clone());
                result
            }
        };
        // A terminal event/RunResult is not physical completion. Always await
        // the SAME real task receipt, including after EOF or a prior close.
        let physical = match &self.physical_completion {
            Some(result) => result.clone(),
            None => {
                let result = self.task_completion.wait().await;
                self.physical_completion = Some(result.clone());
                result
            }
        };
        // Ordinary native callers retain business-close compatibility, while
        // their independent receipt still reports physical uncertainty. A
        // generation-bound caller must surface that uncertainty from close.
        if self.generation_bound {
            physical?;
        }
        completion
    }

    async fn next_batch_candidate(
        &mut self,
        max: u32,
    ) -> Result<(CoreValue, Option<usize>), StepError> {
        if max == 0 {
            return Err(StepError::new(
                "invalid",
                "stream pull size must be positive",
            ));
        }
        if let Some(batch) = &self.pending_batch {
            let length = match batch.inspect() {
                CoreRef::Arr(values) => values.len(),
                _ => {
                    return Err(StepError::new(
                        "internal",
                        "retained run event batch is not an array",
                    ));
                }
            };
            let start = self.pending_batch_offset;
            if start > length {
                return Err(StepError::new(
                    "internal",
                    "retained run event batch offset is invalid",
                ));
            }
            let end = start.saturating_add(max.min(32) as usize).min(length);
            let chunk = if start == 0 && end == length {
                batch.share()
            } else {
                let values = (start..end)
                    .map(|index| batch.get_index(index).ok_or(AllocationError::Invalid));
                CoreValue::array_shared(values, &self.stream_budget).map_err(
                    |error| match error {
                        AllocationError::Limit
                        | AllocationError::Overflow
                        | AllocationError::Depth => StepError::new(
                            "batch-too-large",
                            "retained run events are waiting for bounded transport capacity",
                        ),
                        error => allocation(error),
                    },
                )?
            };
            return Ok((chunk, Some(end)));
        }
        self.next_event_batch(max).await.map(|batch| (batch, None))
    }

    fn commit_pending_batch(&mut self, pending_offset: Option<usize>) {
        let Some(offset) = pending_offset else {
            return;
        };
        let Some(batch) = &self.pending_batch else {
            debug_assert!(false, "pending batch cursor without a retained batch");
            return;
        };
        let length = match batch.inspect() {
            CoreRef::Arr(values) => values.len(),
            _ => {
                debug_assert!(false, "retained run event batch is not an array");
                return;
            }
        };
        debug_assert!(offset <= length, "pending batch cursor exceeds its length");
        if offset >= length {
            self.pending_batch = None;
            self.pending_batch_offset = 0;
        } else {
            self.pending_batch_offset = offset;
        }
    }

    async fn next_event_batch(&mut self, max: u32) -> Result<CoreValue, StepError> {
        if self.ended {
            self.await_completion().await?;
            if let Some(value) = &self.empty_value {
                return Ok(value.share());
            }
            let empty = CoreValue::array_builder(&self.stream_budget, 0)
                .map_err(allocation)?
                .finish()
                .map_err(allocation)?;
            self.empty_value = Some(empty.share());
            return Ok(empty);
        }

        let bound = max.min(32) as usize;
        let mut batch = CoreValue::array_builder(&self.stream_budget, bound).map_err(allocation)?;
        while batch.len() < bound {
            let event = match self.pending_event.take() {
                Some(event) => Some(event),
                None if batch.is_empty() => self.events.recv().await,
                None => self.events.try_recv().ok(),
            };
            let Some(event) = event else {
                if self.events.is_closed() && self.events.is_empty() {
                    self.ended = true;
                    self.await_completion().await?;
                }
                break;
            };

            if matches!(
                event.kind,
                RunEventKind::Completed { .. }
                    | RunEventKind::Failed { .. }
                    | RunEventKind::Cancelled { .. }
            ) {
                self.terminal_seen = true;
                self.terminal_outcome = Some(match &event.kind {
                    RunEventKind::Completed { .. } => StreamTerminal::Succeeded,
                    RunEventKind::Cancelled { .. } => StreamTerminal::Cancelled,
                    RunEventKind::Failed { error } => StreamTerminal::Failed(error.audit_code()),
                    _ => unreachable!("terminal event kind was matched above"),
                });
            }
            let value = match event.to_value(&self.event_budget) {
                Ok(value) => value,
                Err(error) => {
                    self.pending_event = Some(event);
                    if !batch.is_empty() {
                        self.pending_batch = Some(batch.finish().map_err(allocation)?);
                        self.pending_batch_offset = 0;
                    }
                    return Err(if error.code == "limit-exceeded" {
                        StepError::new(
                            "batch-too-large",
                            "run event cannot fit in the bounded transport batch",
                        )
                    } else {
                        error
                    });
                }
            };
            if let Err(error) = batch.push(value) {
                self.pending_event = Some(event);
                if !batch.is_empty() {
                    self.pending_batch = Some(batch.finish().map_err(allocation)?);
                    self.pending_batch_offset = 0;
                }
                return Err(
                    if matches!(
                        error,
                        AllocationError::Limit | AllocationError::Overflow | AllocationError::Depth
                    ) {
                        StepError::new(
                            "batch-too-large",
                            "run event cannot fit in the bounded transport batch",
                        )
                    } else {
                        allocation(error)
                    },
                );
            }
            if self.terminal_seen {
                break;
            }
        }
        batch.finish().map_err(allocation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tobkiri_canon::{AllocationKind, AllocationRequest, ids::RequestId};

    struct TrackingBudget {
        used: AtomicU64,
        denied_encodes: AtomicUsize,
    }

    impl TrackingBudget {
        fn new(denied_encodes: usize) -> Self {
            Self {
                used: AtomicU64::new(0),
                denied_encodes: AtomicUsize::new(denied_encodes),
            }
        }
    }

    impl AllocationBudget for TrackingBudget {
        fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
            if request.kind == AllocationKind::Encode
                && self
                    .denied_encodes
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .is_ok()
            {
                return Err(AllocationError::Limit);
            }
            self.used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(request.bytes)
                })
                .map(|_| ())
                .map_err(|_| AllocationError::Overflow)
        }

        fn release(&self, bytes: u64) {
            let _ = self
                .used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_sub(bytes)
                });
        }
    }

    struct CompletedTask;

    #[async_trait]
    impl RunTaskCompletion for CompletedTask {
        async fn wait(&self) -> Result<(), StepError> {
            Ok(())
        }
    }

    struct NoopCloseControl;

    impl StreamCloseControl for NoopCloseControl {
        fn record_close(&self, _reason: StreamCloseReason) -> Result<(), StepError> {
            Ok(())
        }
    }

    fn event(sequence: u64) -> RunEvent {
        RunEvent {
            request: RequestId::parse("req_stream_batch_retry").expect("request id"),
            plan_digest: tobkiri_canon::Digest::hash(b"stream batch retry"),
            sequence,
            kind: RunEventKind::StepStarted {
                step: format!("step-{sequence}"),
            },
        }
    }

    fn event_sequence(value: &CoreValue) -> i64 {
        value
            .get_key("sequence")
            .expect("event sequence")
            .as_i64()
            .expect("integer event sequence")
    }

    fn assert_sequences(batch: &CoreValue, expected: &[i64]) {
        let actual = batch
            .array()
            .expect("event batch array")
            .iter()
            .map(|event| event_sequence(&event))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    fn encoded_sequences(buffer: &CoreBuffer) -> Vec<i64> {
        let budget: Arc<dyn AllocationBudget> = Arc::new(TrackingBudget::new(0));
        let batch = CoreValue::parse_guest(buffer.as_bytes(), &budget).expect("encoded batch");
        batch
            .array()
            .expect("encoded event batch array")
            .iter()
            .map(|event| event_sequence(&event))
            .collect()
    }

    #[tokio::test]
    async fn retained_batch_retries_with_new_max_without_losing_owned_events() {
        let event_budget = Arc::new(TrackingBudget::new(0));
        let stream_budget = Arc::new(TrackingBudget::new(2));
        let event_budget_dyn: Arc<dyn AllocationBudget> = event_budget.clone();
        let stream_budget_dyn: Arc<dyn AllocationBudget> = stream_budget.clone();
        let (sender, events) = mpsc::channel(4);
        for sequence in 1..=4 {
            sender.try_send(event(sequence)).expect("queue run event");
        }
        let source = RunStream {
            events,
            result: None,
            completion: None,
            task_completion: Arc::new(CompletedTask),
            generation_bound: false,
            physical_completion: None,
            close_control: Arc::new(NoopCloseControl),
            stream_budget: stream_budget_dyn,
            event_budget: event_budget_dyn,
            max_batch_bytes: 1024 * 1024,
            terminal_seen: false,
            terminal_outcome: None,
            ended: false,
            pending_batch: None,
            pending_batch_offset: 0,
            pending_event: None,
            empty_value: None,
            empty_buffer: None,
        };
        let mut stream = CoreStream::new(source);

        let oversized = stream.pull_final(4).await.unwrap_err();
        assert_eq!(oversized.code, "batch-too-large");
        assert!(event_budget.used.load(Ordering::Acquire) > 0);
        assert!(stream_budget.used.load(Ordering::Acquire) > 0);

        let still_oversized = stream.pull_final(2).await.unwrap_err();
        assert_eq!(still_oversized.code, "batch-too-large");
        assert!(event_budget.used.load(Ordering::Acquire) > 0);

        let first = stream.pull_final(1).await.expect("smaller encoded retry");
        assert_eq!(encoded_sequences(&first), vec![1]);
        drop(first);

        let middle = stream.pull(2).await.expect("bounded value retry");
        assert_sequences(&middle, &[2, 3]);
        drop(middle);
        assert!(event_budget.used.load(Ordering::Acquire) > 0);

        let last = stream.pull_final(2).await.expect("remaining encoded event");
        assert_eq!(encoded_sequences(&last), vec![4]);
        drop(last);

        assert_eq!(event_budget.used.load(Ordering::Acquire), 0);
        assert_eq!(stream_budget.used.load(Ordering::Acquire), 0);
    }
}

//! Bounded delivery of the already-read original manifest to its actual parser.
use super::*;
use std::io::{Cursor, Write as _};

const PAGE_BYTES: usize = 192 * 1024;
const INLINE_PREFIX: &[u8] =
    b"{\"format\":\"io.tobkiri.native-catalog-manifest-parse.v1\",\"scope\":";
const STREAM_PREFIX: &[u8] =
    b"{\"format\":\"io.tobkiri.native-catalog-manifest-stream.v1\",\"scope\":";
const PAGE_REQUEST: &str = "io.tobkiri.native-catalog-manifest-page.v1";

pub(in super::super) struct ManifestDelivery {
    io: CatalogIo,
    scope: CoreValue,
    position: usize,
}

pub(super) async fn observe<S: BootstrapInputOwner>(
    review: &mut Review,
    pack: &mut ReviewPackBorrow<'_, S>,
    caller: ReviewCaller,
    io: CatalogIo,
) -> Result<CatalogIo> {
    let scope = actual_call_scope(pack)?;
    let bytes = io.manifest_slice().context("reached manifest missing")?;
    let length = bytes.len();
    let (input, streaming) = manifest_call(&scope, bytes, pack.input_budget)?;
    bundle_calls(review, caller)._manifest_input = Some(input.clone());
    let mut local = Some(io);
    if streaming {
        let mut pending = pack
            .work
            .get()
            .manifest_delivery
            .lock()
            .map_err(|_| anyhow::anyhow!("manifest delivery is unavailable"))?;
        anyhow::ensure!(
            pending.is_none(),
            "previous manifest delivery is still live"
        );
        *pending = Some(ManifestDelivery {
            io: local.take().expect("prepared manifest"),
            scope,
            position: 0,
        });
    }

    // An outer error keeps the streamed snapshot in Work until the original
    // worker has retired. The observed result also stays in the private review.
    bundle_calls(review, caller).manifest =
        Some(pack.observe_fixed_call(2, &input, "manifest").await?);
    if let Some(io) = local {
        return Ok(io);
    }
    let delivery = pack
        .work
        .get()
        .manifest_delivery
        .lock()
        .map_err(|_| anyhow::anyhow!("manifest delivery is unavailable"))?
        .take()
        .context("actual manifest delivery is missing")?;
    if matches!(
        bundle_calls(review, caller).manifest.as_ref(),
        Some(BootstrapIdentityOutcome::Returned(_))
    ) {
        anyhow::ensure!(
            delivery.position == length,
            "manifest parser returned before the exact bytes were delivered"
        );
    }
    Ok(delivery.io)
}

fn manifest_call(
    scope: &CoreValue,
    bytes: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> Result<(CoreBuffer, bool)> {
    const BYTES_FIELD: &[u8] = b",\"bytes\":\"";
    const INLINE_END: &[u8] = b"\"}";
    let scope = scope.encode_guest(budget)?;
    let inline_size = bytes
        .len()
        .div_ceil(3)
        .checked_mul(4)
        .and_then(|n| {
            n.checked_add(INLINE_PREFIX.len() + scope.len() + BYTES_FIELD.len() + INLINE_END.len())
        })
        .context("manifest frame size overflow")?;
    let streaming = inline_size > MAX_BYTES;
    let mut out = CoreBuffer::builder(budget, MAX_BYTES);
    if streaming {
        out.append(STREAM_PREFIX)?;
        out.append(scope.as_bytes())?;
        out.append(b",\"length\":")?;
        append_position(&mut out, bytes.len())?;
        out.append(b"}")?;
    } else {
        out.append(INLINE_PREFIX)?;
        out.append(scope.as_bytes())?;
        out.append(BYTES_FIELD)?;
        crate::original_authority::catalog::append_base64(&mut out, bytes)?;
        out.append(INLINE_END)?;
    }
    Ok((out.finish()?, streaming))
}

fn append_position(
    out: &mut tobkiri_canon::CoreBufferBuilder,
    position: usize,
) -> std::result::Result<(), tobkiri_canon::AllocationError> {
    let mut scratch = [0_u8; 20];
    let mut cursor = Cursor::new(scratch.as_mut_slice());
    write!(cursor, "{position}").map_err(|_| tobkiri_canon::AllocationError::Overflow)?;
    let len = cursor.position() as usize;
    out.append(&scratch[..len])
}

pub(in super::super) fn inspect<S: BootstrapInputOwner>(
    context: NativeImportContext<'_, State<S>>,
    work: ControlHandle<Work<S>>,
) -> Result<NativeImportOperation> {
    let input = context
        .input()
        .context("manifest page request is missing")?;
    anyhow::ensure!(input.len() <= 512, "manifest page request is too large");
    let frame = CoreValue::parse_guest(input.as_bytes(), context.allocation_owners().graph())?;
    denied::exact(&frame, &["format", "scope", "offset"])?;
    anyhow::ensure!(
        denied::field(&frame, "format")?.as_str() == Some(PAGE_REQUEST),
        "manifest page format differs"
    );
    let scope = denied::field(&frame, "scope")?;
    let offset = usize::try_from(
        denied::field(&frame, "offset")?
            .as_i64()
            .context("manifest page offset is not an integer")?,
    )?;
    let custody = work.project(|value| value as &(dyn std::any::Any + Send + Sync));
    context.inspect_retaining(custody, move |output| {
        let state = work.get();
        if !state.invocation.same_invocation(output.invocation())
            || state.phase.load(Ordering::Acquire) != CATALOG_PARSE
        {
            return Err(NativeDataIoError::Retired);
        }
        state.source.check_live()?;
        let mut pending = state
            .manifest_delivery
            .lock()
            .map_err(|_| NativeDataIoError::Unavailable)?;
        let delivery = pending.as_mut().ok_or(NativeDataIoError::Unavailable)?;
        if !denied::same_scope(&scope, &delivery.scope) || offset != delivery.position {
            return Err(NativeDataIoError::Unavailable);
        }
        let bytes = delivery
            .io
            .manifest_slice()
            .ok_or(NativeDataIoError::Unavailable)?;
        let end = bytes.len().min(offset.saturating_add(PAGE_BYTES));
        let bytes = bytes
            .get(offset..end)
            .filter(|page| !page.is_empty())
            .ok_or(NativeDataIoError::Unavailable)?;
        let page = page_response(state, offset, bytes, output.allocation_owners().graph())
            .map_err(|_| NativeDataIoError::Capacity)?;
        state.source.check_live()?;
        if state.phase.load(Ordering::Acquire) != CATALOG_PARSE {
            return Err(NativeDataIoError::Retired);
        }
        output.charge_work(page.len() as u64)?;
        output.append(page.as_bytes())?;
        delivery.position = end;
        Ok(())
    })
}

fn page_response<S>(
    state: &Work<S>,
    offset: usize,
    bytes: &[u8],
    budget: &Arc<dyn AllocationBudget>,
) -> std::result::Result<CoreBuffer, tobkiri_canon::AllocationError> {
    let mut out = CoreBuffer::builder(budget, PAGE_BYTES / 3 * 4 + 256);
    out.append(b"{\"format\":\"io.tobkiri.native-inspection-response.v1\",\"scope\":")?;
    Scope::original(&state.invocation).write(&mut out)?;
    out.append(b",\"result\":{\"kind\":\"manifest-page\",\"offset\":")?;
    append_position(&mut out, offset)?;
    out.append(b",\"bytes\":\"")?;
    crate::original_authority::catalog::append_base64(&mut out, bytes)?;
    out.append(b"\"}}")?;
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tobkiri_canon::{AllocationError, AllocationRequest};

    struct FixtureBudget;

    impl AllocationBudget for FixtureBudget {
        fn reserve(&self, request: AllocationRequest) -> Result<(), AllocationError> {
            if request.bytes > MAX_BYTES as u64 {
                return Err(AllocationError::Limit);
            }
            Ok(())
        }

        fn release(&self, _: u64) {}
    }

    #[test]
    fn selects_a_descriptor_for_the_actual_installed_manifest_size() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(FixtureBudget);
        let scope = CoreValue::parse_guest(br#"["a","b","1","1"]"#, &budget).unwrap();
        let length = 3_637_178;
        let bytes = vec![b'a'; length];
        let (frame, streaming) = manifest_call(&scope, &bytes, &budget).unwrap();
        assert!(streaming);
        assert!(frame.len() <= 512);
        let frame = CoreValue::parse_guest(frame.as_bytes(), &budget).unwrap();
        denied::exact(&frame, &["format", "scope", "length"]).unwrap();
        assert_eq!(
            frame.get_key("format").unwrap().as_str(),
            Some("io.tobkiri.native-catalog-manifest-stream.v1")
        );
        assert_eq!(
            frame.get_key("length").unwrap().as_i64(),
            Some(length as i64)
        );
        assert!(denied::same_scope(&frame.get_key("scope").unwrap(), &scope));
        assert_eq!(length.div_ceil(PAGE_BYTES), 19);
    }

    #[test]
    fn retains_the_exact_small_raw_manifest_frame() {
        let budget: Arc<dyn AllocationBudget> = Arc::new(FixtureBudget);
        let scope = CoreValue::parse_guest(br#"["a","b","1","1"]"#, &budget).unwrap();
        let (frame, streaming) = manifest_call(&scope, b"\xff\xfe", &budget).unwrap();
        assert!(!streaming);
        assert_eq!(
            frame.as_bytes(),
            br#"{"format":"io.tobkiri.native-catalog-manifest-parse.v1","scope":["a","b","1","1"],"bytes":"//4="}"#
        );
    }
}

//! Genuine Wasmtime allocations with a portable injected accounting proof.
//! Actual native root proof is covered by the supported Core/Store suites.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tobkiri_canon::Digest;
use tobkiri_gate::{CapacityLedger, CoreControl, NativeSetupAccount, NativeSetupLease};
use wasmtime::{
    Instance, Memory, MemoryType, Module, Ref, RefType, ResourceLimiter, Table, TableType,
};

struct Proof;
impl NativeSetupLease for Proof {
    fn validate(&self) -> Result<(), GateError> {
        Ok(())
    }
    fn allocation_domain(&self) -> Digest {
        Digest::hash(b"native-store-fixture")
    }
}
fn funding() -> (NativeSetupAccount, NativeSetupInvocation) {
    let control = CoreControl::default();
    let ledger = CapacityLedger::new();
    let account = ledger
        .native_setup_account(&control, || Ok(Arc::new(Proof)))
        .unwrap();
    let invocation = account.begin().unwrap();
    (account, invocation)
}

#[cfg(unix)]
#[tokio::test]
async fn declared_read_only_port_limits_clock_calls_and_traps_wasi() -> anyhow::Result<()> {
    use std::{collections::BTreeMap, fs, time::SystemTime};
    use tobkiri_canon::ids::{OpName, ProfileId, ShapeRef};
    use wasmtime::component::Val;

    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir(root.join("wit"))?;
    fs::write(
        root.join("wit/pack.wit"),
        "package local:read-only-test@1.0.0; interface observe { sample: func() -> u64; call-wasi: func(); }",
    )?;
    fs::write(
        root.join("wit/observe.shape.json"),
        br#"{"cardinality":"one","streams":{},"callbacks":{}}"#,
    )?;
    fs::write(
        root.join("component.wasm"),
        wat::parse_str(
            r#"(component
                (type $clock (instance (export "now-ms" (func (result u64)))))
                (import "tobkiri:core/clock@1.2.0" (instance $clock (type $clock)))
                (type $cli (instance
                    (type $status (result))
                    (export "exit" (func (param "status" $status)))))
                (import "wasi:cli/exit@0.2.6" (instance $cli (type $cli)))
                (alias export $clock "now-ms" (func $now))
                (alias export $cli "exit" (func $exit))
                (core func $now (canon lower (func $now)))
                (core func $exit (canon lower (func $exit)))
                (core module $entry
                    (import "host" "now" (func $now (result i64)))
                    (import "host" "exit" (func $exit (param i32)))
                    (func (export "sample") (result i64)
                        call $now drop
                        call $now drop
                        call $now)
                    (func (export "call-wasi") i32.const 0 call $exit))
                (core instance $entry (instantiate $entry
                    (with "host" (instance
                        (export "now" (func $now))
                        (export "exit" (func $exit))))))
                (alias core export $entry "sample" (core func $sample))
                (alias core export $entry "call-wasi" (core func $call-wasi))
                (func $sample (result u64) (canon lift (core func $sample)))
                (func $call-wasi (canon lift (core func $call-wasi)))
                (instance $observe
                    (export "sample" (func $sample))
                    (export "call-wasi" (func $call-wasi)))
                (export "local:read-only-test/observe@1.0.0" (instance $observe)))"#,
        )?,
    )?;
    let manifest = tobkiri_manifest::generate_manifest(
        root,
        br#"{
            "format":"tobkiri.pack/1","id":"local.read-only-test","version":"1.0.0",
            "publisher_key":null,"runtime":{"kind":"wasm","component":"component.wasm",
                "toolchain":"wat-test/1","config":null},
            "shapes":[{"name":"local.read-only-test.observe","version":"1.0","kind":"port",
                "wit":"wit/pack.wit"}],
            "ports":{"provides":[{"shape":"local.read-only-test.observe","version":"1.0",
                "optional":false}],"consumes":[],"untyped":[]},
            "flows":[],"overlays":[],"stores":[],
            "permissions":{"wasm":{"fuel_per_call":100000,"memory_mib":1,
                "wall_ms":10000,"table_elements":16,"output_bytes":32},
                "loops":{"max_iterations":1,"max_wall_ms":100,"max_cost_units":1}},
            "ui":null,"files":["component.wasm","wit/observe.shape.json","wit/pack.wit"]
        }"#,
    )?;
    fs::write(root.join("pack.json"), manifest)?;
    let pack = tobkiri_manifest::verify_directory(root, &BTreeMap::new())?;
    let shape = ShapeRef::parse("local.read-only-test.observe@1.0")?;
    let profile = ProfileId::parse("test-profile")?;
    for (operation, max_calls, expected_trap) in [
        (
            "sample",
            2,
            Some("native read-only clock allowance exhausted"),
        ),
        ("sample", 3, None),
        ("call-wasi", 0, Some("wasi:cli/exit@0.2.6#exit")),
    ] {
        let operation = OpName::parse(operation)?;
        let (account, invocation) = funding();
        let deadline = invocation.deadline()?;
        let engine = WasmEngine::new_with_control(invocation.control())?;
        let mut store = engine.native_setup_store(invocation, ())?;
        let port = store
            .prepare_declared_read_only_port(
                &pack, &shape, &operation, &profile, deadline, max_calls,
            )
            .await?;
        let result = port.invoke(&[]).await;
        if let Some(expected_trap) = expected_trap {
            assert!(
                format!(
                    "{:#}",
                    result.expect_err("the prohibited import call must trap")
                )
                .contains(expected_trap)
            );
        } else {
            let values = result?;
            let [Val::U64(timestamp)] = values.as_slice() else {
                anyhow::bail!("wall-clock timestamp is missing")
            };
            assert!(u128::from(*timestamp) <= SystemTime::UNIX_EPOCH.elapsed()?.as_millis());
        }
        assert!(
            store
                .prepare_declared_read_only_port(
                    &pack, &shape, &operation, &profile, deadline, max_calls
                )
                .await
                .is_err()
        );
        drop(store);
        assert_eq!(account.snapshot()?.charged_bytes, 0);
    }
    Ok(())
}

struct ObserveDrop {
    account: NativeSetupAccount,
    observed_charge: Arc<AtomicU64>,
}
impl Drop for ObserveDrop {
    fn drop(&mut self) {
        self.observed_charge.store(
            self.account.snapshot().unwrap().charged_bytes,
            Ordering::Release,
        );
    }
}

#[tokio::test]
async fn actual_guest_memory_remains_charged_through_store_data_destruction() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let observed = Arc::new(AtomicU64::new(0));
    let mut owned = engine
        .native_setup_store(
            invocation,
            ObserveDrop {
                account: account.clone(),
                observed_charge: observed.clone(),
            },
        )
        .unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    if engine.engine().is_pulley() {
        assert!(store_bytes > 2 * WASM_STACK_BYTES);
    } else {
        assert_eq!(store_bytes, WASM_STACK_BYTES);
    }
    {
        let store = owned.store.as_mut().unwrap();
        Memory::new_async(&mut *store, MemoryType::new(2, None))
            .await
            .unwrap();
    }
    let expected = store_bytes + 2 * 65536;
    assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
    drop(engine);
    // Retiring starts cleanup; it must not refund still-owned memory.
    owned.retire();
    assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
    drop(owned);
    assert_eq!(observed.load(Ordering::Acquire), expected);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn shared_host_reservation_and_stack_deny_real_guest_growth_before_allocation() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let mut owned = engine.native_setup_store(invocation.clone(), ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let store = owned.store.as_mut().unwrap();
    assert!(
        Memory::new_async(&mut *store, MemoryType::new(1024, None))
            .await
            .is_err()
    );
    assert_eq!(account.snapshot().unwrap().charged_bytes, store_bytes);
    let memory = Memory::new_async(&mut *store, MemoryType::new(2, None))
        .await
        .unwrap();
    let remaining = NATIVE_SETUP_MEMORY_BYTES - account.snapshot().unwrap().charged_bytes;
    // A host copy's preallocation reservation, not a physically allocated buffer.
    let output = invocation
        .reserve(CapacityKind::AbiMarshal, remaining)
        .unwrap();
    assert!(memory.grow_async(&mut *store, 1).await.is_err());
    assert_eq!(memory.size(&*store), 2);
    assert_eq!(
        account.snapshot().unwrap().charged_bytes,
        NATIVE_SETUP_MEMORY_BYTES
    );
    drop(output);
    assert_eq!(memory.grow_async(&mut *store, 1).await.unwrap(), 2);
    assert_eq!(memory.size(&*store), 3);
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn calls_keep_original_deadline_and_spent_fuel_then_retire_without_refund() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let expected_deadline = invocation.deadline().unwrap();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let module = Module::new(engine.engine(), wat::parse_str(
        "(module (func (export \"work\") (local i32) i32.const 1000 local.set 0 (loop $again local.get 0 i32.const 1 i32.sub local.tee 0 br_if $again)))"
    ).unwrap()).unwrap();
    let mut owned = engine.native_setup_store(invocation.clone(), 42).unwrap();
    assert!(engine.native_setup_store(invocation.clone(), 43).is_err());
    assert_eq!(*owned.data(), 42);
    assert_eq!(owned.original_deadline(), expected_deadline);
    assert_eq!(owned.fuel_remaining().unwrap(), FUEL);
    let function = {
        let store = owned.store.as_mut().unwrap();
        let instance = Instance::new_async(&mut *store, &module, &[])
            .await
            .unwrap();
        instance
            .get_typed_func::<(), ()>(&mut *store, "work")
            .unwrap()
    };
    function
        .call_async(owned.store.as_mut().unwrap(), ())
        .await
        .unwrap();
    let after_first = owned.fuel_remaining().unwrap();
    function
        .call_async(owned.store.as_mut().unwrap(), ())
        .await
        .unwrap();
    assert!(after_first < FUEL && owned.fuel_remaining().unwrap() < after_first);
    assert_eq!(owned.original_deadline(), expected_deadline);
    let live_bytes = account.snapshot().unwrap().charged_bytes;
    owned.retire();
    engine.engine().increment_epoch();
    let result = function.call_async(owned.store.as_mut().unwrap(), ()).await;
    let Err(error) = result else {
        panic!("retired native Store ran");
    };
    if engine.engine().is_pulley() {
        // A retired account refuses admission of the next fiber interpreter.
        assert!(matches!(
            error.downcast_ref::<wasmtime::component::HostAllocationError>(),
            Some(wasmtime::component::HostAllocationError::Unavailable)
        ));
    } else {
        assert!(format!("{error:#}").contains("component instance retired"));
    }
    assert_eq!(account.snapshot().unwrap().charged_bytes, live_bytes);
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    assert!(engine.native_setup_store(invocation, 44).is_err());
}

#[tokio::test]
async fn another_engine_account_or_exhausted_root_cannot_construct_a_store() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let unrelated = CoreControl::default();
    let wrong_engine = WasmEngine::new_with_control(&unrelated).unwrap();
    assert!(
        wrong_engine
            .native_setup_store(invocation.clone(), ())
            .is_err()
    );
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let held = invocation
        .reserve(CapacityKind::VfsBuffer, NATIVE_SETUP_MEMORY_BYTES)
        .unwrap();
    assert!(engine.native_setup_store(invocation.clone(), ()).is_err());
    assert_eq!(
        account.snapshot().unwrap().charged_bytes,
        NATIVE_SETUP_MEMORY_BYTES
    );
    drop(held);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    // A valid attempt that failed admission cannot silently reset fuel later.
    assert!(engine.native_setup_store(invocation, ()).is_err());
}

#[cfg(all(target_os = "macos", feature = "macos-pulley"))]
#[tokio::test]
async fn pulley_store_requires_interpreter_capacity_before_construction() {
    use wasmtime::component::HostAllocationError;

    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let occupied_bytes = NATIVE_SETUP_MEMORY_BYTES - WASM_STACK_BYTES;
    let occupied = invocation
        .reserve(CapacityKind::AbiMarshal, occupied_bytes)
        .unwrap();
    let Err(error) = engine.native_setup_store(invocation, ()) else {
        panic!("constructed an interpreter without funding its stack");
    };
    assert_eq!(
        error.downcast_ref::<HostAllocationError>(),
        Some(&HostAllocationError::Limit)
    );
    assert_eq!(account.snapshot().unwrap().charged_bytes, occupied_bytes);
    drop(occupied);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn preadmission_memory_type_rejection_cannot_refund_live_memory() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let mut owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let store = owned.store.as_mut().unwrap();
    let memory = Memory::new_async(&mut *store, MemoryType::new(2, None))
        .await
        .unwrap();
    for pages in 2..=3 {
        let expected = store_bytes + pages * 65536;
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        assert!(
            memory
                .grow_async(&mut *store, u32::MAX as u64)
                .await
                .is_err()
        );
        assert_eq!(memory.size(&*store), pages);
        assert_eq!(store.data().limits.memory_used as u64, pages * 65536);
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        if pages == 2 {
            assert_eq!(memory.grow_async(&mut *store, 1).await.unwrap(), pages);
        }
    }
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn preadmission_table_overflow_cannot_refund_live_elements() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let mut owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let store = owned.store.as_mut().unwrap();
    let table = Table::new_async(
        &mut *store,
        TableType::new(RefType::FUNCREF, 2, None),
        Ref::Func(None),
    )
    .await
    .unwrap();
    for elements in 2..=3 {
        let expected = store_bytes + elements * size_of::<usize>() as u64 * 2;
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        assert!(
            table
                .grow_async(&mut *store, u64::MAX, Ref::Func(None))
                .await
                .is_err()
        );
        assert_eq!(table.size(&*store), elements);
        assert_eq!(store.data().limits.table_used as u64, elements);
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        if elements == 2 {
            assert_eq!(
                table
                    .grow_async(&mut *store, 1, Ref::Func(None))
                    .await
                    .unwrap(),
                elements
            );
        }
    }
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

// Only this callback-contract fixture deliberately delegates declared maxima to
// Wasmtime, to force its deterministic post-admission failure path. Production
// AggregateLimits continues checking maxima before permitting any allocation.
struct MaximumFailureProbe(AggregateLimits);
impl ResourceLimiter for MaximumFailureProbe {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.0.memory_growing(current, desired, None)
    }
    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.0.memory_grow_failed(error)
    }
    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.0.table_growing(current, desired, None)
    }
    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.0.table_grow_failed(error)
    }
}

#[tokio::test]
async fn admitted_maximum_failure_refunds_only_that_attempts_memory_or_table_delta() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let physical = PhysicalOwner::new(&invocation).unwrap();
    let mut store = Store::new(
        engine.engine(),
        MaximumFailureProbe(AggregateLimits {
            memory_cap: NATIVE_SETUP_MEMORY_BYTES as usize,
            table_cap: TABLE_ELEMENTS,
            memory_used: 0,
            table_used: 0,
            last_memory_growth: 0,
            last_table_growth: 0,
            physical: Some(physical.physical()),
            last_physical_memory: 0,
            last_physical_table: 0,
        }),
    );
    store.limiter(|state| state);
    let memory = Memory::new_async(&mut store, MemoryType::new(2, Some(3)))
        .await
        .unwrap();
    let table = Table::new_async(
        &mut store,
        TableType::new(RefType::FUNCREF, 2, Some(3)),
        Ref::Func(None),
    )
    .await
    .unwrap();
    for live in 2..=3 {
        let expected = WASM_STACK_BYTES + live * (65536 + size_of::<usize>() as u64 * 2);
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        assert!(memory.grow_async(&mut store, 2).await.is_err());
        assert_eq!(memory.size(&store), live);
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        assert_eq!(store.data().0.memory_used as u64, live * 65536);
        assert_eq!(store.data().0.last_physical_memory, 0);
        assert!(
            table
                .grow_async(&mut store, 2, Ref::Func(None))
                .await
                .is_err()
        );
        assert_eq!(table.size(&store), live);
        assert_eq!(account.snapshot().unwrap().charged_bytes, expected);
        assert_eq!(store.data().0.table_used as u64, live);
        assert_eq!(store.data().0.last_physical_table, 0);
        if live == 2 {
            assert_eq!(memory.grow_async(&mut store, 1).await.unwrap(), live);
            assert_eq!(
                table
                    .grow_async(&mut store, 1, Ref::Func(None))
                    .await
                    .unwrap(),
                live
            );
        }
    }
    drop(store);
    assert!(account.snapshot().unwrap().charged_bytes > 0);
    drop(physical);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn actual_graph_and_component_copies_remain_charged_after_store_destruction() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let owners = owned.allocation_owners().clone();
    let graph = tobkiri_canon::CoreValue::string("retained graph", owners.graph()).unwrap();
    let graph_bytes = account.snapshot().unwrap().charged_bytes - store_bytes;
    assert!(graph_bytes > 0);
    let shared = graph.clone();
    assert_eq!(
        account.snapshot().unwrap().charged_bytes,
        store_bytes + graph_bytes
    );
    let component = wasmtime::component::BudgetedString::copy_from(
        "retained component copy",
        owners.component(),
        0,
    )
    .unwrap();
    let both_bytes = account.snapshot().unwrap().charged_bytes - store_bytes;
    assert!(both_bytes > graph_bytes);
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, both_bytes);
    assert!(tobkiri_canon::CoreValue::string("after retirement", owners.graph()).is_err());
    drop(graph);
    assert_eq!(account.snapshot().unwrap().charged_bytes, both_bytes);
    drop(component);
    assert_eq!(account.snapshot().unwrap().charged_bytes, graph_bytes);
    drop(shared);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    drop(owners);
    crate::reap_allocation_owners().unwrap();
}

#[tokio::test]
async fn graph_and_component_share_checked_depth_bytes_and_irrevocable_host_work() {
    use tobkiri_canon::{AllocationError, AllocationKind, AllocationRequest, MAX_DEPTH};
    use wasmtime::component::{HostAllocationError, HostAllocationKind, HostAllocationRequest};
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let owners = owned.allocation_owners();
    let request = AllocationRequest {
        kind: AllocationKind::Temporary,
        bytes: 0,
        elements: 0,
        depth: 0,
        work: 0,
    };
    assert_eq!(
        owners.graph().reserve(AllocationRequest {
            depth: MAX_DEPTH as u32 + 1,
            ..request
        }),
        Err(AllocationError::Depth)
    );
    // These are preallocation-admission checks, not actual buffer allocations.
    owners
        .graph()
        .reserve(AllocationRequest {
            bytes: 1,
            ..request
        })
        .unwrap();
    assert_eq!(
        owners.graph().reserve(AllocationRequest {
            bytes: u64::MAX,
            ..request
        }),
        Err(AllocationError::Overflow)
    );
    assert_eq!(account.snapshot().unwrap().charged_bytes, store_bytes + 1);
    owners
        .component()
        .reserve(HostAllocationRequest {
            kind: HostAllocationKind::Temporary,
            bytes: 0,
            elements: 0,
            depth: 0,
            // Pulley charges work for the interpreter allocation at admission.
            work: FUEL - (store_bytes - WASM_STACK_BYTES),
        })
        .unwrap();
    owners.graph().release(1);
    assert_eq!(account.snapshot().unwrap().charged_bytes, store_bytes);
    assert_eq!(
        owners
            .graph()
            .clone()
            .reserve(AllocationRequest { work: 1, ..request }),
        Err(AllocationError::Limit)
    );
    assert_eq!(
        owners.component().reserve(HostAllocationRequest {
            kind: HostAllocationKind::Temporary,
            bytes: 0,
            elements: 1,
            depth: 0,
            work: 0,
        }),
        Err(HostAllocationError::Limit)
    );
    assert_eq!(owned.fuel_remaining().unwrap(), FUEL);
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn codec_admission_honors_expiry_and_cancellation_but_allows_real_cleanup() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let cancel = CoreCancellation::new_with_control(invocation.control()).unwrap();
    let retirement = tokio_util::sync::CancellationToken::new();
    // A test-only already-expired deadline exercises admission, without sleep
    // or changing the production constructor's fixed original 30-second limit.
    let expired = crate::allocation::native_owners(
        &invocation,
        Instant::now() - Duration::from_secs(1),
        &cancel,
        &retirement,
        FUEL,
    )
    .unwrap();
    assert!(tobkiri_canon::CoreValue::string("expired", expired.graph()).is_err());
    drop(expired);
    crate::reap_allocation_owners().unwrap();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let owners = owned.allocation_owners().clone();
    let value = tobkiri_canon::CoreValue::string("live before cancel", owners.graph()).unwrap();
    assert!(account.snapshot().unwrap().charged_bytes > store_bytes);
    owned.cancellation().cancel();
    assert!(tobkiri_canon::CoreValue::string("cancelled", owners.graph()).is_err());
    drop(value);
    assert_eq!(account.snapshot().unwrap().charged_bytes, store_bytes);
    drop(owned);
    drop(owners);
    crate::reap_allocation_owners().unwrap();
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn codec_weak_handle_retains_original_metadata_until_final_block_reap() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let control = invocation.control().clone();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let owned = engine.native_setup_store(invocation, ()).unwrap();
    let owners = owned.allocation_owners().clone();
    let weak = Arc::downgrade(owners.graph());
    let value = tobkiri_canon::CoreValue::string("physical value", owners.graph()).unwrap();
    drop(owned);
    assert!(account.snapshot().unwrap().charged_bytes > 0);
    drop(value);
    drop(owners);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    assert_eq!(crate::reap_allocation_owners().unwrap(), 0);
    assert!(weak.upgrade().is_some());
    let held_metadata = control.usage().bytes;
    let upgraded = weak.upgrade().unwrap();
    drop(weak);
    assert_eq!(crate::reap_allocation_owners().unwrap(), 0);
    assert_eq!(control.usage().bytes, held_metadata);
    drop(upgraded);
    assert_eq!(crate::reap_allocation_owners().unwrap(), 1);
    assert!(control.usage().bytes < held_metadata);
}

#[tokio::test]
async fn closed_empty_capture_cannot_be_rebound_or_open_an_ambient_source() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let mut owned = engine.native_setup_store(invocation, ()).unwrap();
    let store_bytes = account.snapshot().unwrap().charged_bytes;
    let capture = owned.seal_captured_inputs(&[]).unwrap();
    assert!(capture.is_empty());
    assert_eq!(capture.descriptors().len(), 0);
    assert!(capture.read_range(0, 0, 1).is_err());
    assert!(owned.seal_captured_inputs(&[]).is_err());
    assert!(owned.captured_inputs().unwrap().is_empty());
    assert_eq!(account.snapshot().unwrap().charged_bytes, store_bytes);
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    assert!(capture.read_range(0, 0, 0).is_err());
    drop(capture);
    crate::reap_allocation_owners().unwrap();
}

#[tokio::test]
async fn cancellation_parent_refuses_foreign_and_precancelled_without_refund_or_retry() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    for foreign in [false, true] {
        let (account, invocation) = funding();
        let deadline = invocation.deadline().unwrap();
        let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
        let unrelated = CoreControl::default();
        let parent = CoreCancellation::new_with_control(if foreign {
            &unrelated
        } else {
            invocation.control()
        })
        .unwrap();
        if !foreign {
            parent.cancel();
        }
        assert!(
            engine
                .native_setup_store_with_cancellation_parent(invocation.clone(), (), &parent)
                .is_err()
        );
        assert_eq!(invocation.deadline().unwrap(), deadline);
        assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
        // A refused construction never creates a replacement Store attempt.
        assert!(engine.native_setup_store(invocation, ()).is_err());
    }
}

#[tokio::test]
async fn store_child_cancel_is_local_and_retains_parent_after_handle_drop() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let parent = CoreCancellation::new_with_control(invocation.control()).unwrap();
    let owned = engine
        .native_setup_store_with_cancellation_parent(invocation, (), &parent)
        .unwrap();
    assert!(owned.cancellation().is_direct_child_of(&parent));
    owned.cancellation().cancel();
    assert!(!parent.is_cancelled());
    assert_eq!(
        owned.cancellation().cause(),
        Some(tobkiri_gate::CancellationCause::Explicit)
    );
    drop(parent);
    assert!(owned.cancellation().is_cancelled());
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_inflight_guest_observes_parent_cancel_with_original_grace_and_budget() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, invocation) = funding();
    let deadline = invocation.deadline().unwrap();
    let engine = WasmEngine::new_with_control(invocation.control()).unwrap();
    let parent = CoreCancellation::new_with_control(invocation.control()).unwrap();
    let mut owned = engine
        .native_setup_store_with_cancellation_parent(invocation, (), &parent)
        .unwrap();
    let module = Module::new(engine.engine(), wat::parse_str(
        "(module (import \"fixture\" \"pace\" (func $pace)) (func (export \"run\") (loop $again call $pace br $again)))"
    ).unwrap()).unwrap();
    let guest = {
        let store = owned.store.as_mut().unwrap();
        // Fixture-only pacing prevents fuel exhaustion from hiding the real
        // epoch cancellation. It creates no IO or Profile authority. Cancellation
        // starts INSIDE the first actual guest call, not before instantiation.
        let signal = parent.clone();
        let pace = wasmtime::Func::wrap(&mut *store, move || {
            if !signal.is_cancelled() {
                signal.cancel();
            }
            std::thread::sleep(Duration::from_millis(1));
        });
        let instance = Instance::new_async(&mut *store, &module, &[pace.into()])
            .await
            .unwrap();
        instance
            .get_typed_func::<(), ()>(&mut *store, "run")
            .unwrap()
    };
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        guest.call_async(owned.store.as_mut().unwrap(), ()),
    )
    .await
    .expect("actual cancellation failed to stop the guest");
    let error = result.expect_err("cancelled infinite guest completed");
    assert!(
        format!("{error:#}").contains("component cancelled after grace period"),
        "{error:#}"
    );
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(
        owned
            .store
            .as_ref()
            .unwrap()
            .data()
            .cancel_observed
            .is_some()
    );
    assert_eq!(owned.original_deadline(), deadline);
    assert!(Instant::now() < deadline);
    assert!(owned.fuel_remaining().unwrap() > 0);
    assert!(owned.cancellation().is_direct_child_of(&parent));
    drop(owned);
    assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
}

#[tokio::test]
async fn racing_parent_cancellation_cannot_leave_an_unsignalled_store() {
    let _serial = crate::allocation::TEST_CUSTODY.lock().await;
    let (account, first) = funding();
    let engine = WasmEngine::new_with_control(first.control()).unwrap();
    for invocation in std::iter::once(first).chain((0..7).map(|_| account.begin().unwrap())) {
        let parent = CoreCancellation::new_with_control(invocation.control()).unwrap();
        let signal = parent.clone();
        let cancel = std::thread::spawn(move || signal.cancel());
        let result = engine.native_setup_store_with_cancellation_parent(invocation, (), &parent);
        cancel.join().unwrap();
        if let Ok(store) = result {
            assert!(store.cancellation().is_direct_child_of(&parent));
            drop(parent);
            assert!(store.cancellation().is_cancelled());
            assert_eq!(
                store.cancellation().cause(),
                Some(tobkiri_gate::CancellationCause::Explicit)
            );
            drop(store);
        }
        assert_eq!(account.snapshot().unwrap().charged_bytes, 0);
    }
}

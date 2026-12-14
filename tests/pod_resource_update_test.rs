use nautilus::core::state::{PodResources, PodState, PodStatus, VmPodAttempt};
use nautilus::proto::runtime::v1::{
    runtime_service_server::RuntimeService, HugepageLimit, LinuxContainerResources,
    PodSandboxStatusRequest, RemovePodSandboxRequest, StopPodSandboxRequest,
    UpdatePodSandboxResourcesRequest,
};
use nautilus::{Config, NautilusRuntimeService, StateManager};
use std::sync::Arc;
use tonic::{Code, Request};

fn service(db: &Arc<StateManager>) -> NautilusRuntimeService {
    NautilusRuntimeService::new(Arc::new(Config::default()), db.clone())
}

async fn update(
    service: &NautilusRuntimeService,
    id: &str,
    config: &PodResources,
) -> Result<(), Code> {
    service
        .update_pod_sandbox_resources(Request::new(UpdatePodSandboxResourcesRequest {
            pod_sandbox_id: id.into(),
            overhead: config.overhead.clone(),
            resources: config.resources.clone(),
        }))
        .await
        .map(|_| ())
        .map_err(|e| e.code())
}

async fn observed(service: &NautilusRuntimeService, verbose: bool) -> Option<PodResources> {
    let status = service
        .pod_sandbox_status(Request::new(PodSandboxStatusRequest {
            pod_sandbox_id: "native".into(),
            verbose,
        }))
        .await
        .unwrap()
        .into_inner();
    status
        .info
        .get("nautilus.podResources")
        .map(|value| serde_json::from_str(value).unwrap())
}

#[tokio::test]
async fn replaces_the_snapshot_and_accepts_kubelet_rollback_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(StateManager::new(tmp.path()).unwrap());
    let old = PodResources {
        resources: Some(LinuxContainerResources {
            cpu_quota: 50_000,
            memory_limit_in_bytes: 128 << 20,
            ..Default::default()
        }),
        overhead: None,
    };
    let new = PodResources {
        resources: Some(LinuxContainerResources {
            cpu_quota: -1,
            hugepage_limits: vec![HugepageLimit {
                page_size: "2MB".into(),
                limit: 2 << 20,
            }],
            unified: [("memory.low".into(), "4096".into())].into(),
            ..Default::default()
        }),
        overhead: Some(LinuxContainerResources {
            memory_limit_in_bytes: 16 << 20,
            ..Default::default()
        }),
    };
    let pod = PodState {
        id: "native".into(),
        runtime_handler: "runc".into(),
        status: PodStatus::Running,
        cgroup_parent: "kubepods-pod123.slice".into(),
        containers: vec!["peer".into()],
        sandbox_resources: Some(old.clone()),
        ..Default::default()
    };
    db.save_pod_state(&pod).await.unwrap();
    {
        let runtime = service(&db);
        assert_eq!(observed(&runtime, true).await.as_ref(), Some(&old));
        for _ in 0..2 {
            update(&runtime, "native", &new).await.unwrap();
            assert_eq!(observed(&runtime, true).await.as_ref(), Some(&new));
        }
        assert!(observed(&runtime, false).await.is_none());
    }
    drop(db);
    let db = Arc::new(StateManager::new(tmp.path()).unwrap());
    let runtime = service(&db);
    assert_eq!(observed(&runtime, true).await, Some(new));
    update(&runtime, "native", &PodResources::default())
        .await
        .unwrap();
    assert_eq!(
        observed(&runtime, true).await,
        Some(PodResources::default())
    );
    update(&runtime, "native", &old).await.unwrap();
    assert_eq!(observed(&runtime, true).await, Some(old));
    let saved = db.get_pod_state("native").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        serde_json::to_value(pod).unwrap()
    );
}

#[tokio::test]
async fn rejects_unknown_inactive_and_unsupported_sandboxes_without_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(StateManager::new(tmp.path()).unwrap());
    let runtime = service(&db);
    let next = PodResources::default();
    assert_eq!(
        update(&runtime, "", &next).await,
        Err(Code::InvalidArgument)
    );
    assert_eq!(
        update(&runtime, "unknown", &next).await,
        Err(Code::NotFound)
    );
    for (id, handler, status, code) in [
        ("vm", "vm", PodStatus::Running, Code::Unimplemented),
        ("wasi", "wasi", PodStatus::Running, Code::Unimplemented),
        (
            "stopped",
            "runc",
            PodStatus::Succeeded,
            Code::FailedPrecondition,
        ),
        (
            "creating",
            "runc",
            PodStatus::Pending,
            Code::FailedPrecondition,
        ),
    ] {
        db.save_pod_state(&PodState {
            id: id.into(),
            runtime_handler: handler.into(),
            status,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(update(&runtime, id, &next).await, Err(code));
        assert!(db
            .get_pod_state(id)
            .await
            .unwrap()
            .unwrap()
            .sandbox_resources
            .is_none());
    }
}

#[tokio::test]
async fn disconnect_after_dispatch_keeps_resize_ordered_with_stop_and_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(StateManager::new(tmp.path()).unwrap());
    db.save_pod_state(&PodState {
        id: "native".into(),
        runtime_handler: "runc".into(),
        status: PodStatus::Running,
        ..Default::default()
    })
    .await
    .unwrap();
    let runtime = service(&db);
    let next = PodResources::default();
    // On the single-thread runtime polling once dispatches the update. Drop
    // the client's future before the spawned commit can run.
    let mut rpc = Box::pin(update(&runtime, "native", &next));
    assert!(futures::poll!(&mut rpc).is_pending());
    drop(rpc);
    for _ in 0..2 {
        runtime
            .stop_pod_sandbox(Request::new(StopPodSandboxRequest {
                pod_sandbox_id: "native".into(),
            }))
            .await
            .unwrap();
        let saved = db.get_pod_state("native").await.unwrap().unwrap();
        assert_eq!(saved.status, PodStatus::Succeeded);
        assert_eq!(saved.sandbox_resources.as_ref(), Some(&next));
        assert_eq!(observed(&runtime, true).await.as_ref(), Some(&next));
    }
    for _ in 0..2 {
        runtime
            .remove_pod_sandbox(Request::new(RemovePodSandboxRequest {
                pod_sandbox_id: "native".into(),
            }))
            .await
            .unwrap();
        assert_eq!(update(&runtime, "native", &next).await, Err(Code::NotFound));
        assert!(db.get_pod_state("native").await.unwrap().is_none());
    }
}

#[test]
fn reads_records_written_before_sandbox_resource_tracking() {
    let mut legacy = serde_json::to_value(PodState::default()).unwrap();
    legacy.as_object_mut().unwrap().remove("sandbox_resources");
    assert!(serde_json::from_value::<PodState>(legacy)
        .unwrap()
        .sandbox_resources
        .is_none());
}

#[tokio::test]
async fn vm_notifications_preserve_boot_capacity_across_downsize_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Arc::new(StateManager::new(tmp.path()).unwrap());
    let runtime = service(&db);
    let limits = |quota, period, memory| PodResources {
        resources: Some(LinuxContainerResources {
            cpu_quota: quota,
            cpu_period: period,
            memory_limit_in_bytes: memory,
            ..Default::default()
        }),
        overhead: Some(LinuxContainerResources {
            memory_limit_in_bytes: 128 << 20,
            ..Default::default()
        }),
    };
    let boot = limits(80_000, 100_000, 513 << 20);
    db.save_pod_state(&PodState {
        id: "vm".into(),
        runtime_handler: "vm".into(),
        status: PodStatus::Running,
        vm_attempt: Some(VmPodAttempt {
            attempt: 1,
            ready_network: None,
            guest_pod_limits: false,
            boot_resources: Some(boot.clone()),
        }),
        sandbox_resources: Some(boot.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let smaller = limits(40_000, 100_000, 384 << 20);
    update(&runtime, "vm", &smaller).await.unwrap();
    let mut changed_overhead = smaller.clone();
    changed_overhead.overhead = None;
    for rejected in [
        limits(41_000, 50_000, 384 << 20),
        limits(40_000, 50_000, 514 << 20),
        changed_overhead,
    ] {
        assert_eq!(
            update(&runtime, "vm", &rejected).await,
            Err(Code::FailedPrecondition)
        );
    }
    let pod = db.get_pod_state("vm").await.unwrap().unwrap();
    assert_eq!(pod.sandbox_resources, Some(smaller));
    assert_eq!(pod.vm_attempt.unwrap().boot_resources.as_ref(), Some(&boot));
    update(&runtime, "vm", &boot).await.unwrap();
    assert_eq!(
        db.get_pod_state("vm")
            .await
            .unwrap()
            .unwrap()
            .sandbox_resources,
        Some(boot)
    );
}

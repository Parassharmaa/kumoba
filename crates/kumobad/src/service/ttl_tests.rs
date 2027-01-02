use super::{EntrySnapshot, ExpiryCause, ReapAction, deadline_from_seconds, now_ms, reap_action};
use crate::{
    events::{DeleteReason, EventKind, StopReason},
    model::{CreateRequest, Meta, NetworkSpec, RenewLeasesRequest, UpdateRequest},
    testing::Daemon,
};
use kumoba::State;
use std::{collections::BTreeMap, sync::atomic::Ordering, time::Duration};

fn base_meta() -> Meta {
    Meta {
        id: "sbx".into(),
        image: "default".into(),
        labels: BTreeMap::new(),
        cpu: 1,
        memory_mib: 512,
        auto_stop_minutes: 5,
        auto_hibernate_minutes: 0,
        auto_delete_minutes: Some(10),
        max_lifetime_seconds: None,
        lease_seconds: None,
        delete_on_expiry: false,
        expires_at_ms: None,
        lease_expires_at_ms: None,
        network: NetworkSpec::default(),
        egress_routes: Vec::new(),
        created_at_ms: 1_000,
        started_at_ms: Some(1_000),
        stopped_at_ms: None,
        ephemeral: false,
        moved_from: None,
        imported_at_ms: None,
        network_changed_at_ms: None,
        forked_from: None,
        pool_owner: None,
    }
}

#[test]
fn reap_policy_unconditionally_expires_hard_ttl_and_lease_regardless_of_active_operations() {
    let busy = EntrySnapshot {
        activity_ms: 100_000,
        stopped_at_ms: 0,
        operations: 3,
    };

    // Without hard deadlines, active operations prevent idle auto-stop.
    let mut meta = base_meta();
    assert_eq!(reap_action(State::Running, &meta, busy, 1_000_000), None);

    // With an expired maxLifetimeSeconds, reap triggers even when operations > 0.
    meta.expires_at_ms = Some(50_000);
    meta.delete_on_expiry = true;
    assert_eq!(
        reap_action(State::Running, &meta, busy, 50_000),
        Some(ReapAction::ForceExpire {
            cause: ExpiryCause::MaxLifetime,
            delete: true,
        })
    );

    // Expired lease triggers even with operations > 0 when maxLifetime is not expired.
    meta.expires_at_ms = Some(500_000);
    meta.lease_expires_at_ms = Some(60_000);
    meta.delete_on_expiry = false;
    assert_eq!(
        reap_action(State::Running, &meta, busy, 60_000),
        Some(ReapAction::ForceExpire {
            cause: ExpiryCause::LeaseExpired,
            delete: false,
        })
    );

    // autoDeleteMinutes == Some(0) also triggers immediate delete on hard expiry.
    meta.auto_delete_minutes = Some(0);
    assert_eq!(
        reap_action(State::Running, &meta, busy, 60_000),
        Some(ReapAction::ForceExpire {
            cause: ExpiryCause::LeaseExpired,
            delete: true,
        })
    );

    // Deadline arithmetic saturates cleanly without overflow.
    assert_eq!(deadline_from_seconds(1_000, 60), 61_000);
    assert_eq!(deadline_from_seconds(u64::MAX - 5, 60), u64::MAX);
}

#[tokio::test]
async fn hard_max_lifetime_force_reaps_running_sandbox_with_active_operation_and_open_preview() {
    let daemon = Daemon::with_guest();
    let runtime = daemon.runtime_with(Duration::from_secs(10), 4).await;
    let service = daemon.service(runtime).await;

    let created = service
        .create(
            CreateRequest {
                image: "default".into(),
                labels: BTreeMap::from([("run".into(), "ttl-test".into())]),
                cpu: 1,
                memory_mib: 512,
                auto_stop_minutes: 0,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: None,
                max_lifetime_seconds: Some(30),
                lease_seconds: None,
                delete_on_expiry: true,
                network: NetworkSpec::default(),
                egress_routes: Vec::new(),
                start: false,
                wait_ms: 0,
                placement: serde_json::Map::new(),
            },
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id.clone();
    assert!(created.meta.expires_at_ms.is_some());
    service.start(&id).await.unwrap();

    // Hold BOTH an active operation AND an open preview guard so activeOperations == 2, openPreviews == 1.
    let _op_guard = service.operation(&id).await.unwrap();
    let (_preview_guard, _agent) = service
        .preview_agent(&id, Duration::from_secs(5))
        .await
        .unwrap();
    let entry = service.entry(&id).await.unwrap();
    let summary = service.summary(&entry).unwrap();
    assert_eq!(summary.active_operations, 2);
    assert_eq!(summary.open_previews, 1);

    // Move expires_at_ms into the past and run reap().
    let expired = now_ms().saturating_sub(1_000);
    {
        let mut meta = entry.meta.lock().expect("meta lock");
        meta.expires_at_ms = Some(expired);
    }
    entry.expires_at_ms.store(expired, Ordering::SeqCst);

    service.reap().await;

    // Sandbox must be unconditionally force-stopped and deleted despite active ops & preview!
    assert!(service.entry(&id).await.is_err());

    let page = service.events_page(None, 100).await.unwrap();
    assert!(page.events.iter().any(|ev| {
        ev.sandbox_id == id
            && ev.kind == EventKind::Stopped
            && ev.stop_reason() == Some(StopReason::MaxLifetime)
    }));
    assert!(page.events.iter().any(|ev| {
        ev.sandbox_id == id
            && ev.kind == EventKind::Deleted
            && ev.delete_reason() == Some(DeleteReason::MaxLifetime)
    }));

    let metrics = crate::metrics::host(&service).await.into_string();
    assert!(metrics.contains("kumobad_sandboxes_stopped_total{reason=\"max_lifetime\"} 1"));
    assert!(metrics.contains("kumobad_sandboxes_deleted_reasons_total{reason=\"max_lifetime\"} 1"));
}

#[tokio::test]
async fn renewable_lease_extends_on_renew_and_force_reaps_on_expiry() {
    let daemon = Daemon::with_guest();
    let runtime = daemon.runtime_with(Duration::from_secs(10), 4).await;
    let service = daemon.service(runtime).await;

    let created = service
        .create(
            CreateRequest {
                image: "default".into(),
                labels: BTreeMap::from([("run".into(), "lease-test".into())]),
                cpu: 1,
                memory_mib: 512,
                auto_stop_minutes: 0,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: None,
                max_lifetime_seconds: None,
                lease_seconds: Some(10),
                delete_on_expiry: true,
                network: NetworkSpec::default(),
                egress_routes: Vec::new(),
                start: false,
                wait_ms: 0,
                placement: serde_json::Map::new(),
            },
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id.clone();
    let initial_lease = created.meta.lease_expires_at_ms.unwrap();
    service.start(&id).await.unwrap();

    // Renew the lease to 120 seconds and verify deadline moved forward and survives reap().
    let renewed = service
        .renew_leases(RenewLeasesRequest {
            ids: vec![id.clone(), "missing-id".into()],
            lease_seconds: Some(120),
        })
        .await
        .unwrap();
    assert_eq!(renewed.renewed.len(), 1);
    assert_eq!(renewed.renewed[0].id, id);
    assert!(renewed.renewed[0].lease_expires_at_ms > initial_lease);
    assert_eq!(renewed.failed.len(), 1);
    assert_eq!(renewed.failed[0].id, "missing-id");

    service.reap().await;
    let entry = service.entry(&id).await.unwrap();
    assert_eq!(service.summary(&entry).unwrap().state, "started");

    // Hold an open operation and expire the lease.
    let _op_guard = service.operation(&id).await.unwrap();
    let expired = now_ms().saturating_sub(1_000);
    {
        let mut meta = entry.meta.lock().expect("meta lock");
        meta.lease_expires_at_ms = Some(expired);
    }
    entry.lease_expires_at_ms.store(expired, Ordering::SeqCst);

    service.reap().await;
    assert!(service.entry(&id).await.is_err());

    let page = service.events_page(None, 100).await.unwrap();
    assert!(page.events.iter().any(|ev| {
        ev.sandbox_id == id
            && ev.kind == EventKind::Stopped
            && ev.stop_reason() == Some(StopReason::LeaseExpired)
    }));
    assert!(page.events.iter().any(|ev| {
        ev.sandbox_id == id
            && ev.kind == EventKind::Deleted
            && ev.delete_reason() == Some(DeleteReason::LeaseExpired)
    }));

    let metrics = crate::metrics::host(&service).await.into_string();
    assert!(metrics.contains("kumobad_sandboxes_stopped_total{reason=\"lease_expired\"} 1"));
    assert!(
        metrics.contains("kumobad_sandboxes_deleted_reasons_total{reason=\"lease_expired\"} 1")
    );
}

#[tokio::test]
async fn patch_update_sets_and_clears_hard_ttl_and_lease() {
    let daemon = Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(5), 4).await;
    let service = daemon.service(runtime).await;

    let created = service
        .create(
            CreateRequest {
                image: "default".into(),
                labels: BTreeMap::new(),
                cpu: 1,
                memory_mib: 512,
                auto_stop_minutes: 0,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: None,
                max_lifetime_seconds: None,
                lease_seconds: None,
                delete_on_expiry: false,
                network: NetworkSpec::default(),
                egress_routes: Vec::new(),
                start: false,
                wait_ms: 0,
                placement: serde_json::Map::new(),
            },
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id;
    assert!(created.meta.expires_at_ms.is_none());
    assert!(created.meta.lease_expires_at_ms.is_none());

    let patch: UpdateRequest = serde_json::from_value(serde_json::json!({
        "maxLifetimeSeconds": 60,
        "leaseSeconds": 30,
        "deleteOnExpiry": true
    }))
    .unwrap();
    let updated = service.update(&id, patch).await.unwrap();
    assert_eq!(updated.summary.meta.max_lifetime_seconds, Some(60));
    assert_eq!(updated.summary.meta.lease_seconds, Some(30));
    assert!(updated.summary.meta.delete_on_expiry);
    assert!(updated.summary.meta.expires_at_ms.is_some());
    assert!(updated.summary.meta.lease_expires_at_ms.is_some());

    // Passing explicit null clears both deadlines.
    let clear: UpdateRequest = serde_json::from_value(serde_json::json!({
        "maxLifetimeSeconds": null,
        "leaseSeconds": null,
        "deleteOnExpiry": false
    }))
    .unwrap();
    let cleared = service.update(&id, clear).await.unwrap();
    assert!(cleared.summary.meta.max_lifetime_seconds.is_none());
    assert!(cleared.summary.meta.expires_at_ms.is_none());
    assert!(cleared.summary.meta.lease_seconds.is_none());
    assert!(cleared.summary.meta.lease_expires_at_ms.is_none());
    assert!(!cleared.summary.meta.delete_on_expiry);
}

#[tokio::test]
async fn lease_renewal_does_not_block_on_another_busy_sandbox_lock() {
    let daemon = Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(5), 4).await;
    let service = daemon.service(runtime).await;

    let make = || CreateRequest {
        image: "default".into(),
        labels: BTreeMap::new(),
        cpu: 1,
        memory_mib: 512,
        auto_stop_minutes: 0,
        auto_hibernate_minutes: 0,
        auto_delete_minutes: None,
        max_lifetime_seconds: None,
        lease_seconds: Some(30),
        delete_on_expiry: false,
        network: NetworkSpec::default(),
        egress_routes: Vec::new(),
        start: false,
        wait_ms: 0,
        placement: serde_json::Map::new(),
    };
    let a = service.create(make(), false).await.unwrap().meta.id;
    let b = service.create(make(), false).await.unwrap().meta.id;

    // Hold the VM lock on `a` as if a long boot/export/control call were running.
    let entry_a = service.entry(&a).await.unwrap();
    let _busy_vm_lock = entry_a.sandbox.lock().await;

    let renewed = tokio::time::timeout(
        Duration::from_secs(2),
        service.renew_leases(RenewLeasesRequest {
            ids: vec![a.clone(), b.clone()],
            lease_seconds: Some(120),
        }),
    )
    .await
    .expect("renew_leases must not block on entry.sandbox lock")
    .unwrap();
    assert_eq!(renewed.renewed.len(), 2);
    assert!(renewed.failed.is_empty());
}

#[tokio::test]
async fn starting_expired_sandbox_returns_409_and_import_preserves_deadlines() {
    let daemon = Daemon::new();
    let runtime = daemon.runtime_with(Duration::from_secs(5), 4).await;
    let service = daemon.service(runtime).await;

    let created = service
        .create(
            CreateRequest {
                image: "default".into(),
                labels: BTreeMap::from([("run".into(), "exp".into())]),
                cpu: 1,
                memory_mib: 512,
                auto_stop_minutes: 0,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: None,
                max_lifetime_seconds: Some(600),
                lease_seconds: Some(120),
                delete_on_expiry: true,
                network: NetworkSpec::default(),
                egress_routes: Vec::new(),
                start: false,
                wait_ms: 0,
                placement: serde_json::Map::new(),
            },
            false,
        )
        .await
        .unwrap();
    let id = created.meta.id.clone();
    let orig_expires = created.meta.expires_at_ms.unwrap();

    // Export and import: expiresAtMs is preserved and leaseExpiresAtMs is re-armed.
    let (mut export, _guard, _) = service.export(&id).await.unwrap();
    let mut bytes = Vec::new();
    while let Some(chunk) = export.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    let imported = service.import(&bytes[..], None).await.unwrap();
    assert_eq!(imported.meta.expires_at_ms, Some(orig_expires));
    assert!(imported.meta.lease_expires_at_ms.is_some());
    assert_eq!(imported.meta.max_lifetime_seconds, Some(600));
    assert_eq!(imported.meta.lease_seconds, Some(120));
    assert!(imported.meta.delete_on_expiry);

    // Expire the stopped sandbox and verify start returns 409 sandbox_expired.
    let entry = service.entry(&id).await.unwrap();
    let past = now_ms().saturating_sub(1_000);
    {
        let mut meta = entry.meta.lock().expect("meta lock");
        meta.expires_at_ms = Some(past);
    }
    entry.expires_at_ms.store(past, Ordering::SeqCst);
    let err = service.start(&id).await.unwrap_err();
    assert_eq!(err.status(), 409);
    assert_eq!(err.reason(), Some("sandbox_expired"));
}

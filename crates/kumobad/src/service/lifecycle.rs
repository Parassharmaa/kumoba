use super::{
    ApiError, ApiResult, Entry, OperationGuard, SHUTDOWN_DEADLINE, SHUTDOWN_PARALLEL,
    SHUTDOWN_STOP, Service, Stale, deadline_from_seconds, idle_for, log, log_error, network_policy,
    now_ms, settled_since,
};
use crate::{
    events::{DeleteReason, Event, EventKind, ResumeReason, StopReason},
    model::{Archived, CreateRequest, MAX_IMAGE_NAME, Meta, Summary, check_label_keys},
    stderr::Level,
};
use kumoba::{Network, Reservation, Sandbox, SandboxConfig, State};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;

impl Service {
    pub async fn create(&self, request: CreateRequest, ephemeral: bool) -> ApiResult<Summary> {
        self.create_inner(request, ephemeral, None).await
    }

    pub(crate) async fn create_pool_warm(
        &self,
        request: CreateRequest,
        pool_name: &str,
    ) -> ApiResult<Summary> {
        self.create_inner(request, true, Some(pool_name.to_string()))
            .await
    }

    async fn create_inner(
        &self,
        request: CreateRequest,
        ephemeral: bool,
        pool_owner: Option<String>,
    ) -> ApiResult<Summary> {
        self.admit_lifecycle()?;
        self.admit_new()?;
        let (routes_table, egress_routes) =
            self.compile_egress_routes(&request.egress_routes, None)?;
        let config = self.sandbox_config(&request)?;
        #[cfg(test)]
        let _gate = self.copy_gate.read().await;
        let mut sandbox = self.create_sandbox(config).await?;
        if !routes_table.is_empty()
            && let Err(error) = sandbox.set_egress_routes(routes_table.clone())
        {
            let id = sandbox.id().to_string();
            return Err(self.abandon(sandbox, &id, error.into()).await);
        }
        let created_at_ms = now_ms();
        let expires_at_ms = request
            .max_lifetime_seconds
            .map(|seconds| deadline_from_seconds(created_at_ms, seconds));
        let lease_expires_at_ms = request
            .lease_seconds
            .map(|seconds| deadline_from_seconds(created_at_ms, u64::from(seconds)));
        let meta = Meta {
            id: sandbox.id().to_string(),
            image: request.image,
            labels: request.labels,
            cpu: sandbox.config().vcpus,
            memory_mib: sandbox.config().memory_mib,
            auto_stop_minutes: request.auto_stop_minutes,
            auto_hibernate_minutes: request.auto_hibernate_minutes,
            auto_delete_minutes: request.auto_delete_minutes,
            max_lifetime_seconds: request.max_lifetime_seconds,
            lease_seconds: request.lease_seconds,
            delete_on_expiry: request.delete_on_expiry,
            expires_at_ms,
            lease_expires_at_ms,
            network: request.network,
            egress_routes,
            created_at_ms,
            started_at_ms: None,
            stopped_at_ms: None,
            ephemeral,
            moved_from: None,
            imported_at_ms: None,
            network_changed_at_ms: None,
            forked_from: None,
            pool_owner,
        };
        if let Err(error) = self.persist_async(&meta).await {
            return Err(self.abandon(sandbox, &meta.id, error).await);
        }
        if !routes_table.is_empty() {
            Self::log_routes_applied(&meta.id, &routes_table);
        }
        let entry = self.new_entry(meta.clone(), sandbox, 0);
        self.entries
            .write()
            .await
            .insert(meta.id.clone(), entry.clone());
        self.record_async(Event::new(
            EventKind::Created,
            &meta.id,
            meta.labels,
            meta.created_at_ms,
        ))
        .await;
        self.summary(&entry)
    }

    pub async fn export(&self, id: &str) -> ApiResult<(kumoba::Export, OperationGuard, u64)> {
        self.admit_lifecycle()?;
        let entry = self.entry(id).await?;
        let mut sandbox = entry.sandbox.lock().await;
        if self.observe_async(&entry, &mut sandbox).await? != State::Stopped {
            return Err(ApiError::Status(
                409,
                "stop the sandbox before exporting it".into(),
            ));
        }
        let meta = entry.meta();
        let archived =
            serde_json::to_value(Archived::of(&meta)).expect("archived metadata serializes");
        let serde_json::Value::Object(host) = archived else {
            unreachable!("archived metadata is an object");
        };
        let export = sandbox.export(host).await?;
        let operation = entry.begin(false);
        drop(sandbox);
        Ok((export, operation, crate::model::stop_marker(&meta)))
    }

    #[allow(clippy::too_many_lines)]
    pub async fn import<R: tokio::io::AsyncRead + Unpin>(
        &self,
        archive: R,
        moved_from: Option<String>,
    ) -> ApiResult<Summary> {
        self.admit_lifecycle()?;
        self.admit_new()?;
        if moved_from.as_deref().is_some_and(|key| {
            key.is_empty() || key.len() > MAX_IMAGE_NAME * 2 || key.chars().any(char::is_control)
        }) {
            return Err(ApiError::bad_request("invalid movedFrom"));
        }
        let importing = self.runtime.read_archive(archive).await?;
        let largest = self
            .config
            .images
            .values()
            .filter_map(|image| std::fs::metadata(image).ok())
            .filter(std::fs::Metadata::is_file)
            .map(|image| image.len())
            .max()
            .unwrap_or(0);
        if importing.info().disk_bytes > largest {
            return Err(ApiError::bad_request(format!(
                "the archive's disk holds {} bytes, more than any image on this host ({largest} bytes)",
                importing.info().disk_bytes
            )));
        }
        let archived: Archived =
            serde_json::from_value(serde_json::Value::Object(importing.info().host.clone()))
                .map_err(|error| {
                    ApiError::bad_request(format!(
                        "the archive's sandbox settings are unreadable: {error}"
                    ))
                })?;
        super::check_auto_hibernate(archived.auto_hibernate_minutes)?;
        check_label_keys(&archived.labels).map_err(ApiError::bad_request)?;
        if archived.image.is_empty()
            || archived.image.len() > MAX_IMAGE_NAME
            || archived.image.chars().any(char::is_control)
        {
            return Err(ApiError::bad_request("the archive names an invalid image"));
        }
        let routes_table = self.validate_persisted_routes(&archived.egress_routes, None)?;
        let mut config = SandboxConfig::new(self.config.state_dir.join("imported"));
        config.network = network_policy(&archived.network)?;
        let mut sandbox = importing.finish(config).await?;
        if !routes_table.is_empty()
            && let Err(error) = sandbox.set_egress_routes(routes_table)
        {
            let id = sandbox.id().to_string();
            return Err(self.abandon(sandbox, &id, error.into()).await);
        }
        let now = now_ms();
        let created_at_ms = archived.created_at_ms.unwrap_or(now).min(now);
        let stopped_at_ms = archived.stopped_at_ms.map(|at| at.min(now));
        let expires_at_ms = archived.expires_at_ms.or_else(|| {
            archived
                .max_lifetime_seconds
                .map(|seconds| deadline_from_seconds(created_at_ms, seconds))
        });
        let lease_expires_at_ms = archived
            .lease_seconds
            .map(|seconds| deadline_from_seconds(now, u64::from(seconds)));
        let meta = Meta {
            id: sandbox.id().to_string(),
            image: archived.image,
            labels: archived.labels,
            cpu: sandbox.config().vcpus,
            memory_mib: sandbox.config().memory_mib,
            auto_stop_minutes: archived.auto_stop_minutes,
            auto_hibernate_minutes: archived.auto_hibernate_minutes,
            auto_delete_minutes: archived.auto_delete_minutes,
            max_lifetime_seconds: archived.max_lifetime_seconds,
            lease_seconds: archived.lease_seconds,
            delete_on_expiry: archived.delete_on_expiry,
            expires_at_ms,
            lease_expires_at_ms,
            network: archived.network,
            egress_routes: archived.egress_routes,
            created_at_ms,
            started_at_ms: stopped_at_ms.and_then(|_| archived.started_at_ms.map(|at| at.min(now))),
            stopped_at_ms,
            ephemeral: false,
            moved_from,
            imported_at_ms: Some(now),
            network_changed_at_ms: None,
            forked_from: None,
            pool_owner: None,
        };
        if let Err(error) = self.persist_async(&meta).await {
            return Err(self.abandon(sandbox, &meta.id, error).await);
        }
        let entry = self.new_entry(meta.clone(), sandbox, stopped_at_ms.unwrap_or(0));
        self.entries
            .write()
            .await
            .insert(meta.id.clone(), entry.clone());
        self.record_async(Event::new(
            EventKind::Created,
            &meta.id,
            meta.labels,
            meta.created_at_ms,
        ))
        .await;
        self.summary(&entry)
    }

    pub async fn keep(&self, id: &str) -> ApiResult<()> {
        let entry = self.entry(id).await?;
        let _sandbox = entry.sandbox.lock().await;
        let _meta_write = entry.meta_write.lock().await;
        let previous = entry.meta();
        let mut next = previous.clone();
        next.ephemeral = false;
        self.save_meta_async(id, &next, &previous).await?;
        *entry.meta.lock().expect("meta lock") = next;
        Ok(())
    }

    async fn abandon(&self, mut sandbox: Sandbox, id: &str, error: ApiError) -> ApiError {
        match std::fs::remove_file(self.meta_path(id)) {
            Err(remove) if remove.kind() != std::io::ErrorKind::NotFound => {
                log_error("meta_remove_failed", id, remove);
            }
            _ => {}
        }
        if let Err(delete) = sandbox.delete().await {
            log_error("sandbox_abandon_failed", id, delete);
        }
        error
    }

    pub async fn start(&self, id: &str) -> ApiResult<Summary> {
        self.boot(id, None).await
    }

    pub async fn start_reserved(&self, id: &str, reservation: Reservation) -> ApiResult<Summary> {
        self.boot(id, Some(reservation)).await
    }

    async fn boot(&self, id: &str, reservation: Option<Reservation>) -> ApiResult<Summary> {
        self.admit_lifecycle()?;
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            self.boot_locked(id, &entry, &mut sandbox, reservation, None)
                .await?;
        }
        self.summary(&entry)
    }

    pub(super) async fn boot_locked(
        &self,
        id: &str,
        entry: &Arc<Entry>,
        sandbox: &mut Sandbox,
        reservation: Option<Reservation>,
        resume_reason: Option<ResumeReason>,
    ) -> ApiResult<()> {
        let mut restored = false;
        if self.observe_async(entry, sandbox).await? != State::Running {
            let hibernated = sandbox.is_hibernated();
            self.admit_lifecycle()?;
            if reservation.is_none() && self.drain().is_strict() {
                return Err(ApiError::draining(
                    "kumobad is draining strictly and starts no stopped sandboxes",
                ));
            }
            if entry.hard_deadline_due(now_ms()) {
                return Err(ApiError::Reasoned {
                    status: 409,
                    reason: "sandbox_expired",
                    message: "the sandbox's maxLifetimeSeconds or leaseSeconds deadline has passed; renew the lease or update the deadline with PATCH before starting it".into(),
                });
            }
            let config = sandbox.config();
            if matches!(config.network, Network::Disabled) && !config.secrets.is_empty() {
                return Err(ApiError::bad_request(
                    "the sandbox's network is blocked and it has secrets, so it can't start; open its network, or remove its secrets, for example with a network update that adds dropUnreachableSecrets",
                ));
            }
            let boot = self.metrics.boot();
            let booted = match reservation {
                Some(reservation) => sandbox.start_reserved(reservation).await,
                None => sandbox.start().await,
            };
            boot.ended(&booted);
            if let Some(error) = sandbox.take_restore_error() {
                log("restore_failed", id, Some(ApiError::Status(500, error)));
            } else {
                restored = hibernated;
            }
            booted?;
        }
        self.mark_running(entry);
        if !entry.meta.lock().expect("meta lock").running() {
            self.record_start_async(entry).await;
        }
        entry.stopped_at_ms.store(0, Ordering::SeqCst);
        entry.touch();
        self.observe_async(entry, sandbox).await?;
        if self.shutting_down.load(Ordering::SeqCst) {
            let _ = self.halt(entry, sandbox, StopReason::Shutdown).await;
            self.admit_lifecycle()?;
        }
        if restored {
            self.record_restore_async(entry, resume_reason).await;
        }
        Ok(())
    }

    pub async fn stop(&self, id: &str) -> ApiResult<Summary> {
        self.stop_when(id, None).await
    }

    pub(super) async fn record_memory_async(&self, entry: &Entry, kind: EventKind) {
        let meta = entry.meta();
        self.record_async(Event::new(kind, &meta.id, meta.labels, now_ms()))
            .await;
    }

    pub(super) async fn record_restore_async(&self, entry: &Entry, reason: Option<ResumeReason>) {
        self.record_resumed_async(entry, reason).await;
        entry.restored.send_replace(());
    }

    pub(super) async fn record_resumed_async(&self, entry: &Entry, reason: Option<ResumeReason>) {
        let meta = entry.meta();
        self.record_async(Event::resumed(&meta.id, meta.labels, now_ms(), reason))
            .await;
    }

    pub async fn pause(&self, id: &str) -> ApiResult<Summary> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            if self.observe_async(&entry, &mut sandbox).await? != State::Running {
                return Err(ApiError::not_started(id));
            }
            if !sandbox.is_paused() {
                sandbox.pause().await?;
                self.observe_async(&entry, &mut sandbox).await?;
                self.record_memory_async(&entry, EventKind::Paused).await;
            }
        }
        self.summary(&entry)
    }

    pub async fn resume(&self, id: &str) -> ApiResult<Summary> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if state == State::Stopped && sandbox.is_hibernated() {
                drop(sandbox);
                return self.boot(id, None).await;
            }
            if state != State::Running {
                return Err(ApiError::not_started(id));
            }
            if sandbox.needs_resume() {
                sandbox.resume().await?;
                self.observe_async(&entry, &mut sandbox).await?;
                self.record_memory_async(&entry, EventKind::Resumed).await;
            }
            entry.touch();
        }
        self.summary(&entry)
    }

    pub async fn hibernate(&self, id: &str, idle_ms: Option<u64>) -> ApiResult<Summary> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            if self.observe_async(&entry, &mut sandbox).await? != State::Running {
                return Err(ApiError::not_started(id));
            }
            if let Some(ms) = idle_ms
                && !idle_for(entry.snapshot(), now_ms(), ms)
            {
                return Err(ApiError::not_idle(ms));
            }
            self.hibernate_locked(&entry, &mut sandbox).await?;
        }
        self.summary(&entry)
    }

    pub(super) async fn hibernate_locked(
        &self,
        entry: &Entry,
        sandbox: &mut Sandbox,
    ) -> ApiResult<()> {
        entry.intend(Some(StopReason::Hibernated));
        if let Err(error) = sandbox.hibernate().await {
            if matches!(self.observe_async(entry, sandbox).await, Ok(State::Running)) {
                entry.intend(None);
            }
            return Err(error.into());
        }
        self.stopped_async(entry, sandbox, StopReason::Hibernated)
            .await?;
        Ok(())
    }

    pub async fn fork(
        &self,
        id: &str,
        request: crate::model::ForkRequest,
    ) -> ApiResult<Vec<Summary>> {
        self.admit_lifecycle()?;
        self.admit_new()?;
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        let entry = self.entry(id).await?;
        let parent = entry.meta();
        let children = {
            let mut sandbox = entry.sandbox.lock().await;
            if self.observe_async(&entry, &mut sandbox).await? != State::Running {
                return Err(ApiError::not_started(id));
            }
            sandbox.check_fork_support()?;
            if sandbox.is_paused() {
                sandbox.resume().await?;
                self.record_memory_async(&entry, EventKind::Resumed).await;
            }
            entry.touch();
            let children = self
                .runtime
                .fork(&mut sandbox, request.count.into())
                .await?;
            self.observe_async(&entry, &mut sandbox).await?;
            children
        };
        let mut labels = parent.labels.clone();
        labels.extend(request.labels);
        check_label_keys(&labels).map_err(ApiError::bad_request)?;
        let mut summaries = Vec::with_capacity(children.len());
        let mut children = children.into_iter();
        while let Some(child) = children.next() {
            let created_at_ms = now_ms();
            let expires_at_ms = parent
                .max_lifetime_seconds
                .map(|seconds| deadline_from_seconds(created_at_ms, seconds));
            let lease_expires_at_ms = parent
                .lease_seconds
                .map(|seconds| deadline_from_seconds(created_at_ms, u64::from(seconds)));
            let meta = Meta {
                id: child.id().to_string(),
                image: parent.image.clone(),
                labels: labels.clone(),
                cpu: child.config().vcpus,
                memory_mib: child.config().memory_mib,
                auto_stop_minutes: parent.auto_stop_minutes,
                auto_hibernate_minutes: parent.auto_hibernate_minutes,
                auto_delete_minutes: parent.auto_delete_minutes,
                max_lifetime_seconds: parent.max_lifetime_seconds,
                lease_seconds: parent.lease_seconds,
                delete_on_expiry: parent.delete_on_expiry,
                expires_at_ms,
                lease_expires_at_ms,
                network: parent.network.clone(),
                egress_routes: parent.egress_routes.clone(),
                created_at_ms,
                started_at_ms: None,
                stopped_at_ms: None,
                ephemeral: false,
                moved_from: None,
                imported_at_ms: None,
                network_changed_at_ms: None,
                forked_from: Some(id.to_string()),
                pool_owner: None,
            };
            if let Err(error) = self.persist_async(&meta).await {
                for mut rest in children {
                    let _ = rest.delete().await;
                }
                return Err(self.abandon(child, &meta.id, error).await);
            }
            let child_entry = self.new_entry(meta.clone(), child, 0);
            self.entries
                .write()
                .await
                .insert(meta.id.clone(), child_entry.clone());
            self.record_async(Event::new(
                EventKind::Created,
                &meta.id,
                meta.labels.clone(),
                meta.created_at_ms,
            ))
            .await;
            self.record_start_async(&child_entry).await;
            {
                let mut child = child_entry.sandbox.lock().await;
                self.observe_async(&child_entry, &mut child).await?;
            }
            summaries.push(self.summary(&child_entry)?);
        }
        Ok(summaries)
    }

    pub async fn stop_if_idle(&self, id: &str, idle_ms: u64) -> ApiResult<Summary> {
        self.stop_when(id, Some(idle_ms)).await
    }

    async fn stop_when(&self, id: &str, idle_ms: Option<u64>) -> ApiResult<Summary> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if let Some(idle_ms) = idle_ms
                && state == State::Running
                && !idle_for(entry.snapshot(), now_ms(), idle_ms)
            {
                return Err(ApiError::not_idle(idle_ms));
            }
            self.halt(&entry, &mut sandbox, StopReason::Api).await?;
        }
        self.summary(&entry)
    }

    pub(super) async fn forget(&self, id: &str, entry: &Entry, reason: Option<DeleteReason>) {
        entry.set_last_state(State::Deleted);
        self.unmark_running(entry);
        self.record_deleted_async(entry, reason).await;
        let secrets = {
            let mut entries = self.entries.write().await;
            let secrets = std::mem::take(&mut *entry.secrets.lock().expect("secrets lock"));
            let secret_names: Vec<&str> = secrets.keys().map(String::as_str).collect();
            if !secret_names.is_empty() {
                entries.remove_secret_names(id, &secret_names);
            }
            entries.remove(id);
            secrets
        };
        for (secret, _) in secrets.into_values() {
            let _ = self.store.delete(secret);
        }
        let _ = std::fs::remove_file(self.meta_path(id));
    }

    pub async fn delete_unchanged(
        &self,
        id: &str,
        stopped_at_ms: u64,
        expected: Option<&str>,
    ) -> ApiResult<()> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if state == State::Deleted {
                return Err(ApiError::sandbox_not_found(id));
            }
            let changed = state != State::Stopped
                || sandbox.is_hibernated()
                || crate::model::stop_marker(&entry.meta()) != stopped_at_ms
                || expected
                    .is_some_and(|revision| super::transfer::revision(&entry.meta()) != revision)
                || entry.operations.load(Ordering::SeqCst) > 0;
            if changed {
                return Err(ApiError::Status(
                    409,
                    "the sandbox changed since it was exported, so it was not deleted".into(),
                ));
            }
            sandbox.delete().await?;
            entry.set_last_state(State::Deleted);
            self.unmark_running(&entry);
        }
        self.forget(id, &entry, None).await;
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> ApiResult<()> {
        let entry = self.entry(id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            if self.observe_async(&entry, &mut sandbox).await? == State::Running {
                self.halt(&entry, &mut sandbox, StopReason::Api).await?;
            }
            sandbox.delete().await?;
            entry.set_last_state(State::Deleted);
            self.unmark_running(&entry);
        }
        self.record_deleted_async(&entry, None).await;
        let secrets = {
            let mut entries = self.entries.write().await;
            let secrets = std::mem::take(&mut *entry.secrets.lock().expect("secrets lock"));
            let secret_names: Vec<&str> = secrets.keys().map(String::as_str).collect();
            if !secret_names.is_empty() {
                entries.remove_secret_names(id, &secret_names);
            }
            secrets
        };
        for (secret, _) in secrets.into_values() {
            self.store.delete(secret)?;
        }
        self.entries.write().await.remove(id);
        match std::fs::remove_file(self.meta_path(id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    async fn copy_disk(&self, config: &SandboxConfig) -> kumoba::Result<Sandbox> {
        let copying = std::time::Instant::now();
        let created = self.runtime.create(config.clone()).await;
        if created.is_ok() {
            self.metrics.disk_copied(copying.elapsed());
        }
        created
    }

    async fn create_sandbox(&self, config: SandboxConfig) -> ApiResult<Sandbox> {
        let first = self.copy_disk(&config).await;
        let Some(older_than_ms) = self.config.prune_stopped_on_disk_pressure_ms else {
            return Ok(first?);
        };
        if !matches!(first, Err(kumoba::Error::DiskFull { .. })) {
            return Ok(first?);
        }
        let mut pressure = self.disk_pressure.lock().await;
        let mut stale = self
            .stale_stopped(older_than_ms, settled_since)
            .await
            .into_iter();
        let mut pruned = false;
        let mut poor = false;
        loop {
            let (refused, short) = match self.copy_disk(&config).await {
                Err(
                    refused @ kumoba::Error::DiskFull {
                        needed_bytes,
                        free_bytes,
                        min_free_bytes,
                    },
                ) => (
                    refused,
                    needed_bytes
                        .saturating_add(min_free_bytes)
                        .saturating_sub(free_bytes),
                ),
                created => return Ok(created?),
            };
            let free = self.free_bytes();
            if poor || (!pruned && pressure.backing_off(free)) {
                if pruned {
                    pressure.refused_at(free);
                }
                return Err(refused.into());
            }
            loop {
                let sizes: u64 = stale
                    .as_slice()
                    .iter()
                    .map(|stale| stale.entry.stopped_disk_bytes.load(Ordering::SeqCst))
                    .sum();
                let Some(candidate) = stale
                    .next()
                    .filter(|_| pressure.reclaimable(sizes) >= u128::from(short))
                else {
                    if pruned {
                        pressure.refused_at(free);
                    }
                    return Err(refused.into());
                };
                let size = candidate.entry.stopped_disk_bytes.load(Ordering::SeqCst);
                if let Some(measured) = self.prune_for_pressure(&candidate).await {
                    pressure.freed(size, measured);
                    pruned = true;
                    poor = measured.is_some_and(|bytes| bytes < size / 2);
                    break;
                }
            }
        }
    }

    fn free_bytes(&self) -> Option<u64> {
        self.runtime.disk_space().map(|space| space.free_bytes).ok()
    }

    async fn prune_for_pressure(&self, stale: &Stale) -> Option<Option<u64>> {
        let before = self.free_bytes();
        match self
            .delete_stale(stale, Some(DeleteReason::DiskPressure))
            .await
        {
            Some(Ok(())) => {
                let freed_bytes = before
                    .zip(self.free_bytes())
                    .map(|(before, after)| after.saturating_sub(before));
                crate::stderr::event(
                    Level::Info,
                    "disk_pressure_pruned",
                    serde_json::json!({"sandboxId": stale.id, "freedBytes": freed_bytes, "error": null}),
                );
                Some(freed_bytes)
            }
            Some(Err(error)) => {
                log("disk_pressure_prune_failed", &stale.id, Some(error));
                None
            }
            None => None,
        }
    }

    async fn give_up_async(&self, entry: &Entry) {
        let reason = entry
            .intend(None)
            .map_or(StopReason::Shutdown, |(reason, _)| reason);
        self.record_stop_async(entry, now_ms(), reason).await;
    }

    pub async fn stop_all(self: &Arc<Self>) {
        self.stop_all_within(SHUTDOWN_DEADLINE).await;
    }

    pub async fn stop_all_within(self: &Arc<Self>, deadline: Duration) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.pools().shutdown();
        let entries: Vec<Arc<Entry>> = self.entries.read().await.values().cloned().collect();
        for entry in &entries {
            entry.intend_unless_set(StopReason::Shutdown);
        }
        let slots = Arc::new(Semaphore::new(SHUTDOWN_PARALLEL));
        let mut stops = tokio::task::JoinSet::new();
        for entry in entries.iter().cloned() {
            let service = self.clone();
            let slots = slots.clone();
            stops.spawn(async move {
                let _slot = slots.acquire_owned().await;
                let _ = tokio::time::timeout(SHUTDOWN_STOP, async {
                    let mut sandbox = entry.sandbox.lock().await;
                    if matches!(
                        service.observe_async(&entry, &mut sandbox).await,
                        Ok(State::Running)
                    ) {
                        let _ = service
                            .halt(&entry, &mut sandbox, StopReason::Shutdown)
                            .await;
                    }
                })
                .await;
                service.give_up_async(&entry).await;
            });
        }
        let finished = tokio::time::timeout(deadline, async {
            while stops.join_next().await.is_some() {}
        })
        .await;
        drop(stops);
        if finished.is_err() {
            crate::stderr::event(
                Level::Warn,
                "shutdown_deadline",
                serde_json::json!({"sandboxId": "", "error": null}),
            );
            for entry in &entries {
                self.give_up_async(entry).await;
            }
        }
    }
}

pub(super) fn unique_suffix() -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("{:x}{:x}", now_ms(), COUNTER.fetch_add(1, Ordering::SeqCst))
}

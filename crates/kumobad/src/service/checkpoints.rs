use super::{ApiError, ApiResult, Service, log, now_ms};
use crate::{
    events::{Event, EventKind, StopReason},
    model::{CheckpointSummary, CreateCheckpointRequest, ResetRequest, Summary, check_label_keys},
};
use kumoba::{Network, State};
use std::sync::atomic::Ordering;

impl Service {
    pub async fn create_checkpoint(
        &self,
        request: CreateCheckpointRequest,
    ) -> ApiResult<CheckpointSummary> {
        self.admit_lifecycle()?;
        check_label_keys(&request.labels).map_err(ApiError::bad_request)?;
        if let Some(name) = &request.name {
            kumoba::validate_checkpoint_name(name)?;
        }
        let entry = self.entry(&request.sandbox_id).await?;
        let meta = entry.meta();
        let mut host = serde_json::Map::new();
        host.insert("image".into(), serde_json::Value::String(meta.image));
        let info = {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if state != State::Running && !sandbox.is_hibernated() {
                return Err(ApiError::Status(
                    409,
                    "checkpoint requires a running or hibernated sandbox".into(),
                ));
            }
            let info = self
                .runtime
                .create_checkpoint(&mut sandbox, request.name, request.labels, host)
                .await?;
            self.observe_async(&entry, &mut sandbox).await?;
            info
        };
        Ok(CheckpointSummary::from_info(info))
    }

    pub fn list_checkpoints(&self) -> Vec<CheckpointSummary> {
        self.runtime
            .list_checkpoints()
            .into_iter()
            .map(CheckpointSummary::from_info)
            .collect()
    }

    pub fn get_checkpoint(&self, id_or_name: &str) -> ApiResult<CheckpointSummary> {
        Ok(CheckpointSummary::from_info(
            self.runtime.get_checkpoint(id_or_name)?,
        ))
    }

    pub async fn delete_checkpoint(&self, id_or_name: &str) -> ApiResult<()> {
        self.admit_lifecycle()?;
        self.runtime.delete_checkpoint(id_or_name).await?;
        Ok(())
    }

    pub async fn export_checkpoint(&self, id_or_name: &str) -> ApiResult<kumoba::CheckpointExport> {
        self.admit_lifecycle()?;
        Ok(self.runtime.export_checkpoint(id_or_name).await?)
    }

    pub async fn import_checkpoint<R: tokio::io::AsyncRead + Unpin>(
        &self,
        reader: R,
    ) -> ApiResult<CheckpointSummary> {
        self.admit_lifecycle()?;
        self.admit_new()?;
        let largest = self
            .config
            .images
            .values()
            .filter_map(|image| std::fs::metadata(image).ok())
            .filter(std::fs::Metadata::is_file)
            .map(|image| image.len())
            .max()
            .unwrap_or(0);
        let info = self.runtime.import_checkpoint(reader, largest).await?;
        Ok(CheckpointSummary::from_info(info))
    }

    pub async fn reset(&self, id: &str, request: ResetRequest) -> ApiResult<Summary> {
        self.admit_lifecycle()?;
        let entry = self.entry(id).await?;
        let started = std::time::Instant::now();
        {
            let mut sandbox = entry.sandbox.lock().await;
            let state = self.observe_async(&entry, &mut sandbox).await?;
            if state == State::Deleted {
                return Err(ApiError::sandbox_not_found(id));
            }
            if state == State::Stopped && self.drain().is_strict() {
                return Err(ApiError::draining(
                    "kumobad is draining strictly and starts no stopped sandboxes",
                ));
            }
            let config = sandbox.config();
            if matches!(config.network, Network::Disabled) && !config.secrets.is_empty() {
                return Err(ApiError::bad_request(
                    "the sandbox's network is blocked and it has secrets, so it can't reset; open its network or remove its secrets",
                ));
            }
            entry.desktop_epoch.fetch_add(1, Ordering::SeqCst);
            *entry.desktop.lock().await = None;
            entry.intend(Some(StopReason::Api));
            if let Err(error) = sandbox.reset(request.checkpoint.as_deref(), None).await {
                if sandbox.state().ok() == Some(State::Running) {
                    entry.intend(None);
                }
                let _ = self.observe_async(&entry, &mut sandbox).await;
                return Err(error.into());
            }
            self.metrics.reset_completed(started.elapsed());

            let at_ms = now_ms();
            let checkpoint_id = sandbox.checkpoint_id().map(|cid| cid.to_string());
            let meta_snapshot = {
                let mut meta = entry.meta.lock().expect("meta lock");
                meta.started_at_ms = Some(at_ms);
                meta.stopped_at_ms = None;
                meta.checkpoint_id = checkpoint_id;
                meta.clone()
            };
            if let Err(error) = self.persist_async(&meta_snapshot).await {
                log("meta_persist_failed", &meta_snapshot.id, Some(error));
            }
            entry.intend(None);
            entry.stopped_at_ms.store(0, Ordering::SeqCst);
            entry.stopped_disk_bytes.store(0, Ordering::SeqCst);
            self.mark_running(&entry);
            entry.touch();
            self.observe_async(&entry, &mut sandbox).await?;
            self.record_async(Event::new(
                EventKind::Reset,
                &meta_snapshot.id,
                meta_snapshot.labels,
                at_ms,
            ))
            .await;
            entry.restored.send_replace(());
            if self.shutting_down.load(Ordering::SeqCst) {
                let _ = self.halt(&entry, &mut sandbox, StopReason::Shutdown).await;
                self.admit_lifecycle()?;
            }
        }
        self.summary(&entry)
    }
}

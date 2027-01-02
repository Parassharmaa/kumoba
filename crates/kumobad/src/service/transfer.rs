use super::{ApiError, ApiResult, Service, network_policy, now_ms};
use crate::{
    events::{Event, EventKind},
    model::{ForkRequest, Meta, Summary, check_label_keys},
};
use kumoba::{
    SandboxConfig, State,
    transfer::{Incoming, Outgoing, Profile},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;

#[derive(Serialize, Deserialize)]
pub(crate) struct Probe {
    pub host: String,
    pub profile: Profile,
    pub base: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SendRequest {
    pub id: String,
    pub target: String,
    pub base: Option<String>,
    pub fork: Option<ForkRequest>,
    pub marker: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct Settings {
    source: String,
    target: String,
    parent: Meta,
    count: u8,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Commit {
    pub id: String,
    pub revision: String,
}

pub(crate) fn revision(meta: &Meta) -> String {
    let data = serde_json::to_vec(meta).expect("sandbox metadata serializes");
    let digest = Sha256::digest(data);
    digest
        .iter()
        .fold(String::with_capacity(digest.len() * 2), |mut out, byte| {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("{byte:02x}"));
            out
        })
}

impl Service {
    pub async fn probe_memory(&self, image: &str) -> ApiResult<Probe> {
        if !crate::host::platform().hypervisor_available {
            return Err(ApiError::Status(409, "hypervisor unavailable".into()));
        }
        let base = self
            .config
            .images
            .get(image)
            .and_then(|path| self.digests.digest(path))
            .and_then(|digest| digest.strip_prefix("sha256:").map(str::to_string));
        Ok(Probe {
            host: self.host_id.clone(),
            profile: self.runtime.transfer_profile().await?,
            base,
        })
    }

    pub async fn send_memory(&self, request: SendRequest) -> ApiResult<(Outgoing, String)> {
        self.admit_lifecycle()?;
        let entry = self.entry(&request.id).await?;
        let mut sandbox = entry.sandbox.lock().await;
        let state = self.observe_async(&entry, &mut sandbox).await?;
        let mut parent = entry.meta();
        let revision = revision(&parent);
        let fork = request.fork.is_some();
        let count = if let Some(fork) = request.fork {
            if state != State::Running {
                return Err(ApiError::not_started(&request.id));
            }
            parent.labels.extend(fork.labels);
            check_label_keys(&parent.labels).map_err(ApiError::bad_request)?;
            entry.touch();
            fork.count
        } else {
            if !sandbox.is_hibernated()
                || request.marker.is_none()
                || parent.stopped_at_ms != request.marker
            {
                return Err(ApiError::Status(
                    409,
                    "the hibernated sandbox changed before transfer".into(),
                ));
            }
            if !sandbox.config().secrets.is_empty() {
                return Err(ApiError::Status(
                    409,
                    "remove host secrets before moving a hibernated sandbox".into(),
                ));
            }
            if sandbox.egress_routes().has_loaded_secrets() {
                return Err(ApiError::Status(
                    409,
                    "clear egress route credentials before moving a hibernated sandbox".into(),
                ));
            }
            1
        };
        let settings = Settings {
            source: self.host_id.clone(),
            target: request.target,
            parent,
            count,
        };
        let outgoing = self
            .runtime
            .send_memory(
                &mut sandbox,
                fork,
                request.base,
                serde_json::to_value(settings).unwrap(),
            )
            .await;
        self.observe_async(&entry, &mut sandbox).await?;
        Ok((outgoing?, revision))
    }

    pub async fn commit_move(&self, request: Commit) -> ApiResult<()> {
        let entry = self.entry(&request.id).await?;
        {
            let mut sandbox = entry.sandbox.lock().await;
            if !sandbox.is_hibernated()
                || revision(&entry.meta()) != request.revision
                || !sandbox.config().secrets.is_empty()
                || entry.operations.load(Ordering::SeqCst) != 0
            {
                return Err(ApiError::Status(
                    409,
                    "the source changed during the move; both copies were kept".into(),
                ));
            }
            sandbox.delete().await?;
            entry.set_last_state(State::Deleted);
            self.unmark_running(&entry);
        }
        self.forget(&request.id, &entry, None).await;
        Ok(())
    }

    pub async fn receive_memory<R: tokio::io::AsyncRead + Unpin>(
        &self,
        reader: R,
    ) -> ApiResult<Vec<Summary>> {
        self.admit_lifecycle()?;
        self.admit_new()?;
        let transfer = Incoming::read(reader).await?;
        let settings: Settings = serde_json::from_value(transfer.host().clone())
            .map_err(|_| ApiError::bad_request("bad transfer settings"))?;
        if settings.target != self.host_id || settings.source == self.host_id {
            return Err(ApiError::bad_request("wrong transfer destination"));
        }
        let fork = transfer.fork();
        let parent = settings.parent;
        check_label_keys(&parent.labels).map_err(ApiError::bad_request)?;
        let from = format!("{}.{}", settings.source, parent.id);
        let largest = self
            .config
            .images
            .values()
            .filter_map(|path| std::fs::metadata(path).ok())
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
            .max()
            .unwrap_or(0);
        let routes_table = self.validate_persisted_routes(&parent.egress_routes, None)?;
        let mut config = SandboxConfig::new(
            self.config
                .images
                .get(&parent.image)
                .cloned()
                .unwrap_or_else(|| self.config.state_dir.join("imported")),
        );
        config.vcpus = parent.cpu;
        config.memory_mib = parent.memory_mib;
        config.network = network_policy(&parent.network)?;
        let mut children = transfer
            .receive(&self.runtime, config, largest, settings.count.into())
            .await?;
        let now = now_ms();
        let mut metas = Vec::new();
        let prepare = async {
            self.admit_new()?;
            self.admit_lifecycle()?;
            for child in &mut children {
                if (fork && child.state()? != State::Running) || (!fork && !child.is_hibernated()) {
                    return Err(ApiError::Status(
                        500,
                        "memory transfer did not complete".into(),
                    ));
                }
                if !routes_table.is_empty() {
                    child.set_egress_routes(routes_table.clone())?;
                }
                let mut meta = parent.clone();
                meta.id = child.id().to_string();
                meta.ephemeral = false;
                meta.network_changed_at_ms = None;
                meta.checkpoint_id = None;
                if fork {
                    meta.created_at_ms = now;
                    meta.started_at_ms = Some(now);
                    meta.stopped_at_ms = None;
                    meta.imported_at_ms = None;
                    meta.moved_from = None;
                    meta.forked_from = Some(from.clone());
                } else {
                    meta.imported_at_ms = Some(now);
                    meta.moved_from = Some(format!("memory:{from}@{}", revision(&parent)));
                }
                self.persist_async(&meta).await?;
                metas.push(meta);
            }
            Ok::<_, ApiError>(())
        }
        .await;
        if let Err(error) = prepare {
            for mut child in children {
                let _ = std::fs::remove_file(self.meta_path(&child.id().to_string()));
                let _ = child.delete().await;
            }
            return Err(error);
        }
        self.register_received(metas, children, fork, now).await
    }

    async fn register_received(
        &self,
        metas: Vec<Meta>,
        children: Vec<kumoba::Sandbox>,
        fork: bool,
        now: u64,
    ) -> ApiResult<Vec<Summary>> {
        let mut summaries = Vec::with_capacity(metas.len());
        let mut created_entries = Vec::with_capacity(metas.len());
        for (meta, child) in metas.into_iter().zip(children) {
            let entry = self.new_entry(meta.clone(), child, meta.stopped_at_ms.unwrap_or(0));
            {
                let mut sandbox = entry.sandbox.lock().await;
                self.observe_async(&entry, &mut sandbox).await?;
            }
            let summary = self.summary(&entry)?;
            created_entries.push((meta, entry, summary));
        }
        {
            let mut entries = self.entries.write().await;
            for (meta, entry, _) in &created_entries {
                entries.insert(meta.id.clone(), entry.clone());
                if entry.last_state() == State::Running {
                    self.mark_running(entry);
                }
            }
        }
        for (meta, _, summary) in created_entries {
            self.record_async(Event::new(
                EventKind::Created,
                &meta.id,
                meta.labels.clone(),
                now,
            ))
            .await;
            if fork {
                self.record_async(Event::new(EventKind::Started, &meta.id, meta.labels, now))
                    .await;
            }
            summaries.push(summary);
        }
        Ok(summaries)
    }
}

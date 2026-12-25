use super::{ApiError, ApiResult, Entry, Service, lifecycle::unique_suffix, log, log_error};
use crate::model::SecretSpec;
use kumoba::{
    EgressEndpoint, HttpConnectPolicy, Network, Sandbox, SecretChange, SecretId, SecretStore,
    SecretValue,
};
use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::atomic::Ordering;

type StagedSecret = (String, HttpConnectPolicy, SecretValue, Vec<String>);

impl Service {
    pub(super) fn refuse_unreachable(&self, entry: &Entry, policy: &Network) -> ApiResult<()> {
        let secrets = entry.secrets.lock().expect("secrets lock").clone();
        let unreachable = self.store.unreachable(bound_ids(&secrets), policy)?;
        let names: Vec<&str> = secrets
            .iter()
            .filter(|(_, (secret, _))| unreachable.contains(secret))
            .map(|(name, _)| name.as_str())
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        Err(ApiError::bad_request(format!(
            "the new network reaches none of the hosts of secret {}; remove it first, or add dropUnreachableSecrets to remove it in the same call",
            names.join(", ")
        )))
    }

    pub(super) fn drop_unreachable(
        &self,
        id: &str,
        entry: &Entry,
        sandbox: &mut Sandbox,
        policy: Network,
    ) -> ApiResult<(usize, Vec<String>)> {
        let current = entry.secrets.lock().expect("secrets lock").clone();
        let unreachable = self.store.unreachable(bound_ids(&current), &policy)?;
        let (gone, kept): (BTreeMap<_, _>, BTreeMap<_, _>) = current
            .into_iter()
            .partition(|(_, (secret, _))| unreachable.contains(secret));
        let bindings = kept
            .values()
            .flat_map(|(secret, env_vars)| env_vars.iter().map(move |name| (name.clone(), *secret)))
            .collect();
        let revoked = sandbox.set_network_and_secrets(policy, bindings)?;
        *entry.secrets.lock().expect("secrets lock") = kept;
        for (secret, _) in gone.values() {
            if let Err(error) = self.store.delete(*secret) {
                log("secret_delete_failed", id, Some(error.into()));
            }
        }
        Ok((revoked, gone.into_keys().collect()))
    }

    fn stage_secrets(specs: Vec<SecretSpec>) -> ApiResult<Vec<StagedSecret>> {
        let mut staged = Vec::with_capacity(specs.len());
        let mut names = std::collections::BTreeSet::new();
        for spec in specs {
            if !names.insert(spec.name.clone()) {
                return Err(ApiError::bad_request(format!(
                    "secret {} is listed twice",
                    spec.name
                )));
            }
            if spec.hosts.is_empty() {
                return Err(ApiError::bad_request(format!(
                    "secret {} has no hosts",
                    spec.name
                )));
            }
            let scope = HttpConnectPolicy::new(
                spec.hosts
                    .iter()
                    .map(|host| EgressEndpoint::new(host.clone(), 443))
                    .collect::<Result<Vec<_>, _>>()?,
            )?;
            let value = SecretValue::new(spec.value)?;
            staged.push((spec.name, scope, value, spec.env_vars));
        }
        let mut claimed = std::collections::BTreeSet::new();
        for env_var in staged.iter().flat_map(|(.., env_vars)| env_vars) {
            if !claimed.insert(env_var) {
                return Err(ApiError::bad_request(format!(
                    "environment variable {env_var} is listed for more than one secret"
                )));
            }
        }
        SecretStore::check_env_names(claimed)?;
        Ok(staged)
    }

    pub async fn put_secrets(&self, id: &str, specs: Vec<SecretSpec>) -> ApiResult<Vec<String>> {
        let staged = Self::stage_secrets(specs)?;
        let entry = self.entry(id).await?;
        let mut sandbox = entry.sandbox.lock().await;
        if staged.iter().any(|(.., env_vars)| !env_vars.is_empty()) {
            let Network::HttpConnect(policy) = &sandbox.config().network else {
                return Err(ApiError::bad_request(
                    "a sandbox with secrets needs an open or allowlist network; change its network first",
                ));
            };
            if let Some((name, ..)) = staged.iter().find(|(_, scope, _, env_vars)| {
                !env_vars.is_empty() && !policy.allows_any_of(scope)
            }) {
                return Err(ApiError::bad_request(format!(
                    "secret {name} has no host the sandbox's network allows"
                )));
            }
        }
        let current = entry.secrets.lock().expect("secrets lock").clone();
        let mut backups = Vec::new();
        for (secret, _) in current.values() {
            backups.extend(self.store.backup(*secret)?);
        }
        let mut changes = Vec::with_capacity(staged.len());
        let mut env = Vec::with_capacity(staged.len());
        for (name, scope, value, env_vars) in staged {
            changes.push(match current.get(&name) {
                Some((id, _)) => SecretChange::Replace {
                    id: *id,
                    value,
                    scope,
                },
                None => SecretChange::Create {
                    name: format!("g_{}", unique_suffix()),
                    value,
                    scope,
                },
            });
            env.push((name, env_vars));
        }
        #[cfg(test)]
        self.secret_writes.fetch_add(1, Ordering::SeqCst);
        let ids = self.store.apply(changes)?;
        let next: BTreeMap<String, (SecretId, Vec<String>)> = env
            .into_iter()
            .zip(&ids)
            .map(|((name, env_vars), id)| (name, (*id, env_vars)))
            .collect();
        let bindings: BTreeMap<String, SecretId> = next
            .values()
            .flat_map(|(secret, env_vars)| env_vars.iter().map(move |name| (name.clone(), *secret)))
            .collect();
        if let Err(error) = sandbox.update_secret_bindings(bindings.clone()).await {
            let created = ids
                .iter()
                .filter(|id| !current.values().any(|(secret, _)| secret == *id));
            for secret in created {
                if let Err(error) = self.store.delete(*secret) {
                    log_error("secret_rollback_failed", id, error);
                }
            }
            for backup in backups {
                if let Err(error) = self.store.restore(backup) {
                    log_error("secret_rollback_failed", id, error);
                }
            }
            return Err(error.into());
        }
        for (name, (secret, _)) in &current {
            if !next.contains_key(name)
                && let Err(error) = self.store.delete(*secret)
            {
                log("secret_delete_failed", id, Some(error.into()));
            }
        }
        *entry.secrets.lock().expect("secrets lock") = next.clone();
        self.entries
            .write()
            .await
            .replace_secrets(id, &current, &next);
        Ok(bindings.into_keys().collect())
    }

    pub async fn delete_secrets(&self, names: &[String]) -> ApiResult<Vec<String>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let entries = self.entries.read().await.entries_with_secrets(names);
        let mut deleted = std::collections::BTreeSet::new();
        let holds = |entry: &Entry| {
            let secrets = entry.secrets.lock().expect("secrets lock");
            names.iter().any(|name| secrets.contains_key(name))
        };
        for (id, entry) in entries {
            if !holds(&entry) {
                continue;
            }
            #[cfg(test)]
            let _gate = {
                self.delete_secrets_parked.store(true, Ordering::SeqCst);
                self.delete_secrets_gate.read().await
            };
            let mut sandbox = entry.sandbox.lock().await;
            if !holds(&entry) {
                continue;
            }
            let remaining: Vec<SecretSpecRef> = {
                let secrets = entry.secrets.lock().expect("secrets lock");
                secrets
                    .iter()
                    .filter(|(name, _)| !names.contains(name))
                    .map(|(_, (secret, env_vars))| SecretSpecRef {
                        secret: *secret,
                        env_vars: env_vars.clone(),
                    })
                    .collect()
            };
            let bindings: BTreeMap<String, SecretId> = remaining
                .iter()
                .flat_map(|spec| spec.env_vars.iter().map(|name| (name.clone(), spec.secret)))
                .collect();
            sandbox.update_secret_bindings(bindings).await?;
            let mut removed_for_entry = Vec::new();
            {
                let mut secrets = entry.secrets.lock().expect("secrets lock");
                for name in names {
                    if let Some((secret, _)) = secrets.remove(name) {
                        self.store.delete(secret)?;
                        deleted.insert(name.clone());
                        removed_for_entry.push(name.clone());
                    }
                }
            }
            if !removed_for_entry.is_empty() {
                self.entries
                    .write()
                    .await
                    .remove_secret_names(&id, &removed_for_entry);
            }
            log("secrets_deleted", &id, None);
        }
        Ok(deleted.into_iter().collect())
    }
}

struct SecretSpecRef {
    secret: SecretId,
    env_vars: Vec<String>,
}

fn bound_ids(
    secrets: &BTreeMap<String, (SecretId, Vec<String>)>,
) -> impl Iterator<Item = SecretId> + '_ {
    secrets
        .values()
        .filter(|(_, env_vars)| !env_vars.is_empty())
        .map(|(secret, _)| *secret)
}

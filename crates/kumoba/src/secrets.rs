use crate::{EgressEndpoint, Error, HttpConnectPolicy, Result};
use aho_corasick::AhoCorasick;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
use zeroize::Zeroizing;

mod grant;
mod scrub;

const TOKEN_PREFIX: &str = "kmb_secret_";
const MAX_SECRETS: usize = 1024;
const MIN_SECRET_BYTES: usize = 8;
const MAX_VALUE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BINDINGS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SecretId(uuid::Uuid);

pub struct SecretValue(Zeroizing<String>);

impl SecretValue {
    /// Validates and wraps a secret value.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if the value length is outside `8..=4096`, contains
    /// non-visible ASCII bytes, or contains the reserved placeholder prefix.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = Zeroizing::new(value.into());
        if !(MIN_SECRET_BYTES..=4096).contains(&value.len())
            || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            || value.contains(TOKEN_PREFIX)
        {
            return Err(invalid(
                "secret must contain 8..4096 visible ASCII bytes without reserved tokens",
            ));
        }
        Ok(Self(value))
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretValue([REDACTED])")
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SecretMetadata {
    pub id: SecretId,
    pub name: String,
    pub placeholder: String,
    pub revision: u64,
    pub scope: HttpConnectPolicy,
}

struct StoredSecret {
    metadata: SecretMetadata,
    value: Arc<SecretValue>,
}

pub struct SecretBackup(Arc<StoredSecret>);

impl fmt::Debug for SecretBackup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretBackup([REDACTED])")
    }
}

#[derive(Default)]
struct StoreState {
    records: HashMap<SecretId, Arc<StoredSecret>>,
    names: HashSet<String>,
    total_bytes: usize,
    revision: u64,
}

impl StoreState {
    fn bump_revision(&mut self, published: &AtomicU64) {
        self.revision = self.revision.wrapping_add(1);
        published.store(self.revision, Ordering::Release);
    }
}

#[derive(Clone, Default)]
pub struct SecretStore {
    state: Arc<RwLock<StoreState>>,
    revision: Arc<AtomicU64>,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretStore([REDACTED])")
    }
}

fn invalid(message: &'static str) -> Error {
    Error::InvalidInput(message.into())
}

fn poisoned() -> Error {
    std::io::Error::other("secret state lock is poisoned").into()
}

fn valid_name(name: &str, hyphen: bool) -> bool {
    (1..=64).contains(&name.len())
        && name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || hyphen && byte == b'-')
}

fn validate_names(bindings: &BTreeMap<String, SecretId>) -> Result<()> {
    SecretStore::check_env_names(bindings.keys())
}

pub enum SecretChange {
    Replace {
        id: SecretId,
        value: SecretValue,
        scope: HttpConnectPolicy,
    },
    Create {
        name: String,
        value: SecretValue,
        scope: HttpConnectPolicy,
    },
}

impl SecretStore {
    /// Validates environment variable names for secret bindings.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if more than 32 bindings are supplied or any name is
    /// syntactically invalid or reserved.
    pub fn check_env_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Result<()> {
        const RESERVED: &[&str] = &[
            "PATH",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "NODE_EXTRA_CA_CERTS",
            "AWS_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH",
        ];
        let names: BTreeSet<&String> = names.into_iter().collect();
        if names.len() > MAX_BINDINGS {
            return Err(invalid("at most 32 secret bindings are allowed"));
        }
        for name in names {
            if !valid_name(name, false)
                || RESERVED
                    .iter()
                    .any(|reserved| name.eq_ignore_ascii_case(reserved))
            {
                return Err(invalid("invalid or reserved secret environment name"));
            }
        }
        Ok(())
    }
}

impl SecretStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn is_poisoned(&self) -> bool {
        self.state.is_poisoned()
    }

    /// Creates and stores a new secret with the given `name`, `value`, and endpoint `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error if `scope` is public-web, `name` is invalid or duplicate, store
    /// capacity is exceeded, or the store lock is poisoned.
    pub fn create(
        &self,
        name: impl Into<String>,
        value: SecretValue,
        scope: HttpConnectPolicy,
    ) -> Result<SecretMetadata> {
        if scope.is_public_web() {
            return Err(invalid("secret scopes require exact endpoints"));
        }
        let name = name.into();
        if !valid_name(&name, true) {
            return Err(invalid("invalid secret name"));
        }
        let mut state = self.state.write().map_err(|_| poisoned())?;
        if state.names.contains(&name) {
            return Err(invalid("secret name already exists"));
        }
        let value_len = value.0.len();
        if state.records.len() >= MAX_SECRETS || state.total_bytes + value_len > MAX_VALUE_BYTES {
            return Err(invalid("secret store capacity exceeded"));
        }
        let metadata = SecretMetadata {
            id: SecretId(uuid::Uuid::new_v4()),
            name,
            placeholder: placeholder(),
            revision: 1,
            scope,
        };
        state.names.insert(metadata.name.clone());
        state.total_bytes += value_len;
        state.records.insert(
            metadata.id,
            Arc::new(StoredSecret {
                metadata: metadata.clone(),
                value: Arc::new(value),
            }),
        );
        state.bump_revision(&self.revision);
        Ok(metadata)
    }

    /// Returns metadata for the secret with `id`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn get(&self, id: SecretId) -> Result<Option<SecretMetadata>> {
        Ok(self
            .state
            .read()
            .map_err(|_| poisoned())?
            .records
            .get(&id)
            .map(|record| record.metadata.clone()))
    }

    /// Lists metadata for all stored secrets.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn list(&self) -> Result<Vec<SecretMetadata>> {
        Ok(self
            .state
            .read()
            .map_err(|_| poisoned())?
            .records
            .values()
            .map(|record| record.metadata.clone())
            .collect())
    }

    /// Rotates the value of an existing secret, incrementing its revision.
    ///
    /// # Errors
    ///
    /// Returns an error if the secret does not exist, store capacity or revision limit is
    /// exceeded, or the store lock is poisoned.
    pub fn rotate(&self, id: SecretId, value: SecretValue) -> Result<SecretMetadata> {
        let mut state = self.state.write().map_err(|_| poisoned())?;
        let current = state
            .records
            .get(&id)
            .ok_or_else(|| invalid("secret does not exist"))?;
        let next_total = state.total_bytes - current.value.0.len() + value.0.len();
        if next_total > MAX_VALUE_BYTES {
            return Err(invalid("secret store capacity exceeded"));
        }
        let mut metadata = current.metadata.clone();
        metadata.revision = metadata
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("secret revision exhausted"))?;
        state.total_bytes = next_total;
        state.records.insert(
            id,
            Arc::new(StoredSecret {
                metadata: metadata.clone(),
                value: Arc::new(value),
            }),
        );
        state.bump_revision(&self.revision);
        Ok(metadata)
    }

    /// Updates the allowed endpoint scope of an existing secret, incrementing its revision.
    ///
    /// # Errors
    ///
    /// Returns an error if `scope` is public-web, the secret does not exist, the revision limit
    /// is reached, or the store lock is poisoned.
    pub fn update_scope(&self, id: SecretId, scope: HttpConnectPolicy) -> Result<SecretMetadata> {
        if scope.is_public_web() {
            return Err(invalid("secret scopes require exact endpoints"));
        }
        let mut state = self.state.write().map_err(|_| poisoned())?;
        let current = state
            .records
            .get(&id)
            .ok_or_else(|| invalid("secret does not exist"))?;
        let mut metadata = current.metadata.clone();
        metadata.revision = metadata
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("secret revision exhausted"))?;
        metadata.scope = scope;
        let value = Arc::clone(&current.value);
        state.records.insert(
            id,
            Arc::new(StoredSecret {
                metadata: metadata.clone(),
                value,
            }),
        );
        state.bump_revision(&self.revision);
        Ok(metadata)
    }

    /// Captures a redacted [`SecretBackup`] handle for `id`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn backup(&self, id: SecretId) -> Result<Option<SecretBackup>> {
        Ok(self
            .state
            .read()
            .map_err(|_| poisoned())?
            .records
            .get(&id)
            .cloned()
            .map(SecretBackup))
    }

    /// Restores a previously captured [`SecretBackup`] if the secret still exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn restore(&self, backup: SecretBackup) -> Result<bool> {
        let mut state = self.state.write().map_err(|_| poisoned())?;
        let Some(record) = state.records.get_mut(&backup.0.metadata.id) else {
            return Ok(false);
        };
        let old_len = record.value.0.len();
        let new_len = backup.0.value.0.len();
        *record = backup.0;
        state.total_bytes = state.total_bytes - old_len + new_len;
        state.bump_revision(&self.revision);
        Ok(true)
    }

    /// Atomically applies a batch of secret creations and replacements.
    ///
    /// # Errors
    ///
    /// Returns an error if any change is invalid, targets a missing or duplicate secret,
    /// exceeds store capacity, or the store lock is poisoned.
    pub fn apply(&self, changes: Vec<SecretChange>) -> Result<Vec<SecretId>> {
        let mut state = self.state.write().map_err(|_| poisoned())?;
        let mut bytes = state.total_bytes;
        let mut count = state.records.len();
        let mut created_names = HashSet::new();
        let mut replaced = HashSet::new();
        for change in &changes {
            match change {
                SecretChange::Replace { id, value, scope } => {
                    let current = state
                        .records
                        .get(id)
                        .ok_or_else(|| invalid("secret does not exist"))?;
                    if scope.is_public_web() {
                        return Err(invalid("secret scopes require exact endpoints"));
                    }
                    if !replaced.insert(*id) {
                        return Err(invalid("a secret is replaced twice"));
                    }
                    current
                        .metadata
                        .revision
                        .checked_add(1)
                        .ok_or_else(|| invalid("secret revision exhausted"))?;
                    bytes = bytes - current.value.0.len() + value.0.len();
                }
                SecretChange::Create { name, value, scope } => {
                    if scope.is_public_web() {
                        return Err(invalid("secret scopes require exact endpoints"));
                    }
                    if !valid_name(name, true) {
                        return Err(invalid("invalid secret name"));
                    }
                    if state.names.contains(name.as_str()) || !created_names.insert(name.as_str()) {
                        return Err(invalid("secret name already exists"));
                    }
                    count += 1;
                    bytes += value.0.len();
                }
            }
        }
        if count > MAX_SECRETS || bytes > MAX_VALUE_BYTES {
            return Err(invalid("secret store capacity exceeded"));
        }
        let mut ids = Vec::with_capacity(changes.len());
        for change in changes {
            let record = match change {
                SecretChange::Replace { id, value, scope } => {
                    let mut metadata = state.records[&id].metadata.clone();
                    metadata.revision += 1;
                    metadata.scope = scope;
                    StoredSecret {
                        metadata,
                        value: Arc::new(value),
                    }
                }
                SecretChange::Create { name, value, scope } => {
                    state.names.insert(name.clone());
                    StoredSecret {
                        metadata: SecretMetadata {
                            id: SecretId(uuid::Uuid::new_v4()),
                            name,
                            placeholder: placeholder(),
                            revision: 1,
                            scope,
                        },
                        value: Arc::new(value),
                    }
                }
            };
            ids.push(record.metadata.id);
            state.records.insert(record.metadata.id, Arc::new(record));
        }
        state.total_bytes = bytes;
        if !ids.is_empty() {
            state.bump_revision(&self.revision);
        }
        Ok(ids)
    }

    /// Removes the secret with `id`, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn delete(&self, id: SecretId) -> Result<bool> {
        let mut state = self.state.write().map_err(|_| poisoned())?;
        let Some(removed) = state.records.remove(&id) else {
            return Ok(false);
        };
        state.names.remove(&removed.metadata.name);
        state.total_bytes -= removed.value.0.len();
        state.bump_revision(&self.revision);
        Ok(true)
    }

    /// Validates that all bound secrets exist, have valid environment names, and have at least
    /// one destination permitted by `policy`.
    ///
    /// # Errors
    ///
    /// Returns an error if any binding name is invalid, any secret is missing or unreachable
    /// under `policy`, or the store lock is poisoned.
    pub fn validate_bindings(
        &self,
        bindings: &BTreeMap<String, SecretId>,
        policy: &HttpConnectPolicy,
    ) -> Result<()> {
        validate_names(bindings)?;
        let state = self.state.read().map_err(|_| poisoned())?;
        for id in bindings.values() {
            let record = state
                .records
                .get(id)
                .ok_or_else(|| invalid("secret binding refers to a missing secret"))?;
            if !reaches(record, policy) {
                return Err(invalid(
                    "secret has no destination permitted by sandbox policy",
                ));
            }
        }
        Ok(())
    }

    /// Returns the subset of `ids` that are missing or have no endpoint allowed by `network`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the store lock is poisoned.
    pub fn unreachable(
        &self,
        ids: impl IntoIterator<Item = SecretId>,
        network: &crate::Network,
    ) -> Result<BTreeSet<SecretId>> {
        let state = self.state.read().map_err(|_| poisoned())?;
        Ok(ids
            .into_iter()
            .filter(|id| match (state.records.get(id), network) {
                (Some(record), crate::Network::HttpConnect(policy)) => !reaches(record, policy),
                _ => true,
            })
            .collect())
    }
}

fn reaches(record: &StoredSecret, policy: &HttpConnectPolicy) -> bool {
    policy.allows_any_of(&record.metadata.scope)
}

fn placeholder() -> String {
    format!(
        "{TOKEN_PREFIX}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

struct BindingsState {
    entries: BTreeMap<String, SecretId>,
    valid_names: bool,
    revision: u64,
}

#[derive(Clone)]
pub(crate) struct LiveBindings {
    state: Arc<RwLock<BindingsState>>,
    revision: Arc<AtomicU64>,
}

impl LiveBindings {
    pub(crate) fn new(bindings: BTreeMap<String, SecretId>) -> Self {
        let valid_names = validate_names(&bindings).is_ok();
        Self {
            state: Arc::new(RwLock::new(BindingsState {
                entries: bindings,
                valid_names,
                revision: 0,
            })),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    #[cfg(test)]
    pub(crate) fn poison(&self) {
        let state = Arc::clone(&self.state);
        let _ = std::thread::spawn(move || {
            let _held = state.write();
            panic!("poison the bindings");
        })
        .join();
    }

    pub(crate) fn replace(&self, bindings: BTreeMap<String, SecretId>) -> Result<()> {
        validate_names(&bindings)?;
        let mut state = self.state.write().map_err(|_| poisoned())?;
        state.entries = bindings;
        state.valid_names = true;
        state.revision = state.revision.wrapping_add(1);
        self.revision.store(state.revision, Ordering::Release);
        Ok(())
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn is_poisoned(&self) -> bool {
        self.state.is_poisoned()
    }
}

const REQUEST_CACHE_CAPACITY: usize = 256;

#[derive(Default)]
struct RequestCache {
    store_rev: u64,
    bindings_rev: u64,
    initialized: bool,
    entries: BTreeMap<EgressEndpoint, Arc<RequestSecrets>>,
    order: VecDeque<EgressEndpoint>,
}

#[derive(Clone)]
pub(crate) struct SecretSession {
    store: SecretStore,
    bindings: LiveBindings,
    cache: Arc<RwLock<RequestCache>>,
    #[cfg(test)]
    requests: Arc<std::sync::atomic::AtomicUsize>,
}

impl SecretSession {
    pub(crate) fn new(store: SecretStore, bindings: LiveBindings) -> Self {
        Self {
            store,
            bindings,
            cache: Arc::default(),
            #[cfg(test)]
            requests: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn environment(&self) -> Result<BTreeMap<String, String>> {
        let bindings = self.bindings.state.read().map_err(|_| poisoned())?;
        if !bindings.valid_names {
            validate_names(&bindings.entries)?;
        }
        let store = self.store.state.read().map_err(|_| poisoned())?;
        Ok(bindings
            .entries
            .iter()
            .filter_map(|(name, id)| {
                store
                    .records
                    .get(id)
                    .map(|record| (name.clone(), record.metadata.placeholder.clone()))
            })
            .collect())
    }

    pub(crate) fn covers(&self, endpoint: &EgressEndpoint) -> Result<bool> {
        let bindings = self.bindings.state.read().map_err(|_| poisoned())?;
        if !bindings.valid_names {
            validate_names(&bindings.entries)?;
        }
        let store = self.store.state.read().map_err(|_| poisoned())?;
        Ok(bindings.entries.values().any(|id| {
            store
                .records
                .get(id)
                .is_some_and(|record| record.metadata.scope.allows(endpoint))
        }))
    }

    pub(crate) fn request(&self, endpoint: &EgressEndpoint) -> Result<Arc<RequestSecrets>> {
        #[cfg(test)]
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.bindings.is_poisoned() || self.store.is_poisoned() {
            return Err(poisoned());
        }
        let fast_store_rev = self.store.revision();
        let fast_bindings_rev = self.bindings.revision();
        {
            let cache = self.cache.read().map_err(|_| poisoned())?;
            if cache.initialized
                && cache.store_rev == fast_store_rev
                && cache.bindings_rev == fast_bindings_rev
                && let Some(cached) = cache.entries.get(endpoint)
            {
                return Ok(Arc::clone(cached));
            }
        }

        let bindings = self.bindings.state.read().map_err(|_| poisoned())?;
        if !bindings.valid_names {
            validate_names(&bindings.entries)?;
        }
        let bindings_rev = bindings.revision;
        let store = self.store.state.read().map_err(|_| poisoned())?;
        let store_rev = store.revision;
        let bound: Vec<_> = bindings
            .entries
            .values()
            .copied()
            .collect::<BTreeSet<_>>()
            .iter()
            .filter_map(|id| store.records.get(id).cloned())
            .collect();
        drop(store);
        drop(bindings);

        let grants = grant::Grants::new(&bound, endpoint)
            .ok_or_else(|| invalid("secret matcher capacity exceeded"))?;
        let scrubber = matcher(bound.iter().map(|record| record.value.0.as_bytes()))?;
        let scrub_borders = bound
            .iter()
            .map(|record| scrub::Borders::new(record.value.0.as_bytes()))
            .collect();
        let longest_value = bound
            .iter()
            .map(|record| record.value.0.len())
            .max()
            .unwrap_or(0);
        let compiled = Arc::new(RequestSecrets {
            bound,
            grants,
            scrubber,
            scrub_borders,
            longest_value,
        });

        let mut cache = self.cache.write().map_err(|_| poisoned())?;
        if !cache.initialized
            || (store_rev >= cache.store_rev
                && bindings_rev >= cache.bindings_rev
                && (store_rev != cache.store_rev || bindings_rev != cache.bindings_rev))
        {
            cache.entries.clear();
            cache.order.clear();
            cache.store_rev = store_rev;
            cache.bindings_rev = bindings_rev;
            cache.initialized = true;
        }
        if cache.store_rev == store_rev && cache.bindings_rev == bindings_rev {
            if let Some(existing) = cache.entries.get(endpoint) {
                return Ok(Arc::clone(existing));
            }
            if cache.entries.len() >= REQUEST_CACHE_CAPACITY
                && let Some(evicted) = cache.order.pop_front()
            {
                cache.entries.remove(&evicted);
            }
            cache.order.push_back(endpoint.clone());
            cache
                .entries
                .insert(endpoint.clone(), Arc::clone(&compiled));
        }
        Ok(compiled)
    }
}

fn matcher<'a>(patterns: impl IntoIterator<Item = &'a [u8]>) -> Result<Option<AhoCorasick>> {
    let patterns: Vec<_> = patterns.into_iter().collect();
    if patterns.is_empty() {
        return Ok(None);
    }
    scrub::automaton(&patterns)
        .map(Some)
        .ok_or_else(|| invalid("secret matcher capacity exceeded"))
}

pub(crate) struct RequestSecrets {
    bound: Vec<Arc<StoredSecret>>,
    grants: grant::Grants,
    scrubber: Option<AhoCorasick>,
    scrub_borders: Vec<scrub::Borders>,
    longest_value: usize,
}

impl RequestSecrets {
    #[allow(dead_code)]
    pub(crate) fn authorizes_any(&self) -> bool {
        self.grants.authorizes_any()
    }

    pub(crate) fn substitute(&self, bytes: &[u8], limit: usize) -> Result<Vec<u8>> {
        self.grants
            .substitute(bytes, limit)
            .ok_or_else(|| invalid("secret transformation exceeds output limit"))
    }

    pub(crate) fn scrub(&self, bytes: &[u8], limit: usize) -> Result<Vec<u8>> {
        self.with_scrub_slices(|values, placeholders| {
            transform(
                bytes,
                limit,
                self.scrubber.as_ref(),
                values,
                &self.scrub_borders,
                placeholders,
            )
        })
    }

    fn with_scrub_slices<R>(&self, f: impl FnOnce(&[&[u8]], &[&[u8]]) -> R) -> R {
        let len = self.bound.len();
        if len <= MAX_BINDINGS {
            let mut values: [&[u8]; MAX_BINDINGS] = [b""; MAX_BINDINGS];
            let mut placeholders: [&[u8]; MAX_BINDINGS] = [b""; MAX_BINDINGS];
            for (index, record) in self.bound.iter().enumerate() {
                values[index] = record.value.0.as_bytes();
                placeholders[index] = record.metadata.placeholder.as_bytes();
            }
            f(&values[..len], &placeholders[..len])
        } else {
            let values: Vec<&[u8]> = self
                .bound
                .iter()
                .map(|record| record.value.0.as_bytes())
                .collect();
            let placeholders: Vec<&[u8]> = self
                .bound
                .iter()
                .map(|record| record.metadata.placeholder.as_bytes())
                .collect();
            f(&values, &placeholders)
        }
    }
}

const STREAM_CHUNK_LIMIT: usize = 16 * 1024;

pub(crate) struct StreamScrubber {
    secrets: Arc<RequestSecrets>,
    stream: scrub::Stream,
}

impl StreamScrubber {
    pub(crate) fn new(secrets: Arc<RequestSecrets>) -> Self {
        let capacity = 3 * secrets.longest_value + STREAM_CHUNK_LIMIT;
        Self {
            secrets,
            stream: scrub::Stream::new(capacity),
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8], limit: usize) -> Result<Vec<u8>> {
        if chunk.len() > STREAM_CHUNK_LIMIT {
            return Err(invalid("secret stream chunk exceeds limit"));
        }
        self.secrets
            .with_scrub_slices(|values, placeholders| {
                self.stream.push(
                    self.secrets.scrubber.as_ref(),
                    values,
                    &self.secrets.scrub_borders,
                    placeholders,
                    chunk,
                    limit,
                )
            })
            .ok_or_else(|| invalid("secret stream output exceeds limit"))
    }

    pub(crate) fn finish(self, limit: usize) -> Result<Vec<u8>> {
        self.secrets
            .with_scrub_slices(|values, placeholders| {
                self.stream.finish(
                    self.secrets.scrubber.as_ref(),
                    values,
                    &self.secrets.scrub_borders,
                    placeholders,
                    limit,
                )
            })
            .ok_or_else(|| invalid("secret transformation exceeds output limit"))
    }
}

fn transform(
    bytes: &[u8],
    limit: usize,
    matcher: Option<&AhoCorasick>,
    patterns: &[&[u8]],
    borders: &[scrub::Borders],
    replacements: &[&[u8]],
) -> Result<Vec<u8>> {
    scrub::replace(matcher, patterns, borders, replacements, bytes, 0, limit)
        .ok_or_else(|| invalid("secret transformation exceeds output limit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(host: &str) -> EgressEndpoint {
        EgressEndpoint::new(host, 443).unwrap()
    }
    fn policy(host: &str) -> HttpConnectPolicy {
        HttpConnectPolicy::new([endpoint(host)]).unwrap()
    }
    fn value(text: &str) -> SecretValue {
        SecretValue::new(text).unwrap()
    }
    fn bindings(id: SecretId) -> BTreeMap<String, SecretId> {
        BTreeMap::from([("API_KEY".into(), id)])
    }

    #[test]
    fn a_restored_backup_brings_back_the_value_and_scope() {
        let store = SecretStore::new();
        let created = store
            .create("api", value("first-value-1234"), policy("a.example"))
            .unwrap();
        let backup = store.backup(created.id).unwrap().unwrap();
        assert_eq!(format!("{backup:?}"), "SecretBackup([REDACTED])");
        store
            .rotate(created.id, value("second-value-1234"))
            .unwrap();
        store.update_scope(created.id, policy("b.example")).unwrap();
        store.restore(backup).unwrap();
        let restored = store.get(created.id).unwrap().unwrap();
        assert_eq!(restored.scope.endpoints(), [endpoint("a.example")]);
        assert_eq!(restored.placeholder, created.placeholder);
        let session = SecretSession::new(store.clone(), LiveBindings::new(bindings(created.id)));
        let secrets = session.request(&endpoint("a.example")).unwrap();
        let placeholder = created.placeholder.as_bytes();
        assert_eq!(
            secrets.substitute(placeholder, 1024).unwrap(),
            b"first-value-1234"
        );
        assert!(
            store
                .backup(SecretId(uuid::Uuid::new_v4()))
                .unwrap()
                .is_none()
        );
        let gone = store.backup(created.id).unwrap().unwrap();
        assert!(store.delete(created.id).unwrap());
        assert!(!store.restore(gone).unwrap());
        assert!(store.get(created.id).unwrap().is_none());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn apply_changes_every_secret_or_none() {
        let store = SecretStore::new();
        let kept = store
            .create("kept", value("kept-value-1234"), policy("a.example"))
            .unwrap();
        let replace = |text: &str, host: &str| SecretChange::Replace {
            id: kept.id,
            value: value(text),
            scope: policy(host),
        };
        let create = |name: &str, text: String| SecretChange::Create {
            name: name.into(),
            value: SecretValue::new(text).unwrap(),
            scope: policy("b.example"),
        };
        let unchanged = |store: &SecretStore| {
            let now = store.get(kept.id).unwrap().unwrap();
            assert_eq!(now.revision, kept.revision);
            assert_eq!(now.scope.endpoints(), [endpoint("a.example")]);
            assert_eq!(store.list().unwrap().len(), 1);
        };
        let big = "x".repeat(4096);
        let mut too_many = vec![replace("next-value-1234", "c.example")];
        too_many.extend((0..1100).map(|index| create(&format!("n{index}"), big.clone())));
        assert!(store.apply(too_many).is_err());
        unchanged(&store);
        for refused in [
            vec![
                replace("next-value-1234", "c.example"),
                create("kept", "other-value-1234".into()),
            ],
            vec![
                replace("next-value-1234", "c.example"),
                replace("again-value-1234", "c.example"),
            ],
            vec![
                replace("next-value-1234", "c.example"),
                SecretChange::Replace {
                    id: SecretId(uuid::Uuid::new_v4()),
                    value: value("missing-value-1234"),
                    scope: policy("c.example"),
                },
            ],
        ] {
            assert!(store.apply(refused).is_err());
            unchanged(&store);
        }
        let ids = store
            .apply(vec![
                replace("next-value-1234", "c.example"),
                create("added", "added-value-1234".into()),
            ])
            .unwrap();
        assert_eq!(ids[0], kept.id);
        let replaced = store.get(kept.id).unwrap().unwrap();
        assert_eq!(replaced.revision, kept.revision + 1);
        assert_eq!(replaced.placeholder, kept.placeholder);
        assert_eq!(replaced.scope.endpoints(), [endpoint("c.example")]);
        assert_eq!(store.get(ids[1]).unwrap().unwrap().name, "added");
    }
    const OLD: &str = "old-credential-0123456789";
    const NEW: &str = "new-credential-0123456789";

    #[test]
    fn metadata_and_debug_never_expose_values() {
        let store = SecretStore::new();
        let secret = store
            .create("api-key", value(OLD), policy("api.example"))
            .unwrap();
        for debug in [
            format!("{store:?}"),
            format!("{:?}", value(OLD)),
            format!("{secret:?}"),
            format!("{:?}", store.list().unwrap()),
        ] {
            assert!(!debug.contains(OLD));
        }
        assert_eq!(store.get(secret.id).unwrap().unwrap().name, "api-key");
        assert!(!serde_json::to_string(&secret).unwrap().contains(OLD));
        assert_eq!(secret.placeholder.len(), TOKEN_PREFIX.len() + 64);
        assert!(
            store
                .create("api-key", value(NEW), policy("api.example"))
                .is_err()
        );
        assert!(SecretValue::new("eight-ch").is_ok());
        for bad in [
            "short",
            "sixteen-bytes\r\nx",
            "kmb_secret_forbidden01234",
            "a-tab-is-control\tvalue",
            "éééééééééééééééé",
        ] {
            assert!(SecretValue::new(bad).is_err());
        }
        assert!(SecretValue::new("x".repeat(4097)).is_err());
        assert!(SecretValue::new("x".repeat(4096)).is_ok());
        assert!(SecretValue::new("Bearer credential-value").is_ok());
    }

    #[test]
    fn tokens_require_this_sandbox_binding_and_exact_scope() {
        let store = SecretStore::new();
        let secret = store
            .create("key", value(OLD), policy("api.example"))
            .unwrap();
        let session = SecretSession::new(store.clone(), LiveBindings::new(bindings(secret.id)));
        let other = SecretSession::new(store.clone(), LiveBindings::new(BTreeMap::new()));
        let token = secret.placeholder.as_bytes();
        assert_eq!(
            session
                .request(&endpoint("api.example"))
                .unwrap()
                .substitute(token, 4096)
                .unwrap(),
            OLD.as_bytes()
        );
        for wrong in [
            endpoint("other.api.example"),
            EgressEndpoint::new("api.example", 8443).unwrap(),
        ] {
            let request = session.request(&wrong).unwrap();
            assert_eq!(request.substitute(token, 4096).unwrap(), token);
            assert_eq!(request.scrub(OLD.as_bytes(), 4096).unwrap(), token);
        }
        assert_eq!(
            other
                .request(&endpoint("api.example"))
                .unwrap()
                .substitute(token, 4096)
                .unwrap(),
            token
        );
        assert!(
            store
                .validate_bindings(&bindings(secret.id), &policy("api.example"))
                .is_ok()
        );
        assert!(
            store
                .validate_bindings(&bindings(secret.id), &policy("other.example"))
                .is_err()
        );
    }

    #[test]
    fn admitted_requests_keep_old_versions_after_rotation_deletion_and_detach() {
        let store = SecretStore::new();
        let secret = store
            .create("key", value(OLD), policy("api.example"))
            .unwrap();
        let live = LiveBindings::new(bindings(secret.id));
        let session = SecretSession::new(store.clone(), live.clone());
        let old = session.request(&endpoint("api.example")).unwrap();
        let rotated = store.rotate(secret.id, value(NEW)).unwrap();
        assert_eq!(secret.placeholder, rotated.placeholder);
        assert_eq!(rotated.revision, 2);
        let token = secret.placeholder.as_bytes();
        let new = session.request(&endpoint("api.example")).unwrap();
        assert_eq!(old.substitute(token, 4096).unwrap(), OLD.as_bytes());
        assert_eq!(new.substitute(token, 4096).unwrap(), NEW.as_bytes());
        store
            .update_scope(secret.id, policy("other.example"))
            .unwrap();
        assert_eq!(new.substitute(token, 4096).unwrap(), NEW.as_bytes());
        assert_eq!(
            session
                .request(&endpoint("api.example"))
                .unwrap()
                .substitute(token, 4096)
                .unwrap(),
            token
        );
        live.replace(BTreeMap::new()).unwrap();
        assert!(session.environment().unwrap().is_empty());
        assert_eq!(
            session
                .request(&endpoint("api.example"))
                .unwrap()
                .substitute(token, 4096)
                .unwrap(),
            token
        );
        live.replace(bindings(secret.id)).unwrap();
        assert_eq!(
            session.environment().unwrap().get("API_KEY"),
            Some(&secret.placeholder)
        );
        assert!(store.delete(secret.id).unwrap());
        assert!(!store.delete(secret.id).unwrap());
        assert!(session.environment().unwrap().is_empty());
        assert!(
            store
                .validate_bindings(&bindings(secret.id), &policy("api.example"))
                .is_err()
        );
        let recreated = store
            .create("key", value(NEW), policy("api.example"))
            .unwrap();
        assert_ne!(secret.id, recreated.id);
        assert_ne!(secret.placeholder, recreated.placeholder);
        assert!(session.environment().unwrap().is_empty());
        live.replace(BTreeMap::new()).unwrap();
        assert_eq!(old.scrub(OLD.as_bytes(), 4096).unwrap(), token);
        assert_eq!(new.scrub(NEW.as_bytes(), 4096).unwrap(), token);
        assert_eq!(
            session
                .request(&endpoint("api.example"))
                .unwrap()
                .substitute(token, 4096)
                .unwrap(),
            token
        );
    }

    #[test]
    fn longest_match_is_single_pass_and_expansion_is_bounded() {
        let store = SecretStore::new();
        let short = store
            .create("short", value("0123456789abcdef"), policy("api.example"))
            .unwrap();
        let long = store
            .create(
                "long",
                value("0123456789abcdef-long"),
                policy("api.example"),
            )
            .unwrap();
        let live = LiveBindings::new(BTreeMap::from([
            ("SHORT".into(), short.id),
            ("LONG".into(), long.id),
        ]));
        let request = SecretSession::new(store, live)
            .request(&endpoint("api.example"))
            .unwrap();
        let input = b"a0123456789abcdef-longb0123456789abcdef";
        let expected = format!("a{}b{}", long.placeholder, short.placeholder);
        assert_eq!(
            request.scrub(input, expected.len()).unwrap(),
            expected.as_bytes()
        );
        assert!(request.scrub(input, expected.len() - 1).is_err());
        assert_eq!(
            request
                .substitute(expected.as_bytes(), input.len())
                .unwrap(),
            input
        );
        assert!(
            request
                .substitute(expected.as_bytes(), input.len() - 1)
                .is_err()
        );
        assert_eq!(request.scrub(b"", 0).unwrap(), b"");
        assert!(request.scrub(b"x", 0).is_err());
        let untouched = b"kmb_secret_unknown-token0000000000000000";
        assert_eq!(request.substitute(untouched, 100).unwrap(), untouched);
    }

    #[test]
    fn bindings_validate_reserved_names_and_capacity() {
        let store = SecretStore::new();
        let secret = store
            .create("key", value(OLD), policy("api.example"))
            .unwrap();
        for name in [
            "PATH",
            "HTTPS_PROXY",
            "https_proxy",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
            "9KEY",
            "KEY-BAD",
            "",
        ] {
            assert!(
                store
                    .validate_bindings(
                        &BTreeMap::from([(name.into(), secret.id)]),
                        &policy("api.example")
                    )
                    .is_err()
            );
        }
        let excessive = (0..33)
            .map(|index| (format!("KEY_{index}"), secret.id))
            .collect();
        assert!(
            LiveBindings::new(BTreeMap::new())
                .replace(excessive)
                .is_err()
        );
        for index in 1..MAX_SECRETS {
            store
                .create(format!("key_{index}"), value(OLD), policy("api.example"))
                .unwrap();
        }
        assert!(
            store
                .create("overflow", value(OLD), policy("api.example"))
                .is_err()
        );
    }

    #[test]
    fn poisoned_store_returns_error_instead_of_panicking() {
        let store = SecretStore::new();
        let cloned = store.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = cloned.state.write().unwrap();
                panic!("test lock poisoning");
            })
            .join()
            .is_err()
        );
        assert!(store.list().is_err());
        assert!(
            store
                .create("key", value(OLD), policy("api.example"))
                .is_err()
        );
    }
    #[test]
    fn streamed_redaction_is_independent_of_fragment_boundaries() {
        let store = SecretStore::new();
        let patterns = [
            "abcdefghijklmnop",
            "abcdefghijklmnop-more",
            "ijklmnop-moreabcdefghijkl",
            "aaaaaaaaaaaaaaaa",
            "aaaaaaaabaaaaaaaab",
        ];
        let mut refs = BTreeMap::new();
        for (index, pattern) in patterns.iter().enumerate() {
            let secret = store
                .create(
                    format!("key_{index}"),
                    value(pattern),
                    policy("api.example"),
                )
                .unwrap();
            refs.insert(format!("KEY_{index}"), secret.id);
        }
        let secrets = SecretSession::new(store, LiveBindings::new(refs))
            .request(&endpoint("api.example"))
            .unwrap();
        let inputs = [
            "data: ordinary token\n\n",
            "prefixabcdefghijklmnop-moreabcdefghijklmnopend",
            "abcdefghijklmnop-moreabcdefghijklxxxxxxxxijklmnop-moreabcdefghijkl",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabaaaaaaaab-end",
            "ends-with-incomplete-abcdefghijk",
        ];
        for input in inputs {
            let expected = secrets.scrub(input.as_bytes(), 8192).unwrap();
            for first in 0..=input.len() {
                for second in first..=input.len() {
                    let mut stream = StreamScrubber::new(secrets.clone());
                    let mut actual = Vec::new();
                    for part in [
                        &input.as_bytes()[..first],
                        &input.as_bytes()[first..second],
                        &input.as_bytes()[second..],
                    ] {
                        actual.extend(stream.push(part, 8192).unwrap());
                        assert!(
                            stream.stream.held_back()
                                < patterns.iter().map(|p| p.len()).max().unwrap()
                        );
                    }
                    actual.extend(stream.finish(8192).unwrap());
                    assert_eq!(actual, expected, "split {first}/{second}");
                }
            }
            for chunk in [1, 2, 3, 5] {
                assert_eq!(
                    streamed(&secrets, input.as_bytes(), chunk, 8192).unwrap(),
                    expected,
                    "chunk {chunk}"
                );
            }
        }
        let mut stream = StreamScrubber::new(secrets);
        assert_eq!(
            stream.push(b"data: ordinary token\n\n", 8192).unwrap(),
            b"data: ordinary token\n\n"
        );
        assert_eq!(stream.push(b"abcdefghijkl", 8192).unwrap(), b"");
        assert_eq!(stream.push(b"mnop", 1).unwrap(), b""); // longer value remains possible
        assert!(stream.finish(1).is_err());
    }

    fn session(texts: &[&str]) -> (Arc<RequestSecrets>, Vec<String>) {
        let store = SecretStore::new();
        let mut refs = BTreeMap::new();
        let mut placeholders = Vec::new();
        for (index, text) in texts.iter().enumerate() {
            let secret = store
                .create(format!("key_{index}"), value(text), policy("api.example"))
                .unwrap();
            refs.insert(format!("KEY_{index}"), secret.id);
            placeholders.push(secret.placeholder);
        }
        let secrets = SecretSession::new(store, LiveBindings::new(refs))
            .request(&endpoint("api.example"))
            .unwrap();
        (secrets, placeholders)
    }

    fn streamed(
        secrets: &Arc<RequestSecrets>,
        input: &[u8],
        chunk: usize,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let mut stream = StreamScrubber::new(secrets.clone());
        let mut output = Vec::new();
        for part in input.chunks(chunk) {
            output.extend(stream.push(part, limit - output.len())?);
        }
        output.extend(stream.finish(limit - output.len())?);
        Ok(output)
    }

    #[test]
    fn overlapping_secrets_share_one_placeholder() {
        let (secrets, placeholders) = session(&["0123456789abcdef", "cdef-XXXXXXXX", "3456789a"]);
        let input = b"0123456789abcdef-XXXXXXXX";
        let expected = placeholders[0].clone();
        assert_eq!(secrets.scrub(input, 4096).unwrap(), expected.as_bytes());
        let framed = format!("<{}>", String::from_utf8_lossy(input));
        assert_eq!(
            secrets.scrub(framed.as_bytes(), 4096).unwrap(),
            format!("<{expected}>").as_bytes()
        );
        let touching = b"0123456789abcdefcdef-XXXXXXXX";
        assert_eq!(
            secrets.scrub(touching, 4096).unwrap(),
            format!("{}{}", placeholders[0], placeholders[1]).as_bytes()
        );
        for split in 0..=input.len() {
            let mut stream = StreamScrubber::new(secrets.clone());
            let mut actual = stream.push(&input[..split], 4096).unwrap();
            actual.extend(stream.push(&input[split..], 4096).unwrap());
            actual.extend(stream.finish(4096).unwrap());
            assert_eq!(actual, expected.as_bytes(), "split {split}");
        }
    }

    #[test]
    fn a_long_run_of_a_repeating_secret_becomes_one_placeholder() {
        let (secrets, placeholders) = session(&["aaaaaaaa"]);
        let input = format!("<{}>", "a".repeat(900_000));
        let expected = format!("<{}>", placeholders[0]);
        assert_eq!(
            secrets.scrub(input.as_bytes(), expected.len()).unwrap(),
            expected.as_bytes()
        );
        for chunk in [1, 7, 16 * 1024] {
            assert_eq!(
                streamed(&secrets, input.as_bytes(), chunk, expected.len()).unwrap(),
                expected.as_bytes(),
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn nested_repetitive_secrets_scrub_in_linear_time() {
        let outer = format!("b{}", "a".repeat(4095));
        let inner = "a".repeat(2048);
        let (secrets, placeholders) = session(&[&outer, &inner]);
        let copies = 256;
        let input = outer.repeat(copies);
        let expected = placeholders[0].repeat(copies);
        let limit = 64 * 1024 * 1024;
        let started = std::time::Instant::now();
        assert_eq!(
            secrets.scrub(input.as_bytes(), limit).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(
            streamed(&secrets, input.as_bytes(), 16 * 1024, limit).unwrap(),
            expected.as_bytes()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn small_frames_scrub_in_linear_time() {
        let texts: Vec<String> = (b'B'..b'B' + 8)
            .map(|last| format!("{}{}", "a".repeat(1023), char::from(last)))
            .collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (secrets, _) = session(&refs);
        let (repeating, placeholders) = session(&[&"a".repeat(4096)]);
        let body = "a".repeat(256 * 1024);
        let run = format!("<{}>", "a".repeat(256 * 1024));
        let limit = 64 * 1024 * 1024;
        let started = std::time::Instant::now();
        let head = &body.as_bytes()[..64 * 1024];
        assert_eq!(streamed(&secrets, head, 1, limit).unwrap(), head);
        assert_eq!(
            streamed(&secrets, body.as_bytes(), 64, limit).unwrap(),
            body.as_bytes()
        );
        assert_eq!(
            streamed(&repeating, run.as_bytes(), 1, limit).unwrap(),
            format!("<{}>", placeholders[0]).as_bytes()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_secret_that_nearly_repeats_another_scrubs_in_linear_time() {
        let short = "abcdefgh";
        let long = format!("{}Z", short.repeat(511));
        let (secrets, placeholders) = session(&[short, &long]);
        let copies = 128 * 1024;
        let input = short.repeat(copies);
        let expected = placeholders[0].repeat(copies);
        let limit = 64 * 1024 * 1024;
        let started = std::time::Instant::now();
        assert_eq!(
            secrets.scrub(input.as_bytes(), limit).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(
            streamed(&secrets, input.as_bytes(), 16 * 1024, limit).unwrap(),
            expected.as_bytes()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn request_cache_reuses_snapshot_and_invalidates_immediately_on_mutations() {
        let store = SecretStore::new();
        let secret = store
            .create("api", value(OLD), policy("api.example"))
            .unwrap();
        let live = LiveBindings::new(bindings(secret.id));
        let session = SecretSession::new(store.clone(), live.clone());
        let api = endpoint("api.example");
        let other = endpoint("other.example");
        let token = secret.placeholder.as_bytes();

        assert!(session.covers(&api).unwrap());
        assert!(!session.covers(&other).unwrap());

        let first = session.request(&api).unwrap();
        let second = session.request(&api).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.substitute(token, 1024).unwrap(), OLD.as_bytes());

        // Rotation immediately invalidates cache.
        let backup = store.backup(secret.id).unwrap().unwrap();
        store.rotate(secret.id, value(NEW)).unwrap();
        let after_rotate = session.request(&api).unwrap();
        assert!(!Arc::ptr_eq(&first, &after_rotate));
        assert_eq!(
            after_rotate.substitute(token, 1024).unwrap(),
            NEW.as_bytes()
        );
        // Existing in-flight snapshot keeps OLD.
        assert_eq!(first.substitute(token, 1024).unwrap(), OLD.as_bytes());

        // Restore immediately invalidates cache.
        assert!(store.restore(backup).unwrap());
        let after_restore = session.request(&api).unwrap();
        assert!(!Arc::ptr_eq(&after_rotate, &after_restore));
        assert_eq!(
            after_restore.substitute(token, 1024).unwrap(),
            OLD.as_bytes()
        );

        // Scope update immediately invalidates cache and covers().
        store
            .update_scope(secret.id, policy("other.example"))
            .unwrap();
        assert!(!session.covers(&api).unwrap());
        assert!(session.covers(&other).unwrap());
        let after_scope = session.request(&api).unwrap();
        assert_eq!(after_scope.substitute(token, 1024).unwrap(), token);

        // Batch apply immediately invalidates cache.
        store
            .apply(vec![SecretChange::Replace {
                id: secret.id,
                value: value(NEW),
                scope: policy("api.example"),
            }])
            .unwrap();
        assert!(session.covers(&api).unwrap());
        let after_apply = session.request(&api).unwrap();
        assert_eq!(after_apply.substitute(token, 1024).unwrap(), NEW.as_bytes());

        // Unbinding immediately invalidates cache and covers().
        live.replace(BTreeMap::new()).unwrap();
        assert!(!session.covers(&api).unwrap());
        let after_unbind = session.request(&api).unwrap();
        assert_eq!(after_unbind.substitute(token, 1024).unwrap(), token);

        // Rebinding restores access, and deletion revokes it immediately.
        live.replace(bindings(secret.id)).unwrap();
        assert!(session.covers(&api).unwrap());
        assert_eq!(
            session
                .request(&api)
                .unwrap()
                .substitute(token, 1024)
                .unwrap(),
            NEW.as_bytes()
        );
        assert!(store.delete(secret.id).unwrap());
        assert!(!session.covers(&api).unwrap());
        assert_eq!(
            session
                .request(&api)
                .unwrap()
                .substitute(token, 1024)
                .unwrap(),
            token
        );

        // Poisoning bindings after cache warm-up still fails closed.
        live.poison();
        assert!(session.covers(&api).is_err());
        assert!(session.request(&api).is_err());
    }

    #[test]
    fn request_cache_stays_bounded_under_endpoint_fanout() {
        let store = SecretStore::new();
        let secret = store
            .create("api", value(OLD), policy("api.example"))
            .unwrap();
        let session = SecretSession::new(store, LiveBindings::new(bindings(secret.id)));
        for index in 0..(REQUEST_CACHE_CAPACITY + 64) {
            let host = format!("host-{index}.example");
            let ep = endpoint(&host);
            assert!(!session.covers(&ep).unwrap());
            let snapshot = session.request(&ep).unwrap();
            assert!(!snapshot.authorizes_any());
        }
        let cache = session.cache.read().unwrap();
        assert_eq!(cache.entries.len(), REQUEST_CACHE_CAPACITY);
        assert_eq!(cache.order.len(), REQUEST_CACHE_CAPACITY);
    }

    #[test]
    fn store_tracks_names_and_total_bytes_across_mutations() {
        let store = SecretStore::new();
        let first = store
            .create("one", value("12345678"), policy("api.example"))
            .unwrap();
        assert_eq!(store.state.read().unwrap().total_bytes, 8);
        assert!(store.state.read().unwrap().names.contains("one"));

        let backup = store.backup(first.id).unwrap().unwrap();
        store.rotate(first.id, value("1234567890123456")).unwrap();
        assert_eq!(store.state.read().unwrap().total_bytes, 16);

        assert!(store.restore(backup).unwrap());
        assert_eq!(store.state.read().unwrap().total_bytes, 8);

        // Failed atomic apply leaves names and total_bytes untouched.
        assert!(
            store
                .apply(vec![
                    SecretChange::Create {
                        name: "two".into(),
                        value: value("abcdefgh"),
                        scope: policy("api.example"),
                    },
                    SecretChange::Create {
                        name: "two".into(),
                        value: value("ijklmnop"),
                        scope: policy("api.example"),
                    },
                ])
                .is_err()
        );
        assert_eq!(store.state.read().unwrap().total_bytes, 8);
        assert!(!store.state.read().unwrap().names.contains("two"));

        let ids = store
            .apply(vec![
                SecretChange::Replace {
                    id: first.id,
                    value: value("1234567890"),
                    scope: policy("api.example"),
                },
                SecretChange::Create {
                    name: "two".into(),
                    value: value("abcdefghij"),
                    scope: policy("api.example"),
                },
            ])
            .unwrap();
        assert_eq!(store.state.read().unwrap().total_bytes, 20);
        assert!(store.delete(ids[0]).unwrap());
        assert_eq!(store.state.read().unwrap().total_bytes, 10);
        assert!(!store.state.read().unwrap().names.contains("one"));
        assert!(store.delete(ids[1]).unwrap());
        assert_eq!(store.state.read().unwrap().total_bytes, 0);
        assert!(store.state.read().unwrap().names.is_empty());
    }
}

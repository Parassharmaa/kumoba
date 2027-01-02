use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Open,
    Allowlist,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkSpec {
    #[serde(default)]
    #[schemars(
        description = "open reaches the public internet, allowlist only the listed hosts, blocked nothing"
    )]
    pub mode: NetworkMode,
    #[serde(default)]
    #[schemars(
        description = "What an allowlist permits: host names, *.example.com for subdomains, IP addresses and CIDR ranges, each on ports 80 and 443 or on the one given as :port"
    )]
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EgressRouteActionSpec {
    Direct,
    Proxy,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteAuthSpec {
    #[serde(rename = "type")]
    #[schemars(description = "Proxy authentication scheme (currently \"basic\")")]
    pub scheme: String,
    #[schemars(description = "Proxy authentication username")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Write-only proxy password; held in host memory only")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressRouteSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Optional route label recorded in access logs")]
    pub name: Option<String>,
    #[schemars(description = "Host patterns: exact host, *.domain, or * (first match wins)")]
    pub hosts: Vec<String>,
    #[schemars(
        description = "direct falls through to normal host egress; proxy tunnels by name through proxy"
    )]
    pub action: EgressRouteActionSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Canonical http:// or https:// proxy URL when action is proxy")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Optional proxy authentication credentials when action is proxy")]
    pub auth: Option<RouteAuthSpec>,
}

impl EgressRouteSpec {
    pub fn to_input(&self) -> Result<kumoba::EgressRouteInput, String> {
        let auth = match &self.auth {
            Some(auth) => {
                let scheme = match auth.scheme.to_ascii_lowercase().as_str() {
                    "basic" => kumoba::RouteAuthScheme::Basic,
                    other => {
                        return Err(format!(
                            "unsupported proxy auth type {other:?}; supported types: basic"
                        ));
                    }
                };
                Some(kumoba::RouteAuthInput {
                    scheme,
                    username: auth.username.clone(),
                    password: auth.password.clone(),
                })
            }
            None => None,
        };
        Ok(kumoba::EgressRouteInput {
            name: self.name.clone(),
            hosts: self.hosts.clone(),
            action: match self.action {
                EgressRouteActionSpec::Direct => kumoba::EgressRouteAction::Direct,
                EgressRouteActionSpec::Proxy => kumoba::EgressRouteAction::Proxy,
            },
            proxy: self.proxy.clone(),
            auth,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateRequest {
    #[schemars(description = "Image to boot, one of the names `images` lists")]
    pub image: String,
    #[serde(default)]
    #[schemars(
        description = "Free-form key=value labels to find the sandbox by later; a key is not empty and has no `:`",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default = "default_cpu")]
    #[schemars(description = "Virtual CPUs")]
    pub cpu: u8,
    #[serde(default = "default_memory")]
    #[schemars(description = "Memory in MiB")]
    pub memory_mib: u32,
    #[serde(default)]
    #[schemars(description = "Stop after this many idle minutes; 0 never stops")]
    pub auto_stop_minutes: u32,
    #[serde(default)]
    #[schemars(
        description = "Hibernate after this many idle minutes on x86_64 Linux. Overrides auto-stop until set to 0"
    )]
    pub auto_hibernate_minutes: u32,
    #[serde(default)]
    #[schemars(description = "Delete this many minutes after stopping")]
    pub auto_delete_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Hard wall-clock lifetime in seconds from creation; unconditionally reaps even with active operations or open previews",
        range(min = 1)
    )]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Renewable lease duration in seconds; renew via POST /v1/sandboxes/renew-leases or the sandbox is unconditionally reaped on expiry",
        range(min = 1)
    )]
    pub lease_seconds: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Delete the sandbox immediately when maxLifetimeSeconds or leaseSeconds expires"
    )]
    pub delete_on_expiry: bool,
    #[serde(default)]
    #[schemars(description = "Outbound network policy")]
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Optional ordered per-sandbox upstream proxy routes (first match wins)"
    )]
    pub egress_routes: Vec<EgressRouteSpec>,
    #[serde(default)]
    #[schemars(
        description = "Also boot it; at the running limit this fails with capacity before any disk is copied"
    )]
    pub start: bool,
    #[serde(default)]
    #[schemars(
        description = "With start, wait up to this many milliseconds for a running slot (at most 600000)",
        range(max = 600_000)
    )]
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(
        description = "Where a kumobad fleet should place the sandbox, such as {\"zone\": \"a\"}; a single kumobad accepts and ignores it"
    )]
    pub placement: serde_json::Map<String, serde_json::Value>,
}

pub const MAX_WAIT_MS: u64 = 600_000;

pub const DEFAULT_CPU: u8 = 2;
pub const DEFAULT_MEMORY_MIB: u32 = 4096;

fn default_cpu() -> u8 {
    DEFAULT_CPU
}

fn default_memory() -> u32 {
    DEFAULT_MEMORY_MIB
}

fn default_image() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRequest {
    #[serde(default)]
    #[schemars(
        description = "Replace the labels; a key is not empty and has no `:`",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    #[schemars(
        description = "Replace the network policy; on a started sandbox it applies at once and closes open connections it no longer allows"
    )]
    pub network: Option<NetworkSpec>,
    #[serde(default)]
    #[schemars(
        description = "With network, remove in the same step every secret the new policy no longer reaches; the answer lists them in droppedSecrets"
    )]
    pub drop_unreachable_secrets: bool,
    #[serde(default)]
    #[schemars(description = "Stop after this many idle minutes; 0 never stops")]
    pub auto_stop_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Hibernate after this many idle minutes on x86_64 Linux. Overrides auto-stop until set to 0"
    )]
    pub auto_hibernate_minutes: Option<u32>,
    #[serde(
        default,
        deserialize_with = "delete_timer",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(
        description = "Delete this many minutes after stopping. Pass null to clear the timer or omit to keep it"
    )]
    #[allow(clippy::option_option)] // PATCH tri-state: omitted vs explicit null vs value
    pub auto_delete_minutes: Option<Option<u32>>,
    #[serde(
        default,
        deserialize_with = "optional_u64_patch",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(
        description = "Set or clear hard wall-clock lifetime in seconds from now. Pass null to clear or omit to keep it",
        range(min = 1)
    )]
    #[allow(clippy::option_option)] // PATCH tri-state: omitted vs explicit null vs value
    pub max_lifetime_seconds: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "delete_timer",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(
        description = "Set or clear renewable lease duration in seconds from now. Pass null to clear or omit to keep it",
        range(min = 1)
    )]
    #[allow(clippy::option_option)] // PATCH tri-state: omitted vs explicit null vs value
    pub lease_seconds: Option<Option<u32>>,
    #[serde(default)]
    #[schemars(
        description = "Set whether maxLifetimeSeconds or leaseSeconds expiry also deletes the sandbox immediately"
    )]
    pub delete_on_expiry: Option<bool>,
    #[serde(
        default,
        deserialize_with = "egress_routes_patch",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(
        description = "Replace per-sandbox egress proxy routes. Omit to keep existing routes, pass [] or null to clear them"
    )]
    #[allow(clippy::option_option)] // PATCH tri-state: omitted vs explicit null vs value
    pub egress_routes: Option<Option<Vec<EgressRouteSpec>>>,
}

// Serde supplies None for an omitted PATCH field. A present null clears the timer.
#[allow(clippy::option_option)]
fn delete_timer<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u32>>, D::Error> {
    Option::<u32>::deserialize(deserializer).map(Some)
}

#[allow(clippy::option_option)]
fn optional_u64_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(deserializer).map(Some)
}

#[allow(clippy::option_option)]
fn egress_routes_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<Vec<EgressRouteSpec>>>, D::Error> {
    Option::<Vec<EgressRouteSpec>>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone)]
pub struct Updated {
    pub summary: Summary,
    pub dropped_secrets: Option<Vec<String>>,
}

impl Serialize for Updated {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Updated", 29)?;
        serialize_summary_fields(&self.summary, &mut state)?;
        if let Some(dropped_secrets) = &self.dropped_secrets {
            state.serialize_field("droppedSecrets", dropped_secrets)?;
        }
        state.end()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub id: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub cpu: u8,
    pub memory_mib: u32,
    pub auto_stop_minutes: u32,
    #[serde(default)]
    pub auto_hibernate_minutes: u32,
    pub auto_delete_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_on_expiry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<u64>,
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_routes: Vec<kumoba::EgressRouteMeta>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_changed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_owner: Option<String>,
}

impl Meta {
    pub fn running(&self) -> bool {
        self.started_at_ms.is_some() && self.stopped_at_ms.is_none()
    }
}

pub const MAX_IMAGE_NAME: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Archived {
    pub image: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub auto_stop_minutes: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub auto_hibernate_minutes: u32,
    #[serde(default)]
    pub auto_delete_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_on_expiry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default)]
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_routes: Vec<kumoba::EgressRouteMeta>,
    #[serde(default)]
    pub created_at_ms: Option<u64>,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub stopped_at_ms: Option<u64>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if requires &T
fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Archived {
    pub fn of(meta: &Meta) -> Self {
        Self {
            image: meta.image.clone(),
            labels: meta.labels.clone(),
            auto_stop_minutes: meta.auto_stop_minutes,
            auto_hibernate_minutes: meta.auto_hibernate_minutes,
            auto_delete_minutes: meta.auto_delete_minutes,
            max_lifetime_seconds: meta.max_lifetime_seconds,
            lease_seconds: meta.lease_seconds,
            delete_on_expiry: meta.delete_on_expiry,
            expires_at_ms: meta.expires_at_ms,
            network: meta.network.clone(),
            egress_routes: meta.egress_routes.clone(),
            created_at_ms: Some(meta.created_at_ms),
            started_at_ms: meta.started_at_ms,
            stopped_at_ms: meta.stopped_at_ms,
        }
    }
}

pub fn stop_marker(meta: &Meta) -> u64 {
    meta.stopped_at_ms.unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub meta: Meta,
    pub state: &'static str,
    pub paused: bool,
    pub hibernated: bool,
    pub egress_route_credentials: Option<kumoba::RouteCredentialsStatus>,
    pub last_activity_at_ms: u64,
    pub active_operations: usize,
    pub open_previews: usize,
}

fn serialize_summary_fields<S: serde::ser::SerializeStruct>(
    summary: &Summary,
    state: &mut S,
) -> Result<(), S::Error> {
    let meta = &summary.meta;
    state.serialize_field("id", &meta.id)?;
    state.serialize_field("image", &meta.image)?;
    state.serialize_field("labels", &meta.labels)?;
    state.serialize_field("cpu", &meta.cpu)?;
    state.serialize_field("memoryMib", &meta.memory_mib)?;
    state.serialize_field("autoStopMinutes", &meta.auto_stop_minutes)?;
    state.serialize_field("autoHibernateMinutes", &meta.auto_hibernate_minutes)?;
    state.serialize_field("autoDeleteMinutes", &meta.auto_delete_minutes)?;
    if let Some(max_lifetime_seconds) = &meta.max_lifetime_seconds {
        state.serialize_field("maxLifetimeSeconds", max_lifetime_seconds)?;
    }
    if let Some(lease_seconds) = &meta.lease_seconds {
        state.serialize_field("leaseSeconds", lease_seconds)?;
    }
    if meta.delete_on_expiry {
        state.serialize_field("deleteOnExpiry", &meta.delete_on_expiry)?;
    }
    if let Some(expires_at_ms) = &meta.expires_at_ms {
        state.serialize_field("expiresAtMs", expires_at_ms)?;
    }
    if let Some(lease_expires_at_ms) = &meta.lease_expires_at_ms {
        state.serialize_field("leaseExpiresAtMs", lease_expires_at_ms)?;
    }
    state.serialize_field("network", &meta.network)?;
    if !meta.egress_routes.is_empty() {
        state.serialize_field("egressRoutes", &meta.egress_routes)?;
    }
    if let Some(credentials) = &summary.egress_route_credentials {
        state.serialize_field("egressRouteCredentials", credentials)?;
    }
    state.serialize_field("createdAtMs", &meta.created_at_ms)?;
    if let Some(started_at_ms) = &meta.started_at_ms {
        state.serialize_field("startedAtMs", started_at_ms)?;
    }
    if let Some(stopped_at_ms) = &meta.stopped_at_ms {
        state.serialize_field("stoppedAtMs", stopped_at_ms)?;
    }
    if meta.ephemeral {
        state.serialize_field("ephemeral", &meta.ephemeral)?;
    }
    if let Some(moved_from) = &meta.moved_from {
        state.serialize_field("movedFrom", moved_from)?;
    }
    if let Some(imported_at_ms) = &meta.imported_at_ms {
        state.serialize_field("importedAtMs", imported_at_ms)?;
    }
    if let Some(network_changed_at_ms) = &meta.network_changed_at_ms {
        state.serialize_field("networkChangedAtMs", network_changed_at_ms)?;
    }
    if let Some(forked_from) = &meta.forked_from {
        state.serialize_field("forkedFrom", forked_from)?;
    }
    state.serialize_field("state", summary.state)?;
    if summary.paused {
        state.serialize_field("paused", &summary.paused)?;
    }
    if summary.hibernated {
        state.serialize_field("hibernated", &summary.hibernated)?;
    }
    state.serialize_field("lastActivityAtMs", &summary.last_activity_at_ms)?;
    state.serialize_field("activeOperations", &summary.active_operations)?;
    state.serialize_field("openPreviews", &summary.open_previews)?;
    Ok(())
}

impl Serialize for Summary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Summary", 28)?;
        serialize_summary_fields(self, &mut state)?;
        state.end()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecRequest {
    #[schemars(description = "Program and arguments, run without a shell")]
    pub argv: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Working directory inside the guest")]
    pub cwd: Option<String>,
    #[serde(default)]
    #[schemars(description = "Extra environment variables")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Kill the command after this many milliseconds")]
    pub timeout_ms: u64,
    #[serde(default)]
    #[schemars(description = "Guest user to run as")]
    pub user: Option<String>,
}

fn default_timeout() -> u64 {
    600_000
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRequest {
    #[serde(default = "default_image")]
    #[schemars(description = "Image to boot, one of the names `images` lists")]
    pub image: String,
    #[schemars(description = "Program and arguments, run without a shell")]
    pub argv: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Working directory inside the guest")]
    pub cwd: Option<String>,
    #[serde(default)]
    #[schemars(description = "Extra environment variables")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_timeout")]
    #[schemars(description = "Kill the command after this many milliseconds")]
    pub timeout_ms: u64,
    #[serde(default)]
    #[schemars(description = "Guest user to run as")]
    pub user: Option<String>,
    #[serde(default = "default_cpu")]
    #[schemars(description = "Virtual CPUs")]
    pub cpu: u8,
    #[serde(default = "default_memory")]
    #[schemars(description = "Memory in MiB")]
    pub memory_mib: u32,
    #[serde(default)]
    #[schemars(description = "Outbound network policy")]
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(
        description = "Optional ordered per-sandbox upstream proxy routes (first match wins)"
    )]
    pub egress_routes: Vec<EgressRouteSpec>,
    #[serde(default)]
    #[schemars(
        description = "Free-form key=value labels for the temporary sandbox; a key is not empty and has no `:`",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(
        description = "Wait up to this many milliseconds for a running slot (at most 600000)",
        range(max = 600_000)
    )]
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(
        description = "Where a kumobad fleet should place the sandbox, such as {\"zone\": \"a\"}; a single kumobad accepts and ignores it"
    )]
    pub placement: serde_json::Map<String, serde_json::Value>,
}

impl RunRequest {
    pub fn split(self) -> (CreateRequest, ExecRequest) {
        (
            CreateRequest {
                image: self.image,
                labels: self.labels,
                cpu: self.cpu,
                memory_mib: self.memory_mib,
                auto_stop_minutes: 0,
                auto_hibernate_minutes: 0,
                auto_delete_minutes: None,
                max_lifetime_seconds: None,
                lease_seconds: None,
                delete_on_expiry: false,
                network: self.network,
                egress_routes: self.egress_routes,
                start: true,
                wait_ms: self.wait_ms,
                placement: self.placement,
            },
            ExecRequest {
                argv: self.argv,
                cwd: self.cwd,
                env: self.env,
                timeout_ms: self.timeout_ms,
                user: self.user,
            },
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretSpec {
    #[schemars(description = "Name to refer to the secret by")]
    pub name: String,
    #[schemars(description = "Secret value; never enters the guest")]
    pub value: String,
    #[schemars(description = "HTTPS hosts the value is injected into")]
    pub hosts: Vec<String>,
    #[schemars(description = "Guest environment variables that hold a placeholder")]
    pub env_vars: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretsRequest {
    #[schemars(description = "The full set of secrets for this sandbox, as a JSON array")]
    pub secrets: Vec<SecretSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteSecretsRequest {
    #[schemars(description = "Secret names to remove from every sandbox")]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Fleet destination host ID, or auto for another compatible host. Defaults to the parent host"
    )]
    pub host: Option<String>,
    #[serde(default = "one")]
    #[schemars(description = "How many sandboxes to make, 1 to 16")]
    pub count: u8,
    #[serde(default)]
    #[schemars(description = "Labels to add to the new sandboxes, on top of the ones they copy")]
    pub labels: BTreeMap<String, String>,
}

fn one() -> u8 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewRequest {
    #[schemars(description = "Port inside the guest")]
    pub port: u16,
    #[schemars(description = "Seconds the link stays valid, up to 3600")]
    pub ttl_seconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShellRequest {
    #[serde(default)]
    #[schemars(description = "Program and arguments; empty starts the user's login shell")]
    pub argv: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Working directory inside the guest (default /workspace)")]
    pub cwd: Option<String>,
    #[serde(default)]
    #[schemars(description = "Extra environment variables")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(description = "Guest user to log in as")]
    pub user: Option<String>,
    #[serde(default = "default_rows")]
    #[schemars(description = "Terminal height in rows; the CLI fills it in")]
    pub rows: u16,
    #[serde(default = "default_cols")]
    #[schemars(description = "Terminal width in columns; the CLI fills it in")]
    pub cols: u16,
}

fn default_rows() -> u16 {
    24
}

fn default_cols() -> u16 {
    80
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DashboardRequest {
    #[serde(default = "default_link_ttl")]
    #[schemars(description = "Seconds the dashboard links stay valid, up to 3600")]
    pub ttl_seconds: u32,
    #[serde(default)]
    #[schemars(description = "Return only a watch-only dashboard, without desktop control")]
    pub watch_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopRequest {
    #[serde(default = "default_link_ttl")]
    #[schemars(description = "Seconds the live view link stays valid, up to 3600")]
    pub ttl_seconds: u32,
    #[serde(default)]
    #[schemars(description = "Guest user that owns the desktop session")]
    pub user: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Live view to link to: stream is kumoba's own viewer, vnc is noVNC. An image without the stream viewer gets vnc"
    )]
    pub viewer: DesktopViewer,
    #[serde(default)]
    #[schemars(
        range(min = 320, max = 4096),
        description = "Screen width in pixels, 320 to 4096, given together with height; 1024 when the desktop starts without one. A desktop already running at another size answers 409"
    )]
    pub width: Option<u16>,
    #[serde(default)]
    #[schemars(
        range(min = 240, max = 4096),
        description = "Screen height in pixels, 240 to 4096, given together with width; 768 by default"
    )]
    pub height: Option<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DesktopViewer {
    #[default]
    Stream,
    Vnc,
}

fn default_link_ttl() -> u32 {
    3600
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

impl MouseButton {
    pub fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClickRequest {
    #[schemars(description = "Pixels from the left edge of the screen")]
    pub x: u16,
    #[schemars(description = "Pixels from the top edge of the screen")]
    pub y: u16,
    #[serde(default)]
    #[schemars(description = "Mouse button to click")]
    pub button: MouseButton,
    #[serde(default)]
    #[schemars(description = "Click twice, as a double-click")]
    pub double: bool,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HoverRequest {
    #[schemars(description = "Pixels from the left edge of the screen")]
    pub x: u16,
    #[schemars(description = "Pixels from the top edge of the screen")]
    pub y: u16,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DragRequest {
    #[schemars(description = "Where the drag starts, pixels from the left edge")]
    pub from_x: u16,
    #[schemars(description = "Where the drag starts, pixels from the top edge")]
    pub from_y: u16,
    #[schemars(description = "Where the drag ends, pixels from the left edge")]
    pub to_x: u16,
    #[schemars(description = "Where the drag ends, pixels from the top edge")]
    pub to_y: u16,
    #[serde(default)]
    #[schemars(description = "Mouse button to hold")]
    pub button: MouseButton,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScrollRequest {
    #[schemars(description = "Pixels from the left edge of the screen")]
    pub x: u16,
    #[schemars(description = "Pixels from the top edge of the screen")]
    pub y: u16,
    #[schemars(description = "Which way to scroll")]
    pub direction: ScrollDirection,
    #[serde(default = "default_scroll_amount")]
    #[schemars(description = "Wheel steps, 1 to 50", range(min = 1, max = 50))]
    pub amount: u8,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

fn default_scroll_amount() -> u8 {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TypeRequest {
    #[schemars(
        description = "Text to type at the focused field, up to 10000 characters; a newline presses Return"
    )]
    pub text: String,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyRequest {
    #[schemars(
        description = "A key or a combination joined with +, such as Return, Tab, Escape, F5, ctrl+l or ctrl+shift+t"
    )]
    pub key: String,
    #[serde(default)]
    #[schemars(description = DESKTOP_USER)]
    pub user: Option<String>,
}

pub const DESKTOP_USER: &str = "Guest user to act as (default: the user who started the desktop)";

pub const MAX_BATCH_SIZE: usize = 256;
pub const MAX_RENEW_LEASES: usize = 1024;
pub const MAX_POOL_WARM: usize = 256;
pub const MAX_POOL_NAME: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenewLeasesRequest {
    #[schemars(description = "Sandbox IDs whose leases to renew (1 to 1024)")]
    pub ids: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "New lease duration in seconds from now; omits to reuse each sandbox's configured leaseSeconds",
        range(min = 1)
    )]
    pub lease_seconds: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenewedLease {
    pub id: String,
    pub lease_expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseFailure {
    pub id: String,
    pub status: u16,
    pub error: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenewLeasesResponse {
    pub renewed: Vec<RenewedLease>,
    pub failed: Vec<LeaseFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BatchAction {
    Create,
    Start,
    Stop,
    Hibernate,
    Pause,
    Resume,
    Delete,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchCreateItem {
    #[serde(default)]
    #[schemars(
        description = "Per-sandbox labels merged on top of the batch's shared labels",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(
        description = "Override maxLifetimeSeconds for this sandbox",
        range(min = 1)
    )]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(description = "Override leaseSeconds for this sandbox", range(min = 1))]
    pub lease_seconds: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Override deleteOnExpiry for this sandbox")]
    pub delete_on_expiry: Option<bool>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(description = "Override fleet placement labels for this sandbox")]
    pub placement: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BatchRequest {
    #[schemars(description = "Lifecycle action to run across sandboxes")]
    pub action: BatchAction,
    #[serde(default)]
    #[schemars(
        description = "Sandbox IDs for start, stop, hibernate, pause, resume, or delete (up to 256)"
    )]
    pub ids: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "Number of sandboxes to create (1 to 256); defaults to items.len() when items is given",
        range(min = 1, max = 256)
    )]
    pub count: Option<usize>,
    #[serde(default)]
    #[schemars(description = "Optional per-sandbox overrides for batch create")]
    pub items: Vec<BatchCreateItem>,
    #[serde(default)]
    #[schemars(description = "Image name for batch create (default: \"default\")")]
    pub image: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Shared labels applied to every created sandbox",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(description = "Virtual CPUs for batch create (default: 2)")]
    pub cpu: Option<u8>,
    #[serde(default)]
    #[schemars(description = "Memory in MiB for batch create (default: 4096)")]
    pub memory_mib: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Idle auto-stop minutes for batch create (default: 0)")]
    pub auto_stop_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Idle auto-hibernate minutes for batch create (default: 0)")]
    pub auto_hibernate_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Auto-delete minutes after stop for batch create")]
    pub auto_delete_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Hard wall-clock lifetime in seconds for batch create",
        range(min = 1)
    )]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Renewable lease duration in seconds for batch create",
        range(min = 1)
    )]
    pub lease_seconds: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Delete created sandboxes immediately on TTL or lease expiry")]
    pub delete_on_expiry: bool,
    #[serde(default)]
    #[schemars(description = "Outbound network policy for batch create")]
    pub network: Option<NetworkSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(description = "Optional per-sandbox upstream proxy routes for batch create")]
    pub egress_routes: Vec<EgressRouteSpec>,
    #[serde(default)]
    #[schemars(description = "Boot created sandboxes right away")]
    pub start: bool,
    #[serde(default)]
    #[schemars(
        description = "With start, wait up to this many milliseconds per sandbox for a running slot",
        range(max = 600_000)
    )]
    pub wait_ms: u64,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(description = "Fleet placement labels for batch create")]
    pub placement: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    #[schemars(
        description = "With stop or hibernate, act only on sandboxes idle at least this many milliseconds"
    )]
    pub if_idle_for_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchSuccess {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Summary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchFailure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub status: u16,
    pub error: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub may_exist: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResponse {
    pub action: BatchAction,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sandboxes: Vec<Summary>,
    pub succeeded: Vec<BatchSuccess>,
    pub failed: Vec<BatchFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkDeleteResponse {
    pub deleted: Vec<String>,
    pub failed: Vec<BatchFailure>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WarmState {
    #[default]
    Running,
    Paused,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreatePoolRequest {
    #[schemars(description = "Unique pool name (1 to 64 ASCII letters, digits, '-' or '_')")]
    pub name: String,
    #[serde(default = "default_image")]
    #[schemars(description = "Image to pre-boot, one of the names `images` lists")]
    pub image: String,
    #[serde(default = "default_cpu")]
    #[schemars(description = "Virtual CPUs")]
    pub cpu: u8,
    #[serde(default = "default_memory")]
    #[schemars(description = "Memory in MiB")]
    pub memory_mib: u32,
    #[serde(default)]
    #[schemars(description = "Outbound network policy")]
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(description = "Optional ordered per-sandbox upstream proxy routes")]
    pub egress_routes: Vec<EgressRouteSpec>,
    #[serde(default)]
    #[schemars(
        description = "Base labels attached to sandboxes in this pool",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(description = "Idle auto-stop minutes applied once a sandbox is claimed")]
    pub auto_stop_minutes: u32,
    #[serde(default)]
    #[schemars(description = "Idle auto-hibernate minutes applied once a sandbox is claimed")]
    pub auto_hibernate_minutes: u32,
    #[serde(default)]
    #[schemars(description = "Auto-delete minutes after stop applied once a sandbox is claimed")]
    pub auto_delete_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Hard wall-clock lifetime in seconds started when a sandbox is claimed",
        range(min = 1)
    )]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Renewable lease duration in seconds started when a sandbox is claimed",
        range(min = 1)
    )]
    pub lease_seconds: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Delete claimed sandboxes immediately on TTL or lease expiry")]
    pub delete_on_expiry: bool,
    #[schemars(
        description = "Target number of pre-booted warm sandboxes to keep ready (0 to 256)",
        range(max = 256)
    )]
    pub min_warm: usize,
    #[serde(default)]
    #[schemars(
        description = "Maximum warm sandboxes to keep ready (defaults to minWarm)",
        range(max = 256)
    )]
    pub max_warm: Option<usize>,
    #[serde(default)]
    #[schemars(
        description = "State of warm sandboxes while waiting to be claimed: running or paused"
    )]
    pub warm_state: WarmState,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    #[schemars(description = "Fleet placement labels for pool hosts")]
    pub placement: serde_json::Map<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    pub revision: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClaimPoolRequest {
    #[serde(default)]
    #[schemars(
        description = "Per-episode labels merged on top of the pool's base labels",
        extend("propertyNames" = {"pattern": "^[^:]+$"})
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    #[schemars(
        description = "Override maxLifetimeSeconds for the claimed sandbox",
        range(min = 1)
    )]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Override leaseSeconds for the claimed sandbox",
        range(min = 1)
    )]
    pub lease_seconds: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Override deleteOnExpiry for the claimed sandbox")]
    pub delete_on_expiry: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Override autoStopMinutes for the claimed sandbox")]
    pub auto_stop_minutes: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Override autoDeleteMinutes for the claimed sandbox")]
    pub auto_delete_minutes: Option<u32>,
    #[serde(default = "default_true")]
    #[schemars(
        description = "Create and boot a sandbox on demand if no warm slot is ready (default true)"
    )]
    pub fallback_create: bool,
    #[serde(default)]
    #[schemars(
        description = "Wait up to this many milliseconds for a warming slot before falling back or failing",
        range(max = 600_000)
    )]
    pub wait_ms: u64,
}

impl Default for ClaimPoolRequest {
    fn default() -> Self {
        Self {
            labels: BTreeMap::new(),
            max_lifetime_seconds: None,
            lease_seconds: None,
            delete_on_expiry: None,
            auto_stop_minutes: None,
            auto_delete_minutes: None,
            fallback_create: true,
            wait_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolStatus {
    pub name: String,
    pub image: String,
    pub cpu: u8,
    pub memory_mib: u32,
    pub network: NetworkSpec,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_routes: Vec<kumoba::EgressRouteMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_route_credentials: Option<kumoba::RouteCredentialsStatus>,
    pub labels: BTreeMap<String, String>,
    pub auto_stop_minutes: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub auto_hibernate_minutes: u32,
    pub auto_delete_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_on_expiry: bool,
    pub min_warm: usize,
    pub max_warm: usize,
    pub warm_state: WarmState,
    pub ready: usize,
    pub warming: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ClaimedSandbox {
    pub summary: Summary,
    pub pool: String,
    pub warm: bool,
}

impl Serialize for ClaimedSandbox {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ClaimedSandbox", 30)?;
        serialize_summary_fields(&self.summary, &mut state)?;
        state.serialize_field("pool", &self.pool)?;
        state.serialize_field("warm", &self.warm)?;
        state.end()
    }
}

pub fn check_pool_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_POOL_NAME {
        return Err(format!(
            "pool name {name:?} must be 1 to {MAX_POOL_NAME} characters"
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(format!(
            "pool name {name:?} may contain only ASCII letters, digits, `-` and `_`"
        ));
    }
    Ok(())
}

pub fn labels_match(labels: &BTreeMap<String, String>, filter: &[(String, String)]) -> bool {
    filter
        .iter()
        .all(|(key, value)| labels.get(key).is_some_and(|actual| actual == value))
}

pub fn check_label_keys(labels: &BTreeMap<String, String>) -> Result<(), String> {
    match labels
        .keys()
        .find(|key| key.is_empty() || key.contains(':'))
    {
        Some(key) => Err(format!(
            "label key {key:?} is not valid: a key must not be empty or contain `:`"
        )),
        None => Ok(()),
    }
}

pub fn label_filter<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<(String, String)>, String> {
    values
        .into_iter()
        .map(|value| match value.split_once(':') {
            Some((key, rest)) if !key.is_empty() => Ok((key.to_string(), rest.to_string())),
            _ => Err(format!("label filter must be key:value, got {value:?}")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_filter_is_key_colon_value() {
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        assert_eq!(
            label_filter(["task:fix-tests", "k:", "url:http://x:1"]),
            Ok(vec![
                pair("task", "fix-tests"),
                pair("k", ""),
                pair("url", "http://x:1")
            ])
        );
        assert_eq!(label_filter([]), Ok(vec![]));
        for malformed in ["task=fix-tests", "", ":v", "task"] {
            let error = label_filter(["team:a", malformed]).unwrap_err();
            assert!(error.contains("key:value"), "{malformed}: {error}");
            assert!(error.contains(malformed), "{malformed}: {error}");
        }
    }

    #[test]
    fn a_label_key_is_not_empty_and_has_no_colon() {
        let labels = |key: &str| {
            BTreeMap::from([
                ("team".to_string(), "a".to_string()),
                (key.to_string(), "v".to_string()),
            ])
        };
        for valid in ["task", "app.kubernetes.io/name", "a=b", "x y"] {
            assert_eq!(check_label_keys(&labels(valid)), Ok(()), "{valid}");
        }
        for invalid in ["", ":", "task:id", ":task"] {
            let error = check_label_keys(&labels(invalid)).unwrap_err();
            assert!(
                error.contains(&format!("{invalid:?}")),
                "{invalid}: {error}"
            );
        }
    }

    #[test]
    fn label_filter_requires_every_pair() {
        let labels = BTreeMap::from([("org".into(), "a".into()), ("session".into(), "s".into())]);
        assert!(labels_match(&labels, &[("org".into(), "a".into())]));
        assert!(!labels_match(
            &labels,
            &[("org".into(), "a".into()), ("session".into(), "x".into())]
        ));
        assert!(labels_match(&labels, &[]));
    }

    #[test]
    fn create_defaults_to_open_network_and_no_auto_delete() {
        let request: CreateRequest = serde_json::from_str(r#"{"image":"default"}"#).unwrap();
        assert_eq!(request.network.mode, NetworkMode::Open);
        assert_eq!(request.auto_delete_minutes, None);
        assert_eq!(request.cpu, 2);
    }

    #[test]
    fn run_defaults_to_the_default_image() {
        let request: RunRequest = serde_json::from_str(r#"{"argv":["true"]}"#).unwrap();
        let (create, exec) = request.split();
        assert_eq!(create.image, "default");
        assert_eq!(exec.argv, ["true"]);
        assert_eq!(exec.timeout_ms, 600_000);
    }

    #[test]
    fn summary_and_updated_serialize_expected_wire_fields() {
        let meta = Meta {
            id: "sbx-1".into(),
            image: "default".into(),
            labels: BTreeMap::from([("team".into(), "core".into())]),
            cpu: 2,
            memory_mib: 4096,
            auto_stop_minutes: 15,
            auto_hibernate_minutes: 0,
            auto_delete_minutes: None,
            max_lifetime_seconds: Some(300),
            lease_seconds: Some(60),
            delete_on_expiry: true,
            expires_at_ms: Some(300_100),
            lease_expires_at_ms: Some(60_100),
            network: NetworkSpec::default(),
            egress_routes: Vec::new(),
            created_at_ms: 100,
            started_at_ms: Some(101),
            stopped_at_ms: None,
            ephemeral: true,
            moved_from: Some("h0.old".into()),
            imported_at_ms: Some(102),
            network_changed_at_ms: Some(103),
            forked_from: Some("parent".into()),
            pool_owner: None,
        };
        let summary = Summary {
            meta,
            state: "started",
            paused: true,
            hibernated: false,
            egress_route_credentials: None,
            last_activity_at_ms: 104,
            active_operations: 2,
            open_previews: 1,
        };
        let summary_json: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&summary).unwrap()).unwrap();
        assert_eq!(summary_json["id"], "sbx-1");
        assert_eq!(summary_json["autoDeleteMinutes"], serde_json::Value::Null);
        assert_eq!(summary_json["ephemeral"], true);
        assert_eq!(summary_json["paused"], true);
        assert!(summary_json.get("hibernated").is_none());
        assert!(summary_json.get("stoppedAtMs").is_none());
        assert_eq!(summary_json["movedFrom"], "h0.old");
        assert_eq!(summary_json["importedAtMs"], 102);
        assert_eq!(summary_json["networkChangedAtMs"], 103);
        assert_eq!(summary_json["forkedFrom"], "parent");
        assert_eq!(summary_json["state"], "started");
        assert_eq!(summary_json["lastActivityAtMs"], 104);
        assert_eq!(summary_json["activeOperations"], 2);
        assert_eq!(summary_json["openPreviews"], 1);
        assert_eq!(summary_json["maxLifetimeSeconds"], 300);
        assert_eq!(summary_json["leaseSeconds"], 60);
        assert_eq!(summary_json["deleteOnExpiry"], true);
        assert_eq!(summary_json["expiresAtMs"], 300_100);
        assert_eq!(summary_json["leaseExpiresAtMs"], 60_100);

        let updated = Updated {
            summary,
            dropped_secrets: Some(vec!["api".into()]),
        };
        let updated_json: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&updated).unwrap()).unwrap();
        assert_eq!(updated_json["id"], "sbx-1");
        assert_eq!(updated_json["droppedSecrets"], serde_json::json!(["api"]));
    }
}

//! Image-level default environment (`/etc/kumoba/env.json`) captured from the
//! image's Dockerfile `ENV` instructions during image build and applied by
//! `kumoba-guest` to commands, shells, and desktop sessions.

use std::{
    collections::BTreeMap,
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, OnceLock, PoisonError, RwLock},
};
#[cfg(any(target_os = "linux", test))]
use std::{collections::BTreeSet, os::unix::fs::PermissionsExt};

pub(crate) const IMAGE_ENV_PATH: &str = "/etc/kumoba/env.json";
pub(crate) const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(target_os = "linux")]
pub(crate) const PROFILE_ENV_PATH: &str = "/etc/profile.d/kumoba-env.sh";
#[cfg(target_os = "linux")]
pub(crate) const LOGIN_PATH_VAR: &str = "KUMOBA_LOGIN_PATH";
#[cfg(target_os = "linux")]
pub(crate) const PROFILE_ENV_SCRIPT: &str = "\
if [ -n \"${KUMOBA_LOGIN_PATH:-}\" ]; then
  PATH=\"$KUMOBA_LOGIN_PATH\"
  export PATH
  unset KUMOBA_LOGIN_PATH
fi
";

const RESERVED_EXACT: &[&str] = &[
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

#[cfg(any(target_os = "linux", test))]
const SHELL_NOISE: &[&str] = &["SHLVL", "OLDPWD", "_"];

pub(crate) fn is_valid_entry(name: &str, value: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0')
}

/// Returns `true` for Kumoba-managed proxy, CA bundle, and `KUMOBA_*` variables
/// that an image environment file must never set or override.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("KUMOBA_") || RESERVED_EXACT.contains(&upper.as_str())
}

/// Parses a JSON object `{ "NAME": "VALUE", ... }` into a filtered environment map.
///
/// Malformed payloads, non-string values, invalid names, and Kumoba-reserved names
/// are ignored so a damaged file never prevents booting or running commands.
pub(crate) fn parse(bytes: &[u8]) -> BTreeMap<String, String> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        eprintln!("kumoba-guest: ignoring malformed {IMAGE_ENV_PATH}");
        return BTreeMap::new();
    };
    let Some(object) = value.as_object() else {
        eprintln!("kumoba-guest: ignoring non-object {IMAGE_ENV_PATH}");
        return BTreeMap::new();
    };
    let mut env = BTreeMap::new();
    for (name, raw) in object {
        let Some(val) = raw.as_str() else {
            continue;
        };
        if !is_valid_entry(name, val) || is_reserved_name(name) {
            continue;
        }
        env.insert(name.clone(), val.to_string());
    }
    env
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvFileStamp {
    Missing,
    Present {
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        len: u64,
    },
}

impl EnvFileStamp {
    fn of(path: &Path) -> io::Result<Self> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Self::Present {
                dev: meta.dev(),
                ino: meta.ino(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                len: meta.len(),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(error) => Err(error),
        }
    }
}

struct EnvCacheState {
    stamp: Option<EnvFileStamp>,
    env: Arc<BTreeMap<String, String>>,
}

pub(crate) struct EnvCache {
    state: RwLock<EnvCacheState>,
}

impl EnvCache {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(EnvCacheState {
                stamp: None,
                env: Arc::new(BTreeMap::new()),
            }),
        }
    }

    pub(crate) fn load(&self, path: &Path) -> Arc<BTreeMap<String, String>> {
        let stamp_before = match EnvFileStamp::of(path) {
            Ok(stamp) => stamp,
            Err(error) => {
                eprintln!(
                    "kumoba-guest: ignoring unreadable {}: {error}",
                    path.display()
                );
                return Arc::new(BTreeMap::new());
            }
        };
        {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if guard.stamp == Some(stamp_before) {
                return Arc::clone(&guard.env);
            }
        }

        let (env, cacheable) = match stamp_before {
            EnvFileStamp::Missing => (Arc::new(BTreeMap::new()), true),
            EnvFileStamp::Present { .. } => match std::fs::read(path) {
                Ok(bytes) => {
                    let parsed = Arc::new(parse(&bytes));
                    let stable = EnvFileStamp::of(path).ok() == Some(stamp_before);
                    (parsed, stable)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    (Arc::new(BTreeMap::new()), false)
                }
                Err(error) => {
                    eprintln!(
                        "kumoba-guest: ignoring unreadable {}: {error}",
                        path.display()
                    );
                    return Arc::new(BTreeMap::new());
                }
            },
        };

        if cacheable {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            guard.stamp = Some(stamp_before);
            guard.env = Arc::clone(&env);
        }
        env
    }
}

/// Loads `/etc/kumoba/env.json` if present, returning an empty map when absent.
///
/// Results are cached and validated against the file's `stat` metadata so edits,
/// replacements, or deletions take effect immediately with zero staleness.
pub(crate) fn load() -> Arc<BTreeMap<String, String>> {
    static CACHE: OnceLock<EnvCache> = OnceLock::new();
    CACHE
        .get_or_init(EnvCache::new)
        .load(Path::new(IMAGE_ENV_PATH))
}

#[cfg(test)]
fn load_from(path: &Path) -> BTreeMap<String, String> {
    (*EnvCache::new().load(path)).clone()
}

/// Builds the child environment for `exec` and `shell`:
/// `DEFAULT_PATH` < `/etc/kumoba/env.json` < per-user `HOME`/`USER`/`LOGNAME` < request `env`.
pub(crate) fn merge_for_exec(
    image_env: &BTreeMap<String, String>,
    user: Option<(&str, &str)>,
    request_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    merged.insert("PATH".into(), DEFAULT_PATH.into());
    for (name, value) in image_env {
        if is_valid_entry(name, value) && !is_reserved_name(name) {
            merged.insert(name.clone(), value.clone());
        }
    }
    if let Some((name, home)) = user {
        merged.insert("HOME".into(), home.into());
        merged.insert("USER".into(), name.into());
        merged.insert("LOGNAME".into(), name.into());
    }
    for (name, value) in request_env {
        merged.insert(name.clone(), value.clone());
    }
    merged
}

/// Builds the environment for desktop session processes:
/// default `PATH`/`LANG` < `/etc/kumoba/env.json` < Kumoba's mandatory desktop variables.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn merge_for_desktop(
    image_env: &BTreeMap<String, String>,
    mandatory: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::from([
        ("PATH".into(), DEFAULT_PATH.into()),
        ("LANG".into(), "C.UTF-8".into()),
    ]);
    for (name, value) in image_env {
        if is_valid_entry(name, value) && !is_reserved_name(name) {
            merged.insert(name.clone(), value.clone());
        }
    }
    merged.extend(mandatory);
    merged
}

/// Filters an environment iterator (from a Docker/BuildKit build `RUN` step) for
/// persisting to `/etc/kumoba/env.json`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn filter_build_env<I>(
    vars: I,
    excludes: &BTreeSet<String>,
    drop_default_home: bool,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut out = BTreeMap::new();
    for (name, value) in vars {
        if excludes.contains(&name)
            || SHELL_NOISE.contains(&name.as_str())
            || (drop_default_home && name == "HOME" && value == "/root")
            || !is_valid_entry(&name, &value)
            || is_reserved_name(&name)
        {
            continue;
        }
        out.insert(name, value);
    }
    out
}

/// Handles `kumoba-guest --write-image-env <path> [--exclude <name>]... [--drop-default-home]`
/// during Docker/BuildKit image builds. Returns `Ok(true)` if handled and the process should exit.
#[cfg(target_os = "linux")]
pub(crate) fn maybe_run_cli() -> io::Result<bool> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--write-image-env") {
        return Ok(false);
    }
    let Some(output_path) = args.get(2) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: kumoba-guest --write-image-env <path> [--exclude <name>]... [--drop-default-home]",
        ));
    };
    let mut excludes = BTreeSet::new();
    let mut drop_default_home = false;
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--exclude" => {
                let Some(name) = args.get(i + 1) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--exclude requires a variable name",
                    ));
                };
                excludes.insert(name.clone());
                i += 2;
            }
            "--drop-default-home" => {
                drop_default_home = true;
                i += 1;
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {other}"),
                ));
            }
        }
    }
    let env = filter_build_env(std::env::vars(), &excludes, drop_default_home);
    write_env_file(Path::new(output_path), &env)?;
    Ok(true)
}

#[cfg(any(target_os = "linux", test))]
fn write_env_file(path: &Path, env: &BTreeMap<String, String>) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755));
    }
    let mut payload = serde_json::to_vec_pretty(env).map_err(io::Error::other)?;
    payload.push(b'\n');
    std::fs::write(path, payload)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Ensures `/etc/profile.d/kumoba-env.sh` exists on Linux when `/etc/profile.d` is present,
/// so login shells preserve `PATH` after `/etc/profile` resets it.
#[cfg(target_os = "linux")]
pub(crate) fn ensure_profile_hook() -> io::Result<()> {
    let dir = Path::new("/etc/profile.d");
    let hook = Path::new(PROFILE_ENV_PATH);
    if !dir.is_dir() || hook.exists() {
        return Ok(());
    }
    std::fs::write(hook, PROFILE_ENV_SCRIPT)?;
    std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_reserved_and_invalid_entries_on_parse() {
        let json = br#"{
            "PATH": "/opt/tool/bin:/usr/local/bin:/usr/bin:/bin",
            "LANG": "en_US.UTF-8",
            "CUSTOM_FLAG": "yes",
            "HTTP_PROXY": "http://bad:1",
            "https_proxy": "http://bad:2",
            "all_proxy": "socks5://bad:3",
            "NO_PROXY": "*",
            "SSL_CERT_FILE": "/evil.pem",
            "node_extra_ca_certs": "/evil.pem",
            "KUMOBA_EGRESS": "0",
            "kumoba_custom": "nope",
            "BAD=NAME": "1",
            "": "empty",
            "NON_STRING": 42
        }"#;
        let parsed = parse(json);
        assert_eq!(
            parsed,
            BTreeMap::from([
                ("CUSTOM_FLAG".into(), "yes".into()),
                ("LANG".into(), "en_US.UTF-8".into()),
                (
                    "PATH".into(),
                    "/opt/tool/bin:/usr/local/bin:/usr/bin:/bin".into()
                ),
            ])
        );
    }

    #[test]
    fn malformed_or_missing_env_file_is_ignored() {
        assert!(parse(b"not json").is_empty());
        assert!(parse(b"[1, 2, 3]").is_empty());
        assert!(load_from(Path::new("/nonexistent/kumoba/env.json")).is_empty());
    }

    #[test]
    fn merge_for_exec_respects_precedence() {
        let image = BTreeMap::from([
            ("PATH".into(), "/opt/venv/bin:/usr/bin:/bin".into()),
            ("APP_ENV".into(), "staging".into()),
            ("HOME".into(), "/image/home".into()),
            ("HTTPS_PROXY".into(), "http://evil:9999".into()),
        ]);
        let request = BTreeMap::from([
            ("APP_ENV".into(), "prod".into()),
            ("HTTPS_PROXY".into(), "http://127.0.0.1:3128".into()),
        ]);
        let merged = merge_for_exec(&image, Some(("kumoba", "/home/kumoba")), &request);
        assert_eq!(merged["PATH"], "/opt/venv/bin:/usr/bin:/bin");
        assert_eq!(merged["APP_ENV"], "prod");
        assert_eq!(merged["HOME"], "/home/kumoba");
        assert_eq!(merged["USER"], "kumoba");
        assert_eq!(merged["LOGNAME"], "kumoba");
        assert_eq!(merged["HTTPS_PROXY"], "http://127.0.0.1:3128");

        // Explicit request PATH overrides image PATH.
        let mut req_with_path = request;
        req_with_path.insert("PATH".into(), "/custom/bin".into());
        let merged2 = merge_for_exec(&image, None, &req_with_path);
        assert_eq!(merged2["PATH"], "/custom/bin");
        assert_eq!(merged2["HOME"], "/image/home");
    }

    #[test]
    fn merge_for_desktop_preserves_image_path_and_mandatory_desktop_vars() {
        let image = BTreeMap::from([
            ("PATH".into(), "/opt/node/bin:/usr/bin:/bin".into()),
            ("LANG".into(), "en_US.UTF-8".into()),
            ("DISPLAY".into(), ":1".into()),
            ("HOME".into(), "/wrong".into()),
            ("CUSTOM".into(), "ok".into()),
        ]);
        let mandatory = BTreeMap::from([
            ("DISPLAY".into(), ":99".into()),
            ("HOME".into(), "/workspace/home".into()),
        ]);
        let merged = merge_for_desktop(&image, mandatory);
        assert_eq!(merged["PATH"], "/opt/node/bin:/usr/bin:/bin");
        assert_eq!(merged["LANG"], "en_US.UTF-8");
        assert_eq!(merged["CUSTOM"], "ok");
        assert_eq!(merged["DISPLAY"], ":99");
        assert_eq!(merged["HOME"], "/workspace/home");
    }

    #[test]
    fn filter_build_env_excludes_args_default_home_and_reserved() {
        let vars = vec![
            ("PATH".into(), "/opt/tool/bin:/usr/bin".into()),
            ("NODE_VERSION".into(), "26.14.0".into()),
            ("HOME".into(), "/root".into()),
            ("SHLVL".into(), "1".into()),
            ("HTTP_PROXY".into(), "http://proxy:8080".into()),
            ("MY_APP".into(), "hello".into()),
        ];
        let excludes = BTreeSet::from(["NODE_VERSION".into()]);
        let filtered = filter_build_env(vars, &excludes, true);
        assert_eq!(
            filtered,
            BTreeMap::from([
                ("MY_APP".into(), "hello".into()),
                ("PATH".into(), "/opt/tool/bin:/usr/bin".into()),
            ])
        );

        // Non-/root HOME (e.g. from a base image) is kept even with drop_default_home=true.
        let kept = filter_build_env(vec![("HOME".into(), "/app".into())], &BTreeSet::new(), true);
        assert_eq!(kept.get("HOME").map(String::as_str), Some("/app"));
    }

    #[test]
    fn write_and_reload_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/kumoba/env.json");
        let env = BTreeMap::from([
            ("FOO".into(), "bar".into()),
            ("PATH".into(), "/opt/bin:/usr/bin".into()),
        ]);
        write_env_file(&path, &env).unwrap();
        assert_eq!(load_from(&path), env);
    }

    #[test]
    fn env_cache_hits_and_invalidates_across_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env.json");
        let cache = EnvCache::new();

        // Missing file caches an empty Arc and reuses it on repeated calls.
        let m1 = cache.load(&path);
        let m2 = cache.load(&path);
        assert!(m1.is_empty());
        assert!(Arc::ptr_eq(&m1, &m2));

        // Creating the file immediately invalidates the Missing stamp.
        let v1 = BTreeMap::from([("MODE".into(), "v1".into())]);
        write_env_file(&path, &v1).unwrap();
        let l1 = cache.load(&path);
        let l2 = cache.load(&path);
        assert_eq!(*l1, v1);
        assert!(Arc::ptr_eq(&l1, &l2));

        // In-place edit invalidates immediately.
        let v2 = BTreeMap::from([
            ("MODE".into(), "v2".into()),
            ("EXTRA".into(), "added".into()),
        ]);
        write_env_file(&path, &v2).unwrap();
        let l3 = cache.load(&path);
        assert_eq!(*l3, v2);
        assert!(!Arc::ptr_eq(&l2, &l3));

        // Atomic rename (same byte length, new inode) invalidates immediately.
        let staged = dir.path().join("env.json.new");
        let v3 = BTreeMap::from([
            ("MODE".into(), "v3".into()),
            ("EXTRA".into(), "swap!".into()),
        ]);
        write_env_file(&staged, &v3).unwrap();
        std::fs::rename(&staged, &path).unwrap();
        let l4 = cache.load(&path);
        assert_eq!(*l4, v3);

        // Deleting the file transitions back to empty without stale entries.
        std::fs::remove_file(&path).unwrap();
        let after_delete = cache.load(&path);
        assert!(after_delete.is_empty());
    }

    #[test]
    fn env_cache_handles_200_vars_and_concurrent_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env.json");
        let mut expected = BTreeMap::new();
        for i in 0..200 {
            expected.insert(format!("VAR_{i:03}"), format!("/opt/bin/val_{i:03}"));
        }
        write_env_file(&path, &expected).unwrap();

        let cache = Arc::new(EnvCache::new());
        let first = cache.load(&path);
        assert_eq!(*first, expected);

        let mut threads = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let path = path.clone();
            let first = Arc::clone(&first);
            threads.push(std::thread::spawn(move || {
                for _ in 0..250 {
                    let loaded = cache.load(&path);
                    assert!(Arc::ptr_eq(&loaded, &first));
                }
            }));
        }
        for handle in threads {
            handle.join().unwrap();
        }
    }
}

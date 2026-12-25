use base64::{Engine, engine::general_purpose::STANDARD};
use kumoba_protocol::{Entry, EntryKind, MAX_DATA, MAX_FRAME, Response};
#[cfg(target_os = "linux")]
use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};
use std::{
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Account {
    pub uid: u32,
    pub gid: u32,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct User {
    pub account: Account,
    pub home: String,
    pub name: String,
    pub shell: String,
}

pub(crate) fn path_valid(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 4096
        && !path.contains('\0')
        && !path.split('/').any(|part| part == "..")
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

#[cfg(target_os = "linux")]
const MAX_IDENTITY_CACHE_ENTRIES: usize = 1024;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
    len: u64,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalFileStamp {
    Missing,
    Present(FileStamp),
}

#[cfg(target_os = "linux")]
impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            len: meta.len(),
        }
    }

    fn of(path: &Path) -> io::Result<Self> {
        Ok(Self::from_metadata(&std::fs::metadata(path)?))
    }

    fn of_optional(path: &Path) -> io::Result<OptionalFileStamp> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(OptionalFileStamp::Present(Self::from_metadata(&meta))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OptionalFileStamp::Missing),
            Err(error) => Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_passwd_user(passwd: &str, name: &str) -> Option<User> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        let _password = fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        let gid = fields.next()?.parse().ok()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        let shell = fields.next()?;
        Some(User {
            account: Account { uid, gid },
            home: home.to_string(),
            name: name.to_string(),
            shell: shell.to_string(),
        })
    })
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct PasswdCacheState {
    stamp: Option<FileStamp>,
    entries: HashMap<String, Option<User>>,
}

#[cfg(target_os = "linux")]
pub(crate) struct PasswdCache {
    state: RwLock<PasswdCacheState>,
}

#[cfg(target_os = "linux")]
impl PasswdCache {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(PasswdCacheState::default()),
        }
    }

    fn lookup_cached<T>(
        &self,
        path: &Path,
        name: &str,
        extract: impl Fn(&User) -> T,
    ) -> io::Result<T> {
        let stamp_before = FileStamp::of(path)?;
        {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if guard.stamp == Some(stamp_before)
                && let Some(cached) = guard.entries.get(name)
            {
                return cached
                    .as_ref()
                    .map(extract)
                    .ok_or_else(|| invalid("unknown guest user"));
            }
        }
        let passwd = std::fs::read_to_string(path)?;
        let parsed = parse_passwd_user(&passwd, name);
        let result = parsed
            .as_ref()
            .map(extract)
            .ok_or_else(|| invalid("unknown guest user"));
        if FileStamp::of(path).ok() == Some(stamp_before) {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if guard.stamp != Some(stamp_before) {
                guard.entries.clear();
                guard.stamp = Some(stamp_before);
            } else if guard.entries.len() >= MAX_IDENTITY_CACHE_ENTRIES {
                guard.entries.clear();
            }
            guard.entries.insert(name.to_string(), parsed);
        }
        result
    }

    pub(crate) fn resolve_user(&self, path: &Path, name: &str) -> io::Result<User> {
        self.lookup_cached(path, name, User::clone)
    }

    fn resolve_account(&self, path: &Path, name: &str) -> io::Result<Account> {
        self.lookup_cached(path, name, |user| user.account)
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct GroupCacheState {
    stamp: Option<OptionalFileStamp>,
    entries: HashMap<String, (libc::gid_t, std::sync::Arc<[libc::gid_t]>)>,
}

#[cfg(target_os = "linux")]
pub(crate) struct GroupCache {
    state: RwLock<GroupCacheState>,
}

#[cfg(target_os = "linux")]
impl GroupCache {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(GroupCacheState::default()),
        }
    }

    fn resolve_with(
        &self,
        group_path: &Path,
        name: &str,
        gid: libc::gid_t,
        load: impl FnOnce(&str, libc::gid_t) -> io::Result<Vec<libc::gid_t>>,
    ) -> io::Result<std::sync::Arc<[libc::gid_t]>> {
        let Ok(stamp_before) = FileStamp::of_optional(group_path) else {
            return Ok(std::sync::Arc::from(load(name, gid)?));
        };
        {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if guard.stamp == Some(stamp_before)
                && let Some((cached_gid, groups)) = guard.entries.get(name)
                && *cached_gid == gid
            {
                return Ok(std::sync::Arc::clone(groups));
            }
        }
        let groups: std::sync::Arc<[libc::gid_t]> = std::sync::Arc::from(load(name, gid)?);
        if FileStamp::of_optional(group_path).ok() == Some(stamp_before) {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if guard.stamp != Some(stamp_before) {
                guard.entries.clear();
                guard.stamp = Some(stamp_before);
            } else if guard.entries.len() >= MAX_IDENTITY_CACHE_ENTRIES {
                guard.entries.clear();
            }
            guard
                .entries
                .insert(name.to_string(), (gid, std::sync::Arc::clone(&groups)));
        }
        Ok(groups)
    }
}

#[cfg(target_os = "linux")]
static PASSWD_CACHE: std::sync::OnceLock<PasswdCache> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
static GROUP_CACHE: std::sync::OnceLock<GroupCache> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
pub(crate) fn resolve_user(name: &str) -> io::Result<User> {
    PASSWD_CACHE
        .get_or_init(PasswdCache::new)
        .resolve_user(Path::new("/etc/passwd"), name)
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_user(name: &str) -> io::Result<User> {
    use std::ffi::{CStr, CString};
    let wanted = CString::new(name).map_err(|_| invalid("unknown guest user"))?;
    // SAFETY: `libc::passwd` is a C struct of scalar and pointer fields where all-zero bytes are valid.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: `wanted` is a valid NUL-terminated `CString`, `entry` and `found` are valid writable
    // pointers, and `buffer` has `buffer.len()` writable bytes.
    let status = unsafe {
        libc::getpwnam_r(
            wanted.as_ptr(),
            &raw mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &raw mut found,
        )
    };
    if status != 0 || found.is_null() {
        return Err(invalid("unknown guest user"));
    }
    let text = |value: *mut libc::c_char| {
        // SAFETY: `getpwnam_r` succeeded and populated `entry`'s string fields with valid
        // NUL-terminated C strings backed by `buffer`, which outlives this closure.
        unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned()
    };
    Ok(User {
        account: Account {
            uid: entry.pw_uid,
            gid: entry.pw_gid,
        },
        home: text(entry.pw_dir),
        name: name.to_string(),
        shell: text(entry.pw_shell),
    })
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_setugid_np(uid: libc::uid_t, gid: libc::gid_t) -> libc::c_int;
}

#[cfg(target_os = "macos")]
const KAUTH_ID_NONE: u32 = u32::MAX - 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owner {
    account: Account,
    #[cfg(target_os = "linux")]
    groups: std::sync::Arc<[libc::gid_t]>,
    #[cfg(target_os = "macos")]
    name: std::ffi::CString,
}

#[cfg(target_os = "linux")]
pub(crate) fn resolve_owner(name: &str) -> io::Result<Owner> {
    let account = PASSWD_CACHE
        .get_or_init(PasswdCache::new)
        .resolve_account(Path::new("/etc/passwd"), name)?;
    let groups = GROUP_CACHE.get_or_init(GroupCache::new).resolve_with(
        Path::new("/etc/group"),
        name,
        account.gid,
        group_list,
    )?;
    Ok(Owner { account, groups })
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_owner(name: &str) -> io::Result<Owner> {
    Owner::of(&resolve_user(name)?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Owner {
    pub(crate) fn of(user: &User) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let owner = Self {
            account: user.account,
            groups: GROUP_CACHE.get_or_init(GroupCache::new).resolve_with(
                Path::new("/etc/group"),
                &user.name,
                user.account.gid,
                group_list,
            )?,
        };
        #[cfg(target_os = "macos")]
        let owner = Self {
            account: user.account,
            name: std::ffi::CString::new(user.name.as_str())
                .map_err(|_| invalid("unknown guest user"))?,
        };
        Ok(owner)
    }

    pub(crate) fn become_in_child(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        set_thread_groups(&self.groups)?;
        #[cfg(target_os = "macos")]
        // SAFETY: `self.name` is a valid NUL-terminated `CString` used in the forked child before exec.
        if unsafe {
            libc::initgroups(
                self.name.as_ptr(),
                crate::agent::initgroups_gid(self.account.gid),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `setgid` takes only a numeric GID and runs in the forked child before exec.
        if unsafe { libc::setgid(self.account.gid) } != 0
            // SAFETY: `setuid` takes only a numeric UID and runs in the forked child before exec.
            || unsafe { libc::setuid(self.account.uid) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
const GROUPS_MAX: usize = 65536;

#[cfg(target_os = "linux")]
fn group_list(name: &str, gid: libc::gid_t) -> io::Result<Vec<libc::gid_t>> {
    let name = std::ffi::CString::new(name).map_err(|_| invalid("unknown guest user"))?;
    let mut groups: Vec<libc::gid_t> = vec![0; 32];
    loop {
        let mut count = libc::c_int::try_from(groups.len()).map_err(io::Error::other)?;
        // SAFETY: `name` is a valid NUL-terminated `CString`, `groups` has writable capacity for
        // `count` `gid_t` entries, and `&raw mut count` is a valid writable `c_int` pointer.
        let found =
            unsafe { libc::getgrouplist(name.as_ptr(), gid, groups.as_mut_ptr(), &raw mut count) };
        let count = usize::try_from(count).unwrap_or(0);
        if found >= 0 {
            groups.truncate(count);
            return Ok(groups);
        }
        if count <= groups.len() {
            return Err(io::Error::last_os_error());
        }
        if groups.len() >= GROUPS_MAX {
            return Err(invalid("guest user is in too many groups"));
        }
        groups.resize(count.min(GROUPS_MAX), 0);
    }
}

#[cfg(target_os = "linux")]
fn thread_groups() -> io::Result<Vec<libc::gid_t>> {
    // SAFETY: Passing size `0` to `getgroups` queries the group count without dereferencing null.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let mut groups: Vec<libc::gid_t> =
        vec![0; usize::try_from(count).map_err(|_| io::Error::last_os_error())?];
    // SAFETY: `groups` was allocated with `count` writable `gid_t` elements.
    let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(count).map_err(|_| io::Error::last_os_error())?);
    Ok(groups)
}

#[cfg(target_os = "linux")]
fn set_thread_groups(groups: &[libc::gid_t]) -> io::Result<()> {
    // SAFETY: Direct `SYS_setgroups` updates only the calling thread's supplementary groups, and
    // `groups.as_ptr()` points to `groups.len()` valid `gid_t` elements.
    if unsafe { libc::syscall(libc::SYS_setgroups, groups.len(), groups.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn fs_ids() -> (libc::uid_t, libc::gid_t) {
    let unchanged = libc::uid_t::MAX;
    // SAFETY: Passing `uid_t::MAX` (`-1`) queries the calling thread's current fsuid unchanged.
    let uid = unsafe { libc::setfsuid(unchanged) };
    // SAFETY: Passing `gid_t::MAX` (`-1`) queries the calling thread's current fsgid unchanged.
    let gid = unsafe { libc::setfsgid(unchanged) };
    (uid.cast_unsigned(), gid.cast_unsigned())
}

#[cfg(target_os = "linux")]
struct Assumed {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
}

#[cfg(target_os = "linux")]
impl Assumed {
    fn new(owner: &Owner) -> io::Result<Self> {
        let (uid, gid) = fs_ids();
        let assumed = Self {
            uid,
            gid,
            groups: thread_groups()?,
        };
        set_thread_groups(&owner.groups)?;
        // SAFETY: `setfsgid` and `setfsuid` take numeric IDs and update only the calling thread's
        // filesystem credentials; `Assumed::drop` restores them.
        unsafe {
            libc::setfsgid(owner.account.gid);
            libc::setfsuid(owner.account.uid);
        }
        if fs_ids() != (owner.account.uid, owner.account.gid) {
            return Err(io::Error::other("could not act as the guest user"));
        }
        Ok(assumed)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Assumed {
    fn drop(&mut self) {
        // SAFETY: `setfsuid` and `setfsgid` take numeric IDs and restore the calling thread's
        // saved filesystem credentials.
        unsafe {
            libc::setfsuid(self.uid);
            libc::setfsgid(self.gid);
        }
        let restored = fs_ids() == (self.uid, self.gid)
            && set_thread_groups(&self.groups).is_ok()
            && thread_groups().is_ok_and(|groups| groups == self.groups);
        if !restored {
            eprintln!("agent: could not restore its own identity after a file operation");
            std::process::abort();
        }
    }
}

#[cfg(target_os = "macos")]
struct Assumed;

#[cfg(target_os = "macos")]
impl Assumed {
    fn new(owner: &Owner) -> io::Result<Self> {
        // SAFETY: `pthread_setugid_np` sets only the calling thread's per-thread UID/GID on macOS
        // and has no pointer preconditions.
        if unsafe { pthread_setugid_np(owner.account.uid, owner.account.gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let assumed = Self;
        // SAFETY: `owner.name` is a valid NUL-terminated `CString` for initializing supplementary
        // groups on the calling thread.
        if unsafe {
            libc::initgroups(
                owner.name.as_ptr(),
                crate::agent::initgroups_gid(owner.account.gid),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(assumed)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Assumed {
    fn drop(&mut self) {
        // SAFETY: Passing `KAUTH_ID_NONE` resets the calling thread's per-thread identity override
        // back to the process credentials.
        unsafe {
            pthread_setugid_np(KAUTH_ID_NONE, KAUTH_ID_NONE);
        }
    }
}

fn as_account<T>(
    owner: Option<&Owner>,
    operation: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let Some(owner) = owner else {
        return operation();
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _assumed = Assumed::new(owner)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = owner;
    operation()
}

fn create_parents(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => std::fs::create_dir_all(parent),
        _ => Ok(()),
    }
}

pub(crate) fn open_regular(
    options: &mut std::fs::OpenOptions,
    flags: libc::c_int,
    path: impl AsRef<Path>,
) -> io::Result<std::fs::File> {
    let not_regular = || invalid("only regular files are supported");
    let path = path.as_ref();
    let existing = if flags & libc::O_NOFOLLOW == 0 {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    if existing.is_ok_and(|metadata| {
        let kind = metadata.file_type();
        kind.is_char_device() || kind.is_block_device() || kind.is_fifo() || kind.is_socket()
    }) {
        return Err(not_regular());
    }
    let file = options
        .custom_flags(flags | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ENXIO | libc::EOPNOTSUPP) => not_regular(),
            _ => error,
        })?;
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

pub(crate) async fn read_at(
    path: &str,
    offset: u64,
    len: usize,
    owner: Option<Owner>,
) -> io::Result<(Vec<u8>, u64)> {
    if !path_valid(path) || len == 0 || len > MAX_DATA {
        return Err(invalid("invalid file read"));
    }
    let target = path.to_string();
    tokio::task::spawn_blocking(move || {
        as_account(owner.as_ref(), || {
            let mut file = open_regular(std::fs::OpenOptions::new().read(true), 0, &target)?;
            let metadata = file.metadata()?;
            file.seek(io::SeekFrom::Start(offset))?;
            let mut data =
                Vec::with_capacity(len.min(
                    usize::try_from(metadata.len().saturating_sub(offset)).unwrap_or(usize::MAX),
                ));
            file.take(len as u64).read_to_end(&mut data)?;
            Ok((data, metadata.len()))
        })
    })
    .await
    .map_err(io::Error::other)?
}

pub(crate) async fn write_at(
    path: &str,
    offset: u64,
    encoded: &str,
    truncate: bool,
    owner: Option<Owner>,
) -> io::Result<()> {
    if !path_valid(path) {
        return Err(invalid("invalid guest path"));
    }
    let data = STANDARD.decode(encoded).map_err(io::Error::other)?;
    if data.len() > MAX_DATA {
        return Err(invalid("file chunk exceeds transfer limit"));
    }
    let target = path.to_string();
    tokio::task::spawn_blocking(move || {
        as_account(owner.as_ref(), || {
            let target = Path::new(&target);
            create_parents(target)?;
            let mut file = open_regular(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(truncate)
                    .mode(0o644),
                libc::O_NOFOLLOW,
                target,
            )?;
            file.seek(io::SeekFrom::Start(offset))?;
            file.write_all(&data)?;
            file.flush()
        })
    })
    .await
    .map_err(io::Error::other)?
}

pub(crate) struct Upload {
    target: PathBuf,
    owner: Option<Owner>,
    file: std::fs::File,
    staged: Option<Staged>,
    truncate: bool,
}

struct Staged {
    path: tempfile::TempPath,
    parent: std::fs::File,
    mode: u32,
}

pub(crate) fn umask() -> u32 {
    static UMASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *UMASK.get_or_init(|| {
        // SAFETY: `umask()` is initialized once at agent startup via `OnceLock` and immediately restored.
        let current = unsafe { libc::umask(0o022) };
        // SAFETY: Restores the process umask to the value just returned by `libc::umask`.
        unsafe { libc::umask(current) };
        current as u32
    })
}

fn refuse_irregular(target: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(io::Error::from_raw_os_error(libc::ELOOP))
        }
        Ok(metadata) if !metadata.is_file() => Err(invalid("only regular files are supported")),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn unless_denied<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        Err(error) => Err(error),
    }
}

fn stage_beside(
    target: &Path,
    existing: Option<&std::fs::Metadata>,
) -> io::Result<Option<(std::fs::File, Staged)>> {
    if existing.is_some_and(|metadata| metadata.nlink() > 1) {
        return Ok(None);
    }
    let directory = target
        .parent()
        .ok_or_else(|| invalid("invalid guest path"))?;
    let Some(parent) = unless_denied(std::fs::File::open(directory))? else {
        return Ok(None);
    };
    let Some(staged) = unless_denied(
        tempfile::Builder::new()
            .prefix(".kumoba-upload-")
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(directory),
    )?
    else {
        return Ok(None);
    };
    if let Some(metadata) = existing {
        let current = staged.as_file().metadata()?;
        if (current.uid(), current.gid()) != (metadata.uid(), metadata.gid())
            && unless_denied(std::os::unix::fs::fchown(
                staged.as_file(),
                Some(metadata.uid()),
                Some(metadata.gid()),
            ))?
            .is_none()
        {
            return Ok(None);
        }
    }
    let (file, path) = staged.into_parts();
    Ok(Some((
        file,
        Staged {
            path,
            parent,
            mode: existing.map_or_else(|| 0o644 & !umask(), |metadata| metadata.mode() & 0o7777),
        },
    )))
}

impl Upload {
    pub(crate) async fn begin(path: &str, owner: Option<Owner>) -> io::Result<Self> {
        if !path_valid(path) {
            return Err(invalid("invalid guest path"));
        }
        let target = PathBuf::from(path);
        tokio::task::spawn_blocking(move || {
            let assumed = owner.clone();
            as_account(assumed.as_ref(), || {
                create_parents(&target)?;
                let existing = match open_regular(
                    std::fs::OpenOptions::new().write(true),
                    libc::O_NOFOLLOW,
                    &target,
                ) {
                    Ok(file) => Some(file),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                let metadata = existing.as_ref().map(std::fs::File::metadata).transpose()?;
                if let Some((file, staged)) = stage_beside(&target, metadata.as_ref())? {
                    return Ok(Self {
                        target,
                        owner,
                        file,
                        staged: Some(staged),
                        truncate: false,
                    });
                }
                let file = match existing {
                    Some(file) => file,
                    None => open_regular(
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .mode(0o644),
                        libc::O_NOFOLLOW,
                        &target,
                    )?,
                };
                Ok(Self {
                    target,
                    owner,
                    file,
                    staged: None,
                    truncate: true,
                })
            })
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) async fn write(&mut self, encoded: &str) -> io::Result<()> {
        let data = STANDARD.decode(encoded).map_err(io::Error::other)?;
        if data.len() > MAX_DATA {
            return Err(invalid("file chunk exceeds transfer limit"));
        }
        let mut file = self.file.try_clone()?;
        let truncate = std::mem::take(&mut self.truncate);
        tokio::task::spawn_blocking(move || {
            if truncate {
                file.set_len(0)?;
            }
            Write::write_all(&mut file, &data)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) async fn commit(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            let Self {
                target,
                owner,
                file,
                staged,
                truncate,
            } = self;
            if truncate {
                file.set_len(0)?;
            }
            let Some(staged) = staged else {
                return file.sync_all();
            };
            as_account(owner.as_ref(), || {
                file.set_permissions(std::fs::Permissions::from_mode(staged.mode))?;
                file.sync_all()?;
                refuse_irregular(&target)?;
                staged.path.persist(&target).map_err(|error| error.error)
            })?;
            if let Err(error) = staged.parent.sync_all() {
                eprintln!(
                    "agent: upload to {} replaced the file but syncing its directory failed: {error}",
                    target.display()
                );
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(crate) fn list(path: &str, owner: Option<&Owner>) -> io::Result<Vec<Entry>> {
    if !path_valid(path) {
        return Err(invalid("invalid guest path"));
    }
    as_account(owner, || list_entries(path))
}

fn list_entries(path: &str) -> io::Result<Vec<Entry>> {
    let entries = std::fs::read_dir(path)?.map(|entry| {
        let entry = entry?;
        let metadata = std::fs::metadata(entry.path()).or_else(|_| entry.metadata())?;
        Ok(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind: if metadata.is_dir() {
                EntryKind::Directory
            } else if metadata.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            },
            size: metadata.size(),
        })
    });
    collect_entries(entries, MAX_FRAME)
}

fn collect_entries(
    source: impl Iterator<Item = io::Result<Entry>>,
    limit: usize,
) -> io::Result<Vec<Entry>> {
    // Start with the response envelope and reuse one buffer to measure each
    // entry with the same JSON escaping as send. Sorting won't change the size.
    let mut encoded = serde_json::to_vec(&Response::Entries(Vec::new()))?;
    let mut bytes = encoded.len();
    let mut entries = Vec::new();
    for entry in source {
        let entry = entry?;
        if entries.len() == 100_000 {
            return Err(invalid(
                "directory has too many entries. Try listing a smaller directory",
            ));
        }
        encoded.clear();
        serde_json::to_writer(&mut encoded, &entry)?;
        bytes += encoded.len() + usize::from(!entries.is_empty()); // comma
        if bytes > limit {
            return Err(invalid(
                "directory listing exceeds the response size limit. Try listing a smaller directory",
            ));
        }
        entries.push(entry);
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn chunked_write_then_read_round_trips_past_one_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deeper/file.bin");
        let path = path.to_str().unwrap();
        let chunk = vec![7u8; MAX_DATA];
        write_at(path, 0, &STANDARD.encode(&chunk), true, None)
            .await
            .unwrap();
        write_at(
            path,
            MAX_DATA as u64,
            &STANDARD.encode(b"tail"),
            false,
            None,
        )
        .await
        .unwrap();
        let (head, size) = read_at(path, 0, MAX_DATA, None).await.unwrap();
        assert_eq!(size, MAX_DATA as u64 + 4);
        assert_eq!(head.len(), MAX_DATA);
        let (tail, _) = read_at(path, MAX_DATA as u64, MAX_DATA, None)
            .await
            .unwrap();
        assert_eq!(tail, b"tail");
    }

    fn fifo(dir: &tempfile::TempDir) -> String {
        let path = dir.path().join("out.log");
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated `CString` inside the test tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        path.to_str().unwrap().to_string()
    }

    fn open_other_end(path: &str, write: bool) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(!write)
            .write(write)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    #[tokio::test]
    async fn write_to_a_fifo_without_reader_is_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = fifo(&dir);
        let data = STANDARD.encode(b"data");
        for truncate in [true, false] {
            let write = write_at(&path, 0, &data, truncate, None);
            let Ok(result) = tokio::time::timeout(Duration::from_secs(5), write).await else {
                let _ = open_other_end(&path, false);
                panic!("write to a FIFO blocked");
            };
            assert_eq!(
                result.unwrap_err().to_string(),
                "only regular files are supported"
            );
        }
    }

    #[tokio::test]
    async fn write_to_a_fifo_with_reader_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = fifo(&dir);
        let mut reader = open_other_end(&path, false).unwrap();
        let data = STANDARD.encode(b"data");
        let write = write_at(&path, 0, &data, true, None);
        let result = tokio::time::timeout(Duration::from_secs(5), write)
            .await
            .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "only regular files are supported"
        );
        let mut buffer = [0u8; 8];
        assert_eq!(Read::read(&mut reader, &mut buffer).unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn read_of_a_fifo_without_writer_is_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = fifo(&dir);
        let read = read_at(&path, 0, 16, None);
        let Ok(result) = tokio::time::timeout(Duration::from_secs(5), read).await else {
            let _ = open_other_end(&path, true);
            panic!("read of a FIFO blocked");
        };
        assert_eq!(
            result.unwrap_err().to_string(),
            "only regular files are supported"
        );
    }

    #[tokio::test]
    async fn reads_and_writes_of_a_socket_say_only_regular_files_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let path = path.to_str().unwrap();
        let data = STANDARD.encode(b"data");
        let results = [
            read_at(path, 0, 16, None).await.map(|_| ()),
            write_at(path, 0, &data, true, None).await,
            Upload::begin(path, None).await.map(|_| ()),
        ];
        for result in results {
            assert_eq!(
                result.unwrap_err().to_string(),
                "only regular files are supported"
            );
        }
    }

    struct Waiting {
        opened: std::sync::mpsc::Receiver<()>,
        thread: std::thread::JoinHandle<()>,
        path: String,
        write: bool,
    }

    fn wait_for_the_other_end(path: &str, write: bool) -> Waiting {
        let (sender, opened) = std::sync::mpsc::channel();
        let target = path.to_string();
        let thread = std::thread::spawn(move || {
            let _end = std::fs::OpenOptions::new()
                .read(!write)
                .write(write)
                .open(&target)
                .unwrap();
            let _ = sender.send(());
        });
        std::thread::sleep(Duration::from_millis(100));
        Waiting {
            opened,
            thread,
            path: path.to_string(),
            write,
        }
    }

    impl Waiting {
        fn opened(self) -> bool {
            let opened = self.opened.recv_timeout(Duration::from_millis(100)).is_ok();
            if !opened {
                drop(open_other_end(&self.path, !self.write).unwrap());
            }
            self.thread.join().unwrap();
            opened
        }
    }

    #[tokio::test]
    async fn refused_fifo_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = fifo(&dir);
        let data = STANDARD.encode(b"data");
        let waiting = wait_for_the_other_end(&path, true);
        assert!(read_at(&path, 0, 16, None).await.is_err());
        assert!(!waiting.opened(), "read opened the FIFO");
        for truncate in [true, false] {
            let waiting = wait_for_the_other_end(&path, false);
            assert!(write_at(&path, 0, &data, truncate, None).await.is_err());
            assert!(!waiting.opened(), "write opened the FIFO");
        }
        let waiting = wait_for_the_other_end(&path, false);
        assert!(Upload::begin(&path, None).await.is_err());
        assert!(!waiting.opened(), "upload opened the FIFO");
        let waiting = wait_for_the_other_end(&path, false);
        drop(open_other_end(&path, true).unwrap());
        assert!(waiting.opened());
    }

    #[tokio::test]
    async fn read_follows_a_symlink_only_to_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"hello").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            read_at(link.to_str().unwrap(), 0, 16, None).await.unwrap(),
            (b"hello".to_vec(), 5)
        );
        let pipe = fifo(&dir);
        let pipe_link = dir.path().join("pipe-link");
        std::os::unix::fs::symlink(&pipe, &pipe_link).unwrap();
        assert_eq!(
            read_at(pipe_link.to_str().unwrap(), 0, 16, None)
                .await
                .unwrap_err()
                .to_string(),
            "only regular files are supported"
        );
    }

    #[tokio::test]
    async fn listing_a_fifo_fails_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = fifo(&dir);
        let target = path.clone();
        let listing = tokio::task::spawn_blocking(move || list(&target, None));
        let Ok(result) = tokio::time::timeout(Duration::from_secs(5), listing).await else {
            let _ = open_other_end(&path, true);
            panic!("listing a FIFO blocked");
        };
        assert!(result.unwrap().is_err());
    }

    #[tokio::test]
    async fn write_into_an_existing_file_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, b"hello world").unwrap();
        let path = path.to_str().unwrap();
        write_at(path, 6, &STANDARD.encode(b"there"), false, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"hello there");
    }

    #[tokio::test]
    async fn write_through_a_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"keep").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let data = STANDARD.encode(b"gone");
        assert!(
            write_at(link.to_str().unwrap(), 0, &data, true, None)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"keep");
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn upload_replaces_an_existing_file_only_on_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"original config").unwrap();
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload
            .write(&STANDARD.encode(vec![1u8; MAX_DATA]))
            .await
            .unwrap();
        upload.write(&STANDARD.encode(b"tail")).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"original config");
        upload.commit().await.unwrap();
        let written = std::fs::read(&path).unwrap();
        assert_eq!(written.len(), MAX_DATA + 4);
        assert!(written.ends_with(b"\x01tail"));
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[tokio::test]
    async fn abandoned_upload_keeps_the_original_and_its_staging_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"original config").unwrap();
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload
            .write(&STANDARD.encode(vec![1u8; MAX_DATA]))
            .await
            .unwrap();
        assert_eq!(names_in(dir.path()).len(), 2);
        drop(upload);
        assert_eq!(std::fs::read(&path).unwrap(), b"original config");
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[tokio::test]
    async fn empty_upload_creates_an_empty_file_in_new_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/empty");
        let upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.commit().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }

    #[tokio::test]
    async fn upload_creates_missing_parents_and_leaves_existing_ones_alone() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = existing.join("a/b/c.txt");
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"hello")).await.unwrap();
        upload.commit().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&existing), 0o700);
        assert_eq!(mode(&existing.join("a")), 0o777 & !umask());
        assert_eq!(mode(&existing.join("a/b")), 0o777 & !umask());
    }

    #[tokio::test]
    async fn write_creates_missing_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x/y/z.txt");
        write_at(
            path.to_str().unwrap(),
            0,
            &STANDARD.encode(b"z"),
            true,
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"z");
    }

    #[tokio::test]
    async fn upload_under_a_regular_file_fails_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"keep").unwrap();
        let path = dir.path().join("file/sub/c.txt");
        assert!(Upload::begin(path.to_str().unwrap(), None).await.is_err());
        assert_eq!(std::fs::read(dir.path().join("file")).unwrap(), b"keep");
        assert_eq!(names_in(dir.path()), ["file"]);
    }

    #[tokio::test]
    async fn upload_with_parent_traversal_is_refused_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/new/../c.txt", dir.path().display());
        let begun = Upload::begin(&path, None).await;
        assert_eq!(begun.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        let written = write_at(&path, 0, &STANDARD.encode(b"x"), true, None).await;
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(names_in(dir.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn upload_cannot_create_parents_in_a_directory_it_cannot_write() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root bypasses file permissions");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let begun = Upload::begin(locked.join("a/c.txt").to_str().unwrap(), None).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(begun.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(names_in(&locked), Vec::<String>::new());
    }

    #[tokio::test]
    async fn upload_keeps_the_mode_of_the_file_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o755, 0o600] {
            let path = dir.path().join(format!("file-{mode:o}"));
            std::fs::write(&path, b"old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
            upload.write(&STANDARD.encode(b"new")).await.unwrap();
            upload.commit().await.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                mode
            );
        }
    }

    fn staging_in(dir: &Path) -> PathBuf {
        let names: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".kumoba-upload-")
            })
            .collect();
        assert_eq!(names.len(), 1);
        names.into_iter().next().unwrap()
    }

    #[tokio::test]
    async fn staging_copy_stays_private_until_commit() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o755, 0o4755, 0o600] {
            let path = dir.path().join(format!("file-{mode:o}"));
            std::fs::write(&path, b"old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
            upload.write(&STANDARD.encode(b"secret")).await.unwrap();
            let staged = std::fs::metadata(staging_in(dir.path())).unwrap();
            assert_eq!(staged.mode() & 0o7077, 0, "{mode:o}");
            upload.commit().await.unwrap();
            let replaced = std::fs::metadata(&path).unwrap();
            assert_eq!(replaced.mode() & 0o7777, mode);
            assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        }
        let path = dir.path().join("new.txt");
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"secret")).await.unwrap();
        let staged = std::fs::metadata(staging_in(dir.path())).unwrap();
        assert_eq!(staged.mode() & 0o7077, 0);
        upload.commit().await.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().mode() & 0o7777,
            0o644 & !umask()
        );
    }

    #[tokio::test]
    async fn failed_directory_sync_after_the_rename_still_reports_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"original config").unwrap();
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"new config")).await.unwrap();
        let (unsyncable, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        upload.staged.as_mut().unwrap().parent =
            std::fs::File::from(std::os::fd::OwnedFd::from(unsyncable));
        upload.commit().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new config");
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[tokio::test]
    async fn upload_into_a_directory_it_cannot_list_writes_in_place() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root bypasses file permissions");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("write-only");
        std::fs::create_dir(&locked).unwrap();
        let existing = locked.join("config.toml");
        std::fs::write(&existing, b"original config").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o300)).unwrap();
        let mut results = Vec::new();
        for path in [&existing, &locked.join("new.txt")] {
            results.push(
                async {
                    let mut upload = Upload::begin(path.to_str().unwrap(), None).await?;
                    upload.write(&STANDARD.encode(b"new")).await?;
                    upload.commit().await
                }
                .await,
            );
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        for result in results {
            result.unwrap();
        }
        assert_eq!(std::fs::read(&existing).unwrap(), b"new");
        assert_eq!(std::fs::read(locked.join("new.txt")).unwrap(), b"new");
        assert_eq!(names_in(&locked), ["config.toml", "new.txt"]);
    }

    #[tokio::test]
    async fn upload_refuses_symlinks_fifos_and_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"keep").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let socket = dir.path().join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let pipe = fifo(&dir);
        for target in [link.to_str().unwrap(), socket.to_str().unwrap(), &pipe] {
            let begun = tokio::time::timeout(Duration::from_secs(5), Upload::begin(target, None))
                .await
                .unwrap();
            assert!(begun.is_err(), "{target}");
        }
        assert_eq!(
            Upload::begin(&pipe, None).await.err().unwrap().to_string(),
            "only regular files are supported"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(names_in(dir.path()).len(), 4);
    }

    #[tokio::test]
    async fn commit_refuses_a_symlink_that_replaced_the_target_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"keep").unwrap();
        let path = dir.path().join("config.toml");
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"new")).await.unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(upload.commit().await.is_err());
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"keep");
        assert_eq!(names_in(dir.path()), ["config.toml", "real.txt"]);
    }

    #[tokio::test]
    async fn upload_over_a_hard_linked_file_updates_every_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let other = dir.path().join("alias.toml");
        std::fs::write(&path, b"original config").unwrap();
        std::fs::hard_link(&path, &other).unwrap();
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"new")).await.unwrap();
        upload.commit().await.unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"new");
        assert_eq!(names_in(dir.path()), ["alias.toml", "config.toml"]);
    }

    #[tokio::test]
    async fn abandoned_in_place_upload_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"original config").unwrap();
        std::fs::hard_link(&path, dir.path().join("alias.toml")).unwrap();
        drop(Upload::begin(path.to_str().unwrap(), None).await.unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"original config");
        let upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.commit().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
    }

    #[tokio::test]
    async fn upload_over_a_file_the_account_cannot_write_is_refused() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root bypasses file permissions");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readonly.txt");
        std::fs::write(&path, b"keep").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let begun = Upload::begin(path.to_str().unwrap(), None).await;
        assert_eq!(begun.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
        assert_eq!(names_in(dir.path()), ["readonly.txt"]);
    }

    #[tokio::test]
    async fn upload_into_a_read_only_directory_writes_a_writable_file_in_place() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root bypasses file permissions");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let path = locked.join("config.toml");
        std::fs::write(&path, b"original config").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = async {
            let mut upload = Upload::begin(path.to_str().unwrap(), None).await?;
            upload.write(&STANDARD.encode(b"new")).await?;
            upload.commit().await
        }
        .await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names_in(&locked), ["config.toml"]);
    }

    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn upload_by_root_keeps_the_owner_of_the_file_it_replaces() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"old").unwrap();
        std::os::unix::fs::chown(&path, Some(4242), Some(4343)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut upload = Upload::begin(path.to_str().unwrap(), None).await.unwrap();
        upload.write(&STANDARD.encode(b"new")).await.unwrap();
        let staged = std::fs::metadata(staging_in(dir.path())).unwrap();
        assert_eq!(
            (staged.uid(), staged.gid(), staged.mode() & 0o7777),
            (4242, 4343, 0o600)
        );
        upload.commit().await.unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (metadata.uid(), metadata.gid(), metadata.mode() & 0o7777),
            (4242, 4343, 0o600)
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn upload_by_an_account_that_cannot_keep_the_owner_writes_in_place() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("shared.txt");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let account = Some(owner(4242, 4242, &[]));
        let mut upload = Upload::begin(path.to_str().unwrap(), account)
            .await
            .unwrap();
        upload.write(&STANDARD.encode(b"new")).await.unwrap();
        upload.commit().await.unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!((metadata.uid(), metadata.mode() & 0o7777), (0, 0o666));
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names_in(dir.path()), ["shared.txt"]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn upload_by_an_account_creates_files_it_owns() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("new.txt");
        let account = Some(owner(4242, 4242, &[]));
        let mut upload = Upload::begin(path.to_str().unwrap(), account)
            .await
            .unwrap();
        upload.write(&STANDARD.encode(b"new")).await.unwrap();
        upload.commit().await.unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!((metadata.uid(), metadata.gid()), (4242, 4242));
        assert_eq!(names_in(dir.path()), ["new.txt"]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn upload_by_an_account_creates_parents_it_owns() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("a/b/new.txt");
        let account = Some(owner(4242, 4343, &[]));
        let upload = Upload::begin(path.to_str().unwrap(), account)
            .await
            .unwrap();
        upload.commit().await.unwrap();
        for created in [dir.path().join("a"), dir.path().join("a/b"), path] {
            let metadata = std::fs::metadata(&created).unwrap();
            assert_eq!(
                (metadata.uid(), metadata.gid()),
                (4242, 4343),
                "{created:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn upload_by_an_account_cannot_create_parents_where_it_cannot_write() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let account = Some(owner(4242, 4242, &[]));
        for path in [dir.path().join("a/new.txt"), link.join("a/new.txt")] {
            let begun = Upload::begin(path.to_str().unwrap(), account.clone()).await;
            assert_eq!(
                begun.err().unwrap().kind(),
                io::ErrorKind::PermissionDenied,
                "{path:?}"
            );
            let written = write_at(path.to_str().unwrap(), 0, "", true, account.clone()).await;
            assert_eq!(
                written.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied,
                "{path:?}"
            );
        }
        assert_eq!(names_in(dir.path()), ["link", "private"]);
        assert_eq!(names_in(&private), Vec::<String>::new());
    }

    #[cfg(target_os = "linux")]
    fn owner(uid: u32, gid: u32, groups: &[libc::gid_t]) -> Owner {
        Owner {
            account: Account { uid, gid },
            groups: std::sync::Arc::from(groups),
        }
    }

    #[cfg(target_os = "linux")]
    fn credentials() -> Vec<String> {
        std::fs::read_to_string("/proc/thread-self/status")
            .unwrap()
            .lines()
            .filter(|line| {
                ["Uid:", "Gid:", "Groups:"]
                    .iter()
                    .any(|key| line.starts_with(key))
            })
            .map(str::to_string)
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn shared_by_group(dir: &Path) -> PathBuf {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shared = dir.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::os::unix::fs::chown(&shared, Some(0), Some(4646)).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
        let secret = shared.join("secret.txt");
        std::fs::write(&secret, b"for the group").unwrap();
        std::os::unix::fs::chown(&secret, Some(0), Some(4646)).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o640)).unwrap();
        shared
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_list_includes_the_primary_group() {
        assert!(group_list("root", 0).unwrap().contains(&0));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn an_account_uses_its_supplementary_groups_for_file_operations() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_by_group(dir.path());
        let member = Some(owner(4242, 4242, &[4242, 4646]));
        let uploaded = shared.join("made/by/upload.txt");
        let mut upload = Upload::begin(uploaded.to_str().unwrap(), member.clone())
            .await
            .unwrap();
        upload.write(&STANDARD.encode(b"up")).await.unwrap();
        upload.commit().await.unwrap();
        let written = shared.join("written.txt");
        write_at(
            written.to_str().unwrap(),
            0,
            &STANDARD.encode(b"w"),
            true,
            member.clone(),
        )
        .await
        .unwrap();
        let secret = shared.join("secret.txt");
        let (data, _) = read_at(secret.to_str().unwrap(), 0, 64, member.clone())
            .await
            .unwrap();
        assert_eq!(data, b"for the group");
        let names: Vec<String> = list(shared.to_str().unwrap(), member.as_ref())
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["made", "secret.txt", "written.txt"]);
        for created in [
            shared.join("made"),
            shared.join("made/by"),
            uploaded,
            written,
        ] {
            assert_eq!(
                std::fs::metadata(&created).unwrap().uid(),
                4242,
                "{created:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    async fn an_account_outside_the_group_is_still_refused() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_by_group(dir.path());
        let outsider = Some(owner(4343, 4343, &[4343]));
        let begun = Upload::begin(
            shared.join("made/upload.txt").to_str().unwrap(),
            outsider.clone(),
        )
        .await;
        assert_eq!(begun.err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        let written = write_at(
            shared.join("written.txt").to_str().unwrap(),
            0,
            "",
            true,
            outsider.clone(),
        )
        .await;
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let read = read_at(
            shared.join("secret.txt").to_str().unwrap(),
            0,
            64,
            outsider.clone(),
        )
        .await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let listed = list(shared.to_str().unwrap(), outsider.as_ref());
        assert_eq!(listed.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(names_in(&shared), ["secret.txt"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    fn a_command_as_an_account_gets_every_group_past_32() {
        use std::os::unix::process::CommandExt;
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let groups: Vec<libc::gid_t> = (5000..5040).collect();
        let member = owner(4242, 5000, &groups);
        // SAFETY: `member.become_in_child` only invokes credential-switching syscalls using
        // pre-allocated data in the forked child before exec.
        let output = unsafe {
            std::process::Command::new("id")
                .arg("-G")
                .pre_exec(move || member.become_in_child())
                .output()
                .unwrap()
        };
        assert!(output.status.success(), "{output:?}");
        let mut seen: Vec<libc::gid_t> = String::from_utf8(output.stdout)
            .unwrap()
            .split_whitespace()
            .map(|gid| gid.parse().unwrap())
            .collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, groups);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    fn an_account_switch_is_undone_after_success_failure_and_panic() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let before = credentials();
        let member = owner(4242, 4242, &[4242, 4646]);
        let inside = as_account(Some(&member), || Ok(credentials())).unwrap();
        assert!(inside[0].ends_with("\t4242"), "{inside:?}");
        assert!(inside[1].ends_with("\t4242"), "{inside:?}");
        assert_eq!(
            inside[2].split_whitespace().collect::<Vec<_>>(),
            ["Groups:", "4242", "4646"]
        );
        assert_eq!(credentials(), before);
        let failed: io::Result<()> = as_account(Some(&member), || Err(io::Error::other("refused")));
        assert!(failed.is_err());
        assert_eq!(credentials(), before);
        let panicked = std::panic::catch_unwind(|| {
            as_account(Some(&member), || -> io::Result<()> {
                panic!("operation panicked")
            })
        });
        assert!(panicked.is_err());
        assert_eq!(credentials(), before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root; scripts/ci-linux.sh runs it with sudo"]
    fn an_account_switch_leaves_other_threads_alone() {
        // SAFETY: `libc::geteuid()` takes no arguments and is always safe to call.
        assert_eq!(unsafe { libc::geteuid() }, 0, "run as root");
        let switched = std::sync::Arc::new(std::sync::Barrier::new(2));
        let observed = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other = std::thread::spawn({
            let (switched, observed) = (switched.clone(), observed.clone());
            move || {
                let before = credentials();
                switched.wait();
                let during = credentials();
                observed.wait();
                (before, during)
            }
        });
        let member = owner(4242, 4242, &[4242, 4646]);
        as_account(Some(&member), || {
            switched.wait();
            observed.wait();
            Ok(())
        })
        .unwrap();
        let (before, during) = other.join().unwrap();
        assert_eq!(during, before);
    }

    #[test]
    fn listing_counts_json_escaping_and_accepts_the_exact_limit() {
        let entries = vec![
            Entry {
                name: "a\n\t\"\\\u{1}雪".into(),
                kind: EntryKind::Other,
                size: u64::MAX,
            },
            Entry {
                name: "b".into(),
                kind: EntryKind::Directory,
                size: 0,
            },
        ];
        let bytes = serde_json::to_vec(&Response::Entries(entries.clone()))
            .unwrap()
            .len();
        let source = || entries.iter().cloned().map(Ok);
        assert_eq!(collect_entries(source(), bytes).unwrap(), entries);
        let error = collect_entries(source(), bytes - 1).unwrap_err();
        assert!(error.to_string().contains("response size limit"));
    }

    #[tokio::test]
    async fn listing_stops_early_and_returns_a_small_wire_error() {
        let mut source = (0..90_000).map(|i| {
            Ok(Entry {
                name: format!("{i:064x}"),
                kind: EntryKind::File,
                size: 0,
            })
        });
        let error = collect_entries(&mut source, MAX_FRAME).unwrap_err();
        assert!(source.next().is_some());
        assert!(error.to_string().contains("listing a smaller directory"));
        let mut bytes = Vec::new();
        kumoba_protocol::send(&mut bytes, &Response::Error(error.to_string()))
            .await
            .unwrap();
        assert!(bytes.len() < 256);
    }

    #[test]
    fn listing_still_limits_the_number_of_short_names() {
        let source = |count| {
            (0..count).map(|i| {
                Ok(Entry {
                    name: format!("{i:05}"),
                    kind: EntryKind::File,
                    size: 0,
                })
            })
        };
        assert_eq!(
            collect_entries(source(100_000), MAX_FRAME).unwrap().len(),
            100_000
        );
        let error = collect_entries(source(100_001), MAX_FRAME).unwrap_err();
        assert!(error.to_string().contains("too many entries"));
    }

    #[test]
    fn list_reports_kinds_sorted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("b")).unwrap();
        std::fs::write(dir.path().join("a.txt"), b"abc").unwrap();
        let entries = list(dir.path().to_str().unwrap(), None).unwrap();
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].kind, EntryKind::File);
        assert_eq!(entries[0].size, 3);
        assert_eq!(entries[1].kind, EntryKind::Directory);
    }

    #[test]
    fn rejects_parent_traversal() {
        assert!(!path_valid("/workspace/../etc/passwd"));
        assert!(list("relative", None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn passwd_cache_invalidates_on_edit_and_atomic_replace() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = dir.path().join("passwd");
        let cache = PasswdCache::new();

        // Missing file returns NotFound cleanly.
        assert_eq!(
            cache.resolve_user(&passwd, "alice").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        std::fs::write(&passwd, "alice:x:1001:1001::/home/alice:/bin/sh\n").unwrap();
        let u1 = cache.resolve_user(&passwd, "alice").unwrap();
        assert_eq!(
            u1.account,
            Account {
                uid: 1001,
                gid: 1001
            }
        );
        assert_eq!(u1.shell, "/bin/sh");
        assert!(cache.resolve_user(&passwd, "bob").is_err());

        // In-place edit (different length & mtime/ctime) invalidates immediately.
        std::fs::write(
            &passwd,
            "alice:x:1001:1002::/home/alice:/bin/bash\nbob:x:1003:1003::/home/bob:/bin/zsh\n",
        )
        .unwrap();
        let u2 = cache.resolve_user(&passwd, "alice").unwrap();
        assert_eq!(
            u2.account,
            Account {
                uid: 1001,
                gid: 1002
            }
        );
        assert_eq!(u2.shell, "/bin/bash");
        let bob = cache.resolve_user(&passwd, "bob").unwrap();
        assert_eq!(
            bob.account,
            Account {
                uid: 1003,
                gid: 1003
            }
        );

        // Atomic rename (same length, new inode) invalidates immediately.
        let staged = dir.path().join("passwd.new");
        std::fs::write(
            &staged,
            "alice:x:2001:2002::/home/alice:/bin/bash\nbob:x:2003:2003::/home/bob:/bin/zsh\n",
        )
        .unwrap();
        std::fs::rename(&staged, &passwd).unwrap();
        let u3 = cache.resolve_user(&passwd, "alice").unwrap();
        assert_eq!(
            u3.account,
            Account {
                uid: 2001,
                gid: 2002
            }
        );

        // Removal returns NotFound instead of stale entry.
        std::fs::remove_file(&passwd).unwrap();
        assert_eq!(
            cache.resolve_user(&passwd, "alice").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn passwd_cache_bounds_memory_and_supports_concurrent_lookups() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let passwd = dir.path().join("passwd");
        let mut content = String::new();
        for i in 0..1200u32 {
            let _ = writeln!(
                content,
                "user{i:04}:x:{}:{}::/home/user{i:04}:/bin/sh",
                2000 + i,
                2000 + i
            );
        }
        std::fs::write(&passwd, &content).unwrap();

        let cache = std::sync::Arc::new(PasswdCache::new());
        for i in 0..1200u32 {
            let name = format!("user{i:04}");
            let user = cache.resolve_user(&passwd, &name).unwrap();
            assert_eq!(user.account.uid, 2000 + i);
        }
        let cached_len = cache
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len();
        assert!(
            cached_len <= MAX_IDENTITY_CACHE_ENTRIES,
            "cache grew to {cached_len}, exceeding cap {MAX_IDENTITY_CACHE_ENTRIES}"
        );

        let mut threads = Vec::new();
        for t in 0..8u32 {
            let cache = std::sync::Arc::clone(&cache);
            let passwd = passwd.clone();
            threads.push(std::thread::spawn(move || {
                for r in 0..200u32 {
                    let idx = (t * 31 + r) % 550;
                    let name = format!("user{idx:04}");
                    let user = cache.resolve_user(&passwd, &name).unwrap();
                    assert_eq!(user.account.uid, 2000 + idx);
                }
            }));
        }
        for handle in threads {
            handle.join().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_cache_hits_invalidates_handles_missing_and_caps_entries() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let group = dir.path().join("group");
        let cache = GroupCache::new();
        let calls = AtomicUsize::new(0);

        // Missing /etc/group caches cleanly and still detects creation later.
        let load = |_: &str, gid: libc::gid_t| {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            Ok(vec![gid, 100 + u32::try_from(n).unwrap()])
        };
        let g1 = cache.resolve_with(&group, "alice", 1000, load).unwrap();
        let g2 = cache.resolve_with(&group, "alice", 1000, load).unwrap();
        assert_eq!(g1, g2);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Primary GID change bypasses stale entry even if /etc/group didn't change.
        let g3 = cache.resolve_with(&group, "alice", 1001, load).unwrap();
        assert_eq!(g3[0], 1001);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Creating /etc/group invalidates the missing-file stamp.
        std::fs::write(&group, "staff:x:50:alice\n").unwrap();
        let g4 = cache.resolve_with(&group, "alice", 1001, load).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        let g5 = cache.resolve_with(&group, "alice", 1001, load).unwrap();
        assert_eq!(g4, g5);
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        // Atomic replacement of /etc/group invalidates immediately.
        let staged = dir.path().join("group.new");
        std::fs::write(&staged, "staff:x:50:alice,bob\n").unwrap();
        std::fs::rename(&staged, &group).unwrap();
        let _ = cache.resolve_with(&group, "alice", 1001, load).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 4);

        // Cap at MAX_IDENTITY_CACHE_ENTRIES.
        for i in 0..1200u32 {
            let name = format!("u{i}");
            let _ = cache.resolve_with(&group, &name, i, |_, gid| Ok(vec![gid]));
        }
        let cached_len = cache
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len();
        assert!(cached_len <= MAX_IDENTITY_CACHE_ENTRIES);
    }
}

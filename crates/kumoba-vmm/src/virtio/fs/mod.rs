//! Confined `virtio-fs` device (`VIRTIO_ID_FS = 26`) with Verus-verified FUSE
//! policy, Linux `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV)`,
//! per-share thread Landlock ABI 3 confinement, and FUSE inode/handle
//! snapshot & verified reopen behind the restore barrier.

pub mod confine;
pub mod fuse;
pub mod policy;

use crate::{
    Result, VmmError,
    virtio::{
        VIRTIO_F_VERSION_1,
        descriptor::append_guest_descriptors,
        device_id,
        mmio::{InterruptTrigger, VirtioDevice},
        queue::DescriptorWalkBudget,
    },
};
use confine::FileIdentity;
use fuse::{
    FATTR_ATIME, FATTR_ATIME_NOW, FATTR_FH, FATTR_MODE, FATTR_MTIME, FATTR_MTIME_NOW, FATTR_SIZE,
    FUSE_ATOMIC_O_TRUNC, FUSE_DO_READDIRPLUS, FUSE_IN_HEADER_LEN, FUSE_MAX_PAGES,
    FUSE_READDIRPLUS_AUTO, FuseAttr, FuseInHeader, dirent_aligned_len, direntplus_aligned_len,
    encode_attr_out, encode_dirent, encode_entry_out, encode_init_out, encode_open_out,
    encode_reply, read_u32, read_u64, split_cstr,
};
use kumoba_protocol::MountIdentity;
use policy::{
    FUSE_ACCESS, FUSE_BATCH_FORGET, FUSE_CREATE, FUSE_DESTROY, FUSE_FALLOCATE, FUSE_FLUSH,
    FUSE_FORGET, FUSE_FSYNC, FUSE_FSYNCDIR, FUSE_GETATTR, FUSE_GETXATTR, FUSE_INIT, FUSE_LISTXATTR,
    FUSE_LOOKUP, FUSE_LSEEK, FUSE_MKDIR, FUSE_OPEN, FUSE_OPENDIR, FUSE_READ, FUSE_READDIR,
    FUSE_READDIRPLUS, FUSE_RELEASE, FUSE_RELEASEDIR, FUSE_RENAME, FUSE_RENAME2, FUSE_RMDIR,
    FUSE_ROOT_ID, FUSE_SETATTR, FUSE_STATFS, FUSE_UNLINK, FUSE_WRITE, InodeRefCount,
    LINUX_O_ACCMODE, LINUX_O_APPEND, LINUX_O_CREAT, LINUX_O_EXCL, LINUX_O_NONBLOCK, LINUX_O_RDWR,
    LINUX_O_TRUNC, LINUX_O_WRONLY, is_safe_relative_path, is_safe_single_component,
    opcode_permitted, open_flags_permitted, sanitize_restore_open_flags,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::CString,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::JoinHandle,
};
use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

const QUEUE_SIZES: &[u16] = &[256, 256];
const TAG_BYTES: usize = 36;
const MAX_WRITE_BYTES: u32 = 128 * 1024;
const MAX_READ_BYTES: usize = 256 * 1024;
const MAX_REQUEST_CHAIN_BYTES: usize = 1024 * 1024;

#[cfg(target_os = "linux")]
fn batch_forget_entries(body: &[u8]) -> Option<&[u8]> {
    let count = usize::try_from(read_u32(body, 0)?).ok()?;
    let end = count.checked_mul(16)?.checked_add(8)?;
    body.get(8..end)
}

/// Serializable snapshot of one FUSE inode entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedInode {
    /// FUSE node ID.
    pub nodeid: u64,
    /// Relative path inside the share root (`""` for root inode `1`).
    pub rel_path: String,
    /// Pinned host identity (`dev`, `ino`, `born`, `nanos`).
    pub identity: FileIdentity,
    /// Active kernel dentry lookup count.
    pub lookups: u64,
    /// Whether this inode is a directory.
    pub is_dir: bool,
}

/// Serializable snapshot of one open FUSE file or directory handle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedHandle {
    /// FUSE file handle ID (`fh`).
    pub fh: u64,
    /// Associated FUSE node ID.
    pub nodeid: u64,
    /// Original Linux open flags (sanitized on restore via Verus-verified
    /// [`sanitize_restore_open_flags`]).
    pub open_flags: u32,
    /// Whether this handle was opened via `FUSE_OPENDIR`.
    pub is_dir: bool,
}

/// Complete serialized state for one `virtio-fs` share.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtioFsSnapshot {
    /// Mount tag (e.g. `"kumoba-0"`).
    pub tag: String,
    /// Whether the share is read-only.
    pub read_only: bool,
    /// Next inode ID allocator counter.
    pub next_nodeid: u64,
    /// Next file handle allocator counter.
    pub next_fh: u64,
    /// Saved FUSE inodes.
    pub inodes: Vec<SavedInode>,
    /// Saved open FUSE file/directory handles.
    pub handles: Vec<SavedHandle>,
}

enum WorkerMsg {
    FuseRequest {
        req: Vec<u8>,
    },
    Snapshot {
        reply: mpsc::Sender<Result<VirtioFsSnapshot>>,
    },
    Restore {
        snap: VirtioFsSnapshot,
        reply: mpsc::Sender<Result<()>>,
    },
    Reset {
        reply: mpsc::Sender<()>,
    },
    Shutdown,
}

#[cfg(target_os = "linux")]
mod server {
    use super::{
        CString, FATTR_ATIME, FATTR_ATIME_NOW, FATTR_FH, FATTR_MODE, FATTR_MTIME, FATTR_MTIME_NOW,
        FATTR_SIZE, FUSE_ACCESS, FUSE_ATOMIC_O_TRUNC, FUSE_BATCH_FORGET, FUSE_CREATE, FUSE_DESTROY,
        FUSE_DO_READDIRPLUS, FUSE_FALLOCATE, FUSE_FLUSH, FUSE_FORGET, FUSE_FSYNC, FUSE_FSYNCDIR,
        FUSE_GETATTR, FUSE_GETXATTR, FUSE_IN_HEADER_LEN, FUSE_INIT, FUSE_LISTXATTR, FUSE_LOOKUP,
        FUSE_LSEEK, FUSE_MAX_PAGES, FUSE_MKDIR, FUSE_OPEN, FUSE_OPENDIR, FUSE_READ, FUSE_READDIR,
        FUSE_READDIRPLUS, FUSE_READDIRPLUS_AUTO, FUSE_RELEASE, FUSE_RELEASEDIR, FUSE_RENAME,
        FUSE_RENAME2, FUSE_RMDIR, FUSE_ROOT_ID, FUSE_SETATTR, FUSE_STATFS, FUSE_UNLINK, FUSE_WRITE,
        FileIdentity, FuseAttr, FuseInHeader, HashMap, InodeRefCount, JoinHandle, LINUX_O_ACCMODE,
        LINUX_O_APPEND, LINUX_O_CREAT, LINUX_O_EXCL, LINUX_O_NONBLOCK, LINUX_O_RDWR, LINUX_O_TRUNC,
        LINUX_O_WRONLY, MAX_READ_BYTES, MAX_WRITE_BYTES, MountIdentity, Path, PathBuf, Result,
        SavedHandle, SavedInode, VirtioFsSnapshot, VmmError, WorkerMsg, batch_forget_entries,
        confine::{
            file_identity, file_identity_from_statx, open_pinned_root, openat2_beneath,
            restrict_thread_landlock_abi3, statx_fd,
        },
        dirent_aligned_len, direntplus_aligned_len, encode_attr_out, encode_dirent,
        encode_entry_out, encode_init_out, encode_open_out, encode_reply, is_safe_relative_path,
        is_safe_single_component, mpsc, opcode_permitted, open_flags_permitted, read_u32, read_u64,
        sanitize_restore_open_flags, split_cstr,
    };
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

    const FUSE_GETATTR_FH: u32 = 1 << 0;

    struct InodeEntry {
        rel_path: String,
        identity: FileIdentity,
        refcount: InodeRefCount,
        is_dir: bool,
    }

    struct HandleEntry {
        fd: OwnedFd,
        nodeid: u64,
        open_flags: u32,
        is_dir: bool,
        dir_entries: Option<Vec<DirEntryInfo>>,
    }

    struct DirEntryInfo {
        ino: u64,
        typ: u32,
        name: Vec<u8>,
    }

    pub struct ShareServer {
        tag: String,
        read_only: bool,
        root_fd: OwnedFd,
        root_identity: FileIdentity,
        inodes: HashMap<u64, InodeEntry>,
        path_to_nodeid: HashMap<String, u64>,
        handles: HashMap<u64, HandleEntry>,
        next_nodeid: u64,
        next_fh: u64,
    }

    fn linux_flags_to_libc(flags: u32, include_create: bool) -> u64 {
        let mut out: i32 = match flags & LINUX_O_ACCMODE {
            LINUX_O_WRONLY => libc::O_WRONLY,
            LINUX_O_RDWR => libc::O_RDWR,
            _ => libc::O_RDONLY,
        };
        if (flags & LINUX_O_APPEND) != 0 {
            out |= libc::O_APPEND;
        }
        if (flags & LINUX_O_NONBLOCK) != 0 {
            out |= libc::O_NONBLOCK;
        }
        if (flags & LINUX_O_TRUNC) != 0 {
            out |= libc::O_TRUNC;
        }
        if include_create {
            if (flags & LINUX_O_CREAT) != 0 {
                out |= libc::O_CREAT;
            }
            if (flags & LINUX_O_EXCL) != 0 {
                out |= libc::O_EXCL;
            }
        }
        out |= libc::O_NOFOLLOW | libc::O_CLOEXEC;
        u64::try_from(out).unwrap_or(0)
    }

    fn io_errno(err: &std::io::Error) -> i32 {
        -err.raw_os_error().unwrap_or(libc::EIO)
    }

    fn join_rel(parent: &str, child: &str) -> String {
        if parent.is_empty() {
            child.to_string()
        } else {
            format!("{parent}/{child}")
        }
    }

    fn dup_fd(fd: RawFd) -> std::io::Result<OwnedFd> {
        // SAFETY: `F_DUPFD_CLOEXEC` on a valid open fd.
        let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `dup` is a freshly duplicated valid fd.
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    type StartShareResult = (
        mpsc::Sender<WorkerMsg>,
        mpsc::Receiver<Option<Vec<u8>>>,
        JoinHandle<()>,
    );

    impl ShareServer {
        pub fn start(
            tag: String,
            source: PathBuf,
            mount_id: MountIdentity,
            read_only: bool,
        ) -> Result<StartShareResult> {
            let (tx, rx) = mpsc::channel::<WorkerMsg>();
            let (reply_tx, reply_rx) = mpsc::channel::<Option<Vec<u8>>>();
            let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
            let thread_name = format!("kumoba-fs-{tag}");
            let handle = std::thread::Builder::new()
                .name(thread_name)
                .spawn(move || {
                    let server = match Self::init_confined(tag, &source, &mount_id, read_only) {
                        Ok(s) => {
                            let _ = init_tx.send(Ok(()));
                            s
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                    server.run_loop(&rx, &reply_tx);
                })
                .map_err(VmmError::Io)?;

            match init_rx.recv() {
                Ok(Ok(())) => Ok((tx, reply_rx, handle)),
                Ok(Err(e)) => {
                    let _ = handle.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = handle.join();
                    Err(VmmError::Hypervisor(
                        "virtio-fs confined worker exited during initialization".into(),
                    ))
                }
            }
        }

        #[cfg(test)]
        pub(super) fn start_unconfined_for_test(
            tag: String,
            source: PathBuf,
            mount_id: MountIdentity,
            read_only: bool,
        ) -> Result<StartShareResult> {
            let (tx, rx) = mpsc::channel::<WorkerMsg>();
            let (reply_tx, reply_rx) = mpsc::channel::<Option<Vec<u8>>>();
            let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
            let thread_name = format!("kumoba-fs-test-{tag}");
            let handle = std::thread::Builder::new()
                .name(thread_name)
                .spawn(move || {
                    let init = || -> Result<Self> {
                        let root_fd = open_pinned_root(&source, &mount_id)?;
                        let root_identity = file_identity(root_fd.as_raw_fd())?;
                        let mut server = Self {
                            tag,
                            read_only,
                            root_fd,
                            root_identity,
                            inodes: HashMap::new(),
                            path_to_nodeid: HashMap::new(),
                            handles: HashMap::new(),
                            next_nodeid: FUSE_ROOT_ID + 1,
                            next_fh: 1,
                        };
                        server.reset_tables();
                        Ok(server)
                    };
                    let server = match init() {
                        Ok(s) => {
                            let _ = init_tx.send(Ok(()));
                            s
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                    server.run_loop(&rx, &reply_tx);
                })
                .map_err(VmmError::Io)?;

            match init_rx.recv() {
                Ok(Ok(())) => Ok((tx, reply_rx, handle)),
                Ok(Err(e)) => {
                    let _ = handle.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = handle.join();
                    Err(VmmError::Hypervisor(
                        "virtio-fs test worker exited during initialization".into(),
                    ))
                }
            }
        }

        fn init_confined(
            tag: String,
            source: &Path,
            mount_id: &MountIdentity,
            read_only: bool,
        ) -> Result<Self> {
            let root_fd = open_pinned_root(source, mount_id)?;
            restrict_thread_landlock_abi3(root_fd.as_raw_fd(), read_only)?;
            let root_identity = file_identity(root_fd.as_raw_fd())?;
            let mut server = Self {
                tag,
                read_only,
                root_fd,
                root_identity,
                inodes: HashMap::new(),
                path_to_nodeid: HashMap::new(),
                handles: HashMap::new(),
                next_nodeid: FUSE_ROOT_ID + 1,
                next_fh: 1,
            };
            server.reset_tables();
            Ok(server)
        }

        fn reset_tables(&mut self) {
            self.handles.clear();
            self.inodes.clear();
            self.path_to_nodeid.clear();
            self.inodes.insert(
                FUSE_ROOT_ID,
                InodeEntry {
                    rel_path: String::new(),
                    identity: self.root_identity,
                    refcount: InodeRefCount::new(FUSE_ROOT_ID),
                    is_dir: true,
                },
            );
            self.path_to_nodeid.insert(String::new(), FUSE_ROOT_ID);
            self.next_nodeid = FUSE_ROOT_ID + 1;
            self.next_fh = 1;
        }

        fn run_loop(
            mut self,
            rx: &mpsc::Receiver<WorkerMsg>,
            fuse_reply: &mpsc::Sender<Option<Vec<u8>>>,
        ) {
            while let Ok(msg) = rx.recv() {
                match msg {
                    WorkerMsg::FuseRequest { req } => {
                        let resp = self.handle_fuse_request(&req);
                        let _ = fuse_reply.send(resp);
                    }
                    WorkerMsg::Snapshot { reply } => {
                        let _ = reply.send(self.capture_snapshot());
                    }
                    WorkerMsg::Restore { snap, reply } => {
                        let _ = reply.send(self.restore_snapshot(&snap));
                    }
                    WorkerMsg::Reset { reply } => {
                        self.reset_tables();
                        let _ = reply.send(());
                    }
                    WorkerMsg::Shutdown => break,
                }
            }
        }

        /// Opens `rel_path` transiently beneath `dir_fd` using `openat2_beneath`
        /// (`O_PATH | O_NOFOLLOW`), rejects symlinks with `ELOOP`, returns its
        /// `statx`, and immediately closes the temporary descriptor so the FUSE
        /// inode table never leaks per-inode file descriptors.
        fn stat_beneath(dir_fd: RawFd, rel_path: &str) -> std::io::Result<libc::statx> {
            let cpath = CString::new(rel_path)
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            let flags = u64::try_from(libc::O_PATH | libc::O_NOFOLLOW).unwrap_or(0);
            let fd = openat2_beneath(dir_fd, &cpath, flags, 0)?;
            // `openat2(O_PATH | O_NOFOLLOW)` opens a final-component symlink
            // itself without following it; explicitly reject symlinks so they
            // never enter the FUSE inode table or bypass confinement.
            let stx = statx_fd(fd.as_raw_fd())?;
            if (u32::from(stx.stx_mode) & libc::S_IFMT) == libc::S_IFLNK {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            Ok(stx)
        }

        fn stat_rel_path(&self, rel_path: &str) -> std::io::Result<libc::statx> {
            if rel_path.is_empty() {
                return statx_fd(self.root_fd.as_raw_fd());
            }
            Self::stat_beneath(self.root_fd.as_raw_fd(), rel_path)
        }

        fn open_dir_fd(&self, rel_path: &str) -> std::io::Result<OwnedFd> {
            if rel_path.is_empty() {
                return dup_fd(self.root_fd.as_raw_fd());
            }
            let cpath = CString::new(rel_path)
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            let flags =
                u64::try_from(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW).unwrap_or(0);
            openat2_beneath(self.root_fd.as_raw_fd(), &cpath, flags, 0)
        }

        fn register_inode(&mut self, rel_path: String, stx: &libc::statx) -> (u64, FuseAttr) {
            let identity = file_identity_from_statx(stx);
            let is_dir = (u32::from(stx.stx_mode) & libc::S_IFMT) == libc::S_IFDIR;
            let attr = FuseAttr::from_statx(stx);

            if let Some(&existing_id) = self.path_to_nodeid.get(&rel_path)
                && let Some(entry) = self.inodes.get_mut(&existing_id)
                && entry.identity == identity
            {
                entry.refcount.inc();
                return (existing_id, attr);
            }

            let nodeid = self.next_nodeid;
            self.next_nodeid = self.next_nodeid.saturating_add(1);
            self.path_to_nodeid.insert(rel_path.clone(), nodeid);
            self.inodes.insert(
                nodeid,
                InodeEntry {
                    rel_path,
                    identity,
                    refcount: InodeRefCount::new(nodeid),
                    is_dir,
                },
            );
            (nodeid, attr)
        }

        fn capture_snapshot(&self) -> Result<VirtioFsSnapshot> {
            let mut inodes = Vec::with_capacity(self.inodes.len());
            for (&nodeid, entry) in &self.inodes {
                // Verify every live inode STILL resolves beneath root_fd to the
                // exact same host identity before snapshotting (if moved/deleted
                // outside the share, fail capture so rollback keeps live fds).
                let stx = self.stat_rel_path(&entry.rel_path).map_err(|e| {
                    VmmError::InvalidConfig(format!(
                        "virtio-fs {} cannot pin {:?} during snapshot: {e}",
                        self.tag, entry.rel_path
                    ))
                })?;
                let current_id = file_identity_from_statx(&stx);
                if current_id != entry.identity {
                    return Err(VmmError::InvalidConfig(format!(
                        "virtio-fs {} file identity changed for {:?} during snapshot",
                        self.tag, entry.rel_path
                    )));
                }
                inodes.push(SavedInode {
                    nodeid,
                    rel_path: entry.rel_path.clone(),
                    identity: entry.identity,
                    lookups: entry.refcount.lookups,
                    is_dir: entry.is_dir,
                });
            }
            inodes.sort_by_key(|i| i.nodeid);

            let mut handles = Vec::with_capacity(self.handles.len());
            for (&fh, entry) in &self.handles {
                handles.push(SavedHandle {
                    fh,
                    nodeid: entry.nodeid,
                    open_flags: entry.open_flags,
                    is_dir: entry.is_dir,
                });
            }
            handles.sort_by_key(|h| h.fh);

            Ok(VirtioFsSnapshot {
                tag: self.tag.clone(),
                read_only: self.read_only,
                next_nodeid: self.next_nodeid,
                next_fh: self.next_fh,
                inodes,
                handles,
            })
        }

        fn reopen_saved_handles(
            &self,
            snap: &VirtioFsSnapshot,
            new_inodes: &HashMap<u64, InodeEntry>,
        ) -> Result<HashMap<u64, HandleEntry>> {
            let mut new_handles = HashMap::with_capacity(snap.handles.len());
            for saved in &snap.handles {
                let inode = new_inodes.get(&saved.nodeid).ok_or_else(|| {
                    VmmError::InvalidConfig(format!(
                        "virtio-fs snapshot handle {} references missing inode {}",
                        saved.fh, saved.nodeid
                    ))
                })?;
                let fd = if saved.is_dir {
                    self.open_dir_fd(&inode.rel_path).map_err(|e| {
                        VmmError::InvalidConfig(format!(
                            "virtio-fs {} cannot reopen dir handle {:?}: {e}",
                            self.tag, inode.rel_path
                        ))
                    })?
                } else {
                    let clean_flags = sanitize_restore_open_flags(saved.open_flags, self.read_only)
                        .ok_or_else(|| {
                            VmmError::InvalidConfig(format!(
                                "virtio-fs {} rejected unsafe saved open flags {:#x}",
                                self.tag, saved.open_flags
                            ))
                        })?;
                    let cpath = CString::new(inode.rel_path.as_str()).map_err(|_| {
                        VmmError::InvalidConfig("saved inode path contains NUL".into())
                    })?;
                    let host_flags = linux_flags_to_libc(clean_flags, false);
                    openat2_beneath(self.root_fd.as_raw_fd(), &cpath, host_flags, 0).map_err(
                        |e| {
                            VmmError::InvalidConfig(format!(
                                "virtio-fs {} cannot reopen file handle {:?}: {e}",
                                self.tag, inode.rel_path
                            ))
                        },
                    )?
                };
                // Re-verify the opened handle matches the pinned inode identity (TOCTOU check).
                let handle_id = file_identity(fd.as_raw_fd())?;
                if handle_id != inode.identity {
                    return Err(VmmError::InvalidConfig(format!(
                        "virtio-fs {} handle identity changed while reopening {:?}",
                        self.tag, inode.rel_path
                    )));
                }
                new_handles.insert(
                    saved.fh,
                    HandleEntry {
                        fd,
                        nodeid: saved.nodeid,
                        open_flags: saved.open_flags,
                        is_dir: saved.is_dir,
                        dir_entries: None,
                    },
                );
            }
            Ok(new_handles)
        }

        fn restore_snapshot(&mut self, snap: &VirtioFsSnapshot) -> Result<()> {
            if snap.tag != self.tag || snap.read_only != self.read_only {
                return Err(VmmError::InvalidConfig(format!(
                    "virtio-fs snapshot mismatch: saved ({:?}, ro={}) != expected ({:?}, ro={})",
                    snap.tag, snap.read_only, self.tag, self.read_only
                )));
            }
            let mut new_inodes = HashMap::with_capacity(snap.inodes.len());
            let mut new_path_map = HashMap::with_capacity(snap.inodes.len());
            for saved in &snap.inodes {
                if !is_safe_relative_path(&saved.rel_path) {
                    return Err(VmmError::InvalidConfig(format!(
                        "virtio-fs snapshot contains unsafe relative path {:?}",
                        saved.rel_path
                    )));
                }
                if saved.nodeid == FUSE_ROOT_ID && !saved.rel_path.is_empty() {
                    return Err(VmmError::InvalidConfig(
                        "virtio-fs snapshot root inode must have empty relative path".into(),
                    ));
                }
                let stx = self.stat_rel_path(&saved.rel_path).map_err(|e| {
                    VmmError::InvalidConfig(format!(
                        "virtio-fs {} cannot reopen saved inode {:?}: {e}",
                        self.tag, saved.rel_path
                    ))
                })?;
                let actual = file_identity_from_statx(&stx);
                if actual != saved.identity {
                    return Err(VmmError::InvalidConfig(format!(
                        "virtio-fs {} saved file identity changed for {:?}",
                        self.tag, saved.rel_path
                    )));
                }
                let is_dir = (u32::from(stx.stx_mode) & libc::S_IFMT) == libc::S_IFDIR;
                if is_dir != saved.is_dir {
                    return Err(VmmError::InvalidConfig(format!(
                        "virtio-fs {} file type changed for {:?}",
                        self.tag, saved.rel_path
                    )));
                }
                new_path_map.insert(saved.rel_path.clone(), saved.nodeid);
                new_inodes.insert(
                    saved.nodeid,
                    InodeEntry {
                        rel_path: saved.rel_path.clone(),
                        identity: saved.identity,
                        refcount: InodeRefCount {
                            nodeid: saved.nodeid,
                            lookups: saved.lookups.max(1),
                        },
                        is_dir,
                    },
                );
            }
            if !new_inodes.contains_key(&FUSE_ROOT_ID) {
                return Err(VmmError::InvalidConfig(
                    "virtio-fs snapshot missing root inode".into(),
                ));
            }

            let new_handles = self.reopen_saved_handles(snap, &new_inodes)?;

            self.inodes = new_inodes;
            self.path_to_nodeid = new_path_map;
            self.handles = new_handles;
            self.next_nodeid = snap.next_nodeid.max(FUSE_ROOT_ID + 1);
            self.next_fh = snap.next_fh.max(1);
            Ok(())
        }

        fn handle_fuse_request(&mut self, req: &[u8]) -> Option<Vec<u8>> {
            let hdr = FuseInHeader::parse(req)?;
            let body = req.get(FUSE_IN_HEADER_LEN..).unwrap_or(&[]);

            // `FUSE_FORGET` and `FUSE_BATCH_FORGET` never produce a reply.
            if hdr.opcode == FUSE_FORGET {
                if let Some(nlookup) = read_u64(body, 0) {
                    self.forget_inode(hdr.nodeid, nlookup);
                }
                return None;
            }
            if hdr.opcode == FUSE_BATCH_FORGET {
                if let Some(entries) = batch_forget_entries(body) {
                    for entry in entries.as_chunks::<16>().0 {
                        let nodeid = u64::from_le_bytes(entry[..8].try_into().unwrap());
                        let nlookup = u64::from_le_bytes(entry[8..].try_into().unwrap());
                        self.forget_inode(nodeid, nlookup);
                    }
                }
                return None;
            }

            // Verus-verified read-only opcode enforcement (immune to guest remount,rw).
            if !opcode_permitted(hdr.opcode, self.read_only) {
                return Some(encode_reply(hdr.unique, -libc::EROFS, &[]));
            }

            let resp = match hdr.opcode {
                FUSE_INIT => Self::op_init(hdr.unique, body),
                FUSE_DESTROY | FUSE_FLUSH => encode_reply(hdr.unique, 0, &[]),
                FUSE_LOOKUP => self.op_lookup(hdr, body),
                FUSE_GETATTR => self.op_getattr(hdr, body),
                FUSE_SETATTR => self.op_setattr(hdr, body),
                FUSE_OPEN => self.op_open(hdr, body),
                FUSE_CREATE => self.op_create(hdr, body),
                FUSE_READ => self.op_read(hdr, body),
                FUSE_WRITE => self.op_write(hdr, body),
                FUSE_FSYNC | FUSE_FSYNCDIR => self.op_fsync(hdr, body),
                FUSE_RELEASE | FUSE_RELEASEDIR => self.op_release(hdr, body),
                FUSE_OPENDIR => self.op_opendir(hdr, body),
                FUSE_READDIR => self.op_readdir(hdr, body, false),
                FUSE_READDIRPLUS => self.op_readdir(hdr, body, true),
                FUSE_MKDIR => self.op_mkdir(hdr, body),
                FUSE_UNLINK => self.op_unlink(hdr, body, false),
                FUSE_RMDIR => self.op_unlink(hdr, body, true),
                FUSE_RENAME => self.op_rename(hdr, body, false),
                FUSE_RENAME2 => self.op_rename(hdr, body, true),
                FUSE_STATFS => self.op_statfs(hdr),
                FUSE_ACCESS => self.op_access(hdr, body),
                FUSE_LSEEK => self.op_lseek(hdr, body),
                FUSE_FALLOCATE => self.op_fallocate(hdr, body),
                FUSE_GETXATTR | FUSE_LISTXATTR => encode_reply(hdr.unique, -libc::ENODATA, &[]),
                _ => encode_reply(hdr.unique, -libc::ENOSYS, &[]),
            };
            Some(resp)
        }

        fn forget_inode(&mut self, nodeid: u64, nlookup: u64) {
            let should_remove = self
                .inodes
                .get_mut(&nodeid)
                .is_some_and(|e| e.refcount.forget(nlookup));
            if should_remove
                && let Some(removed) = self.inodes.remove(&nodeid)
                && self.path_to_nodeid.get(&removed.rel_path) == Some(&nodeid)
            {
                self.path_to_nodeid.remove(&removed.rel_path);
            }
        }

        fn op_init(unique: u64, body: &[u8]) -> Vec<u8> {
            let in_flags = read_u32(body, 12).unwrap_or(0);
            let max_readahead = read_u32(body, 8).unwrap_or(128 * 1024).min(128 * 1024);
            let supported =
                FUSE_DO_READDIRPLUS | FUSE_READDIRPLUS_AUTO | FUSE_MAX_PAGES | FUSE_ATOMIC_O_TRUNC;
            let out_flags = in_flags & supported;
            let init_out = encode_init_out(out_flags, max_readahead, MAX_WRITE_BYTES);
            encode_reply(unique, 0, &init_out)
        }

        fn op_lookup(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some((name_bytes, _)) = split_cstr(body) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !is_safe_single_component(name_bytes) {
                return encode_reply(hdr.unique, -libc::EACCES, &[]);
            }
            let Ok(name) = std::str::from_utf8(name_bytes) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(parent_rel) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let child_rel = join_rel(&parent_rel, name);
            let stx = match self.stat_rel_path(&child_rel) {
                Ok(s) => s,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let (nodeid, attr) = self.register_inode(child_rel, &stx);
            let mut out = Vec::with_capacity(128);
            encode_entry_out(nodeid, 0, &attr, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_getattr(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some(entry) = self.inodes.get(&hdr.nodeid) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let getattr_flags = read_u32(body, 0).unwrap_or(0);
            let stx = if (getattr_flags & FUSE_GETATTR_FH) != 0
                && let Some(fh) = read_u64(body, 8)
                && let Some(handle) = self.handles.get(&fh)
            {
                statx_fd(handle.fd.as_raw_fd())
            } else {
                match self.stat_rel_path(&entry.rel_path) {
                    Ok(s) => Ok(s),
                    Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                        if let Some(handle) = self.handles.values().find(|h| h.nodeid == hdr.nodeid)
                        {
                            statx_fd(handle.fd.as_raw_fd())
                        } else {
                            Err(e)
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            let stx = match stx {
                Ok(s) => s,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let attr = FuseAttr::from_statx(&stx);
            let mut out = Vec::with_capacity(104);
            encode_attr_out(&attr, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn open_setattr_fd(
            &self,
            inode: &InodeEntry,
            valid: u32,
            fh: u64,
        ) -> std::result::Result<(RawFd, Option<OwnedFd>), i32> {
            if (valid & FATTR_FH) != 0
                && let Some(h) = self.handles.get(&fh)
            {
                return Ok((h.fd.as_raw_fd(), None));
            }
            if inode.rel_path.is_empty() {
                return Ok((self.root_fd.as_raw_fd(), None));
            }
            let Ok(cpath) = CString::new(inode.rel_path.as_str()) else {
                return Err(-libc::EINVAL);
            };
            let want_write = (valid & FATTR_SIZE) != 0;
            let flags = if inode.is_dir {
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW
            } else if want_write {
                libc::O_RDWR | libc::O_NOFOLLOW
            } else {
                libc::O_RDONLY | libc::O_NOFOLLOW
            };
            match openat2_beneath(
                self.root_fd.as_raw_fd(),
                &cpath,
                u64::try_from(flags).unwrap_or(0),
                0,
            ) {
                Ok(fd) => {
                    let raw = fd.as_raw_fd();
                    Ok((raw, Some(fd)))
                }
                Err(e) => Err(io_errno(&e)),
            }
        }

        fn op_setattr(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some(valid) = read_u32(body, 0) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let fh = read_u64(body, 8).unwrap_or(0);
            let size = read_u64(body, 16).unwrap_or(0);
            let atime = read_u64(body, 32).unwrap_or(0);
            let mtime = read_u64(body, 40).unwrap_or(0);
            let atimensec = read_u32(body, 56).unwrap_or(0);
            let mtimensec = read_u32(body, 60).unwrap_or(0);
            let mode = read_u32(body, 68).unwrap_or(0);

            let Some(inode) = self.inodes.get(&hdr.nodeid) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };

            let (op_fd, temp_fd) = match self.open_setattr_fd(inode, valid, fh) {
                Ok(v) => v,
                Err(errno) => return encode_reply(hdr.unique, errno, &[]),
            };

            if (valid & FATTR_SIZE) != 0 {
                let Ok(len) = libc::off_t::try_from(size) else {
                    return encode_reply(hdr.unique, -libc::EINVAL, &[]);
                };
                // SAFETY: Valid writable fd for `ftruncate`.
                if unsafe { libc::ftruncate(op_fd, len) } < 0 {
                    return encode_reply(
                        hdr.unique,
                        io_errno(&std::io::Error::last_os_error()),
                        &[],
                    );
                }
            }
            if (valid & FATTR_MODE) != 0 {
                let perms = (mode & 0o7777) as libc::mode_t;
                // SAFETY: Valid fd for `fchmod`.
                if unsafe { libc::fchmod(op_fd, perms) } < 0 {
                    return encode_reply(
                        hdr.unique,
                        io_errno(&std::io::Error::last_os_error()),
                        &[],
                    );
                }
            }
            if (valid & (FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW)) != 0 {
                let mut times = [
                    libc::timespec {
                        tv_sec: 0,
                        tv_nsec: libc::UTIME_OMIT,
                    },
                    libc::timespec {
                        tv_sec: 0,
                        tv_nsec: libc::UTIME_OMIT,
                    },
                ];
                if (valid & FATTR_ATIME_NOW) != 0 {
                    times[0].tv_nsec = libc::UTIME_NOW;
                } else if (valid & FATTR_ATIME) != 0 {
                    times[0].tv_sec = i64::try_from(atime).unwrap_or(0);
                    times[0].tv_nsec = i64::from(atimensec);
                }
                if (valid & FATTR_MTIME_NOW) != 0 {
                    times[1].tv_nsec = libc::UTIME_NOW;
                } else if (valid & FATTR_MTIME) != 0 {
                    times[1].tv_sec = i64::try_from(mtime).unwrap_or(0);
                    times[1].tv_nsec = i64::from(mtimensec);
                }
                // SAFETY: Valid fd and 2-element `timespec` array for `futimens`.
                if unsafe { libc::futimens(op_fd, times.as_ptr()) } < 0 {
                    return encode_reply(
                        hdr.unique,
                        io_errno(&std::io::Error::last_os_error()),
                        &[],
                    );
                }
            }
            let stx = match statx_fd(op_fd) {
                Ok(s) => s,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            drop(temp_fd);
            let attr = FuseAttr::from_statx(&stx);
            let mut out = Vec::with_capacity(104);
            encode_attr_out(&attr, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_open(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some(flags) = read_u32(body, 0) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !open_flags_permitted(flags, self.read_only) {
                return encode_reply(hdr.unique, -libc::EROFS, &[]);
            }
            let Some(rel_path) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let Ok(cpath) = CString::new(rel_path.as_str()) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let host_flags = linux_flags_to_libc(flags, false);
            let fd = match openat2_beneath(self.root_fd.as_raw_fd(), &cpath, host_flags, 0) {
                Ok(fd) => fd,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let fh = self.next_fh;
            self.next_fh = self.next_fh.saturating_add(1);
            self.handles.insert(
                fh,
                HandleEntry {
                    fd,
                    nodeid: hdr.nodeid,
                    open_flags: flags,
                    is_dir: false,
                    dir_entries: None,
                },
            );
            let mut out = Vec::with_capacity(16);
            encode_open_out(fh, 0, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_create(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let (Some(flags), Some(mode)) = (read_u32(body, 0), read_u32(body, 4)) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some((name_bytes, _)) = body.get(16..).and_then(split_cstr) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !is_safe_single_component(name_bytes) {
                return encode_reply(hdr.unique, -libc::EACCES, &[]);
            }
            let Ok(name) = std::str::from_utf8(name_bytes) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(parent_rel) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let child_rel = join_rel(&parent_rel, name);
            let Ok(cpath) = CString::new(child_rel.as_str()) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let host_flags = linux_flags_to_libc(flags | LINUX_O_CREAT, true);
            let fd = match openat2_beneath(
                self.root_fd.as_raw_fd(),
                &cpath,
                host_flags,
                u64::from(mode & 0o7777),
            ) {
                Ok(fd) => fd,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let stx = match statx_fd(fd.as_raw_fd()) {
                Ok(s) => s,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let (nodeid, attr) = self.register_inode(child_rel, &stx);
            let fh = self.next_fh;
            self.next_fh = self.next_fh.saturating_add(1);
            self.handles.insert(
                fh,
                HandleEntry {
                    fd,
                    nodeid,
                    open_flags: flags,
                    is_dir: false,
                    dir_entries: None,
                },
            );
            let mut out = Vec::with_capacity(144);
            encode_entry_out(nodeid, 0, &attr, &mut out);
            encode_open_out(fh, 0, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_read(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let (Some(fh), Some(offset), Some(size)) =
                (read_u64(body, 0), read_u64(body, 8), read_u32(body, 16))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(handle) = self.handles.get(&fh) else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let len = usize::try_from(size).unwrap_or(0).min(MAX_READ_BYTES);
            let Ok(off_t) = libc::off_t::try_from(offset) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let mut buf = vec![0u8; len];
            // SAFETY: Valid readable fd and buffer `buf[..len]`.
            let n = unsafe {
                libc::pread(
                    handle.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    len,
                    off_t,
                )
            };
            if n < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let count = usize::try_from(n).unwrap_or(0);
            buf.truncate(count);
            encode_reply(hdr.unique, 0, &buf)
        }

        fn op_write(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let (Some(fh), Some(offset), Some(size)) =
                (read_u64(body, 0), read_u64(body, 8), read_u32(body, 16))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let data = body.get(40..).unwrap_or(&[]);
            let want = usize::try_from(size).unwrap_or(0).min(data.len());
            let Some(handle) = self.handles.get(&fh) else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let Ok(off_t) = libc::off_t::try_from(offset) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            // SAFETY: Valid writable fd and slice `data[..want]`.
            let n = unsafe {
                libc::pwrite(
                    handle.fd.as_raw_fd(),
                    data.as_ptr().cast::<libc::c_void>(),
                    want,
                    off_t,
                )
            };
            if n < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let written = u32::try_from(n).unwrap_or(0);
            let mut out = [0u8; 8];
            out[0..4].copy_from_slice(&written.to_le_bytes());
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_fsync(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some(fh) = read_u64(body, 0) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(handle) = self.handles.get(&fh) else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let flags = read_u32(body, 8).unwrap_or(0);
            // SAFETY: Valid open fd.
            let rc = unsafe {
                if (flags & 1) != 0 {
                    libc::fdatasync(handle.fd.as_raw_fd())
                } else {
                    libc::fsync(handle.fd.as_raw_fd())
                }
            };
            if rc < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            encode_reply(hdr.unique, 0, &[])
        }

        fn op_release(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            if let Some(fh) = read_u64(body, 0) {
                self.handles.remove(&fh);
            }
            encode_reply(hdr.unique, 0, &[])
        }

        fn op_opendir(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let flags = read_u32(body, 0).unwrap_or(0);
            let Some(rel_path) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let fd = match self.open_dir_fd(&rel_path) {
                Ok(fd) => fd,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let fh = self.next_fh;
            self.next_fh = self.next_fh.saturating_add(1);
            self.handles.insert(
                fh,
                HandleEntry {
                    fd,
                    nodeid: hdr.nodeid,
                    open_flags: flags,
                    is_dir: true,
                    dir_entries: None,
                },
            );
            let mut out = Vec::with_capacity(16);
            encode_open_out(fh, 0, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn read_dir_entries(fd: RawFd) -> std::io::Result<Vec<DirEntryInfo>> {
            let dup = dup_fd(fd)?;
            // SAFETY: Rewind duped directory fd and transfer ownership to `fdopendir`.
            unsafe {
                let _ = libc::lseek(dup.as_raw_fd(), 0, libc::SEEK_SET);
            }
            let raw = dup.into_raw_fd();
            // SAFETY: `raw` is an owned directory fd; `fdopendir` takes ownership on success.
            let dir = unsafe { libc::fdopendir(raw) };
            if dir.is_null() {
                // SAFETY: `fdopendir` failed so we still own `raw`.
                unsafe {
                    libc::close(raw);
                }
                return Err(std::io::Error::last_os_error());
            }
            let mut entries = Vec::new();
            loop {
                // SAFETY: `dir` is a valid `DIR*` stream opened by `fdopendir`.
                let ent = unsafe { libc::readdir(dir) };
                if ent.is_null() {
                    break;
                }
                // SAFETY: `ent` is valid until next `readdir`/`closedir`.
                let (ino, typ, name) = unsafe {
                    let cstr = std::ffi::CStr::from_ptr((*ent).d_name.as_ptr());
                    (
                        (*ent).d_ino,
                        u32::from((*ent).d_type),
                        cstr.to_bytes().to_vec(),
                    )
                };
                entries.push(DirEntryInfo { ino, typ, name });
            }
            // SAFETY: Closes `dir` and its underlying `raw` fd.
            unsafe {
                libc::closedir(dir);
            }
            Ok(entries)
        }

        fn op_readdir(&mut self, hdr: FuseInHeader, body: &[u8], plus: bool) -> Vec<u8> {
            let (Some(fh), Some(offset), Some(size)) =
                (read_u64(body, 0), read_u64(body, 8), read_u32(body, 16))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let max_bytes = usize::try_from(size).unwrap_or(0).min(MAX_READ_BYTES);
            let Some((dir_fd, parent_rel, cached_entries)) =
                self.handles.get_mut(&fh).and_then(|h| {
                    self.inodes.get(&h.nodeid).map(|i| {
                        let cached = if offset == 0 {
                            None
                        } else {
                            h.dir_entries.take()
                        };
                        (h.fd.as_raw_fd(), i.rel_path.clone(), cached)
                    })
                })
            else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let entries = match cached_entries {
                Some(e) => e,
                None => match Self::read_dir_entries(dir_fd) {
                    Ok(e) => e,
                    Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
                },
            };
            let start = usize::try_from(offset).unwrap_or(entries.len());
            let mut out = Vec::with_capacity(max_bytes.min(16 * 1024));
            for (idx, item) in entries.iter().enumerate().skip(start) {
                let next_off = u64::try_from(idx + 1).unwrap_or(u64::MAX);
                if plus {
                    let needed = direntplus_aligned_len(item.name.len());
                    if out.len() + needed > max_bytes {
                        break;
                    }
                    if item.name == b"." || item.name == b".." {
                        let attr = FuseAttr {
                            ino: item.ino,
                            mode: libc::S_IFDIR | 0o755,
                            ..FuseAttr::default()
                        };
                        encode_entry_out(0, 0, &attr, &mut out);
                        encode_dirent(item.ino, next_off, item.typ, &item.name, &mut out);
                    } else if is_safe_single_component(&item.name)
                        && let Ok(name_str) = std::str::from_utf8(&item.name)
                    {
                        if let Ok(stx) = Self::stat_beneath(dir_fd, name_str) {
                            let child_rel = join_rel(&parent_rel, name_str);
                            let (nodeid, attr) = self.register_inode(child_rel, &stx);
                            encode_entry_out(nodeid, 0, &attr, &mut out);
                            encode_dirent(item.ino, next_off, item.typ, &item.name, &mut out);
                        } else {
                            // E.g. symlink inside share: emit dirent with nodeid=0 so
                            // guest lookup enforces confinement rather than breaking ls.
                            let attr = FuseAttr {
                                ino: item.ino,
                                ..FuseAttr::default()
                            };
                            encode_entry_out(0, 0, &attr, &mut out);
                            encode_dirent(item.ino, next_off, item.typ, &item.name, &mut out);
                        }
                    }
                } else {
                    let needed = dirent_aligned_len(item.name.len());
                    if out.len() + needed > max_bytes {
                        break;
                    }
                    encode_dirent(item.ino, next_off, item.typ, &item.name, &mut out);
                }
            }
            if let Some(h) = self.handles.get_mut(&fh) {
                h.dir_entries = Some(entries);
            }
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_mkdir(&mut self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let Some(mode) = read_u32(body, 0) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some((name_bytes, _)) = body.get(8..).and_then(split_cstr) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !is_safe_single_component(name_bytes) {
                return encode_reply(hdr.unique, -libc::EACCES, &[]);
            }
            let (Ok(name), Ok(cname)) = (std::str::from_utf8(name_bytes), CString::new(name_bytes))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(parent_rel) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let parent_fd = match self.open_dir_fd(&parent_rel) {
                Ok(fd) => fd,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            // SAFETY: Valid parent directory fd and single-component name.
            if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), cname.as_ptr(), mode & 0o7777) } < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let stx = match Self::stat_beneath(parent_fd.as_raw_fd(), name) {
                Ok(s) => s,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let child_rel = join_rel(&parent_rel, name);
            let (nodeid, attr) = self.register_inode(child_rel, &stx);
            let mut out = Vec::with_capacity(128);
            encode_entry_out(nodeid, 0, &attr, &mut out);
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_unlink(&mut self, hdr: FuseInHeader, body: &[u8], is_dir: bool) -> Vec<u8> {
            let Some((name_bytes, _)) = split_cstr(body) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !is_safe_single_component(name_bytes) {
                return encode_reply(hdr.unique, -libc::EACCES, &[]);
            }
            let (Ok(name), Ok(cname)) = (std::str::from_utf8(name_bytes), CString::new(name_bytes))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(parent_rel) = self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let parent_fd = match self.open_dir_fd(&parent_rel) {
                Ok(fd) => fd,
                Err(e) => return encode_reply(hdr.unique, io_errno(&e), &[]),
            };
            let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
            // SAFETY: Valid parent dir fd and single-component name.
            if unsafe { libc::unlinkat(parent_fd.as_raw_fd(), cname.as_ptr(), flags) } < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let child_rel = join_rel(&parent_rel, name);
            self.path_to_nodeid.remove(&child_rel);
            encode_reply(hdr.unique, 0, &[])
        }

        fn op_rename(&mut self, hdr: FuseInHeader, body: &[u8], has_flags: bool) -> Vec<u8> {
            let Some(newdir) = read_u64(body, 0) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let (flags, names_off) = if has_flags {
                (read_u32(body, 8).unwrap_or(0), 16)
            } else {
                (0, 8)
            };
            let Some(names) = body.get(names_off..) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some((old_bytes, rest)) = split_cstr(names) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some((new_bytes, _)) = split_cstr(rest) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            if !is_safe_single_component(old_bytes) || !is_safe_single_component(new_bytes) {
                return encode_reply(hdr.unique, -libc::EACCES, &[]);
            }
            let (Ok(old_name), Ok(new_name), Ok(c_old), Ok(c_new)) = (
                std::str::from_utf8(old_bytes),
                std::str::from_utf8(new_bytes),
                CString::new(old_bytes),
                CString::new(new_bytes),
            ) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let (Some(old_parent_rel), Some(new_parent_rel)) = (
                self.inodes.get(&hdr.nodeid).map(|e| e.rel_path.clone()),
                self.inodes.get(&newdir).map(|e| e.rel_path.clone()),
            ) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            let (Ok(old_pfd), Ok(new_pfd)) = (
                self.open_dir_fd(&old_parent_rel),
                self.open_dir_fd(&new_parent_rel),
            ) else {
                return encode_reply(hdr.unique, -libc::ENOENT, &[]);
            };
            // SAFETY: Valid parent directory fds and validated single-component names.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    old_pfd.as_raw_fd(),
                    c_old.as_ptr(),
                    new_pfd.as_raw_fd(),
                    c_new.as_ptr(),
                    flags,
                )
            };
            if rc < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            // Update tracked relative paths so snapshots remain accurate after rename.
            let old_rel = join_rel(&old_parent_rel, old_name);
            let new_rel = join_rel(&new_parent_rel, new_name);
            if let Some(&nid) = self.path_to_nodeid.get(&old_rel)
                && let Some(entry) = self.inodes.get_mut(&nid)
                && !entry.is_dir
            {
                // Non-directory entries cannot have descendant paths in `self.inodes`.
                entry.rel_path.clone_from(&new_rel);
                self.path_to_nodeid.remove(&old_rel);
                self.path_to_nodeid.insert(new_rel, nid);
            } else {
                let old_prefix = format!("{old_rel}/");
                let mut updated = Vec::new();
                for (&nid, entry) in &mut self.inodes {
                    if entry.rel_path == old_rel {
                        updated.push((entry.rel_path.clone(), new_rel.clone(), nid));
                        entry.rel_path.clone_from(&new_rel);
                    } else if let Some(suffix) = entry.rel_path.strip_prefix(&old_prefix) {
                        let next = format!("{new_rel}/{suffix}");
                        updated.push((entry.rel_path.clone(), next.clone(), nid));
                        entry.rel_path = next;
                    }
                }
                for (old_p, new_p, nid) in updated {
                    self.path_to_nodeid.remove(&old_p);
                    self.path_to_nodeid.insert(new_p, nid);
                }
            }
            encode_reply(hdr.unique, 0, &[])
        }

        fn op_statfs(&self, hdr: FuseInHeader) -> Vec<u8> {
            // SAFETY: Zero-initialized `statvfs` filled by `fstatvfs`.
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: `self.root_fd` is a valid open directory fd and `st` is valid writable storage.
            if unsafe { libc::fstatvfs(self.root_fd.as_raw_fd(), &raw mut st) } < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let mut out = Vec::with_capacity(80);
            out.extend_from_slice(&st.f_blocks.to_le_bytes());
            out.extend_from_slice(&st.f_bfree.to_le_bytes());
            out.extend_from_slice(&st.f_bavail.to_le_bytes());
            out.extend_from_slice(&st.f_files.to_le_bytes());
            out.extend_from_slice(&st.f_ffree.to_le_bytes());
            out.extend_from_slice(&u32::try_from(st.f_bsize).unwrap_or(4096).to_le_bytes());
            out.extend_from_slice(&u32::try_from(st.f_namemax).unwrap_or(255).to_le_bytes());
            out.extend_from_slice(&u32::try_from(st.f_frsize).unwrap_or(4096).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // padding
            out.extend_from_slice(&[0u8; 24]); // spare[6]
            encode_reply(hdr.unique, 0, &out)
        }

        fn op_access(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let mask = read_u32(body, 0).unwrap_or(0);
            if self.read_only && (mask & u32::try_from(libc::W_OK).unwrap_or(2)) != 0 {
                return encode_reply(hdr.unique, -libc::EROFS, &[]);
            }
            encode_reply(hdr.unique, 0, &[])
        }

        fn op_lseek(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let (Some(fh), Some(offset), Some(whence)) =
                (read_u64(body, 0), read_u64(body, 8), read_u32(body, 16))
            else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(handle) = self.handles.get(&fh) else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let Ok(off_t) = libc::off_t::try_from(offset) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Ok(whence_i32) = libc::c_int::try_from(whence) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            // SAFETY: Valid open fd.
            let pos = unsafe { libc::lseek(handle.fd.as_raw_fd(), off_t, whence_i32) };
            if pos < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            let pos_u64 = u64::try_from(pos).unwrap_or(0);
            encode_reply(hdr.unique, 0, &pos_u64.to_le_bytes())
        }

        fn op_fallocate(&self, hdr: FuseInHeader, body: &[u8]) -> Vec<u8> {
            let (Some(fh), Some(offset), Some(length), Some(mode)) = (
                read_u64(body, 0),
                read_u64(body, 8),
                read_u64(body, 16),
                read_u32(body, 24),
            ) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            let Some(handle) = self.handles.get(&fh) else {
                return encode_reply(hdr.unique, -libc::EBADF, &[]);
            };
            let (Ok(off_t), Ok(len_t), Ok(mode_i32)) = (
                libc::off_t::try_from(offset),
                libc::off_t::try_from(length),
                libc::c_int::try_from(mode),
            ) else {
                return encode_reply(hdr.unique, -libc::EINVAL, &[]);
            };
            // SAFETY: Valid writable fd.
            if unsafe { libc::fallocate(handle.fd.as_raw_fd(), mode_i32, off_t, len_t) } < 0 {
                return encode_reply(hdr.unique, io_errno(&std::io::Error::last_os_error()), &[]);
            }
            encode_reply(hdr.unique, 0, &[])
        }
    }
}

struct ActiveFs {
    mem: Arc<GuestMemoryMmap>,
    queues: Vec<Queue>,
    interrupt: Arc<InterruptTrigger>,
}

/// Confined Virtio-FS device backed by a dedicated per-share Landlocked thread.
pub struct VirtioFs {
    tag: String,
    tx: mpsc::Sender<WorkerMsg>,
    fuse_reply: mpsc::Receiver<Option<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
    paused: bool,
    active: Option<ActiveFs>,
}

impl Drop for VirtioFs {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerMsg::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl VirtioFs {
    /// Opens, pins, and Landlock-confines a host folder share on its own
    /// dedicated worker thread.
    ///
    /// # Errors
    /// Returns [`VmmError::InvalidConfig`] if `tag` is invalid or the pinned
    /// mount identity does not match, [`VmmError::Io`] if thread creation or
    /// host directory opening fails, or [`VmmError::Hypervisor`] if Landlock
    /// confinement fails.
    #[cfg(target_os = "linux")]
    pub fn open_confined(
        tag: String,
        source: PathBuf,
        mount_id: MountIdentity,
        read_only: bool,
    ) -> Result<Self> {
        if tag.is_empty() || tag.len() > TAG_BYTES {
            return Err(VmmError::InvalidConfig(format!(
                "invalid virtio-fs tag {tag:?} (must be 1..={TAG_BYTES} bytes)"
            )));
        }
        let (tx, fuse_reply, worker) =
            server::ShareServer::start(tag.clone(), source, mount_id, read_only)?;
        Ok(Self {
            tag,
            tx,
            fuse_reply,
            worker: Some(worker),
            paused: false,
            active: None,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn open_for_test(
        tag: String,
        source: PathBuf,
        mount_id: MountIdentity,
        read_only: bool,
    ) -> Result<Self> {
        match Self::open_confined(tag.clone(), source.clone(), mount_id.clone(), read_only) {
            Ok(fs) => Ok(fs),
            Err(VmmError::Hypervisor(msg)) if msg.contains("landlock") => {
                let (tx, fuse_reply, worker) = server::ShareServer::start_unconfined_for_test(
                    tag.clone(),
                    source,
                    mount_id,
                    read_only,
                )?;
                Ok(Self {
                    tag,
                    tx,
                    fuse_reply,
                    worker: Some(worker),
                    paused: false,
                    active: None,
                })
            }
            Err(e) => Err(e),
        }
    }

    fn dispatch_fuse(&self, req: Vec<u8>) -> Option<Vec<u8>> {
        if self.tx.send(WorkerMsg::FuseRequest { req }).is_err() {
            return None;
        }
        self.fuse_reply.recv().ok().flatten()
    }
}

impl VirtioDevice for VirtioFs {
    fn device_id(&self) -> u32 {
        device_id::FS
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; TAG_BYTES + 4];
        let tag_bytes = self.tag.as_bytes();
        let copy_len = tag_bytes.len().min(TAG_BYTES);
        cfg[..copy_len].copy_from_slice(&tag_bytes[..copy_len]);
        cfg[TAG_BYTES..TAG_BYTES + 4].copy_from_slice(&1u32.to_le_bytes()); // num_request_queues = 1
        let start = usize::try_from(offset).unwrap_or(cfg.len());
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = start
                .checked_add(i)
                .and_then(|p| cfg.get(p).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(
        &mut self,
        mem: Arc<GuestMemoryMmap>,
        queues: Vec<Queue>,
        interrupt: Arc<InterruptTrigger>,
        _acked_features: u64,
    ) -> Result<()> {
        if queues.len() < 2 {
            return Err(VmmError::InvalidConfig(
                "virtio-fs requires 2 queues (hiprio, request)".into(),
            ));
        }
        self.active = Some(ActiveFs {
            mem,
            queues,
            interrupt,
        });
        Ok(())
    }

    fn process_queue(&mut self, queue_index: usize) -> Result<()> {
        type ChainDescs = (u16, Vec<(GuestAddress, u32, bool)>);

        if self.paused {
            return Ok(());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        let Some(queue) = active.queues.get_mut(queue_index) else {
            return Ok(());
        };
        let mem = Arc::clone(&active.mem);
        let queue_size = queue.size();
        let mut used_any = false;

        let mut chains: Vec<ChainDescs> = Vec::new();
        while let Some(chain) = queue.pop_descriptor_chain(mem.as_ref()) {
            let head = chain.head_index();
            let mut budget = DescriptorWalkBudget::new(queue_size);
            let mut descs = Vec::new();
            for desc in chain {
                if !budget.step(head) {
                    break;
                }
                descs.push((desc.addr(), desc.len(), desc.is_write_only()));
            }
            chains.push((head, descs));
        }

        let interrupt = Arc::clone(&active.interrupt);
        for (head, descs) in chains {
            let mut req = Vec::new();
            let valid =
                append_guest_descriptors(mem.as_ref(), &mut req, &descs, MAX_REQUEST_CHAIN_BYTES);
            let mut written: u32 = 0;
            if let Some(resp) = valid.then(|| self.dispatch_fuse(req)).flatten() {
                let mut rem = resp.as_slice();
                for &(addr, len, write_only) in &descs {
                    if !write_only || rem.is_empty() {
                        continue;
                    }
                    let n = usize::try_from(len).unwrap_or(0).min(rem.len());
                    if mem.write_slice(&rem[..n], addr).is_ok() {
                        rem = &rem[n..];
                        written = written.saturating_add(u32::try_from(n).unwrap_or(0));
                    }
                }
            }
            if let Some(a) = self.active.as_mut()
                && let Some(q) = a.queues.get_mut(queue_index)
            {
                let _ = q.add_used(mem.as_ref(), head, written);
                used_any = true;
            }
        }

        if used_any {
            interrupt.signal_used_queue()?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.active = None;
        self.paused = false;
        let (tx, rx) = mpsc::channel();
        if self.tx.send(WorkerMsg::Reset { reply: tx }).is_ok() {
            let _ = rx.recv();
        }
    }

    fn pause(&mut self) -> Result<()> {
        self.paused = true;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.paused = false;
        Ok(())
    }

    fn queue_indices(&self) -> Vec<(u16, u16)> {
        self.active
            .as_ref()
            .map(|a| {
                a.queues
                    .iter()
                    .map(|q| (q.next_avail(), q.next_used()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn snapshot_device_state(&self) -> Result<serde_json::Value> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerMsg::Snapshot { reply: reply_tx })
            .map_err(|_| VmmError::Hypervisor("virtio-fs worker channel closed".into()))?;
        let snap = reply_rx
            .recv()
            .map_err(|_| VmmError::Hypervisor("virtio-fs snapshot reply dropped".into()))??;
        serde_json::to_value(&snap)
            .map_err(|e| VmmError::InvalidConfig(format!("serialize virtio-fs snapshot: {e}")))
    }

    fn validate_and_stage_restore(&mut self, state: &serde_json::Value) -> Result<()> {
        let snap: VirtioFsSnapshot = serde_json::from_value(state.clone())
            .map_err(|e| VmmError::InvalidConfig(format!("parse virtio-fs snapshot: {e}")))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerMsg::Restore {
                snap,
                reply: reply_tx,
            })
            .map_err(|_| VmmError::Hypervisor("virtio-fs worker channel closed".into()))?;
        reply_rx
            .recv()
            .map_err(|_| VmmError::Hypervisor("virtio-fs restore reply dropped".into()))?
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::virtio::fs::confine::file_identity;
    use std::os::fd::AsRawFd;

    fn make_req(opcode: u32, unique: u64, nodeid: u64, body: &[u8]) -> Vec<u8> {
        let len = u32::try_from(FUSE_IN_HEADER_LEN + body.len()).unwrap();
        let mut req = Vec::with_capacity(len as usize);
        req.extend_from_slice(&len.to_le_bytes());
        req.extend_from_slice(&opcode.to_le_bytes());
        req.extend_from_slice(&unique.to_le_bytes());
        req.extend_from_slice(&nodeid.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes()); // uid
        req.extend_from_slice(&0u32.to_le_bytes()); // gid
        req.extend_from_slice(&1u32.to_le_bytes()); // pid
        req.extend_from_slice(&0u32.to_le_bytes()); // extlen/padding
        req.extend_from_slice(body);
        req
    }

    fn parse_errno(resp: &[u8]) -> i32 {
        i32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]])
    }

    fn inode_lookups(fs: &VirtioFs, nodeid: u64) -> u64 {
        let snap: VirtioFsSnapshot =
            serde_json::from_value(fs.snapshot_device_state().unwrap()).unwrap();
        snap.inodes
            .iter()
            .find(|i| i.nodeid == nodeid)
            .unwrap()
            .lookups
    }

    #[test]
    fn batch_forget_rejects_short_body_and_huge_count() {
        let mut body = Vec::new();
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&7u64.to_le_bytes());
        body.extend_from_slice(&1u64.to_le_bytes());
        assert!(batch_forget_entries(&body).is_none());

        body[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(batch_forget_entries(&body).is_none());
    }

    fn dir_identity(path: &Path) -> MountIdentity {
        let f = std::fs::File::open(path).unwrap();
        let id = file_identity(f.as_raw_fd()).unwrap();
        MountIdentity {
            dev: id.dev,
            ino: id.ino,
            born: id.born,
            nanos: id.nanos,
        }
    }

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn assert_batch_forget_lookups(fs: &VirtioFs, nodeid: u64) {
        let resp = fs
            .dispatch_fuse(make_req(FUSE_LOOKUP, 11, FUSE_ROOT_ID, b"hello.txt\0"))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);

        // A malformed batch is ignored; a complete batch decrements lookups.
        let mut forget_body = Vec::new();
        forget_body.extend_from_slice(&2u32.to_le_bytes());
        forget_body.extend_from_slice(&0u32.to_le_bytes());
        forget_body.extend_from_slice(&nodeid.to_le_bytes());
        forget_body.extend_from_slice(&1u64.to_le_bytes());
        assert!(
            fs.dispatch_fuse(make_req(FUSE_BATCH_FORGET, 8, 0, &forget_body))
                .is_none()
        );
        assert_eq!(inode_lookups(fs, nodeid), 2);
        forget_body[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            fs.dispatch_fuse(make_req(FUSE_BATCH_FORGET, 9, 0, &forget_body))
                .is_none()
        );
        assert_eq!(inode_lookups(fs, nodeid), 2);
        forget_body[..4].copy_from_slice(&1u32.to_le_bytes());
        assert!(
            fs.dispatch_fuse(make_req(FUSE_BATCH_FORGET, 10, 0, &forget_body))
                .is_none()
        );
        assert_eq!(inode_lookups(fs, nodeid), 1);
    }

    #[test]
    fn virtio_fs_config_and_fuse_round_trip_with_snapshot_restore() {
        let unique = format!(
            "kumoba-vmm-fs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&base).unwrap();
        let _guard = TempDirGuard(base.clone());
        let root = std::fs::canonicalize(&base).unwrap();
        let share = root.join("share");
        std::fs::create_dir(&share).unwrap();
        std::fs::write(share.join("hello.txt"), b"hello world").unwrap();
        std::fs::write(root.join("outside.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(root.join("outside.txt"), share.join("escape")).unwrap();

        let id = dir_identity(&share);
        let fs = VirtioFs::open_for_test("kumoba-0".into(), share.clone(), id.clone(), false)
            .expect("open_for_test failed");

        // Config space exposes tag at 0..36 and num_request_queues=1 at 36..40.
        let mut tag_buf = [0u8; 36];
        fs.read_config(0, &mut tag_buf);
        assert_eq!(&tag_buf[..8], b"kumoba-0");
        assert!(tag_buf[8..].iter().all(|&b| b == 0));
        let mut nq = [0u8; 4];
        fs.read_config(36, &mut nq);
        assert_eq!(u32::from_le_bytes(nq), 1);

        // FUSE_INIT succeeds with protocol 7.31.
        let mut init_body = Vec::new();
        init_body.extend_from_slice(&7u32.to_le_bytes());
        init_body.extend_from_slice(&39u32.to_le_bytes());
        init_body.extend_from_slice(&(128u32 * 1024).to_le_bytes());
        init_body.extend_from_slice(&(FUSE_MAX_PAGES | FUSE_DO_READDIRPLUS).to_le_bytes());
        let resp = fs
            .dispatch_fuse(make_req(FUSE_INIT, 1, 0, &init_body))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);
        assert_eq!(resp.len(), 16 + 64);

        // FUSE_GETATTR on root inode (1) succeeds.
        let resp = fs
            .dispatch_fuse(make_req(FUSE_GETATTR, 2, FUSE_ROOT_ID, &[0u8; 16]))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);

        // FUSE_LOOKUP on symlink escape is rejected with ELOOP.
        let resp = fs
            .dispatch_fuse(make_req(FUSE_LOOKUP, 3, FUSE_ROOT_ID, b"escape\0"))
            .unwrap();
        assert_eq!(parse_errno(&resp), -libc::ELOOP);

        // FUSE_LOOKUP + FUSE_OPEN + FUSE_READ on hello.txt succeeds.
        let resp = fs
            .dispatch_fuse(make_req(FUSE_LOOKUP, 4, FUSE_ROOT_ID, b"hello.txt\0"))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);
        let nodeid = read_u64(&resp, 16).unwrap();

        let mut open_body = Vec::new();
        open_body.extend_from_slice(&0u32.to_le_bytes()); // O_RDONLY
        open_body.extend_from_slice(&0u32.to_le_bytes());
        let resp = fs
            .dispatch_fuse(make_req(FUSE_OPEN, 5, nodeid, &open_body))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);
        let fh = read_u64(&resp, 16).unwrap();

        assert_batch_forget_lookups(&fs, nodeid);

        // Snapshot, restore into a fresh VirtioFs instance, and read using restored fh.
        let snap = fs.snapshot_device_state().unwrap();
        let mut restored =
            VirtioFs::open_for_test("kumoba-0".into(), share.clone(), id, false).unwrap();
        restored.validate_and_stage_restore(&snap).unwrap();

        let mut read_body = Vec::new();
        read_body.extend_from_slice(&fh.to_le_bytes());
        read_body.extend_from_slice(&0u64.to_le_bytes()); // offset
        read_body.extend_from_slice(&64u32.to_le_bytes()); // size
        read_body.extend_from_slice(&[0u8; 20]);
        let resp = restored
            .dispatch_fuse(make_req(FUSE_READ, 6, nodeid, &read_body))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);
        assert_eq!(&resp[16..], b"hello world");

        // Replacing hello.txt invalidates snapshot restore behind the barrier.
        std::fs::remove_file(share.join("hello.txt")).unwrap();
        std::fs::write(share.join("hello.txt"), b"tampered").unwrap();
        assert!(restored.validate_and_stage_restore(&snap).is_err());

        // Read-only share rejects mutating opcodes with EROFS.
        let ro_id = dir_identity(&share);
        let ro_fs = VirtioFs::open_for_test("kumoba-0".into(), share, ro_id, true).unwrap();
        let resp = ro_fs
            .dispatch_fuse(make_req(FUSE_UNLINK, 7, FUSE_ROOT_ID, b"hello.txt\0"))
            .unwrap();
        assert_eq!(parse_errno(&resp), -libc::EROFS);
    }

    fn drain_readdir(
        fs: &VirtioFs,
        fh: u64,
        plus: bool,
        page_size: u32,
        unique: &mut u64,
    ) -> (Vec<(u64, Vec<u8>)>, usize) {
        let mut offset = 0u64;
        let mut pages = 0usize;
        let mut out = Vec::new();
        loop {
            let mut body = Vec::with_capacity(40);
            body.extend_from_slice(&fh.to_le_bytes());
            body.extend_from_slice(&offset.to_le_bytes());
            body.extend_from_slice(&page_size.to_le_bytes());
            body.extend_from_slice(&[0u8; 20]);
            *unique += 1;
            let resp = fs
                .dispatch_fuse(make_req(
                    if plus { FUSE_READDIRPLUS } else { FUSE_READDIR },
                    *unique,
                    FUSE_ROOT_ID,
                    &body,
                ))
                .unwrap();
            assert_eq!(parse_errno(&resp), 0);
            let payload = &resp[16..];
            if payload.is_empty() {
                break;
            }
            pages += 1;
            let mut pos = 0usize;
            while pos < payload.len() {
                let nodeid = if plus {
                    let nid = read_u64(payload, pos).unwrap();
                    pos += 128;
                    nid
                } else {
                    0
                };
                let off = read_u64(payload, pos + 8).unwrap();
                let namelen = usize::try_from(read_u32(payload, pos + 16).unwrap()).unwrap();
                let name = payload[pos + 24..pos + 24 + namelen].to_vec();
                pos += dirent_aligned_len(namelen);
                offset = off;
                out.push((nodeid, name));
            }
        }
        (out, pages)
    }

    struct NofileGuard(libc::rlimit);
    impl Drop for NofileGuard {
        fn drop(&mut self) {
            // SAFETY: Restoring original process RLIMIT_NOFILE.
            unsafe {
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &raw const self.0);
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn readdir_caches_snapshot_refreshes_on_rewind_and_survives_low_nofile() {
        const FILE_COUNT: usize = 1_500;
        let unique = format!(
            "kumoba-vmm-fs-nofile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&base).unwrap();
        let _guard = TempDirGuard(base.clone());
        let root = std::fs::canonicalize(&base).unwrap();
        let share = root.join("share");
        std::fs::create_dir(&share).unwrap();
        for i in 0..FILE_COUNT {
            std::fs::File::create(share.join(format!("entry_{i:04}.txt"))).unwrap();
        }
        std::fs::write(root.join("outside.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(root.join("outside.txt"), share.join("escape")).unwrap();

        let mut orig_rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: Querying process RLIMIT_NOFILE into valid struct.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut orig_rl) };
        assert_eq!(rc, 0);
        let _rl_guard = NofileGuard(orig_rl);
        let low_rl = libc::rlimit {
            rlim_cur: 1024.min(orig_rl.rlim_max),
            rlim_max: orig_rl.rlim_max,
        };
        // SAFETY: Temporarily lowering soft RLIMIT_NOFILE to 1024 to catch per-inode FD leaks.
        let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const low_rl) };
        assert_eq!(rc, 0);

        let id = dir_identity(&share);
        let fs = VirtioFs::open_for_test("nofile".into(), share.clone(), id.clone(), false)
            .expect("open_for_test");
        let mut u = 1u64;

        // Open directory and paginate READDIRPLUS across all 1,500 files under RLIMIT_NOFILE=1024.
        let resp = fs
            .dispatch_fuse(make_req(FUSE_OPENDIR, u, FUSE_ROOT_ID, &[0u8; 8]))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);
        let fh = read_u64(&resp, 16).unwrap();

        let (entries, pages) = drain_readdir(&fs, fh, true, 4096, &mut u);
        assert!(pages > 10);
        let valid_files = entries
            .iter()
            .filter(|(nid, name)| *nid != 0 && name.starts_with(b"entry_"))
            .count();
        assert_eq!(valid_files, FILE_COUNT);
        // Symlink inside share must have nodeid == 0 in READDIRPLUS and -ELOOP on LOOKUP.
        let escape_entry = entries
            .iter()
            .find(|(_, name)| name == b"escape")
            .expect("escape symlink dirent present");
        assert_eq!(escape_entry.0, 0);
        u += 1;
        let resp = fs
            .dispatch_fuse(make_req(FUSE_LOOKUP, u, FUSE_ROOT_ID, b"escape\0"))
            .unwrap();
        assert_eq!(parse_errno(&resp), -libc::ELOOP);

        // Creating a new file after the initial scan becomes visible after rewind (offset == 0).
        std::fs::File::create(share.join("added_after_open.txt")).unwrap();
        let (rewound, _) = drain_readdir(&fs, fh, false, 4096, &mut u);
        assert!(
            rewound
                .iter()
                .any(|(_, name)| name == b"added_after_open.txt")
        );

        // Non-directory rename updates inode path tracking for snapshot/restore.
        let mut rename_body = Vec::new();
        rename_body.extend_from_slice(&FUSE_ROOT_ID.to_le_bytes());
        rename_body.extend_from_slice(b"entry_0000.txt\0");
        rename_body.extend_from_slice(b"renamed_0000.txt\0");
        u += 1;
        let resp = fs
            .dispatch_fuse(make_req(FUSE_RENAME, u, FUSE_ROOT_ID, &rename_body))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);

        let mut rel = Vec::new();
        rel.extend_from_slice(&fh.to_le_bytes());
        rel.extend_from_slice(&[0u8; 16]);
        u += 1;
        let resp = fs
            .dispatch_fuse(make_req(FUSE_RELEASEDIR, u, FUSE_ROOT_ID, &rel))
            .unwrap();
        assert_eq!(parse_errno(&resp), 0);

        // Snapshot and restore >1,500 live inodes under RLIMIT_NOFILE=1024 without -EMFILE.
        let snap = fs.snapshot_device_state().unwrap();
        let mut restored = VirtioFs::open_for_test("nofile".into(), share, id, false).unwrap();
        restored.validate_and_stage_restore(&snap).unwrap();
    }
}

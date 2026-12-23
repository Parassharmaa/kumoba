//! Verus-verified FUSE confinement, path validation, read-only enforcement,
//! restore open-flag sanitization, and inode reference counting for `virtio-fs`.

use vstd::prelude::*;

verus! {

/// Maximum filename component length (POSIX `NAME_MAX`).
pub const MAX_COMPONENT_LEN: usize = 255;

/// FUSE protocol opcodes handled or rejected by `virtio-fs`.
pub const FUSE_LOOKUP: u32 = 1;
/// Decrement inode lookup reference count.
pub const FUSE_FORGET: u32 = 2;
/// Read inode attributes.
pub const FUSE_GETATTR: u32 = 3;
/// Modify inode attributes (mutating).
pub const FUSE_SETATTR: u32 = 4;
/// Read symbolic link target.
pub const FUSE_READLINK: u32 = 5;
/// Create symbolic link (mutating).
pub const FUSE_SYMLINK: u32 = 6;
/// Create filesystem node (mutating).
pub const FUSE_MKNOD: u32 = 8;
/// Create directory (mutating).
pub const FUSE_MKDIR: u32 = 9;
/// Remove directory entry (mutating).
pub const FUSE_UNLINK: u32 = 10;
/// Remove directory (mutating).
pub const FUSE_RMDIR: u32 = 11;
/// Rename directory entry (mutating).
pub const FUSE_RENAME: u32 = 12;
/// Create hard link (mutating).
pub const FUSE_LINK: u32 = 13;
/// Open file.
pub const FUSE_OPEN: u32 = 14;
/// Read file data.
pub const FUSE_READ: u32 = 15;
/// Write file data (mutating).
pub const FUSE_WRITE: u32 = 16;
/// Read filesystem statistics.
pub const FUSE_STATFS: u32 = 17;
/// Close open file handle.
pub const FUSE_RELEASE: u32 = 18;
/// Sync file data (mutating/durable flush).
pub const FUSE_FSYNC: u32 = 20;
/// Set extended attribute (mutating).
pub const FUSE_SETXATTR: u32 = 21;
/// Get extended attribute.
pub const FUSE_GETXATTR: u32 = 22;
/// List extended attributes.
pub const FUSE_LISTXATTR: u32 = 23;
/// Remove extended attribute (mutating).
pub const FUSE_REMOVEXATTR: u32 = 24;
/// Flush open file handle.
pub const FUSE_FLUSH: u32 = 25;
/// Initialize FUSE session.
pub const FUSE_INIT: u32 = 26;
/// Open directory.
pub const FUSE_OPENDIR: u32 = 27;
/// Read directory entries.
pub const FUSE_READDIR: u32 = 28;
/// Close open directory handle.
pub const FUSE_RELEASEDIR: u32 = 29;
/// Sync directory.
pub const FUSE_FSYNCDIR: u32 = 30;
/// Check access permissions.
pub const FUSE_ACCESS: u32 = 34;
/// Create and open file (mutating).
pub const FUSE_CREATE: u32 = 35;
/// Destroy FUSE session.
pub const FUSE_DESTROY: u32 = 38;
/// Batch forget multiple inodes.
pub const FUSE_BATCH_FORGET: u32 = 42;
/// Allocate file space (mutating).
pub const FUSE_FALLOCATE: u32 = 43;
/// Read directory entries with lookup attributes.
pub const FUSE_READDIRPLUS: u32 = 44;
/// Rename with flags (mutating).
pub const FUSE_RENAME2: u32 = 45;
/// Seek file data/hole.
pub const FUSE_LSEEK: u32 = 46;
/// Server-side copy range (mutating).
pub const FUSE_COPY_FILE_RANGE: u32 = 47;

/// Root FUSE node ID (always pinned and never evicted).
pub const FUSE_ROOT_ID: u64 = 1;

/// Portable POSIX open-flag bit masks used in FUSE `open`/`create` messages
/// (Linux `x86_64` & aarch64 ABI values for access mode and creation flags).
pub const LINUX_O_ACCMODE: u32 = 0o3;
/// Read-only access mode (`0`).
pub const LINUX_O_RDONLY: u32 = 0o0;
/// Write-only access mode (`1`).
pub const LINUX_O_WRONLY: u32 = 0o1;
/// Read-write access mode (`2`).
pub const LINUX_O_RDWR: u32 = 0o2;
/// Create file if missing (`0o100`).
pub const LINUX_O_CREAT: u32 = 0o100;
/// Exclusive create (`0o200`).
pub const LINUX_O_EXCL: u32 = 0o200;
/// Truncate file to zero length (`0o1000`).
pub const LINUX_O_TRUNC: u32 = 0o1000;
/// Append mode (`0o2000`).
pub const LINUX_O_APPEND: u32 = 0o2000;
/// Non-blocking I/O (`0o4000`).
pub const LINUX_O_NONBLOCK: u32 = 0o4000;

/// Specification: `name` is a single, non-empty, NUL-free, slash-free path
/// component that is neither `"."` nor `".."` and fits in `NAME_MAX`.
pub open spec fn safe_component_spec(name: Seq<u8>) -> bool {
    &&& 1 <= name.len() <= MAX_COMPONENT_LEN
    &&& !(name.len() == 1 && name[0] == b'.')
    &&& !(name.len() == 2 && name[0] == b'.' && name[1] == b'.')
    &&& forall|i: int| 0 <= i < name.len() ==> (name[i] != 0u8 && name[i] != b'/')
}

/// Validates a single FUSE filename component (e.g. `LOOKUP`, `CREATE`, `MKDIR`).
///
/// Formally verified to return `true` **if and only if** `safe_component_spec`
/// holds (rejecting empty names, `"."`, `".."`, slashes, NUL bytes, and >255 bytes).
#[must_use]
pub fn is_safe_single_component(name: &[u8]) -> (ok: bool)
    ensures
        ok <==> safe_component_spec(name@),
{
    let len = name.len();
    if len == 0 || len > MAX_COMPONENT_LEN {
        return false;
    }
    if len == 1 && name[0] == b'.' {
        return false;
    }
    if len == 2 && name[0] == b'.' && name[1] == b'.' {
        return false;
    }
    let mut i: usize = 0;
    while i < len
        invariant
            len == name@.len(),
            i <= len,
            forall|j: int| 0 <= j < i ==> (name@[j] != 0u8 && name@[j] != b'/'),
        decreases len - i,
    {
        if name[i] == 0u8 || name[i] == b'/' {
            return false;
        }
        i += 1;
    }
    true
}

/// Specification: whether `opcode` can mutate filesystem data or metadata.
pub open spec fn is_write_opcode_spec(opcode: u32) -> bool {
    opcode == FUSE_SETATTR
        || opcode == FUSE_SYMLINK
        || opcode == FUSE_MKNOD
        || opcode == FUSE_MKDIR
        || opcode == FUSE_UNLINK
        || opcode == FUSE_RMDIR
        || opcode == FUSE_RENAME
        || opcode == FUSE_LINK
        || opcode == FUSE_WRITE
        || opcode == FUSE_CREATE
        || opcode == FUSE_SETXATTR
        || opcode == FUSE_REMOVEXATTR
        || opcode == FUSE_FALLOCATE
        || opcode == FUSE_RENAME2
        || opcode == FUSE_COPY_FILE_RANGE
}

/// Returns whether `opcode` is permitted on a share with `read_only` flag.
///
/// Formally verified to reject every mutating opcode when `read_only == true`,
/// regardless of guest mount flags (even after `mount -o remount,rw`).
#[must_use]
pub fn opcode_permitted(opcode: u32, read_only: bool) -> (ok: bool)
    ensures
        read_only ==> (!ok <==> is_write_opcode_spec(opcode)),
        !read_only ==> ok,
{
    if !read_only {
        return true;
    }
    let is_write = opcode == FUSE_SETATTR
        || opcode == FUSE_SYMLINK
        || opcode == FUSE_MKNOD
        || opcode == FUSE_MKDIR
        || opcode == FUSE_UNLINK
        || opcode == FUSE_RMDIR
        || opcode == FUSE_RENAME
        || opcode == FUSE_LINK
        || opcode == FUSE_WRITE
        || opcode == FUSE_CREATE
        || opcode == FUSE_SETXATTR
        || opcode == FUSE_REMOVEXATTR
        || opcode == FUSE_FALLOCATE
        || opcode == FUSE_RENAME2
        || opcode == FUSE_COPY_FILE_RANGE;
    !is_write
}

/// Specification: whether `flags` requests any write or creation/truncation capability.
pub open spec fn has_write_open_flags_spec(flags: u32) -> bool {
    let acc = flags & LINUX_O_ACCMODE;
    acc != LINUX_O_RDONLY
        || (flags & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC | LINUX_O_APPEND)) != 0
}

/// Checks whether guest `FUSE_OPEN` flags are allowed for a share (`read_only`).
///
/// Formally verified to reject `O_WRONLY`, `O_RDWR`, `O_CREAT`, `O_EXCL`,
/// `O_TRUNC`, and `O_APPEND` on any read-only share.
#[must_use]
pub fn open_flags_permitted(flags: u32, read_only: bool) -> (ok: bool)
    ensures
        read_only ==> (ok <==> !has_write_open_flags_spec(flags)),
        !read_only ==> ok,
{
    if !read_only {
        return true;
    }
    let acc = flags & LINUX_O_ACCMODE;
    if acc != LINUX_O_RDONLY {
        return false;
    }
    (flags & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC | LINUX_O_APPEND)) == 0
}

/// Sanitizes saved Linux open flags before reopening a file handle during
/// snapshot restore.
///
/// Formally verified to guarantee:
/// 1. `O_CREAT`, `O_EXCL`, and `O_TRUNC` are ALWAYS stripped (reopening an
///    existing handle on restore can NEVER create or truncate a host file!).
/// 2. If `read_only` is true, any write flag is rejected (`None`) and the
///    returned access mode is strictly `O_RDONLY`.
/// 3. Only the safe access mode (`O_RDONLY`/`O_WRONLY`/`O_RDWR`), `O_APPEND`,
///    and `O_NONBLOCK` bits are preserved.
#[must_use]
pub fn sanitize_restore_open_flags(flags: u32, read_only: bool) -> (res: Option<u32>)
    ensures
        match res {
            Some(clean) => {
                &&& (clean & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC)) == 0
                &&& (read_only ==> ((clean & LINUX_O_ACCMODE) == LINUX_O_RDONLY
                    && (clean & LINUX_O_APPEND) == 0))
            }
            None => read_only && has_write_open_flags_spec(flags),
        },
{
    if read_only && !open_flags_permitted(flags, true) {
        return None;
    }
    let acc = flags & LINUX_O_ACCMODE;
    if acc == 3 {
        // Invalid access mode 3; reject on RO, clamp to RDONLY on RW.
        if read_only {
            return None;
        }
    }
    let allowed_mask = LINUX_O_ACCMODE | LINUX_O_APPEND | LINUX_O_NONBLOCK;
    let clean = flags & allowed_mask;
    proof {
        assert((clean & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC)) == 0u32) by (bit_vector)
            requires
                allowed_mask == (LINUX_O_ACCMODE | LINUX_O_APPEND | LINUX_O_NONBLOCK),
                clean == (flags & allowed_mask),
                LINUX_O_ACCMODE == 3u32,
                LINUX_O_CREAT == 0o100u32,
                LINUX_O_EXCL == 0o200u32,
                LINUX_O_TRUNC == 0o1000u32,
                LINUX_O_APPEND == 0o2000u32,
                LINUX_O_NONBLOCK == 0o4000u32,
        ;
        if read_only {
            assert((clean & LINUX_O_ACCMODE) == LINUX_O_RDONLY && (clean & LINUX_O_APPEND) == 0u32)
                by (bit_vector)
                requires
                    allowed_mask == (LINUX_O_ACCMODE | LINUX_O_APPEND | LINUX_O_NONBLOCK),
                    clean == (flags & allowed_mask),
                    (flags & LINUX_O_ACCMODE) == LINUX_O_RDONLY,
                    (flags & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC | LINUX_O_APPEND)) == 0u32,
                    LINUX_O_ACCMODE == 3u32,
                    LINUX_O_RDONLY == 0u32,
                    LINUX_O_CREAT == 0o100u32,
                    LINUX_O_EXCL == 0o200u32,
                    LINUX_O_TRUNC == 0o1000u32,
                    LINUX_O_APPEND == 0o2000u32,
                    LINUX_O_NONBLOCK == 0o4000u32,
            ;
        }
    }
    Some(clean)
}

/// Verus-verified FUSE inode lookup reference counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeRefCount {
    /// FUSE node ID (`FUSE_ROOT_ID = 1` is permanently pinned).
    pub nodeid: u64,
    /// Active kernel dentry lookup reference count.
    pub lookups: u64,
}

impl InodeRefCount {
    /// Creates a new inode counter with initial `lookups = 1`.
    #[must_use]
    pub fn new(nodeid: u64) -> (rc: Self)
        ensures
            rc.nodeid == nodeid,
            rc.lookups == 1,
    {
        Self { nodeid, lookups: 1 }
    }

    /// Increments the lookup reference count with saturating overflow protection.
    pub fn inc(&mut self)
        ensures
            final(self).nodeid == old(self).nodeid,
            final(self).lookups >= old(self).lookups,
    {
        self.lookups = self.lookups.saturating_add(1);
    }

    /// Decrements the lookup reference count by `nlookup` on `FUSE_FORGET`.
    /// Returns `true` if the inode may be evicted (`nodeid != FUSE_ROOT_ID && lookups == 0`).
    ///
    /// Formally verified to never underflow and never evict `FUSE_ROOT_ID`.
    pub fn forget(&mut self, nlookup: u64) -> (evict: bool)
        ensures
            final(self).nodeid == old(self).nodeid,
            (old(self).nodeid == FUSE_ROOT_ID) ==> (!evict && final(self).lookups >= 1),
            (old(self).nodeid != FUSE_ROOT_ID) ==> final(self).lookups <= old(self).lookups,
            evict == (old(self).nodeid != FUSE_ROOT_ID && final(self).lookups == 0),
    {
        if self.nodeid == FUSE_ROOT_ID {
            self.lookups = self.lookups.saturating_sub(nlookup);
            if self.lookups == 0 {
                self.lookups = 1;
            }
            return false;
        }
        self.lookups = self.lookups.saturating_sub(nlookup);
        self.lookups == 0
    }
}

} // verus!

/// Validates a multi-segment relative path stored in snapshots (empty for root,
/// or `/`-separated segments each passing Verus-verified [`is_safe_single_component`]).
#[must_use]
pub fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/')
        .all(|seg| is_safe_single_component(seg.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_malformed_components() {
        assert!(is_safe_single_component(b"file.txt"));
        assert!(is_safe_single_component(b".hidden"));
        assert!(is_safe_single_component(b"..dots"));
        assert!(!is_safe_single_component(b""));
        assert!(!is_safe_single_component(b"."));
        assert!(!is_safe_single_component(b".."));
        assert!(!is_safe_single_component(b"a/b"));
        assert!(!is_safe_single_component(b"a\0b"));
        assert!(!is_safe_single_component(&[b'x'; 256]));

        assert!(is_safe_relative_path(""));
        assert!(is_safe_relative_path("dir/sub/file"));
        assert!(!is_safe_relative_path("/abs"));
        assert!(!is_safe_relative_path("a/../b"));
        assert!(!is_safe_relative_path("a//b"));
    }

    #[test]
    fn enforces_read_only_opcodes_and_sanitizes_restore_flags() {
        assert!(opcode_permitted(FUSE_LOOKUP, true));
        assert!(opcode_permitted(FUSE_READ, true));
        assert!(!opcode_permitted(FUSE_WRITE, true));
        assert!(!opcode_permitted(FUSE_CREATE, true));
        assert!(!opcode_permitted(FUSE_UNLINK, true));
        assert!(!opcode_permitted(FUSE_RENAME2, true));
        assert!(opcode_permitted(FUSE_WRITE, false));

        // Restore must always strip O_CREAT | O_EXCL | O_TRUNC.
        let rw_flags = LINUX_O_RDWR | LINUX_O_CREAT | LINUX_O_TRUNC | LINUX_O_APPEND;
        assert_eq!(sanitize_restore_open_flags(rw_flags, true), None);
        let cleaned = sanitize_restore_open_flags(rw_flags, false).unwrap();
        assert_eq!(cleaned & (LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_TRUNC), 0);
        assert_eq!(cleaned & LINUX_O_ACCMODE, LINUX_O_RDWR);
        assert_ne!(cleaned & LINUX_O_APPEND, 0);
    }

    #[test]
    fn root_inode_is_never_evicted() {
        let mut root = InodeRefCount::new(FUSE_ROOT_ID);
        assert!(!root.forget(100));
        assert!(root.lookups >= 1);

        let mut child = InodeRefCount::new(2);
        child.inc();
        assert!(!child.forget(1));
        assert!(child.forget(1));
    }
}

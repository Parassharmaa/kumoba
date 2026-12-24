//! Linux FUSE v7.31 wire protocol encoders and decoders.

/// Byte size of `fuse_in_header`.
pub const FUSE_IN_HEADER_LEN: usize = 40;
/// Byte size of `fuse_out_header`.
pub const FUSE_OUT_HEADER_LEN: usize = 16;
/// Byte size of `fuse_attr`.
pub const FUSE_ATTR_LEN: usize = 88;
/// Byte size of `fuse_entry_out`.
pub const FUSE_ENTRY_OUT_LEN: usize = 128;
/// Byte size of `fuse_dirent` header (excluding variable-length name).
pub const FUSE_DIRENT_HDR_LEN: usize = 24;

/// FUSE kernel protocol major version.
pub const FUSE_KERNEL_VERSION: u32 = 7;
/// FUSE kernel protocol minor version supported by this server.
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 31;

/// FUSE `INIT` capability flags we advertise when supported by the guest.
pub const FUSE_DO_READDIRPLUS: u32 = 1 << 13;
/// Support `READDIRPLUS_AUTO`.
pub const FUSE_READDIRPLUS_AUTO: u32 = 1 << 14;
/// Support `MAX_PAGES`.
pub const FUSE_MAX_PAGES: u32 = 1 << 22;
/// Support `HANDLE_KILLPRIV` / atomic truncation.
pub const FUSE_ATOMIC_O_TRUNC: u32 = 1 << 3;

/// `FUSE_SETATTR` valid field bitmasks.
pub const FATTR_MODE: u32 = 1 << 0;
/// Set UID.
pub const FATTR_UID: u32 = 1 << 1;
/// Set GID.
pub const FATTR_GID: u32 = 1 << 2;
/// Truncate/extend file size.
pub const FATTR_SIZE: u32 = 1 << 3;
/// Set access time.
pub const FATTR_ATIME: u32 = 1 << 4;
/// Set modification time.
pub const FATTR_MTIME: u32 = 1 << 5;
/// File handle is present in `FuseSetattrIn`.
pub const FATTR_FH: u32 = 1 << 6;
/// Set atime to current time.
pub const FATTR_ATIME_NOW: u32 = 1 << 7;
/// Set mtime to current time.
pub const FATTR_MTIME_NOW: u32 = 1 << 8;

/// Decoded `fuse_in_header`.
#[derive(Debug, Clone, Copy)]
pub struct FuseInHeader {
    /// Total message length in bytes.
    pub len: u32,
    /// FUSE opcode.
    pub opcode: u32,
    /// Unique request identifier echoed in the reply.
    pub unique: u64,
    /// Target inode ID.
    pub nodeid: u64,
    /// Caller UID.
    pub uid: u32,
    /// Caller GID.
    pub gid: u32,
    /// Caller PID.
    pub pid: u32,
}

impl FuseInHeader {
    /// Parses a 40-byte `fuse_in_header`.
    #[must_use]
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < FUSE_IN_HEADER_LEN {
            return None;
        }
        Some(Self {
            len: read_u32(buf, 0)?,
            opcode: read_u32(buf, 4)?,
            unique: read_u64(buf, 8)?,
            nodeid: read_u64(buf, 16)?,
            uid: read_u32(buf, 24)?,
            gid: read_u32(buf, 28)?,
            pid: read_u32(buf, 32)?,
        })
    }
}

/// FUSE file attributes (`struct fuse_attr`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseAttr {
    /// Host inode number.
    pub ino: u64,
    /// File size in bytes.
    pub size: u64,
    /// Allocated 512-byte blocks.
    pub blocks: u64,
    /// Access time seconds.
    pub atime: u64,
    /// Modification time seconds.
    pub mtime: u64,
    /// Change time seconds.
    pub ctime: u64,
    /// Access time nanoseconds.
    pub atimensec: u32,
    /// Modification time nanoseconds.
    pub mtimensec: u32,
    /// Change time nanoseconds.
    pub ctimensec: u32,
    /// File type + permission bits.
    pub mode: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Owner UID.
    pub uid: u32,
    /// Owner GID.
    pub gid: u32,
    /// Device ID (for special files).
    pub rdev: u32,
    /// Preferred block size.
    pub blksize: u32,
    /// Extra flags.
    pub flags: u32,
}

impl FuseAttr {
    /// Constructs a [`FuseAttr`] from Linux `libc::statx`.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn from_statx(stx: &libc::statx) -> Self {
        Self {
            ino: stx.stx_ino,
            size: stx.stx_size,
            blocks: stx.stx_blocks,
            atime: u64::try_from(stx.stx_atime.tv_sec).unwrap_or(0),
            mtime: u64::try_from(stx.stx_mtime.tv_sec).unwrap_or(0),
            ctime: u64::try_from(stx.stx_ctime.tv_sec).unwrap_or(0),
            atimensec: stx.stx_atime.tv_nsec,
            mtimensec: stx.stx_mtime.tv_nsec,
            ctimensec: stx.stx_ctime.tv_nsec,
            mode: u32::from(stx.stx_mode),
            nlink: stx.stx_nlink,
            uid: stx.stx_uid,
            gid: stx.stx_gid,
            rdev: u32::try_from(libc::makedev(stx.stx_rdev_major, stx.stx_rdev_minor)).unwrap_or(0),
            blksize: stx.stx_blksize,
            flags: 0,
        }
    }

    /// Encodes into 88 little-endian bytes.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.ino.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.blocks.to_le_bytes());
        out.extend_from_slice(&self.atime.to_le_bytes());
        out.extend_from_slice(&self.mtime.to_le_bytes());
        out.extend_from_slice(&self.ctime.to_le_bytes());
        out.extend_from_slice(&self.atimensec.to_le_bytes());
        out.extend_from_slice(&self.mtimensec.to_le_bytes());
        out.extend_from_slice(&self.ctimensec.to_le_bytes());
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.nlink.to_le_bytes());
        out.extend_from_slice(&self.uid.to_le_bytes());
        out.extend_from_slice(&self.gid.to_le_bytes());
        out.extend_from_slice(&self.rdev.to_le_bytes());
        out.extend_from_slice(&self.blksize.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
    }
}

/// Builds a complete FUSE response message (16-byte `fuse_out_header` + `body`).
#[must_use]
pub fn encode_reply(unique: u64, errno: i32, body: &[u8]) -> Vec<u8> {
    let total_len = u32::try_from(FUSE_OUT_HEADER_LEN + body.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(FUSE_OUT_HEADER_LEN + body.len());
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&errno.to_le_bytes());
    out.extend_from_slice(&unique.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Encodes `fuse_entry_out` (128 bytes).
pub fn encode_entry_out(nodeid: u64, generation: u64, attr: &FuseAttr, out: &mut Vec<u8>) {
    // Use short cache timeouts (0s) so host-visible changes and cross-fork
    // updates are reflected immediately without stale guest dentry caches.
    out.extend_from_slice(&nodeid.to_le_bytes());
    out.extend_from_slice(&generation.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // entry_valid
    out.extend_from_slice(&0u64.to_le_bytes()); // attr_valid
    out.extend_from_slice(&0u32.to_le_bytes()); // entry_valid_nsec
    out.extend_from_slice(&0u32.to_le_bytes()); // attr_valid_nsec
    attr.encode(out);
}

/// Encodes `fuse_attr_out` (104 bytes).
pub fn encode_attr_out(attr: &FuseAttr, out: &mut Vec<u8>) {
    out.extend_from_slice(&0u64.to_le_bytes()); // attr_valid
    out.extend_from_slice(&0u32.to_le_bytes()); // attr_valid_nsec
    out.extend_from_slice(&0u32.to_le_bytes()); // dummy
    attr.encode(out);
}

/// Encodes `fuse_open_out` (16 bytes).
pub fn encode_open_out(fh: u64, open_flags: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&fh.to_le_bytes());
    out.extend_from_slice(&open_flags.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

/// Encodes `fuse_init_out` (64 bytes).
#[must_use]
pub fn encode_init_out(flags: u32, max_readahead: u32, max_write: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&FUSE_KERNEL_VERSION.to_le_bytes());
    out.extend_from_slice(&FUSE_KERNEL_MINOR_VERSION.to_le_bytes());
    out.extend_from_slice(&max_readahead.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // max_background
    out.extend_from_slice(&12u16.to_le_bytes()); // congestion_threshold
    out.extend_from_slice(&max_write.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // time_gran = 1ns
    out.extend_from_slice(&32u16.to_le_bytes()); // max_pages (128 KiB)
    out.extend_from_slice(&0u16.to_le_bytes()); // map_alignment
    out.extend_from_slice(&0u32.to_le_bytes()); // flags2
    out.extend_from_slice(&[0u8; 28]); // unused[7]
    out
}

/// Encodes one 8-byte-aligned `fuse_dirent` entry.
pub fn encode_dirent(ino: u64, off: u64, typ: u32, name: &[u8], out: &mut Vec<u8>) {
    let namelen = u32::try_from(name.len()).unwrap_or(0);
    out.extend_from_slice(&ino.to_le_bytes());
    out.extend_from_slice(&off.to_le_bytes());
    out.extend_from_slice(&namelen.to_le_bytes());
    out.extend_from_slice(&typ.to_le_bytes());
    out.extend_from_slice(name);
    let pad = (8 - (name.len() % 8)) % 8;
    out.resize(out.len() + pad, 0);
}

/// Returns the 8-byte-aligned serialized byte length of a `fuse_dirent`.
#[must_use]
pub fn dirent_aligned_len(name_len: usize) -> usize {
    (FUSE_DIRENT_HDR_LEN + name_len).div_ceil(8) * 8
}

/// Returns the 8-byte-aligned serialized byte length of a `fuse_direntplus`.
#[must_use]
pub fn direntplus_aligned_len(name_len: usize) -> usize {
    FUSE_ENTRY_OUT_LEN + dirent_aligned_len(name_len)
}

/// Reads a little-endian `u32` at byte offset `off`.
#[must_use]
pub fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a little-endian `u64` at byte offset `off`.
#[must_use]
pub fn read_u64(buf: &[u8], off: usize) -> Option<u64> {
    let slice = buf.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// Extracts the first NUL-terminated byte slice from `buf`, returning `(name, rest)`.
#[must_use]
pub fn split_cstr(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    let nul = buf.iter().position(|&b| b == 0)?;
    Some((&buf[..nul], &buf[nul + 1..]))
}

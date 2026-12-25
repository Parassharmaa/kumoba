//! Verus-verified sparse guest memory run coalescer and hole-preserving writer.
//!
//! Scans 4 KiB guest pages against one zero buffer and coalesces adjacent
//! non-zero pages into runs of up to 256 pages (1 MiB), skipping zero pages as
//! sparse filesystem holes.

use crate::{Result, VmmError};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::FileExt,
    path::Path,
};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vstd::prelude::*;

verus! {

/// Page size used for sparse RAM scanning (4 KiB).
pub const SPARSE_PAGE_SIZE: usize = 4096;

/// Maximum contiguous pages coalesced into a single `write_all_at` call (256 * 4 KiB = 1 MiB).
pub const MAX_RUN_PAGES: usize = 256;

/// A contiguous run of non-zero guest RAM pages `[start_page, start_page + page_count)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRun {
    /// Zero-based starting page index.
    pub start_page: usize,
    /// Number of consecutive non-zero pages (`1..=MAX_RUN_PAGES`).
    pub page_count: usize,
}

/// Specification: page index `p` falls inside `run`.
pub open spec fn run_contains_page(run: PageRun, p: int) -> bool {
    run.start_page as int <= p && p < run.start_page as int + run.page_count as int
}

/// Specification: `runs` is a valid, strictly increasing, disjoint list of
/// bounded page runs within `0..total_pages`.
pub open spec fn valid_runs_spec(runs: Seq<PageRun>, total_pages: int) -> bool {
    &&& forall|i: int| 0 <= i < runs.len() ==> {
        &&& 1 <= runs[i].page_count <= MAX_RUN_PAGES
        &&& runs[i].start_page as int + runs[i].page_count as int <= total_pages
    }
    &&& forall|i: int| 0 <= i < runs.len() - 1 ==>
        runs[i].start_page as int + runs[i].page_count as int <= runs[i + 1].start_page as int
}

/// Specification: `runs` covers page `p`.
pub open spec fn runs_cover_page(runs: Seq<PageRun>, p: int) -> bool {
    exists|i: int| 0 <= i < runs.len() && run_contains_page(runs[i], p)
}

/// Coalesces a boolean slice of non-zero 4 KiB pages into bounded contiguous
/// runs (`<= 1 MiB` each).
///
/// Formally verified to guarantee:
/// 1. Every run has `1 <= page_count <= MAX_RUN_PAGES` and stays within `0..is_nonzero.len()`.
/// 2. Runs are strictly ordered and pairwise disjoint.
/// 3. Exactness: for every page `p`, `is_nonzero[p]` holds **if and only if** `p`
///    is covered by one of the returned runs (no dirty page is ever dropped, and
///    every zero page is skipped).
#[must_use]
#[allow(clippy::if_not_else)]
pub fn coalesce_nonzero_runs(is_nonzero: &[bool]) -> (runs: Vec<PageRun>)
    ensures
        valid_runs_spec(runs@, is_nonzero@.len() as int),
        forall|p: int| 0 <= p < is_nonzero@.len() ==> (runs_cover_page(runs@, p) <==> is_nonzero@[p]),
{
    let n = is_nonzero.len();
    let mut runs: Vec<PageRun> = Vec::new();
    let mut i: usize = 0;

    while i < n
        invariant
            n == is_nonzero@.len(),
            i <= n,
            valid_runs_spec(runs@, i as int),
            forall|p: int| 0 <= p < i ==> (runs_cover_page(runs@, p) <==> is_nonzero@[p]),
        decreases n - i,
    {
        if !is_nonzero[i] {
            let ghost prev_runs = runs@;
            assert forall|p: int| 0 <= p < i + 1 implies (runs_cover_page(runs@, p) <==> is_nonzero@[p]) by {
                if p < i {
                    assert(runs_cover_page(prev_runs, p) <==> is_nonzero@[p]);
                } else {
                    assert(!is_nonzero@[p]);
                    assert(!runs_cover_page(runs@, p)) by {
                        if exists|k: int| 0 <= k < runs@.len() && run_contains_page(runs@[k], p) {
                            let k = choose|k: int| 0 <= k < runs@.len() && run_contains_page(runs@[k], p);
                            assert(runs@[k].start_page as int + runs@[k].page_count as int <= i as int);
                        }
                    };
                }
            };
            i += 1;
        } else {
            let start = i;
            let mut count: usize = 0;
            while i < n && count < MAX_RUN_PAGES && is_nonzero[i]
                invariant
                    n == is_nonzero@.len(),
                    start <= i <= n,
                    count == i - start,
                    count <= MAX_RUN_PAGES,
                    forall|q: int| start as int <= q < i ==> is_nonzero@[q],
                decreases n - i,
            {
                i += 1;
                count += 1;
            }
            let run = PageRun {
                start_page: start,
                page_count: count,
            };
            let ghost prev_runs = runs@;
            runs.push(run);
            assert(valid_runs_spec(runs@, i as int)) by {
                assert(1 <= run.page_count <= MAX_RUN_PAGES);
                assert(run.start_page as int + run.page_count as int == i as int);
                if prev_runs.len() > 0 {
                    let last = prev_runs.len() - 1;
                    assert(prev_runs[last].start_page as int + prev_runs[last].page_count as int <= start as int);
                }
            };
            assert forall|p: int| 0 <= p < i implies (runs_cover_page(runs@, p) <==> is_nonzero@[p]) by {
                if p < start as int {
                    if is_nonzero@[p] {
                        assert(runs_cover_page(prev_runs, p));
                        let k = choose|k: int| 0 <= k < prev_runs.len() && run_contains_page(prev_runs[k], p);
                        assert(runs@[k] == prev_runs[k]);
                        assert(run_contains_page(runs@[k], p));
                    } else {
                        assert(!runs_cover_page(prev_runs, p));
                        assert(!run_contains_page(run, p));
                        if exists|k: int| 0 <= k < runs@.len() && run_contains_page(runs@[k], p) {
                            let k = choose|k: int| 0 <= k < runs@.len() && run_contains_page(runs@[k], p);
                            assert(k < prev_runs.len());
                            assert(run_contains_page(prev_runs[k], p));
                        }
                    }
                } else {
                    assert(is_nonzero@[p]);
                    let last = runs@.len() - 1;
                    assert(runs@[last] == run);
                    assert(run_contains_page(runs@[last], p));
                }
            };
        }
    }
    runs
}

} // verus!

fn is_zero_page(page: &[u8]) -> bool {
    // SAFETY: `align_to::<u128>` safely handles arbitrary slice alignment and
    // interprets plain byte storage as `u128` words for fast zero-page checks.
    let (prefix, mid, suffix) = unsafe { page.align_to::<u128>() };
    prefix.iter().all(|&b| b == 0) && mid.iter().all(|&w| w == 0) && suffix.iter().all(|&b| b == 0)
}

/// Writes guest RAM from `mem` to `path` as a sparse file, skipping all-zero
/// 4 KiB pages and coalescing adjacent non-zero pages into runs up to 1 MiB.
///
/// Syncs the complete image to disk before returning.
///
/// # Errors
/// Returns [`VmmError::Io`] on file creation, write, or sync failure, or
/// [`VmmError::InvalidConfig`] if a guest memory region length overflows `usize`.
pub fn write_sparse_memory(mem: &GuestMemoryMmap, path: &Path) -> Result<u64> {
    write_sparse_memory_with_options(mem, path, None, true)
}

/// Writes guest RAM from `mem` to `path` as a sparse file, optionally using
/// `backing` (the `MAP_PRIVATE` snapshot backing file for a restored VM) to
/// avoid faulting untouched pages via Linux `/proc/self/pagemap` and
/// `SEEK_DATA`, and optionally skipping `sync_all()` for ephemeral checkpoints.
///
/// # Errors
/// Returns [`VmmError::Io`] on file creation, read, write, or sync failure, or
/// [`VmmError::InvalidConfig`] if a guest memory region length overflows `usize`.
pub fn write_sparse_memory_with_options(
    mem: &GuestMemoryMmap,
    path: &Path,
    backing: Option<&File>,
    sync: bool,
) -> Result<u64> {
    let total_bytes: u64 = mem.iter().map(GuestMemoryRegion::len).sum();
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.set_len(total_bytes)?;

    #[cfg(target_os = "linux")]
    let mut pagemap = open_linux_pagemap();

    let mut file_offset: u64 = 0;

    for region in mem.iter() {
        let region_len = region.len();
        let region_usize = usize::try_from(region_len)
            .map_err(|_| VmmError::InvalidConfig("guest RAM region length exceeds usize".into()))?;
        let page_count = region_usize / SPARSE_PAGE_SIZE;
        // SAFETY: All vCPUs and Virtio devices are paused in `VmPhase::Snapshotting`
        // before `write_sparse_memory` is invoked, and `region.as_ptr()` points to
        // `region_usize` valid bytes of mapped guest memory for the lifetime of `mem`.
        let region_bytes = unsafe { std::slice::from_raw_parts(region.as_ptr(), region_usize) };

        #[cfg(target_os = "linux")]
        let used_fast_path = if let Some(pm) = pagemap.as_mut() {
            write_region_linux_pagemap(
                pm,
                region_bytes,
                page_count,
                file_offset,
                region_len,
                backing,
                &file,
            )?
        } else {
            false
        };
        #[cfg(not(target_os = "linux"))]
        let used_fast_path = {
            let _ = backing;
            false
        };

        if !used_fast_path {
            let mut is_nonzero = vec![false; page_count];
            for (idx, flag) in is_nonzero.iter_mut().enumerate() {
                let start = idx * SPARSE_PAGE_SIZE;
                *flag = !is_zero_page(&region_bytes[start..start + SPARSE_PAGE_SIZE]);
            }
            let runs = coalesce_nonzero_runs(&is_nonzero);
            for run in runs {
                let start = run.start_page * SPARSE_PAGE_SIZE;
                let end = start + run.page_count * SPARSE_PAGE_SIZE;
                let off = file_offset + (start as u64);
                file.write_all_at(&region_bytes[start..end], off)?;
            }
        }
        file_offset += region_len;
    }

    if sync {
        file.sync_all()?;
    }
    Ok(total_bytes)
}

#[cfg(target_os = "linux")]
fn open_linux_pagemap() -> Option<File> {
    // SAFETY: `_SC_PAGESIZE` is a standard POSIX sysconf query.
    let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if usize::try_from(host_page).ok() != Some(SPARSE_PAGE_SIZE) {
        return None;
    }
    File::open("/proc/self/pagemap").ok()
}

#[cfg(target_os = "linux")]
fn backing_data_extents(backing: &File, base_offset: u64, len: u64) -> (Vec<(u64, u64)>, bool) {
    use std::os::fd::AsRawFd;

    let end = base_offset.saturating_add(len);
    let mut extents = Vec::new();
    let mut cursor = base_offset;
    let fd = backing.as_raw_fd();

    while cursor < end {
        let Ok(off_t) = libc::off_t::try_from(cursor) else {
            return (vec![(base_offset, end)], false);
        };
        // SAFETY: `fd` is a valid open file descriptor; `SEEK_DATA` queries the next data extent.
        let data_start = unsafe { libc::lseek(fd, off_t, libc::SEEK_DATA) };
        if data_start < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return (vec![(base_offset, end)], false);
        }
        let Ok(data_start_u64) = u64::try_from(data_start) else {
            return (vec![(base_offset, end)], false);
        };
        if data_start_u64 >= end {
            break;
        }
        let Ok(hole_off) = libc::off_t::try_from(data_start_u64) else {
            return (vec![(base_offset, end)], false);
        };
        // SAFETY: `fd` is a valid open file descriptor; `SEEK_HOLE` finds the end of the extent.
        let data_end = unsafe { libc::lseek(fd, hole_off, libc::SEEK_HOLE) };
        let data_end_u64 = if data_end < 0 {
            end
        } else {
            u64::try_from(data_end).unwrap_or(end).min(end)
        };
        if data_end_u64 > data_start_u64 {
            extents.push((data_start_u64, data_end_u64));
        }
        cursor = data_end_u64.max(cursor.saturating_add(1));
    }
    (extents, true)
}

#[cfg(target_os = "linux")]
fn merge_adjacent_runs(file_offset: u64, runs: &[PageRun]) -> Vec<(u64, u64)> {
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for run in runs {
        let off = file_offset + (run.start_page as u64) * (SPARSE_PAGE_SIZE as u64);
        let len = (run.page_count as u64) * (SPARSE_PAGE_SIZE as u64);
        if let Some(last) = merged.last_mut()
            && last.0.checked_add(last.1) == Some(off)
        {
            last.1 += len;
        } else {
            merged.push((off, len));
        }
    }
    merged
}

#[cfg(target_os = "linux")]
fn is_unsupported_fast_copy_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(
            libc::EOPNOTSUPP
                | libc::EXDEV
                | libc::ENOSYS
                | libc::EINVAL
                | libc::EBADF
                | libc::EISDIR
                | libc::EPERM
                | libc::EACCES
        )
    )
}

#[cfg(target_os = "linux")]
fn try_ficlonerange(backing: &File, out_file: &File, off: u64, len: u64) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;

    #[repr(C)]
    struct FileCloneRange {
        src_fd: i64,
        src_offset: u64,
        src_length: u64,
        dest_offset: u64,
    }

    // `_IOW(0x94, 13, struct file_clone_range)` from Linux `uapi/linux/fs.h`.
    #[allow(clippy::unnecessary_cast)]
    const FICLONERANGE: libc::Ioctl = 0x4020_940d as libc::Ioctl;

    let range = FileCloneRange {
        src_fd: i64::from(backing.as_raw_fd()),
        src_offset: off,
        src_length: len,
        dest_offset: off,
    };

    loop {
        // SAFETY: `out_file` and `backing` are valid open file descriptors and
        // `range` is a valid initialized `FileCloneRange` struct.
        let rc = unsafe { libc::ioctl(out_file.as_raw_fd(), FICLONERANGE, &raw const range) };
        if rc == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if is_unsupported_fast_copy_error(&err) {
            return Ok(false);
        }
        return Err(err);
    }
}

/// Copies up to `len` bytes from `backing` at `off` into `out_file` at `off`
/// using `copy_file_range`. Returns `(copied_bytes, cfr_supported)`.
#[cfg(target_os = "linux")]
fn try_copy_file_range(
    backing: &File,
    out_file: &File,
    off: u64,
    len: u64,
) -> std::io::Result<(u64, bool)> {
    use std::os::fd::AsRawFd;

    const MAX_CFR_CHUNK: usize = 0x7fff_f000;

    let mut copied_total = 0u64;
    while copied_total < len {
        let cur = off + copied_total;
        let Ok(mut in_off) = libc::off_t::try_from(cur) else {
            return Ok((copied_total, false));
        };
        let mut out_off = in_off;
        let remaining = len - copied_total;
        let chunk = usize::try_from(remaining)
            .unwrap_or(MAX_CFR_CHUNK)
            .min(MAX_CFR_CHUNK);
        // SAFETY: `backing` and `out_file` are valid open file descriptors, and
        // `in_off`/`out_off` point to valid writable `off_t` offsets.
        let rc = unsafe {
            libc::copy_file_range(
                backing.as_raw_fd(),
                &raw mut in_off,
                out_file.as_raw_fd(),
                &raw mut out_off,
                chunk,
                0,
            )
        };
        if rc > 0 {
            copied_total += u64::try_from(rc).unwrap_or(0);
            continue;
        }
        if rc == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "backing snapshot file truncated during copy_file_range",
            ));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if is_unsupported_fast_copy_error(&err) {
            return Ok((copied_total, false));
        }
        return Err(err);
    }
    Ok((copied_total, true))
}

#[cfg(target_os = "linux")]
fn copy_range_userspace(
    backing: &File,
    out_file: &File,
    mut off: u64,
    mut remaining: u64,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    let chunk_cap = MAX_RUN_PAGES * SPARSE_PAGE_SIZE;
    if buf.len() < chunk_cap {
        buf.resize(chunk_cap, 0);
    }
    while remaining > 0 {
        let chunk = usize::try_from(remaining)
            .unwrap_or(chunk_cap)
            .min(chunk_cap);
        let slice = &mut buf[..chunk];
        backing.read_exact_at(slice, off)?;
        out_file.write_all_at(slice, off)?;
        off += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_backing_runs(
    backing_file: &File,
    out_file: &File,
    file_offset: u64,
    backing_runs: &[PageRun],
    exact_extents: bool,
    mut try_reflink: bool,
    mut try_cfr: bool,
) -> std::io::Result<()> {
    if exact_extents {
        let merged = merge_adjacent_runs(file_offset, backing_runs);
        let mut fallback_buf = Vec::new();
        for (off, len) in merged {
            if try_reflink {
                if try_ficlonerange(backing_file, out_file, off, len)? {
                    continue;
                }
                try_reflink = false;
            }
            let mut copied = 0u64;
            if try_cfr {
                let (n, supported) = try_copy_file_range(backing_file, out_file, off, len)?;
                copied = n;
                if !supported {
                    try_cfr = false;
                }
            }
            if copied < len {
                copy_range_userspace(
                    backing_file,
                    out_file,
                    off + copied,
                    len - copied,
                    &mut fallback_buf,
                )?;
            }
        }
        return Ok(());
    }

    // Fallback when SEEK_DATA is unavailable on the backing filesystem:
    // read 1 MiB at a time and skip zero pages so sparse holes are preserved.
    let mut copy_buf = vec![0u8; MAX_RUN_PAGES * SPARSE_PAGE_SIZE];
    for run in backing_runs {
        let run_bytes = run.page_count * SPARSE_PAGE_SIZE;
        let off = file_offset + (run.start_page as u64) * (SPARSE_PAGE_SIZE as u64);
        let slice = &mut copy_buf[..run_bytes];
        backing_file.read_exact_at(slice, off)?;
        let mut sub_nonzero = vec![false; run.page_count];
        for (j, flag) in sub_nonzero.iter_mut().enumerate() {
            let s = j * SPARSE_PAGE_SIZE;
            *flag = !is_zero_page(&slice[s..s + SPARSE_PAGE_SIZE]);
        }
        for sub in coalesce_nonzero_runs(&sub_nonzero) {
            let s = sub.start_page * SPARSE_PAGE_SIZE;
            let e = s + sub.page_count * SPARSE_PAGE_SIZE;
            out_file.write_all_at(&slice[s..e], off + (s as u64))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn write_region_linux_pagemap(
    pagemap: &mut File,
    region_bytes: &[u8],
    page_count: usize,
    file_offset: u64,
    region_len: u64,
    backing: Option<&File>,
    out_file: &File,
) -> Result<bool> {
    const PAGEMAP_PRESENT_OR_SWAPPED: u64 = (1u64 << 63) | (1u64 << 62);
    const BATCH_PAGES: usize = 32_768; // 256 KiB buffer -> 128 MiB guest RAM per read

    let base_addr = region_bytes.as_ptr() as usize;
    if !base_addr.is_multiple_of(SPARSE_PAGE_SIZE) {
        return Ok(false);
    }
    let Some(base_vpn) = (base_addr as u64).checked_div(SPARSE_PAGE_SIZE as u64) else {
        return Ok(false);
    };

    let backing_extents = backing.map(|f| backing_data_extents(f, file_offset, region_len));
    let mut extent_idx: usize = 0;

    let mut is_ram_nonzero = vec![false; page_count];
    let mut from_backing = if backing.is_some() {
        vec![false; page_count]
    } else {
        Vec::new()
    };
    let mut pm_buf = vec![0u8; BATCH_PAGES * 8];

    let mut page_idx = 0usize;
    while page_idx < page_count {
        let count = (page_count - page_idx).min(BATCH_PAGES);
        let byte_len = count * 8;
        let Some(pm_offset) = base_vpn
            .checked_add(page_idx as u64)
            .and_then(|vpn| vpn.checked_mul(8))
        else {
            return Ok(false);
        };
        if pagemap
            .read_exact_at(&mut pm_buf[..byte_len], pm_offset)
            .is_err()
        {
            return Ok(false);
        }

        for (i, chunk) in pm_buf[..byte_len].as_chunks::<8>().0.iter().enumerate() {
            let idx = page_idx + i;
            let entry = u64::from_le_bytes(*chunk);
            if (entry & PAGEMAP_PRESENT_OR_SWAPPED) != 0 {
                let start = idx * SPARSE_PAGE_SIZE;
                is_ram_nonzero[idx] = !is_zero_page(&region_bytes[start..start + SPARSE_PAGE_SIZE]);
            } else if let Some((extents, _)) = backing_extents.as_ref() {
                let page_off = file_offset + (idx as u64) * (SPARSE_PAGE_SIZE as u64);
                let page_end = page_off + (SPARSE_PAGE_SIZE as u64);
                while extent_idx < extents.len() && extents[extent_idx].1 <= page_off {
                    extent_idx += 1;
                }
                if extent_idx < extents.len() && extents[extent_idx].0 < page_end {
                    from_backing[idx] = true;
                }
            }
        }
        page_idx += count;
    }

    for run in coalesce_nonzero_runs(&is_ram_nonzero) {
        let start = run.start_page * SPARSE_PAGE_SIZE;
        let end = start + run.page_count * SPARSE_PAGE_SIZE;
        let off = file_offset + (start as u64);
        out_file.write_all_at(&region_bytes[start..end], off)?;
    }

    if let Some(backing_file) = backing {
        let exact_extents = backing_extents.as_ref().is_some_and(|(_, exact)| *exact);
        let backing_runs = coalesce_nonzero_runs(&from_backing);
        if !backing_runs.is_empty() {
            copy_backing_runs(
                backing_file,
                out_file,
                file_offset,
                &backing_runs,
                exact_extents,
                true,
                true,
            )?;
        }
    }

    Ok(true)
}

/// Validates that a saved `memory.img` file matches `expected_bytes` before
/// private-mmap restore.
///
/// # Errors
/// Returns [`VmmError::Io`] if opening or statting the file fails, or
/// [`VmmError::InvalidConfig`] if the file size does not equal `expected_bytes`.
pub fn open_memory_image_checked(path: &Path, expected_bytes: u64) -> Result<File> {
    let file = File::open(path)?;
    let actual = file.metadata()?.len();
    if actual != expected_bytes {
        return Err(VmmError::InvalidConfig(format!(
            "snapshot memory image size mismatch: expected {expected_bytes} bytes, found {actual}"
        )));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::{Bytes, GuestAddress};

    #[test]
    fn coalesces_runs_and_respects_1mib_cap() {
        let mut pages = vec![false; 600];
        for p in &mut pages[10..270] {
            *p = true; // 260 contiguous pages -> splits into 256 + 4
        }
        pages[500] = true;
        let runs = coalesce_nonzero_runs(&pages);
        assert_eq!(
            runs,
            vec![
                PageRun {
                    start_page: 10,
                    page_count: 256,
                },
                PageRun {
                    start_page: 266,
                    page_count: 4,
                },
                PageRun {
                    start_page: 500,
                    page_count: 1,
                },
            ]
        );
    }

    #[test]
    fn writes_and_reads_back_sparse_memory_image() {
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 64 * 4096)]).unwrap();
        mem.write_slice(&[0xab; 4096], GuestAddress(4 * 4096))
            .unwrap();
        mem.write_slice(&[0xcd; 4096], GuestAddress(5 * 4096))
            .unwrap();
        mem.write_slice(&[0xef; 4096], GuestAddress(60 * 4096))
            .unwrap();

        let path = std::env::temp_dir().join(format!("kumoba-sparse-{}.img", std::process::id()));
        let total = write_sparse_memory(&mem, &path).unwrap();
        assert_eq!(total, 64 * 4096);

        let file = open_memory_image_checked(&path, total).unwrap();
        let mut check = [0u8; 4096];
        file.read_exact_at(&mut check, 0).unwrap();
        assert_eq!(check, [0u8; 4096]);
        file.read_exact_at(&mut check, 4 * 4096).unwrap();
        assert_eq!(check, [0xab; 4096]);
        file.read_exact_at(&mut check, 5 * 4096).unwrap();
        assert_eq!(check, [0xcd; 4096]);
        file.read_exact_at(&mut check, 60 * 4096).unwrap();
        assert_eq!(check, [0xef; 4096]);

        let _ = std::fs::remove_file(&path);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_private_mmap_resnapshot_preserves_untouched_and_modified_pages_even_after_unlink() {
        let pages = 64usize;
        let total_bytes = (pages * 4096) as u64;
        let snap1 =
            std::env::temp_dir().join(format!("kumoba-sparse-snap1-{}.img", std::process::id()));
        let snap2 =
            std::env::temp_dir().join(format!("kumoba-sparse-snap2-{}.img", std::process::id()));

        // 1. Write initial snapshot with pages 3, 10, 40 populated.
        let mem1 = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * 4096)]).unwrap();
        mem1.write_slice(&[0x11; 4096], GuestAddress(3 * 4096))
            .unwrap();
        mem1.write_slice(&[0x22; 4096], GuestAddress(10 * 4096))
            .unwrap();
        mem1.write_slice(&[0x33; 4096], GuestAddress(40 * 4096))
            .unwrap();
        write_sparse_memory(&mem1, &snap1).unwrap();

        // 2. Restore into a fresh GuestMemoryMmap via MAP_PRIVATE, then unlink snap1.
        let mem2 = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * 4096)]).unwrap();
        let backing = open_memory_image_checked(&snap1, total_bytes).unwrap();
        crate::snapshot::map_memory_image_private(&mem2, &backing).unwrap();
        std::fs::remove_file(&snap1).unwrap();

        // 3. Mutate selectively:
        //    - page 3: untouched non-zero from backing (must stay 0x11)
        //    - page 10: overwritten with 0xaa (must become 0xaa)
        //    - page 40: zeroed out (must become 0x00)
        //    - page 50: newly written 0xbb (must become 0xbb)
        //    - page 0, 20: untouched holes (must stay 0x00)
        mem2.write_slice(&[0xaa; 4096], GuestAddress(10 * 4096))
            .unwrap();
        mem2.write_slice(&[0x00; 4096], GuestAddress(40 * 4096))
            .unwrap();
        mem2.write_slice(&[0xbb; 4096], GuestAddress(50 * 4096))
            .unwrap();

        write_sparse_memory_with_options(&mem2, &snap2, Some(&backing), false).unwrap();

        let out = open_memory_image_checked(&snap2, total_bytes).unwrap();
        let mut buf = [0u8; 4096];
        for (idx, expected) in [
            (0usize, 0x00u8),
            (3, 0x11),
            (10, 0xaa),
            (20, 0x00),
            (40, 0x00),
            (50, 0xbb),
        ] {
            out.read_exact_at(&mut buf, (idx * 4096) as u64).unwrap();
            assert_eq!(buf, [expected; 4096], "page {idx} mismatch");
        }
        let _ = std::fs::remove_file(&snap2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pagemap_scan_does_not_fault_untouched_anonymous_pages() {
        let pages = 256usize;
        let mem = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * 4096)]).unwrap();
        mem.write_slice(&[0x77; 4096], GuestAddress(128 * 4096))
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("kumoba-sparse-nofault-{}.img", std::process::id()));
        write_sparse_memory_with_options(&mem, &path, None, false).unwrap();

        // Untouched page 10 must remain non-resident in /proc/self/pagemap.
        if let Some(pagemap) = open_linux_pagemap() {
            let region = mem.iter().next().unwrap();
            let addr = region.as_ptr() as u64 + 10 * 4096;
            let mut raw = [0u8; 8];
            pagemap.read_exact_at(&mut raw, (addr / 4096) * 8).unwrap();
            let entry = u64::from_le_bytes(raw);
            assert_eq!(
                entry & ((1u64 << 63) | (1u64 << 62)),
                0,
                "untouched page 10 should not have been faulted in"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn merge_adjacent_runs_coalesces_beyond_1mib_and_keeps_gaps() {
        let runs = vec![
            PageRun {
                start_page: 0,
                page_count: 256,
            },
            PageRun {
                start_page: 256,
                page_count: 256,
            },
            PageRun {
                start_page: 512,
                page_count: 10,
            },
            PageRun {
                start_page: 600,
                page_count: 4,
            },
        ];
        assert_eq!(
            merge_adjacent_runs(4096, &runs),
            vec![(4096, 522 * 4096), (4096 + 600 * 4096, 4 * 4096),]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fast_backing_copy_matches_userspace_fallback_byte_for_byte_and_preserves_holes() {
        // 8 MiB guest memory with >1 MiB contiguous backing bands + holes + dirty overlays.
        let pages = 2048usize;
        let total_bytes = (pages * SPARSE_PAGE_SIZE) as u64;
        let pid = std::process::id();
        let snap1 = std::env::temp_dir().join(format!("kumoba-sparse-eq-base-{pid}.img"));
        let snap_fast = std::env::temp_dir().join(format!("kumoba-sparse-eq-fast-{pid}.img"));

        let mem1 =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * SPARSE_PAGE_SIZE)]).unwrap();
        // Band 1: pages 16..560 (544 pages = 2.125 MiB -> splits into 3 PageRuns merged into 1 range)
        // Band 2: pages 1200..1500 (300 pages = 1.17 MiB)
        let mut page = [0u8; SPARSE_PAGE_SIZE];
        for p in (16..560).chain(1200..1500) {
            page.fill(u8::try_from((p % 251) + 1).unwrap());
            mem1.write_slice(&page, GuestAddress((p * SPARSE_PAGE_SIZE) as u64))
                .unwrap();
        }
        write_sparse_memory(&mem1, &snap1).unwrap();

        let mem2 =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * SPARSE_PAGE_SIZE)]).unwrap();
        let backing = open_memory_image_checked(&snap1, total_bytes).unwrap();
        crate::snapshot::map_memory_image_private(&mem2, &backing).unwrap();

        // Dirty overlay: overwrite inside band 1, zero-out inside band 1 & 2, write into hole.
        mem2.write_slice(
            &[0xee; SPARSE_PAGE_SIZE],
            GuestAddress((200 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();
        mem2.write_slice(
            &[0x00; SPARSE_PAGE_SIZE],
            GuestAddress((300 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();
        mem2.write_slice(
            &[0x00; SPARSE_PAGE_SIZE],
            GuestAddress((1300 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();
        mem2.write_slice(
            &[0xdd; SPARSE_PAGE_SIZE],
            GuestAddress((900 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();

        // 1. Fast path (FICLONERANGE -> copy_file_range -> userspace fallback).
        write_sparse_memory_with_options(&mem2, &snap_fast, Some(&backing), false).unwrap();

        // 2. Read the true guest RAM bytes through the MAP_PRIVATE mapping (after snap_fast
        //    so snap_fast exercises the non-resident backing path without pre-faulting).
        let mut ref_bytes = vec![0u8; pages * SPARSE_PAGE_SIZE];
        mem2.read_slice(&mut ref_bytes, GuestAddress(0)).unwrap();

        let fast_bytes = std::fs::read(&snap_fast).unwrap();
        assert_eq!(fast_bytes.len(), ref_bytes.len());
        assert_eq!(
            fast_bytes, ref_bytes,
            "fast backing copy diverged from restored guest memory"
        );

        // Verify sparse holes are preserved (pages 0..16, 560..900, 1500..2048 remain unallocated).
        let fast_file = File::open(&snap_fast).unwrap();
        let (extents, exact) = backing_data_extents(&fast_file, 0, total_bytes);
        assert!(exact, "expected SEEK_DATA support on temp filesystem");
        let allocated: u64 = extents.iter().map(|(s, e)| e - s).sum();
        assert!(
            allocated < total_bytes / 2,
            "sparse holes were not preserved: allocated {allocated} of {total_bytes} bytes"
        );

        // 3. Explicitly exercise copy_backing_runs with both fallback modes (exact + non-exact).
        let fallback_exact = std::env::temp_dir().join(format!("kumoba-sparse-eq-fb1-{pid}.img"));
        let fallback_nonexact =
            std::env::temp_dir().join(format!("kumoba-sparse-eq-fb2-{pid}.img"));
        let runs = vec![
            PageRun {
                start_page: 16,
                page_count: 256,
            },
            PageRun {
                start_page: 272,
                page_count: 256,
            },
            PageRun {
                start_page: 528,
                page_count: 32,
            },
        ];
        for (target, exact_mode) in [(&fallback_exact, true), (&fallback_nonexact, false)] {
            let out = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(target)
                .unwrap();
            out.set_len(total_bytes).unwrap();
            copy_backing_runs(&backing, &out, 0, &runs, exact_mode, false, false).unwrap();
            let mut actual = vec![0u8; 544 * SPARSE_PAGE_SIZE];
            let mut expected = vec![0u8; 544 * SPARSE_PAGE_SIZE];
            let check_f = File::open(target).unwrap();
            check_f
                .read_exact_at(&mut actual, (16 * SPARSE_PAGE_SIZE) as u64)
                .unwrap();
            backing
                .read_exact_at(&mut expected, (16 * SPARSE_PAGE_SIZE) as u64)
                .unwrap();
            assert_eq!(actual, expected);
        }

        let _ = std::fs::remove_file(&snap1);
        let _ = std::fs::remove_file(&snap_fast);
        let _ = std::fs::remove_file(&fallback_exact);
        let _ = std::fs::remove_file(&fallback_nonexact);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cross_filesystem_backing_copy_preserves_exact_bytes() {
        let shm_dir = Path::new("/dev/shm");
        if !shm_dir.is_dir() {
            return;
        }
        let pid = std::process::id();
        let src_path = shm_dir.join(format!("kumoba-sparse-xfs-src-{pid}.img"));
        let dst_path = std::env::temp_dir().join(format!("kumoba-sparse-xfs-dst-{pid}.img"));
        let pages = 512usize;
        let total_bytes = (pages * SPARSE_PAGE_SIZE) as u64;

        let mem1 =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * SPARSE_PAGE_SIZE)]).unwrap();
        mem1.write_slice(
            &[0x42; SPARSE_PAGE_SIZE],
            GuestAddress((10 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();
        mem1.write_slice(
            &[0x84; SPARSE_PAGE_SIZE],
            GuestAddress((400 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();
        if write_sparse_memory(&mem1, &src_path).is_err() {
            return;
        }

        let mem2 =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), pages * SPARSE_PAGE_SIZE)]).unwrap();
        let backing = open_memory_image_checked(&src_path, total_bytes).unwrap();
        crate::snapshot::map_memory_image_private(&mem2, &backing).unwrap();
        mem2.write_slice(
            &[0x99; SPARSE_PAGE_SIZE],
            GuestAddress((200 * SPARSE_PAGE_SIZE) as u64),
        )
        .unwrap();

        write_sparse_memory_with_options(&mem2, &dst_path, Some(&backing), false).unwrap();

        let out = open_memory_image_checked(&dst_path, total_bytes).unwrap();
        let mut buf = [0u8; SPARSE_PAGE_SIZE];
        for (idx, expected) in [(0usize, 0x00u8), (10, 0x42), (200, 0x99), (400, 0x84)] {
            out.read_exact_at(&mut buf, (idx * SPARSE_PAGE_SIZE) as u64)
                .unwrap();
            assert_eq!(buf, [expected; SPARSE_PAGE_SIZE], "page {idx} mismatch");
        }

        let _ = std::fs::remove_file(&src_path);
        let _ = std::fs::remove_file(&dst_path);
    }
}

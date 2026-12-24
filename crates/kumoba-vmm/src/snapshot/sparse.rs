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
    let total_bytes: u64 = mem.iter().map(GuestMemoryRegion::len).sum();
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.set_len(total_bytes)?;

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
        file_offset += region_len;
    }

    file.sync_all()?;
    Ok(total_bytes)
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
}

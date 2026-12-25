mod layout;

use layout::{
    CLUSTER, COMPRESSED, COPIED, Damage, ENTRY_BYTES, L2_BYTES, L2_ENTRIES, Layout, MAX_SIZE,
    Mapper, Mapping, OFFSET_MASK, REFBLOCK_ENTRIES, SPARE_DATA_FACTOR,
};
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub(crate) const BASE_FILE: &str = "base.raw";
pub(crate) const LAYER_FILE: &str = "root.qcow2";

const CLUSTER_BITS: u32 = 16;
const REFCOUNT_ORDER: u32 = 4;
const MAGIC: u32 = 0x5146_49fb;
const HEADER_LENGTH: u32 = 104;
const BACKING_FORMAT_EXTENSION: u32 = 0xe279_2aca;
const BACKING_NAME_OFFSET: u64 = 128;

const _: () = assert!(
    CLUSTER == 1 << CLUSTER_BITS
        && L2_ENTRIES == CLUSTER / ENTRY_BYTES
        && L2_BYTES == CLUSTER * L2_ENTRIES
        && REFBLOCK_ENTRIES == CLUSTER / ((1 << REFCOUNT_ORDER) / 8)
        && COPIED == 1 << 63
        && COMPRESSED == 1 << 62
        && MAX_SIZE == (OFFSET_MASK & !(CLUSTER - 1)) / SPARE_DATA_FACTOR
);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Repair {
    pub leaked: u64,
    pub missing: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("sandbox disk layer is damaged: {}", message.into()),
    )
}

fn index(value: u64) -> io::Result<usize> {
    usize::try_from(value).map_err(|_| invalid("layer is too large for this host"))
}

impl Layout {
    fn refblock(&self, index: u64) -> u64 {
        self.reftable() + self.reftable_clusters + index
    }
    fn l2(&self, index: u64) -> u64 {
        self.l1() + self.l1_clusters + index
    }

    fn header(&self) -> io::Result<Vec<u8>> {
        let mut header = Vec::with_capacity(index(BACKING_NAME_OFFSET)? + BASE_FILE.len());
        let push32 =
            |header: &mut Vec<u8>, value: u32| header.extend_from_slice(&value.to_be_bytes());
        let push64 =
            |header: &mut Vec<u8>, value: u64| header.extend_from_slice(&value.to_be_bytes());
        let name = u32::try_from(BASE_FILE.len()).map_err(|_| invalid("base name"))?;
        let l1_entries = u32::try_from(self.l1_entries).map_err(|_| invalid("L1 table size"))?;
        let reftable_clusters =
            u32::try_from(self.reftable_clusters).map_err(|_| invalid("refcount table size"))?;
        push32(&mut header, MAGIC);
        push32(&mut header, 3);
        push64(&mut header, BACKING_NAME_OFFSET);
        push32(&mut header, name);
        push32(&mut header, CLUSTER_BITS);
        push64(&mut header, self.size);
        push32(&mut header, 0);
        push32(&mut header, l1_entries);
        push64(&mut header, self.l1() * CLUSTER);
        push64(&mut header, self.reftable() * CLUSTER);
        push32(&mut header, reftable_clusters);
        push32(&mut header, 0);
        push64(&mut header, 0);
        push64(&mut header, 0);
        push64(&mut header, 0);
        push64(&mut header, 0);
        push32(&mut header, REFCOUNT_ORDER);
        push32(&mut header, HEADER_LENGTH);
        push32(&mut header, BACKING_FORMAT_EXTENSION);
        push32(&mut header, 3);
        header.extend_from_slice(b"raw\0\0\0\0\0");
        push64(&mut header, 0);
        header.extend_from_slice(BASE_FILE.as_bytes());
        Ok(header)
    }

    fn reftable_bytes(&self) -> Vec<u8> {
        (0..self.refblocks)
            .flat_map(|index| (self.refblock(index) * CLUSTER).to_be_bytes())
            .collect()
    }

    fn l1_bytes(&self) -> Vec<u8> {
        (0..self.l1_entries)
            .flat_map(|index| ((self.l2(index) * CLUSTER) | COPIED).to_be_bytes())
            .collect()
    }

    fn read(file: &File) -> io::Result<Self> {
        let mut fixed = [0u8; 32];
        file.read_exact_at(&mut fixed, 0)
            .map_err(|_| invalid("header is truncated"))?;
        let size = u64::from_be_bytes(fixed[24..32].try_into().expect("eight bytes"));
        let layout = Self::for_size(size).ok_or_else(|| invalid("unexpected disk size"))?;
        let padded = |mut bytes: Vec<u8>, clusters: u64| -> io::Result<Vec<u8>> {
            bytes.resize(index(clusters * CLUSTER)?, 0);
            Ok(bytes)
        };
        for (offset, expected) in [
            (0, layout.header()?),
            (
                layout.reftable() * CLUSTER,
                padded(layout.reftable_bytes(), layout.reftable_clusters)?,
            ),
            (
                layout.l1() * CLUSTER,
                padded(layout.l1_bytes(), layout.l1_clusters)?,
            ),
        ] {
            let mut actual = vec![0u8; expected.len()];
            file.read_exact_at(&mut actual, offset)
                .map_err(|_| invalid("metadata is truncated"))?;
            if actual != expected {
                return Err(invalid("metadata is not the layout kumoba wrote"));
            }
        }
        Ok(layout)
    }

    fn l2_entries(&self, file: &File, table: u64) -> io::Result<Vec<u64>> {
        let mut bytes = vec![0u8; index(CLUSTER)?];
        let read = read_full_at(file, &mut bytes, self.l2(table) * CLUSTER)?;
        bytes[read..].fill(0);
        Ok(bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|entry| u64::from_be_bytes(*entry))
            .collect())
    }

    fn mapper(&self, file: &File) -> io::Result<Mapper> {
        let mut mapper =
            Mapper::new(*self).ok_or_else(|| invalid("layer is too large for this host"))?;
        for table in 0..self.l1_entries {
            mapper = mapper
                .table(&self.l2_entries(file, table)?)
                .map_err(damaged)?;
        }
        Ok(mapper)
    }

    fn refcounts(&self, file: &File) -> io::Result<Vec<u16>> {
        let mut counts = Vec::with_capacity(index(self.covered_clusters())?);
        let mut bytes = vec![0u8; index(CLUSTER)?];
        for block in 0..self.refblocks {
            let read = read_full_at(file, &mut bytes, self.refblock(block) * CLUSTER)?;
            bytes[read..].fill(0);
            counts.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|count| u16::from_be_bytes(*count)),
            );
        }
        Ok(counts)
    }
}

fn damaged(damage: Damage) -> io::Error {
    invalid(match damage {
        Damage::BeyondDisk => "a mapping lies beyond the disk size",
        Damage::Compressed => "compressed clusters are not supported",
        Damage::Reserved => "a mapping has reserved bits set",
        Damage::Unaligned => "a mapping is not cluster aligned",
        Damage::OutsideData => "a mapping points outside the data area",
        Damage::Shared => "two mappings share one cluster",
    })
}

fn read_full_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buffer.len() {
        let read = file.read_at(&mut buffer[done..], offset + done as u64)?;
        if read == 0 {
            break;
        }
        done += read;
    }
    Ok(done)
}

fn write_refcounts_if_changed(
    file: &File,
    layout: &Layout,
    existing: Option<&[u16]>,
    counts: &[u16],
) -> io::Result<()> {
    let chunk_len = index(REFBLOCK_ENTRIES)?;
    for (block, entries) in (0u64..).zip(counts.chunks(chunk_len)) {
        if let Some(prev) = existing {
            let start = usize::try_from(block)
                .unwrap_or(usize::MAX)
                .saturating_mul(chunk_len);
            let prev_chunk = prev.get(start..start + entries.len());
            if prev_chunk == Some(entries) {
                continue;
            }
        } else if entries.iter().all(|&count| count == 0) {
            continue;
        }
        let bytes: Vec<u8> = entries
            .iter()
            .flat_map(|count| count.to_be_bytes())
            .collect();
        file.write_all_at(&bytes, layout.refblock(block) * CLUSTER)?;
    }
    Ok(())
}

pub(crate) fn create(path: &Path, size: u64) -> io::Result<()> {
    let layout = Layout::for_size(size).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a disk layer cannot cover a {size}-byte image"),
        )
    })?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_len(layout.metadata_clusters() * CLUSTER)?;
    file.write_all_at(&layout.header()?, 0)?;
    file.write_all_at(&layout.reftable_bytes(), layout.reftable() * CLUSTER)?;
    file.write_all_at(&layout.l1_bytes(), layout.l1() * CLUSTER)?;
    let mut counts = vec![0u16; index(layout.covered_clusters())?];
    counts[..index(layout.metadata_clusters())?].fill(1);
    write_refcounts_if_changed(&file, &layout, None, &counts)?;
    file.sync_all()
}

fn check_base(layout: &Layout, base: &Path) -> io::Result<()> {
    if std::fs::metadata(base)?.len() != layout.size {
        return Err(invalid("the base no longer matches the layer"));
    }
    Ok(())
}

pub(crate) fn repair(path: &Path, base: &Path) -> io::Result<Repair> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let layout = Layout::read(&file)?;
    check_base(&layout, base)?;
    let (counts, live) = layout.mapper(&file)?.refcounts();
    let existing = layout.refcounts(&file)?;
    let mut repair = Repair::default();
    for (found, wanted) in existing.iter().zip(&counts) {
        match (*found, *wanted) {
            (0, 1) => repair.missing += 1,
            (found, 0) if found != 0 => repair.leaked += 1,
            _ => {}
        }
    }
    write_refcounts_if_changed(&file, &layout, Some(&existing), &counts)?;
    file.set_len(live)?;
    file.sync_all()?;
    Ok(repair)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Layer(u64),
    Base,
}

pub(crate) fn sources(layer: &Path, base: &Path) -> io::Result<Vec<(u64, u64, Source)>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(layer)?;
    let layout = Layout::read(&file)?;
    let mut mappings = layout.mapper(&file)?.mappings.into_iter().peekable();
    check_base(&layout, base)?;
    let mut runs: Vec<(u64, u64, Source)> = Vec::new();
    for guest in 0..layout.guest_clusters() {
        let (offset, length) = layout.extent(guest);
        let source = match mappings.next_if(|(mapped, _)| *mapped == guest) {
            Some((_, Mapping::Data(host))) => Some(Source::Layer(host * CLUSTER)),
            Some((_, Mapping::Zero | Mapping::ZeroAt(_))) => None,
            None => Some(Source::Base),
        };
        let Some(source) = source else {
            continue;
        };
        if let Some((start, run, last)) = runs.last_mut()
            && *start + *run == offset
            && match (*last, source) {
                (Source::Base, Source::Base) => true,
                (Source::Layer(at), Source::Layer(next)) => at + *run == next,
                _ => false,
            }
        {
            *run += length;
            continue;
        }
        runs.push((offset, length, source));
    }
    Ok(runs)
}

#[cfg(target_os = "linux")]
fn punch_hole(file: &File, offset: u64, length: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let (Ok(offset), Ok(length)) = (libc::off_t::try_from(offset), libc::off_t::try_from(length))
    else {
        return Ok(false);
    };
    loop {
        // SAFETY: `file` is a valid open file descriptor and `offset`/`length` are valid `off_t` values.
        let rc = unsafe {
            libc::fallocate(
                file.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset,
                length,
            )
        };
        if rc == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => return Ok(false),
            _ => return Err(error),
        }
    }
}

#[cfg(target_os = "macos")]
fn punch_hole(file: &File, offset: u64, length: u64) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let (Ok(offset), Ok(length)) = (libc::off_t::try_from(offset), libc::off_t::try_from(length))
    else {
        return Ok(false);
    };
    loop {
        let mut punch = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: offset,
            fp_length: length,
        };
        // SAFETY: `file` is a valid open file descriptor and `punch` points to a valid `fpunchhole_t`.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw mut punch) };
        if rc == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {
                return Ok(false);
            }
            _ => return Err(error),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn punch_hole(_file: &File, _offset: u64, _length: u64) -> io::Result<bool> {
    Ok(false)
}

fn write_zeroes(
    file: &File,
    offset: u64,
    length: u64,
    zeroes: &mut Option<Vec<u8>>,
) -> io::Result<()> {
    let chunk_len = index(CLUSTER)?;
    let buf = zeroes.get_or_insert_with(|| vec![0u8; chunk_len]);
    let mut done = 0u64;
    while done < length {
        let step = usize::try_from((length - done).min(CLUSTER)).expect("cluster fits");
        file.write_all_at(&buf[..step], offset + done)?;
        done += step as u64;
    }
    Ok(())
}

fn clear_zero_run(
    file: &File,
    offset: u64,
    length: u64,
    can_punch: &mut bool,
    zeroes: &mut Option<Vec<u8>>,
) -> io::Result<()> {
    if length == 0 {
        return Ok(());
    }
    let aligned = length - (length % CLUSTER);
    let tail = length % CLUSTER;
    if aligned > 0 {
        if *can_punch && punch_hole(file, offset, aligned)? {
            // Punched hole keeps the cluster-aligned zero run sparse on disk.
        } else {
            *can_punch = false;
            write_zeroes(file, offset, aligned, zeroes)?;
        }
    }
    if tail > 0 {
        write_zeroes(file, offset + aligned, tail, zeroes)?;
    }
    Ok(())
}

pub(crate) fn flatten(
    layer: &Path,
    base: &Path,
    target: &Path,
    copy: impl FnOnce(&Path, &Path) -> crate::Result<u64>,
) -> crate::Result<()> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(layer)?;
    let layout = Layout::read(&source)?;
    let mappings = layout.mapper(&source)?.mappings;
    check_base(&layout, base)?;
    copy(base, target)?;
    std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600))?;
    let output = OpenOptions::new().write(true).open(target)?;
    let mut buffer = vec![0u8; index(CLUSTER)?];
    let mut zeroes = None;
    let mut can_punch = true;
    let mut zero_run: Option<(u64, u64)> = None;
    for (guest, mapping) in mappings {
        let (offset, length) = layout.extent(guest);
        match mapping {
            Mapping::Data(host) => {
                if let Some((start, run_len)) = zero_run.take() {
                    clear_zero_run(&output, start, run_len, &mut can_punch, &mut zeroes)?;
                }
                let length = index(length)?;
                if read_full_at(&source, &mut buffer[..length], host * CLUSTER)? < length {
                    return Err(invalid("a data cluster is truncated").into());
                }
                output.write_all_at(&buffer[..length], offset)?;
            }
            Mapping::Zero | Mapping::ZeroAt(_) => {
                if let Some((start, run_len)) = &mut zero_run
                    && *start + *run_len == offset
                {
                    *run_len += length;
                } else {
                    if let Some((start, run_len)) = zero_run.take() {
                        clear_zero_run(&output, start, run_len, &mut can_punch, &mut zeroes)?;
                    }
                    zero_run = Some((offset, length));
                }
            }
        }
    }
    if let Some((start, run_len)) = zero_run {
        clear_zero_run(&output, start, run_len, &mut can_punch, &mut zeroes)?;
    }
    output.set_len(layout.size)?;
    // Caller syncs `target` durably before publishing.
    Ok(())
}

#[cfg(test)]
mod tests;

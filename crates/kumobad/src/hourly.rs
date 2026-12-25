use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    ops::ControlFlow,
    os::unix::fs::{FileExt, MetadataExt},
    path::PathBuf,
    sync::Mutex,
    time::Duration,
};

pub const HOUR_MS: u64 = 3_600_000;

pub fn hour_of(ms: u64) -> u64 {
    ms / HOUR_MS * HOUR_MS
}

pub fn cutoff(now_ms: u64, retention: Duration) -> u64 {
    now_ms.saturating_sub(u64::try_from(retention.as_millis()).unwrap_or(u64::MAX))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    pub hour: u64,
    pub line: u64,
}

impl Cursor {
    pub fn parse(value: &str) -> Option<Self> {
        let (hour, line) = value.split_once(':')?;
        Some(Self {
            hour: hour.parse().ok()?,
            line: line.parse().ok()?,
        })
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.hour, self.line)
    }
}

#[cfg(test)]
pub struct Scan<T> {
    pub items: Vec<T>,
    pub truncated: bool,
    pub last: Option<Cursor>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    Buffered,
    Synced,
}

struct Writer {
    open: Option<(u64, File)>,
    newest: u64,
}

// Keep recent page boundaries and occasional intermediate offsets across all
// hours. Eviction and restart just mean counting lines from an earlier point.
const MAX_CHECKPOINTS: usize = 512;
const CHECKPOINT_INTERVAL: u64 = 1024;

struct Checkpoint {
    hour: u64,
    dev: u64,
    ino: u64,
    next_line: u64,
    offset: u64,
}

pub struct HourlyLog {
    dir: PathBuf,
    durability: Durability,
    writer: Mutex<Writer>,
    checkpoints: Mutex<VecDeque<Checkpoint>>,
    #[cfg(test)]
    bytes_read: std::sync::atomic::AtomicU64,
}

fn terminate(file: &File) -> std::io::Result<()> {
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(());
    }
    let mut last = [0u8; 1];
    file.read_exact_at(&mut last, length - 1)?;
    if last[0] != b'\n' {
        (&*file).write_all(b"\n")?;
    }
    Ok(())
}

impl HourlyLog {
    pub fn open(dir: PathBuf, durability: Durability) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let log = Self {
            dir,
            durability,
            checkpoints: Mutex::default(),
            #[cfg(test)]
            bytes_read: std::sync::atomic::AtomicU64::default(),
            writer: Mutex::new(Writer {
                open: None,
                newest: 0,
            }),
        };
        let newest = log.hours()?.last().copied().unwrap_or(0);
        log.lock().newest = newest;
        Ok(log)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Writer> {
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn file_for(&self, hour: u64) -> PathBuf {
        self.dir.join(format!("{hour}.jsonl"))
    }

    pub fn append<T: Serialize>(&self, hour: u64, value: &T) -> std::io::Result<()> {
        self.write(|_| hour, value)
    }

    pub fn append_in_order<T: Serialize>(&self, now_ms: u64, value: &T) -> std::io::Result<()> {
        self.write(|newest| hour_of(now_ms).max(newest), value)
    }

    fn open_hour<'a>(&self, writer: &'a mut Writer, hour: u64) -> std::io::Result<&'a mut File> {
        if writer.open.as_ref().is_none_or(|(open, _)| *open != hour) {
            writer.open = None;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .read(true)
                .open(self.file_for(hour))?;
            terminate(&file)?;
            if self.durability == Durability::Synced {
                File::open(&self.dir)?.sync_all()?;
            }
            writer.open = Some((hour, file));
        }
        writer.newest = writer.newest.max(hour);
        let (_, file) = writer.open.as_mut().expect("opened above");
        Ok(file)
    }

    fn write<T: Serialize>(&self, hour: impl FnOnce(u64) -> u64, value: &T) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut writer = self.lock();
        let hour = hour(writer.newest);
        let file = self.open_hour(&mut writer, hour)?;
        let written = file.write_all(&line).and_then(|()| match self.durability {
            Durability::Synced => file.sync_data(),
            Durability::Buffered => Ok(()),
        });
        if written.is_err() {
            writer.open = None;
        }
        written
    }

    pub fn append_batch_in_order(&self, items: &[(u64, Vec<u8>)]) -> std::io::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut writer = self.lock();
        let mut index = 0;
        let mut scratch = Vec::new();
        while index < items.len() {
            let hour = hour_of(items[index].0).max(writer.newest);
            let mut end = index + 1;
            while end < items.len() && hour_of(items[end].0).max(hour) == hour {
                end += 1;
            }
            let file = self.open_hour(&mut writer, hour)?;
            let slice = if end - index == 1 {
                items[index].1.as_slice()
            } else {
                let total: usize = items[index..end].iter().map(|(_, line)| line.len()).sum();
                scratch.clear();
                scratch.reserve(total);
                for (_, line) in &items[index..end] {
                    scratch.extend_from_slice(line);
                }
                scratch.as_slice()
            };
            let written = file.write_all(slice).and_then(|()| match self.durability {
                Durability::Synced => file.sync_data(),
                Durability::Buffered => Ok(()),
            });
            if written.is_err() {
                writer.open = None;
                return written;
            }
            index = end;
        }
        Ok(())
    }

    pub fn hours(&self) -> std::io::Result<Vec<u64>> {
        let mut hours = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            if let Some(hour) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".jsonl"))
                .and_then(|stem| stem.parse().ok())
            {
                hours.push(hour);
            }
        }
        hours.sort_unstable();
        Ok(hours)
    }

    fn checkpoints(&self) -> std::sync::MutexGuard<'_, VecDeque<Checkpoint>> {
        self.checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn resume(&self, file: &File, hour: u64, target: u64) -> std::io::Result<(u64, u64)> {
        if target == 0 {
            return Ok((0, 0));
        }
        let mut points = self.checkpoints();
        let meta = file.metadata()?;
        let same_file =
            |p: &Checkpoint| p.hour == hour && p.dev == meta.dev() && p.ino == meta.ino();
        // Our files are append-only. If one shrank, discard its whole index.
        if points.iter().any(|p| same_file(p) && p.offset > meta.len()) {
            points.retain(|p| !same_file(p));
        }
        Ok(points
            .iter()
            .filter(|p| same_file(p) && p.next_line <= target)
            .max_by_key(|p| p.next_line)
            .map_or((0, 0), |p| (p.next_line, p.offset)))
    }

    fn remember(&self, file: &File, hour: u64, next_line: u64, offset: u64) {
        let mut points = self.checkpoints();
        // Check while holding the lock so a reader finishing after prune
        // cannot put offsets for the unlinked file back in the cache.
        let Ok(meta) = file.metadata() else { return };
        if meta.nlink() == 0 || offset > meta.len() {
            return;
        }
        if points.len() == MAX_CHECKPOINTS {
            points.pop_front();
        }
        points.push_back(Checkpoint {
            hour,
            dev: meta.dev(),
            ino: meta.ino(),
            next_line,
            offset,
        });
    }

    pub fn visit_raw(
        &self,
        cursor: Option<Cursor>,
        wanted_hour: impl Fn(u64) -> bool,
        mut visit: impl FnMut(Cursor, &[u8]) -> ControlFlow<()>,
    ) -> std::io::Result<()> {
        for hour in self.hours()? {
            if !wanted_hour(hour) || cursor.is_some_and(|cursor| hour < cursor.hour) {
                continue;
            }
            let mut file = match File::open(self.file_for(hour)) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let target = cursor
                .filter(|c| c.hour == hour)
                .map_or(0, |c| c.line.saturating_add(1));
            let (start, mut offset) = self.resume(&file, hour, target)?;
            if offset != 0 {
                file.seek(SeekFrom::Start(offset))?;
            }
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            let mut index = start;
            // The offset always points to the start of the next unconsumed
            // line, including a partial tail or the next page's lookahead.
            let stopped = loop {
                line.clear();
                let bytes = reader.read_until(b'\n', &mut line)? as u64;
                #[cfg(test)]
                self.bytes_read
                    .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
                if line.last() != Some(&b'\n') {
                    break false;
                }
                if index >= target && visit(Cursor { hour, line: index }, &line).is_break() {
                    break true;
                }
                offset += bytes;
                index += 1;
                if index.is_multiple_of(CHECKPOINT_INTERVAL) {
                    self.remember(reader.get_ref(), hour, index, offset);
                }
            };
            if index != start && !index.is_multiple_of(CHECKPOINT_INTERVAL) {
                self.remember(reader.get_ref(), hour, index, offset);
            }
            if stopped {
                return Ok(());
            }
        }
        Ok(())
    }

    pub fn visit<T: DeserializeOwned>(
        &self,
        cursor: Option<Cursor>,
        wanted_hour: impl Fn(u64) -> bool,
        mut visit: impl FnMut(Cursor, Option<T>) -> ControlFlow<()>,
    ) -> std::io::Result<()> {
        self.visit_raw(cursor, wanted_hour, |position, line| {
            let item = serde_json::from_slice::<T>(line).ok();
            visit(position, item)
        })
    }

    #[cfg(test)]
    pub fn scan<T: DeserializeOwned>(
        &self,
        cursor: Option<Cursor>,
        limit: usize,
        wanted_hour: impl Fn(u64) -> bool,
        keep: impl Fn(&T) -> bool,
    ) -> std::io::Result<Scan<T>> {
        let mut items = Vec::new();
        let mut last = cursor;
        let mut truncated = false;
        self.visit::<T>(cursor, wanted_hour, |position, item| {
            if let Some(item) = item.filter(|item| keep(item)) {
                if items.len() >= limit {
                    truncated = true;
                    return ControlFlow::Break(());
                }
                items.push(item);
            }
            last = Some(position);
            ControlFlow::Continue(())
        })?;
        Ok(Scan {
            items,
            truncated,
            last,
        })
    }

    pub fn last_position(&self, hour: u64) -> std::io::Result<Option<Cursor>> {
        let mut file = match File::open(self.file_for(hour)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let (mut lines, offset) = self.resume(&file, hour, u64::MAX)?;
        if offset != 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let read = std::io::Read::read(&mut file, &mut buf)?;
            if read == 0 {
                break;
            }
            #[cfg(test)]
            self.bytes_read
                .fetch_add(read as u64, std::sync::atomic::Ordering::Relaxed);
            lines += buf[..read]
                .iter()
                .fold(0u64, |acc, &byte| acc + u64::from(byte == b'\n'));
        }
        Ok(lines.checked_sub(1).map(|line| Cursor { hour, line }))
    }

    pub fn expired(&self, now_ms: u64, retention: Duration) -> std::io::Result<Vec<u64>> {
        let cutoff = cutoff(now_ms, retention);
        Ok(self
            .hours()?
            .into_iter()
            .filter(|hour| hour + HOUR_MS <= cutoff)
            .collect())
    }

    pub fn prune(&self, now_ms: u64, retention: Duration) -> std::io::Result<usize> {
        let cutoff = cutoff(now_ms, retention);
        let mut removed = 0;
        for hour in self.expired(now_ms, retention)? {
            std::fs::remove_file(self.file_for(hour))?;
            self.checkpoints().retain(|p| p.hour != hour);
            removed += 1;
        }
        let mut writer = self.lock();
        if writer
            .open
            .as_ref()
            .is_some_and(|(hour, _)| hour + HOUR_MS <= cutoff)
        {
            writer.open = None;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(log: &HourlyLog, cursor: Option<Cursor>) -> (Vec<u64>, Option<Cursor>) {
        let scan = log.scan::<u64>(cursor, 100, |_| true, |_| true).unwrap();
        (scan.items, scan.last)
    }

    #[test]
    fn paging_reads_each_line_once_except_for_lookahead_and_idle_polls_read_nothing() {
        use std::sync::atomic::Ordering;

        const ROWS: usize = 80_000;
        const PAGE: usize = 500;
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        let row = format!("\"{}\"\n", "x".repeat(253));
        std::fs::write(log.file_for(HOUR_MS), row.repeat(ROWS)).unwrap();

        let page = |cursor| {
            log.scan::<serde::de::IgnoredAny>(cursor, PAGE, |_| true, |_| true)
                .unwrap()
        };
        let mut cursor = None;
        for end in (PAGE..=ROWS).step_by(PAGE) {
            let scan = page(cursor);
            assert_eq!(scan.items.len(), PAGE);
            assert_eq!(scan.truncated, end < ROWS);
            assert_eq!(scan.last.unwrap().line, end as u64 - 1);
            cursor = scan.last;
        }
        let drained = log.bytes_read.load(Ordering::Relaxed);
        assert_eq!(drained, ((ROWS + ROWS / PAGE - 1) * row.len()) as u64);
        for _ in 0..20 {
            let scan = page(cursor);
            assert_eq!(scan.items.len(), 0);
            assert_eq!(scan.last, cursor);
        }
        assert_eq!(log.bytes_read.load(Ordering::Relaxed), drained);
    }

    #[test]
    fn old_cursors_still_work_after_checkpoint_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        std::fs::write(log.file_for(HOUR_MS), "1\n".repeat(MAX_CHECKPOINTS + 2)).unwrap();
        let mut cursor = None;
        for _ in 0..MAX_CHECKPOINTS + 2 {
            cursor = log.scan::<u64>(cursor, 1, |_| true, |_| true).unwrap().last;
        }
        assert_eq!(log.checkpoints().len(), MAX_CHECKPOINTS);
        let first = Cursor {
            hour: HOUR_MS,
            line: 0,
        };
        let next = log.scan::<u64>(Some(first), 1, |_| true, |_| true).unwrap();
        assert_eq!(next.last.unwrap().line, 1);
    }

    #[test]
    fn a_partial_tail_resumes_at_its_start_after_filtered_and_malformed_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        let path = log.file_for(HOUR_MS);
        std::fs::write(&path, b"1\nbad\n22\n333\n4").unwrap();
        let first = log.scan::<u64>(None, 1, |_| true, |n| n % 2 == 1).unwrap();
        assert_eq!(first.items, [1]);
        assert_eq!(first.last.unwrap().line, 2);
        let (rest, last) = lines(&log, first.last);
        assert_eq!(rest, [333]);
        assert_eq!(last.unwrap().line, 3);
        assert_eq!(lines(&log, last), (vec![], last));
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"4\n")
            .unwrap();
        assert_eq!(lines(&log, last).0, [44]);
    }

    #[test]
    fn pruning_during_a_visit_cannot_repopulate_the_index_for_a_recreated_hour() {
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        log.append(HOUR_MS, &111).unwrap();
        log.append(HOUR_MS, &222).unwrap();
        let first = log.scan::<u64>(None, 1, |_| true, |_| true).unwrap();
        log.visit::<u64>(
            first.last,
            |_| true,
            |_, item| {
                assert_eq!(item, Some(222));
                log.prune(2 * HOUR_MS, Duration::ZERO).unwrap();
                log.append(HOUR_MS, &1).unwrap();
                log.append(HOUR_MS, &23456).unwrap();
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        assert!(log.checkpoints().is_empty());
        assert_eq!(lines(&log, first.last).0, [23456]);
    }

    #[test]
    fn a_torn_last_line_is_not_read_and_is_sealed_before_the_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let log = HourlyLog::open(path.clone(), Durability::Synced).unwrap();
        log.append(HOUR_MS, &1u64).unwrap();
        let file = path.join(format!("{HOUR_MS}.jsonl"));
        let mut torn = OpenOptions::new().append(true).open(&file).unwrap();
        torn.write_all(b"[2,").unwrap();
        let (items, last) = lines(&log, None);
        assert_eq!(items, [1]);
        assert_eq!(
            last,
            Some(Cursor {
                hour: HOUR_MS,
                line: 0
            })
        );

        let reopened = HourlyLog::open(path, Durability::Synced).unwrap();
        reopened.append(HOUR_MS, &3u64).unwrap();
        let (items, last) = lines(&reopened, last);
        assert_eq!(items, [3]);
        assert_eq!(
            last,
            Some(Cursor {
                hour: HOUR_MS,
                line: 2
            })
        );
        assert_eq!(std::fs::read_to_string(file).unwrap(), "1\n[2,\n3\n");
    }

    #[test]
    fn appends_in_order_never_go_back_to_an_older_hour() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let log = HourlyLog::open(path.clone(), Durability::Buffered).unwrap();
        log.append_in_order(5 * HOUR_MS + 1, &1u64).unwrap();
        log.append_in_order(4 * HOUR_MS, &2u64).unwrap();
        assert_eq!(log.hours().unwrap(), [5 * HOUR_MS]);
        let reopened = HourlyLog::open(path, Durability::Buffered).unwrap();
        reopened.append_in_order(3 * HOUR_MS, &3u64).unwrap();
        reopened.append_in_order(6 * HOUR_MS, &4u64).unwrap();
        assert_eq!(reopened.hours().unwrap(), [5 * HOUR_MS, 6 * HOUR_MS]);
        assert_eq!(lines(&reopened, None).0, [1, 2, 3, 4]);
    }

    #[test]
    fn a_cursor_into_a_pruned_hour_resumes_at_the_oldest_kept_one() {
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        log.append(HOUR_MS, &1u64).unwrap();
        log.append(10 * HOUR_MS, &2u64).unwrap();
        let first = Cursor {
            hour: HOUR_MS,
            line: 0,
        };
        assert_eq!(
            log.prune(10 * HOUR_MS, Duration::from_secs(3600)).unwrap(),
            1
        );
        assert_eq!(lines(&log, Some(first)).0, [2]);
    }

    #[test]
    fn last_position_counts_complete_lines_with_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let log = HourlyLog::open(dir.path().join("log"), Durability::Buffered).unwrap();
        assert_eq!(log.last_position(HOUR_MS).unwrap(), None);
        let path = log.file_for(HOUR_MS);
        std::fs::write(&path, b"partial-without-newline").unwrap();
        assert_eq!(log.last_position(HOUR_MS).unwrap(), None);
        let mut content = String::new();
        for i in 0..2_500u64 {
            let _ = std::fmt::Write::write_fmt(&mut content, format_args!("{i}\n"));
        }
        content.push_str("partial");
        std::fs::write(&path, content).unwrap();
        // Cold count without checkpoints
        assert_eq!(
            log.last_position(HOUR_MS).unwrap(),
            Some(Cursor {
                hour: HOUR_MS,
                line: 2_499
            })
        );
        // Warm count after scanning populates checkpoints
        let _ = log.scan::<u64>(None, 1_500, |_| true, |_| true).unwrap();
        assert_eq!(
            log.last_position(HOUR_MS).unwrap(),
            Some(Cursor {
                hour: HOUR_MS,
                line: 2_499
            })
        );
    }
}

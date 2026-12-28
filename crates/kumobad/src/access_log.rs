pub use crate::hourly::Cursor;
use crate::hourly::{Durability, HOUR_MS, HourlyLog, hour_of};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    ops::ControlFlow,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const RETENTION: Duration = Duration::from_hours(72);
pub const MAX_QUERY: usize = 50_000;
pub const MAX_PER_SANDBOX_HOUR: u64 = 10_000;
pub const DROPPED_MARKER_INTERVAL: u64 = 1_000;
const BLOCK_LINES: u64 = 1024;

#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if requires &T
fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccessEntry {
    pub sandbox_id: String,
    pub labels: BTreeMap<String, String>,
    pub host: String,
    pub port: u16,
    pub decision: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub started_at_ms: u64,
    pub completed_at_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AccessEntry {
    pub fn dropped_marker(
        sandbox_id: String,
        labels: BTreeMap<String, String>,
        now_ms: u64,
        dropped: u64,
    ) -> Self {
        Self {
            sandbox_id,
            labels,
            host: String::new(),
            port: 0,
            decision: "dropped".to_string(),
            bytes_in: 0,
            bytes_out: 0,
            started_at_ms: now_ms,
            completed_at_ms: now_ms,
            dropped,
            route: None,
            reason: None,
        }
    }

    pub fn new(
        sandbox_id: String,
        labels: BTreeMap<String, String>,
        record: kumoba::AccessRecord,
    ) -> Self {
        Self {
            sandbox_id,
            labels,
            host: record.host,
            port: record.port,
            decision: match record.decision {
                kumoba::AccessDecision::Allowed => "allowed",
                kumoba::AccessDecision::Denied => "denied",
                kumoba::AccessDecision::Failed => "failed",
                kumoba::AccessDecision::Revoked => "revoked",
                kumoba::AccessDecision::Reset => "reset",
            }
            .to_string(),
            bytes_in: record.bytes_in,
            bytes_out: record.bytes_out,
            started_at_ms: epoch_ms(record.started),
            completed_at_ms: epoch_ms(record.completed),
            dropped: 0,
            route: record.route,
            reason: record.reason,
        }
    }
}

pub(crate) fn epoch_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |duration| {
        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
    })
}

#[derive(Clone, Copy)]
struct Block {
    start_line: u64,
    end_line: u64,
    start_offset: u64,
    min_ts: u64,
    max_ts: u64,
}

#[derive(Clone)]
struct HourIndex {
    dev: u64,
    ino: u64,
    indexed_len: u64,
    indexed_lines: u64,
    blocks: Vec<Block>,
}

struct BlockUpdate {
    base_len: u64,
    base_lines: u64,
    new_blocks: Vec<Block>,
    new_len: u64,
    new_lines: u64,
}

#[derive(Clone, Copy)]
struct ScanRange {
    hour: u64,
    target: u64,
    since_ms: u64,
    until_ms: u64,
}

struct LineReader {
    reader: BufReader<File>,
    pos: u64,
    buf: Vec<u8>,
}

impl LineReader {
    fn new(file: File) -> Self {
        Self {
            reader: BufReader::new(file),
            pos: 0,
            buf: Vec::new(),
        }
    }

    fn seek_to(&mut self, offset: u64) -> std::io::Result<()> {
        if self.pos != offset {
            self.reader.seek(SeekFrom::Start(offset))?;
            self.pos = offset;
        }
        Ok(())
    }

    fn read_line(&mut self) -> std::io::Result<Option<&[u8]>> {
        self.buf.clear();
        let bytes = self.reader.read_until(b'\n', &mut self.buf)? as u64;
        if self.buf.last() != Some(&b'\n') {
            return Ok(None);
        }
        self.pos += bytes;
        Ok(Some(trim_line(&self.buf)))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompletedProbe {
    completed_at_ms: u64,
}

fn trim_line(mut line: &[u8]) -> &[u8] {
    while let Some(&last) = line.last() {
        if last == b'\n' || last == b'\r' {
            line = &line[..line.len() - 1];
        } else {
            break;
        }
    }
    line
}

fn parse_u64_prefix(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut len = 0;
    let mut value = 0u64;
    while len < bytes.len() && bytes[len].is_ascii_digit() {
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(bytes[len] - b'0'))?;
        len += 1;
    }
    (len > 0).then_some((value, &bytes[len..]))
}

// Fast path for lines serialized by AccessEntry where `completedAtMs` sits at
// the end of the JSON object (optionally followed only by `,"dropped":N}`).
fn fast_completed_at_ms(line: &[u8]) -> Option<u64> {
    const NEEDLE: &[u8] = b"\"completedAtMs\":";
    const DROPPED: &[u8] = b",\"dropped\":";
    if line.len() < NEEDLE.len() + 2 || *line.first()? != b'{' || *line.last()? != b'}' {
        return None;
    }
    let tail_start = line.len().saturating_sub(80);
    let tail = &line[tail_start..];
    let pos = tail
        .windows(NEEDLE.len())
        .rposition(|window| window == NEEDLE)?;
    let after = &tail[pos + NEEDLE.len()..];
    let (ts, rest) = parse_u64_prefix(after)?;
    if rest == b"}" {
        return Some(ts);
    }
    if let Some(after_dropped) = rest.strip_prefix(DROPPED) {
        let (_, end) = parse_u64_prefix(after_dropped)?;
        if end == b"}" {
            return Some(ts);
        }
    }
    None
}

// Returns (completed_at_ms, already_json_validated).
fn extract_completed_at_ms(line: &[u8]) -> Option<(u64, bool)> {
    if let Some(ts) = fast_completed_at_ms(line) {
        return Some((ts, false));
    }
    serde_json::from_slice::<CompletedProbe>(line)
        .ok()
        .map(|probe| (probe.completed_at_ms, true))
}

pub struct AccessLog {
    log: HourlyLog,
    written: Mutex<HashMap<(String, String, u64), u64>>,
    blocks: RwLock<HashMap<u64, HourIndex>>,
}

pub enum Appended {
    Written,
    OverCap,
}

#[cfg(test)]
pub struct Page {
    pub entries: Vec<AccessEntry>,
    pub truncated: bool,
    pub next_cursor: Option<Cursor>,
}

impl AccessLog {
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        Ok(Self {
            log: HourlyLog::open(dir, Durability::Buffered)?,
            written: Mutex::new(HashMap::new()),
            blocks: RwLock::new(HashMap::new()),
        })
    }

    pub fn append(&self, entry: &AccessEntry) -> std::io::Result<Appended> {
        let hour = hour_of(entry.completed_at_ms);
        if entry.dropped == 0 {
            let mut written = self
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (entry.sandbox_id.clone(), entry.decision.clone(), hour);
            let count = written.entry(key).or_insert(0);
            if *count >= MAX_PER_SANDBOX_HOUR {
                return Ok(Appended::OverCap);
            }
            *count += 1;
        }
        self.log.append(hour, entry)?;
        Ok(Appended::Written)
    }

    fn load_hour_index(&self, hour: u64, dev: u64, ino: u64, len: u64) -> Option<HourIndex> {
        let stale = {
            let guard = self
                .blocks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = guard.get(&hour)?;
            if index.dev == dev && index.ino == ino && index.indexed_len <= len {
                return Some(index.clone());
            }
            true
        };
        if stale {
            let mut guard = self
                .blocks
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.get(&hour).is_some_and(|index| {
                index.dev != dev || index.ino != ino || index.indexed_len > len
            }) {
                guard.remove(&hour);
            }
        }
        None
    }

    fn save_hour_blocks(&self, file: &File, hour: u64, update: BlockUpdate) {
        if update.new_blocks.is_empty() {
            return;
        }
        let mut guard = self
            .blocks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(meta) = file.metadata() else { return };
        if meta.nlink() == 0 || update.new_len > meta.len() {
            return;
        }
        let entry = guard.entry(hour).or_insert_with(|| HourIndex {
            dev: meta.dev(),
            ino: meta.ino(),
            indexed_len: 0,
            indexed_lines: 0,
            blocks: Vec::new(),
        });
        if entry.dev != meta.dev() || entry.ino != meta.ino() || entry.indexed_len > meta.len() {
            entry.dev = meta.dev();
            entry.ino = meta.ino();
            entry.indexed_len = 0;
            entry.indexed_lines = 0;
            entry.blocks.clear();
        }
        if entry.indexed_len == update.base_len && entry.indexed_lines == update.base_lines {
            entry.blocks.extend(update.new_blocks);
            entry.indexed_len = update.new_len;
            entry.indexed_lines = update.new_lines;
        }
    }

    fn scan_indexed_blocks(
        stream: &mut LineReader,
        blocks: &[Block],
        range: ScanRange,
        last: &mut Option<Cursor>,
        on_match: &mut impl FnMut(Cursor, &[u8], bool) -> ControlFlow<()>,
    ) -> std::io::Result<bool> {
        for block in blocks {
            if block.end_line <= range.target {
                continue;
            }
            if block.min_ts > block.max_ts
                || block.max_ts < range.since_ms
                || block.min_ts >= range.until_ms
            {
                *last = Some(Cursor {
                    hour: range.hour,
                    line: block.end_line - 1,
                });
                continue;
            }
            stream.seek_to(block.start_offset)?;
            let mut idx = block.start_line;
            while idx < block.end_line {
                let Some(trimmed) = stream.read_line()? else {
                    break;
                };
                if idx >= range.target {
                    if let Some((ts, validated)) = extract_completed_at_ms(trimmed)
                        && ts >= range.since_ms
                        && ts < range.until_ms
                        && on_match(
                            Cursor {
                                hour: range.hour,
                                line: idx,
                            },
                            trimmed,
                            validated,
                        )
                        .is_break()
                    {
                        return Ok(true);
                    }
                    *last = Some(Cursor {
                        hour: range.hour,
                        line: idx,
                    });
                }
                idx += 1;
            }
        }
        Ok(false)
    }

    fn scan_tail(
        &self,
        stream: &mut LineReader,
        indexed: (u64, u64),
        range: ScanRange,
        last: &mut Option<Cursor>,
        on_match: &mut impl FnMut(Cursor, &[u8], bool) -> ControlFlow<()>,
    ) -> std::io::Result<bool> {
        let (indexed_len, indexed_lines) = indexed;
        stream.seek_to(indexed_len)?;
        let mut idx = indexed_lines;
        let mut block_start_line = idx;
        let mut block_start_offset = stream.pos;
        let mut min_ts = u64::MAX;
        let mut max_ts = 0u64;
        let mut new_blocks = Vec::new();
        let mut committed_len = indexed_len;
        let mut committed_lines = indexed_lines;
        let mut stopped = false;

        while let Some(trimmed) = stream.read_line()? {
            let extracted = extract_completed_at_ms(trimmed);
            if let Some((ts, _)) = extracted {
                min_ts = min_ts.min(ts);
                max_ts = max_ts.max(ts);
            }
            if idx >= range.target {
                if let Some((ts, validated)) = extracted
                    && ts >= range.since_ms
                    && ts < range.until_ms
                    && on_match(
                        Cursor {
                            hour: range.hour,
                            line: idx,
                        },
                        trimmed,
                        validated,
                    )
                    .is_break()
                {
                    stopped = true;
                    break;
                }
                *last = Some(Cursor {
                    hour: range.hour,
                    line: idx,
                });
            }
            idx += 1;
            if idx - block_start_line >= BLOCK_LINES {
                new_blocks.push(Block {
                    start_line: block_start_line,
                    end_line: idx,
                    start_offset: block_start_offset,
                    min_ts,
                    max_ts,
                });
                committed_len = stream.pos;
                committed_lines = idx;
                block_start_line = idx;
                block_start_offset = stream.pos;
                min_ts = u64::MAX;
                max_ts = 0;
            }
        }
        self.save_hour_blocks(
            stream.reader.get_ref(),
            range.hour,
            BlockUpdate {
                base_len: indexed_len,
                base_lines: indexed_lines,
                new_blocks,
                new_len: committed_len,
                new_lines: committed_lines,
            },
        );
        Ok(stopped)
    }

    fn scan_window(
        &self,
        since_ms: u64,
        until_ms: u64,
        cursor: Option<Cursor>,
        mut on_match: impl FnMut(Cursor, &[u8], bool) -> ControlFlow<()>,
    ) -> std::io::Result<(Option<Cursor>, bool)> {
        let mut last = cursor;
        for hour in self.log.hours()? {
            if !(hour + HOUR_MS > since_ms && hour < until_ms)
                || cursor.is_some_and(|cursor| hour < cursor.hour)
            {
                continue;
            }
            let file = match File::open(self.log.file_for(hour)) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let meta = file.metadata()?;
            let target = cursor
                .filter(|c| c.hour == hour)
                .map_or(0, |c| c.line.saturating_add(1));
            let range = ScanRange {
                hour,
                target,
                since_ms,
                until_ms,
            };
            let existing = self.load_hour_index(hour, meta.dev(), meta.ino(), meta.len());
            let (indexed_len, indexed_lines, blocks) = match existing {
                Some(index) => (index.indexed_len, index.indexed_lines, index.blocks),
                None => (0, 0, Vec::new()),
            };
            let mut stream = LineReader::new(file);
            if Self::scan_indexed_blocks(&mut stream, &blocks, range, &mut last, &mut on_match)? {
                return Ok((last, true));
            }
            if indexed_len < meta.len()
                && self.scan_tail(
                    &mut stream,
                    (indexed_len, indexed_lines),
                    range,
                    &mut last,
                    &mut on_match,
                )?
            {
                return Ok((last, true));
            }
        }
        Ok((last, false))
    }

    #[cfg(test)]
    pub fn query(
        &self,
        since_ms: u64,
        until_ms: u64,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> std::io::Result<Page> {
        let limit = limit.clamp(1, MAX_QUERY);
        let mut entries = Vec::new();
        let (last, truncated) = self.scan_window(since_ms, until_ms, cursor, |_, line, _| {
            if let Ok(entry) = serde_json::from_slice::<AccessEntry>(line) {
                if entries.len() >= limit {
                    return ControlFlow::Break(());
                }
                entries.push(entry);
            }
            ControlFlow::Continue(())
        })?;
        Ok(Page {
            entries,
            truncated,
            next_cursor: truncated.then_some(last).flatten(),
        })
    }

    pub fn query_json(
        &self,
        since_ms: u64,
        until_ms: u64,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> std::io::Result<Vec<u8>> {
        let limit = limit.clamp(1, MAX_QUERY);
        let mut out = Vec::with_capacity(limit.min(1024) * 200 + 128);
        out.extend_from_slice(b"{\"entries\":[");
        let mut count = 0usize;
        let (last, truncated) =
            self.scan_window(since_ms, until_ms, cursor, |_, line, validated| {
                let ok = validated || serde_json::from_slice::<serde::de::IgnoredAny>(line).is_ok();
                if ok {
                    if count >= limit {
                        return ControlFlow::Break(());
                    }
                    if count > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(line);
                    count += 1;
                }
                ControlFlow::Continue(())
            })?;
        out.extend_from_slice(b"],\"truncated\":");
        out.extend_from_slice(if truncated { b"true" } else { b"false" });
        out.extend_from_slice(b",\"nextCursor\":");
        match truncated.then_some(last).flatten() {
            Some(pos) => {
                use std::io::Write;
                let _ = write!(out, "\"{pos}\"");
            }
            None => out.extend_from_slice(b"null"),
        }
        out.push(b'}');
        Ok(out)
    }

    pub fn prune(&self, now_ms: u64, retention: Duration) -> std::io::Result<usize> {
        let removed = self.log.prune(now_ms, retention)?;
        let cutoff = crate::hourly::cutoff(now_ms, retention);
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        written.retain(|(_, _, hour), _| hour + HOUR_MS > cutoff);
        let mut blocks = self
            .blocks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        blocks.retain(|hour, _| hour + HOUR_MS > cutoff);
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(completed_at_ms: u64, host: &str) -> AccessEntry {
        AccessEntry {
            sandbox_id: "sbx".into(),
            labels: BTreeMap::from([("team".to_string(), "org".to_string())]),
            host: host.into(),
            port: 443,
            decision: "allowed".into(),
            bytes_in: 10,
            bytes_out: 2,
            started_at_ms: completed_at_ms - 5,
            completed_at_ms,
            dropped: 0,
            route: None,
            reason: None,
        }
    }

    fn hosts(page: &Page) -> Vec<&str> {
        page.entries
            .iter()
            .map(|entry| entry.host.as_str())
            .collect()
    }

    #[test]
    fn appends_per_hour_and_queries_by_completion_time() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        log.append(&entry(10 * HOUR_MS + 5, "a.example")).unwrap();
        log.append(&entry(11 * HOUR_MS + 1, "b.example")).unwrap();
        log.append(&entry(10 * HOUR_MS + 50, "c.example")).unwrap();
        assert_eq!(log.log.hours().unwrap(), vec![10 * HOUR_MS, 11 * HOUR_MS]);

        let all = log.query(0, 12 * HOUR_MS, 100, None).unwrap();
        assert_eq!(hosts(&all), ["a.example", "c.example", "b.example"]);
        assert!(!all.truncated);
        assert_eq!(all.next_cursor, None);

        let window = log
            .query(10 * HOUR_MS + 6, 11 * HOUR_MS, 100, None)
            .unwrap();
        assert_eq!(hosts(&window), ["c.example"]);
    }

    #[test]
    fn cursor_pages_never_skip_or_repeat_even_with_out_of_order_times() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        for (host, at) in [("a", 3), ("b", 1), ("c", 1), ("d", 2)] {
            log.append(&entry(HOUR_MS + at, host)).unwrap();
        }
        log.append(&entry(2 * HOUR_MS, "e")).unwrap();
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = log.query(0, 3 * HOUR_MS, 2, cursor).unwrap();
            seen.extend(page.entries.iter().map(|entry| entry.host.clone()));
            if !page.truncated {
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some());
        }
        assert_eq!(seen, ["a", "b", "c", "d", "e"]);
        let parsed = Cursor::parse(
            &Cursor {
                hour: HOUR_MS,
                line: 1,
            }
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            parsed,
            Cursor {
                hour: HOUR_MS,
                line: 1
            }
        );
        assert_eq!(Cursor::parse("junk"), None);
    }

    #[test]
    fn caps_records_per_sandbox_and_hour_but_keeps_drop_markers() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        for index in 0..MAX_PER_SANDBOX_HOUR {
            assert!(matches!(
                log.append(&entry(HOUR_MS + index, "flood.example"))
                    .unwrap(),
                Appended::Written
            ));
        }
        assert!(matches!(
            log.append(&entry(HOUR_MS + 5, "flood.example")).unwrap(),
            Appended::OverCap
        ));
        let mut denied = entry(HOUR_MS + 5, "169.254.169.254");
        denied.decision = "denied".into();
        assert!(matches!(log.append(&denied).unwrap(), Appended::Written));
        assert!(matches!(
            log.append(&entry(2 * HOUR_MS, "next-hour.example"))
                .unwrap(),
            Appended::Written
        ));
        let marker = AccessEntry::dropped_marker("sbx".into(), BTreeMap::new(), 3 * HOUR_MS, 42);
        assert!(matches!(log.append(&marker).unwrap(), Appended::Written));
        let page = log.query(3 * HOUR_MS, 3 * HOUR_MS + 1, 10, None).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(
            (page.entries[0].decision.as_str(), page.entries[0].dropped),
            ("dropped", 42)
        );
        let serialized = serde_json::to_string(&entry(HOUR_MS, "x")).unwrap();
        assert!(!serialized.contains("dropped"));
    }

    #[test]
    fn prune_drops_whole_hours_past_retention() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        log.append(&entry(10 * HOUR_MS + 5, "old.example")).unwrap();
        log.append(&entry(80 * HOUR_MS + 5, "new.example")).unwrap();
        let removed = log.prune(84 * HOUR_MS, RETENTION).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(log.log.hours().unwrap(), vec![80 * HOUR_MS]);
        log.append(&entry(80 * HOUR_MS + 9, "after.example"))
            .unwrap();
        assert_eq!(
            log.query(0, 90 * HOUR_MS, 100, None).unwrap().entries.len(),
            2
        );
    }

    #[test]
    fn maps_runtime_records_to_entries() {
        let started = UNIX_EPOCH + Duration::from_millis(1_000);
        let record = kumoba::AccessRecord {
            host: "api.example".into(),
            port: 443,
            decision: kumoba::AccessDecision::Denied,
            bytes_in: 0,
            bytes_out: 0,
            started,
            completed: started + Duration::from_millis(7),
            route: None,
            reason: None,
        };
        for (decision, expected) in [
            (kumoba::AccessDecision::Allowed, "allowed"),
            (kumoba::AccessDecision::Failed, "failed"),
            (kumoba::AccessDecision::Revoked, "revoked"),
            (kumoba::AccessDecision::Reset, "reset"),
        ] {
            let entry = AccessEntry::new(
                "sbx".into(),
                BTreeMap::new(),
                kumoba::AccessRecord {
                    decision,
                    ..record.clone()
                },
            );
            assert_eq!(entry.decision, expected);
        }
        let entry = AccessEntry::new("sbx".into(), BTreeMap::new(), record);
        assert_eq!(entry.decision, "denied");
        assert_eq!((entry.started_at_ms, entry.completed_at_ms), (1_000, 1_007));
    }

    #[test]
    fn block_indexed_query_json_matches_query_and_handles_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        // Write 3,000 rows spanning 3 blocks (BLOCK_LINES=1024), including a label
        // containing a spoofed `"completedAtMs":` substring and a dropped marker.
        for i in 0..3_000u64 {
            let mut item = entry(HOUR_MS + i * 100, &format!("h{i}.example"));
            if i == 1_500 {
                item.labels
                    .insert("note".into(), r#"{"completedAtMs":999999999999}"#.into());
            }
            if i == 1_505 {
                item.dropped = 7;
            }
            log.append(&item).unwrap();
        }
        // First query (cold builds block index), second query (warm skips blocks 0 and 2)
        let since = HOUR_MS + 1_495 * 100;
        let until = HOUR_MS + 1_510 * 100;
        for _ in 0..2 {
            let typed = log.query(since, until, 100, None).unwrap();
            let raw: serde_json::Value =
                serde_json::from_slice(&log.query_json(since, until, 100, None).unwrap()).unwrap();
            let decoded: Vec<AccessEntry> = serde_json::from_value(raw["entries"].clone()).unwrap();
            assert_eq!(decoded, typed.entries);
            assert_eq!(decoded.len(), 15);
            assert_eq!(raw["truncated"], false);
            assert!(raw["nextCursor"].is_null());
        }
        // Paginated query across the narrow window
        let first: serde_json::Value =
            serde_json::from_slice(&log.query_json(since, until, 5, None).unwrap()).unwrap();
        assert_eq!(first["truncated"], true);
        let cur = Cursor::parse(first["nextCursor"].as_str().unwrap()).unwrap();
        let second: serde_json::Value =
            serde_json::from_slice(&log.query_json(since, until, 100, Some(cur)).unwrap()).unwrap();
        assert_eq!(second["truncated"], false);
        assert_eq!(
            first["entries"].as_array().unwrap().len()
                + second["entries"].as_array().unwrap().len(),
            15
        );
    }

    #[test]
    fn block_index_tracks_appends_out_of_order_rollover_truncation_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let log = AccessLog::open(dir.path().join("access")).unwrap();
        let query_hosts = |since: u64, until: u64| -> Vec<String> {
            let raw: serde_json::Value =
                serde_json::from_slice(&log.query_json(since, until, 10_000, None).unwrap())
                    .unwrap();
            let decoded: Vec<AccessEntry> = serde_json::from_value(raw["entries"].clone()).unwrap();
            decoded.into_iter().map(|item| item.host).collect()
        };

        // 1. Seed 2 full blocks (2,048 rows) + 52 tail rows in hour 1.
        for i in 0..2_100u64 {
            log.append(&entry(HOUR_MS + i * 100, &format!("h{i}.example")))
                .unwrap();
        }
        // Populate the block index via a narrow window inside block 0.
        assert_eq!(
            query_hosts(HOUR_MS + 500, HOUR_MS + 700),
            vec!["h5.example", "h6.example"]
        );
        assert_eq!(log.blocks.read().unwrap()[&HOUR_MS].blocks.len(), 2);

        // 2. Append a newer entry AND an out-of-order entry whose timestamp falls inside
        //    block 0's earlier window; query_json must return both immediately.
        log.append(&entry(HOUR_MS + 2_100 * 100, "tail-new.example"))
            .unwrap();
        log.append(&entry(HOUR_MS + 550, "out-of-order.example"))
            .unwrap();
        assert_eq!(
            query_hosts(HOUR_MS + 500, HOUR_MS + 700),
            vec!["h5.example", "h6.example", "out-of-order.example"]
        );
        assert_eq!(
            query_hosts(HOUR_MS + 2_100 * 100, HOUR_MS + 2_101 * 100),
            vec!["tail-new.example"]
        );
        // Active tail was not fragmented into tiny partial blocks.
        assert_eq!(log.blocks.read().unwrap()[&HOUR_MS].blocks.len(), 2);

        // 3. Hour rollover into hour 2: cross-hour query sees entries from both hours.
        log.append(&entry(2 * HOUR_MS + 50, "hour2.example"))
            .unwrap();
        assert_eq!(
            query_hosts(HOUR_MS + 2_100 * 100, 2 * HOUR_MS + 100),
            vec!["tail-new.example", "hour2.example"]
        );

        // 4. Truncate/shrink hour 1's file in place: stale block index must invalidate.
        let hour1_path = log.log.file_for(HOUR_MS);
        let replacement_short = format!(
            "{}\n",
            serde_json::to_string(&entry(HOUR_MS + 550, "truncated.example")).unwrap()
        );
        std::fs::write(&hour1_path, &replacement_short).unwrap();
        assert_eq!(
            query_hosts(HOUR_MS, HOUR_MS + HOUR_MS),
            vec!["truncated.example"]
        );

        // 5. Replace hour 1's file via atomic rename (new inode): stale index invalidates.
        let tmp = hour1_path.with_extension("tmp");
        let replacement_renamed = format!(
            "{}\n",
            serde_json::to_string(&entry(HOUR_MS + 650, "replaced-inode.example")).unwrap()
        );
        std::fs::write(&tmp, &replacement_renamed).unwrap();
        std::fs::rename(&tmp, &hour1_path).unwrap();
        assert_eq!(
            query_hosts(HOUR_MS, HOUR_MS + HOUR_MS),
            vec!["replaced-inode.example"]
        );
    }
}

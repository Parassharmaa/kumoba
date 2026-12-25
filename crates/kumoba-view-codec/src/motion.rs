use crate::{BLOCK, Move, Rect, same};
use std::ops::Range;

const STRIPS: usize = 8;
const MIN_VOTES: u32 = 12;
const MAX_CANDIDATES: usize = 3;
const MAX_MOVES: usize = 512;
const MIN_CHANGED_ROWS: usize = 24;
const REPEAT_SHARE: (u32, u32) = (9, 10);

#[inline]
fn hash_row(row: &[u32]) -> (u64, bool) {
    let first = row[0];
    let (mut low, mut high, mut differs) = (0u32, 0u32, 0u32);
    for &pixel in row {
        differs |= pixel ^ first;
        low = low.wrapping_add(pixel.wrapping_mul(0x9e37_79b1));
        high = high.wrapping_add((pixel ^ (pixel >> 7)).wrapping_mul(0x85eb_ca6b));
    }
    let edges = u64::from(first)
        ^ (u64::from(row[row.len() - 1]) << 29)
        ^ (u64::from(row[row.len() / 2]) << 13);
    (
        (u64::from(high) << 32 | u64::from(low)) ^ edges.wrapping_mul(0xff51_afd7_ed55_8ccd),
        differs == 0,
    )
}

#[derive(Default)]
pub(crate) struct Finder {
    table: Vec<(u64, u32)>,
    changed: Vec<(u64, u32)>,
    changed_rows: Vec<u32>,
    votes: Vec<u32>,
    cells: Vec<u8>,
    runs: Vec<(u16, u16, u8)>,
    open: Vec<(u16, u16, u8, usize)>,
    recent: Vec<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepeatOutcome {
    Matched,
    Unchanged,
    Fallback,
}

fn repeat_strip(
    reference: &[u32],
    current: &[u32],
    width: usize,
    changed_rows: &[u32],
    strip: &Range<usize>,
    recent: &[i32],
    votes: &mut [u32],
) -> RepeatOutcome {
    if recent.is_empty() {
        return RepeatOutcome::Fallback;
    }
    let height = reference.len() / width;
    let mut changed = 0u32;
    let mut found = [0u32; MAX_CANDIDATES];
    for &y_u32 in changed_rows {
        let y = y_u32 as usize;
        let row = &current[y * width + strip.start..y * width + strip.end];
        if same(
            row,
            &reference[y * width + strip.start..y * width + strip.end],
        ) {
            continue;
        }
        changed += 1;
        let hit = recent.iter().position(|&dy| {
            let from = y as i64 - i64::from(dy);
            (0..height as i64).contains(&from) && {
                let base = from as usize * width;
                same(row, &reference[base + strip.start..base + strip.end])
            }
        });
        if let Some(index) = hit {
            found[index] += 1;
        }
    }
    if changed == 0 {
        return RepeatOutcome::Unchanged;
    }
    let matched: u32 = found.iter().sum();
    if matched < MIN_VOTES || matched * REPEAT_SHARE.1 < changed * REPEAT_SHARE.0 {
        return RepeatOutcome::Fallback;
    }
    for (&dy, &count) in recent.iter().zip(&found) {
        votes[(i64::from(dy) + height as i64) as usize] += count;
    }
    RepeatOutcome::Matched
}

#[allow(clippy::too_many_arguments)]
fn vote_strip(
    reference: &[u32],
    current: &[u32],
    width: usize,
    rows: Range<usize>,
    changed_rows: &[u32],
    strip: Range<usize>,
    changed_buf: &mut Vec<(u64, u32)>,
    table_buf: &mut Vec<(u64, u32)>,
    votes: &mut [u32],
) {
    let (top, bottom, left, right) = (rows.start, rows.end, strip.start, strip.end);
    changed_buf.clear();
    for &y_u32 in changed_rows {
        let y = y_u32 as usize;
        let row = &current[y * width + left..y * width + right];
        if same(row, &reference[y * width + left..y * width + right]) {
            continue;
        }
        let (hash, flat) = hash_row(row);
        if !flat {
            changed_buf.push((hash, y_u32));
        }
    }
    if changed_buf.is_empty() {
        return;
    }
    table_buf.clear();
    for y in top..bottom {
        let (hash, flat) = hash_row(&reference[y * width + left..y * width + right]);
        if !flat {
            table_buf.push((hash, y as u32));
        }
    }
    if table_buf.len() < MIN_VOTES as usize {
        return;
    }
    table_buf.sort_unstable();
    let height = reference.len() / width;
    for &(hash, y) in changed_buf.iter() {
        let start = table_buf.partition_point(|&(other, _)| other < hash);
        for &(other, from) in table_buf[start..].iter().take(4) {
            if other != hash {
                break;
            }
            votes[y as usize + height - from as usize] += 1;
        }
    }
}

impl Finder {
    pub(crate) fn clear_recent(&mut self) {
        self.recent.clear();
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn find(
        &mut self,
        reference: &[u32],
        current: &[u32],
        width: usize,
        area: Rect,
        hints: &[(i32, i32)],
        moves: &mut Vec<Move>,
    ) {
        moves.clear();
        let recent = std::mem::take(&mut self.recent);
        if area.width < BLOCK * 2 || area.height < MIN_CHANGED_ROWS {
            return;
        }
        let (top, bottom) = (area.y, area.y + area.height);
        let left = area.x / BLOCK * BLOCK;
        let right = (area.x + area.width).div_ceil(BLOCK) * BLOCK;
        let right = right.min(width);
        let height = reference.len() / width;
        self.changed_rows.clear();
        for y in top..bottom {
            let start = y * width + left;
            let end = y * width + right;
            if !same(&current[start..end], &reference[start..end]) {
                self.changed_rows.push(y as u32);
            }
        }
        if self.changed_rows.is_empty() {
            return;
        }
        let mut candidates: Vec<(i32, i32)> = Vec::new();
        for &hint in hints {
            if hint != (0, 0) && !candidates.contains(&hint) {
                candidates.push(hint);
            }
        }
        let strip_width = ((right - left) / STRIPS).max(BLOCK * 2);
        let mut strips: [Range<usize>; STRIPS + 1] = std::array::from_fn(|_| 0..0);
        let mut strip_count = 0usize;
        let mut strip_left = left;
        while strip_left < right {
            let strip_right = (strip_left + strip_width).min(right);
            if strip_right - strip_left >= BLOCK {
                strips[strip_count] = strip_left..strip_right;
                strip_count += 1;
            }
            strip_left = strip_right;
        }
        let vote_len = height * 2 + 1;
        self.votes.clear();
        self.votes.resize(vote_len, 0);

        #[cfg(not(target_arch = "wasm32"))]
        let parallel = strip_count > 1 && self.changed_rows.len() * (right - left) >= 512 * 512;
        #[cfg(target_arch = "wasm32")]
        let parallel = false;

        if parallel {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let threads = std::thread::available_parallelism()
                    .map_or(1, std::num::NonZeroUsize::get)
                    .clamp(1, strip_count.min(4));
                if threads > 1 {
                    let active = &strips[..strip_count];
                    let changed_rows = &self.changed_rows;
                    let recent_ref = &recent;
                    let mut locals: Vec<Vec<u32>> =
                        (0..threads).map(|_| vec![0u32; vote_len]).collect();
                    let chunk = strip_count.div_ceil(threads);
                    std::thread::scope(|scope| {
                        for (strip_chunk, local_votes) in
                            active.chunks(chunk).zip(locals.iter_mut())
                        {
                            scope.spawn(move || {
                                let mut changed_buf = Vec::new();
                                let mut table_buf = Vec::new();
                                for strip in strip_chunk {
                                    if repeat_strip(
                                        reference,
                                        current,
                                        width,
                                        changed_rows,
                                        strip,
                                        recent_ref,
                                        local_votes,
                                    ) == RepeatOutcome::Fallback
                                    {
                                        vote_strip(
                                            reference,
                                            current,
                                            width,
                                            top..bottom,
                                            changed_rows,
                                            strip.clone(),
                                            &mut changed_buf,
                                            &mut table_buf,
                                            local_votes,
                                        );
                                    }
                                }
                            });
                        }
                    });
                    for local in &locals {
                        for (dst, &src) in self.votes.iter_mut().zip(local) {
                            *dst += src;
                        }
                    }
                } else {
                    for strip in &strips[..strip_count] {
                        if repeat_strip(
                            reference,
                            current,
                            width,
                            &self.changed_rows,
                            strip,
                            &recent,
                            &mut self.votes,
                        ) == RepeatOutcome::Fallback
                        {
                            vote_strip(
                                reference,
                                current,
                                width,
                                top..bottom,
                                &self.changed_rows,
                                strip.clone(),
                                &mut self.changed,
                                &mut self.table,
                                &mut self.votes,
                            );
                        }
                    }
                }
            }
        } else {
            for strip in &strips[..strip_count] {
                if repeat_strip(
                    reference,
                    current,
                    width,
                    &self.changed_rows,
                    strip,
                    &recent,
                    &mut self.votes,
                ) == RepeatOutcome::Fallback
                {
                    vote_strip(
                        reference,
                        current,
                        width,
                        top..bottom,
                        &self.changed_rows,
                        strip.clone(),
                        &mut self.changed,
                        &mut self.table,
                        &mut self.votes,
                    );
                }
            }
        }
        for _ in 0..MAX_CANDIDATES {
            let Some((index, &count)) = self
                .votes
                .iter()
                .enumerate()
                .max_by_key(|&(_, count)| *count)
            else {
                break;
            };
            if count < MIN_VOTES {
                break;
            }
            self.votes[index] = 0;
            let shift = index as i32 - height as i32;
            if shift != 0 && !candidates.contains(&(0, shift)) {
                candidates.push((0, shift));
            }
        }
        if candidates.is_empty() {
            return;
        }
        candidates.truncate(MAX_CANDIDATES + hints.len().min(2));
        let columns = (right - left).div_ceil(BLOCK);
        self.cells.clear();
        self.cells.resize(columns * (bottom - top), 0);
        let mut matched = 0usize;
        for y in top..bottom {
            let row = &current[y * width..(y + 1) * width];
            let unmoved = &reference[y * width..(y + 1) * width];
            for column in 0..columns {
                let x0 = left + column * BLOCK;
                let x1 = (x0 + BLOCK).min(right);
                let changed = !same(&row[x0..x1], &unmoved[x0..x1]);
                for (index, &(dx, dy)) in candidates.iter().enumerate() {
                    let from_y = y as i64 - i64::from(dy);
                    let from_x0 = x0 as i64 - i64::from(dx);
                    let from_x1 = x1 as i64 - i64::from(dx);
                    if from_y < 0
                        || from_y >= height as i64
                        || from_x0 < 0
                        || from_x1 > width as i64
                    {
                        continue;
                    }
                    let base = from_y as usize * width;
                    if same(
                        &row[x0..x1],
                        &reference[base + from_x0 as usize..base + from_x1 as usize],
                    ) {
                        self.cells[(y - top) * columns + column] = index as u8 + 1;
                        matched += usize::from(changed);
                        break;
                    }
                }
            }
        }
        if matched < columns.min(8) * 4 {
            return;
        }
        self.open.clear();
        for y in top..=bottom {
            self.runs.clear();
            if y < bottom {
                let cells = &self.cells[(y - top) * columns..(y - top + 1) * columns];
                let mut column = 0;
                while column < columns {
                    let kind = cells[column];
                    if kind == 0 {
                        column += 1;
                        continue;
                    }
                    let start = column;
                    while column < columns && cells[column] == kind {
                        column += 1;
                    }
                    self.runs.push((start as u16, column as u16, kind));
                }
            }
            let mut index = 0;
            while index < self.open.len() {
                let (start, end, kind, from) = self.open[index];
                if self.runs.contains(&(start, end, kind)) {
                    index += 1;
                    continue;
                }
                let (dx, dy) = candidates[usize::from(kind) - 1];
                let x = left + usize::from(start) * BLOCK;
                moves.push(Move {
                    x,
                    y: from,
                    width: (left + usize::from(end) * BLOCK).min(right) - x,
                    height: y - from,
                    dx,
                    dy,
                });
                self.open.swap_remove(index);
            }
            for &(start, end, kind) in &self.runs {
                if !self
                    .open
                    .iter()
                    .any(|&(s, e, k, _)| (s, e, k) == (start, end, kind))
                {
                    self.open.push((start, end, kind, y));
                }
            }
            if moves.len() > MAX_MOVES {
                moves.clear();
                return;
            }
        }
        for step in moves.iter() {
            if step.dx == 0 && !self.recent.contains(&step.dy) {
                self.recent.push(step.dy);
            }
        }
        self.recent.truncate(MAX_CANDIDATES);
    }
}

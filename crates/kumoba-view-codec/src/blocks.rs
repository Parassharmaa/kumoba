use crate::BLOCK;
use crate::bits::{BitReader, BitWriter};
use crate::dct::{self, ZIGZAG, zigzag_at};
#[cfg(verus_keep_ghost)]
use crate::{MAX_HEIGHT, MAX_WIDTH, a_row_fits_the_frame};
use vstd::prelude::*;

verus! {

pub(crate) const AREA: usize = BLOCK * BLOCK;
const MAX_LEVEL: u32 = 0x4000;
const MAX_SHIFT: u32 = 7;
const MAX_VECTOR: i32 = 8192;

pub(crate) trait Layout {
    fn pack(rgb: u32) -> u32;
    fn unpack(pixel: u32) -> u32;
}

pub(crate) struct Native;
pub(crate) struct Canvas;

impl Layout for Native {
    #[inline]
    fn pack(rgb: u32) -> u32 {
        rgb
    }
    #[inline]
    fn unpack(pixel: u32) -> u32 {
        pixel
    }
}

impl Layout for Canvas {
    #[inline]
    fn pack(rgb: u32) -> u32 {
        0xff00_0000 | ((rgb & 0xff) << 16) | (rgb & 0xff00) | ((rgb >> 16) & 0xff)
    }
    #[inline]
    fn unpack(pixel: u32) -> u32 {
        ((pixel & 0xff) << 16) | (pixel & 0xff00) | ((pixel >> 16) & 0xff)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Place {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

pub(crate) open spec fn placed(at: Place, stride: int, length: int) -> bool {
    &&& 1 <= at.width <= BLOCK && 1 <= at.height <= BLOCK
    &&& at.x + at.width <= stride
    &&& (at.y + at.height) * stride <= length
}

pub(crate) open spec fn blocks_across(width: int) -> int {
    width / BLOCK as int + if width % BLOCK as int != 0 {
        1int
    } else {
        0
    }
}

fn whole_blocks(length: usize) -> (r: usize)
    ensures
        r == blocks_across(length as int),
{
    if length.is_multiple_of(BLOCK) {
        length / BLOCK
    } else {
        length / BLOCK + 1
    }
}

pub(crate) fn cells(width: usize, height: usize) -> (r: usize)
    requires
        1 <= width <= MAX_WIDTH,
        1 <= height <= MAX_HEIGHT,
    ensures
        r == blocks_across(width as int) * blocks_across(height as int),
{
    let (across, down) = (whole_blocks(width), whole_blocks(height));
    assert(across * down <= 256 * 256) by (nonlinear_arith)
        requires
            across <= 256,
            down <= 256,
    ;
    across * down
}

#[allow(clippy::single_match_else)]
fn fits_block(at: Place, stride: usize, length: usize) -> (r: bool)
    ensures
        r == placed(at, stride as int, length as int),
{
    if at.width < 1 || at.width > BLOCK || at.height < 1 || at.height > BLOCK {
        return false;
    }
    let Some(right) = at.x.checked_add(at.width) else {
        assert(stride <= usize::MAX);
        return false;
    };
    let Some(bottom) = at.y.checked_add(at.height) else {
        assert(stride == 0 || (at.y + at.height) * stride >= at.y + at.height) by (nonlinear_arith);
        return false;
    };
    match bottom.checked_mul(stride) {
        Some(end) => right <= stride && end <= length,
        None => {
            assert(bottom * stride > usize::MAX);
            assert(length <= usize::MAX);
            false
        },
    }
}

pub(crate) fn place(index: usize, width: usize, height: usize) -> (r: Place)
    ensures
        1 <= width && 1 <= height && width * height <= usize::MAX && index < blocks_across(width as int) * blocks_across(height as int) ==> placed(r, width as int, (width * height) as int),
{
    let columns = whole_blocks(width);
    if columns == 0 {
        return Place { x: 0, y: 0, width: 0, height: 0 };
    }
    let (x, y) = (index % columns * BLOCK, (index / columns).saturating_mul(BLOCK));
    proof {
        let w = width as int;
        let c = columns as int;
        assert((c - 1) * 16 < w) by (nonlinear_arith)
            requires
                c == w / 16 + if w % 16 != 0 {
                    1int
                } else {
                    0
                },
                w >= 1,
        ;
        assert(x <= (c - 1) * 16) by (nonlinear_arith)
            requires
                x == ((index as int) % c) * 16,
                0 <= (index as int) % c < c,
        ;
    }
    let at = Place { x, y, width: BLOCK.min(width - x), height: BLOCK.min(height.saturating_sub(y)) };
    proof {
        if 1 <= width && 1 <= height && width * height <= usize::MAX && index < columns * blocks_across(height as int) {
            let h = height as int;
            let rows = blocks_across(h);
            let c = columns as int;
            assert((index as int) / c < rows) by (nonlinear_arith)
                requires
                    0 <= index < c * rows,
                    c > 0,
            ;
            assert((rows - 1) * 16 < h) by (nonlinear_arith)
                requires
                    rows == h / 16 + if h % 16 != 0 {
                        1int
                    } else {
                        0
                    },
                    h >= 1,
            ;
            assert(((index as int) / c) * 16 <= (rows - 1) * 16) by (nonlinear_arith)
                requires
                    (index as int) / c < rows,
            ;
            assert(at.y + at.height <= height);
            assert((at.y + at.height) * width <= height * width) by (nonlinear_arith)
                requires
                    at.y + at.height <= height,
                    width >= 1,
            ;
        }
    }
    at
}

pub(crate) struct Tables {
    luma: [i32; 64],
    chroma: [i32; 64],
}

impl Tables {
    pub(crate) fn new(quality: usize) -> Self {
        Self { luma: dct::steps(quality, false), chroma: dct::steps(quality, true) }
    }
}

#[derive(Default)]
pub(crate) struct Predictor {
    dc: [i32; 3],
    vector: (i32, i32),
}

fn shifted(at: Place, vector: (i32, i32), width: usize, height: usize) -> (r: Option<Place>)
    ensures
        r matches Some(p) ==> p.width == at.width && p.height == at.height && p.x + p.width <= width && p.y
            + p.height <= height,
{
    let Ok(x) = i64::try_from(at.x) else {
        return None;
    };
    let Ok(y) = i64::try_from(at.y) else {
        return None;
    };
    let x = x.checked_add(i64::from(vector.0))?;
    let y = y.checked_add(i64::from(vector.1))?;
    if x < 0 || y < 0 {
        return None;
    }
    let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
        return None;
    };
    let right = x.checked_add(at.width)?;
    let bottom = y.checked_add(at.height)?;
    if right > width || bottom > height {
        return None;
    }
    Some(Place { x, y, ..at })
}

#[inline]
fn blend(a: u32, b: u32) -> u32 {
    assert((a | b) >= (((a ^ b) & 0xfefe_fefe) >> 1)) by (bit_vector);
    (a | b) - (((a ^ b) & 0xfefe_fefe) >> 1)
}

#[allow(clippy::too_many_lines)]
fn predict<L: Layout>(target: &[u32], stride: usize, at: Place, vector: (i32, i32)) -> Option<[u32; AREA]> {
    if !fits_block(at, stride, target.len()) {
        return None;
    }
    let height = target.len() / stride;
    assert(target@.len() <= usize::MAX);
    proof {
        assert((at.y + at.height) <= height) by (nonlinear_arith)
            requires
                (at.y + at.height) * stride <= target@.len(),
                stride >= 1,
                height == target@.len() / (stride as nat),
        ;
        assert(height * stride <= target@.len()) by (nonlinear_arith)
            requires
                stride >= 1,
                height == target@.len() / (stride as nat),
        ;
    }
    let (across, down) = vector;
    let (half_x, half_y) = ((across & 1) as usize, (down & 1) as usize);
    assert(across & 1 == 0 || across & 1 == 1) by (bit_vector);
    assert(down & 1 == 0 || down & 1 == 1) by (bit_vector);
    let reach = Place { width: at.width + half_x, height: at.height + half_y, ..at };
    let from = shifted(reach, (across >> 1, down >> 1), stride, height)?;
    let mut block = [0u32; AREA];
    assert(half_x <= 1 && half_y <= 1);
    assert(half_y * stride <= stride) by (nonlinear_arith)
        requires
            half_y <= 1,
    ;
    let below = half_y * stride;
    let mut row = 0;
    while row < BLOCK
        invariant
            placed(at, stride as int, target@.len() as int),
            height * stride <= target@.len(),
            target@.len() <= usize::MAX,
            stride >= 1,
            half_x <= 1 && half_y <= 1,
            below == half_y * stride,
            reach.width == at.width + half_x && reach.height == at.height + half_y,
            from.width == reach.width && from.height == reach.height,
            from.x + from.width <= stride && from.y + from.height <= height,
        decreases BLOCK - row,
    {
        let lowest = if row < at.height - 1 {
            row
        } else {
            at.height - 1
        };
        proof {
            a_row_fits_the_frame((from.y + lowest) as int, from.x as int, reach.width as int, stride as int, height as int);
            a_row_fits_the_frame((from.y + lowest + half_y) as int, from.x as int, reach.width as int, stride as int, height as int);
            assert((from.y + lowest + half_y) * stride == (from.y + lowest) * stride + half_y * stride) by (nonlinear_arith);
        }
        let line = (from.y + lowest) * stride + from.x;
        let top = &target[line..line + reach.width];
        let bottom = &target[line + below..line + below + reach.width];
        let mut column = 0;
        if half_x == 0 && half_y == 0 {
            while column < at.width
                invariant
                    1 <= at.width <= BLOCK,
                    row < BLOCK,
                    top@.len() == at.width,
                decreases at.width - column,
            {
                block[row * BLOCK + column] = L::unpack(top[column]);
                column += 1;
            }
        } else {
            while column < at.width
                invariant
                    1 <= at.width <= BLOCK,
                    row < BLOCK,
                    half_x <= 1,
                    top@.len() == at.width + half_x,
                    bottom@.len() == at.width + half_x,
                decreases at.width - column,
            {
                let mixed = blend(top[column], bottom[column]);
                block[row * BLOCK + column] = L::unpack(
                    if half_x == 1 {
                        blend(mixed, blend(top[column + 1], bottom[column + 1]))
                    } else {
                        mixed
                    },
                );
                column += 1;
            }
        }
        let last = block[row * BLOCK + at.width - 1];
        let mut column = at.width;
        while column < BLOCK
            invariant
                row < BLOCK,
            decreases BLOCK - column,
        {
            block[row * BLOCK + column] = last;
            column += 1;
        }
        row += 1;
    }
    Some(block)
}

fn average(plane: &[i32; AREA], at: usize) -> (r: i32)
    requires
        at + BLOCK + 1 < AREA,
        forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] plane[i] <= 255,
{
    (plane[at] + plane[at + 1] + plane[at + BLOCK] + plane[at + BLOCK + 1] + 2) >> 2
}

fn split(block: &[u32; AREA]) -> [[i32; 64]; 6] {
    let mut planes = [[0i32; 64]; 6];
    let mut blue = [0i32; AREA];
    let mut red = [0i32; AREA];
    let mut index = 0;
    while index < AREA
        invariant
            forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] blue[i] <= 255,
            forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] red[i] <= 255,
        decreases AREA - index,
    {
        let pixel = block[index];
        assert((pixel >> 16) & 0xff <= 255 && (pixel >> 8) & 0xff <= 255 && pixel & 0xff <= 255) by (bit_vector);
        let (r, g, b) = (((pixel >> 16) & 0xff) as i32, ((pixel >> 8) & 0xff) as i32, (pixel & 0xff) as i32);
        let (row, column) = (index / BLOCK, index % BLOCK);
        let quadrant = (row / 8) * 2 + column / 8;
        let sum = r + 2 * g + b;
        assert(0 <= sum <= 1020 ==> 0 <= (sum >> 2) <= 255) by (bit_vector);
        planes[quadrant][(row % 8) * 8 + column % 8] = (sum >> 2) - 128;
        blue[index] = b - g;
        red[index] = r - g;
        index += 1;
    }
    let mut row = 0;
    while row < 8
        invariant
            forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] blue[i] <= 255,
            forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] red[i] <= 255,
        decreases 8 - row,
    {
        let mut column = 0;
        while column < 8
            invariant
                row < 8,
                forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] blue[i] <= 255,
                forall|i: int| 0 <= i < AREA ==> -255 <= #[trigger] red[i] <= 255,
            decreases 8 - column,
        {
            let at = row * 2 * BLOCK + column * 2;
            planes[4][row * 8 + column] = average(&blue, at);
            planes[5][row * 8 + column] = average(&red, at);
            column += 1;
        }
        row += 1;
    }
    planes
}

fn join(planes: &[[i32; 64]; 6]) -> [u32; AREA] {
    let mut block = [0u32; AREA];
    let mut index = 0;
    while index < AREA
        decreases AREA - index,
    {
        let (row, column) = (index / BLOCK, index % BLOCK);
        let quadrant = (row / 8) * 2 + column / 8;
        let luma = i64::from(planes[quadrant][(row % 8) * 8 + column % 8]) + 128;
        let shared = (row / 2) * 8 + column / 2;
        let (blue, red) = (i64::from(planes[4][shared]), i64::from(planes[5][shared]));
        let mixed = blue + red;
        assert(-0x2_0000_0000 <= mixed <= 0x2_0000_0000 ==> -0x8000_0000 <= (mixed >> 2) <= 0x8000_0000) by (bit_vector);
        let g = luma - (mixed >> 2);
        let (r, b) = (red + g, blue + g);
        block[index] = (r.clamp(0, 255) as u32) << 16 | (g.clamp(0, 255) as u32) << 8 | b.clamp(0, 255) as u32;
        index += 1;
    }
    block
}

fn level(value: i32, step: i32) -> (r: i32)
    ensures
        -2047 <= r <= 2047,
{
    assert(-0x4000_0000_0000_0000 <= (value as int) * (step as int) <= 0x4000_0000_0000_0000) by (nonlinear_arith)
        requires
            -0x8000_0000 <= value <= 0x7fff_ffff,
            -0x8000_0000 <= step <= 0x7fff_ffff,
    ;
    (i64::from(value) * i64::from(step)).clamp(-2047, 2047) as i32
}

fn rebuild(levels: &mut [[i32; 64]; 6], tables: &Tables, base: Option<&[[i32; 64]; 6]>) -> [u32; AREA] {
    let mut index = 0;
    while index < 6
        decreases 6 - index,
    {
        let steps = if index < 4 {
            &tables.luma
        } else {
            &tables.chroma
        };
        let mut plane = levels[index];
        let mut ac_or = 0i32;
        let mut at = 1usize;
        while at < 64
            decreases 64 - at,
        {
            ac_or |= plane[at];
            at += 1;
        }
        if ac_or == 0 {
            let dc = level(plane[0], steps[0]);
            if dc == 0 {
                if let Some(base) = base {
                    levels[index] = base[index];
                } else {
                    levels[index] = [0i32; 64];
                }
            } else {
                assert(-2047 <= dc <= 2047);
                let value = (dc + 4) >> 3;
                if let Some(base) = base {
                    let mut at = 0usize;
                    while at < 64
                        invariant
                            index < 6,
                        decreases 64 - at,
                    {
                        plane[at] = value.wrapping_add(base[index][at]);
                        at += 1;
                    }
                    levels[index] = plane;
                } else {
                    levels[index] = [value; 64];
                }
            }
            index += 1;
            continue;
        }
        let mut at = 0;
        while at < 64
            invariant
                forall|i: int| 0 <= i < at ==> -2047 <= #[trigger] plane[i] <= 2047,
            decreases 64 - at,
        {
            plane[at] = level(plane[at], steps[at]);
            at += 1;
        }
        dct::inverse(&mut plane);
        if let Some(base) = base {
            let mut at = 0;
            while at < 64
                invariant
                    index < 6,
                decreases 64 - at,
            {
                plane[at] = plane[at].wrapping_add(base[index][at]);
                at += 1;
            }
        }
        levels[index] = plane;
        index += 1;
    }
    join(levels)
}

#[allow(clippy::same_functions_in_if_condition)]
fn get_plane(reader: &mut BitReader<'_>, plane: &mut [i32; 64]) -> Option<i32> {
    let dc = reader.signed()?;
    let mut next = 1usize;
    loop
        invariant
            1 <= next <= 64,
        decreases 64 - next,
    {
        let run = if reader.get(1)? == 1 {
            0
        } else if reader.get(1)? == 1 {
            break ;
        } else {
            reader.unsigned()?.checked_add(1)?
        };
        next = next.checked_add(run as usize)?;
        if next >= 64 {
            return None;
        }
        let magnitude = if reader.get(1)? == 1 {
            1
        } else {
            reader.unsigned()?.checked_add(2)?
        };
        if magnitude > MAX_LEVEL {
            return None;
        }
        let level = magnitude as i32;
        plane[zigzag_at(next)] = if reader.get(1)? == 1 {
            -level
        } else {
            level
        };
        next += 1;
    }
    Some(dc)
}

fn store<L: Layout>(pixels: &mut [u32], stride: usize, at: Place, block: &[u32; AREA])
    ensures
        final(pixels)@.len() == old(pixels)@.len(),
{
    if !fits_block(at, stride, pixels.len()) {
        return;
    }
    let ghost total = pixels@.len();
    assert(total <= usize::MAX);
    let mut row = 0;
    while row < at.height
        invariant
            placed(at, stride as int, total as int),
            pixels@.len() == total,
            total <= usize::MAX,
        decreases at.height - row,
    {
        proof {
            assert((at.y + at.height) * stride == at.y * stride + at.height * stride) by (nonlinear_arith);
            a_row_fits_the_frame((at.y + row) as int, at.x as int, at.width as int, stride as int, (at.y + at.height) as int);
            assert(at.y + at.height <= (at.y + at.height) * stride) by (nonlinear_arith)
                requires
                    stride >= 1,
            ;
        }
        let start = (at.y + row) * stride + at.x;
        let mut column = 0;
        while column < at.width
            invariant
                placed(at, stride as int, total as int),
                pixels@.len() == total,
                row < at.height,
                start + at.width <= total,
                total <= usize::MAX,
            decreases at.width - column,
        {
            pixels[start + column] = L::pack(block[row * BLOCK + column]);
            column += 1;
        }
        row += 1;
    }
}

pub(crate) fn decode_lossy<L: Layout>(
    reader: &mut BitReader<'_>,
    tables: &Tables,
    predictor: &mut Predictor,
    target: &mut [u32],
    stride: usize,
    at: Place,
) -> (r: Option<()>)
    ensures
        final(target)@.len() == old(target)@.len(),
{
    let inter = reader.get(1)? == 1;
    let base = if inter {
        let vector = (
            predictor.vector.0.checked_add(reader.signed()?)?,
            predictor.vector.1.checked_add(reader.signed()?)?,
        );
        if vector.0 > MAX_VECTOR || vector.0 < -MAX_VECTOR || vector.1 > MAX_VECTOR || vector.1 < -MAX_VECTOR {
            return None;
        }
        predictor.vector = vector;
        Some(split(&predict::<L>(target, stride, at, vector)?))
    } else {
        None
    };
    let pattern = reader.get(6)?;
    let mut planes = [[0i32; 64]; 6];
    let mut index = 0usize;
    while index < 6
        decreases 6 - index,
    {
        let slot = index.saturating_sub(3);
        if pattern & (1 << index) == 0 {
            if !inter {
                planes[index][0] = predictor.dc[slot];
            }
            index += 1;
            continue;
        }
        let mut plane = planes[index];
        let first = get_plane(reader, &mut plane)?;
        let dc = if inter {
            first
        } else {
            let value = predictor.dc[slot].checked_add(first)?;
            predictor.dc[slot] = value;
            value
        };
        if dc > MAX_LEVEL as i32 || dc < -(MAX_LEVEL as i32) {
            return None;
        }
        plane[0] = dc;
        planes[index] = plane;
        index += 1;
    }
    let block = rebuild(&mut planes, tables, base.as_ref());
    store::<L>(target, stride, at, &block);
    Some(())
}

#[allow(clippy::manual_range_contains)]
pub(crate) fn decode_exact<L: Layout>(reader: &mut BitReader<'_>, target: &mut [u32], stride: usize, at: Place) -> (r: Option<()>)
    ensures
        final(target)@.len() == old(target)@.len(),
{
    if !fits_block(at, stride, target.len()) {
        return None;
    }
    let shift = reader.get(3)?;
    let ghost total = target@.len();
    assert(total <= usize::MAX);
    let mut row = 0;
    while row < at.height
        invariant
            placed(at, stride as int, total as int),
            target@.len() == total,
            total == old(target)@.len(),
            total <= usize::MAX,
        decreases at.height - row,
    {
        proof {
            assert((at.y + at.height) * stride == at.y * stride + at.height * stride) by (nonlinear_arith);
            a_row_fits_the_frame((at.y + row) as int, at.x as int, at.width as int, stride as int, (at.y + at.height) as int);
            assert(at.y + at.height <= (at.y + at.height) * stride) by (nonlinear_arith)
                requires
                    stride >= 1,
            ;
        }
        let line = (at.y + row) * stride + at.x;
        let mut column = 0;
        while column < at.width
            invariant
                placed(at, stride as int, total as int),
                target@.len() == total,
                total == old(target)@.len(),
                row < at.height,
                line + at.width <= total,
            decreases at.width - column,
        {
            let current = L::unpack(target[line + column]);
            let mut new = 0u32;
            let mut channel_index = 0u32;
            while channel_index < 3
                invariant
                    target@.len() == total,
                    total == old(target)@.len(),
                decreases 3 - channel_index,
            {
                let channel = 16 - 8 * channel_index;
                let delta = reader.rice(shift)?;
                if delta < -255 || delta > 255 {
                    return None;
                }
                assert((current >> channel) & 0xff <= 255) by (bit_vector);
                let value = ((current >> channel) & 0xff) as i32 + delta;
                new |= (value as u32 & 0xff) << channel;
                channel_index += 1;
            }
            target[line + column] = L::pack(new);
            column += 1;
        }
        row += 1;
    }
    Some(())
}

}

const SEARCH_STEPS: usize = 8;
const VECTOR_COST: u32 = 6;
const SHARP_ENOUGH: u32 = 2 * AREA as u32;

pub(crate) struct EncodeTables {
    pub(crate) tables: Tables,
    luma_quant: dct::QuantTable,
    chroma_quant: dct::QuantTable,
}

impl EncodeTables {
    pub(crate) fn new(quality: usize) -> Self {
        let tables = Tables::new(quality);
        let luma_quant = dct::QuantTable::new(&tables.luma);
        let chroma_quant = dct::QuantTable::new(&tables.chroma);
        Self {
            tables,
            luma_quant,
            chroma_quant,
        }
    }
}

pub(crate) fn extract_green(pixels: &[u32], out: &mut Vec<u8>) {
    out.resize(pixels.len(), 0);
    #[cfg(not(target_arch = "wasm32"))]
    if pixels.len() >= 256 * 256 {
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .clamp(1, 4);
        if threads > 1 {
            let chunk = pixels.len().div_ceil(threads);
            std::thread::scope(|scope| {
                for (src_chunk, dst_chunk) in pixels.chunks(chunk).zip(out.chunks_mut(chunk)) {
                    scope.spawn(move || {
                        for (dst, &pixel) in dst_chunk.iter_mut().zip(src_chunk) {
                            *dst = (pixel >> 8) as u8;
                        }
                    });
                }
            });
            return;
        }
    }
    for (dst, &pixel) in out.iter_mut().zip(pixels) {
        *dst = (pixel >> 8) as u8;
    }
}

#[inline]
fn update_green(green: &mut [u8], stride: usize, at: Place, block: &[u32; AREA]) {
    for row in 0..at.height {
        let dst = &mut green[(at.y + row) * stride + at.x..(at.y + row) * stride + at.x + at.width];
        let src = &block[row * BLOCK..row * BLOCK + at.width];
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = (s >> 8) as u8;
        }
    }
}

fn distance(source: &[u32; AREA], candidate: &[u32; AREA]) -> u32 {
    let mut total = 0u32;
    for (a, b) in source.iter().zip(candidate) {
        total += ((a >> 8) & 0xff).abs_diff((b >> 8) & 0xff);
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn sad_16x16(src: &[u8], src_off: usize, tgt: &[u8], tgt_off: usize, stride: usize) -> u32 {
    use std::arch::x86_64::{
        _mm_add_epi64, _mm_cvtsi128_si64, _mm_loadu_si128, _mm_sad_epu8, _mm_setzero_si128,
        _mm_srli_si128,
    };
    debug_assert!(src_off + (BLOCK - 1) * stride + BLOCK <= src.len());
    debug_assert!(tgt_off + (BLOCK - 1) * stride + BLOCK <= tgt.len());
    // SAFETY: SSE2 is guaranteed on x86_64; callers verify via `shifted` and block placement
    // that all 16 rows of 16 bytes starting at `src_off` and `tgt_off` lie within `src` and `tgt`.
    unsafe {
        let mut acc = _mm_setzero_si128();
        let mut s = src.as_ptr().add(src_off);
        let mut t = tgt.as_ptr().add(tgt_off);
        for _ in 0..BLOCK {
            let a = _mm_loadu_si128(s.cast());
            let b = _mm_loadu_si128(t.cast());
            acc = _mm_add_epi64(acc, _mm_sad_epu8(a, b));
            s = s.add(stride);
            t = t.add(stride);
        }
        let hi = _mm_srli_si128::<8>(acc);
        _mm_cvtsi128_si64(_mm_add_epi64(acc, hi)) as u32
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn half_sad_16x16(
    src: &[u8],
    src_off: usize,
    tgt: &[u8],
    tgt_off: usize,
    stride: usize,
    half_x: usize,
    half_y: usize,
) -> u32 {
    use std::arch::x86_64::{
        _mm_add_epi64, _mm_avg_epu8, _mm_cvtsi128_si64, _mm_loadu_si128, _mm_sad_epu8,
        _mm_setzero_si128, _mm_srli_si128,
    };
    let below = half_y * stride;
    debug_assert!(src_off + (BLOCK - 1) * stride + BLOCK <= src.len());
    debug_assert!(tgt_off + (BLOCK - 1) * stride + below + BLOCK + half_x <= tgt.len());
    // SAFETY: SSE2 is guaranteed on x86_64; callers verify via `shifted` with `reach`
    // (`width = 16 + half_x`, `height = 16 + half_y`) that all loads stay in bounds.
    unsafe {
        let mut acc = _mm_setzero_si128();
        let mut s = src.as_ptr().add(src_off);
        let mut t = tgt.as_ptr().add(tgt_off);
        match (half_x, half_y) {
            (1, 0) => {
                for _ in 0..BLOCK {
                    let a = _mm_loadu_si128(s.cast());
                    let t0 = _mm_loadu_si128(t.cast());
                    let t1 = _mm_loadu_si128(t.add(1).cast());
                    let cand = _mm_avg_epu8(t0, t1);
                    acc = _mm_add_epi64(acc, _mm_sad_epu8(a, cand));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            (0, 1) => {
                for _ in 0..BLOCK {
                    let a = _mm_loadu_si128(s.cast());
                    let t0 = _mm_loadu_si128(t.cast());
                    let b0 = _mm_loadu_si128(t.add(stride).cast());
                    let cand = _mm_avg_epu8(t0, b0);
                    acc = _mm_add_epi64(acc, _mm_sad_epu8(a, cand));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            (1, 1) => {
                for _ in 0..BLOCK {
                    let a = _mm_loadu_si128(s.cast());
                    let t0 = _mm_loadu_si128(t.cast());
                    let t1 = _mm_loadu_si128(t.add(1).cast());
                    let b0 = _mm_loadu_si128(t.add(stride).cast());
                    let b1 = _mm_loadu_si128(t.add(stride + 1).cast());
                    let m0 = _mm_avg_epu8(t0, b0);
                    let m1 = _mm_avg_epu8(t1, b1);
                    let cand = _mm_avg_epu8(m0, m1);
                    acc = _mm_add_epi64(acc, _mm_sad_epu8(a, cand));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            _ => {
                for _ in 0..BLOCK {
                    let a = _mm_loadu_si128(s.cast());
                    let b = _mm_loadu_si128(t.cast());
                    acc = _mm_add_epi64(acc, _mm_sad_epu8(a, b));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
        }
        let hi = _mm_srli_si128::<8>(acc);
        _mm_cvtsi128_si64(_mm_add_epi64(acc, hi)) as u32
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn sad_16x16(src: &[u8], src_off: usize, tgt: &[u8], tgt_off: usize, stride: usize) -> u32 {
    use std::arch::aarch64::{
        vabdq_u8, vaddvq_u32, vdupq_n_u32, vld1q_u8, vpadalq_u16, vpaddlq_u8,
    };
    debug_assert!(src_off + (BLOCK - 1) * stride + BLOCK <= src.len());
    debug_assert!(tgt_off + (BLOCK - 1) * stride + BLOCK <= tgt.len());
    // SAFETY: NEON is guaranteed on aarch64; callers verify all 16 rows of 16 bytes lie within bounds.
    unsafe {
        let mut acc = vdupq_n_u32(0);
        let mut s = src.as_ptr().add(src_off);
        let mut t = tgt.as_ptr().add(tgt_off);
        for _ in 0..BLOCK {
            let a = vld1q_u8(s);
            let b = vld1q_u8(t);
            acc = vpadalq_u16(acc, vpaddlq_u8(vabdq_u8(a, b)));
            s = s.add(stride);
            t = t.add(stride);
        }
        vaddvq_u32(acc)
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn half_sad_16x16(
    src: &[u8],
    src_off: usize,
    tgt: &[u8],
    tgt_off: usize,
    stride: usize,
    half_x: usize,
    half_y: usize,
) -> u32 {
    use std::arch::aarch64::{
        vabdq_u8, vaddvq_u32, vdupq_n_u32, vld1q_u8, vpadalq_u16, vpaddlq_u8, vrhaddq_u8,
    };
    let below = half_y * stride;
    debug_assert!(src_off + (BLOCK - 1) * stride + BLOCK <= src.len());
    debug_assert!(tgt_off + (BLOCK - 1) * stride + below + BLOCK + half_x <= tgt.len());
    // SAFETY: NEON is guaranteed on aarch64; callers verify via `shifted` with `reach` that all loads stay in bounds.
    unsafe {
        let mut acc = vdupq_n_u32(0);
        let mut s = src.as_ptr().add(src_off);
        let mut t = tgt.as_ptr().add(tgt_off);
        match (half_x, half_y) {
            (1, 0) => {
                for _ in 0..BLOCK {
                    let a = vld1q_u8(s);
                    let cand = vrhaddq_u8(vld1q_u8(t), vld1q_u8(t.add(1)));
                    acc = vpadalq_u16(acc, vpaddlq_u8(vabdq_u8(a, cand)));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            (0, 1) => {
                for _ in 0..BLOCK {
                    let a = vld1q_u8(s);
                    let cand = vrhaddq_u8(vld1q_u8(t), vld1q_u8(t.add(stride)));
                    acc = vpadalq_u16(acc, vpaddlq_u8(vabdq_u8(a, cand)));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            (1, 1) => {
                for _ in 0..BLOCK {
                    let a = vld1q_u8(s);
                    let m0 = vrhaddq_u8(vld1q_u8(t), vld1q_u8(t.add(stride)));
                    let m1 = vrhaddq_u8(vld1q_u8(t.add(1)), vld1q_u8(t.add(stride + 1)));
                    let cand = vrhaddq_u8(m0, m1);
                    acc = vpadalq_u16(acc, vpaddlq_u8(vabdq_u8(a, cand)));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
            _ => {
                for _ in 0..BLOCK {
                    let a = vld1q_u8(s);
                    let b = vld1q_u8(t);
                    acc = vpadalq_u16(acc, vpaddlq_u8(vabdq_u8(a, b)));
                    s = s.add(stride);
                    t = t.add(stride);
                }
            }
        }
        vaddvq_u32(acc)
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn sad_16x16(src: &[u8], src_off: usize, tgt: &[u8], tgt_off: usize, stride: usize) -> u32 {
    let mut total = 0u32;
    for row in 0..BLOCK {
        let s = &src[src_off + row * stride..src_off + row * stride + BLOCK];
        let t = &tgt[tgt_off + row * stride..tgt_off + row * stride + BLOCK];
        for (&a, &b) in s.iter().zip(t) {
            total += u32::from(a.abs_diff(b));
        }
    }
    total
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
fn half_sad_16x16(
    src: &[u8],
    src_off: usize,
    tgt: &[u8],
    tgt_off: usize,
    stride: usize,
    half_x: usize,
    half_y: usize,
) -> u32 {
    #[inline]
    fn avg(a: u8, b: u8) -> u8 {
        ((u16::from(a) + u16::from(b) + 1) >> 1) as u8
    }
    let below = half_y * stride;
    let mut total = 0u32;
    for row in 0..BLOCK {
        let s = &src[src_off + row * stride..src_off + row * stride + BLOCK];
        let t_off = tgt_off + row * stride;
        let top = &tgt[t_off..t_off + BLOCK + half_x];
        let bot = &tgt[t_off + below..t_off + below + BLOCK + half_x];
        for col in 0..BLOCK {
            let m0 = avg(top[col], bot[col]);
            let cand = if half_x == 1 {
                avg(m0, avg(top[col + 1], bot[col + 1]))
            } else {
                m0
            };
            total += u32::from(s[col].abs_diff(cand));
        }
    }
    total
}

fn whole_distance_green(
    src_green: &[u8],
    tgt_green: &[u8],
    stride: usize,
    at: Place,
    vector: (i32, i32),
) -> Option<u32> {
    let from = shifted(
        at,
        (vector.0 >> 1, vector.1 >> 1),
        stride,
        tgt_green.len() / stride,
    )?;
    if at.width == BLOCK && at.height == BLOCK {
        return Some(sad_16x16(
            src_green,
            at.y * stride + at.x,
            tgt_green,
            from.y * stride + from.x,
            stride,
        ));
    }
    let mut total = 0u32;
    for row in 0..at.height {
        let new = (at.y + row) * stride + at.x;
        let old = (from.y + row) * stride + from.x;
        for (&a, &b) in src_green[new..new + at.width]
            .iter()
            .zip(&tgt_green[old..old + at.width])
        {
            total += u32::from(a.abs_diff(b));
        }
    }
    Some(total * (AREA / (at.width * at.height)) as u32)
}

#[allow(clippy::too_many_arguments)]
fn half_distance_green(
    block: &[u32; AREA],
    src_green: &[u8],
    tgt_green: &[u8],
    target: &[u32],
    stride: usize,
    at: Place,
    vector: (i32, i32),
) -> Option<u32> {
    if at.width == BLOCK && at.height == BLOCK {
        let (half_x, half_y) = ((vector.0 & 1) as usize, (vector.1 & 1) as usize);
        let reach = Place {
            width: BLOCK + half_x,
            height: BLOCK + half_y,
            ..at
        };
        let from = shifted(
            reach,
            (vector.0 >> 1, vector.1 >> 1),
            stride,
            tgt_green.len() / stride,
        )?;
        return Some(half_sad_16x16(
            src_green,
            at.y * stride + at.x,
            tgt_green,
            from.y * stride + from.x,
            stride,
            half_x,
            half_y,
        ));
    }
    let candidate = predict::<Native>(target, stride, at, vector)?;
    Some(distance(block, &candidate))
}

#[allow(clippy::too_many_arguments)]
fn search(
    block: &[u32; AREA],
    src_green: &[u8],
    tgt_green: &[u8],
    target: &[u32],
    stride: usize,
    at: Place,
    guess: (i32, i32),
) -> (i32, i32) {
    let bits = |vector: (i32, i32)| {
        let spent = (vector.0 - guess.0).unsigned_abs() + (vector.1 - guess.1).unsigned_abs();
        spent.min(64) * VECTOR_COST
    };
    let reachable = |vector: (i32, i32)| {
        vector.0.unsigned_abs() < MAX_VECTOR as u32 && vector.1.unsigned_abs() < MAX_VECTOR as u32
    };
    let whole = |vector: (i32, i32)| {
        if !reachable(vector) {
            return None;
        }
        Some(whole_distance_green(src_green, tgt_green, stride, at, vector)? + bits(vector))
    };
    let mut best = ((0, 0), whole((0, 0)).unwrap_or(u32::MAX));
    if best.1 < AREA as u32 {
        return best.0;
    }
    let start = (guess.0 & !1, guess.1 & !1);
    if let Some(value) = whole(start).filter(|value| *value < best.1) {
        best = (start, value);
    }
    for _ in 0..SEARCH_STEPS {
        let centre = best.0;
        for step in [(2, 0), (-2, 0), (0, 2), (0, -2)] {
            let vector = (centre.0 + step.0, centre.1 + step.1);
            if let Some(value) = whole(vector).filter(|value| *value < best.1) {
                best = (vector, value);
            }
        }
        if best.0 == centre {
            break;
        }
    }
    if best.1 < SHARP_ENOUGH {
        return best.0;
    }
    let centre = best.0;
    let mut tried = best;
    for step in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let vector = (centre.0 + step.0, centre.1 + step.1);
        let Some(dist) =
            half_distance_green(block, src_green, tgt_green, target, stride, at, vector)
        else {
            continue;
        };
        let value = dist + bits(vector);
        if value < tried.1 {
            tried = (vector, value);
        }
    }
    if tried.0 != centre {
        let side = (tried.0.0 - centre.0, tried.0.1 - centre.1);
        for other in [1, -1] {
            let vector = if side.0 != 0 {
                (tried.0.0, centre.1 + other)
            } else {
                (centre.0 + other, tried.0.1)
            };
            let Some(dist) =
                half_distance_green(block, src_green, tgt_green, target, stride, at, vector)
            else {
                continue;
            };
            let value = dist + bits(vector);
            if value < tried.1 {
                tried = (vector, value);
            }
        }
    }
    best = tried;
    best.0
}

fn put_plane(writer: &mut BitWriter, plane: &[i32; 64], dc: i32) {
    writer.signed(dc);
    let mut run = 0u32;
    for &position in &ZIGZAG[1..] {
        let level = plane[usize::from(position)];
        if level == 0 {
            run += 1;
            continue;
        }
        if run == 0 {
            writer.put(1, 1);
        } else {
            writer.put(0, 2);
            writer.unsigned(run - 1);
        }
        if level.unsigned_abs() == 1 {
            writer.put(1, 1);
        } else {
            writer.put(0, 1);
            writer.unsigned(level.unsigned_abs() - 2);
        }
        writer.put(u32::from(level < 0), 1);
        run = 0;
    }
    writer.put(1, 2);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn put_plane_i16(writer: &mut BitWriter, plane: &[i16; 64], dc: i32) {
    writer.signed(dc);
    let mut run = 0u32;
    for &position in &ZIGZAG[1..] {
        let level = i32::from(plane[usize::from(position)]);
        if level == 0 {
            run += 1;
            continue;
        }
        if run == 0 {
            writer.put(1, 1);
        } else {
            writer.put(0, 2);
            writer.unsigned(run - 1);
        }
        if level.unsigned_abs() == 1 {
            writer.put(1, 1);
        } else {
            writer.put(0, 1);
            writer.unsigned(level.unsigned_abs() - 2);
        }
        writer.put(u32::from(level < 0), 1);
        run = 0;
    }
    writer.put(1, 2);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn block_hash(pixels: &[u32], stride: usize, at: Place) -> u64 {
    let mut hash = 0x9e37_79b9_7f4a_7c15u64;
    for row in 0..at.height {
        let start = (at.y + row) * stride + at.x;
        for &pixel in &pixels[start..start + at.width] {
            hash = (hash ^ u64::from(pixel)).wrapping_mul(0xff51_afd7_ed55_8ccd);
            hash ^= hash >> 29;
        }
    }
    hash
}

fn load<L: Layout>(pixels: &[u32], stride: usize, at: Place) -> [u32; AREA] {
    let mut block = [0u32; AREA];
    if at.width == BLOCK && at.height == BLOCK {
        for row in 0..BLOCK {
            let start = (at.y + row) * stride + at.x;
            let line = &pixels[start..start + BLOCK];
            let dst = &mut block[row * BLOCK..row * BLOCK + BLOCK];
            for column in 0..BLOCK {
                dst[column] = L::unpack(line[column]);
            }
        }
        return block;
    }
    for row in 0..BLOCK {
        let y = at.y + row.min(at.height - 1);
        let line = &pixels[y * stride + at.x..y * stride + at.x + at.width];
        for column in 0..BLOCK {
            block[row * BLOCK + column] = L::unpack(line[column.min(at.width - 1)]);
        }
    }
    block
}

fn spread(planes: &[[i32; 64]; 6], base: Option<&[[i32; 64]; 6]>) -> u32 {
    let mut total = 0u32;
    for (index, plane) in planes.iter().take(4).enumerate() {
        if let Some(base) = base {
            for (value, old) in plane.iter().zip(&base[index]) {
                total += (value - old).unsigned_abs();
            }
        } else {
            let mean = plane.iter().sum::<i32>() / 64;
            for value in plane {
                total += (value - mean).unsigned_abs();
            }
        }
    }
    total
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_lossy(
    writer: &mut BitWriter,
    tables: &EncodeTables,
    predictor: &mut Predictor,
    source: &[u32],
    source_green: &[u8],
    target: &mut [u32],
    target_green: &mut [u8],
    stride: usize,
    at: Place,
) -> bool {
    let block = load::<Native>(source, stride, at);
    let mut planes = split(&block);
    let vector = search(
        &block,
        source_green,
        target_green,
        target,
        stride,
        at,
        predictor.vector,
    );
    let base = split(&predict::<Native>(target, stride, at, vector).unwrap_or(block));
    let inter = spread(&planes, Some(&base)) < spread(&planes, None);
    writer.put(u32::from(inter), 1);
    if inter {
        writer.signed(vector.0 - predictor.vector.0);
        writer.signed(vector.1 - predictor.vector.1);
        predictor.vector = vector;
        for (plane, old) in planes.iter_mut().zip(&base) {
            for (value, old) in plane.iter_mut().zip(old) {
                *value -= old;
            }
        }
    }
    let mut pattern = 0u32;
    let mut first = [0i32; 6];
    for (index, plane) in planes.iter_mut().enumerate() {
        let quant = if index < 4 {
            &tables.luma_quant
        } else {
            &tables.chroma_quant
        };
        dct::forward(plane);
        quant.quantise_plane(plane, inter, MAX_LEVEL as i32);
        let slot = index.saturating_sub(3);
        first[index] = if inter {
            plane[0]
        } else {
            plane[0] - predictor.dc[slot]
        };
        if first[index] != 0 || plane[1..].iter().any(|level| *level != 0) {
            pattern |= 1 << index;
            if !inter {
                predictor.dc[slot] = plane[0];
            }
        }
    }
    writer.put(pattern, 6);
    for (index, plane) in planes.iter().enumerate() {
        if pattern & (1 << index) != 0 {
            put_plane(writer, plane, first[index]);
        }
    }
    let block = rebuild(&mut planes, &tables.tables, inter.then_some(&base));
    store::<Native>(target, stride, at, &block);
    update_green(target_green, stride, at, &block);
    inter && vector != (0, 0)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct CodedBlock {
    pub(crate) index: usize,
    pub(crate) inter: bool,
    pub(crate) vector: (i32, i32),
    pub(crate) planes: [[i16; 64]; 6],
    pub(crate) origin_hash: u64,
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn encode_lossy_block(
    tables: &EncodeTables,
    source: &[u32],
    source_green: &[u8],
    target: &mut [u32],
    target_green: &mut [u8],
    stride: usize,
    at: Place,
    index: usize,
    guess: (i32, i32),
    cached_hash: Option<u64>,
) -> CodedBlock {
    let block = load::<Native>(source, stride, at);
    let mut planes = split(&block);
    let vector = search(
        &block,
        source_green,
        target_green,
        target,
        stride,
        at,
        guess,
    );
    let base = split(&predict::<Native>(target, stride, at, vector).unwrap_or(block));
    let inter = spread(&planes, Some(&base)) < spread(&planes, None);
    if inter {
        for (plane, old) in planes.iter_mut().zip(&base) {
            for (value, old) in plane.iter_mut().zip(old) {
                *value -= old;
            }
        }
    }
    let mut packed_planes = [[0i16; 64]; 6];
    for (plane_idx, plane) in planes.iter_mut().enumerate() {
        let quant = if plane_idx < 4 {
            &tables.luma_quant
        } else {
            &tables.chroma_quant
        };
        dct::forward(plane);
        quant.quantise_plane(plane, inter, MAX_LEVEL as i32);
        for (dst, &src) in packed_planes[plane_idx].iter_mut().zip(plane.iter()) {
            *dst = src as i16;
        }
    }
    let rebuilt = rebuild(&mut planes, &tables.tables, inter.then_some(&base));
    store::<Native>(target, stride, at, &rebuilt);
    update_green(target_green, stride, at, &rebuilt);
    let origin_hash = cached_hash.unwrap_or_else(|| block_hash(source, stride, at));
    CodedBlock {
        index,
        inter,
        vector,
        planes: packed_planes,
        origin_hash,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_lossy_parallel(
    busy: &[(usize, Option<u64>)],
    tables: &EncodeTables,
    source: &[u32],
    source_green: &[u8],
    target: &mut [u32],
    target_green: &mut [u8],
    width: usize,
    height: usize,
    strips_out: &mut Vec<Vec<CodedBlock>>,
) {
    struct StripInput<'a> {
        y0: usize,
        y1: usize,
        busy: &'a [(usize, Option<u64>)],
        target: &'a mut [u32],
        green: &'a mut [u8],
    }
    let columns = width.div_ceil(BLOCK);
    let block_rows = height.div_ceil(BLOCK);
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, 8)
        .min(block_rows);
    let rows_per_strip = block_rows.div_ceil(threads);
    strips_out.resize_with(threads, Vec::new);

    // Split busy, target, and target_green into disjoint horizontal row-strips so each
    // worker runs completely independently with zero synchronization and guarantees every
    // motion vector stays within its own strip (100% encoder/decoder parity).
    let mut strip_inputs: Vec<StripInput<'_>> = Vec::with_capacity(threads);
    let mut busy_rest = busy;
    let mut target_rest = target;
    let mut green_rest = target_green;
    for t in 0..threads {
        let r0 = (t * rows_per_strip).min(block_rows);
        let r1 = ((t + 1) * rows_per_strip).min(block_rows);
        let y0 = r0 * BLOCK;
        let y1 = (r1 * BLOCK).min(height);
        let strip_pixels = (y1 - y0) * width;
        let (t_slice, t_tail) = target_rest.split_at_mut(strip_pixels);
        let (g_slice, g_tail) = green_rest.split_at_mut(strip_pixels);
        target_rest = t_tail;
        green_rest = g_tail;
        let split_at = busy_rest.partition_point(|&(index, _)| index / columns < r1);
        let (b_slice, b_tail) = busy_rest.split_at(split_at);
        busy_rest = b_tail;
        strip_inputs.push(StripInput {
            y0,
            y1,
            busy: b_slice,
            target: t_slice,
            green: g_slice,
        });
    }

    std::thread::scope(|scope| {
        for (strip, out_vec) in strip_inputs.into_iter().zip(strips_out.iter_mut()) {
            let src_slice = &source[strip.y0 * width..strip.y1 * width];
            let src_g_slice = &source_green[strip.y0 * width..strip.y1 * width];
            scope.spawn(move || {
                out_vec.clear();
                out_vec.reserve(strip.busy.len());
                let mut guess = (0, 0);
                for &(index, cached_hash) in strip.busy {
                    let full_place = place(index, width, height);
                    let local_place = Place {
                        y: full_place.y - strip.y0,
                        ..full_place
                    };
                    let coded = encode_lossy_block(
                        tables,
                        src_slice,
                        src_g_slice,
                        strip.target,
                        strip.green,
                        width,
                        local_place,
                        index,
                        guess,
                        cached_hash,
                    );
                    if coded.inter {
                        guess = coded.vector;
                    }
                    out_vec.push(coded);
                }
            });
        }
    });
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn pack_coded_block(
    writer: &mut BitWriter,
    predictor: &mut Predictor,
    coded: &CodedBlock,
) -> bool {
    writer.put(u32::from(coded.inter), 1);
    if coded.inter {
        writer.signed(coded.vector.0 - predictor.vector.0);
        writer.signed(coded.vector.1 - predictor.vector.1);
        predictor.vector = coded.vector;
    }
    let mut pattern = 0u32;
    let mut first = [0i32; 6];
    for (plane_idx, plane) in coded.planes.iter().enumerate() {
        let dc = i32::from(plane[0]);
        let slot = plane_idx.saturating_sub(3);
        first[plane_idx] = if coded.inter {
            dc
        } else {
            dc - predictor.dc[slot]
        };
        if first[plane_idx] != 0 || plane[1..].iter().any(|&level| level != 0) {
            pattern |= 1 << plane_idx;
            if !coded.inter {
                predictor.dc[slot] = dc;
            }
        }
    }
    writer.put(pattern, 6);
    for (plane_idx, plane) in coded.planes.iter().enumerate() {
        if pattern & (1 << plane_idx) != 0 {
            put_plane_i16(writer, plane, first[plane_idx]);
        }
    }
    coded.inter && coded.vector != (0, 0)
}

pub(crate) fn encode_exact(
    writer: &mut BitWriter,
    source: &[u32],
    target: &mut [u32],
    stride: usize,
    at: Place,
) {
    let mut total = 0u64;
    for row in 0..at.height {
        let line = (at.y + row) * stride + at.x;
        for column in 0..at.width {
            let (new, old) = (source[line + column], target[line + column]);
            for shift in [16, 8, 0] {
                total += u64::from(
                    (((new >> shift) & 0xff) as i32 - ((old >> shift) & 0xff) as i32)
                        .unsigned_abs(),
                );
            }
        }
    }
    let mean = total * 2 / (at.width * at.height * 3) as u64;
    let shift = (64 - (mean + 1).leading_zeros() - 1).min(MAX_SHIFT);
    writer.put(shift, 3);
    for row in 0..at.height {
        let line = (at.y + row) * stride + at.x;
        for column in 0..at.width {
            let (new, old) = (source[line + column], target[line + column]);
            for channel in [16, 8, 0] {
                let delta = ((new >> channel) & 0xff) as i32 - ((old >> channel) & 0xff) as i32;
                writer.rice(delta, shift);
            }
            target[line + column] = new;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_zero_and_dc_fast_paths_match_full_idct_bit_for_bit() {
        for quality in 0..dct::QUALITIES {
            let tables = Tables::new(quality);
            for dc in (-256..=256).step_by(13) {
                let mut fast_levels = [[0i32; 64]; 6];
                fast_levels[0][0] = dc;
                fast_levels[1][0] = -dc;
                fast_levels[2][0] = 0;
                fast_levels[3][0] = dc / 2;
                fast_levels[4][0] = dc / 3;
                fast_levels[5][0] = 0;

                let mut slow_levels = fast_levels;
                for (index, plane) in slow_levels.iter_mut().enumerate() {
                    let steps = if index < 4 {
                        &tables.luma
                    } else {
                        &tables.chroma
                    };
                    for at in 0..64 {
                        plane[at] = level(plane[at], steps[at]);
                    }
                    dct::inverse(plane);
                }

                let fast_intra = rebuild(&mut fast_levels.clone(), &tables, None);
                let slow_intra = join(&slow_levels);
                assert_eq!(fast_intra, slow_intra, "intra mismatch q={quality} dc={dc}");

                let mut base = [[0i32; 64]; 6];
                for (p, plane) in base.iter_mut().enumerate() {
                    for (i, slot) in plane.iter_mut().enumerate() {
                        *slot = ((p * 37 + i * 11) as i32 % 200) - 100;
                    }
                }
                let mut slow_inter = slow_levels;
                for (p, plane) in slow_inter.iter_mut().enumerate() {
                    for i in 0..64 {
                        plane[i] = plane[i].wrapping_add(base[p][i]);
                    }
                }
                let fast_inter = rebuild(&mut fast_levels, &tables, Some(&base));
                assert_eq!(
                    fast_inter,
                    join(&slow_inter),
                    "inter mismatch q={quality} dc={dc}"
                );
            }
        }
    }

    #[test]
    fn green_plane_distances_match_pixel_distances_bit_for_bit() {
        let (width, height) = (73, 55);
        let mut seed = 0x1234_5678u32;
        let mut next_pixel = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed & 0x00ff_ffff
        };
        let source: Vec<u32> = (0..width * height).map(|_| next_pixel()).collect();
        let target: Vec<u32> = (0..width * height).map(|_| next_pixel()).collect();
        let mut src_g = Vec::new();
        let mut tgt_g = Vec::new();
        extract_green(&source, &mut src_g);
        extract_green(&target, &mut tgt_g);

        let places = [
            Place {
                x: 16,
                y: 16,
                width: 16,
                height: 16,
            },
            Place {
                x: 32,
                y: 16,
                width: 16,
                height: 16,
            },
            Place {
                x: 64,
                y: 16,
                width: 9,
                height: 16,
            },
            Place {
                x: 16,
                y: 48,
                width: 16,
                height: 7,
            },
        ];
        for at in places {
            let block = load::<Native>(&source, width, at);
            for dy in -5..=5 {
                for dx in -5..=5 {
                    let vector = (dx, dy);
                    if (dx & 1) == 0 && (dy & 1) == 0 {
                        let expected = shifted(at, (dx >> 1, dy >> 1), width, height).map(|from| {
                            let mut total = 0u32;
                            for row in 0..at.height {
                                let new = (at.y + row) * width + at.x;
                                let old = (from.y + row) * width + from.x;
                                for (a, b) in source[new..new + at.width]
                                    .iter()
                                    .zip(&target[old..old + at.width])
                                {
                                    total += ((a >> 8) & 0xff).abs_diff((b >> 8) & 0xff);
                                }
                            }
                            total * (AREA / (at.width * at.height)) as u32
                        });
                        assert_eq!(
                            whole_distance_green(&src_g, &tgt_g, width, at, vector),
                            expected,
                            "whole mismatch at ({},{}) {}x{} vec={vector:?}",
                            at.x,
                            at.y,
                            at.width,
                            at.height
                        );
                    }
                    let expected_half =
                        predict::<Native>(&target, width, at, vector).map(|c| distance(&block, &c));
                    assert_eq!(
                        half_distance_green(&block, &src_g, &tgt_g, &target, width, at, vector),
                        expected_half,
                        "half mismatch at ({},{}) {}x{} vec={vector:?}",
                        at.x,
                        at.y,
                        at.width,
                        at.height
                    );
                }
            }
        }
    }
}

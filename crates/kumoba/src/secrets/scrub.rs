use aho_corasick::{AhoCorasick, AhoCorasickBuilder, Input, MatchKind};
use vstd::prelude::*;

verus! {

#[cfg(verus_keep_ghost)]
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExAhoCorasick(AhoCorasick);

pub(crate) open spec fn ends_with(text: Seq<u8>, pattern: Seq<u8>, k: int) -> bool {
    &&& 0 <= k <= text.len()
    &&& k <= pattern.len()
    &&& forall|j: int| 0 <= j < k ==> #[trigger] pattern[j] == text[text.len() - k + j]
}

pub(crate) open spec fn border(pattern: Seq<u8>, n: int, k: int) -> bool {
    k < n <= pattern.len() && ends_with(pattern.subrange(0, n), pattern, k)
}

pub(crate) open spec fn longest_border(pattern: Seq<u8>, n: int, k: int) -> bool {
    border(pattern, n, k) && forall|other: int| #[trigger] border(pattern, n, other) ==> other <= k
}

pub(crate) open spec fn failure(pattern: Seq<u8>, table: Seq<usize>) -> bool {
    table.len() == pattern.len() && forall|i: int|
        0 <= i < pattern.len() ==> longest_border(pattern, i + 1, #[trigger] table[i] as int)
}

pub(crate) open spec fn held(text: Seq<u8>, pattern: Seq<u8>, k: int) -> bool {
    k < pattern.len() && ends_with(text, pattern, k)
}

pub(crate) open spec fn longest_held(text: Seq<u8>, pattern: Seq<u8>, k: int) -> bool {
    held(text, pattern, k) && forall|other: int| #[trigger] held(text, pattern, other) ==> other <= k
}

pub(crate) open spec fn occurs(haystack: Seq<u8>, start: int, pattern: Seq<u8>) -> bool {
    &&& 0 <= start
    &&& start + pattern.len() <= haystack.len()
    &&& forall|j: int| 0 <= j < pattern.len() ==> #[trigger] pattern[j] == haystack[start + j]
}

pub(crate) open spec fn settled(input: Seq<u8>, rest: Seq<u8>, patterns: Seq<Seq<u8>>, boundary: int) -> bool {
    forall|start: int, index: int|
        start < boundary && 0 <= index < patterns.len() && #[trigger] occurs(input + rest, start, patterns[index])
            ==> start + patterns[index].len() <= input.len()
}

pub(crate) open spec fn leftmost_longest(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, start: int, index: int) -> bool {
    &&& from <= start
    &&& 0 <= index < patterns.len()
    &&& occurs(haystack, start, patterns[index])
    &&& forall|at: int, other: int|
        from <= at < start && 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other])
    &&& forall|other: int|
        0 <= other < patterns.len() && #[trigger] occurs(haystack, start, patterns[other]) ==> patterns[other].len()
            < patterns[index].len() || (patterns[other].len() == patterns[index].len() && index <= other)
}

pub(crate) open spec fn none_from(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int) -> bool {
    forall|at: int, other: int|
        from <= at && 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other])
}

pub(crate) open spec fn nonempty(patterns: Seq<Seq<u8>>) -> bool {
    forall|i: int| 0 <= i < patterns.len() ==> #[trigger] patterns[i].len() > 0
}

pub(crate) open spec fn run(
    haystack: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
    start: int,
    end: int,
) -> Seq<u8>
    decreases haystack.len() - start,
{
    if 0 <= start <= end <= haystack.len() && exists|at: int, index: int| leftmost_longest(haystack, patterns, start, at, index) {
        let (at, index) = choose|at: int, index: int| leftmost_longest(haystack, patterns, start, at, index);
        let stop = at + patterns[index].len();
        if stop <= at {
            haystack.subrange(end, haystack.len() as int)
        } else if at < end {
            run(haystack, patterns, replacements, at + 1, if stop > end { stop } else { end })
        } else {
            haystack.subrange(end, at) + replacements[index] + run(haystack, patterns, replacements, at + 1, stop)
        }
    } else {
        haystack.subrange(end, haystack.len() as int)
    }
}

pub(crate) open spec fn scrub(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, replacements: Seq<Seq<u8>>) -> Seq<u8> {
    run(haystack, patterns, replacements, 0, 0)
}

#[cfg(verus_keep_ghost)]
pub(crate) enum Piece {
    Raw(int, int),
    Mark(int),
}

pub(crate) open spec fn pieces(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, start: int, end: int) -> Seq<Piece>
    decreases haystack.len() - start,
{
    if 0 <= start <= end <= haystack.len() && exists|at: int, index: int| leftmost_longest(haystack, patterns, start, at, index) {
        let (at, index) = choose|at: int, index: int| leftmost_longest(haystack, patterns, start, at, index);
        let stop = at + patterns[index].len();
        if stop <= at {
            seq![Piece::Raw(end, haystack.len() as int)]
        } else if at < end {
            pieces(haystack, patterns, at + 1, if stop > end { stop } else { end })
        } else {
            seq![Piece::Raw(end, at), Piece::Mark(index)] + pieces(haystack, patterns, at + 1, stop)
        }
    } else {
        seq![Piece::Raw(end, haystack.len() as int)]
    }
}

pub(crate) open spec fn shown(haystack: Seq<u8>, replacements: Seq<Seq<u8>>, piece: Piece) -> Seq<u8> {
    match piece {
        Piece::Raw(low, high) => haystack.subrange(low, high),
        Piece::Mark(index) => replacements[index],
    }
}

pub(crate) open spec fn render(haystack: Seq<u8>, replacements: Seq<Seq<u8>>, parts: Seq<Piece>) -> Seq<u8>
    decreases parts.len(),
{
    if parts.len() == 0 {
        Seq::empty()
    } else {
        shown(haystack, replacements, parts[0]) + render(haystack, replacements, parts.drop_first())
    }
}

pub(crate) open spec fn misses(piece: Piece, at: int, length: int) -> bool {
    match piece {
        Piece::Raw(low, high) => high <= at || at + length <= low,
        Piece::Mark(_) => true,
    }
}

pub(crate) open spec fn covered_up_to(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, start: int, end: int) -> bool {
    forall|at: int, index: int|
        at < start && 0 <= index < patterns.len() && #[trigger] occurs(haystack, at, patterns[index]) ==> at
            + patterns[index].len() <= end
}

pub(crate) open spec fn reports(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, hit: Option<(usize, usize, usize)>) -> bool {
    match hit {
        Some((start, end, index)) => leftmost_longest(haystack, patterns, from, start as int, index as int)
            && end == start + patterns[index as int].len(),
        None => none_from(haystack, patterns, from),
    }
}

pub(crate) open spec fn none_between(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, stop: int) -> bool {
    forall|at: int, other: int|
        from <= at < stop && 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other])
}

pub(crate) open spec fn reports_before(
    haystack: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    from: int,
    stop: int,
    hit: Option<(usize, usize, usize)>,
) -> bool {
    match hit {
        Some((start, end, index)) => if start < stop {
            leftmost_longest(haystack, patterns, from, start as int, index as int) && end == start + patterns[index as int].len()
        } else {
            none_between(haystack, patterns, from, stop)
        },
        None => none_between(haystack, patterns, from, stop),
    }
}

pub(crate) open spec fn texts(slices: Seq<&[u8]>) -> Seq<Seq<u8>> {
    slices.map_values(|slice: &[u8]| slice@)
}

pub(crate) uninterp spec fn patterns(matcher: AhoCorasick) -> Seq<Seq<u8>>;

pub(crate) open spec fn pats(matcher: Option<&AhoCorasick>) -> Seq<Seq<u8>> {
    match matcher {
        Some(matcher) => patterns(*matcher),
        None => Seq::empty(),
    }
}

pub(crate) open spec fn tables_fit(values: Seq<Seq<u8>>, borders: Seq<Borders>) -> bool {
    &&& values.len() == borders.len()
    &&& forall|k: int| 0 <= k < values.len() ==> values[k].len() > 0 && failure(values[k], #[trigger] borders[k]@)
}

pub(crate) open spec fn streams(
    matcher: Option<&AhoCorasick>,
    values: Seq<&[u8]>,
    borders: Seq<Borders>,
    replacements: Seq<&[u8]>,
) -> bool {
    &&& tables_fit(texts(values), borders)
    &&& pats(matcher) == texts(values)
    &&& replacements.len() == values.len()
}

pub(crate) open spec fn agrees(
    emitted: Seq<u8>,
    pending: Seq<u8>,
    covered: int,
    received: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
) -> bool {
    forall|rest: Seq<u8>|
        emitted + run(pending + rest, patterns, replacements, 0, covered) == #[trigger] scrub(received + rest, patterns, replacements)
}

#[verifier::external_body]
fn find(matcher: &AhoCorasick, haystack: &[u8], from: usize) -> (hit: Option<(usize, usize, usize)>)
    ensures
        hit matches Some((start, end, index)) ==> from <= start <= end <= haystack.len() && index < patterns(*matcher).len(),
        nonempty(patterns(*matcher)) ==> reports(haystack@, patterns(*matcher), from as int, hit),
{
    if from > haystack.len() {
        return None;
    }
    matcher
        .find(Input::new(haystack).span(from..haystack.len()))
        .map(|found| (found.start(), found.end(), found.pattern().as_usize()))
}

#[verifier::external_body]
pub(crate) fn automaton(words: &[&[u8]]) -> (r: Option<AhoCorasick>)
    ensures
        r matches Some(matcher) ==> patterns(matcher) == texts(words@),
{
    AhoCorasickBuilder::new().match_kind(MatchKind::LeftmostLongest).build(words).ok()
}

proof fn shorter_is_a_border(text: Seq<u8>, pattern: Seq<u8>, m: int, k: int)
    requires
        ends_with(text, pattern, m),
        ends_with(text, pattern, k),
        k < m,
    ensures
        border(pattern, m, k),
{
    let prefix = pattern.subrange(0, m);
    assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == prefix[prefix.len() - k + j] by {
        assert(pattern[m - k + j] == text[text.len() - m + (m - k + j)]);
        assert(pattern[j] == text[text.len() - k + j]);
    }
}

proof fn border_of_a_match(text: Seq<u8>, pattern: Seq<u8>, m: int, k: int)
    requires
        ends_with(text, pattern, m),
        border(pattern, m, k),
    ensures
        ends_with(text, pattern, k),
{
    let prefix = pattern.subrange(0, m);
    assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == text[text.len() - k + j] by {
        assert(pattern[j] == prefix[prefix.len() - k + j]);
        assert(pattern[m - k + j] == text[text.len() - m + (m - k + j)]);
    }
}

proof fn one_more_byte(text: Seq<u8>, pattern: Seq<u8>, byte: u8, k: int)
    requires
        0 <= k,
    ensures
        ends_with(text.push(byte), pattern, k + 1) == (ends_with(text, pattern, k) && k < pattern.len() && pattern[k] == byte),
{
    let longer = text.push(byte);
    if ends_with(longer, pattern, k + 1) {
        assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == text[text.len() - k + j] by {
            assert(pattern[j] == longer[longer.len() - (k + 1) + j]);
        }
        assert(pattern[k] == longer[longer.len() - (k + 1) + k]);
    }
    if ends_with(text, pattern, k) && k < pattern.len() && pattern[k] == byte {
        assert forall|j: int| 0 <= j < k + 1 implies #[trigger] pattern[j] == longer[longer.len() - (k + 1) + j] by {
            if j < k {
                assert(pattern[j] == text[text.len() - k + j]);
            }
        }
    }
}

fn advance(
    pattern: &[u8],
    table: &[usize],
    matched: usize,
    byte: u8,
    Ghost(text): Ghost<Seq<u8>>,
    Ghost(bound): Ghost<int>,
) -> (r: usize)
    requires
        matched < bound <= pattern.len(),
        table.len() == pattern.len(),
        forall|i: int| 0 <= i < table.len() ==> #[trigger] table@[i] <= i,
    ensures
        r <= matched + 1,
        ({
            &&& forall|i: int| 0 <= i < matched ==> longest_border(pattern@, i + 1, #[trigger] table@[i] as int)
            &&& ends_with(text, pattern@, matched as int)
            &&& forall|k: int| #[trigger] ends_with(text, pattern@, k) && k < bound ==> k <= matched
        }) ==> ({
            &&& ends_with(text.push(byte), pattern@, r as int)
            &&& forall|k: int| #[trigger] ends_with(text.push(byte), pattern@, k) && k <= bound ==> k <= r
        }),
{
    let ghost valid = {
        &&& forall|i: int| 0 <= i < matched ==> longest_border(pattern@, i + 1, #[trigger] table@[i] as int)
        &&& ends_with(text, pattern@, matched as int)
        &&& forall|k: int| #[trigger] ends_with(text, pattern@, k) && k < bound ==> k <= matched
    };
    let mut m = matched;
    while m > 0 && byte != pattern[m]
        invariant
            m <= matched < bound <= pattern.len(),
            table.len() == pattern.len(),
            forall|i: int| 0 <= i < table.len() ==> #[trigger] table@[i] <= i,
            valid ==> forall|i: int| 0 <= i < matched ==> longest_border(pattern@, i + 1, #[trigger] table@[i] as int),
            valid ==> ends_with(text, pattern@, matched as int),
            valid ==> forall|k: int| #[trigger] ends_with(text, pattern@, k) && k < bound ==> k <= matched,
            valid ==> ends_with(text, pattern@, m as int),
            valid ==> forall|k: int| m < k <= matched && #[trigger] ends_with(text, pattern@, k) ==> pattern@[k] != byte,
        decreases m,
    {
        proof {
            if valid {
                let next = table@[m - 1] as int;
                assert(longest_border(pattern@, (m - 1) + 1, table@[m - 1] as int));
                border_of_a_match(text, pattern@, m as int, next);
                assert forall|k: int| next < k <= matched && #[trigger] ends_with(text, pattern@, k) implies pattern@[k] != byte by {
                    if k < m {
                        shorter_is_a_border(text, pattern@, m as int, k);
                    }
                }
            }
        }
        m = table[m - 1];
    }
    let ghost stopped = m;
    if byte == pattern[m] {
        m += 1;
    }
    proof {
        if valid {
            let longer = text.push(byte);
            if byte == pattern@[stopped as int] {
                one_more_byte(text, pattern@, byte, stopped as int);
            }
            assert forall|k: int| #[trigger] ends_with(longer, pattern@, k) && k <= bound implies k <= m by {
                if k > 0 {
                    one_more_byte(text, pattern@, byte, k - 1);
                }
            }
        }
    }
    m
}

pub(crate) struct Borders {
    table: Vec<usize>,
}

impl View for Borders {
    type V = Seq<usize>;

    closed spec fn view(&self) -> Seq<usize> {
        self.table@
    }
}

impl Borders {
    #[verifier::type_invariant]
    spec fn small(self) -> bool {
        forall|i: int| 0 <= i < self.table.len() ==> #[trigger] self.table@[i] <= i
    }

    #[allow(clippy::use_self)]
    pub(crate) fn new(pattern: &[u8]) -> (r: Self)
        ensures
            failure(pattern@, r@),
    {
        let n = pattern.len();
        let mut table = vec![0usize; n];
        if n == 0 {
            return Borders { table };
        }
        proof {
            assert forall|other: int| #[trigger] border(pattern@, 1, other) implies other <= 0 by {}
            assert(longest_border(pattern@, 1int, table@[0] as int));
        }
        let mut i = 1;
        while i < n
            invariant
                1 <= i <= n == pattern.len(),
                table.len() == n,
                forall|j: int| 0 <= j < n ==> #[trigger] table@[j] <= j,
                forall|j: int| 0 <= j < i ==> longest_border(pattern@, j + 1, #[trigger] table@[j] as int),
            decreases n - i,
        {
            let matched = table[i - 1];
            let ghost text = pattern@.subrange(0, i as int);
            proof {
                assert(longest_border(pattern@, (i - 1) + 1, table@[i - 1] as int));
                assert forall|k: int| #[trigger] ends_with(text, pattern@, k) && k < i implies k <= matched by {
                    assert(border(pattern@, i as int, k));
                }
            }
            let r = advance(pattern, &table, matched, pattern[i], Ghost(text), Ghost(i as int));
            proof {
                assert(text.push(pattern@[i as int]) =~= pattern@.subrange(0, i + 1));
                assert forall|other: int| #[trigger] border(pattern@, i + 1, other) implies other <= r by {
                    assert(ends_with(text.push(pattern@[i as int]), pattern@, other));
                }
            }
            table[i] = r;
            i += 1;
        }
        Borders { table }
    }

    pub(crate) fn step(&self, pattern: &[u8], matched: usize, byte: u8, Ghost(text): Ghost<Seq<u8>>) -> (r: (usize, bool))
        ensures
            pattern.len() > 0 ==> r.0 < pattern.len(),
            pattern.len() > 0 && failure(pattern@, self@) && longest_held(text, pattern@, matched as int) ==> {
                &&& longest_held(text.push(byte), pattern@, r.0 as int)
                &&& r.1 == ends_with(text.push(byte), pattern@, pattern.len() as int)
            },
    {
        proof {
            use_type_invariant(self);
        }
        if pattern.is_empty() || pattern.len() != self.table.len() || matched >= pattern.len() {
            return (0, false);
        }
        let ghost valid = failure(pattern@, self@) && longest_held(text, pattern@, matched as int);
        proof {
            if valid {
                assert forall|k: int| #[trigger] ends_with(text, pattern@, k) && k < pattern.len() implies k <= matched by {
                    assert(held(text, pattern@, k));
                }
            }
        }
        let next = advance(pattern, &self.table, matched, byte, Ghost(text), Ghost(pattern.len() as int));
        let ghost longer = text.push(byte);
        if next == pattern.len() {
            let reset = self.table[next - 1];
            proof {
                if valid {
                    assert(longest_border(pattern@, (next - 1) + 1, self.table@[next - 1] as int));
                    assert(pattern@.subrange(0, pattern.len() as int) =~= pattern@);
                    border_of_a_match(longer, pattern@, next as int, reset as int);
                    assert forall|other: int| #[trigger] held(longer, pattern@, other) implies other <= reset by {
                        shorter_is_a_border(longer, pattern@, next as int, other);
                    }
                }
            }
            (reset, true)
        } else {
            proof {
                if valid {
                    assert forall|other: int| #[trigger] held(longer, pattern@, other) implies other <= next by {
                        assert(ends_with(longer, pattern@, other));
                    }
                    if ends_with(longer, pattern@, pattern.len() as int) {
                        assert(pattern.len() <= next);
                    }
                }
            }
            (next, false)
        }
    }

    pub(crate) fn overlap(&self, pattern: &[u8], input: &[u8]) -> (r: usize)
        ensures
            r <= input.len(),
            pattern.len() > 0 && failure(pattern@, self@) ==> longest_held(input@, pattern@, r as int),
    {
        if pattern.is_empty() {
            return input.len();
        }
        let ghost valid = failure(pattern@, self@);
        let from = if input.len() >= pattern.len() { input.len() - (pattern.len() - 1) } else { 0 };
        let mut matched: usize = 0;
        let mut j: usize = from;
        proof {
            assert forall|other: int| #[trigger] held(input@.subrange(from as int, from as int), pattern@, other) implies other <= 0 by {}
        }
        while j < input.len()
            invariant
                from <= j <= input.len(),
                matched <= j - from,
                matched < pattern.len(),
                valid == failure(pattern@, self@),
                valid ==> longest_held(input@.subrange(from as int, j as int), pattern@, matched as int),
            decreases input.len() - j,
        {
            let ghost text = input@.subrange(from as int, j as int);
            let next = if matched == 0 && input[j] != pattern[0] {
                proof {
                    if valid {
                        a_miss_from_nothing_holds_nothing(text, pattern@, input@[j as int]);
                    }
                }
                0
            } else {
                self.step(pattern, matched, input[j], Ghost(text)).0
            };
            proof {
                assert(text.push(input@[j as int]) =~= input@.subrange(from as int, j + 1));
                if valid {
                    assert(held(input@.subrange(from as int, j + 1), pattern@, next as int));
                }
            }
            if next > j + 1 - from {
                return input.len();
            }
            matched = next;
            j += 1;
        }
        proof {
            if valid {
                let tail = input@.subrange(from as int, input.len() as int);
                a_tail_holds_what_the_whole_holds(input@, pattern@, from as int);
                assert(held(tail, pattern@, matched as int));
                assert forall|other: int| #[trigger] held(input@, pattern@, other) implies other <= matched by {
                    assert(held(tail, pattern@, other));
                }
            }
        }
        matched
    }
}

proof fn a_tail_holds_what_the_whole_holds(input: Seq<u8>, pattern: Seq<u8>, from: int)
    requires
        0 <= from <= input.len(),
        from == 0 || input.len() - from == pattern.len() - 1,
    ensures
        forall|k: int| #[trigger] held(input.subrange(from, input.len() as int), pattern, k) == held(input, pattern, k),
{
    let tail = input.subrange(from, input.len() as int);
    assert forall|k: int| #[trigger] held(tail, pattern, k) == held(input, pattern, k) by {
        if held(tail, pattern, k) {
            assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == input[input.len() - k + j] by {
                assert(pattern[j] == tail[tail.len() - k + j]);
            }
        }
        if held(input, pattern, k) {
            assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == tail[tail.len() - k + j] by {
                assert(pattern[j] == input[input.len() - k + j]);
            }
        }
    }
}

proof fn a_secret_cut_by_the_end_is_held_back(input: Seq<u8>, rest: Seq<u8>, secret: Seq<u8>, start: int, kept: int)
    requires
        0 <= kept,
        forall|other: int| #[trigger] held(input, secret, other) ==> other <= kept,
        occurs(input + rest, start, secret),
        input.len() < start + secret.len(),
    ensures
        input.len() - kept <= start,
{
    if start < input.len() {
        let k = input.len() - start;
        let whole = input + rest;
        assert forall|j: int| 0 <= j < k implies #[trigger] secret[j] == input[input.len() - k + j] by {
            assert(secret[j] == whole[start + j]);
        }
        assert(held(input, secret, k));
    }
}

pub(crate) fn hold(values: &[&[u8]], borders: &[Borders], input: &[u8]) -> (r: usize)
    ensures
        r <= input.len(),
        tables_fit(texts(values@), borders@) ==> {
            &&& r == 0 || exists|k: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, r as int)
            &&& forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other) ==> other <= r
            &&& forall|rest: Seq<u8>| #[trigger] settled(input@, rest, texts(values@), input.len() - r)
        },
{
    if values.len() != borders.len() {
        return input.len();
    }
    let ghost fit = tables_fit(texts(values@), borders@);
    let mut retained: usize = 0;
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len() == borders.len(),
            retained <= input.len(),
            fit == tables_fit(texts(values@), borders@),
            fit ==> retained == 0 || exists|i: int| 0 <= i < k && #[trigger] held(input@, values@[i]@, retained as int),
            fit ==> forall|i: int, other: int| 0 <= i < k && #[trigger] held(input@, values@[i]@, other) ==> other <= retained,
        decreases values.len() - k,
    {
        let one = borders[k].overlap(values[k], input);
        proof {
            if fit {
                assert(texts(values@)[k as int] == values@[k as int]@);
                assert(failure(values@[k as int]@, borders@[k as int]@));
            }
        }
        if one > retained {
            retained = one;
        }
        k += 1;
    }
    proof {
        if fit {
            let ps = texts(values@);
            assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other) implies other <= retained by {
                assert(ps[k] == values@[k]@);
            }
            a_held_back_tail_settles(input@, ps, retained as int);
        }
    }
    retained
}

proof fn a_held_back_tail_settles(input: Seq<u8>, patterns: Seq<Seq<u8>>, retained: int)
    requires
        0 <= retained <= input.len(),
        forall|k: int, other: int| 0 <= k < patterns.len() && #[trigger] held(input, patterns[k], other) ==> other <= retained,
    ensures
        forall|rest: Seq<u8>| #[trigger] settled(input, rest, patterns, input.len() - retained),
{
    assert forall|rest: Seq<u8>| #[trigger] settled(input, rest, patterns, input.len() - retained) by {
        assert forall|start: int, index: int|
            start < input.len() - retained && 0 <= index < patterns.len() && #[trigger] occurs(input + rest, start, patterns[index])
            implies start + patterns[index].len() <= input.len() by {
            if start + patterns[index].len() > input.len() {
                assert forall|other: int| #[trigger] held(input, patterns[index], other) implies other <= retained by {}
                a_secret_cut_by_the_end_is_held_back(input, rest, patterns[index], start, retained);
            }
        }
    }
}

proof fn a_suffix_holds_what_fits(input: Seq<u8>, pattern: Seq<u8>, from: int)
    requires
        0 <= from <= input.len(),
    ensures
        forall|k: int| #[trigger] held(input.subrange(from, input.len() as int), pattern, k) ==> held(input, pattern, k),
        forall|k: int| k <= input.len() - from && #[trigger] held(input, pattern, k) ==> held(input.subrange(from, input.len() as int), pattern, k),
{
    let tail = input.subrange(from, input.len() as int);
    assert forall|k: int| #[trigger] held(tail, pattern, k) implies held(input, pattern, k) by {
        assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == input[input.len() - k + j] by {
            assert(pattern[j] == tail[tail.len() - k + j]);
        }
    }
    assert forall|k: int| k <= input.len() - from && #[trigger] held(input, pattern, k) implies held(tail, pattern, k) by {
        assert forall|j: int| 0 <= j < k implies #[trigger] pattern[j] == tail[tail.len() - k + j] by {
            assert(pattern[j] == input[input.len() - k + j]);
        }
    }
}

const HOLD_PREFIX: usize = 8;
const SHORT_TRIE_THRESHOLD: usize = 1024;
const LONG_INDEX_THRESHOLD: usize = 32_768;

#[derive(Clone, Copy)]
struct ByteSet {
    w0: u64,
    w1: u64,
    w2: u64,
    w3: u64,
}

impl ByteSet {
    spec fn word(self, idx: int) -> u64 {
        if idx == 0 {
            self.w0
        } else if idx == 1 {
            self.w1
        } else if idx == 2 {
            self.w2
        } else {
            self.w3
        }
    }

    spec fn contains_spec(self, byte: u8) -> bool {
        let idx = (byte as int) / 64;
        let bit = (byte as int) % 64;
        ((self.word(idx) >> (bit as u64)) & 1u64) != 0u64
    }

    #[allow(clippy::use_self)]
    fn empty() -> (r: Self)
        ensures
            forall|b: u8| !#[trigger] r.contains_spec(b),
    {
        let r = ByteSet { w0: 0, w1: 0, w2: 0, w3: 0 };
        proof {
            assert forall|b: u8| !#[trigger] r.contains_spec(b) by {
                let bit = ((b as int) % 64) as u64;
                assert(((0u64 >> bit) & 1u64) == 0u64) by (bit_vector);
            }
        }
        r
    }

    #[allow(clippy::cast_lossless)]
    fn insert(&mut self, byte: u8)
        ensures
            final(self).contains_spec(byte),
            forall|b: u8| #[trigger] old(self).contains_spec(b) ==> final(self).contains_spec(b),
    {
        let idx = byte / 64;
        let bit = (byte % 64) as u64;
        let mask = 1u64 << bit;
        let ghost before = *self;
        if idx == 0 {
            self.w0 |= mask;
        } else if idx == 1 {
            self.w1 |= mask;
        } else if idx == 2 {
            self.w2 |= mask;
        } else {
            self.w3 |= mask;
        }
        proof {
            let old_w = before.word(idx as int);
            assert((((old_w | (1u64 << bit)) >> bit) & 1u64) != 0u64) by (bit_vector)
                requires bit < 64u64;
            assert(self.contains_spec(byte));
            assert forall|b: u8| #[trigger] before.contains_spec(b) implies self.contains_spec(b) by {
                let b_idx = (b as int) / 64;
                let b_bit = ((b as int) % 64) as u64;
                if b_idx == idx as int {
                    assert((((old_w >> b_bit) & 1u64) != 0u64)
                        ==> ((((old_w | mask) >> b_bit) & 1u64) != 0u64)) by (bit_vector);
                }
            }
        };
    }

    fn union_with(&mut self, other: Self)
        ensures
            forall|b: u8| #[trigger] old(self).contains_spec(b) ==> final(self).contains_spec(b),
            forall|b: u8| #[trigger] other.contains_spec(b) ==> final(self).contains_spec(b),
    {
        let ghost before = *self;
        self.w0 |= other.w0;
        self.w1 |= other.w1;
        self.w2 |= other.w2;
        self.w3 |= other.w3;
        proof {
            assert forall|b: u8| #[trigger] before.contains_spec(b) implies self.contains_spec(b) by {
                let b_idx = (b as int) / 64;
                let b_bit = ((b as int) % 64) as u64;
                let ow = before.word(b_idx);
                let rw = other.word(b_idx);
                assert((((ow >> b_bit) & 1u64) != 0u64) ==> ((((ow | rw) >> b_bit) & 1u64) != 0u64)) by (bit_vector);
            }
            assert forall|b: u8| #[trigger] other.contains_spec(b) implies self.contains_spec(b) by {
                let b_idx = (b as int) / 64;
                let b_bit = ((b as int) % 64) as u64;
                let ow = before.word(b_idx);
                let rw = other.word(b_idx);
                assert((((rw >> b_bit) & 1u64) != 0u64) ==> ((((ow | rw) >> b_bit) & 1u64) != 0u64)) by (bit_vector);
            }
        };
    }

    #[allow(clippy::cast_lossless)]
    fn contains(&self, byte: u8) -> (r: bool)
        ensures
            r == self.contains_spec(byte),
    {
        let idx = byte / 64;
        let bit = (byte % 64) as u64;
        let word = if idx == 0 {
            self.w0
        } else if idx == 1 {
            self.w1
        } else if idx == 2 {
            self.w2
        } else {
            self.w3
        };
        ((word >> bit) & 1u64) != 0
    }
}

proof fn a_missing_last_byte_holds_nothing(input: Seq<u8>, pattern: Seq<u8>)
    requires
        input.len() > 0,
        forall|j: int| 0 <= j && j + 1 < pattern.len() ==> #[trigger] pattern[j] != input[input.len() - 1],
    ensures
        forall|k: int| #[trigger] held(input, pattern, k) ==> k == 0,
{
    assert forall|k: int| #[trigger] held(input, pattern, k) implies k == 0 by {
        if k > 0 {
            assert(pattern[k - 1] == input[input.len() - k + (k - 1)]);
        }
    }
}

spec fn ends_with_seq(text: Seq<u8>, suffix: Seq<u8>) -> bool {
    &&& suffix.len() <= text.len()
    &&& forall|j: int| 0 <= j < suffix.len() ==> #[trigger] suffix[j] == text[text.len() - suffix.len() + j]
}

spec fn short_prefix(patterns: Seq<Seq<u8>>, w: Seq<u8>, cap: int) -> bool {
    w.len() == 0 || (
        w.len() < cap
        && exists|p: int| 0 <= p < patterns.len() && w.len() < patterns[p].len()
            && #[trigger] patterns[p].subrange(0, w.len() as int) == w
    )
}

spec fn longest_short(text: Seq<u8>, patterns: Seq<Seq<u8>>, cap: int, w: Seq<u8>) -> bool {
    &&& short_prefix(patterns, w, cap)
    &&& ends_with_seq(text, w)
    &&& forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(text, other)
        ==> other.len() <= w.len()
}

proof fn suffix_of_suffix(text: Seq<u8>, long: Seq<u8>, short: Seq<u8>)
    requires
        ends_with_seq(text, long),
        ends_with_seq(long, short),
    ensures
        ends_with_seq(text, short),
{
    assert forall|j: int| 0 <= j < short.len() implies #[trigger] short[j] == text[text.len() - short.len() + j] by {
        let offset = long.len() - short.len() + j;
        assert(short[j] == long[offset]);
        assert(long[offset] == text[text.len() - long.len() + offset]);
    }
}

proof fn shorter_suffix_fits_drop_first(text: Seq<u8>, long: Seq<u8>, short: Seq<u8>)
    requires
        ends_with_seq(text, long),
        ends_with_seq(text, short),
        short.len() < long.len(),
    ensures
        ends_with_seq(long.drop_first(), short),
{
    let df = long.drop_first();
    assert forall|j: int| 0 <= j < short.len() implies #[trigger] short[j] == df[df.len() - short.len() + j] by {
        let pos = long.len() - short.len() + j;
        assert(df[df.len() - short.len() + j] == long[pos]);
        assert(long[pos] == text[text.len() - long.len() + pos]);
        assert(short[j] == text[text.len() - short.len() + j]);
    }
}

proof fn equal_len_suffixes_equal(text: Seq<u8>, a: Seq<u8>, b: Seq<u8>)
    requires
        ends_with_seq(text, a),
        ends_with_seq(text, b),
        a.len() == b.len(),
    ensures
        a =~= b,
{
    assert forall|j: int| 0 <= j < a.len() implies a[j] == b[j] by {
        assert(a[j] == text[text.len() - a.len() + j]);
        assert(b[j] == text[text.len() - b.len() + j]);
    }
}

proof fn ends_with_push(text: Seq<u8>, byte: u8, w: Seq<u8>)
    requires
        w.len() > 0,
    ensures
        ends_with_seq(text.push(byte), w) == (ends_with_seq(text, w.drop_last()) && w[w.len() - 1] == byte),
{
    let longer = text.push(byte);
    let init = w.drop_last();
    if ends_with_seq(longer, w) {
        assert forall|j: int| 0 <= j < init.len() implies #[trigger] init[j] == text[text.len() - init.len() + j] by {
            assert(init[j] == w[j]);
            assert(w[j] == longer[longer.len() - w.len() + j]);
        }
        assert(w[w.len() - 1] == longer[longer.len() - w.len() + (w.len() - 1)]);
    }
    if ends_with_seq(text, init) && w[w.len() - 1] == byte {
        assert forall|j: int| 0 <= j < w.len() implies #[trigger] w[j] == longer[longer.len() - w.len() + j] by {
            if j < init.len() {
                assert(w[j] == init[j]);
                assert(init[j] == text[text.len() - init.len() + j]);
            }
        }
    }
}

proof fn short_prefix_drop_last(patterns: Seq<Seq<u8>>, w: Seq<u8>, cap: int)
    requires
        short_prefix(patterns, w, cap),
        w.len() > 0,
    ensures
        short_prefix(patterns, w.drop_last(), cap),
{
    let init = w.drop_last();
    if init.len() > 0 {
        let p = choose|p: int| 0 <= p < patterns.len() && w.len() < patterns[p].len()
            && #[trigger] patterns[p].subrange(0, w.len() as int) == w;
        assert(patterns[p].subrange(0, init.len() as int) =~= init);
    }
}

proof fn short_prefix_matches_held(text: Seq<u8>, patterns: Seq<Seq<u8>>, cap: int, w: Seq<u8>)
    requires
        longest_short(text, patterns, cap, w),
    ensures
        w.len() == 0 || exists|p: int| 0 <= p < patterns.len() && #[trigger] held(text, patterns[p], w.len() as int),
        forall|p: int, k: int| 0 <= p < patterns.len() && k < cap && #[trigger] held(text, patterns[p], k)
            ==> k <= w.len(),
{
    if w.len() > 0 {
        let p = choose|p: int| 0 <= p < patterns.len() && w.len() < patterns[p].len()
            && #[trigger] patterns[p].subrange(0, w.len() as int) == w;
        assert forall|j: int| 0 <= j < w.len() implies #[trigger] patterns[p][j] == text[text.len() - w.len() + j] by {
            assert(patterns[p][j] == patterns[p].subrange(0, w.len() as int)[j]);
            assert(w[j] == text[text.len() - w.len() + j]);
        }
        assert(held(text, patterns[p], w.len() as int));
    }
    assert forall|p: int, k: int| 0 <= p < patterns.len() && k < cap && #[trigger] held(text, patterns[p], k)
        implies k <= w.len() by {
        if k > 0 {
            let pref = patterns[p].subrange(0, k);
            assert(short_prefix(patterns, pref, cap));
            assert forall|j: int| 0 <= j < k implies #[trigger] pref[j] == text[text.len() - k + j] by {
                assert(pref[j] == patterns[p][j]);
            }
            assert(ends_with_seq(text, pref));
        }
    }
}

struct ShortTrie {
    cap: usize,
    root: Vec<usize>,
    depth: Vec<usize>,
    fail: Vec<usize>,
    edge_start: Vec<usize>,
    edge_end: Vec<usize>,
    edge_byte: Vec<u8>,
    edge_next: Vec<usize>,
    #[allow(dead_code)]
    words: Ghost<Seq<Seq<u8>>>,
}

spec fn csr_well_formed(
    root: Seq<usize>,
    depth: Seq<usize>,
    edge_start: Seq<usize>,
    edge_end: Seq<usize>,
    edge_byte: Seq<u8>,
    edge_next: Seq<usize>,
    words: Seq<Seq<u8>>,
    patterns: Seq<Seq<u8>>,
    cap: int,
) -> bool {
    let n = depth.len();
    &&& cap >= 1
    &&& n > 0
    &&& words.len() == n
    &&& edge_start.len() == n
    &&& edge_end.len() == n
    &&& edge_byte.len() == edge_next.len()
    &&& root.len() == 256
    &&& words[0] == Seq::<u8>::empty()
    &&& depth[0] == 0
    &&& forall|s: int| 0 <= s < n ==> {
        &&& (#[trigger] words[s]).len() == depth[s]
        &&& short_prefix(patterns, words[s], cap)
        &&& edge_start[s] <= edge_end[s] <= edge_byte.len()
        &&& (s == 0 <==> depth[s] == 0)
    }
    &&& forall|s: int, e: int| 0 <= s < n && #[trigger] edge_start[s] <= e < edge_end[s] ==> {
        let t = #[trigger] edge_next[e] as int;
        &&& 0 < t < n
        &&& words[t] == words[s].push(edge_byte[e])
    }
    &&& forall|b: int| 0 <= b < 256 ==> {
        let t = #[trigger] root[b] as int;
        &&& 0 <= t < n
        &&& if t != 0 {
            words[t] == seq![b as u8]
        } else {
            !short_prefix(patterns, seq![b as u8], cap)
        }
    }
    &&& forall|s: int, b: u8| 0 <= s < n && #[trigger] short_prefix(patterns, words[s].push(b), cap) ==>
        exists|e: int| edge_start[s] <= e < edge_end[s] && #[trigger] edge_byte[e] == b
}

spec fn fails_ready(
    depth: Seq<usize>,
    fail: Seq<usize>,
    words: Seq<Seq<u8>>,
    patterns: Seq<Seq<u8>>,
    cap: int,
    bound: int,
) -> bool {
    &&& fail.len() == depth.len()
    &&& fail[0] == 0
    &&& forall|s: int| 0 < s < depth.len() && depth[s] < bound ==> {
        let f = #[trigger] fail[s] as int;
        &&& 0 <= f < depth.len()
        &&& depth[f] < depth[s]
        &&& longest_short(words[s].drop_first(), patterns, cap, words[f])
    }
}

#[allow(clippy::too_many_arguments)]
fn csr_find_edge(
    edge_start: &[usize],
    edge_end: &[usize],
    edge_byte: &[u8],
    edge_next: &[usize],
    state: usize,
    byte: u8,
) -> (r: Option<usize>)
    requires
        state < edge_start.len(),
        edge_start.len() == edge_end.len(),
        edge_byte.len() == edge_next.len(),
        edge_start@[state as int] <= edge_end@[state as int] <= edge_byte.len(),
    ensures
        r matches Some(t) ==> exists|e: int|
            edge_start@[state as int] <= e < edge_end@[state as int]
            && #[trigger] edge_byte@[e] == byte
            && edge_next@[e] == t,
        r is None ==> forall|e: int|
            edge_start@[state as int] <= e < edge_end@[state as int] ==> #[trigger] edge_byte@[e] != byte,
{
    let mut e = edge_start[state];
    let end = edge_end[state];
    while e < end
        invariant
            edge_start@[state as int] <= e <= end == edge_end@[state as int] <= edge_byte.len() == edge_next.len(),
            forall|j: int| edge_start@[state as int] <= j < e ==> #[trigger] edge_byte@[j] != byte,
        decreases end - e,
    {
        if edge_byte[e] == byte {
            return Some(edge_next[e]);
        }
        e += 1;
    }
    None
}

spec fn csr_shape_bounded(
    root: Seq<usize>,
    depth: Seq<usize>,
    fail: Seq<usize>,
    edge_start: Seq<usize>,
    edge_end: Seq<usize>,
    edge_byte: Seq<u8>,
    edge_next: Seq<usize>,
    cap: int,
    bound: int,
) -> bool {
    let n = depth.len();
    &&& cap >= 1
    &&& n > 0
    &&& fail.len() == n
    &&& edge_start.len() == n
    &&& edge_end.len() == n
    &&& edge_byte.len() == edge_next.len()
    &&& root.len() == 256
    &&& depth[0] == 0
    &&& fail[0] == 0
    &&& forall|s: int| 0 <= s < n ==> {
        &&& #[trigger] edge_start[s] <= edge_end[s] <= edge_byte.len()
        &&& depth[s] < cap
        &&& (s == 0 <==> depth[s] == 0)
    }
    &&& forall|s: int| 0 < s < n && depth[s] < bound ==> {
        let f = #[trigger] fail[s] as int;
        &&& 0 <= f < n
        &&& depth[f] < depth[s]
    }
    &&& forall|s: int, e: int| 0 <= s < n && #[trigger] edge_start[s] <= e < edge_end[s] ==> {
        let t = #[trigger] edge_next[e] as int;
        &&& 0 < t < n
        &&& depth[t] == depth[s] + 1
    }
    &&& forall|b: int| 0 <= b < 256 ==> {
        let t = #[trigger] root[b] as int;
        &&& 0 <= t < n
        &&& (t != 0 ==> depth[t] == 1)
    }
}

proof fn well_formed_implies_shape(
    root: Seq<usize>,
    depth: Seq<usize>,
    fail: Seq<usize>,
    edge_start: Seq<usize>,
    edge_end: Seq<usize>,
    edge_byte: Seq<u8>,
    edge_next: Seq<usize>,
    words: Seq<Seq<u8>>,
    patterns: Seq<Seq<u8>>,
    cap: int,
    bound: int,
)
    requires
        csr_well_formed(root, depth, edge_start, edge_end, edge_byte, edge_next, words, patterns, cap),
        fails_ready(depth, fail, words, patterns, cap, bound),
    ensures
        csr_shape_bounded(root, depth, fail, edge_start, edge_end, edge_byte, edge_next, cap, bound),
{
    let n = depth.len();
    assert forall|s: int| 0 <= s < n implies ({
        &&& #[trigger] edge_start[s] <= edge_end[s] <= edge_byte.len()
        &&& depth[s] < cap
        &&& (s == 0 <==> depth[s] == 0)
    }) by {
        assert(words[s].len() == depth[s]);
        assert(short_prefix(patterns, words[s], cap));
    }
    assert forall|s: int| 0 < s < n && depth[s] < bound implies ({
        let f = #[trigger] fail[s] as int;
        &&& 0 <= f < n
        &&& depth[f] < depth[s]
    }) by {}
    assert forall|s: int, e: int| 0 <= s < n && #[trigger] edge_start[s] <= e < edge_end[s] implies ({
        let t = #[trigger] edge_next[e] as int;
        &&& 0 < t < n
        &&& depth[t] == depth[s] + 1
    }) by {
        let t = edge_next[e] as int;
        assert(words[t] == words[s].push(edge_byte[e]));
        assert(words[t].len() == depth[t]);
        assert(words[s].len() == depth[s]);
    }
    assert forall|b: int| 0 <= b < 256 implies ({
        let t = #[trigger] root[b] as int;
        &&& 0 <= t < n
        &&& (t != 0 ==> depth[t] == 1)
    }) by {
        let t = root[b] as int;
        if t != 0 {
            assert(words[t] == seq![b as u8]);
            assert(words[t].len() == depth[t]);
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn csr_step(
    root: &[usize],
    fail: &[usize],
    edge_start: &[usize],
    edge_end: &[usize],
    edge_byte: &[u8],
    edge_next: &[usize],
    state: usize,
    byte: u8,
    Ghost(depth): Ghost<Seq<usize>>,
    Ghost(words): Ghost<Seq<Seq<u8>>>,
    Ghost(patterns): Ghost<Seq<Seq<u8>>>,
    Ghost(cap): Ghost<int>,
    Ghost(bound): Ghost<int>,
    Ghost(text): Ghost<Seq<u8>>,
) -> (next: usize)
    requires
        csr_shape_bounded(root@, depth, fail@, edge_start@, edge_end@, edge_byte@, edge_next@, cap, bound),
        state < depth.len(),
        depth[state as int] < bound,
    ensures
        next < depth.len(),
        depth[next as int] <= depth[state as int] + 1,
        (csr_well_formed(root@, depth, edge_start@, edge_end@, edge_byte@, edge_next@, words, patterns, cap)
            && fails_ready(depth, fail@, words, patterns, cap, bound)
            && longest_short(text, patterns, cap, words[state as int]))
            ==> longest_short(text.push(byte), patterns, cap, words[next as int]),
{
    let ghost valid = csr_well_formed(root@, depth, edge_start@, edge_end@, edge_byte@, edge_next@, words, patterns, cap)
        && fails_ready(depth, fail@, words, patterns, cap, bound)
        && longest_short(text, patterns, cap, words[state as int]);
    if state == 0 {
        let next = root[byte as usize];
        proof {
            if valid {
                let longer = text.push(byte);
                if next != 0 {
                    assert(words[next as int] == seq![byte]);
                    assert(ends_with_seq(longer, seq![byte]));
                    assert(depth[next as int] == 1);
                } else {
                    assert(words[0] == Seq::<u8>::empty());
                    assert(ends_with_seq(longer, Seq::<u8>::empty()));
                }
                assert forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(longer, other)
                    implies other.len() <= words[next as int].len() by {
                    if other.len() > 0 {
                        ends_with_push(text, byte, other);
                        short_prefix_drop_last(patterns, other, cap);
                        assert(other.drop_last().len() <= words[0].len());
                        assert(other =~= seq![byte]);
                    }
                }
            }
        }
        return next;
    }
    let mut cur = state;
    while cur > 0
        invariant
            csr_shape_bounded(root@, depth, fail@, edge_start@, edge_end@, edge_byte@, edge_next@, cap, bound),
            cur < depth.len(),
            depth[cur as int] <= depth[state as int] < bound,
            valid == (csr_well_formed(root@, depth, edge_start@, edge_end@, edge_byte@, edge_next@, words, patterns, cap)
                && fails_ready(depth, fail@, words, patterns, cap, bound)
                && longest_short(text, patterns, cap, words[state as int])),
            valid ==> ends_with_seq(text, words[cur as int]),
            valid ==> forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(text, other)
                && other.len() > words[cur as int].len() ==> !short_prefix(patterns, other.push(byte), cap),
        decreases depth[cur as int],
    {
        if let Some(target) = csr_find_edge(edge_start, edge_end, edge_byte, edge_next, cur, byte) {
            proof {
                let e = choose|e: int|
                    edge_start@[cur as int] <= e < edge_end@[cur as int]
                    && #[trigger] edge_byte@[e] == byte
                    && edge_next@[e] == target;
                assert(depth[target as int] == depth[cur as int] + 1);
                if valid {
                    let longer = text.push(byte);
                    assert(words[target as int] == words[cur as int].push(byte));
                    assert(words[target as int].drop_last() =~= words[cur as int]);
                    ends_with_push(text, byte, words[target as int]);
                    assert(ends_with_seq(longer, words[target as int]));
                    assert forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(longer, other)
                        implies other.len() <= words[target as int].len() by {
                        if other.len() > 0 {
                            ends_with_push(text, byte, other);
                            short_prefix_drop_last(patterns, other, cap);
                            let init = other.drop_last();
                            assert(init.push(byte) =~= other);
                            if init.len() > words[cur as int].len() {
                                assert(!short_prefix(patterns, init.push(byte), cap));
                            }
                        }
                    }
                }
            }
            return target;
        }
        let next_cur = fail[cur];
        proof {
            assert(0 <= next_cur < depth.len());
            assert(depth[next_cur as int] < depth[cur as int]);
            if valid {
                let f_word = words[next_cur as int];
                let c_word = words[cur as int];
                assert(longest_short(c_word.drop_first(), patterns, cap, f_word));
                assert(ends_with_seq(c_word, c_word.drop_first())) by {
                    let df = c_word.drop_first();
                    assert forall|j: int| 0 <= j < df.len() implies #[trigger] df[j] == c_word[c_word.len() - df.len() + j] by {}
                }
                suffix_of_suffix(c_word, c_word.drop_first(), f_word);
                suffix_of_suffix(text, c_word, f_word);
                assert(!short_prefix(patterns, c_word.push(byte), cap)) by {
                    if short_prefix(patterns, c_word.push(byte), cap) {
                        let e = choose|e: int| edge_start@[cur as int] <= e < edge_end@[cur as int]
                            && #[trigger] edge_byte@[e] == byte;
                        assert(edge_byte@[e] != byte);
                    }
                }
                assert forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(text, other)
                    && other.len() > f_word.len() implies !short_prefix(patterns, other.push(byte), cap) by {
                    if other.len() < c_word.len() {
                        shorter_suffix_fits_drop_first(text, c_word, other);
                        assert(other.len() <= f_word.len());
                    } else if other.len() == c_word.len() {
                        equal_len_suffixes_equal(text, other, c_word);
                        assert(other.push(byte) =~= c_word.push(byte));
                    }
                }
            }
        }
        cur = next_cur;
    }
    let next = root[byte as usize];
    proof {
        if valid {
            let longer = text.push(byte);
            if next != 0 {
                assert(words[next as int] == seq![byte]);
                assert(ends_with_seq(longer, seq![byte]));
            } else {
                assert(words[0] == Seq::<u8>::empty());
                assert(ends_with_seq(longer, Seq::<u8>::empty()));
            }
            assert forall|other: Seq<u8>| #[trigger] short_prefix(patterns, other, cap) && ends_with_seq(longer, other)
                implies other.len() <= words[next as int].len() by {
                if other.len() > 0 {
                    ends_with_push(text, byte, other);
                    short_prefix_drop_last(patterns, other, cap);
                    let init = other.drop_last();
                    assert(init.push(byte) =~= other);
                    if init.len() > 0 {
                        assert(!short_prefix(patterns, init.push(byte), cap));
                    } else {
                        assert(other =~= seq![byte]);
                    }
                }
            }
        }
    }
    next
}

impl ShortTrie {
    #[verifier::type_invariant]
    spec fn shaped(self) -> bool {
        csr_shape_bounded(
            self.root@,
            self.depth@,
            self.fail@,
            self.edge_start@,
            self.edge_end@,
            self.edge_byte@,
            self.edge_next@,
            self.cap as int,
            self.cap as int,
        )
    }

    closed spec fn valid_for(self, patterns: Seq<Seq<u8>>) -> bool {
        &&& csr_well_formed(
            self.root@,
            self.depth@,
            self.edge_start@,
            self.edge_end@,
            self.edge_byte@,
            self.edge_next@,
            self.words@,
            patterns,
            self.cap as int,
        )
        &&& fails_ready(self.depth@, self.fail@, self.words@, patterns, self.cap as int, self.cap as int)
    }

    closed spec fn cap_spec(self) -> int {
        self.cap as int
    }

    #[allow(clippy::too_many_lines, clippy::use_self)]
    fn build(values: &[&[u8]], cap: usize) -> (r: Option<Self>)
        requires
            cap >= 1,
        ensures
            r matches Some(trie) ==> trie.valid_for(texts(values@)) && trie.cap_spec() == cap as int,
    {
        let ghost ps = texts(values@);
        let mut children: Vec<Vec<(u8, usize)>> = Vec::new();
        children.push(Vec::new());
        let mut depth: Vec<usize> = Vec::new();
        depth.push(0);
        let mut parent: Vec<usize> = Vec::new();
        parent.push(0);
        let mut parent_byte: Vec<u8> = Vec::new();
        parent_byte.push(0);
        let ghost mut words: Seq<Seq<u8>> = seq![Seq::<u8>::empty()];
        let mut edge_total: usize = 0;

        let mut p: usize = 0;
        while p < values.len()
            invariant
                p <= values.len(),
                ps == texts(values@),
                cap >= 1,
                children.len() == depth.len() == parent.len() == parent_byte.len() == words.len(),
                depth.len() > 0,
                words[0] == Seq::<u8>::empty(),
                depth@[0] == 0,
                edge_total == depth.len() - 1,
                forall|s: int| 0 <= s < depth.len() ==> {
                    &&& (#[trigger] words[s]).len() == depth@[s]
                    &&& short_prefix(ps, words[s], cap as int)
                    &&& (s == 0 <==> depth@[s] == 0)
                },
                forall|s: int| 0 < s < depth.len() ==> {
                    let par = #[trigger] parent@[s] as int;
                    &&& 0 <= par < depth.len()
                    &&& depth@[par] + 1 == depth@[s]
                    &&& words[s] == words[par].push(parent_byte@[s])
                    &&& exists|i: int| 0 <= i < children@[par].len()
                        && #[trigger] children@[par]@[i] == (parent_byte@[s], s as usize)
                },
                forall|s: int, i: int| 0 <= s < depth.len() && 0 <= i < children@[s].len() ==> {
                    let pair = #[trigger] children@[s]@[i];
                    let t = pair.1 as int;
                    &&& 0 < t < depth.len()
                    &&& words[t] == words[s].push(pair.0)
                },
                forall|s1: int, s2: int| 0 <= s1 < depth.len() && 0 <= s2 < depth.len()
                    && words[s1] == words[s2] ==> s1 == s2,
                forall|pi: int, l: int| #![trigger ps[pi].subrange(0, l)] 0 <= pi < p && 0 <= l < cap && l < ps[pi].len() ==>
                    exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[pi].subrange(0, l),
            decreases values.len() - p,
        {
            let pat = values[p];
            let limit = if pat.len() > 1 {
                let proper = pat.len() - 1;
                if proper < cap - 1 { proper } else { cap - 1 }
            } else {
                0
            };
            let mut cur: usize = 0;
            let mut d: usize = 0;
            proof {
                assert(ps[p as int] == pat@);
                assert(words[0] =~= ps[p as int].subrange(0, 0));
            }
            while d < limit
                invariant
                    p < values.len(),
                    pat == values@[p as int],
                    ps == texts(values@),
                    ps[p as int] == pat@,
                    cap >= 1,
                    limit <= cap - 1,
                    limit < pat.len() || limit == 0,
                    limit == if pat.len() > 1 {
                        if pat.len() - 1 < cap - 1 { pat.len() - 1 } else { cap - 1 }
                    } else {
                        0
                    },
                    d <= limit,
                    cur < depth.len(),
                    words[cur as int] == ps[p as int].subrange(0, d as int),
                    children.len() == depth.len() == parent.len() == parent_byte.len() == words.len(),
                    depth.len() > 0,
                    words[0] == Seq::<u8>::empty(),
                    depth@[0] == 0,
                    edge_total == depth.len() - 1,
                    forall|s: int| 0 <= s < depth.len() ==> {
                        &&& (#[trigger] words[s]).len() == depth@[s]
                        &&& short_prefix(ps, words[s], cap as int)
                        &&& (s == 0 <==> depth@[s] == 0)
                    },
                    forall|s: int| 0 < s < depth.len() ==> {
                        let par = #[trigger] parent@[s] as int;
                        &&& 0 <= par < depth.len()
                        &&& depth@[par] + 1 == depth@[s]
                        &&& words[s] == words[par].push(parent_byte@[s])
                        &&& exists|i: int| 0 <= i < children@[par].len()
                            && #[trigger] children@[par]@[i] == (parent_byte@[s], s as usize)
                    },
                    forall|s: int, i: int| 0 <= s < depth.len() && 0 <= i < children@[s].len() ==> {
                        let pair = #[trigger] children@[s]@[i];
                        let t = pair.1 as int;
                        &&& 0 < t < depth.len()
                        &&& words[t] == words[s].push(pair.0)
                    },
                    forall|s1: int, s2: int| 0 <= s1 < depth.len() && 0 <= s2 < depth.len()
                        && words[s1] == words[s2] ==> s1 == s2,
                    forall|pi: int, l: int| #![trigger ps[pi].subrange(0, l)] 0 <= pi < p && 0 <= l < cap && l < ps[pi].len() ==>
                        exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[pi].subrange(0, l),
                    forall|l: int| #![trigger ps[p as int].subrange(0, l)] 0 <= l <= d ==>
                        exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[p as int].subrange(0, l),
                decreases limit - d,
            {
                let b = pat[d];
                let mut found: Option<usize> = None;
                let mut ei: usize = 0;
                while ei < children[cur].len() && found.is_none()
                    invariant
                        cur < children.len(),
                        ei <= children@[cur as int].len(),
                        found matches Some(t) ==> exists|i: int| 0 <= i < children@[cur as int].len()
                            && #[trigger] children@[cur as int]@[i] == (b, t),
                        found is None ==> forall|i: int| 0 <= i < ei ==> (#[trigger] children@[cur as int]@[i]).0 != b,
                    decreases children@[cur as int].len() - ei,
                {
                    let (eb, et) = children[cur][ei];
                    if eb == b {
                        found = Some(et);
                    }
                    ei += 1;
                }
                let next_state = if let Some(t) = found {
                    proof {
                        let i = choose|i: int| 0 <= i < children@[cur as int].len()
                            && #[trigger] children@[cur as int]@[i] == (b, t);
                        assert(words[t as int] == words[cur as int].push(b));
                        assert(ps[p as int].subrange(0, d + 1) =~= words[cur as int].push(b));
                    }
                    t
                } else {
                    if depth.len() >= usize::MAX / 2 {
                        return None;
                    }
                    let new_s = depth.len();
                    let ghost new_w = words[cur as int].push(b);
                    let ghost old_words = words;
                    let ghost old_depth = depth@;
                    let ghost old_children = children@;
                    proof {
                        assert(ei == old_children[cur as int].len());
                        assert(ps[p as int].subrange(0, d + 1) =~= new_w);
                        assert(short_prefix(ps, new_w, cap as int));
                        assert forall|other: int| 0 <= other < old_words.len() implies old_words[other] != new_w by {
                            if old_words[other] == new_w {
                                assert(other > 0);
                                let par = parent@[other] as int;
                                assert(old_words[other] == old_words[par].push(parent_byte@[other]));
                                assert(old_words[par] =~= old_words[other].drop_last());
                                assert(old_words[cur as int] =~= new_w.drop_last());
                                assert(par == cur as int);
                                assert(old_words[other].last() == parent_byte@[other]);
                                assert(new_w.last() == b);
                                assert(parent_byte@[other] == b);
                                let i = choose|i: int| 0 <= i < old_children[par].len()
                                    && #[trigger] old_children[par]@[i] == (b, other as usize);
                                assert(old_children[cur as int]@[i].0 != b);
                            }
                        }
                    }
                    let mut cur_edges: Vec<(u8, usize)> = Vec::new();
                    children.set_and_swap(cur, &mut cur_edges);
                    cur_edges.push((b, new_s));
                    children.set_and_swap(cur, &mut cur_edges);
                    children.push(Vec::new());
                    depth.push(d + 1);
                    parent.push(cur);
                    parent_byte.push(b);
                    edge_total += 1;
                    proof {
                        words = words.push(new_w);
                        assert(children@[cur as int]@[children@[cur as int].len() - 1] == (b, new_s));
                        assert forall|s: int| #![trigger words[s]] #![trigger depth@[s]] 0 <= s < depth.len() implies ({
                            &&& words[s].len() == depth@[s]
                            &&& short_prefix(ps, words[s], cap as int)
                            &&& (s == 0 <==> depth@[s] == 0)
                        }) by {
                            if s == new_s as int {
                                assert(words[s] == new_w);
                                assert(new_w.len() == d + 1);
                                assert(depth@[s] == d + 1);
                            } else {
                                assert(words[s] == old_words[s]);
                                assert(depth@[s] == old_depth[s]);
                            }
                        }
                        assert forall|s: int| 0 < s < depth.len() implies ({
                            let par = #[trigger] parent@[s] as int;
                            &&& 0 <= par < depth.len()
                            &&& depth@[par] + 1 == depth@[s]
                            &&& words[s] == words[par].push(parent_byte@[s])
                            &&& exists|i: int| 0 <= i < children@[par].len()
                                && #[trigger] children@[par]@[i] == (parent_byte@[s], s as usize)
                        }) by {
                            if s == new_s as int {
                                let idx = children@[cur as int].len() - 1;
                                assert(children@[cur as int]@[idx] == (b, new_s));
                            } else {
                                let par = parent@[s] as int;
                                let i = choose|i: int| 0 <= i < old_children[par].len()
                                    && #[trigger] old_children[par]@[i] == (parent_byte@[s], s as usize);
                                assert(children@[par]@[i] == (parent_byte@[s], s as usize));
                            }
                        }
                        assert forall|pi: int, l: int| #![trigger ps[pi].subrange(0, l)]
                            0 <= pi < p && 0 <= l < cap && l < ps[pi].len() implies
                            exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[pi].subrange(0, l) by {
                            let s = choose|s: int| 0 <= s < old_words.len() && #[trigger] old_words[s] == ps[pi].subrange(0, l);
                            assert(words[s] == old_words[s]);
                        }
                        assert forall|l: int| #![trigger ps[p as int].subrange(0, l)] 0 <= l <= d + 1 implies
                            exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[p as int].subrange(0, l) by {
                            if l == d + 1 {
                                assert(words[new_s as int] == ps[p as int].subrange(0, d + 1));
                            } else {
                                let s = choose|s: int| 0 <= s < old_words.len() && #[trigger] old_words[s] == ps[p as int].subrange(0, l);
                                assert(words[s] == old_words[s]);
                            }
                        }
                    }
                    new_s
                };
                cur = next_state;
                d += 1;
            }
            proof {
                assert forall|pi: int, l: int| #![trigger ps[pi].subrange(0, l)]
                    0 <= pi < p + 1 && 0 <= l < cap && l < ps[pi].len() implies
                    exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[pi].subrange(0, l) by {
                    if pi == p as int {
                        assert(l <= limit);
                    }
                }
            }
            p += 1;
        }

        let (root, edge_start, edge_end, edge_byte, edge_next) = Self::flatten_trie_csr(
            &children,
            &depth,
            edge_total,
            Ghost(parent@),
            Ghost(parent_byte@),
            Ghost(cap as int),
            Ghost(words),
            Ghost(ps),
        );
        let fail = Self::compute_trie_fails(
            &root,
            &depth,
            &parent,
            &parent_byte,
            &edge_start,
            &edge_end,
            &edge_byte,
            &edge_next,
            cap,
            Ghost(words),
            Ghost(ps),
        );

        Some(ShortTrie {
            cap,
            root,
            depth,
            fail,
            edge_start,
            edge_end,
            edge_byte,
            edge_next,
            words: Ghost(words),
        })
    }

    spec fn has_csr_edge(edge_byte: Seq<u8>, edge_next: Seq<usize>, lo: int, hi: int, pair: (u8, usize)) -> bool {
        exists|e: int| lo <= e < hi && #[trigger] edge_byte[e] == pair.0 && edge_next[e] == pair.1
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::type_complexity)]
    fn flatten_trie_csr(
        children: &[Vec<(u8, usize)>],
        depth: &[usize],
        edge_total: usize,
        Ghost(parent): Ghost<Seq<usize>>,
        Ghost(parent_byte): Ghost<Seq<u8>>,
        Ghost(cap): Ghost<int>,
        Ghost(words): Ghost<Seq<Seq<u8>>>,
        Ghost(ps): Ghost<Seq<Seq<u8>>>,
    ) -> (r: (Vec<usize>, Vec<usize>, Vec<usize>, Vec<u8>, Vec<usize>))
        requires
            cap >= 1,
            depth.len() > 0,
            children.len() == depth.len(),
            depth.len() == parent.len(),
            parent.len() == parent_byte.len(),
            parent_byte.len() == words.len(),
            words[0] == Seq::<u8>::empty(),
            depth@[0] == 0,
            forall|s: int| 0 <= s < depth.len() ==> {
                &&& (#[trigger] words[s]).len() == depth@[s]
                &&& short_prefix(ps, words[s], cap)
                &&& (s == 0 <==> depth@[s] == 0)
            },
            forall|s: int| 0 < s < depth.len() ==> {
                let par = #[trigger] parent[s] as int;
                &&& 0 <= par < depth.len()
                &&& depth@[par] + 1 == depth@[s]
                &&& words[s] == words[par].push(parent_byte[s])
                &&& exists|i: int| 0 <= i < children@[par].len()
                    && #[trigger] children@[par]@[i] == (parent_byte[s], s as usize)
            },
            forall|s: int, i: int| 0 <= s < depth.len() && 0 <= i < children@[s].len() ==> {
                let pair = #[trigger] children@[s]@[i];
                let t = pair.1 as int;
                &&& 0 < t < depth.len()
                &&& words[t] == words[s].push(pair.0)
            },
            forall|s1: int, s2: int| 0 <= s1 < depth.len() && 0 <= s2 < depth.len()
                && words[s1] == words[s2] ==> s1 == s2,
            forall|pi: int, l: int| #![trigger ps[pi].subrange(0, l)] 0 <= pi < ps.len() && 0 <= l < cap && l < ps[pi].len() ==>
                exists|s: int| 0 <= s < depth.len() && #[trigger] words[s] == ps[pi].subrange(0, l),
        ensures
            csr_well_formed(r.0@, depth@, r.1@, r.2@, r.3@, r.4@, words, ps, cap),
    {
        let n = depth.len();
        let mut edge_start: Vec<usize> = Vec::with_capacity(n);
        let mut edge_end: Vec<usize> = Vec::with_capacity(n);
        let mut edge_byte: Vec<u8> = Vec::with_capacity(edge_total);
        let mut edge_next: Vec<usize> = Vec::with_capacity(edge_total);
        let mut s: usize = 0;
        while s < n
            invariant
                s <= n,
                n == depth.len(),
                n == children.len(),
                n == words.len(),
                edge_start.len() == s,
                edge_end.len() == s,
                edge_byte.len() == edge_next.len(),
                forall|st: int| 0 <= st < s ==> #[trigger] edge_start@[st] <= edge_end@[st] && edge_end@[st] <= edge_byte.len(),
                forall|st: int, e: int| 0 <= st < s && #[trigger] edge_start@[st] <= e < edge_end@[st] ==> {
                    let t = #[trigger] edge_next@[e] as int;
                    &&& 0 < t < n
                    &&& words[t] == words[st].push(edge_byte@[e])
                },
                forall|st: int, i: int| 0 <= st < s && 0 <= i < children@[st].len() ==>
                    Self::has_csr_edge(edge_byte@, edge_next@, edge_start@[st] as int, edge_end@[st] as int, #[trigger] children@[st]@[i]),
                forall|st: int, i: int| 0 <= st < n && 0 <= i < children@[st].len() ==> {
                    let pair = #[trigger] children@[st]@[i];
                    let t = pair.1 as int;
                    &&& 0 < t < n
                    &&& words[t] == words[st].push(pair.0)
                },
            decreases n - s,
        {
            let start = edge_byte.len();
            let mut ei: usize = 0;
            while ei < children[s].len()
                invariant
                    s < n,
                    n == children.len(),
                    n == words.len(),
                    edge_start.len() == s,
                    edge_end.len() == s,
                    start <= edge_byte.len(),
                    edge_byte.len() == edge_next.len(),
                    ei <= children@[s as int].len(),
                    forall|e: int| start <= e < edge_byte.len() ==> {
                        let t = #[trigger] edge_next@[e] as int;
                        &&& 0 < t < n
                        &&& words[t] == words[s as int].push(edge_byte@[e])
                    },
                    forall|i: int| 0 <= i < ei ==>
                        Self::has_csr_edge(edge_byte@, edge_next@, start as int, edge_byte.len() as int, #[trigger] children@[s as int]@[i]),
                    forall|st: int| 0 <= st < s ==> #[trigger] edge_start@[st] <= edge_end@[st] && edge_end@[st] <= start,
                    forall|st: int, e: int| 0 <= st < s && #[trigger] edge_start@[st] <= e < edge_end@[st] ==> {
                        let t = #[trigger] edge_next@[e] as int;
                        &&& 0 < t < n
                        &&& words[t] == words[st].push(edge_byte@[e])
                    },
                    forall|st: int, i: int| 0 <= st < s && 0 <= i < children@[st].len() ==>
                        Self::has_csr_edge(edge_byte@, edge_next@, edge_start@[st] as int, edge_end@[st] as int, #[trigger] children@[st]@[i]),
                    forall|st: int, i: int| 0 <= st < n && 0 <= i < children@[st].len() ==> {
                        let pair = #[trigger] children@[st]@[i];
                        let t = pair.1 as int;
                        &&& 0 < t < n
                        &&& words[t] == words[st].push(pair.0)
                    },
                decreases children@[s as int].len() - ei,
            {
                let (eb, et) = children[s][ei];
                let ghost old_eb = edge_byte@;
                let ghost old_en = edge_next@;
                let ghost idx = edge_byte.len();
                edge_byte.push(eb);
                edge_next.push(et);
                proof {
                    assert(edge_byte@[idx as int] == eb && edge_next@[idx as int] == et);
                    assert forall|i: int| 0 <= i < ei + 1 implies
                        Self::has_csr_edge(edge_byte@, edge_next@, start as int, edge_byte.len() as int, #[trigger] children@[s as int]@[i]) by {
                        let pair = children@[s as int]@[i];
                        if i == ei as int {
                            assert(edge_byte@[idx as int] == pair.0 && edge_next@[idx as int] == pair.1);
                        } else {
                            assert(Self::has_csr_edge(old_eb, old_en, start as int, old_eb.len() as int, pair));
                            let e = choose|e: int| start <= e < old_eb.len()
                                && #[trigger] old_eb[e] == pair.0
                                && old_en[e] == pair.1;
                            assert(edge_byte@[e] == old_eb[e] && edge_next@[e] == old_en[e]);
                        }
                    }
                    assert forall|st: int, i: int| 0 <= st < s && 0 <= i < children@[st].len() implies
                        Self::has_csr_edge(edge_byte@, edge_next@, edge_start@[st] as int, edge_end@[st] as int, #[trigger] children@[st]@[i]) by {
                        let pair = children@[st]@[i];
                        assert(edge_start@[st] <= edge_end@[st] && edge_end@[st] <= start);
                        assert(Self::has_csr_edge(old_eb, old_en, edge_start@[st] as int, edge_end@[st] as int, pair));
                        let e = choose|e: int| edge_start@[st] <= e < edge_end@[st]
                            && #[trigger] old_eb[e] == pair.0
                            && old_en[e] == pair.1;
                        assert(edge_byte@[e] == old_eb[e] && edge_next@[e] == old_en[e]);
                    }
                }
                ei += 1;
            }
            let end = edge_byte.len();
            let ghost old_es = edge_start@;
            let ghost old_ee = edge_end@;
            edge_start.push(start);
            edge_end.push(end);
            proof {
                assert forall|st: int, i: int| 0 <= st < s + 1 && 0 <= i < children@[st].len() implies
                    Self::has_csr_edge(edge_byte@, edge_next@, edge_start@[st] as int, edge_end@[st] as int, #[trigger] children@[st]@[i]) by {
                    let pair = children@[st]@[i];
                    if st == s as int {
                        assert(edge_start@[st] == start && edge_end@[st] == end);
                        assert(Self::has_csr_edge(edge_byte@, edge_next@, start as int, end as int, pair));
                    } else {
                        assert(edge_start@[st] == old_es[st] && edge_end@[st] == old_ee[st]);
                        assert(Self::has_csr_edge(edge_byte@, edge_next@, old_es[st] as int, old_ee[st] as int, pair));
                    }
                }
            }
            s += 1;
        }

        let mut root: Vec<usize> = vec![0usize; 256];
        let mut re: usize = edge_start[0];
        let r_end: usize = edge_end[0];
        while re < r_end
            invariant
                n == depth.len(),
                n == words.len(),
                n > 0,
                edge_start.len() == n,
                edge_end.len() == n,
                edge_start@[0] <= re <= r_end,
                r_end == edge_end@[0],
                r_end <= edge_byte.len(),
                edge_byte.len() == edge_next.len(),
                words[0] == Seq::<u8>::empty(),
                root.len() == 256,
                forall|e: int| edge_start@[0] <= e < r_end ==> {
                    let t = #[trigger] edge_next@[e] as int;
                    &&& 0 < t < n
                    &&& words[t] == words[0].push(edge_byte@[e])
                },
                forall|b: int| 0 <= b < 256 ==> {
                    let t = #[trigger] root@[b] as int;
                    &&& 0 <= t < n
                    &&& (t != 0 ==> words[t] == seq![b as u8])
                },
                forall|e: int| edge_start@[0] <= e < re ==> root@[#[trigger] edge_byte@[e] as int] != 0,
            decreases r_end - re,
        {
            let eb = edge_byte[re];
            let et = edge_next[re];
            proof {
                assert(words[0].push(eb) =~= seq![eb]);
            }
            root.set(eb as usize, et);
            re += 1;
        }

        proof {
            assert forall|st: int, b: u8| 0 <= st < n && #[trigger] short_prefix(ps, words[st].push(b), cap) implies
                exists|e: int| edge_start@[st] <= e < edge_end@[st] && #[trigger] edge_byte@[e] == b by {
                let target_w = words[st].push(b);
                let pi = choose|pi: int| 0 <= pi < ps.len() && target_w.len() < ps[pi].len()
                    && #[trigger] ps[pi].subrange(0, target_w.len() as int) == target_w;
                let t = choose|t: int| 0 <= t < n && #[trigger] words[t] == ps[pi].subrange(0, target_w.len() as int);
                assert(t > 0);
                let par = parent[t] as int;
                assert(words[par].push(parent_byte[t]) == words[t] && words[t] == target_w);
                assert(words[par] =~= words[t].drop_last());
                assert(words[st] =~= target_w.drop_last());
                assert(par == st);
                assert(words[t].last() == parent_byte[t]);
                assert(target_w.last() == b);
                assert(parent_byte[t] == b);
                let i = choose|i: int| 0 <= i < children@[st].len()
                    && #[trigger] children@[st]@[i] == (b, t as usize);
                assert(Self::has_csr_edge(edge_byte@, edge_next@, edge_start@[st] as int, edge_end@[st] as int, (b, t as usize)));
                let e = choose|e: int| edge_start@[st] <= e < edge_end@[st]
                    && #[trigger] edge_byte@[e] == b
                    && edge_next@[e] == t as usize;
                assert(edge_byte@[e] == b);
            }
            assert forall|b: int| 0 <= b < 256 implies ({
                let t = #[trigger] root@[b] as int;
                &&& 0 <= t < n
                &&& if t != 0 {
                    words[t] == seq![b as u8]
                } else {
                    !short_prefix(ps, seq![b as u8], cap)
                }
            }) by {
                if root@[b] == 0 && short_prefix(ps, seq![b as u8], cap) {
                    assert(words[0].push(b as u8) =~= seq![b as u8]);
                    let e = choose|e: int| edge_start@[0] <= e < edge_end@[0] && #[trigger] edge_byte@[e] == b as u8;
                    assert(root@[edge_byte@[e] as int] != 0);
                }
            }
        }
        (root, edge_start, edge_end, edge_byte, edge_next)
    }

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn compute_trie_fails(
    root: &[usize],
    depth: &[usize],
    parent: &[usize],
    parent_byte: &[u8],
    edge_start: &[usize],
    edge_end: &[usize],
    edge_byte: &[u8],
    edge_next: &[usize],
    cap: usize,
    Ghost(words): Ghost<Seq<Seq<u8>>>,
    Ghost(ps): Ghost<Seq<Seq<u8>>>,
) -> (fail: Vec<usize>)
    requires
        cap >= 1,
        csr_well_formed(root@, depth@, edge_start@, edge_end@, edge_byte@, edge_next@, words, ps, cap as int),
        parent.len() == depth.len(),
        parent_byte.len() == depth.len(),
        forall|st: int| 0 < st < depth.len() ==> {
            let par = #[trigger] parent@[st] as int;
            &&& 0 <= par < depth.len()
            &&& depth@[par] + 1 == depth@[st]
            &&& words[st] == words[par].push(parent_byte@[st])
        },
    ensures
        fails_ready(depth@, fail@, words, ps, cap as int, cap as int),
        csr_shape_bounded(root@, depth@, fail@, edge_start@, edge_end@, edge_byte@, edge_next@, cap as int, cap as int),
{
    let n = depth.len();
    let mut fail: Vec<usize> = vec![0usize; n];
    proof {
        assert forall|st: int| 0 < st < n && depth@[st] < 2 implies ({
            let f = #[trigger] fail@[st] as int;
            &&& 0 <= f < n
            &&& depth@[f] < depth@[st]
            &&& longest_short(words[st].drop_first(), ps, cap as int, words[f])
        }) by {
            assert(words[st].len() == 1);
            assert(words[st].drop_first() =~= Seq::<u8>::empty());
            assert(ends_with_seq(Seq::<u8>::empty(), Seq::<u8>::empty()));
        }
        assert(fails_ready(depth@, fail@, words, ps, cap as int, 2));
    }

    let mut lvl: usize = 2;
    while lvl < cap
        invariant
            2 <= lvl,
            cap >= 1,
            lvl <= cap || cap == 1,
            n == depth.len(),
            csr_well_formed(root@, depth@, edge_start@, edge_end@, edge_byte@, edge_next@, words, ps, cap as int),
            fails_ready(depth@, fail@, words, ps, cap as int, lvl as int),
            parent.len() == n && parent_byte.len() == n,
            forall|st: int| 0 < st < n ==> {
                let par = #[trigger] parent@[st] as int;
                &&& 0 <= par < n
                &&& depth@[par] + 1 == depth@[st]
                &&& words[st] == words[par].push(parent_byte@[st])
            },
        decreases if cap > lvl { cap - lvl } else { 0 },
    {
        let mut st: usize = 1;
        while st < n
            invariant
                2 <= lvl < cap,
                1 <= st <= n == depth.len(),
                csr_well_formed(root@, depth@, edge_start@, edge_end@, edge_byte@, edge_next@, words, ps, cap as int),
                fails_ready(depth@, fail@, words, ps, cap as int, lvl as int),
                parent.len() == n && parent_byte.len() == n,
                forall|x: int| 0 < x < n ==> {
                    let par = #[trigger] parent@[x] as int;
                    &&& 0 <= par < n
                    &&& depth@[par] + 1 == depth@[x]
                    &&& words[x] == words[par].push(parent_byte@[x])
                },
                forall|x: int| 0 < x < st && depth@[x] == lvl ==> {
                    let f = #[trigger] fail@[x] as int;
                    &&& 0 <= f < n
                    &&& depth@[f] < depth@[x]
                    &&& longest_short(words[x].drop_first(), ps, cap as int, words[f])
                },
            decreases n - st,
        {
            if depth[st] == lvl {
                let par = parent[st];
                let b = parent_byte[st];
                let pf = fail[par];
                proof {
                    assert(depth@[par as int] == lvl - 1);
                    assert(par > 0);
                    assert(depth@[pf as int] < depth@[par as int]);
                    assert(longest_short(words[par as int].drop_first(), ps, cap as int, words[pf as int]));
                    well_formed_implies_shape(
                        root@,
                        depth@,
                        fail@,
                        edge_start@,
                        edge_end@,
                        edge_byte@,
                        edge_next@,
                        words,
                        ps,
                        cap as int,
                        lvl as int,
                    );
                }
                let f = csr_step(
                    root,
                    &fail,
                    edge_start,
                    edge_end,
                    edge_byte,
                    edge_next,
                    pf,
                    b,
                    Ghost(depth@),
                    Ghost(words),
                    Ghost(ps),
                    Ghost(cap as int),
                    Ghost(lvl as int),
                    Ghost(words[par as int].drop_first()),
                );
                proof {
                    assert(words[st as int] == words[par as int].push(b));
                    assert(words[par as int].len() >= 1);
                    assert(words[st as int].drop_first() =~= words[par as int].drop_first().push(b));
                    assert(depth@[f as int] <= depth@[pf as int] + 1 <= depth@[par as int] < depth@[st as int]);
                }
                fail.set(st, f);
            }
            st += 1;
        }
        lvl += 1;
    }
    proof {
        assert(fails_ready(depth@, fail@, words, ps, cap as int, cap as int));
        well_formed_implies_shape(
            root@,
            depth@,
            fail@,
            edge_start@,
            edge_end@,
            edge_byte@,
            edge_next@,
            words,
            ps,
            cap as int,
            cap as int,
        );
    }
    fail
}

    fn hold(&self, input: &[u8], Ghost(patterns): Ghost<Seq<Seq<u8>>>) -> (r: usize)
        ensures
            r <= input.len(),
            self.valid_for(patterns) ==> {
                &&& r < self.cap_spec()
                &&& r == 0 || exists|k: int| 0 <= k < patterns.len() && #[trigger] held(input@, patterns[k], r as int)
                &&& forall|k: int, other: int| 0 <= k < patterns.len() && other < self.cap_spec()
                    && #[trigger] held(input@, patterns[k], other) ==> other <= r
            },
    {
        proof {
            use_type_invariant(self);
        }
        let ghost ok = self.valid_for(patterns);
        if input.is_empty() || self.cap <= 1 {
            proof {
                if ok {
                    assert forall|k: int, other: int| 0 <= k < patterns.len() && other < self.cap_spec()
                        && #[trigger] held(input@, patterns[k], other) implies other <= 0 by {}
                }
            }
            return 0;
        }
        let window = self.cap - 1;
        let from = if input.len() >= window { input.len() - window } else { 0 };
        let mut state: usize = 0;
        let mut j: usize = from;
        proof {
            if ok {
                assert(self.words@[0] == Seq::<u8>::empty());
                assert(longest_short(input@.subrange(from as int, from as int), patterns, self.cap as int, self.words@[0]));
            }
        }
        while j < input.len()
            invariant
                from <= j <= input.len(),
                from == 0 || input.len() - from == self.cap - 1,
                self.shaped(),
                ok == self.valid_for(patterns),
                state < self.depth.len(),
                self.depth@[state as int] <= j - from,
                ok ==> longest_short(
                    input@.subrange(from as int, j as int),
                    patterns,
                    self.cap as int,
                    self.words@[state as int],
                ),
            decreases input.len() - j,
        {
            let ghost text = input@.subrange(from as int, j as int);
            proof {
                assert(self.edge_start@[state as int] <= self.edge_end@[state as int]);
            }
            let next = csr_step(
                &self.root,
                &self.fail,
                &self.edge_start,
                &self.edge_end,
                &self.edge_byte,
                &self.edge_next,
                state,
                input[j],
                Ghost(self.depth@),
                Ghost(self.words@),
                Ghost(patterns),
                Ghost(self.cap as int),
                Ghost(self.cap as int),
                Ghost(text),
            );
            proof {
                assert(text.push(input@[j as int]) =~= input@.subrange(from as int, j + 1));
            }
            state = next;
            j += 1;
        }
        let ans = self.depth[state];
        proof {
            assert(self.edge_start@[state as int] <= self.edge_end@[state as int]);
            if ok {
                let tail = input@.subrange(from as int, input.len() as int);
                short_prefix_matches_held(tail, patterns, self.cap as int, self.words@[state as int]);
                if ans > 0 {
                    let k = choose|k: int| 0 <= k < patterns.len() && #[trigger] held(tail, patterns[k], ans as int);
                    a_suffix_holds_what_fits(input@, patterns[k], from as int);
                    assert(held(input@, patterns[k], ans as int));
                }
                assert forall|k: int, other: int| 0 <= k < patterns.len() && other < self.cap_spec()
                    && #[trigger] held(input@, patterns[k], other) implies other <= ans by {
                    a_suffix_holds_what_fits(input@, patterns[k], from as int);
                    assert(other <= input.len() - from);
                    assert(held(tail, patterns[k], other));
                }
            }
        }
        ans
    }
}

fn prefix_eq(a: &[u8], b: &[u8], len: usize) -> (same: bool)
    requires
        len <= a.len(),
        len <= b.len(),
    ensures
        same == (a@.subrange(0, len as int) =~= b@.subrange(0, len as int)),
{
    let mut i: usize = 0;
    while i < len
        invariant
            i <= len <= a.len(),
            len <= b.len(),
            forall|j: int| 0 <= j < i ==> a@[j] == b@[j],
        decreases len - i,
    {
        if a[i] != b[i] {
            proof {
                assert(a@.subrange(0, len as int)[i as int] != b@.subrange(0, len as int)[i as int]);
            }
            return false;
        }
        i += 1;
    }
    true
}

spec fn count_true(flags: Seq<bool>) -> nat
    decreases flags.len(),
{
    if flags.len() == 0 {
        0
    } else {
        count_true(flags.drop_last()) + if flags[flags.len() - 1] { 1nat } else { 0nat }
    }
}

proof fn count_true_all_false(flags: Seq<bool>)
    requires
        forall|i: int| 0 <= i < flags.len() ==> !flags[i],
    ensures
        count_true(flags) == 0,
    decreases flags.len(),
{
    if flags.len() > 0 {
        count_true_all_false(flags.drop_last());
    }
}

proof fn count_true_set_true(flags: Seq<bool>, idx: int)
    requires
        0 <= idx < flags.len(),
        !flags[idx],
    ensures
        count_true(flags.update(idx, true)) == count_true(flags) + 1,
    decreases flags.len(),
{
    let updated = flags.update(idx, true);
    if idx == flags.len() - 1 {
        assert(updated.drop_last() =~= flags.drop_last());
    } else {
        assert(updated.drop_last() =~= flags.drop_last().update(idx, true));
        count_true_set_true(flags.drop_last(), idx);
    }
}

proof fn count_true_le_len(flags: Seq<bool>)
    ensures
        count_true(flags) <= flags.len(),
    decreases flags.len(),
{
    if flags.len() > 0 {
        count_true_le_len(flags.drop_last());
    }
}

proof fn count_true_full(flags: Seq<bool>)
    requires
        count_true(flags) == flags.len(),
    ensures
        forall|i: int| 0 <= i < flags.len() ==> #[trigger] flags[i],
    decreases flags.len(),
{
    if flags.len() > 0 {
        count_true_le_len(flags.drop_last());
        count_true_full(flags.drop_last());
        assert forall|i: int| 0 <= i < flags.len() implies #[trigger] flags[i] by {
            if i < flags.len() - 1 {
                assert(flags.drop_last()[i] == flags[i]);
            }
        }
    }
}

struct LongPrefixes {
    matcher: AhoCorasick,
    bucket_start: Vec<usize>,
    bucket_end: Vec<usize>,
    bucket_items: Vec<usize>,
    bucket_bytes: Vec<ByteSet>,
    any_byte: ByteSet,
}

impl LongPrefixes {
    closed spec fn matches(self, ps: Seq<Seq<u8>>) -> bool {
        let qs = patterns(self.matcher);
        &&& qs.len() == self.bucket_start.len()
        &&& qs.len() == self.bucket_end.len()
        &&& qs.len() == self.bucket_bytes.len()
        &&& forall|u: int| 0 <= u < qs.len() ==> {
            &&& (#[trigger] qs[u]).len() == HOLD_PREFIX
            &&& self.bucket_start@[u] <= self.bucket_end@[u] <= self.bucket_items.len()
        }
        &&& forall|u1: int, u2: int| 0 <= u1 < qs.len() && 0 <= u2 < qs.len() && qs[u1] == qs[u2] ==> u1 == u2
        &&& forall|u: int, idx: int| 0 <= u < qs.len() && #[trigger] self.bucket_start@[u] <= idx < self.bucket_end@[u] ==> {
            let k = #[trigger] self.bucket_items@[idx] as int;
            &&& 0 <= k < ps.len()
            &&& ps[k].len() > HOLD_PREFIX
            &&& ps[k].subrange(0, HOLD_PREFIX as int) == qs[u]
            &&& forall|j: int| 0 <= j && j + 1 < ps[k].len() ==> self.bucket_bytes@[u].contains_spec(#[trigger] ps[k][j])
            &&& forall|j: int| 0 <= j && j + 1 < ps[k].len() ==> self.any_byte.contains_spec(#[trigger] ps[k][j])
        }
        &&& forall|k: int| #![trigger ps[k]] 0 <= k < ps.len() && ps[k].len() > HOLD_PREFIX ==>
            exists|u: int, idx: int| 0 <= u < qs.len()
                && #[trigger] self.bucket_start@[u] <= idx < self.bucket_end@[u]
                && #[trigger] self.bucket_items@[idx] == k
    }

    #[verifier::opaque]
    spec fn bytes_cover(bset: ByteSet, pat: Seq<u8>) -> bool {
        forall|j: int| 0 <= j && j + 1 < pat.len() ==> bset.contains_spec(#[trigger] pat[j])
    }

    proof fn bytes_cover_intro(bset: ByteSet, pat: Seq<u8>)
        requires
            forall|j: int| 0 <= j && j + 1 < pat.len() ==> bset.contains_spec(#[trigger] pat[j]),
        ensures
            Self::bytes_cover(bset, pat),
    {
        reveal(LongPrefixes::bytes_cover);
    }

    proof fn bytes_cover_elim(bset: ByteSet, pat: Seq<u8>)
        requires
            Self::bytes_cover(bset, pat),
        ensures
            forall|j: int| 0 <= j && j + 1 < pat.len() ==> bset.contains_spec(#[trigger] pat[j]),
    {
        reveal(LongPrefixes::bytes_cover);
    }

    proof fn bytes_cover_mono(a: ByteSet, b: ByteSet, pat: Seq<u8>)
        requires
            Self::bytes_cover(a, pat),
            forall|x: u8| a.contains_spec(x) ==> b.contains_spec(x),
        ensures
            Self::bytes_cover(b, pat),
    {
        reveal(LongPrefixes::bytes_cover);
    }

    spec fn list_has_u(list: Seq<usize>, u: int) -> bool {
        exists|i: int| 0 <= i < list.len() && #[trigger] list[i] == u
    }

    spec fn range_has_item(items: Seq<usize>, lo: int, hi: int, pat_i: usize) -> bool {
        exists|idx: int| lo <= idx < hi && #[trigger] items[idx] == pat_i
    }

    #[allow(clippy::too_many_lines, clippy::use_self, clippy::vec_init_then_push)]
    fn build(values: &[&[u8]]) -> (r: Option<Self>)
        ensures
            r matches Some(lp) ==> lp.matches(texts(values@)),
    {
        let ghost ps = texts(values@);
        let mut by_first: Vec<Vec<usize>> = Vec::with_capacity(256);
        let mut fi: usize = 0;
        while fi < 256
            invariant
                fi <= 256,
                by_first.len() == fi,
                forall|b: int| 0 <= b < fi ==> (#[trigger] by_first@[b]).len() == 0,
            decreases 256 - fi,
        {
            by_first.push(Vec::new());
            fi += 1;
        }
        let mut rep_slices: Vec<&[u8]> = Vec::new();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut bucket_bytes: Vec<ByteSet> = Vec::new();
        let mut any_byte = ByteSet::empty();

        let mut k: usize = 0;
        while k < values.len()
            invariant
                k <= values.len(),
                ps == texts(values@),
                by_first.len() == 256,
                rep_slices.len() == groups.len(),
                groups.len() == bucket_bytes.len(),
                forall|u: int| 0 <= u < rep_slices.len() ==> (#[trigger] rep_slices@[u]).len() == HOLD_PREFIX,
                forall|u1: int, u2: int| 0 <= u1 < rep_slices.len() && 0 <= u2 < rep_slices.len()
                    && (#[trigger] rep_slices@[u1])@ == (#[trigger] rep_slices@[u2])@ ==> u1 == u2,
                forall|b: int, i: int| 0 <= b < 256 && 0 <= i < by_first@[b].len() ==> {
                    let u = #[trigger] by_first@[b]@[i] as int;
                    &&& 0 <= u < rep_slices.len()
                    &&& rep_slices@[u]@[0] == b as u8
                },
                forall|u: int| #![trigger rep_slices@[u]] 0 <= u < rep_slices.len() ==>
                    Self::list_has_u(by_first@[rep_slices@[u]@[0] as int]@, u),
                forall|u: int, idx: int| 0 <= u < groups.len() && 0 <= idx < groups@[u].len() ==> {
                    let pat_i = #[trigger] groups@[u]@[idx] as int;
                    &&& 0 <= pat_i < values.len()
                    &&& ps[pat_i].len() > HOLD_PREFIX
                    &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == rep_slices@[u]@
                    &&& Self::bytes_cover(bucket_bytes@[u], ps[pat_i])
                    &&& Self::bytes_cover(any_byte, ps[pat_i])
                },
                forall|pat_i: int| #![trigger ps[pat_i]] 0 <= pat_i < k && ps[pat_i].len() > HOLD_PREFIX ==>
                    exists|u: int, idx: int| 0 <= u < groups.len()
                        && 0 <= idx < groups@[u].len()
                        && #[trigger] groups@[u]@[idx] == pat_i,
            decreases values.len() - k,
        {
            let pat = values[k];
            proof {
                assert(ps[k as int] == pat@);
            }
            if pat.len() > HOLD_PREFIX {
                let pref = &pat[..HOLD_PREFIX];
                let mut p_bytes = ByteSet::empty();
                let mut j: usize = 0;
                while j < pat.len() - 1
                    invariant
                        j <= pat.len() - 1,
                        pat.len() > HOLD_PREFIX,
                        forall|t: int| 0 <= t < j ==> p_bytes.contains_spec(#[trigger] pat@[t]),
                    decreases (pat.len() - 1) - j,
                {
                    p_bytes.insert(pat[j]);
                    j += 1;
                }
                let ghost old_any = any_byte;
                let ghost old_bb = bucket_bytes@;
                any_byte.union_with(p_bytes);
                proof {
                    Self::bytes_cover_intro(p_bytes, ps[k as int]);
                    Self::bytes_cover_mono(p_bytes, any_byte, ps[k as int]);
                }
                let first = pref[0] as usize;
                let mut found: Option<usize> = None;
                let mut bi: usize = 0;
                while bi < by_first[first].len() && found.is_none()
                    invariant
                        by_first.len() == 256,
                        pref.len() == HOLD_PREFIX,
                        first == pref@[0] as usize,
                        first < 256,
                        bi <= by_first@[first as int].len(),
                        forall|i: int| 0 <= i < by_first@[first as int].len() ==>
                            (#[trigger] by_first@[first as int]@[i] as int) < rep_slices.len(),
                        forall|u: int| 0 <= u < rep_slices.len() ==> (#[trigger] rep_slices@[u]).len() == HOLD_PREFIX,
                        found matches Some(u) ==> u < rep_slices.len() && rep_slices@[u as int]@ == pref@,
                        found is None ==> forall|i: int| 0 <= i < bi ==>
                            rep_slices@[#[trigger] by_first@[first as int]@[i] as int]@ != pref@,
                    decreases by_first@[first as int].len() - bi,
                {
                    let u = by_first[first][bi];
                    if prefix_eq(rep_slices[u], pref, HOLD_PREFIX) {
                        proof {
                            assert(rep_slices@[u as int]@ =~= rep_slices@[u as int]@.subrange(0, HOLD_PREFIX as int));
                            assert(pref@ =~= pref@.subrange(0, HOLD_PREFIX as int));
                        }
                        found = Some(u);
                    } else {
                        proof {
                            if rep_slices@[u as int]@ == pref@ {
                                assert(rep_slices@[u as int]@.subrange(0, HOLD_PREFIX as int) =~= pref@.subrange(0, HOLD_PREFIX as int));
                            }
                        };
                    }
                    bi += 1;
                }
                if let Some(u) = found {
                    let ghost old_groups = groups@;
                    let mut grp: Vec<usize> = Vec::new();
                    groups.set_and_swap(u, &mut grp);
                    grp.push(k);
                    groups.set_and_swap(u, &mut grp);
                    let mut bset = bucket_bytes[u];
                    bset.union_with(p_bytes);
                    bucket_bytes.set(u, bset);
                    proof {
                        assert(groups@[u as int]@[groups@[u as int].len() - 1] == k);
                        assert forall|gu: int, idx: int| 0 <= gu < groups.len() && 0 <= idx < groups@[gu].len() implies ({
                            let pat_i = #[trigger] groups@[gu]@[idx] as int;
                            &&& 0 <= pat_i < values.len()
                            &&& ps[pat_i].len() > HOLD_PREFIX
                            &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == rep_slices@[gu]@
                            &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                            &&& Self::bytes_cover(any_byte, ps[pat_i])
                        }) by {
                            let pat_i = groups@[gu]@[idx] as int;
                            if gu == u as int && idx == groups@[u as int].len() - 1 {
                                assert(pat_i == k as int);
                                assert(ps[pat_i].subrange(0, HOLD_PREFIX as int) =~= pref@);
                                Self::bytes_cover_mono(p_bytes, bucket_bytes@[gu], ps[pat_i]);
                            } else {
                                assert(old_groups[gu]@[idx] as int == pat_i);
                                Self::bytes_cover_mono(old_bb[gu], bucket_bytes@[gu], ps[pat_i]);
                                Self::bytes_cover_mono(old_any, any_byte, ps[pat_i]);
                            }
                        }
                        assert forall|pat_i: int| #![trigger ps[pat_i]] 0 <= pat_i < k + 1 && ps[pat_i].len() > HOLD_PREFIX implies
                            exists|gu: int, idx: int| 0 <= gu < groups.len()
                                && 0 <= idx < groups@[gu].len()
                                && #[trigger] groups@[gu]@[idx] == pat_i by {
                            if pat_i == k as int {
                                let idx = groups@[u as int].len() - 1;
                                assert(groups@[u as int]@[idx] == k);
                            } else {
                                let (gu, idx) = choose|gu: int, idx: int| 0 <= gu < old_groups.len()
                                    && 0 <= idx < old_groups[gu].len()
                                    && #[trigger] old_groups[gu]@[idx] == pat_i;
                                assert(groups@[gu]@[idx] == pat_i);
                            }
                        }
                    };
                } else {
                    let new_u = rep_slices.len();
                    let ghost old_rep = rep_slices@;
                    let ghost old_groups = groups@;
                    let ghost old_by_first = by_first@;
                    proof {
                        assert(bi == old_by_first[first as int].len());
                        assert forall|u: int| 0 <= u < old_rep.len() implies (#[trigger] old_rep[u])@ != pref@ by {
                            if old_rep[u]@ == pref@ {
                                assert(old_rep[u]@[0] == pref@[0]);
                                assert(Self::list_has_u(old_by_first[first as int]@, u));
                                let i = choose|i: int| 0 <= i < old_by_first[first as int].len()
                                    && #[trigger] old_by_first[first as int]@[i] == u;
                                assert(0 <= i < bi);
                                assert(old_rep[old_by_first[first as int]@[i] as int]@ != pref@);
                            }
                        }
                    }
                    rep_slices.push(pref);
                    let mut grp: Vec<usize> = Vec::new();
                    grp.push(k);
                    groups.push(grp);
                    bucket_bytes.push(p_bytes);
                    let mut bucket: Vec<usize> = Vec::new();
                    by_first.set_and_swap(first, &mut bucket);
                    bucket.push(new_u);
                    by_first.set_and_swap(first, &mut bucket);
                    proof {
                        assert(by_first@[first as int]@[by_first@[first as int].len() - 1] == new_u);
                        assert forall|u: int| #![trigger rep_slices@[u]] 0 <= u < rep_slices.len() implies
                            Self::list_has_u(by_first@[rep_slices@[u]@[0] as int]@, u) by {
                            if u == new_u as int {
                                assert(rep_slices@[new_u as int]@[0] as int == first as int);
                                let idx = by_first@[first as int].len() - 1;
                                assert(by_first@[first as int]@[idx] == new_u);
                            } else {
                                assert(rep_slices@[u] == old_rep[u]);
                                let b0 = old_rep[u]@[0] as int;
                                assert(Self::list_has_u(old_by_first[b0]@, u));
                                let i = choose|i: int| 0 <= i < old_by_first[b0].len()
                                    && #[trigger] old_by_first[b0]@[i] == u;
                                assert(by_first@[b0]@[i] == u);
                            }
                        }
                        assert forall|gu: int, idx: int| 0 <= gu < groups.len() && 0 <= idx < groups@[gu].len() implies ({
                            let pat_i = #[trigger] groups@[gu]@[idx] as int;
                            &&& 0 <= pat_i < values.len()
                            &&& ps[pat_i].len() > HOLD_PREFIX
                            &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == rep_slices@[gu]@
                            &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                            &&& Self::bytes_cover(any_byte, ps[pat_i])
                        }) by {
                            let pat_i = groups@[gu]@[idx] as int;
                            if gu == new_u as int {
                                assert(idx == 0);
                                assert(pat_i == k as int);
                                assert(ps[pat_i].subrange(0, HOLD_PREFIX as int) =~= pref@);
                                assert(bucket_bytes@[gu] == p_bytes);
                            } else {
                                assert(old_groups[gu]@[idx] as int == pat_i);
                                assert(rep_slices@[gu] == old_rep[gu]);
                                assert(bucket_bytes@[gu] == old_bb[gu]);
                                Self::bytes_cover_mono(old_any, any_byte, ps[pat_i]);
                            }
                        }
                        assert forall|pat_i: int| #![trigger ps[pat_i]] 0 <= pat_i < k + 1 && ps[pat_i].len() > HOLD_PREFIX implies
                            exists|gu: int, idx: int| 0 <= gu < groups.len()
                                && 0 <= idx < groups@[gu].len()
                                && #[trigger] groups@[gu]@[idx] == pat_i by {
                            if pat_i == k as int {
                                assert(groups@[new_u as int]@[0] == k);
                            } else {
                                let (gu, idx) = choose|gu: int, idx: int| 0 <= gu < old_groups.len()
                                    && 0 <= idx < old_groups[gu].len()
                                    && #[trigger] old_groups[gu]@[idx] == pat_i;
                                assert(groups@[gu]@[idx] == pat_i);
                            }
                        }
                    };
                }
            }
            k += 1;
        }

        if rep_slices.is_empty() {
            return None;
        }
        let matcher = automaton(rep_slices.as_slice())?;
        let num_u = rep_slices.len();
        let mut bucket_start: Vec<usize> = Vec::with_capacity(num_u);
        let mut bucket_end: Vec<usize> = Vec::with_capacity(num_u);
        let mut bucket_items: Vec<usize> = Vec::with_capacity(values.len());
        let mut u: usize = 0;
        while u < num_u
            invariant
                u <= num_u,
                num_u == rep_slices.len(),
                num_u == groups.len(),
                num_u == bucket_bytes.len(),
                patterns(matcher) == texts(rep_slices@),
                bucket_start.len() == u,
                bucket_end.len() == u,
                forall|gu: int| 0 <= gu < u ==> #[trigger] bucket_start@[gu] <= bucket_end@[gu] && bucket_end@[gu] <= bucket_items.len(),
                forall|gu: int, idx: int| 0 <= gu < u && #[trigger] bucket_start@[gu] <= idx < bucket_end@[gu] ==> {
                    let pat_i = #[trigger] bucket_items@[idx] as int;
                    &&& 0 <= pat_i < ps.len()
                    &&& ps[pat_i].len() > HOLD_PREFIX
                    &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == patterns(matcher)[gu]
                    &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                    &&& Self::bytes_cover(any_byte, ps[pat_i])
                },
                forall|gu: int, gi: int| 0 <= gu < u && 0 <= gi < groups@[gu].len() ==>
                    Self::range_has_item(bucket_items@, bucket_start@[gu] as int, bucket_end@[gu] as int, #[trigger] groups@[gu]@[gi]),
                forall|gu: int, idx: int| 0 <= gu < num_u && 0 <= idx < groups@[gu].len() ==> {
                    let pat_i = #[trigger] groups@[gu]@[idx] as int;
                    &&& 0 <= pat_i < ps.len()
                    &&& ps[pat_i].len() > HOLD_PREFIX
                    &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == rep_slices@[gu]@
                    &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                    &&& Self::bytes_cover(any_byte, ps[pat_i])
                },
            decreases num_u - u,
        {
            let start = bucket_items.len();
            let mut gi: usize = 0;
            while gi < groups[u].len()
                invariant
                    u < num_u,
                    num_u == rep_slices.len(),
                    num_u == groups.len(),
                    num_u == bucket_bytes.len(),
                    bucket_start.len() == u,
                    bucket_end.len() == u,
                    patterns(matcher) == texts(rep_slices@),
                    start <= bucket_items.len(),
                    gi <= groups@[u as int].len(),
                    forall|gu: int| 0 <= gu < u ==> #[trigger] bucket_start@[gu] <= bucket_end@[gu] && bucket_end@[gu] <= start,
                    forall|gu: int, idx: int| 0 <= gu < u && #[trigger] bucket_start@[gu] <= idx < bucket_end@[gu] ==> {
                        let pat_i = #[trigger] bucket_items@[idx] as int;
                        &&& 0 <= pat_i < ps.len()
                        &&& ps[pat_i].len() > HOLD_PREFIX
                        &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == patterns(matcher)[gu]
                        &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                        &&& Self::bytes_cover(any_byte, ps[pat_i])
                    },
                    forall|gu: int, g_i: int| 0 <= gu < u && 0 <= g_i < groups@[gu].len() ==>
                        Self::range_has_item(bucket_items@, bucket_start@[gu] as int, bucket_end@[gu] as int, #[trigger] groups@[gu]@[g_i]),
                    forall|idx: int| start <= idx < bucket_items.len() ==> {
                        let pat_i = #[trigger] bucket_items@[idx] as int;
                        &&& 0 <= pat_i < ps.len()
                        &&& ps[pat_i].len() > HOLD_PREFIX
                        &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == patterns(matcher)[u as int]
                        &&& Self::bytes_cover(bucket_bytes@[u as int], ps[pat_i])
                        &&& Self::bytes_cover(any_byte, ps[pat_i])
                    },
                    forall|g_i: int| 0 <= g_i < gi ==>
                        Self::range_has_item(bucket_items@, start as int, bucket_items.len() as int, #[trigger] groups@[u as int]@[g_i]),
                    forall|gu: int, idx: int| 0 <= gu < num_u && 0 <= idx < groups@[gu].len() ==> {
                        let pat_i = #[trigger] groups@[gu]@[idx] as int;
                        &&& 0 <= pat_i < ps.len()
                        &&& ps[pat_i].len() > HOLD_PREFIX
                        &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == rep_slices@[gu]@
                        &&& Self::bytes_cover(bucket_bytes@[gu], ps[pat_i])
                        &&& Self::bytes_cover(any_byte, ps[pat_i])
                    },
                decreases groups@[u as int].len() - gi,
            {
                let item = groups[u][gi];
                let ghost old_items = bucket_items@;
                let ghost pos = bucket_items.len();
                bucket_items.push(item);
                proof {
                    assert(texts(rep_slices@)[u as int] == rep_slices@[u as int]@);
                    assert(patterns(matcher)[u as int] == rep_slices@[u as int]@);
                    assert(bucket_items@[pos as int] == item);
                    assert forall|gu: int, g_i: int| 0 <= gu < u && 0 <= g_i < groups@[gu].len() implies
                        Self::range_has_item(bucket_items@, bucket_start@[gu] as int, bucket_end@[gu] as int, #[trigger] groups@[gu]@[g_i]) by {
                        assert(bucket_start@[gu] <= bucket_end@[gu] && bucket_end@[gu] <= start);
                        assert(Self::range_has_item(old_items, bucket_start@[gu] as int, bucket_end@[gu] as int, groups@[gu]@[g_i]));
                        let idx = choose|idx: int| bucket_start@[gu] <= idx < bucket_end@[gu]
                            && #[trigger] old_items[idx] == groups@[gu]@[g_i];
                        assert(bucket_items@[idx] == old_items[idx]);
                    }
                    assert forall|g_i: int| 0 <= g_i < gi + 1 implies
                        Self::range_has_item(bucket_items@, start as int, bucket_items.len() as int, #[trigger] groups@[u as int]@[g_i]) by {
                        if g_i == gi as int {
                            assert(bucket_items@[pos as int] == groups@[u as int]@[gi as int]);
                        } else {
                            assert(Self::range_has_item(old_items, start as int, old_items.len() as int, groups@[u as int]@[g_i]));
                            let idx = choose|idx: int| start <= idx < old_items.len()
                                && #[trigger] old_items[idx] == groups@[u as int]@[g_i];
                            assert(bucket_items@[idx] == old_items[idx]);
                        }
                    }
                }
                gi += 1;
            }
            let end = bucket_items.len();
            let ghost old_bs = bucket_start@;
            let ghost old_be = bucket_end@;
            bucket_start.push(start);
            bucket_end.push(end);
            proof {
                assert forall|gu: int, g_i: int| 0 <= gu < u + 1 && 0 <= g_i < groups@[gu].len() implies
                    Self::range_has_item(bucket_items@, bucket_start@[gu] as int, bucket_end@[gu] as int, #[trigger] groups@[gu]@[g_i]) by {
                    if gu == u as int {
                        assert(bucket_start@[gu] == start && bucket_end@[gu] == end);
                        assert(Self::range_has_item(bucket_items@, start as int, end as int, groups@[gu]@[g_i]));
                    } else {
                        assert(bucket_start@[gu] == old_bs[gu] && bucket_end@[gu] == old_be[gu]);
                        assert(Self::range_has_item(bucket_items@, old_bs[gu] as int, old_be[gu] as int, groups@[gu]@[g_i]));
                    }
                }
            }
            u += 1;
        }
        let lp = LongPrefixes { matcher, bucket_start, bucket_end, bucket_items, bucket_bytes, any_byte };
        proof {
            let qs = patterns(lp.matcher);
            assert(qs.len() == rep_slices.len());
            assert forall|gu: int| 0 <= gu < qs.len() implies ({
                &&& (#[trigger] qs[gu]).len() == HOLD_PREFIX
                &&& lp.bucket_start@[gu] <= lp.bucket_end@[gu] <= lp.bucket_items.len()
            }) by {
                assert(texts(rep_slices@)[gu] == rep_slices@[gu]@);
                assert(qs[gu] == rep_slices@[gu]@);
                assert(rep_slices@[gu].len() == HOLD_PREFIX);
                assert(lp.bucket_start@[gu] <= lp.bucket_end@[gu] <= lp.bucket_items.len());
            }
            assert forall|u1: int, u2: int| 0 <= u1 < qs.len() && 0 <= u2 < qs.len() && qs[u1] == qs[u2] implies u1 == u2 by {
                assert(texts(rep_slices@)[u1] == rep_slices@[u1]@);
                assert(texts(rep_slices@)[u2] == rep_slices@[u2]@);
            }
            assert forall|gu: int, idx: int| 0 <= gu < qs.len() && #[trigger] lp.bucket_start@[gu] <= idx < lp.bucket_end@[gu] implies ({
                let pat_i = #[trigger] lp.bucket_items@[idx] as int;
                &&& 0 <= pat_i < ps.len()
                &&& ps[pat_i].len() > HOLD_PREFIX
                &&& ps[pat_i].subrange(0, HOLD_PREFIX as int) == qs[gu]
                &&& forall|j: int| 0 <= j && j + 1 < ps[pat_i].len() ==> lp.bucket_bytes@[gu].contains_spec(#[trigger] ps[pat_i][j])
                &&& forall|j: int| 0 <= j && j + 1 < ps[pat_i].len() ==> lp.any_byte.contains_spec(#[trigger] ps[pat_i][j])
            }) by {
                let pat_i = lp.bucket_items@[idx] as int;
                Self::bytes_cover_elim(lp.bucket_bytes@[gu], ps[pat_i]);
                Self::bytes_cover_elim(lp.any_byte, ps[pat_i]);
            }
            assert forall|pat_i: int| #![trigger ps[pat_i]] 0 <= pat_i < ps.len() && ps[pat_i].len() > HOLD_PREFIX implies
                exists|gu: int, idx: int| 0 <= gu < qs.len()
                    && #[trigger] lp.bucket_start@[gu] <= idx < lp.bucket_end@[gu]
                    && #[trigger] lp.bucket_items@[idx] == pat_i by {
                let (gu, gi) = choose|gu: int, gi: int| 0 <= gu < groups.len()
                    && 0 <= gi < groups@[gu].len()
                    && #[trigger] groups@[gu]@[gi] == pat_i;
                assert(Self::range_has_item(lp.bucket_items@, lp.bucket_start@[gu] as int, lp.bucket_end@[gu] as int, groups@[gu]@[gi]));
                let idx = choose|idx: int| lp.bucket_start@[gu] <= idx < lp.bucket_end@[gu]
                    && #[trigger] lp.bucket_items@[idx] == groups@[gu]@[gi];
                assert(lp.bucket_items@[idx] == pat_i);
            }
            assert(lp.matches(ps));
        }
        Some(lp)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_bucket(
        &self,
        u: usize,
        values: &[&[u8]],
        borders: &[Borders],
        input: &[u8],
        last_byte: u8,
        bound: usize,
        init_retained: usize,
    ) -> (r: Option<usize>)
        requires
            input.len() > 0,
            last_byte == input@[input.len() - 1],
            u < self.bucket_start.len(),
            u < self.bucket_end.len(),
            u < self.bucket_bytes.len(),
            init_retained <= input.len(),
            values.len() == borders.len(),
        ensures
            r matches Some(ret) ==> init_retained <= ret <= input.len(),
            tables_fit(texts(values@), borders@) && self.matches(texts(values@)) ==> {
                &&& r is Some
                &&& match r {
                    Some(ret) => {
                        &&& ret == init_retained || exists|k: int| 0 <= k < values.len()
                            && #[trigger] held(input@, values@[k]@, ret as int)
                        &&& ret >= bound || forall|idx: int, l: int|
                            self.bucket_start@[u as int] <= idx < self.bucket_end@[u as int]
                            && #[trigger] held(input@, texts(values@)[self.bucket_items@[idx] as int], l)
                            ==> l <= ret
                    },
                    None => false,
                }
            },
    {
        let ghost ps = texts(values@);
        let ghost ok = tables_fit(ps, borders@) && self.matches(ps);
        let mut retained = init_retained;
        if self.bucket_bytes[u].contains(last_byte) {
            let start = self.bucket_start[u];
            let end = self.bucket_end[u];
            if start > end || end > self.bucket_items.len() {
                proof {
                    if ok {
                        let qs = patterns(self.matcher);
                        assert(qs[u as int].len() == HOLD_PREFIX);
                    }
                }
                return None;
            }
            let mut bi = start;
            while bi < end
                invariant
                    start == self.bucket_start@[u as int],
                    end == self.bucket_end@[u as int],
                    start <= bi <= end <= self.bucket_items.len(),
                    u < self.bucket_start.len(),
                    init_retained <= retained <= input.len(),
                    values.len() == borders.len(),
                    ps == texts(values@),
                    ok == (tables_fit(ps, borders@) && self.matches(ps)),
                    ok ==> retained == init_retained || exists|k: int| 0 <= k < values.len()
                        && #[trigger] held(input@, values@[k]@, retained as int),
                    ok ==> forall|idx: int, l: int|
                        start <= idx < bi
                        && #[trigger] held(input@, ps[self.bucket_items@[idx] as int], l) ==> l <= retained,
                decreases end - bi,
            {
                let pat_k = self.bucket_items[bi];
                if pat_k >= values.len() {
                    proof {
                        if ok {
                            let qs = patterns(self.matcher);
                            assert(u < qs.len());
                            assert(self.bucket_items@[bi as int] == pat_k);
                        }
                    }
                    return None;
                }
                let one = borders[pat_k].overlap(values[pat_k], input);
                proof {
                    if ok {
                        let qs = patterns(self.matcher);
                        assert(u < qs.len());
                        assert(self.bucket_items@[bi as int] == pat_k);
                        assert(ps[pat_k as int] == values@[pat_k as int]@);
                        assert(failure(ps[pat_k as int], borders@[pat_k as int]@));
                    }
                }
                if one > retained {
                    retained = one;
                    if retained >= bound {
                        return Some(retained);
                    }
                }
                bi += 1;
            }
        } else {
            proof {
                if ok {
                    let qs = patterns(self.matcher);
                    assert(u < qs.len());
                    assert forall|idx: int, l: int|
                        self.bucket_start@[u as int] <= idx < self.bucket_end@[u as int]
                        && #[trigger] held(input@, ps[self.bucket_items@[idx] as int], l) implies l <= retained by {
                        let pat_k = self.bucket_items@[idx] as int;
                        assert forall|j: int| 0 <= j && j + 1 < ps[pat_k].len() implies #[trigger] ps[pat_k][j] != input@[input.len() - 1] by {
                            if ps[pat_k][j] == input@[input.len() - 1] {
                                assert(self.bucket_bytes@[u as int].contains_spec(ps[pat_k][j]));
                            }
                        }
                        a_missing_last_byte_holds_nothing(input@, ps[pat_k]);
                    }
                }
            };
        }
        Some(retained)
    }

    #[allow(clippy::too_many_lines)]
    fn hold_long(&self, values: &[&[u8]], borders: &[Borders], input: &[u8], max_len: usize) -> (r: usize)
        requires
            input.len() >= HOLD_PREFIX,
            max_len > HOLD_PREFIX,
            values.len() == borders.len(),
        ensures
            r <= input.len(),
            tables_fit(texts(values@), borders@) && self.matches(texts(values@))
                && (forall|k: int| 0 <= k < values.len() ==> #[trigger] values@[k].len() <= max_len) ==> {
                &&& r == 0 || exists|k: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, r as int)
                &&& forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                    && #[trigger] held(input@, values@[k]@, l) ==> l <= r
            },
    {
        let ghost ps = texts(values@);
        let ghost ok = tables_fit(ps, borders@) && self.matches(ps)
            && forall|k: int| 0 <= k < values.len() ==> #[trigger] values@[k].len() <= max_len;
        let last_byte = input[input.len() - 1];
        if !self.any_byte.contains(last_byte) {
            proof {
                if ok {
                    let qs = patterns(self.matcher);
                    assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                        && #[trigger] held(input@, values@[k]@, l) implies l <= 0 by {
                        assert(ps[k] == values@[k]@);
                        let (u, idx) = choose|u: int, idx: int| 0 <= u < qs.len()
                            && #[trigger] self.bucket_start@[u] <= idx < self.bucket_end@[u]
                            && #[trigger] self.bucket_items@[idx] == k;
                        assert forall|j: int| 0 <= j && j + 1 < ps[k].len() implies #[trigger] ps[k][j] != input@[input.len() - 1] by {
                            if ps[k][j] == input@[input.len() - 1] {
                                assert(self.any_byte.contains_spec(ps[k][j]));
                            }
                        }
                        a_missing_last_byte_holds_nothing(input@, ps[k]);
                    }
                }
            }
            return 0;
        }
        let from = if input.len() >= max_len { input.len() - (max_len - 1) } else { 0 };
        let tail = &input[from..];
        let num_buckets = self.bucket_start.len();
        let mut retained: usize = 0;
        let mut pos: usize = 0;
        let mut checked: Vec<bool> = Vec::new();
        let mut checked_count: usize = 0;
        proof {
            if ok {
                let qs = patterns(self.matcher);
                assert(nonempty(qs)) by {
                    assert forall|u: int| 0 <= u < qs.len() implies #[trigger] qs[u].len() > 0 by {
                        assert(qs[u].len() == HOLD_PREFIX);
                    }
                }
                assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                    && l > tail.len() && #[trigger] held(input@, values@[k]@, l) implies l <= 0 by {
                    assert(values@[k].len() <= max_len);
                    assert(l < values@[k].len());
                    assert(l <= input.len());
                }
            }
        }
        while pos < tail.len() && checked_count < num_buckets
            invariant
                input.len() >= HOLD_PREFIX,
                last_byte == input@[input.len() - 1],
                from <= input.len(),
                from == 0 || input.len() - from == max_len - 1,
                tail@ == input@.subrange(from as int, input.len() as int),
                pos <= tail.len(),
                retained <= input.len(),
                num_buckets == self.bucket_start.len(),
                checked.len() == 0 || checked.len() == num_buckets,
                checked_count <= num_buckets,
                checked.len() == 0 ==> checked_count == 0,
                checked.len() == num_buckets ==> checked_count as nat == count_true(checked@),
                values.len() == borders.len(),
                ps == texts(values@),
                ok == (tables_fit(ps, borders@) && self.matches(ps)
                    && forall|k: int| 0 <= k < values.len() ==> #[trigger] values@[k].len() <= max_len),
                ok ==> retained == 0 || exists|k: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, retained as int),
                ok ==> forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                    && l > tail.len() - pos && #[trigger] held(input@, values@[k]@, l) ==> l <= retained,
                ok && checked.len() == num_buckets ==> forall|u: int, idx: int, l: int|
                    0 <= u < num_buckets && #[trigger] checked@[u]
                    && self.bucket_start@[u] <= idx < self.bucket_end@[u]
                    && #[trigger] held(input@, ps[self.bucket_items@[idx] as int], l) ==> l <= retained,
            decreases tail.len() - pos,
        {
            let max_possible = tail.len() - pos;
            if retained >= max_possible {
                proof {
                    if ok {
                        assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                            && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {}
                    }
                }
                return retained;
            }
            let hit = find(&self.matcher, tail, pos);
            match hit {
                None => {
                    proof {
                        if ok {
                            let qs = patterns(self.matcher);
                            assert(none_from(tail@, qs, pos as int));
                            assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                                && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {
                                assert(ps[k] == values@[k]@);
                                assert(l < values@[k].len() <= max_len);
                                a_suffix_holds_what_fits(input@, ps[k], from as int);
                                assert(held(tail@, ps[k], l));
                                let at = tail.len() - l;
                                if at >= pos {
                                    let (u, idx) = choose|u: int, idx: int| 0 <= u < qs.len()
                                        && #[trigger] self.bucket_start@[u] <= idx < self.bucket_end@[u]
                                        && #[trigger] self.bucket_items@[idx] == k;
                                    assert(ps[k].subrange(0, HOLD_PREFIX as int) == qs[u]);
                                    assert forall|j: int| 0 <= j < qs[u].len() implies #[trigger] qs[u][j] == tail@[at + j] by {
                                        assert(qs[u][j] == ps[k][j]);
                                        assert(ps[k][j] == tail@[tail.len() - l + j]);
                                    }
                                    assert(occurs(tail@, at, qs[u]));
                                }
                            }
                        }
                    }
                    return retained;
                },
                Some((at, _, u)) => {
                    let bound = tail.len() - at;
                    proof {
                        if ok {
                            let qs = patterns(self.matcher);
                            assert(leftmost_longest(tail@, qs, pos as int, at as int, u as int));
                            assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                                && l > bound && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {
                                assert(ps[k] == values@[k]@);
                                a_suffix_holds_what_fits(input@, ps[k], from as int);
                                assert(held(tail@, ps[k], l));
                                let start = tail.len() - l;
                                if start >= pos {
                                    assert(pos <= start < at);
                                    let (bu, idx) = choose|bu: int, idx: int| 0 <= bu < qs.len()
                                        && #[trigger] self.bucket_start@[bu] <= idx < self.bucket_end@[bu]
                                        && #[trigger] self.bucket_items@[idx] == k;
                                    assert(ps[k].subrange(0, HOLD_PREFIX as int) == qs[bu]);
                                    assert forall|j: int| 0 <= j < qs[bu].len() implies #[trigger] qs[bu][j] == tail@[start + j] by {
                                        assert(qs[bu][j] == ps[k][j]);
                                        assert(ps[k][j] == tail@[tail.len() - l + j]);
                                    }
                                    assert(occurs(tail@, start, qs[bu]));
                                }
                            }
                        }
                    }
                    if retained >= bound {
                        proof {
                            if ok {
                                assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                                    && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {}
                            }
                        }
                        return retained;
                    }
                    if u >= num_buckets || u >= self.bucket_end.len() || u >= self.bucket_bytes.len() {
                        return input.len();
                    }
                    if checked.is_empty() {
                        checked = vec![false; num_buckets];
                        proof {
                            count_true_all_false(checked@);
                        };
                    }
                    if !checked[u] {
                        let Some(next_ret) = self.check_bucket(u, values, borders, input, last_byte, bound, retained) else {
                            return input.len();
                        };
                        retained = next_ret;
                        if retained >= bound {
                            proof {
                                if ok {
                                    assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                                        && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {}
                                }
                            }
                            return retained;
                        }
                        proof {
                            count_true_set_true(checked@, u as int);
                        }
                        checked.set(u, true);
                        checked_count += 1;
                    }
                    proof {
                        if ok {
                            let qs = patterns(self.matcher);
                            assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                                && l > tail.len() - (at + 1) && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {
                                if l == bound {
                                    assert(ps[k] == values@[k]@);
                                    a_suffix_holds_what_fits(input@, ps[k], from as int);
                                    assert(held(tail@, ps[k], l));
                                    let (bu, idx) = choose|bu: int, idx: int| 0 <= bu < qs.len()
                                        && #[trigger] self.bucket_start@[bu] <= idx < self.bucket_end@[bu]
                                        && #[trigger] self.bucket_items@[idx] == k;
                                    assert(ps[k].subrange(0, HOLD_PREFIX as int) == qs[bu]);
                                    assert(occurs(tail@, at as int, qs[u as int]));
                                    assert(qs[bu] =~= qs[u as int]) by {
                                        assert forall|j: int| 0 <= j < HOLD_PREFIX implies qs[bu][j] == qs[u as int][j] by {
                                            assert(qs[bu][j] == ps[k][j]);
                                            assert(ps[k][j] == tail@[at + j]);
                                            assert(qs[u as int][j] == tail@[at + j]);
                                        }
                                    }
                                    assert(bu == u as int);
                                    assert(checked@[u as int]);
                                    assert(self.bucket_items@[idx] == k);
                                    assert(held(input@, ps[self.bucket_items@[idx] as int], l));
                                }
                            }
                        }
                    }
                    pos = at + 1;
                },
            }
        }
        proof {
            if ok {
                let qs = patterns(self.matcher);
                if checked_count == num_buckets {
                    if checked.len() == num_buckets {
                        count_true_full(checked@);
                    }
                    assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                        && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {
                        assert(ps[k] == values@[k]@);
                        let (u, idx) = choose|u: int, idx: int| 0 <= u < qs.len()
                            && #[trigger] self.bucket_start@[u] <= idx < self.bucket_end@[u]
                            && #[trigger] self.bucket_items@[idx] == k;
                        assert(checked.len() == num_buckets);
                        assert(checked@[u]);
                        assert(held(input@, ps[self.bucket_items@[idx] as int], l));
                    }
                } else {
                    assert(pos == tail.len());
                    assert forall|k: int, l: int| 0 <= k < values.len() && l >= HOLD_PREFIX
                        && #[trigger] held(input@, values@[k]@, l) implies l <= retained by {}
                }
            }
        }
        retained
    }
}

struct HoldIndex {
    max_len: usize,
    short_trie: ShortTrie,
    long_prefixes: Option<LongPrefixes>,
    long_built: bool,
    long_work: usize,
}

impl HoldIndex {
    closed spec fn matches(self, ps: Seq<Seq<u8>>) -> bool {
        &&& (forall|k: int| 0 <= k < ps.len() ==> #[trigger] ps[k].len() <= self.max_len)
        &&& self.short_trie.valid_for(ps)
        &&& self.short_trie.cap_spec() == HOLD_PREFIX as int
        &&& match self.long_prefixes {
            Some(lp) => lp.matches(ps),
            None => true,
        }
    }

    #[allow(clippy::use_self)]
    fn build(values: &[&[u8]], max_len: usize, build_long: bool) -> (r: Option<Self>)
        requires
            forall|k: int| 0 <= k < values.len() ==> #[trigger] values@[k].len() <= max_len,
        ensures
            r matches Some(idx) ==> idx.matches(texts(values@)),
    {
        let short_trie = ShortTrie::build(values, HOLD_PREFIX)?;
        let (long_prefixes, long_built) = if build_long && max_len > HOLD_PREFIX {
            (LongPrefixes::build(values), true)
        } else {
            (None, max_len <= HOLD_PREFIX)
        };
        let idx = HoldIndex {
            max_len,
            short_trie,
            long_prefixes,
            long_built,
            long_work: 0,
        };
        proof {
            let ps = texts(values@);
            assert forall|k: int| 0 <= k < ps.len() implies #[trigger] ps[k].len() <= max_len by {
                assert(ps[k] == values@[k]@);
                assert(values@[k].len() <= max_len);
            }
            assert(idx.matches(ps));
        }
        Some(idx)
    }

    fn ensure_long(&mut self, values: &[&[u8]], work: usize)
        ensures
            old(self).matches(texts(values@)) ==> final(self).matches(texts(values@)),
    {
        if !self.long_built && self.max_len > HOLD_PREFIX {
            self.long_work = self.long_work.saturating_add(work);
            if self.long_work >= LONG_INDEX_THRESHOLD {
                self.long_prefixes = LongPrefixes::build(values);
                self.long_built = true;
            }
        }
    }

    fn hold(&self, values: &[&[u8]], borders: &[Borders], input: &[u8]) -> (r: usize)
        ensures
            r <= input.len(),
            tables_fit(texts(values@), borders@) && self.matches(texts(values@)) ==> {
                &&& r == 0 || exists|k: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, r as int)
                &&& forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other) ==> other <= r
                &&& forall|rest: Seq<u8>| #[trigger] settled(input@, rest, texts(values@), input.len() - r)
            },
    {
        if values.len() != borders.len() {
            return input.len();
        }
        if input.is_empty() || self.max_len <= 1 {
            proof {
                if tables_fit(texts(values@), borders@) && self.matches(texts(values@)) {
                    let ps = texts(values@);
                    assert forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other) implies other <= 0 by {
                        assert(ps[k] == values@[k]@);
                        assert(ps[k].len() <= self.max_len);
                    }
                    assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other) implies other <= 0 by {
                        assert(ps[k].len() <= self.max_len);
                    }
                    a_held_back_tail_settles(input@, ps, 0);
                }
            }
            return 0;
        }
        let ghost ps = texts(values@);
        let ghost ok = tables_fit(ps, borders@) && self.matches(ps);
        if input.len() < HOLD_PREFIX || self.max_len <= HOLD_PREFIX {
            let r = self.short_trie.hold(input, Ghost(ps));
            proof {
                if ok {
                    if r > 0 {
                        let k = choose|k: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], r as int);
                        assert(ps[k] == values@[k]@);
                        assert(held(input@, values@[k]@, r as int));
                    }
                    assert forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other)
                        implies other <= r by {
                        assert(ps[k] == values@[k]@);
                        assert(ps[k].len() <= self.max_len);
                        assert(other < HOLD_PREFIX);
                    }
                    assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other)
                        implies other <= r by {
                        assert(ps[k] == values@[k]@);
                    }
                    a_held_back_tail_settles(input@, ps, r as int);
                }
            }
            return r;
        }
        if let Some(ref lp) = self.long_prefixes {
            proof {
                if ok {
                    assert forall|k: int| 0 <= k < values.len() implies #[trigger] values@[k].len() <= self.max_len by {
                        assert(ps[k] == values@[k]@);
                        assert(ps[k].len() <= self.max_len);
                    }
                }
            }
            let mut retained = lp.hold_long(values, borders, input, self.max_len);
            let ghost long_r = retained;
            if retained < HOLD_PREFIX - 1 {
                let short_r = self.short_trie.hold(input, Ghost(ps));
                if short_r > retained {
                    retained = short_r;
                    proof {
                        if ok {
                            let k = choose|k: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], short_r as int);
                            assert(ps[k] == values@[k]@);
                            assert(held(input@, values@[k]@, retained as int));
                        }
                    };
                }
            }
            proof {
                if ok {
                    assert forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other)
                        implies other <= retained by {
                        assert(ps[k] == values@[k]@);
                        if other >= HOLD_PREFIX {
                            assert(other <= long_r);
                        } else if long_r < HOLD_PREFIX - 1 {
                            assert(held(input@, ps[k], other));
                        } else {
                            assert(other <= HOLD_PREFIX - 1);
                            assert(long_r >= HOLD_PREFIX - 1);
                        }
                    }
                    assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other)
                        implies other <= retained by {
                        assert(ps[k] == values@[k]@);
                    }
                    a_held_back_tail_settles(input@, ps, retained as int);
                }
            }
            return retained;
        }
        hold(values, borders, input)
    }
}

proof fn only_one_leftmost_longest(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, s1: int, i1: int, s2: int, i2: int)
    requires
        leftmost_longest(haystack, patterns, from, s1, i1),
        leftmost_longest(haystack, patterns, from, s2, i2),
    ensures
        s1 == s2 && i1 == i2,
{
    if s1 < s2 {
        assert(!occurs(haystack, s1, patterns[i1]));
    }
    if s2 < s1 {
        assert(!occurs(haystack, s2, patterns[i2]));
    }
    assert(occurs(haystack, s1, patterns[i2]));
    assert(occurs(haystack, s2, patterns[i1]));
}

proof fn occurs_inside(input: Seq<u8>, rest: Seq<u8>, at: int, pattern: Seq<u8>)
    requires
        at + pattern.len() <= input.len(),
    ensures
        occurs(input + rest, at, pattern) == occurs(input, at, pattern),
{
    let whole = input + rest;
    if occurs(whole, at, pattern) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == input[at + j] by {
            assert(pattern[j] == whole[at + j]);
        }
    }
    if occurs(input, at, pattern) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == whole[at + j] by {
            assert(pattern[j] == input[at + j]);
        }
    }
}

proof fn lift(input: Seq<u8>, rest: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, start: int, index: int, boundary: int)
    requires
        settled(input, rest, patterns, boundary),
        leftmost_longest(input, patterns, from, start, index),
        start < boundary,
    ensures
        leftmost_longest(input + rest, patterns, from, start, index),
{
    let whole = input + rest;
    occurs_inside(input, rest, start, patterns[index]);
    assert forall|at: int, other: int| from <= at < start && 0 <= other < patterns.len() implies !#[trigger] occurs(whole, at, patterns[other]) by {
        if occurs(whole, at, patterns[other]) {
            occurs_inside(input, rest, at, patterns[other]);
        }
    }
    assert forall|other: int| 0 <= other < patterns.len() && #[trigger] occurs(whole, start, patterns[other]) implies patterns[other].len()
        < patterns[index].len() || (patterns[other].len() == patterns[index].len() && index <= other) by {
        occurs_inside(input, rest, start, patterns[other]);
    }
}

proof fn lift_gap(input: Seq<u8>, rest: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, to: int)
    requires
        settled(input, rest, patterns, to),
        forall|at: int, other: int|
            from <= at < to && 0 <= other < patterns.len() ==> !#[trigger] occurs(input, at, patterns[other]),
    ensures
        forall|at: int, other: int|
            from <= at < to && 0 <= other < patterns.len() ==> !#[trigger] occurs(input + rest, at, patterns[other]),
{
    assert forall|at: int, other: int| from <= at < to && 0 <= other < patterns.len() implies !#[trigger] occurs(input + rest, at, patterns[other]) by {
        if occurs(input + rest, at, patterns[other]) {
            occurs_inside(input, rest, at, patterns[other]);
        }
    }
}

proof fn occurs_shifted(haystack: Seq<u8>, cut: int, at: int, pattern: Seq<u8>)
    requires
        0 <= cut <= haystack.len(),
        0 <= at,
    ensures
        occurs(haystack, at + cut, pattern) == occurs(haystack.subrange(cut, haystack.len() as int), at, pattern),
{
    let tail = haystack.subrange(cut, haystack.len() as int);
    if occurs(haystack, at + cut, pattern) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == tail[at + j] by {
            assert(pattern[j] == haystack[at + cut + j]);
        }
    }
    if occurs(tail, at, pattern) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == haystack[at + cut + j] by {
            assert(pattern[j] == tail[at + j]);
        }
    }
}

proof fn leftmost_longest_shifted(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, cut: int, from: int, start: int, index: int)
    requires
        0 <= cut <= from,
        cut <= haystack.len(),
    ensures
        leftmost_longest(haystack, patterns, from, start, index)
            == leftmost_longest(haystack.subrange(cut, haystack.len() as int), patterns, from - cut, start - cut, index),
{
    let tail = haystack.subrange(cut, haystack.len() as int);
    if 0 <= index < patterns.len() && from <= start {
        occurs_shifted(haystack, cut, start - cut, patterns[index]);
        if leftmost_longest(haystack, patterns, from, start, index) {
            assert forall|at: int, other: int| from - cut <= at < start - cut && 0 <= other < patterns.len()
                implies !#[trigger] occurs(tail, at, patterns[other]) by {
                occurs_shifted(haystack, cut, at, patterns[other]);
            }
            assert forall|other: int| 0 <= other < patterns.len() && #[trigger] occurs(tail, start - cut, patterns[other])
                implies patterns[other].len() < patterns[index].len() || (patterns[other].len() == patterns[index].len() && index <= other) by {
                occurs_shifted(haystack, cut, start - cut, patterns[other]);
            }
        }
        if leftmost_longest(tail, patterns, from - cut, start - cut, index) {
            assert forall|at: int, other: int| from <= at < start && 0 <= other < patterns.len()
                implies !#[trigger] occurs(haystack, at, patterns[other]) by {
                occurs_shifted(haystack, cut, at - cut, patterns[other]);
            }
            assert forall|other: int| 0 <= other < patterns.len() && #[trigger] occurs(haystack, start, patterns[other])
                implies patterns[other].len() < patterns[index].len() || (patterns[other].len() == patterns[index].len() && index <= other) by {
                occurs_shifted(haystack, cut, start - cut, patterns[other]);
            }
        }
    }
}

proof fn best_below(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, count: int) -> (best: int)
    requires
        0 <= count <= patterns.len(),
    ensures
        (exists|other: int| 0 <= other < count && #[trigger] occurs(haystack, at, patterns[other])) ==> {
            &&& 0 <= best < count
            &&& occurs(haystack, at, patterns[best])
            &&& forall|other: int|
                0 <= other < count && #[trigger] occurs(haystack, at, patterns[other]) ==> patterns[other].len()
                    < patterns[best].len() || (patterns[other].len() == patterns[best].len() && best <= other)
        },
    decreases count,
{
    if count == 0 {
        -1
    } else {
        let earlier = best_below(haystack, patterns, at, count - 1);
        let last = count - 1;
        if occurs(haystack, at, patterns[last]) && (!(exists|other: int|
            0 <= other < last && #[trigger] occurs(haystack, at, patterns[other])) || patterns[last].len()
            > patterns[earlier].len()) {
            last
        } else {
            earlier
        }
    }
}

proof fn first_occurrence(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, start: int, at: int, index: int) -> (found: (int, int))
    requires
        start <= at,
        0 <= index < patterns.len(),
        occurs(haystack, at, patterns[index]),
    ensures
        leftmost_longest(haystack, patterns, start, found.0, found.1),
    decreases at - start,
{
    if exists|before: int, other: int|
        start <= before < at && 0 <= other < patterns.len() && #[trigger] occurs(haystack, before, patterns[other]) {
        let (before, other) = choose|before: int, other: int|
            start <= before < at && 0 <= other < patterns.len() && #[trigger] occurs(haystack, before, patterns[other]);
        first_occurrence(haystack, patterns, start, before, other)
    } else {
        let best = best_below(haystack, patterns, at, patterns.len() as int);
        (at, best)
    }
}

proof fn run_at(
    haystack: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
    start: int,
    end: int,
    at: int,
    index: int,
)
    requires
        0 <= start <= end <= haystack.len(),
        nonempty(patterns),
        leftmost_longest(haystack, patterns, start, at, index),
    ensures
        start <= at < at + patterns[index].len() <= haystack.len(),
        run(haystack, patterns, replacements, start, end) == if at < end {
            run(haystack, patterns, replacements, at + 1, if at + patterns[index].len() > end { at + patterns[index].len() } else { end })
        } else {
            haystack.subrange(end, at) + replacements[index] + run(
                haystack,
                patterns,
                replacements,
                at + 1,
                at + patterns[index].len(),
            )
        },
        pieces(haystack, patterns, start, end) == if at < end {
            pieces(haystack, patterns, at + 1, if at + patterns[index].len() > end { at + patterns[index].len() } else { end })
        } else {
            seq![Piece::Raw(end, at), Piece::Mark(index)] + pieces(haystack, patterns, at + 1, at + patterns[index].len())
        },
{
    let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
    only_one_leftmost_longest(haystack, patterns, start, s, i, at, index);
    assert(patterns[index].len() > 0);
}

proof fn run_none(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, replacements: Seq<Seq<u8>>, start: int, end: int)
    requires
        0 <= start <= end <= haystack.len(),
        forall|at: int, other: int|
            start <= at && 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other]),
    ensures
        run(haystack, patterns, replacements, start, end) == haystack.subrange(end, haystack.len() as int),
        pieces(haystack, patterns, start, end) == seq![Piece::Raw(end, haystack.len() as int)],
{
    if exists|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i) {
        let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
        assert(occurs(haystack, s, patterns[i]));
    }
}

proof fn run_skips(
    haystack: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
    start: int,
    end: int,
    to: int,
)
    requires
        0 <= start <= end <= haystack.len(),
        start <= to <= haystack.len(),
        nonempty(patterns),
        forall|at: int, other: int|
            start <= at < to && 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other]),
    ensures
        run(haystack, patterns, replacements, start, end) == if end < to {
            haystack.subrange(end, to) + run(haystack, patterns, replacements, to, to)
        } else {
            run(haystack, patterns, replacements, to, end)
        },
{
    let after = if end < to { to } else { end };
    if exists|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i) {
        let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
        assert(occurs(haystack, s, patterns[i]));
        assert(to <= s);
        assert(leftmost_longest(haystack, patterns, to, s, i));
        run_at(haystack, patterns, replacements, start, end, s, i);
        run_at(haystack, patterns, replacements, to, after, s, i);
        if end < to {
            let stop = s + patterns[i].len();
            let tail = replacements[i] + run(haystack, patterns, replacements, s + 1, stop);
            assert(haystack.subrange(end, s) =~= haystack.subrange(end, to) + haystack.subrange(to, s));
            assert(haystack.subrange(end, s) + replacements[i] + run(haystack, patterns, replacements, s + 1, stop)
                =~= haystack.subrange(end, s) + tail);
            assert(haystack.subrange(to, s) + replacements[i] + run(haystack, patterns, replacements, s + 1, stop)
                =~= haystack.subrange(to, s) + tail);
            assert(haystack.subrange(end, s) + tail =~= haystack.subrange(end, to) + (haystack.subrange(to, s) + tail));
        }
    } else {
        if exists|s: int, i: int| leftmost_longest(haystack, patterns, to, s, i) {
            let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, to, s, i);
            assert(leftmost_longest(haystack, patterns, start, s, i));
        }
        if end < to {
            assert(haystack.subrange(end, haystack.len() as int)
                =~= haystack.subrange(end, to) + haystack.subrange(to, haystack.len() as int));
        }
    }
}

proof fn run_shifted(
    haystack: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
    cut: int,
    start: int,
    end: int,
)
    requires
        0 <= cut <= start <= end <= haystack.len(),
        nonempty(patterns),
    ensures
        run(haystack, patterns, replacements, start, end)
            == run(haystack.subrange(cut, haystack.len() as int), patterns, replacements, start - cut, end - cut),
    decreases haystack.len() - start,
{
    let tail = haystack.subrange(cut, haystack.len() as int);
    if exists|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i) {
        let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
        let stop = s + patterns[i].len();
        leftmost_longest_shifted(haystack, patterns, cut, start, s, i);
        run_at(haystack, patterns, replacements, start, end, s, i);
        run_at(tail, patterns, replacements, start - cut, end - cut, s - cut, i);
        if s < end {
            run_shifted(haystack, patterns, replacements, cut, s + 1, if stop > end { stop } else { end });
        } else {
            run_shifted(haystack, patterns, replacements, cut, s + 1, stop);
            assert(haystack.subrange(end, s) =~= tail.subrange(end - cut, s - cut));
        }
    } else {
        let base = start - cut;
        if exists|s: int, i: int| leftmost_longest(tail, patterns, base, s, i) {
            let (s, i) = choose|s: int, i: int| leftmost_longest(tail, patterns, base, s, i);
            leftmost_longest_shifted(haystack, patterns, cut, start, s + cut, i);
        }
        assert(haystack.subrange(end, haystack.len() as int) =~= tail.subrange(end - cut, tail.len() as int));
    }
}

proof fn render_joins(haystack: Seq<u8>, replacements: Seq<Seq<u8>>, first: Seq<Piece>, second: Seq<Piece>)
    ensures
        render(haystack, replacements, first + second)
            == render(haystack, replacements, first) + render(haystack, replacements, second),
    decreases first.len(),
{
    if first.len() == 0 {
        assert(first + second =~= second);
        assert(Seq::<u8>::empty() + render(haystack, replacements, second) =~= render(haystack, replacements, second));
    } else {
        assert((first + second).drop_first() =~= first.drop_first() + second);
        render_joins(haystack, replacements, first.drop_first(), second);
        let head = shown(haystack, replacements, first[0]);
        assert(head + (render(haystack, replacements, first.drop_first()) + render(haystack, replacements, second))
            =~= (head + render(haystack, replacements, first.drop_first())) + render(haystack, replacements, second));
    }
}

proof fn render_one(haystack: Seq<u8>, replacements: Seq<Seq<u8>>, piece: Piece)
    ensures
        render(haystack, replacements, seq![piece]) == shown(haystack, replacements, piece),
{
    assert(seq![piece].drop_first() =~= Seq::<Piece>::empty());
    assert(render(haystack, replacements, Seq::<Piece>::empty()) == Seq::<u8>::empty());
    assert(shown(haystack, replacements, piece) + Seq::<u8>::empty() =~= shown(haystack, replacements, piece));
}

proof fn run_renders_pieces(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, replacements: Seq<Seq<u8>>, start: int, end: int)
    requires
        0 <= start <= end <= haystack.len(),
        nonempty(patterns),
    ensures
        run(haystack, patterns, replacements, start, end)
            == render(haystack, replacements, pieces(haystack, patterns, start, end)),
    decreases haystack.len() - start,
{
    if exists|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i) {
        let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
        let stop = s + patterns[i].len();
        run_at(haystack, patterns, replacements, start, end, s, i);
        if s < end {
            run_renders_pieces(haystack, patterns, replacements, s + 1, if stop > end { stop } else { end });
        } else {
            run_renders_pieces(haystack, patterns, replacements, s + 1, stop);
            let marks = seq![Piece::Raw(end, s), Piece::Mark(i)];
            render_joins(haystack, replacements, marks, pieces(haystack, patterns, s + 1, stop));
            assert(marks =~= seq![Piece::Raw(end, s)] + seq![Piece::Mark(i)]);
            render_joins(haystack, replacements, seq![Piece::Raw(end, s)], seq![Piece::Mark(i)]);
            render_one(haystack, replacements, Piece::Raw(end, s));
            render_one(haystack, replacements, Piece::Mark(i));
        }
    } else {
        render_one(haystack, replacements, Piece::Raw(end, haystack.len() as int));
    }
}

proof fn raw_pieces_miss_every_occurrence(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, start: int, end: int)
    requires
        0 <= start <= end <= haystack.len(),
        nonempty(patterns),
        covered_up_to(haystack, patterns, start, end),
    ensures
        forall|piece: int, at: int, index: int|
            0 <= piece < pieces(haystack, patterns, start, end).len() && 0 <= index < patterns.len()
                && #[trigger] occurs(haystack, at, patterns[index])
                ==> misses(#[trigger] pieces(haystack, patterns, start, end)[piece], at, patterns[index].len() as int),
    decreases haystack.len() - start,
{
    let parts = pieces(haystack, patterns, start, end);
    if exists|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i) {
        let (s, i) = choose|s: int, i: int| leftmost_longest(haystack, patterns, start, s, i);
        let stop = s + patterns[i].len();
        run_at(haystack, patterns, Seq::empty(), start, end, s, i);
        let next = if s < end && stop <= end { end } else { stop };
        assert forall|at: int, index: int|
            at < s + 1 && 0 <= index < patterns.len() && #[trigger] occurs(haystack, at, patterns[index])
            implies at + patterns[index].len() <= next by {
            if at >= start && at < s {
                assert(!occurs(haystack, at, patterns[index]));
            }
        }
        raw_pieces_miss_every_occurrence(haystack, patterns, s + 1, next);
        let later = pieces(haystack, patterns, s + 1, next);
        if s >= end {
            assert forall|at: int, index: int|
                0 <= index < patterns.len() && #[trigger] occurs(haystack, at, patterns[index])
                implies misses(Piece::Raw(end, s), at, patterns[index].len() as int) by {
                if at >= start && at < s {
                    assert(!occurs(haystack, at, patterns[index]));
                }
            }
            assert forall|piece: int| 2 <= piece < parts.len() implies #[trigger] parts[piece] == later[piece - 2] by {}
        }
    } else {
        assert forall|at: int, index: int|
            0 <= index < patterns.len() && #[trigger] occurs(haystack, at, patterns[index])
            implies misses(Piece::Raw(end, haystack.len() as int), at, patterns[index].len() as int) by {
            if at >= start {
                let _ = first_occurrence(haystack, patterns, start, at, index);
            }
        }
    }
}

pub(crate) proof fn a_scrub_releases_no_byte_of_any_secret(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, replacements: Seq<Seq<u8>>)
    requires
        nonempty(patterns),
    ensures
        scrub(haystack, patterns, replacements) == render(haystack, replacements, pieces(haystack, patterns, 0, 0)),
        forall|piece: int, at: int, index: int|
            0 <= piece < pieces(haystack, patterns, 0, 0).len() && 0 <= index < patterns.len()
                && #[trigger] occurs(haystack, at, patterns[index])
                ==> misses(#[trigger] pieces(haystack, patterns, 0, 0)[piece], at, patterns[index].len() as int),
{
    run_renders_pieces(haystack, patterns, replacements, 0, 0);
    raw_pieces_miss_every_occurrence(haystack, patterns, 0, 0);
}

fn append(out: &mut Vec<u8>, bytes: &[u8], limit: usize) -> (fits: bool)
    requires
        old(out).len() <= limit,
    ensures
        fits == (old(out).len() + bytes.len() <= limit),
        final(out)@ == if fits { old(out)@ + bytes@ } else { old(out)@ },
        final(out).len() <= limit,
{
    if bytes.len() > limit - out.len() {
        return false;
    }
    out.extend_from_slice(bytes);
    proof {
        assert(out@ =~= old(out)@ + bytes@);
    }
    true
}

pub(crate) open spec fn marks(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, code: usize) -> bool {
    &&& code <= patterns.len()
    &&& if code == 0 {
        forall|other: int| 0 <= other < patterns.len() ==> !#[trigger] occurs(haystack, at, patterns[other])
    } else {
        leftmost_longest(haystack, patterns, at, at, code - 1)
    }
}

pub(crate) open spec fn window(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, table: Seq<usize>, base: int) -> bool {
    &&& 0 <= base
    &&& base + table.len() <= haystack.len()
    &&& forall|i: int| 0 <= i < table.len() ==> #[trigger] marks(haystack, patterns, base + i, table[i])
}

pub(crate) open spec fn eligible(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, done: int, seen: int, index: int) -> bool {
    &&& 0 <= index < patterns.len()
    &&& occurs(haystack, at, patterns[index])
    &&& index < done || (index == done && at + patterns[index].len() <= seen)
}

pub(crate) open spec fn picks(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, done: int, seen: int, code: usize) -> bool {
    if code == 0 {
        forall|other: int| !#[trigger] eligible(haystack, patterns, at, done, seen, other)
    } else {
        &&& eligible(haystack, patterns, at, done, seen, code - 1)
        &&& forall|other: int| #[trigger] eligible(haystack, patterns, at, done, seen, other) ==> patterns[other].len()
            < patterns[code - 1].len() || (patterns[other].len() == patterns[code - 1].len() && code - 1 <= other)
    }
}

pub(crate) open spec fn valid(matcher: AhoCorasick, values: Seq<&[u8]>, borders: Seq<Borders>) -> bool {
    &&& patterns(matcher) == texts(values)
    &&& tables_fit(texts(values), borders)
}

proof fn fitted_patterns_are_nonempty(values: Seq<Seq<u8>>, borders: Seq<Borders>)
    requires
        tables_fit(values, borders),
    ensures
        nonempty(values),
{
    assert forall|i: int| 0 <= i < values.len() implies #[trigger] values[i].len() > 0 by {
        assert(failure(values[i], borders[i]@));
    }
}

proof fn a_full_match_is_an_occurrence(haystack: Seq<u8>, from: int, seen: int, pattern: Seq<u8>)
    requires
        0 <= from <= seen <= haystack.len(),
        pattern.len() <= seen - from,
    ensures
        ends_with(haystack.subrange(from, seen), pattern, pattern.len() as int) == occurs(haystack, seen - pattern.len(), pattern),
{
    let text = haystack.subrange(from, seen);
    let at = seen - pattern.len();
    if ends_with(text, pattern, pattern.len() as int) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == haystack[at + j] by {
            assert(pattern[j] == text[text.len() - pattern.len() + j]);
        }
    }
    if occurs(haystack, at, pattern) {
        assert forall|j: int| 0 <= j < pattern.len() implies #[trigger] pattern[j] == text[text.len() - pattern.len() + j] by {
            assert(pattern[j] == haystack[at + j]);
        }
    }
}

proof fn a_miss_from_nothing_holds_nothing(text: Seq<u8>, pattern: Seq<u8>, byte: u8)
    requires
        pattern.len() > 0,
        longest_held(text, pattern, 0),
        byte != pattern[0],
    ensures
        longest_held(text.push(byte), pattern, 0),
        !ends_with(text.push(byte), pattern, pattern.len() as int),
{
    let longer = text.push(byte);
    assert forall|k: int| 1 <= k && #[trigger] ends_with(longer, pattern, k) implies false by {
        one_more_byte(text, pattern, byte, k - 1);
        assert(held(text, pattern, k - 1));
    }
    assert(ends_with(longer, pattern, 0));
    assert forall|other: int| #[trigger] held(longer, pattern, other) implies other <= 0 by {
        if other >= 1 {
            assert(ends_with(longer, pattern, other));
        }
    }
}

fn widest(held: &[usize]) -> (r: usize)
    ensures
        forall|k: int| 0 <= k < held.len() ==> #[trigger] held@[k] <= r,
        r == 0 || exists|k: int| 0 <= k < held.len() && held@[k] == r,
{
    let mut widest: usize = 0;
    let mut k: usize = 0;
    while k < held.len()
        invariant
            k <= held.len(),
            forall|i: int| 0 <= i < k ==> #[trigger] held@[i] <= widest,
            widest == 0 || exists|i: int| 0 <= i < k && held@[i] == widest,
        decreases held.len() - k,
    {
        if held[k] > widest {
            widest = held[k];
        }
        k += 1;
    }
    widest
}

fn longest(values: &[&[u8]]) -> (r: usize)
    ensures
        forall|i: int| 0 <= i < values.len() ==> #[trigger] values@[i].len() <= r,
{
    let mut longest: usize = 0;
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len(),
            forall|i: int| 0 <= i < k ==> #[trigger] values@[i].len() <= longest,
        decreases values.len() - k,
    {
        if values[k].len() > longest {
            longest = values[k].len();
        }
        k += 1;
    }
    longest
}

fn shaped(matcher: Option<&AhoCorasick>, values: &[&[u8]], borders: &[Borders], replacements: &[&[u8]]) -> (r: Option<usize>)
    ensures
        streams(matcher, values@, borders@, replacements@) ==> r is Some,
        r matches Some(max_len) ==> forall|i: int| 0 <= i < values.len() ==> #[trigger] values@[i].len() <= max_len,
{
    if values.len() != borders.len() || values.len() != replacements.len() || (matcher.is_none() && !values.is_empty()) {
        return None;
    }
    let mut max_len: usize = 0;
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len() == borders.len(),
            streams(matcher, values@, borders@, replacements@) ==> tables_fit(texts(values@), borders@),
            forall|i: int| 0 <= i < k ==> #[trigger] values@[i].len() <= max_len,
        decreases values.len() - k,
    {
        proof {
            if streams(matcher, values@, borders@, replacements@) {
                assert(texts(values@)[k as int] == values@[k as int]@);
                assert(failure(texts(values@)[k as int], borders@[k as int]@));
            }
        }
        let len = values[k].len();
        if len == 0 || borders[k].table.len() != len {
            return None;
        }
        if len > max_len {
            max_len = len;
        }
        k += 1;
    }
    Some(max_len)
}

struct Window {
    table: Vec<usize>,
    base: usize,
    guard: usize,
    longest: usize,
}

#[allow(clippy::too_many_lines)]
fn fill(values: &[&[u8]], borders: &[Borders], input: &[u8], base: usize, stop: usize, longest: usize) -> (table: Vec<usize>)
    requires
        base < stop <= input.len(),
        forall|i: int| 0 <= i < values.len() ==> #[trigger] values@[i].len() <= longest,
    ensures
        base + table.len() <= input.len(),
        tables_fit(texts(values@), borders@) ==> window(input@, texts(values@), table@, base as int),
{
    let ghost ps = texts(values@);
    let ghost fit = tables_fit(ps, borders@);
    let remaining = input.len() - base;
    let count = if 0 < longest && longest <= (stop - base) / 4 {
        4 * longest
    } else {
        stop - base
    };
    let reach = if remaining - count >= longest {
        base + count + longest
    } else {
        input.len()
    };
    let mut table = vec![0usize; count];
    proof {
        if fit {
            fitted_patterns_are_nonempty(ps, borders@);
        }
    }
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len(),
            ps == texts(values@),
            fit == tables_fit(ps, borders@),
            fit ==> nonempty(ps),
            base + count <= reach <= input.len(),
            reach == input.len() || base + count + longest == reach,
            forall|i: int| 0 <= i < values.len() ==> #[trigger] values@[i].len() <= longest,
            table.len() == count,
            forall|i: int| 0 <= i < count ==> #[trigger] table@[i] <= k,
            fit ==> forall|i: int| 0 <= i < count ==> #[trigger] picks(input@, ps, base + i, k as int, base as int, table@[i]),
        decreases values.len() - k,
    {
        let pattern = values[k];
        let ghost here = k as int;
        proof {
            if fit {
                assert(ps[here] == pattern@);
                assert(failure(ps[here], borders@[here]@));
                assert forall|other: int| #[trigger] held(input@.subrange(base as int, base as int), pattern@, other) implies other <= 0 by {}
            }
        }
        if !pattern.is_empty() && k < borders.len() {
            let mut matched: usize = 0;
            let mut j: usize = base;
            while j < reach
                invariant
                    base <= j <= reach <= input.len(),
                    k < values.len() && k < borders.len(),
                    here == k,
                    pattern == values@[here],
                    pattern.len() > 0,
                    ps == texts(values@),
                    fit == tables_fit(ps, borders@),
                    fit ==> nonempty(ps),
                    table.len() == count,
                    forall|i: int| 0 <= i < count ==> #[trigger] table@[i] <= k + 1,
                    fit ==> longest_held(input@.subrange(base as int, j as int), pattern@, matched as int),
                    fit ==> forall|i: int| 0 <= i < count ==> #[trigger] picks(input@, ps, base + i, here, j as int, table@[i]),
                decreases reach - j,
            {
                let ghost text = input@.subrange(base as int, j as int);
                let (next, hit) = if matched == 0 && input[j] != pattern[0] {
                    proof {
                        if fit {
                            a_miss_from_nothing_holds_nothing(text, pattern@, input@[j as int]);
                        }
                    }
                    (0, false)
                } else {
                    let stepped = borders[k].step(pattern, matched, input[j], Ghost(text));
                    proof {
                        if fit {
                            assert(ps[here] == pattern@);
                            assert(failure(ps[here], borders@[here]@));
                        }
                    }
                    stepped
                };
                let ghost before = table@;
                proof {
                    assert(text.push(input@[j as int]) =~= input@.subrange(base as int, j + 1));
                    if fit {
                        assert(longest_held(text.push(input@[j as int]), pattern@, next as int));
                        assert(hit == ends_with(text.push(input@[j as int]), pattern@, pattern.len() as int));
                        if pattern.len() <= j + 1 - base {
                            a_full_match_is_an_occurrence(input@, base as int, j + 1, pattern@);
                        }
                    }
                }
                matched = next;
                j += 1;
                if hit && pattern.len() <= j - base {
                    let at = j - pattern.len();
                    if at - base < count {
                        let slot = at - base;
                        let current = table[slot];
                        if current == 0 || (current - 1 < values.len() && values[current - 1].len() < pattern.len()) {
                            table.set(slot, k + 1);
                        }
                    }
                }
                proof {
                    if fit {
                        let fresh = j - pattern.len();
                        assert forall|i: int| 0 <= i < count implies #[trigger] picks(input@, ps, base + i, here, j as int, table@[i]) by {
                            assert(picks(input@, ps, base + i, here, j - 1, before[i]));
                            let at = base + i;
                            if at + pattern.len() == j && occurs(input@, at, ps[here]) {
                                assert(hit);
                                assert(eligible(input@, ps, at, here, j as int, here));
                                if before[i] != 0 {
                                    let c = before[i] - 1;
                                    assert(eligible(input@, ps, at, here, j - 1, c));
                                }
                                assert forall|other: int| #[trigger] eligible(input@, ps, at, here, j as int, other) implies other == here
                                    || eligible(input@, ps, at, here, j - 1, other) by {}
                            } else {
                                assert forall|other: int| #[trigger] eligible(input@, ps, at, here, j as int, other) implies eligible(
                                    input@, ps, at, here, j - 1, other) by {}
                                assert forall|other: int| #[trigger] eligible(input@, ps, at, here, j - 1, other) implies eligible(
                                    input@, ps, at, here, j as int, other) by {}
                                if hit && pattern.len() <= j - base && fresh - base < count {
                                    assert(fresh != at);
                                }
                            }
                        }
                    }
                };
            }
            proof {
                if fit {
                    assert forall|i: int| 0 <= i < count implies #[trigger] picks(input@, ps, base + i, here + 1, base as int, table@[i]) by {
                        let at = base + i;
                        assert(picks(input@, ps, at, here, reach as int, table@[i]));
                        assert forall|other: int| #[trigger] eligible(input@, ps, at, here + 1, base as int, other) implies eligible(
                            input@, ps, at, here, reach as int, other) by {
                            if other == here {
                                assert(ps[other] == values@[here]@);
                            }
                        }
                        assert forall|other: int| #[trigger] eligible(input@, ps, at, here, reach as int, other) implies eligible(
                            input@, ps, at, here + 1, base as int, other) by {}
                    }
                }
            };
        } else {
            proof {
                if fit {
                    assert(ps[here].len() > 0);
                    assert(failure(ps[here], borders@[here]@));
                }
            };
        }
        k += 1;
    }
    proof {
        if fit {
            assert forall|i: int| 0 <= i < count implies #[trigger] marks(input@, ps, base + i, table@[i]) by {
                let at = base + i;
                assert(picks(input@, ps, at, values.len() as int, base as int, table@[i]));
                if table@[i] == 0 {
                    assert forall|other: int| 0 <= other < ps.len() implies !#[trigger] occurs(input@, at, ps[other]) by {
                        assert(!eligible(input@, ps, at, values.len() as int, base as int, other));
                    }
                } else {
                    let c = table@[i] - 1;
                    assert(eligible(input@, ps, at, values.len() as int, base as int, c));
                    assert forall|other: int| 0 <= other < ps.len() && #[trigger] occurs(input@, at, ps[other]) implies ps[other].len()
                        < ps[c].len() || (ps[other].len() == ps[c].len() && c <= other) by {
                        assert(eligible(input@, ps, at, values.len() as int, base as int, other));
                    }
                }
            }
        }
    }
    table
}

pub(crate) open spec fn noted(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, prior: int, done: int, seen: int, index: int) -> bool {
    &&& 0 <= index < patterns.len()
    &&& occurs(haystack, at, patterns[index])
    &&& at + patterns[index].len() <= prior || index < done || (index == done && at + patterns[index].len() <= seen)
}

pub(crate) open spec fn noted_best(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, at: int, prior: int, done: int, seen: int, code: usize) -> bool {
    if code == 0 {
        forall|other: int| !#[trigger] noted(haystack, patterns, at, prior, done, seen, other)
    } else {
        &&& noted(haystack, patterns, at, prior, done, seen, code - 1)
        &&& forall|other: int| #[trigger] noted(haystack, patterns, at, prior, done, seen, other) ==> patterns[other].len()
            < patterns[code - 1].len() || (patterns[other].len() == patterns[code - 1].len() && code - 1 <= other)
    }
}

pub(crate) open spec fn carried(text: Seq<u8>, patterns: Seq<Seq<u8>>, held: Seq<usize>, table: Seq<usize>) -> bool {
    &&& held.len() == patterns.len()
    &&& forall|k: int| 0 <= k < patterns.len() ==> longest_held(text, patterns[k], #[trigger] held[k] as int)
    &&& table.len() == text.len()
    &&& window(text, patterns, table, 0)
}

#[allow(clippy::too_many_lines)]
fn extend(values: &[&[u8]], borders: &[Borders], input: &[u8], from: usize, held: &mut Vec<usize>, codes: &mut Vec<usize>, base: usize)
    requires
        from <= input.len(),
        old(held).len() == values.len(),
        old(codes).len() == base + input.len(),
    ensures
        final(held).len() == values.len(),
        final(codes).len() == old(codes).len(),
        tables_fit(texts(values@), borders@)
            && carried(input@.subrange(0, from as int), texts(values@), old(held)@, old(codes)@.subrange(base as int, base + from))
            && (forall|i: int| from <= i < input.len() ==> #[trigger] old(codes)@[base + i] == 0)
            ==> carried(input@, texts(values@), final(held)@, final(codes)@.subrange(base as int, base + input.len())),
{
    let ghost ps = texts(values@);
    let ghost prefix = input@.subrange(0, from as int);
    let ghost fit = tables_fit(ps, borders@)
        && carried(prefix, ps, old(held)@, old(codes)@.subrange(base as int, base + from))
        && (forall|i: int| from <= i < input.len() ==> #[trigger] old(codes)@[base + i] == 0);
    let ghost start = old(held)@;
    let len = input.len();
    proof {
        if fit {
            fitted_patterns_are_nonempty(ps, borders@);
            assert forall|i: int| 0 <= i < len implies #[trigger] noted_best(input@, ps, i, from as int, 0, from as int, codes@[base + i]) by {
                if i < from {
                    let table = codes@.subrange(base as int, base + from);
                    assert(marks(prefix, ps, 0 + i, table[i]));
                    assert(table[i] == codes@[base + i]);
                    assert forall|other: int| 0 <= other < ps.len() implies #[trigger] occurs(prefix, i, ps[other])
                        == (occurs(input@, i, ps[other]) && i + ps[other].len() <= from) by {
                        if occurs(prefix, i, ps[other]) {
                            assert forall|j: int| 0 <= j < ps[other].len() implies #[trigger] ps[other][j] == input@[i + j] by {
                                assert(ps[other][j] == prefix[i + j]);
                            }
                        }
                        if occurs(input@, i, ps[other]) && i + ps[other].len() <= from {
                            assert forall|j: int| 0 <= j < ps[other].len() implies #[trigger] ps[other][j] == prefix[i + j] by {
                                assert(ps[other][j] == input@[i + j]);
                            }
                        }
                    }
                    if codes@[base + i] == 0 {
                        assert forall|other: int| !#[trigger] noted(input@, ps, i, from as int, 0, from as int, other) by {
                            if 0 <= other < ps.len() && occurs(input@, i, ps[other]) && i + ps[other].len() <= from {
                                assert(occurs(prefix, i, ps[other]));
                            }
                        }
                    } else {
                        let c = codes@[base + i] - 1;
                        assert(occurs(prefix, i, ps[c]));
                        assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, 0, from as int, other) implies ps[other].len()
                            < ps[c].len() || (ps[other].len() == ps[c].len() && c <= other) by {
                            assert(occurs(prefix, i, ps[other]));
                        }
                    }
                } else {
                    assert(old(codes)@[base + i] == 0);
                    assert forall|other: int| !#[trigger] noted(input@, ps, i, from as int, 0, from as int, other) by {
                        if 0 <= other < ps.len() {
                            assert(ps[other].len() > 0);
                        }
                    }
                }
            }
        }
    }
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len() == held.len(),
            from <= len == input.len(),
            codes.len() == base + len,
            ps == texts(values@),
            prefix == input@.subrange(0, from as int),
            fit ==> tables_fit(ps, borders@) && nonempty(ps),
            fit ==> forall|i: int| 0 <= i < k ==> longest_held(input@, ps[i], #[trigger] held@[i] as int),
            fit ==> forall|i: int| k <= i < values.len() ==> #[trigger] held@[i] == start[i],
            fit ==> forall|i: int| 0 <= i < values.len() ==> longest_held(prefix, ps[i], #[trigger] start[i] as int),
            fit ==> forall|i: int| 0 <= i < len ==> #[trigger] noted_best(input@, ps, i, from as int, k as int, from as int, codes@[base + i]),
        decreases values.len() - k,
    {
        let pattern = values[k];
        let ghost here = k as int;
        proof {
            if fit {
                assert(ps[here] == pattern@);
                assert(failure(ps[here], borders@[here]@));
                assert(longest_held(prefix, ps[here], start[here] as int));
            }
        }
        if !pattern.is_empty() && k < borders.len() {
            let mut matched: usize = held[k];
            let mut j: usize = from;
            while j < len
                invariant
                    from <= j <= len == input.len(),
                    k < values.len() == held.len() && k < borders.len(),
                    here == k,
                    pattern == values@[here],
                    pattern.len() > 0,
                    ps == texts(values@),
                    codes.len() == base + len,
                    fit ==> tables_fit(ps, borders@) && nonempty(ps),
                    fit ==> ps[here] == pattern@ && failure(pattern@, borders@[here]@),
                    fit ==> longest_held(input@.subrange(0, j as int), pattern@, matched as int),
                    fit ==> forall|i: int| 0 <= i < len ==> #[trigger] noted_best(input@, ps, i, from as int, here, j as int, codes@[base + i]),
                decreases len - j,
            {
                let ghost text = input@.subrange(0, j as int);
                let (next, hit) = if matched == 0 && input[j] != pattern[0] {
                    proof {
                        if fit {
                            a_miss_from_nothing_holds_nothing(text, pattern@, input@[j as int]);
                        }
                    }
                    (0, false)
                } else {
                    borders[k].step(pattern, matched, input[j], Ghost(text))
                };
                let ghost before = codes@;
                proof {
                    assert(text.push(input@[j as int]) =~= input@.subrange(0, j + 1));
                    if fit {
                        assert(longest_held(text.push(input@[j as int]), pattern@, next as int));
                        assert(hit == ends_with(text.push(input@[j as int]), pattern@, pattern.len() as int));
                        if pattern.len() <= j + 1 {
                            a_full_match_is_an_occurrence(input@, 0, j + 1, pattern@);
                        }
                    }
                }
                matched = next;
                j += 1;
                if hit && pattern.len() <= j {
                    let at = j - pattern.len();
                    let slot = base + at;
                    let current = codes[slot];
                    if current == 0 || (current - 1 < values.len() && values[current - 1].len() < pattern.len()) {
                        codes.set(slot, k + 1);
                    }
                }
                proof {
                    if fit {
                        let fresh = j - pattern.len();
                        assert forall|i: int| 0 <= i < len implies #[trigger] noted_best(input@, ps, i, from as int, here, j as int, codes@[base + i]) by {
                            assert(noted_best(input@, ps, i, from as int, here, j - 1, before[base + i]));
                            if i + pattern.len() == j && occurs(input@, i, ps[here]) {
                                assert(hit);
                                assert(noted(input@, ps, i, from as int, here, j as int, here));
                                if before[base + i] != 0 {
                                    let c = before[base + i] - 1;
                                    assert(noted(input@, ps, i, from as int, here, j - 1, c));
                                }
                                assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, here, j as int, other) implies other == here
                                    || noted(input@, ps, i, from as int, here, j - 1, other) by {}
                            } else {
                                assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, here, j as int, other) implies noted(
                                    input@, ps, i, from as int, here, j - 1, other) by {}
                                assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, here, j - 1, other) implies noted(
                                    input@, ps, i, from as int, here, j as int, other) by {}
                                if hit && pattern.len() <= j {
                                    assert(fresh != i);
                                }
                            }
                        }
                    }
                };
            }
            proof {
                if fit {
                    assert(input@.subrange(0, len as int) =~= input@);
                    assert forall|i: int| 0 <= i < len implies #[trigger] noted_best(input@, ps, i, from as int, here + 1, from as int, codes@[base + i]) by {
                        assert(noted_best(input@, ps, i, from as int, here, len as int, codes@[base + i]));
                        assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, here + 1, from as int, other) implies noted(
                            input@, ps, i, from as int, here, len as int, other) by {}
                        assert forall|other: int| #[trigger] noted(input@, ps, i, from as int, here, len as int, other) implies noted(
                            input@, ps, i, from as int, here + 1, from as int, other) by {}
                    }
                }
            };
            held.set(k, matched);
        } else {
            proof {
                if fit {
                    assert(ps[here].len() > 0);
                    assert(failure(ps[here], borders@[here]@));
                }
            };
        }
        k += 1;
    }
    proof {
        if fit {
            let table = codes@.subrange(base as int, base + len);
            assert forall|i: int| 0 <= i < len implies #[trigger] marks(input@, ps, 0 + i, table[i]) by {
                assert(table[i] == codes@[base + i]);
                assert(noted_best(input@, ps, i, from as int, values.len() as int, from as int, codes@[base + i]));
                if table[i] == 0 {
                    assert forall|other: int| 0 <= other < ps.len() implies !#[trigger] occurs(input@, i, ps[other]) by {
                        assert(!noted(input@, ps, i, from as int, values.len() as int, from as int, other));
                    }
                } else {
                    let c = table[i] - 1;
                    assert(noted(input@, ps, i, from as int, values.len() as int, from as int, c));
                    assert forall|other: int| 0 <= other < ps.len() && #[trigger] occurs(input@, i, ps[other]) implies ps[other].len()
                        < ps[c].len() || (ps[other].len() == ps[c].len() && c <= other) by {
                        assert(noted(input@, ps, i, from as int, values.len() as int, from as int, other));
                    }
                }
            }
            assert(window(input@, ps, table, 0));
        }
    };
}

spec fn seated(w: Window, input: Seq<u8>, values: Seq<&[u8]>) -> bool {
    &&& w.base + w.table.len() <= input.len()
    &&& forall|i: int| 0 <= i < values.len() ==> #[trigger] values[i].len() <= w.longest
}

fn locate(
    matcher: &AhoCorasick,
    values: &[&[u8]],
    borders: &[Borders],
    input: &[u8],
    w: &mut Window,
    from: usize,
    stop: usize,
) -> (hit: Option<(usize, usize, usize)>)
    requires
        seated(*old(w), input@, values@),
        valid(*matcher, values@, borders@) ==> window(input@, texts(values@), old(w).table@, old(w).base as int),
    ensures
        seated(*final(w), input@, values@),
        valid(*matcher, values@, borders@) ==> window(input@, texts(values@), final(w).table@, final(w).base as int),
        hit matches Some((start, end, index)) ==> from <= start <= end <= input.len(),
        valid(*matcher, values@, borders@) ==> reports(input@, patterns(*matcher), from as int, hit),
{
    let ghost ps = patterns(*matcher);
    let ghost ok = valid(*matcher, values@, borders@);
    proof {
        if ok {
            fitted_patterns_are_nonempty(texts(values@), borders@);
        }
    }
    let mut next = from;
    if w.base <= from && from - w.base < w.table.len() {
        let mut i = from - w.base;
        while i < w.table.len()
            invariant
                seated(*w, input@, values@),
                w.base + w.table.len() <= input.len(),
                w.base <= from,
                from - w.base <= i <= w.table.len(),
                ps == patterns(*matcher),
                ok == valid(*matcher, values@, borders@),
                ok ==> nonempty(ps),
                ok ==> window(input@, texts(values@), w.table@, w.base as int),
                ok ==> forall|at: int, other: int|
                    from <= at < w.base + i && 0 <= other < ps.len() ==> !#[trigger] occurs(input@, at, ps[other]),
            decreases w.table.len() - i,
        {
            let code = w.table[i];
            proof {
                if ok {
                    assert(marks(input@, ps, w.base + i, code));
                }
            }
            if code != 0 {
                let at = w.base + i;
                if code > values.len() || values[code - 1].len() > input.len() - at {
                    return None;
                }
                proof {
                    if ok {
                        assert(ps[code - 1] == values@[code - 1]@);
                        assert(leftmost_longest(input@, ps, at as int, at as int, code - 1));
                    }
                }
                return Some((at, at + values[code - 1].len(), code - 1));
            }
            i += 1;
        }
        next = w.base + w.table.len();
    }
    if next >= input.len() {
        return None;
    }
    let found = find(matcher, input, next);
    proof {
        if ok {
            assert forall|at: int, other: int| from <= at < next && 0 <= other < ps.len() implies !#[trigger] occurs(input@, at, ps[other]) by {}
        }
    }
    match found {
        None => None,
        Some((at, end, index)) => {
            if at >= input.len() {
                proof {
                    if ok {
                        assert(ps[index as int].len() > 0);
                    }
                }
                return None;
            }
            if at < stop && at < w.guard && stop <= input.len() {
                w.table = fill(values, borders, input, at, stop, w.longest);
                w.base = at;
            }
            w.guard = if w.longest <= input.len() - at { at + w.longest } else { input.len() };
            Some((at, end, index))
        },
    }
}

proof fn a_report_bounds_the_search(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, from: int, stop: int, hit: Option<(usize, usize, usize)>)
    requires
        reports(haystack, patterns, from, hit),
    ensures
        reports_before(haystack, patterns, from, stop, hit),
{
    if let Some((start, end, index)) = hit {
        if start >= stop {
            assert forall|at: int, other: int| from <= at < stop && 0 <= other < patterns.len()
                implies !#[trigger] occurs(haystack, at, patterns[other]) by {}
        }
    }
}

fn recall(values: &[&[u8]], input: &[u8], known: &[usize], from: usize, stop: usize) -> (hit: Option<(usize, usize, usize)>)
    requires
        stop <= input.len(),
    ensures
        hit matches Some((start, end, index)) ==> from <= start <= end <= input.len(),
        known.len() == input.len() && window(input@, texts(values@), known@, 0)
            ==> reports_before(input@, texts(values@), from as int, stop as int, hit),
{
    let ghost ps = texts(values@);
    let ghost ok = known.len() == input.len() && window(input@, ps, known@, 0);
    if known.len() != input.len() {
        return None;
    }
    let mut i = from;
    while i < stop
        invariant
            from <= i,
            stop <= input.len() == known.len(),
            ps == texts(values@),
            ok == (known.len() == input.len() && window(input@, ps, known@, 0)),
            ok ==> none_between(input@, ps, from as int, i as int),
        decreases stop - i,
    {
        let code = known[i];
        proof {
            if ok {
                assert(marks(input@, ps, 0 + i, known@[i as int]));
            }
        }
        if code != 0 {
            if code > values.len() || values[code - 1].len() > input.len() - i {
                return None;
            }
            proof {
                if ok {
                    assert(ps[code - 1] == values@[code - 1]@);
                    assert(leftmost_longest(input@, ps, i as int, i as int, code - 1));
                }
            }
            return Some((i, i + values[code - 1].len(), code - 1));
        }
        i += 1;
    }
    None
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit(
    matcher: Option<&AhoCorasick>,
    values: &[&[u8]],
    borders: &[Borders],
    replacements: &[&[u8]],
    input: &[u8],
    covered: usize,
    boundary: usize,
    limit: usize,
    capacity: usize,
    known: &[usize],
) -> (r: Option<(Vec<u8>, usize)>)
    requires
        covered <= input.len(),
        boundary <= input.len(),
    ensures
        r matches Some((out, open)) ==> out.len() <= limit && open <= input.len() - boundary,
        streams(matcher, values@, borders@, replacements@) && window(input@, texts(values@), known@, 0) ==> match r {
            Some((out, open)) => forall|rest: Seq<u8>|
                settled(input@, rest, pats(matcher), boundary as int)
                    ==> #[trigger] run(input@ + rest, pats(matcher), texts(replacements@), 0, covered as int) == out@ + run(
                    input@ + rest,
                    pats(matcher),
                    texts(replacements@),
                    boundary as int,
                    boundary + open,
                ),
            None => forall|rest: Seq<u8>|
                settled(input@, rest, pats(matcher), boundary as int)
                    ==> #[trigger] run(input@ + rest, pats(matcher), texts(replacements@), 0, covered as int).len() > limit,
        },
{
    let ghost ps = pats(matcher);
    let ghost reps = texts(replacements@);
    let ghost ready = streams(matcher, values@, borders@, replacements@) && window(input@, texts(values@), known@, 0);
    let ghost mut scanned: int = 0;
    let recalled = known.len() == input.len();
    let max_len = shaped(matcher, values, borders, replacements)?;
    proof {
        if ready {
            fitted_patterns_are_nonempty(texts(values@), borders@);
        }
    }
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    let mut end: usize = covered;
    if let Some(searcher) = matcher {
        if boundary > 0 {
            let mut start: usize = 0;
            let mut w = Window { table: Vec::new(), base: 0, guard: 0, longest: max_len };
            let mut found = if recalled {
                recall(values, input, known, start, boundary)
            } else {
                let hit = locate(searcher, values, borders, input, &mut w, start, boundary);
                proof {
                    if ready {
                        a_report_bounds_the_search(input@, ps, start as int, boundary as int, hit);
                    }
                }
                hit
            };
            while match found {
                Some((at, _, _)) => at < boundary,
                None => false,
            }
                invariant
                    start <= end <= input.len(),
                    start <= boundary <= input.len(),
                    out.len() <= limit,
                    ps == patterns(*searcher),
                    ps == pats(matcher),
                    scanned == start,
                    ready == (streams(matcher, values@, borders@, replacements@) && window(input@, texts(values@), known@, 0)),
                    recalled == (known.len() == input.len()),
                    ready ==> nonempty(ps) && replacements.len() == ps.len() && valid(*searcher, values@, borders@),
                    reps == texts(replacements@),
                    seated(w, input@, values@),
                    valid(*searcher, values@, borders@) ==> window(input@, texts(values@), w.table@, w.base as int),
                    found matches Some((at, stop, index)) ==> start <= at <= stop <= input.len(),
                    ready ==> reports_before(input@, ps, start as int, boundary as int, found),
                    ready ==> forall|rest: Seq<u8>|
                        settled(input@, rest, ps, boundary as int) ==> #[trigger] run(input@ + rest, ps, reps, 0, covered as int)
                            == out@ + run(input@ + rest, ps, reps, start as int, end as int),
                decreases input.len() - start,
            {
                let (at, stop, index) = found.unwrap();
                if stop <= at || index >= replacements.len() {
                    proof {
                        if ready {
                            assert(ps[index as int].len() > 0);
                        }
                    }
                    return None;
                }
                let ghost before = out@;
                proof {
                    if ready {
                        assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                            input@ + rest,
                            ps,
                            reps,
                            start as int,
                            end as int,
                        ) == if at < end {
                            run(input@ + rest, ps, reps, at + 1, if stop > end { stop as int } else { end as int })
                        } else {
                            input@.subrange(end as int, at as int) + reps[index as int] + run(input@ + rest, ps, reps, at + 1, stop as int)
                        } by {
                            let whole = input@ + rest;
                            lift(input@, rest, ps, start as int, at as int, index as int, boundary as int);
                            run_at(whole, ps, reps, start as int, end as int, at as int, index as int);
                            if at >= end {
                                assert(whole.subrange(end as int, at as int) =~= input@.subrange(end as int, at as int));
                            }
                        }
                    }
                }
                let replacement = replacements[index];
                if at < end {
                    if stop > end {
                        end = stop;
                    }
                } else {
                    if !append(&mut out, &input[end..at], limit) {
                        proof {
                            if ready {
                                assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                                    input@ + rest,
                                    ps,
                                    reps,
                                    0,
                                    covered as int,
                                ).len() > limit by {}
                            }
                        }
                        return None;
                    }
                    if !append(&mut out, replacement, limit) {
                        proof {
                            if ready {
                                assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                                    input@ + rest,
                                    ps,
                                    reps,
                                    0,
                                    covered as int,
                                ).len() > limit by {
                                    assert(reps[index as int] == replacement@);
                                }
                            }
                        }
                        return None;
                    }
                    proof {
                        if ready {
                            assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                                input@ + rest,
                                ps,
                                reps,
                                0,
                                covered as int,
                            ) == out@ + run(input@ + rest, ps, reps, at + 1, stop as int) by {
                                assert(reps[index as int] == replacement@);
                                let tail = run(input@ + rest, ps, reps, at + 1, stop as int);
                                assert(before + (input@.subrange(end as int, at as int) + reps[index as int] + tail)
                                    =~= out@ + tail);
                            }
                        }
                    }
                    end = stop;
                }
                start = at + 1;
                proof {
                    scanned = start as int;
                }
                found = if recalled {
                    recall(values, input, known, start, boundary)
                } else {
                    let hit = locate(searcher, values, borders, input, &mut w, start, boundary);
                    proof {
                        if ready {
                            a_report_bounds_the_search(input@, ps, start as int, boundary as int, hit);
                        }
                    }
                    hit
                };
            }
            proof {
                if ready {
                    assert(none_between(input@, ps, start as int, boundary as int));
                }
            };
        } else {
            proof {
                if ready {
                    assert(none_between(input@, ps, 0, boundary as int));
                    assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                        input@ + rest,
                        ps,
                        reps,
                        0,
                        covered as int,
                    ) == out@ + run(input@ + rest, ps, reps, scanned, end as int) by {
                        assert(out@ + run(input@ + rest, ps, reps, 0, covered as int) =~= run(input@ + rest, ps, reps, 0, covered as int));
                    }
                }
            };
        }
    }
    proof {
        if ready && matcher is None {
            assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                input@ + rest,
                ps,
                reps,
                0,
                covered as int,
            ) == out@ + run(input@ + rest, ps, reps, scanned, end as int) by {
                assert(out@ + run(input@ + rest, ps, reps, 0, covered as int) =~= run(input@ + rest, ps, reps, 0, covered as int));
            }
        }
    }
    proof {
        if ready {
            assert(scanned <= end && scanned <= boundary);
            assert forall|at: int, other: int| scanned <= at < boundary && 0 <= other < ps.len()
                implies !#[trigger] occurs(input@, at, ps[other]) by {}
            assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                input@ + rest,
                ps,
                reps,
                0,
                covered as int,
            ) == out@ + run(input@ + rest, ps, reps, scanned, end as int) by {}
        }
    }
    let ghost before = out@;
    let ghost stopped = end;
    if end < boundary {
        if !append(&mut out, &input[end..boundary], limit) {
            proof {
                if ready {
                    assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                        input@ + rest,
                        ps,
                        reps,
                        0,
                        covered as int,
                    ).len() > limit by {
                        let whole = input@ + rest;
                        lift_gap(input@, rest, ps, scanned, boundary as int);
                        run_skips(whole, ps, reps, scanned, stopped as int, boundary as int);
                        assert(whole.subrange(stopped as int, boundary as int) =~= input@.subrange(
                            stopped as int,
                            boundary as int,
                        ));
                    }
                }
            }
            return None;
        }
        end = boundary;
    }
    proof {
        if ready {
            assert forall|rest: Seq<u8>| settled(input@, rest, ps, boundary as int) implies #[trigger] run(
                input@ + rest,
                ps,
                reps,
                0,
                covered as int,
            ) == out@ + run(input@ + rest, ps, reps, boundary as int, end as int) by {
                let whole = input@ + rest;
                lift_gap(input@, rest, ps, scanned, boundary as int);
                run_skips(whole, ps, reps, scanned, stopped as int, boundary as int);
                if stopped < boundary {
                    let tail = run(whole, ps, reps, boundary as int, boundary as int);
                    assert(whole.subrange(stopped as int, boundary as int) =~= input@.subrange(
                        stopped as int,
                        boundary as int,
                    ));
                    assert(before + (input@.subrange(stopped as int, boundary as int) + tail) =~= out@ + tail);
                }
            }
        }
    }
    Some((out, end - boundary))
}

#[allow(clippy::too_many_arguments)]
fn scan_with(
    matcher: Option<&AhoCorasick>,
    values: &[&[u8]],
    borders: &[Borders],
    replacements: &[&[u8]],
    input: &[u8],
    covered: usize,
    limit: usize,
    retained: usize,
) -> (r: Option<(Vec<u8>, usize, usize)>)
    requires
        retained <= input.len(),
    ensures
        r matches Some((out, consumed, open)) ==> out.len() <= limit && consumed + open <= input.len(),
        streams(matcher, values@, borders@, replacements@)
            && (forall|rest: Seq<u8>| #[trigger] settled(input@, rest, texts(values@), input.len() - retained))
            && covered <= input.len() ==> match r {
            Some((out, consumed, open)) => forall|rest: Seq<u8>|
                #[trigger] run(input@ + rest, texts(values@), texts(replacements@), 0, covered as int) == out@ + run(
                    input@.subrange(consumed as int, input.len() as int) + rest,
                    texts(values@),
                    texts(replacements@),
                    0,
                    open as int,
                ),
            None => forall|rest: Seq<u8>|
                #[trigger] run(input@ + rest, texts(values@), texts(replacements@), 0, covered as int).len() > limit,
        },
{
    if covered > input.len() {
        return None;
    }
    let boundary = input.len() - retained;
    let need = boundary.saturating_sub(covered);
    let capacity = if need < limit { need } else { limit };
    let unknown: Vec<usize> = Vec::new();
    let result = emit(matcher, values, borders, replacements, input, covered, boundary, limit, capacity, unknown.as_slice());
    proof {
        if streams(matcher, values@, borders@, replacements@)
            && (forall|rest: Seq<u8>| #[trigger] settled(input@, rest, texts(values@), input.len() - retained))
        {
            assert(window(input@, texts(values@), unknown@, 0));
            let ps = texts(values@);
            let reps = texts(replacements@);
            assert(nonempty(ps)) by {
                assert forall|i: int| 0 <= i < ps.len() implies #[trigger] ps[i].len() > 0 by {
                    assert(failure(ps[i], borders@[i]@));
                }
            }
            assert forall|rest: Seq<u8>| #[trigger] settled(input@, rest, ps, boundary as int) by {
                assert(settled(input@, rest, texts(values@), input.len() - retained));
            }
            if result is Some {
                let out = (result->0).0;
                let open = (result->0).1;
                a_tail_restarts_the_run(input@, ps, reps, covered as int, boundary as int, out@, open as int);
            } else {
                assert forall|rest: Seq<u8>| #[trigger] run(input@ + rest, ps, reps, 0, covered as int).len() > limit by {
                    assert(settled(input@, rest, ps, boundary as int));
                }
            }
        }
    }
    let (out, open) = result?;
    Some((out, boundary, open))
}

#[allow(dead_code)]
fn scan(
    matcher: Option<&AhoCorasick>,
    values: &[&[u8]],
    borders: &[Borders],
    replacements: &[&[u8]],
    input: &[u8],
    covered: usize,
    limit: usize,
) -> (r: Option<(Vec<u8>, usize, usize)>)
    ensures
        r matches Some((out, consumed, open)) ==> out.len() <= limit && consumed + open <= input.len(),
        streams(matcher, values@, borders@, replacements@) && covered <= input.len() ==> match r {
            Some((out, consumed, open)) => forall|rest: Seq<u8>|
                #[trigger] run(input@ + rest, texts(values@), texts(replacements@), 0, covered as int) == out@ + run(
                    input@.subrange(consumed as int, input.len() as int) + rest,
                    texts(values@),
                    texts(replacements@),
                    0,
                    open as int,
                ),
            None => forall|rest: Seq<u8>|
                #[trigger] run(input@ + rest, texts(values@), texts(replacements@), 0, covered as int).len() > limit,
        },
{
    let retained = hold(values, borders, input);
    scan_with(matcher, values, borders, replacements, input, covered, limit, retained)
}

pub(crate) fn replace(
    matcher: Option<&AhoCorasick>,
    values: &[&[u8]],
    borders: &[Borders],
    replacements: &[&[u8]],
    bytes: &[u8],
    covered: usize,
    limit: usize,
) -> (r: Option<Vec<u8>>)
    ensures
        r matches Some(out) ==> out.len() <= limit,
        streams(matcher, values@, borders@, replacements@) && covered <= bytes.len() ==> match r {
            Some(out) => out@ == run(bytes@, texts(values@), texts(replacements@), 0, covered as int),
            None => run(bytes@, texts(values@), texts(replacements@), 0, covered as int).len() > limit,
        },
{
    if covered > bytes.len() {
        return None;
    }
    let capacity = if bytes.len() < limit { bytes.len() } else { limit };
    let unknown: Vec<usize> = Vec::new();
    let result = emit(matcher, values, borders, replacements, bytes, covered, bytes.len(), limit, capacity, unknown.as_slice());
    proof {
        let ps = pats(matcher);
        let reps = texts(replacements@);
        if streams(matcher, values@, borders@, replacements@) {
            assert(window(bytes@, texts(values@), unknown@, 0));
            fitted_patterns_are_nonempty(texts(values@), borders@);
            let nothing = Seq::<u8>::empty();
            assert(bytes@ + nothing =~= bytes@);
            assert forall|start: int, index: int|
                start < bytes.len() && 0 <= index < ps.len() && #[trigger] occurs(bytes@ + nothing, start, ps[index])
                implies start + ps[index].len() <= bytes.len() by {}
            assert(settled(bytes@, nothing, ps, bytes.len() as int));
            if result is Some {
                let out = (result->0).0;
                let open = (result->0).1;
                assert(run(bytes@ + nothing, ps, reps, 0, covered as int) == out@ + run(
                    bytes@ + nothing,
                    ps,
                    reps,
                    bytes.len() as int,
                    bytes.len() + open,
                ));
                run_none(bytes@, ps, reps, bytes.len() as int, bytes.len() as int);
                assert(bytes@.subrange(bytes.len() as int, bytes.len() as int) =~= Seq::<u8>::empty());
                assert(out@ + Seq::<u8>::empty() =~= out@);
            } else {
                assert(run(bytes@ + nothing, ps, reps, 0, covered as int).len() > limit);
            }
        }
    }
    let (out, _) = result?;
    Some(out)
}

proof fn a_tail_restarts_the_run(
    input: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
    covered: int,
    boundary: int,
    out: Seq<u8>,
    open: int,
)
    requires
        nonempty(patterns),
        0 <= boundary,
        0 <= open,
        boundary + open <= input.len(),
        forall|rest: Seq<u8>| #[trigger] settled(input, rest, patterns, boundary),
        forall|rest: Seq<u8>|
            settled(input, rest, patterns, boundary) ==> #[trigger] run(input + rest, patterns, replacements, 0, covered) == out + run(
                input + rest,
                patterns,
                replacements,
                boundary,
                boundary + open,
            ),
    ensures
        forall|rest: Seq<u8>|
            #[trigger] run(input + rest, patterns, replacements, 0, covered) == out + run(
                input.subrange(boundary, input.len() as int) + rest,
                patterns,
                replacements,
                0,
                open,
            ),
{
    assert forall|rest: Seq<u8>| #[trigger] run(input + rest, patterns, replacements, 0, covered) == out + run(
        input.subrange(boundary, input.len() as int) + rest,
        patterns,
        replacements,
        0,
        open,
    ) by {
        let whole = input + rest;
        assert(settled(input, rest, patterns, boundary));
        run_shifted(whole, patterns, replacements, boundary, boundary, boundary + open);
        assert(whole.subrange(boundary, whole.len() as int) =~= input.subrange(boundary, input.len() as int) + rest);
    }
}

proof fn a_kept_tail_stays_carried(input: Seq<u8>, patterns: Seq<Seq<u8>>, depths: Seq<usize>, table: Seq<usize>, cut: int)
    requires
        carried(input, patterns, depths, table),
        0 <= cut <= input.len(),
        forall|k: int| 0 <= k < depths.len() ==> #[trigger] depths[k] <= input.len() - cut,
    ensures
        carried(input.subrange(cut, input.len() as int), patterns, depths, table.subrange(cut, table.len() as int)),
{
    let tail = input.subrange(cut, input.len() as int);
    let rest = table.subrange(cut, table.len() as int);
    assert forall|k: int| 0 <= k < patterns.len() implies longest_held(tail, patterns[k], #[trigger] depths[k] as int) by {
        assert(longest_held(input, patterns[k], depths[k] as int));
        a_suffix_holds_what_fits(input, patterns[k], cut);
        assert(held(tail, patterns[k], depths[k] as int));
        assert forall|other: int| #[trigger] held(tail, patterns[k], other) implies other <= depths[k] by {
            assert(held(input, patterns[k], other));
        }
    }
    assert forall|i: int| 0 <= i < rest.len() implies #[trigger] marks(tail, patterns, 0 + i, rest[i]) by {
        assert(marks(input, patterns, 0 + (cut + i), table[cut + i]));
        assert(rest[i] == table[cut + i]);
        if rest[i] == 0 {
            assert forall|other: int| 0 <= other < patterns.len() implies !#[trigger] occurs(tail, i, patterns[other]) by {
                occurs_shifted(input, cut, i, patterns[other]);
            }
        } else {
            leftmost_longest_shifted(input, patterns, cut, cut + i, cut + i, rest[i] - 1);
        }
    }
}

fn compute_hold_indexed(
    hold_index: &mut Option<HoldIndex>,
    hold_work: &mut usize,
    values: &[&[u8]],
    borders: &[Borders],
    input: &[u8],
) -> (r: usize)
    ensures
        r <= input.len(),
        (match *old(hold_index) {
            Some(idx) => idx.matches(texts(values@)),
            None => true,
        }) ==> (match *final(hold_index) {
            Some(idx) => idx.matches(texts(values@)),
            None => true,
        }),
        tables_fit(texts(values@), borders@) && (match *old(hold_index) {
            Some(idx) => idx.matches(texts(values@)),
            None => true,
        }) ==> {
            &&& r == 0 || exists|k: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, r as int)
            &&& forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other) ==> other <= r
            &&& forall|rest: Seq<u8>| #[trigger] settled(input@, rest, texts(values@), input.len() - r)
        },
{
    if values.len() != borders.len() {
        return input.len();
    }
    if input.is_empty() || values.is_empty() {
        proof {
            if tables_fit(texts(values@), borders@) {
                let ps = texts(values@);
                assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other) implies other <= 0 by {}
                a_held_back_tail_settles(input@, ps, 0);
            }
        }
        return 0;
    }
    if let Some(idx) = hold_index {
        if !idx.long_built && input.len() >= HOLD_PREFIX && idx.max_len > HOLD_PREFIX {
            let tail = if input.len() < idx.max_len - 1 { input.len() } else { idx.max_len - 1 };
            let work = values.len().saturating_mul(tail);
            idx.ensure_long(values, work);
        }
        idx.hold(values, borders, input)
    } else {
        let max_len = longest(values);
        if max_len <= 1 {
            proof {
                if tables_fit(texts(values@), borders@) {
                    let ps = texts(values@);
                    assert forall|k: int, other: int| 0 <= k < values.len() && #[trigger] held(input@, values@[k]@, other) implies other <= 0 by {
                        assert(values@[k].len() <= max_len);
                    }
                    assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other) implies other <= 0 by {
                        assert(ps[k] == values@[k]@);
                        assert(values@[k].len() <= max_len);
                    }
                    a_held_back_tail_settles(input@, ps, 0);
                }
            }
            return 0;
        }
        let tail = if input.len() < max_len - 1 { input.len() } else { max_len - 1 };
        let work = values.len().saturating_mul(tail);
        *hold_work = hold_work.saturating_add(work);
        let short_only = input.len() < HOLD_PREFIX || max_len <= HOLD_PREFIX;
        let ready = if short_only {
            *hold_work >= SHORT_TRIE_THRESHOLD
        } else {
            *hold_work >= LONG_INDEX_THRESHOLD
        };
        #[allow(clippy::collapsible_if)]
        if ready {
            if let Some(idx) = HoldIndex::build(values, max_len, !short_only) {
                let r = idx.hold(values, borders, input);
                *hold_index = Some(idx);
                return r;
            }
        }
        hold(values, borders, input)
    }
}

pub(crate) struct Stream {
    pending: Vec<u8>,
    codes: Vec<usize>,
    held: Vec<usize>,
    head: usize,
    covered: usize,
    exact: bool,
    hold_index: Option<HoldIndex>,
    hold_work: usize,
}

impl Stream {
    pub(crate) closed spec fn bytes(self) -> Seq<u8> {
        self.pending@.subrange(self.head as int, self.pending.len() as int)
    }

    pub(crate) closed spec fn hidden(self) -> int {
        self.covered as int
    }

    pub(crate) closed spec fn sound(self, patterns: Seq<Seq<u8>>) -> bool {
        &&& self.head <= self.pending.len()
        &&& self.covered <= self.pending.len() - self.head
        &&& self.exact ==> {
            &&& self.codes.len() == self.pending.len()
            &&& carried(self.bytes(), patterns, self.held@, self.codes@.subrange(self.head as int, self.codes.len() as int))
        }
        &&& match self.hold_index {
            Some(idx) => idx.matches(patterns),
            None => true,
        }
    }

    #[allow(clippy::use_self)]
    pub(crate) fn new(capacity: usize) -> (r: Self)
        ensures
            forall|patterns: Seq<Seq<u8>>| #[trigger] r.sound(patterns),
            r.bytes() == Seq::<u8>::empty(),
            r.hidden() == 0,
    {
        let r = Stream {
            pending: Vec::with_capacity(capacity),
            codes: Vec::new(),
            held: Vec::new(),
            head: 0,
            covered: 0,
            exact: false,
            hold_index: None,
            hold_work: 0,
        };
        proof {
            assert(r.bytes() =~= Seq::<u8>::empty());
        }
        r
    }

    fn compact(&mut self)
        requires
            old(self).head <= old(self).pending.len(),
            old(self).exact ==> old(self).codes.len() == old(self).pending.len(),
        ensures
            final(self).bytes() == old(self).bytes(),
            final(self).covered == old(self).covered,
            final(self).exact == old(self).exact,
            final(self).held == old(self).held,
            final(self).hold_index == old(self).hold_index,
            final(self).head <= final(self).pending.len(),
            old(self).head == old(self).pending.len() ==> final(self).head == 0 && final(self).pending.len() == 0,
            final(self).exact ==> final(self).codes.len() == final(self).pending.len() && final(self).codes@.subrange(
                final(self).head as int,
                final(self).codes.len() as int,
            ) == old(self).codes@.subrange(old(self).head as int, old(self).codes.len() as int),
    {
        let head = self.head;
        let len = self.pending.len();
        let keep = len - head;
        if head == 0 || head < keep {
            return;
        }
        let ghost bytes = self.pending@;
        let ghost codes = self.codes@;
        let mut i: usize = 0;
        while i < keep
            invariant
                head == old(self).head,
                keep <= head,
                len == head + keep,
                i <= keep,
                bytes == old(self).pending@,
                codes == old(self).codes@,
                self.pending.len() == len,
                self.exact == old(self).exact,
                self.exact ==> self.codes.len() == len,
                self.held == old(self).held,
                self.hold_index == old(self).hold_index,
                self.covered == old(self).covered,
                self.head == head,
                forall|t: int| 0 <= t < i ==> #[trigger] self.pending@[t] == bytes[head + t],
                forall|t: int| head <= t < len ==> #[trigger] self.pending@[t] == bytes[t],
                self.exact ==> forall|t: int| 0 <= t < i ==> #[trigger] self.codes@[t] == codes[head + t],
                self.exact ==> forall|t: int| head <= t < len ==> #[trigger] self.codes@[t] == codes[t],
            decreases keep - i,
        {
            let byte = self.pending[head + i];
            self.pending.set(i, byte);
            if self.exact {
                let code = self.codes[head + i];
                self.codes.set(i, code);
            }
            i += 1;
        }
        let mut j: usize = keep;
        while j < len
            invariant
                keep <= j <= len,
                self.pending.len() == len,
                self.hold_index == old(self).hold_index,
                forall|t: int| 0 <= t < keep ==> #[trigger] self.pending@[t] == bytes[head + t],
            decreases len - j,
        {
            self.pending.set(j, 0);
            j += 1;
        }
        self.pending.truncate(keep);
        if self.exact {
            self.codes.truncate(keep);
        } else {
            self.codes.clear();
        }
        self.head = 0;
        proof {
            assert(self.bytes() =~= old(self).bytes());
            if self.exact {
                assert(self.codes@.subrange(0, self.codes.len() as int) =~= old(self).codes@.subrange(
                    old(self).head as int,
                    old(self).codes.len() as int,
                ));
            }
        };
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn push_exact(
        &mut self,
        matcher: Option<&AhoCorasick>,
        values: &[&[u8]],
        borders: &[Borders],
        replacements: &[&[u8]],
        chunk: &[u8],
        limit: usize,
    ) -> (r: Option<Vec<u8>>)
        requires
            old(self).head <= old(self).pending.len(),
            old(self).covered <= old(self).pending.len() - old(self).head,
        ensures
            r matches Some(out) ==> out.len() <= limit,
            streams(matcher, values@, borders@, replacements@) && old(self).sound(texts(values@)) ==> match r {
                Some(out) => final(self).sound(texts(values@)) && forall|rest: Seq<u8>|
                    #[trigger] run(old(self).bytes() + chunk@ + rest, texts(values@), texts(replacements@), 0, old(self).hidden())
                        == out@ + run(final(self).bytes() + rest, texts(values@), texts(replacements@), 0, final(self).hidden()),
                None => forall|rest: Seq<u8>|
                    #[trigger] run(old(self).bytes() + chunk@ + rest, texts(values@), texts(replacements@), 0, old(self).hidden()).len()
                        > limit,
            },
    {
        let ghost ps = texts(values@);
        let ghost reps = texts(replacements@);
        let ghost ready = streams(matcher, values@, borders@, replacements@) && old(self).sound(ps);
        let ghost before = old(self).bytes();
        proof {
            if ready {
                fitted_patterns_are_nonempty(ps, borders@);
            }
        }
        let head = self.head;
        let kept = self.pending.len() - head;
        let warm = self.exact && self.codes.len() == self.pending.len() && self.held.len() == values.len();
        self.exact = false;
        let from = if warm { kept } else { 0 };
        if !warm {
            self.held = vec![0usize; values.len()];
            self.codes = vec![0usize; self.pending.len()];
        }
        let ghost seeded = self.codes@;
        proof {
            if ready && !warm {
                assert forall|k: int| 0 <= k < ps.len() implies longest_held(
                    before.subrange(0, 0),
                    ps[k],
                    #[trigger] self.held@[k] as int,
                ) by {
                    assert(ps[k].len() > 0);
                    assert(held(before.subrange(0, 0), ps[k], 0));
                }
                assert(window(before.subrange(0, 0), ps, self.codes@.subrange(head as int, head as int), 0));
                assert(carried(before.subrange(0, 0), ps, self.held@, self.codes@.subrange(head as int, head as int)));
            }
            if ready && warm {
                assert(before.subrange(0, kept as int) =~= before);
            }
        }
        self.pending.extend_from_slice(chunk);
        let len = self.pending.len();
        self.codes.resize(len, 0);
        let input = &self.pending.as_slice()[head..];
        proof {
            assert(input@ =~= before + chunk@);
            assert(input@.subrange(0, from as int) =~= before.subrange(0, from as int));
            assert(self.codes@.subrange(head as int, head + from) =~= seeded.subrange(head as int, head + from));
            if ready && warm {
                assert(seeded.subrange(head as int, head + from) =~= old(self).codes@.subrange(
                    old(self).head as int,
                    old(self).codes.len() as int,
                ));
            }
            if ready {
                assert(carried(input@.subrange(0, from as int), ps, self.held@, self.codes@.subrange(head as int, head + from)));
                assert forall|i: int| from <= i < input.len() implies #[trigger] self.codes@[head + i] == 0 by {
                    if head + i >= seeded.len() {
                        assert(cloned(0usize, self.codes@[head + i]));
                    } else {
                        assert(!warm);
                        assert(cloned(0usize, seeded[head + i]));
                    }
                }
            }
        }
        extend(values, borders, input, from, &mut self.held, &mut self.codes, head);
        let retained = widest(self.held.as_slice());
        let size = input.len();
        if retained > size {
            proof {
                if ready {
                    let k = choose|k: int| 0 <= k < self.held.len() && self.held@[k] == retained;
                    assert(longest_held(input@, ps[k], self.held@[k] as int));
                }
            }
            return None;
        }
        let boundary = size - retained;
        let known = &self.codes.as_slice()[head..];
        proof {
            if ready {
                assert(known@ =~= self.codes@.subrange(head as int, head + size));
                assert forall|k: int, other: int| 0 <= k < ps.len() && #[trigger] held(input@, ps[k], other) implies other
                    <= retained by {
                    assert(longest_held(input@, ps[k], self.held@[k] as int));
                }
                a_held_back_tail_settles(input@, ps, retained as int);
            }
        }
        let need = boundary.saturating_sub(self.covered);
        let capacity = if need < limit { need } else { limit };
        let result = emit(matcher, values, borders, replacements, input, self.covered, boundary, limit, capacity, known);
        proof {
            if ready {
                assert(pats(matcher) == ps);
                if result is None {
                    assert forall|rest: Seq<u8>| #[trigger] run(before + chunk@ + rest, ps, reps, 0, old(self).hidden()).len()
                        > limit by {
                        assert(before + chunk@ =~= input@);
                        assert(settled(input@, rest, ps, boundary as int));
                    }
                } else {
                    let out = (result->0).0;
                    let open = (result->0).1;
                    a_tail_restarts_the_run(input@, ps, reps, old(self).hidden(), boundary as int, out@, open as int);
                    assert forall|k: int| 0 <= k < self.held@.len() implies #[trigger] self.held@[k] <= size - boundary by {}
                    a_kept_tail_stays_carried(input@, ps, self.held@, self.codes@.subrange(head as int, head + size), boundary as int);
                    assert(self.codes@.subrange(head as int, head + size).subrange(boundary as int, size as int)
                        =~= self.codes@.subrange(head + boundary, self.codes.len() as int));
                    assert(input@.subrange(boundary as int, size as int) =~= self.pending@.subrange(
                        head + boundary,
                        self.pending.len() as int,
                    ));
                    assert(before + chunk@ =~= input@);
                }
            }
        }
        let (out, open) = result?;
        self.head = head + boundary;
        self.covered = open;
        self.exact = true;
        self.compact();
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push(
        &mut self,
        matcher: Option<&AhoCorasick>,
        values: &[&[u8]],
        borders: &[Borders],
        replacements: &[&[u8]],
        chunk: &[u8],
        limit: usize,
    ) -> (r: Option<Vec<u8>>)
        ensures
            r matches Some(out) ==> out.len() <= limit,
            streams(matcher, values@, borders@, replacements@) && old(self).sound(texts(values@)) ==> match r {
                Some(out) => final(self).sound(texts(values@)) && forall|rest: Seq<u8>|
                    #[trigger] run(old(self).bytes() + chunk@ + rest, texts(values@), texts(replacements@), 0, old(self).hidden())
                        == out@ + run(final(self).bytes() + rest, texts(values@), texts(replacements@), 0, final(self).hidden()),
                None => forall|rest: Seq<u8>|
                    #[trigger] run(old(self).bytes() + chunk@ + rest, texts(values@), texts(replacements@), 0, old(self).hidden()).len()
                        > limit,
            },
    {
        let ghost ps = texts(values@);
        let ghost ready = streams(matcher, values@, borders@, replacements@) && old(self).sound(ps);
        let ghost before = old(self).bytes();
        if self.head > self.pending.len() || self.covered > self.pending.len() - self.head {
            return None;
        }
        let head = self.head;
        let kept = self.pending.len() - head;
        if chunk.len() < kept {
            self.push_exact(matcher, values, borders, replacements, chunk, limit)
        } else if kept == 0 {
            self.exact = false;
            let retained = compute_hold_indexed(&mut self.hold_index, &mut self.hold_work, values, borders, chunk);
            let result = scan_with(matcher, values, borders, replacements, chunk, 0, limit, retained);
            proof {
                assert(before =~= Seq::<u8>::empty());
                assert(before + chunk@ =~= chunk@);
                assert(self.covered == 0);
            }
            let Some((out, consumed, open)) = result else {
                self.pending.extend_from_slice(chunk);
                return None;
            };
            if consumed < chunk.len() {
                if self.head > 0 {
                    self.compact();
                }
                self.pending.extend_from_slice(&chunk[consumed..]);
                self.covered = open;
                proof {
                    assert(self.bytes() =~= chunk@.subrange(consumed as int, chunk.len() as int));
                };
            } else {
                self.covered = open;
                proof {
                    assert(self.bytes() =~= Seq::<u8>::empty());
                    assert(chunk@.subrange(consumed as int, chunk.len() as int) =~= Seq::<u8>::empty());
                };
            }
            Some(out)
        } else {
            self.exact = false;
            self.pending.extend_from_slice(chunk);
            let input = &self.pending.as_slice()[head..];
            proof {
                assert(input@ =~= before + chunk@);
                assert(input.len() == self.pending.len() - head);
            }
            let retained = compute_hold_indexed(&mut self.hold_index, &mut self.hold_work, values, borders, input);
            let result = scan_with(matcher, values, borders, replacements, input, self.covered, limit, retained);
            proof {
                if ready {
                    if result is Some {
                        let consumed = (result->0).1;
                        assert(input@.subrange(consumed as int, input.len() as int) =~= self.pending@.subrange(
                            head + consumed,
                            self.pending.len() as int,
                        ));
                    }
                }
            }
            let (out, consumed, open) = result?;
            self.head = head + consumed;
            self.covered = open;
            self.compact();
            Some(out)
        }
    }

    pub(crate) fn finish(
        &self,
        matcher: Option<&AhoCorasick>,
        values: &[&[u8]],
        borders: &[Borders],
        replacements: &[&[u8]],
        limit: usize,
    ) -> (r: Option<Vec<u8>>)
        ensures
            r matches Some(out) ==> out.len() <= limit,
            streams(matcher, values@, borders@, replacements@) && self.sound(texts(values@)) ==> match r {
                Some(out) => out@ == run(self.bytes(), texts(values@), texts(replacements@), 0, self.hidden()),
                None => run(self.bytes(), texts(values@), texts(replacements@), 0, self.hidden()).len() > limit,
            },
    {
        if self.head > self.pending.len() {
            return None;
        }
        replace(matcher, values, borders, replacements, &self.pending.as_slice()[self.head..], self.covered, limit)
    }
}

pub(crate) proof fn a_new_stream_agrees(patterns: Seq<Seq<u8>>, replacements: Seq<Seq<u8>>)
    ensures
        agrees(Seq::empty(), Seq::empty(), 0, Seq::empty(), patterns, replacements),
{
    assert forall|rest: Seq<u8>| Seq::<u8>::empty() + run(Seq::<u8>::empty() + rest, patterns, replacements, 0, 0)
        == #[trigger] scrub(Seq::<u8>::empty() + rest, patterns, replacements) by {
        assert(Seq::<u8>::empty() + run(Seq::<u8>::empty() + rest, patterns, replacements, 0, 0)
            =~= run(Seq::<u8>::empty() + rest, patterns, replacements, 0, 0));
    }
}

pub(crate) proof fn a_push_keeps_the_stream_in_agreement(
    emitted: Seq<u8>,
    pending: Seq<u8>,
    covered: int,
    received: Seq<u8>,
    chunk: Seq<u8>,
    out: Seq<u8>,
    kept: Seq<u8>,
    open: int,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
)
    requires
        agrees(emitted, pending, covered, received, patterns, replacements),
        forall|rest: Seq<u8>|
            #[trigger] run(pending + chunk + rest, patterns, replacements, 0, covered)
                == out + run(kept + rest, patterns, replacements, 0, open),
    ensures
        agrees(emitted + out, kept, open, received + chunk, patterns, replacements),
{
    assert forall|rest: Seq<u8>| (emitted + out) + run(kept + rest, patterns, replacements, 0, open)
        == #[trigger] scrub(received + chunk + rest, patterns, replacements) by {
        assert(pending + (chunk + rest) =~= pending + chunk + rest);
        assert(received + (chunk + rest) =~= received + chunk + rest);
        assert(emitted + run(pending + (chunk + rest), patterns, replacements, 0, covered)
            == scrub(received + (chunk + rest), patterns, replacements));
        assert(run(pending + chunk + rest, patterns, replacements, 0, covered)
            == out + run(kept + rest, patterns, replacements, 0, open));
        assert((emitted + out) + run(kept + rest, patterns, replacements, 0, open)
            =~= emitted + (out + run(kept + rest, patterns, replacements, 0, open)));
    }
}

pub(crate) proof fn a_finished_stream_equals_the_one_shot_scrub(
    emitted: Seq<u8>,
    pending: Seq<u8>,
    covered: int,
    received: Seq<u8>,
    patterns: Seq<Seq<u8>>,
    replacements: Seq<Seq<u8>>,
)
    requires
        agrees(emitted, pending, covered, received, patterns, replacements),
    ensures
        emitted + run(pending, patterns, replacements, 0, covered) == scrub(received, patterns, replacements),
{
    let nothing = Seq::<u8>::empty();
    assert(pending + nothing =~= pending);
    assert(received + nothing =~= received);
    assert(emitted + run(pending + nothing, patterns, replacements, 0, covered)
        == scrub(received + nothing, patterns, replacements));
}

}

impl Drop for Stream {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.pending);
    }
}

#[cfg(test)]
impl Stream {
    pub(crate) fn held_back(&self) -> usize {
        self.pending.len() - self.head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leftmost_longest(
        haystack: &[u8],
        patterns: &[Vec<u8>],
        from: usize,
    ) -> Option<(usize, usize, usize)> {
        (from..haystack.len()).find_map(|start| {
            patterns
                .iter()
                .enumerate()
                .filter(|(_, pattern)| haystack[start..].starts_with(pattern))
                .min_by_key(|(index, pattern)| (usize::MAX - pattern.len(), *index))
                .map(|(index, pattern)| (start, start + pattern.len(), index))
        })
    }

    fn roll(seed: &mut u64, bound: usize) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        usize::try_from(*seed % bound as u64).unwrap()
    }

    fn word(seed: &mut u64, alphabet: usize, length: usize) -> Vec<u8> {
        (0..length)
            .map(|_| b'a' + u8::try_from(roll(seed, alphabet)).unwrap())
            .collect()
    }

    fn reference(haystack: &[u8], patterns: &[Vec<u8>], replacements: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut end = 0;
        let mut start = 0;
        while let Some((at, stop, index)) = leftmost_longest(haystack, patterns, start) {
            if at < end {
                end = end.max(stop);
            } else {
                out.extend_from_slice(&haystack[end..at]);
                out.extend_from_slice(&replacements[index]);
                end = stop;
            }
            start = at + 1;
        }
        out.extend_from_slice(&haystack[end..]);
        out
    }

    fn uncovered(haystack: &[u8], patterns: &[Vec<u8>]) -> Vec<u8> {
        (0..haystack.len())
            .filter(|&at| {
                !patterns.iter().any(|pattern| {
                    (at.saturating_sub(pattern.len() - 1)..=at)
                        .any(|start| haystack[start..].starts_with(pattern))
                })
            })
            .map(|at| haystack[at])
            .collect()
    }

    struct Dictionary<'a> {
        matcher: &'a AhoCorasick,
        values: &'a [&'a [u8]],
        borders: &'a [Borders],
        replacements: &'a [&'a [u8]],
    }

    fn streamed(
        dictionary: &Dictionary<'_>,
        haystack: &[u8],
        limit: usize,
        sizes: &mut dyn FnMut(usize) -> usize,
    ) -> Option<Vec<u8>> {
        let mut stream = Stream::new(0);
        let mut out = Vec::new();
        let mut rest = haystack;
        while !rest.is_empty() {
            let take = sizes(rest.len()).min(rest.len());
            out.extend(stream.push(
                Some(dictionary.matcher),
                dictionary.values,
                dictionary.borders,
                dictionary.replacements,
                &rest[..take],
                limit - out.len(),
            )?);
            rest = &rest[take..];
        }
        out.extend(stream.finish(
            Some(dictionary.matcher),
            dictionary.values,
            dictionary.borders,
            dictionary.replacements,
            limit - out.len(),
        )?);
        Some(out)
    }

    fn chunkings(seed: u64) -> Vec<Box<dyn FnMut(usize) -> usize>> {
        let mut small = seed;
        let mut mixed = seed ^ 0x5bd1_e995;
        let mut empty = seed ^ 0x27d4_eb2f;
        let mut flip = false;
        vec![
            Box::new(|_| 1),
            Box::new(move |left| 1 + roll(&mut small, left.min(12))),
            Box::new(move |left| roll(&mut empty, left.min(4) + 1)),
            Box::new(move |left| {
                if roll(&mut mixed, 4) == 0 {
                    1 + roll(&mut mixed, left)
                } else {
                    1 + roll(&mut mixed, left.min(3))
                }
            }),
            Box::new(move |left| {
                flip = !flip;
                if flip { 1 + left / 2 } else { 1 }
            }),
        ]
    }

    #[test]
    fn one_shot_and_streamed_scrubs_follow_the_reference_and_release_no_secret_byte() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..3_000 {
            let alphabet = 2 + roll(&mut seed, 2);
            let count = 1 + roll(&mut seed, 6);
            let patterns: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let length = 1 + roll(&mut seed, 9);
                    word(&mut seed, alphabet, length)
                })
                .collect();
            let replacements: Vec<Vec<u8>> =
                (0..count).map(|index| vec![b'#'; index + 1]).collect();
            let length = roll(&mut seed, 120);
            let haystack = word(&mut seed, alphabet, length);
            let matcher = AhoCorasickBuilder::new()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&patterns)
                .unwrap();
            let values: Vec<&[u8]> = patterns.iter().map(Vec::as_slice).collect();
            let borders: Vec<Borders> = patterns
                .iter()
                .map(|pattern| Borders::new(pattern))
                .collect();
            let reps: Vec<&[u8]> = replacements.iter().map(Vec::as_slice).collect();
            let expected = reference(&haystack, &patterns, &replacements);
            let raw: Vec<u8> = expected
                .iter()
                .copied()
                .filter(|&byte| byte != b'#')
                .collect();
            assert_eq!(
                raw,
                uncovered(&haystack, &patterns),
                "{patterns:?} {haystack:?}"
            );
            let one_shot = replace(
                Some(&matcher),
                &values,
                &borders,
                &reps,
                &haystack,
                0,
                usize::MAX,
            );
            assert_eq!(
                one_shot.as_ref(),
                Some(&expected),
                "{patterns:?} {haystack:?}"
            );
            assert_eq!(
                replace(
                    Some(&matcher),
                    &values,
                    &borders,
                    &reps,
                    &haystack,
                    0,
                    expected.len().saturating_sub(1),
                )
                .is_none(),
                !expected.is_empty(),
            );
            let dictionary = Dictionary {
                matcher: &matcher,
                values: &values,
                borders: &borders,
                replacements: &reps,
            };
            for (index, mut sizes) in chunkings(seed).into_iter().enumerate() {
                assert_eq!(
                    streamed(&dictionary, &haystack, expected.len(), &mut sizes).as_ref(),
                    Some(&expected),
                    "chunking {index} {patterns:?} {haystack:?}"
                );
            }
            for mut sizes in chunkings(seed) {
                if !expected.is_empty() {
                    assert!(
                        streamed(&dictionary, &haystack, expected.len() - 1, &mut sizes).is_none()
                    );
                }
            }
            roll(&mut seed, 2);
        }
    }

    #[test]
    fn mismatched_tables_are_refused_instead_of_passing_bytes_through() {
        let patterns = [b"secret-one".to_vec(), b"secret-two!".to_vec()];
        let matcher = AhoCorasickBuilder::new()
            .match_kind(MatchKind::LeftmostLongest)
            .build(&patterns)
            .unwrap();
        let values: Vec<&[u8]> = patterns.iter().map(Vec::as_slice).collect();
        let reps: Vec<&[u8]> = vec![b"#1", b"#2"];
        let swapped = [Borders::new(&patterns[1]), Borders::new(&patterns[0])];
        let short = [Borders::new(&patterns[0])];
        let haystack = b"a secret-one and a secret-two!";
        for borders in [&swapped[..], &short[..]] {
            assert!(replace(Some(&matcher), &values, borders, &reps, haystack, 0, 4096).is_none());
            assert!(scan(Some(&matcher), &values, borders, &reps, haystack, 0, 4096).is_none());
        }
        let borders = [Borders::new(&patterns[0]), Borders::new(&patterns[1])];
        assert!(
            replace(
                Some(&matcher),
                &values,
                &borders,
                &reps[..1],
                haystack,
                0,
                4096
            )
            .is_none()
        );
        assert!(replace(None, &values, &borders, &reps, haystack, 0, 4096).is_none());
        assert_eq!(
            replace(Some(&matcher), &values, &borders, &reps, haystack, 0, 4096).unwrap(),
            b"a #1 and a #2"
        );
        let warmed = || {
            let mut stream = Stream::new(0);
            let mut out = Vec::new();
            for part in [&b"a secret-o"[..], b"n"] {
                out.extend(
                    stream
                        .push(Some(&matcher), &values, &borders, &reps, part, 4096)
                        .unwrap(),
                );
            }
            assert_eq!(stream.held_back(), 9);
            (stream, out)
        };
        for (tables, replacements) in [
            (&swapped[..], &reps[..]),
            (&short[..], &reps[..]),
            (&borders[..], &reps[..1]),
        ] {
            let (mut stream, _) = warmed();
            assert!(
                stream
                    .push(Some(&matcher), &values, tables, replacements, b"e", 4096)
                    .is_none()
            );
        }
        let (mut stream, _) = warmed();
        assert!(
            stream
                .push(None, &values, &borders, &reps, b"e", 4096)
                .is_none()
        );
        for (tables, replacements) in [
            (&swapped[..], &reps[..]),
            (&short[..], &reps[..]),
            (&borders[..], &reps[..1]),
        ] {
            let (mut stream, mut out) = warmed();
            assert!(
                stream
                    .push(Some(&matcher), &values, tables, replacements, b"e", 4096)
                    .is_none()
            );
            out.extend(
                stream
                    .push(Some(&matcher), &values, &borders, &reps, b" and", 4096)
                    .unwrap(),
            );
            out.extend(
                stream
                    .finish(Some(&matcher), &values, &borders, &reps, 4096)
                    .unwrap(),
            );
            assert_eq!(out, b"a #1 and");
        }
        let (mut stream, mut out) = warmed();
        out.extend(
            stream
                .push(Some(&matcher), &values, &borders, &reps, b"e", 4096)
                .unwrap(),
        );
        out.extend(
            stream
                .finish(Some(&matcher), &values, &borders, &reps, 4096)
                .unwrap(),
        );
        assert_eq!(out, b"a #1");
    }

    #[test]
    fn find_is_the_leftmost_longest_lowest_index_match() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2_000 {
            let alphabet = 2 + roll(&mut seed, 2);
            let count = 1 + roll(&mut seed, 12);
            let patterns: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let length = 1 + roll(&mut seed, 10);
                    word(&mut seed, alphabet, length)
                })
                .collect();
            let length = roll(&mut seed, 80);
            let haystack = word(&mut seed, alphabet, length);
            let words: Vec<&[u8]> = patterns.iter().map(Vec::as_slice).collect();
            let matcher = automaton(&words).unwrap();
            for from in 0..=haystack.len() + 1 {
                assert_eq!(
                    find(&matcher, &haystack, from),
                    leftmost_longest(&haystack, &patterns, from),
                    "{patterns:?} {haystack:?} {from}"
                );
            }
        }
    }

    #[test]
    fn hold_index_matches_scalar_hold_across_mixed_and_shared_prefixes() {
        let mut seed = 0x243f_6a88_85a3_08d3_u64;
        for _ in 0..500 {
            let alphabet = 2 + roll(&mut seed, 3);
            let count = 1 + roll(&mut seed, 16);
            let mut patterns: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let length = 1 + roll(&mut seed, 24);
                    word(&mut seed, alphabet, length)
                })
                .collect();
            if let Some(first) = patterns.first().cloned()
                && first.len() >= HOLD_PREFIX
            {
                let mut twin = first[..HOLD_PREFIX].to_vec();
                let extra = 1 + roll(&mut seed, 12);
                twin.extend(word(&mut seed, alphabet, extra));
                patterns.push(twin);
            }
            let values: Vec<&[u8]> = patterns.iter().map(Vec::as_slice).collect();
            let borders: Vec<Borders> = values.iter().map(|v| Borders::new(v)).collect();
            let max_len = longest(&values);
            let idx_short = HoldIndex::build(&values, max_len, false).unwrap();
            let idx_full = HoldIndex::build(&values, max_len, true).unwrap();
            for _ in 0..8 {
                let len = roll(&mut seed, 40);
                let input = word(&mut seed, alphabet, len);
                let expected = hold(&values, &borders, &input);
                assert_eq!(idx_short.hold(&values, &borders, &input), expected);
                assert_eq!(idx_full.hold(&values, &borders, &input), expected);
            }
        }
    }

    #[test]
    fn indexed_stream_redacts_adversarial_partial_prefixes_and_repeated_chars() {
        let mut secrets: Vec<Vec<u8>> = Vec::new();
        for i in 0..32_u8 {
            let mut s = vec![b'a'; 4095];
            s.push(b'0' + i);
            secrets.push(s);
        }
        let values: Vec<&[u8]> = secrets.iter().map(Vec::as_slice).collect();
        let borders: Vec<Borders> = values.iter().map(|v| Borders::new(v)).collect();
        let rep_bufs: Vec<Vec<u8>> = (0..values.len())
            .map(|i| format!("<S{i}>").into_bytes())
            .collect();
        let reps: Vec<&[u8]> = rep_bufs.iter().map(Vec::as_slice).collect();
        let matcher = automaton(&values).unwrap();

        let mut payload = Vec::new();
        // Repeated-character near-miss followed by completed secret across chunk boundary,
        // then a 4095-byte partial prefix broken by '!', then another completed secret.
        payload.extend(std::iter::repeat_n(b'a', 5000));
        payload.push(b'!');
        payload.extend(std::iter::repeat_n(b'a', 4095));
        payload.push(b'0' + 7);
        payload.extend_from_slice(b"middle");
        payload.extend(std::iter::repeat_n(b'a', 4095));
        payload.push(b'0' + 31);
        payload.extend_from_slice(b"tail");

        let expected = reference(&payload, &secrets, &rep_bufs);
        for chunk_size in [1_usize, 7, 64, 4095, 4096, 16_384] {
            let mut stream = Stream::new(0);
            let mut out = Vec::new();
            for chunk in payload.chunks(chunk_size) {
                out.extend(
                    stream
                        .push(
                            Some(&matcher),
                            &values,
                            &borders,
                            &reps,
                            chunk,
                            payload.len() * 2,
                        )
                        .unwrap(),
                );
            }
            out.extend(
                stream
                    .finish(Some(&matcher), &values, &borders, &reps, payload.len() * 2)
                    .unwrap(),
            );
            assert_eq!(out, expected, "chunk_size={chunk_size}");
            for secret in &secrets {
                assert!(
                    !out.windows(secret.len()).any(|w| w == secret.as_slice()),
                    "leaked secret at chunk_size={chunk_size}"
                );
            }
        }
    }

    #[test]
    fn indexed_stream_redacts_many_secrets_with_shared_prefixes_across_sse_chunks() {
        let mut secrets: Vec<Vec<u8>> = Vec::with_capacity(128);
        for i in 0..128_u32 {
            let mut s = format!("SHARED8!{:04}", i / 4).into_bytes();
            let fill_byte = b'A' + u8::try_from(i % 26).unwrap();
            s.resize(128, fill_byte);
            s.push(b'0' + u8::try_from(i % 10).unwrap());
            secrets.push(s);
        }
        // Also mix in short patterns (1..=8 bytes) to exercise ShortTrie + LongPrefixes together.
        secrets.push(b"Z".to_vec());
        secrets.push(b"XY".to_vec());
        secrets.push(b"1234567".to_vec());
        secrets.push(b"12345678".to_vec());

        let values: Vec<&[u8]> = secrets.iter().map(Vec::as_slice).collect();
        let borders: Vec<Borders> = values.iter().map(|v| Borders::new(v)).collect();
        let rep_bufs: Vec<Vec<u8>> = (0..values.len())
            .map(|i| format!("[R{i}]").into_bytes())
            .collect();
        let reps: Vec<&[u8]> = rep_bufs.iter().map(Vec::as_slice).collect();
        let matcher = automaton(&values).unwrap();

        let mut payload = Vec::new();
        for round in 0..40_usize {
            payload.extend_from_slice(b"data: {\"delta\":\"hello world ");
            let idx = (round * 17) % secrets.len();
            // Partial prefix (broken)
            let half = secrets[idx].len() / 2;
            payload.extend_from_slice(&secrets[idx][..half]);
            payload.extend_from_slice(b"__break__");
            // Complete secret
            payload.extend_from_slice(&secrets[idx]);
            payload.extend_from_slice(b"\"}\n\n");
        }

        let expected = reference(&payload, &secrets, &rep_bufs);
        for chunk_size in [1_usize, 64, 512, 16_384] {
            let mut stream = Stream::new(0);
            let mut out = Vec::new();
            for chunk in payload.chunks(chunk_size) {
                out.extend(
                    stream
                        .push(
                            Some(&matcher),
                            &values,
                            &borders,
                            &reps,
                            chunk,
                            payload.len() * 2,
                        )
                        .unwrap(),
                );
            }
            out.extend(
                stream
                    .finish(Some(&matcher), &values, &borders, &reps, payload.len() * 2)
                    .unwrap(),
            );
            assert_eq!(out, expected, "chunk_size={chunk_size}");
        }
    }
}

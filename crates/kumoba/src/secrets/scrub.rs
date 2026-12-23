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

fn shaped(matcher: Option<&AhoCorasick>, values: &[&[u8]], borders: &[Borders], replacements: &[&[u8]]) -> (r: bool)
    ensures
        streams(matcher, values@, borders@, replacements@) ==> r,
{
    if values.len() != borders.len() || values.len() != replacements.len() || (matcher.is_none() && !values.is_empty()) {
        return false;
    }
    let mut k: usize = 0;
    while k < values.len()
        invariant
            k <= values.len() == borders.len(),
            streams(matcher, values@, borders@, replacements@) ==> tables_fit(texts(values@), borders@),
        decreases values.len() - k,
    {
        proof {
            if streams(matcher, values@, borders@, replacements@) {
                assert(texts(values@)[k as int] == values@[k as int]@);
                assert(failure(texts(values@)[k as int], borders@[k as int]@));
            }
        }
        if values[k].is_empty() || borders[k].table.len() != values[k].len() {
            return false;
        }
        k += 1;
    }
    true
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
    if !shaped(matcher, values, borders, replacements) {
        return None;
    }
    proof {
        if ready {
            fitted_patterns_are_nonempty(texts(values@), borders@);
        }
    }
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    let mut end: usize = covered;
    if let Some(searcher) = matcher {
        let mut start: usize = 0;
        let mut w = Window { table: Vec::new(), base: 0, guard: 0, longest: longest(values) };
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
    if covered > input.len() {
        return None;
    }
    let retained = hold(values, borders, input);
    let boundary = input.len() - retained;
    let unknown: Vec<usize> = Vec::new();
    let result = emit(matcher, values, borders, replacements, input, covered, boundary, limit, 0, unknown.as_slice());
    proof {
        if streams(matcher, values@, borders@, replacements@) {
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

pub(crate) struct Stream {
    pending: Vec<u8>,
    codes: Vec<usize>,
    held: Vec<usize>,
    head: usize,
    covered: usize,
    exact: bool,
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
    }

    #[allow(clippy::use_self)]
    pub(crate) fn new(capacity: usize) -> (r: Self)
        ensures
            forall|patterns: Seq<Seq<u8>>| #[trigger] r.sound(patterns),
            r.bytes() == Seq::<u8>::empty(),
            r.hidden() == 0,
    {
        let r = Stream { pending: Vec::with_capacity(capacity), codes: Vec::new(), held: Vec::new(), head: 0, covered: 0, exact: false };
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
            final(self).head <= final(self).pending.len(),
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
        let ghost reps = texts(replacements@);
        let ghost ready = streams(matcher, values@, borders@, replacements@) && old(self).sound(ps);
        let ghost before = old(self).bytes();
        if self.head > self.pending.len() || self.covered > self.pending.len() - self.head {
            return None;
        }
        proof {
            if ready {
                fitted_patterns_are_nonempty(ps, borders@);
            }
        }
        let head = self.head;
        let kept = self.pending.len() - head;
        if chunk.len() < kept {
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
            let result = emit(matcher, values, borders, replacements, input, self.covered, boundary, limit, 0, known);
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
        } else {
            self.exact = false;
            self.pending.extend_from_slice(chunk);
            let input = &self.pending.as_slice()[head..];
            proof {
                assert(input@ =~= before + chunk@);
                assert(input.len() == self.pending.len() - head);
            }
            let result = scan(matcher, values, borders, replacements, input, self.covered, limit);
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
}

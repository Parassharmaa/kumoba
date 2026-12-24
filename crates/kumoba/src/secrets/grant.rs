use super::StoredSecret;
use super::scrub::{Borders, automaton, replace};
#[cfg(verus_keep_ghost)]
use super::scrub::{
    Piece, failure, misses, nonempty, occurs, patterns, pieces, render, scrub, shown, tables_fit,
    texts,
};
use crate::EgressEndpoint;
use aho_corasick::AhoCorasick;
use std::sync::Arc;
use vstd::prelude::*;

verus! {

#[cfg(verus_keep_ghost)]
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExStoredSecret(StoredSecret);

#[cfg(verus_keep_ghost)]
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExEgressEndpoint(EgressEndpoint);

pub(crate) uninterp spec fn placeholder_of(secret: StoredSecret) -> Seq<u8>;

pub(crate) uninterp spec fn value_of(secret: StoredSecret) -> Seq<u8>;

pub(crate) uninterp spec fn scope_allows(secret: StoredSecret, endpoint: EgressEndpoint) -> bool;

pub(crate) open spec fn placeholders(records: Seq<Arc<StoredSecret>>) -> Seq<Seq<u8>> {
    records.map_values(|record: Arc<StoredSecret>| placeholder_of(*record))
}

pub(crate) open spec fn values(records: Seq<Arc<StoredSecret>>) -> Seq<Seq<u8>> {
    records.map_values(|record: Arc<StoredSecret>| value_of(*record))
}

pub(crate) open spec fn authorized(bound: Seq<Arc<StoredSecret>>, endpoint: EgressEndpoint) -> Seq<Arc<StoredSecret>> {
    bound.filter(|record: Arc<StoredSecret>| scope_allows(*record, endpoint))
}

#[verifier::external_body]
fn placeholder(secret: &StoredSecret) -> (r: &[u8])
    ensures
        r@ == placeholder_of(*secret),
{
    secret.metadata.placeholder.as_bytes()
}

#[verifier::external_body]
fn value(secret: &StoredSecret) -> (r: &[u8])
    ensures
        r@ == value_of(*secret),
{
    secret.value.0.as_bytes()
}

#[verifier::external_body]
fn allows(secret: &StoredSecret, endpoint: &EgressEndpoint) -> (r: bool)
    ensures
        r == scope_allows(*secret, *endpoint),
{
    secret.metadata.scope.allows(endpoint)
}

fn authorize(bound: &[Arc<StoredSecret>], endpoint: &EgressEndpoint) -> (r: Vec<Arc<StoredSecret>>)
    ensures
        r@ == authorized(bound@, *endpoint),
{
    let ghost keep = |record: Arc<StoredSecret>| scope_allows(*record, *endpoint);
    let mut kept: Vec<Arc<StoredSecret>> = Vec::new();
    let mut i = 0;
    while i < bound.len()
        invariant
            i <= bound.len(),
            keep == (|record: Arc<StoredSecret>| scope_allows(*record, *endpoint)),
            kept@ == bound@.subrange(0, i as int).filter(keep),
        decreases bound.len() - i,
    {
        proof {
            bound@.subrange(0, i as int).lemma_filter_push(bound@[i as int], keep);
            assert(bound@.subrange(0, i + 1) =~= bound@.subrange(0, i as int).push(bound@[i as int]));
        }
        if allows(&bound[i], endpoint) {
            kept.push(bound[i].clone());
        }
        i += 1;
    }
    assert(bound@.subrange(0, bound.len() as int) =~= bound@);
    kept
}

pub(crate) struct Grants {
    pub(crate) matcher: Option<AhoCorasick>,
    pub(crate) records: Vec<Arc<StoredSecret>>,
    pub(crate) borders: Vec<Borders>,
}

impl Grants {
    #[verifier::type_invariant]
    pub(crate) closed spec fn paired(self) -> bool {
        &&& match self.matcher {
            Some(matcher) => patterns(matcher),
            None => Seq::empty(),
        } == placeholders(self.records@)
        &&& tables_fit(placeholders(self.records@), self.borders@)
    }

    #[allow(clippy::use_self)]
    pub(crate) fn new(bound: &[Arc<StoredSecret>], endpoint: &EgressEndpoint) -> (r: Option<Self>)
        ensures
            r matches Some(grants) ==> grants.records@ == authorized(bound@, *endpoint),
    {
        let records = authorize(bound, endpoint);
        let mut patterns: Vec<&[u8]> = Vec::new();
        let mut borders: Vec<Borders> = Vec::new();
        let mut i = 0;
        while i < records.len()
            invariant
                i <= records.len(),
                patterns.len() == i,
                borders.len() == i,
                forall|k: int| 0 <= k < i ==> (#[trigger] patterns@[k])@ == placeholder_of(*records@[k]) && patterns@[k]@.len() > 0,
                forall|k: int| 0 <= k < i ==> failure(placeholder_of(*records@[k]), (#[trigger] borders@[k])@),
            decreases records.len() - i,
        {
            let pattern = placeholder(&records[i]);
            if pattern.is_empty() {
                return None;
            }
            borders.push(Borders::new(pattern));
            patterns.push(pattern);
            i += 1;
        }
        assert(texts(patterns@) =~= placeholders(records@));
        assert(tables_fit(placeholders(records@), borders@));
        let matcher = if records.is_empty() {
            assert(placeholders(records@) =~= Seq::empty());
            None
        } else {
            Some(automaton(&patterns)?)
        };
        Some(Grants { matcher, records, borders })
    }

    pub(crate) fn authorizes_any(&self) -> bool {
        !self.records.is_empty()
    }

    pub(crate) fn substitute(&self, bytes: &[u8], limit: usize) -> (r: Option<Vec<u8>>)
        ensures
            r matches Some(out) ==> out.len() <= limit && out@ == scrub(bytes@, placeholders(self.records@), values(self.records@)),
            r is None ==> scrub(bytes@, placeholders(self.records@), values(self.records@)).len() > limit,
    {
        proof {
            use_type_invariant(self);
        }
        let mut patterns: Vec<&[u8]> = Vec::new();
        let mut replacements: Vec<&[u8]> = Vec::new();
        let mut i = 0;
        while i < self.records.len()
            invariant
                i <= self.records.len(),
                patterns.len() == i,
                replacements.len() == i,
                forall|k: int| 0 <= k < i ==> (#[trigger] patterns@[k])@ == placeholder_of(*self.records@[k]),
                forall|k: int| 0 <= k < i ==> (#[trigger] replacements@[k])@ == value_of(*self.records@[k]),
            decreases self.records.len() - i,
        {
            patterns.push(placeholder(&self.records[i]));
            replacements.push(value(&self.records[i]));
            i += 1;
        }
        assert(texts(patterns@) =~= placeholders(self.records@));
        assert(texts(replacements@) =~= values(self.records@));
        replace(self.matcher.as_ref(), &patterns, &self.borders, &replacements, bytes, 0, limit)
    }
}

proof fn kept_from<A>(items: Seq<A>, keep: spec_fn(A) -> bool, i: int)
    requires
        0 <= i < items.filter(keep).len(),
    ensures
        items.contains(items.filter(keep)[i]),
    decreases items.len(),
{
    reveal(Seq::filter);
    let rest = items.drop_last();
    if i < rest.filter(keep).len() {
        kept_from(rest, keep, i);
        let j = choose|j: int| 0 <= j < rest.len() && rest[j] == rest.filter(keep)[i];
        assert(items[j] == rest[j]);
    } else {
        assert(items[items.len() - 1] == items.filter(keep)[i]);
    }
}

proof fn marks_name_a_pattern(haystack: Seq<u8>, patterns: Seq<Seq<u8>>, start: int, end: int)
    ensures
        forall|k: int|
            0 <= k < pieces(haystack, patterns, start, end).len()
                ==> (#[trigger] pieces(haystack, patterns, start, end)[k] matches Piece::Mark(index) ==> 0 <= index
                < patterns.len()),
    decreases haystack.len() - start,
{
    if 0 <= start <= end <= haystack.len() && exists|at: int, index: int|
        super::scrub::leftmost_longest(haystack, patterns, start, at, index) {
        let (at, index) = choose|at: int, index: int| super::scrub::leftmost_longest(haystack, patterns, start, at, index);
        let stop = at + patterns[index].len();
        if stop <= at {
        } else if at < end {
            if stop > end {
                marks_name_a_pattern(haystack, patterns, at + 1, stop);
            } else {
                marks_name_a_pattern(haystack, patterns, at + 1, end);
            }
        } else {
            marks_name_a_pattern(haystack, patterns, at + 1, stop);
        }
    }
}

pub(crate) proof fn a_request_carries_only_values_its_endpoint_may_see(
    bound: Seq<Arc<StoredSecret>>,
    endpoint: EgressEndpoint,
    bytes: Seq<u8>,
)
    requires
        nonempty(placeholders(authorized(bound, endpoint))),
    ensures
        ({
            let records = authorized(bound, endpoint);
            let parts = pieces(bytes, placeholders(records), 0, 0);
            &&& scrub(bytes, placeholders(records), values(records)) == render(bytes, values(records), parts)
            &&& forall|k: int| 0 <= k < parts.len() ==> match #[trigger] parts[k] {
                Piece::Mark(index) => {
                    &&& 0 <= index < records.len()
                    &&& bound.contains(records[index])
                    &&& scope_allows(*records[index], endpoint)
                    &&& shown(bytes, values(records), parts[k]) == value_of(*records[index])
                },
                Piece::Raw(_, _) => forall|at: int, index: int|
                    0 <= index < records.len() && #[trigger] occurs(bytes, at, placeholder_of(*records[index]))
                        ==> misses(parts[k], at, placeholder_of(*records[index]).len() as int),
            }
        }),
{
    let keep = |record: Arc<StoredSecret>| scope_allows(*record, endpoint);
    let records = authorized(bound, endpoint);
    let patterns = placeholders(records);
    let parts = pieces(bytes, patterns, 0, 0);
    super::scrub::a_scrub_releases_no_byte_of_any_secret(bytes, patterns, values(records));
    marks_name_a_pattern(bytes, patterns, 0, 0);
    assert forall|k: int| 0 <= k < parts.len() implies match #[trigger] parts[k] {
        Piece::Mark(index) => {
            &&& 0 <= index < records.len()
            &&& bound.contains(records[index])
            &&& scope_allows(*records[index], endpoint)
            &&& shown(bytes, values(records), parts[k]) == value_of(*records[index])
        },
        Piece::Raw(_, _) => forall|at: int, index: int|
            0 <= index < records.len() && #[trigger] occurs(bytes, at, placeholder_of(*records[index]))
                ==> misses(parts[k], at, placeholder_of(*records[index]).len() as int),
    } by {
        match parts[k] {
            Piece::Mark(index) => {
                bound.lemma_filter_pred(keep, index);
                kept_from(bound, keep, index);
            },
            Piece::Raw(_, _) => {
                assert forall|at: int, index: int|
                    0 <= index < records.len() && #[trigger] occurs(bytes, at, placeholder_of(*records[index]))
                        implies misses(parts[k], at, placeholder_of(*records[index]).len() as int) by {
                    assert(patterns[index] == placeholder_of(*records[index]));
                    assert(occurs(bytes, at, patterns[index]));
                }
            },
        }
    }
}

}

//! Compiled control (`plans/compiled-control.md`): an experimental variant
//! of the grouped NFA whose stream is one state id.
//!
//! The grouped NFA closes and consumes its rows at every byte, in worker
//! scratch.  This variant does that work once, when the regex is compiled:
//! it explores every set of rows a stream can hold, and stores the step
//! from each set on each byte in a table.  A stream then holds the id of
//! its set and nothing else: no rows, no scratch, no cache that fills
//! while matching.
//!
//! # Status
//!
//! Milestone C1: plans without counted scopes.  For those the table is the
//! deterministic automaton of the pattern with the fewest states (its
//! columns, the byte classes, are those of the plan and are not merged).  The variant is only
//! ever forced ([`CompiledStream`],
//! [`MatcherMemory::matcher_compiled`](crate::MatcherMemory::matcher_compiled));
//! it takes no part in automatic selection.
//!
//! # Construction
//!
//! A *raw state* is what a [`GroupedStream`](super::GroupedStream) holds
//! between two bytes, for a plan without counters: the set of active raw
//! rows, and what the assertions need to know about the previous byte (its
//! *previous-byte class*; the start of the input is a class of its own).
//!
//! 1. Bytes that no node and no assertion tells apart form a *byte class*;
//!    the table has one column per class.
//! 2. Raw states are explored from the start.  The step of a raw state on
//!    a class is the grouped step on a byte of that class: the closure
//!    before the byte, then its consumption.  Exploration stops as soon as
//!    a limit is passed.
//! 3. A raw state whose closure matches with the next byte unknown has
//!    matched whatever follows, as in the grouped NFA: it is replaced by
//!    the one `MATCH` state.  A raw state is *final* when its closure
//!    matches at the end of the input.
//! 4. Equivalent raw states are merged (Hopcroft's algorithm).  The states
//!    from which no match can follow become the one `DEAD` state.
//!
//! A stream stops reading at `MATCH` and at `DEAD`.  In a *scan state*,
//! one that every byte but a few keeps (up to three, a range, or up to
//! eight), it looks for these bytes instead of stepping: the idle stretches of a pattern
//! that starts with a literal cost what a prefilter does.

use std::cell::Cell;
use std::fmt;
use std::sync::OnceLock;

use super::analysis::Rejection;
use super::exact::accepts;
use super::{GroupedNfaPlan, Op, Scope, Succ};
use crate::memclass::{MemclassTable, memclass};
use crate::memrange::memrange;
use crate::{AssertEval, AssertKind, ByteClassBits, ByteMap, Regex, State, StateIdx};

/// A scan needs at least this many bytes ahead.
const SCAN_MIN: usize = 16;
/// A scan that finds its byte nearer than this has not paid for itself:
/// about the table steps that one search costs.
const SCAN_CLOSE: usize = 4;
/// After this many scans in a row that have not paid for themselves,
/// [`SCAN_PAUSE`] bytes are stepped through without scanning: where the
/// bytes a scan state waits for are frequent, the table is faster than
/// looking for them.
const SCAN_NEAR: u32 = 8;
/// The widest range of bytes worth looking for: a state that a wider one
/// leaves is seldom kept for long.
const SCAN_RANGE: usize = 64;
const SCAN_PAUSE: usize = 128;

/// The state of a stream that has matched: every byte keeps it.
const MATCH: u16 = 0;
/// The state of a stream that can no longer match: every byte keeps it.
const DEAD: u16 = 1;

// ---------------------------------------------------------------------------
// Limits and rejections
// ---------------------------------------------------------------------------

/// Compile-time limits of the construction.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompiledLimits {
    /// Raw states explored before minimisation.
    pub(crate) max_raw_states: usize,
    /// Entries of the raw table (raw states times byte classes): bounds
    /// the transient memory of the construction, at its peak about 16
    /// bytes an entry for minimisation (the table, its inverse and the
    /// offsets of the inverse, twice) beside the explored sets.
    pub(crate) max_raw_entries: usize,
    /// Work of the exploration, which bounds its time: nodes visited by
    /// the closures, consumers fired, and bitmap words scanned.
    pub(crate) max_work: u64,
    /// States of the final table; ids are `u16` (a table entry is an id
    /// shifted to its row's index, in a `u32`).
    pub(crate) max_states: usize,
    /// Bytes of the final table.
    pub(crate) max_table_bytes: usize,
}

impl CompiledLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_raw_states: 16_384,
        max_raw_entries: 1 << 21,
        max_work: 1 << 25,
        max_states: 65_535,
        max_table_bytes: 4 << 20,
    };
}

/// Why a regex has no compiled control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledRejection {
    /// The grouped analysis, which the construction starts from, rejected
    /// the graph.
    Grouped(Rejection),
    /// The plan has counted scopes (not supported yet).
    Counters,
    /// More raw states than the limit.
    TooManyRawStates { limit: usize },
    /// More raw table entries than the limit.
    RawTableTooLarge { entries: usize, limit: usize },
    /// The exploration would do more work than the limit.
    TooMuchWork { limit: u64 },
    /// More states than the limit after minimisation.
    TooManyStates { states: usize, limit: usize },
    /// The table would exceed its budget.
    TableTooLarge { bytes: usize, limit: usize },
}

impl fmt::Display for CompiledRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Grouped(r) => write!(f, "{r}"),
            Self::Counters => write!(f, "counted scopes are not supported yet"),
            Self::TooManyRawStates { limit } => {
                write!(f, "more than {limit} raw states before minimisation")
            }
            Self::RawTableTooLarge { entries, limit } => {
                write!(f, "{entries} raw table entries exceed the limit of {limit}")
            }
            Self::TooMuchWork { limit } => {
                write!(f, "the construction needs more than {limit} steps")
            }
            Self::TooManyStates { states, limit } => {
                write!(f, "{states} states exceed the limit of {limit}")
            }
            Self::TableTooLarge { bytes, limit } => {
                write!(f, "a table of {bytes} bytes exceeds the limit of {limit}")
            }
        }
    }
}

/// Why a regex cannot run on the compiled control variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledControlError {
    /// The regex was compiled without
    /// [`RegexConfig::compiled_control`](crate::RegexConfig::compiled_control).
    NotRequested,
    /// The construction rejected the regex.
    Rejected(CompiledRejection),
}

impl fmt::Display for CompiledControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRequested => write!(
                f,
                "compiled control was not built for this regex (compile with \
                 RegexConfig::compiled_control)"
            ),
            Self::Rejected(r) => write!(f, "not admitted by compiled control: {r}"),
        }
    }
}

impl std::error::Error for CompiledControlError {}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

/// The table of an admitted regex.
pub(crate) struct CompiledPlan {
    /// Byte class of every byte.
    classes: [u8; 256],
    /// Byte classes: the columns of `next` that are used.
    stride: usize,
    /// A row of `next` has `1 << shift` entries, at least `stride`.
    shift: u32,
    /// `next[(state << shift) + class]` is the next state, shifted like
    /// an index already: a step is one addition and one load.  Rows
    /// [`MATCH`] and [`DEAD`] are always there, and loop.
    next: Box<[u32]>,
    /// Bit `state`: finishing in this state is a match.
    finals: Box<[u64]>,
    /// The states from 2 to `scan_end` are *scan states*: every byte but
    /// a few keeps the stream in them, so the stream looks for those
    /// bytes instead of stepping.
    scan_end: u16,
    /// For each scan state, the bytes that leave it.
    needles: Box<[Needles]>,
    /// State of a fresh stream.
    start: u16,
    /// Raw states explored (a statistic of the construction).
    raw_states: usize,
    /// Work of the exploration ([`CompiledLimits::max_work`]), likewise.
    work: u64,
}

impl CompiledPlan {
    /// States, `MATCH` and `DEAD` included.
    pub(crate) fn states(&self) -> usize {
        self.next.len() >> self.shift
    }

    /// States that are scanned for instead of stepped through.
    pub(crate) fn scan_states(&self) -> usize {
        self.needles.len()
    }

    /// Byte classes.
    pub(crate) fn byte_classes(&self) -> usize {
        self.stride
    }

    /// Raw states explored before minimisation.
    pub(crate) fn raw_states(&self) -> usize {
        self.raw_states
    }

    /// Bytes of the table: `next`.
    pub(crate) fn table_bytes(&self) -> usize {
        self.next.len() * size_of::<u32>()
    }

    /// Work the exploration did, in the unit of its limit.
    pub(crate) fn work(&self) -> u64 {
        self.work
    }

    /// Heap bytes of the plan: the boxed struct and its arrays.
    pub(crate) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self.table_bytes()
            + self.finals.len() * size_of::<u64>()
            + self.needles.len() * size_of::<Needles>()
    }

    /// Bytes of one stream.
    pub(crate) fn stream_bytes(&self) -> usize {
        size_of::<CompiledStream>()
    }

    #[inline]
    fn is_final(&self, state: u16) -> bool {
        self.finals[state as usize / 64] >> (state % 64) & 1 != 0
    }
}

impl fmt::Debug for CompiledPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPlan")
            .field("states", &self.states())
            .field("byte_classes", &self.stride)
            .field("scan_states", &self.scan_states())
            .field("start", &self.start)
            .field("raw_states", &self.raw_states)
            .field("work", &self.work)
            .field("heap_bytes", &self.heap_bytes())
            .finish()
    }
}

impl fmt::Display for CompiledPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "  states: {} (from {} raw, {} steps), {} scanned, byte classes: {}, start {}, \
             table {} bytes",
            self.states(),
            self.raw_states,
            self.work,
            self.scan_states(),
            self.stride,
            self.start,
            self.table_bytes()
        )?;
        // One byte of each class, to name the columns.
        let mut reps = vec![0u8; self.stride];
        for b in (0..=255u8).rev() {
            reps[self.classes[b as usize] as usize] = b;
        }
        writeln!(f, "  class representatives: {reps:02x?}")?;
        for s in 0..self.states() {
            let name = match s as u16 {
                MATCH => " match",
                DEAD => " dead",
                _ => "",
            };
            let flag = if self.is_final(s as u16) {
                " final"
            } else {
                ""
            };
            let row = s << self.shift;
            write!(
                f,
                "    {s}{name}{flag}: {:?}",
                self.next[row..row + self.stride]
                    .iter()
                    .map(|t| t >> self.shift)
                    .collect::<Vec<u32>>()
            )?;
            if let Some(needles) = s.checked_sub(2).and_then(|i| self.needles.get(i)) {
                write!(f, " scan for {needles}")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// The bytes that leave a scan state, by how they are looked for.
#[derive(Clone, Copy, Debug)]
enum Needles {
    /// One, two or three bytes (`memchr`): their number, then the bytes.
    Bytes([u8; 4]),
    /// A range of bytes (`memrange`).
    Range(u8, u8),
    /// Up to eight bytes (`memclass`).
    Class(MemclassTable, [u8; 8], u8),
}

impl Needles {
    /// For the set `leaves` of bytes, if it is one that can be looked
    /// for.
    fn new(leaves: &[bool; 256]) -> Option<Self> {
        let bytes: Vec<u8> = (0..=255u8).filter(|&b| leaves[b as usize]).collect();
        let (&lo, &hi) = (bytes.first()?, bytes.last()?);
        if bytes.len() <= 3 {
            let mut found = [bytes.len() as u8, 0, 0, 0];
            found[1..=bytes.len()].copy_from_slice(&bytes);
            Some(Self::Bytes(found))
        } else if usize::from(hi - lo) + 1 == bytes.len() && bytes.len() <= SCAN_RANGE {
            Some(Self::Range(lo, hi))
        } else if bytes.len() <= 8 {
            let mut list = [0u8; 8];
            list[..bytes.len()].copy_from_slice(&bytes);
            Some(Self::Class(
                MemclassTable::new(&bytes),
                list,
                bytes.len() as u8,
            ))
        } else {
            None
        }
    }

    /// The first of the bytes in `haystack`.
    #[inline]
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match *self {
            Self::Bytes([1, a, ..]) => memchr::memchr(a, haystack),
            Self::Bytes([2, a, b, _]) => memchr::memchr2(a, b, haystack),
            Self::Bytes([_, a, b, c]) => memchr::memchr3(a, b, c, haystack),
            Self::Range(lo, hi) => memrange(lo, hi, haystack),
            Self::Class(ref table, ..) => memclass(table, haystack),
        }
    }
}

/// The needles of the scan state `state` of `plan`. Cold, so that the
/// caller keeps the needles it used last behind a branch: the search then
/// starts without waiting for the table to say which state it is in.
#[cold]
#[inline(never)]
fn needles_of(plan: &CompiledPlan, state: usize) -> &Needles {
    &plan.needles[state - 2]
}

impl fmt::Display for Needles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(found) => write!(f, "{:02x?}", &found[1..=found[0] as usize]),
            Self::Range(lo, hi) => write!(f, "[{lo:02x}-{hi:02x}]"),
            Self::Class(_, list, n) => write!(f, "{:02x?}", &list[..*n as usize]),
        }
    }
}

fn set(bits: &mut [u64], n: u32) {
    bits[n as usize / 64] |= 1 << (n % 64);
}

/// Split the classes of `class_of` by `value`: two bytes stay together
/// when they were together and have the same value.  Classes are numbered
/// by their lowest byte.
fn refine(class_of: &mut [u16; 256], classes: &mut usize, value: impl Fn(u8) -> u32) {
    const NONE: u16 = u16::MAX;
    // The new classes cut from each old one, chained: `(value, next)`,
    // indexed by new class.  An old class is rarely cut in more than two.
    let mut head = [NONE; 256];
    let mut cut: [(u32, u16); 256] = [(0, NONE); 256];
    let mut n = 0u16;
    for b in 0..=255u8 {
        let (old, v) = (class_of[b as usize] as usize, value(b));
        let mut id = head[old];
        while id != NONE && cut[id as usize].0 != v {
            id = cut[id as usize].1;
        }
        if id == NONE {
            id = n;
            cut[n as usize] = (v, head[old]);
            head[old] = n;
            n += 1;
        }
        class_of[b as usize] = id;
    }
    *classes = n as usize;
}

/// Tables of [`says_after`]: at least one per assertion kind.
pub(crate) const ASSERT_KIND_SLOTS: usize = 16;

/// What an assertion kind says after each previous byte, as a number: two
/// bytes have the same one when the kind passes alike after them before
/// every next byte, before an unknown one, and at the end of the input.
/// It depends on the kind alone, so it is computed once per kind.
fn says_after(kind: AssertKind) -> &'static [u8; 256] {
    static SAYS: [OnceLock<[u8; 256]>; ASSERT_KIND_SLOTS] =
        [const { OnceLock::new() }; ASSERT_KIND_SLOTS];
    SAYS[kind as usize].get_or_init(|| {
        let pass = |end, p, n| u64::from(kind.eval(false, end, Some(p), n) == AssertEval::Pass);
        let mut distinct: Vec<[u64; 5]> = Vec::new();
        let mut says = [0u8; 256];
        for p in 0..=255u8 {
            let mut sig = [0u64; 5];
            for next in 0..=255u8 {
                sig[next as usize / 64] |= pass(false, p, Some(next)) << (next % 64);
            }
            sig[4] = pass(false, p, None) | pass(true, p, None) << 1;
            let id = distinct.iter().position(|d| *d == sig).unwrap_or_else(|| {
                distinct.push(sig);
                distinct.len() - 1
            });
            says[p as usize] = id as u8;
        }
        says
    })
}

/// The raw automaton: one row per raw state, before minimisation.
pub(crate) struct Raw {
    /// Byte class of every byte.
    pub(crate) classes: [u8; 256],
    /// Byte classes.
    pub(crate) stride: usize,
    /// `next[state * stride + class]`; rows 0 (`MATCH`) and 1 (`DEAD`)
    /// loop.
    pub(crate) next: Vec<u32>,
    /// Whether finishing in each state is a match.
    pub(crate) finals: Vec<bool>,
    /// Row of a fresh stream.
    pub(crate) start: u32,
    /// Sets interned by the exploration.
    pub(crate) explored: usize,
    /// Work done by the exploration ([`CompiledLimits::max_work`]).
    pub(crate) work: u64,
}

/// The fixed part of the exploration: the plan and its classes.
struct Explorer<'a> {
    byte_tables: &'a [ByteMap],
    plan: &'a GroupedNfaPlan,
    /// Words of a bitmap of nodes.
    a: usize,
    /// The assertion kinds of the plan: bit `i` of a pass mask is
    /// `kinds[i]`.
    kinds: Vec<AssertKind>,
    /// A previous byte of each previous-byte class; class 0 is the start
    /// of the input, or everything when the plan has no assertion.
    prev_reps: Vec<Option<u8>>,
    prev_class: [u16; 256],
    /// Byte class of every byte.
    class_of: [u16; 256],
    /// A byte of each byte class.
    reps: Vec<u8>,
    /// The consuming nodes that accept each class (`a` words per class).
    accept: Vec<u64>,
    /// The assertion kinds that pass before a byte of each class
    /// (`[prev * classes + class]`), before an unknown byte and at the end
    /// of the input (`[prev]`).
    before: Vec<u64>,
    unknown: Vec<u64>,
    at_end: Vec<u64>,
    /// Work done so far ([`CompiledLimits::max_work`]).
    work: Cell<u64>,
}

impl<'a> Explorer<'a> {
    fn new(
        states: &'a [State],
        classes: &'a [ByteClassBits],
        byte_tables: &'a [ByteMap],
        plan: &'a GroupedNfaPlan,
    ) -> Self {
        let nodes = &plan.nodes;
        let mut kinds: Vec<AssertKind> = Vec::new();
        for node in nodes.iter() {
            if let Op::Assert { kind, .. } = node.op
                && !kinds.contains(&kind)
            {
                kinds.push(kind);
            }
        }
        assert!(kinds.len() <= 64, "one mask bit per assertion kind");
        let pass = |k: AssertKind, start, end, p, n| {
            u32::from(k.eval(start, end, p, n) == AssertEval::Pass)
        };

        // Previous bytes that every assertion treats alike before every
        // next byte, before an unknown one, and at the end of the input.
        let mut prev_reps: Vec<Option<u8>> = vec![None];
        let mut prev_class = [0u16; 256];
        if !kinds.is_empty() {
            let mut n = 1;
            for &k in &kinds {
                let says = says_after(k);
                refine(&mut prev_class, &mut n, |p| u32::from(says[p as usize]));
            }
            prev_reps.resize(n + 1, None);
            for p in (0..=255u8).rev() {
                prev_class[p as usize] += 1;
                prev_reps[prev_class[p as usize] as usize] = Some(p);
            }
        }

        // Bytes that every consumer and every assertion treats alike, as
        // the next byte and as the previous one.
        let mut class_of = [0u16; 256];
        let mut n = 1;
        refine(&mut class_of, &mut n, |b| u32::from(prev_class[b as usize]));
        for node in nodes.iter() {
            match node.op {
                Op::Edge { .. } => refine(&mut class_of, &mut n, |b| {
                    u32::from(accepts(classes, &states[node.state], b))
                }),
                Op::Table(t) => refine(&mut class_of, &mut n, |b| byte_tables[t][b].0),
                _ => {}
            }
        }
        for &k in &kinds {
            for (i, &p) in prev_reps.iter().enumerate() {
                refine(&mut class_of, &mut n, |b| {
                    pass(k, i == 0, false, p, Some(b))
                });
            }
        }
        let mut reps = vec![0u8; n];
        for b in (0..=255u8).rev() {
            reps[class_of[b as usize] as usize] = b;
        }

        let a = nodes.len().div_ceil(64).max(1);
        let mut accept = vec![0u64; n * a];
        for (i, node) in nodes.iter().enumerate() {
            for (c, &b) in reps.iter().enumerate() {
                let fires = match node.op {
                    Op::Edge { .. } => accepts(classes, &states[node.state], b),
                    Op::Table(t) => byte_tables[t][b] != StateIdx::NONE,
                    _ => false,
                };
                if fires {
                    set(&mut accept[c * a..(c + 1) * a], i as u32);
                }
            }
        }
        let mut ex = Explorer {
            byte_tables,
            plan,
            a,
            kinds,
            prev_reps,
            prev_class,
            class_of,
            reps,
            accept,
            before: Vec::new(),
            unknown: Vec::new(),
            at_end: Vec::new(),
            work: Cell::new(0),
        };
        for p in 0..ex.prev_reps.len() {
            for c in 0..n {
                let mask = ex.pass_mask(p, false, Some(ex.reps[c]));
                ex.before.push(mask);
            }
            ex.unknown.push(ex.pass_mask(p, false, None));
            ex.at_end.push(ex.pass_mask(p, true, None));
        }
        ex
    }

    /// The assertion kinds that pass at a boundary after a byte of
    /// previous-byte class `prev`.
    fn pass_mask(&self, prev: usize, at_end: bool, next: Option<u8>) -> u64 {
        let mut mask = 0;
        for (i, k) in self.kinds.iter().enumerate() {
            if k.eval(prev == 0, at_end, self.prev_reps[prev], next) == AssertEval::Pass {
                mask |= 1 << i;
            }
        }
        mask
    }

    /// The zero-width closure of the raw set `raw` and the start node into
    /// `out`, where the assertions of `pass` pass.  Returns whether it
    /// reaches `Match`.
    fn close(&self, raw: &[u64], pass: u64, out: &mut [u64]) -> bool {
        let nodes = &self.plan.nodes;
        out.copy_from_slice(raw);
        set(out, self.plan.start);
        let mut work = out.len() as u64;
        // Zero-width edges go from a lower to a higher node: one pass.
        for w in 0..out.len() {
            let mut done = 0u64;
            loop {
                let word = out[w] & !done;
                if word == 0 {
                    break;
                }
                let bit = word.trailing_zeros();
                done |= 1 << bit;
                work += 1;
                match nodes[w * 64 + bit as usize].op {
                    Op::Split { out: o, out1 } => {
                        set(out, o.node);
                        set(out, out1.node);
                    }
                    Op::Assert { kind, out: o } => {
                        let i = self.kinds.iter().position(|k| *k == kind).expect("listed");
                        if pass >> i & 1 != 0 {
                            set(out, o.node);
                        }
                    }
                    Op::Match => {
                        self.work.set(self.work.get() + work);
                        return true;
                    }
                    Op::Edge { .. } | Op::Table(_) => {}
                    Op::CounterInstance { .. } | Op::CounterIncrement { .. } => {
                        unreachable!("plans with counters are rejected")
                    }
                }
            }
        }
        self.work.set(self.work.get() + work);
        false
    }

    /// The raw successors of the consumers of `closure` on class `c`.
    fn consume(&self, closure: &[u64], c: usize, next: &mut [u64]) {
        let nodes = &self.plan.nodes;
        let accept = &self.accept[c * self.a..(c + 1) * self.a];
        let b = self.reps[c];
        let mut work = closure.len() as u64;
        for (w, (&live, &acc)) in closure.iter().zip(accept).enumerate() {
            let mut word = live & acc;
            work += u64::from(word.count_ones());
            while word != 0 {
                let n = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                match nodes[n].op {
                    Op::Edge { out, out_exit } => {
                        set(next, out.node);
                        if out_exit != Succ::NONE {
                            set(next, out_exit.node);
                        }
                    }
                    Op::Table(t) => {
                        let target = self.byte_tables[t][b];
                        set(next, self.plan.node_of[target.idx()]);
                    }
                    _ => unreachable!("only consumers accept"),
                }
            }
        }
        self.work.set(self.work.get() + work);
    }
}

/// The raw states met so far: each is a set of nodes and a previous-byte
/// class, `a + 1` words in one arena.
struct Interner {
    /// Words of a key.
    key: usize,
    arena: Vec<u64>,
    /// Open addressing over the keys: index plus one, or 0.
    slots: Vec<u32>,
}

impl Interner {
    fn new(key: usize) -> Self {
        Interner {
            key,
            arena: Vec::new(),
            slots: vec![0; 64],
        }
    }

    fn len(&self) -> usize {
        self.arena.len() / self.key
    }

    fn get(&self, i: usize) -> &[u64] {
        &self.arena[i * self.key..(i + 1) * self.key]
    }

    fn hash(key: &[u64]) -> usize {
        let mut h = 0u64;
        for &w in key {
            h = (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        (h ^ h >> 32) as usize
    }

    /// The index of `key`, and whether it is new.
    fn intern(&mut self, key: &[u64]) -> (usize, bool) {
        if (self.len() + 1) * 2 > self.slots.len() {
            let mut slots = vec![0u32; self.slots.len() * 2];
            for i in 0..self.len() {
                let mut at = Self::hash(self.get(i)) & (slots.len() - 1);
                while slots[at] != 0 {
                    at = (at + 1) & (slots.len() - 1);
                }
                slots[at] = i as u32 + 1;
            }
            self.slots = slots;
        }
        let mask = self.slots.len() - 1;
        let mut at = Self::hash(key) & mask;
        loop {
            match self.slots[at] {
                0 => break,
                i if self.get(i as usize - 1) == key => return (i as usize - 1, false),
                _ => at = (at + 1) & mask,
            }
        }
        let i = self.len();
        self.arena.extend_from_slice(key);
        self.slots[at] = i as u32 + 1;
        (i, true)
    }
}

/// The rows of the raw table as exploration finds them.
struct RawRows {
    sets: Interner,
    /// Row of each interned set: `MATCH` for one that has matched whatever
    /// follows.
    row_of: Vec<u32>,
    /// Interned set of each row from 2 on.
    set_of: Vec<u32>,
    finals: Vec<bool>,
    /// Scratch of a closure.
    closure: Vec<u64>,
}

impl RawRows {
    /// The row of the raw state `key`, new or not.
    fn row(
        &mut self,
        ex: &Explorer,
        key: &[u64],
        limits: &CompiledLimits,
    ) -> Result<u32, CompiledRejection> {
        let (i, new) = self.sets.intern(key);
        if !new {
            return Ok(self.row_of[i]);
        }
        if self.sets.len() > limits.max_raw_states {
            return Err(CompiledRejection::TooManyRawStates {
                limit: limits.max_raw_states,
            });
        }
        let (set, p) = (&key[..ex.a], key[ex.a] as usize);
        let row = if ex.close(set, ex.unknown[p], &mut self.closure) {
            u32::from(MATCH)
        } else {
            let row = self.finals.len();
            let entries = (row + 1) * ex.reps.len();
            if entries > limits.max_raw_entries {
                return Err(CompiledRejection::RawTableTooLarge {
                    entries,
                    limit: limits.max_raw_entries,
                });
            }
            let is_final = ex.close(set, ex.at_end[p], &mut self.closure);
            self.finals.push(is_final);
            self.set_of.push(i as u32);
            row as u32
        };
        self.row_of.push(row);
        Ok(row)
    }
}

/// Explore the raw states of `plan` (steps 1 to 3 of the module
/// documentation).
pub(crate) fn explore(
    states: &[State],
    classes: &[ByteClassBits],
    byte_tables: &[ByteMap],
    plan: &GroupedNfaPlan,
    limits: &CompiledLimits,
) -> Result<Raw, CompiledRejection> {
    let counted = plan.nodes.iter().any(|n| {
        n.scope != Scope::Outside
            || matches!(
                n.op,
                Op::CounterInstance { .. } | Op::CounterIncrement { .. }
            )
    });
    if counted {
        return Err(CompiledRejection::Counters);
    }
    let ex = Explorer::new(states, classes, byte_tables, plan);
    let (a, k) = (ex.a, ex.reps.len());
    let mut rows = RawRows {
        sets: Interner::new(a + 1),
        row_of: Vec::new(),
        set_of: Vec::new(),
        finals: vec![true, false],
        closure: vec![0; a],
    };
    let mut next: Vec<u32> = Vec::new();
    next.extend(std::iter::repeat_n(u32::from(MATCH), k));
    next.extend(std::iter::repeat_n(u32::from(DEAD), k));

    let mut key = vec![0u64; a + 1];
    let start = rows.row(&ex, &key, limits)?;
    let mut raw = vec![0u64; a + 1];
    // Closures of the state being explored, by pass mask (the classes of
    // one state share a few): the masks, whether each closure matches, and
    // the closures, `a` words each.
    let mut masks: Vec<u64> = Vec::new();
    let mut matches: Vec<bool> = Vec::new();
    let mut closures: Vec<u64> = Vec::new();
    let mut done = 0;
    while done < rows.set_of.len() {
        raw.copy_from_slice(rows.sets.get(rows.set_of[done] as usize));
        done += 1;
        let p = raw[a] as usize;
        masks.clear();
        matches.clear();
        for c in 0..k {
            let mask = ex.before[p * k + c];
            let m = match masks.iter().position(|m| *m == mask) {
                Some(m) => m,
                None => {
                    let m = masks.len();
                    closures.resize(closures.len().max((m + 1) * a), 0);
                    masks.push(mask);
                    matches.push(ex.close(&raw[..a], mask, &mut closures[m * a..(m + 1) * a]));
                    m
                }
            };
            let target = if matches[m] {
                u32::from(MATCH)
            } else {
                key.fill(0);
                ex.consume(&closures[m * a..(m + 1) * a], c, &mut key[..a]);
                key[a] = u64::from(ex.prev_class[ex.reps[c] as usize]);
                rows.row(&ex, &key, limits)?
            };
            next.push(target);
        }
        if ex.work.get() > limits.max_work {
            return Err(CompiledRejection::TooMuchWork {
                limit: limits.max_work,
            });
        }
    }
    let mut class_of = [0u8; 256];
    for (narrow, &wide) in class_of.iter_mut().zip(&ex.class_of) {
        *narrow = u8::try_from(wide).expect("at most 256 byte classes");
    }
    Ok(Raw {
        classes: class_of,
        stride: k,
        next,
        finals: rows.finals,
        start,
        explored: rows.row_of.len(),
        work: ex.work.get(),
    })
}

// ---------------------------------------------------------------------------
// Minimisation
// ---------------------------------------------------------------------------

/// The coarsest partition of the states of a complete deterministic
/// automaton (`next[state * stride + class]`) that separates final from
/// other states and is stable under every class: Hopcroft's algorithm.
/// Returns the block of every state and the number of blocks.
pub(crate) fn minimise(next: &[u32], stride: usize, finals: &[bool]) -> (Vec<u32>, usize) {
    let n = finals.len();
    debug_assert_eq!(next.len(), n * stride);
    // Predecessors of each state on each class, `[state * stride + class]`.
    let mut pred_off = vec![0u32; n * stride + 1];
    for (i, &t) in next.iter().enumerate() {
        pred_off[t as usize * stride + i % stride + 1] += 1;
    }
    for i in 0..n * stride {
        pred_off[i + 1] += pred_off[i];
    }
    let mut preds = vec![0u32; n * stride];
    let mut fill = pred_off.clone();
    for (i, &t) in next.iter().enumerate() {
        let at = &mut fill[t as usize * stride + i % stride];
        preds[*at as usize] = (i / stride) as u32;
        *at += 1;
    }
    drop(fill);

    // The partition: the states of block `b` are `elems[first[b]..end[b]]`,
    // those marked in the current round first.
    let mut elems: Vec<u32> = (0..n as u32).filter(|&s| finals[s as usize]).collect();
    let n_final = elems.len();
    elems.extend((0..n as u32).filter(|&s| !finals[s as usize]));
    let mut loc = vec![0u32; n];
    for (i, &s) in elems.iter().enumerate() {
        loc[s as usize] = i as u32;
    }
    let mut block: Vec<u32> = finals.iter().map(|&f| u32::from(!f)).collect();
    let (mut first, mut end) = (vec![0u32, n_final as u32], vec![n_final as u32, n as u32]);
    if n_final == 0 || n_final == n {
        // One block: nothing tells any two states apart.
        return (vec![0; n], usize::from(n > 0));
    }
    let mut marked = vec![0u32; 2];
    let mut waiting: Vec<u32> = vec![0, 1];
    let mut incoming: Vec<u32> = Vec::new();
    let mut touched: Vec<u32> = Vec::new();

    while let Some(splitter) = waiting.pop() {
        // If the splitter is split while it is used, the part taken from
        // it waits, and the remaining classes are done with what is left.
        for c in 0..stride {
            incoming.clear();
            for &s in &elems[first[splitter as usize] as usize..end[splitter as usize] as usize] {
                let at = s as usize * stride + c;
                incoming
                    .extend_from_slice(&preds[pred_off[at] as usize..pred_off[at + 1] as usize]);
            }
            // A state has one successor on `c`: no state comes twice.
            for &s in &incoming {
                let b = block[s as usize] as usize;
                let (i, m) = (loc[s as usize], first[b] + marked[b]);
                let other = elems[m as usize];
                elems.swap(i as usize, m as usize);
                loc[s as usize] = m;
                loc[other as usize] = i;
                if marked[b] == 0 {
                    touched.push(b as u32);
                }
                marked[b] += 1;
            }
            for b in touched.drain(..) {
                let b = b as usize;
                let m = std::mem::take(&mut marked[b]);
                let mid = first[b] + m;
                if mid == end[b] {
                    continue;
                }
                // The smaller part becomes a new block, which waits.  If
                // `b` waits, both parts do; if not, the smaller is enough.
                let new = first.len() as u32;
                let range = if m <= end[b] - mid {
                    let r = first[b]..mid;
                    first.push(first[b]);
                    end.push(mid);
                    first[b] = mid;
                    r
                } else {
                    let r = mid..end[b];
                    first.push(mid);
                    end.push(end[b]);
                    end[b] = mid;
                    r
                };
                for i in range {
                    block[elems[i as usize] as usize] = new;
                }
                marked.push(0);
                waiting.push(new);
            }
        }
    }
    (block, first.len())
}

/// Build the table of `plan`, or say why not.
pub(crate) fn build(
    states: &[State],
    classes: &[ByteClassBits],
    byte_tables: &[ByteMap],
    plan: Result<&GroupedNfaPlan, Rejection>,
    limits: &CompiledLimits,
) -> Result<Box<CompiledPlan>, CompiledRejection> {
    let plan = plan.map_err(CompiledRejection::Grouped)?;
    let raw = explore(states, classes, byte_tables, plan, limits)?;
    let (block, blocks) = minimise(&raw.next, raw.stride, &raw.finals);
    table(&raw, &block, blocks, limits).map(Box::new)
}

/// The final table of the raw automaton under the partition `block`.
fn table(
    raw: &Raw,
    block: &[u32],
    blocks: usize,
    limits: &CompiledLimits,
) -> Result<CompiledPlan, CompiledRejection> {
    let k = raw.stride;
    assert!(
        limits.max_states <= usize::from(u16::MAX),
        "state ids are u16, and the largest is kept for the walk below"
    );
    if blocks > limits.max_states {
        return Err(CompiledRejection::TooManyStates {
            states: blocks,
            limit: limits.max_states,
        });
    }
    // A row has a power of two of entries, so that an entry is found by
    // a shift; those past the byte classes are never read.
    let shift = k.next_power_of_two().trailing_zeros();
    let bytes = (blocks << shift) * size_of::<u32>();
    if bytes > limits.max_table_bytes {
        return Err(CompiledRejection::TableTooLarge {
            bytes,
            limit: limits.max_table_bytes,
        });
    }
    // A first numbering: `MATCH` and `DEAD` for the blocks of the raw rows
    // of these names (a final and a non-final one, so two blocks), then
    // the others in the order a breadth-first walk from the start meets
    // them.
    const UNSEEN: u16 = u16::MAX;
    let mut walk_of = vec![UNSEEN; blocks];
    walk_of[block[MATCH as usize] as usize] = MATCH;
    walk_of[block[DEAD as usize] as usize] = DEAD;
    // A raw row of each number.
    let mut row_of: Vec<u32> = vec![u32::from(MATCH), u32::from(DEAD)];
    let visit = |row: u32, walk_of: &mut Vec<u16>, row_of: &mut Vec<u32>| -> u16 {
        let b = block[row as usize] as usize;
        if walk_of[b] == UNSEEN {
            walk_of[b] = row_of.len() as u16;
            row_of.push(row);
        }
        walk_of[b]
    };
    let start = visit(raw.start, &mut walk_of, &mut row_of);
    let mut walked: Vec<u16> = Vec::with_capacity(blocks * k);
    let mut at = 0;
    while at < row_of.len() {
        let row = row_of[at] as usize;
        for c in 0..k {
            let target = visit(raw.next[row * k + c], &mut walk_of, &mut row_of);
            walked.push(target);
        }
        at += 1;
    }
    // Every raw state is reached from the start, so every block was met.
    debug_assert_eq!(row_of.len(), blocks);

    // Scan states: those that all bytes but a few keep.  They get the
    // ids after `DEAD`, so that one comparison tells a state that needs
    // more than a table step.
    let mut needles_of: Vec<Option<Needles>> = vec![None; blocks];
    for (state, needles) in needles_of.iter_mut().enumerate().skip(2) {
        let mut leaves = [false; 256];
        for b in 0..=255u8 {
            leaves[b as usize] =
                walked[state * k + raw.classes[b as usize] as usize] as usize != state;
        }
        // A state that every byte keeps is `MATCH` or `DEAD`.
        debug_assert!(leaves.contains(&true));
        *needles = Needles::new(&leaves);
    }
    let mut id_of = vec![0u16; blocks];
    let mut order: Vec<usize> = vec![MATCH as usize, DEAD as usize];
    order.extend((2..blocks).filter(|&s| needles_of[s].is_some()));
    let scan_end = order.len() as u16;
    order.extend((2..blocks).filter(|&s| needles_of[s].is_none()));
    for (id, &state) in order.iter().enumerate() {
        id_of[state] = id as u16;
    }
    let mut next = vec![u32::from(DEAD) << shift; blocks << shift];
    let mut finals = vec![0u64; blocks.div_ceil(64)];
    for (id, &state) in order.iter().enumerate() {
        for c in 0..k {
            next[(id << shift) + c] = u32::from(id_of[walked[state * k + c] as usize]) << shift;
        }
        if raw.finals[row_of[state] as usize] {
            set(&mut finals, id as u32);
        }
    }
    let needles: Vec<Needles> = order[2..scan_end as usize]
        .iter()
        .map(|&s| needles_of[s].expect("a scan state"))
        .collect();
    Ok(CompiledPlan {
        classes: raw.classes,
        stride: k,
        shift,
        next: next.into_boxed_slice(),
        finals: finals.into_boxed_slice(),
        scan_end,
        needles: needles.into_boxed_slice(),
        start: id_of[start as usize],
        raw_states: raw.explored,
        work: raw.work,
    })
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

impl Regex {
    /// The compiled control construction, when it ran: its plan or its
    /// rejection.
    pub(crate) fn compiled_plan_or_rejection(
        &self,
    ) -> Option<Result<&CompiledPlan, CompiledRejection>> {
        self.grouped_nfa
            .as_deref()
            .and_then(super::GroupedNfa::compiled)
    }

    /// The compiled control plan of this regex, or why there is none.
    pub(crate) fn compiled_plan(&self) -> Result<&CompiledPlan, CompiledControlError> {
        match self.compiled_plan_or_rejection() {
            None => Err(CompiledControlError::NotRequested),
            Some(Err(r)) => Err(CompiledControlError::Rejected(r)),
            Some(Ok(plan)) => Ok(plan),
        }
    }

    /// Experimental: feed `input` whole to a fresh compiled control stream
    /// and finish it; `None` if this regex cannot run on it.  For the
    /// differential harnesses.
    #[doc(hidden)]
    pub fn compiled_is_match(&self, input: &[u8]) -> Option<bool> {
        let mut stream = CompiledStream::new(self).ok()?;
        stream.chunk(self, input);
        Some(stream.finish(self))
    }

    /// Whether this regex can run on the compiled control variant, and why
    /// not.
    #[doc(hidden)]
    pub fn compiled_control_admission(&self) -> Result<(), CompiledControlError> {
        self.compiled_plan().map(|_| ())
    }
}

/// One stream on the compiled control variant: a state id, and nothing
/// that grows or needs a worker's scratch.
///
/// Lifecycle: [`new`](Self::new), any number of [`chunk`](Self::chunk)
/// calls, [`finish`](Self::finish); [`reset`](Self::reset) starts over.
/// Feeding or finishing a finished stream panics, as does passing a
/// different regex.
#[derive(Clone, Debug)]
pub struct CompiledStream {
    regex_id: u64,
    state: u16,
    finished: bool,
}

impl CompiledStream {
    /// A fresh stream for `regex`, which must have been compiled with
    /// [`RegexConfig::compiled_control`](crate::RegexConfig::compiled_control)
    /// and admitted.
    pub fn new(regex: &Regex) -> Result<Self, CompiledControlError> {
        let plan = regex.compiled_plan()?;
        Ok(Self {
            regex_id: regex.id,
            state: plan.start,
            finished: false,
        })
    }

    /// Return to the state of a fresh stream.
    pub fn reset(&mut self, regex: &Regex) {
        self.state = self.plan(regex).start;
        self.finished = false;
    }

    /// Feed the next bytes of the input.
    pub fn chunk(&mut self, regex: &Regex, input: &[u8]) {
        let plan = self.plan(regex);
        assert!(!self.finished, "chunk on a finished stream: reset it first");
        let (next, classes, shift) = (&*plan.next, &plan.classes, plan.shift);
        // States as the table holds them: shifted to their row's index.
        let dead_end = (u32::from(DEAD) + 1) << shift;
        let scan_end = u32::from(plan.scan_end) << shift;
        let mut at = u32::from(self.state) << shift;
        let n = input.len();
        let mut i = 0;
        // Scans in a row that found their byte near.
        let mut near = 0;
        // The scan state searched last, and its needles.
        let mut scanned = u32::MAX;
        let mut needles = &Needles::Bytes([1, 0, 0, 0]);
        while i < n {
            if at < scan_end {
                if at < dead_end {
                    break;
                }
                if n - i >= SCAN_MIN && near < SCAN_NEAR {
                    // A scan state: nothing changes before one of its
                    // bytes.
                    if at != scanned {
                        scanned = at;
                        needles = needles_of(plan, (at >> shift) as usize);
                    }
                    let rest = &input[i..];
                    let found = needles.find(rest).unwrap_or(rest.len());
                    near = if found < SCAN_CLOSE { near + 1 } else { 0 };
                    i += found;
                } else {
                    // Too little left to scan, or the bytes awaited are
                    // frequent here: table steps without regard for scan
                    // states, for a while.
                    near = 0;
                    let end = n.min(i + SCAN_PAUSE);
                    while i < end {
                        at = next[at as usize + classes[input[i] as usize] as usize];
                        i += 1;
                        if at < dead_end {
                            break;
                        }
                    }
                    continue;
                }
            }
            // Table steps, until a state needs more.
            while i < n {
                at = next[at as usize + classes[input[i] as usize] as usize];
                i += 1;
                if at < scan_end {
                    break;
                }
            }
        }
        self.state = (at >> shift) as u16;
    }

    /// Signal end of input and return the final result.
    pub fn finish(&mut self, regex: &Regex) -> bool {
        let plan = self.plan(regex);
        assert!(
            !self.finished,
            "finish on a finished stream: reset it first"
        );
        self.finished = true;
        if plan.is_final(self.state) {
            self.state = MATCH;
        }
        self.state == MATCH
    }

    /// Whether the input so far matches whatever follows.  This can be
    /// known a step before the other engines find the match: after `a` for
    /// `a(?:$|(?s:.))`, where they report it at the next byte or at the
    /// end.
    pub fn ismatch(&self) -> bool {
        self.state == MATCH
    }

    /// Bytes owned by this stream.
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>()
    }

    /// The plan, checking that `regex` is the one this stream was made for.
    fn plan<'r>(&self, regex: &'r Regex) -> &'r CompiledPlan {
        assert_eq!(
            regex.id, self.regex_id,
            "compiled control stream used with a different regex"
        );
        regex
            .compiled_plan()
            .expect("the regex of a stream has a plan")
    }
}

impl fmt::Display for CompiledStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "compiled control state={}", self.state)?;
        match self.state {
            MATCH => write!(f, " (match)")?,
            DEAD => write!(f, " (dead)")?,
            _ => {}
        }
        if self.finished {
            write!(f, " finished")?;
        }
        Ok(())
    }
}

/// A compiled control stream with the regex it runs with: what
/// [`AnyMatcher`](crate::AnyMatcher) holds for this variant.  Made by
/// [`MatcherMemory::matcher_compiled`](crate::MatcherMemory::matcher_compiled).
pub struct CompiledMatcher<'a> {
    pub(crate) regex: &'a Regex,
    pub(crate) stream: CompiledStream,
}

impl CompiledMatcher<'_> {
    /// Feed the next bytes of the input.
    #[inline]
    pub fn chunk(&mut self, input: &[u8]) {
        self.stream.chunk(self.regex, input);
    }

    /// Signal end of input and return the final result.
    pub fn finish(mut self) -> bool {
        self.stream.finish(self.regex)
    }

    /// Whether the input so far matches whatever follows
    /// ([`CompiledStream::ismatch`]).
    pub fn ismatch(&self) -> bool {
        self.stream.ismatch()
    }
}

impl fmt::Display for CompiledMatcher<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.stream)
    }
}

impl fmt::Debug for CompiledMatcher<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CompiledMatcher({})", self.stream)
    }
}

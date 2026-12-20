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
//! Milestones C1 to C5.  For a plan without counted scopes the table is
//! the deterministic automaton of the pattern with the fewest states (its
//! columns, the byte classes, are those of the plan and are not merged),
//! and a stream is one state id.  For a plan with counted scopes the
//! stream also holds *registers*, the rows of the nodes inside the scopes,
//! of a size fixed by the pattern (a row of counts, or one count where
//! that is enough); the table then says which increments and which moves
//! between registers a step makes (`compiled/counted.rs`).
//! The variant is only ever forced ([`CompiledStream`],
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
//!    a limit is passed.  A set loses the nodes that another of its nodes
//!    makes redundant ([`Sim`]): fewer sets are explored, and the table is
//!    the same.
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
//! that starts with a literal cost what a prefilter does.  A scan may be
//! shared by a few states that every byte but a few keeps the stream
//! among ([`scans_of`]): the start states of `\bfoo`.  Where such a byte
//! turns out not to leave them (an `f` after a word byte), the scan goes
//! on for the pairs of bytes that do ([`Pairs`]).  A plan with one scan
//! state, not shared, runs a loop with that state's search built in
//! ([`OnlyScan`]), as Tier 1 builds in its prefilter's.
//!
//! With counted scopes the states are the sets of active raw rows all the
//! same, but the rows of the nodes inside a scope are not part of the
//! state: the `counted` module explores what each step does to them, for
//! every combination of what its increments can report.

mod counted;

use std::cell::Cell;
use std::fmt;
use std::sync::OnceLock;

use super::analysis::Rejection;
use super::exact::accepts;
use super::{GroupedNfaPlan, Op, Scope, Succ};
use crate::memclass::{MemclassTable, memclass, memclass_inv};
use crate::memclass_pair::{MemclassPairTable, memclass_pair};
use crate::memrange::{memrange, memrange_inv, memrange_pair};
use crate::{
    AssertEval, AssertKind, ByteClassBits, ByteMap, Regex, State, StateIdx, refine, refine_by_sets,
};

/// A scan needs at least this many bytes ahead.
const SCAN_MIN: usize = 16;
/// A scan that finds its byte nearer than this has not paid for itself:
/// about the table steps that one search costs.
const SCAN_CLOSE: usize = 4;
/// The same for a scan in another state than the last: it costs about as
/// much again (other needles, often another search), so that two states
/// that alternate do not keep each other scanning for a few bytes each.
const SCAN_CLOSE_OTHER: usize = 8;
/// After this many scans in a row that have not paid for themselves,
/// [`SCAN_PAUSE`] bytes are stepped through without scanning: where the
/// bytes a scan state waits for are frequent, the table is faster than
/// looking for them.  After a pause two such scans start the next
/// one, until a scan pays.
const SCAN_NEAR: u32 = 8;
/// Work of the relation of [`Sim`] between two looks at its budget.
const SIM_STEP: u64 = 4096;
/// The widest range of bytes worth looking for: a state that a wider one
/// leaves is seldom kept for long.
const SCAN_RANGE: usize = 64;
const SCAN_PAUSE: usize = 128;
/// A pause that follows a pause without a scan that paid in between is
/// twice as long, up to this: where the bytes stay frequent, the scans
/// that find it out again become rare.
const SCAN_PAUSE_MOST: usize = 4096;
/// The most states that share one scan ([`scans_of`]).
const SCAN_GROUP: usize = 4;
#[cfg(test)]
thread_local! {
    /// Pair scans run on this thread ([`CompiledPlan::pair_scan`]).  Tests
    /// tell that a run made some by the difference across it: other tests
    /// run on other threads, and a test may run several streams.
    pub(crate) static PAIR_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// Bytes a set of a pair scan may gain when it is searched for as the
/// range around it ([`PairSearch::Ranges`]): the extra pairs only stop the
/// search more often.
const PAIR_RANGE_SLACK: usize = 2;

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
    /// the transient memory of the construction, at its peak about 12
    /// bytes an entry for minimisation (the table, its inverse and the
    /// offsets of the inverse) beside the explored sets (and, while they
    /// are explored, the closures of those not explored yet).
    pub(crate) max_raw_entries: usize,
    /// Work of the exploration, which bounds its time: nodes visited by
    /// the closures, consumers fired, and bitmap words scanned.  It also
    /// bounds the closures the exploration of a plan with counters keeps
    /// for the state it explores (one for each pass mask and combination
    /// of increment reports): each word kept was counted when the closure
    /// was computed.
    pub(crate) max_work: u64,
    /// Work of computing which nodes make which redundant in a raw set
    /// ([`Sim`]). Above it the relation is given up and the sets are
    /// explored as they are; within it, it counts in `max_work` too. 0
    /// for never pruning them.
    pub(crate) max_sim_work: u64,
    /// States of the final table; ids are `u16` (a table entry is an id
    /// shifted to its row's index, in a `u32`).
    pub(crate) max_states: usize,
    /// Bytes of the final table, the actions of its register states
    /// included.
    pub(crate) max_table_bytes: usize,
    /// Combinations of what the increments of one step can report: each
    /// has a next state and assignments of its own.
    pub(crate) max_outcomes: usize,
    /// Words of the registers of a stream, at most
    /// [`counted::MAX_REGISTER_WORDS`].
    pub(crate) max_register_words: usize,
    /// Whether a register is one count where that is exact (tests compare
    /// the registers that are rows with the grouped stream's).
    pub(crate) integers: bool,
    /// Whether equivalent states are merged (tests compare the unmerged
    /// states of a plan with counters with the grouped stream).
    pub(crate) merge: bool,
    /// Whether a plan without counters goes through the construction for
    /// plans with them (tests: the table must be the same).
    pub(crate) general: bool,
}

impl CompiledLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_raw_states: 16_384,
        max_raw_entries: 1 << 21,
        max_work: 1 << 25,
        max_sim_work: 1 << 24,
        max_states: 65_535,
        max_table_bytes: 4 << 20,
        max_outcomes: 81,
        max_register_words: counted::MAX_REGISTER_WORDS,
        integers: true,
        merge: true,
        general: false,
    };
}

/// Why a regex has no compiled control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompiledRejection {
    /// The grouped analysis, which the construction starts from, rejected
    /// the graph.
    Grouped(Rejection),
    /// A step has more combinations of increment reports than the limit.
    TooManyOutcomes { limit: usize },
    /// The registers of a stream would exceed the limit.
    TooManyRegisters { words: usize, limit: usize },
    /// An increment takes counts that the same step produces: outside
    /// what the construction handles.
    DependentIncrement,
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
            Self::TooManyOutcomes { limit } => write!(
                f,
                "a step has more than {limit} combinations of increment results"
            ),
            Self::TooManyRegisters { words, limit } => {
                write!(f, "{words} register words exceed the limit of {limit}")
            }
            Self::DependentIncrement => {
                write!(f, "an increment depends on another one of the same step")
            }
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
    /// an index already: a step is one load, at the state in the column
    /// of the byte's class ([`CompiledStream::chunk_in`]).  Rows
    /// [`MATCH`] and [`DEAD`] are always there, and loop.
    next: Box<[u32]>,
    /// Bit `state`: finishing in this state is a match.
    finals: Box<[u64]>,
    /// The states from 2 to `scan_end` are *scan states*: every byte but
    /// a few keeps the stream in them, so the stream looks for those
    /// bytes instead of stepping.
    scan_end: u16,
    /// The scan states from `lone_end` on share their scan with other
    /// states ([`scans_of`]): every byte but a few keeps the stream among
    /// them, and the last byte passed says in which.
    lone_end: u16,
    /// The states from `scan_end` to `reg_end` are *register states*:
    /// some transition of theirs reads or writes the registers, and their
    /// steps are in `counted`, not in `next`.
    reg_end: u16,
    /// For each scan state, the bytes it looks for: all those that leave
    /// it, or that leave the states it shares its scan with.
    needles: Box<[Needles]>,
    /// For each scan state from `lone_end` on, the pairs of bytes on
    /// which the stream may leave the states that share the scan.
    pairs: Box<[Pairs]>,
    /// State of a fresh stream.
    start: u16,
    /// Raw states explored (a statistic of the construction).
    raw_states: usize,
    /// Work of the exploration ([`CompiledLimits::max_work`]), likewise.
    work: u64,
    /// The register states' side, for a plan whose control depends on
    /// counts.
    counted: Option<Box<counted::Counted>>,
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

    /// Of the scan states, those that share their scan with other states.
    pub(crate) fn shared_scan_states(&self) -> usize {
        usize::from(self.scan_end - self.lone_end)
    }

    /// The needles of the plan's one scan state, when it has no other
    /// and its scan is not shared.  It may have register states.
    #[inline(always)]
    fn only_scan(&self) -> Option<&Needles> {
        // `first` and not `[0]`: no panic to prepare for in the caller,
        // which is the entry of every chunk.
        if self.lone_end == 3 && self.scan_end == 3 {
            self.needles.first()
        } else {
            None
        }
    }

    /// The search of [`only_scan`](Self::only_scan), by name (tests).
    #[cfg(test)]
    pub(crate) fn only_scan_search(&self) -> Option<&'static str> {
        self.only_scan().map(|needles| match needles {
            Needles::Bytes([1, ..]) => "memchr",
            Needles::Bytes([2, ..]) => "memchr2",
            Needles::Bytes(_) => "memchr3",
            Needles::Range(..) => "memrange",
            Needles::Class(..) => "memclass",
            Needles::NotRange(..) | Needles::NotClass(..) => "not a scan state's",
        })
    }

    /// The bytes [`only_scan`](Self::only_scan) looks for (tests).
    #[cfg(test)]
    pub(crate) fn only_scan_bytes(&self) -> Vec<u8> {
        self.only_scan().map_or_else(Vec::new, |needles| {
            (0..=255).filter(|&b| needles.has(b)).collect()
        })
    }

    /// Of the shared scans, those whose pairs are looked for as two
    /// ranges, and those looked for with a class table ([`PairSearch`]).
    pub(crate) fn pair_searches(&self) -> (usize, usize) {
        let ranges = self
            .pairs
            .iter()
            .filter(|p| matches!(p.search, PairSearch::Ranges(..)))
            .count();
        (ranges, self.pairs.len() - ranges)
    }

    /// Byte classes.
    pub(crate) fn byte_classes(&self) -> usize {
        self.stride
    }

    /// Raw states explored before minimisation.
    pub(crate) fn raw_states(&self) -> usize {
        self.raw_states
    }

    /// States whose steps read or write registers.
    pub(crate) fn register_states(&self) -> usize {
        usize::from(self.reg_end - self.scan_end)
    }

    /// Words of the registers of a stream.
    pub(crate) fn register_words(&self) -> usize {
        self.counted.as_ref().map_or(0, |c| c.register_words())
    }

    /// Register states in which the stream looks ahead for the bytes
    /// that do more than count a register up.
    pub(crate) fn run_states(&self) -> usize {
        self.counted.as_ref().map_or(0, |c| c.runs())
    }

    /// The registers that hold one count instead of a row of counts.
    pub(crate) fn count_registers(&self) -> usize {
        self.counted.as_ref().map_or(0, |c| c.counts())
    }

    /// Transitions and probes that read or write registers.
    pub(crate) fn actions(&self) -> usize {
        self.counted.as_ref().map_or(0, |c| c.actions())
    }

    /// Bytes of the table: `next`, and the register states' side.
    pub(crate) fn table_bytes(&self) -> usize {
        self.next.len() * size_of::<u32>() + self.counted.as_ref().map_or(0, |c| c.heap_bytes())
    }

    /// What the states stand for, when they were not merged.
    #[cfg(test)]
    pub(crate) fn layout(&self) -> Option<&counted::Layout> {
        self.counted.as_ref().and_then(|c| c.layout.as_ref())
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
            + self.pairs.len() * size_of::<Pairs>()
    }

    /// Bytes of one stream: the struct and its registers.
    pub(crate) fn stream_bytes(&self) -> usize {
        size_of::<CompiledStream>() + self.register_words() * size_of::<u64>()
    }

    /// Panics unless every scan is what the stream takes it for: from a
    /// scan state, every byte that is not looked for leads to the same
    /// state from every state reached without one (that state itself,
    /// for a scan that is not shared); and a shared scan's pairs have
    /// every pair on which the stream may leave those states.
    #[cfg(test)]
    pub(crate) fn check_scans(&self) {
        assert!(2 <= self.lone_end && self.lone_end <= self.scan_end);
        assert!(self.scan_end <= self.reg_end);
        assert_eq!(self.pairs.len(), usize::from(self.scan_end - self.lone_end));
        let to = |state: usize, b: u8| {
            (self.next[(state << self.shift) + self.classes[b as usize] as usize] >> self.shift)
                as usize
        };
        for (i, needles) in self.needles.iter().enumerate() {
            let state = i + 2;
            let shared = state >= usize::from(self.lone_end);
            let passed: Vec<u8> = (0..=255u8).filter(|&b| !needles.has(b)).collect();
            assert!(passed.len() < 256, "state {state} looks for no byte");
            let mut reached = vec![state];
            let mut at = 0;
            while at < reached.len() {
                for &b in &passed {
                    let t = to(reached[at], b);
                    assert_eq!(
                        t,
                        to(state, b),
                        "state {state}: byte {b:#04x} from state {}",
                        reached[at]
                    );
                    assert!(
                        (2..usize::from(self.scan_end)).contains(&t)
                            || t >= usize::from(self.reg_end),
                        "state {state}: byte {b:#04x} leads to state {t}"
                    );
                    if !reached.contains(&t) {
                        reached.push(t);
                    }
                }
                at += 1;
            }
            assert_eq!(shared, reached.len() > 1, "state {state}: {reached:?}");
            assert!(reached.len() <= SCAN_GROUP, "state {state}: {reached:?}");
            let Some(pairs) = state
                .checked_sub(usize::from(self.lone_end))
                .map(|i| &self.pairs[i])
            else {
                continue;
            };
            for b in 0..=255u8 {
                assert_eq!(pairs.has(b), needles.has(b), "state {state}: {b:#04x}");
                if !needles.has(b) {
                    continue;
                }
                for a in 0..=255u8 {
                    // After a byte looked for, the state is not known:
                    // the pair must be found.  After another, the state
                    // is the one that byte leads to from any of them.
                    let kept = !needles.has(a) && reached.contains(&to(to(state, a), b));
                    assert!(
                        kept || pairs.search.contains(a, b),
                        "state {state}: pair {a:#04x} {b:#04x} not looked for"
                    );
                }
            }
        }
    }

    /// Whether the stream, in one of the states that share the scan of
    /// `at` (shifted), may leave them on `b` after `before`: whether the
    /// scan's pairs ([`Pairs`]) have the pair.
    #[inline(always)]
    fn pair_leaves(&self, at: u32, before: u8, b: u8) -> bool {
        self.pairs[(at >> self.shift) as usize - usize::from(self.lone_end)]
            .search
            .contains(before, b)
    }

    /// The rest of the shared scan of `at` (shifted), whose search
    /// stopped at `rest[found]`, a byte that does not leave the states
    /// after `rest[found - 1]`: the pairs that may are looked for from
    /// that byte on ([`Pairs`]).  The state and the offset the stream
    /// goes on from.  Out of line: it runs only after a stop that did not
    /// pay, and the loop does not carry it.
    #[inline(never)]
    fn pair_scan(&self, at: u32, rest: &[u8], found: usize) -> (u32, usize) {
        #[cfg(test)]
        PAIR_SCANS.with(|n| n.set(n.get() + 1));
        let pairs = &self.pairs[(at >> self.shift) as usize - usize::from(self.lone_end)];
        // From any of the states, a byte not looked for leads where it
        // leads from `at`.
        let step = |b: u8| self.next[at as usize + self.classes[b as usize] as usize];
        // `rest[found - 1]` is not looked for, and the pair it begins is
        // not one of them: the search finds a later one.
        let from = found - 1;
        match pairs.search.find(&rest[from..]) {
            // The last byte is not looked for, or it would begin a pair.
            None => (step(rest[rest.len() - 1]), rest.len()),
            Some(k) => {
                let k = from + k;
                if pairs.has(rest[k]) {
                    // A byte looked for, after one that is not (or the
                    // pair of the two would have been found first): the
                    // stream is in the state that one leads to.
                    (step(rest[k - 1]), k)
                } else {
                    // A byte not looked for: the stream goes on from it
                    // in any of the states.
                    (at, k)
                }
            }
        }
    }

    /// Whether `other` is the same table: all but the figures of the
    /// construction.
    #[cfg(test)]
    pub(crate) fn same_table(&self, other: &CompiledPlan) -> bool {
        self.classes == other.classes
            && (self.stride, self.shift, self.start, self.scan_end)
                == (other.stride, other.shift, other.start, other.scan_end)
            && self.lone_end == other.lone_end
            && self.reg_end == other.reg_end
            && match (&self.counted, &other.counted) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same(b),
                _ => false,
            }
            && self.next == other.next
            && self.finals == other.finals
            && self.needles.len() == other.needles.len()
            && self
                .needles
                .iter()
                .zip(&other.needles)
                .all(|(a, b)| a.to_string() == b.to_string())
            && self.pairs == other.pairs
    }

    /// Step from the register state `at` (shifted, as the table holds
    /// states) through `input` from `i`, until the input ends or a state
    /// of another kind is entered: the state and the place reached.  The
    /// place goes and comes by value, so that the caller's stays in a
    /// register.
    #[inline(never)]
    fn register_steps(
        &self,
        mut at: u32,
        registers: &mut [u64],
        input: &[u8],
        mut i: usize,
    ) -> (u32, usize) {
        let counted = self
            .counted
            .as_deref()
            .expect("register states have a side");
        let scan_end = u32::from(self.scan_end) << self.shift;
        let special_end = u32::from(self.reg_end) << self.shift;
        while i < input.len() {
            let class = self.classes[input[i] as usize] as usize;
            let entry = counted.entry((at - scan_end) as usize, class);
            let next = counted.step(entry, registers);
            i += 1;
            if next == at {
                // Kept: the bytes that follow may keep it the same way.
                let index = ((at - scan_end) >> self.shift) as usize;
                i += counted.run_ahead(index, registers, &input[i..]);
            }
            at = next;
            if at < scan_end || at >= special_end {
                break;
            }
        }
        (at, i)
    }

    /// Whether the register state `at` (shifted) has matched whatever
    /// follows, by its registers.
    #[inline(never)]
    fn certain(&self, at: u32, registers: &mut [u64]) -> bool {
        let counted = self
            .counted
            .as_deref()
            .expect("register states have a side");
        let index = (at >> self.shift) as usize - usize::from(self.scan_end);
        counted.certain(index, registers)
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
            .field("shared_scan_states", &self.shared_scan_states())
            .field("range_pair_searches", &self.pair_searches().0)
            .field("class_pair_searches", &self.pair_searches().1)
            .field("register_states", &self.register_states())
            .field("register_words", &self.register_words())
            .field("count_registers", &self.count_registers())
            .field("run_states", &self.run_states())
            .field("actions", &self.actions())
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
            "  states: {} (from {} raw, {} steps), {} scanned ({} with other states), byte \
             classes: {}, start {}, table {} bytes",
            self.states(),
            self.raw_states,
            self.work,
            self.scan_states(),
            self.shared_scan_states(),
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
            let probe = self.counted.as_ref().and_then(|c| c.show_final(s as u16));
            let flag = match probe {
                Some(probe) => format!(" {probe}"),
                None if self.is_final(s as u16) => " final".to_string(),
                None => String::new(),
            };
            let row = s << self.shift;
            let reg = (usize::from(self.scan_end)..usize::from(self.reg_end)).contains(&s);
            match &self.counted {
                Some(counted) if reg => write!(
                    f,
                    "    {s}{name}{flag} registers: {}",
                    counted.show_row(s - usize::from(self.scan_end), self.shift, self.stride)
                )?,
                _ => write!(
                    f,
                    "    {s}{name}{flag}: {:?}",
                    self.next[row..row + self.stride]
                        .iter()
                        .map(|t| t >> self.shift)
                        .collect::<Vec<u32>>()
                )?,
            }
            if let Some(needles) = s.checked_sub(2).and_then(|i| self.needles.get(i)) {
                write!(f, " scan for {needles}")?;
                if let Some(pairs) = s
                    .checked_sub(usize::from(self.lone_end))
                    .map(|i| &self.pairs[i])
                {
                    write!(f, " with other states, then pairs {}", pairs.search)?;
                }
            }
            writeln!(f)?;
        }
        if let Some(counted) = &self.counted {
            writeln!(
                f,
                "  registers: {} words a stream ({} registers of one count), {} register states ({} with a run), {} actions",
                counted.register_words(),
                counted.counts(),
                self.register_states(),
                counted.runs(),
                counted.actions()
            )?;
            for line in counted.show_actions(self.shift) {
                writeln!(f, "    {line}")?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// The bytes a scan state looks for ([`scans_of`]), or those that end
/// a run, by how they are looked for.
#[derive(Clone, Copy, Debug)]
enum Needles {
    /// One, two or three bytes (`memchr`): their number, then the bytes.
    Bytes([u8; 4]),
    /// A range of bytes (`memrange`).
    Range(u8, u8),
    /// Up to eight bytes (`memclass`).
    Class(MemclassTable, [u8; 8], u8),
    /// Every byte outside a range (`memrange_inv`).
    NotRange(u8, u8),
    /// Every byte but up to eight (`memclass_inv`).
    NotClass(MemclassTable, [u8; 8], u8),
}

impl Needles {
    /// For the set `leaves` of bytes, if it is one that can be looked
    /// for.
    fn new(leaves: &[bool; 256]) -> Option<Self> {
        let mut all = [0u8; 256];
        let mut len = 0;
        for b in 0..=255u8 {
            all[len] = b;
            len += usize::from(leaves[b as usize]);
        }
        let bytes = &all[..len];
        let (&lo, &hi) = (bytes.first()?, bytes.last()?);
        if !Self::can_look_for(bytes.len(), lo, hi) {
            None
        } else if bytes.len() <= 3 {
            let mut found = [bytes.len() as u8, 0, 0, 0];
            found[1..=bytes.len()].copy_from_slice(bytes);
            Some(Self::Bytes(found))
        } else if usize::from(hi - lo) + 1 == bytes.len() {
            Some(Self::Range(lo, hi))
        } else {
            let mut list = [0u8; 8];
            list[..bytes.len()].copy_from_slice(bytes);
            Some(Self::Class(
                MemclassTable::new(bytes),
                list,
                bytes.len() as u8,
            ))
        }
    }

    /// Whether a set of `bytes` bytes from `lo` to `hi` is one that can be
    /// looked for: up to eight bytes, or a range of no more than
    /// [`SCAN_RANGE`].
    fn can_look_for(bytes: usize, lo: u8, hi: u8) -> bool {
        bytes != 0 && (bytes <= 8 || (usize::from(hi - lo) + 1 == bytes && bytes <= SCAN_RANGE))
    }

    /// As [`new`](Self::new), or for a set that is all bytes but a few:
    /// outside a range, or but up to eight.
    fn new_or_all_but(leaves: &[bool; 256]) -> Option<Self> {
        if let Some(found) = Self::new(leaves) {
            return Some(found);
        }
        let keeps: Vec<u8> = (0..=255u8).filter(|&b| !leaves[b as usize]).collect();
        let (&lo, &hi) = (keeps.first()?, keeps.last()?);
        if usize::from(hi - lo) + 1 == keeps.len() {
            Some(Self::NotRange(lo, hi))
        } else if keeps.len() <= 8 {
            let mut list = [0u8; 8];
            list[..keeps.len()].copy_from_slice(&keeps);
            Some(Self::NotClass(
                MemclassTable::new(&keeps),
                list,
                keeps.len() as u8,
            ))
        } else {
            None
        }
    }

    /// Whether `b` is one of the bytes.
    #[cfg(test)]
    fn has(&self, b: u8) -> bool {
        match *self {
            Self::Bytes(found) => found[1..=found[0] as usize].contains(&b),
            Self::Range(lo, hi) => (lo..=hi).contains(&b),
            Self::Class(_, list, n) => list[..n as usize].contains(&b),
            Self::NotRange(lo, hi) => !(lo..=hi).contains(&b),
            Self::NotClass(_, list, n) => !list[..n as usize].contains(&b),
        }
    }

    /// The first of the bytes in `haystack`.  Always inline: the loop of
    /// the scan states keeps its variables in registers only without a
    /// call here, and a second caller (the runs) is enough for the
    /// compiler to leave this out of line.
    #[inline(always)]
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match *self {
            Self::Bytes([1, a, ..]) => memchr::memchr(a, haystack),
            Self::Bytes([2, a, b, _]) => memchr::memchr2(a, b, haystack),
            Self::Bytes([_, a, b, c]) => memchr::memchr3(a, b, c, haystack),
            Self::Range(lo, hi) => memrange(lo, hi, haystack),
            Self::Class(ref table, ..) => memclass(table, haystack),
            Self::NotRange(..) | Self::NotClass(..) => self.find_all_but(haystack),
        }
    }

    /// [`find`](Self::find) for all bytes but a few.  Out of line: only
    /// runs look for such sets, and the loop of the scan states, which
    /// inlines `find`, does not carry these searches.
    #[inline(never)]
    fn find_all_but(&self, haystack: &[u8]) -> Option<usize> {
        match *self {
            Self::NotRange(lo, hi) => memrange_inv(lo, hi, haystack),
            Self::NotClass(ref table, ..) => memclass_inv(table, haystack),
            _ => unreachable!("a set looked for as it is"),
        }
    }
}

/// What a shared scan looks for once a byte it stopped at has turned
/// out not to leave the states that share it ([`scans_of`]).
///
/// Before a byte that the scan does not look for, the stream is in the
/// state that byte leads to from any of the states, so whether a byte
/// looked for leaves them is told by the byte before it, unless that one
/// is looked for too.  The pairs are those that may leave: a byte looked
/// for after one that is too, or after one whose state it leads out of
/// the states.  A superset does as well: a pair too many only stops the
/// search where it need not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pairs {
    search: PairSearch,
    /// Bit `b`: the scan looks for byte `b` (exactly the bytes of its
    /// [`Needles`]).
    needles: [u64; 4],
}

impl Pairs {
    /// Whether the scan looks for `b`.
    #[inline]
    fn has(&self, b: u8) -> bool {
        self.needles[usize::from(b >> 6)] >> (b & 63) & 1 != 0
    }
}

/// How the pairs of a shared scan are looked for ([`Pairs`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairSearch {
    /// A byte of the first range followed by one of the second
    /// (`memrange_pair`).
    Ranges(u8, u8, u8, u8),
    /// Any class of pairs (`memclass_pair`).
    Class {
        table: MemclassPairTable,
        /// Whether the table takes more pairs than those it was built
        /// for, to fit its buckets.
        widened: bool,
    },
}

impl PairSearch {
    /// For the pairs of `products`, byte sets each followed by another:
    /// two ranges when one product covers them and each of its sets is a
    /// range but for at most [`PAIR_RANGE_SLACK`] bytes, a class table
    /// otherwise.
    fn new(products: &[([bool; 256], [bool; 256])]) -> Self {
        let hull = |set: &[bool; 256]| {
            let lo = set.iter().position(|&b| b)?;
            let hi = set.iter().rposition(|&b| b)?;
            let count = set.iter().filter(|&&b| b).count();
            (hi - lo + 1 - count <= PAIR_RANGE_SLACK).then_some((lo as u8, hi as u8))
        };
        let first = products[0].0;
        if products.iter().all(|(a, _)| *a == first) {
            let second = products.iter().fold([false; 256], |acc, (_, b)| {
                std::array::from_fn(|i| acc[i] | b[i])
            });
            if let (Some((lo, hi)), Some((next_lo, next_hi))) = (hull(&first), hull(&second)) {
                return Self::Ranges(lo, hi, next_lo, next_hi);
            }
        }
        let table = MemclassPairTable::from_products(products);
        let widened = !table.is_exact(products);
        Self::Class { table, widened }
    }

    /// Whether the search stops at the pair `(a, b)`.
    #[inline]
    fn contains(&self, a: u8, b: u8) -> bool {
        match *self {
            Self::Ranges(lo, hi, next_lo, next_hi) => {
                (lo..=hi).contains(&a) && (next_lo..=next_hi).contains(&b)
            }
            Self::Class { ref table, .. } => table.contains(a, b),
        }
    }

    /// The first index of `haystack` that begins a pair, or the last one
    /// if its byte can begin one.
    #[inline]
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match *self {
            Self::Ranges(lo, hi, next_lo, next_hi) => {
                memrange_pair(lo, hi, next_lo, next_hi, haystack)
            }
            Self::Class { ref table, .. } => memclass_pair(table, haystack),
        }
    }
}

impl fmt::Display for PairSearch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ranges(lo, hi, next_lo, next_hi) => {
                write!(f, "[{lo:02x}-{hi:02x}][{next_lo:02x}-{next_hi:02x}]")
            }
            // The pairs the table takes, as the bytes that may come first
            // before each set of second bytes.
            Self::Class { table, widened } => {
                write!(f, "by class table")?;
                let mut products: Vec<([bool; 256], [bool; 256])> = Vec::new();
                for b in 0..=255u8 {
                    let firsts = std::array::from_fn(|a| table.contains(a as u8, b));
                    if !firsts.contains(&true) {
                        continue;
                    }
                    match products.iter_mut().find(|(first, _)| *first == firsts) {
                        Some((_, second)) => second[usize::from(b)] = true,
                        None => {
                            let mut second = [false; 256];
                            second[usize::from(b)] = true;
                            products.push((firsts, second));
                        }
                    }
                }
                for (first, second) in &products {
                    write!(f, " [{}][{}]", ByteSet(first), ByteSet(second))?;
                }
                if *widened {
                    write!(f, " (widened)")?;
                }
                Ok(())
            }
        }
    }
}

/// A set of bytes as its ranges, in hex: `30-39 5f`.
struct ByteSet<'a>(&'a [bool; 256]);

impl fmt::Display for ByteSet<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut b = 0;
        let mut sep = "";
        while b < 256 {
            if !self.0[b] {
                b += 1;
                continue;
            }
            let lo = b;
            while b + 1 < 256 && self.0[b + 1] {
                b += 1;
            }
            if lo == b {
                write!(f, "{sep}{lo:02x}")?;
            } else {
                write!(f, "{sep}{lo:02x}-{b:02x}")?;
            }
            sep = " ";
            b += 1;
        }
        Ok(())
    }
}

/// The pairs of the scan that `state` shares with `others` ([`Pairs`]),
/// `to` being its successors and `leaving` the classes looked for, as
/// [`ScanFinder::scan`] has them.
fn pairs_of(
    state: usize,
    others: &[usize],
    to: &[usize],
    leaving: &[bool],
    classes: &[u8; 256],
    successor: &dyn Fn(usize, usize) -> usize,
) -> Pairs {
    let among = |t: usize| t == state || others.contains(&t);
    let bytes = |of: &dyn Fn(usize) -> bool| -> [bool; 256] {
        std::array::from_fn(|b| of(classes[b] as usize))
    };
    // For each class looked for, the bytes that it may leave the states
    // after: those looked for, and those whose state it leads out.
    let products: Vec<([bool; 256], [bool; 256])> = (0..leaving.len())
        .filter(|&b| leaving[b])
        .map(|b| {
            let first = bytes(&|p| leaving[p] || !among(successor(to[p], b)));
            (first, bytes(&|c| c == b))
        })
        .collect();
    let mut needles = [0u64; 4];
    for b in 0..256 {
        if leaving[classes[b] as usize] {
            needles[b / 64] |= 1 << (b % 64);
        }
    }
    Pairs {
        search: PairSearch::new(&products),
        needles,
    }
}

/// A scan as [`scans_of`] finds it: the bytes looked for, and the other
/// states that share it.
struct Scan {
    leaves: [bool; 256],
    needles: Needles,
    others: Vec<usize>,
    /// The successors of the state and the classes looked for, by class:
    /// what [`pairs_of`] needs, for a shared scan that is kept (empty for
    /// a scan of its own).
    to: Vec<usize>,
    leaving: Vec<bool>,
}

/// The scan of each state that has one: the bytes to look for, and for
/// a scan shared with other states, its pairs ([`Pairs`]).
///
/// A state has a scan of its own when every byte but a few that can be
/// looked for keeps it.  Failing that, it may share one with up to
/// [`SCAN_GROUP`] - 1 of its successors (those that the most bytes lead
/// to, tried one more at a time): every byte but a few leads from all of
/// them to the same one of them.  The states a stream goes through until
/// one of the few bytes are then all among them, and the one it is in
/// after a byte is the successor of any of them by that byte.  This is
/// what states that differ in the class of the previous byte only look
/// like (`\bfoo` before its `f`).
///
/// A shared scan is left out when the stream is about to be in a state
/// whose scan stops less often, as far as the bytes tell: one of the
/// states it is shared with has a scan of its own for no more bytes (in
/// `foo`, the state after `f` could scan for `o` with the start state,
/// which scans for `f`), or a shared one for fewer of the same bytes (in
/// `\bfoo`, for `f` and `o` with the two start states).  It is kept
/// against a scan of its own for more bytes: in `\d+\.\d+` the state
/// after a digit scans for `.` with the start state, which scans for the
/// ten digits.
///
/// `successor(state, class)` is the table; `plain(state)` says whether a
/// state may have a scan (not `MATCH`, `DEAD` or a register state).
fn scans_of(
    states: usize,
    classes: &[u8; 256],
    successor: &dyn Fn(usize, usize) -> usize,
    plain: &dyn Fn(usize) -> bool,
) -> Vec<Option<(Needles, Option<Pairs>)>> {
    let mut finder = ScanFinder::new(classes, successor, plain);
    let found: Vec<Option<Scan>> = (0..states)
        .map(|state| plain(state).then(|| finder.scan(state)).flatten())
        .collect();
    let count = |scan: &Scan| scan.leaves.iter().filter(|&&leaves| leaves).count();
    let fewer =
        |a: &Scan, b: &Scan| a.leaves != b.leaves && (0..256).all(|i| !a.leaves[i] || b.leaves[i]);
    found
        .iter()
        .enumerate()
        .map(|(state, scan)| {
            let scan = scan.as_ref()?;
            let passed = scan.others.iter().any(|&other| {
                found[other].as_ref().is_some_and(|o| {
                    if o.others.is_empty() {
                        count(o) <= count(scan)
                    } else {
                        fewer(o, scan)
                    }
                })
            });
            // The pairs only of the shared scans kept: their tables are
            // most of the work.
            (!passed).then(|| {
                let pairs = (!scan.others.is_empty()).then(|| {
                    pairs_of(
                        state,
                        &scan.others,
                        &scan.to,
                        &scan.leaving,
                        classes,
                        successor,
                    )
                });
                (scan.needles, pairs)
            })
        })
        .collect()
}

/// What [`scans_of`] looks at to find the scan of a state, and the
/// vectors it uses, kept from one state to the next.
struct ScanFinder<'a> {
    classes: &'a [u8; 256],
    /// The bytes of each class: the search goes by class.
    sizes: Vec<usize>,
    /// The lowest and the highest byte of each class.
    spans: Vec<(u8, u8)>,
    successor: &'a dyn Fn(usize, usize) -> usize,
    plain: &'a dyn Fn(usize) -> bool,
    /// The successors of the state, by class.
    to: Vec<usize>,
    /// The successors that may share its scan, and the bytes that lead
    /// to each.
    next: Vec<(usize, usize)>,
    /// Those tried.
    others: Vec<usize>,
    /// The classes looked for.
    leaving: Vec<bool>,
}

impl<'a> ScanFinder<'a> {
    fn new(
        classes: &'a [u8; 256],
        successor: &'a dyn Fn(usize, usize) -> usize,
        plain: &'a dyn Fn(usize) -> bool,
    ) -> Self {
        let mut sizes = vec![
            0usize;
            classes
                .iter()
                .map(|&c| usize::from(c) + 1)
                .max()
                .unwrap_or(0)
        ];
        for &c in classes {
            sizes[c as usize] += 1;
        }
        let mut spans = vec![(u8::MAX, 0u8); sizes.len()];
        for (b, &c) in (0..=255u8).zip(classes) {
            let span = &mut spans[c as usize];
            *span = (span.0.min(b), span.1.max(b));
        }
        ScanFinder {
            classes,
            sizes,
            spans,
            successor,
            plain,
            to: Vec::new(),
            next: Vec::new(),
            others: Vec::new(),
            leaving: Vec::new(),
        }
    }

    /// The scan of `state`, before any is left out.
    fn scan(&mut self, state: usize) -> Option<Scan> {
        let k = self.sizes.len();
        self.to.clear();
        self.to.extend((0..k).map(|c| (self.successor)(state, c)));
        // The successors, those of the most bytes first (then the lowest).
        self.next.clear();
        self.next.extend(
            self.to
                .iter()
                .zip(&self.sizes)
                .filter(|&(&t, _)| t != state && (self.plain)(t))
                .map(|(&t, &bytes)| (t, bytes)),
        );
        self.next.sort_unstable();
        self.next.dedup_by(|more, kept| {
            let same = more.0 == kept.0;
            if same {
                kept.1 += more.1;
            }
            same
        });
        self.next
            .sort_by_key(|&(other, bytes)| (std::cmp::Reverse(bytes), other));
        self.others.clear();
        self.leaving.clear();
        self.leaving.resize(k, false);
        // The bytes that lead to `state` or to one of the others: every
        // byte not looked for is one of them.
        let mut kept: usize = self
            .to
            .iter()
            .zip(&self.sizes)
            .filter(|&(&t, _)| t == state)
            .map(|(_, &bytes)| bytes)
            .sum();
        for more in 0..SCAN_GROUP {
            if more > 0 {
                let (other, bytes) = *self.next.get(more - 1)?;
                self.others.push(other);
                kept += bytes;
            }
            // No set of more bytes is looked for: known before the
            // classes are gone through when too few bytes can be kept.
            if 256 - kept > SCAN_RANGE {
                continue;
            }
            let mut bytes = 0;
            let (mut lo, mut hi) = (u8::MAX, 0u8);
            for (c, &t) in self.to.iter().enumerate() {
                self.leaving[c] = (t != state && !self.others.contains(&t))
                    || self
                        .others
                        .iter()
                        .any(|&other| (self.successor)(other, c) != t);
                if self.leaving[c] {
                    bytes += self.sizes[c];
                    (lo, hi) = (lo.min(self.spans[c].0), hi.max(self.spans[c].1));
                }
            }
            // Nor any other set that cannot be looked for.
            if !Needles::can_look_for(bytes, lo, hi) {
                continue;
            }
            // Each of the others is to be reached by a byte that is not
            // looked for (all of them are reached from `state` then, being
            // its successors).  Without this, a state that nothing reaches
            // would only add its disagreements to the bytes looked for,
            // and those could happen to make a set that can be looked for.
            if self.others.iter().any(|other| {
                !self
                    .to
                    .iter()
                    .zip(&self.leaving)
                    .any(|(t, &leaves)| !leaves && t == other)
            }) {
                continue;
            }
            let mut leaves = [false; 256];
            for (leaves, &c) in leaves.iter_mut().zip(self.classes) {
                *leaves = self.leaving[c as usize];
            }
            if let Some(needles) = Needles::new(&leaves) {
                let (to, leaving) = if self.others.is_empty() {
                    (Vec::new(), Vec::new())
                } else {
                    (self.to.clone(), self.leaving.clone())
                };
                return Some(Scan {
                    leaves,
                    needles,
                    others: self.others.clone(),
                    to,
                    leaving,
                });
            }
        }
        None
    }
}

/// The needles of the scan states `states`, in order, and the pairs of
/// those of them whose scan is shared, which come after the others.
fn scan_arrays(
    states: &[usize],
    scans: &[Option<(Needles, Option<Pairs>)>],
) -> (Box<[Needles]>, Box<[Pairs]>) {
    let scans: Vec<&(Needles, Option<Pairs>)> = states
        .iter()
        .map(|&s| scans[s].as_ref().expect("a scan state"))
        .collect();
    (
        scans.iter().map(|scan| scan.0).collect(),
        scans.iter().filter_map(|scan| scan.1).collect(),
    )
}

/// The needles of the scan state `state` of `plan`. Cold, so that the
/// caller keeps the needles it used last behind a branch: the search then
/// starts without waiting for the table to say which state it is in.
#[cold]
#[inline(never)]
fn needles_of(plan: &CompiledPlan, state: usize) -> &Needles {
    &plan.needles[state - 2]
}

/// How the loop of the scan states ([`CompiledStream::chunk_in`]) looks
/// for the bytes that the scan state it is in waits for: with that
/// state's needles ([`AnyScan`]), or with a search built into the loop
/// ([`OnlyScan`]).
trait ScanSearch: Copy {
    /// The first of the bytes in `rest`, with a search built in; `None`
    /// to look up the needles of the state.
    fn built_in(self, rest: &[u8]) -> Option<Option<usize>>;
}

/// Any scan state of the plan: its needles, looked up when it is not the
/// one searched last.
#[derive(Clone, Copy)]
struct AnyScan;

impl ScanSearch for AnyScan {
    #[inline(always)]
    fn built_in(self, _: &[u8]) -> Option<Option<usize>> {
        None
    }
}

/// The one scan state of a plan, not shared ([`CompiledPlan::only_scan`]):
/// its search, built into the loop as Tier 1 builds in its prefilter's.
/// The loop then neither looks up needles nor branches on their kind, and
/// as there is no other scan state, no scan is one of another state than
/// the last.
#[derive(Clone, Copy)]
struct OnlyScan<F>(F);

impl<F: Fn(&[u8]) -> Option<usize> + Copy> ScanSearch for OnlyScan<F> {
    #[inline(always)]
    fn built_in(self, rest: &[u8]) -> Option<Option<usize>> {
        Some((self.0)(rest))
    }
}

impl fmt::Display for Needles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(found) => write!(f, "{:02x?}", &found[1..=found[0] as usize]),
            Self::Range(lo, hi) => write!(f, "[{lo:02x}-{hi:02x}]"),
            Self::Class(_, list, n) => write!(f, "{:02x?}", &list[..*n as usize]),
            Self::NotRange(lo, hi) => write!(f, "not [{lo:02x}-{hi:02x}]"),
            Self::NotClass(_, list, n) => write!(f, "not {:02x?}", &list[..*n as usize]),
        }
    }
}

fn set(bits: &mut [u64], n: u32) {
    bits[n as usize / 64] |= 1 << (n % 64);
}

fn has(bits: &[u64], n: u32) -> bool {
    bits[n as usize / 64] >> (n % 64) & 1 != 0
}

/// The bytes the single-byte predicate of `state` accepts, as
/// [`accepts`] says, read from the predicate.
fn accepted_bytes(classes: &[ByteClassBits], state: &State) -> [u64; 4] {
    let mut bits = [0u64; 4];
    match *state {
        State::Byte { byte, .. } => set(&mut bits, u32::from(byte)),
        // A lower-case ASCII letter, and its upper case.
        State::ByteCI { byte, .. } => {
            set(&mut bits, u32::from(byte));
            set(&mut bits, u32::from(byte & !0x20));
        }
        State::Wildcard { .. } => bits = [u64::MAX; 4],
        State::ByteClassStatic { table, .. } => bits = ByteClassBits::from_bools(table).0,
        State::ByteClassCustom { class, .. } => bits = classes[class.idx()].0,
        ref state => unreachable!("not a single-byte consuming state: {state:?}"),
    }
    debug_assert!(
        (0..=255u8).all(|b| has(&bits, u32::from(b)) == accepts(classes, state, b)),
        "{state:?}"
    );
    bits
}

/// The numbers set in `bits`, in order.
fn ones(bits: &[u64]) -> impl Iterator<Item = u32> + '_ {
    bits.iter().enumerate().flat_map(|(w, &word)| {
        let mut word = word;
        std::iter::from_fn(move || {
            (word != 0).then(|| {
                let bit = word.trailing_zeros();
                word &= word - 1;
                w as u32 * 64 + bit
            })
        })
    })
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
    /// The consuming nodes that are tables (`a` words), and a number for
    /// each class: the classes with the same targets in every table share
    /// one.
    tables: Vec<u64>,
    table_class: Vec<u64>,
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
        // The bytes each consumer accepts, found once for each state
        // (unrolling makes many nodes of one), and refined by once for
        // each set (many consumers accept the same).
        const UNSEEN: u32 = u32::MAX;
        let mut set_of_state = vec![UNSEEN; states.len()];
        let mut sets: Vec<[u64; 4]> = Vec::new();
        let set_of_node: Vec<u32> = nodes
            .iter()
            .map(|node| {
                if !matches!(node.op, Op::Edge { .. }) {
                    return UNSEEN;
                }
                let at = &mut set_of_state[node.state.idx()];
                if *at == UNSEEN {
                    *at = sets.len() as u32;
                    sets.push(accepted_bytes(classes, &states[node.state]));
                }
                *at
            })
            .collect();
        let mut distinct = sets.clone();
        distinct.sort_unstable();
        distinct.dedup();
        refine_by_sets(&mut class_of, &mut n, &distinct);
        for node in nodes.iter() {
            if let Op::Table(t) = node.op {
                refine(&mut class_of, &mut n, |b| byte_tables[t][b].0);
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
                    Op::Edge { .. } => has(&sets[set_of_node[i] as usize], u32::from(b)),
                    Op::Table(t) => byte_tables[t][b] != StateIdx::NONE,
                    _ => false,
                };
                if fires {
                    set(&mut accept[c * a..(c + 1) * a], i as u32);
                }
            }
        }
        let mut tables = vec![0u64; a];
        let mut table_nodes = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            if let Op::Table(t) = node.op {
                set(&mut tables, i as u32);
                table_nodes.push(t);
            }
        }
        let table_class: Vec<u64> = if table_nodes.is_empty() {
            vec![0; n]
        } else {
            let mut targets = Interner::new(table_nodes.len());
            let mut of_class = vec![0u64; table_nodes.len()];
            reps.iter()
                .map(|&b| {
                    for (to, &t) in of_class.iter_mut().zip(&table_nodes) {
                        *to = u64::from(byte_tables[t][b].0);
                    }
                    targets.intern(&of_class).0 as u64
                })
                .collect()
        };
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
            tables,
            table_class,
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

    /// The zero-width closure of `node` alone into `out`, and whether it
    /// reaches `Match`; `None` when what it reaches depends on the
    /// boundary or on a count.
    fn closure_of(&self, node: u32, out: &mut [u64]) -> Option<bool> {
        let nodes = &self.plan.nodes;
        out.fill(0);
        set(out, node);
        let mut work = out.len() as u64;
        let mut matches = false;
        let mut fixed = true;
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
                let node = &nodes[w * 64 + bit as usize];
                fixed &= node.scope == Scope::Outside;
                match node.op {
                    Op::Split { out: o, out1 } => {
                        set(out, o.node);
                        set(out, out1.node);
                    }
                    Op::Match => matches = true,
                    Op::Edge { .. } | Op::Table(_) => {}
                    Op::Assert { .. }
                    | Op::CounterInstance { .. }
                    | Op::CounterIncrement { .. } => fixed = false,
                }
            }
        }
        self.work.set(self.work.get() + work);
        fixed.then_some(matches)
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

/// Which nodes make which redundant in a raw set (subsumption).
///
/// A node `p` *covers* a node `q` when a thread at `p` matches on every
/// continuation on which one at `q` does, and no later: then a set that
/// holds both answers as it does without `q`. The relation computed is the
/// greatest one such that, for `p` covering a different `q`:
///
/// - the closure of neither depends on the boundary (no assertion);
/// - if the closure of `q` reaches `Match`, so does that of `p`;
/// - on every byte class, the closure of `p` reaches `Match`, or every raw
///   successor of `q` is one of `p` or is covered by one.
///
/// It is reflexive and transitive. From a set, every node that another
/// one of the set covers is dropped, the lowest-numbered staying of
/// several that cover each other; the start node counts as a member, since
/// every closure starts from it too. Fewer sets are then explored as a
/// rule (not always: what is dropped depends on the path to a set), and
/// the minimised table is the same.
struct Sim {
    /// The nodes that some node makes redundant.
    prunable: Vec<u64>,
    /// For each node, the nodes that make it redundant (`a` words each),
    /// and the words of them that are not empty.
    over: Vec<u64>,
    span: Vec<(u32, u32)>,
}

impl Sim {
    /// `None` when no node covers another, or when finding out would take
    /// more than `budget` work.
    fn new(ex: &Explorer, budget: u64) -> Option<Sim> {
        let nodes = &ex.plan.nodes;
        let (a, k) = (ex.a, ex.reps.len());
        let from = ex.work.get();
        let spend = |work: u64| {
            ex.work.set(ex.work.get() + work);
            ex.work.get() - from <= budget
        };
        if budget == 0 {
            return None;
        }

        // The nodes a raw set can hold, and the start node.
        let mut raw = vec![0u64; a];
        set(&mut raw, ex.plan.start);
        for node in nodes.iter() {
            match node.op {
                Op::Edge { out, out_exit } => {
                    set(&mut raw, out.node);
                    if out_exit != Succ::NONE {
                        set(&mut raw, out_exit.node);
                    }
                }
                Op::Table(t) => {
                    for &b in &ex.reps {
                        let target = ex.byte_tables[t][b];
                        if target != StateIdx::NONE {
                            set(&mut raw, ex.plan.node_of[target.idx()]);
                        }
                    }
                }
                _ => {}
            }
        }
        if !spend((nodes.len() * k) as u64) {
            return None;
        }

        // Those whose closure is the same at every boundary: their
        // closures, and whether each matches.
        let mut fixed: Vec<u32> = Vec::new();
        let mut matches: Vec<bool> = Vec::new();
        let mut closures: Vec<u64> = Vec::new();
        let mut closure = vec![0u64; a];
        for q in ones(&raw) {
            if let Some(m) = ex.closure_of(q, &mut closure) {
                fixed.push(q);
                matches.push(m);
                closures.extend_from_slice(&closure);
            }
            if !spend(0) {
                return None;
            }
        }
        let n = fixed.len();
        if n < 2 {
            return None;
        }

        // Raw successors of each on each class (none are needed of one
        // that matches), and the classes on which it has any.
        let kw = k.div_ceil(64);
        let mut succ_at: Vec<u32> = vec![0];
        let mut succ: Vec<u32> = Vec::new();
        let mut moves = vec![0u64; n * kw];
        let mut consumers: Vec<u32> = Vec::new();
        for i in 0..n {
            consumers.clear();
            if !matches[i] {
                consumers.extend(
                    ones(&closures[i * a..(i + 1) * a]).filter(|&m| {
                        matches!(nodes[m as usize].op, Op::Edge { .. } | Op::Table(_))
                    }),
                );
            }
            let mut work = (a + k) as u64;
            for c in 0..k {
                let before = succ.len();
                for &m in &consumers {
                    if !has(&ex.accept[c * a..(c + 1) * a], m) {
                        continue;
                    }
                    match nodes[m as usize].op {
                        Op::Edge { out, out_exit } => {
                            succ.push(out.node);
                            if out_exit != Succ::NONE {
                                succ.push(out_exit.node);
                            }
                        }
                        Op::Table(t) => {
                            let target = ex.byte_tables[t][ex.reps[c]];
                            succ.push(ex.plan.node_of[target.idx()]);
                        }
                        _ => unreachable!("only consumers were kept"),
                    }
                }
                succ[before..].sort_unstable();
                work += (consumers.len() + succ.len() - before) as u64;
                if succ.len() > before {
                    set(&mut moves[i * kw..(i + 1) * kw], c as u32);
                }
                succ_at.push(succ.len() as u32);
            }
            if !spend(work) {
                return None;
            }
        }
        let succ_of = |i: usize, c: usize| {
            &succ[succ_at[i * k + c] as usize..succ_at[i * k + c + 1] as usize]
        };

        // `above[q]`: the nodes that cover `q`; `up[i]`: the same for the
        // fixed node `fixed[i]`, by their place in `fixed`. At first every
        // pair that the matches and the classes with a successor allow,
        // found by groups of nodes that are alike in both.
        let nw = n.div_ceil(64);
        if !spend((nodes.len() * a + n * nw) as u64) {
            return None;
        }
        let mut above = vec![0u64; nodes.len() * a];
        for q in 0..nodes.len() {
            set(&mut above[q * a..(q + 1) * a], q as u32);
        }
        let mut up = vec![0u64; n * nw];
        let alike = |i: usize| (matches[i], &moves[i * kw..(i + 1) * kw]);
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_unstable_by(|&x, &y| alike(x as usize).cmp(&alike(y as usize)));
        let mut groups: Vec<&[u32]> = Vec::new();
        let mut at = 0;
        while at < n {
            let mut end = at + 1;
            while end < n && alike(order[end] as usize) == alike(order[at] as usize) {
                end += 1;
            }
            groups.push(&order[at..end]);
            at = end;
        }
        let mut any = false;
        for under in &groups {
            let (i_matches, i_moves) = alike(under[0] as usize);
            let mut pairs = 0u64;
            for over in &groups {
                let (j_matches, j_moves) = alike(over[0] as usize);
                let may = j_matches
                    || !i_matches && i_moves.iter().zip(j_moves).all(|(x, y)| x & !y == 0);
                if !may {
                    continue;
                }
                for &i in *under {
                    let row = fixed[i as usize] as usize * a;
                    for &j in *over {
                        if i != j {
                            set(&mut above[row..row + a], fixed[j as usize]);
                            set(&mut up[i as usize * nw..(i as usize + 1) * nw], j);
                            pairs += 1;
                        }
                    }
                }
            }
            any |= pairs != 0;
            if !spend(groups.len() as u64 * kw as u64 + pairs) {
                return None;
            }
        }
        if !any {
            return None;
        }

        // Which fixed nodes each node is a successor of, and the fixed
        // nodes with their successors first, as far as the loops allow.
        const UNPLACED: u32 = u32::MAX;
        let mut place = vec![UNPLACED; nodes.len()];
        for (i, &q) in fixed.iter().enumerate() {
            place[q as usize] = i as u32;
        }
        let all_succ = |i: usize| &succ[succ_at[i * k] as usize..succ_at[(i + 1) * k] as usize];
        let mut pred_at = vec![0u32; nodes.len() + 1];
        for &q2 in &succ {
            pred_at[q2 as usize + 1] += 1;
        }
        for q in 0..nodes.len() {
            pred_at[q + 1] += pred_at[q];
        }
        let mut pred = vec![0u32; succ.len()];
        let mut fill = pred_at.clone();
        for i in 0..n {
            for &q2 in all_succ(i) {
                pred[fill[q2 as usize] as usize] = i as u32;
                fill[q2 as usize] += 1;
            }
        }
        let mut queue: std::collections::VecDeque<u32> = std::collections::VecDeque::new();
        let mut visited = vec![false; n];
        let mut stack: Vec<(u32, u32)> = Vec::new();
        for root in 0..n {
            if visited[root] {
                continue;
            }
            visited[root] = true;
            stack.push((root as u32, 0));
            while let Some(&mut (i, ref mut at)) = stack.last_mut() {
                let list = all_succ(i as usize);
                let mut child = None;
                while (*at as usize) < list.len() && child.is_none() {
                    let to = place[list[*at as usize] as usize];
                    *at += 1;
                    if to != UNPLACED && !visited[to as usize] {
                        child = Some(to);
                    }
                }
                match child {
                    Some(to) => {
                        visited[to as usize] = true;
                        stack.push((to, 0));
                    }
                    None => {
                        queue.push_back(i);
                        stack.pop();
                    }
                }
            }
        }
        if !spend((nodes.len() + n + 2 * succ.len()) as u64) {
            return None;
        }

        // Refine: `p` stops covering `q` when, on some class, a successor
        // of `q` is neither one of `p` nor covered by one. A node is
        // looked at again whenever a successor of it lost a cover.
        let mut queued = vec![true; n];
        let mut lost: Vec<u32> = Vec::new();
        while let Some(i) = queue.pop_front() {
            let i = i as usize;
            queued[i] = false;
            let q = fixed[i] as usize;
            let mut work = nw as u64;
            lost.clear();
            for j in ones(&up[i * nw..(i + 1) * nw]) {
                if matches[j as usize] {
                    continue;
                }
                let covered = ones(&moves[i * kw..(i + 1) * kw]).all(|c| {
                    let theirs = succ_of(j as usize, c as usize);
                    let ours = succ_of(i, c as usize);
                    work += (ours.len() * theirs.len()) as u64;
                    ours.iter().all(|&q2| {
                        let over = &above[q2 as usize * a..(q2 as usize + 1) * a];
                        theirs.iter().any(|&p2| has(over, p2))
                    })
                });
                work += 1;
                if !covered {
                    lost.push(j);
                }
                if work >= SIM_STEP {
                    if !spend(work) {
                        return None;
                    }
                    work = 0;
                }
            }
            for &j in &lost {
                let p = fixed[j as usize];
                above[q * a + p as usize / 64] &= !(1 << (p % 64));
                up[i * nw + j as usize / 64] &= !(1 << (j % 64));
            }
            if !lost.is_empty() {
                let before = &pred[pred_at[q] as usize..pred_at[q + 1] as usize];
                work += before.len() as u64;
                for &i2 in before {
                    if !queued[i2 as usize] {
                        queued[i2 as usize] = true;
                        queue.push_back(i2);
                    }
                }
            }
            if !spend(work) {
                return None;
            }
        }

        // Of several that cover each other, the lowest stays.
        let mut prunable = vec![0u64; a];
        let mut over = vec![0u64; nodes.len() * a];
        for &q in &fixed {
            let row = q as usize * a;
            for p in ones(&above[row..row + a]) {
                let back = has(&above[p as usize * a..(p as usize + 1) * a], q);
                if p != q && (!back || p < q) {
                    set(&mut over[row..row + a], p);
                    set(&mut prunable, q);
                }
            }
        }
        if !spend((n * a) as u64) || prunable.iter().all(|w| *w == 0) {
            return None;
        }
        let span = over
            .chunks_exact(a)
            .map(|row| {
                let from = row.iter().position(|w| *w != 0).unwrap_or(0);
                let to = row.iter().rposition(|w| *w != 0).map_or(0, |w| w + 1);
                (from as u32, to as u32)
            })
            .collect();
        Some(Sim {
            prunable,
            over,
            span,
        })
    }

    /// Drop from `set` the nodes that another node of it, or the start
    /// node, makes redundant. `seen` is scratch of the same size.
    fn prune(&self, ex: &Explorer, set_: &mut [u64], seen: &mut [u64]) {
        let a = set_.len();
        seen.copy_from_slice(set_);
        set(seen, ex.plan.start);
        let mut work = a as u64;
        for w in 0..a {
            let mut word = set_[w] & self.prunable[w];
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let q = w * 64 + bit;
                let (from, to) = (self.span[q].0 as usize, self.span[q].1 as usize);
                work += (to - from) as u64;
                let over = &self.over[q * a + from..q * a + to];
                if over.iter().zip(&seen[from..to]).any(|(x, y)| x & y != 0) {
                    set_[w] &= !(1 << bit);
                }
            }
        }
        ex.work.set(ex.work.get() + work);
    }
}

/// Keys of a fixed number of words, each numbered in the order it was
/// first met, in one arena: the raw states (a set of nodes and a
/// previous-byte class, `a + 1` words), the successors of a state by what
/// consuming a class reads ([`explore`]), and the targets of the tables
/// on each class ([`Explorer::new`]).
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

    /// Forget every key, keeping the memory.
    fn clear(&mut self) {
        self.arena.clear();
        self.slots.fill(0);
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
    /// The closures before an unknown byte of the rows not yet explored,
    /// `a` words each, in the order of the rows: the exploration starts
    /// from it, most classes passing what an unknown byte passes.
    pending: std::collections::VecDeque<u64>,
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
            self.pending.extend(&self.closure);
            // Where the end of input passes what an unknown byte passes
            // (no assertion tells them apart), its closure is the one
            // above, which did not match.
            let is_final =
                ex.at_end[p] != ex.unknown[p] && ex.close(set, ex.at_end[p], &mut self.closure);
            self.finals.push(is_final);
            self.set_of.push(i as u32);
            row as u32
        };
        self.row_of.push(row);
        Ok(row)
    }
}

/// Whether `plan` has a counted scope.
fn has_counters(plan: &GroupedNfaPlan) -> bool {
    plan.nodes.iter().any(|n| {
        n.scope != Scope::Outside
            || matches!(
                n.op,
                Op::CounterInstance { .. } | Op::CounterIncrement { .. }
            )
    })
}

/// Explore the raw states of `plan`, which has no counter (steps 1 to 3
/// of the module documentation).
pub(crate) fn explore(
    states: &[State],
    classes: &[ByteClassBits],
    byte_tables: &[ByteMap],
    plan: &GroupedNfaPlan,
    limits: &CompiledLimits,
) -> Result<Raw, CompiledRejection> {
    assert!(
        !has_counters(plan),
        "plans with counters have a construction of their own"
    );
    let ex = Explorer::new(states, classes, byte_tables, plan);
    let (a, k) = (ex.a, ex.reps.len());
    let sim = Sim::new(&ex, limits.max_sim_work);
    if sim.is_none() {
        // A relation given up is bounded by its own budget, and takes
        // nothing from the exploration's.
        ex.work.set(0);
    }
    let mut seen = vec![0u64; a];
    let mut rows = RawRows {
        sets: Interner::new(a + 1),
        row_of: Vec::new(),
        set_of: Vec::new(),
        finals: vec![true, false],
        closure: vec![0; a],
        pending: std::collections::VecDeque::new(),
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
    // The successors of the state being explored, by what consuming a
    // class from a closure reads (the consumers of the closure that accept
    // it, and the targets of those that are tables), and the class of its
    // byte as the previous byte: most classes of a state share one with
    // another class.
    let mut steps = Interner::new(a + 2);
    let mut step_rows: Vec<u32> = Vec::new();
    let mut step = vec![0u64; a + 2];
    // A class that no consumer of the closure accepts leads to the empty
    // set, whatever the state: its successor depends on the class of its
    // byte as the previous byte only, and is kept for the whole
    // exploration (most classes of a small plan are such).
    const UNSEEN: u32 = u32::MAX;
    let mut empty_rows = vec![UNSEEN; ex.prev_reps.len()];
    let mut done = 0;
    while done < rows.set_of.len() {
        raw.copy_from_slice(rows.sets.get(rows.set_of[done] as usize));
        done += 1;
        let p = raw[a] as usize;
        masks.clear();
        matches.clear();
        // The closure before an unknown byte, found with the row (it does
        // not match, or the row would be `MATCH`).
        closures.resize(closures.len().max(a), 0);
        for (to, from) in closures[..a].iter_mut().zip(rows.pending.drain(..a)) {
            *to = from;
        }
        masks.push(ex.unknown[p]);
        matches.push(false);
        steps.clear();
        step_rows.clear();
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
                let closure = &closures[m * a..(m + 1) * a];
                let accept = &ex.accept[c * a..(c + 1) * a];
                let (mut fired, mut tabled) = (false, false);
                for (w, (&live, &acc)) in closure.iter().zip(accept).enumerate() {
                    step[w] = live & acc;
                    fired |= step[w] != 0;
                    tabled |= step[w] & ex.tables[w] != 0;
                }
                let prev = ex.prev_class[ex.reps[c] as usize];
                ex.work.set(ex.work.get() + a as u64);
                if !fired {
                    let row = &mut empty_rows[usize::from(prev)];
                    if *row == UNSEEN {
                        key.fill(0);
                        key[a] = u64::from(prev);
                        *row = rows.row(&ex, &key, limits)?;
                    }
                    *row
                } else {
                    step[a] = u64::from(prev);
                    step[a + 1] = if tabled { ex.table_class[c] } else { u64::MAX };
                    ex.work.set(ex.work.get() + 2);
                    match steps.intern(&step) {
                        (i, false) => step_rows[i],
                        (_, true) => {
                            key.fill(0);
                            ex.consume(closure, c, &mut key[..a]);
                            if let Some(sim) = &sim {
                                sim.prune(&ex, &mut key[..a], &mut seen);
                            }
                            key[a] = u64::from(prev);
                            let row = rows.row(&ex, &key, limits)?;
                            step_rows.push(row);
                            row
                        }
                    }
                }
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
    let initial: Vec<u32> = finals.iter().map(|&f| u32::from(!f)).collect();
    minimise_from(next, stride, &initial, 2)
}

/// No transition, in the automaton of [`minimise_from`].
pub(crate) const NO_STEP: u32 = u32::MAX;

/// [`minimise`] from any first partition: `initial[state]`, below `kinds`,
/// is what tells states apart before any step.  A transition may be
/// [`NO_STEP`] if the states of the same kind have none on that class
/// either: then the classes without one tell no states apart that
/// `initial` does not, and are left out.  The numbers of the blocks are
/// arbitrary: only which states share one is meant.
pub(crate) fn minimise_from(
    next: &[u32],
    stride: usize,
    initial: &[u32],
    kinds: usize,
) -> (Vec<u32>, usize) {
    let n = initial.len();
    debug_assert_eq!(next.len(), n * stride);
    if cfg!(debug_assertions) {
        // The classes without a transition, by the first state of each kind.
        let mut first_of_kind = vec![usize::MAX; kinds];
        for (s, &kind) in initial.iter().enumerate() {
            let first = &mut first_of_kind[kind as usize];
            if *first == usize::MAX {
                *first = s;
            }
            let row = |s: usize| {
                next[s * stride..(s + 1) * stride]
                    .iter()
                    .map(|&t| t == NO_STEP)
            };
            assert!(
                row(*first).eq(row(s)),
                "states {first} and {s} of kind {kind} lack different transitions"
            );
        }
    }
    // Predecessors of each state on each class, `[state * stride + class]`,
    // in increasing order: the ends of the lists counted first, then each
    // list filled from its end, the states taken from the last.
    let mut pred_off = vec![0u32; n * stride + 1];
    for s in 0..n {
        for (c, &t) in next[s * stride..(s + 1) * stride].iter().enumerate() {
            if t != NO_STEP {
                pred_off[t as usize * stride + c] += 1;
            }
        }
    }
    for i in 0..n * stride {
        pred_off[i + 1] += pred_off[i];
    }
    let mut preds = vec![0u32; pred_off[n * stride] as usize];
    for s in (0..n).rev() {
        for (c, &t) in next[s * stride..(s + 1) * stride].iter().enumerate() {
            if t != NO_STEP {
                let at = &mut pred_off[t as usize * stride + c];
                *at -= 1;
                preds[*at as usize] = s as u32;
            }
        }
    }

    // The partition: the states of block `b` are `elems[first[b]..end[b]]`,
    // those marked in the current round first.  At first a block per kind
    // that some state has.
    let mut sizes = vec![0u32; kinds];
    for &kind in initial {
        sizes[kind as usize] += 1;
    }
    let mut block_of_kind = vec![0u32; kinds];
    let (mut first, mut end): (Vec<u32>, Vec<u32>) = (Vec::new(), Vec::new());
    let mut at = 0;
    for (kind, &size) in sizes.iter().enumerate() {
        if size != 0 {
            block_of_kind[kind] = first.len() as u32;
            first.push(at);
            end.push(at);
            at += size;
        }
    }
    let mut block: Vec<u32> = initial
        .iter()
        .map(|&kind| block_of_kind[kind as usize])
        .collect();
    let mut elems = vec![0u32; n];
    let mut loc = vec![0u32; n];
    for (s, &b) in block.iter().enumerate() {
        loc[s] = end[b as usize];
        elems[end[b as usize] as usize] = s as u32;
        end[b as usize] += 1;
    }
    if first.len() <= 1 {
        // One block: nothing tells any two states apart.
        return (vec![0; n], usize::from(n > 0));
    }
    let mut marked = vec![0u32; first.len()];
    let mut waiting: Vec<u32> = (0..first.len() as u32).collect();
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
    if limits.general || has_counters(plan) {
        let ex = Explorer::new(states, classes, byte_tables, plan);
        return counted::build(&ex, limits).map(Box::new);
    }
    let raw = explore(states, classes, byte_tables, plan, limits)?;
    let (block, blocks) = minimise(&raw.next, raw.stride, &raw.finals);
    table(&raw, &block, blocks, limits).map(Box::new)
}

/// The counted construction of `plan`, with the work it did: also when it
/// is rejected.
#[cfg(test)]
pub(crate) fn build_counting_work(
    states: &[State],
    classes: &[ByteClassBits],
    byte_tables: &[ByteMap],
    plan: &GroupedNfaPlan,
    limits: &CompiledLimits,
) -> (Result<CompiledPlan, CompiledRejection>, u64) {
    let ex = Explorer::new(states, classes, byte_tables, plan);
    let result = counted::build(&ex, limits);
    (result, ex.work.get())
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

    // Scan states ([`scans_of`]).  They get the
    // ids after `DEAD`, so that one comparison tells a state that needs
    // more than a table step.
    let needles_of = scans_of(
        blocks,
        &raw.classes,
        &|from, c| walked[from * k + c] as usize,
        &|state| state >= 2,
    );
    let mut id_of = vec![0u16; blocks];
    let mut order: Vec<usize> = vec![MATCH as usize, DEAD as usize];
    order.extend((2..blocks).filter(|&s| matches!(needles_of[s], Some((_, None)))));
    let lone_end = order.len() as u16;
    order.extend((2..blocks).filter(|&s| matches!(needles_of[s], Some((_, Some(_))))));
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
    let (needles, pairs) = scan_arrays(&order[2..scan_end as usize], &needles_of);
    let plan = CompiledPlan {
        classes: raw.classes,
        stride: k,
        shift,
        next: next.into_boxed_slice(),
        finals: finals.into_boxed_slice(),
        scan_end,
        lone_end,
        reg_end: scan_end,
        needles,
        pairs,
        start: id_of[start as usize],
        raw_states: raw.explored,
        work: raw.work,
        counted: None,
    };
    #[cfg(test)]
    plan.check_scans();
    Ok(plan)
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

/// One stream on the compiled control variant: a state id, with a block
/// of a size fixed by the pattern when it counts repetitions, and nothing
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
    /// The rows of the raw nodes inside counted scopes: as many words as
    /// the plan says, none for a pattern whose control needs no count.
    registers: Box<[u64]>,
}

impl CompiledStream {
    /// A fresh stream for `regex`, which must have been compiled with
    /// [`RegexConfig::compiled_control`](crate::RegexConfig::compiled_control)
    /// and admitted.
    pub fn new(regex: &Regex) -> Result<Self, CompiledControlError> {
        Ok(Self::with_plan(regex.id, regex.compiled_plan()?))
    }

    /// A fresh stream on `plan`, the plan of the regex of id `regex_id`.
    fn with_plan(regex_id: u64, plan: &CompiledPlan) -> Self {
        Self {
            regex_id,
            state: plan.start,
            finished: false,
            registers: vec![0; plan.register_words()].into_boxed_slice(),
        }
    }

    /// Return to the state of a fresh stream.
    pub fn reset(&mut self, regex: &Regex) {
        self.state = self.plan(regex).start;
        self.finished = false;
        self.registers.fill(0);
    }

    /// Feed the next bytes of the input.
    pub fn chunk(&mut self, regex: &Regex, input: &[u8]) {
        let plan = self.plan(regex);
        self.chunk_on(plan, input);
    }

    /// A fresh stream on `plan`, whatever regex it is of (tests).
    #[cfg(test)]
    pub(crate) fn on(plan: &CompiledPlan) -> Self {
        Self::with_plan(0, plan)
    }

    #[inline]
    pub(crate) fn chunk_on(&mut self, plan: &CompiledPlan, input: &[u8]) {
        assert!(!self.finished, "chunk on a finished stream: reset it first");
        if self.state <= DEAD {
            // Decided: no byte changes it, and a caller may feed many
            // more chunks.
            return;
        }
        // The tests for register states and for shared scans are hoisted
        // out of the loop: a plan without them runs a loop that does not
        // know of them.  So is the search of a plan with one scan state,
        // tested for only where there can be one: not with shared scans.
        match (
            plan.reg_end != plan.scan_end,
            plan.lone_end != plan.scan_end,
        ) {
            (false, false) => match plan.only_scan() {
                Some(needles) => self.chunk_only_scan::<false>(plan, input, needles),
                None => self.chunk_in::<false, false, _>(plan, input, AnyScan),
            },
            (false, true) => self.chunk_in::<false, true, _>(plan, input, AnyScan),
            (true, false) => match plan.only_scan() {
                Some(needles) => self.chunk_only_scan::<true>(plan, input, needles),
                None => self.chunk_in::<true, false, _>(plan, input, AnyScan),
            },
            (true, true) => self.chunk_in::<true, true, _>(plan, input, AnyScan),
        }
    }

    /// [`chunk_on`](Self::chunk_on) for a plan whose one scan state, not
    /// shared, looks for `needles` ([`OnlyScan`]), with register states
    /// (`COUNTED`) or without.
    #[inline(always)]
    fn chunk_only_scan<const COUNTED: bool>(
        &mut self,
        plan: &CompiledPlan,
        input: &[u8],
        needles: &Needles,
    ) {
        match *needles {
            Needles::Bytes([1, a, ..]) => self.chunk_in::<COUNTED, false, _>(
                plan,
                input,
                OnlyScan(move |h: &[u8]| memchr::memchr(a, h)),
            ),
            Needles::Bytes([2, a, b, _]) => self.chunk_in::<COUNTED, false, _>(
                plan,
                input,
                OnlyScan(move |h: &[u8]| memchr::memchr2(a, b, h)),
            ),
            Needles::Bytes([_, a, b, c]) => self.chunk_in::<COUNTED, false, _>(
                plan,
                input,
                OnlyScan(move |h: &[u8]| memchr::memchr3(a, b, c, h)),
            ),
            Needles::Range(lo, hi) => self.chunk_in::<COUNTED, false, _>(
                plan,
                input,
                OnlyScan(move |h: &[u8]| memrange(lo, hi, h)),
            ),
            Needles::Class(ref table, ..) => self.chunk_in::<COUNTED, false, _>(
                plan,
                input,
                OnlyScan(move |h: &[u8]| memclass(table, h)),
            ),
            // Never the needles of a scan state, whose bytes are looked
            // for as they are: the loop that looks needles up takes any.
            Needles::NotRange(..) | Needles::NotClass(..) => {
                self.chunk_in::<COUNTED, false, _>(plan, input, AnyScan);
            }
        }
    }

    /// [`chunk_on`](Self::chunk_on) for a plan with register states
    /// (`COUNTED`) or without, with shared scans (`SHARED`) or without,
    /// and the scan states' bytes looked for by `search`.
    // Each a function of its own: inlined into one caller, the loops
    // share its registers, and the one without register states is slower
    // for the others' sake.
    #[inline(never)]
    fn chunk_in<const COUNTED: bool, const SHARED: bool, S: ScanSearch>(
        &mut self,
        plan: &CompiledPlan,
        input: &[u8],
        search: S,
    ) {
        let (next, classes, shift) = (&*plan.next, &plan.classes, plan.shift);
        // States as the table holds them: shifted to their row's index.
        let dead_end = (u32::from(DEAD) + 1) << shift;
        let scan_end = u32::from(plan.scan_end) << shift;
        let lone_end = u32::from(plan.lone_end) << shift;
        // Below this a state needs more than a table step.
        let special_end = if COUNTED {
            u32::from(plan.reg_end) << shift
        } else {
            scan_end
        };
        let mut at = u32::from(self.state) << shift;
        let n = input.len();
        let mut i = 0;
        // Scans in a row that found their byte near, in the low
        // `NEAR_BITS` bits; above them, the pauses since a scan paid.
        // One variable, so that a scan that pays resets both with the
        // one store it had.
        const NEAR_BITS: u32 = 8;
        const PAUSES_MOST: u32 = (SCAN_PAUSE_MOST / SCAN_PAUSE).trailing_zeros();
        let mut near: u32 = 0;
        // The scan state searched last, and its needles.
        let mut scanned = u32::MAX;
        let mut needles = &Needles::Bytes([1, 0, 0, 0]);
        while i < n {
            if at < special_end {
                if at < dead_end {
                    break;
                }
                if COUNTED && at >= scan_end {
                    (at, i) = plan.register_steps(at, &mut self.registers, input, i);
                    continue;
                }
                if n - i >= SCAN_MIN && near & ((1 << NEAR_BITS) - 1) < SCAN_NEAR {
                    // A scan state: before one of its bytes the stream
                    // only moves among the states that share the scan.
                    let mut close = SCAN_CLOSE;
                    let rest = &input[i..];
                    // The needles are looked up here, not in `AnyScan`:
                    // written there, the same steps came out with the
                    // blocks after the searches in another order, and a
                    // plan with two scan states for a byte each was 3 %
                    // slower.
                    let found = match search.built_in(rest) {
                        Some(found) => found,
                        None => {
                            if at != scanned {
                                scanned = at;
                                needles = needles_of(plan, (at >> shift) as usize);
                                close = SCAN_CLOSE_OTHER;
                            }
                            needles.find(rest)
                        }
                    };
                    let mut found = found.unwrap_or(rest.len());
                    if SHARED && at >= lone_end && found > 0 {
                        // A scan shared by several states: the last byte
                        // passed says which of them this is, and with the
                        // byte found whether the stream may leave them.
                        let before = rest[found - 1];
                        if found < rest.len() && !plan.pair_leaves(at, before, rest[found]) {
                            (at, found) = plan.pair_scan(at, rest, found);
                        } else {
                            at = next[at as usize + classes[before as usize] as usize];
                        }
                    }
                    near = if found < close { near + 1 } else { 0 };
                    i += found;
                } else {
                    // Too little left to scan, or the bytes awaited are
                    // frequent here: table steps without regard for scan
                    // states, for a while.  Then two scans that do not
                    // pay are enough to pause again: two and not one, so
                    // that an input with one of the bytes right after
                    // each pause (lines of that length) is scanned again.
                    // A pause after a pause is twice as long.
                    let pauses = near >> NEAR_BITS;
                    let end = n.min(i + (SCAN_PAUSE << pauses));
                    near = (pauses + 1).min(PAUSES_MOST) << NEAR_BITS | (SCAN_NEAR - 2);
                    while i < end {
                        let column = &next[classes[input[i] as usize] as usize..];
                        at = column[at as usize];
                        i += 1;
                        if at < dead_end || (COUNTED && at >= scan_end && at < special_end) {
                            break;
                        }
                    }
                    continue;
                }
            }
            // Table steps, until a state needs more.  The column of the
            // byte's class first, from the byte alone, then the state in
            // it: each step then waits for its load only.  Indexed with
            // the sum of the two, it also waited for the addition and a
            // copy of the state, 7 cycles a byte instead of 5.
            while i < n {
                let column = &next[classes[input[i] as usize] as usize..];
                at = column[at as usize];
                i += 1;
                if at < special_end {
                    break;
                }
            }
        }
        if COUNTED && at >= scan_end && at < special_end && plan.certain(at, &mut self.registers) {
            // Matched whatever follows: known between chunks as the
            // grouped stream knows it.
            at = u32::from(MATCH) << shift;
        }
        self.state = (at >> shift) as u16;
    }

    /// Signal end of input and return the final result.
    pub fn finish(&mut self, regex: &Regex) -> bool {
        let plan = self.plan(regex);
        self.finish_on(plan)
    }

    pub(crate) fn finish_on(&mut self, plan: &CompiledPlan) -> bool {
        assert!(
            !self.finished,
            "finish on a finished stream: reset it first"
        );
        self.finished = true;
        if plan.is_final(self.state)
            || plan
                .counted
                .as_ref()
                .is_some_and(|c| c.is_final(self.state, &mut self.registers))
        {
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
        size_of::<Self>() + self.registers.len() * size_of::<u64>()
    }

    /// The state and the registers (tests).
    #[cfg(test)]
    pub(crate) fn parts(&self) -> (u16, &[u64]) {
        (self.state, &self.registers)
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
        if !self.registers.is_empty() {
            write!(f, " registers={:x?}", self.registers)?;
        }
        if self.finished {
            write!(f, " finished")?;
        }
        Ok(())
    }
}

/// A compiled control stream bound to the regex it runs with: what
/// [`AnyMatcher`](crate::AnyMatcher) holds for this variant.  Made by
/// [`MatcherMemory::matcher_compiled`](crate::MatcherMemory::matcher_compiled).
pub struct CompiledMatcher<'a> {
    /// The plan of the regex, looked up once instead of at every chunk.
    plan: &'a CompiledPlan,
    stream: CompiledStream,
}

impl<'a> CompiledMatcher<'a> {
    /// A matcher on a fresh stream for `regex`.
    pub(crate) fn new(regex: &'a Regex) -> Result<Self, CompiledControlError> {
        let plan = regex.compiled_plan()?;
        Ok(Self {
            plan,
            stream: CompiledStream::with_plan(regex.id, plan),
        })
    }

    /// Feed the next bytes of the input.
    // Out of line: `AnyMatcher::chunk` stays a thin dispatcher (see there).
    #[inline(never)]
    pub fn chunk(&mut self, input: &[u8]) {
        self.stream.chunk_on(self.plan, input);
    }

    /// Signal end of input and return the final result.
    // Out of line: `AnyMatcher::finish` stays a thin dispatcher (see there).
    #[inline(never)]
    pub fn finish(mut self) -> bool {
        self.stream.finish_on(self.plan)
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

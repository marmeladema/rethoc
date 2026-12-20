//! Counted scopes of the compiled control (milestones C4 and C5 of
//! `plans/compiled-control.md`).
//!
//! With counters, a raw state of the grouped NFA is more than a set of
//! nodes: the rows of the nodes inside a counted scope hold counts.  The
//! construction determinises the set and leaves the counts where they
//! are.  A *control state* is the set of live raw nodes and the
//! previous-byte class; a *register* is the row of a raw node inside a
//! scope, kept in the stream: the row the grouped stream would hold, or
//! one count of it where one count says as much (below).
//!
//! A step of a control state on a byte class is found by running the
//! grouped step on symbols instead of rows:
//!
//! - every row of the closure is a union of *terms*: a register, a seed
//!   (count 0, from a `CounterInstance`), or the continuing counts of an
//!   increment of this step;
//! - an increment (*shift*) takes the union of some registers.  What it
//!   reports, whether a count continues and whether one breaks, is not
//!   known before the stream runs: the step is explored once for every
//!   combination of reports that the bounds allow, and each has its own
//!   next state and its own assignments to the registers;
//! - no shift takes a seed or another shift's result (a counted body
//!   consumes a byte): the shifts of a step are the same whatever they
//!   report.  The construction checks it, and rejects the plan otherwise.
//!
//! So a transition is either plain (a next state) or an *action*: its
//! shifts, and for each combination of their reports a next state and the
//! registers to assign, all of them from the registers before the step.
//! Whether a state is final, and whether it has matched whatever follows
//! (*certain*), can depend on the registers in the same way: these are
//! *probes*, actions that assign nothing and lead to `MATCH` or `DEAD`.
//!
//! States are merged when they have the same actions and lead to merged
//! states: safe, and not a minimal form (none is known for automata with
//! registers).
//!
//! # Registers of one count
//!
//! After the exploration, [`relayout`] chooses per counter how its
//! registers hold their counts: the smallest count ([`LEAST`]), the
//! largest ([`MOST`]), or all of them, a bit each ([`BITS`]).  One count
//! is kept only where it says what every increment reports and what the
//! count kept of the next row is, so the control found by the exploration
//! stands, and only the registers and the code of the actions change.
//!
//! # Runs
//!
//! A register state that the bytes of some classes keep, by an action
//! that only counts one register up, has a [`Run`]: after such a byte the
//! stream looks for the next byte of the other classes, no further than
//! the count allows, and adds the distance to the count.

use ahash::{AHashMap as HashMap, AHashSet as HashSet};

use super::super::exact::increment;
use super::super::{Increment, Op, Row, Scope, Succ};
#[cfg(test)]
use super::has;
use super::{
    CompiledLimits, CompiledPlan, CompiledRejection, DEAD, Explorer, Interner, MATCH, NO_STEP,
    Needles, Sim, minimise_from, ones, scan_arrays, scans_of, set,
};
use crate::StateIdx;

/// An entry of a register state's row with this bit is an action; the
/// others are next states.
const ACTION: u32 = 1 << 31;
/// No probe.
const NONE: u32 = u32::MAX;
/// A term below this is a register (its first word); with this bit, a
/// seed; with [`CONT`], what a shift lets continue (its number while the
/// step is explored, its first word among the shift results in the code).
const SEED: u32 = 1 << 30;
const CONT: u32 = 1 << 31;

/// A first place and a length (in the code, among the shifts), or a pair
/// of that shape.
type Span = (u32, u32);

/// What an increment of a nonempty row can report, as (some count
/// continues, some count breaks), by its bounds.
pub(super) fn outcomes(inc: Increment) -> &'static [(bool, bool)] {
    match inc {
        Increment::Finite { max: 1, .. } => &[(false, true)],
        Increment::Finite { min, .. } if min <= 1 => &[(false, true), (true, true)],
        Increment::Finite { .. } => &[(true, false), (false, true), (true, true)],
        Increment::Saturating { min } if min <= 1 => &[(true, true)],
        Increment::Saturating { .. } => &[(true, false), (true, true)],
    }
}

/// How a register holds the counts of its row: a bit a count, as the
/// grouped stream does.
pub(super) const BITS: u8 = 0;
/// One word: the smallest count of the row plus one (0: none).  Exact for
/// a scope whose every incremented count breaks (`min <= 1`): the smallest
/// count continues the longest, and nothing else is asked of the others.
pub(super) const LEAST: u8 = 1;
/// One word: the largest count of the row plus one (0: none).  Exact when
/// a row never holds two counts, when counts saturate (`{min,}`: the
/// largest reaches `min` first and stays), and when every break is a
/// match (no state before the match then holds a count that breaks, and
/// below that the largest count says all that an increment reports).
pub(super) const MOST: u8 = 2;

/// The most shifts of an action, and the most registers one assigns, for
/// the short way of running it.
const SMALL_SHIFTS: usize = 8;
const SMALL_ASSIGNS: usize = 16;

/// In the words of an assignment: where the kind of its register is.
const KIND_SHIFT: u32 = 30;
const WORDS: u32 = (1 << KIND_SHIFT) - 1;

/// Two registers of one word into one.
#[inline(always)]
fn join(kind: u8, a: u64, b: u64) -> u64 {
    if kind == LEAST {
        // 0 is no count: the smallest of those there are.
        a.wrapping_sub(1).min(b.wrapping_sub(1)).wrapping_add(1)
    } else {
        a.max(b)
    }
}

/// The increment of the one count `v - 1`: the register of what
/// continues, whether it does, and whether the count breaks.
#[inline(always)]
fn count_up(v: u64, inc: Increment) -> (u64, bool, bool) {
    debug_assert_ne!(v, 0, "an increment of an empty row");
    match inc {
        Increment::Finite { min, max } => (v + 1, v < u64::from(max), v >= u64::from(min)),
        Increment::Saturating { min } => {
            let t = v.min(u64::from(min));
            (t + 1, true, t == u64::from(min))
        }
    }
}

// ---------------------------------------------------------------------------
// The table's side for register states
// ---------------------------------------------------------------------------

/// An increment of an action: of the union of the registers `srcs`.
#[derive(Clone, Copy, Debug)]
struct Shift {
    inc: Increment,
    /// How the registers of its scope hold their counts.
    kind: u8,
    /// Words of the registers of its scope.
    words: u16,
    /// First word of what continues, among the shift results of a step.
    cont: u16,
    /// The registers it takes, in `code`.
    srcs: (u32, u32),
    /// Place of each report (bit 0: continues, bit 1: breaks) among those
    /// the bounds allow, or `u8::MAX`.
    local: [u8; 4],
    /// Reports the bounds allow.
    radix: u8,
}

/// A transition that reads or writes registers: `shifts`, then the
/// [`Out`] at `outs` plus the number of the combination of their reports.
#[derive(Clone, Copy, Debug)]
struct Action {
    shifts: (u32, u32),
    outs: u32,
}

/// A register state of which most bytes only count one register up and
/// stay: the stream looks for the next of the other bytes (`needles`)
/// and adds how far it is to the count, as far as the count allows.
#[derive(Clone, Copy, Debug)]
struct Run {
    /// `None`: every byte counts up.
    needles: Option<Needles>,
    /// The register counted up, how it holds its counts and its words.
    reg: u32,
    kind: u8,
    words: u16,
    inc: Increment,
    /// Whether the state is kept while the count is below `min`, and
    /// while it is at or above it.
    below: bool,
    above: bool,
}

/// What an action does for one combination of reports.
#[derive(Clone, Copy, Debug)]
struct Out {
    /// The next state, shifted to its row's index.
    next: u32,
    /// The assignments, in `code`: for each register assigned, its first
    /// word, its words, the number of its terms and the terms.
    code: (u32, u32),
}

/// The part of a plan with counted scopes that the table of plain states
/// does not hold.
pub(super) struct Counted {
    /// Words of the registers of a stream.
    register_words: usize,
    /// The registers that are one count ([`LEAST`], [`MOST`]).
    counts: usize,
    /// Whether the actions fit [`run_counts`](Self::run_counts).
    small: bool,
    /// For each register state, its place in `runs` or `u16::MAX`.
    run_of: Box<[u16]>,
    runs: Box<[Run]>,
    /// `acts[((state - scan_end) << shift) + class]` for a register state:
    /// a next state shifted to its row's index, or [`ACTION`] and an
    /// action.
    acts: Box<[u32]>,
    /// For each register state, its certain probe or [`NONE`].
    certain: Box<[u32]>,
    /// The states whose being final depends on the registers, in order,
    /// and their probes.
    final_probes: Box<[(u16, u32)]>,
    actions: Box<[Action]>,
    outs: Box<[Out]>,
    shifts: Box<[Shift]>,
    code: Box<[u32]>,
    /// The live set of each state and the register of each node, when the
    /// states were not merged: for checking against the grouped stream.
    #[cfg(test)]
    pub(super) layout: Option<Layout>,
}

/// What a state stands for (tests).
#[cfg(test)]
pub(crate) struct Layout {
    /// Words of a set of nodes.
    pub(crate) a: usize,
    /// For each state, its live raw nodes (`a` words); empty for `MATCH`
    /// and `DEAD`.
    pub(crate) sets: Vec<u64>,
    /// First register word of each node, or `u32::MAX`.
    pub(crate) reg_of: Vec<u32>,
    /// How the register of each node holds its counts: 0 a bit a count,
    /// 1 the smallest plus one, 2 the largest plus one.
    pub(crate) kinds: Vec<u8>,
}

impl Counted {
    pub(super) fn register_words(&self) -> usize {
        self.register_words
    }

    /// The registers that hold one count instead of a row.
    pub(super) fn counts(&self) -> usize {
        self.counts
    }

    pub(super) fn actions(&self) -> usize {
        self.actions.len()
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + (self.acts.len() + self.certain.len() + self.code.len()) * size_of::<u32>()
            + self.final_probes.len() * size_of::<(u16, u32)>()
            + self.actions.len() * size_of::<Action>()
            + self.outs.len() * size_of::<Out>()
            + self.shifts.len() * size_of::<Shift>()
            + self.run_of.len() * size_of::<u16>()
            + self.runs.len() * size_of::<Run>()
    }

    /// The entry of the register state at `row` (its place among the
    /// register states, shifted) on `class`.
    #[inline]
    pub(super) fn entry(&self, row: usize, class: usize) -> u32 {
        self.acts[row + class]
    }

    /// Step by the entry `entry` of a register state.
    #[inline]
    pub(super) fn step(&self, entry: u32, registers: &mut [u64]) -> u32 {
        if entry & ACTION == 0 {
            entry
        } else {
            self.run(entry & !ACTION, registers)
        }
    }

    /// States with a [`Run`].
    pub(super) fn runs(&self) -> usize {
        self.runs.len()
    }

    /// In register state `index`, which the last byte kept: how many of
    /// the next bytes of `input` keep it too and only count its register
    /// up, the register counted up by as many.  0 when the state has no
    /// [`Run`].
    #[inline]
    pub(super) fn run_ahead(&self, index: usize, registers: &mut [u64], input: &[u8]) -> usize {
        let at = self.run_of[index];
        if at == u16::MAX {
            return 0;
        }
        let run = &self.runs[at as usize];
        if run.kind == BITS {
            return Self::run_row(run, registers, input);
        }
        let v = registers[run.reg as usize];
        let (min, max) = match run.inc {
            Increment::Finite { min, max } => (u64::from(min), u64::from(max)),
            Increment::Saturating { min } => (u64::from(min), u64::MAX),
        };
        // How many more increments report what this one did.
        let bound = if v < min {
            if !run.below {
                return 0;
            }
            min - v
        } else if v < max {
            if !run.above {
                return 0;
            }
            max - v
        } else {
            return 0;
        };
        let window = &input[..input
            .len()
            .min(usize::try_from(bound).unwrap_or(usize::MAX))];
        let k = run
            .needles
            .as_ref()
            .and_then(|needles| needles.find(window))
            .unwrap_or(window.len());
        registers[run.reg as usize] = match run.inc {
            Increment::Finite { .. } => v + k as u64,
            // Counts stay at `min`.
            Increment::Saturating { .. } if k == 0 => v,
            Increment::Saturating { .. } => (v + k as u64).min(min + 1),
        };
        k
    }

    /// [`run_ahead`](Self::run_ahead) for a register that is a row.
    #[inline(never)]
    fn run_row(run: &Run, registers: &mut [u64], input: &[u8]) -> usize {
        let Increment::Finite { min, max } = run.inc else {
            unreachable!("no run for a row whose counts saturate")
        };
        let (min, max) = (min as usize, max as usize);
        let w = usize::from(run.words);
        let row = &mut registers[run.reg as usize..run.reg as usize + w];
        let (Some(first), Some(last)) = (
            row.iter().position(|&x| x != 0),
            row.iter().rposition(|&x| x != 0),
        ) else {
            return 0;
        };
        let lo = first * 64 + row[first].trailing_zeros() as usize;
        let hi = last * 64 + 63 - row[last].leading_zeros() as usize;
        // How many more increments surely report what this one did.  The
        // counts lie below `max`; the largest breaks from `min - 1` on
        // and until it has reached `max`, the smallest continues below
        // `max - 1`.
        let bound = if hi + 1 < min {
            if !run.below {
                return 0;
            }
            min - 1 - hi
        } else {
            if !run.above {
                return 0;
            }
            (max - hi).min(max - 1 - lo)
        };
        let window = &input[..input.len().min(bound)];
        let k = run
            .needles
            .as_ref()
            .and_then(|needles| needles.find(window))
            .unwrap_or(window.len());
        if k == 0 {
            return 0;
        }
        // The counts, `k` higher: those that reached `max` are gone.
        let (words, bits) = (k / 64, k % 64);
        for i in (0..w).rev() {
            let mut x = if i >= words {
                row[i - words] << bits
            } else {
                0
            };
            if bits != 0 && i > words {
                x |= row[i - words - 1] >> (64 - bits);
            }
            row[i] = x;
        }
        for (i, x) in row.iter_mut().enumerate() {
            if max <= i * 64 {
                *x = 0;
            } else if max < (i + 1) * 64 {
                *x &= (1u64 << (max - i * 64)) - 1;
            }
        }
        k
    }

    /// The certain probe of register state `index`: whether the stream
    /// has matched whatever follows.
    #[inline]
    pub(super) fn certain(&self, index: usize, registers: &mut [u64]) -> bool {
        let probe = self.certain[index];
        probe != NONE && self.run(probe, registers) == u32::from(MATCH)
    }

    /// Whether finishing in `state`, which no flag says is final, is a
    /// match.
    pub(super) fn is_final(&self, state: u16, registers: &mut [u64]) -> bool {
        match self.final_probes.binary_search_by_key(&state, |p| p.0) {
            Ok(i) => self.run(self.final_probes[i].1, registers) == u32::from(MATCH),
            Err(_) => false,
        }
    }

    /// Run `action` on `registers` and return the next state.
    #[inline]
    fn run(&self, action: u32, registers: &mut [u64]) -> u32 {
        if self.small {
            self.run_counts(action, registers)
        } else {
            self.run_rows(action, registers)
        }
    }

    /// [`run`](Self::run) when every register is one count, no action has
    /// more than [`SMALL_SHIFTS`] shifts and none assigns more than
    /// [`SMALL_ASSIGNS`] registers.
    #[inline]
    fn run_counts(&self, action: u32, registers: &mut [u64]) -> u32 {
        let action = self.actions[action as usize];
        let mut conts = [0u64; SMALL_SHIFTS];
        let (mut index, mut radix) = (0usize, 1usize);
        let (start, len) = (action.shifts.0 as usize, action.shifts.1 as usize);
        // A shift's result is one word: its place is its number.
        for (shift, cont) in self.shifts[start..start + len].iter().zip(&mut conts) {
            let srcs = &self.code[shift.srcs.0 as usize..(shift.srcs.0 + shift.srcs.1) as usize];
            let mut v = registers[srcs[0] as usize];
            for &src in &srcs[1..] {
                v = join(shift.kind, v, registers[src as usize]);
            }
            let (next, continues, breaks) = count_up(v, shift.inc);
            *cont = next;
            let local = shift.local[usize::from(continues) | usize::from(breaks) << 1];
            assert!(
                local != u8::MAX,
                "an increment reported what its bounds exclude"
            );
            index += usize::from(local) * radix;
            radix *= usize::from(shift.radix);
        }
        let out = self.outs[action.outs as usize + index];
        let code = &self.code[out.code.0 as usize..(out.code.0 + out.code.1) as usize];
        // All assignments read the registers as they were.
        let mut new = [0u64; SMALL_ASSIGNS];
        let (mut pc, mut k) = (0, 0);
        while pc < code.len() {
            let n = code[pc + 2] as usize;
            let kind = (code[pc + 1] >> KIND_SHIFT) as u8;
            let mut acc = 0;
            for &term in &code[pc + 3..pc + 3 + n] {
                let from = if term & CONT != 0 {
                    conts[(term & !CONT) as usize]
                } else if term & SEED != 0 {
                    1
                } else {
                    registers[term as usize]
                };
                acc = join(kind, acc, from);
            }
            new[k] = acc;
            k += 1;
            pc += 3 + n;
        }
        let (mut pc, mut k) = (0, 0);
        while pc < code.len() {
            registers[code[pc] as usize] = new[k];
            k += 1;
            pc += 3 + code[pc + 2] as usize;
        }
        out.next
    }

    /// [`run`](Self::run) with registers that are rows.
    #[inline]
    fn run_rows(&self, action: u32, registers: &mut [u64]) -> u32 {
        // The temporaries are on the stack, sized by the registers: each
        // size is a function of its own, so that few registers do not pay
        // for the frame of many.
        match self.register_words {
            0..=4 => self.run_in::<4>(action, registers),
            5..=16 => self.run_in::<16>(action, registers),
            _ => self.run_in::<MAX_REGISTER_WORDS>(action, registers),
        }
    }

    #[inline(never)]
    fn run_in<const N: usize>(&self, action: u32, registers: &mut [u64]) -> u32 {
        let action = self.actions[action as usize];
        // What each shift lets continue; a shift's source and result.
        let mut conts = [0u64; N];
        let mut scratch = [[0u64; N]; 2];
        let (mut index, mut radix) = (0usize, 1usize);
        let (start, len) = (action.shifts.0 as usize, action.shifts.1 as usize);
        for shift in &self.shifts[start..start + len] {
            let w = shift.words as usize;
            let srcs = &self.code[shift.srcs.0 as usize..(shift.srcs.0 + shift.srcs.1) as usize];
            let at = shift.cont as usize;
            let (cont, brk) = if shift.kind != BITS {
                let mut v = 0;
                for &src in srcs {
                    v = join(shift.kind, v, registers[src as usize]);
                }
                let (next, cont, brk) = count_up(v, shift.inc);
                conts[at] = next;
                (cont, brk)
            } else {
                let scratch = scratch.as_flattened_mut();
                scratch[..2 * w].fill(0);
                for &src in srcs {
                    for i in 0..w {
                        scratch[i] |= registers[src as usize + i];
                    }
                }
                let (src, out) = (
                    Row {
                        off: 0,
                        words: w as u32,
                    },
                    Row {
                        off: w as u32,
                        words: w as u32,
                    },
                );
                let (cont, brk) = increment(scratch, src, out, shift.inc);
                conts[at..at + w].copy_from_slice(&scratch[w..2 * w]);
                (cont, brk)
            };
            let local = shift.local[usize::from(cont) | usize::from(brk) << 1];
            assert!(
                local != u8::MAX,
                "an increment reported what its bounds exclude"
            );
            index += usize::from(local) * radix;
            radix *= usize::from(shift.radix);
        }
        let out = self.outs[action.outs as usize + index];
        let code = &self.code[out.code.0 as usize..(out.code.0 + out.code.1) as usize];
        if !code.is_empty() {
            // All assignments read the registers as they were.
            let mut new = [0u64; N];
            let mut pc = 0;
            while pc < code.len() {
                let (dst, w, n) = (
                    code[pc] as usize,
                    (code[pc + 1] & WORDS) as usize,
                    code[pc + 2] as usize,
                );
                let kind = (code[pc + 1] >> KIND_SHIFT) as u8;
                for &term in &code[pc + 3..pc + 3 + n] {
                    if kind != BITS {
                        // A seed is the count 0.
                        let from = if term & CONT != 0 {
                            conts[(term & !CONT) as usize]
                        } else if term & SEED != 0 {
                            1
                        } else {
                            registers[term as usize]
                        };
                        new[dst] = join(kind, new[dst], from);
                    } else if term & CONT != 0 {
                        let at = (term & !CONT) as usize;
                        for i in 0..w {
                            new[dst + i] |= conts[at + i];
                        }
                    } else if term & SEED != 0 {
                        new[dst] |= 1;
                    } else {
                        for i in 0..w {
                            new[dst + i] |= registers[term as usize + i];
                        }
                    }
                }
                pc += 3 + n;
            }
            let mut pc = 0;
            while pc < code.len() {
                let (dst, w, n) = (
                    code[pc] as usize,
                    (code[pc + 1] & WORDS) as usize,
                    code[pc + 2] as usize,
                );
                registers[dst..dst + w].copy_from_slice(&new[dst..dst + w]);
                pc += 3 + n;
            }
        }
        out.next
    }

    /// The entries of register state `index` (rows of `stride` classes at
    /// `1 << shift` apart), for display.
    pub(super) fn show_row(&self, index: usize, shift: u32, stride: usize) -> String {
        debug_assert!(index < self.certain.len());
        let row = index << shift;
        let entries: Vec<String> = self.acts[row..row + stride]
            .iter()
            .map(|&e| {
                if e & ACTION == 0 {
                    format!("{}", e >> shift)
                } else {
                    format!("a{}", e & !ACTION)
                }
            })
            .collect();
        let mut text = format!("[{}]", entries.join(", "));
        if self.certain[index] != NONE {
            text.push_str(&format!(" certain by a{}", self.certain[index]));
        }
        if let Some(run) = self.runs.get(self.run_of[index] as usize) {
            text.push_str(&format!(
                " run of r{} until {}{}{}",
                run.reg,
                run.needles
                    .map_or("no byte".to_string(), |needles| needles.to_string()),
                if run.below { ", below min" } else { "" },
                if run.above { ", from min" } else { "" },
            ));
        }
        text
    }

    /// How `state` tells whether it is final, when its registers decide:
    /// for display.
    pub(super) fn show_final(&self, state: u16) -> Option<String> {
        let i = self
            .final_probes
            .binary_search_by_key(&state, |p| p.0)
            .ok()?;
        Some(format!("final by a{}", self.final_probes[i].1))
    }

    /// The actions, for display.
    pub(super) fn show_actions(&self, shift: u32) -> Vec<String> {
        let terms = |terms: &[u32]| -> String {
            let all: Vec<String> = terms
                .iter()
                .map(|&t| {
                    if t & CONT != 0 {
                        format!("cont@{}", t & !CONT)
                    } else if t & SEED != 0 {
                        "seed".to_string()
                    } else {
                        format!("r{t}")
                    }
                })
                .collect();
            all.join(" | ")
        };
        let mut lines = Vec::new();
        for (i, action) in self.actions.iter().enumerate() {
            let mut line = format!("a{i}:");
            let mut combos = 1usize;
            let (start, len) = (action.shifts.0 as usize, action.shifts.1 as usize);
            for shift in &self.shifts[start..start + len] {
                let srcs =
                    &self.code[shift.srcs.0 as usize..(shift.srcs.0 + shift.srcs.1) as usize];
                line.push_str(&format!(
                    " {}({}; {:?}) -> cont@{};",
                    ["shift", "least", "most"][usize::from(shift.kind)],
                    terms(srcs),
                    shift.inc,
                    shift.cont
                ));
                combos *= usize::from(shift.radix);
            }
            for out in &self.outs[action.outs as usize..action.outs as usize + combos] {
                line.push_str(&format!(" [-> {}", out.next >> shift));
                let code = &self.code[out.code.0 as usize..(out.code.0 + out.code.1) as usize];
                let mut pc = 0;
                while pc < code.len() {
                    let n = code[pc + 2] as usize;
                    line.push_str(&format!(
                        ", r{} = {}",
                        code[pc],
                        terms(&code[pc + 3..pc + 3 + n])
                    ));
                    pc += 3 + n;
                }
                line.push(']');
            }
            lines.push(line);
        }
        lines
    }

    #[cfg(test)]
    pub(super) fn same(&self, other: &Counted) -> bool {
        self.register_words == other.register_words
            && self.counts == other.counts
            && self.run_of == other.run_of
            && self.acts == other.acts
            && self.certain == other.certain
            && self.final_probes == other.final_probes
            && self.code == other.code
            && self.actions.len() == other.actions.len()
            && self.outs.len() == other.outs.len()
            && self
                .outs
                .iter()
                .zip(&other.outs)
                .all(|(a, b)| (a.next, a.code) == (b.next, b.code))
    }
}

/// Work charged for a combination of a step beside what its closure and
/// its consumption count: allocations and table lookups, in the unit of
/// [`CompiledLimits::max_work`] (about what a node of a closure costs).
const COMBO_WORK: u64 = 48;

/// The most register words a plan can ask for
/// ([`CompiledLimits::max_register_words`] is at most this): the size of a
/// step's temporaries.
pub(super) const MAX_REGISTER_WORDS: usize = 128;

// ---------------------------------------------------------------------------
// The step on symbols
// ---------------------------------------------------------------------------

/// A shift as the exploration finds it: the registers it takes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ShiftSpec {
    inc: Increment,
    /// The counter.
    scope: u32,
    /// [`BITS`] while exploring.
    kind: u8,
    words: u32,
    srcs: Vec<u32>,
}

/// Add the terms `from` to the sorted `into`.
fn merge(into: &mut Vec<u32>, from: &[u32]) -> u64 {
    for &t in from {
        if let Err(at) = into.binary_search(&t) {
            into.insert(at, t);
        }
    }
    (into.len() + from.len()) as u64
}

/// The grouped step on symbols.
struct Sym<'e, 'a> {
    ex: &'e Explorer<'a>,
    /// First register word of each raw node inside a scope, or [`NONE`].
    reg_of: Vec<u32>,
    /// The closure: its live nodes, and the terms of those inside a scope.
    live: Vec<u64>,
    terms: Vec<Vec<u32>>,
    touched: Vec<u32>,
    /// The shifts the closure met, in node order.
    shifts: Vec<ShiftSpec>,
    /// After a byte: the same for the raw nodes.
    next: Vec<u64>,
    next_terms: Vec<Vec<u32>>,
    next_touched: Vec<u32>,
    /// The counters of which some explored closure breaks a count without
    /// reaching `Match`.
    open_breaks: HashSet<u32>,
}

impl<'e, 'a> Sym<'e, 'a> {
    fn new(ex: &'e Explorer<'a>, reg_of: Vec<u32>) -> Self {
        let n = ex.plan.nodes.len();
        Sym {
            ex,
            reg_of,
            live: vec![0; ex.a],
            terms: vec![Vec::new(); n],
            touched: Vec::new(),
            shifts: Vec::new(),
            next: vec![0; ex.a],
            next_terms: vec![Vec::new(); n],
            next_touched: Vec::new(),
            open_breaks: HashSet::new(),
        }
    }

    /// Note the closure of `combos`, which reached `Match` or not.
    fn note(&mut self, combos: &Combos, matched: bool) {
        if matched {
            return;
        }
        for (s, &digit) in combos.shifts.iter().zip(&combos.digits) {
            if outcomes(s.inc)[usize::from(digit)].1 {
                self.open_breaks.insert(s.scope);
            }
        }
    }

    fn give(terms: &mut [Vec<u32>], touched: &mut Vec<u32>, to: u32, from: &[u32]) -> u64 {
        let row = &mut terms[to as usize];
        if row.is_empty() {
            touched.push(to);
        }
        merge(row, from)
    }

    /// The closure of the raw set `raw` and the start node where the
    /// assertions of `pass` pass, the shift numbered `j` reporting what
    /// `digits[j]` says of those its bounds allow (the first, past the
    /// digits).  Returns whether it reaches `Match`.
    fn close(&mut self, raw: &[u64], pass: u64, digits: &[u8]) -> Result<bool, CompiledRejection> {
        let ex = self.ex;
        let nodes = &ex.plan.nodes;
        for t in self.touched.drain(..) {
            self.terms[t as usize].clear();
        }
        self.shifts.clear();
        self.live.copy_from_slice(raw);
        let mut work = raw.len() as u64;
        for n in ones(raw) {
            if nodes[n as usize].scope != Scope::Outside {
                let reg = self.reg_of[n as usize];
                debug_assert_ne!(reg, NONE, "a raw node inside a scope has a register");
                work += Self::give(&mut self.terms, &mut self.touched, n, &[reg]);
            }
        }
        set(&mut self.live, ex.plan.start);
        let mut matched = false;
        // Zero-width edges go from a lower to a higher node: one pass.
        for w in 0..self.live.len() {
            let mut done = 0u64;
            loop {
                let word = self.live[w] & !done;
                if word == 0 {
                    break;
                }
                let bit = word.trailing_zeros();
                done |= 1 << bit;
                work += 1;
                let n = w * 64 + bit as usize;
                let node = &nodes[n];
                let counted = node.scope != Scope::Outside;
                let mine = std::mem::take(&mut self.terms[n]);
                let to = |sym: &mut Self, out: Succ| {
                    set(&mut sym.live, out.node);
                    if counted {
                        Self::give(&mut sym.terms, &mut sym.touched, out.node, &mine)
                    } else {
                        0
                    }
                };
                match node.op {
                    Op::Split { out, out1 } => {
                        work += to(self, out);
                        work += to(self, out1);
                    }
                    Op::Assert { kind, out } => {
                        let i = ex.kinds.iter().position(|k| *k == kind).expect("listed");
                        if pass >> i & 1 != 0 {
                            work += to(self, out);
                        }
                    }
                    Op::CounterInstance { out } => {
                        set(&mut self.live, out.node);
                        work += Self::give(&mut self.terms, &mut self.touched, out.node, &[SEED]);
                    }
                    Op::CounterIncrement { out, out1, inc } => {
                        if mine.iter().any(|t| t & (SEED | CONT) != 0) {
                            return Err(CompiledRejection::DependentIncrement);
                        }
                        let j = self.shifts.len();
                        let Scope::Counter(scope) = node.scope else {
                            unreachable!("an increment is inside its counter")
                        };
                        self.shifts.push(ShiftSpec {
                            inc,
                            scope: scope.idx() as u32,
                            kind: BITS,
                            words: node.row.words,
                            srcs: mine.clone(),
                        });
                        let allowed = outcomes(inc);
                        let digit = digits.get(j).copied().unwrap_or(0);
                        let (cont, brk) = allowed[usize::from(digit)];
                        if cont {
                            set(&mut self.live, out.node);
                            work += Self::give(
                                &mut self.terms,
                                &mut self.touched,
                                out.node,
                                &[CONT | j as u32],
                            );
                        }
                        if brk {
                            set(&mut self.live, out1.node);
                        }
                    }
                    Op::Match => matched = true,
                    Op::Edge { .. } | Op::Table(_) => {}
                }
                self.terms[n] = mine;
            }
        }
        ex.work.set(ex.work.get() + work);
        Ok(matched)
    }

    /// Consume a byte of class `c` from the closure into `next`.
    fn consume(&mut self, c: usize) {
        let ex = self.ex;
        let nodes = &ex.plan.nodes;
        for t in self.next_touched.drain(..) {
            self.next_terms[t as usize].clear();
        }
        self.next.fill(0);
        let accept = &ex.accept[c * ex.a..(c + 1) * ex.a];
        let b = ex.reps[c];
        let mut work = self.live.len() as u64;
        for w in 0..self.live.len() {
            let mut word = self.live[w] & accept[w];
            while word != 0 {
                let n = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                work += 1;
                let node = &nodes[n];
                let counted = node.scope != Scope::Outside;
                let to = |sym: &mut Self, target: u32| {
                    set(&mut sym.next, target);
                    if counted {
                        Self::give(
                            &mut sym.next_terms,
                            &mut sym.next_touched,
                            target,
                            &sym.terms[n],
                        )
                    } else {
                        0
                    }
                };
                match node.op {
                    Op::Edge { out, out_exit } => {
                        work += to(self, out.node);
                        if out_exit != Succ::NONE {
                            work += to(self, out_exit.node);
                        }
                    }
                    Op::Table(t) => {
                        let target = ex.byte_tables[t][b];
                        work += to(self, ex.plan.node_of[target.idx()]);
                    }
                    _ => unreachable!("only consumers accept"),
                }
            }
        }
        ex.work.set(ex.work.get() + work);
    }

    /// Append to `code` the assignments that make the registers of `next`
    /// from those before the step: for each register that is not just
    /// kept, its first word, its words and its terms.  `conts[j]` is the
    /// first word of what shift `j` lets continue.
    fn code(&self, conts: &[u32], code: &mut Vec<u32>) {
        let nodes = &self.ex.plan.nodes;
        for n in ones(&self.next) {
            let node = &nodes[n as usize];
            if node.scope == Scope::Outside {
                continue;
            }
            let dst = self.reg_of[n as usize];
            let terms = &self.next_terms[n as usize];
            debug_assert!(!terms.is_empty(), "a live row has a source");
            if terms[..] == [dst] {
                continue;
            }
            code.extend([dst, node.row.words, terms.len() as u32]);
            code.extend(terms.iter().map(|&t| {
                if t & CONT != 0 {
                    CONT | conts[(t & !CONT) as usize]
                } else {
                    t
                }
            }));
        }
    }
}

// ---------------------------------------------------------------------------
// Exploration
// ---------------------------------------------------------------------------

/// What a transition does to the registers, apart from where it leads:
/// its shifts and the assignments of each combination of their reports.
struct OpSpec {
    shifts: Vec<ShiftSpec>,
    combos: Vec<Vec<u32>>,
}

/// The raw automaton of a plan, before states are merged.  A row has one
/// *letter* per byte class and two more, the final and the certain probe;
/// a letter is an operation (0: none) and one target per combination of
/// the reports of its shifts.
struct Raw {
    classes: [u8; 256],
    /// Byte classes.
    k: usize,
    /// `[row * (k + 2) + letter]`: the operation, and the place of its
    /// targets in `targets`.
    letters: Vec<(u32, u32)>,
    targets: Vec<u32>,
    /// Operation `i + 1`.
    ops: Vec<OpSpec>,
    start: u32,
    explored: usize,
    work: u64,
    register_words: usize,
    /// The registers that are one count.
    counts: usize,
    #[cfg(test)]
    kinds: Vec<u8>,
    /// The interned set of each row from 2 on, the sets, and the register
    /// of each node.
    #[cfg(test)]
    set_of: Vec<u32>,
    #[cfg(test)]
    sets: Interner,
    #[cfg(test)]
    reg_of: Vec<u32>,
}

impl Raw {
    fn rows(&self) -> usize {
        self.letters.len() / (self.k + 2)
    }

    /// The targets of `letter` of `row`.
    fn targets(&self, row: usize, letter: usize) -> &[u32] {
        let (op, at) = self.letters[row * (self.k + 2) + letter];
        let n = match op {
            0 => 1,
            op => self.ops[op as usize - 1].combos.len(),
        };
        &self.targets[at as usize..at as usize + n]
    }
}

/// The combinations of a letter as exploration finds them: the target row
/// of each, and its assignments, those of the `i`th in `code` up to
/// `ends[i]` (none when `ends` is empty).
struct Found<'a> {
    targets: &'a [u32],
    code: &'a [u32],
    ends: &'a [u32],
}

impl Found<'_> {
    fn code(&self, i: usize) -> &[u32] {
        if self.ends.is_empty() {
            return &[];
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.code[start as usize..self.ends[i] as usize]
    }
}

/// The letters and operations as exploration finds them.
struct Letters {
    letters: Vec<(u32, u32)>,
    targets: Vec<u32>,
    ops: Vec<OpSpec>,
    op_ids: HashMap<Vec<u32>, u32>,
    /// Scratch of the key of an operation in `op_ids`.
    key: Vec<u32>,
    /// Words of the operations kept, for the limit on the table.
    op_words: usize,
    /// The targets of the letters taken again (by a class that reads what
    /// an earlier class read, by a final probe that is the certain one):
    /// [`CompiledLimits::max_raw_entries`] bounds them as if each letter
    /// had its own.
    shared: usize,
}

impl Letters {
    /// The letter of the shifts `shifts` whose combinations are `found`.
    fn letter(
        &mut self,
        shifts: &[ShiftSpec],
        found: &Found,
        limits: &CompiledLimits,
    ) -> Result<(u32, u32), CompiledRejection> {
        let at = self.targets.len() as u32;
        let first = (found.targets[0], found.code(0));
        let alike = (1..found.targets.len()).all(|i| (found.targets[i], found.code(i)) == first);
        if alike && first.1.is_empty() {
            // Whatever the shifts report: a plain transition.
            self.targets.push(first.0);
            return self.fits(limits).map(|()| (0, at));
        }
        // Alike, and no shift result is assigned: the shifts need not
        // run.
        let (shifts, combos) = if alike && first.1.iter().all(|t| t & CONT == 0) {
            (&[][..], 1)
        } else {
            (shifts, found.targets.len())
        };
        let key = &mut self.key;
        key.clear();
        key.push(shifts.len() as u32);
        for s in shifts {
            let (kind, min, max) = match s.inc {
                Increment::Finite { min, max } => (0, min, max),
                Increment::Saturating { min } => (1, min, 0),
            };
            key.extend([kind, min, max, s.words, s.srcs.len() as u32]);
            key.extend(&s.srcs);
        }
        for i in 0..combos {
            key.push(found.code(i).len() as u32);
            key.extend(found.code(i));
        }
        let op = match self.op_ids.get(key.as_slice()) {
            Some(&op) => op,
            None => {
                let op = self.ops.len() as u32 + 1;
                self.op_ids.insert(key.clone(), op);
                self.op_words += key.len();
                self.ops.push(OpSpec {
                    shifts: shifts.to_vec(),
                    combos: (0..combos).map(|i| found.code(i).to_vec()).collect(),
                });
                op
            }
        };
        self.targets.extend(&found.targets[..combos]);
        self.fits(limits).map(|()| (op, at))
    }

    /// The letter `letter`, of `targets` targets, again: for a class that
    /// reads what an earlier class of the state read.
    fn again(
        &mut self,
        (letter, targets): ((u32, u32), usize),
        limits: &CompiledLimits,
    ) -> Result<(), CompiledRejection> {
        self.letters.push(letter);
        self.share(targets, limits)
    }

    /// Count the `targets` targets of a letter taken again.
    fn share(&mut self, targets: usize, limits: &CompiledLimits) -> Result<(), CompiledRejection> {
        self.shared += targets;
        self.fits(limits)
    }

    fn fits(&self, limits: &CompiledLimits) -> Result<(), CompiledRejection> {
        let entries = self.targets.len() + self.shared;
        if entries > limits.max_raw_entries {
            return Err(CompiledRejection::RawTableTooLarge {
                entries,
                limit: limits.max_raw_entries,
            });
        }
        let bytes = self.op_words * size_of::<u32>();
        if bytes > limits.max_table_bytes {
            return Err(CompiledRejection::TableTooLarge {
                bytes,
                limit: limits.max_table_bytes,
            });
        }
        Ok(())
    }
}

/// Every combination of the reports of the shifts of a closure.
struct Combos {
    shifts: Vec<ShiftSpec>,
    /// First word of what each shift lets continue.
    conts: Vec<u32>,
    digits: Vec<u8>,
    total: usize,
    at: usize,
}

impl Combos {
    /// Close for the first combination; `Ok(matched)`.
    fn first(
        sym: &mut Sym,
        raw: &[u64],
        pass: u64,
        limits: &CompiledLimits,
    ) -> Result<(Self, bool), CompiledRejection> {
        let matched = sym.close(raw, pass, &[])?;
        let shifts = sym.shifts.clone();
        let mut total = 1usize;
        let mut conts = Vec::with_capacity(shifts.len());
        let mut words = 0;
        for s in &shifts {
            total = total.saturating_mul(outcomes(s.inc).len());
            conts.push(words);
            words += s.words;
        }
        if total > limits.max_outcomes {
            return Err(CompiledRejection::TooManyOutcomes {
                limit: limits.max_outcomes,
            });
        }
        let digits = vec![0; shifts.len()];
        Ok((
            Combos {
                shifts,
                conts,
                digits,
                total,
                at: 0,
            },
            matched,
        ))
    }

    /// Close for the next combination, if there is one.
    fn next(
        &mut self,
        sym: &mut Sym,
        raw: &[u64],
        pass: u64,
    ) -> Result<Option<bool>, CompiledRejection> {
        self.at += 1;
        if self.at == self.total {
            return Ok(None);
        }
        // The combination's number in the base of the shifts' reports,
        // the first shift lowest: as a stream computes it.
        let mut rest = self.at;
        for (digit, s) in self.digits.iter_mut().zip(&self.shifts) {
            let radix = outcomes(s.inc).len();
            *digit = (rest % radix) as u8;
            rest /= radix;
        }
        let matched = sym.close(raw, pass, &self.digits)?;
        if sym.shifts != self.shifts {
            return Err(CompiledRejection::DependentIncrement);
        }
        Ok(Some(matched))
    }
}

/// The closures of the state being explored, for every combination, by
/// pass mask: a closure does not depend on the byte, and the classes of
/// one state share a few masks.  A closure is kept as what consuming a
/// byte reads of [`Sym`]: its live nodes and the terms of each node.
#[derive(Default)]
struct Closures {
    /// The masks met so far, and for each the closure of its first
    /// combination and the combinations.
    masks: Vec<u64>,
    first: Vec<usize>,
    combos: Vec<Combos>,
    /// Of each mask, the live nodes of the closures that do not reach
    /// `Match`, together (`a` words each): what consuming any class from
    /// them reads.
    unions: Vec<u64>,
    /// Of each closure: whether it reaches `Match`, its live nodes (`a`
    /// words each), and its terms (`terms[terms_at[i]..terms_at[i + 1]]`,
    /// a node and a range of `words`).
    matched: Vec<bool>,
    live: Vec<u64>,
    terms_at: Vec<usize>,
    terms: Vec<(u32, u32, u32)>,
    words: Vec<u32>,
}

impl Closures {
    /// Forget the closures of the previous state.
    fn clear(&mut self) {
        self.masks.clear();
        self.first.clear();
        self.combos.clear();
        self.unions.clear();
        self.matched.clear();
        self.live.clear();
        self.terms_at.clear();
        self.terms.clear();
        self.words.clear();
    }

    /// The index of the closures of `raw` under `pass`, closed for every
    /// combination when the mask is new.
    fn of(
        &mut self,
        sym: &mut Sym,
        raw: &[u64],
        pass: u64,
        limits: &CompiledLimits,
    ) -> Result<usize, CompiledRejection> {
        if let Some(m) = self.masks.iter().position(|&m| m == pass) {
            return Ok(m);
        }
        let first = self.matched.len();
        let (mut combos, mut matched) = Combos::first(sym, raw, pass, limits)?;
        loop {
            sym.note(&combos, matched);
            self.keep(sym, matched);
            within_work(sym.ex, limits)?;
            match combos.next(sym, raw, pass)? {
                Some(m) => matched = m,
                None => break,
            }
        }
        let a = sym.live.len();
        let at = self.unions.len();
        self.unions.resize(at + a, 0);
        for i in first..self.matched.len() {
            if !self.matched[i] {
                for (union, &live) in self.unions[at..].iter_mut().zip(&self.live[i * a..]) {
                    *union |= live;
                }
            }
        }
        self.masks.push(pass);
        self.first.push(first);
        self.combos.push(combos);
        Ok(self.masks.len() - 1)
    }

    /// Keep the closure `sym` holds: its terms only if it does not reach
    /// `Match`, since only such a closure consumes.
    fn keep(&mut self, sym: &Sym, matched: bool) {
        if self.terms_at.is_empty() {
            self.terms_at.push(0);
        }
        self.matched.push(matched);
        self.live.extend_from_slice(&sym.live);
        let touched: &[u32] = if matched { &[] } else { &sym.touched };
        for &n in touched {
            let terms = &sym.terms[n as usize];
            let from = self.words.len() as u32;
            self.words.extend_from_slice(terms);
            self.terms.push((n, from, self.words.len() as u32));
        }
        self.terms_at.push(self.terms.len());
    }

    /// Put closure `i`, which does not reach `Match`, back in `sym`.
    fn restore(&self, sym: &mut Sym, i: usize) {
        debug_assert!(!self.matched[i], "a closure that matches is not consumed");
        let a = sym.live.len();
        for t in sym.touched.drain(..) {
            sym.terms[t as usize].clear();
        }
        sym.live.copy_from_slice(&self.live[i * a..(i + 1) * a]);
        let terms = &self.terms[self.terms_at[i]..self.terms_at[i + 1]];
        let mut work = a as u64;
        for &(n, from, to) in terms {
            // A node listed twice was kept twice with the same terms.
            let row = &mut sym.terms[n as usize];
            if row.is_empty() {
                row.extend_from_slice(&self.words[from as usize..to as usize]);
                sym.touched.push(n);
            }
            work += 1 + u64::from(to - from);
        }
        sym.ex.work.set(sym.ex.work.get() + work);
    }
}

/// The rows of the raw automaton as exploration finds them.
struct Rows {
    sets: Interner,
    /// Row of each interned set: `MATCH` for one that is certain whatever
    /// its registers hold.
    row_of: Vec<u32>,
    /// Interned set of each row from 2 on, and the final and the certain
    /// probe of these rows.
    set_of: Vec<u32>,
    probes: Vec<[(u32, u32); 2]>,
    /// Scratch of the targets of a probe.
    probe: Vec<u32>,
}

impl Rows {
    /// The row of the raw state `key`, new or not.
    fn row(
        &mut self,
        sym: &mut Sym,
        out: &mut Letters,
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
        let a = key.len() - 1;
        let (set, p) = (&key[..a], key[a] as usize);
        // The letter of a probe, and whether every combination matches.
        let probe = |sym: &mut Sym, out: &mut Letters, targets: &mut Vec<u32>, pass: u64| {
            let (mut combos, mut matched) = Combos::first(sym, set, pass, limits)?;
            targets.clear();
            loop {
                sym.note(&combos, matched);
                targets.push(u32::from(if matched { MATCH } else { DEAD }));
                within_work(sym.ex, limits)?;
                match combos.next(sym, set, pass)? {
                    Some(m) => matched = m,
                    None => break,
                }
            }
            let always = targets.iter().all(|&t| t == u32::from(MATCH));
            let found = Found {
                targets,
                code: &[],
                ends: &[],
            };
            out.letter(&combos.shifts, &found, limits)
                .map(|l| (l, always))
        };
        let (unknown, at_end) = (sym.ex.unknown[p], sym.ex.at_end[p]);
        let (certain, always) = probe(sym, out, &mut self.probe, unknown)?;
        let row = if always {
            // Matched whatever follows, whatever the registers hold.
            u32::from(MATCH)
        } else {
            // Where the end of input passes what an unknown byte passes
            // (no assertion tells them apart after this row's previous
            // byte), its probe is the one above: the same closures, the
            // same letter.
            let fin = if at_end == unknown {
                out.share(out.targets.len() - certain.1 as usize, limits)?;
                certain
            } else {
                probe(sym, out, &mut self.probe, at_end)?.0
            };
            let row = self.set_of.len() as u32 + 2;
            self.set_of.push(i as u32);
            self.probes.push([fin, certain]);
            row
        };
        self.row_of.push(row);
        Ok(row)
    }
}

/// Checked at every combination of a step and of a probe: a row has up
/// to `max_outcomes` of them a letter, so a check a row would let one row
/// cost many times the limit.
fn within_work(ex: &Explorer, limits: &CompiledLimits) -> Result<(), CompiledRejection> {
    if ex.work.get() > limits.max_work {
        return Err(CompiledRejection::TooMuchWork {
            limit: limits.max_work,
        });
    }
    Ok(())
}

/// Choose how the registers of each counter hold their counts
/// ([`LEAST`], [`MOST`], or [`BITS`] when neither is exact), and move the
/// registers and the code of `ops` to the layout that follows: a register
/// that is one count is one word.  Returns the words of the registers and
/// how many are one count.
///
/// The control does not change: the count kept says what every increment
/// reports and what the count kept of the next row is, so the same
/// combinations lead to the same states.
fn relayout(
    ex: &Explorer,
    reg_of: &mut [u32],
    kinds: &mut [u8],
    ops: &mut [OpSpec],
    open_breaks: &HashSet<u32>,
) -> (usize, usize) {
    let nodes = &ex.plan.nodes;
    let scope_of = |n: usize| match nodes[n].scope {
        Scope::Counter(c) => c.idx() as u32,
        Scope::Outside => unreachable!("a register is inside a counter"),
    };
    let node_at: HashMap<u32, usize> = reg_of
        .iter()
        .enumerate()
        .filter(|&(_, &reg)| reg != NONE)
        .map(|(n, &reg)| (reg, n))
        .collect();
    // The counters of which a row can hold two counts: a register or an
    // increment with two sources.
    let mut many: HashSet<u32> = HashSet::new();
    for op in ops.iter() {
        for s in &op.shifts {
            if s.srcs.len() > 1 {
                many.insert(s.scope);
            }
        }
        for code in &op.combos {
            let mut pc = 0;
            while pc < code.len() {
                let n = code[pc + 2] as usize;
                if n > 1 {
                    many.insert(scope_of(node_at[&code[pc]]));
                }
                pc += 3 + n;
            }
        }
    }
    let mut kind_of: HashMap<u32, u8> = HashMap::new();
    for (n, node) in nodes.iter().enumerate() {
        if let Op::CounterIncrement { inc, .. } = node.op {
            let scope = scope_of(n);
            let kind = match inc {
                Increment::Saturating { .. } => MOST,
                Increment::Finite { min, .. } if min <= 1 => LEAST,
                Increment::Finite { .. }
                    if !many.contains(&scope) || !open_breaks.contains(&scope) =>
                {
                    MOST
                }
                Increment::Finite { .. } => BITS,
            };
            kind_of.insert(scope, kind);
        }
    }
    // The registers, in the order they had.
    let mut moved: HashMap<u32, u32> = HashMap::new();
    let (mut words, mut counts) = (0usize, 0usize);
    for n in 0..nodes.len() {
        if reg_of[n] == NONE {
            continue;
        }
        let kind = kind_of[&scope_of(n)];
        moved.insert(reg_of[n], words as u32);
        reg_of[n] = words as u32;
        kinds[n] = kind;
        if kind == BITS {
            words += nodes[n].row.words as usize;
        } else {
            words += 1;
            counts += 1;
        }
    }
    for op in ops.iter_mut() {
        // Where the result of each shift was, and is.
        let mut conts: HashMap<u32, u32> = HashMap::new();
        let (mut old, mut new) = (0, 0);
        for s in &mut op.shifts {
            conts.insert(old, new);
            old += s.words;
            s.kind = kind_of[&s.scope];
            if s.kind != BITS {
                s.words = 1;
            }
            new += s.words;
            for src in &mut s.srcs {
                *src = moved[src];
            }
        }
        for code in &mut op.combos {
            let mut pc = 0;
            while pc < code.len() {
                let n = code[pc + 2] as usize;
                let kind = kinds[node_at[&code[pc]]];
                code[pc] = moved[&code[pc]];
                if kind != BITS {
                    code[pc + 1] = 1 | u32::from(kind) << KIND_SHIFT;
                }
                if kind == LEAST && code[pc + 3..pc + 3 + n].contains(&SEED) {
                    // A seed is the smallest count there is.
                    code.splice(pc + 3..pc + 3 + n, [SEED]);
                    code[pc + 2] = 1;
                    pc += 4;
                    continue;
                }
                for term in &mut code[pc + 3..pc + 3 + n] {
                    if *term & CONT != 0 {
                        *term = CONT | conts[&(*term & !CONT)];
                    } else if *term & SEED == 0 {
                        *term = moved[term];
                    }
                }
                pc += 3 + n;
            }
        }
    }
    (words, counts)
}

/// Whether the assignments `code` take what a shift lets continue.
fn takes_shifts(code: &[u32]) -> bool {
    let mut pc = 0;
    while pc < code.len() {
        let n = code[pc + 2] as usize;
        if code[pc + 3..pc + 3 + n].iter().any(|t| t & CONT != 0) {
            return true;
        }
        pc += 3 + n;
    }
    false
}

/// The nodes a raw set can hold: the targets of the consumers.
fn raw_nodes(ex: &Explorer) -> Vec<u64> {
    let mut raw = vec![0u64; ex.a];
    for node in ex.plan.nodes.iter() {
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
    raw
}

/// Explore the control states of the plan of `ex`.
fn explore(ex: &Explorer, limits: &CompiledLimits) -> Result<Raw, CompiledRejection> {
    assert!(
        limits.max_register_words <= MAX_REGISTER_WORDS,
        "a step's temporaries hold at most {MAX_REGISTER_WORDS} words"
    );
    let nodes = &ex.plan.nodes;
    let (a, k) = (ex.a, ex.reps.len());

    // A register for every raw node inside a scope.
    let mut reg_of = vec![NONE; nodes.len()];
    let mut register_words = 0usize;
    for n in ones(&raw_nodes(ex)) {
        let node = &nodes[n as usize];
        if node.scope != Scope::Outside {
            reg_of[n as usize] = register_words as u32;
            register_words += node.row.words as usize;
        }
    }

    let sim = Sim::new(ex, limits.max_sim_work);
    if sim.is_none() {
        ex.work.set(0);
    }
    let mut seen = vec![0u64; a];
    let mut sym = Sym::new(ex, reg_of);
    let mut out = Letters {
        letters: Vec::new(),
        targets: Vec::new(),
        ops: Vec::new(),
        op_ids: HashMap::new(),
        key: Vec::new(),
        op_words: 0,
        shared: 0,
    };
    // `MATCH` and `DEAD` loop, and neither probe of theirs has a shift.
    for row in [MATCH, DEAD] {
        for letter in 0..k + 2 {
            let target = if letter == k + 1 { DEAD } else { row };
            out.letters.push((0, out.targets.len() as u32));
            out.targets.push(u32::from(target));
        }
    }

    let mut rows = Rows {
        sets: Interner::new(a + 1),
        row_of: Vec::new(),
        set_of: Vec::new(),
        probes: Vec::new(),
        probe: Vec::new(),
    };

    let mut key = vec![0u64; a + 1];
    let start = rows.row(&mut sym, &mut out, &key, limits)?;
    let mut raw = vec![0u64; a + 1];
    // The combinations of the letter being made: the set each leads to
    // (`a + 1` words, none when it matches), the assignments of each, and
    // the row of each.
    let mut keys: Vec<u64> = Vec::new();
    let mut matches: Vec<bool> = Vec::new();
    let mut code: Vec<u32> = Vec::new();
    let mut ends: Vec<u32> = Vec::new();
    let mut targets: Vec<u32> = Vec::new();
    let mut closures = Closures::default();
    // The letters of the state being explored, by what consuming a class
    // reads: the mask's closures, the consumers among them that accept the
    // class, the targets of those that are tables, and the class of its
    // byte as the previous byte.  Every closure of a mask that does not
    // reach `Match` lies in their union, so classes that read the same of
    // the union read the same of each such closure, and most classes of a
    // state share a letter.  Only a class that shares one is charged for
    // reading it, and less than a combination costs: the work is never
    // more than without the sharing.
    let mut steps = Interner::new(a + 3);
    let mut step_letters: Vec<((u32, u32), usize)> = Vec::new();
    let mut step = vec![0u64; a + 3];
    let mut done = 0;
    while done < rows.set_of.len() {
        raw.copy_from_slice(rows.sets.get(rows.set_of[done] as usize));
        let p = raw[a] as usize;
        closures.clear();
        steps.clear();
        step_letters.clear();
        for c in 0..k {
            let pass = ex.before[p * k + c];
            let m = closures.of(&mut sym, &raw[..a], pass, limits)?;
            let combos = &closures.combos[m];
            let mut tabled = false;
            for (w, s) in step[..a].iter_mut().enumerate() {
                *s = closures.unions[m * a + w] & ex.accept[c * a + w];
                tabled |= *s & ex.tables[w] != 0;
            }
            step[a] = u64::from(ex.prev_class[ex.reps[c] as usize]);
            step[a + 1] = if tabled { ex.table_class[c] } else { u64::MAX };
            step[a + 2] = m as u64;
            let (s, new) = steps.intern(&step);
            if !new {
                ex.work.set(ex.work.get() + (a + 3) as u64);
                within_work(ex, limits)?;
                out.again(step_letters[s], limits)?;
                continue;
            }
            keys.clear();
            matches.clear();
            code.clear();
            ends.clear();
            for i in closures.first[m]..closures.first[m] + combos.total {
                let start = code.len();
                if closures.matched[i] {
                    matches.push(true);
                } else {
                    closures.restore(&mut sym, i);
                    sym.consume(c);
                    key[..a].copy_from_slice(&sym.next);
                    if let Some(sim) = &sim {
                        sim.prune(ex, &mut key[..a], &mut seen);
                    }
                    key[a] = u64::from(ex.prev_class[ex.reps[c] as usize]);
                    keys.extend_from_slice(&key);
                    matches.push(false);
                    sym.code(&combos.conts, &mut code);
                }
                ends.push(code.len() as u32);
                // What a combination costs beside its closure: its set,
                // its code, and their place in the tables.
                ex.work
                    .set(ex.work.get() + COMBO_WORK + (2 * a + code.len() - start) as u64);
                within_work(ex, limits)?;
            }
            targets.clear();
            let mut sets = keys.chunks_exact(a + 1);
            for &matched in &matches {
                targets.push(match matched {
                    true => u32::from(MATCH),
                    false => {
                        let set = sets
                            .next()
                            .expect("a set per combination that does not match");
                        rows.row(&mut sym, &mut out, set, limits)?
                    }
                });
            }
            let found = Found {
                targets: &targets,
                code: &code,
                ends: &ends,
            };
            let letter = out.letter(&combos.shifts, &found, limits)?;
            step_letters.push((letter, out.targets.len() - letter.1 as usize));
            out.letters.push(letter);
        }
        out.letters.extend(rows.probes[done]);
        done += 1;
    }
    let mut classes = [0u8; 256];
    for (narrow, &wide) in classes.iter_mut().zip(&ex.class_of) {
        *narrow = u8::try_from(wide).expect("at most 256 byte classes");
    }
    let mut kinds = vec![BITS; nodes.len()];
    let mut counts = 0;
    if limits.integers {
        (register_words, counts) = relayout(
            ex,
            &mut sym.reg_of,
            &mut kinds,
            &mut out.ops,
            &sym.open_breaks,
        );
    }
    if register_words > limits.max_register_words {
        return Err(CompiledRejection::TooManyRegisters {
            words: register_words,
            limit: limits.max_register_words,
        });
    }
    #[cfg(not(test))]
    let _ = kinds;
    Ok(Raw {
        classes,
        k,
        letters: out.letters,
        targets: out.targets,
        ops: out.ops,
        start,
        explored: rows.row_of.len(),
        work: ex.work.get(),
        register_words,
        counts,
        #[cfg(test)]
        kinds,
        #[cfg(test)]
        set_of: rows.set_of,
        #[cfg(test)]
        sets: rows.sets,
        #[cfg(test)]
        reg_of: sym.reg_of,
    })
}

// ---------------------------------------------------------------------------
// Dead states and merging
// ---------------------------------------------------------------------------

/// Send to `DEAD` every transition into a row from which no match can
/// follow: no path of letters, the probes among them, leads to `MATCH`.
fn kill_dead(raw: &mut Raw) {
    let n = raw.rows();
    let l = raw.k + 2;
    // Rows with a transition into each row.
    let mut pred_at = vec![0u32; n + 1];
    let count = |at: &mut Vec<u32>| {
        for row in 0..n {
            for letter in 0..l {
                for &t in raw.targets(row, letter) {
                    at[t as usize + 1] += 1;
                }
            }
        }
    };
    count(&mut pred_at);
    for r in 0..n {
        pred_at[r + 1] += pred_at[r];
    }
    let mut preds = vec![0u32; pred_at[n] as usize];
    let mut fill = pred_at.clone();
    for row in 0..n {
        for letter in 0..l {
            for &t in raw.targets(row, letter) {
                preds[fill[t as usize] as usize] = row as u32;
                fill[t as usize] += 1;
            }
        }
    }
    let mut alive = vec![false; n];
    alive[MATCH as usize] = true;
    let mut stack = vec![u32::from(MATCH)];
    while let Some(r) = stack.pop() {
        for &p in &preds[pred_at[r as usize] as usize..pred_at[r as usize + 1] as usize] {
            if !alive[p as usize] {
                alive[p as usize] = true;
                stack.push(p);
            }
        }
    }
    for t in &mut raw.targets {
        if !alive[*t as usize] {
            *t = u32::from(DEAD);
        }
    }
}

/// The block of every row, and the number of blocks: rows share a block
/// only if they have the same operations on every letter and lead to the
/// same blocks.
fn merge_rows(raw: &Raw, limits: &CompiledLimits) -> Result<(Vec<u32>, usize), CompiledRejection> {
    let n = raw.rows();
    let l = raw.k + 2;
    // A column per letter and combination: as many as the letter has
    // anywhere.  Rows of one block have the same, by their operations, so
    // the columns a row lacks tell nothing (most columns, when one letter
    // has many combinations somewhere).
    let mut slots = vec![1usize; l];
    for row in 0..n {
        for (letter, slots) in slots.iter_mut().enumerate() {
            *slots = (*slots).max(raw.targets(row, letter).len());
        }
    }
    let stride: usize = slots.iter().sum();
    let entries = n.saturating_mul(stride);
    if entries > limits.max_raw_entries {
        return Err(CompiledRejection::RawTableTooLarge {
            entries,
            limit: limits.max_raw_entries,
        });
    }
    let mut next = vec![NO_STEP; entries];
    let mut initial = Vec::with_capacity(n);
    let mut kinds: HashMap<(&[Span], bool), u32> = HashMap::new();
    // The operations of a row, without the places of its targets.
    let ops: Vec<(u32, u32)> = raw.letters.iter().map(|&(op, _)| (op, 0)).collect();
    for row in 0..n {
        let mut at = row * stride;
        for (letter, &slots) in slots.iter().enumerate() {
            let targets = raw.targets(row, letter);
            next[at..at + targets.len()].copy_from_slice(targets);
            at += slots;
        }
        // Final whatever the registers hold: the one thing that tells
        // rows apart from the start.
        let fin =
            raw.letters[row * l + raw.k].0 == 0 && raw.targets(row, raw.k)[0] == u32::from(MATCH);
        let kind = kinds.len() as u32;
        initial.push(
            *kinds
                .entry((&ops[row * l..(row + 1) * l], fin))
                .or_insert(kind),
        );
    }
    let merged = minimise_from(&next, stride, &initial, kinds.len());
    #[cfg(test)]
    {
        // Padding to `DEAD`, a row like any other, merges the same rows:
        // every block of the merge lies in one of those of the padded
        // rows, and there are as many.
        let padded: Vec<u32> = next
            .iter()
            .map(|&t| if t == NO_STEP { u32::from(DEAD) } else { t })
            .collect();
        let (block, blocks) = minimise_from(&padded, stride, &initial, kinds.len());
        assert_eq!(blocks, merged.1, "the padding tells rows apart");
        let mut of_merged = vec![u32::MAX; blocks];
        for (&m, &b) in merged.0.iter().zip(&block) {
            let of = &mut of_merged[m as usize];
            assert!(*of == u32::MAX || *of == b, "the padding tells rows apart");
            *of = b;
        }
    }
    Ok(merged)
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// Build the table of the plan of `ex` by the construction for counted
/// scopes (which a plan without counters goes through as well, plainly).
pub(super) fn build(
    ex: &Explorer,
    limits: &CompiledLimits,
) -> Result<CompiledPlan, CompiledRejection> {
    let mut raw = explore(ex, limits)?;
    kill_dead(&mut raw);
    let (block, blocks) = if limits.merge {
        merge_rows(&raw, limits)?
    } else {
        ((0..raw.rows() as u32).collect(), raw.rows())
    };
    table(&raw, &block, blocks, limits)
}

fn table(
    raw: &Raw,
    block: &[u32],
    blocks: usize,
    limits: &CompiledLimits,
) -> Result<CompiledPlan, CompiledRejection> {
    let k = raw.k;
    assert!(
        limits.max_states <= usize::from(u16::MAX),
        "state ids are u16, and the largest is kept for the walk below"
    );
    // A first numbering: `MATCH`, `DEAD`, then the blocks in the order a
    // breadth-first walk from the start meets them.  Blocks that only
    // dead rows led to are not met.
    const UNSEEN: u32 = u32::MAX;
    let mut walk_of = vec![UNSEEN; blocks];
    walk_of[block[MATCH as usize] as usize] = u32::from(MATCH);
    walk_of[block[DEAD as usize] as usize] = u32::from(DEAD);
    let mut row_of: Vec<u32> = vec![u32::from(MATCH), u32::from(DEAD)];
    let visit = |row: u32, walk_of: &mut Vec<u32>, row_of: &mut Vec<u32>| -> u32 {
        let b = block[row as usize] as usize;
        if walk_of[b] == UNSEEN {
            walk_of[b] = row_of.len() as u32;
            row_of.push(row);
        }
        walk_of[b]
    };
    visit(raw.start, &mut walk_of, &mut row_of);
    let mut at = 0;
    while at < row_of.len() {
        let row = row_of[at] as usize;
        for c in 0..k {
            for &t in raw.targets(row, c) {
                visit(t, &mut walk_of, &mut row_of);
            }
        }
        at += 1;
        if row_of.len() > limits.max_states {
            return Err(CompiledRejection::TooManyStates {
                states: row_of.len(),
                limit: limits.max_states,
            });
        }
    }
    let states = row_of.len();
    let shift = k.next_power_of_two().trailing_zeros();
    let letter =
        |state: usize, letter: usize| raw.letters[row_of[state] as usize * (k + 2) + letter];
    let plain = |state: usize, c: usize| {
        walk_of[block[raw.targets(row_of[state] as usize, c)[0] as usize] as usize] as usize
    };

    // Register states: those with an action or a certain probe.  Of the
    // others, scan states (`scans_of`).
    let mut is_reg = vec![false; states];
    for (state, reg) in is_reg.iter_mut().enumerate().skip(2) {
        *reg = (0..k).any(|c| letter(state, c).0 != 0) || letter(state, k + 1).0 != 0;
    }
    let needles_of = scans_of(states, &raw.classes, &plain, &|state| {
        state >= 2 && !is_reg[state]
    });
    let mut order: Vec<usize> = vec![MATCH as usize, DEAD as usize];
    order.extend((2..states).filter(|&s| matches!(needles_of[s], Some((_, None)))));
    let lone_end = order.len();
    order.extend((2..states).filter(|&s| matches!(needles_of[s], Some((_, Some(_))))));
    let scan_end = order.len();
    order.extend((2..states).filter(|&s| is_reg[s]));
    let reg_end = order.len();
    order.extend((2..states).filter(|&s| !is_reg[s] && needles_of[s].is_none()));
    let mut id_of = vec![0u32; states];
    for (id, &state) in order.iter().enumerate() {
        id_of[state] = id as u32;
    }
    let target = |row: u32| id_of[walk_of[block[row as usize] as usize] as usize] << shift;

    // The shifts and assignments of each operation, once; an action per
    // operation and targets.
    let mut code: Vec<u32> = Vec::new();
    let mut shifts: Vec<Shift> = Vec::new();
    let mut outs: Vec<Out> = Vec::new();
    let mut actions: Vec<Action> = Vec::new();
    // Of each operation: its shifts, and the code of its combinations.
    let mut op_code: Vec<Option<(Span, Vec<Span>)>> = vec![None; raw.ops.len()];
    // An action by its operation and targets, one word each.
    let mut action_ids: HashMap<Vec<u32>, u32> = HashMap::new();
    let mut key: Vec<u32> = Vec::new();
    let mut action = |op: u32, targets: &[u32]| -> u32 {
        key.clear();
        key.push(op);
        key.extend(targets.iter().map(|&t| target(t)));
        if let Some(&id) = action_ids.get(key.as_slice()) {
            return id;
        }
        let id = actions.len() as u32;
        action_ids.insert(key.clone(), id);
        let targets = &key[1..];
        let spec = &raw.ops[op as usize - 1];
        let (shift_range, combos) = op_code[op as usize - 1].get_or_insert_with(|| {
            let first = shifts.len() as u32;
            let mut cont = 0u32;
            for s in &spec.shifts {
                let allowed = outcomes(s.inc);
                let mut local = [u8::MAX; 4];
                for (i, &(c, b)) in allowed.iter().enumerate() {
                    local[usize::from(c) | usize::from(b) << 1] = i as u8;
                }
                let srcs = (code.len() as u32, s.srcs.len() as u32);
                code.extend(&s.srcs);
                shifts.push(Shift {
                    inc: s.inc,
                    kind: s.kind,
                    words: s.words as u16,
                    cont: cont as u16,
                    srcs,
                    local,
                    radix: allowed.len() as u8,
                });
                cont += s.words;
            }
            let combos = spec
                .combos
                .iter()
                .map(|c| {
                    let range = (code.len() as u32, c.len() as u32);
                    code.extend(c);
                    range
                })
                .collect();
            ((first, spec.shifts.len() as u32), combos)
        });
        // Whatever the shifts report, the same state and assignments, none
        // of a shift's result: the shifts need not run.
        let alike = targets.iter().all(|&t| t == targets[0])
            && spec
                .combos
                .iter()
                .all(|c| *c == spec.combos[0] && !takes_shifts(c));
        if alike {
            actions.push(Action {
                shifts: (0, 0),
                outs: outs.len() as u32,
            });
            outs.push(Out {
                next: targets[0],
                code: combos[0],
            });
            return id;
        }
        actions.push(Action {
            shifts: *shift_range,
            outs: outs.len() as u32,
        });
        outs.extend(
            combos
                .iter()
                .zip(targets)
                .map(|(&code, &next)| Out { next, code }),
        );
        id
    };

    // Before the tables are allocated: what they alone take.
    let bytes = ((states + reg_end - scan_end) << shift) * size_of::<u32>();
    if bytes > limits.max_table_bytes {
        return Err(CompiledRejection::TableTooLarge {
            bytes,
            limit: limits.max_table_bytes,
        });
    }
    let mut next = vec![u32::from(DEAD) << shift; states << shift];
    let mut acts = vec![u32::from(DEAD) << shift; (reg_end - scan_end) << shift];
    let mut certain = vec![NONE; reg_end - scan_end];
    let mut finals = vec![0u64; states.div_ceil(64)];
    let mut final_probes: Vec<(u16, u32)> = Vec::new();
    for (id, &state) in order.iter().enumerate() {
        let row = row_of[state] as usize;
        for c in 0..k {
            let (op, _) = letter(state, c);
            let targets = raw.targets(row, c);
            if !is_reg[state] {
                next[(id << shift) + c] = target(targets[0]);
            } else {
                acts[((id - scan_end) << shift) + c] = match op {
                    0 => target(targets[0]),
                    op => ACTION | action(op, targets),
                };
            }
        }
        match letter(state, k) {
            (0, _) => {
                if raw.targets(row, k)[0] == u32::from(MATCH) {
                    set(&mut finals, id as u32);
                }
            }
            (op, _) => final_probes.push((id as u16, action(op, raw.targets(row, k)))),
        }
        if let (op @ 1.., _) = letter(state, k + 1) {
            certain[id - scan_end] = action(op, raw.targets(row, k + 1));
        }
    }
    drop(action);

    // Runs: a register state of which the bytes of some classes run one
    // action that counts a register up and, while its increment reports
    // the same, keeps the state.
    let mut run_of = vec![u16::MAX; reg_end - scan_end];
    let mut runs: Vec<Run> = Vec::new();
    for index in 0..reg_end - scan_end {
        let row = &acts[index << shift..(index << shift) + k];
        let own = ((index + scan_end) << shift) as u32;
        // (bytes, entry, run) of the best entry.
        let mut best: Option<(usize, u32, Run)> = None;
        // Each entry of the row is looked at once: the work is at most
        // 256 steps an entry of the table.
        let mut seen: Vec<u32> = Vec::new();
        for &entry in row {
            if entry & ACTION == 0 || seen.contains(&entry) {
                continue;
            }
            seen.push(entry);
            let action = &actions[(entry & !ACTION) as usize];
            if action.shifts.1 != 1 {
                continue;
            }
            let shift_ = &shifts[action.shifts.0 as usize];
            // A row whose counts saturate is not looked ahead for: such a
            // counter is kept as one count unless a test asks for rows.
            let saturating_row =
                shift_.kind == BITS && matches!(shift_.inc, Increment::Saturating { .. });
            if shift_.srcs.1 != 1 || saturating_row {
                continue;
            }
            let reg = code[shift_.srcs.0 as usize];
            // The combination that continues, breaking or not, keeps the
            // state and gives the register what continues.
            let keeps = |breaks: bool| {
                let local = shift_.local[1 | usize::from(breaks) << 1];
                if local == u8::MAX {
                    return false;
                }
                let out = &outs[action.outs as usize + usize::from(local)];
                let assigned = &code[out.code.0 as usize..(out.code.0 + out.code.1) as usize];
                out.next == own
                    && assigned.len() == 4
                    && assigned[0] == reg
                    && assigned[2] == 1
                    && assigned[3] == CONT
            };
            let (below, above) = (keeps(false), keeps(true));
            if !below && !above {
                continue;
            }
            let mut leaves = [false; 256];
            for b in 0..=255u8 {
                leaves[b as usize] = row[raw.classes[b as usize] as usize] != entry;
            }
            let bytes = leaves.iter().filter(|&&l| !l).count();
            let needles = if bytes == 256 {
                None
            } else {
                let Some(needles) = Needles::new_or_all_but(&leaves) else {
                    continue;
                };
                Some(needles)
            };
            if best.as_ref().is_none_or(|b| bytes > b.0) {
                best = Some((
                    bytes,
                    entry,
                    Run {
                        needles,
                        reg,
                        kind: shift_.kind,
                        words: shift_.words,
                        inc: shift_.inc,
                        below,
                        above,
                    },
                ));
            }
        }
        if let Some((_, _, run)) = best {
            run_of[index] = runs.len() as u16;
            runs.push(run);
        }
    }
    let (needles, pairs) = scan_arrays(&order[2..scan_end], &needles_of);
    #[cfg(test)]
    let layout = (!limits.merge).then(|| {
        let a = raw.sets.key - 1;
        let mut sets = vec![0u64; states * a];
        for (id, &state) in order.iter().enumerate().skip(2) {
            let set = raw
                .sets
                .get(raw.set_of[row_of[state] as usize - 2] as usize);
            sets[id * a..(id + 1) * a].copy_from_slice(&set[..a]);
        }
        Layout {
            a,
            sets,
            reg_of: raw.reg_of.clone(),
            kinds: raw.kinds.clone(),
        }
    });
    let assigns = |code: &[u32]| {
        let (mut pc, mut n) = (0, 0);
        while pc < code.len() {
            n += 1;
            pc += 3 + code[pc + 2] as usize;
        }
        n
    };
    let small = raw.counts == raw.register_words
        && raw.ops.iter().all(|op| {
            op.shifts.len() <= SMALL_SHIFTS
                && op.combos.iter().all(|code| assigns(code) <= SMALL_ASSIGNS)
        });
    let counted = Counted {
        register_words: raw.register_words,
        counts: raw.counts,
        small,
        run_of: run_of.into_boxed_slice(),
        runs: runs.into_boxed_slice(),
        acts: acts.into_boxed_slice(),
        certain: certain.into_boxed_slice(),
        final_probes: final_probes.into_boxed_slice(),
        actions: actions.into_boxed_slice(),
        outs: outs.into_boxed_slice(),
        shifts: shifts.into_boxed_slice(),
        code: code.into_boxed_slice(),
        #[cfg(test)]
        layout,
    };
    let plan = CompiledPlan {
        classes: raw.classes,
        stride: k,
        shift,
        next: next.into_boxed_slice(),
        finals: finals.into_boxed_slice(),
        scan_end: scan_end as u16,
        lone_end: lone_end as u16,
        reg_end: reg_end as u16,
        needles,
        pairs,
        start: (target(raw.start) >> shift) as u16,
        raw_states: raw.explored,
        work: raw.work,
        counted: (reg_end > scan_end || !counted.final_probes.is_empty())
            .then(|| Box::new(counted)),
    };
    #[cfg(test)]
    plan.check_scans();
    let bytes = plan.table_bytes();
    if bytes > limits.max_table_bytes {
        return Err(CompiledRejection::TableTooLarge {
            bytes,
            limit: limits.max_table_bytes,
        });
    }
    Ok(plan)
}

#[cfg(test)]
impl Layout {
    /// Whether `node` is live in `state`.
    pub(crate) fn has(&self, state: usize, node: u32) -> bool {
        has(&self.sets[state * self.a..(state + 1) * self.a], node)
    }
}

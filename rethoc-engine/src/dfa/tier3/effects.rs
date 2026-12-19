//! Typed effect model for Tier 3 transition consequences.
//!
//! This module defines a structured representation for the nonlocal effects
//! of Tier 3 DFA transitions: seeds, tails, deferred assertions, and match
//! signals.  The types here replace several ad hoc side channels that were
//! previously scattered across [`Tier3OriginKind`], [`Transition`], and the
//! runtime pending vectors in [`Tier3DfaMatcher`].
//!
//! # Design
//!
//! Every semantic consequence of a transition is represented as an explicit
//! effect with three dimensions:
//!
//! - **payload** ([`EffectAtom`]): what happens (seed a counter, add a tail,
//!   signal a match, etc.)
//! - **guard** ([`EffectGuard`]): under what condition the effect is valid
//!   (unconditional, counter-break-gated, assertion-chain-gated, or both)
//! - **timing** ([`EffectTiming`]): when the effect becomes actionable
//!   (next byte boundary or end-of-input only)
//!
//! Local counter stepping (`Advance` vs `Increment`) is kept separate in
//! [`TargetStep`] because the counter storage backends answer local
//! questions about individual entries.  The effect system handles the
//! *nonlocal* and *guarded* consequences.
//!
//! # Provenance (future)
//!
//! [`BreakMask`] is a type alias reserved for future break-provenance
//! tracking.  It is NOT currently used at runtime.
//!
//! An earlier version stored `required_breaks: BreakMask` on [`EffectGuard`]
//! to record which counter breaks were necessary to reach a given effect.
//! That field was removed because:
//!
//! 1. It was **never checked** during effect resolution — `resolve_pending()`
//!    evaluated only the assertion chain, not the break mask.
//! 2. All deposit sites already guard effect creation behind an explicit
//!    break-condition check (`can_break(entry, min)` or `value >= min`), so
//!    the mask was always trivially satisfied by construction.
//! 3. Carrying an unenforced guard field creates a false sense of safety and
//!    risks semantic drift (Bug 51 was an instance of this broader pattern).
//!
//! If Proposal 3 (provenance-aware state) is later adopted, reintroduce
//! `required_breaks` on `EffectGuard` with the following enforcement pattern:
//!
//! ```text
//! // In resolve_pending():
//! fn resolve_pending(
//!     effects: &[PendingEffect],
//!     satisfied_breaks: BreakMask,   // ← new parameter
//!     ...
//! ) {
//!     for pe in effects {
//!         if (pe.guard.required_breaks & satisfied_breaks)
//!             != pe.guard.required_breaks
//!         {
//!             continue; // break condition not met — skip this effect
//!         }
//!         // ... evaluate assert_chain as today ...
//!     }
//! }
//!
//! // At call sites: accumulate a break mask during step_slow by
//! // OR-ing in `1u64 << counter.idx()` whenever a counter breaks,
//! // then pass it to resolve_pending() on the next byte.
//! ```
//!
//! [`super::Tier3OriginKind`]: super::Tier3OriginKind
//! [`Transition`]: super::Tier3DfaCache
//! [`Tier3DfaMatcher`]: super::Tier3DfaMatcher

use std::fmt;

use crate::{AssertEval, ByteProps, CounterIdx, Regex, State, StateIdx};

// ---------------------------------------------------------------------------
// Break mask (reserved for future provenance tracking)
// ---------------------------------------------------------------------------

/// Bitmask identifying which counter breaks were required to reach a fact.
///
/// - `0` means the fact is counter-free (unconditional).
/// - Bit `i` set means counter `i` must have broken for this fact to be
///   valid.
///
/// **Currently unused at runtime.**  This type alias is retained so that
/// Proposal 3-style provenance can be adopted later without restructuring
/// the effect types.  See the module-level documentation for the full
/// reintroduction pattern.
///
/// The current Tier 3 is capped to 64 counters by bitmask width elsewhere
/// (`MAX_TIER2_COUNTERS`), so `u64` is sufficient.
#[allow(dead_code)]
pub(crate) type BreakMask = u64;

// ---------------------------------------------------------------------------
// Effect timing
// ---------------------------------------------------------------------------

/// When an effect becomes actionable relative to the current byte boundary.
///
/// Only `NextByte` exists.  An `EndOnly` variant is unnecessary because:
///
/// - **`MatchAtEnd` atoms** in `on_break`/`immediate` handle `$ → Match`
///   paths directly by setting `self.match_at_end = true` during the step
///   loop, without going through the pending queue.
/// - **Pending effects from the last byte** are resolved at EOI by
///   `finish()` calling `resolve_pending(NextByte, at_end=true, next=None)`.
///   Assertion chains that include `$` naturally pass at EOI, and the
///   reachability check uses `can_reach_match_at_end`.
/// - Effects deposited on byte N−1 that fail mid-input resolution on byte N
///   are correctly dropped — their `MatchAtEnd` semantics are already
///   captured by the `match_at_end` flag from on_break atoms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EffectTiming {
    /// Defer until the next byte boundary (when the next byte is known).
    /// Also used for end-of-input resolution (with `at_end=true` and
    /// `next=None`).
    NextByte,
}

impl fmt::Display for EffectTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NextByte => write!(f, "next_byte"),
        }
    }
}

// ---------------------------------------------------------------------------
// Assertion chain arena
// ---------------------------------------------------------------------------

/// Compact ID referencing an assertion chain in [`AssertChainArena`].
///
/// An assertion chain is an ordered sequence of NFA assertion states
/// (e.g. `\b` → `\B`) that must all pass *in order* for the guarded
/// effect to be valid.  Chains must not be flattened into independent
/// assertions — the order and completeness matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AssertChainId(pub(crate) u32);

impl AssertChainId {
    /// Sentinel: no assertion gating.
    pub(crate) const NONE: Self = Self(u32::MAX);

    /// Return the raw index as `usize`.
    pub(crate) fn idx(self) -> usize {
        debug_assert!(self != Self::NONE, "AssertChainId::NONE used as index");
        self.0 as usize
    }
}

impl fmt::Display for AssertChainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::NONE {
            write!(f, "NONE")
        } else {
            write!(f, "chain#{}", self.0)
        }
    }
}

/// Arena of interned assertion chains.
///
/// Each chain is a `Box<[StateIdx]>` of ordered NFA assertion state indices.
/// Duplicate chains are interned so that structurally identical assertion
/// paths share a single [`AssertChainId`].
#[derive(Clone, Debug, Default)]
pub(crate) struct AssertChainArena {
    /// The chains themselves, indexed by [`AssertChainId`].
    chains: Vec<Box<[StateIdx]>>,
}

impl AssertChainArena {
    /// Create an empty arena.
    pub(crate) fn new() -> Self {
        Self { chains: Vec::new() }
    }

    /// Intern a chain of assertion state indices.
    ///
    /// If an identical chain already exists, returns its existing ID.
    /// If `asserts` is empty, returns [`AssertChainId::NONE`].
    pub(crate) fn intern(&mut self, asserts: &[StateIdx]) -> AssertChainId {
        if asserts.is_empty() {
            return AssertChainId::NONE;
        }
        // Linear scan for dedup — chain count is very small in practice.
        for (i, existing) in self.chains.iter().enumerate() {
            if existing.as_ref() == asserts {
                return AssertChainId(i as u32);
            }
        }
        let id = AssertChainId(self.chains.len() as u32);
        self.chains.push(asserts.into());
        id
    }

    /// Look up the assertion states for a chain ID.
    ///
    /// Returns an empty slice for [`AssertChainId::NONE`].
    pub(crate) fn get(&self, id: AssertChainId) -> &[StateIdx] {
        if id == AssertChainId::NONE {
            &[]
        } else {
            &self.chains[id.idx()]
        }
    }

    /// Number of interned chains (not counting NONE).
    pub(crate) fn len(&self) -> usize {
        self.chains.len()
    }
}

// ---------------------------------------------------------------------------
// Break effects (interned per-counter break-path data)
// ---------------------------------------------------------------------------

/// Compact ID referencing a [`BreakEffects`] entry in
/// [`Tier3Analysis::break_effects`](super::Tier3Analysis::break_effects).
///
/// All `Tier3OriginKind::Increment` entries for the same counter share
/// the same break-path structure (because Tier 3 has exactly one CInc
/// per counter), so break effects are interned per-counter and referenced
/// by this ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BreakEffectsId(pub(crate) u16);

impl BreakEffectsId {
    /// Sentinel: not yet assigned (used during `analyze_target()`; must be
    /// overwritten before the analysis is consumed at runtime).
    pub(crate) const NONE: Self = Self(u16::MAX);

    /// Return the raw index as `usize`.
    pub(crate) fn idx(self) -> usize {
        debug_assert!(self != Self::NONE, "BreakEffectsId::NONE used as index");
        self.0 as usize
    }
}

impl fmt::Display for BreakEffectsId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::NONE {
            write!(f, "NONE")
        } else {
            write!(f, "be{}", self.0)
        }
    }
}

/// A consuming "tail" state on a counter break path gated by zero or
/// more deferred assertions.
///
/// Each entry represents a single consuming NFA state reachable from a
/// CInc break output.  If the path to the tail passes through non-End
/// assertion states (`\b`, `\B`, etc.), those are recorded as deferred
/// assertions that must pass at runtime before the tail is deposited.
///
/// - `origin`: the consuming NFA state (byte/byte-class/byte-table).
/// - `assert_states`: deferred assertion NFA state indices on the
///   epsilon path from the CInc break output to `origin`.
/// - `chain_id`: interned [`AssertChainId`] for runtime evaluation.
///   Initialized to [`AssertChainId::NONE`] during analysis and
///   populated when the assertion chain arena is built.
///
/// **Semantics: AND per tail.**  All assertions in `assert_states`
/// must pass for this tail to be deposited.  Different `DeferredTail`
/// entries are independent (OR across entries).
#[derive(Clone, Debug)]
pub(crate) struct DeferredTail {
    /// The consuming NFA state on the break path.
    pub(crate) origin: StateIdx,
    /// Deferred assertion NFA state indices gating this tail.
    pub(crate) assert_states: Box<[StateIdx]>,
    /// Interned assertion chain for runtime evaluation.
    pub(crate) chain_id: AssertChainId,
}

/// Pre-interned break-path effect data for a counter's CInc break.
///
/// Extracted from `Tier3OriginKind::Increment`'s break-* fields and
/// stored once on [`Tier3Analysis`](super::Tier3Analysis).  **Build-time
/// only** after Patch 8E — consumed by [`compile_target_effects()`] to
/// produce `on_break`/`guarded` atoms in [`CompiledTargetEffects`], but
/// not read at runtime.  Also used by `dump.rs`.
///
/// # Field semantics
///
/// - `break_deferred_chain_ids`: **OR semantics** — each chain is an
///   independent assertion; any one passing suffices for a match.
/// - `break_consuming_pure`: tails with no assertion gates (deposited
///   immediately as `AddTail` in `on_break`).
/// - `break_consuming_deferred`: tails with per-tail assertion gates
///   (**AND per tail**, OR across tuples; compiled into `guarded`).
/// - `break_consuming_states`: union of pure + deferred tails.
#[derive(Clone, Debug)]
pub(crate) struct BreakEffects {
    /// Per-entry assertion chain IDs for break-deferred asserts (OR
    /// semantics, parallel to the original `break_deferred_asserts`).
    pub(crate) break_deferred_chain_ids: Box<[AssertChainId]>,
    /// Consuming states reachable from the break path WITHOUT passing
    /// through any deferred assertion.
    pub(crate) break_consuming_pure: Box<[StateIdx]>,
    /// Per-tail deferred assertions.  Each tail is gated on its own
    /// assertion chain (AND per tail, OR across entries).
    pub(crate) break_consuming_deferred: Box<[DeferredTail]>,
    /// All consuming states on the break path (union of pure + deferred).
    pub(crate) break_consuming_states: Box<[StateIdx]>,
}

// ---------------------------------------------------------------------------
// Effect guard
// ---------------------------------------------------------------------------

/// Condition under which an effect is valid.
///
/// Currently the only runtime condition is an assertion chain.
/// [`AssertChainId::NONE`] means no assertion gating (unconditional).
///
/// # Provenance (future)
///
/// An earlier version included a `required_breaks: BreakMask` field
/// to record which counter breaks were necessary for the effect to be
/// valid.  That field was removed because it was **never enforced** at
/// resolution time — all deposit sites already ensured the break had
/// occurred before creating the effect, making the field redundant.
///
/// If Proposal 3 (provenance-aware state) is adopted, reintroduce
/// `required_breaks` here and enforce it in [`resolve_pending()`] by
/// passing a `satisfied_breaks` mask.  See the module-level doc for
/// the full pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EffectGuard {
    /// Assertion chain that must pass.  `NONE` = no assertions.
    pub(crate) assert_chain: AssertChainId,
}

impl EffectGuard {
    /// A guard that is always satisfied (no assertions, no break requirement).
    ///
    /// Convenience constant for ungated effects (no assertion chain).
    /// Used in tests only.
    #[allow(dead_code)]
    pub(crate) const ALWAYS: Self = Self {
        assert_chain: AssertChainId::NONE,
    };

    /// Whether this guard is unconditional (no assertions).
    pub(crate) fn is_always(&self) -> bool {
        self.assert_chain == AssertChainId::NONE
    }
}

impl fmt::Display for EffectGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_always() {
            return write!(f, "always");
        }
        write!(f, "asserts={}", self.assert_chain)
    }
}

// ---------------------------------------------------------------------------
// Effect atoms
// ---------------------------------------------------------------------------

/// A single atomic effect produced by a transition.
///
/// Atoms are intentionally small — they describe *what happens*, not
/// *when* or *under what condition*.  Timing and guards are attached at
/// the [`GuardedEffect`] or [`CompiledTargetEffects`] level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffectAtom {
    /// Seed a new counter instance.
    AddSeed {
        /// Which counter to seed.
        counter: CounterIdx,
        /// The consuming origin state for the new instance.
        origin: StateIdx,
        /// Initial counter value for the new instance.
        value: u32,
    },
    /// Add a post-break consuming tail state.
    AddTail {
        /// The consuming state to inject into `post_break_tails`.
        origin: StateIdx,
    },
    /// Signal an immediate match (`ever_matched = true`).
    ///
    /// Used for deferred assertion paths that gate access to a Match
    /// state: when the assertion chain passes and downstream Match is
    /// reachable, this atom fires.  This covers both break-deferred
    /// assertions (counter break → `\b` → Match) and per-tail deferred
    /// assertions (tail target → `\b` → Match).
    Match,
    /// Signal a match-at-end (`match_at_end = true`).
    ///
    /// Reserved for contexts where the match is only valid at end-of-input
    /// — specifically, counter-free `$ → Match` paths where the pattern
    /// requires the end-of-string anchor.  **Not** used for deferred
    /// assertion paths that may resolve mid-input; those use [`Match`].
    MatchAtEnd,
}

impl fmt::Display for EffectAtom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddSeed {
                counter,
                origin,
                value,
            } => write!(f, "AddSeed(c{counter}, origin:{origin}, val={value})"),
            Self::AddTail { origin } => write!(f, "AddTail(origin:{origin})"),
            Self::Match => write!(f, "Match"),
            Self::MatchAtEnd => write!(f, "MatchAtEnd"),
        }
    }
}

// ---------------------------------------------------------------------------
// Guarded effect
// ---------------------------------------------------------------------------

/// A bundle of effect atoms sharing the same timing and guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GuardedEffect {
    /// When the effect becomes actionable.
    pub(crate) timing: EffectTiming,
    /// Under what condition the effect is valid.
    pub(crate) guard: EffectGuard,
    /// The atom to apply when the guard passes at the given timing.
    ///
    /// Each `GuardedEffect` carries exactly one atom.  Multi-atom effects
    /// are represented as multiple `GuardedEffect` entries in the parent
    /// [`CompiledTargetEffects::guarded`] slice.
    pub(crate) atom: EffectAtom,
}

impl fmt::Display for GuardedEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}|{}] {}", self.timing, self.guard, self.atom)
    }
}

// ---------------------------------------------------------------------------
// Local target step
// ---------------------------------------------------------------------------

/// Description of the local counter motion for a target state.
///
/// This replaces only the structural part of [`Tier3OriginKind`] that
/// describes how an active entry moves through the NFA.  The nonlocal
/// consequences (seeds, tails, matches) are in [`CompiledTargetEffects`].
///
/// [`Tier3OriginKind`]: super::Tier3OriginKind
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetStep {
    /// The entry advances without incrementing: epsilon closure from the
    /// target did not reach `CInc`.  The entry keeps its counter value
    /// and moves to the listed consuming origins.
    Advance {
        /// Consuming NFA states reachable from the target via epsilon
        /// transitions (before any `CInc`).
        new_origins: Box<[StateIdx]>,
    },
    /// The entry increments a counter: epsilon closure reached `CInc`.
    Increment {
        /// Which counter is incremented.
        counter: CounterIdx,
        /// Consuming states reachable from the target before `CInc`
        /// (the "advance" path for entries that skip the increment).
        advance_origins: Box<[StateIdx]>,
        /// Minimum counter value for this counter to break.
        min: u32,
        /// Maximum counter value for this counter (continue ceiling).
        max: u32,
        /// Consuming states reachable via the continue path after `CInc`.
        continue_origins: Box<[StateIdx]>,
    },
}

impl fmt::Display for TargetStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Advance { new_origins } => {
                write!(f, "Advance → [")?;
                for (i, o) in new_origins.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{o}")?;
                }
                write!(f, "]")
            }
            Self::Increment {
                counter,
                advance_origins,
                min,
                max,
                continue_origins,
            } => {
                write!(f, "Increment(c{counter}, {{{min},{max}}})")?;
                write!(f, " adv=[")?;
                for (i, o) in advance_origins.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{o}")?;
                }
                write!(f, "] cont=[")?;
                for (i, o) in continue_origins.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{o}")?;
                }
                write!(f, "]")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Compiled target effects
// ---------------------------------------------------------------------------

/// Complete effect description for one post-consumption NFA target.
///
/// Replaces the old "action + scattered booleans/lists" representation.
///
/// # Semantics
///
/// - **`step`**: local counter motion (Advance / Increment / None).
/// - **`immediate`**: unconditional `Now` effects from the target (e.g. a
///   direct `Match` or counter-free `MatchAtEnd`).
/// - **`on_break`**: `Now` effects valid only when an incrementing instance
///   actually breaks (e.g. break-path `Match`, `MatchAtEnd`, tails, seeds).
/// - **`guarded`**: effects with assertion-chain guards and deferred
///   `NextByte` timing that cannot be resolved immediately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompiledTargetEffects {
    /// Local counter motion for this target.
    pub(crate) step: TargetStep,
    /// Unconditional immediate effects (counter-free, no assertions).
    pub(crate) immediate: Box<[EffectAtom]>,
    /// Immediate effects gated on a counter break occurring.
    pub(crate) on_break: Box<[EffectAtom]>,
    /// Deferred or assertion-gated effects.
    pub(crate) guarded: Box<[GuardedEffect]>,
}

impl fmt::Display for CompiledTargetEffects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step={}", self.step)?;
        if !self.immediate.is_empty() {
            write!(f, " immediate=[")?;
            for (i, a) in self.immediate.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{a}")?;
            }
            write!(f, "]")?;
        }
        if !self.on_break.is_empty() {
            write!(f, " on_break=[")?;
            for (i, a) in self.on_break.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{a}")?;
            }
            write!(f, "]")?;
        }
        if !self.guarded.is_empty() {
            write!(f, " guarded=[")?;
            for (i, g) in self.guarded.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{g}")?;
            }
            write!(f, "]")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Compiled per-origin effects
// ---------------------------------------------------------------------------

/// Per-consuming-state compiled origin effects.
///
/// Uses the same `immediate` / `guarded` vocabulary as
/// [`CompiledTargetEffects`], but keyed by the **origin** consuming state
/// rather than the post-consumption target.
///
/// Used at runtime for:
/// - Dead-target fallback: when `target_effects[target.idx()]` is `None`,
///   the origin's `immediate` atoms determine whether `$ → Match` or
///   direct `Match` is reachable from the consumption point (applied via
///   [`apply_immediate_atoms()`]).
/// - Deferred assertion deposition: when a tail advances through a target,
///   its per-origin `guarded` effects are deposited as [`PendingEffect`]
///   entries (via [`enqueue_guarded_effects()`]).
#[derive(Clone, Debug)]
pub(crate) struct CompiledOriginEffects {
    /// Unconditional immediate effects: `Match` and/or `MatchAtEnd`.
    pub(crate) immediate: Box<[EffectAtom]>,
    /// Deferred assertion-gated effects (each with `EffectAtom::Match`).
    ///
    /// **Semantics: OR across entries.**  Each entry is an independent
    /// assertion-gated `Match`; any one passing suffices.
    pub(crate) guarded: Box<[GuardedEffect]>,
}

impl fmt::Display for CompiledOriginEffects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.immediate.is_empty() && self.guarded.is_empty() {
            return write!(f, "(none)");
        }
        if !self.immediate.is_empty() {
            write!(f, "immediate=[")?;
            for (i, a) in self.immediate.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{a}")?;
            }
            write!(f, "]")?;
        }
        if !self.guarded.is_empty() {
            if !self.immediate.is_empty() {
                write!(f, " ")?;
            }
            write!(f, "guarded=[")?;
            for (i, g) in self.guarded.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{g}")?;
            }
            write!(f, "]")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Pending effect (runtime)
// ---------------------------------------------------------------------------

/// A deferred effect waiting to be evaluated at the next byte boundary
/// or at end-of-input.
///
/// `prev` captures what assertions can read of the byte consumed when the
/// effect was scheduled ([`ByteProps`]): evaluating the guard needs the
/// byte *before* the position, not the one the effect is evaluated on.
/// Every assertion kind can be evaluated from it, including `(?m:^)`,
/// which reads nothing but that byte (Bug 69).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingEffect {
    /// When this effect should be evaluated.
    pub(crate) timing: EffectTiming,
    /// Condition for this effect to be valid.
    pub(crate) guard: EffectGuard,
    /// The atom to apply when the guard passes.
    ///
    /// Each `PendingEffect` carries exactly one atom.  The deposition
    /// helpers create one `PendingEffect` per atom, so multi-atom
    /// effects are represented as multiple entries in the queue.
    pub(crate) atom: EffectAtom,
    /// Properties of the byte consumed when the effect was scheduled.
    pub(crate) prev: ByteProps,
}

impl fmt::Display for PendingEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}|{}|prev={}] {}",
            self.timing, self.guard, self.prev, self.atom
        )
    }
}

// ---------------------------------------------------------------------------
// Effect deposition helpers
// ---------------------------------------------------------------------------
//
// These free functions replace the ~11 open-coded `PendingEffect`
// construction sites scattered across `tier3.rs`.  Each helper captures
// one semantic pattern of effect deposition.  Callers pass whichever
// queue is appropriate (`pending_effects_current` for first-order deposits
// during `step_slow`, `pending_effects_next` for second-order deposits
// during effect resolution).
//
// By centralising the construction here, future semantic changes (e.g.
// adjusting OR/AND guard semantics) require a single-site fix instead of
// a multi-site audit.

/// Enqueue all guarded effects from a [`CompiledTargetEffects`] or
/// [`CompiledOriginEffects`] entry as
/// [`PendingEffect`] entries in the given queue.
///
/// Each [`GuardedEffect`] becomes a separate `PendingEffect` that
/// remembers the properties of `prev_byte`, the byte just consumed.  The
/// caller decides which queue (`pending_effects_current` or
/// `pending_effects_next`) to target.
#[inline]
pub(crate) fn enqueue_guarded_effects(
    queue: &mut Vec<PendingEffect>,
    guarded: &[GuardedEffect],
    prev_byte: u8,
) {
    if guarded.is_empty() {
        return;
    }
    let prev = ByteProps::of(prev_byte);
    for ge in guarded.iter() {
        queue.push(PendingEffect {
            timing: ge.timing,
            guard: ge.guard,
            atom: ge.atom,
            prev,
        });
    }
}

/// Apply immediate-mode atoms (from [`CompiledTargetEffects::immediate`]).
///
/// Immediate atoms are unconditional, counter-free effects that fire as
/// soon as the target is reached.  Only `Match` and `MatchAtEnd` are
/// expected; other atom kinds are silently ignored (they should not
/// appear in `immediate`).
#[inline]
pub(crate) fn apply_immediate_atoms(
    atoms: &[EffectAtom],
    ever_matched: &mut bool,
    match_at_end: &mut bool,
) {
    for atom in atoms.iter() {
        match atom {
            EffectAtom::Match => *ever_matched = true,
            EffectAtom::MatchAtEnd => *match_at_end = true,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Effect resolution results
// ---------------------------------------------------------------------------

/// Actions produced by resolving pending effects at a boundary.
///
/// The caller (e.g. `chunk()` or `finish()`) reads these and applies
/// them to the matcher state.  This decouples the effect evaluation
/// from the matcher's internal state layout.
#[derive(Debug, Default)]
pub(crate) struct ResolvedActions {
    /// Seeds to apply: `(counter, origin, value)`.
    pub(crate) seeds: Vec<(CounterIdx, StateIdx, u32)>,
    /// Tail states to inject into `post_break_tails`.
    pub(crate) tails: Vec<StateIdx>,
    /// Whether an immediate match was signaled.
    pub(crate) set_match: bool,
    /// Whether a match-at-end was signaled.
    pub(crate) set_match_at_end: bool,
}

impl ResolvedActions {
    /// Reset all fields for reuse without deallocating.
    pub(crate) fn clear(&mut self) {
        self.seeds.clear();
        self.tails.clear();
        self.set_match = false;
        self.set_match_at_end = false;
    }
}

// ---------------------------------------------------------------------------
// Effect resolution: evaluate pending effects at a boundary
// ---------------------------------------------------------------------------

/// Evaluate an assertion chain against the current boundary context.
///
/// Returns `true` if all assertions in the chain pass.  An empty chain
/// (i.e. `AssertChainId::NONE`) always passes.
///
/// When `check_reachability` is `true`, also verifies that the downstream
/// path from each assertion's `out` state can reach a match — this is
/// needed for `Match`/`MatchAtEnd` effects where the assertion guards the
/// match signal itself.  When `false`, only the assertion evaluation is
/// performed — this is correct for `AddSeed`/`AddTail` effects where
/// the assertion gates a non-match action and downstream reachability is
/// irrelevant.
///
/// # Arguments
///
/// - `chain_id`: the assertion chain to evaluate.
/// - `arena`: the arena containing interned chains.
/// - `at_end`: whether we are at end-of-input.
/// - `prev`: the byte *before* the boundary (or `None` at start-of-input).
/// - `next`: the byte *after* the boundary (or `None` at end-of-input).
/// - `regex`: the compiled regex (for NFA state access and downstream
///   reachability checks).
/// - `check_reachability`: whether to verify downstream match reachability
///   after each assertion passes.
/// - `scratch`: reusable buffers for epsilon-walk reachability checks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_assert_chain(
    chain_id: AssertChainId,
    arena: &AssertChainArena,
    at_end: bool,
    prev: Option<u8>,
    next: Option<u8>,
    regex: &Regex,
    check_reachability: bool,
    scratch: &mut super::super::ReachScratch,
) -> bool {
    if chain_id == AssertChainId::NONE {
        return true;
    }
    let chain = arena.get(chain_id);
    for &assert_idx in chain {
        let State::Assert { kind, out } = regex.states.0[assert_idx] else {
            debug_assert!(
                false,
                "assert chain entry {} is not an Assert state: {:?}",
                assert_idx, regex.states.0[assert_idx]
            );
            return false;
        };
        match kind.eval(false, at_end, prev, next) {
            AssertEval::Pass => {
                if check_reachability {
                    // Check if the downstream path from this assertion's
                    // `out` can still reach a match.  This handles chained
                    // assertions (e.g. `\b → \B → $ → Match`).
                    if at_end {
                        if !super::super::DfaState::can_reach_match_at_end(
                            out, false, prev, regex, scratch,
                        ) {
                            return false;
                        }
                    } else {
                        // Mid-input: check if can_reach_match_mid from the
                        // assertion's out.
                        if !super::Tier3DfaMatcher::can_reach_match_mid(
                            out, prev, next, regex, scratch,
                        ) {
                            return false;
                        }
                    }
                }
            }
            AssertEval::Fail => return false,
            AssertEval::Defer => {
                // The assertion needs the next byte — can't resolve yet.
                // At EOI (at_end=true, next=None) this is expected for
                // some assertion kinds.  Mid-input with next=Some(b),
                // all assertions should resolve to Pass or Fail.
                debug_assert!(
                    at_end,
                    "Defer result mid-input for assert state {}: kind={kind:?}",
                    assert_idx,
                );
                return false;
            }
        }
    }
    true
}

/// Resolve a list of pending effects against the current boundary.
///
/// Evaluates each pending effect's guard (break mask + assertion chain)
/// and, if the guard passes, collects the resulting actions.
///
/// # Arguments
///
/// - `pending`: the pending effects to evaluate (drained by the caller).
/// - `timing_filter`: only evaluate effects with this timing.
/// - `arena`: assertion chain arena.
/// - `at_end`: whether we are at end-of-input.
/// - `next`: the byte after the boundary (for mid-input resolution).
/// - `regex`: the compiled regex.
///
/// Effects whose guards fail are silently dropped (they are consumed).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_pending(
    pending: &[PendingEffect],
    timing_filter: EffectTiming,
    arena: &AssertChainArena,
    at_end: bool,
    next: Option<u8>,
    regex: &Regex,
    scratch: &mut super::super::ReachScratch,
    actions: &mut ResolvedActions,
) {
    actions.clear();

    for pe in pending {
        if pe.timing != timing_filter {
            continue;
        }

        // Evaluate the assertion chain with the captured context: a byte
        // with the same properties as the one consumed back then.
        let prev = Some(pe.prev.stand_in());

        // Check downstream reachability only when the effect carries a
        // Match or MatchAtEnd atom — for AddSeed/AddTail the assertion
        // is just a gate on a non-match action.
        let has_match_atom = matches!(pe.atom, EffectAtom::Match | EffectAtom::MatchAtEnd);
        if !eval_assert_chain(
            pe.guard.assert_chain,
            arena,
            at_end,
            prev,
            next,
            regex,
            has_match_atom,
            scratch,
        ) {
            continue;
        }

        // Guard passed — apply atom.
        match pe.atom {
            EffectAtom::AddSeed {
                counter,
                origin,
                value,
            } => {
                actions.seeds.push((counter, origin, value));
            }
            EffectAtom::AddTail { origin } => {
                if !actions.tails.contains(&origin) {
                    actions.tails.push(origin);
                }
            }
            EffectAtom::Match => {
                actions.set_match = true;
            }
            EffectAtom::MatchAtEnd => {
                actions.set_match_at_end = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Debug assertions
// ---------------------------------------------------------------------------

/// Validate that no effect atom references a non-consuming origin when it
/// should reference a consuming one.
///
/// This is a debug-only check intended to be called after effect compilation.
/// The `is_consuming` closure should return `true` for states that are
/// consuming (Byte, ByteTable, etc.).
#[cfg(debug_assertions)]
pub(crate) fn debug_assert_origins_consuming(
    effects: &CompiledTargetEffects,
    is_consuming: impl Fn(StateIdx) -> bool,
) {
    // Check immediate atoms.
    for atom in effects.immediate.iter() {
        assert_atom_origins_consuming(atom, &is_consuming);
    }
    // Check on_break atoms.
    for atom in effects.on_break.iter() {
        assert_atom_origins_consuming(atom, &is_consuming);
    }
    // Check guarded atoms.
    for ge in effects.guarded.iter() {
        assert_atom_origins_consuming(&ge.atom, &is_consuming);
    }
}

#[cfg(debug_assertions)]
fn assert_atom_origins_consuming(atom: &EffectAtom, is_consuming: &impl Fn(StateIdx) -> bool) {
    match atom {
        EffectAtom::AddSeed { origin, .. } => {
            debug_assert!(
                is_consuming(*origin),
                "AddSeed origin {} is not a consuming state",
                origin
            );
        }
        EffectAtom::AddTail { origin } => {
            debug_assert!(
                is_consuming(*origin),
                "AddTail origin {} is not a consuming state",
                origin
            );
        }
        EffectAtom::Match | EffectAtom::MatchAtEnd => {}
    }
}

// ---------------------------------------------------------------------------
// Post-assert topology classification (Bug 53)
// ---------------------------------------------------------------------------

/// What is epsilon-reachable from an assertion's output, ignoring
/// consuming states.
///
/// Used to determine whether a break-deferred guarded effect can
/// soundly carry a `Match` or `MatchAtEnd` atom, or whether the
/// topology is too complex for Tier 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostAssertTopology {
    /// Match reachable through epsilon without End/EndLF assertions.
    DirectMatch,
    /// Match reachable only through End/EndLF → Match.
    PureEndMatch,
    /// Only consuming states downstream — no epsilon Match.
    ConsumingOnly,
    /// Both direct/end Match AND consuming states.  Too complex
    /// for the current effect model.
    MixedMatchAndConsuming,
    /// Both `$ → Match` AND consuming states.
    MixedEndAndConsuming,
}

impl PostAssertTopology {
    /// True when this topology is safe for Tier 3's effect model.
    pub(crate) fn is_tier3_sound(self) -> bool {
        matches!(
            self,
            Self::DirectMatch | Self::PureEndMatch | Self::ConsumingOnly
        )
    }
}

/// Classify the post-assert topology from `start` by walking epsilon
/// transitions.
fn classify_post_assert(start: StateIdx, states: &[crate::State]) -> PostAssertTopology {
    let n = states.len();
    let mut visited = vec![false; n];
    let mut stack = vec![(start, false)]; // (state, passed_through_end)
    let mut has_direct_match = false;
    let mut has_end_match = false;
    let mut has_consuming = false;
    while let Some((idx, through_end)) = stack.pop() {
        let i = idx.idx();
        if i >= n || visited[i] {
            continue;
        }
        visited[i] = true;
        match states[i] {
            crate::State::Match => {
                if through_end {
                    has_end_match = true;
                } else {
                    has_direct_match = true;
                }
            }
            crate::State::Split { out, out1 } => {
                stack.push((out, through_end));
                stack.push((out1, through_end));
            }
            crate::State::Assert { kind, out } => {
                let is_end = matches!(kind, crate::AssertKind::End | crate::AssertKind::EndLF);
                stack.push((out, through_end || is_end));
            }
            crate::State::CounterInstance { out, .. } => {
                stack.push((out, through_end));
            }
            // Consuming states and CInc break paths: stop.
            crate::State::Byte { .. }
            | crate::State::ByteCI { .. }
            | crate::State::Wildcard { .. }
            | crate::State::ByteClassStatic { .. }
            | crate::State::ByteClassCustom { .. }
            | crate::State::ByteTable { .. }
            | crate::State::CounterIncrement { .. } => {
                has_consuming = true;
            }
        }
    }
    match (has_direct_match, has_end_match, has_consuming) {
        (true, _, true) => PostAssertTopology::MixedMatchAndConsuming,
        (_, true, true) => PostAssertTopology::MixedEndAndConsuming,
        (true, _, _) => PostAssertTopology::DirectMatch,
        (_, true, _) => PostAssertTopology::PureEndMatch,
        (_, _, true) => PostAssertTopology::ConsumingOnly,
        // No match, no consuming — dead path.  Treat as consuming-only
        // (the effect will simply never fire).
        _ => PostAssertTopology::ConsumingOnly,
    }
}

/// Check that all break-deferred assertion chains in a Tier 3 analysis
/// have a post-assert topology that the current effect model can
/// represent soundly.
///
/// Returns `true` if all chains are sound (Tier 3 is safe).
/// Returns `false` if any chain has a mixed/unsupported topology
/// (pattern should fall back to Tier 4 / NFA).
pub(crate) fn check_break_deferred_soundness(
    analysis: &super::Tier3Analysis,
    states: &[crate::State],
) -> bool {
    // Bug 57: an `Advance` whose origins could not be split by assertion
    // would let threads cross assertions unchecked.
    if !analysis.effects_exact {
        return false;
    }
    for be in &*analysis.break_effects {
        for &chain_id in &be.break_deferred_chain_ids {
            let chain = analysis.assert_chain_arena.get(chain_id);
            if let Some(&assert_idx) = chain.last()
                && let crate::State::Assert { out, .. } = states[assert_idx.idx()]
            {
                let topo = classify_post_assert(out, states);
                if !topo.is_tier3_sound() {
                    return false;
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Effect compilation: Tier3OriginKind → CompiledTargetEffects
// ---------------------------------------------------------------------------

/// Compile [`CompiledTargetEffects`] for a single target from its
/// [`Tier3OriginKind`] and the global break seed table.
///
/// Reads the structural analysis computed by `compute_tier3_analysis()` and
/// translates each target's origin kind into the typed effect representation
/// used at runtime by `resolve_pending()`.
///
/// # Arguments
///
/// - `target_idx`: NFA state index of the post-consumption target.
/// - `origin_kind`: the structural action for this target.
/// - `break_seeds`: global break seed table from `Tier3Analysis`.
/// - `arena`: assertion chain arena (mutably borrowed for interning).
///
/// [`Tier3OriginKind`]: super::Tier3OriginKind
pub(crate) fn compile_target_effects(
    _target_idx: StateIdx,
    origin_kind: &super::Tier3OriginKind,
    break_seeds: &[super::Tier3BreakSeed],
    break_effects: &[BreakEffects],
    arena: &mut AssertChainArena,
) -> CompiledTargetEffects {
    match origin_kind {
        super::Tier3OriginKind::Advance {
            new_origins,
            is_match_at_end,
            is_match,
        } => {
            // Advance: no counter increment involved.
            let step = TargetStep::Advance {
                new_origins: new_origins.clone(),
            };

            // Immediate effects: direct match and/or match-at-end.
            let mut immediate = Vec::new();
            if *is_match {
                immediate.push(EffectAtom::Match);
            }
            if *is_match_at_end {
                immediate.push(EffectAtom::MatchAtEnd);
            }

            CompiledTargetEffects {
                step,
                immediate: immediate.into_boxed_slice(),
                on_break: Box::new([]),
                guarded: Box::new([]),
            }
        }

        super::Tier3OriginKind::Increment {
            counter,
            advance_origins,
            min,
            max,
            continue_origins,
            break_is_match,
            break_is_match_at_end,
            break_effects_id,
        } => {
            let step = TargetStep::Increment {
                counter: *counter,
                advance_origins: advance_origins.clone(),
                min: *min,
                max: *max,
                continue_origins: continue_origins.clone(),
            };

            // Look up the pre-interned break effects for this counter.
            let be = &break_effects[break_effects_id.idx()];

            // --- on_break: immediate effects gated on counter break ---
            let mut on_break = Vec::new();

            // Break-path direct match.
            if *break_is_match {
                on_break.push(EffectAtom::Match);
            }

            // Break-path match-at-end.
            //
            // `break_is_match_at_end` is ONLY true when `break_closure()`
            // found a pure (assertion-free) `$ → Match` path from the CInc
            // break output.  The `has_deferred` flag means OTHER branches
            // of the break epsilon closure have deferred assertions — it
            // does NOT mean the `$ → Match` sub-path is gated.  A CInc
            // break can have both a pure `$ → Match` branch and a deferred
            // `\b → consuming-state` branch via Split.
            //
            // Previous code gated this on `!be.has_deferred`, which
            // incorrectly suppressed `MatchAtEnd` for patterns like
            // `^.{2,5}(\b|$)` where the `$` branch is pure but the
            // sibling `\b` branch causes `has_deferred = true`.
            if *break_is_match_at_end {
                on_break.push(EffectAtom::MatchAtEnd);
            }

            // Pure tails: consuming states reachable from break path
            // WITHOUT deferred assertions — deposited immediately on break.
            for &tail in be.break_consuming_pure.iter() {
                on_break.push(EffectAtom::AddTail { origin: tail });
            }

            // Break seeds triggered by THIS counter's break.
            for bs in break_seeds.iter() {
                if bs.trigger == *counter && bs.deferred_asserts.is_empty() {
                    on_break.push(EffectAtom::AddSeed {
                        counter: bs.counter,
                        origin: bs.origin,
                        value: 0,
                    });
                }
            }

            // --- guarded: deferred / assertion-gated effects ---
            let mut guarded = Vec::new();

            // Break-path deferred assertions.
            //
            // When the break path has deferred assertions (e.g. `\b`,
            // `\B`), they gate access to Match or $ → Match.  At
            // runtime, these are emitted as PendingEffect entries with
            // Match atoms and evaluated via `eval_assert_chain` with
            // downstream reachability checks at the next byte boundary
            // and at end-of-input.
            //
            // We emit `EffectAtom::Match` (not `MatchAtEnd`) to align
            // with the runtime, which sets `ever_matched` when the
            // deferred assertion passes and downstream Match reachability
            // exists.  `MatchAtEnd` is reserved for contexts where the
            // match signal is only valid at end-of-input (e.g. counter-free
            // `$ → Match` paths), not for assertion-gated break paths that
            // may resolve mid-input.
            //
            // Bug 51: break_deferred_chain_ids contains independent
            // assertion chains from different NFA paths (OR semantics:
            // any one passing = match).  Each is a separate 1-element
            // chain so they are evaluated independently.  Previously
            // they were interned as a single chain (AND semantics),
            // causing false negatives when paths had contradictory
            // assertions like `\B` and `\b`.
            for &chain_id in be.break_deferred_chain_ids.iter() {
                guarded.push(GuardedEffect {
                    timing: EffectTiming::NextByte,
                    guard: EffectGuard {
                        assert_chain: chain_id,
                    },
                    atom: EffectAtom::Match,
                });
            }

            // Per-tail deferred assertions: each tail has its own
            // pre-interned chain.  Skip pure tails (chain_id == NONE).
            for dt in be.break_consuming_deferred.iter() {
                if dt.chain_id == AssertChainId::NONE {
                    // Pure tail — already handled above.
                    continue;
                }
                guarded.push(GuardedEffect {
                    timing: EffectTiming::NextByte,
                    guard: EffectGuard {
                        assert_chain: dt.chain_id,
                    },
                    atom: EffectAtom::AddTail { origin: dt.origin },
                });
            }

            // Break seeds with deferred assertions.
            for bs in break_seeds.iter() {
                if bs.trigger == *counter && !bs.deferred_asserts.is_empty() {
                    let chain_id = arena.intern(&bs.deferred_asserts);
                    guarded.push(GuardedEffect {
                        timing: EffectTiming::NextByte,
                        guard: EffectGuard {
                            assert_chain: chain_id,
                        },
                        atom: EffectAtom::AddSeed {
                            counter: bs.counter,
                            origin: bs.origin,
                            value: 0,
                        },
                    });
                }
            }

            CompiledTargetEffects {
                step,
                immediate: Box::new([]),
                on_break: on_break.into_boxed_slice(),
                guarded: guarded.into_boxed_slice(),
            }
        }
    }
}

/// A consuming state reached by epsilon transitions, with the assertions
/// that gate the path to it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct GatedOrigin {
    pub(crate) origin: StateIdx,
    /// The gating assertions on the path, sorted (all must hold).  Empty
    /// when the origin is reached unconditionally.
    pub(crate) asserts: Vec<StateIdx>,
    /// The counter whose `CounterInstance` lies on the path, if any: the
    /// origin is then the first state of that counter's body.
    pub(crate) entered: Option<CounterIdx>,
}

/// Upper bound on the number of incomparable assertion sets remembered
/// per NFA state by [`consuming_by_assertion_set`].  Alternations of
/// assertions multiply the sets (`(\\b|\\B)(\\b|\\B)…`), and the pattern
/// is attacker-controlled.
const MAX_ASSERT_SETS_PER_STATE: usize = 8;

/// True if every element of `small` is in `big`.
///
/// Both slices must be strictly increasing (sorted, no duplicates).  The
/// two are scanned once, in step: `big` is never rewound, and the scan
/// stops at the first element of `big` that is greater than the element
/// of `small` it is looking for.  O(`small.len() + big.len()`).
fn is_sorted_subset(small: &[StateIdx], big: &[StateIdx]) -> bool {
    debug_assert!(small.windows(2).all(|w| w[0] < w[1]));
    debug_assert!(big.windows(2).all(|w| w[0] < w[1]));
    if small.len() > big.len() {
        return false;
    }
    let mut big = big.iter();
    'next: for s in small {
        for b in big.by_ref() {
            match b.cmp(s) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => continue 'next,
                // `big` is sorted: `s` cannot appear further on.
                std::cmp::Ordering::Greater => return false,
            }
        }
        // `big` ran out before `s` was found.
        return false;
    }
    true
}

/// Collect the consuming states reachable from `starts` by epsilon
/// transitions, each with the sets of gating assertions under which it is
/// reached.
///
/// `gates(kind)` says whether an assertion of that kind gates the path
/// (it is recorded) or is simply walked through.  The walk follows
/// `Split`, `Assert` and `CounterInstance`, and stops at
/// `CounterIncrement` and `Match`.
///
/// An origin with several alternative assertion sets is reported once
/// per *minimal* set: OR across entries, AND within a set.  A path that
/// needs a superset of another path's assertions adds nothing, so a
/// state is only revisited with a set that none of its earlier sets is
/// contained in.  That rule is also what ends the walk on an epsilon
/// cycle (a nullable loop such as `( *)*`): coming back with the same
/// set is not a new visit.
///
/// Returns `None` if some state collects more than
/// [`MAX_ASSERT_SETS_PER_STATE`] incomparable sets.  The caller must then
/// treat the analysis as inexact.
pub(crate) fn consuming_by_assertion_set(
    starts: &[StateIdx],
    states: &[State],
    gates: impl Fn(crate::AssertKind) -> bool,
) -> Option<Vec<GatedOrigin>> {
    let mut reached: Vec<GatedOrigin> = Vec::new();
    let mut stack: Vec<(StateIdx, Vec<StateIdx>, Option<CounterIdx>)> =
        starts.iter().map(|&s| (s, Vec::new(), None)).collect();
    // Per state: the minimal assertion sets it has been reached with.
    let mut seen: Vec<Vec<Vec<StateIdx>>> = vec![Vec::new(); states.len()];
    while let Some((idx, mut asserts, entered)) = stack.pop() {
        asserts.sort_unstable();
        asserts.dedup();
        let known = &mut seen[idx.idx()];
        if known.iter().any(|k| is_sorted_subset(k, &asserts)) {
            continue;
        }
        known.retain(|k| !is_sorted_subset(&asserts, k));
        if known.len() == MAX_ASSERT_SETS_PER_STATE {
            return None;
        }
        known.push(asserts.clone());
        match states[idx.idx()] {
            State::Split { out, out1 } => {
                stack.push((out1, asserts.clone(), entered));
                stack.push((out, asserts, entered));
            }
            State::Assert { kind, out } => {
                if gates(kind) {
                    asserts.push(idx);
                }
                stack.push((out, asserts, entered));
            }
            State::CounterInstance { counter, out } => stack.push((out, asserts, Some(counter))),
            State::CounterIncrement { .. } | State::Match => {}
            State::Byte { .. }
            | State::ByteCI { .. }
            | State::Wildcard { .. }
            | State::ByteClassStatic { .. }
            | State::ByteClassCustom { .. }
            | State::ByteTable { .. } => reached.push(GatedOrigin {
                origin: idx,
                asserts,
                entered,
            }),
        }
    }

    // Keep, per origin, only the assertion sets that are still minimal:
    // an entry recorded before a smaller set reached the same origin is
    // implied by that smaller set.
    let mut minimal: Vec<GatedOrigin> = reached
        .iter()
        .filter(|r| {
            !reached.iter().any(|other| {
                other.origin == r.origin
                    && other.asserts.len() < r.asserts.len()
                    && is_sorted_subset(&other.asserts, &r.asserts)
            })
        })
        .cloned()
        .collect();
    minimal.sort();
    minimal.dedup();
    Some(minimal)
}

/// Split the consuming states reachable from `target` by epsilon
/// transitions into those reachable without crossing a deferrable
/// assertion (`plain`) and those reachable *only* through deferrable
/// assertions (`gated`, one entry per minimal assertion set).
///
/// Returns `None` if [`consuming_by_assertion_set`] gives up.
fn split_advance_origins(
    target: StateIdx,
    states: &[State],
) -> Option<(Vec<StateIdx>, Vec<GatedOrigin>)> {
    let reached =
        consuming_by_assertion_set(&[target], states, crate::AssertKind::is_dfa_deferrable)?;
    let plain: Vec<StateIdx> = reached
        .iter()
        .filter(|r| r.asserts.is_empty())
        .map(|r| r.origin)
        .collect();
    let gated: Vec<GatedOrigin> = reached
        .into_iter()
        .filter(|r| !r.asserts.is_empty())
        .collect();
    Some((plain, gated))
}

/// Restrict an `Advance` step to the origins that are reached
/// unconditionally, and turn the origins behind deferrable assertions
/// into guarded effects.
///
/// The analysis that produces `Advance { new_origins }` follows every
/// assertion.  That over-approximation used to be handed to the runtime
/// as it was, on the grounds that a tail advanced past an assertion that
/// later fails would not find its origin in the next transition and die.
/// That only holds when nothing else keeps the origin in the DFA state.
/// A counter-body origin is kept there by the counter's own instances, so
/// a post-break thread that consumed a byte and then met `\b` in front of
/// a counter entered the counter whether or not the assertion held
/// (Bug 57: `^(.{2,3}1\b)+$` matched `111111`).
///
/// A gated origin becomes:
///
/// - a guarded `AddSeed` with value 0 when the path enters a counter: the
///   thread has not consumed anything inside the body yet, and a seed is
///   applied before the next step, which then counts the next byte once
///   (the same encoding as a break seed behind an assertion);
/// - a guarded `AddTail` otherwise.
///
/// Both are resolved at the next byte like the guarded effects of a
/// counter break.  `Increment` steps are left alone: their origins lie
/// inside a counter body, where Tier 3 admits no deferrable assertion.
///
/// Returns `None` when the split gives up on a pattern with too many
/// alternative assertion sets; Tier 3 must then not be used.
fn gate_advance_origins(
    mut effects: CompiledTargetEffects,
    target: StateIdx,
    states: &[State],
    arena: &mut AssertChainArena,
) -> Option<CompiledTargetEffects> {
    let TargetStep::Advance { new_origins } = &mut effects.step else {
        return Some(effects);
    };
    let (plain, gated) = split_advance_origins(target, states)?;
    if gated.is_empty() {
        return Some(effects);
    }
    *new_origins = new_origins
        .iter()
        .copied()
        .filter(|origin| plain.contains(origin))
        .collect();
    let mut guarded = effects.guarded.into_vec();
    for g in gated {
        let atom = match g.entered {
            Some(counter) => EffectAtom::AddSeed {
                counter,
                origin: g.origin,
                value: 0,
            },
            None => EffectAtom::AddTail { origin: g.origin },
        };
        guarded.push(GuardedEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: arena.intern(&g.asserts),
            },
            atom,
        });
    }
    effects.guarded = guarded.into_boxed_slice();
    Some(effects)
}

/// Result of [`compile_all_target_effects`]: per-target effects,
/// per-origin effects, and whether the effects are exact.
pub(crate) type CompiledEffects = (
    Box<[Option<CompiledTargetEffects>]>,
    Box<[CompiledOriginEffects]>,
    bool,
);

/// Compile all target effects for a [`Tier3Analysis`].
///
/// Iterates over all targets in the analysis and compiles a
/// `CompiledTargetEffects` for each non-`None` target.  Also interns
/// each individual assert from `target_deferred_asserts` as a 1-element
/// chain so that deposit sites can emit [`PendingEffect`] entries with
/// proper chain guards.
///
/// The `arena` is passed in pre-populated with break-effect chains
/// (from [`BreakEffects`] construction).  Additional chains (target
/// deferred asserts, break-seed deferred asserts) are interned into
/// the same arena during compilation.
///
/// Returns `(per-target effects, per-state chain IDs for target deferred
/// asserts, exact)`.  The caller retains ownership of the arena.  `exact`
/// is `false` when some `Advance` could not be split by assertion (see
/// [`gate_advance_origins`]); the effects are then an over-approximation
/// and the pattern must not run on Tier 3.
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
pub(crate) fn compile_all_target_effects(
    analysis: &super::Tier3Analysis,
    states: &[crate::State],
    arena: &mut AssertChainArena,
) -> CompiledEffects {
    let mut exact = true;
    let effects: Vec<Option<CompiledTargetEffects>> = analysis
        .targets
        .iter()
        .enumerate()
        .map(|(i, target)| {
            target.as_ref().map(|kind| {
                let eff = compile_target_effects(
                    StateIdx(i as u32),
                    kind,
                    &analysis.break_seeds,
                    &analysis.break_effects,
                    arena,
                );
                let eff = match gate_advance_origins(eff.clone(), StateIdx(i as u32), states, arena)
                {
                    Some(gated) => gated,
                    None => {
                        exact = false;
                        eff
                    }
                };
                #[cfg(debug_assertions)]
                debug_assert_origins_consuming(&eff, |s| {
                    matches!(
                        states[s.idx()],
                        crate::State::Byte { .. }
                            | crate::State::ByteCI { .. }
                            | crate::State::Wildcard { .. }
                            | crate::State::ByteClassStatic { .. }
                            | crate::State::ByteClassCustom { .. }
                            | crate::State::ByteTable { .. }
                    )
                });
                eff
            })
        })
        .collect();

    // Build per-origin compiled effects: consolidate match flags and
    // deferred assertion chain IDs into a single structure per consuming
    // state.  Each individual assert from target_deferred_asserts is
    // interned as a 1-element chain so it can be used as a guard in
    // PendingEffect entries.
    let origin_effects: Vec<CompiledOriginEffects> = (0..states.len())
        .map(|i| {
            // Build immediate atoms from match flags.
            let mut immediate = Vec::new();
            if analysis.target_is_match.get(i).copied().unwrap_or(false) {
                immediate.push(EffectAtom::Match);
            }
            if analysis
                .target_is_match_at_end
                .get(i)
                .copied()
                .unwrap_or(false)
            {
                immediate.push(EffectAtom::MatchAtEnd);
            }
            // Build guarded effects from deferred assertions.
            // Each individual assert becomes a 1-element chain guarding
            // an EffectAtom::Match.
            let guarded: Vec<GuardedEffect> = analysis
                .target_deferred_asserts
                .get(i)
                .map(|asserts| {
                    asserts
                        .iter()
                        .map(|&assert_idx| {
                            let chain_id = arena.intern(&[assert_idx]);
                            GuardedEffect {
                                timing: EffectTiming::NextByte,
                                guard: EffectGuard {
                                    assert_chain: chain_id,
                                },
                                atom: EffectAtom::Match,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            CompiledOriginEffects {
                immediate: immediate.into_boxed_slice(),
                guarded: guarded.into_boxed_slice(),
            }
        })
        .collect();

    (
        effects.into_boxed_slice(),
        origin_effects.into_boxed_slice(),
        exact,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::super::ReachScratch;
    use super::*;

    #[test]
    fn test_assert_chain_arena_empty_returns_none() {
        let mut arena = AssertChainArena::new();
        let id = arena.intern(&[]);
        assert_eq!(id, AssertChainId::NONE);
        assert_eq!(arena.get(id), &[]);
        assert_eq!(arena.len(), 0);
    }

    #[test]
    fn test_assert_chain_arena_intern_dedup() {
        let mut arena = AssertChainArena::new();
        let s4 = StateIdx(4);
        let s7 = StateIdx(7);

        let id1 = arena.intern(&[s4, s7]);
        let id2 = arena.intern(&[s4, s7]);
        assert_eq!(id1, id2, "identical chains must share the same ID");

        let id3 = arena.intern(&[s7, s4]);
        assert_ne!(id1, id3, "different order → different chain");

        let id4 = arena.intern(&[s4]);
        assert_ne!(id1, id4, "different length → different chain");

        assert_eq!(arena.len(), 3);
    }

    #[test]
    fn test_assert_chain_arena_get() {
        let mut arena = AssertChainArena::new();
        let s4 = StateIdx(4);
        let s7 = StateIdx(7);

        let id = arena.intern(&[s4, s7]);
        assert_eq!(arena.get(id), &[s4, s7]);
    }

    #[test]
    fn test_effect_guard_is_always() {
        assert!(EffectGuard::ALWAYS.is_always());

        let assert_gated = EffectGuard {
            assert_chain: AssertChainId(0),
        };
        assert!(!assert_gated.is_always());
    }

    #[test]
    fn test_effect_timing_display() {
        assert_eq!(format!("{}", EffectTiming::NextByte), "next_byte");
    }

    #[test]
    fn test_effect_atom_display() {
        let seed = EffectAtom::AddSeed {
            counter: CounterIdx(0),
            origin: StateIdx(5),
            value: 1,
        };
        assert_eq!(format!("{seed}"), "AddSeed(c0, origin:5, val=1)");

        let tail = EffectAtom::AddTail {
            origin: StateIdx(3),
        };
        assert_eq!(format!("{tail}"), "AddTail(origin:3)");

        assert_eq!(format!("{}", EffectAtom::Match), "Match");
        assert_eq!(format!("{}", EffectAtom::MatchAtEnd), "MatchAtEnd");
    }

    #[test]
    fn test_guarded_effect_display() {
        let ge = GuardedEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: AssertChainId(0),
            },
            atom: EffectAtom::Match,
        };
        assert_eq!(format!("{ge}"), "[next_byte|asserts=chain#0] Match");
    }

    #[test]
    fn test_compiled_target_effects_display() {
        let cte = CompiledTargetEffects {
            step: TargetStep::Advance {
                new_origins: vec![StateIdx(1), StateIdx(2)].into_boxed_slice(),
            },
            immediate: vec![EffectAtom::MatchAtEnd].into_boxed_slice(),
            on_break: vec![].into_boxed_slice(),
            guarded: vec![].into_boxed_slice(),
        };
        let s = format!("{cte}");
        assert!(s.contains("Advance → [1, 2]"));
        assert!(s.contains("MatchAtEnd"));
    }

    #[test]
    fn test_pending_effect_display() {
        let pe = PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard::ALWAYS,
            atom: EffectAtom::AddTail {
                origin: StateIdx(3),
            },
            prev: ByteProps::WORD,
        };
        let s = format!("{pe}");
        assert!(s.contains("next_byte"));
        assert!(s.contains("always"));
        assert!(s.contains("prev=word"));
        assert!(s.contains("AddTail(origin:3)"));
    }

    #[test]
    fn test_target_step_display() {
        let adv = TargetStep::Advance {
            new_origins: vec![StateIdx(1)].into_boxed_slice(),
        };
        assert_eq!(format!("{adv}"), "Advance → [1]");

        let inc = TargetStep::Increment {
            counter: CounterIdx(0),
            advance_origins: vec![StateIdx(1)].into_boxed_slice(),
            min: 2,
            max: 5,
            continue_origins: vec![StateIdx(3)].into_boxed_slice(),
        };
        let s = format!("{inc}");
        assert!(s.contains("Increment(c0, {2,5})"));
        assert!(s.contains("adv=[1]"));
        assert!(s.contains("cont=[3]"));
    }

    // -----------------------------------------------------------------------
    // Semantic tests for resolve_pending() and eval_assert_chain()
    // -----------------------------------------------------------------------

    /// Build a regex with the counting-tier reachability used by these
    /// synthetic effect tests, even when the pattern has no counters.
    fn build_regex(pattern: &str) -> crate::Regex {
        let config = crate::RegexConfig {
            tier3: true,
            ..Default::default()
        };
        let mut regex =
            crate::Regex::with_config(pattern, config).expect("builder should accept the pattern");
        if regex.state_can_reach_match.is_empty() {
            regex.state_can_reach_match =
                crate::RegexBuilder::compute_can_reach_match(&regex.states.0);
        }
        regex
    }

    /// Build a compiled `Regex` with custom unroll limit (test helper).
    fn build_regex_unroll(pattern: &str, unroll: usize) -> crate::Regex {
        crate::Regex::with_config(
            pattern,
            crate::RegexConfig {
                max_unroll_states: unroll,
                tier3: true,
                ..Default::default()
            },
        )
        .expect("builder should accept the pattern")
    }

    /// Find the first NFA state index with `State::Assert { kind, .. }`
    /// matching the given `AssertKind`.
    fn find_assert_state(regex: &crate::Regex, target_kind: crate::AssertKind) -> StateIdx {
        for (i, state) in regex.states.0.iter().enumerate() {
            if let crate::State::Assert { kind, .. } = state
                && *kind == target_kind
            {
                return StateIdx(i as u32);
            }
        }
        panic!("no Assert({target_kind:?}) state found in regex");
    }

    #[test]
    fn test_resolve_pending_unconditional_match() {
        let regex = build_regex("a");
        let arena = AssertChainArena::new();
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard::ALWAYS,
            atom: EffectAtom::Match,
            prev: ByteProps::NONE,
        }];
        // Should resolve regardless of boundary context.
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'x'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(actions.set_match, "unconditional Match should resolve");
        assert!(!actions.set_match_at_end);
        assert!(actions.seeds.is_empty());
        assert!(actions.tails.is_empty());
    }

    #[test]
    fn test_resolve_pending_assert_chain_passes() {
        // Pattern `a\b$`: after consuming `a`, the \b assert leads to
        // `$ → Match`.  Use AddTail to test the assertion guard without
        // the downstream match reachability check (which is skipped for
        // non-match atoms).
        let regex = build_regex(r"a\b");
        let wb_state = find_assert_state(&regex, crate::AssertKind::WordAscii);
        let mut arena = AssertChainArena::new();
        let chain_id = arena.intern(&[wb_state]);
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: chain_id,
            },
            atom: EffectAtom::AddTail {
                origin: StateIdx(0),
            },
            // prev byte is word
            prev: ByteProps::WORD,
        }];
        // next byte is non-word → boundary exists → \b passes
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b' '),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(
            !actions.tails.is_empty(),
            "\\b should pass at word→non-word boundary"
        );
    }

    #[test]
    fn test_resolve_pending_assert_chain_fails() {
        // Same pattern `a\b`, but boundary condition NOT met: word→word.
        let regex = build_regex(r"a\b");
        let wb_state = find_assert_state(&regex, crate::AssertKind::WordAscii);
        let mut arena = AssertChainArena::new();
        let chain_id = arena.intern(&[wb_state]);
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: chain_id,
            },
            atom: EffectAtom::AddTail {
                origin: StateIdx(0),
            },
            // prev byte is word
            prev: ByteProps::WORD,
        }];
        // next byte is also word → no boundary → \b fails
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'a'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(
            actions.tails.is_empty(),
            "\\b should fail at word→word (no boundary)"
        );
    }

    #[test]
    fn test_resolve_pending_contradictory_or_alternatives() {
        // Two pending effects for the same action — one guarded by \b,
        // one guarded by \B.  At ANY boundary, exactly one should resolve
        // (OR semantics via multiple effects).
        // Use AddTail atoms to avoid downstream reachability checks.
        let regex = build_regex(r"a\b|a\B");
        let wb = find_assert_state(&regex, crate::AssertKind::WordAscii);
        let nwb = find_assert_state(&regex, crate::AssertKind::WordAsciiNegate);

        let mut arena = AssertChainArena::new();
        let wb_chain = arena.intern(&[wb]);
        let nwb_chain = arena.intern(&[nwb]);

        let make_effects = || {
            vec![
                PendingEffect {
                    timing: EffectTiming::NextByte,
                    guard: EffectGuard {
                        assert_chain: wb_chain,
                    },
                    atom: EffectAtom::AddTail {
                        origin: StateIdx(0),
                    },
                    prev: ByteProps::WORD,
                },
                PendingEffect {
                    timing: EffectTiming::NextByte,
                    guard: EffectGuard {
                        assert_chain: nwb_chain,
                    },
                    atom: EffectAtom::AddTail {
                        origin: StateIdx(1),
                    },
                    prev: ByteProps::WORD,
                },
            ]
        };

        // Word → non-word: \b passes, \B fails — one tail should resolve.
        let effects1 = make_effects();
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects1,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b' '),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(
            !actions.tails.is_empty(),
            "OR alternatives: \\b should pass at word→non-word"
        );
        assert!(
            actions.tails.contains(&StateIdx(0)),
            "\\b tail should be present"
        );

        // Word → word: \b fails, \B passes — other tail should resolve.
        let effects2 = make_effects();
        let mut actions2 = ResolvedActions::default();
        resolve_pending(
            &effects2,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'a'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions2,
        );
        assert!(
            !actions2.tails.is_empty(),
            "OR alternatives: \\B should pass at word→word"
        );
        assert!(
            actions2.tails.contains(&StateIdx(1)),
            "\\B tail should be present"
        );
    }

    #[test]
    fn test_resolve_pending_conjunctive_chain() {
        // A single chain of [\b, \B] (AND semantics).
        // \b and \B are contradictory — AND can never pass.
        // Use AddTail to avoid downstream reachability checks.
        let regex = build_regex(r"a\b|a\B");
        let wb = find_assert_state(&regex, crate::AssertKind::WordAscii);
        let nwb = find_assert_state(&regex, crate::AssertKind::WordAsciiNegate);

        let mut arena = AssertChainArena::new();
        // Intern as a single chain with both (AND semantics).
        let and_chain = arena.intern(&[wb, nwb]);

        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: and_chain,
            },
            atom: EffectAtom::AddTail {
                origin: StateIdx(0),
            },
            prev: ByteProps::WORD,
        }];

        // Word → non-word: \b passes but \B fails → AND fails.
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b' '),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(
            actions.tails.is_empty(),
            "AND chain of \\b+\\B should never pass"
        );

        // Word → word: \b fails → AND fails immediately.
        let mut actions2 = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'a'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions2,
        );
        assert!(
            actions2.tails.is_empty(),
            "AND chain of \\b+\\B should never pass (2)"
        );
    }

    #[test]
    fn test_resolve_pending_add_tail() {
        let regex = build_regex("a");
        let arena = AssertChainArena::new();
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard::ALWAYS,
            atom: EffectAtom::AddTail {
                origin: StateIdx(5),
            },
            prev: ByteProps::NONE,
        }];
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'x'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert_eq!(actions.tails, vec![StateIdx(5)]);
        assert!(!actions.set_match);
    }

    #[test]
    fn test_resolve_pending_add_seed() {
        let regex = build_regex("a");
        let arena = AssertChainArena::new();
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard::ALWAYS,
            atom: EffectAtom::AddSeed {
                counter: CounterIdx(0),
                origin: StateIdx(3),
                value: 1,
            },
            prev: ByteProps::NONE,
        }];
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'x'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert_eq!(actions.seeds.len(), 1);
        assert_eq!(actions.seeds[0], (CounterIdx(0), StateIdx(3), 1));
        assert!(!actions.set_match);
    }

    #[test]
    fn test_resolve_pending_match_at_end_atom() {
        // MatchAtEnd atom sets set_match_at_end, not set_match.
        let regex = build_regex("a");
        let arena = AssertChainArena::new();
        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard::ALWAYS,
            atom: EffectAtom::MatchAtEnd,
            prev: ByteProps::NONE,
        }];
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'x'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(!actions.set_match, "MatchAtEnd should not set set_match");
        assert!(
            actions.set_match_at_end,
            "MatchAtEnd should set set_match_at_end"
        );
    }

    // -----------------------------------------------------------------------
    // EndLF deferred assertion test (non-word-boundary deferred assert)
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_pending_endlf_at_end() {
        // EndLF (`(?m:$)`) does not depend on `prev` at all — it checks
        // `at_end || next == Some(b'\n')`.  When resolved at EOI with
        // `at_end=true`, it should pass regardless of prev_was_word.
        let regex = build_regex(r"(?m:a$)");
        let mut arena = AssertChainArena::new();
        // Find the EndLF assert state.
        let endlf_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::EndLF,
                        ..
                    }
                )
            })
            .expect("pattern should contain EndLF");
        let chain_id = arena.intern(&[crate::StateIdx(endlf_idx as u32)]);

        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: chain_id,
            },
            atom: EffectAtom::Match,
            prev: ByteProps::WORD,
        }];
        // At EOI: EndLF passes (at_end=true).
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            true, // at_end
            None, // no next byte
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(actions.set_match, "EndLF should pass at EOI");
    }

    #[test]
    fn test_resolve_pending_endlf_mid_input_newline() {
        // EndLF passes mid-input when next byte is '\n'.
        let regex = build_regex(r"(?m:a$)");
        let mut arena = AssertChainArena::new();
        let endlf_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::EndLF,
                        ..
                    }
                )
            })
            .expect("pattern should contain EndLF");
        let chain_id = arena.intern(&[crate::StateIdx(endlf_idx as u32)]);

        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: chain_id,
            },
            atom: EffectAtom::Match,
            prev: ByteProps::WORD,
        }];
        // Mid-input with next='\n': EndLF should pass.
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,       // not at_end
            Some(b'\n'), // next byte is newline
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(actions.set_match, "EndLF should pass when next is newline");
    }

    #[test]
    fn test_resolve_pending_endlf_mid_input_non_newline() {
        // EndLF fails mid-input when next byte is not '\n'.
        let regex = build_regex(r"(?m:a$)");
        let mut arena = AssertChainArena::new();
        let endlf_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::EndLF,
                        ..
                    }
                )
            })
            .expect("pattern should contain EndLF");
        let chain_id = arena.intern(&[crate::StateIdx(endlf_idx as u32)]);

        let effects = vec![PendingEffect {
            timing: EffectTiming::NextByte,
            guard: EffectGuard {
                assert_chain: chain_id,
            },
            atom: EffectAtom::Match,
            prev: ByteProps::NONE,
        }];
        // Mid-input with next='x': EndLF should fail.
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,      // not at_end
            Some(b'x'), // next byte is not newline
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(
            !actions.set_match,
            "EndLF should fail when next is not newline"
        );
    }

    // -----------------------------------------------------------------------
    // Queue lifecycle: second-order scheduling
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_pending_seeds_survive_resolution() {
        // Verify that AddSeed atoms are collected by resolve_pending()
        // and that the caller can feed them back into the counter system.
        // This tests the queue contract: resolve → actions.seeds → deposit.
        let regex = build_regex("a");
        let arena = AssertChainArena::new();
        let effects = vec![
            PendingEffect {
                timing: EffectTiming::NextByte,
                guard: EffectGuard::ALWAYS,
                atom: EffectAtom::AddSeed {
                    counter: crate::CounterIdx(0),
                    origin: crate::StateIdx(1),
                    value: 0,
                },
                prev: ByteProps::NONE,
            },
            PendingEffect {
                timing: EffectTiming::NextByte,
                guard: EffectGuard::ALWAYS,
                atom: EffectAtom::AddTail {
                    origin: crate::StateIdx(2),
                },
                prev: ByteProps::NONE,
            },
            PendingEffect {
                timing: EffectTiming::NextByte,
                guard: EffectGuard::ALWAYS,
                atom: EffectAtom::Match,
                prev: ByteProps::NONE,
            },
        ];
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'x'),
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        // All three atom kinds should be collected.
        assert_eq!(actions.seeds.len(), 1, "one seed");
        assert_eq!(actions.seeds[0].0, crate::CounterIdx(0));
        assert_eq!(actions.seeds[0].1, crate::StateIdx(1));
        assert_eq!(actions.seeds[0].2, 0);
        assert_eq!(actions.tails.len(), 1, "one tail");
        assert_eq!(actions.tails[0], crate::StateIdx(2));
        assert!(actions.set_match, "match signal");
    }

    #[test]
    fn test_resolve_pending_failed_guard_drops_all_atom_kinds() {
        // Verify that when a guard fails, ALL atom kinds are dropped —
        // not just Match but also AddSeed and AddTail.
        let regex = build_regex(r"\ba");
        let mut arena = AssertChainArena::new();
        let wb_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::WordAscii,
                        ..
                    }
                )
            })
            .expect("pattern should contain \\b");
        let chain_id = arena.intern(&[crate::StateIdx(wb_idx as u32)]);

        let effects = vec![
            PendingEffect {
                timing: EffectTiming::NextByte,
                guard: EffectGuard {
                    assert_chain: chain_id,
                },
                atom: EffectAtom::AddSeed {
                    counter: crate::CounterIdx(0),
                    origin: crate::StateIdx(1),
                    value: 0,
                },
                // \b at word→word boundary: fails
                prev: ByteProps::WORD,
            },
            PendingEffect {
                timing: EffectTiming::NextByte,
                guard: EffectGuard {
                    assert_chain: chain_id,
                },
                atom: EffectAtom::AddTail {
                    origin: crate::StateIdx(2),
                },
                prev: ByteProps::WORD,
            },
        ];
        let mut actions = ResolvedActions::default();
        resolve_pending(
            &effects,
            EffectTiming::NextByte,
            &arena,
            false,
            Some(b'a'), // word char → word→word, \b fails
            &regex,
            &mut ReachScratch::new(),
            &mut actions,
        );
        assert!(actions.seeds.is_empty(), "seed should be dropped");
        assert!(actions.tails.is_empty(), "tail should be dropped");
        assert!(!actions.set_match);
    }

    // -----------------------------------------------------------------------
    // Post-assert topology classification (Bug 53)
    // -----------------------------------------------------------------------

    #[test]
    fn test_post_assert_direct_match() {
        // Pattern: `\ba` — \b directly before Match-reachable path.
        // The \b output goes to consuming 'a', but let's test a
        // simpler shape: assert → Match.
        let regex = build_regex(r"\b");
        // \b → Match: the assert output goes to Match.
        let assert_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::WordAscii,
                        ..
                    }
                )
            })
            .expect("should have \\b");
        let out = match regex.states.0[assert_idx] {
            crate::State::Assert { out, .. } => out,
            _ => unreachable!(),
        };
        let topo = classify_post_assert(out, &regex.states.0);
        // \b's output leads to Match directly.
        assert_eq!(topo, PostAssertTopology::DirectMatch);
        assert!(topo.is_tier3_sound());
    }

    #[test]
    fn test_post_assert_pure_end_match() {
        // Pattern: `a$` — $ → Match. From $'s output, Match is
        // reachable only through End assertion.
        let regex = build_regex(r"a$");
        let end_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::End,
                        ..
                    }
                )
            })
            .expect("should have $");
        let out = match regex.states.0[end_idx] {
            crate::State::Assert { out, .. } => out,
            _ => unreachable!(),
        };
        // From $'s output: directly Match (through_end was already set
        // by the caller, so from this point it's DirectMatch).
        let topo = classify_post_assert(out, &regex.states.0);
        assert_eq!(topo, PostAssertTopology::DirectMatch);
    }

    #[test]
    fn test_post_assert_consuming_only() {
        // Pattern with assert → consuming state, no Match.
        // `\ba` — \b output → Byte('a') (consuming).
        let regex = build_regex(r"\ba");
        let assert_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::WordAscii,
                        ..
                    }
                )
            })
            .expect("should have \\b");
        let out = match regex.states.0[assert_idx] {
            crate::State::Assert { out, .. } => out,
            _ => unreachable!(),
        };
        let topo = classify_post_assert(out, &regex.states.0);
        assert_eq!(topo, PostAssertTopology::ConsumingOnly);
        assert!(topo.is_tier3_sound());
    }

    #[test]
    fn test_post_assert_mixed_end_and_consuming() {
        // Pattern: `\B(a|$)` — \B output → Split → (Byte('a') | $ → Match)
        // This is a mixed topology: consuming + end-match.
        let regex = build_regex(r"\B(a|$)");
        let assert_idx = regex
            .states
            .iter()
            .position(|s| {
                matches!(
                    s,
                    crate::State::Assert {
                        kind: crate::AssertKind::WordAsciiNegate,
                        ..
                    }
                )
            })
            .expect("should have \\B");
        let out = match regex.states.0[assert_idx] {
            crate::State::Assert { out, .. } => out,
            _ => unreachable!(),
        };
        let topo = classify_post_assert(out, &regex.states.0);
        assert_eq!(topo, PostAssertTopology::MixedEndAndConsuming);
        assert!(!topo.is_tier3_sound());
    }

    #[test]
    fn test_check_break_deferred_soundness_rejects_mixed() {
        // Pattern from Bug 53: ^.{7,8}\B(?:\b|c)?a{0,2}$ (the post-mortem's
        // `(\b)?` is removed before compilation, `hir_optimize`).
        // The break path from c0 goes through \B to a mixed topology
        // (consuming a{0,2} + $ → Match).
        let regex = build_regex_unroll(r"^.{7,8}\B(?:\b|c)?a{0,2}$", 0);
        let analysis = regex
            .tier3_analysis
            .as_ref()
            .expect("tier3_analysis should be computed even if rejected");
        let sound = check_break_deferred_soundness(analysis, &regex.states.0);
        assert!(!sound, "Bug 53 pattern should be rejected");
    }

    #[test]
    fn test_check_break_deferred_soundness_accepts_pure() {
        // Pattern: ^.{3,5}\b$ — \b directly before $ → Match.
        // The break path has \b → $ → Match: pure end-match topology.
        let regex = build_regex_unroll(r"^.{3,5}\b$", 0);
        let analysis = regex
            .tier3_analysis
            .as_ref()
            .expect("tier3_analysis should be computed");
        let sound = check_break_deferred_soundness(analysis, &regex.states.0);
        assert!(sound, "pure \\b$ pattern should be accepted");
    }

    // -----------------------------------------------------------------------
    // Assertion-set walk and guarded Advance origins (Bugs 57, 59)
    // -----------------------------------------------------------------------

    /// Indices of the consuming states that accept `byte` only (not `!`),
    /// i.e. the literal states for that byte.
    fn literal_states(re: &crate::Regex, byte: u8) -> Vec<StateIdx> {
        (0..re.states.0.len() as u32)
            .map(StateIdx)
            .filter(|&s| match re.states[s] {
                State::Byte { byte: b, .. } => b == byte,
                _ => false,
            })
            .collect()
    }

    /// The break output of the pattern's first `CounterIncrement`.
    fn first_break_out(re: &crate::Regex) -> StateIdx {
        re.states
            .0
            .iter()
            .find_map(|s| match *s {
                State::CounterIncrement { out1, .. } => Some(out1),
                _ => None,
            })
            .expect("pattern has a counter")
    }

    /// Indices of the assertion states of the given kind.
    fn assert_states(re: &crate::Regex, kind: crate::AssertKind) -> Vec<StateIdx> {
        (0..re.states.0.len() as u32)
            .map(StateIdx)
            .filter(|&s| matches!(re.states[s], State::Assert { kind: k, .. } if k == kind))
            .collect()
    }

    /// Shorthand: a sorted set of state indices.
    fn set(indices: &[u32]) -> Vec<StateIdx> {
        indices.iter().map(|&i| StateIdx(i)).collect()
    }

    #[test]
    fn test_is_sorted_subset() {
        // The empty set is a subset of everything, including itself.
        assert!(is_sorted_subset(&set(&[]), &set(&[])));
        assert!(is_sorted_subset(&set(&[]), &set(&[3])));
        assert!(!is_sorted_subset(&set(&[3]), &set(&[])));

        // Equal sets, and proper subsets taken from the start, the
        // middle and the end.
        assert!(is_sorted_subset(&set(&[1, 4, 9]), &set(&[1, 4, 9])));
        assert!(is_sorted_subset(&set(&[1]), &set(&[1, 4, 9])));
        assert!(is_sorted_subset(&set(&[4]), &set(&[1, 4, 9])));
        assert!(is_sorted_subset(&set(&[9]), &set(&[1, 4, 9])));
        assert!(is_sorted_subset(&set(&[1, 9]), &set(&[1, 4, 9])));
        assert!(is_sorted_subset(&set(&[4, 9]), &set(&[1, 4, 9])));

        // A missing element below, between and above the elements of
        // the larger set.
        assert!(!is_sorted_subset(&set(&[0]), &set(&[1, 4, 9])));
        assert!(!is_sorted_subset(&set(&[2]), &set(&[1, 4, 9])));
        assert!(!is_sorted_subset(&set(&[10]), &set(&[1, 4, 9])));
        assert!(!is_sorted_subset(&set(&[1, 5]), &set(&[1, 4, 9])));
        assert!(!is_sorted_subset(&set(&[1, 4, 10]), &set(&[1, 4, 9])));

        // More elements than the other set, a superset, disjoint sets.
        assert!(!is_sorted_subset(&set(&[1, 4, 9]), &set(&[1, 4])));
        assert!(!is_sorted_subset(&set(&[1, 4, 9]), &set(&[4, 9])));
        assert!(!is_sorted_subset(&set(&[2, 3]), &set(&[1, 4])));
    }

    #[test]
    fn test_is_sorted_subset_matches_naive_definition() {
        // Every pair of subsets of a seven-element universe.
        let universe: [u32; 7] = [0, 2, 3, 5, 8, 9, 13];
        let subsets: Vec<Vec<StateIdx>> = (0u32..1 << universe.len())
            .map(|mask| {
                universe
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| mask & (1 << i) != 0)
                    .map(|(_, &v)| StateIdx(v))
                    .collect()
            })
            .collect();
        for small in &subsets {
            for big in &subsets {
                let expected = small.iter().all(|s| big.contains(s));
                assert_eq!(
                    is_sorted_subset(small, big),
                    expected,
                    "{small:?} ⊆ {big:?}"
                );
            }
        }
    }

    #[test]
    fn test_assertion_set_walk_ends_on_epsilon_cycle() {
        // `( *)*` is a nullable loop: an epsilon cycle right after the
        // counter's break.  The walk must come back with both consuming
        // states, reached unconditionally (Bug 59).
        let re = build_regex_unroll("x{2,3}( *)*y", 0);
        let reached = consuming_by_assertion_set(&[first_break_out(&re)], &re.states.0, |_| true)
            .expect("walk terminates within its bound");
        let origins: Vec<StateIdx> = reached.iter().map(|r| r.origin).collect();
        let mut expected = literal_states(&re, b' ');
        expected.extend(literal_states(&re, b'y'));
        expected.sort();
        assert_eq!(origins, expected);
        assert!(reached.iter().all(|r| r.asserts.is_empty()));

        // The pattern from the fuzz run compiles, and with all counters
        // kept (the configuration that used to run out of memory).
        let re = build_regex_unroll("^y{4,30}((x| *| +))*$", 0);
        assert!(re.tier3_analysis.as_ref().is_some_and(|a| a.effects_exact));
    }

    #[test]
    fn test_assertion_set_walk_keeps_minimal_sets() {
        // `y` is reached through `\b` alone or through `\b\B`.  The second
        // path needs a superset of the first path's assertions, so it
        // adds nothing.  The `z` branch keeps the group: `(\B|)` alone
        // matches what the empty regex does and is removed before
        // compilation (`hir_optimize`).
        let re = build_regex_unroll("x{2,3}\\b(\\B|z|)y", 0);
        let reached = consuming_by_assertion_set(
            &[first_break_out(&re)],
            &re.states.0,
            crate::AssertKind::is_dfa_deferrable,
        )
        .unwrap();
        let word = assert_states(&re, crate::AssertKind::WordAscii);
        assert_eq!(word.len(), 1);
        assert_eq!(
            assert_states(&re, crate::AssertKind::WordAsciiNegate).len(),
            1
        );
        let y = literal_states(&re, b'y')[0];
        let at_y: Vec<_> = reached.iter().filter(|r| r.origin == y).collect();
        assert_eq!(at_y.len(), 1, "{reached:?}");
        assert_eq!(at_y[0].asserts, word);
        assert_eq!(at_y[0].entered, None);

        // Two different assertions in front of the same state are
        // alternatives: both sets are kept.
        let re = build_regex_unroll("x{2,3}(\\b|\\B)y", 0);
        let reached = consuming_by_assertion_set(
            &[first_break_out(&re)],
            &re.states.0,
            crate::AssertKind::is_dfa_deferrable,
        )
        .unwrap();
        assert_eq!(reached.len(), 2, "{reached:?}");
        assert!(reached.iter().all(|r| r.asserts.len() == 1));
        assert_ne!(reached[0].asserts, reached[1].asserts);
    }

    #[test]
    fn test_assertion_set_walk_is_bounded() {
        // Each `(\b|\B|z)` doubles the number of incomparable assertion
        // sets in front of `y`.  Three groups give eight, which is the
        // limit; four give sixteen and the walk gives up.  The `z` branch
        // keeps the groups apart: identical zero-width groups next to each
        // other would be merged into one before compilation.
        let three = build_regex_unroll("x{2,3}(\\b|\\B|z)(\\b|\\B|z)(\\b|\\B|z)y", 0);
        let reached = consuming_by_assertion_set(
            &[first_break_out(&three)],
            &three.states.0,
            crate::AssertKind::is_dfa_deferrable,
        )
        .expect("eight sets are within the bound");
        let y = literal_states(&three, b'y')[0];
        let at_y = reached.iter().filter(|r| r.origin == y).count();
        assert_eq!(at_y, MAX_ASSERT_SETS_PER_STATE, "{reached:?}");

        let four = build_regex_unroll("x{2,3}(\\b|\\B|z)(\\b|\\B|z)(\\b|\\B|z)(\\b|\\B|z)y", 0);
        assert!(
            consuming_by_assertion_set(
                &[first_break_out(&four)],
                &four.states.0,
                crate::AssertKind::is_dfa_deferrable,
            )
            .is_none()
        );
        // Such a pattern must not run on Tier 3: its effects are not exact.
        let analysis = four.tier3_analysis.as_ref().expect("analysis is kept");
        assert!(!analysis.effects_exact);
        assert!(!check_break_deferred_soundness(analysis, &four.states.0));
        assert!(!four.tier3_eligible);
    }

    #[test]
    fn test_advance_behind_assertion_is_guarded_seed() {
        // After the break, `1` is consumed and `\b` stands in front of
        // the loop back into the counter.  The body state must not be an
        // unconditional origin of that step; entering the counter is a
        // seed guarded by the assertion (Bug 57).
        let re = build_regex_unroll("^(.{2,3}1\\b)+$", 0);
        let analysis = re.tier3_analysis.as_ref().unwrap();
        let word = assert_states(&re, crate::AssertKind::WordAscii)[0];
        let effects = analysis.target_effects[word.idx()]
            .as_ref()
            .expect("the assertion is the target of `1`");
        let TargetStep::Advance { new_origins } = &effects.step else {
            panic!("expected an Advance step, got {}", effects.step);
        };
        assert!(new_origins.is_empty(), "{new_origins:?}");
        assert_eq!(effects.guarded.len(), 1);
        let guarded = &effects.guarded[0];
        assert_eq!(
            analysis.assert_chain_arena.get(guarded.guard.assert_chain),
            &[word][..]
        );
        let body = (0..re.states.0.len() as u32)
            .map(StateIdx)
            .find(|&s| matches!(re.states[s], State::Wildcard { .. }))
            .unwrap();
        assert!(
            matches!(
                guarded.atom,
                EffectAtom::AddSeed { origin, value: 0, .. } if origin == body
            ),
            "{}",
            guarded.atom
        );
    }

    #[test]
    fn test_advance_behind_assertion_is_guarded_tail() {
        // Outside a counter the origin behind the assertion is a guarded
        // tail; an origin that is also reachable without the assertion
        // stays unconditional.
        let re = build_regex_unroll("^a{2,3}b(\\bc|d)", 0);
        let analysis = re.tier3_analysis.as_ref().unwrap();
        let after_b = match re.states[literal_states(&re, b'b')[0]] {
            State::Byte { out, .. } => out,
            _ => unreachable!(),
        };
        let effects = analysis.target_effects[after_b.idx()].as_ref().unwrap();
        let TargetStep::Advance { new_origins } = &effects.step else {
            panic!("expected an Advance step, got {}", effects.step);
        };
        assert_eq!(&new_origins[..], &literal_states(&re, b'd')[..]);
        assert_eq!(effects.guarded.len(), 1);
        let c = literal_states(&re, b'c')[0];
        assert!(
            matches!(effects.guarded[0].atom, EffectAtom::AddTail { origin } if origin == c),
            "{}",
            effects.guarded[0].atom
        );
    }
}

//! Checks of the soundness claims of `plans/compiled-control.md`
//! (section 15), made before the variant exists, against the exact grouped
//! engine.
//!
//! 1. *Largest count only*: for a `{min,}` counter, or a finite counter
//!    whose break reaches `Match` through splits alone, keeping only the
//!    largest count of every row never changes an answer.  Checked by
//!    projecting the exact stream's rows after every byte.
//! 2. *Single count*: if no explored transition gives a row of a scope two
//!    live sources, no row of that scope ever holds two counts.
//! 3. *Subsumption*: pruning live sets by the simulation relation gives the
//!    same minimal automaton as not pruning.
//!
//! Each check has a negative control: the same check applied where the
//! condition does not hold must find a difference.
//!
//! [`Abs`] is a model of the variant's construction (live sets, byte
//! classes, outcomes), written for these checks.  When the construction
//! itself lands (milestone C1) the checks move onto it and the model goes.

use std::collections::HashMap;

use super::exact::{GroupedScratch, GroupedStream, Sweep, accepts};
use super::{GroupedNfaPlan, Increment, Op, Scope, Succ};
use crate::{AssertEval, AssertKind, GroupedNfaMode, Regex, RegexConfig, StateIdx};

const MATCH: u32 = u32::MAX;

fn set(bits: &mut [u64], n: u32) {
    bits[n as usize / 64] |= 1 << (n % 64);
}

fn next_bit(bits: &[u64], from: usize) -> Option<usize> {
    let mut w = from / 64;
    if w >= bits.len() {
        return None;
    }
    let mut word = bits[w] & (u64::MAX << (from % 64));
    loop {
        if word != 0 {
            return Some(w * 64 + word.trailing_zeros() as usize);
        }
        w += 1;
        if w >= bits.len() {
            return None;
        }
        word = bits[w];
    }
}

fn outcomes(inc: Increment) -> Vec<(bool, bool)> {
    let mut v = Vec::new();
    match inc {
        Increment::Finite { min, max } => {
            if min >= 2 && max >= 2 {
                v.push((true, false));
            }
            v.push((false, true));
            if max >= 2 {
                v.push((true, true));
            }
        }
        Increment::Saturating { min } => {
            if min >= 2 {
                v.push((true, false));
            }
            v.push((true, true));
        }
    }
    v
}

/// The abstract machine of a plan: classes and the step on live sets.
struct Abs<'a> {
    regex: &'a Regex,
    plan: &'a GroupedNfaPlan,
    /// Words of a live-set bitmap.
    a: usize,
    kinds: Vec<AssertKind>,
    /// Representative of each previous-byte class; `[0]` is the start.
    prev_reps: Vec<Option<u8>>,
    prev_class: [usize; 256],
    /// Representative of each byte class.
    reps: Vec<u8>,
    counters: usize,
}

impl<'a> Abs<'a> {
    fn new(regex: &'a Regex, plan: &'a GroupedNfaPlan) -> Self {
        let nodes = &plan.nodes;
        let mut kinds: Vec<AssertKind> = Vec::new();
        let mut counters = 0;
        for node in nodes.iter() {
            match node.op {
                Op::Assert { kind, .. } if !kinds.contains(&kind) => kinds.push(kind),
                Op::CounterIncrement { .. } => counters += 1,
                _ => {}
            }
        }
        let pass = |k: AssertKind, start, end, p, n| k.eval(start, end, p, n) == AssertEval::Pass;
        let mut prev_reps: Vec<Option<u8>> = vec![None];
        let mut prev_class = [0usize; 256];
        if !kinds.is_empty() {
            let mut seen: HashMap<Vec<bool>, usize> = HashMap::new();
            for p in 0..=255u8 {
                let mut sig = Vec::new();
                for &k in &kinds {
                    for next in 0..=255u8 {
                        sig.push(pass(k, false, false, Some(p), Some(next)));
                    }
                    // Next byte unknown, and end of input.
                    sig.push(pass(k, false, false, Some(p), None));
                    sig.push(pass(k, false, true, Some(p), None));
                }
                let next_id = prev_reps.len();
                let id = *seen.entry(sig).or_insert(next_id);
                if id == next_id {
                    prev_reps.push(Some(p));
                }
                prev_class[p as usize] = id;
            }
        }
        let mut reps: Vec<u8> = Vec::new();
        let mut seen: HashMap<Vec<u32>, usize> = HashMap::new();
        for b in 0..=255u8 {
            let mut sig = vec![prev_class[b as usize] as u32];
            for node in nodes.iter() {
                match node.op {
                    Op::Edge { .. } => sig.push(u32::from(accepts(
                        &regex.classes,
                        &regex.states[node.state],
                        b,
                    ))),
                    Op::Table(t) => sig.push(regex.byte_tables[t][b].0),
                    _ => {}
                }
            }
            for &k in &kinds {
                for (i, &p) in prev_reps.iter().enumerate() {
                    sig.push(u32::from(pass(k, i == 0, false, p, Some(b))));
                }
            }
            let next_id = reps.len();
            if *seen.entry(sig).or_insert(next_id) == next_id {
                reps.push(b);
            }
        }
        Abs {
            regex,
            plan,
            a: nodes.len().div_ceil(64).max(1),
            kinds,
            prev_reps,
            prev_class,
            reps,
            counters,
        }
    }

    /// Raw successors of the consumers of `live` that accept `b`, added to
    /// `next`; `srcs` counts the contributions to each node.
    fn consume(&self, live: &[u64], b: u8, next: &mut [u64], srcs: &mut [u8]) {
        let nodes = &self.plan.nodes;
        let mut at = 0;
        while let Some(n) = next_bit(live, at) {
            at = n + 1;
            let mut to = |m: u32| {
                set(next, m);
                srcs[m as usize] = srcs[m as usize].saturating_add(1);
            };
            match nodes[n].op {
                Op::Edge { out, out_exit } => {
                    if accepts(&self.regex.classes, &self.regex.states[nodes[n].state], b) {
                        to(out.node);
                        if out_exit != Succ::NONE {
                            to(out_exit.node);
                        }
                    }
                }
                Op::Table(t) => {
                    let target = self.regex.byte_tables[t][b];
                    if target != StateIdx::NONE {
                        to(self.plan.node_of[target.idx()]);
                    }
                }
                _ => {}
            }
        }
    }

    /// Every result of one step from `(raw, prev_id)` on byte `b`: `None`
    /// for a match, else the next raw set.  `multi` collects the scopes of
    /// which a row received two live contributions.
    fn step(
        &self,
        raw: &[u64],
        prev_id: usize,
        b: u8,
        multi: &mut Vec<Scope>,
    ) -> Vec<Option<Vec<u64>>> {
        let nodes = &self.plan.nodes;
        let prev = self.prev_reps[prev_id];
        let mut live = raw.to_vec();
        let mut srcs = vec![0u8; nodes.len()];
        let mut at = 0;
        while let Some(n) = next_bit(raw, at) {
            at = n + 1;
            srcs[n] = 1;
        }
        set(&mut live, self.plan.start);
        let mut results = Vec::new();
        let mut stack = vec![(live, srcs, 0usize)];
        while let Some((mut live, mut srcs, mut from)) = stack.pop() {
            assert!(stack.len() < 100_000, "outcome branches");
            let mut hit = false;
            while let Some(n) = next_bit(&live, from) {
                from = n + 1;
                let add = |live: &mut Vec<u64>, srcs: &mut Vec<u8>, m: u32| {
                    set(live, m);
                    srcs[m as usize] = srcs[m as usize].saturating_add(1);
                };
                match nodes[n].op {
                    Op::Split { out, out1 } => {
                        add(&mut live, &mut srcs, out.node);
                        add(&mut live, &mut srcs, out1.node);
                    }
                    Op::CounterInstance { out } => add(&mut live, &mut srcs, out.node),
                    Op::CounterIncrement { out, out1, inc } => {
                        let all = outcomes(inc);
                        for &(cont, brk) in &all[1..] {
                            let (mut l2, mut s2) = (live.clone(), srcs.clone());
                            if cont {
                                add(&mut l2, &mut s2, out.node);
                            }
                            if brk {
                                add(&mut l2, &mut s2, out1.node);
                            }
                            stack.push((l2, s2, from));
                        }
                        let (cont, brk) = all[0];
                        if cont {
                            add(&mut live, &mut srcs, out.node);
                        }
                        if brk {
                            add(&mut live, &mut srcs, out1.node);
                        }
                    }
                    Op::Assert { kind, out } => {
                        if kind.eval(prev_id == 0, false, prev, Some(b)) == AssertEval::Pass {
                            add(&mut live, &mut srcs, out.node);
                        }
                    }
                    Op::Match => {
                        hit = true;
                        break;
                    }
                    Op::Edge { .. } | Op::Table(_) => {}
                }
            }
            if hit {
                results.push(None);
                continue;
            }
            let mut next = vec![0u64; self.a];
            let mut next_srcs = vec![0u8; nodes.len()];
            self.consume(&live, b, &mut next, &mut next_srcs);
            for (n, node) in nodes.iter().enumerate() {
                if node.scope != Scope::Outside
                    && (srcs[n] >= 2 || next_srcs[n] >= 2)
                    && !multi.contains(&node.scope)
                {
                    multi.push(node.scope);
                }
            }
            results.push(Some(next));
        }
        results
    }

    /// Whether `finish` matches from `(raw, prev_id)`; counter-free plans.
    fn is_final(&self, raw: &[u64], prev_id: usize) -> bool {
        let nodes = &self.plan.nodes;
        let mut live = raw.to_vec();
        set(&mut live, self.plan.start);
        let mut from = 0;
        while let Some(n) = next_bit(&live, from) {
            from = n + 1;
            match nodes[n].op {
                Op::Split { out, out1 } => {
                    set(&mut live, out.node);
                    set(&mut live, out1.node);
                }
                Op::CounterInstance { out } => set(&mut live, out.node),
                Op::Assert { kind, out } => {
                    if kind.eval(prev_id == 0, true, self.prev_reps[prev_id], None)
                        == AssertEval::Pass
                    {
                        set(&mut live, out.node);
                    }
                }
                Op::Match => return true,
                _ => {}
            }
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Claim 3: subsumption by simulation
// ---------------------------------------------------------------------------

/// The simulation relation of the plan (`plans/compiled-control.md`,
/// section 6, step 5).
struct Sim {
    /// Index of each eligible node, or `usize::MAX`.
    index: Vec<usize>,
    n: usize,
    /// `rel[q * n + p]`: `p` simulates `q`.
    rel: Vec<bool>,
}

impl Sim {
    /// `None` when more than `limit` nodes are eligible.
    fn new(abs: &Abs, limit: usize) -> Option<Sim> {
        let nodes = &abs.plan.nodes;
        // Zero-width closure of every Outside node: eligible when it meets
        // no assertion and no increment.
        let mut index = vec![usize::MAX; nodes.len()];
        let mut closures: Vec<Vec<u64>> = Vec::new();
        let mut matchable: Vec<bool> = Vec::new();
        for (n, node) in nodes.iter().enumerate() {
            if node.scope != Scope::Outside {
                continue;
            }
            let mut live = vec![0u64; abs.a];
            set(&mut live, n as u32);
            let (mut from, mut ok, mut hit) = (0, true, false);
            while let Some(m) = next_bit(&live, from) {
                from = m + 1;
                match nodes[m].op {
                    Op::Split { out, out1 } => {
                        set(&mut live, out.node);
                        set(&mut live, out1.node);
                    }
                    Op::CounterInstance { out } => set(&mut live, out.node),
                    Op::CounterIncrement { .. } | Op::Assert { .. } => ok = false,
                    Op::Match => hit = true,
                    Op::Edge { .. } | Op::Table(_) => {}
                }
            }
            if ok {
                index[n] = closures.len();
                closures.push(live);
                matchable.push(hit);
            }
        }
        let n = closures.len();
        if n > limit {
            return None;
        }
        // Raw successors of each eligible node on each byte class.
        let k = abs.reps.len();
        let mut succ: Vec<Vec<u32>> = Vec::with_capacity(n * k);
        for closure in &closures {
            for &b in &abs.reps {
                let mut next = vec![0u64; abs.a];
                let mut srcs = vec![0u8; nodes.len()];
                abs.consume(closure, b, &mut next, &mut srcs);
                let mut list = Vec::new();
                let mut at = 0;
                while let Some(m) = next_bit(&next, at) {
                    at = m + 1;
                    list.push(m as u32);
                }
                succ.push(list);
            }
        }
        let mut rel = vec![false; n * n];
        for q in 0..n {
            for p in 0..n {
                rel[q * n + p] = q == p || !matchable[q] || matchable[p];
            }
        }
        loop {
            let mut changed = false;
            for q in 0..n {
                for p in 0..n {
                    if q == p || !rel[q * n + p] || matchable[p] {
                        continue;
                    }
                    let ok = (0..k).all(|c| {
                        succ[q * k + c].iter().all(|&q2| {
                            succ[p * k + c].iter().any(|&p2| {
                                q2 == p2 || {
                                    let (iq, ip) = (index[q2 as usize], index[p2 as usize]);
                                    iq != usize::MAX && ip != usize::MAX && rel[iq * n + ip]
                                }
                            })
                        })
                    });
                    if !ok {
                        rel[q * n + p] = false;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        Some(Sim { index, n, rel })
    }

    /// Drop from `raw` every eligible node that another node of `raw`
    /// simulates (the lower-numbered of two that simulate each other stays).
    fn prune(&self, raw: &mut [u64]) -> usize {
        let mut members = Vec::new();
        let mut at = 0;
        while let Some(m) = next_bit(raw, at) {
            at = m + 1;
            if self.index[m] != usize::MAX {
                members.push(m);
            }
        }
        let mut dropped = 0;
        for &q in &members {
            let iq = self.index[q];
            let drop = members.iter().any(|&p| {
                let ip = self.index[p];
                p != q && self.rel[iq * self.n + ip] && (!self.rel[ip * self.n + iq] || p < q)
            });
            if drop {
                raw[q / 64] &= !(1 << (q % 64));
                dropped += 1;
            }
        }
        dropped
    }
}

struct Explored {
    complete: bool,
    raw_states: usize,
    multi: Vec<Scope>,
    /// The minimal automaton in canonical form (counter-free, complete).
    canon: Option<Vec<u32>>,
    min_states: usize,
}

fn explore(abs: &Abs, sim: Option<&Sim>, cap: usize) -> Explored {
    let a = abs.a;
    let k = abs.reps.len();
    let mut ids: HashMap<Vec<u64>, u32> = HashMap::new();
    let mut queue: Vec<Vec<u64>> = Vec::new();
    let first = vec![0u64; a + 1];
    ids.insert(first.clone(), 0);
    queue.push(first);
    let mut trans: Vec<u32> = Vec::new();
    let mut multi = Vec::new();
    let mut head = 0;
    let mut complete = true;
    'outer: while head < queue.len() {
        let state = queue[head].clone();
        head += 1;
        for &b in &abs.reps {
            for result in abs.step(&state[..a], state[a] as usize, b, &mut multi) {
                let id = match result {
                    None => MATCH,
                    Some(mut next) => {
                        if let Some(sim) = sim {
                            sim.prune(&mut next);
                        }
                        next.push(if abs.kinds.is_empty() {
                            0
                        } else {
                            abs.prev_class[b as usize] as u64
                        });
                        match ids.get(&next) {
                            Some(&id) => id,
                            None => {
                                let id = ids.len() as u32;
                                ids.insert(next.clone(), id);
                                queue.push(next);
                                id
                            }
                        }
                    }
                };
                if abs.counters == 0 {
                    trans.push(id);
                }
            }
            if ids.len() > cap {
                complete = false;
                break 'outer;
            }
        }
    }
    let mut out = Explored {
        complete,
        raw_states: ids.len(),
        multi,
        canon: None,
        min_states: 0,
    };
    if abs.counters != 0 || !complete {
        return out;
    }
    assert_eq!(trans.len(), queue.len() * k);
    // Moore refinement, initial partition by the answer of `finish`.
    let mut block: Vec<u32> = queue
        .iter()
        .map(|s| u32::from(abs.is_final(&s[..a], s[a] as usize)))
        .collect();
    let mut count = 0;
    loop {
        let mut seen: HashMap<Vec<u32>, u32> = HashMap::new();
        let next: Vec<u32> = (0..queue.len())
            .map(|s| {
                let mut sig = vec![block[s]];
                sig.extend(
                    trans[s * k..][..k]
                        .iter()
                        .map(|&t| if t == MATCH { MATCH } else { block[t as usize] }),
                );
                let id = seen.len() as u32;
                *seen.entry(sig).or_insert(id)
            })
            .collect();
        let stable = seen.len() == count;
        count = seen.len();
        block = next;
        if stable {
            // Canonical form: blocks numbered breadth-first from the start.
            let mut rep = vec![usize::MAX; count];
            for (s, &bl) in block.iter().enumerate() {
                if rep[bl as usize] == usize::MAX {
                    rep[bl as usize] = s;
                }
            }
            let mut number = vec![u32::MAX; count];
            let mut order = vec![block[0]];
            number[block[0] as usize] = 0;
            let mut canon = Vec::new();
            let mut i = 0;
            while i < order.len() {
                let s = rep[order[i] as usize];
                i += 1;
                canon.push(u32::from(
                    abs.is_final(&queue[s][..a], queue[s][a] as usize),
                ));
                for &t in &trans[s * k..][..k] {
                    if t == MATCH {
                        canon.push(MATCH);
                        continue;
                    }
                    let bl = block[t as usize] as usize;
                    if number[bl] == u32::MAX {
                        number[bl] = order.len() as u32;
                        order.push(bl as u32);
                    }
                    canon.push(number[bl]);
                }
            }
            out.min_states = order.len();
            out.canon = Some(canon);
            return out;
        }
    }
}

fn compile(pattern: &str, unroll: usize) -> Regex {
    Regex::with_config(
        pattern,
        RegexConfig {
            grouped_nfa: GroupedNfaMode::Always,
            max_unroll_states: unroll,
            merge_repetitions: unroll != 0,
            max_estimated_states: usize::MAX,
            ..Default::default()
        },
    )
    .expect("compiles")
}

/// Compare the minimal automata with and without subsumption.  Returns
/// `(raw without, raw with, minimal)`, or `None` when either is incomplete.
fn check_subsumption(pattern: &str, re: &Regex, cap: usize) -> Option<(usize, usize, usize)> {
    let plan = re.grouped_plan_or_rejection()?.ok()?;
    let abs = Abs::new(re, plan);
    if abs.counters != 0 {
        return None;
    }
    let sim = Sim::new(&abs, 600)?;
    let plain = explore(&abs, None, cap);
    let pruned = explore(&abs, Some(&sim), cap);
    if !plain.complete || !pruned.complete {
        if pruned.complete {
            println!(
                "RECOVERED\t{}\tpruned raw {}\tmin {}",
                &pattern[..pattern.len().min(40)],
                pruned.raw_states,
                pruned.min_states
            );
        }
        return None;
    }
    assert!(
        plain.canon == pruned.canon,
        "subsumption changed the minimal automaton of {pattern}: {} vs {} states",
        plain.min_states,
        pruned.min_states
    );
    Some((plain.raw_states, pruned.raw_states, plain.min_states))
}

#[test]
fn subsumption_keeps_the_minimal_automaton() {
    for pattern in [
        "(?:ASIA|AKIA|AROA|AIDA)[A-Z0-7]{16}",
        "(?:ASIA|AKIA|AROA|AIDA)[A-Z0-7]{16}\"",
        "x[xa]{5}y",
        "x[xa]{5}",
        "(?:ab|abc|b)c{3}d?",
        "a(?:b|bc)*c[abc]{4}",
        "\\bfoo\\b.{3}bar",
        "^ab[ab]{4}$",
        "(?m:^)x[xy]{3}(?m:$)",
        "a.{6}b|c.{6}d",
        "(?:a|ab)(?:c|bcd)(?:d*)e[a-e]{5}",
    ] {
        let re = compile(pattern, 4096);
        let (plain, pruned, min) = check_subsumption(pattern, &re, 200_000).expect("explored");
        assert!(
            min <= pruned && pruned <= plain,
            "{pattern}: {min} {pruned} {plain}"
        );
    }
}

/// The unique patterns of the CRS corpus (`corpus/owasp-crs`).
pub(super) fn crs_patterns() -> Vec<String> {
    corpus_patterns("owasp-crs")
}

/// The unique patterns of the corpus in `corpus/<name>`: those that have
/// an equivalent in the dialect (the others have no `pattern`).
pub(super) fn corpus_patterns(name: &str) -> Vec<String> {
    let path = format!(
        "{}/../corpus/{name}/patterns.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(path).expect("the corpus");
    let mut seen = std::collections::HashSet::new();
    let mut patterns: Vec<String> = Vec::new();
    for line in text.lines() {
        let key = "\"pattern\": \"";
        let Some(start) = line.find(key) else {
            assert!(line.contains("\"pattern\": null"), "a pattern field");
            continue;
        };
        let pattern = json_string(&line[start + key.len()..]);
        if seen.insert(pattern.clone()) {
            patterns.push(pattern);
        }
    }
    patterns
}

/// Decode a JSON string body up to its closing quote.
fn json_string(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return out,
            '\\' => match chars.next().expect("an escaped character") {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).expect("four hex digits");
                    out.push(char::from_u32(code).expect("a scalar value"));
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    panic!("unterminated JSON string");
}

/// A wrong relation must be caught: with "everything simulates everything"
/// the minimal automaton changes.
#[test]
fn subsumption_check_catches_a_wrong_relation() {
    let pattern = "x[xa]{5}y";
    let re = compile(pattern, 4096);
    let plan = re.grouped_plan_or_rejection().unwrap().unwrap();
    let abs = Abs::new(&re, plan);
    let mut sim = Sim::new(&abs, 600).unwrap();
    sim.rel.fill(true);
    let plain = explore(&abs, None, 200_000);
    let pruned = explore(&abs, Some(&sim), 200_000);
    assert!(
        plain.canon != pruned.canon,
        "the check cannot tell a wrong relation"
    );
}

#[test]
#[ignore = "every counter-free CRS pattern: about ten seconds in release"]
fn subsumption_keeps_the_minimal_automaton_on_crs() {
    let patterns = crs_patterns();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let rows = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(pattern) = patterns.get(i) else {
                        break;
                    };
                    let Ok(re) = Regex::with_config(
                        pattern,
                        RegexConfig {
                            grouped_nfa: GroupedNfaMode::Always,
                            max_estimated_states: usize::MAX,
                            ..Default::default()
                        },
                    ) else {
                        continue;
                    };
                    if let Some(r) = check_subsumption(pattern, &re, 65_536) {
                        rows.lock().unwrap().push(r);
                    }
                }
            });
        }
    });
    let rows = rows.into_inner().unwrap();
    let (plain, pruned): (usize, usize) = rows.iter().fold((0, 0), |a, r| (a.0 + r.0, a.1 + r.1));
    let helped = rows.iter().filter(|r| r.1 < r.0).count();
    let over =
        |f: fn(&(usize, usize, usize)) -> usize| rows.iter().filter(|r| f(r) > 16_384).count();
    println!(
        "compared {} counter-free patterns: same minimal automaton in all; raw states {} -> {}; fewer raw states in {}; over 16,384 raw: {} -> {}",
        rows.len(),
        plain,
        pruned,
        helped,
        over(|r| r.0),
        over(|r| r.1)
    );
}

// ---------------------------------------------------------------------------
// Claims 1 and 2: registers, against the exact stream
// ---------------------------------------------------------------------------

/// Every string over `alphabet` of length at most `max_len`.
fn inputs(alphabet: &[u8], max_len: usize) -> Vec<Vec<u8>> {
    let mut all = vec![Vec::new()];
    let mut from = 0;
    for _ in 0..max_len {
        let end = all.len();
        for i in from..end {
            for &b in alphabet {
                let mut s = all[i].clone();
                s.push(b);
                all.push(s);
            }
        }
        from = end;
    }
    all
}

/// The answers of the exact stream fed a byte at a time (`ismatch` after
/// every byte, then `finish`), with `project` applied to the raw rows after
/// every byte and `observe` called on them.
fn answers(
    re: &Regex,
    scratch: &mut GroupedScratch,
    input: &[u8],
    project: &dyn Fn(&mut [u64]),
    observe: &mut dyn FnMut(&[u64]),
) -> Vec<bool> {
    let mut stream = GroupedStream::new(re, scratch).expect("admitted");
    let mut out = Vec::with_capacity(input.len() + 1);
    for &b in input {
        stream.chunk(re, scratch, &[b]);
        if !stream.ismatch() {
            project(stream.raw_mut());
            observe(stream.raw());
        }
        out.push(stream.ismatch());
    }
    out.push(stream.finish(re, scratch));
    out
}

/// The scopes for which the plan claims the largest count is enough:
/// saturating, or a break that reaches `Match` by splits only.
fn largest_count_scopes(plan: &GroupedNfaPlan) -> Vec<(Scope, bool)> {
    let nodes = &plan.nodes;
    let mut out = Vec::new();
    for node in nodes.iter() {
        if let Op::CounterIncrement { out1, inc, .. } = node.op {
            let eligible = match inc {
                Increment::Saturating { .. } => true,
                Increment::Finite { .. } => {
                    let mut live = vec![0u64; nodes.len().div_ceil(64)];
                    set(&mut live, out1.node);
                    let (mut from, mut hit) = (0, false);
                    while let Some(m) = next_bit(&live, from) {
                        from = m + 1;
                        match nodes[m].op {
                            Op::Split { out, out1 } => {
                                set(&mut live, out.node);
                                set(&mut live, out1.node);
                            }
                            Op::Match => hit = true,
                            _ => {}
                        }
                    }
                    hit
                }
            };
            out.push((node.scope, eligible));
        }
    }
    out
}

/// Keep only the largest count of every row of the given scopes.
fn keep_largest(plan: &GroupedNfaPlan, scopes: &[Scope], raw: &mut [u64]) {
    for node in plan.nodes.iter() {
        if !scopes.contains(&node.scope) {
            continue;
        }
        let row = &mut raw[node.row.off as usize..(node.row.off + node.row.words) as usize];
        let mut seen = false;
        for word in row.iter_mut().rev() {
            if seen {
                *word = 0;
            } else if *word != 0 {
                *word = 1 << (63 - word.leading_zeros());
                seen = true;
            }
        }
    }
}

/// Run every input with and without the projection; the number of inputs
/// whose answers differ.
fn largest_count_differences(
    pattern: &str,
    alphabet: &[u8],
    max_len: usize,
    force: bool,
) -> (usize, usize, usize) {
    let re = compile(pattern, 0);
    let plan = re
        .grouped_plan_or_rejection()
        .expect("analysed")
        .expect("admitted");
    let classified = largest_count_scopes(plan);
    let scopes: Vec<Scope> = classified
        .iter()
        .filter(|(_, e)| *e || force)
        .map(|(s, _)| *s)
        .collect();
    let mut scratch = GroupedScratch::new();
    scratch.set_sweep(Sweep::Full);
    let (mut differ, mut projected) = (0, 0);
    for input in inputs(alphabet, max_len) {
        let plain = answers(&re, &mut scratch, &input, &|_| {}, &mut |_| {});
        let mut changed = false;
        let kept = answers(
            &re,
            &mut scratch,
            &input,
            &|raw| keep_largest(plan, &scopes, raw),
            &mut |_| {},
        );
        // Did the projection remove anything on this input?
        let mut before = Vec::new();
        let _ = answers(&re, &mut scratch, &input, &|_| {}, &mut |raw| {
            before.push(raw.to_vec())
        });
        for raw in &before {
            let mut copy = raw.clone();
            keep_largest(plan, &scopes, &mut copy);
            changed |= copy != *raw;
        }
        projected += usize::from(changed);
        differ += usize::from(plain != kept);
    }
    (scopes.len(), projected, differ)
}

#[test]
fn largest_count_keeps_every_answer() {
    let mut exercised = 0;
    for (pattern, alphabet, len) in [
        ("xa{3,}y", &b"xay"[..], 9),
        ("x(?:a|aa){3,}y", b"xay", 9),
        ("x(?:a|aa|b){2,}y", b"xaby", 8),
        ("x[xa]{3,}y", b"xay", 9),
        ("x[xa]{4}", b"xab", 9),
        ("(?:xa|xb)[xab]{4}", b"xab", 9),
        ("x(?:ab|a){2,4}", b"xab", 9),
        ("x(?:a|aa){2,5}", b"xab", 9),
        ("xa{2,}ya{3,}z", b"xayz", 8),
        ("x[xa]{3,}y[ya]{3}", b"xay", 9),
    ] {
        let (scopes, projected, differ) = largest_count_differences(pattern, alphabet, len, false);
        assert!(
            scopes > 0,
            "{pattern}: no scope qualifies, the test is vacuous"
        );
        exercised += usize::from(projected > 0);
        assert_eq!(
            differ, 0,
            "{pattern}: keeping the largest count changed an answer"
        );
    }
    assert!(
        exercised >= 6,
        "the projection removed counts in only {exercised} patterns"
    );
}

/// Where the condition fails, the same projection must change an answer.
#[test]
fn largest_count_check_catches_an_unsound_scope() {
    for (pattern, alphabet, len) in [
        ("x[xa]{3}y", &b"xay"[..], 8),
        ("x[xa]{3}$", b"xa", 9),
        ("x[xa]{2,3}y", b"xay", 8),
    ] {
        let re = compile(pattern, 0);
        let plan = re.grouped_plan_or_rejection().unwrap().unwrap();
        assert!(
            largest_count_scopes(plan).iter().all(|(_, e)| !e),
            "{pattern}: classified as eligible"
        );
        let (_, _, differ) = largest_count_differences(pattern, alphabet, len, true);
        assert!(
            differ > 0,
            "{pattern}: the check cannot see an unsound projection"
        );
    }
}

/// The largest number of counts seen in a row of each counted scope, over
/// every input, next to what the abstract exploration says.
fn single_count(pattern: &str, alphabet: &[u8], max_len: usize) -> Vec<(bool, u32)> {
    let re = compile(pattern, 0);
    let plan = re
        .grouped_plan_or_rejection()
        .expect("analysed")
        .expect("admitted");
    let abs = Abs::new(&re, plan);
    let explored = explore(&abs, None, 200_000);
    assert!(explored.complete);
    let mut scopes: Vec<Scope> = Vec::new();
    for node in plan.nodes.iter() {
        if node.scope != Scope::Outside && !scopes.contains(&node.scope) {
            scopes.push(node.scope);
        }
    }
    let mut most = vec![0u32; scopes.len()];
    let mut scratch = GroupedScratch::new();
    scratch.set_sweep(Sweep::Full);
    for input in inputs(alphabet, max_len) {
        let _ = answers(&re, &mut scratch, &input, &|_| {}, &mut |raw| {
            for node in plan.nodes.iter() {
                if let Some(i) = scopes.iter().position(|s| *s == node.scope) {
                    let row = &raw[node.row.off as usize..(node.row.off + node.row.words) as usize];
                    most[i] = most[i].max(row.iter().map(|w| w.count_ones()).sum());
                }
            }
        });
    }
    scopes
        .iter()
        .zip(most)
        .map(|(s, m)| (!explored.multi.contains(s), m))
        .collect()
}

#[test]
fn single_count_analysis_matches_the_rows() {
    let mut proven = 0;
    let mut refuted = 0;
    for (pattern, alphabet, len) in [
        ("#[0a]{3};", &b"#0a;"[..], 9),
        ("x(?:ab){2,3}y", b"xaby", 9),
        ("x(?:a|b){2,4}y", b"xaby", 8),
        ("x(?:ab|cd){2,3}y", b"xabcdy", 6),
        ("xa{2,5}yb{2,5}z", b"xaybz", 7),
        ("x[xa]{3}y", b"xay", 9),
        ("(?:xa|xb)[xab]{4}", b"xab", 9),
        ("x(?:a|aa){2,3}y", b"xay", 9),
        ("[ab]{3}c", b"abc", 8),
    ] {
        for (single, most) in single_count(pattern, alphabet, len) {
            if single {
                assert!(
                    most <= 1,
                    "{pattern}: a row declared single held {most} counts"
                );
                assert_eq!(most, 1, "{pattern}: the scope was never entered");
                proven += 1;
            } else if most >= 2 {
                refuted += 1;
            }
        }
    }
    assert!(proven >= 4, "too few single scopes: the test is vacuous");
    assert!(
        refuted >= 3,
        "no scope with two counts: the analysis is never contradicted"
    );
}

//! Reference implementation of the zero-width repetition rewrite
//! (plans/zero-width-repeats.md), outside the engine, to verify the plan:
//!
//! - `fuzz`: random patterns from a grammar of consuming pieces, assertions
//!   and repetitions; every rewritten one is compared with its original by
//!   the regex crate (20 contexts, every haystack up to 5 bytes over
//!   `a b _ space \n`), checked for the invariant (no repetition body with
//!   a zero-width path), and run by rethoc's compiled control with counters
//!   kept against the regex crate.
//! - `corpus <files>`: rethoc on the original and the rewritten patterns,
//!   with the default unrolling and with counters kept: grouped and
//!   compiled admission, zero-width cycle rejections, engines lost, size.
use std::collections::BTreeMap;

use regex_syntax::ast::parse::ParserBuilder;
use regex_syntax::hir::translate::TranslatorBuilder;
use regex_syntax::hir::{Capture, Hir, HirKind, Repetition};
use rethoc_engine::{CompiledControlInfo, GroupedNfaInfo, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

fn parse(p: &str) -> Option<Hir> {
    let ast = ParserBuilder::new().build().parse(p).ok()?;
    TranslatorBuilder::new()
        .unicode(false)
        .utf8(false)
        .dot_matches_new_line(true)
        .build()
        .translate(p, &ast)
        .ok()
}

fn rep(sub: Hir, min: u32, max: Option<u32>, greedy: bool) -> Hir {
    Hir::repetition(Repetition { min, max, greedy, sub: Box::new(sub) })
}

/// Z(h): the zero-width part, every path of which consumes nothing; None
/// when `h` has no zero-width path.
fn z(h: &Hir) -> Option<Hir> {
    match h.kind() {
        HirKind::Empty => Some(Hir::empty()),
        HirKind::Look(_) => Some(h.clone()),
        HirKind::Literal(_) | HirKind::Class(_) => None,
        HirKind::Capture(c) => z(&c.sub),
        HirKind::Concat(subs) => subs.iter().map(z).collect::<Option<Vec<_>>>().map(Hir::concat),
        HirKind::Alternation(subs) => {
            let zs: Vec<Hir> = subs.iter().filter_map(z).collect();
            (!zs.is_empty()).then(|| Hir::alternation(zs))
        }
        HirKind::Repetition(r) => {
            if r.min == 0 {
                Some(Hir::empty())
            } else {
                z(&r.sub)
            }
        }
    }
}

/// P(h): the consuming part, every path of which consumes a byte; None when
/// `h` has no consuming path.  Only for trees already rewritten: every
/// repetition body is consuming.
fn p(h: &Hir) -> Option<Hir> {
    match h.kind() {
        HirKind::Empty | HirKind::Look(_) => None,
        HirKind::Literal(_) | HirKind::Class(_) => Some(h.clone()),
        HirKind::Capture(c) => p(&c.sub),
        HirKind::Concat(subs) => {
            let mut alts = Vec::new();
            let mut prefix: Vec<Hir> = Vec::new();
            for (i, s) in subs.iter().enumerate() {
                if let Some(ps) = p(s) {
                    let mut parts = prefix.clone();
                    parts.push(ps);
                    parts.extend(subs[i + 1..].iter().cloned());
                    alts.push(Hir::concat(parts));
                }
                match z(s) {
                    Some(zs) => prefix.push(zs),
                    None => break,
                }
            }
            (!alts.is_empty()).then(|| Hir::alternation(alts))
        }
        HirKind::Alternation(subs) => {
            let ps: Vec<Hir> = subs.iter().filter_map(p).collect();
            (!ps.is_empty()).then(|| Hir::alternation(ps))
        }
        HirKind::Repetition(r) => {
            assert!(z(&r.sub).is_none(), "P of a repetition whose body was not rewritten: {h}");
            if r.max == Some(0) {
                None
            } else {
                Some(rep((*r.sub).clone(), r.min.max(1), r.max, r.greedy))
            }
        }
    }
}

/// Bottom-up: every repetition whose body has a zero-width path becomes
/// P{n,m} | T_n.
fn rewrite(h: Hir) -> Hir {
    match h.into_kind() {
        HirKind::Concat(subs) => Hir::concat(subs.into_iter().map(rewrite).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.into_iter().map(rewrite).collect()),
        HirKind::Capture(c) => rewrite(*c.sub),
        HirKind::Repetition(r) => {
            let body = rewrite(*r.sub);
            match z(&body) {
                None => rep(body, r.min, r.max, r.greedy),
                Some(zb) => repeat(&body, zb, r.min, r.max, r.greedy, COMPACT.with(|c| c.get())),
            }
        }
        kind => Hir::from_kind_for_test(kind),
    }
}

thread_local!(static COMPACT: std::cell::Cell<bool> = const { std::cell::Cell::new(true) });

trait FromKind {
    fn from_kind_for_test(kind: HirKind) -> Hir;
}
impl FromKind for Hir {
    fn from_kind_for_test(kind: HirKind) -> Hir {
        match kind {
            HirKind::Empty => Hir::empty(),
            HirKind::Literal(l) => Hir::literal(l.0),
            HirKind::Class(c) => Hir::class(c),
            HirKind::Look(l) => Hir::look(l),
            _ => unreachable!(),
        }
    }
}

/// R{n,m} for a body with zero-width part `zb`: P{n,m} | T_n, where T_n is
/// "fewer than n consuming laps with zb at one point between them".
fn repeat(body: &Hir, zb: Hir, n: u32, m: Option<u32>, g: bool, compact: bool) -> Hir {
    let pb = p(body);
    if everywhere(&zb) {
        // Z is the identity: any count is reached without consuming.
        return match pb {
            Some(pb) => rep(pb, 0, m, g),
            None => Hir::empty(),
        };
    }
    let mut alts = Vec::new();
    match &pb {
        Some(pb) => alts.push(rep(pb.clone(), n, m, g)),
        None if n == 0 => alts.push(Hir::empty()),
        None => {}
    }
    if n >= 1 {
        match &pb {
            None => alts.push(zb),
            Some(_) if n == 1 => alts.push(zb),
            Some(pb) if compact && m.is_none_or(|m| m >= 2 * n - 2) => alts.push(Hir::concat(vec![
                rep(pb.clone(), 0, Some(n - 1), g),
                zb,
                rep(pb.clone(), 0, Some(n - 1), g),
            ])),
            Some(pb) => {
                for a in 0..n {
                    alts.push(Hir::concat(vec![
                        rep(pb.clone(), a, Some(a), g),
                        zb.clone(),
                        rep(pb.clone(), 0, Some(n - 1 - a), g),
                    ]));
                }
            }
        }
    }
    Hir::alternation(alts)
}

/// Whether a zero-width part matches at every position: it has a path of
/// empties only (no assertion on it).
fn everywhere(z: &Hir) -> bool {
    match z.kind() {
        HirKind::Empty => true,
        HirKind::Look(_) | HirKind::Literal(_) | HirKind::Class(_) => false,
        HirKind::Capture(c) => everywhere(&c.sub),
        HirKind::Concat(s) => s.iter().all(everywhere),
        HirKind::Alternation(s) => s.iter().any(everywhere),
        HirKind::Repetition(r) => r.min == 0 || everywhere(&r.sub),
    }
}

/// The whole rewrite under its budget: the original when the rewritten
/// tree has more than 4 times the nodes, plus 32.
fn rewrite_budgeted(h: Hir) -> (Hir, bool) {
    let rw = rewrite(h.clone());
    if nodes(&rw) > 4 * nodes(&h) + 32 { (h, true) } else { (rw, false) }
}

/// Every repetition body is consuming.
fn invariant(h: &Hir) -> bool {
    match h.kind() {
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => true,
        HirKind::Capture(c) => invariant(&c.sub),
        HirKind::Concat(s) | HirKind::Alternation(s) => s.iter().all(invariant),
        HirKind::Repetition(r) => z(&r.sub).is_none() && invariant(&r.sub),
    }
}

/// `h` printed so that it reads back as the same tree: regex-syntax prints
/// a repetition of a repetition as `X+?`, which reads back as a lazy `+`.
fn print(h: &Hir) -> String {
    fn guard(h: Hir) -> Hir {
        match h.into_kind() {
            HirKind::Concat(s) => Hir::concat(s.into_iter().map(guard).collect()),
            HirKind::Alternation(s) => Hir::alternation(s.into_iter().map(guard).collect()),
            HirKind::Capture(c) => guard(*c.sub),
            HirKind::Repetition(r) => {
                let sub = guard(*r.sub);
                let sub = if matches!(sub.kind(), HirKind::Repetition(_)) {
                    Hir::capture(Capture { index: 1, name: None, sub: Box::new(sub) })
                } else {
                    sub
                };
                Hir::repetition(Repetition { min: r.min, max: r.max, greedy: r.greedy, sub: Box::new(sub) })
            }
            kind => Hir::from_kind_for_test(kind),
        }
    }
    guard(h.clone()).to_string()
}

/// `h` without capture groups, as rethoc's HIR pass leaves it.
fn strip(h: Hir) -> Hir {
    match h.into_kind() {
        HirKind::Concat(s) => Hir::concat(s.into_iter().map(strip).collect()),
        HirKind::Alternation(s) => Hir::alternation(s.into_iter().map(strip).collect()),
        HirKind::Capture(c) => strip(*c.sub),
        HirKind::Repetition(r) => rep(strip(*r.sub), r.min, r.max, r.greedy),
        kind => Hir::from_kind_for_test(kind),
    }
}

fn nodes(h: &Hir) -> usize {
    1 + match h.kind() {
        HirKind::Capture(c) => nodes(&c.sub),
        HirKind::Repetition(r) => nodes(&r.sub),
        HirKind::Concat(s) | HirKind::Alternation(s) => s.iter().map(nodes).sum(),
        _ => 0,
    }
}

fn config(unroll: Option<usize>) -> RegexConfig {
    let mut c = RegexConfig {
        grouped_nfa: GroupedNfaMode::Always,
        compiled_control: true,
        tier3: true,
        ..RegexConfig::default()
    };
    if let Some(u) = unroll {
        c.max_unroll_states = u;
    }
    c
}

fn zw_rejected(r: &Regex) -> bool {
    matches!(r.info().grouped_nfa, Some(GroupedNfaInfo::Rejected { reason }) if reason.contains("zero-width cycle"))
}

fn admitted(r: &Regex) -> bool {
    matches!(r.info().compiled_control, Some(CompiledControlInfo::Admitted { .. }))
}

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize % n
    }
}

fn generate(r: &mut Rng, depth: u32) -> String {
    const LEAVES: [&str; 13] = [
        "a", "b", "[a ]", " ", r"\b", r"\B", "^", "$", "(?m:^)", "(?m:$)", r"\b{start}", r"\b{end}", "",
    ];
    const QUANTS: [&str; 16] = [
        "?", "*", "+", "{0,2}", "{1,3}", "{2,4}", "{2,}", "{3,3}", "{3,4}", "{2,3}", "{0,3}", "{1,}", "{3,}",
        "{4,5}", "{1,2}", "{0,}",
    ];
    if depth == 0 || r.next(4) == 0 {
        return LEAVES[r.next(LEAVES.len())].to_string();
    }
    match r.next(3) {
        0 => (0..2 + r.next(2)).map(|_| generate(r, depth - 1)).collect(),
        1 => format!("(?:{})", (0..2 + r.next(2)).map(|_| generate(r, depth - 1)).collect::<Vec<_>>().join("|")),
        _ => format!("(?:{}){}", generate(r, depth - 1), QUANTS[r.next(QUANTS.len())]),
    }
}

fn haystacks() -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![vec![]];
    let mut layer: Vec<Vec<u8>> = vec![vec![]];
    for _ in 0..5 {
        layer = layer.iter().flat_map(|w| b"ab_ \n".iter().map(move |&c| [w.as_slice(), &[c]].concat())).collect();
        all.extend(layer.iter().cloned());
    }
    all
}

fn fuzz(count: usize, seed: u64, compact: bool) {
    COMPACT.with(|c| c.set(compact));
    let hs = haystacks();
    let left = ["", "^", r"\b", "a", " "];
    let right = ["", "$", r"\b", "a"];
    let mut rng = Rng(seed);
    let (mut tried, mut rewritten, mut was_rejected, mut still_rejected, mut engine_checked) = (0, 0, 0, 0, 0);
    let mut growth = Vec::new();
    let mut worst = (0.0f64, String::new(), String::new(), 0usize, 0usize);
    let (mut over_budget, mut over_rejected, mut compile_lost) = (0usize, 0usize, 0usize);
    let mut lost: BTreeMap<(usize, String), usize> = BTreeMap::new();
    let mut gained: BTreeMap<(usize, String), usize> = BTreeMap::new();
    let mut lost_examples: Vec<String> = Vec::new();
    while rewritten < count {
        tried += 1;
        let pat = generate(&mut rng, 4);
        let Some(h) = parse(&pat) else { continue };
        let h = strip(h);
        let (rw, over) = rewrite_budgeted(h.clone());
        if over {
            over_budget += 1;
            if let Ok(orig) = Regex::with_config(&pat, config(Some(0))) {
                over_rejected += usize::from(zw_rejected(&orig));
            }
            continue;
        }
        if rw == h {
            continue;
        }
        rewritten += 1;
        assert!(invariant(&rw), "invariant broken: {pat} -> {rw}");
        growth.push(nodes(&rw) as f64 / nodes(&h) as f64);
        if nodes(&rw) as f64 / nodes(&h) as f64 > worst.0 {
            worst = (nodes(&rw) as f64 / nodes(&h) as f64, pat.clone(), print(&rw), nodes(&h), nodes(&rw));
        }
        let printed = print(&rw);
        for l in left {
            for r in right {
                let a = regex::bytes::Regex::new(&format!("(?s-u){l}(?:{pat}){r}")).unwrap();
                let b = regex::bytes::Regex::new(&format!("(?s-u){l}(?:{printed}){r}")).unwrap();
                for w in &hs {
                    assert_eq!(a.is_match(w), b.is_match(w), "{l}({pat}){r} vs {l}({printed}){r} on {:?}", String::from_utf8_lossy(w));
                }
            }
        }
        for (ci, u) in [None, Some(0)].into_iter().enumerate() {
            match (Regex::with_config(&pat, config(u)), Regex::with_config(&printed, config(u))) {
                (Ok(_), Err(e)) => {
                    compile_lost += 1;
                    println!("  COMPILES NO MORE ({u:?}): {pat} -> {printed}: {e}");
                }
                (Ok(a), Ok(b)) => {
                    let engines = |r: &Regex| {
                        let i = r.info();
                        let mut v: Vec<String> = i.execution.eligible.clone();
                        if matches!(i.grouped_nfa, Some(GroupedNfaInfo::Admitted { .. })) {
                            v.push("grouped".into());
                        }
                        if admitted(r) {
                            v.push("compiled".into());
                        }
                        v
                    };
                    let (ea, eb) = (engines(&a), engines(&b));
                    for e in &ea {
                        if !eb.contains(e) {
                            *lost.entry((ci, e.clone())).or_default() += 1;
                            if lost_examples.len() < 12 {
                                lost_examples.push(format!("{e} ({u:?}): {pat} -> {printed}"));
                            }
                        }
                    }
                    for e in &eb {
                        if !ea.contains(e) {
                            *gained.entry((ci, e.clone())).or_default() += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        // rethoc, counters kept: the original's zero-width cycle is gone,
        // and compiled control agrees with the regex crate.
        if let (Ok(orig), Ok(new)) = (Regex::with_config(&pat, config(Some(0))), Regex::with_config(&printed, config(Some(0)))) {
            was_rejected += usize::from(zw_rejected(&orig));
            still_rejected += usize::from(zw_rejected(&new));
            assert!(!zw_rejected(&new), "rewritten still has a zero-width cycle: {pat} -> {printed}");
            if admitted(&new) {
                engine_checked += 1;
                let oracle = regex::bytes::Regex::new(&format!("(?s-u){pat}")).unwrap();
                let mut memory = MatcherMemory::default();
                for w in &hs {
                    let mut m = memory.matcher_compiled(&new).unwrap();
                    m.chunk(w);
                    assert_eq!(m.finish(), oracle.is_match(w), "compiled control on {printed} (from {pat}) on {:?}", String::from_utf8_lossy(w));
                }
            }
        }
    }
    growth.sort_by(f64::total_cmp);
    println!(
        "fuzz ({} form): {tried} generated, {rewritten} rewritten, all equal to the original in 20 contexts on {} haystacks; invariant holds",
        if compact { "compact" } else { "union" },
        hs.len()
    );
    println!(
        "  counters kept: {was_rejected} originals rejected for a zero-width cycle, {still_rejected} rewritten; compiled control checked on {engine_checked}"
    );
    println!(
        "  size (HIR nodes) ratio: median {:.2}, p90 {:.2}, max {:.2}",
        growth[growth.len() / 2],
        growth[growth.len() * 9 / 10],
        growth[growth.len() - 1]
    );
    println!("  over budget, left as they were: {over_budget} ({over_rejected} of them with a zero-width cycle, counters kept); patterns that no longer compile: {compile_lost}");
    println!("  worst: {} nodes -> {}: {}\n    -> {}", worst.3, worst.4, worst.1, worst.2);
    let name = |ci: usize| if ci == 0 { "default" } else { "counters kept" };
    println!("  engines lost (config, engine: patterns): {:?}", lost.iter().map(|((c, e), n)| format!("{} {e}: {n}", name(*c))).collect::<Vec<_>>());
    println!("  engines gained (config, engine: patterns): {:?}", gained.iter().map(|((c, e), n)| format!("{} {e}: {n}", name(*c))).collect::<Vec<_>>());
    for l in &lost_examples {
        println!("    LOST {}", l.chars().take(300).collect::<String>());
    }
}

fn corpus(files: &[String]) {
    for file in files {
        let text = std::fs::read_to_string(file).unwrap();
        let patterns: Vec<&str> = text.split('\0').collect();
        let mut changed = Vec::new();
        for p in &patterns {
            let Some(h) = parse(p) else { continue };
            let h = strip(h);
            let (rw, _) = rewrite_budgeted(h.clone());
            if rw != h {
                assert!(invariant(&rw));
                changed.push((p.to_string(), print(&rw), nodes(&rw) as f64 / nodes(&h) as f64));
                println!("  rewritten: {}", p.chars().take(140).collect::<String>());
            }
        }
        println!("\n== {file}: {} patterns, {} rewritten", patterns.len(), changed.len());
        for (name, unroll) in [("default", None), ("counters kept", Some(0))] {
            let mut t: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
            let mut lost: Vec<String> = Vec::new();
            let mut states = (0usize, 0usize);
            for (orig, new, _) in &changed {
                let (Ok(a), Ok(b)) = (Regex::with_config(orig, config(unroll)), Regex::with_config(new, config(unroll))) else {
                    let e = t.entry("compile error (orig, new)").or_default();
                    e.0 += usize::from(Regex::with_config(orig, config(unroll)).is_err());
                    e.1 += usize::from(Regex::with_config(new, config(unroll)).is_err());
                    continue;
                };
                let (ia, ib) = (a.info(), b.info());
                let count = |t: &mut BTreeMap<&str, (usize, usize)>, k, x: bool, y: bool| {
                    let e = t.entry(k).or_default();
                    e.0 += usize::from(x);
                    e.1 += usize::from(y);
                };
                count(&mut t, "zero-width cycle rejection", zw_rejected(&a), zw_rejected(&b));
                count(&mut t, "grouped admits", matches!(ia.grouped_nfa, Some(GroupedNfaInfo::Admitted { .. })), matches!(ib.grouped_nfa, Some(GroupedNfaInfo::Admitted { .. })));
                count(&mut t, "compiled control admits", admitted(&a), admitted(&b));
                for e in ["tier1", "tier2", "tier3", "tier4"] {
                    let (x, y) = (ia.execution.eligible.iter().any(|v| v == e), ib.execution.eligible.iter().any(|v| v == e));
                    count(&mut t, e, x, y);
                    if x && !y {
                        lost.push(format!("{e}: {orig}"));
                    }
                }
                count(&mut t, "auto selects nfa", ia.execution.engine == "nfa", ib.execution.engine == "nfa");
                states.0 += ia.memory.states;
                states.1 += ib.memory.states;
            }
            println!("  {name}: (original, rewritten) over the rewritten patterns");
            for (k, (x, y)) in &t {
                println!("    {k:<28} {x:>5} {y:>5}");
            }
            println!("    NFA state bytes           {:>5} {:>5}", states.0, states.1);
            for l in &lost {
                println!("    LOST {}", l.chars().take(150).collect::<String>());
            }
        }
        let mut g: Vec<f64> = changed.iter().map(|c| c.2).collect();
        g.sort_by(f64::total_cmp);
        if !g.is_empty() {
            println!("  size (HIR nodes) ratio: median {:.2}, p90 {:.2}, max {:.2}", g[g.len() / 2], g[g.len() * 9 / 10], g[g.len() - 1]);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args[0].as_str() {
        "fuzz" => {
            let n: usize = args[1].parse().unwrap();
            fuzz(n, 0x9e37_79b9_7f4a_7c15, true);
            fuzz(n, 0x2545_f491_4f6c_dd1d, false);
        }
        "corpus" => corpus(&args[1..]),
        _ => panic!("fuzz N | corpus FILES"),
    }
}

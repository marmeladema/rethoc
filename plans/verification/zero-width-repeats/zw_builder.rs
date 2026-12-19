//! A/B of the prototype builder rewrite (rethoc_engine::zero_width): every
//! generated pattern compiled with and without it, in the default
//! configuration and with counters kept; engines lost and gained, compile
//! errors, and every engine of the rewritten build checked against the regex
//! crate on every haystack up to 5 bytes, whole and split in two.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use rethoc_engine::zero_width::ZERO_WIDTH_REWRITE;
use rethoc_engine::{CompiledControlInfo, GroupedNfaInfo, GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

fn config(unroll: Option<usize>, decompose: bool) -> RegexConfig {
    let mut c = RegexConfig { grouped_nfa: GroupedNfaMode::Always, compiled_control: true, tier3: true, decompose_unbounded: decompose, ..RegexConfig::default() };
    if let Some(u) = unroll {
        c.max_unroll_states = u;
    }
    c
}

fn build(p: &str, c: RegexConfig, on: bool) -> Result<Regex, String> {
    ZERO_WIDTH_REWRITE.store(on, Ordering::Relaxed);
    Regex::with_config(p, c).map_err(|e| e.to_string())
}

fn engines(r: &Regex) -> Vec<String> {
    let i = r.info();
    let mut v: Vec<String> = i.execution.eligible.clone();
    if matches!(i.grouped_nfa, Some(GroupedNfaInfo::Admitted { .. })) {
        v.push("grouped".into());
    }
    if matches!(i.compiled_control, Some(CompiledControlInfo::Admitted { .. })) {
        v.push("compiled".into());
    }
    v
}

fn zw_rejected(r: &Regex) -> bool {
    matches!(r.info().grouped_nfa, Some(GroupedNfaInfo::Rejected { reason }) if reason.contains("zero-width cycle"))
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



fn finish(memory: &mut MatcherMemory, re: &Regex, engine: &str, a: &[u8], b: &[u8]) -> Option<bool> {
    let mut m = match engine {
        "auto" => memory.matcher(re),
        "grouped" => memory.matcher_grouped(re).ok()?,
        "compiled" => memory.matcher_compiled(re).ok()?,
        t => memory.matcher_for_tier(re, t.parse().unwrap()).ok()?,
    };
    m.chunk(a);
    m.chunk(b);
    Some(m.finish())
}

/// Every engine of `on` against the regex crate.  Tier 0 (the NFA
/// simulation) must agree: it checks the rewritten NFA itself.  Another
/// engine that disagrees while tier 0 agrees has a bug of its own: recorded
/// with whether the same engine of `off` (the build without the rewrite)
/// is eligible and wrong too.
fn check(pat: &str, cfg: &str, on: &Regex, off: &Regex, hs: &[Vec<u8>], memory: &mut MatcherMemory, bugs: &mut BTreeMap<String, Vec<String>>) -> usize {
    let oracle = regex::bytes::Regex::new(&format!("(?s-u){pat}")).unwrap();
    let mut runs = 0;
    let mut seen = std::collections::BTreeSet::new();
    let auto = on.info().execution.engine.clone();
    for w in hs {
        let want = oracle.is_match(w);
        for split in [w.len(), w.len() / 2] {
            let (a, b) = w.split_at(split);
            assert_eq!(finish(memory, on, "0", a, b), Some(want), "tier 0 ({cfg}) on {pat} {:?}", String::from_utf8_lossy(w));
            for e in ["auto", "1", "2", "3", "4", "grouped", "compiled"] {
                let Some(got) = finish(memory, on, e, a, b) else { continue };
                runs += 1;
                if got != want && seen.insert(e) {
                    let before = finish(memory, off, e, a, b);
                    let name = if e == "auto" { format!("auto ({auto})") } else { e.to_string() };
                    let how = match before {
                        None => "not eligible without the rewrite",
                        Some(x) if x == got => "same wrong answer without the rewrite",
                        Some(_) => "RIGHT without the rewrite",
                    };
                    bugs.entry(format!("{name}: {how}")).or_default().push(format!("{cfg}: {pat} on {:?} (split {split}): got {got}, want {want}", String::from_utf8_lossy(w)));
                }
            }
        }
    }
    runs
}

fn corpus(files: &[String]) {
    let configs = [("default", None, false), ("counters kept", Some(0), false)];
    for file in files {
        let text = std::fs::read_to_string(file).unwrap();
        let patterns: Vec<&str> = text.split('\0').filter(|p| !p.is_empty()).collect();
        println!("== {file}: {} patterns", patterns.len());
        for (name, unroll, decompose) in configs {
            let (mut changed, mut zw, mut err, mut states) = (0, (0, 0), (0, 0), (0usize, 0usize));
            let mut lost: BTreeMap<String, usize> = BTreeMap::new();
            let mut gained: BTreeMap<String, usize> = BTreeMap::new();
            let mut auto: BTreeMap<String, usize> = BTreeMap::new();
            for p in &patterns {
                let off = build(p, config(unroll, decompose), false);
                let on = build(p, config(unroll, decompose), true);
                err.0 += usize::from(off.is_err());
                err.1 += usize::from(on.is_err());
                let (Ok(a), Ok(b)) = (off, on) else { continue };
                zw.0 += usize::from(zw_rejected(&a));
                zw.1 += usize::from(zw_rejected(&b));
                let (ea, eb) = (engines(&a), engines(&b));
                if a.info().memory.states != b.info().memory.states || ea != eb {
                    changed += 1;
                    states.0 += a.info().memory.states;
                    states.1 += b.info().memory.states;
                    println!("  changed ({name}): {}", p.chars().take(160).collect::<String>());
                }
                if a.info().execution.engine != b.info().execution.engine {
                    *auto.entry(format!("{} -> {}", a.info().execution.engine, b.info().execution.engine)).or_default() += 1;
                }
                for e in &ea {
                    if !eb.contains(e) {
                        *lost.entry(e.clone()).or_default() += 1;
                    }
                }
                for e in &eb {
                    if !ea.contains(e) {
                        *gained.entry(e.clone()).or_default() += 1;
                    }
                }
            }
            println!("  {name}: NFA changed {changed}; zero-width cycle rejections {} -> {}; compile errors {} -> {}; states over changed {} -> {}; engines lost {lost:?}, gained {gained:?}; auto engine changes {auto:?}", zw.0, zw.1, err.0, err.1, states.0, states.1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args[0] == "corpus" {
        corpus(&args[1..]);
        return;
    }
    let count: usize = args[0].parse().unwrap();
    let seed: u64 = args.get(1).map_or(0x9e37_79b9_7f4a_7c15, |s| s.parse().unwrap());
    let hs = haystacks();
    let mut rng = Rng(seed);
    let mut memory = MatcherMemory::default();
    let configs = [("default", None, false), ("counters kept", Some(0), false), ("counters kept, decomposed", Some(0), true)];
    let mut lost: BTreeMap<String, usize> = BTreeMap::new();
    let mut gained: BTreeMap<String, usize> = BTreeMap::new();
    let mut examples: Vec<String> = Vec::new();
    let mut bugs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut generated, mut affected, mut checked) = (0, [0usize; 3], 0usize);
    let (mut zw_before, mut zw_after, mut err_new, mut err_gone) = ([0usize; 3], [0usize; 3], 0, 0);
    let mut states = [(0usize, 0usize); 3];
    while generated < count {
        generated += 1;
        let pat = generate(&mut rng, 4);
        if regex::bytes::Regex::new(&format!("(?s-u){pat}")).is_err() {
            continue;
        }
        for (ci, (name, unroll, decompose)) in configs.iter().enumerate() {
            let off = build(&pat, config(*unroll, *decompose), false);
            let on = build(&pat, config(*unroll, *decompose), true);
            match (&off, &on) {
                (Ok(_), Err(e)) => {
                    err_new += 1;
                    println!("NEW ERROR ({name}): {pat}: {e}");
                }
                (Err(_), Ok(_)) => err_gone += 1,
                (Ok(a), Ok(b)) => {
                    zw_before[ci] += usize::from(zw_rejected(a));
                    zw_after[ci] += usize::from(zw_rejected(b));
                    if zw_rejected(b) && examples.len() < 40 {
                        examples.push(format!("STILL ZERO-WIDTH ({name}): {pat}"));
                    }
                    let (ea, eb) = (engines(a), engines(b));
                    let changed = a.info().memory.states != b.info().memory.states || ea != eb;
                    if changed {
                        affected[ci] += 1;
                        states[ci].0 += a.info().memory.states;
                        states[ci].1 += b.info().memory.states;
                        checked += check(&pat, name, b, a, &hs, &mut memory, &mut bugs);
                    }
                    for e in &ea {
                        if !eb.contains(e) {
                            *lost.entry(format!("{name} {e}")).or_default() += 1;
                            if examples.len() < 40 {
                                examples.push(format!("LOST {e} ({name}): {pat}"));
                            }
                        }
                    }
                    for e in &eb {
                        if !ea.contains(e) {
                            *gained.entry(format!("{name} {e}")).or_default() += 1;
                        }
                    }
                }
                (Err(_), Err(_)) => {}
            }
        }
    }
    println!("{generated} generated; NFA changed by the rewrite: default {}, counters kept {}, counters kept + decomposed {}", affected[0], affected[1], affected[2]);
    println!("tier 0 of every changed build agrees with the regex crate; other engines: {checked} runs (whole and split in two)");
    for (ci, (name, _, _)) in configs.iter().enumerate() {
        println!("  {name}: zero-width cycle rejections {} -> {}; NFA states over changed patterns {} -> {}", zw_before[ci], zw_after[ci], states[ci].0, states[ci].1);
    }
    println!("  compile errors: {err_new} new, {err_gone} gone");
    println!("  engine bugs (tier 0 right, the engine wrong), patterns per engine and status:");
    for (k, v) in &bugs {
        println!("    {k}: {}", v.len());
        for x in v.iter().take(4) {
            println!("      {}", x.chars().take(260).collect::<String>());
        }
    }
    println!("  engines lost: {lost:?}");
    println!("  engines gained: {gained:?}");
    for e in &examples {
        println!("    {}", e.chars().take(300).collect::<String>());
    }
}

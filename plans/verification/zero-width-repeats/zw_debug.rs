use std::sync::atomic::Ordering;

use rethoc_engine::zero_width::ZERO_WIDTH_REWRITE;
use rethoc_engine::{GroupedNfaMode, MatcherMemory, Regex, RegexConfig};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let pat = &args[0];
    let hay = args.get(1).map_or(Vec::new(), |h| h.as_bytes().to_vec());
    let oracle = regex::bytes::Regex::new(&format!("(?s-u){pat}")).unwrap().is_match(&hay);
    println!("oracle {oracle}");
    for (name, unroll, merge) in [("default", 32, true), ("counters kept", 0, true), ("counters kept, no merge", 0, false)] {
        for on in [false, true] {
            ZERO_WIDTH_REWRITE.store(on, Ordering::Relaxed);
            let c = RegexConfig { grouped_nfa: GroupedNfaMode::Always, compiled_control: true, tier3: true, max_unroll_states: unroll, merge_repetitions: merge, ..RegexConfig::default() };
            let re = Regex::with_config(pat, c).unwrap();
            let mut memory = MatcherMemory::default();
            let mut out = Vec::new();
            let i = re.info();
            out.push(format!("engine={} state-bytes={}", i.execution.engine, re.info().memory.states));
            let mut m = memory.matcher(&re);
            m.chunk(&hay);
            out.push(format!("auto={}", m.finish()));
            for t in 0..=4 {
                if let Ok(mut m) = memory.matcher_for_tier(&re, t) {
                    m.chunk(&hay);
                    out.push(format!("t{t}={}", m.finish()));
                }
            }
            if let Ok(mut m) = memory.matcher_grouped(&re) {
                m.chunk(&hay);
                out.push(format!("grouped={}", m.finish()));
            }
            if let Ok(mut m) = memory.matcher_compiled(&re) {
                m.chunk(&hay);
                out.push(format!("compiled={}", m.finish()));
            }
            println!("{name:<24} rewrite={on:<5} {}", out.join(" "));
        }
    }
}

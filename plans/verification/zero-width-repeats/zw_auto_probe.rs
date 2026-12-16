//! Default configuration (and counters kept): the automatic engine and its
//! answer, with the step-1 prototype off and on.
use std::sync::atomic::Ordering;

use rethoc_engine::SMALL_RULE;
use rethoc_engine::{MatcherMemory, Regex, RegexConfig};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let hay = args[0].as_bytes();
    for pat in &args[1..] {
        let want = regex::bytes::Regex::new(&format!("(?s-u){pat}")).unwrap().is_match(hay);
        for unroll in [32, 0] {
            for on in [false, true] {
                SMALL_RULE.store(on, Ordering::Relaxed);
                let c = RegexConfig { max_unroll_states: unroll, ..RegexConfig::default() };
                let re = Regex::with_config(pat, c).unwrap();
                let mut memory = MatcherMemory::default();
                let mut m = memory.matcher(&re);
                m.chunk(hay);
                let got = m.finish();
                println!("{pat:<34} unroll={unroll:<2} rule={on:<5} auto={:<8} {}", re.info().execution.engine, if got == want { "right" } else { "WRONG" });
            }
        }
    }
}

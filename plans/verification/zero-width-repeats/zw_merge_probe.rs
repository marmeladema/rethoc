use std::sync::atomic::Ordering;

use rethoc_engine::SMALL_RULE;
use rethoc_engine::{Regex, RegexConfig};

fn main() {
    SMALL_RULE.store(false, Ordering::Relaxed);
    for pat in std::env::args().skip(1) {
        for merge in [true, false] {
            let c = RegexConfig { merge_repetitions: merge, tier3: true, ..RegexConfig::default() };
            let re = Regex::with_config(&pat, c).unwrap();
            let i = re.info();
            println!("{pat:<40} merge={merge:<5} engine={} eligible={:?}", i.execution.engine, i.execution.eligible);
        }
    }
}

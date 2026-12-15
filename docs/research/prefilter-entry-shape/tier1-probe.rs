// Probes to append to rethoc-engine/src/prefilter.rs (see ../prefilter-entry-shape.md).
#[cfg(test)]
mod probe {
    use super::*;
    use crate::{MatcherMemory, Regex};
    use std::time::Instant;

    fn scan(memory: &mut MatcherMemory, re: &Regex, hay: &[u8]) -> bool {
        let mut m = memory.matcher(re);
        for chunk in hay.chunks(16 * 1024) {
            m.chunk(chunk);
        }
        m.finish()
    }

    fn best_ns(re: &Regex, hay: &[u8]) -> f64 {
        let mut memory = MatcherMemory::default();
        assert!(!scan(&mut memory, re, hay));
        (0..15)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(scan(&mut memory, re, std::hint::black_box(hay)));
                t.elapsed().as_nanos() as f64
            })
            .fold(f64::INFINITY, f64::min)
    }

    #[test]
    #[ignore]
    fn probe_threshold() {
        let mut state = 0x9E37_79B9u32;
        let hay: Vec<u8> = (0..1 << 20)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        println!("n\tengine\tnone GB/s\tclass GB/s\trange GB/s\tclass/none");
        for n in [1u8, 2, 3, 4, 6, 8, 12, 16, 20, 24, 32, 48, 64] {
            let (lo, hi) = (0x20u8, 0x20 + n - 1);
            let pattern = std::env::var("PROBE_TAIL").map_or_else(
                |_| format!("[\\x{lo:02x}-\\x{hi:02x}]\\x00\\x01\\x02"),
                |tail| format!("[\\x{lo:02x}-\\x{hi:02x}]{tail}"),
            );
            let mut re = Regex::new(&pattern).expect("compiles");
            let mut set = [false; 256];
            (lo..=hi).for_each(|b| set[b as usize] = true);
            let gbs = |ns: f64| hay.len() as f64 / ns;
            re.prefilter = Prefilter::None;
            let none = best_ns(&re, &hay);
            re.prefilter = Prefilter::Memclass(MemclassTable::from_set(&set).unwrap());
            let class = best_ns(&re, &hay);
            re.prefilter = Prefilter::Range(lo, hi);
            let range = best_ns(&re, &hay);
            println!(
                "{n}\t{:?}\t{:.2}\t{:.2}\t{:.2}\t{:.2}",
                re.engine(),
                gbs(none),
                gbs(class),
                gbs(range),
                class / none
            );
        }
    }

    fn json_string(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return out,
                '\\' => match chars.next().unwrap() {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap_or('?'));
                    }
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        out
    }

    fn old_select(set: &[bool; 256]) -> Prefilter {
        let bytes: Vec<u8> = (0..=255u8).filter(|&b| set[b as usize]).collect();
        match bytes.len() {
            0 => Prefilter::None,
            1 => Prefilter::Memchr1(bytes[0]),
            2 => Prefilter::Memchr2(bytes[0], bytes[1]),
            3 => Prefilter::Memchr3(bytes[0], bytes[1], bytes[2]),
            4..=8 => Prefilter::Memclass(MemclassTable::new(&bytes)),
            _ if bytes[bytes.len() - 1] - bytes[0] < 16 => Prefilter::Range(bytes[0], bytes[bytes.len() - 1]),
            _ => Prefilter::None,
        }
    }

    fn kind(p: &Prefilter) -> &'static str {
        match p {
            Prefilter::None => "none",
            Prefilter::Memchr1(_) => "memchr1",
            Prefilter::Memchr2(..) => "memchr2",
            Prefilter::Memchr3(..) => "memchr3",
            Prefilter::Memclass(_) => "memclass",
            Prefilter::Range(..) => "range",
        }
    }

    #[test]
    #[ignore]
    fn probe_corpus() {
        use std::collections::BTreeMap;
        let mut patterns: Vec<String> = Vec::new();
        for corpus in ["et-open", "snort-community", "owasp-crs"] {
            let path = format!("{}/../corpus/{corpus}/patterns.jsonl", env!("CARGO_MANIFEST_DIR"));
            for line in std::fs::read_to_string(path).unwrap().lines() {
                let key = "\"pattern\": \"";
                let Some(at) = line.find(key) else { continue };
                let p = json_string(&line[at + key.len()..]);
                if !patterns.contains(&p) {
                    patterns.push(p);
                }
            }
        }
        let (mut compiled, mut empty_start, mut bail) = (0, 0, 0);
        let mut old_kinds: BTreeMap<&str, usize> = BTreeMap::new();
        let mut new_kinds: BTreeMap<&str, usize> = BTreeMap::new();
        // Old `none` with a known set: (size bucket) -> (count, fits in a table)
        let mut none_sizes: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
        let mut gained: Vec<(usize, String, String)> = Vec::new();
        for p in &patterns {
            let Ok(re) = Regex::new(p) else { continue };
            compiled += 1;
            if re.start_closure_matches {
                empty_start += 1;
                continue;
            }
            let Some(set) = start_bytes(re.start, &re.states, &re.classes, &re.byte_tables) else {
                bail += 1;
                continue;
            };
            let (old, new) = (old_select(&set), select(&set));
            *old_kinds.entry(kind(&old)).or_default() += 1;
            *new_kinds.entry(kind(&new)).or_default() += 1;
            let size = set.iter().filter(|&&m| m).count();
            if matches!(old, Prefilter::None) {
                let bucket = [8, 16, 24, 32, 48, 64, 96, 128, 192, 256].into_iter().find(|&b| size <= b).unwrap();
                let e = none_sizes.entry(bucket).or_default();
                e.0 += 1;
                e.1 += usize::from(MemclassTable::from_set(&set).is_some());
            }
            if kind(&old) != kind(&new) {
                gained.push((size, new.to_string(), p.chars().take(90).collect()));
            }
        }
        println!("distinct patterns {}, compiled {compiled}, empty-matching start {empty_start}, assertion at start {bail}", patterns.len());
        println!("old: {old_kinds:?}");
        println!("new: {new_kinds:?}");
        println!("old none by start-set size (<= bucket): count, fits a table");
        for (b, (n, fit)) in &none_sizes {
            println!("  <= {b:3}: {n:5} {fit:5}");
        }
        println!("changed ({}):", gained.len());
        gained.sort();
        for (size, pf, p) in gained.iter().take(40) {
            println!("  {size:3} {pf}  {p}");
        }
    }

    #[test]
    #[ignore]
    fn probe_ranges() {
        let mut patterns: Vec<String> = Vec::new();
        for corpus in ["et-open", "snort-community", "owasp-crs"] {
            let path = format!("{}/../corpus/{corpus}/patterns.jsonl", env!("CARGO_MANIFEST_DIR"));
            for line in std::fs::read_to_string(path).unwrap().lines() {
                let key = "\"pattern\": \"";
                let Some(at) = line.find(key) else { continue };
                let p = json_string(&line[at + key.len()..]);
                if !patterns.contains(&p) { patterns.push(p); }
            }
        }
        let mut contiguous_class = 0;
        for p in &patterns {
            let Ok(re) = Regex::new(p) else { continue };
            if re.start_closure_matches { continue; }
            let Some(set) = start_bytes(re.start, &re.states, &re.classes, &re.byte_tables) else { continue };
            let bytes: Vec<u8> = (0..=255u8).filter(|&b| set[b as usize]).collect();
            let n = bytes.len();
            match select(&set) {
                Prefilter::Range(lo, hi) => {
                    let span = (hi - lo) as usize + 1;
                    println!("RANGE n={n:2} span={span:2} extra={:2} exact_table={}  {}", span - n,
                        MemclassTable::from_set(&set).is_some(), p.chars().take(70).collect::<String>());
                }
                Prefilter::Memclass(_) if n > 3 && (bytes[n-1] - bytes[0]) as usize + 1 == n => {
                    contiguous_class += 1;
                    println!("CONTIG-CLASS n={n:2} {}", p.chars().take(70).collect::<String>());
                }
                _ => {}
            }
        }
        println!("contiguous sets on the class table: {contiguous_class}");
    }
}

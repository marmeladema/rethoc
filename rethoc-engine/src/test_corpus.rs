//! The pattern corpora of `corpus/`, for tests and benchmarks.
//!
//! Shared by the unit tests (`crate::test_corpus`) and the benches, which
//! include this file with `#[path]`: it uses nothing from the crate.

/// The unique patterns of the corpus in `corpus/<name>`: those that have
/// an equivalent in the dialect (the others have no `pattern`).
pub fn corpus_patterns(name: &str) -> Vec<String> {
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

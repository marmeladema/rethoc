//! The optional sequence identity of the plan (5.1) against the regex crate,
//! inside 42 contexts, on every input up to 6 bytes; and deliberately wrong
//! forms that must differ.
use regex::bytes::Regex;

fn main() {
    // (original, rewritten, expected equal)
    let pairs: &[(&str, &str, bool)] = &[
        // unbounded loop over a sequence whose parts all match empty
        // everywhere: (R1...Rk)* = (R1|...|Rk)*, then X? -> X
        (r"(?:a?b?)*", r"(?:a|b)*", true),
        (r"(?:a?b?)+", r"(?:a|b)*", true),
        (r"(?:a?b*)*", r"(?:a|b)*", true),
        (r"(?:a?(?:bc)?)*", r"(?:a|bc)*", true),
        (r"(?:(?:a|)(?: |)b?)*x", r"(?:a| |b)*x", true),
        (r"(?:a*(?:b|c)?)+", r"(?:a|b|c)*", true),
        // not valid with a bound, nor with an assertion in the sequence
        (r"(?:a?b?){0,2}", r"(?:a|b){0,2}", false),
        (r"(?:a?b?){1,2}", r"(?:a|b){0,2}", false),
        (r"(?:a?\b)*", r"(?:a|\b)*", false),
        (r"(?:a?\b)*", r"a*", false),
        // the exact rewrite with an assertion needs the split
        (r"(?:a?\b)*", r"(?:a\b)*", true),
        (r"(?:a?\bb?)*", r"(?:a\bb?|\bb)*", true),
    ];
    let left = ["", "^", r"\b", r"\B", "a", " ", "b"];
    let right = ["", "$", r"\b", r"\B", "a", " "];
    let alphabet = b"ab_ \n";
    let mut inputs: Vec<Vec<u8>> = vec![vec![]];
    let mut layer: Vec<Vec<u8>> = vec![vec![]];
    for _ in 0..6 {
        layer = layer
            .iter()
            .flat_map(|w| alphabet.iter().map(move |&c| [w.as_slice(), &[c]].concat()))
            .collect();
        inputs.extend(layer.iter().cloned());
    }
    println!("{} inputs, {} contexts", inputs.len(), left.len() * right.len());
    let mut ok = true;
    for &(a, b, equal) in pairs {
        let mut witness = None;
        'search: for l in left {
            for r in right {
                let ra = Regex::new(&format!("(?-u){l}(?:{a}){r}")).unwrap();
                let rb = Regex::new(&format!("(?-u){l}(?:{b}){r}")).unwrap();
                for w in &inputs {
                    if ra.is_match(w) != rb.is_match(w) {
                        witness = Some((l, r, w.clone(), ra.is_match(w)));
                        break 'search;
                    }
                }
            }
        }
        let verdict = match (&witness, equal) {
            (None, true) => "equal on every input and context".to_string(),
            (Some((l, r, w, m)), false) => format!(
                "differs, as expected: {l}(..){r} on {:?}: original {m}, rewrite {}",
                String::from_utf8_lossy(w),
                !m
            ),
            (None, false) => {
                ok = false;
                "UNEXPECTEDLY equal".into()
            }
            (Some((l, r, w, _)), true) => {
                ok = false;
                format!("UNEXPECTED difference: {l}(..){r} on {:?}", String::from_utf8_lossy(w))
            }
        };
        println!("{a:<16} vs {b:<30} {verdict}");
    }
    println!("{}", if ok { "all as expected" } else { "MISMATCH" });
}

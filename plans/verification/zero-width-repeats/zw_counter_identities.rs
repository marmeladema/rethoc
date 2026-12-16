//! Temporary: check the zero-width repeat rewrites against the regex crate,
//! inside many contexts, on every input up to length 6.
use regex::bytes::Regex;

fn main() {
    // (original, rewritten, expected equal)
    let pairs: &[(&str, &str, bool)] = &[
        // lower bound 0: R{0,m} = P{0,m}
        (r"(?:\b|a){0,3}", r"a{0,3}", true),
        (r"(?:a?\b){0,3}", r"(?:a\b){0,3}", true),
        (r"(?:a?){0,4}", r"a{0,4}", true),
        // lower bound 1: R{1,m} = Z | P{1,m}
        (r"(?:\b|a){1,3}", r"(?:\b|a{1,3})", true),
        (r"(?:a|\B){1,3}", r"(?:\B|a{1,3})", true),
        (r"(?:a?\b){1,2}", r"(?:\b|(?:a\b){1,2})", true),
        // lower bound n >= 2: R{n,m} = P{n,m} | (fewer than n P laps with Z at one junction)
        (r"(?:\b|a){2,4}", r"(?:a{2,4}|\ba?|a\b)", true),
        (r"(?:\b|a){3,3}", r"(?:a{3}|\ba{0,2}|a\ba?|aa\b)", true),
        //   compact form when 2n-2 <= m (and for m unbounded)
        (r"(?:\b|a){2,4}", r"(?:a{2,4}|a?\ba?)", true),
        (r"(?:\b|a){2,}", r"(?:a{2,}|a?\ba?)", true),
        (r"(?:a?\b){2,}", r"(?:(?:a\b){2,}|(?:a\b)?\b(?:a\b)?)", true),
        (r"(?:\b|a){3,4}", r"(?:a{3,4}|a{0,2}\ba{0,2})", true),
        (r"(?:a?){3,5}", r"a{0,5}", true),
        // wrong rewrites: must differ somewhere
        (r"(?:\b|a){2,4}", r"a{0,4}", false),
        (r"(?:\b|a){2,4}", r"(?:\b|a{2,4})", false),
        (r"(?:\b|[a ]){3,3}", r"(?:[a ]{3}|[a ]{0,2}\b[a ]{0,2})", false),
        (r"(?:\b|[a ]){3,3}", r"(?:[a ]{3}|\b[a ]{0,2}|[a ]\b[a ]?|[a ][a ]\b)", true),
        (r"(?:\b|[a ]){2,}", r"(?:[a ]{2,}|[a ]?\b[a ]?)", true),
        //   a star is not a bounded counter
        (r"a*", r"a{0,3}", false),
        (r"(?:\b|a)*", r"a{0,3}", false),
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

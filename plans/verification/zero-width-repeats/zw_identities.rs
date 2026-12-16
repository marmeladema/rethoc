//! Temporary: check the zero-width repeat rewrites against the regex crate,
//! inside many contexts, on every input up to length 6.
use regex::bytes::Regex;

fn main() {
    // (original, rewritten, expected equal)
    let pairs: &[(&str, &str, bool)] = &[
        // star: drop the zero-width part of the body
        (r"(?:\b|a)*", r"a*", true),
        (r"(?:\B|a|b)*", r"(?:a|b)*", true),
        (r"(?:a?\b)*", r"(?:a\b)*", true),
        (r"(?:(?:a|)\b)*", r"(?:a\b)*", true),
        (r"(?:\b|a|b\B)*", r"(?:a|b\B)*", true),
        (r"(?:a?\b?b?)*", r"(?:a\b?b?|(?:\b|)b)*", true),
        (r"(?:^|a)*b", r"a*b", true),
        // plus: Z | P+, or equivalently (Z | P) P*
        (r"(?:a|\B)+", r"(?:\B|a+)", true),
        (r"(?:a|\B)+", r"(?:a|\B)a*", true),
        (r"(?:a?\b)+", r"(?:\b|(?:a\b)+)", true),
        (r"(?:a?\b?b?)+", r"(?:\b|)|(?:a\b?b?|(?:\b|)b)+", true),
        // R{n,} = R{n} P*
        (r"(?:\b|a){2,}", r"(?:\b|a){2}a*", true),
        // wrong rewrites: must differ somewhere
        (r"(?:a|\B)+", r"a*", false),
        (r"(?:a?\b)*", r"a*", false),
        (r"(?:\b|a){2,}", r"a*", false),
        (r"(?:\b|a){2,}", r"(?:\b|a)a*", false),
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

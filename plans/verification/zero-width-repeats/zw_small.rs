//! Step 1 of the plan (the small rule): each written repetition against the
//! form step 1 gives, with the regex crate, inside 42 contexts, on every
//! input up to 6 bytes; and deliberately wrong forms that must differ.
use regex::bytes::Regex;

fn main() {
    // (original, rewritten, expected equal)
    let pairs: &[(&str, &str, bool)] = &[
        // min 0: drop the branches that only match empty
        (r"(?:\b|a){0,5}", r"a{0,5}", true),
        (r"(?:^|\B|ab){0,3}", r"(?:ab){0,3}", true),
        (r"(?:\b|a|b?){0,3}", r"(?:a|b?){0,3}", true),
        (r"(?:\b|a){0,1}", r"a?", true),
        (r"(?:$|a|b)*", r"(?:a|b)*", true),
        // min 1: R{1,m} = (rest){1,m} | (dropped branches)
        (r"(?:\b|a){1,5}", r"(?:a{1,5}|\b)", true),
        (r"(?:^|\b|ab){1,4}", r"(?:(?:ab){1,4}|^|\b)", true),
        (r"(?:\b|a|b?){1,3}", r"(?:(?:a|b?){1,3}|\b)", true),
        (r"(?:\B|a)+", r"(?:a+|\B)", true),
        (r"(?:\b|(?m:^)|a){1,2}", r"(?:a{1,2}|\b|(?m:^))", true),
        // `X{0,k}` branches: `X{1,k}` joins P and the empty string joins Z,
        // so Z holds everywhere and the result is P{0,m}.
        (r"(?:\b|a|b?){0,3}", r"(?:a|b){0,3}", true),
        (r"(?:\b|a|b?){1,3}", r"(?:a|b){0,3}", true),
        (r"(?:\b|a{0,2}|b)+", r"(?:a{1,2}|b)*", true),
        (r"(?:\B|(?:ab)*)+", r"(?:ab)*", true),
        (r"(?:e*){1,3}", r"(?:e+){0,3}", true),
        (r"(?:a{0,2})+", r"(?:a{1,2})*", true),
        // Unbounded, any lower bound, when Z holds everywhere.
        (r"(?:a?){2,}", r"a*", true),
        (r"(?:e|){2,}", r"e*", true),
        (r"(?:\b|a|b?){3,}", r"(?:a|b)*", true),
        (r"(?:e*|y){40,}", r"(?:e+|y)*", true),
        // min 2 is not covered: dropping or moving the branch is wrong
        (r"(?:\b|a){2,4}", r"(?:a{2,4}|\b)", false),
        (r"(?:\b|a){2,4}", r"a{2,4}", false),
        (r"(?:\b|a){1,5}", r"a{1,5}", false),
        (r"(?:\b|a{0,2})+", r"(?:a{1,2})+", false),
        (r"(?:\b|a){2,}", r"(?:a{2,}|\b)", false),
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

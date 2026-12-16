//! The companions proposed for the match-table tests that step 1 changes:
//! each must match exactly what the original matches, so the test's inputs
//! stay valid, while keeping a body that step 1 leaves (a cycle remains).
use regex::bytes::Regex;

fn main() {
    let pairs: &[(&str, &str, &[u8])] = &[
        (r"^a{2,5}(?:b|\b|\B)*$", r"^a{2,5}(?:(?:b|\b|\B)b*)*$", b"ab_ "),
        (r"^x(a{0,2})+y$", r"^x(a{0,2}a?)+y$", b"xay "),
        (r"^y{4,30}((x| *| +))*$", r"^y{4,30}((x| *| +) *)*$", b"yx !"),
        (r"(e*){2,}d", r"(e*e?){2,}d", b"edx "),
        (r"(e*|y){40,}d", r"(e*e?|y){40,}d", b"eyd "),
        (r"^((e*){30,}f?){30,}d$", r"^((e*e?){12,}f?){30,}d$", b"efd "),
    ];
    let mut ok = true;
    for (a, b, alphabet) in pairs {
        let ra = Regex::new(&format!("(?s-u){a}")).unwrap();
        let rb = Regex::new(&format!("(?s-u){b}")).unwrap();
        let mut layer: Vec<Vec<u8>> = vec![vec![]];
        let mut count = 1usize;
        let mut diff = None;
        for _ in 0..8 {
            layer = layer.iter().flat_map(|w| alphabet.iter().map(move |&c| [w.as_slice(), &[c]].concat())).collect();
            count += layer.len();
            for w in std::iter::once(&vec![]).chain(layer.iter()) {
                if diff.is_none() && ra.is_match(w) != rb.is_match(w) {
                    diff = Some(String::from_utf8_lossy(w).into_owned());
                }
            }
        }
        match diff {
            None => println!("{a:<28} = {b:<32} on {count} haystacks up to 8 bytes"),
            Some(w) => {
                ok = false;
                println!("{a:<28} DIFFERS from {b} on {w:?}");
            }
        }
    }
    println!("{}", if ok { "all equal" } else { "MISMATCH" });
}

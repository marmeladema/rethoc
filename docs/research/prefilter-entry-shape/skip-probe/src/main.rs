//! perf-stat probe: `skip-probe <memrange|memclass|r0|r32|none> <k> <reps> [KiB]`
//! runs the `prefilter_skip` loop `reps` times over `KiB` (default 64) of
//! random bytes, for a class of `k` byte values, and prints the number of
//! calls.  `r0` and `r32` are the entry-shape variants in `variants.rs`.
//! Use at least 1024 KiB: below that the branch predictor learns the input.
use std::hint::black_box;

mod variants;

use rethoc_engine::memclass::{MemclassTable, memclass};
use rethoc_engine::memrange_simd;

#[inline(always)]
fn count(hay: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> usize {
    let mut i = 0;
    let mut found = 0;
    while let Some(offset) = find(&hay[i..]) {
        found += 1;
        i += offset + 1;
    }
    found
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let k: u8 = args[2].parse().unwrap();
    let reps: usize = args[3].parse().unwrap();
    let mut state: u32 = 0x9E37_79B9;
    let kib: usize = args.get(4).map_or(64, |s| s.parse().unwrap());
    let hay: Vec<u8> = (0..kib * 1024)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let (lo, hi) = (0x20u8, 0x20 + k - 1);
    let table = MemclassTable::from_set(&std::array::from_fn(|b| (lo..=hi).contains(&(b as u8)))).unwrap();
    let mut calls = 0;
    match args[1].as_str() {
        "memrange" => for _ in 0..reps { calls += count(black_box(&hay), |h| memrange_simd(lo, hi, h)) + 1 },
        "memclass" => for _ in 0..reps { calls += count(black_box(&hay), |h| memclass(&table, h)) + 1 },
        "r0" => for _ in 0..reps { calls += count(black_box(&hay), |h| variants::r0(lo, hi, h)) + 1 },
        "r32" => for _ in 0..reps { calls += count(black_box(&hay), |h| variants::r32(lo, hi, h)) + 1 },
        "none" => for _ in 0..reps { calls += black_box(&hay).len() },
        _ => panic!("variant"),
    }
    println!("{calls}");
}

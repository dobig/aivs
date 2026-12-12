//! How much of `new` is already present in `old` at chunk granularity (FastCDC)?
//! usage: cargo run --release --example chunkdiff <old> <new> [avg_kib]
use std::collections::HashSet;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let avg: usize = a.get(3).and_then(|x| x.parse().ok()).unwrap_or(64) * 1024;
    let old = std::fs::read(&a[1]).unwrap();
    let new = std::fs::read(&a[2]).unwrap();
    let chunks = |d: &[u8]| -> Vec<(blake3::Hash, usize)> {
        fastcdc::v2020::FastCDC::new(d, avg / 4, avg, avg * 4)
            .map(|c| (blake3::hash(&d[c.offset..c.offset + c.length]), c.length))
            .collect()
    };
    let have: HashSet<_> = chunks(&old).into_iter().map(|c| c.0).collect();
    let nc = chunks(&new);
    let shared: usize = nc.iter().filter(|c| have.contains(&c.0)).map(|c| c.1).sum();
    println!(
        "{:>7.1} MB new file, {:>5.1}% already in old at {} KiB avg chunks -> {:.1} MB unique",
        new.len() as f64 / 1e6,
        100.0 * shared as f64 / new.len() as f64,
        avg / 1024,
        (new.len() - shared) as f64 / 1e6
    );
}

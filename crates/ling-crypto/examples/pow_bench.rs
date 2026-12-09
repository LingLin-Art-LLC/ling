//! HyperTorus hash-rate bench:
//!   cargo run --release -p ling-crypto --example pow_bench -- [threads] [lanes] [secs]
//! Each thread runs a `hypertorus::Miner` with `lanes` scratchpads interleaved (1-4).
use ling_crypto::hypertorus::Miner;
use std::time::{Duration, Instant};

fn main() {
    let arg = |i: usize, d: u64| std::env::args().nth(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let (threads, lanes, secs) = (arg(1, 1) as usize, arg(2, 1) as usize, arg(3, 5));
    let stop = Instant::now() + Duration::from_secs(secs);
    let t0 = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            std::thread::spawn(move || {
                let mut m = Miner::new(lanes);
                let prefix = [7u8; 120];
                let mut n = (t as u64) << 40;
                let mut done = 0u64;
                while Instant::now() < stop {
                    // difficulty 0 never passes: pure hashing
                    let (_, k) = m.search(&prefix, n, 1, 0);
                    n += k;
                    done += k;
                }
                done
            })
        })
        .collect();
    let total: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let el = t0.elapsed().as_secs_f64();
    println!("threads={threads} lanes={lanes} hashes={total} rate={:.1} H/s", total as f64 / el);
}

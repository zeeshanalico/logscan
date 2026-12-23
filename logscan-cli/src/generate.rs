//! Synthetic log generator.
//!
//! Produces a realistic-looking web service log with a hidden incident:
//! - normal traffic (GET/POST, cache hits, background jobs, rate limits, pool stats)
//! - one auth failure around 1/3 of the way in
//! - a burst of DB timeouts between 60% and 62% of the file
//! - three worker panics somewhere after the burst starts
//!
//! A good summary should surface all of these in a few hundred tokens.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;

/// xorshift64: tiny deterministic PRNG, so the same seed always gives the same file.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

pub fn write_sample(path: &Path, lines: usize, seed: u64) -> Result<()> {
    let mut rng = Rng::new(seed);
    let mut w = BufWriter::new(File::create(path)?);

    let incident_start = lines * 60 / 100;
    let incident_end = lines * 62 / 100;
    let panic_at: Vec<usize> = (0..3)
        .map(|_| incident_start + rng.below((lines - incident_start) as u64) as usize)
        .collect();
    let auth_fail_at = lines / 3;

    for i in 0..lines {
        let ts = timestamp(i);

        if panic_at.contains(&i) {
            writeln!(
                w,
                "{ts} FATAL worker panic: index out of range at src/handler.rs:88"
            )?;
            continue;
        }
        if i == auth_fail_at {
            writeln!(
                w,
                "{ts} ERROR auth failed to refresh token: connection refused (upstream=10.0.4.17:8443)"
            )?;
            continue;
        }
        if (incident_start..incident_end).contains(&i) && rng.below(3) == 0 {
            writeln!(
                w,
                "{ts} ERROR db query timeout after {}ms on pool replica-{}",
                5_000 + rng.below(500),
                rng.below(4)
            )?;
            continue;
        }

        match rng.below(100) {
            0..=69 => writeln!(
                w,
                "{ts} INFO  http GET /api/users/{} 200 {}ms",
                rng.below(100_000),
                1 + rng.below(80)
            )?,
            70..=79 => writeln!(
                w,
                "{ts} INFO  http POST /api/orders 201 {}ms user_id={}",
                5 + rng.below(200),
                rng.below(100_000)
            )?,
            80..=87 => writeln!(
                w,
                "{ts} DEBUG cache hit key=session:{}{:011x}",
                rng.below(10),
                rng.next() & 0x7FF_FFFF_FFFF
            )?,
            88..=92 => writeln!(
                w,
                "{ts} INFO  worker job {} completed in {}ms",
                rng.below(1_000_000),
                10 + rng.below(3_000)
            )?,
            93..=96 => writeln!(
                w,
                "{ts} WARN  http GET /api/search 429 rate limited ip={}.{}.{}.{}",
                10 + rng.below(200),
                rng.below(256),
                rng.below(256),
                1 + rng.below(254)
            )?,
            _ => writeln!(
                w,
                "{ts} INFO  db pool stats active={} idle={}",
                rng.below(50),
                rng.below(50)
            )?,
        }
    }
    w.flush()?;
    Ok(())
}

/// One line every 7 ms starting at 14:00:00.
fn timestamp(i: usize) -> String {
    let ms_total = i as u64 * 7;
    let h = (14 + ms_total / 3_600_000) % 24;
    let m = (ms_total / 60_000) % 60;
    let s = (ms_total / 1_000) % 60;
    let ms = ms_total % 1_000;
    format!("2026-12-04T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

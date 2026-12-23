//! Sequential vs parallel parsing.  Run with: cargo bench -p logscan-core

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use logscan_core::{parse, parse_parallel, Config};

fn sample(lines: usize) -> String {
    let mut s = String::with_capacity(lines * 70);
    for i in 0..lines {
        let ts = format!(
            "2026-12-04T14:{:02}:{:02}.{:03}Z",
            (i / 60_000) % 60,
            (i / 1000) % 60,
            i % 1000
        );
        let line = match i % 5 {
            0 | 1 => format!(
                "{ts} INFO  http GET /api/users/{} 200 {}ms\n",
                i * 7 % 10_007,
                i % 300
            ),
            2 => format!(
                "{ts} DEBUG cache hit key=session:{:012x}\n",
                i * 2_654_435_761
            ),
            3 => format!("{ts} INFO  worker job {i} completed in {}ms\n", i % 3_000),
            _ => format!(
                "{ts} WARN  http GET /api/search 429 rate limited ip=10.0.{}.{}\n",
                i % 256,
                i % 200
            ),
        };
        s.push_str(&line);
    }
    s
}

fn bench(c: &mut Criterion) {
    let text = sample(500_000);
    let config = Config::default();

    let mut group = c.benchmark_group("parse_500k_lines");
    group.throughput(Throughput::Bytes(text.len() as u64));
    group.sample_size(10);
    group.bench_function("sequential", |b| b.iter(|| parse(&text, &config)));
    group.bench_function("parallel", |b| b.iter(|| parse_parallel(&text, &config)));
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);

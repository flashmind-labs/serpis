use divan::{Bencher, black_box};
use serde_json::Value;
use serpis_proto::wire::Event;
use std::collections::HashMap;

fn main() {
    eprintln!("allocator: {}", serpis_bench::allocator());
    divan::main();
}

fn strings(n: usize) -> HashMap<String, Vec<String>> {
    let mut m = HashMap::new();
    for i in 0..n {
        m.entry(format!("buffer-{}", i % 64)).or_insert_with(Vec::new).push(format!("line {i}: {}", "x".repeat(i % 97)));
    }
    m
}

#[divan::bench]
fn small_strings(b: Bencher) {
    b.bench(|| strings(black_box(2_000)));
}

#[divan::bench(threads = [1, 4, 8])]
fn small_strings_threads(b: Bencher) {
    b.bench(|| strings(black_box(2_000)));
}

#[divan::bench]
fn transcript_clone_drop(b: Bencher) {
    let event: Event = serde_json::from_slice(&serpis_bench::payload("wire_splice_30")).unwrap();
    b.bench(|| black_box(&event).clone());
}

#[divan::bench(args = ["serde_json", "simd_json"])]
fn parse_session_lines(b: Bencher, parser: &str) {
    let lines: Vec<Vec<u8>> = (0..200).map(|i| serpis_bench::session_line(200 + (i * 37) % 4000)).collect();
    b.bench(|| {
        lines
            .iter()
            .map(|l| match parser {
                "serde_json" => serde_json::from_slice::<Value>(l).unwrap(),
                _ => simd_json::serde::from_slice::<Value>(&mut l.clone()).unwrap(),
            })
            .collect::<Vec<_>>()
    });
}

#[divan::bench(args = ["serde_json", "simd_json"])]
fn parse_splice(b: Bencher, parser: &str) {
    let p = serpis_bench::payload("wire_splice_30");
    b.with_inputs(|| p.clone()).bench_local_refs(|v| match parser {
        "serde_json" => serde_json::from_slice::<Event>(v).unwrap(),
        _ => simd_json::serde::from_slice::<Event>(v).unwrap(),
    });
}

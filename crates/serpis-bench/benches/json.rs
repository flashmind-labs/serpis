use divan::counter::BytesCount;
use divan::{Bencher, black_box};
use serde_json::Value;
use serpis_proto::wire::{Call, Event};
use std::cell::RefCell;

const VALUES: &[&str] = &["sse_delta", "session_line_2k", "session_line_50k", "models_config", "wire_splice_3", "wire_splice_30"];

fn main() {
    eprintln!("allocator: {}", serpis_bench::allocator());
    for (name, p) in serpis_bench::payloads() {
        eprintln!("{name}: {} bytes", p.len());
    }
    divan::main();
}

thread_local! {
    static BUFFERS: RefCell<(simd_json::Buffers, Vec<u8>)> = RefCell::new((simd_json::Buffers::default(), Vec::new()));
}

mod value {
    use super::*;

    #[divan::bench(args = VALUES)]
    fn serde_json_from_slice(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).bench(|| serde_json::from_slice::<Value>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = VALUES)]
    fn simd_copy(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).bench(|| {
            let mut v = black_box(&p).to_vec();
            simd_json::serde::from_slice::<Value>(&mut v).unwrap()
        });
    }

    #[divan::bench(args = VALUES)]
    fn simd_copy_reused_buffers(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).bench(|| {
            BUFFERS.with_borrow_mut(|(buffers, scratch)| {
                scratch.clear();
                scratch.extend_from_slice(black_box(&p));
                simd_json::serde::from_slice_with_buffers::<Value>(scratch, buffers).unwrap()
            })
        });
    }

    #[divan::bench(args = VALUES)]
    fn simd_in_place(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| simd_json::serde::from_slice::<Value>(v).unwrap());
    }

    #[divan::bench(args = VALUES)]
    fn simd_in_place_reused_buffers(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p))
            .with_inputs(|| p.clone())
            .bench_local_refs(|v| BUFFERS.with_borrow_mut(|(buffers, _)| simd_json::serde::from_slice_with_buffers::<Value>(v, buffers).unwrap()));
    }

    #[divan::bench(args = VALUES)]
    fn simd_native_owned_value(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| simd_json::to_owned_value(v).unwrap());
    }

    #[divan::bench(args = VALUES)]
    fn simd_native_borrowed_value(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| {
            let _ = black_box(simd_json::to_borrowed_value(v).unwrap());
        });
    }

    #[divan::bench(args = VALUES)]
    fn simd_native_then_serde_value(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| {
            let o = simd_json::to_owned_value(v).unwrap();
            serde_json::to_value(o).unwrap()
        });
    }
}

mod typed {
    use super::*;

    #[divan::bench]
    fn call_serde_json(b: Bencher) {
        let p = serpis_bench::payload("wire_call");
        b.counter(BytesCount::of_slice(&p)).bench(|| serde_json::from_slice::<Call>(black_box(&p)).unwrap());
    }

    #[divan::bench]
    fn call_simd_in_place(b: Bencher) {
        let p = serpis_bench::payload("wire_call");
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| simd_json::serde::from_slice::<Call>(v).unwrap());
    }

    #[divan::bench]
    fn call_simd_in_place_reused_buffers(b: Bencher) {
        let p = serpis_bench::payload("wire_call");
        b.counter(BytesCount::of_slice(&p))
            .with_inputs(|| p.clone())
            .bench_local_refs(|v| BUFFERS.with_borrow_mut(|(buffers, _)| simd_json::serde::from_slice_with_buffers::<Call>(v, buffers).unwrap()));
    }

    #[divan::bench(args = ["wire_splice_3", "wire_splice_30"])]
    fn event_serde_json(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).bench(|| serde_json::from_slice::<Event>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = ["wire_splice_3", "wire_splice_30"])]
    fn event_simd_in_place(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p)).with_inputs(|| p.clone()).bench_local_refs(|v| simd_json::serde::from_slice::<Event>(v).unwrap());
    }

    #[divan::bench(args = ["wire_splice_3", "wire_splice_30"])]
    fn event_simd_in_place_reused_buffers(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.counter(BytesCount::of_slice(&p))
            .with_inputs(|| p.clone())
            .bench_local_refs(|v| BUFFERS.with_borrow_mut(|(buffers, _)| simd_json::serde::from_slice_with_buffers::<Event>(v, buffers).unwrap()));
    }
}

mod cutoff {
    use super::*;

    const SIZES: &[usize] = &[40, 80, 120, 160, 240, 320, 480, 640, 1000];

    #[divan::bench(args = SIZES)]
    fn serde_json_value(b: Bencher, n: usize) {
        let p = serpis_bench::sized(n);
        b.bench(|| serde_json::from_slice::<Value>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = SIZES)]
    fn serpis_json_value(b: Bencher, n: usize) {
        let p = serpis_bench::sized(n);
        b.bench(|| serpis_json::from_slice::<Value>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = SIZES)]
    fn serpis_json_value_in_place(b: Bencher, n: usize) {
        let p = serpis_bench::sized(n);
        b.with_inputs(|| p.clone()).bench_local_refs(|v| serpis_json::from_mut_slice::<Value>(v).unwrap());
    }

    #[divan::bench]
    fn call_serde_json(b: Bencher) {
        let p = serpis_bench::payload("wire_call");
        b.bench(|| serde_json::from_slice::<Call>(black_box(&p)).unwrap());
    }

    #[divan::bench]
    fn call_serpis_json_in_place(b: Bencher) {
        let p = serpis_bench::payload("wire_call");
        b.with_inputs(|| p.clone()).bench_local_refs(|v| serpis_json::from_mut_slice::<Call>(v).unwrap());
    }
}

mod before_after {
    use super::*;

    const ALL: &[&str] = &["sse_delta", "wire_call", "session_line_2k", "session_line_50k", "models_config", "wire_splice_3", "wire_splice_30"];

    #[divan::bench(args = ALL)]
    fn before_serde_json(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.bench(|| serde_json::from_slice::<Value>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = ALL)]
    fn after_serpis_json(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.bench(|| serpis_json::from_slice::<Value>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = ["wire_splice_3", "wire_splice_30"])]
    fn before_event_serde_json(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.bench(|| serde_json::from_slice::<Event>(black_box(&p)).unwrap());
    }

    #[divan::bench(args = ["wire_splice_3", "wire_splice_30"])]
    fn after_event_serpis_json_in_place(b: Bencher, name: &str) {
        let p = serpis_bench::payload(name);
        b.with_inputs(|| p.clone()).bench_local_refs(|v| serpis_json::from_mut_slice::<Event>(v).unwrap());
    }
}

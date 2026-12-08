use serde_json::{Value, json};
use serpis_ai::{AssistantContent, Usage};
use serpis_proto::wire::{Call, Event, Request};
use serpis_proto::{Entry, Splice};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "snmalloc")]
#[global_allocator]
static ALLOC: snmalloc_rs::SnMalloc = snmalloc_rs::SnMalloc;

#[cfg(feature = "check-malloc")]
pub fn malloc_is_jemalloc() -> bool {
    unsafe extern "C" {
        fn malloc(size: usize) -> *mut std::ffi::c_void;
        fn free(p: *mut std::ffi::c_void);
    }
    let allocated = || {
        tikv_jemalloc_ctl::epoch::advance().unwrap();
        tikv_jemalloc_ctl::stats::allocated::read().unwrap()
    };
    let before = allocated();
    let ptrs: Vec<_> = (0..16).map(|_| unsafe { malloc(1 << 20) }).collect();
    let grew = allocated() - before >= 16 << 20;
    for p in ptrs {
        unsafe { free(p) };
    }
    grew
}

pub fn allocator() -> &'static str {
    #[cfg(feature = "check-malloc")]
    assert!(malloc_is_jemalloc(), "malloc is not jemalloc");
    #[cfg(feature = "jemalloc-override")]
    return "jemalloc (malloc override + global allocator)";
    #[allow(unreachable_code)]
    if cfg!(feature = "mimalloc") {
        "mimalloc"
    } else if cfg!(feature = "jemalloc") {
        "jemalloc"
    } else if cfg!(feature = "snmalloc") {
        "snmalloc"
    } else {
        "system"
    }
}

fn text(n: usize, seed: usize) -> String {
    let words = ["the", "agent", "reads", "src/main.rs", "and", "runs", "cargo", "test", "—", "ok", "\"quoted\"", "line\nbreak", "tab\there", "ünïcödé"];
    let mut s = String::with_capacity(n + 16);
    let mut i = seed;
    while s.len() < n {
        s.push_str(words[i % words.len()]);
        s.push(' ');
        i = i.wrapping_mul(31).wrapping_add(7);
    }
    s
}

pub fn wire_call() -> Vec<u8> {
    serde_json::to_vec(&Call { id: 7, request: Request::New { cwd: "~/src/app".into(), chat: Some("0193b0d2-7c4e-7a51-9f6e-2d1c0a9b8e77".into()), model: None, thinking: None } }).unwrap()
}

pub fn wire_splice(entries: usize) -> Vec<u8> {
    let entries = (0..entries)
        .map(|i| match i % 3 {
            0 => Entry::User { text: text(200, i), queued: false, images: vec![] },
            1 => Entry::Assistant {
                blocks: vec![AssistantContent::Text { text: text(1500, i), text_signature: None }],
                model: "claude-opus-5-5".into(),
                streaming: false,
                continuation: false,
                usage: Some(Usage::default()),
                error: None,
                cache: None,
                elapsed_ms: Some(12_400),
            },
            _ => Entry::Tool { id: format!("toolu_{i}"), name: "bash".into(), args: json!({"command": "cargo test -p serpis", "timeout": 120}), partial: Some(text(3000, i)), result: None, running_ms: Some(1200), elapsed_ms: None, ask: None, task: None, steps: vec![] },
        })
        .collect();
    serde_json::to_vec(&Event::Splice { chat: "0193b0d2-7c4e-7a51-9f6e-2d1c0a9b8e77".into(), splice: Splice { from: 40, entries } }).unwrap()
}

pub fn sse_delta() -> Vec<u8> {
    serde_json::to_vec(&json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": text(60, 3)}})).unwrap()
}

pub fn session_line(n: usize) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "type": "message", "id": "e1", "parentId": "e0", "timestamp": "2026-01-01T00:00:00.000Z",
        "message": {"role": "toolResult", "toolCallId": "toolu_1", "toolName": "bash", "isError": false, "timestamp": 1767225600000u64,
            "content": [{"type": "text", "text": text(n, 5)}]},
    }))
    .unwrap()
}

pub fn models_config() -> Vec<u8> {
    let models: Vec<Value> = (0..120)
        .map(|i| json!({"id": format!("vendor/model-{i}"), "name": format!("Model {i}"), "reasoning": i % 2 == 0, "input": ["text", "image"],
            "cost": {"input": 0.15 * i as f64, "output": 0.6 * i as f64, "cacheRead": 0.015, "cacheWrite": 0.1875}, "contextWindow": 200_000, "maxTokens": 32_000}))
        .collect();
    serde_json::to_vec_pretty(&json!({"providers": {"openrouter": {"baseUrl": "https://openrouter.ai/api/v1", "api": "openai-completions", "models": models}}})).unwrap()
}

pub fn payloads() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("wire_call", wire_call()),
        ("sse_delta", sse_delta()),
        ("wire_splice_3", wire_splice(3)),
        ("wire_splice_30", wire_splice(30)),
        ("session_line_2k", session_line(2_000)),
        ("session_line_50k", session_line(50_000)),
        ("models_config", models_config()),
    ]
}

pub fn payload(name: &str) -> Vec<u8> {
    payloads().into_iter().find(|(n, _)| *n == name).map(|(_, p)| p).unwrap_or_default()
}

pub fn sized(n: usize) -> Vec<u8> {
    let base = serde_json::to_vec(&json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": ""}})).unwrap();
    serde_json::to_vec(&json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": text(n.saturating_sub(base.len()), 9)}})).unwrap()
}

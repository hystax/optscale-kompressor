//! A statistics database being written, for the tests that read it back.

// Each test file is its own binary, and none of them uses all of this.
#![allow(dead_code)]
use std::path::PathBuf;

use kompressor_engine::types::{Kind, Mode};
use kompressor_stats::*;
use tempfile::TempDir;

/// 2023-11-14T22:13:20Z, so day arithmetic in the tests is checkable by eye.
pub(crate) const T0: i64 = 1_700_000_000_000;

pub(crate) const DAY0: &str = "2023-11-14";

pub(crate) const DAY: i64 = 86_400_000;

pub(crate) struct Harness {
    pub(crate) dir: TempDir,
    pub(crate) sink: StatsSink,
    pub(crate) handle: Option<StatsHandle>,
}

impl Harness {
    pub(crate) fn new() -> Harness {
        Harness::with_config(|_| {})
    }

    pub(crate) fn with_config(tweak: impl FnOnce(&mut StatsConfig)) -> Harness {
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut config = StatsConfig::at(dir.path().join("nested").join("stats.db"));
        tweak(&mut config);
        let (sink, handle) = spawn(&config).expect("the writer starts");
        Harness {
            dir,
            sink,
            handle: Some(handle),
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join("nested").join("stats.db")
    }

    pub(crate) fn write(&self, events: Vec<Event>) {
        for event in events {
            self.sink.send(event);
        }
        self.sink.flush().expect("the batch commits");
    }

    pub(crate) fn reader(&self) -> StatsReader {
        StatsReader::open(self.path()).expect("the database opens read-only")
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown().expect("the writer stops cleanly");
        }
    }
}

pub(crate) fn optimization(
    time_ms: i64,
    tenant: &str,
    request_id: &str,
    tokens_in: u32,
    tokens_out: u32,
) -> Event {
    let mut event = OptimizationEvent::new(
        time_ms,
        tenant,
        request_id,
        Surface::Proxy,
        Mode::Recoverable,
    );
    event.tokens_in = tokens_in;
    event.tokens_out = tokens_out;
    event.chars_in = u64::from(tokens_in) * 4;
    event.chars_out = u64::from(tokens_out) * 4;
    event.messages_total = 3;
    event.messages_compressed = 1;
    event.messages_skipped = 2;
    event.record_type(Kind::Json, 1);
    Event::Optimization(event)
}

pub(crate) fn retrieval(
    time_ms: i64,
    tenant: &str,
    request_id: Option<&str>,
    reference: &str,
    found: bool,
    returned_tokens: u32,
) -> Event {
    Event::Retrieval(RetrievalEvent {
        context: None,
        time_ms,
        tenant: tenant.to_string(),
        request_id: request_id.map(str::to_string),
        surface: Surface::Proxy,
        reference: reference.to_string(),
        found,
        expired: false,
        ranged: false,
        fragment_bytes: u64::from(returned_tokens) * 4,
        fragment_chars: u64::from(returned_tokens) * 4,
        fragment_tokens: returned_tokens,
        returned_chars: u64::from(returned_tokens) * 4,
        returned_tokens,
        withheld: false,
        range_status: None,
    })
}

/// An ask the budget refused: no store read, so no sizes.
pub(crate) fn withheld(
    time_ms: i64,
    tenant: &str,
    request_id: Option<&str>,
    reference: &str,
) -> Event {
    match retrieval(time_ms, tenant, request_id, reference, false, 0) {
        Event::Retrieval(mut event) => {
            event.withheld = true;
            Event::Retrieval(event)
        }
        other => other,
    }
}

pub(crate) fn proxy_in(time_ms: i64, tenant: &str, request_id: &str, conversation: &str) -> Event {
    match proxy(time_ms, tenant, request_id) {
        Event::ProxyRequest(mut event) => {
            event.conversation = Some(conversation.to_string());
            Event::ProxyRequest(event)
        }
        other => other,
    }
}

pub(crate) fn proxy(time_ms: i64, tenant: &str, request_id: &str) -> Event {
    Event::ProxyRequest(ProxyRequestEvent {
        prefix: None,
        context: None,
        timing: None,
        time_ms,
        tenant: tenant.to_string(),
        request_id: request_id.to_string(),
        api_family: "anthropic".to_string(),
        model: Some("claude-x".to_string()),
        upstream: "https://upstream.invalid".to_string(),
        status: Some(200),
        stream: true,
        strip_usage: false,
        prompt_tokens: Some(4_200),
        completion_tokens: Some(180),
        cache_read_tokens: Some(3_000),
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        shadow_prompt_tokens: Some(9_000),
        conversation: None,
        retrieve_rounds: 2,
        retrieve_tokens_injected: 1_500,
        upstream_ms: Some(812.5),
        total_ms: Some(840.0),
        error: None,
        keep_warm: false,
    })
}

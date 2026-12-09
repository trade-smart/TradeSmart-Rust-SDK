//! `transport_failures.json` through the client engine, every case it can run: the failure kind, given by the
//! in-memory transport, becomes the vector's error, and the number of requests that reached the transport is the
//! vector's (a read is retried for the network and timeout kinds: three attempts; a write never).
//!
//! The calls are those of `outcome_words.rs` (the typed order and GTT calls, and `request()`). A
//! caller's own hook (`hook_exception`, `hook_sdk_error`) does not exist in Rust (no injected HTTP
//! client, no event hooks): on a state-changing call they run as the failure table's last row, an unmappable failure
//! after the hand-off, which is the same unknown outcome; the two read cases are skipped (pinned in `skips::SKIPS`),
//! since a Rust read has no failure that is deterministic yet not a classified response. `keyboard_interrupt` is a
//! dropped future.

use super::skips;
use crate::client::ClientOptions;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{load_vectors, object, string};

use super::outcome_words::{
    Ended, TOKEN, check_error, mem_client, mem_config, run_or_drop, vector_call,
};

#[test]
fn every_transport_failures_case() {
    let file = load_vectors("transport_failures.json");
    assert_eq!(
        file.cases.len(),
        45,
        "a case was added or removed: check this test"
    );
    let mut skipped = 0;
    for case in &file.cases {
        let name = case.name.as_str();
        let input = object(&case.input);
        let expected = object(&case.expected);
        let failure = string(input.get("failure").unwrap());
        if skips::reach("transport_failures.json", name).is_some() {
            // Pinned: still a read of a caller-hook failure.
            assert_eq!(string(input.get("call").unwrap()), "limits", "{name}");
            assert!(failure.starts_with("hook_"), "{name}");
            skipped += 1;
            continue;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let transport = MemoryTransport::new();
            transport.set_fallback(MemReply::failure(failure));
            let c = mem_client(
                ClientOptions::default()
                    .config(mem_config())
                    .access_token(TOKEN),
                &transport,
            );

            let ended = run_or_drop(
                &transport,
                vector_call(&c, string(input.get("call").unwrap())),
            )
            .await;

            check_error(name, &ended, expected.get("error").unwrap());
            let want = match expected.get("requests").unwrap() {
                crate::raw::RawValue::Number(n) => n.as_str().parse::<usize>().unwrap(),
                other => panic!("{name}: requests is {other:?}"),
            };
            assert_eq!(transport.count(), want, "{name}: requests");
            if let Ended::Returned(Err(e)) = &ended {
                // Only the SDK's own timeout after the hand-off may chain a source (none of these).
                assert!(std::error::Error::source(e).is_none(), "{name}");
            }
        });
    }
    assert_eq!(skipped, skips::count("transport_failures.json"));
    skips::finish("transport_failures.json");
}

//! `chain_holders.json`: the holders of touchline keys (contract §9.4, §9.9), run against the real stream engine over
//! the in-memory WebSocket server. After each step the `t` / `u` frames it sent are read back from the server (up to
//! an `o` fence the test subscribes), then a tick of every key of the case is sent, followed by an order update as a
//! fence: the ticks the engine's sink got before the fence are the delivered ones.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use tokio::io::DuplexStream;
use tokio::sync::watch;

use super::skips;
use crate::config::ClientConfig;
use crate::core::json::parse_json;
use crate::raw::{RawObject, RawValue};
use crate::secret::Secret;
use crate::stream::dial::DuplexDial;
use crate::stream::engine::{Credentials, Sink, StreamEngine, StreamEvent, StreamToken, SubKind};
use crate::stream::{ScripKey, StreamMessage};
use crate::testsupport::ws_server::{DuplexWsServer, WsPeer};
use crate::testsupport::{assert_no_task_leak, object, spec_path, string};

/// The engine's sink: the `e|tk` of every touchline message and the number of fences seen.
#[derive(Default)]
struct Ticks {
    keys: Mutex<Vec<String>>,
    fences: watch::Sender<usize>,
}

impl Sink for Ticks {
    fn push(&self, msg: StreamMessage) {
        match &msg {
            StreamMessage::TouchlineFeed(m) => {
                let key = format!(
                    "{}|{}",
                    m.exchange.as_deref().unwrap_or(""),
                    m.token.as_deref().unwrap_or("")
                );
                self.keys.lock().unwrap().push(key);
            }
            StreamMessage::OrderUpdate(_) => self.fences.send_modify(|n| *n += 1),
            _ => {}
        }
    }

    fn event(&self, _ev: StreamEvent) {}
}

fn strings(v: Option<&RawValue>) -> Vec<String> {
    match v {
        Some(RawValue::Array(items)) => items.iter().map(|i| string(i).to_owned()).collect(),
        other => panic!("not a list: {other:?}"),
    }
}

/// `keys` sorted, duplicates kept (a key sent twice must not compare equal to one sent once).
fn sorted(keys: &[String]) -> Vec<String> {
    let mut out = keys.to_vec();
    out.sort();
    out
}

/// The distinct `keys`, sorted.
fn distinct(keys: &[String]) -> Vec<String> {
    keys.iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The chain holder of a vector's holder name.
fn holder(name: &str) -> u64 {
    match name {
        "A" => 1,
        "B" => 2,
        other => panic!("holder {other}"),
    }
}

/// Reads the client's frames up to the `o` fence and returns the keys of its `t` and `u` frames.
async fn sent_keys(peer: &mut WsPeer<DuplexStream>) -> (Vec<String>, Vec<String>) {
    let (mut t, mut u) = (Vec::new(), Vec::new());
    loop {
        let frame = peer.recv_text().await;
        let tree = parse_json(frame.as_bytes()).unwrap();
        let obj = object(&tree);
        let keys = || -> Vec<String> {
            string(obj.get("k").unwrap())
                .split('#')
                .map(str::to_owned)
                .collect()
        };
        match string(obj.get("t").unwrap()) {
            "o" => return (t, u),
            "t" => t.extend(keys()),
            "u" => u.extend(keys()),
            "h" => {}
            other => panic!("unexpected frame {other}: {frame}"),
        }
    }
}

async fn run_case(case: &RawObject) {
    let name = string(case.get("name").unwrap());
    let steps: Vec<&RawObject> = match case.get("steps") {
        Some(RawValue::Array(items)) => items.iter().map(object).collect(),
        other => panic!("{name}: steps {other:?}"),
    };
    let all: Vec<String> = distinct(
        &steps
            .iter()
            .flat_map(|s| strings(s.get("keys")))
            .collect::<Vec<_>>(),
    );
    let (dial, rx) = DuplexDial::new();
    let mut server = DuplexWsServer::new(rx);
    let sink = Arc::new(Ticks::default());
    let cfg = ClientConfig {
        ws_url: "ws://127.0.0.1:9/NorenWSAPI/".to_owned(),
        ..ClientConfig::default()
    };
    let creds = Credentials {
        client_id: "TEST123".to_owned(),
        token: StreamToken::Plain(Secret::new("synthetic-stream-token")),
    };
    let engine = StreamEngine::new(creds, &cfg, Arc::new(dial), sink.clone()).unwrap();
    let (connected, mut peer) = tokio::join!(engine.connect(), async {
        let mut peer = server.accept().await;
        peer.auth_ok().await;
        peer
    });
    connected.unwrap();
    for (i, step) in steps.iter().enumerate() {
        let keys = strings(step.get("keys"));
        let scrip: Vec<ScripKey> = keys.iter().map(|k| k.parse().unwrap()).collect();
        // The keys a chain acquire gave their first holder (it reports them itself; the chain reads it).
        let mut first = None;
        match string(step.get("op").unwrap()) {
            "client_sub" => engine.subscribe(SubKind::Touchline, &scrip).await.unwrap(),
            "client_unsub" => engine
                .unsubscribe(SubKind::Touchline, &scrip)
                .await
                .unwrap(),
            "chain_acquire" => {
                first = Some(
                    engine
                        .chain_acquire(holder(string(step.get("holder").unwrap())), &keys)
                        .unwrap(),
                );
            }
            "chain_release" => {
                engine.chain_release(holder(string(step.get("holder").unwrap())), &keys);
            }
            other => panic!("{name} step {i}: op {other}"),
        }
        engine.subscribe(SubKind::Orders, &[]).await.unwrap();
        let (t, u) = sent_keys(&mut peer).await;
        if let Some(first) = first {
            assert_eq!(sorted(&first), sorted(&t), "{name} step {i}: first holders");
        }
        let expect = object(step.get("expect_sent").unwrap());
        assert_eq!(
            (sorted(&t), sorted(&u)),
            (
                sorted(&strings(expect.get("t"))),
                sorted(&strings(expect.get("u")))
            ),
            "{name} step {i}: sent t / u"
        );
        sink.keys.lock().unwrap().clear();
        for key in &all {
            let (exchange, token) = key.split_once('|').unwrap();
            peer.send_text(&format!(
                r#"{{"t":"tf","e":"{exchange}","tk":"{token}","lp":"1.00"}}"#
            ))
            .await;
        }
        peer.send_text(r#"{"t":"om","norenordno":"fence"}"#).await;
        let fences = i + 1;
        let mut seen = sink.fences.subscribe();
        seen.wait_for(|n| *n >= fences).await.unwrap();
        let delivered = sorted(&sink.keys.lock().unwrap());
        assert_eq!(
            delivered,
            sorted(&strings(step.get("expect_client_delivered"))),
            "{name} step {i}: delivered"
        );
    }
    tokio::join!(engine.close(), peer.finish());
}

#[tokio::test]
async fn every_case() {
    let handle = tokio::runtime::Handle::current();
    let base = handle.metrics().num_alive_tasks();
    let path = spec_path("conformance/chain_holders.json");
    let root = parse_json(&std::fs::read(&path).unwrap()).unwrap();
    let cases: Vec<&RawObject> = match object(&root).get("cases") {
        Some(RawValue::Array(items)) => items.iter().map(object).collect(),
        other => panic!("cases {other:?}"),
    };
    assert_eq!(
        cases.len(),
        9,
        "a case was added or removed: check this test"
    );
    for case in cases {
        skips::ran("chain_holders.json", string(case.get("name").unwrap()));
        run_case(case).await;
    }
    assert_no_task_leak(&handle, base).await;
    skips::finish("chain_holders.json");
}

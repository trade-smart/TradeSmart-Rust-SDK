//! The protocol loop (`live-driver.md`, protocol 2): JSON lines in, JSON lines out, exactly one SDK call per request.
//!
//! Stdout is the protocol: [`serve`]'s one writer (`write_line`) writes the handshake and one reply per request, and
//! nothing else. Logs go through `tracing` (the driver's masked stderr).

use std::io::{BufRead, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tradesmart::{
    DownloadInstrumentsOptions, Error, HistoricalDataOptions, HoldingsOptions, InstrumentsOptions,
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OrderMarginParams, PlaceGttParams,
    PlaceOcoParams, PlaceOrderParams, PlaceSlicedOrderParams, RequestOptions, SlicedOrderResult,
    TradeSmart,
};

use crate::errors::{ErrorContext, Fault, Masker, contract_type, error_object, fallback_reply};
use crate::values::{Args, Encode, Json, parse_json, scrub, wire_body, write_json};

/// Exit status: stdin ended.
pub const EXIT_OK: i32 = 0;
/// Exit status: a protocol violation (no reply was written for it), the protocol stream closed, or a client without
/// the driver's tap.
pub const EXIT_VIOLATION: i32 = 1;
/// Exit status: the driver refused to start (nothing was written to stdout).
pub const EXIT_REFUSED: i32 = 2;

/// The SDK's name in the handshake.
pub const SDK_NAME: &str = "rust";
/// The protocol version (2 added the OCO calls).
pub const PROTOCOL: i64 = 2;
/// The longest request line read, in bytes; a longer one is a violation.
pub const MAX_LINE: usize = 1_000_000;

/// The state-changing endpoints a raw `request` can name: such a request is a write whatever its `state_changing`
/// argument says (the SDK decides the same way), so an unclear outcome is never reported as a read's.
const WRITE_ENDPOINTS: [&str; 16] = [
    "PlaceOrder",
    "PlaceMultiOrder",
    "ModifyOrder",
    "CancelOrder",
    "ExitSNOOrder",
    "GenAcsTok",
    "PlaceGTTOrder",
    "ModifyGTTOrder",
    "CancelGTTOrder",
    "PlaceOCOOrder",
    "ModifyOCOOrder",
    "CancelOCOOrder",
    "PlaceIceBergOrder",
    "ModifyIceBergOrder",
    "CancelIceBergOrder",
    "PlaceSlicedOrder",
];

/// The handshake (`live-driver.md`, "Handshake").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// The SDK's name: `rust`.
    pub sdk: String,
    /// The SDK's version.
    pub version: String,
    /// The environment the client was built for (`uat`, `production`).
    pub environment: String,
    /// The account the client holds (the one place the driver writes it).
    pub client_id: String,
    /// The harness's nonce, echoed.
    pub run: String,
    /// The protocol version: 2.
    pub protocol: i64,
}

impl Hello {
    /// This SDK's handshake: `rust`, the SDK's version, protocol 2, for a client built for `environment` that holds
    /// `client_id`, with the harness's nonce `run`.
    pub fn new(environment: &str, client_id: &str, run: &str) -> Self {
        Self {
            sdk: SDK_NAME.to_owned(),
            version: tradesmart::VERSION.to_owned(),
            environment: environment.to_owned(),
            client_id: client_id.to_owned(),
            run: run.to_owned(),
            protocol: PROTOCOL,
        }
    }

    fn json(&self) -> Json {
        Json::object().with(
            "hello",
            Json::object()
                .with("sdk", self.sdk.as_str())
                .with("version", self.version.as_str())
                .with("environment", self.environment.as_str())
                .with("client_id", self.client_id.as_str())
                .with("run", self.run.as_str())
                .with("protocol", self.protocol),
        )
    }
}

// ---- the wire tap ----

/// One response the tap saw.
#[derive(Debug, Clone)]
struct Seen {
    endpoint: String,
    status: u16,
    body: Vec<u8>,
}

/// What the client's wire tap saw: the responses of the current request, and how many requests (and state-changing
/// ones) were handed over.
#[derive(Debug, Default)]
struct Recorder {
    entries: Mutex<Vec<Seen>>,
    sends: AtomicU64,
    writes: AtomicU64,
}

impl Recorder {
    #[cfg_attr(not(tradesmart_livedriver), allow(dead_code))]
    fn on_send(&self, state_changing: bool) {
        self.sends.fetch_add(1, Ordering::SeqCst);
        if state_changing {
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[cfg_attr(not(tradesmart_livedriver), allow(dead_code))]
    fn on_response(&self, seen: Seen) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
    }

    fn reset(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn seen(&self) -> Vec<Seen> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn writes(&self) -> u64 {
        self.writes.load(Ordering::SeqCst)
    }
}

/// The recorder of each tapped client, by the client's identity (the address of its shared configuration, the same
/// for every clone). Weak: a dropped client's tap (which holds the recorder) frees it.
static RECORDERS: Mutex<Vec<(usize, Weak<Recorder>)>> = Mutex::new(Vec::new());

fn identity(client: &TradeSmart) -> usize {
    std::ptr::from_ref(client.config()).addr()
}

#[cfg_attr(not(tradesmart_livedriver), allow(dead_code))]
fn register(client: &TradeSmart, recorder: &Arc<Recorder>) {
    let key = identity(client);
    let mut list = RECORDERS.lock().unwrap_or_else(PoisonError::into_inner);
    list.retain(|(k, weak)| *k != key && weak.strong_count() > 0);
    list.push((key, Arc::downgrade(recorder)));
}

fn recorder_of(client: &TradeSmart) -> Option<Arc<Recorder>> {
    let key = identity(client);
    RECORDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, weak)| weak.upgrade())
}

/// The wire tap whose records [`serve`] reads for `client`: pass it to `tradesmart::livedriver_tap::tap_responses`
/// before `serve`. Calling it again for the same client replaces the recorder `serve` reads (the earlier tap's records
/// are then never seen, so every write is an unknown outcome).
#[cfg(tradesmart_livedriver)]
pub fn tap(client: &TradeSmart) -> tradesmart::livedriver_tap::WireTap {
    let recorder = Arc::new(Recorder::default());
    register(client, &recorder);
    let on_send = Arc::clone(&recorder);
    tradesmart::livedriver_tap::WireTap {
        on_send: Box::new(move |_, state_changing| on_send.on_send(state_changing)),
        on_response: Box::new(move |entry| {
            recorder.on_response(Seen {
                endpoint: entry.endpoint,
                status: entry.status,
                body: entry.body.to_vec(),
            });
        }),
    }
}

/// Whether this build has the response tap (`--cfg tradesmart_livedriver`); without it [`serve`] refuses every
/// client and the driver refuses to start.
pub const TAPPED: bool = cfg!(tradesmart_livedriver);

// ---- the loop ----

/// Serves the protocol for `client`: writes the handshake, then answers one request at a time, each before the next is
/// read, with exactly one SDK call (no deadline of the driver's own: the SDK's timeouts apply). Returns [`EXIT_OK`]
/// when `input` ends, [`EXIT_VIOLATION`] on a protocol violation (a line that is not one JSON object, a request without
/// an integer id or a method, args that are not an object, an unknown method, a last line without its newline, input
/// that is not UTF-8, a line over [`MAX_LINE`] bytes: that line gets no reply and no call) or when `output` fails, and
/// [`EXIT_VIOLATION`] at once, writing nothing, for a client without the driver's tap.
///
/// Every error `message` and `emsg` written to `output` is masked: the nonce, the client id, the client's token, and
/// `secrets` (the values of the secret environment variables the program read, such as a text access token, the app
/// key and the secret key, which the client does not hold as an `AccessToken`).
pub fn serve(
    input: impl BufRead,
    mut output: impl Write,
    client: &TradeSmart,
    hello: Hello,
    secrets: &[String],
) -> i32 {
    let Some(recorder) = recorder_of(client) else {
        tracing::error!(target: "livedriver", "driver: the client has no driver tap (protocol::tap with tap_responses)");
        return EXIT_VIOLATION;
    };
    let masker = Masker::new(secrets);
    masker.add(&hello.run);
    masker.add(&hello.client_id);
    if let Some(token) = client.access_token() {
        masker.add(token.value().expose());
    }
    let Ok(hello_line) = write_json(&hello.json()) else {
        tracing::error!(target: "livedriver", "driver: the handshake could not be written");
        return EXIT_VIOLATION;
    };
    if !write_line(&mut output, &hello_line) {
        tracing::error!(target: "livedriver", "driver: the protocol stream is closed");
        return EXIT_VIOLATION;
    }
    let mut input = input;
    loop {
        let line = match read_line(&mut input) {
            Ok(Some(line)) => line,
            Ok(None) => return EXIT_OK,
            Err(why) => {
                tracing::error!(target: "livedriver", "driver: protocol violation: {why}");
                return EXIT_VIOLATION;
            }
        };
        let request = match parse_request(&line, &masker) {
            Ok(request) => request,
            Err(why) => {
                tracing::error!(target: "livedriver", "driver: protocol violation: {}", masker.mask(&why));
                return EXIT_VIOLATION;
            }
        };
        if !write_line(
            &mut output,
            &reply_line(&request, client, &recorder, &masker),
        ) {
            tracing::error!(target: "livedriver", "driver: the protocol stream is closed");
            return EXIT_VIOLATION;
        }
    }
}

/// [`serve`] on the process's stdin and stdout: the only place the driver takes stdout.
pub fn serve_stdio(client: &TradeSmart, hello: Hello, secrets: &[String]) -> i32 {
    serve(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        client,
        hello,
        secrets,
    )
}

/// The driver's one writer of the protocol stream: the line and its newline in one write, flushed.
fn write_line(output: &mut impl Write, line: &str) -> bool {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    output
        .write_all(&bytes)
        .and_then(|()| output.flush())
        .is_ok()
}

/// One line without its newline; `None` at the end of the input; a violation otherwise.
fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    let limit = u64::try_from(MAX_LINE + 2).unwrap_or(u64::MAX);
    let read = input
        .by_ref()
        .take(limit)
        .read_until(b'\n', &mut line)
        .map_err(|_| "stdin could not be read".to_owned())?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > MAX_LINE + 1 {
        return Err(format!("a line longer than {MAX_LINE} bytes"));
    }
    if line.pop() != Some(b'\n') {
        return Err("the last line has no newline".to_owned());
    }
    if std::str::from_utf8(&line).is_err() {
        return Err("input that is not UTF-8 text".to_owned());
    }
    Ok(Some(line))
}

/// How a method's reply is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A state-changing call that returns an id; the reply carries its wire body.
    Write(&'static str),
    /// `place_sliced_order`; the result carries one wire body per placed slice.
    Sliced,
    /// A read; the result as returned.
    Read,
}

/// What a method returned.
enum Output {
    Id(String),
    Sliced(SlicedOrderResult),
    Value(Json),
}

type Run = fn(&TradeSmart, &mut Args) -> Result<Output, Fault>;

/// One protocol method: how its reply is built, and its one SDK call.
struct Call {
    name: &'static str,
    kind: Kind,
    run: Run,
}

/// One parsed request.
struct Request {
    id: i64,
    call: &'static Call,
    args: Option<Json>,
    /// A state-changing call: its unknown outcome is `OrderStatusUnknownError`, never `NetworkError`.
    write: bool,
}

fn parse_request(line: &[u8], masker: &Masker) -> Result<Request, String> {
    let value = parse_json(line).map_err(|_| "a line that is not one JSON value".to_owned())?;
    if !matches!(value, Json::Object(_)) {
        return Err("a line that is not a JSON object".to_owned());
    }
    let id = value
        .get("id")
        .and_then(Json::as_i64)
        .ok_or_else(|| "a request without an integer id".to_owned())?;
    let method = match value.get("method") {
        Some(Json::String(method)) if !method.is_empty() => method.clone(),
        _ => return Err("a request without a method".to_owned()),
    };
    let args = match value.get("args") {
        None | Some(Json::Null) => None,
        Some(args @ Json::Object(_)) => Some(args.clone()),
        Some(_) => return Err("args is not an object".to_owned()),
    };
    let Some(call) = CALLS.iter().find(|c| c.name == method) else {
        // Masked first, then cut: a cut never leaves part of a secret behind.
        let shown: String = masker.mask(&method).chars().take(40).collect();
        return Err(format!("unknown method \"{shown}\""));
    };
    let write = match call.kind {
        Kind::Read => call.name == "request" && raw_request_is_write(args.as_ref()),
        Kind::Write(_) | Kind::Sliced => true,
    };
    Ok(Request {
        id,
        call,
        args,
        write,
    })
}

/// Whether a raw `request` is state-changing: its `state_changing` argument is `true`, or it names a state-changing
/// endpoint (letter case ignored).
fn raw_request_is_write(args: Option<&Json>) -> bool {
    let Some(args) = args else {
        return false;
    };
    if args.get("state_changing") == Some(&Json::Bool(true)) {
        return true;
    }
    args.get("endpoint")
        .and_then(Json::as_str)
        .is_some_and(|e| {
            WRITE_ENDPOINTS
                .iter()
                .any(|w| w.eq_ignore_ascii_case(e.trim()))
        })
}

/// The reply line to one request; a reply that cannot be built is the fixed fallback (never a success).
fn reply_line(
    request: &Request,
    client: &TradeSmart,
    recorder: &Recorder,
    masker: &Masker,
) -> String {
    let built = catch_unwind(AssertUnwindSafe(|| {
        write_json(&answer(request, client, recorder, masker))
    }));
    match built {
        Ok(Ok(line)) => line,
        Ok(Err(_)) => {
            tracing::error!(target: "livedriver", method = request.call.name, "driver: the reply could not be written");
            fallback_reply(request.id, request.write)
        }
        Err(_) => {
            tracing::error!(target: "livedriver", method = request.call.name, "driver: the reply could not be built");
            fallback_reply(request.id, request.write)
        }
    }
}

/// Makes the request's one SDK call and builds its reply.
fn answer(request: &Request, client: &TradeSmart, recorder: &Recorder, masker: &Masker) -> Json {
    recorder.reset();
    let writes_before = recorder.writes();
    let mut args = Args::new(request.args.clone());
    let outcome = catch_unwind(AssertUnwindSafe(|| (request.call.run)(client, &mut args)))
        .unwrap_or_else(|payload| Err(Fault::Panicked(panic_text(payload.as_ref()))));
    let mut reply = Json::object().with("id", request.id);
    let fault = match outcome
        .and_then(|output| success(request, output, recorder, writes_before, masker))
    {
        Ok(fields) => {
            for (key, value) in fields {
                reply.set(key, value);
            }
            return reply;
        }
        Err(fault) => fault,
    };
    log_unexpected(request.call.name, &fault, masker);
    let partial =
        |result: &SlicedOrderResult| sliced_object(result, &recorder.seen(), masker, true);
    let context = ErrorContext {
        method: request.call.name,
        write: request.write,
        write_sent: recorder.writes() != writes_before,
        partial: Some(&partial),
    };
    reply.with("error", error_object(&fault, &context, masker))
}

/// Logs (masked) a failure the contract has no name for.
fn log_unexpected(method: &str, fault: &Fault, masker: &Masker) {
    match fault {
        Fault::Sdk(error) if contract_type(error).is_none() => {
            tracing::error!(
                target: "livedriver",
                method,
                kind = error.contract_name(),
                "driver: unexpected error: {}",
                masker.mask(&error.to_string())
            );
        }
        Fault::Panicked(text) => {
            tracing::error!(target: "livedriver", method, "driver: unexpected panic: {}", masker.mask(text));
        }
        Fault::Unreplyable(text) => {
            tracing::error!(target: "livedriver", method, "driver: {}", masker.mask(text));
        }
        Fault::Sdk(_) | Fault::Argument(_) => {}
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_owned())
}

/// The reply fields of a returned call; a [`Fault`] when it is not one the driver can report.
fn success(
    request: &Request,
    output: Output,
    recorder: &Recorder,
    writes_before: u64,
    masker: &Masker,
) -> Result<Vec<(&'static str, Json)>, Fault> {
    match (request.call.kind, output) {
        (Kind::Write(endpoint), Output::Id(id)) => {
            // A success is reported only with the wire body of its one request: the harness acts on the body.
            let seen = recorder.seen();
            let one = match seen.as_slice() {
                [only] if only.endpoint == endpoint && recorder.writes() - writes_before == 1 => {
                    only
                }
                _ => {
                    return Err(Fault::Unreplyable(format!(
                        "the SDK answered {} but its wire body was not seen exactly once; the outcome is unknown",
                        request.call.name
                    )));
                }
            };
            if id.trim().is_empty() {
                return Err(Fault::Unreplyable(format!(
                    "the SDK answered {} without an id; the outcome is unknown",
                    request.call.name
                )));
            }
            let raw = wire_body(&one.body)
                .map_err(|why| Fault::Unreplyable(format!("{}: {why}", request.call.name)))?;
            Ok(vec![
                ("result", Json::String(id)),
                ("raw", raw),
                ("http_status", Json::from(one.status)),
            ])
        }
        (Kind::Sliced, Output::Sliced(result)) => {
            let object = sliced_object(&result, &recorder.seen(), masker, false)
                .map_err(Fault::Unreplyable)?;
            Ok(vec![("result", object)])
        }
        (Kind::Read, Output::Value(value)) => Ok(vec![("result", scrub(value))]),
        _ => Err(Fault::Unreplyable(format!(
            "the SDK answered {} with an unexpected result; the outcome is unknown",
            request.call.name
        ))),
    }
}

/// A sliced result with the wire body of every placed slice, in order, one per order id. `partial` marks the partial
/// result of an unknown outcome (an error reply), not a returned result.
fn sliced_object(
    result: &SlicedOrderResult,
    seen: &[Seen],
    masker: &Masker,
    partial: bool,
) -> Result<Json, String> {
    let placed: Vec<&Seen> = seen.iter().filter(|e| e.endpoint == "PlaceOrder").collect();
    let unseen =
        || "the wire bodies of the placed slices were not seen; the outcome is unknown".to_owned();
    // One body per placed slice. One more only for the slice that stopped the run: the definite failure of an
    // incomplete result (its body, when it got one), or the unknown slice of a partial result. A complete result has
    // exactly one body per slice.
    let extra = placed
        .len()
        .checked_sub(result.order_ids.len())
        .ok_or_else(unseen)?;
    if extra > 1 || (extra == 1 && !partial && result.error.is_none()) {
        return Err(unseen());
    }
    let mut slices = Vec::with_capacity(result.order_ids.len());
    for (id, entry) in result.order_ids.iter().zip(placed) {
        let raw = wire_body(&entry.body).map_err(|why| format!("a slice's {why}"))?;
        slices.push(
            Json::object()
                .with("order_id", id.as_str())
                .with("raw", raw)
                .with("http_status", Json::from(entry.status)),
        );
    }
    let error = match &result.error {
        // The failing slice's own error, as the SDK classified it (one PlaceOrder: never a partial result).
        Some(error) => error_object(
            &Fault::Sdk(error.clone()),
            &ErrorContext {
                method: "place_order",
                write: true,
                write_sent: false,
                partial: None,
            },
            masker,
        ),
        None => Json::Null,
    };
    Ok(Json::object()
        .with("requested_quantity", result.requested_quantity)
        .with(
            "slice_quantities",
            Json::Array(
                result
                    .slice_quantities
                    .iter()
                    .map(|q| Json::from(*q))
                    .collect(),
            ),
        )
        .with(
            "order_ids",
            Json::Array(
                result
                    .order_ids
                    .iter()
                    .map(|id| Json::from(id.as_str()))
                    .collect(),
            ),
        )
        .with("placed_quantity", result.placed_quantity)
        .with("unsent_quantity", result.unsent_quantity)
        .with("complete", result.complete)
        .with("error", error)
        .with("slices", Json::Array(slices)))
}

// ---- the methods ----

/// Makes the SDK call `call` once every argument is converted and none is left over; otherwise calls nothing.
fn then<T>(args: &Args, call: impl FnOnce() -> Result<T, Error>) -> Result<T, Fault> {
    args.finish().map_err(Fault::Argument)?;
    call().map_err(Fault::Sdk)
}

fn id(result: Result<String, Fault>) -> Result<Output, Fault> {
    result.map(Output::Id)
}

fn value<T: Encode>(result: Result<T, Fault>) -> Result<Output, Fault> {
    result.map(|v| Output::Value(v.encode()))
}

/// The protocol methods by their contract (snake_case) names: exactly one SDK call each, made by [`then`] after every
/// argument was converted (and an unknown one refused).
static CALLS: [Call; 31] = [
    Call {
        name: "place_order",
        kind: Kind::Write("PlaceOrder"),
        run: |c, a| {
            let p = place_order_params(a);
            id(then(a, || c.place_order(p)))
        },
    },
    Call {
        name: "place_sliced_order",
        kind: Kind::Sliced,
        run: |c, a| {
            let p = place_sliced_order_params(a);
            then(a, || c.place_sliced_order(p)).map(Output::Sliced)
        },
    },
    Call {
        name: "modify_order",
        kind: Kind::Write("ModifyOrder"),
        run: |c, a| {
            let order = a.required("order_id");
            let p = modify_order_params(a);
            id(then(a, || c.modify_order(&order, p)))
        },
    },
    Call {
        name: "cancel_order",
        kind: Kind::Write("CancelOrder"),
        run: |c, a| {
            let order = a.required("order_id");
            id(then(a, || c.cancel_order(&order)))
        },
    },
    Call {
        name: "exit_order",
        kind: Kind::Write("ExitSNOOrder"),
        run: |c, a| {
            let order = a.required("order_id");
            let product = a.product("product");
            id(then(a, || c.exit_order(&order, product)))
        },
    },
    Call {
        name: "place_gtt",
        kind: Kind::Write("PlaceGTTOrder"),
        run: |c, a| {
            let p = place_gtt_params(a);
            id(then(a, || c.place_gtt(p)))
        },
    },
    Call {
        name: "modify_gtt",
        kind: Kind::Write("ModifyGTTOrder"),
        run: |c, a| {
            let alert = a.required("alert_id");
            let p = modify_gtt_params(a);
            id(then(a, || c.modify_gtt(&alert, p)))
        },
    },
    Call {
        name: "cancel_gtt",
        kind: Kind::Write("CancelGTTOrder"),
        run: |c, a| {
            let alert = a.required("alert_id");
            id(then(a, || c.cancel_gtt(&alert)))
        },
    },
    Call {
        name: "place_oco",
        kind: Kind::Write("PlaceOCOOrder"),
        run: |c, a| {
            let p = place_oco_params(a);
            id(then(a, || c.place_oco(p)))
        },
    },
    Call {
        name: "modify_oco",
        kind: Kind::Write("ModifyOCOOrder"),
        run: |c, a| {
            let alert = a.required("alert_id");
            let p = modify_oco_params(a);
            id(then(a, || c.modify_oco(&alert, p)))
        },
    },
    Call {
        name: "cancel_oco",
        kind: Kind::Write("CancelOCOOrder"),
        run: |c, a| {
            let alert = a.required("alert_id");
            id(then(a, || c.cancel_oco(&alert)))
        },
    },
    Call {
        name: "profile",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.profile())),
    },
    Call {
        name: "margins",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.margins())),
    },
    Call {
        name: "positions",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.positions())),
    },
    Call {
        name: "holdings",
        kind: Kind::Read,
        run: |c, a| {
            let mut options = HoldingsOptions::default();
            if let Some(product) = a.optional_product("product") {
                options = options.product(product);
            }
            value(then(a, || c.holdings(options)))
        },
    },
    Call {
        name: "orders",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.orders())),
    },
    Call {
        name: "order_history",
        kind: Kind::Read,
        run: |c, a| {
            let order = a.required("order_id");
            value(then(a, || c.order_history(&order)))
        },
    },
    Call {
        name: "trades",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.trades())),
    },
    Call {
        name: "order_margin",
        kind: Kind::Read,
        run: |c, a| {
            let p = order_margin_params(a);
            value(then(a, || c.order_margin(p)))
        },
    },
    Call {
        name: "pending_gtts",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.pending_gtts())),
    },
    Call {
        name: "triggered_gtts",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.triggered_gtts())),
    },
    Call {
        name: "gtt_alert_types",
        kind: Kind::Read,
        run: |c, a| value(then(a, || c.gtt_alert_types())),
    },
    Call {
        name: "search_instruments",
        kind: Kind::Read,
        run: |c, a| {
            let text = a.required("text");
            value(then(a, || c.search_instruments(&text)))
        },
    },
    Call {
        name: "quote",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let token = a.required("token");
            value(then(a, || c.quote(exchange, &token)))
        },
    },
    Call {
        name: "security_info",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let token = a.required("token");
            value(then(a, || c.security_info(exchange, &token)))
        },
    },
    Call {
        name: "option_chain",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let symbol = a.required("tradingsymbol");
            let strike = a.required_price("strike_price");
            let count = a.count("count", true).unwrap_or(0);
            value(then(a, || c.option_chain(exchange, &symbol, strike, count)))
        },
    },
    Call {
        name: "historical_data",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let token = a.required("token");
            let mut options = HistoricalDataOptions::default();
            if let Some(from) = a.time("from_date", false) {
                options = options.from(from);
            }
            if let Some(to) = a.time("to_date", false) {
                options = options.to(to);
            }
            if let Some(minutes) = a.interval("interval") {
                options = options.interval(minutes);
            }
            value(then(a, || c.historical_data(exchange, &token, options)))
        },
    },
    Call {
        name: "daily_history",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let symbol = a.required("tradingsymbol");
            let from = a.time("from_date", true);
            let to = a.time("to_date", true);
            match (from, to) {
                (Some(from), Some(to)) => {
                    value(then(a, || c.daily_history(exchange, &symbol, from, to)))
                }
                _ => Err(Fault::Argument(a.finish().err().unwrap_or_else(|| {
                    "from_date and to_date are required".to_owned()
                }))),
            }
        },
    },
    Call {
        name: "instruments",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            value(then(a, || {
                c.instruments(exchange, InstrumentsOptions::default())
            }))
        },
    },
    Call {
        name: "download_instruments",
        kind: Kind::Read,
        run: |c, a| {
            let exchange = a.required_exchange("exchange");
            let mut options = DownloadInstrumentsOptions::default();
            if let Some(dir) = a.optional_text("dest_dir") {
                options = options.dest_dir(dir);
            }
            options = options.force(a.flag("force"));
            then(a, || c.download_instruments(exchange, options))
                .map(|path| Output::Value(Json::String(path.to_string_lossy().into_owned())))
        },
    },
    Call {
        name: "request",
        kind: Kind::Read,
        run: |c, a| {
            let endpoint = a.required("endpoint");
            let payload = a.payload("payload");
            let state_changing = match a.optional_flag("state_changing") {
                Some(flag) => flag,
                None => {
                    return Err(Fault::Argument(a.finish().err().unwrap_or_else(|| {
                        "state_changing must be true or false".to_owned()
                    })));
                }
            };
            let options = RequestOptions::new(state_changing).expect_list(a.expect_list());
            value(then(a, || c.request(&endpoint, payload, options)))
        },
    },
];

fn place_order_params(a: &mut Args) -> PlaceOrderParams {
    let mut p = PlaceOrderParams::new(
        a.exchange("exchange"),
        a.text("tradingsymbol"),
        a.whole("quantity"),
        a.side("transaction_type"),
        a.product("product"),
        a.order_type("order_type"),
    );
    if let Some(x) = a.price("price") {
        p = p.price(x);
    }
    if let Some(x) = a.price("trigger_price") {
        p = p.trigger_price(x);
    }
    if let Some(x) = a.validity("validity") {
        p = p.validity(x);
    }
    if let Some(x) = a.optional_whole("disclosed_quantity") {
        p = p.disclosed_quantity(x);
    }
    if let Some(x) = a.optional_flag("amo") {
        p = p.amo(x);
    }
    if let Some(x) = a.optional_text("tag") {
        p = p.tag(x);
    }
    if let Some(x) = a.price("book_loss_price") {
        p = p.book_loss_price(x);
    }
    if let Some(x) = a.price("book_profit_price") {
        p = p.book_profit_price(x);
    }
    if let Some(x) = a.price("trail_price") {
        p = p.trail_price(x);
    }
    if let Some(x) = a.price("market_protection") {
        p = p.market_protection(x);
    }
    if let Some(x) = a.optional_text("algo_id") {
        p = p.algo_id(x);
    }
    p
}

fn place_sliced_order_params(a: &mut Args) -> PlaceSlicedOrderParams {
    let mut p = PlaceSlicedOrderParams::new(
        a.exchange("exchange"),
        a.text("tradingsymbol"),
        a.whole("quantity"),
        a.side("transaction_type"),
        a.product("product"),
        a.order_type("order_type"),
    );
    if let Some(x) = a.price("price") {
        p = p.price(x);
    }
    if let Some(x) = a.price("trigger_price") {
        p = p.trigger_price(x);
    }
    if let Some(x) = a.validity("validity") {
        p = p.validity(x);
    }
    if let Some(x) = a.optional_whole("disclosed_quantity") {
        p = p.disclosed_quantity(x);
    }
    if let Some(x) = a.optional_flag("amo") {
        p = p.amo(x);
    }
    if let Some(x) = a.optional_text("tag") {
        p = p.tag(x);
    }
    if let Some(x) = a.price("book_loss_price") {
        p = p.book_loss_price(x);
    }
    if let Some(x) = a.price("book_profit_price") {
        p = p.book_profit_price(x);
    }
    if let Some(x) = a.price("trail_price") {
        p = p.trail_price(x);
    }
    if let Some(x) = a.price("market_protection") {
        p = p.market_protection(x);
    }
    if let Some(x) = a.optional_text("algo_id") {
        p = p.algo_id(x);
    }
    if let Some(x) = a.optional_whole("max_slice_quantity") {
        p = p.max_slice_quantity(x);
    }
    if let Some(x) = a.count("max_slices", false) {
        p = p.max_slices(x);
    }
    p
}

fn modify_order_params(a: &mut Args) -> ModifyOrderParams {
    let mut p = ModifyOrderParams::new(
        a.exchange("exchange"),
        a.text("tradingsymbol"),
        a.whole("quantity"),
        a.order_type("order_type"),
        a.product("product"),
    );
    if let Some(x) = a.price("price") {
        p = p.price(x);
    }
    if let Some(x) = a.price("trigger_price") {
        p = p.trigger_price(x);
    }
    if let Some(x) = a.validity("validity") {
        p = p.validity(x);
    }
    if let Some(x) = a.optional_text("tag") {
        p = p.tag(x);
    }
    if let Some(x) = a.price("book_loss_price") {
        p = p.book_loss_price(x);
    }
    if let Some(x) = a.price("book_profit_price") {
        p = p.book_profit_price(x);
    }
    if let Some(x) = a.price("trail_price") {
        p = p.trail_price(x);
    }
    if let Some(x) = a.optional_text("algo_id") {
        p = p.algo_id(x);
    }
    p
}

/// The fields of a GTT write, shared by place and modify.
macro_rules! gtt_params {
    ($a:ident, $params:ident) => {{
        let mut p = $params::new(
            $a.exchange("exchange"),
            $a.text("tradingsymbol"),
            $a.alert_type("alert_type"),
            $a.whole("quantity"),
            $a.side("transaction_type"),
            $a.product("product"),
            $a.order_type("order_type"),
        );
        if let Some(x) = $a.price("trigger_value") {
            p = p.trigger_value(x);
        }
        if let Some(x) = $a.price("price") {
            p = p.price(x);
        }
        if let Some(x) = $a.price("trigger_price") {
            p = p.trigger_price(x);
        }
        if let Some(x) = $a.validity("validity") {
            p = p.validity(x);
        }
        if let Some(x) = $a.gtt_validity("alert_validity") {
            p = p.alert_validity(x);
        }
        if let Some(x) = $a.optional_whole("disclosed_quantity") {
            p = p.disclosed_quantity(x);
        }
        if let Some(x) = $a.optional_text("tag") {
            p = p.tag(x);
        }
        p
    }};
}

fn place_gtt_params(a: &mut Args) -> PlaceGttParams {
    gtt_params!(a, PlaceGttParams)
}

fn modify_gtt_params(a: &mut Args) -> ModifyGttParams {
    gtt_params!(a, ModifyGttParams)
}

/// The fields of an OCO write, shared by place and modify.
macro_rules! oco_params {
    ($a:ident, $params:ident) => {{
        let mut p = $params::new(
            $a.exchange("exchange"),
            $a.text("tradingsymbol"),
            $a.side("transaction_type"),
            $a.whole("quantity"),
            $a.product("product"),
            $a.leg("stop_loss"),
            $a.leg("target"),
        );
        if let Some(x) = $a.optional_text("tag") {
            p = p.tag(x);
        }
        if let Some(x) = $a.validity("validity") {
            p = p.validity(x);
        }
        if let Some(x) = $a.gtt_validity("alert_validity") {
            p = p.alert_validity(x);
        }
        p
    }};
}

fn place_oco_params(a: &mut Args) -> PlaceOcoParams {
    oco_params!(a, PlaceOcoParams)
}

fn modify_oco_params(a: &mut Args) -> ModifyOcoParams {
    oco_params!(a, ModifyOcoParams)
}

fn order_margin_params(a: &mut Args) -> OrderMarginParams {
    let mut p = OrderMarginParams::new(
        a.exchange("exchange"),
        a.text("tradingsymbol"),
        a.whole("quantity"),
        a.product("product"),
        a.side("transaction_type"),
        a.order_type("order_type"),
    );
    if let Some(x) = a.price("price") {
        p = p.price(x);
    }
    if let Some(x) = a.price("trigger_price") {
        p = p.trigger_price(x);
    }
    if let Some(x) = a.price("book_loss_price") {
        p = p.book_loss_price(x);
    }
    if let Some(x) = a.optional_text("order_id") {
        p = p.order_id(x);
    }
    if let Some(x) = a.optional_text("sno_number") {
        p = p.sno_number(x);
    }
    p
}

//! TEST ONLY: the live-order driver on the offline broker, for the shared harness's offline end-to-end check of the
//! driver seam (`specifications/live-driver.md`). It is the real driver's protocol loop (`protocol::serve`: the
//! handshake, one SDK call per request, the response tap, masked stderr) with one difference: the client is an
//! offline broker's, on loopback, so nothing here can reach a network. It reads no order opt-in and never builds a
//! client from the environment: no login is read and no real credential exists. The handshake reports the account
//! the harness expects (`plan::ACCOUNT_VARIABLE` of the given, fake environment), so the harness's account match
//! passes, the environment `TRADESMART_ENV` (production when unset), and the harness's nonce
//! (`plan::NONCE_VARIABLE`), echoed as the protocol asks.
//!
//! Test controls (this program's environment only): `OFFLINE_DRIVER_PLACE` sets how new orders are booked (`open`,
//! `pending`, `reject`); `OFFLINE_DRIVER_DRILL` arms one failure for the next call of an endpoint, as `Endpoint:drill`
//! (`PlaceOrder:reject`, `PlaceOrder:timeoutAfterSend`, ...).
//!
//! Build (from `sdk-rust/`): `docker compose run --rm dev sh scripts/build-livedriver.sh` (with the driver; copied to
//! `bin/livedriver-offline`).

use std::io;

use chrono::NaiveDate;
use livedriver::errors::MaskingWriter;
use livedriver::plan::{ACCOUNT_VARIABLE, NONCE_VARIABLE, PRODUCTION};
use livedriver::protocol::{EXIT_REFUSED, Hello, TAPPED, serve_stdio};
use tradesmart::TradeSmart;
use tradesmart::testing::{Drill, Instrument, OfflineBroker, PlaceMode};

const PLACE_VARIABLE: &str = "OFFLINE_DRIVER_PLACE";
const DRILL_VARIABLE: &str = "OFFLINE_DRIVER_DRILL";

fn main() {
    std::process::exit(run());
}

fn value(name: &str) -> String {
    std::env::var(name)
        .map(|v| v.trim().to_owned())
        .unwrap_or_default()
}

fn run() -> i32 {
    let nonce = value(NONCE_VARIABLE);
    let stderr = MaskingWriter::new(io::stderr(), [nonce.as_str()]);
    let masker = stderr.masker().clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
    let refuse = |why: &str| {
        tracing::error!(target: "livedriver", "refusing to start: {}", masker.mask(why));
        EXIT_REFUSED
    };
    if !TAPPED {
        return refuse(
            "this program was built without the driver's response tap (--cfg tradesmart_livedriver)",
        );
    }
    let account = value(ACCOUNT_VARIABLE);
    if account.is_empty() {
        return refuse("the offline driver's account is not set");
    }
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    else {
        return refuse("the offline broker's runtime could not be started");
    };
    let broker = match runtime.block_on(OfflineBroker::start(Some(&account))) {
        Ok(broker) => broker,
        Err(error) => return refuse(&format!("the offline broker: {error}")),
    };
    let code = match serve_broker(&broker, &nonce, &masker) {
        Ok(code) => code,
        Err(why) => refuse(&why),
    };
    runtime.block_on(broker.close());
    code
}

/// Sets the broker up, builds its tapped blocking client and serves the protocol with it.
fn serve_broker(
    broker: &OfflineBroker,
    nonce: &str,
    masker: &livedriver::errors::Masker,
) -> Result<i32, String> {
    set_up(broker)?;
    let mut config = broker.config();
    config.max_retries = 0;
    let client = TradeSmart::new(broker.client_id(), broker.client_options().config(config))
        .map_err(|e| e.to_string())?;
    if let Some(token) = client.access_token() {
        masker.add(token.value().expose());
    }
    tap(&client)?;
    let mut environment = value("TRADESMART_ENV").to_ascii_lowercase();
    if environment.is_empty() {
        PRODUCTION.clone_into(&mut environment);
    }
    // Synthetic values only: no secret variable is read here.
    let code = serve_stdio(
        &client,
        Hello::new(&environment, client.client_id(), nonce),
        &[],
    );
    client.close();
    Ok(code)
}

#[cfg(tradesmart_livedriver)]
fn tap(client: &TradeSmart) -> Result<(), String> {
    tradesmart::livedriver_tap::tap_responses(client, livedriver::protocol::tap(client))
        .map_err(|e| e.to_string())
}

#[cfg(not(tradesmart_livedriver))]
fn tap(_client: &TradeSmart) -> Result<(), String> {
    Err("this program was built without the driver's response tap".to_owned())
}

/// Adds the instruments the harness's offline tests trade, sets how orders are booked and arms a drill.
fn set_up(broker: &OfflineBroker) -> Result<(), String> {
    let expiry = NaiveDate::from_ymd_opt(2027, 11, 25).ok_or("the option's expiry")?;
    for instrument in [
        Instrument::new("NFO", "2003", "NIFTY27NOV27C24000")
            .lot_size(75)
            .kind("OPTIDX")
            .expiry(expiry)
            .strike(24000.into())
            .option_type("CE")
            .underlying("NIFTY")
            .wire_extra("frzqty", "1801"),
        Instrument::new("NSE", "3045", "ITC-EQ"),
    ] {
        broker
            .add_instrument(instrument)
            .map_err(|e| e.to_string())?;
    }
    match value(PLACE_VARIABLE).as_str() {
        "" => {}
        "open" => broker.set_default_place(PlaceMode::Open),
        "pending" => broker.set_default_place(PlaceMode::Pending),
        "reject" => broker.set_default_place(PlaceMode::Reject),
        _ => return Err(format!("{PLACE_VARIABLE} is not open, pending or reject")),
    }
    let drill = value(DRILL_VARIABLE);
    if !drill.is_empty() {
        let (endpoint, name) = drill
            .split_once(':')
            .ok_or_else(|| format!("{DRILL_VARIABLE} is not Endpoint:drill"))?;
        let drill = match name {
            "reject" => Drill::Reject("RMS:Margin Exceeds".to_owned()),
            "timeoutAfterSend" => Drill::TimeoutAfterSend,
            "connectError" => Drill::ConnectError,
            "rateLimit" => Drill::RateLimit(None),
            "serverError" => Drill::ServerError {
                status: 500,
                json: true,
            },
            "badBody" => Drill::BadBody,
            "sessionExpired" => Drill::SessionExpired,
            _ => return Err(format!("{DRILL_VARIABLE} names an unknown drill")),
        };
        broker
            .fail_next(endpoint, drill)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

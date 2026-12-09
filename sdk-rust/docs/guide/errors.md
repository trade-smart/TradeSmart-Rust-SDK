# Errors

Every fallible call returns `Result<T, tradesmart::Error>`. `Error` is one `#[non_exhaustive]` enum with a variant for each
class of the shared behaviour contract, so one `match` handles every case and a variant added later cannot break your
build (keep a `_` arm). It implements `std::error::Error` and `Display`; the text is redacted (never a token, key,
checksum, auth code or payload) and cleaned of control characters. `Error` is 16 bytes, a `Result<_, Error>` stays small,
and the variant payloads are boxed: read a field through the box (`e.endpoint`).

## The variants

| Variant | When | Nothing sent? |
| --- | --- | --- |
| `Configuration` | A bad setting, missing keys or token, a closed client, an unknown `request()` name | yes |
| `RequestValidation` | A parameter failed the SDK's check; `errors` lists each failure by wire key | yes |
| `SubscriptionLimit` | More than 1000 stream subscriptions | yes |
| `Network`, `RequestTimeout` | The connection failed or timed out. For an order, only when the connection never opened or the pool wait timed out | for an order, yes |
| **`OrderStatusUnknown`** | A state-changing request was handed to the connection and its outcome is not known | **maybe sent** |
| `Api` | TradeSmart answered with an error (`emsg`, `http_status`) | read |
| `Authentication` | Missing, invalid or expired credentials | read |
| `RateLimit` | The client's limiter (`rate_limit_mode = Raise`, or the wait ran out) or a server 429; `retry_after` | client limiter: yes |
| `NotFound`, `Server` | HTTP 404, and HTTP 5xx on a read | read |
| `OrderRejected` | `Not_Ok` on a state-changing call: it was not accepted | not executed |
| `PriceBand` | An order refused for its price (the exchange's band or circuit limit); also `is_order_rejected()` | not executed |
| `ResponseParse` | A read's body is not the expected JSON | read |
| `TradeSmart` | Anything of no more specific class (a stream used after it was closed, a handler panic) | n/a |
| `Value` | An invalid argument to a helper that calls no server, such as an [option Greeks](greeks.md) input or a value an [offline broker](testing.md) setter refuses; the contract's `ValueError`, outside the SDK's class tree | n/a |

The contract's class tree is available as predicates, true for the variant and every class below it: `is_api()`,
`is_transport()`, `is_authentication()`, `is_rate_limit()`, `is_not_found()`, `is_server()`, `is_order_rejected()` (true
for `PriceBand` too), `is_price_band()`, `is_order_status_unknown()`, `is_request_validation()`, `is_configuration()`,
`is_network()`, `is_request_timeout()`, `is_response_parse()`, `is_subscription_limit()`, and `is_value()` for `Value`
alone. `contract_name()` returns the
contract's class name (`"PriceBandError"`), which is what the logs use. `as_api()` gives the `ApiError` fields
(`endpoint`, `http_status`, `emsg`, `request_time`, `raw`) of any API error.

```rust
use tradesmart::{AsyncTradeSmart, Error};

async fn account_value(client: &AsyncTradeSmart) {
    match client.margins().await {
        Ok(limits) => println!("cash {:?}", limits.cash),
        Err(e) if e.is_authentication() => println!("log in again: {e}"),
        Err(Error::RateLimit(limited)) => println!("slow down; retry after {:?}", limited.retry_after),
        Err(e) if e.is_transport() => println!("the network failed: {e}"),
        Err(e) if e.is_api() => {
            if let Some(api) = e.as_api() {
                println!("{} answered {:?}: {:?}", api.endpoint, api.http_status, api.emsg);
            }
        }
        Err(e) => println!("{} : {e}", e.contract_name()),
    }
}
```

## Order calls: what each error promises

For `place_order` and every other state-changing call (`modify`, `cancel`, `exit`, the sliced, GTT and OCO writes;
`generate_session` too, except that its unclear outcome is `Error::Authentication`: restart the login):

- `RequestValidation`, `Configuration`, `RateLimit` from the client, `Network` and `RequestTimeout` (connect or pool wait):
  the request **was not sent**. Fixing and retrying is safe.
- `OrderRejected` and `PriceBand`: it was sent and **not accepted**.
- **`OrderStatusUnknown`**: it was handed to the connection, and the SDK cannot tell whether it executed (the answer was
  lost, cut off, unreadable, or not the success word of that call). It is **never retried by the SDK**. Look at
  `orders()` (or `pending_gtts()` for GTT and OCO) before you do anything. The error carries `endpoint`, `message`,
  `http_status`, the cleaned `body` (cut to 2000 characters) and, for a sliced order, `sliced_result`. Its `source()` is
  the SDK's own timeout when the cause was one (the only error with a source; it holds no secret).
- A call dropped after the hand-off gives you no error at all, because the future is gone: the SDK logs one `unknown`
  outcome line and a WARNING, and you check `orders()` ([Async, blocking and cancellation](async-blocking-and-cancellation.md)).

The success word of each call is fixed by TradeSmart's API (case ignored), and an answer without it, without an id, or
with error text is not a success, even when its HTTP status is 200.

## Validation errors

`Error::RequestValidation` carries the failures as a list. Each `FieldError` has the wire `loc` path (for example
`["prc"]`), a short `kind` and a `msg` that never repeats the value:

```rust
use tradesmart::Error;

fn explain(e: &Error) {
    if let Error::RequestValidation(v) = e {
        for field in &v.errors {
            println!("{}: {}", field.loc.join("."), field.msg);
        }
    }
}
```

## Troubleshooting

| Symptom | Cause | What to do |
| --- | --- | --- |
| `Configuration`, "log in with..." | No saved login or token | Log in; set `TRADESMART_ACCESS_TOKEN` with `TRADESMART_CLIENT_ID` |
| `Authentication` right after `from_env` | The saved login expired (06:00 IST) | Log in again |
| `Authentication` from `generate_session` | The code was used, wrong keys, or an unclear outcome | Start the login again: the code works once |
| Every call refused, the `emsg` mentioning access or the IP | The machine's IP may not be the registered static IP | Register it on the API Dashboard |
| `RateLimit` | More than 10 orders a second (or 600 a minute) | Slow down, set an `algo_id` above 10 a second, or use `Wait` |
| `RequestValidation` on `exch` | An `Exchange::Unknown(..)` | Use a known exchange |
| Calls hang then `RequestTimeout` | A proxy or firewall blocks the connection | Check `HTTPS_PROXY` and `NO_PROXY` |
| `ResponseParse` | A read's reply was not the documented shape | Report it with the endpoint; `raw` bodies are redacted |

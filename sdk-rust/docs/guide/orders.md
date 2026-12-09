# Orders

Trading involves real money. Every block on this page that places, modifies or cancels an order changes your real
account: try them on a **test account**, with limit prices far from the market, as shown.

## The calls

| Call | What it does | Returns |
| --- | --- | --- |
| `place_order(PlaceOrderParams)` | Places one order | the order id |
| `modify_order(order_id, ModifyOrderParams)` | Changes an open order | the order id |
| `cancel_order(order_id)` | Cancels an open order | the order id |
| `exit_order(order_id, Product)` | Exits a cover or bracket order | the order id |
| `place_sliced_order(PlaceSlicedOrderParams)` | Places a large order in slices | a `SlicedOrderResult` |
| `orders()`, `order_history(order_id)`, `trades()` | The order book, one order's history, today's trades | models |
| `order_margin(OrderMarginParams)` | The margin an order would need | an `OrderMargin` |
| `place_gtt`, `modify_gtt`, `cancel_gtt` | A good-till-triggered alert that places an order | the alert id |
| `place_oco`, `modify_oco`, `cancel_oco` | A stop-loss and a target, one cancels the other | the alert id |
| `pending_gtts()`, `triggered_gtts()`, `gtt_alert_types()` | Read the alerts | models |

Each exists on `AsyncTradeSmart` (as `async fn`) and on the blocking `TradeSmart` (the same without `async`).

## Building an order

An order is a params value: `new(...)` takes what identifies it, and everything else is a named setter. `new` never
takes two adjacent numbers, so a swapped quantity and price cannot compile:

```rust
use tradesmart::{
    AsyncTradeSmart, Error, Exchange, OrderType, PlaceOrderParams, Price, Product, TransactionType, Validity,
};

async fn limit_order(client: &AsyncTradeSmart) -> Result<String, Error> {
    let params = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        1, // quantity
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05"))
    .validity(Validity::Day)
    .tag("order-0001");
    client.place_order(params).await
}
```

A stop-loss order adds `.trigger_price(..)`; a bracket or cover order its `book_profit_price`, `book_loss_price` and
`trail_price`; an exchange-approved algo id goes in `algo_id(..)` (or once in `ClientConfig::algo_id`). A required
value you leave unset (the price of a `LIMIT` order) is refused at the call with `Error::RequestValidation`, and
nothing is sent; the error's `errors` name the wire key (`prc`) of each failed check.

The enums (`Exchange`, `Product`, `OrderType`, `TransactionType`, `Validity`, `OrderStatus`, ...) are **open**: a value
TradeSmart adds later arrives as `Unknown(text)` instead of failing, and `is_known()` tells you.

## Prices

`Price` is what an order takes. It keeps the exact text you give:

- `Price::text("101.10")` sends `101.10` (a plain decimal, no exponent, scale kept).
- `Price::from(decimal)` and `Price::from(100_i64)` send the decimal's own digits.
- `Price::from_f64(101.1)` sends the shortest text that reads back as the same float. It is for a price you computed
  in floating point; `Price::from_f64(100.0)` sends `100`, not `100.0`, and NaN or an infinity is refused. Prefer
  `Decimal` or text for any price that matters.

A price read from a reply goes back on the wire with the same digits: `row.price` is a `Decimal` with its scale
(`101.10`), and `.price(row.price.unwrap())` sends `101.10`. Round to the instrument's tick with
`tradesmart::round_to_tick(price, tick_size)`, which returns `Result<Decimal, InvalidInput>`.

## What "accepted" means, and the unknown outcome

A call returns `Ok(order_id)` only when TradeSmart's answer carries the success word for that call, a non-blank id and no
error text. Anything else is an error, and an order is **never retried**: not by the SDK, not by the connection pool.
A state-changing request reaches the server at most once.

| Result | Meaning | You do |
| --- | --- | --- |
| `Ok(order_id)` | TradeSmart accepted the order (not filled) | Track it with `order_history`, the stream or `orders()` |
| `Error::OrderRejected` | TradeSmart answered `Not_Ok`; the order was not placed | Fix the order. `emsg` says why |
| `Error::PriceBand` | Rejected: the price is outside the exchange's band | Re-price. It is also `is_order_rejected()` |
| `Error::RequestValidation`, `Error::Configuration` | Refused before sending; nothing was sent | Fix the call |
| `Error::RateLimit` | The client's limiter (in `Raise` mode, or after the wait) or a server 429 | The client's limiter sent nothing: wait and retry. A server 429 means the request reached TradeSmart |
| `Error::Network`, `Error::RequestTimeout` | Returned for an order only when the connection never opened or the pool wait timed out: **nothing was sent** | Retry is safe |
| **`Error::OrderStatusUnknown`** | The request may or may not have executed | **Look, do not resend** |

`OrderStatusUnknown` means the request was handed to the connection and the answer was lost, was unreadable, or never
came. The error's `endpoint`, `message`, `http_status` and `body` tell what the SDK saw. The way out is to look:

```rust
use tradesmart::{AsyncTradeSmart, Error, OrderStatus, PlaceOrderParams};

/// Places the order; on an unknown outcome, looks for it by `tag` and returns its id if it exists.
async fn place_or_find(client: &AsyncTradeSmart, params: PlaceOrderParams, tag: &str) -> Result<Option<String>, Error> {
    match client.place_order(params).await {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.is_order_status_unknown() => {
            for order in client.orders().await? {
                if order.tag.as_deref() == Some(tag) {
                    let live = order.status != Some(OrderStatus::Rejected);
                    return Ok(live.then(|| order.order_id.as_deref().unwrap_or_default().to_owned()));
                }
            }
            Ok(None) // not in the book: the order did not execute (confirm again if the cost of a miss is high)
        }
        Err(e) => Err(e),
    }
}
```

Give every order a **tag** you can find again; that is how you recover. For GTT and OCO writes look in `pending_gtts()`
instead of `orders()`. A later cancel of a lost order is a new call and is itself never retried.

### Price-band refusals

`PlaceOrder`, `ModifyOrder` and `ExitSNOOrder` refusals whose text names the exchange's price band (`LPP RANGE`,
`BEYOND LPP LIMIT`, `CHECK CIRCUIT LIMIT`, `BEYOND CIRCUIT LIMITS`, any case) are `Error::PriceBand`. The classifier
`rejection_kind(Some(text))` returns `Some(RejectionKind::PriceBand)` for such a reason text, for example one read from
an order book row.

## Order status

`orders()` and `order_history` return `Order` and `OrderHistoryEntry` models; `status` is an `OrderStatus`: `Pending`,
`Open`, `TriggerPending`, `Complete`, `Canceled`, `Rejected`, or `Unknown(text)`. `reject_reason` carries TradeSmart's
reason. The same updates arrive on the stream as `StreamMessage::OrderUpdate` (see [Streaming](streaming.md)), which is
how a strategy should learn of fills.

## Rate limits and algo IDs

TradeSmart accepts 10 orders a second without an exchange-approved algo ID and 600 a minute. The client counts
`place_order`, `modify_order`, `cancel_order`, `exit_order` and each slice of a sliced order against both windows. In the
default `Wait` mode a call that would exceed a window sleeps (at most `order_rate_limit_max_wait`); in `Raise` mode it
returns `Error::RateLimit` at once. Dropping the future during the wait sends nothing. Details:
[Configuration](configuration.md), [Latency](latency.md).

## Sliced orders

A quantity above the exchange's freeze quantity is sent in slices:

```rust
use tradesmart::{
    AsyncTradeSmart, Error, Exchange, OrderType, PlaceSlicedOrderParams, Price, Product, TransactionType,
};

async fn sliced(client: &AsyncTradeSmart) -> Result<(), Error> {
    let params = PlaceSlicedOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        10,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .price(Price::text("250.05")) // far below the market: a test account only
    .max_slice_quantity(4);
    let result = client.place_sliced_order(params).await?;
    println!("placed {} of {}", result.placed_quantity, result.requested_quantity);
    if let Some(stop) = &result.error {
        println!("sending stopped at a definite refusal: {stop}"); // what was placed before it stands
    }
    Ok(())
}
```

The slices are sent one after another, each only after the last was acknowledged. The result lists the planned slices,
the ids of those acknowledged and the quantity not sent. A slice with an unclear outcome stops the run and is returned
as `Error::OrderStatusUnknown` whose `sliced_result` holds what was placed so far. If you drop the future, further
slices stop, and the call returns nothing to you: the per-slice log lines and one WARNING say what was sent, and you
check `orders()` ([Async, blocking and cancellation](async-blocking-and-cancellation.md)). In `Raise` mode orders you
sent earlier in the same second can stop a sliced order part-way: the up-front check looks at the minute window only
(the shared contract treats this as an open point for every SDK), so leave a pause before a sliced order in that mode.

## GTT orders

A GTT is an alert on the last price (or another field) that places an order when it fires. It lives on TradeSmart's
server:

```rust
use tradesmart::{
    AsyncTradeSmart, Error, Exchange, GttAlertType, OrderType, PlaceGttParams, Price, Product, TransactionType,
};

async fn gtt(client: &AsyncTradeSmart) -> Result<(), Error> {
    // Buy 1 SBIN at 100.05 when the last price falls below 100.05: far below the market, a test account only.
    let params = PlaceGttParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        GttAlertType::LtpBelow,
        1,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(Price::text("100.05"))
    .price(Price::text("100.05"));
    let alert_id = client.place_gtt(params).await?;
    println!("{} pending", client.pending_gtts().await?.len());
    client.cancel_gtt(&alert_id).await?;
    Ok(())
}
```

`modify_gtt(alert_id, ModifyGttParams)` replaces the alert; `Error::OrderRejected` on a modify or cancel of an alert
that no longer exists (`Invalid Oi`) is decided by TradeSmart's status word alone. `triggered_gtts()` lists the alerts
that fired.

## OCO orders

An OCO ("one cancels the other") exits one position with a stop-loss and a target that wait on TradeSmart's server; when
the last price reaches one, its order is sent and the other is cancelled. **A trigger already crossed when the OCO is
placed may fire at once.**

```rust
use tradesmart::{
    AsyncTradeSmart, Error, Exchange, OcoLeg, OrderType, PlaceOcoParams, Price, Product, TransactionType,
};

async fn oco(client: &AsyncTradeSmart) -> Result<(), Error> {
    // Closing a long: SELL, the stop-loss trigger below the target's. Far from the market: a test account only.
    let stop_loss = OcoLeg::new()
        .trigger_value(Price::text("100.05"))
        .order_type(OrderType::Limit)
        .price(Price::text("100.05"));
    let target = OcoLeg::new()
        .trigger_value(Price::text("5000.05"))
        .order_type(OrderType::Limit)
        .price(Price::text("5000.05"));
    let params = PlaceOcoParams::new(Exchange::Nse, "SBIN-EQ", TransactionType::Sell, 1, Product::Cnc, stop_loss, target);
    let alert_id = client.place_oco(params).await?;
    client.cancel_oco(&alert_id).await?;
    Ok(())
}
```

**The two legs are both `OcoLeg` and go in a fixed order: the stop-loss, then the target.** A swapped pair compiles. For a
`BUY` or `SELL` order the SDK checks the triggers against the side (a `SELL` needs the stop-loss trigger below the
target's) and refuses a swapped pair with `Error::RequestValidation` before sending. The trigger check is made only for those two
sides (a side value the SDK does not know is refused on its own, as `trantype`), and it compares the triggers only: a
swapped pair of legs whose prices happen to pass it is still your mistake, so read the call twice. On rows read back, `Gtt::is_oco()`,
`Gtt::stop_loss()` and `Gtt::target()` pick the sides by the alert type and the trigger values, never by slot.

## Exiting and the margin check

`exit_order(order_id, Product)` exits a cover or bracket order. `order_margin(OrderMarginParams)` returns the margin an
order would need, without placing it:

```rust
use tradesmart::{AsyncTradeSmart, Error, Exchange, OrderMarginParams, OrderType, Price, Product, TransactionType};

async fn margin(client: &AsyncTradeSmart) -> Result<(), Error> {
    let params = OrderMarginParams::new(Exchange::Nse, "SBIN-EQ", 1, Product::Cnc, TransactionType::Buy, OrderType::Limit)
        .price(Price::text("250.05"));
    let need = client.order_margin(params).await?;
    println!("{need:?}");
    Ok(())
}
```

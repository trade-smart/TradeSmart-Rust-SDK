# Reference

The complete signatures are on [docs.rs](https://docs.rs/tradesmart) and in the repository's `api/tradesmart.txt`, which
a test keeps equal to the public API. This page lists what exists.

## Clients

`AsyncTradeSmart` (async) and `TradeSmart` (blocking, feature `blocking`): both `Send + Sync + Clone`, the same methods.

| Group | Methods |
| --- | --- |
| Construction | `new(client_id, ClientOptions)`, `from_env(ClientConfig)`, `from_env_with(FromEnvOptions)`, `close()` |
| Environment | `environment()` (`Environment::Production` or `Environment::Sandbox`; also on both streams, see [The sandbox](sandbox.md)) |
| Login and token | `login_url()`, `generate_session(code)`, `set_access_token(&str)`, `set_token(AccessToken)`, `access_token()`, `client_id()`, `config()` |
| Account | `profile`, `margins`, `positions`, `holdings(HoldingsOptions)` |
| Orders | `place_order`, `place_sliced_order`, `modify_order`, `cancel_order`, `exit_order`, `orders`, `order_history`, `trades`, `order_margin` |
| GTT and OCO | `place_gtt`, `modify_gtt`, `cancel_gtt`, `place_oco`, `modify_oco`, `cancel_oco`, `pending_gtts`, `triggered_gtts`, `gtt_alert_types` |
| Market data | `search_instruments`, `quote`, `security_info`, `option_chain(exchange, tradingsymbol, strike, count)`, `historical_data(exchange, token, HistoricalDataOptions)`, `daily_history` |
| Derived (estimates) | `option_greeks(exchange, tradingsymbol, OptionGreeksOptions)` ([Option Greeks](greeks.md)), `option_chain_snapshot(exchange, tradingsymbol, strike, count)`, `buildup(exchange, token)` ([Option-chain analytics](analytics.md)) |
| Instruments | `instruments(exchange, InstrumentsOptions)`, `download_instruments(exchange, DownloadInstrumentsOptions)` |
| Raw | `request(endpoint, Payload, RequestOptions)`, the options built with `RequestOptions::read()`, `write()` or `new(state_changing)` (no default) |

## Streams

`AsyncTradeSmartStream` and `TradeSmartStream`: `new`, `from_env`, `from_client`, `start`, `stop`, `run_forever`, `close`,
`subscribe_touchline`, `unsubscribe_touchline`, `subscribe_depth`, `unsubscribe_depth`, `subscribe_orders`,
`unsubscribe_orders`, `subscribe_positions`, `unsubscribe_positions`, `messages`, `snapshot`, `state`, `reconnect_count`,
`heartbeat_acks`, `option_chain`. Options: `StreamOptions` (async handlers) and `blocking::StreamOptions` (plain closures),
`OptionChainOptions` with `LiveOptionChain` (`exchange`, `symbol`, `expiry`, `rows`, `snapshot`, `strikes`, `centre`, `recenter`, `is_closed`, `close`), `ChainRow` and
`OptionChainSnapshot`; `MessageStream` (async `messages`) and `blocking::Messages` (blocking `messages`). Messages: `StreamMessage` (`TouchlineFeed`, `DepthFeed`, `OrderUpdate`, `PositionUpdate`, the
acknowledgements, `Unknown`).

## Parameters and values

`PlaceOrderParams`, `ModifyOrderParams`, `PlaceSlicedOrderParams`, `OrderMarginParams`, `PlaceGttParams`,
`ModifyGttParams`, `PlaceOcoParams`, `ModifyOcoParams`, `OcoLeg`, `OptionGreeksOptions`, `ClientOptions`, `FromEnvOptions`,
`HoldingsOptions`, `HistoricalDataOptions`, `InstrumentsOptions`, `DownloadInstrumentsOptions`, `RequestOptions`; `Price`, `TimeInput`, `ScripKey`, `Payload`, `Value`,
`Secret`, `AccessToken`, `ClientConfig` (with `environment: Option<Environment>`), `Environment` (also `"sandbox".parse::<Environment>()`, exactly `production` or `sandbox`), `RateLimitMode`, `ConfigValue`; the sandbox addresses `SANDBOX_BASE_URL`, `SANDBOX_WS_URL`, `SANDBOX_AUTHORIZE_URL` and `SANDBOX_SCRIPT_MASTER_BASE_URL` (use the switch; never hand-set them); the raw-value types `Text`, `RawObject`, `RawValue`,
`NumberText`; helpers `round_to_tick` (which returns `InvalidInput`), `rejection_kind`,
`build_authorize_url`, `compute_checksum`, and the constants `VERSION` and `IST`.

## Models and enums

Response models: `UserDetails`, `Limits`, `Position`, `Holding`, `Order`, `OrderHistoryEntry`, `Trade`, `OrderMargin`,
`Gtt`, `TriggeredGtt`, `Quote`, `ScripMatch`, `SecurityInfo`, `Candle`, `DailyCandle`, `OptionContract`, `InstrumentRow`,
`SlicedOrderResult`, `OrderAck`, `HoldingInstrument`, `ProductInfo`, the stream messages `TouchlineFeed`,
`DepthFeed`, `OrderUpdate` and `PositionUpdate`, with `OcoLegRow`, `OcoTrigger` and `OcoSide` for OCO rows. Open enums: `Exchange`, `Product`,
`OrderType`, `TransactionType`, `Validity`, `OrderStatus`, `GttAlertType`, `GttValidity`; closed: `StreamState`, `Buildup`.

## Greeks and analytics

`tradesmart::greeks` ([Option Greeks](greeks.md)): `black76`, `black_scholes`, `implied_volatility`,
`greeks_from_price`; `Model` (`Black76`, `Bsm`), `IvOptions`, `FromPriceOptions`; the records `Greeks` and
`OptionGreeks` (the result of the client's `option_greeks`); the constants `DEFAULT_RATE`, `DEFAULT_DIVIDEND_YIELD`,
`MIN_YEARS`, `NEAR_EXPIRY_YEARS`.

`tradesmart::analytics` ([Option-chain analytics](analytics.md)): `pcr`, `max_pain`, `classify_buildup`,
`buildup_from_snapshot`; `PcrBy` (`OpenInterest`, `Volume`; parses from `"oi"` / `"volume"`); `OptionChainSnapshot::pcr` and
`::max_pain`; the records `MaxPain` and `BuildupReading` (the result of the client's `buildup`), and `ChainRow` and
`OptionChainSnapshot` (also at the crate root; the result of the client's `option_chain_snapshot`).

## Errors

`Error` with the variants and predicates on the [Errors](errors.md) page; the payload types `ApiError`,
`ConfigurationError`, `FieldError`, `OrderStatusUnknownError`, `RateLimitError`, `RequestValidationError`,
`ResponseParseError`, `SubscriptionLimitError`, `TradeSmartError`, `TransportErrorInfo` and `ValueError`;
`RejectionKind`.

## Features

`blocking` (default): the blocking client and stream. `testing`: the offline broker, module `tradesmart::testing`
(`OfflineBroker`, with its clients, streams, ticks and drills; `Instrument`, `Drill`, `PlaceMode`, `OfflineOrder`,
`OfflineRequest`; the [Testing](testing.md) page). `cli`: the login command's implementation,
`tradesmart::cli::run(args, stdin, stdout, stderr, &Interrupt) -> i32` and `tradesmart::cli::Interrupt` (`new`,
`trigger`, `is_triggered`, `is_committing`, `claim_exit`, `claim_cancelled_line`); the `tradesmart` program of the `tradesmart-cli`
crate calls it (see [Login command](login.md)). Each command takes `--sandbox` to work in the sandbox ([The sandbox](sandbox.md)).

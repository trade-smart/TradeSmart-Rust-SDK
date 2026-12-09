//! Refusal texts and selection edges that the shared vectors do not pin.

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::contracts::{OptionContract, OptionSide, find_option, future_symbols, select_future};
use crate::instruments::parse::parse_script_master;
use crate::instruments::rows::RowIndex;
use crate::models::Exchange;

const HEADER: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,StrikePrice,TickSize,\n";

fn index(lines: &[&str]) -> RowIndex {
    let text = format!("{HEADER}{}\n", lines.join("\n"));
    RowIndex::build(parse_script_master(text.as_bytes(), &Exchange::Nfo).unwrap())
}

fn option(symbol: &str, expiry: &str) -> OptionContract {
    OptionContract {
        exchange: "NFO".into(),
        tradingsymbol: "SYNTHOPT1".into(),
        token: String::new(),
        symbol: symbol.into(),
        expiry: NaiveDate::parse_from_str(expiry, "%Y-%m-%d").unwrap(),
        option_type: OptionSide::Pe,
        strike: Decimal::ZERO,
        tick_size: None,
        lot_size: None,
    }
}

/// A one-row script master whose cells are the standard row with `edit` applied.
type CellEdit = dyn Fn(&mut Vec<String>);

fn edited(edit: &CellEdit) -> RowIndex {
    let mut cells: Vec<String> = "NFO,tok-1,65,SYNTH,SYNTHOPT1,26-NOV-2026,OPTIDX,CE,24000,0.05"
        .split(',')
        .map(str::to_owned)
        .collect();
    edit(&mut cells);
    index(&[&format!("{},", cells.join(","))])
}

#[test]
fn a_refusal_names_no_trading_symbol_token_or_cell() {
    let cases: [(&CellEdit, &str); 6] = [
        (&|c| c[7] = "XX".into(), "OptionType is not CE or PE"),
        (&|c| c[5] = "soon".into(), "unparseable Expiry"),
        (&|c| c[8] = "12abc".into(), "invalid StrikePrice"),
        (&|c| c[2] = "9e30".into(), "invalid LotSize"),
        (&|c| c[2] = "abc".into(), "invalid LotSize"),
        (&|c| c[3] = " ".into(), "missing Symbol"),
    ];
    for (edit, why) in cases {
        let err = find_option(&edited(edit), " synthopt1 ").unwrap_err();
        assert!(err.is_value());
        assert_eq!(
            err.to_string(),
            format!("malformed instrument row for the option: {why}")
        );
    }
    let rows = edited(&|_| {});
    assert_eq!(
        find_option(&rows, "OTHER").unwrap_err().to_string(),
        "option contract not found in the script master"
    );
    assert_eq!(
        find_option(&rows, "  ").unwrap_err().to_string(),
        "tradingsymbol is required"
    );
    let found = find_option(&rows, "synthopt1").unwrap();
    assert_eq!(found.lot_size, Some(65));
    assert_eq!(found.option_type, OptionSide::Ce);
}

/// A negative `LotSize` is read as it is (as Go reads it), a fraction truncated toward zero; only text that is not a
/// number, or a value beyond `i64`, is refused.
#[test]
fn a_negative_lot_size_is_accepted() {
    for (cell, want) in [
        ("-5", Some(-5)),
        ("-7.9", Some(-7)),
        ("0", Some(0)),
        (" 75 ", Some(75)),
        ("", None),
        ("-9223372036854775808", Some(i64::MIN)),
    ] {
        let found = find_option(&edited(&|c| c[2] = cell.into()), "SYNTHOPT1").unwrap();
        assert_eq!(found.lot_size, want, "{cell:?}");
    }
    let err = find_option(
        &edited(&|c| c[2] = "9223372036854775808".into()),
        "SYNTHOPT1",
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "malformed instrument row for the option: invalid LotSize"
    );
}

#[test]
fn a_put_is_read_as_a_put_and_a_missing_column_is_named() {
    let put = find_option(&edited(&|c| c[7] = " pe ".into()), "SYNTHOPT1").unwrap();
    assert_eq!(put.option_type, OptionSide::Pe);
    // A header without the strike column at all.
    let text = "Exchange,Symbol,TradingSymbol,Expiry,Instrument,OptionType,\nNFO,SYNTH,SYNTHOPT1,26-NOV-2026,OPTIDX,CE,\n";
    let rows = RowIndex::build(parse_script_master(text.as_bytes(), &Exchange::Nfo).unwrap());
    assert_eq!(
        find_option(&rows, "SYNTHOPT1").unwrap_err().to_string(),
        "malformed instrument row for the option: missing StrikePrice (or Strike)"
    );
}

#[test]
fn no_future_names_the_symbols_it_tried() {
    let rows = index(&[]);
    let err = select_future(&rows, &option(" synthopt ", "2026-11-26")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "no underlying future found for symbol SYNTHOPT (tried SYNTHOPT, SYNTHFUT)"
    );
    let err = select_future(&rows, &option("SYNTH", "2026-11-26")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "no underlying future found for symbol SYNTH"
    );
    let err = select_future(&rows, &option(" ", "2026-11-26")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "the option has a blank Symbol; cannot find its future"
    );
}

#[test]
fn the_fallback_symbol_needs_a_stem() {
    for (symbol, want) in [
        (" bsxopt ", vec!["BSXOPT", "BSXFUT"]),
        ("OPT", vec!["OPT"]),
        ("NIFTY", vec!["NIFTY"]),
        ("", vec![""]),
    ] {
        assert_eq!(future_symbols(symbol), want, "{symbol:?}");
    }
}

#[test]
fn the_nearest_later_future_and_first_of_equal_expiries_win() {
    let rows = index(&[
        "NFO,a,1,SYNTH,SYNTHFA,31-DEC-2026,FUTIDX,,0,0.05",
        "NFO,b,1,SYNTH,SYNTHFB,26-DEC-2026,FUTIDX,,0,0.05",
        "NFO,c,1,SYNTH,SYNTHFC,26-DEC-2026,FUTIDX,,0,0.05",
        "NFO,d,1,SYNTH,SYNTHFD,01-OCT-2026,FUTIDX,,0,0.05",
        "NFO,e,1,SYNTH,SYNTHFE,01-NOV-2026,FUTIDX,,0,0.05",
    ]);
    let later = select_future(&rows, &option("SYNTH", "2026-11-26")).unwrap();
    assert_eq!((later.token.as_str(), later.same_expiry), ("b", false));
    let latest = select_future(&rows, &option("SYNTH", "2027-03-01")).unwrap();
    assert_eq!(latest.tradingsymbol, "SYNTHFA");
    let earlier = index(&[
        "NFO,d,1,SYNTH,SYNTHFD,01-NOV-2026,FUTIDX,,0,0.05",
        "NFO,e,1,SYNTH,SYNTHFE,01-NOV-2026,FUTIDX,,0,0.05",
    ]);
    let got = select_future(&earlier, &option("SYNTH", "2026-12-01")).unwrap();
    assert_eq!(got.token, "d");
}

//! The response models in the protocol's encoding: an object of the model's contract field names (the Rust field
//! names are the contract's), each value encoded by [`Encode`], plus `raw` (the wire object as the SDK kept it). The
//! lists below name every public field of every generated model, in order; the compiler checks that each exists, and
//! a test checks them against the library's generated source, so none can be missed.

use crate::values::{Encode, Json};

/// Declares the encoding of each model from its field list, and the lists themselves (for the completeness test).
macro_rules! models {
    ($($model:ident { $($field:ident),* $(,)? })*) => {
        $(
            impl Encode for tradesmart::$model {
                fn encode(&self) -> Json {
                    let mut object = Json::object();
                    $( object.set(stringify!($field), self.$field.encode()); )*
                    object.set("raw", self.raw().encode());
                    object
                }
            }
        )*

        /// Every model's name with its field list.
        #[cfg(test)]
        pub(crate) const MODEL_FIELDS: &[(&str, &[&str])] = &[
            $( (stringify!($model), &[$(stringify!($field)),*]), )*
        ];
    };
}

models! {
    ProductInfo { product, s_prdt_ali, exch }
    UserDetails {
        user_id, account_id, uname, email, m_num, brkname, brnchid, uprev, access_type, exarr, orarr, prarr,
        request_time, stat,
    }
    HoldingInstrument {
        exchange, tradingsymbol, token, price_precision, tick_size, lot_size, last_price, cname, dname,
    }
    Holding {
        stat, instruments, holdqty, dpqty, npoadqty, brkcolqty, colqty, benqty, unplgdqty, btstqty, btstcolqty,
        usedqty, upldprc,
    }
    Limits {
        stat, request_time, account_id, product, seg, exchange, prfname, remarks_text, realized_pnl, cash, payin,
        payout, remarks_amt, cac_daycash, brkcollamt, unclearedcash, daycash, marginused, mtomcurper, cbu, csc,
        unmtom, marprt, span, expo, premium, varelm, grexpo, greexpo_d, scripbskmar, addscripbskmrg, brokerage,
        collateral, cash_coll, grcoll, turnoverlmt, pendordvallmt, aux_daycash, aux_brkcollamt, aux_unclearedcash,
        blk_amt,
    }
    Position {
        stat, request_time, exchange, tradingsymbol, token, user_id, account_id, product, s_prdt_ali,
        net_quantity, last_price, realized_pnl, price_precision, tick_size, lot_size, instname, dname, cname,
        daybuyqty, daysellqty, cfbuyqty, cfsellqty, openbuyqty, opensellqty, netavgprc, dayavgprc, daybuyavgprc,
        daysellavgprc, daybuyamt, daysellamt, cforgavgprc, cfbuyavgprc, cfsellavgprc, cfbuyamt, cfsellamt,
        totbuyamt, totsellamt, totbuyavgprc, totsellavgprc, bep, openbuyamt, opensellamt, openbuyavgprc,
        opensellavgprc, mult, prcftr, upldprc, netupldprc,
    }
    Order {
        stat, exchange, tradingsymbol, user_id, account_id, order_id, price, quantity, market_protection, product,
        s_prdt_ali, status, transaction_type, order_type, filled_quantity, average_price, reject_reason,
        exchange_order_id, cancelqty, tag, disclosed_quantity, trigger_price, validity, book_profit_price,
        book_loss_price, trail_price, amo, price_precision, tick_size, lot_size, token, norentm, ordenttm, exch_tm,
        sno_number, sno_fillid, prcftr, mult, dname, cname, kidid, rejby, src_uid, ipaddr, instname, ordersource,
        symname, rprc, brnchid, c, st_intrn, algo_id, rqty, ui_dev_code, parent_id,
    }
    OrderHistoryEntry {
        stat, exchange, tradingsymbol, user_id, account_id, order_id, price, quantity, market_protection, product,
        s_prdt_ali, status, transaction_type, order_type, filled_quantity, average_price, reject_reason,
        exchange_order_id, cancelqty, tag, disclosed_quantity, trigger_price, validity, book_profit_price,
        book_loss_price, trail_price, amo, price_precision, tick_size, lot_size, token, norentm, ordenttm, exch_tm,
        sno_number, sno_fillid, prcftr, mult, dname, cname, kidid, rejby, src_uid, ipaddr, instname, ordersource,
        symname, rprc, brnchid, c, st_intrn, algo_id, rqty, ui_dev_code, parent_id, pan, rpt, introp_exch,
    }
    Trade {
        stat, user_id, account_id, exchange, tradingsymbol, order_id, quantity, product, s_prdt_ali,
        transaction_type, order_type, filled_quantity, average_price, exchange_order_id, tag, validity,
        price_precision, tick_size, lot_size, cst_frm, fltm, flid, flqty, flprc, ordersource, token, norentm,
        exch_tm, snoordt, sno_number, price, mult,
    }
    OrderMargin { stat, request_time, remarks, cash, marginused, ordermargin, marginusedprev }
    OrderAck { stat, order_id, display_message, request_time }
    OcoTrigger { var_name, trigger_value }
    OcoLegRow {
        transaction_type, order_type, quantity, price, trigger_price, product, account_id, ordersource, tag,
    }
    Gtt {
        stat, alert_id, alert_type, trigger_value, alert_validity, exchange, tradingsymbol, token, tag,
        transaction_type, order_type, product, s_prdt_ali, validity, account_id, quantity, price, trigger_price,
        price_precision, lot_size, ordersource, oco_first, oco_second, oco_triggers,
    }
    TriggeredGtt {
        stat, alert_id, alert_type, trigger_value, alert_validity, exchange, tradingsymbol, token, tag,
        transaction_type, order_type, product, s_prdt_ali, validity, account_id, quantity, price, trigger_price,
        price_precision, lot_size, ordersource, oco_first, oco_second, oco_triggers, norentm, sms_flag,
        email_flag, push_flag,
    }
    ScripMatch {
        exchange, tradingsymbol, token, price_precision, tick_size, lot_size, weekly, nontrd, dname, cname, optt,
        instname, symname, seg, exd,
    }
    Quote {
        stat, request_time, exchange, tradingsymbol, token, price_precision, lot_size, tick_size, mult, sptprc,
        feed_time, last_price, uc, lc, ulpp, llpp, wk52_h, wk52_l, open_interest, toi, strprc, cname, symname, seg,
        exd, instname, optt, isin, prcftr_d, nav, open, close, high, low, volume, average_trade_price, ltq, ltt,
        ltd, tbq, tsq, bp1, bp2, bp3, bp4, bp5, sp1, sp2, sp3, sp4, sp5, bq1, bq2, bq3, bq4, bq5, sq1, sq2, sq3,
        sq4, sq5, bo1, bo2, bo3, bo4, bo5, so1, so2, so3, so4, so5, und_exch, und_tk, ord_msg, scrip_base_prc,
        issuecap, e_date, cutof_all,
    }
    SecurityInfo {
        stat, request_time, exchange, tradingsymbol, token, cname, symname, seg, exd, instname, strprc, optt, isin,
        tick_size, lot_size, price_precision, mult, gp_nd, prcunt, prcqqty, trdunt, delunt, frzqty, gsmind,
        elmbmrg, elmsmrg, addbmrg, addsmrg, splbmrg, splsmrg, delmrg, tenmrg, tenstrd, tenendd, exestrd, exeendd,
        mkt_t, issue_d, listing_d, last_trd_d, elmmrg, varmrg, expmrg, prcftr_d, prcftr, weekly, nontrd, dname, uc,
        lc, ord_msg, exptime,
    }
    OptionContract {
        exchange, tradingsymbol, token, option_type, strike_price, price_precision, tick_size, lot_size, instname,
        cname, dname,
    }
    Candle { stat, time, ssboe, into, inth, intl, intc, intvwap, intv, volume, intoi, open_interest }
    DailyCandle { stat, time, ssboe, into, inth, intl, intc, intv }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::MODEL_FIELDS;

    /// Every `pub struct` of the generated models with its `pub` fields, read from the library's source.
    fn generated() -> Vec<(String, Vec<String>)> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../tradesmart/src/models/models_gen.rs");
        let text = std::fs::read_to_string(path).unwrap();
        let mut models: Vec<(String, Vec<String>)> = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("pub struct ") {
                let name = rest.split([' ', '{']).next().unwrap().to_owned();
                models.push((name, Vec::new()));
            } else if let Some(rest) = line.strip_prefix("    pub ") {
                if let Some((field, _)) = rest.split_once(':') {
                    if !field.contains('(') {
                        models.last_mut().unwrap().1.push(field.trim().to_owned());
                    }
                }
            }
        }
        models
    }

    #[test]
    fn every_model_and_every_field_is_encoded() {
        let ours: Vec<(String, Vec<String>)> = MODEL_FIELDS
            .iter()
            .map(|(name, fields)| {
                (
                    (*name).to_owned(),
                    fields.iter().map(|f| (*f).to_owned()).collect(),
                )
            })
            .collect();
        let theirs = generated();
        assert!(theirs.len() >= 20, "{theirs:?}");
        assert_eq!(ours, theirs);
    }
}

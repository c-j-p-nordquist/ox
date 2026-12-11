//! Nasdaq public quote API: real-time last trade including pre- and post-market (one symbol per
//! request), next earnings dates, and delayed option chains (bid/ask/last/volume/open interest,
//! no IV or Greeks: `analytics::enrich` derives those). Unofficial and keyless. Chains cover
//! stocks, ETFs and NDX, not CBOE-only indices such as SPX; used as the fallback after CBOE.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use chrono::{NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::America::New_York;
use serde::Deserialize;

use super::{is_index, ChainSource, Earnings, EventSource, QuoteSource};
use crate::analytics::market::{Freshness, Session};
use crate::model::{parse_occ, ChainSnapshot, OptionContract, Quote, Right};

const BASE: &str = "https://api.nasdaq.com/api";

pub struct Nasdaq {
    http: reqwest::Client,
}

impl Nasdaq {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<Option<T>> {
        let env: Envelope<T> = self
            .http
            .get(url)
            .header("Accept", "application/json")
            .send()
            .await
            .context("requesting Nasdaq")?
            .json()
            .await
            .context("decoding Nasdaq")?;
        Ok(env.data)
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: Option<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    symbol: Option<String>,
    market_status: Option<String>,
    primary_data: Primary,
    /// The last regular-session trade while the primary data is pre- or post-market.
    #[serde(default)]
    secondary_data: Option<Primary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Primary {
    last_sale_price: Option<String>,
    net_change: Option<String>,
    last_trade_timestamp: Option<String>,
    #[serde(default)]
    is_real_time: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EarningsData {
    report_text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Surprise {
    earnings_surprise_table: Option<SurpriseTable>,
}

#[derive(Deserialize)]
struct SurpriseTable {
    #[serde(default)]
    rows: Vec<SurpriseRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SurpriseRow {
    date_reported: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChainData {
    /// "LAST TRADE: $649.37 (AS OF DEC 11, 2026)" or "LATEST INDEX VALUE: 25,980.12 (AS OF ...)":
    /// the last regular-session price, which the option quotes go with.
    last_trade: Option<String>,
    table: Option<ChainTable>,
}

#[derive(Deserialize)]
struct ChainTable {
    #[serde(default)]
    rows: Vec<ChainRow>,
}

/// One strike of one expiry: call and put side by side.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChainRow {
    #[serde(rename = "c_Last")]
    c_last: Option<String>,
    #[serde(rename = "c_Bid")]
    c_bid: Option<String>,
    #[serde(rename = "c_Ask")]
    c_ask: Option<String>,
    #[serde(rename = "c_Volume")]
    c_volume: Option<String>,
    #[serde(rename = "c_Openinterest")]
    c_open_interest: Option<String>,
    #[serde(rename = "p_Last")]
    p_last: Option<String>,
    #[serde(rename = "p_Bid")]
    p_bid: Option<String>,
    #[serde(rename = "p_Ask")]
    p_ask: Option<String>,
    #[serde(rename = "p_Volume")]
    p_volume: Option<String>,
    #[serde(rename = "p_Openinterest")]
    p_open_interest: Option<String>,
    /// ".../call-put-options/meta--261211c00100000": the call's OCC symbol, root padded with '-'.
    /// Expiry-group header rows have none.
    #[serde(rename = "drillDownURL")]
    drill_down_url: Option<String>,
}

/// The call's OCC symbol from a row's drill-down link, e.g. `META261211C00100000`.
fn call_occ(url: &str) -> Option<String> {
    let last = url.rsplit('/').next()?;
    let root = last.split('-').next().filter(|r| !r.is_empty())?;
    let tail = last.rsplit('-').next().filter(|t| t.len() == 15)?;
    Some(format!("{root}{tail}").to_ascii_uppercase())
}

/// The price in "LAST TRADE: $649.37 (AS OF DEC 11, 2026)".
fn last_trade_price(text: &str) -> Option<f64> {
    let (_, rest) = text.split_once(':')?;
    let price = rest.split('(').next()?;
    num(&Some(price.to_string()))
}

/// A Nasdaq option-chain response. `spot` and `prev_close` come from the quote endpoint when
/// known; otherwise the chain's own last regular price stands in for both.
pub fn parse_chain(
    underlying: &str,
    body: &[u8],
    spot: Option<f64>,
    prev_close: Option<f64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<ChainSnapshot> {
    let env: Envelope<ChainData> = serde_json::from_slice(body).context("decoding Nasdaq chain")?;
    let d = env.data.with_context(|| format!("Nasdaq has no option chain for {underlying}"))?;
    let close = d.last_trade.as_deref().and_then(last_trade_price).filter(|p| *p > 0.0);
    let spot = spot.or(close).context("Nasdaq chain has no underlying price")?;
    let mut contracts = Vec::new();
    for row in d.table.map(|t| t.rows).unwrap_or_default() {
        let Some(call) = row.drill_down_url.as_deref().and_then(call_occ) else { continue };
        let Some((root, expiry, _, strike)) = parse_occ(&call) else { continue };
        let put = format!("{}P{}", &call[..call.len() - 9], &call[call.len() - 8..]);
        let sides = [
            (call, Right::Call, &row.c_bid, &row.c_ask, &row.c_last, &row.c_volume, &row.c_open_interest),
            (put, Right::Put, &row.p_bid, &row.p_ask, &row.p_last, &row.p_volume, &row.p_open_interest),
        ];
        for (symbol, right, bid, ask, last, volume, oi) in sides {
            let (bid, ask, last) = (num(bid), num(ask), num(last));
            let oi = num(oi);
            // "--" everywhere: no listed contract on this side.
            if bid.is_none() && ask.is_none() && last.is_none() && oi.is_none() {
                continue;
            }
            contracts.push(OptionContract {
                symbol,
                root: root.clone(),
                expiry,
                right,
                strike,
                bid: bid.unwrap_or(0.0),
                ask: ask.unwrap_or(0.0),
                last: last.unwrap_or(0.0),
                iv: 0.0,
                delta: 0.0,
                gamma: 0.0,
                theta: 0.0,
                vega: 0.0,
                open_interest: oi.unwrap_or(0.0),
                volume: num(volume).unwrap_or(0.0),
                prev_close: 0.0,
            });
        }
    }
    if contracts.is_empty() {
        bail!("Nasdaq has no option chain for {underlying}");
    }
    let as_of = now.timestamp();
    Ok(ChainSnapshot {
        underlying: underlying.to_string(),
        spot,
        prev_close: prev_close.unwrap_or(close.unwrap_or(spot)),
        iv30: None,
        as_of,
        source: "nasdaq".into(),
        delayed: true,
        freshness: Freshness::assess(as_of, now),
        regular_close: close,
        contracts,
    })
}

/// Next report estimated from past report dates (newest first): the same quarter a year on
/// (52 weeks after the report four quarters back), else the last report plus the median gap.
fn estimate_next(reported: &[NaiveDate], today: NaiveDate) -> Option<NaiveDate> {
    let mut d: Vec<NaiveDate> = reported.to_vec();
    d.sort_by(|a, b| b.cmp(a));
    let last = *d.first()?;
    let year_on = d.get(3).map(|x| *x + chrono::Duration::weeks(52)).filter(|x| *x > last + chrono::Duration::days(45));
    let mut gaps: Vec<i64> = d.windows(2).map(|w| (w[0] - w[1]).num_days()).collect();
    gaps.sort();
    let gap = gaps.get(gaps.len() / 2).copied().unwrap_or(91);
    let next = year_on.unwrap_or(last + chrono::Duration::days(gap));
    (next >= today).then_some(next)
}

fn num(s: &Option<String>) -> Option<f64> {
    let t: String = s.as_deref()?.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
    t.parse().ok()
}

fn session(status: Option<&str>) -> Option<Session> {
    match status?.to_ascii_lowercase().as_str() {
        s if s.contains("pre") => Some(Session::Pre),
        s if s.contains("after") || s.contains("post") => Some(Session::Post),
        s if s.contains("open") => Some(Session::Regular),
        s if s.contains("closed") => Some(Session::Closed),
        _ => None,
    }
}

/// "Sep 28, 2026 7:35 AM ET" (possibly prefixed with "Closed at ").
fn trade_time(s: Option<&str>) -> Option<i64> {
    let s = s?.trim_start_matches("Closed at ").trim_end_matches(" ET").trim();
    let t = NaiveDateTime::parse_from_str(s, "%b %d, %Y %I:%M %p").ok()?;
    New_York.from_local_datetime(&t).earliest().map(|d| d.timestamp())
}

/// First `MM/DD/YYYY` in the text.
fn first_date(text: &str) -> Option<NaiveDate> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_digit() && c != '/'))
        .find_map(|w| NaiveDate::parse_from_str(w, "%m/%d/%Y").ok())
}

#[async_trait]
impl QuoteSource for Nasdaq {
    fn name(&self) -> &'static str {
        "nasdaq"
    }

    async fn quote(&self, symbol: &str) -> Result<Quote> {
        let sym = symbol.to_ascii_uppercase();
        for class in ["stocks", "etf"] {
            let url = format!("{BASE}/quote/{sym}/info?assetclass={class}");
            let Some(info) = self.get::<Info>(&url).await? else { continue };
            let p = &info.primary_data;
            let Some(last) = num(&p.last_sale_price) else { continue };
            let change = num(&p.net_change).unwrap_or(0.0);
            let prev = last - change;
            return Ok(Quote {
                symbol: info.symbol.unwrap_or(sym.clone()).to_ascii_uppercase(),
                last,
                prev_close: prev,
                change,
                change_pct: if prev > 0.0 { change / prev * 100.0 } else { 0.0 },
                high: None,
                low: None,
                volume: None,
                time: trade_time(p.last_trade_timestamp.as_deref()).unwrap_or_else(|| chrono::Utc::now().timestamp()),
                delayed: !p.is_real_time,
                source: "nasdaq".into(),
                session: session(info.market_status.as_deref()),
            });
        }
        bail!("Nasdaq has no quote for {sym}")
    }
}

#[async_trait]
impl ChainSource for Nasdaq {
    fn name(&self) -> &'static str {
        "nasdaq"
    }

    async fn chain(&self, symbol: &str) -> Result<ChainSnapshot> {
        let sym = symbol.to_ascii_uppercase();
        let classes: &[&str] = if is_index(&sym) { &["index"] } else { &["stocks", "etf"] };
        for class in classes {
            let url = format!(
                "{BASE}/quote/{sym}/option-chain?assetclass={class}&fromdate=all&todate=undefined\
                 &excode=oprac&callput=callput&money=all&type=all&limit=100000"
            );
            let resp = self.http.get(&url).header("Accept", "application/json").send().await;
            let body = resp.context("requesting Nasdaq chain")?.error_for_status()?.bytes().await?;
            // An unknown symbol for this asset class comes back as `"data": null`.
            if serde_json::from_slice::<Envelope<serde_json::Value>>(&body).map_or(true, |e| e.data.is_none()) {
                continue;
            }
            // The quote gives the live price and the previous regular close; the chain alone
            // knows only the last regular close.
            let (spot, prev) = match self.get::<Info>(&format!("{BASE}/quote/{sym}/info?assetclass={class}")).await {
                Ok(Some(info)) => {
                    let regular = info.secondary_data.as_ref().unwrap_or(&info.primary_data);
                    let prev = num(&regular.last_sale_price).zip(num(&regular.net_change)).map(|(l, c)| l - c);
                    (num(&info.primary_data.last_sale_price), prev)
                }
                _ => (None, None),
            };
            let now = chrono::Utc::now();
            return tokio::task::spawn_blocking(move || parse_chain(&sym, &body, spot, prev, now)).await?;
        }
        bail!("Nasdaq has no option chain for {sym}")
    }
}

#[async_trait]
impl EventSource for Nasdaq {
    fn name(&self) -> &'static str {
        "nasdaq"
    }

    async fn next_earnings(&self, symbol: &str) -> Result<Option<Earnings>> {
        let sym = symbol.to_ascii_uppercase();
        let Some(d) = self.get::<EarningsData>(&format!("{BASE}/analyst/{sym}/earnings-date")).await? else {
            return Ok(None); // ETFs and indices have no earnings
        };
        let text = d.report_text.unwrap_or_default();
        let vendor = first_date(&text).map(|date| (date, text.contains("estimated")));
        let mut past: Vec<NaiveDate> =
            match self.get::<Surprise>(&format!("{BASE}/company/{sym}/earnings-surprise")).await {
                Ok(Some(h)) => h
                    .earnings_surprise_table
                    .map(|t| t.rows)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|r| NaiveDate::parse_from_str(r.date_reported.as_deref()?, "%m/%d/%Y").ok())
                    .collect(),
                _ => Vec::new(),
            };
        past.sort_by(|a, b| b.cmp(a));
        let today = chrono::Utc::now().with_timezone(&New_York).date_naive();
        let from_history = estimate_next(&past, today);
        let (date, estimated) = match (vendor, from_history) {
            (Some((v, false)), _) => (v, false),
            // The vendor's own estimate runs late for companies that report early (Zacks put
            // GOOG and META a week after their usual week); the earlier one is the safer bound.
            (Some((v, true)), Some(h)) => (v.min(h), true),
            (Some((v, true)), None) => (v, true),
            // Right after a report the vendor often has no next date yet.
            (None, Some(h)) => (h, true),
            (None, None) => return Ok(None),
        };
        Ok(Some(Earnings { symbol: sym, date, estimated, past }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chain() {
        // Trimmed from a real response (11 Dec 2026): header row, a strike with both sides, a
        // strike whose put side is empty, and an index with a comma in its price.
        let body = br#"{"data":{"totalRecord":3,"lastTrade":"LAST TRADE: $649.37 (AS OF DEC 11, 2026)","table":{"asOf":null,
            "rows":[{"expirygroup":"December 11, 2026","expiryDate":null,"c_Last":null,"c_Bid":null,"c_Ask":null,"c_Volume":null,
              "c_Openinterest":null,"strike":null,"p_Last":null,"p_Bid":null,"p_Ask":null,"p_Volume":null,"p_Openinterest":null,"drillDownURL":null},
             {"expirygroup":"","expiryDate":"Dec 11","c_Last":"566.05","c_Change":"21.44","c_Bid":"547.40","c_Ask":"551.00","c_Volume":"2",
              "c_Openinterest":"3","strike":"100.00","p_Last":"0.01","p_Bid":"--","p_Ask":"0.01","p_Volume":"1","p_Openinterest":"1,202",
              "drillDownURL":"/market-activity/stocks/meta/option-chain/call-put-options/meta--261211c00100000"},
             {"expirygroup":"","expiryDate":"Dec 11","c_Last":"--","c_Bid":"2.10","c_Ask":"2.30","c_Volume":"--","c_Openinterest":"40",
              "strike":"652.50","p_Last":"--","p_Bid":"--","p_Ask":"--","p_Volume":"--","p_Openinterest":"--",
              "drillDownURL":"/market-activity/stocks/meta/option-chain/call-put-options/meta--261211c00652500"}]}},
            "message":null,"status":{"rCode":200}}"#;
        let now = chrono::Utc::now();
        let c = parse_chain("META", body, Some(638.41), Some(651.17), now).unwrap();
        assert_eq!((c.spot, c.prev_close, c.regular_close), (638.41, 651.17, Some(649.37)));
        assert_eq!(c.source, "nasdaq");
        assert_eq!(c.contracts.len(), 3);
        let put = &c.contracts[1];
        assert_eq!(put.symbol, "META261211P00100000");
        assert_eq!((put.right, put.strike, put.bid, put.ask, put.open_interest), (Right::Put, 100.0, 0.0, 0.01, 1202.0));
        assert_eq!(put.expiry, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
        assert_eq!(c.contracts[2].symbol, "META261211C00652500");
        assert_eq!(c.contracts[2].strike, 652.5);
        // Without a quote, the chain's last regular price stands in.
        let c = parse_chain("META", body, None, None, now).unwrap();
        assert_eq!((c.spot, c.prev_close), (649.37, 649.37));

        assert_eq!(last_trade_price("LATEST INDEX VALUE: 25,980.12 (AS OF DEC 10, 2026)"), Some(25980.12));
        assert!(parse_chain("SPX", br#"{"data":null,"status":{"rCode":400}}"#, None, None, now).is_err());
    }

    #[test]
    fn parses_fields() {
        assert_eq!(num(&Some("$1,227.23".into())), Some(1227.23));
        assert_eq!(num(&Some("-3.5095".into())), Some(-3.5095));
        assert_eq!(session(Some("Pre-Market")), Some(Session::Pre));
        assert_eq!(session(Some("After-Hours")), Some(Session::Post));
        assert!(trade_time(Some("Sep 28, 2026 7:35 AM ET")).is_some());
        assert!(trade_time(Some("Closed at Sep 25, 2026 4:00 PM ET")).is_some());
        assert_eq!(
            first_date("is estimated to report earnings on  10/28/2026. The upcoming"),
            NaiveDate::from_ymd_opt(2026, 10, 28)
        );
    }

    #[test]
    fn estimates_next_report_from_history() {
        let d = |m, day, y| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        // MU: reported 9/30 last; the same quarter a year earlier was 12/17/2025.
        let past = [d(9, 30, 2026), d(6, 24, 2026), d(3, 18, 2026), d(12, 17, 2025)];
        assert_eq!(estimate_next(&past, d(10, 3, 2026)), Some(d(12, 16, 2026)));
        // Fewer than four reports: last plus the median gap.
        assert_eq!(estimate_next(&past[..2], d(10, 3, 2026)), Some(d(9, 30, 2026) + chrono::Duration::days(98)));
        assert_eq!(estimate_next(&[], d(10, 3, 2026)), None);
    }
}

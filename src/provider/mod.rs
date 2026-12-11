//! Data sources. Each capability is a separate trait so different providers can be mixed:
//! e.g. free CBOE chains with a real-time quote feed. Add a provider by implementing the
//! traits it supports and registering it in [`build`].

pub mod cboe;
pub mod nasdaq;
pub mod yahoo;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::model::{Bar, ChainSnapshot, Quote, Timeframe};

#[async_trait]
pub trait ChainSource: Send + Sync {
    fn name(&self) -> &'static str;
    async fn chain(&self, symbol: &str) -> Result<ChainSnapshot>;
}

#[async_trait]
pub trait BarSource: Send + Sync {
    fn name(&self) -> &'static str;
    async fn bars(&self, symbol: &str, tf: Timeframe) -> Result<Vec<Bar>>;
}

#[async_trait]
pub trait QuoteSource: Send + Sync {
    fn name(&self) -> &'static str;
    async fn quote(&self, symbol: &str) -> Result<Quote>;

    /// Many quotes at once. Providers with a batch endpoint override this; symbols that
    /// fail are left out.
    async fn quotes(&self, symbols: &[String]) -> Result<Vec<Quote>> {
        let mut out = Vec::with_capacity(symbols.len());
        for s in symbols {
            if let Ok(q) = self.quote(s).await {
                out.push(q);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Earnings {
    pub symbol: String,
    pub date: NaiveDate,
    /// Projected from past reporting dates rather than announced.
    pub estimated: bool,
    /// Past report dates the source knows, newest first (usually the last four quarters).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past: Vec<NaiveDate>,
}

#[async_trait]
pub trait EventSource: Send + Sync {
    fn name(&self) -> &'static str;
    /// Next earnings date, or `None` for instruments without earnings (ETFs, indices).
    async fn next_earnings(&self, symbol: &str) -> Result<Option<Earnings>>;
}

pub struct Sources {
    pub chains: Arc<dyn ChainSource>,
    pub bars: Arc<dyn BarSource>,
    pub quotes: Arc<dyn QuoteSource>,
    /// Real-time single-symbol quotes for the symbol in focus.
    pub live: Option<Arc<dyn QuoteSource>>,
    pub events: Option<Arc<dyn EventSource>>,
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) ox/0.1")
        .gzip(true)
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(90))
        .build()
        .expect("http client")
}

pub fn build(p: &crate::config::Providers) -> Result<Sources> {
    let (chains, bars, quotes) = (p.chains.as_str(), p.bars.as_str(), p.quotes.as_str());
    let http = http_client();
    let yahoo = Arc::new(yahoo::Yahoo::new(http.clone()));
    let nasdaq = Arc::new(nasdaq::Nasdaq::new(http.clone()));
    let cboe = Arc::new(cboe::Cboe::new(http));
    // A comma-separated list is tried in order: each later source covers for a failed one.
    let mut chain_sources: Vec<Arc<dyn ChainSource>> = Vec::new();
    for name in chains.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        chain_sources.push(match name {
            "cboe" => cboe.clone(),
            "nasdaq" => nasdaq.clone(),
            other => bail!("unknown chain provider {other:?} (available: cboe, nasdaq)"),
        });
    }
    let chains: Arc<dyn ChainSource> = match chain_sources.len() {
        0 => bail!("no chain provider configured"),
        1 => chain_sources.remove(0),
        _ => Arc::new(Fallback::new(chain_sources)),
    };
    let bars: Arc<dyn BarSource> = match bars {
        "yahoo" => yahoo.clone(),
        other => bail!("unknown bar provider {other:?} (available: yahoo)"),
    };
    let quotes: Arc<dyn QuoteSource> = match quotes {
        "yahoo" => yahoo,
        other => bail!("unknown quote provider {other:?} (available: yahoo)"),
    };
    let live: Option<Arc<dyn QuoteSource>> = match p.live_quotes.as_str() {
        "nasdaq" => Some(nasdaq.clone()),
        "none" | "" => None,
        other => bail!("unknown live quote provider {other:?} (available: nasdaq, none)"),
    };
    let events: Option<Arc<dyn EventSource>> = match p.events.as_str() {
        "nasdaq" => Some(nasdaq),
        "none" | "" => None,
        other => bail!("unknown events provider {other:?} (available: nasdaq, none)"),
    };
    Ok(Sources { chains, bars, quotes, live, events })
}

/// A provider refused us outright (e.g. HTTP 403 from a firewall) rather than lacking the
/// symbol: every symbol will fail the same way, so a [`Fallback`] stops asking it for a while.
#[derive(Debug)]
pub struct Blocked(pub String);

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Blocked {}

/// Chain sources tried in order until one answers.
pub struct Fallback {
    sources: Vec<Arc<dyn ChainSource>>,
    name: &'static str,
    /// Per source: skip it until then, after it reported [`Blocked`].
    blocked_until: std::sync::Mutex<Vec<Option<std::time::Instant>>>,
}

impl Fallback {
    const BLOCKED_PAUSE: Duration = Duration::from_secs(30 * 60);

    pub fn new(sources: Vec<Arc<dyn ChainSource>>) -> Self {
        let name = sources.iter().map(|s| s.name()).collect::<Vec<_>>().join(",");
        let n = sources.len();
        // Built once per process, so leaking the joined name is fine.
        Self { sources, name: Box::leak(name.into_boxed_str()), blocked_until: std::sync::Mutex::new(vec![None; n]) }
    }
}

#[async_trait]
impl ChainSource for Fallback {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn chain(&self, symbol: &str) -> Result<ChainSnapshot> {
        let mut errors = Vec::new();
        for (i, src) in self.sources.iter().enumerate() {
            let paused = self.blocked_until.lock().unwrap()[i].is_some_and(|t| t > std::time::Instant::now());
            if paused {
                errors.push(format!("{}: skipped, it blocked us recently", src.name()));
                continue;
            }
            match src.chain(symbol).await {
                Ok(c) => return Ok(c),
                Err(e) => {
                    if e.downcast_ref::<Blocked>().is_some() {
                        self.blocked_until.lock().unwrap()[i] = Some(std::time::Instant::now() + Self::BLOCKED_PAUSE);
                    }
                    // Rate limits must reach the engine's retry, not be papered over.
                    if format!("{e:#}").contains("429") && i + 1 == self.sources.len() {
                        return Err(e);
                    }
                    errors.push(format!("{}: {e:#}", src.name()));
                }
            }
        }
        bail!("no option chain for {}: {}", symbol.to_ascii_uppercase(), errors.join("; "))
    }
}

/// Indices are namespaced differently by each provider.
pub fn is_index(symbol: &str) -> bool {
    matches!(symbol, "SPX" | "NDX" | "RUT" | "VIX" | "XSP" | "DJX" | "OEX" | "XEO")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Fake {
        name: &'static str,
        blocked: bool,
        calls: AtomicU32,
    }

    #[async_trait]
    impl ChainSource for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn chain(&self, symbol: &str) -> Result<ChainSnapshot> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.blocked {
                return Err(Blocked(format!("{} blocks us", self.name)).into());
            }
            let now = chrono::Utc::now();
            Ok(ChainSnapshot {
                underlying: symbol.into(),
                spot: 100.0,
                prev_close: 100.0,
                iv30: None,
                as_of: now.timestamp(),
                source: self.name.into(),
                delayed: true,
                freshness: crate::analytics::market::Freshness::assess(now.timestamp(), now),
                regular_close: None,
                contracts: vec![],
            })
        }
    }

    #[tokio::test]
    async fn fallback_skips_a_blocking_source() {
        let a = Arc::new(Fake { name: "a", blocked: true, calls: AtomicU32::new(0) });
        let b = Arc::new(Fake { name: "b", blocked: false, calls: AtomicU32::new(0) });
        let f = Fallback::new(vec![a.clone(), b.clone()]);
        assert_eq!(f.name(), "a,b");
        assert_eq!(f.chain("META").await.unwrap().source, "b");
        assert_eq!(f.chain("SPY").await.unwrap().source, "b");
        // Blocked once, then left alone instead of asked for every symbol.
        assert_eq!(a.calls.load(Ordering::SeqCst), 1);
        assert_eq!(b.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn chain_provider_lists() {
        let mut p = crate::config::Providers::default();
        assert_eq!(build(&p).unwrap().chains.name(), "cboe,nasdaq");
        p.chains = "nasdaq".into();
        assert_eq!(build(&p).unwrap().chains.name(), "nasdaq");
        p.chains = "cboe,bogus".into();
        assert!(build(&p).is_err());
    }
}

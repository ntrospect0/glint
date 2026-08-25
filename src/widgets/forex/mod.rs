// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 ntrospect0

//! Forex widget — mirrors the Stocks widget's shape but for currency
//! pairs. One configured **primary** currency (e.g. USD), an ordered
//! list of **quote** currencies (EUR, GBP, JPY, …), and an editable
//! **amount** (defaults to the primary currency's canonical unit; USD
//! = 1, JPY = 100, KRW = 1000, …). The list shows what `amount` of
//! primary equals in each quote currency; the selected row drives a
//! historical chart (1D / 1W / … / 10Y) and a stats panel.
//!
//! Data source: Yahoo Finance via `forex::provider::YahooForexProvider`
//! using `{BASE}{QUOTE}=X` symbol convention. No API key required.
//! Same cache-and-fallback pattern as Stocks: each period's full
//! `HashMap<symbol, ForexQuote>` snapshot is persisted under a
//! `quotes-<period>` cache key and replayed at construction so the
//! widget paints prior rates instantly and survives transient fetch
//! failures with the last-known data.
//!
//! Interactions:
//!   - ↑ / ↓ / j / k        — move selection through the list
//!   - ← / → / h / l        — cycle graph period
//!   - 1–9                  — jump directly to a period
//!   - e (or click amount)  — edit the amount inline; Enter commits, Esc cancels
//!   - c                    — reset amount to the canonical unit for the current primary
//!   - r                    — force refresh
//!   - x                    — clear `:fx <code>` transient lookup
//!   - y (or click 📋)      — yank selected row's value to clipboard via OSC 52
//!   - click ↔              — swap that currency to primary (amount converts; old primary becomes selected)
//!   - click row code       — select that row
//!   - Enter                — open the selected pair on Yahoo Finance
//!   - :fx <code>           — switch the primary currency to <code>

pub mod provider;

use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};
use serde::Deserialize;

use crate::cache::ScopedCache;
use crate::market_data::{quotes_cache_key, Period};
use crate::theme::{ColorScheme, Theme};
use crate::ui::chart::annotations::{
    is_leap_year, period_annotations, rolling_year_month_labels, str_labels,
};
use crate::ui::chart::axes::{
    draw_reference_line, draw_vertical_guide, label_rows, lay_out_x_axis_labels,
    lay_out_x_axis_labels_at_cols,
};
use crate::ui::chart::braille;
use crate::ui::status::{live_value, TimedFeedback};
use crate::ui::{apply_title_row, MetadataEmphasis};

use super::{AppContext, EventResult, Widget};

use provider::{ForexQuote, YahooForexProvider};

// ─────────────────────────────────────────────────────────────────────
// Configuration
// ─────────────────────────────────────────────────────────────────────

/// Loaded from `~/.config/glint/forex.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct ForexConfig {
    /// ISO-4217 code of the primary currency. All list rows show how
    /// much `amount` of this currency is worth in their respective
    /// quote currencies.
    #[serde(default = "default_primary")]
    pub primary: String,

    /// Quote currencies, in display order. The primary currency is
    /// surfaced as a row too (marked with ★) so the user can swap with
    /// a single click without reaching for the config.
    #[serde(default = "default_watchlist")]
    pub watchlist: Vec<String>,

    /// Crypto tickers, in display order. Always rendered in a
    /// separate `── Crypto ──` section below the fiat watchlist.
    /// Empty by default — bring your own if you want crypto rows.
    /// Codes here implicitly opt into Yahoo's hyphenated `BTC-USD`
    /// symbol format regardless of whether they appear in the
    /// provider's built-in `CRYPTO_CODES` set.
    #[serde(default = "default_crypto_watchlist")]
    pub crypto_watchlist: Vec<String>,

    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,

    #[serde(default)]
    pub default_period: Period,

    /// Optional `{base}{quote}` template for the Enter-key external
    /// jump. Defaults to Yahoo Finance's quote page when unset.
    #[serde(default)]
    pub jump_url_template: Option<String>,

    /// Per-currency overrides for the canonical "1.00 of X" display
    /// unit. JPY = 100, KRW = 1000, etc. Falls back to the built-in
    /// `default_canonical_unit` map then to 1.0 if missing.
    #[serde(default)]
    pub canonical_units: HashMap<String, f64>,

    /// Faint dashed range-high/low lines on non-Day periods.
    #[serde(default = "default_graph_high_low_lines")]
    pub graph_high_low_lines: bool,

    /// Per-widget theme overrides layered on the app theme.
    #[serde(default)]
    pub colors: ColorScheme,

    /// `Shift+<letter>` focus shortcuts; defaults to `['f','o','r','e','x']`.
    #[serde(default)]
    pub shortcuts: Vec<char>,
}

fn default_primary() -> String {
    "USD".into()
}

fn default_watchlist() -> Vec<String> {
    vec![
        "EUR".into(),
        "GBP".into(),
        "JPY".into(),
        "CAD".into(),
        "AUD".into(),
        "CHF".into(),
        "CNY".into(),
    ]
}

fn default_crypto_watchlist() -> Vec<String> {
    vec!["BTC".into(), "ETH".into(), "SOL".into(), "XRP".into()]
}

fn default_poll_interval() -> u64 {
    600
}

fn default_graph_high_low_lines() -> bool {
    true
}

impl Default for ForexConfig {
    fn default() -> Self {
        Self {
            primary: default_primary(),
            watchlist: default_watchlist(),
            crypto_watchlist: default_crypto_watchlist(),
            poll_interval_secs: default_poll_interval(),
            default_period: Period::default(),
            jump_url_template: None,
            canonical_units: HashMap::new(),
            graph_high_low_lines: default_graph_high_low_lines(),
            colors: ColorScheme::default(),
            shortcuts: Vec::new(),
        }
    }
}

/// Built-in canonical-unit map. Currencies with very small per-USD
/// values are typically quoted in 100s or 1000s — showing them at
/// "1.0000 JPY" requires too many decimals to be readable, so the
/// canonical display unit shifts.
fn default_canonical_unit(code: &str) -> f64 {
    match code.to_ascii_uppercase().as_str() {
        "JPY" | "RUB" | "ISK" => 100.0,
        "KRW" | "IDR" | "HUF" | "CLP" | "COP" => 1_000.0,
        "VND" | "IRR" => 10_000.0,
        _ => 1.0,
    }
}

// ─────────────────────────────────────────────────────────────────────
// State
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum QuoteState {
    Inflight,
    /// Successful fetch. `Arc` (not `Box`) so the per-render
    /// `HashMap::clone()` is a pointer bump per pair instead of a
    /// full ForexQuote deep-copy — the intraday Vec adds a couple of
    /// KB per pair on long ranges.
    Ready(Arc<ForexQuote>),
    Failed,
}

#[derive(Default)]
struct ForexState {
    /// Latest fetched rate for each `{primary}{quote}=X` pair plus the
    /// inverse pairs needed for swap-and-preserve-value math. Indexed
    /// by the Yahoo symbol so a single lookup serves both rendering
    /// and the swap path.
    quotes: HashMap<String, QuoteState>,
    /// Index into `all_rows()` (primary + watchlist + optional lookup).
    selected: usize,
    list_scroll: usize,
    /// Transient currency pinned by `:fx <code>` when the code isn't
    /// already in the watchlist. Shown in a `── Lookup ──` section at
    /// the bottom of the list, cleared by `x`.
    transient_code: Option<String>,
    poll: crate::polling::PollTracker,
    any_inflight: bool,
    /// When `Some`, the amount cell is being edited. The buffer is the
    /// in-progress string so `e → 1 → 5 → 2 → backspace → Enter` shows
    /// the partial value with a blinking cursor. Cleared on Enter (commit)
    /// or Esc (cancel).
    editing_amount: Option<String>,
    /// Hit-rects captured by the last render: row index → screen
    /// columns occupied by the ↔ icon, 📋 icon, code+value text, and
    /// the amount input cell (for the primary row only). Used by
    /// handle_mouse to route clicks without re-running the layout math.
    row_hits: Vec<RowHits>,
    /// Hit-rects for the graph-panel period toggle bar, captured during
    /// render. handle_mouse uses these to route a click on `[1Y]` etc.
    /// straight into `set_period`.
    toggle_hits: ToggleHits,
    /// Visual confirmation after a successful 📋 click / `y` press:
    /// the row index that was copied. Render swaps the 📋 icon on
    /// that row for ✅ for `COPY_FEEDBACK_TTL`, then reverts.
    /// `None` means no pulse active.
    copy_feedback: Option<TimedFeedback<usize>>,
    /// Currency code pending y/N removal confirmation. When `Some`,
    /// the widget paints a modal and the key dispatcher swallows
    /// everything except `y` (confirm) and any-other-key (cancel).
    confirm_remove: Option<String>,
    /// Transient status line for "Added BTC to crypto_watchlist" /
    /// "Can't remove primary" feedback. Auto-cleared once the TTL
    /// elapses.
    status: Option<TimedFeedback<String>>,
    /// Display-state dirty bit drained by `take_dirty`. Set true by
    /// every async-task / tick-time mutation site so the main loop's
    /// dirty-flag gate triggers a redraw. User-driven mutations don't
    /// need to set it — non-tick events always redraw at the App level.
    dirty: bool,
}

/// How long the status feedback line stays on screen after an
/// add / remove action. Long enough to read, short enough to revert
/// before the next interaction.
const STATUS_TTL: Duration = Duration::from_millis(2500);

/// Which on-disk array a currency belongs to. Known cryptos
/// (per [`provider::is_crypto`]) go to `crypto_watchlist`;
/// everything else goes to `watchlist`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForexListKind {
    Watchlist,
    CryptoWatchlist,
}

/// Screen-absolute click ranges for the period toggle bar (`[1D] [1W]
/// ...`). `row` is the bar's terminal row; each entry in `ranges` is
/// the inclusive-start / exclusive-end column for one period label
/// plus its surrounding brackets.
#[derive(Debug, Default, Clone)]
struct ToggleHits {
    row: u16,
    ranges: Vec<(Period, u16, u16)>,
}

/// Per-row hit ranges captured at render time. All ranges are
/// screen-absolute `[start_col, end_col_exclusive)`. Row 0 of the
/// vector is the primary row; clicks on its swap range are no-ops
/// because `swap_present` is false there.
#[derive(Debug, Default, Clone)]
struct RowHits {
    row: u16,
    /// Anywhere in the row outside the icon hot-zones counts as
    /// "select this row." This range is the **whole** clickable
    /// non-icon area — marker + code + value.
    select_start: u16,
    select_end: u16,
    /// `↔` swap icon range. Empty (start==end) on the primary row.
    swap_start: u16,
    swap_end: u16,
    swap_present: bool,
    /// `📋` copy icon range. Empty (start==end) when absent.
    copy_start: u16,
    copy_end: u16,
    copy_present: bool,
    /// Amount cell range (primary row only — that's where `e` /
    /// click-to-edit applies).
    amount_start: u16,
    amount_end: u16,
    amount_present: bool,
}

// Cache key: per-period since the series shape varies. Same as Stocks.
const CACHE_KEY_QUOTES_PREFIX: &str = "fx-quotes-";

/// How long the 📋 → ✅ pulse lasts after a successful copy. Long
/// enough to register as "yes, that worked," short enough to revert
/// before the user wants to copy the next row.
const COPY_FEEDBACK_TTL: Duration = Duration::from_millis(1000);

// ─────────────────────────────────────────────────────────────────────
// Widget
// ─────────────────────────────────────────────────────────────────────

pub struct ForexWidget {
    id: String,
    instance: String,
    display_name_cache: String,
    config: ForexConfig,
    provider: Arc<YahooForexProvider>,
    state: Arc<Mutex<ForexState>>,
    /// Current primary currency. Starts at config.primary; swap actions
    /// flip it without rewriting the config. Kept in the widget (not
    /// state) since it changes synchronously and feeds row-build math.
    primary: String,
    /// Alternate currencies displayed below the primary, in display
    /// order. Seeded from `config.watchlist` (with `primary` filtered
    /// out) at construction. Swap actions reorder this in-place: the
    /// new primary is removed from here and the old primary slots into
    /// position 0, so "what was just primary" is always one row down
    /// from the top.
    alternates: Vec<String>,
    /// Index in `alternates` where the crypto section starts.
    /// `alternates[..crypto_start]` are fiat; `alternates[crypto_start..]`
    /// are crypto. The list renderer uses this to position the
    /// `── Currencies ──` / `── Crypto ──` headers.
    crypto_start: usize,
    /// Editable amount, in units of `primary`. Defaults to the
    /// canonical unit for the configured primary at construction time.
    /// Survives across renders; reset by `c` or a primary swap.
    amount: f64,
    /// Graph period (mirrors Stocks).
    period: Period,
    app_theme: Arc<Theme>,
    theme: Theme,
    shortcut: Option<char>,
    shortcut_prefs: Vec<char>,
    cache: ScopedCache,
    /// Atomic gate over the per-tick status / copy-feedback drain.
    /// `true` whenever either TimedFeedback slot is set; lets idle
    /// ticks skip the state lock entirely. See the same field on
    /// `StocksWidget` for the pattern.
    feedback_pending: AtomicBool,
}

impl ForexWidget {
    pub fn with_config(
        instance: String,
        config: ForexConfig,
        app_theme: Arc<Theme>,
        cache: ScopedCache,
    ) -> Self {
        let provider = match YahooForexProvider::new() {
            Ok(p) => Arc::new(p),
            Err(err) => {
                tracing::warn!(error = %err, "failed to build Yahoo Forex provider, widget will be inert");
                Arc::new(
                    YahooForexProvider::new().expect("dummy yahoo forex provider should build"),
                )
            }
        };
        let theme = app_theme.with_overrides(&config.colors);
        let shortcut_prefs = if config.shortcuts.is_empty() {
            vec!['f', 'o', 'r', 'e', 'x']
        } else {
            config.shortcuts.clone()
        };
        let id = if instance == "main" {
            "forex".to_string()
        } else {
            format!("forex@{instance}")
        };
        let display_name_cache = if instance == "main" {
            "Forex".to_string()
        } else {
            format!("Forex ({instance})")
        };
        let primary = config.primary.to_ascii_uppercase();
        let amount = canonical_amount(&config, &primary);
        // Restore period + selected code from the runtime-state file
        // so a relaunch lands the user back on the currency/period
        // they were last viewing. Unknown period labels and codes
        // that aren't in the configured watchlists silently fall
        // back to the defaults.
        let persisted = crate::runtime_state::load();
        let widget_entry = persisted.forex.get(&id);
        let period = widget_entry
            .and_then(|e| e.period.as_deref())
            .and_then(Period::from_label)
            .unwrap_or(config.default_period);
        let persisted_code = widget_entry.and_then(|e| e.selected_code.clone());
        let poll_interval = Duration::from_secs(config.poll_interval_secs.max(60));
        // Alternates: fiat from `watchlist` then crypto from
        // `crypto_watchlist`, primary filtered out, codes normalized
        // to uppercase, duplicates dropped (first wins). The boundary
        // index drives section-header placement at render time.
        let (alternates, crypto_start) =
            build_alternates(&config.watchlist, &config.crypto_watchlist, &primary);

        // Seed quotes from cache so the widget paints prior rates
        // immediately and survives transient fetch failures with the
        // last-known data (the user's first-launch experience is a
        // blank list until the first poll completes).
        let mut initial_state = ForexState::default();
        initial_state.poll = crate::polling::PollTracker::new(poll_interval);
        if let Some(entry) = cache
            .load::<HashMap<String, ForexQuote>>(&quotes_cache_key(CACHE_KEY_QUOTES_PREFIX, period))
        {
            initial_state.poll.seed_from_cache_age(entry.age());
            initial_state.quotes = entry
                .value
                .into_iter()
                .map(|(sym, q)| (sym, QuoteState::Ready(Arc::new(q))))
                .collect();
        }
        // Auto-highlight the first alternate so the stats column and
        // graph have something to show on first paint. Falls back to
        // the primary row when no alternates exist (empty watchlist).
        initial_state.selected = if alternates.is_empty() { 0 } else { 1 };
        initial_state
            .poll
            .apply_jitter(&format!("forex@{instance}"));

        let widget = Self {
            id,
            instance,
            display_name_cache,
            config,
            provider,
            state: Arc::new(Mutex::new(initial_state)),
            primary,
            alternates,
            crypto_start,
            amount,
            period,
            app_theme,
            theme,
            shortcut: None,
            shortcut_prefs,
            cache,
            feedback_pending: AtomicBool::new(false),
        };
        // Restore selection after `Self` is built — `all_rows()`
        // needs the constructed widget to compose primary +
        // alternates + transient. Codes are matched case-
        // insensitively. Unknown codes (e.g. a previously-pinned
        // currency that's no longer in the watchlist) leave the
        // auto-highlight default in place.
        if let Some(code) = persisted_code {
            let rows = widget.all_rows();
            if let Some(idx) = rows.iter().position(|r| r.eq_ignore_ascii_case(&code)) {
                widget.state.lock().expect("forex state poisoned").selected = idx;
            }
        }
        widget
    }

    /// Snapshot the user's "last view" (selected code + active
    /// period) into the runtime-state file. Same pattern as the
    /// stocks widget — called from `set_period`, `move_selection`,
    /// list-click, and lookup paths. Best-effort: logged + dropped
    /// on failure.
    fn persist_runtime_state(&self) {
        let mut payload = crate::runtime_state::load();
        let selected = self.selected_code();
        let entry = payload.forex.entry(self.id.clone()).or_default();
        entry.selected_code = selected;
        entry.period = Some(self.period.label().to_string());
        if let Err(err) = crate::runtime_state::save(&payload) {
            tracing::warn!(error = %err, "failed to persist forex runtime state");
        }
    }

    // ────── helpers ──────

    /// Display-order list: primary first (★), then `self.alternates`,
    /// then the optional transient lookup row at the bottom. Indices
    /// into this vec are what `selected` refers to.
    fn all_rows(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(2 + self.alternates.len());
        out.push(self.primary.clone());
        for code in &self.alternates {
            out.push(code.clone());
        }
        if let Some(t) = self
            .state
            .lock()
            .expect("forex state poisoned")
            .transient_code
            .clone()
        {
            let upper = t.to_ascii_uppercase();
            if upper != self.primary && !self.alternates.iter().any(|c| c == &upper) {
                out.push(upper);
            }
        }
        out
    }

    /// Yahoo symbol needed to render the quote-currency value on a row.
    /// We always fetch `{primary}{quote}=X` so the rate semantics stay
    /// "1 primary in quote".
    fn symbol_for_row(&self, code: &str) -> String {
        YahooForexProvider::symbol_for(&self.primary, code)
    }

    fn is_due(&self) -> bool {
        let st = self.state.lock().expect("forex state poisoned");
        if st.any_inflight {
            return false;
        }
        st.poll.is_due()
    }

    fn mark_dirty(&self) {
        let mut st = self.state.lock().expect("forex state poisoned");
        st.poll.mark_dirty();
    }

    fn spawn_refresh(&self) {
        // Build the set of (base, quote) pairs we need to fetch. The
        // primary row doesn't need a quote — its value is the amount
        // itself — so it's skipped.
        let rows = self.all_rows();
        let pairs: Vec<(String, String)> = rows
            .iter()
            .filter(|code| *code != &self.primary)
            .map(|code| (self.primary.clone(), code.clone()))
            .collect();
        if pairs.is_empty() {
            return;
        }
        {
            let mut st = self.state.lock().expect("forex state poisoned");
            st.any_inflight = true;
            st.poll.mark_attempted();
            for (base, quote) in &pairs {
                let sym = YahooForexProvider::symbol_for(base, quote);
                st.quotes.entry(sym).or_insert(QuoteState::Inflight);
            }
            st.dirty = true;
        }
        let provider = self.provider.clone();
        let state = self.state.clone();
        let cache = self.cache.clone();
        let period = self.period;
        // Only persist to disk when the live primary matches the
        // configured one — the disk cache is the seed for the *next*
        // process start, which always launches at config.primary.
        // Storing quotes from a transient swap (e.g. user was on BTC
        // primary when they quit) would seed the next launch with
        // BTC-keyed symbols that don't match the USD-keyed lookups
        // the widget makes at startup, leaving every row blank
        // until the first fresh fetch returns.
        let persist_cache = self.primary.eq_ignore_ascii_case(&self.config.primary);
        tokio::spawn(async move {
            let futs = pairs.iter().map(|(base, quote)| {
                let provider = provider.clone();
                let base = base.clone();
                let quote = quote.clone();
                async move {
                    let result = provider.fetch_quote(&base, &quote, period).await;
                    (YahooForexProvider::symbol_for(&base, &quote), result)
                }
            });
            let results = futures::future::join_all(futs).await;
            let mut st = state.lock().expect("forex state poisoned");
            // Preserve any existing successful snapshot so individual
            // failed pairs fall back to their previous cached value
            // (loaded at construction or from a prior poll). Only the
            // newly-successful pairs overwrite their entry.
            let mut snapshot: HashMap<String, ForexQuote> = st
                .quotes
                .iter()
                .filter_map(|(k, v)| match v {
                    QuoteState::Ready(q) => Some((k.clone(), (**q).clone())),
                    _ => None,
                })
                .collect();
            for (sym, result) in results {
                match result {
                    Ok(q) => {
                        snapshot.insert(sym.clone(), q.clone());
                        st.quotes.insert(sym, QuoteState::Ready(Arc::new(q)));
                    }
                    Err(err) => {
                        tracing::warn!(symbol = %sym, error = %err, "forex fetch failed");
                        // Leave a prior `Ready` entry in place if we have one
                        // — the user keeps seeing the last-known rate rather
                        // than `err`. Only flip to `Failed` if we never had
                        // a successful fetch for this pair.
                        st.quotes
                            .entry(sym)
                            .and_modify(|e| {
                                if !matches!(e, QuoteState::Ready(_)) {
                                    *e = QuoteState::Failed;
                                }
                            })
                            .or_insert(QuoteState::Failed);
                    }
                }
            }
            st.any_inflight = false;
            st.dirty = true;
            drop(st);
            if persist_cache && !snapshot.is_empty() {
                if let Err(err) = cache.store(
                    &quotes_cache_key(CACHE_KEY_QUOTES_PREFIX, period),
                    &snapshot,
                ) {
                    tracing::warn!(error = %err, "forex cache store failed");
                }
            }
        });
    }

    fn snapshot_quotes(&self) -> HashMap<String, QuoteState> {
        self.state
            .lock()
            .expect("forex state poisoned")
            .quotes
            .clone()
    }

    fn move_selection(&mut self, delta: isize) {
        let n = self.all_rows().len();
        if n == 0 {
            return;
        }
        // Selection traverses alternates + lookup only. Row 0 (the
        // primary) has no graph / stats to surface and exists in the
        // list purely for the amount-edit and ↔-target affordances, so
        // there's no value in highlighting it. When there are no
        // alternates yet, we leave selection at 0 as a safe fallback.
        let min_idx: isize = if n > 1 { 1 } else { 0 };
        let max_idx: isize = (n - 1) as isize;
        let changed = {
            let mut st = self.state.lock().expect("forex state poisoned");
            let prev = st.selected;
            let new = (prev as isize + delta).clamp(min_idx, max_idx) as usize;
            st.selected = new;
            new != prev
        };
        if changed {
            self.persist_runtime_state();
        }
    }

    fn selected_code(&self) -> Option<String> {
        let rows = self.all_rows();
        let idx = self.state.lock().expect("forex state poisoned").selected;
        rows.into_iter().nth(idx)
    }

    fn set_period(&mut self, period: Period) {
        if self.period == period {
            return;
        }
        self.period = period;
        self.mark_dirty();
        self.persist_runtime_state();
    }

    fn cycle_period(&mut self, forward: bool) {
        let idx = Period::ALL
            .iter()
            .position(|p| *p == self.period)
            .unwrap_or(0);
        let n = Period::ALL.len();
        let next = if forward {
            (idx + 1) % n
        } else {
            (idx + n - 1) % n
        };
        if let Some(p) = Period::ALL.get(next).copied() {
            self.set_period(p);
        }
    }

    /// Swap primary to `new_primary`. Per the spec: preserve absolute
    /// value of the amount (convert via current rate so $1523.80 USD
    /// becomes its EUR equivalent on the swap), and auto-select the
    /// row of the previously-primary currency so the graph immediately
    /// shows the inverse pair.
    fn swap_primary(&mut self, new_primary: &str) {
        let new_upper = new_primary.to_ascii_uppercase();
        if new_upper == self.primary {
            return;
        }
        let old_primary = std::mem::replace(&mut self.primary, new_upper.clone());

        // Decide the new amount. For fiat→fiat or fiat→fiat-style
        // swaps, convert via the current rate so the user keeps
        // roughly the same buying-power across the swap. For crypto
        // primaries we deliberately *don't* preserve buying power —
        // a converted amount like `0.0000113 BTC` (from 1 USD)
        // buries the per-unit comparison the user actually wants.
        // Always-1 makes "what is 1 BTC worth in X" the immediate
        // read. Falls back to the new primary's canonical unit if
        // no rate is available.
        let new_is_crypto = self
            .config
            .crypto_watchlist
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&new_upper))
            || provider::is_crypto(&new_upper);
        self.amount = if new_is_crypto {
            1.0
        } else {
            let symbol = YahooForexProvider::symbol_for(&old_primary, &new_upper);
            let converted = {
                let st = self.state.lock().expect("forex state poisoned");
                match st.quotes.get(&symbol) {
                    Some(QuoteState::Ready(q)) if q.price > 0.0 => Some(self.amount * q.price),
                    _ => None,
                }
            };
            converted.unwrap_or_else(|| canonical_amount(&self.config, &new_upper))
        };

        // Reorder alternates. Two cases:
        //
        // * **Swap back to the configured/original primary** — restore
        //   the original config.watchlist order verbatim. This makes
        //   "go home" a genuine return to the initial layout instead of
        //   a return-with-shuffled-neighbors, which is what users
        //   actually expect when they undo a series of swaps.
        //
        // * **Swap to anything else** — drop the new primary out of the
        //   alternates list (if present) and push the old primary onto
        //   the front. The old primary becomes row 1 so the graph and
        //   stats auto-target the inverse pair, which is the natural
        //   "what's the just-replaced currency worth now?" follow-up.
        let original_primary = self.config.primary.to_ascii_uppercase();
        if new_upper == original_primary {
            // Re-seed from config with the same fiat-then-crypto
            // grouping `with_config` uses.
            let (alts, cs) = build_alternates(
                &self.config.watchlist,
                &self.config.crypto_watchlist,
                &new_upper,
            );
            self.alternates = alts;
            self.crypto_start = cs;
        } else {
            // Rebuild from config, with up to two prepends:
            //   1. `old_primary` lands at position 0 of its native
            //      category so a swap-back-to-just-swapped is row 1.
            //   2. `config.primary` (the user's *home base*) is then
            //      prepended on top of that, so the original primary
            //      stays permanently at the top of its category no
            //      matter how many hops the user has taken.
            //
            // Order matters: insert `old_primary` first, then
            // `config.primary`, so the final layout is
            //   [config.primary, old_primary, …rest…]
            // when both share a category. The previous logic only did
            // step 1, which caused the configured primary to fall out
            // of the list entirely on the second swap (USD→BTC→ETH
            // would drop USD because old_primary became BTC).
            let configured = self.config.primary.to_ascii_uppercase();
            let category_of = |code: &str| -> bool {
                self.config
                    .crypto_watchlist
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(code))
                    || provider::is_crypto(code)
            };
            let mut fiat: Vec<String> = self
                .config
                .watchlist
                .iter()
                .map(|s| s.to_ascii_uppercase())
                .collect();
            let mut crypto: Vec<String> = self
                .config
                .crypto_watchlist
                .iter()
                .map(|s| s.to_ascii_uppercase())
                .collect();
            let prepend = |code: &str, fiat: &mut Vec<String>, crypto: &mut Vec<String>| {
                let target = if category_of(code) { crypto } else { fiat };
                target.retain(|c| c != code);
                target.insert(0, code.to_string());
            };
            // Inserts run in reverse-display order so the configured
            // primary ends up at index 0 of its category. Skip the
            // old-primary insert when it IS the configured primary —
            // the second insert handles it once.
            if old_primary != configured {
                prepend(&old_primary, &mut fiat, &mut crypto);
            }
            prepend(&configured, &mut fiat, &mut crypto);
            let (alts, cs) = build_alternates(&fiat, &crypto, &new_upper);
            self.alternates = alts;
            self.crypto_start = cs;
        }

        // Selection: find the old-primary row in the new list. For
        // normal swaps that's row 1 (old primary just landed there);
        // for "swap home" it's wherever old_primary sits in the
        // configured order. Falls back to row 1 (or 0 if no alternates
        // exist at all) when the old primary isn't in the list.
        let new_selected = if self.alternates.is_empty() {
            0
        } else {
            self.alternates
                .iter()
                .position(|c| c == &old_primary)
                .map(|i| i + 1)
                .unwrap_or(1)
        };

        {
            let mut st = self.state.lock().expect("forex state poisoned");
            // Clear the transient if it was the code we just promoted.
            if let Some(t) = &st.transient_code {
                if t.eq_ignore_ascii_case(&new_upper) {
                    st.transient_code = None;
                }
            }
            // Stale rates for the prior primary's pairs no longer apply.
            // Drop them; the next refresh repopulates with the new pair shape.
            let keep_prefix = new_upper.clone();
            st.quotes.retain(|sym, _| sym.starts_with(&keep_prefix));
            st.selected = new_selected;
        }

        self.mark_dirty();
    }

    /// `:fx <code>` adds `<code>` to the Lookup section (or bounces
    /// selection to it if it's already in the list). It does NOT
    /// promote the currency to primary — that's the explicit `p` /
    /// click-↔ gesture so swapping always involves a deliberate
    /// confirmation step.
    fn handle_fx_command(&mut self, args: &[&str]) -> Result<()> {
        let code = args.first().copied().unwrap_or("").trim();
        if code.is_empty() {
            anyhow::bail!("usage: :fx <ISO code, e.g. USD, EUR, JPY>");
        }
        let upper = code.to_ascii_uppercase();
        if !is_iso_currency_codish(&upper) {
            anyhow::bail!("not an ISO-4217 looking code: {code:?}");
        }
        // Already primary → bounce selection to the primary row.
        if upper == self.primary {
            self.state.lock().expect("forex state poisoned").selected = 0;
            return Ok(());
        }
        // Already in alternates → bounce selection to its row instead
        // of duplicating it into the Lookup section.
        if let Some(pos) = self
            .alternates
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&upper))
        {
            self.state.lock().expect("forex state poisoned").selected = 1 + pos;
            return Ok(());
        }
        // New code → pin as the transient Lookup row + select it so
        // the graph + stats panels surface the new pair right away.
        let n_alts = self.alternates.len();
        {
            let mut st = self.state.lock().expect("forex state poisoned");
            st.transient_code = Some(upper);
            st.selected = 1 + n_alts;
        }
        self.mark_dirty();
        Ok(())
    }

    fn clear_transient(&self) {
        let mut st = self.state.lock().expect("forex state poisoned");
        if st.transient_code.take().is_some() {
            // Bounce selection back to the primary row.
            st.selected = 0;
            st.list_scroll = 0;
        }
    }

    /// Classify a currency code as crypto vs fiat. Uses the curated
    /// `provider::is_crypto` table (BTC, ETH, SOL, XRP, …); everything
    /// else lands in `watchlist`. We *also* honor the user's existing
    /// `crypto_watchlist` membership so a code they've already
    /// classified manually stays in its current category on re-add.
    fn classify_code(&self, code: &str) -> ForexListKind {
        let upper = code.to_ascii_uppercase();
        if self
            .config
            .crypto_watchlist
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&upper))
        {
            return ForexListKind::CryptoWatchlist;
        }
        if provider::is_crypto(&upper) {
            ForexListKind::CryptoWatchlist
        } else {
            ForexListKind::Watchlist
        }
    }

    fn set_status(&self, msg: impl Into<String>) {
        let mut st = self.state.lock().expect("forex state poisoned");
        st.status = Some(TimedFeedback::new(msg.into(), STATUS_TTL));
        drop(st);
        self.feedback_pending.store(true, Ordering::Relaxed);
    }

    fn live_status(&self) -> Option<String> {
        let mut st = self.state.lock().expect("forex state poisoned");
        live_value(&mut st.status).cloned()
    }

    /// Persist the current `watchlist` + `crypto_watchlist` arrays
    /// back to `~/.config/glint/<forex|forex@instance>.toml`. Logs
    /// + surfaces status on failure.
    fn persist_lists(&self) -> bool {
        let fiat = self.config.watchlist.clone();
        let crypto = self.config.crypto_watchlist.clone();
        let mut ok = true;
        if let Err(err) = crate::config::rewrite_widget_top_level_string_array(
            "forex",
            &self.instance,
            "watchlist",
            &fiat,
        ) {
            tracing::warn!(error = %err, "forex: failed to persist watchlist");
            self.set_status(format!("Save failed: {err}"));
            ok = false;
        }
        if let Err(err) = crate::config::rewrite_widget_top_level_string_array(
            "forex",
            &self.instance,
            "crypto_watchlist",
            &crypto,
        ) {
            tracing::warn!(error = %err, "forex: failed to persist crypto_watchlist");
            self.set_status(format!("Save failed: {err}"));
            ok = false;
        }
        ok
    }

    /// Recompute `alternates` + `crypto_start` from the *current*
    /// config (watchlist + crypto_watchlist) and the active primary.
    /// Called after add / remove to keep the rendered list in sync
    /// with the on-disk lists without touching `self.primary`.
    fn refresh_alternates(&mut self) {
        let (alts, cs) = build_alternates(
            &self.config.watchlist,
            &self.config.crypto_watchlist,
            &self.primary,
        );
        self.alternates = alts;
        self.crypto_start = cs;
    }

    /// `-` on a selected row: prompt for confirmation. Disallowed on
    /// the primary row (the widget is meaningless without one) and on
    /// the transient lookup (use `x` to clear). Otherwise sets
    /// `confirm_remove` so the modal opens on next render.
    fn request_remove_selected(&self) {
        let rows = self.all_rows();
        if rows.is_empty() {
            return;
        }
        let (idx, has_transient) = {
            let st = self.state.lock().expect("forex state poisoned");
            (st.selected, st.transient_code.is_some())
        };
        if idx == 0 {
            self.set_status("Can't remove primary; use ↔ / s to swap first");
            return;
        }
        let is_transient_row = has_transient && idx == rows.len() - 1;
        if is_transient_row {
            self.set_status("Press `x` to clear the lookup row");
            return;
        }
        let Some(code) = rows.get(idx).cloned() else {
            return;
        };
        self.state
            .lock()
            .expect("forex state poisoned")
            .confirm_remove = Some(code);
    }

    fn confirm_remove(&mut self) {
        let code = match self
            .state
            .lock()
            .expect("forex state poisoned")
            .confirm_remove
            .clone()
        {
            Some(c) => c,
            None => return,
        };
        let target = self.classify_code(&code);
        let list = match target {
            ForexListKind::Watchlist => &mut self.config.watchlist,
            ForexListKind::CryptoWatchlist => &mut self.config.crypto_watchlist,
        };
        let before = list.len();
        list.retain(|c| !c.eq_ignore_ascii_case(&code));
        let removed = list.len() < before;
        if !removed {
            self.state
                .lock()
                .expect("forex state poisoned")
                .confirm_remove = None;
            return;
        }
        // Rebuild alternates so the rendered list reflects the change.
        self.refresh_alternates();
        // Drop the stale rate so the row doesn't flash if re-added.
        {
            let mut st = self.state.lock().expect("forex state poisoned");
            let primary = self.primary.clone();
            let upper = code.to_ascii_uppercase();
            let stale_symbol = format!("{primary}{upper}=X");
            st.quotes.remove(&stale_symbol);
            st.confirm_remove = None;
            let total = 1 + self.alternates.len() + if st.transient_code.is_some() { 1 } else { 0 };
            st.selected = st.selected.min(total.saturating_sub(1));
        }
        let label = match target {
            ForexListKind::Watchlist => "watchlist",
            ForexListKind::CryptoWatchlist => "crypto_watchlist",
        };
        if self.persist_lists() {
            self.set_status(format!("Removed {code} from {label}"));
        }
    }

    fn cancel_remove(&self) {
        self.state
            .lock()
            .expect("forex state poisoned")
            .confirm_remove = None;
    }

    /// `+` on the transient lookup row: route into watchlist or
    /// crypto_watchlist per [`Self::classify_code`], persist, clear
    /// the transient, and re-select the freshly-added row.
    fn add_transient_to_list(&mut self) {
        let code = {
            let st = self.state.lock().expect("forex state poisoned");
            st.transient_code.clone()
        };
        let Some(code) = code else {
            self.set_status("No lookup row to add — run `:fx <code>` first");
            return;
        };
        let upper = code.to_ascii_uppercase();
        if upper == self.primary {
            self.set_status(format!("{upper} is already the primary"));
            return;
        }
        let in_fiat = self
            .config
            .watchlist
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&upper));
        let in_crypto = self
            .config
            .crypto_watchlist
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&upper));
        if in_fiat || in_crypto {
            self.set_status(format!("{upper} is already in the list"));
            return;
        }
        let target = self.classify_code(&upper);
        match target {
            ForexListKind::Watchlist => self.config.watchlist.push(upper.clone()),
            ForexListKind::CryptoWatchlist => self.config.crypto_watchlist.push(upper.clone()),
        }
        self.refresh_alternates();
        // Clear the transient marker; selection lands on the
        // just-added row in its new permanent home.
        let new_idx = self
            .alternates
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&upper))
            .map(|i| i + 1)
            .unwrap_or(0);
        {
            let mut st = self.state.lock().expect("forex state poisoned");
            st.transient_code = None;
            st.selected = new_idx;
        }
        let label = match target {
            ForexListKind::Watchlist => "watchlist",
            ForexListKind::CryptoWatchlist => "crypto_watchlist",
        };
        if self.persist_lists() {
            self.set_status(format!("Added {upper} to {label}"));
        }
        self.mark_dirty();
    }

    /// Swap the currently-selected row into the primary slot. Silent
    /// no-op when selection sits on the primary itself (which the
    /// selection-traversal rules prevent in practice, but we belt-and-
    /// brace the check here too).
    fn swap_selected_to_primary(&mut self) {
        if let Some(code) = self.selected_code() {
            if code != self.primary {
                self.swap_primary(&code);
            }
        }
    }

    fn jump_to_external(&self) {
        let Some(code) = self.selected_code() else {
            return;
        };
        let template = self
            .config
            .jump_url_template
            .clone()
            .unwrap_or_else(|| "https://finance.yahoo.com/quote/{base}{quote}=X".to_string());
        let url = template
            .replace("{base}", &urlencoding::encode(&self.primary))
            .replace("{quote}", &urlencoding::encode(&code));
        if let Err(err) = open::that(&url) {
            tracing::warn!(error = %err, url = %url, "failed to open forex jump URL");
        }
    }

    /// Reset amount to the canonical unit for the current primary.
    fn reset_amount(&mut self) {
        self.amount = canonical_amount(&self.config, &self.primary);
    }

    /// Compute the *displayed* value for a row given the current amount
    /// and the latest rate for `{primary}{code}=X`. The primary row's
    /// value is `amount` itself. `None` means the rate isn't loaded.
    fn row_value(&self, code: &str, quotes: &HashMap<String, QuoteState>) -> Option<f64> {
        if code == self.primary {
            return Some(self.amount);
        }
        let symbol = self.symbol_for_row(code);
        match quotes.get(&symbol) {
            Some(QuoteState::Ready(q)) => Some(self.amount * q.price),
            _ => None,
        }
    }

    fn copy_selected_to_clipboard(&self) {
        let Some(code) = self.selected_code() else {
            return;
        };
        let quotes = self.snapshot_quotes();
        let Some(v) = self.row_value(&code, &quotes) else {
            return;
        };
        let text = format!("{:.4}", v);
        match crate::clipboard::copy(&text) {
            Ok(()) => {
                // Stash the copied row's index + a fresh timestamp so
                // render can swap that row's 📋 for ✅ until the TTL
                // elapses. Read here (rather than from the caller) so
                // both the `y` keystroke and the 📋 click paths land
                // the pulse on the right row.
                let mut st = self.state.lock().expect("forex state poisoned");
                st.copy_feedback = Some(TimedFeedback::new(st.selected, COPY_FEEDBACK_TTL));
                drop(st);
                self.feedback_pending.store(true, Ordering::Relaxed);
            }
            Err(err) => {
                tracing::warn!(error = %err, "OSC 52 clipboard write failed");
            }
        }
    }

    fn enter_edit_mode(&self) {
        let mut st = self.state.lock().expect("forex state poisoned");
        st.editing_amount = Some(format_amount(self.amount));
    }

    fn cancel_edit(&self) {
        self.state
            .lock()
            .expect("forex state poisoned")
            .editing_amount = None;
    }

    /// Commit the edit buffer; returns true when the parse succeeded
    /// and the amount changed.
    fn commit_edit(&mut self) -> bool {
        let buf = {
            let mut st = self.state.lock().expect("forex state poisoned");
            st.editing_amount.take()
        };
        let Some(buf) = buf else {
            return false;
        };
        match buf.trim().parse::<f64>() {
            Ok(v) if v.is_finite() && v >= 0.0 => {
                let changed = (v - self.amount).abs() > f64::EPSILON;
                self.amount = v;
                changed
            }
            _ => false,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Widget trait
// ─────────────────────────────────────────────────────────────────────

#[async_trait]
impl Widget for ForexWidget {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "forex"
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    fn display_name(&self) -> &str {
        &self.display_name_cache
    }

    async fn update(&mut self, _ctx: &AppContext) -> Result<()> {
        if self.is_due() {
            self.spawn_refresh();
        }
        // Tick-time housekeeping for short-lived UI chrome: drop the
        // status line and the 📋→✅ copy pulse when their TTLs elapse.
        // Atomic-gated so an idle dashboard skips the state lock
        // entirely — the atomic only flips true when one of the two
        // feedback slots is set.
        if self.feedback_pending.load(Ordering::Relaxed) {
            let mut st = self.state.lock().expect("forex state poisoned");
            if crate::ui::status::drain_if_expired(&mut st.status) {
                st.dirty = true;
            }
            if crate::ui::status::drain_if_expired(&mut st.copy_feedback) {
                st.dirty = true;
            }
            if st.status.is_none() && st.copy_feedback.is_none() {
                self.feedback_pending.store(false, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn take_dirty(&mut self) -> bool {
        let mut st = self.state.lock().expect("forex state poisoned");
        std::mem::replace(&mut st.dirty, false)
    }

    fn render(&self, frame: &mut Frame, area: Rect, focused: bool) {
        let title = if self.instance == "main" {
            "Forex".to_string()
        } else {
            format!("Forex ({})", self.instance)
        };
        let metadata = self.title_metadata_string();
        let block = apply_title_row(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(self.theme.border_style(focused)),
            focused,
            &title,
            metadata.as_deref(),
            MetadataEmphasis::Default,
            self.shortcut,
            &self.theme,
            area.width,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let quotes = self.snapshot_quotes();
        let rows = self.all_rows();
        let selected_code = self.selected_code();
        let editing = self
            .state
            .lock()
            .expect("forex state poisoned")
            .editing_amount
            .clone();

        // Reserve the bottom row for the footer hint before the panel
        // layout split — without this carve-off the graph's x-axis
        // label row (rendered on the last row of the graph panel)
        // collides with the footer and gets overwritten.
        let footer_h: u16 = if inner.height >= 2 { 1 } else { 0 };
        let body = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: inner.height - footer_h,
        };

        // Adaptive layout: same constants as Stocks. The list column
        // is sized for the widest forex row (prefix + code + icons +
        // value); stats gets 30 cols; graph fills the rest.
        // List column is sized to fit the widest content row, which is
        // the `── Lookup (x to clear) ──` header at 25 cells; +2 cells
        // of trailing whitespace keep the right edge from kissing the
        // gap. Currency rows themselves are only 24 cells wide so they
        // sit comfortably inside this column.
        const WIDE_LIST_W: u16 = 27;
        const WIDE_STATS_W: u16 = 30;
        const MIN_GRAPH_W: u16 = 24;
        let is_wide = body.width >= WIDE_LIST_W + MIN_GRAPH_W;
        let with_stats = is_wide && body.width >= WIDE_LIST_W + WIDE_STATS_W + MIN_GRAPH_W;
        // Scaling factor for rate-shaped displays in the graph header,
        // y-axis, and stats panel. e.g. KRW=1000 turns the graph's
        // "1 KRW = 0.0007 USD" into "1000 KRW = 0.7 USD". Configured
        // per-currency via `[canonical_units]` in forex.toml, falling
        // back to the built-in map (`default_canonical_unit`).
        let primary_unit = canonical_amount(&self.config, &self.primary);

        if is_wide {
            let mut constraints: Vec<Constraint> =
                vec![Constraint::Length(WIDE_LIST_W), Constraint::Length(1)];
            if with_stats {
                constraints.push(Constraint::Length(WIDE_STATS_W));
                constraints.push(Constraint::Length(1));
            }
            constraints.push(Constraint::Fill(1));
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints(constraints)
                .split(body);
            let list_area = cols[0];
            let (stats_area, graph_area) = if with_stats {
                (Some(cols[2]), cols[4])
            } else {
                (None, cols[2])
            };
            let (sel, cur_scroll, copy_pulse) = {
                let st = self.state.lock().unwrap();
                let pulse = st
                    .copy_feedback
                    .as_ref()
                    .filter(|f| !f.is_expired())
                    .map(|f| *f.value());
                (st.selected, st.list_scroll, pulse)
            };
            let (new_scroll, hits) = render_list_panel(
                frame,
                list_area,
                &rows,
                &self.primary,
                // rows = [primary, alternates..., transient?] → crypto
                // section starts at `1 + crypto_start` in rows space.
                1 + self.crypto_start,
                self.amount,
                editing.as_deref(),
                &quotes,
                sel,
                copy_pulse,
                self.transient_present(),
                cur_scroll,
                &self.theme,
                |code, quotes| self.row_value(code, quotes),
            );
            {
                let mut st = self.state.lock().unwrap();
                st.list_scroll = new_scroll;
                st.row_hits = hits;
            }
            if let Some(stats_area) = stats_area {
                render_stats_panel(
                    frame,
                    stats_area,
                    selected_code.as_deref(),
                    &self.primary,
                    primary_unit,
                    &quotes,
                    &self.theme,
                );
            }
            let toggle_hits = render_graph_panel(
                frame,
                graph_area,
                selected_code.as_deref(),
                &self.primary,
                primary_unit,
                &quotes,
                self.period,
                self.config.graph_high_low_lines,
                &self.theme,
            );
            self.state.lock().unwrap().toggle_hits = toggle_hits;
        } else {
            let list_h = ((body.height as f32) * 0.55).round() as u16;
            let rows_layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(list_h),
                    Constraint::Length(1),
                    Constraint::Fill(1),
                ])
                .split(body);
            let (sel, cur_scroll, copy_pulse) = {
                let st = self.state.lock().unwrap();
                let pulse = st
                    .copy_feedback
                    .as_ref()
                    .filter(|f| !f.is_expired())
                    .map(|f| *f.value());
                (st.selected, st.list_scroll, pulse)
            };
            let (new_scroll, hits) = render_list_panel(
                frame,
                rows_layout[0],
                &rows,
                &self.primary,
                1 + self.crypto_start,
                self.amount,
                editing.as_deref(),
                &quotes,
                sel,
                copy_pulse,
                self.transient_present(),
                cur_scroll,
                &self.theme,
                |code, quotes| self.row_value(code, quotes),
            );
            {
                let mut st = self.state.lock().unwrap();
                st.list_scroll = new_scroll;
                st.row_hits = hits;
            }
            let toggle_hits = render_graph_panel(
                frame,
                rows_layout[2],
                selected_code.as_deref(),
                &self.primary,
                primary_unit,
                &quotes,
                self.period,
                self.config.graph_high_low_lines,
                &self.theme,
            );
            self.state.lock().unwrap().toggle_hits = toggle_hits;
        }

        if inner.height >= 2 {
            let footer = Rect {
                x: inner.x,
                y: inner.y + inner.height - 1,
                width: inner.width,
                height: 1,
            };
            // Status takes precedence over the hint so add/remove
            // feedback grabs the user's eye.
            let (text, style) = match self.live_status() {
                Some(msg) => (msg, self.theme.text_selected),
                None => (
                    "e edit · ⏎/s swap · - remove · + add lookup · o open · y copy · r refresh"
                        .to_string(),
                    self.theme.text_dim,
                ),
            };
            frame.render_widget(
                Paragraph::new(Span::styled(text, style)).alignment(Alignment::Right),
                footer,
            );
        }

        // Confirm-remove modal: paints last so it overlays everything.
        let pending = self
            .state
            .lock()
            .expect("forex state poisoned")
            .confirm_remove
            .clone();
        if let Some(code) = pending {
            self.render_confirm_modal(frame, inner, &code);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> EventResult {
        if key.modifiers != KeyModifiers::NONE && key.modifiers != KeyModifiers::SHIFT {
            return EventResult::Ignored;
        }
        // Uppercase ASCII letters are reserved for the app-wide
        // `Shift+<letter>` focus-jump dispatcher.
        if let KeyCode::Char(c) = key.code {
            if c.is_ascii_uppercase() {
                return EventResult::Ignored;
            }
        }

        // Edit mode swallows most keys: digits/decimal type into the
        // buffer; Enter commits, Esc cancels, Backspace pops a char.
        let editing = self
            .state
            .lock()
            .expect("forex state poisoned")
            .editing_amount
            .is_some();
        if editing {
            return self.handle_key_in_edit_mode(key);
        }

        // Confirm-remove modal takes priority over the normal
        // dispatch so the user can't accidentally swap or cycle while
        // the prompt is up.
        if self
            .state
            .lock()
            .expect("forex state poisoned")
            .confirm_remove
            .is_some()
        {
            match crate::ui::modal::dispatch_key(key) {
                crate::ui::modal::ConfirmChoice::Confirm => self.confirm_remove(),
                crate::ui::modal::ConfirmChoice::Cancel => self.cancel_remove(),
            }
            return EventResult::Handled;
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                EventResult::Handled
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                EventResult::Handled
            }
            // `Enter` and `s` both swap the currently-selected row
            // into the primary slot — keyboard equivalents of clicking
            // that row's ↔. Silent no-op on the primary row itself.
            KeyCode::Enter | KeyCode::Char('s') => {
                self.swap_selected_to_primary();
                EventResult::Handled
            }
            // `o` opens the selected pair's Yahoo Finance page in the
            // browser. Per the platform convention `Enter` belongs
            // to the in-place primary action (swap, above); the
            // external-jump gesture lives on `o` here just like in
            // stocks / news / feeds.
            KeyCode::Char('o') => {
                self.jump_to_external();
                EventResult::Handled
            }
            KeyCode::Char('e') => {
                self.enter_edit_mode();
                EventResult::Handled
            }
            KeyCode::Char('c') => {
                self.reset_amount();
                EventResult::Handled
            }
            KeyCode::Char('y') => {
                self.copy_selected_to_clipboard();
                EventResult::Handled
            }
            KeyCode::Char('r') => {
                self.mark_dirty();
                EventResult::Handled
            }
            KeyCode::Char('x') => {
                self.clear_transient();
                EventResult::Handled
            }
            // `-` prompts to remove the selected currency / crypto.
            // Refused on the primary row (status feedback only).
            KeyCode::Char('-') => {
                self.request_remove_selected();
                EventResult::Handled
            }
            // `+` promotes the transient `:fx` lookup into the right
            // list (crypto_watchlist for BTC/ETH/…, watchlist for the
            // rest).
            KeyCode::Char('+') => {
                self.add_transient_to_list();
                EventResult::Handled
            }
            KeyCode::Char(d @ '1'..='9') => {
                let idx = (d as u8 - b'1') as usize;
                if let Some(p) = Period::ALL.get(idx) {
                    self.set_period(*p);
                }
                EventResult::Handled
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.cycle_period(false);
                EventResult::Handled
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.cycle_period(true);
                EventResult::Handled
            }
            _ => EventResult::Ignored,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, _area: Rect) -> EventResult {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.move_selection(-1);
                EventResult::Handled
            }
            MouseEventKind::ScrollDown => {
                self.move_selection(1);
                EventResult::Handled
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // 1) Period toggle bar — cached row/col ranges from
                //    the last graph render. Try this first so a click
                //    that happens to land on a toggle isn't shadowed
                //    by a list-row hit.
                let toggle_hits = self
                    .state
                    .lock()
                    .expect("forex state poisoned")
                    .toggle_hits
                    .clone();
                if mouse.row == toggle_hits.row && !toggle_hits.ranges.is_empty() {
                    for (period, start, end) in &toggle_hits.ranges {
                        if mouse.column >= *start && mouse.column < *end {
                            self.set_period(*period);
                            return EventResult::Handled;
                        }
                    }
                }

                // 2) List rows — consult the cached per-row hit ranges.
                let hits = self
                    .state
                    .lock()
                    .expect("forex state poisoned")
                    .row_hits
                    .clone();
                let rows = self.all_rows();
                for (idx, hit) in hits.iter().enumerate() {
                    if mouse.row != hit.row {
                        continue;
                    }
                    // 2a) ↔ swap icon.
                    if hit.swap_present
                        && mouse.column >= hit.swap_start
                        && mouse.column < hit.swap_end
                    {
                        if let Some(code) = rows.get(idx).cloned() {
                            self.swap_primary(&code);
                        }
                        return EventResult::Handled;
                    }
                    // 2b) 📋 copy icon.
                    if hit.copy_present
                        && mouse.column >= hit.copy_start
                        && mouse.column < hit.copy_end
                    {
                        {
                            let mut st = self.state.lock().expect("forex state poisoned");
                            st.selected = idx;
                        }
                        self.copy_selected_to_clipboard();
                        return EventResult::Handled;
                    }
                    // 2c) Amount cell (primary row only).
                    if hit.amount_present
                        && mouse.column >= hit.amount_start
                        && mouse.column < hit.amount_end
                    {
                        {
                            let mut st = self.state.lock().expect("forex state poisoned");
                            st.selected = idx;
                        }
                        self.enter_edit_mode();
                        return EventResult::Handled;
                    }
                    // 2d) Fallback: anywhere on the row's select range
                    //     = select that row.
                    if mouse.column >= hit.select_start && mouse.column < hit.select_end {
                        let changed = {
                            let mut st = self.state.lock().expect("forex state poisoned");
                            let prev = st.selected;
                            st.selected = idx;
                            idx != prev
                        };
                        if changed {
                            self.persist_runtime_state();
                        }
                        return EventResult::Handled;
                    }
                }
                EventResult::Ignored
            }
            _ => EventResult::Ignored,
        }
    }

    fn handle_command(&mut self, cmd: &str, args: &[&str]) -> Result<bool> {
        match cmd {
            "fx" | "forex" => {
                self.handle_fx_command(args)?;
                Ok(true)
            }
            "refresh" => {
                self.mark_dirty();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn keybindings(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("↑ / ↓ / j / k", "select currency"),
            ("← / → / h / l", "cycle graph period"),
            ("1-9", "set graph period directly"),
            ("e", "edit amount (Enter commits, Esc cancels)"),
            ("c", "reset amount to canonical unit"),
            ("Enter / s", "swap selected currency into primary slot"),
            ("y", "yank selected value to clipboard (OSC 52)"),
            ("o", "open pair details on Yahoo Finance"),
            ("r", "force refresh"),
            ("x", "clear :fx <code> lookup"),
            ("-", "remove the selected currency (with confirmation)"),
            ("+", "add the :fx lookup currency to the right list"),
            ("click ↔", "swap that currency to primary"),
            ("click 📋", "yank that row's value"),
            ("click code", "select that row"),
            ("click toggle", "switch graph period"),
            (":fx <code>", "add currency to Lookup section"),
        ]
    }

    fn config(&self) -> serde_json::Value {
        serde_json::json!({
            "primary": self.primary,
            "watchlist": self.config.watchlist,
            "poll_interval_secs": self.config.poll_interval_secs,
            "period": self.period.label(),
            "amount": self.amount,
        })
    }

    fn apply_config(&mut self, config: serde_json::Value) -> Result<()> {
        let new_config: ForexConfig =
            serde_json::from_value(config).context("invalid forex config payload")?;
        let app_theme = self.app_theme.clone();
        let cache = self.cache.clone();
        let instance = self.instance.clone();
        *self = Self::with_config(instance, new_config, app_theme, cache);
        Ok(())
    }

    fn set_app_theme(&mut self, theme: Arc<Theme>) {
        self.theme = theme.with_overrides(&self.config.colors);
        self.app_theme = theme;
    }

    fn poll_snapshot(&self) -> Option<crate::polling::PollSnapshot> {
        Some(
            self.state
                .lock()
                .expect("forex state poisoned")
                .poll
                .snapshot(),
        )
    }

    fn shortcut_preferences(&self) -> &[char] {
        &self.shortcut_prefs
    }

    fn set_shortcut(&mut self, shortcut: Option<char>) {
        self.shortcut = shortcut;
    }

    fn shortcut(&self) -> Option<char> {
        self.shortcut
    }

    fn title_metadata(&self) -> Option<String> {
        self.title_metadata_string()
    }
}

impl ForexWidget {
    /// "Remove <code>?" overlay modal. Mirrors the stocks widget's
    /// equivalent so the gesture is consistent across both list
    /// widgets.
    fn render_confirm_modal(&self, frame: &mut Frame, parent: Rect, code: &str) {
        crate::ui::modal::render(
            frame,
            parent,
            &self.theme,
            crate::ui::modal::ConfirmModal {
                title: " Remove currency? ",
                target: code,
                hint: None,
                max_width: 48,
            },
        );
    }

    fn title_metadata_string(&self) -> Option<String> {
        let n = self.config.watchlist.len();
        Some(format!("{} · {n} pairs", self.primary))
    }

    fn transient_present(&self) -> bool {
        self.state
            .lock()
            .expect("forex state poisoned")
            .transient_code
            .is_some()
    }

    fn handle_key_in_edit_mode(&mut self, key: KeyEvent) -> EventResult {
        match key.code {
            KeyCode::Enter => {
                let _changed = self.commit_edit();
                EventResult::Handled
            }
            KeyCode::Esc => {
                self.cancel_edit();
                EventResult::Handled
            }
            KeyCode::Backspace => {
                let mut st = self.state.lock().expect("forex state poisoned");
                if let Some(buf) = st.editing_amount.as_mut() {
                    buf.pop();
                }
                EventResult::Handled
            }
            KeyCode::Char(c) if c.is_ascii_digit() || c == '.' || c == ',' => {
                let mut st = self.state.lock().expect("forex state poisoned");
                if let Some(buf) = st.editing_amount.as_mut() {
                    // Treat `,` as `.` (locale grace) and reject a
                    // second decimal point so the parser doesn't fail
                    // commit.
                    let to_push = if c == ',' { '.' } else { c };
                    if to_push == '.' && buf.contains('.') {
                        return EventResult::Handled;
                    }
                    buf.push(to_push);
                }
                EventResult::Handled
            }
            _ => EventResult::Handled, // swallow everything while editing
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Rendering helpers — list, graph, stats
// ─────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn render_list_panel<F>(
    frame: &mut Frame,
    area: Rect,
    rows: &[String],
    primary: &str,
    // Index in `rows` where the crypto section begins. Equals
    // `rows.len()` when no crypto alternates are configured —
    // the renderer then never emits a `── Crypto ──` header.
    crypto_row_start: usize,
    amount: f64,
    editing: Option<&str>,
    quotes: &HashMap<String, QuoteState>,
    selected: usize,
    // Row index (in `rows`) whose 📋 icon should render as the
    // post-copy ✅ pulse. Caller is responsible for expiring this
    // against `COPY_FEEDBACK_TTL` before passing — `None` means no
    // pulse this frame.
    copy_pulse: Option<usize>,
    has_transient: bool,
    current_scroll: usize,
    theme: &Theme,
    row_value: F,
) -> (usize, Vec<RowHits>)
where
    F: Fn(&str, &HashMap<String, QuoteState>) -> Option<f64>,
{
    // Reserve the bottom row of the area for the global footer hint;
    // the list itself draws into `usable_h` rows above it.
    let usable_h = area.height.saturating_sub(1) as usize;

    // Build the line list + per-row hit-rect data first so we can
    // honor the scroll math without re-running the layout.
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows.len() + 4);
    let mut row_to_line: Vec<usize> = Vec::with_capacity(rows.len());
    let mut row_hits: Vec<RowHits> = Vec::with_capacity(rows.len());
    // We'll compute screen-absolute hit columns after we know the
    // scroll value (since visible_y depends on it). For now, store the
    // *logical* line index — convert to absolute later.
    let mut hits_by_logical: Vec<(usize, RowHits)> = Vec::new();

    let mut currencies_header_emitted = false;
    let mut crypto_header_emitted = false;
    let mut transient_header_emitted = false;

    // Top padding: a blank row above the primary row gives the list
    // some vertical breathing room from the title border.
    lines.push(Line::from(""));

    for (i, code) in rows.iter().enumerate() {
        let is_primary = code == primary;
        // Emit the appropriate category header the first time we hit
        // each section. `build_alternates` guarantees fiat indices
        // come before crypto indices in the underlying alternates
        // list, so checking against `crypto_row_start` is enough.
        if !is_primary {
            let is_crypto_row = i >= crypto_row_start && !(has_transient && i == rows.len() - 1);
            if is_crypto_row && !crypto_header_emitted {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("── Crypto ──", theme.text_dim)));
                crypto_header_emitted = true;
            } else if !is_crypto_row && !currencies_header_emitted {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("── Currencies ──", theme.text_dim)));
                currencies_header_emitted = true;
            }
        }
        if has_transient && !transient_header_emitted && i == rows.len() - 1 && !is_primary {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "── Lookup (x to clear) ──",
                theme.text_dim,
            )));
            transient_header_emitted = true;
        }
        row_to_line.push(lines.len());
        let is_selected = i == selected;
        let value = if is_primary {
            Some(amount)
        } else {
            row_value(code, quotes)
        };
        let is_copy_pulsing = copy_pulse == Some(i);
        let (line, hit) = build_list_row(
            code,
            is_primary,
            is_selected,
            value,
            editing.filter(|_| is_primary),
            is_copy_pulsing,
            theme,
        );
        hits_by_logical.push((lines.len(), hit));
        lines.push(line);
    }

    // Pin the top-pad blank + the primary row so the primary is always
    // on screen. Without this, scrolling down to a watchlist row clamps
    // scroll past line 1 (primary) and entering edit mode draws the
    // amount cursor off-screen — the user sees nothing as they type.
    //
    // Layout produced by the loop above:
    //   lines[0] = top-pad blank
    //   lines[1] = primary row (always visible — pinned)
    //   lines[2] = blank spacer before "── Currencies ──"
    //   lines[3] = "── Currencies ──" header
    //   lines[4..] = watchlist rows, optional crypto header + rows,
    //                optional lookup header + row
    const PINNED_LINES: usize = 2;
    let pinned_h: usize = PINNED_LINES.min(usable_h);
    let scrollable_h: usize = usable_h.saturating_sub(pinned_h);

    // Selected row's line index, mapped to "rows beneath the pinned
    // block." `move_selection` keeps `selected >= 1` whenever there's
    // any watchlist, so `sel_line` is normally >= 4 (past the pinned
    // primary + the blank + header). On a primary-only widget,
    // `selected == 0` and the sel_line lives inside the pinned block —
    // we skip scroll math entirely.
    let scrollable_lines_count = lines.len().saturating_sub(PINNED_LINES);
    let sel_line = row_to_line.get(selected).copied().unwrap_or(0);
    let mut scroll = current_scroll;
    if sel_line >= PINNED_LINES {
        let sel_rel = sel_line - PINNED_LINES;
        if sel_rel < scroll {
            scroll = sel_rel;
        }
        if scrollable_h > 0 && sel_rel >= scroll + scrollable_h {
            // Cushion can host the final scrollable line — when the
            // user selects it, don't shift the viewport up. Without
            // this, scrolling onto the last currency pushes the
            // first visible one out of view even though it was
            // already on the cushion.
            let is_last_line = sel_rel + 1 == scrollable_lines_count;
            scroll = if is_last_line {
                sel_rel.saturating_sub(scrollable_h)
            } else {
                sel_rel + 1 - scrollable_h
            };
        }
    } else {
        scroll = 0;
    }
    let max_scroll = scrollable_lines_count.saturating_sub(scrollable_h.max(1));
    if scroll > max_scroll {
        scroll = max_scroll;
    }

    let pinned_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: pinned_h as u16,
    };
    if pinned_h > 0 {
        let pinned_visible: Vec<Line<'static>> = lines.iter().take(pinned_h).cloned().collect();
        frame.render_widget(Paragraph::new(pinned_visible), pinned_rect);
    }

    let scrollable_rect = Rect {
        x: area.x,
        y: area.y + pinned_h as u16,
        width: area.width,
        height: scrollable_h as u16,
    };
    if scrollable_h > 0 {
        let start = PINNED_LINES + scroll;
        let end = (start + scrollable_h).min(lines.len());
        if end > start {
            let scrollable_visible: Vec<Line<'static>> = lines
                .iter()
                .skip(start)
                .take(end - start)
                .cloned()
                .collect();
            frame.render_widget(Paragraph::new(scrollable_visible), scrollable_rect);
        }
    }

    // Cushion row reserved by `usable_h = area.height - 1`:
    //   - 0 hidden → blank.
    //   - exactly 1 hidden → render that one line on the cushion
    //     (saves the user a scroll for an indicator that pointed
    //     at one item anyway).
    //   - 2+ hidden → centered `↓` arrow.
    let hidden_below = scrollable_lines_count.saturating_sub(scroll + scrollable_h);
    if area.height > 0 {
        let cushion_rect = Rect {
            x: area.x,
            y: area.y + area.height - 1,
            width: area.width,
            height: 1,
        };
        if hidden_below == 1 {
            let next_idx = PINNED_LINES + scroll + scrollable_h;
            if let Some(line) = lines.get(next_idx) {
                frame.render_widget(Paragraph::new(line.clone()), cushion_rect);
            }
        } else if hidden_below >= 2 {
            let arrow = Line::from(Span::styled("↓", theme.text_dim)).alignment(Alignment::Center);
            frame.render_widget(Paragraph::new(arrow), cushion_rect);
        }
    }

    // Translate logical line indices to screen-absolute row positions.
    // Pinned lines (idx 0..PINNED_LINES) map directly. Scrollable lines
    // honor `scroll`; anything outside the visible window gets a
    // never-matching placeholder.
    for (line_idx, mut hit) in hits_by_logical.into_iter() {
        let screen_row = if line_idx < PINNED_LINES {
            if line_idx >= pinned_h {
                row_hits.push(RowHits::default());
                continue;
            }
            pinned_rect.y + line_idx as u16
        } else {
            let rel = line_idx - PINNED_LINES;
            if rel < scroll || rel >= scroll + scrollable_h {
                row_hits.push(RowHits::default());
                continue;
            }
            scrollable_rect.y + (rel - scroll) as u16
        };
        hit.row = screen_row;
        // Hit columns are written relative to area.x when built; shift
        // them into screen-absolute by adding area.x.
        hit.select_start = hit.select_start.saturating_add(area.x);
        hit.select_end = hit.select_end.saturating_add(area.x);
        if hit.swap_present {
            hit.swap_start = hit.swap_start.saturating_add(area.x);
            hit.swap_end = hit.swap_end.saturating_add(area.x);
        }
        if hit.copy_present {
            hit.copy_start = hit.copy_start.saturating_add(area.x);
            hit.copy_end = hit.copy_end.saturating_add(area.x);
        }
        if hit.amount_present {
            hit.amount_start = hit.amount_start.saturating_add(area.x);
            hit.amount_end = hit.amount_end.saturating_add(area.x);
        }
        row_hits.push(hit);
    }

    (scroll, row_hits)
}

/// Render one list row. Returns the styled `Line` and a `RowHits`
/// whose columns are written **relative to the panel's `area.x`**;
/// caller offsets them into screen-absolute later.
///
/// Visual layout (cells, left → right):
///   `[marker 2][code 5][swap 2][value 12][copy 2]` — total 23 cells.
/// Icons sit next to their semantic target: `↔` next to the code (the
/// thing it swaps), `📋` next to the value (the thing it copies).
fn build_list_row(
    code: &str,
    is_primary: bool,
    is_selected: bool,
    value: Option<f64>,
    editing: Option<&str>,
    is_copy_pulsing: bool,
    theme: &Theme,
) -> (Line<'static>, RowHits) {
    const MARKER_W: u16 = 2;
    const CODE_W: u16 = 5;
    const SWAP_W: u16 = 2;
    const VALUE_W: u16 = 12;
    /// 1-cell gap between the value column and the 📋 icon so the
    /// number doesn't kiss the emoji. Rendered as plain whitespace on
    /// every row including the primary (where the 📋 itself is absent).
    const VALUE_COPY_GAP_W: u16 = 1;
    const COPY_W: u16 = 2;

    // Primary has no marker — it's the topmost row and never
    // "selected" since the select-traversal skips it. Alternates get
    // a leading `▸` when highlighted, matching Stocks' selection carat.
    let marker = if is_primary {
        "  "
    } else if is_selected {
        "▸ "
    } else {
        "  "
    };
    let code_str = format!("{:<width$}", code, width = CODE_W as usize);
    // Primary row reuses the swap / copy slots (which would otherwise
    // be blank) to host `[` / `]` brackets that frame the amount cell
    // as a visual "this is editable" cue. Alternates get the real
    // ↔ / 📋 icons in the same slots.
    let (swap_str, swap_present) = if is_primary {
        (" [".to_string(), false)
    } else {
        ("↔ ".to_string(), true)
    };
    let (copy_str, copy_present) = if is_primary {
        ("] ".to_string(), false)
    } else if is_copy_pulsing {
        // Post-copy pulse: render ✅ in place of 📋 for the row that
        // was just yanked. Same 2-cell footprint so the hit ranges
        // computed below stay valid — the user can click it again
        // mid-pulse and get another copy.
        ("✅".to_string(), true)
    } else {
        ("📋".to_string(), true)
    };
    let value_str = match value {
        Some(v) if is_primary => match editing {
            Some(buf) => fit_edit_buffer_right(buf, VALUE_W as usize),
            None => format_amount(v),
        },
        Some(v) => format!("{:>width$.4}", v, width = VALUE_W as usize),
        None => format!("{:>width$}", "…", width = VALUE_W as usize),
    };

    // Hit ranges (relative to panel x). Caller adds area.x to convert
    // these into screen-absolute later. End columns are exclusive.
    let mut col = MARKER_W;
    // Marker + code own cols [0..MARKER_W+CODE_W); the select range
    // below covers them through end-of-value so a click anywhere
    // outside the icon hot-zones selects the row.
    col += CODE_W;
    let swap_start = col;
    col += SWAP_W;
    let swap_end = col;
    let value_start = col;
    col += VALUE_W;
    let value_end = col;
    col += VALUE_COPY_GAP_W; // breathing room before the 📋 icon
    let copy_start = col;
    col += COPY_W;
    let copy_end = col;

    // Styling
    let marker_style = if is_selected {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.text_dim
    };
    let code_style = if is_selected {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let icon_dim = theme.text_dim;
    // Bracket frame around the primary's amount cell: dim when idle
    // (subtle hint that the cell is editable), bright when in edit
    // mode (clear "you're modifying this" signal).
    let frame_style = if is_primary && editing.is_some() {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.text_dim
    };
    let value_style = if editing.is_some() && is_primary {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else if is_selected {
        Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD)
    } else if is_primary {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };

    // Style routing: on the primary row the swap / copy slots host the
    // `[` / `]` frame and use frame_style; on alternates they're real
    // icons and stay dim. The gap between value and copy normally
    // renders as a plain space, but during edit mode it hosts the `▏`
    // cursor so the digits inside the field stay right-aligned at the
    // same columns they occupy in non-edit mode.
    let swap_style = if is_primary { frame_style } else { icon_dim };
    let copy_style = if is_primary { frame_style } else { icon_dim };
    let gap_span = if is_primary && editing.is_some() {
        Span::styled("▏", frame_style)
    } else {
        Span::raw(" ") // VALUE_COPY_GAP_W
    };
    let line = Line::from(vec![
        Span::styled(marker.to_string(), marker_style),
        Span::styled(code_str, code_style),
        Span::styled(swap_str, swap_style),
        Span::styled(value_str, value_style),
        gap_span,
        Span::styled(copy_str, copy_style),
    ]);

    // Select-on-click hit zone: any non-icon cell on the row. We
    // collapse it to an empty range on the primary row so a body
    // click there is a no-op — the primary row isn't highlightable,
    // only its amount cell is interactive (handled by the separate
    // `amount_present` hit below).
    let (select_start, select_end) = if is_primary {
        (0, 0)
    } else {
        // marker + code + swap + value (icons take priority — see the
        // hit-test order in handle_mouse, swap_start/end and
        // copy_start/end are checked before the select range)
        (0, value_end)
    };
    // Amount-cell click zone. On the primary row we extend it to
    // cover the `[` and `]` bracket slots so clicking the visible
    // frame also enters edit mode — users don't have to aim at the
    // value text exactly. On alternates it's unused (amount_present =
    // false) so the range is academic.
    let (amount_start, amount_end) = if is_primary {
        (swap_start, copy_end)
    } else {
        (value_start, value_end)
    };
    let hit = RowHits {
        row: 0, // caller sets after scroll math
        select_start,
        select_end,
        swap_start,
        swap_end,
        swap_present,
        copy_start,
        copy_end,
        copy_present,
        amount_start,
        amount_end,
        amount_present: is_primary,
    };
    (line, hit)
}

#[allow(clippy::too_many_arguments)]
// `primary_unit` is the canonical display unit for the primary currency
// (USD=1, JPY=100, KRW=1000, …). Rate-shaped values rendered in the
// header and on the y-axis are multiplied by it so "1 KRW = 0.0007 USD"
// becomes "1000 KRW = 0.7 USD" — much easier to read for currencies
// where 1 unit is fractional cents.
#[allow(clippy::too_many_arguments)]
fn render_graph_panel(
    frame: &mut Frame,
    area: Rect,
    selected: Option<&str>,
    primary: &str,
    primary_unit: f64,
    quotes: &HashMap<String, QuoteState>,
    period: Period,
    show_high_low_lines: bool,
    theme: &Theme,
) -> ToggleHits {
    if area.width < 4 || area.height < 4 {
        return ToggleHits::default();
    }
    let toggle_row_y = area.y + 1;
    let toggle_hits = render_period_toggle_bar(
        frame,
        Rect {
            x: area.x,
            y: toggle_row_y,
            width: area.width,
            height: 1,
        },
        period,
        theme,
    );

    // For the primary row, there's no pair to chart — show a hint.
    let target = selected.unwrap_or("");
    if target == primary || target.is_empty() {
        let msg = if target.is_empty() {
            "Select a currency".to_string()
        } else {
            format!("{primary} is the primary — pick another row to chart its rate")
        };
        let para = Paragraph::new(Line::from(Span::styled(msg, theme.text_dim)))
            .alignment(Alignment::Center);
        let centered = Rect {
            x: area.x,
            y: area.y + area.height / 2,
            width: area.width,
            height: 1,
        };
        frame.render_widget(para, centered);
        return toggle_hits;
    }

    let symbol = YahooForexProvider::symbol_for(primary, target);
    let quote = match quotes.get(&symbol) {
        Some(QuoteState::Ready(q)) => q.as_ref(),
        _ => {
            let msg = format!("Loading {primary}/{target}…");
            let para = Paragraph::new(Line::from(Span::styled(msg, theme.text_dim)))
                .alignment(Alignment::Center);
            let centered = Rect {
                x: area.x,
                y: area.y + area.height / 2,
                width: area.width,
                height: 1,
            };
            frame.render_widget(para, centered);
            return toggle_hits;
        }
    };

    let header_h = 2u16;
    let xaxis_h = 1u16;
    let plot_top = area.y + header_h;
    let plot_h = area.height.saturating_sub(header_h + xaxis_h);

    let (chg, pct) = period_change(quote, period);
    let (color, glyph) = if chg >= 0.0 {
        (Color::Green, '▲')
    } else {
        (Color::Red, '▼')
    };
    // Scale the header's rate + absolute-change values by the
    // primary's canonical unit so micro-rates (KRW, IDR, VND) display
    // at a human-readable magnitude. The percentage change is a ratio
    // and stays as-is.
    let scaled_price = quote.price * primary_unit;
    let scaled_chg = chg * primary_unit;
    let unit_label = format_unit_count(primary_unit);
    let header = Line::from(vec![
        Span::styled(
            format!("{unit_label} {primary} = {:.4} {target}", scaled_price),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!(
                "{glyph} {:+.4} ({:+.2}%) {}",
                scaled_chg,
                pct,
                period.label()
            ),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(header),
        Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        },
    );

    if plot_h == 0 || quote.series.is_empty() {
        return toggle_hits;
    }

    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for v in &quote.series {
        if *v < min {
            min = *v;
        }
        if *v > max {
            max = *v;
        }
    }
    if min == max {
        min -= 0.0001;
        max += 0.0001;
    }

    const Y_LABEL_W: u16 = 9;
    let plot_x = area.x + Y_LABEL_W;
    let plot_w = area.width.saturating_sub(Y_LABEL_W);
    if plot_w < 4 {
        return toggle_hits;
    }
    for row in label_rows(plot_h) {
        let frac = row as f64 / (plot_h as f64 - 1.0).max(1.0);
        // Scale the y-axis tick value by the primary's canonical unit
        // so it matches the header. The graph trace itself stays
        // pinned to the raw `[min, max]` series — only the labels
        // are scaled, which is fine since scaling is linear and the
        // visual position of each tick is unchanged.
        let v = (max - frac * (max - min)) * primary_unit;
        let rect = Rect {
            x: area.x,
            y: plot_top + row,
            width: Y_LABEL_W,
            height: 1,
        };
        let label = format!("{:>7.4} ", v);
        frame.render_widget(Paragraph::new(Span::styled(label, theme.text_dim)), rect);
    }

    let trace_w = if matches!(period, Period::YearToDate) {
        // YTD: x-axis spans Jan→Dec but the trace only covers Jan→today.
        // Without this clamp the YTD series would get stretched across
        // the full plot width, visually claiming data through Dec when
        // there isn't any.
        use chrono::Datelike;
        let now = chrono::Local::now();
        let day_of_year = now.ordinal() as f64; // 1..=366
        let days_in_year = if is_leap_year(now.year()) {
            366.0
        } else {
            365.0
        };
        let frac = (day_of_year / days_in_year).clamp(0.0, 1.0);
        let w = (plot_w as f64 * frac).round() as u16;
        w.clamp(2, plot_w)
    } else {
        // 1D fills the full width — Yahoo's `range=1d` returns exactly
        // the last 24h of bars for FX (24/5 means no overnight gap to
        // pad around), so the trace's right edge IS now. Long-period
        // views (1W .. 10Y) likewise fill the full plot.
        plot_w
    };

    // 1W is a trailing 7-calendar-day window anchored to today's local
    // midnight (so today is at the right, and 6 days ago at midnight
    // sits at the left edge — e.g. on Friday the leftmost label is
    // Saturday). Because FX trades 24/5, the actual data has a ~48h
    // gap on Sat/Sun that doesn't carry bars; rather than letting the
    // braille renderer stretch the available data uniformly across
    // the plot, we resample the series onto a uniform time grid so
    // each column corresponds to a fixed point in the 7-day window.
    // The Sat/Sun-morning slots that fall before FX reopens use the
    // first known value (the chart shows a flat segment there,
    // accurately representing "no movement"). Day-boundary markers
    // land at the midnight of each of the 7 days.
    let week_window: Option<(Vec<f64>, Vec<(usize, String)>)> = if matches!(period, Period::Week) {
        use chrono::{Datelike, Timelike};
        let now_local = chrono::Local::now();
        let today_midnight = now_local
            .with_hour(0)
            .and_then(|t| t.with_minute(0))
            .and_then(|t| t.with_second(0))
            .and_then(|t| t.with_nanosecond(0))
            .unwrap_or(now_local);
        let window_start_dt = today_midnight - chrono::Duration::days(6);
        let window_start_ts = window_start_dt.timestamp();
        let window_end_ts = now_local.timestamp();
        let window_secs = (window_end_ts - window_start_ts) as f64;
        if window_secs <= 0.0 || quote.series.is_empty() || plot_w == 0 {
            None
        } else {
            let plot_w_usize = plot_w as usize;
            let n = quote.series_timestamps.len();
            let first_val = quote
                .series
                .first()
                .copied()
                .unwrap_or(quote.previous_close);
            let first_ts = quote.series_timestamps.first().copied().unwrap_or(i64::MAX);
            let mut resampled: Vec<f64> = Vec::with_capacity(plot_w_usize);
            let mut bar_idx: usize = 0;
            for col in 0..plot_w_usize {
                let frac = if plot_w_usize > 1 {
                    col as f64 / (plot_w_usize - 1) as f64
                } else {
                    0.0
                };
                let slot_ts = window_start_ts + (frac * window_secs) as i64;
                // Walk forward while the next bar's timestamp is still
                // ≤ slot_ts; bar_idx ends up pointing at the most
                // recent bar at or before slot_ts.
                while bar_idx + 1 < n && quote.series_timestamps[bar_idx + 1] <= slot_ts {
                    bar_idx += 1;
                }
                let value = if slot_ts < first_ts {
                    first_val
                } else {
                    quote.series.get(bar_idx).copied().unwrap_or(first_val)
                };
                resampled.push(value);
            }
            let mut markers: Vec<(usize, String)> = Vec::with_capacity(7);
            for i in 0..7 {
                let day_midnight = window_start_dt + chrono::Duration::days(i);
                let offset = (day_midnight.timestamp() - window_start_ts) as f64;
                if offset < 0.0 || offset > window_secs {
                    continue;
                }
                let frac = offset / window_secs;
                let col = (frac * (plot_w as f64 - 1.0)).round() as i64;
                if col < 0 || col >= plot_w as i64 {
                    continue;
                }
                let label = match day_midnight.weekday() {
                    chrono::Weekday::Mon => "Mon",
                    chrono::Weekday::Tue => "Tue",
                    chrono::Weekday::Wed => "Wed",
                    chrono::Weekday::Thu => "Thu",
                    chrono::Weekday::Fri => "Fri",
                    chrono::Weekday::Sat => "Sat",
                    chrono::Weekday::Sun => "Sun",
                };
                markers.push((col as usize, label.to_string()));
            }
            Some((resampled, markers))
        }
    } else {
        None
    };

    let series_for_braille: &[f64] = match &week_window {
        Some((resampled, _)) => resampled.as_slice(),
        None => &quote.series,
    };
    let rows = braille::render_series(series_for_braille, plot_h, trace_w, min, max);
    for (i, row) in rows.iter().enumerate() {
        let rect = Rect {
            x: plot_x,
            y: plot_top + i as u16,
            width: trace_w,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                row.clone(),
                Style::default().fg(if chg >= 0.0 {
                    Color::LightGreen
                } else {
                    Color::LightRed
                }),
            )),
            rect,
        );
    }

    // Anchor line at the start-of-period value: previous-close for 1D
    // (standard intraday convention), otherwise the first sample of
    // the visible series. Painted in dim yellow so it stays visible
    // against the trace without competing for attention.
    let anchor_value = if matches!(period, Period::Day) {
        quote.previous_close
    } else {
        quote
            .series
            .first()
            .copied()
            .unwrap_or(quote.previous_close)
    };
    draw_reference_line(
        frame,
        plot_x,
        plot_top,
        plot_h,
        plot_w,
        min,
        max,
        &rows,
        anchor_value,
        '┄',
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::DIM),
    );

    if show_high_low_lines && !matches!(period, Period::Day) {
        let faint = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM);
        draw_reference_line(
            frame, plot_x, plot_top, plot_h, plot_w, min, max, &rows, max, '┈', faint,
        );
        draw_reference_line(
            frame, plot_x, plot_top, plot_h, plot_w, min, max, &rows, min, '┈', faint,
        );
    }

    // 1D: vertical time-marker guides at 6-hour clock intervals walking
    // back from the most recent whole hour. The right edge of the plot
    // is "now", the left edge is 24h ago — so a 13:00 marker when the
    // wall clock reads 13:45 sits 45 minutes (≈ 3% of the plot width)
    // in from the right; the next markers fall 6 / 12 / 18 hours back
    // from there.
    let day_markers: Vec<(usize, String)> = if matches!(period, Period::Day) {
        use chrono::Timelike;
        let now = chrono::Local::now();
        let anchor = now
            .with_minute(0)
            .and_then(|t| t.with_second(0))
            .and_then(|t| t.with_nanosecond(0))
            .unwrap_or(now);
        let mut out: Vec<(usize, String)> = Vec::new();
        for i in 0..4 {
            let marker = anchor - chrono::Duration::hours(i * 6);
            let secs_before_now = (now - marker).num_seconds().max(0) as f64;
            if secs_before_now > 86_400.0 {
                continue;
            }
            let frac_from_left = 1.0 - secs_before_now / 86_400.0;
            let col = (frac_from_left * (plot_w as f64 - 1.0)).round() as i64;
            if col < 0 || col >= plot_w as i64 {
                continue;
            }
            out.push((col as usize, marker.format("%H:%M").to_string()));
        }
        out
    } else {
        Vec::new()
    };

    // Calendar-aligned annotations for periods 1M and longer. 1D uses
    // its own clock-time markers, 1W uses week_window's day markers,
    // and `period_annotations` returns an empty list for either case.
    // Legacy caches (pre-`series_timestamps`) also yield an empty list
    // and the renderer falls back to the static label set below.
    let annotations = if matches!(period, Period::Week) {
        Vec::new()
    } else {
        period_annotations(period, &quote.series_timestamps)
    };
    if !annotations.is_empty() && quote.series_timestamps.len() >= 2 {
        let n = quote.series_timestamps.len();
        let faint = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM);
        for ann in &annotations {
            // Skip column 0 — the left edge is implicitly the start
            // of the first unit; drawing a guide there would overlay
            // the y-axis labels and look noisy.
            if ann.bar_index == 0 {
                continue;
            }
            let frac = ann.bar_index as f64 / (n - 1) as f64;
            let col = (frac * (trace_w as f64 - 1.0)).round() as u16;
            let col = col.min(trace_w.saturating_sub(1));
            draw_vertical_guide(frame, plot_x + col, plot_top, plot_h, &rows, col, faint);
        }
    }

    for (col, _) in &day_markers {
        draw_vertical_guide(
            frame,
            plot_x + *col as u16,
            plot_top,
            plot_h,
            &rows,
            *col as u16,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        );
    }

    if let Some((_, week_markers)) = &week_window {
        let faint = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM);
        for (col, _) in week_markers {
            // Same y-axis-overlap consideration as the annotation path:
            // skip column 0 so the Sat guide doesn't sit on top of the
            // y-axis labels. The label itself still renders below in
            // the x-axis row, where the y-axis labels aren't an issue.
            if *col == 0 {
                continue;
            }
            draw_vertical_guide(
                frame,
                plot_x + *col as u16,
                plot_top,
                plot_h,
                &rows,
                *col as u16,
                faint,
            );
        }
    }

    // x-axis labels
    let xaxis_rect = Rect {
        x: plot_x,
        y: plot_top + plot_h,
        width: plot_w,
        height: 1,
    };
    // 1D drives labels off the clock-time markers above; 1W and longer
    // drive labels off the annotation list so the text lines up under
    // each vertical guide. Legacy caches (empty `series_timestamps`)
    // fall back to the static label set per period.
    let line = if matches!(period, Period::Day) {
        // 1D positions labels at the same columns the vertical guides
        // sit at, so the text reads as labeling the line above.
        let items: Vec<(usize, &str)> = day_markers.iter().map(|(c, l)| (*c, l.as_str())).collect();
        lay_out_x_axis_labels_at_cols(&items, plot_w as usize)
    } else if let Some((_, week_markers)) = &week_window {
        // 1W: 7 day-of-week labels under their guide columns.
        let items: Vec<(usize, &str)> =
            week_markers.iter().map(|(c, l)| (*c, l.as_str())).collect();
        lay_out_x_axis_labels_at_cols(&items, plot_w as usize)
    } else if !annotations.is_empty() && quote.series_timestamps.len() >= 2 {
        // Place each annotation's label at the column matching its
        // vertical guide. Every annotation lands a label, including
        // the first (bar_index 0) — the leftmost label sits at column
        // 0, so the user sees "Mon" or "Jan" at the start of the
        // window even though the corresponding guide above was
        // skipped to dodge the y-axis labels.
        let n = quote.series_timestamps.len();
        let cols: Vec<(usize, &str)> = annotations
            .iter()
            .map(|ann| {
                let frac = if n <= 1 {
                    0.0
                } else {
                    ann.bar_index as f64 / (n - 1) as f64
                };
                let col = (frac * (trace_w as f64 - 1.0)).round() as usize;
                (
                    col.min(trace_w.saturating_sub(1) as usize),
                    ann.label.as_str(),
                )
            })
            .collect();
        lay_out_x_axis_labels_at_cols(&cols, plot_w as usize)
    } else {
        // Legacy fallback for pre-`series_timestamps` cache snapshots:
        // static label sets per period. Removable once all caches have
        // refreshed at least once with timestamps populated.
        let labels: Vec<String> = match period {
            Period::Day => Vec::new(), // unreachable
            Period::Week => str_labels(&["Mon", "Tue", "Wed", "Thu", "Fri"]),
            Period::Month => str_labels(&["wk1", "wk2", "wk3", "wk4"]),
            Period::SixMonth => str_labels(&["1mo", "2mo", "3mo", "4mo", "5mo", "6mo"]),
            Period::YearToDate => str_labels(&["Jan", "Mar", "May", "Jul", "Sep", "Nov", "Dec"]),
            Period::Year => rolling_year_month_labels(chrono::Local::now().date_naive()),
            Period::ThreeYear => str_labels(&["-3y", "-2y", "-1y", "now"]),
            Period::FiveYear => str_labels(&["-5y", "-4y", "-3y", "-2y", "-1y", "now"]),
            Period::TenYear => str_labels(&["-10y", "-8y", "-6y", "-4y", "-2y", "now"]),
        };
        let label_refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        lay_out_x_axis_labels(&label_refs, plot_w as usize)
    };
    frame.render_widget(
        Paragraph::new(Span::styled(line, theme.text_dim)),
        xaxis_rect,
    );

    toggle_hits
}

/// Render the period toggle bar and return the screen-absolute column
/// ranges for each rendered toggle so `handle_mouse` can route a click
/// on `[1Y]` straight into `set_period`.
fn render_period_toggle_bar(
    frame: &mut Frame,
    area: Rect,
    active: Period,
    theme: &Theme,
) -> ToggleHits {
    if area.width == 0 {
        return ToggleHits {
            row: area.y,
            ranges: Vec::new(),
        };
    }
    let active_idx = Period::ALL.iter().position(|p| *p == active).unwrap_or(0);
    let widths: Vec<u16> = Period::ALL
        .iter()
        .map(|p| (p.label().len() as u16) + 2 + 1)
        .collect();
    let total: u16 = widths.iter().sum::<u16>().saturating_sub(1);
    let mut spans: Vec<Span<'_>> = vec![Span::raw(" ")];
    let mut ranges: Vec<(Period, u16, u16)> = Vec::with_capacity(Period::ALL.len());
    // Cursor at start of next span we're about to push, relative to
    // `area.x`. Used to record each `[label]` toggle's screen range.
    let mut cursor: u16 = area.x + 1; // leading raw space
    if (total + 2) <= area.width {
        for (i, p) in Period::ALL.iter().enumerate() {
            let style = if i == active_idx {
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme.text_dim
            };
            let label = format!("[{}]", p.label());
            let label_w = label.chars().count() as u16;
            ranges.push((*p, cursor, cursor + label_w));
            cursor += label_w;
            spans.push(Span::styled(label, style));
            if i + 1 < Period::ALL.len() {
                spans.push(Span::raw(" "));
                cursor += 1;
            }
        }
    } else {
        let budget = area.width.saturating_sub(4);
        let mut start = active_idx;
        let mut end = active_idx + 1;
        let mut used = widths[active_idx];
        while end < Period::ALL.len() && used + widths[end] <= budget {
            used += widths[end];
            end += 1;
        }
        while start > 0 && used + widths[start - 1] <= budget {
            used += widths[start - 1];
            start -= 1;
        }
        let dim = theme.text_dim;
        if start > 0 {
            spans.push(Span::styled("‹", dim));
            spans.push(Span::raw(" "));
            cursor += 2;
        }
        for i in start..end {
            let style = if i == active_idx {
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                dim
            };
            let label = format!("[{}]", Period::ALL[i].label());
            let label_w = label.chars().count() as u16;
            ranges.push((Period::ALL[i], cursor, cursor + label_w));
            cursor += label_w;
            spans.push(Span::styled(label, style));
            if i + 1 < end {
                spans.push(Span::raw(" "));
                cursor += 1;
            }
        }
        if end < Period::ALL.len() {
            spans.push(Span::raw(" "));
            spans.push(Span::styled("›", dim));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    ToggleHits {
        row: area.y,
        ranges,
    }
}

// `primary_unit` — same scaling factor as the graph (see
// `render_graph_panel`). All rate-shaped stats (Rate, Prev Close, Day
// O/H/L, Day Δ absolute, 52w H/L) get multiplied by this; ratios
// (% change, vs-H/L, volatility) stay raw.
fn render_stats_panel(
    frame: &mut Frame,
    area: Rect,
    selected: Option<&str>,
    primary: &str,
    primary_unit: f64,
    quotes: &HashMap<String, QuoteState>,
    theme: &Theme,
) {
    let Some(target) = selected else {
        let para =
            Paragraph::new(Span::styled("(no stats)", theme.text_dim)).alignment(Alignment::Center);
        frame.render_widget(para, area);
        return;
    };
    if target == primary {
        let para = Paragraph::new(Span::styled("(primary — pick another row)", theme.text_dim))
            .alignment(Alignment::Center);
        frame.render_widget(para, area);
        return;
    }
    let symbol = YahooForexProvider::symbol_for(primary, target);
    let q = match quotes.get(&symbol) {
        Some(QuoteState::Ready(q)) => q.as_ref(),
        _ => {
            let para = Paragraph::new(Span::styled("(loading)", theme.text_dim))
                .alignment(Alignment::Center);
            frame.render_widget(para, area);
            return;
        }
    };

    let mut lines: Vec<Line<'_>> = Vec::new();
    // Top padding so the title doesn't kiss the top border. Stats
    // never approach the bottom of the cell so we don't need a
    // matching bottom pad.
    lines.push(Line::from(""));
    // Title surfaces the scaling factor when it's not 1 ("KRW/USD
    // (per 1000)") so the reader knows the numbers below are scaled
    // and matches what the graph header shows.
    let title = if (primary_unit - 1.0).abs() < 1e-9 {
        format!("{}/{}", primary, target)
    } else {
        format!(
            "{}/{} (per {})",
            primary,
            target,
            format_unit_count(primary_unit)
        )
    };
    lines.push(Line::from(Span::styled(title, theme.text_focused)));
    lines.push(Line::from(""));
    lines.push(stat_line(
        "Rate",
        &format!("{:.6}", q.price * primary_unit),
        theme,
    ));
    lines.push(stat_line(
        "Prev Close",
        &format!("{:.6}", q.previous_close * primary_unit),
        theme,
    ));
    if let (Some(o), Some(h), Some(l)) = (q.series.first().copied(), q.day_high, q.day_low) {
        lines.push(stat_line(
            "Day Open",
            &format!("{:.4}", o * primary_unit),
            theme,
        ));
        lines.push(stat_line(
            "Day H/L",
            &format!("{:.4} / {:.4}", h * primary_unit, l * primary_unit),
            theme,
        ));
    } else if let (Some(h), Some(l)) = (q.day_high, q.day_low) {
        lines.push(stat_line(
            "Day H/L",
            &format!("{:.4} / {:.4}", h * primary_unit, l * primary_unit),
            theme,
        ));
    }
    lines.push(stat_line(
        "Day Δ",
        &format!(
            "{:+.4} ({:+.2}%)",
            q.change() * primary_unit,
            q.change_pct()
        ),
        theme,
    ));
    if let (Some(h), Some(l)) = (q.fifty_two_week_high, q.fifty_two_week_low) {
        lines.push(stat_line(
            "52w H/L",
            &format!("{:.4} / {:.4}", h * primary_unit, l * primary_unit),
            theme,
        ));
        let from_h = (h - q.price) / h * 100.0;
        let from_l = (q.price - l) / l * 100.0;
        lines.push(stat_line(
            "vs H/L",
            &format!("{:+.2}% / {:+.2}%", -from_h, from_l),
            theme,
        ));
    }
    // 1-year change %: if the active period's series is long enough,
    // compare first and last sample. Otherwise display "—".
    if !q.series.is_empty() {
        let baseline = q.series.first().copied().unwrap_or(q.price);
        if baseline > 0.0 {
            let pct = (q.price - baseline) / baseline * 100.0;
            lines.push(stat_line("Period Δ", &format!("{pct:+.2}%"), theme));
        }
    }
    if let Some(vol) = rolling_volatility_30d(&q.series) {
        lines.push(stat_line("30d Vol", &format!("{:.4}%", vol * 100.0), theme));
    }
    lines.push(stat_line(
        "Updated",
        &q.fetched_at.format("%H:%M:%S").to_string(),
        theme,
    ));
    // 52-week range bar flows directly after the stats text with exactly two
    // blank lines of spacing. Cross pairs (no 52wk window) show "52w —".
    lines.push(Line::from(""));
    lines.push(Line::from(""));
    match (q.fifty_two_week_low, q.fifty_two_week_high) {
        (Some(low), Some(high)) => {
            lines.push(crate::ui::chart::range_bar_line(
                area.width as usize,
                low * primary_unit,
                high * primary_unit,
                q.price * primary_unit,
                theme.text_dim,     // "52w " label → gray/dim
                theme.text_plain,   // low/high numbers → white/plain
                theme.text_focused, // ├──●──┤ bar → highlight/accent
            ));
        }
        _ => {
            lines.push(Line::from(Span::styled(
                "52w —".to_string(),
                theme.text_dim,
            )));
        }
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn stat_line(label: &str, value: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{:<11}", label), theme.text_dim),
        Span::styled(value.to_string(), theme.text_plain),
    ])
}

/// Period change %: 1D uses prev-close convention; longer windows
/// compare to the first sample of the series.
fn period_change(q: &ForexQuote, period: Period) -> (f64, f64) {
    match period {
        Period::Day => (q.change(), q.change_pct()),
        _ => {
            let baseline = q.series.iter().copied().find(|v| v.is_finite() && *v > 0.0);
            match baseline {
                Some(b) if b > 0.0 => {
                    let abs = q.price - b;
                    let pct = (q.price - b) / b * 100.0;
                    (abs, pct)
                }
                _ => (q.change(), q.change_pct()),
            }
        }
    }
}

/// Sample standard deviation of daily log-returns over the most recent
/// 30 observations. Returned as a fraction (multiply by 100 for %).
/// Falls back to `None` when the series is too short or has zeros.
fn rolling_volatility_30d(series: &[f64]) -> Option<f64> {
    if series.len() < 31 {
        return None;
    }
    let window: Vec<f64> = series
        .windows(2)
        .rev()
        .take(30)
        .filter_map(|w| {
            if w[0] > 0.0 && w[1] > 0.0 {
                Some((w[1] / w[0]).ln())
            } else {
                None
            }
        })
        .collect();
    if window.len() < 5 {
        return None;
    }
    let mean = window.iter().sum::<f64>() / window.len() as f64;
    let var = window
        .iter()
        .map(|v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (window.len() - 1) as f64;
    Some(var.sqrt())
}

// ─────────────────────────────────────────────────────────────────────
// Small helpers
// ─────────────────────────────────────────────────────────────────────

/// Format a canonical unit count for display in the graph header.
/// Whole-number units (1, 100, 1000) render without trailing zeros;
/// odd values (rare — only via the `[canonical_units]` TOML override)
/// fall back to a generic 4dp formatter.
fn format_unit_count(unit: f64) -> String {
    if unit.fract().abs() < 1e-9 && unit.abs() < 1e9 {
        format!("{:.0}", unit)
    } else {
        format!("{:.4}", unit)
    }
}

fn canonical_amount(config: &ForexConfig, code: &str) -> f64 {
    config
        .canonical_units
        .get(code)
        .copied()
        .unwrap_or_else(|| default_canonical_unit(code))
}

/// Combined alternates list the widget keeps: every fiat code from
/// `watchlist` first, then every crypto code from `crypto_watchlist`,
/// each uppercased and de-duplicated (first wins), with the
/// `primary` code filtered out. Returns the flat list plus the
/// index at which the crypto section starts — used by the list
/// renderer to emit `── Currencies ──` / `── Crypto ──` headers
/// at the right boundaries without re-classifying each code.
fn build_alternates(
    fiat_codes: &[String],
    crypto_codes: &[String],
    primary: &str,
) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::new();
    let push = |code: &str, out: &mut Vec<String>| {
        let upper = code.to_ascii_uppercase();
        if upper == primary {
            return;
        }
        if !out.iter().any(|c| c == &upper) {
            out.push(upper);
        }
    };
    for code in fiat_codes {
        push(code, &mut out);
    }
    let crypto_start = out.len();
    for code in crypto_codes {
        push(code, &mut out);
    }
    (out, crypto_start)
}

fn format_amount(v: f64) -> String {
    if v.fract().abs() < 1e-9 && v.abs() < 1e9 {
        format!("{:>12.0}", v)
    } else {
        format!("{:>12.4}", v)
    }
}

/// Right-justify the in-progress edit buffer (e.g. "1523.80") inside
/// a `width`-cell field. **No cursor is appended** — the cursor lives
/// in the gap cell between the value and the `]` bracket, drawn by
/// the row builder. Keeping it out of the value field means the
/// digits stay anchored to the same columns they occupy in non-edit
/// mode, so toggling `e` doesn't visually shift them.
///
/// When the buffer outgrows the field we keep the rightmost chars
/// (drop leftmost) so the most recent typed char remains visible at
/// the right edge — the user is editing forward, not backward.
fn fit_edit_buffer_right(buf: &str, width: usize) -> String {
    let n = buf.chars().count();
    if n >= width {
        buf.chars().skip(n - width).collect()
    } else {
        format!("{}{}", " ".repeat(width - n), buf)
    }
}

fn is_iso_currency_codish(s: &str) -> bool {
    s.len() == 3 && s.chars().all(|c| c.is_ascii_uppercase())
}

pub const KIND: &str = "forex";

pub fn build(ctx: &super::WidgetCtx) -> Box<dyn super::Widget> {
    let cfg: ForexConfig =
        crate::config::load_widget_toml_for_instance(KIND, &ctx.instance).unwrap_or_default();
    Box::new(ForexWidget::with_config(
        ctx.instance.clone(),
        cfg,
        ctx.theme.clone(),
        ctx.cache.clone(),
    ))
}

pub fn wizard_descriptor() -> crate::wizard::descriptor::WizardDescriptor {
    use crate::wizard::descriptor::{
        ChoiceOption, Separator, WizardDescriptor, WizardField, WizardFieldKind,
    };
    let primary_options: Vec<ChoiceOption> = COMMON_CURRENCIES
        .iter()
        .map(|c| ChoiceOption {
            value: c,
            label: c,
            help: None,
        })
        .collect();
    WizardDescriptor {
        display_name: "Forex",
        blurb: "Foreign-exchange watchlist with editable amount + historical \
                charts via Yahoo Finance. Pick a primary currency; the rest \
                of the list shows what `amount` of primary equals in each.",
        load_from_toml: None,
        render_toml: None,
        fields: vec![
            WizardField {
                key: "primary",
                label: "Primary currency",
                help: "ISO-4217 code. All list rows show what \
                       `amount` of this currency equals in their respective \
                       quote currencies. Press a row's ↔ to swap at runtime.",
                required: true,
                kind: WizardFieldKind::Choice {
                    options: primary_options,
                    default: Some("USD"),
                },
                validate: None,
            },
            WizardField {
                key: "watchlist",
                label: "Quote currencies (comma-separated)",
                help: "ISO-4217 codes of the currencies to display as \
                       quotes of the primary (e.g. EUR, GBP, JPY).",
                required: false,
                kind: WizardFieldKind::TextList {
                    default: vec![
                        "EUR".into(),
                        "GBP".into(),
                        "JPY".into(),
                        "CAD".into(),
                        "AUD".into(),
                        "CHF".into(),
                        "CNY".into(),
                    ],
                    separator: Separator::Comma,
                },
                validate: None,
            },
            WizardField {
                key: "poll_interval_secs",
                label: "Rate refresh interval (seconds)",
                help: "How often to repoll Yahoo for live FX rates. \
                       Forex moves slower than equities; 600s (10 min) is \
                       comfortable, 60s is the floor.",
                required: true,
                kind: WizardFieldKind::Number {
                    default: Some(600.0),
                    range: Some((60.0, 3600.0)),
                    integer: true,
                },
                validate: None,
            },
            WizardField {
                key: "default_period",
                label: "Initial graph period",
                help: "Time window the graph opens with. Press 1-9 / ←→ in \
                       the widget to cycle at runtime.",
                required: true,
                kind: WizardFieldKind::Choice {
                    options: vec![
                        ChoiceOption {
                            value: "1d",
                            label: "1 day",
                            help: None,
                        },
                        ChoiceOption {
                            value: "1w",
                            label: "1 week",
                            help: None,
                        },
                        ChoiceOption {
                            value: "1m",
                            label: "1 month",
                            help: None,
                        },
                        ChoiceOption {
                            value: "6m",
                            label: "6 months",
                            help: None,
                        },
                        ChoiceOption {
                            value: "ytd",
                            label: "Year to date",
                            help: None,
                        },
                        ChoiceOption {
                            value: "1y",
                            label: "1 year",
                            help: None,
                        },
                        ChoiceOption {
                            value: "3y",
                            label: "3 years",
                            help: None,
                        },
                        ChoiceOption {
                            value: "5y",
                            label: "5 years",
                            help: None,
                        },
                        ChoiceOption {
                            value: "10y",
                            label: "10 years",
                            help: None,
                        },
                    ],
                    default: Some("1y"),
                },
                validate: None,
            },
        ],
    }
}

/// ~30 most-traded ISO-4217 currencies — wizard `Choice` options. Keeps
/// the dropdown navigable without forcing free-text input.
const COMMON_CURRENCIES: &[&str] = &[
    "USD", "EUR", "GBP", "JPY", "CHF", "CAD", "AUD", "NZD", "CNY", "HKD", "SGD", "KRW", "TWD",
    "INR", "MXN", "BRL", "ZAR", "TRY", "RUB", "PLN", "SEK", "NOK", "DKK", "CZK", "HUF", "ILS",
    "THB", "IDR", "MYR", "PHP", "VND", "AED", "SAR",
];

#[cfg(test)]
mod tests;

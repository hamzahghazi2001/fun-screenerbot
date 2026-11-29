// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! Fork trade excursion log: durable storage, asynchronous write queue,
//! in-memory peak price tracking, and CSV export builders for positions and sales.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Transaction};
use tokio::sync::mpsc;

use crate::database;
use crate::database::open::SqlitePool;
use crate::database::schema::{ddl, SchemaContext, StoreSchema};
use crate::errors::DatabaseError;

use crate::positions::{Book, ExitRecord, Position, PositionOrigin};
use crate::trader::{TradeDecision, TradeResult};

#[derive(Debug, Clone, PartialEq)]
pub struct Peak {
    pub price: f64,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryFact {
    pub book: Book,
    pub position_id: Option<i64>,
    pub entry_ref: String, // tx signature (live) or leg_ref (paper)
    pub mint: String,
    pub strategy_id: Option<String>,
    pub decided_at: DateTime<Utc>,
    pub token_created_at: Option<DateTime<Utc>>,
    pub market_cap_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExitFact {
    pub book: Book,
    pub position_id: Option<i64>,
    pub mint: String,
    pub decided_at: DateTime<Utc>,
    pub reason: String, // TradeReason Debug name, e.g. "TakeProfit", "StopLoss"
    pub strategy_id: Option<String>,
    pub take_profit_level: Option<u32>, // 1 = first rung
    pub exit_percentage: Option<f64>,   // None = full exit
    pub trigger_price: Option<f64>,
    pub sale_ref: Option<String>, // = position_exits.transaction_signature
    pub submitted: bool,
    pub error: Option<String>,
    pub peak: Option<Peak>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fact {
    Entry(EntryFact),
    Exit(ExitFact),
}

/// The file of the trade log store; the catalog store
/// [`crate::database::catalog::FORK_TRADE_LOG`] opens it.
pub fn default_path() -> PathBuf {
    crate::paths::get_fork_trade_log_db_path()
}

/// The schema of `fork_trade_log.db`. `min_reader_version == baseline` keeps the upstream
/// ledger fence down (`database::schema::upgrade::fence_raised`); a breaking change must
/// raise both together.
pub(crate) const SCHEMA: StoreSchema = StoreSchema {
    version: 1,
    min_reader_version: 1,
    baseline: 1,
    renames: None,
    step: create_schema,
    legacy_stamp: None,
};

/// Creates the fact tables and the metadata table the wallet-scoped catalog entry names.
/// The metadata table is never written: with no wallet recorded, the boot wallet check can
/// never report a mismatch for this store.
fn create_schema(tx: &Transaction<'_>, _: &SchemaContext) -> Result<(), DatabaseError> {
    ddl::run_batch(
        tx,
        "create trade log tables",
        "CREATE TABLE IF NOT EXISTS entry_facts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            book TEXT NOT NULL,
            position_id INTEGER,
            entry_ref TEXT NOT NULL,
            mint TEXT NOT NULL,
            strategy_id TEXT,
            decided_at TEXT NOT NULL,
            token_created_at TEXT,
            market_cap_usd REAL,
            UNIQUE(book, entry_ref)
        );
        CREATE TABLE IF NOT EXISTS exit_facts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            book TEXT NOT NULL,
            position_id INTEGER,
            mint TEXT NOT NULL,
            decided_at TEXT NOT NULL,
            reason TEXT NOT NULL,
            strategy_id TEXT,
            take_profit_level INTEGER,
            exit_percentage REAL,
            trigger_price REAL,
            sale_ref TEXT,
            submitted INTEGER NOT NULL,
            error TEXT,
            peak_price REAL,
            peak_at TEXT
        );
        CREATE TABLE IF NOT EXISTS fork_trade_log_metadata (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
}

/// The trade log facts on the pool the store opener built.
pub struct TradeLogStore {
    pool: SqlitePool,
}

impl TradeLogStore {
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn conn(&self) -> Result<PooledConnection<SqliteConnectionManager>, DatabaseError> {
        self.pool.get().map_err(|e| DatabaseError::Query {
            operation: "get trade log connection".to_owned(),
            message: e.to_string(),
        })
    }

    pub fn write(&self, fact: &Fact) -> Result<(), DatabaseError> {
        let conn = self.conn()?;
        match fact {
            Fact::Entry(entry) => {
                conn.execute(
                    "INSERT OR IGNORE INTO entry_facts (
                        book, position_id, entry_ref, mint, strategy_id, decided_at, token_created_at, market_cap_usd
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        entry.book.as_str(),
                        entry.position_id,
                        entry.entry_ref,
                        entry.mint,
                        entry.strategy_id,
                        entry.decided_at.to_rfc3339(),
                        entry.token_created_at.as_ref().map(|t| t.to_rfc3339()),
                        entry.market_cap_usd,
                    ],
                )?;
            }
            Fact::Exit(exit) => {
                conn.execute(
                    "INSERT INTO exit_facts (
                        book, position_id, mint, decided_at, reason, strategy_id,
                        take_profit_level, exit_percentage, trigger_price, sale_ref,
                        submitted, error, peak_price, peak_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        exit.book.as_str(),
                        exit.position_id,
                        exit.mint,
                        exit.decided_at.to_rfc3339(),
                        exit.reason,
                        exit.strategy_id,
                        exit.take_profit_level,
                        exit.exit_percentage,
                        exit.trigger_price,
                        exit.sale_ref,
                        if exit.submitted { 1i64 } else { 0i64 },
                        exit.error,
                        exit.peak.as_ref().map(|p| p.price),
                        exit.peak.as_ref().map(|p| p.at.to_rfc3339()),
                    ],
                )?;
            }
        }
        Ok(())
    }

    pub fn entry_facts(&self, book: Book) -> Result<Vec<EntryFact>, DatabaseError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT position_id, entry_ref, mint, strategy_id, decided_at, token_created_at, market_cap_usd
             FROM entry_facts WHERE book = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![book.as_str()], |row| {
            let position_id: Option<i64> = row.get(0)?;
            let entry_ref: String = row.get(1)?;
            let mint: String = row.get(2)?;
            let strategy_id: Option<String> = row.get(3)?;
            let decided_at_str: String = row.get(4)?;
            let token_created_at_str: Option<String> = row.get(5)?;
            let market_cap_usd: Option<f64> = row.get(6)?;

            let decided_at = parse_rfc3339(&decided_at_str)?;
            let token_created_at = match token_created_at_str {
                Some(s) => Some(parse_rfc3339(&s)?),
                None => None,
            };

            Ok(EntryFact {
                book,
                position_id,
                entry_ref,
                mint,
                strategy_id,
                decided_at,
                token_created_at,
                market_cap_usd,
            })
        })?;

        let mut facts = Vec::new();
        for row in rows {
            facts.push(row?);
        }
        Ok(facts)
    }

    pub fn exit_facts(&self, book: Book) -> Result<Vec<ExitFact>, DatabaseError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT position_id, mint, decided_at, reason, strategy_id,
                    take_profit_level, exit_percentage, trigger_price, sale_ref,
                    submitted, error, peak_price, peak_at
             FROM exit_facts WHERE book = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![book.as_str()], |row| {
            let position_id: Option<i64> = row.get(0)?;
            let mint: String = row.get(1)?;
            let decided_at_str: String = row.get(2)?;
            let reason: String = row.get(3)?;
            let strategy_id: Option<String> = row.get(4)?;
            let take_profit_level: Option<u32> = row.get(5)?;
            let exit_percentage: Option<f64> = row.get(6)?;
            let trigger_price: Option<f64> = row.get(7)?;
            let sale_ref: Option<String> = row.get(8)?;
            let submitted_raw: i64 = row.get(9)?;
            let error: Option<String> = row.get(10)?;
            let peak_price: Option<f64> = row.get(11)?;
            let peak_at_str: Option<String> = row.get(12)?;

            let decided_at = parse_rfc3339(&decided_at_str)?;
            let peak = match (peak_price, peak_at_str) {
                (Some(price), Some(at_str)) => {
                    let at = parse_rfc3339(&at_str)?;
                    Some(Peak { price, at })
                }
                _ => None,
            };

            Ok(ExitFact {
                book,
                position_id,
                mint,
                decided_at,
                reason,
                strategy_id,
                take_profit_level,
                exit_percentage,
                trigger_price,
                sale_ref,
                submitted: submitted_raw != 0,
                error,
                peak,
            })
        })?;

        let mut facts = Vec::new();
        for row in rows {
            facts.push(row?);
        }
        Ok(facts)
    }
}

fn parse_rfc3339(s: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

static DROPPED: AtomicU64 = AtomicU64::new(0);
static LAST_WARN_SECS: AtomicI64 = AtomicI64::new(0);

pub fn dropped_count() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

fn record_drop(reason: &str) {
    let dropped = DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
    let now = Utc::now().timestamp();
    let last = LAST_WARN_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 60
        && LAST_WARN_SECS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        crate::logger::warning(
            crate::logger::LogTag::Trader,
            &format!("Trade log fact dropped ({reason}); total dropped: {dropped}"),
        );
    }
}

static SENDER: OnceLock<mpsc::Sender<Fact>> = OnceLock::new();

#[derive(Clone)]
pub(crate) struct Submitter {
    pub(crate) tx: mpsc::Sender<Fact>,
}

impl Submitter {
    pub(crate) fn new(tx: mpsc::Sender<Fact>) -> Self {
        Self { tx }
    }

    pub(crate) fn try_submit(&self, fact: Fact) -> bool {
        match self.tx.try_send(fact) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                record_drop("channel full");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                record_drop("channel closed");
                false
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Facts `submit` saw on this thread, while a test captures them.
    static CAPTURED: std::cell::RefCell<Option<Vec<Fact>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with this thread's submissions captured, returning what was submitted.
#[cfg(test)]
pub(crate) fn capture_submitted(f: impl FnOnce()) -> Vec<Fact> {
    CAPTURED.with(|c| *c.borrow_mut() = Some(Vec::new()));
    f();
    CAPTURED.with(|c| c.borrow_mut().take().unwrap_or_default())
}

/// Queues `fact` for the writer without waiting. A full or closed queue, or no runtime,
/// drops the fact and counts it. Never blocks, never fails.
pub fn submit(fact: Fact) {
    #[cfg(test)]
    CAPTURED.with(|c| {
        if let Some(captured) = c.borrow_mut().as_mut() {
            captured.push(fact.clone());
        }
    });
    let sender = match SENDER.get() {
        Some(s) => s,
        None => {
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                record_drop("no runtime");
                return;
            };
            SENDER.get_or_init(|| {
                let (tx, rx) = mpsc::channel(1024);
                handle.spawn(run_writer(rx, || {
                    database::open::store(&database::catalog::FORK_TRADE_LOG)
                }));
                tx
            })
        }
    };
    Submitter::new(sender.clone()).try_submit(fact);
}

/// Writes queued facts until the channel closes. `open` runs once, off the async threads;
/// when it fails (the store opener does not retry until restart) logging is off for this
/// process: one warning, then every fact is drained and counted as dropped. A failed write
/// drops its fact. Nothing here reaches a trading caller.
pub(crate) async fn run_writer<F>(mut rx: mpsc::Receiver<Fact>, open: F)
where
    F: FnOnce() -> Result<SqlitePool, DatabaseError> + Send + 'static,
{
    let store = match tokio::task::spawn_blocking(open).await {
        Ok(Ok(pool)) => Some(std::sync::Arc::new(TradeLogStore::from_pool(pool))),
        Ok(Err(e)) => {
            crate::logger::warning(
                crate::logger::LogTag::Trader,
                &format!("Trade log is off for this run: the store did not open: {e}"),
            );
            None
        }
        Err(join_err) => {
            crate::logger::warning(
                crate::logger::LogTag::Trader,
                &format!("Trade log is off for this run: its open task failed: {join_err}"),
            );
            None
        }
    };

    let Some(store) = store else {
        while rx.recv().await.is_some() {
            record_drop("store unavailable");
        }
        return;
    };
    while let Some(fact) = rx.recv().await {
        let store = std::sync::Arc::clone(&store);
        match tokio::task::spawn_blocking(move || store.write(&fact)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => record_drop(&format!("write error: {e}")),
            Err(join_err) => record_drop(&format!("writer join error: {join_err}")),
        }
    }
}

static PEAKS: OnceLock<std::sync::Mutex<HashMap<(Book, i64), Peak>>> = OnceLock::new();

fn peaks_map() -> &'static std::sync::Mutex<HashMap<(Book, i64), Peak>> {
    PEAKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn note_peak(book: Book, position_id: i64, price: f64, at: DateTime<Utc>) {
    if !price.is_finite() || price <= 0.0 {
        return;
    }
    let Ok(mut map) = peaks_map().lock() else {
        return;
    };
    match map.get_mut(&(book, position_id)) {
        Some(stored) => {
            if price > stored.price {
                *stored = Peak { price, at };
            }
        }
        None => {
            map.insert((book, position_id), Peak { price, at });
        }
    }
}

pub fn peak(book: Book, position_id: i64) -> Option<Peak> {
    let Ok(map) = peaks_map().lock() else {
        return None;
    };
    map.get(&(book, position_id)).cloned()
}

pub fn forget_peak(book: Book, position_id: i64) {
    let Ok(mut map) = peaks_map().lock() else {
        return;
    };
    map.remove(&(book, position_id));
}

/// What the exit executor returned for a decision: its result, or the error text.
pub enum ExitOutcome<'a> {
    Done(&'a TradeResult),
    Failed(&'a str),
}

/// The fact an exit decision leaves: why the exit rule fired (`reason`, the same
/// `TradeReason` id `closed_reason` stores), the rung, the share sold, the price the rule
/// evaluated (`trigger_price`), and the sale reference the booked exit record carries
/// (live: the transaction signature; paper: the leg ref). Pure; reads nothing global.
pub fn exit_fact(decision: &TradeDecision, outcome: ExitOutcome<'_>) -> ExitFact {
    let paper_leg = match outcome {
        ExitOutcome::Done(result) => result.paper.as_ref().and_then(|p| p.filled()),
        ExitOutcome::Failed(_) => None,
    };
    let position_id = decision
        .position_id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
        .or_else(|| paper_leg.map(|leg| leg.position_id))
        .or_else(|| match outcome {
            ExitOutcome::Done(result) => result
                .position_id
                .as_deref()
                .and_then(|id| id.parse::<i64>().ok()),
            ExitOutcome::Failed(_) => None,
        });
    let (submitted, sale_ref, error) = match outcome {
        ExitOutcome::Done(result) => (
            result.success,
            paper_leg.map(|leg| leg.leg_ref.clone()).or_else(|| {
                result
                    .tx_signature
                    .clone()
                    .filter(|signature| !signature.is_empty())
            }),
            result.error.clone(),
        ),
        ExitOutcome::Failed(error) => (false, None, Some(error.to_owned())),
    };
    ExitFact {
        book: decision.book,
        position_id,
        mint: decision.mint.clone(),
        decided_at: decision.timestamp,
        reason: format!("{:?}", decision.reason),
        strategy_id: decision.strategy_id.clone(),
        take_profit_level: decision.take_profit_level,
        exit_percentage: decision.exit_percentage,
        trigger_price: decision.price_native,
        sale_ref,
        submitted,
        error,
        peak: None,
    }
}

/// Records an exit decision and its outcome. Sync and non-blocking: builds the fact, adds
/// the in-memory peak, and queues it. A filled full paper exit closes its round at once, so
/// its peak is forgotten; a live full exit keeps its peak until restart, since the sale may
/// still fail verification and leave the position open.
pub fn record_exit(decision: &TradeDecision, outcome: ExitOutcome<'_>) {
    let mut fact = exit_fact(decision, outcome);
    fact.peak = fact.position_id.and_then(|id| peak(fact.book, id));
    let forget = (fact.book == Book::Paper && fact.submitted && fact.exit_percentage.is_none())
        .then_some(fact.position_id)
        .flatten();
    let book = fact.book;
    submit(Fact::Exit(fact));
    if let Some(id) = forget {
        forget_peak(book, id);
    }
}

pub struct ExportInput<'a> {
    pub book: Book,
    pub position: &'a Position,
    pub exits: &'a [ExitRecord],
}

fn entry_price_for_pnl(pos: &Position) -> Option<f64> {
    if pos.average_entry_price.is_finite() && pos.average_entry_price > 0.0 {
        Some(pos.average_entry_price)
    } else if let Some(p) = pos.effective_entry_price {
        if p.is_finite() && p > 0.0 {
            Some(p)
        } else if pos.entry_price.is_finite() && pos.entry_price > 0.0 {
            Some(pos.entry_price)
        } else {
            None
        }
    } else if pos.entry_price.is_finite() && pos.entry_price > 0.0 {
        Some(pos.entry_price)
    } else {
        None
    }
}

pub fn positions_csv(
    rows: &[ExportInput],
    entries: &[EntryFact],
    exits: &[ExitFact],
) -> Result<Vec<u8>, csv::Error> {
    let mut writer = csv::WriterBuilder::new().from_writer(Vec::new());
    writer.write_record([
        "book",
        "position_id",
        "mint",
        "symbol",
        "entry_strategy_id",
        "entry_time",
        "exit_time",
        "hold_minutes",
        "token_age_hours_at_entry",
        "market_cap_usd_at_entry",
        "entry_liquidity_sol",
        "size_sol",
        "max_pnl_pct",
        "trough_pnl_pct",
        "time_to_peak_minutes",
        "tp1_filled",
        "max_tp_level_filled",
        "sale_count",
        "final_exit_reason",
        "final_trigger_price",
        "final_fill_price",
        "final_slippage_vs_trigger_pct",
        "network_fees_sol",
        "pnl_sol",
        "pnl_pct",
    ])?;

    for input in rows {
        let Some(exit_time) = input.position.exit_time else {
            continue;
        };

        let entry_fact = entries.iter().find(|e| {
            if e.book != input.book {
                return false;
            }
            if let (Some(pid), Some(entry_pid)) = (input.position.id, e.position_id) {
                if pid == entry_pid {
                    return true;
                }
            }
            if let Some(ref sig) = input.position.entry_transaction_signature {
                if &e.entry_ref == sig {
                    return true;
                }
            }
            false
        });

        let position_exit_facts: Vec<&ExitFact> = exits
            .iter()
            .filter(|e| {
                if e.book != input.book {
                    return false;
                }
                if let (Some(pid), Some(exit_pid)) = (input.position.id, e.position_id) {
                    if pid == exit_pid {
                        return true;
                    }
                }
                if let Some(ref sref) = e.sale_ref {
                    if input
                        .exits
                        .iter()
                        .any(|sale| &sale.transaction_signature == sref)
                    {
                        return true;
                    }
                }
                false
            })
            .collect();

        let is_logged = !position_exit_facts.is_empty();

        let book_col = input.book.as_str();
        let position_id_col = match input.position.id {
            Some(id) => id.to_string(),
            None => String::new(),
        };
        let mint_col = input.position.mint.as_str();
        let symbol_col = input.position.symbol.as_str();

        let entry_strategy_id_col = match &input.position.origin {
            PositionOrigin::Auto {
                strategy_id: Some(id),
            } => id.clone(),
            _ => entry_fact
                .and_then(|ef| ef.strategy_id.clone())
                .unwrap_or_default(),
        };

        let entry_time_col = input.position.entry_time.to_rfc3339();
        let exit_time_col = exit_time.to_rfc3339();

        let hold_minutes = (exit_time - input.position.entry_time).num_minutes();
        let hold_minutes_col = if hold_minutes < 0 {
            String::new()
        } else {
            hold_minutes.to_string()
        };

        let token_age_hours_at_entry_col = match entry_fact.and_then(|ef| ef.token_created_at) {
            Some(created_at) => {
                let diff_secs = (input.position.entry_time - created_at).num_seconds();
                if diff_secs < 0 {
                    String::new()
                } else {
                    let hours = diff_secs as f64 / 3600.0;
                    format!("{hours}")
                }
            }
            None => String::new(),
        };

        let market_cap_usd_at_entry_col = match entry_fact.and_then(|ef| ef.market_cap_usd) {
            Some(mc) => format!("{mc}"),
            None => String::new(),
        };

        let entry_liquidity_sol_col = match input.position.entry_liquidity_native {
            Some(l) => format!("{l}"),
            None => String::new(),
        };

        let size_sol_col = format!("{}", input.position.total_size_native);

        let ep_opt = entry_price_for_pnl(input.position);

        let max_pnl_pct_col = match ep_opt {
            Some(ep)
                if input.position.price_highest.is_finite()
                    && input.position.price_highest > 0.0 =>
            {
                let pnl = (input.position.price_highest / ep - 1.0) * 100.0;
                format!("{pnl}")
            }
            _ => String::new(),
        };

        let trough_pnl_pct_col = match ep_opt {
            Some(ep)
                if input.position.price_lowest.is_finite() && input.position.price_lowest > 0.0 =>
            {
                let pnl = (input.position.price_lowest / ep - 1.0) * 100.0;
                format!("{pnl}")
            }
            _ => String::new(),
        };

        let latest_peak_fact = position_exit_facts
            .iter()
            .filter(|ef| ef.peak.is_some())
            .max_by_key(|ef| ef.decided_at);

        let time_to_peak_minutes_col = match latest_peak_fact.and_then(|ef| ef.peak.as_ref()) {
            Some(peak) => {
                let diff = (peak.at - input.position.entry_time).num_minutes();
                if diff < 0 {
                    String::new()
                } else {
                    diff.to_string()
                }
            }
            None => String::new(),
        };

        let (tp1_filled_col, max_tp_level_filled_col) = if !is_logged {
            (String::new(), String::new())
        } else {
            let tp1 = position_exit_facts.iter().any(|ef| {
                ef.reason == "TakeProfit"
                    && ef.take_profit_level == Some(1)
                    && ef.submitted
                    && ef.sale_ref.as_ref().is_some_and(|sref| {
                        input
                            .exits
                            .iter()
                            .any(|sale| &sale.transaction_signature == sref)
                    })
            });

            let max_tp = position_exit_facts
                .iter()
                .filter(|ef| {
                    ef.reason == "TakeProfit"
                        && ef.submitted
                        && ef.sale_ref.as_ref().is_some_and(|sref| {
                            input
                                .exits
                                .iter()
                                .any(|sale| &sale.transaction_signature == sref)
                        })
                })
                .filter_map(|ef| ef.take_profit_level)
                .max()
                .unwrap_or_default();

            (tp1.to_string(), max_tp.to_string())
        };

        let sale_count_col = input.exits.len().to_string();

        let final_sale = input
            .exits
            .iter()
            .filter(|sale| !sale.is_partial)
            .max_by_key(|sale| sale.timestamp)
            .or_else(|| input.exits.iter().max_by_key(|sale| sale.timestamp));

        let final_matched_fact = final_sale.and_then(|sale| {
            position_exit_facts
                .iter()
                .find(|ef| ef.sale_ref.as_deref() == Some(&sale.transaction_signature))
                .copied()
        });

        let final_exit_reason_col = match final_matched_fact {
            Some(ef) => ef.reason.clone(),
            None => match &input.position.closed_reason {
                Some(cr) => match cr.strip_suffix(crate::positions::PENDING_VERIFICATION_SUFFIX) {
                    Some(stripped) => stripped.to_string(),
                    None => cr.to_string(),
                },
                None => String::new(),
            },
        };

        let final_trigger_price_col = match final_matched_fact.and_then(|ef| ef.trigger_price) {
            Some(tp) => format!("{tp}"),
            None => String::new(),
        };

        let final_fill_price_col = match final_sale {
            Some(sale) => format!("{}", sale.price),
            None => String::new(),
        };

        let final_slippage_vs_trigger_pct_col = match (
            final_sale,
            final_matched_fact.and_then(|ef| ef.trigger_price),
        ) {
            (Some(sale), Some(trigger))
                if trigger.is_finite()
                    && trigger > 0.0
                    && sale.price.is_finite()
                    && sale.price > 0.0 =>
            {
                let slippage = (sale.price / trigger - 1.0) * 100.0;
                format!("{slippage}")
            }
            _ => String::new(),
        };

        let network_fees_sol_col = match (input.position.entry_fee_raw, input.position.exit_fee_raw)
        {
            (None, None) => String::new(),
            (entry, exit) => {
                let total = entry.unwrap_or_default() + exit.unwrap_or_default();
                let sol = total as f64 / 1e9;
                format!("{sol}")
            }
        };

        let pnl_sol_col = match input.position.pnl {
            Some(p) => format!("{p}"),
            None => String::new(),
        };

        let pnl_pct_col = match input.position.pnl_percent {
            Some(p) => format!("{p}"),
            None => String::new(),
        };

        writer.write_record([
            book_col,
            &position_id_col,
            mint_col,
            symbol_col,
            &entry_strategy_id_col,
            &entry_time_col,
            &exit_time_col,
            &hold_minutes_col,
            &token_age_hours_at_entry_col,
            &market_cap_usd_at_entry_col,
            &entry_liquidity_sol_col,
            &size_sol_col,
            &max_pnl_pct_col,
            &trough_pnl_pct_col,
            &time_to_peak_minutes_col,
            &tp1_filled_col,
            &max_tp_level_filled_col,
            &sale_count_col,
            &final_exit_reason_col,
            &final_trigger_price_col,
            &final_fill_price_col,
            &final_slippage_vs_trigger_pct_col,
            &network_fees_sol_col,
            &pnl_sol_col,
            &pnl_pct_col,
        ])?;
    }

    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| csv::Error::from(e.into_error()))
}

pub fn sales_csv(rows: &[ExportInput], exits: &[ExitFact]) -> Result<Vec<u8>, csv::Error> {
    let mut writer = csv::WriterBuilder::new().from_writer(Vec::new());
    writer.write_record([
        "book",
        "position_id",
        "mint",
        "sale_index",
        "sold_at",
        "reason",
        "take_profit_level",
        "percentage",
        "trigger_price",
        "fill_price",
        "slippage_vs_trigger_pct",
        "native_received",
        "fees_sol",
        "sale_ref",
    ])?;

    for input in rows {
        let mut sorted_exits = input.exits.to_vec();
        sorted_exits.sort_by_key(|sale| sale.timestamp);

        let final_sale_sig = input
            .exits
            .iter()
            .filter(|sale| !sale.is_partial)
            .max_by_key(|sale| sale.timestamp)
            .or_else(|| input.exits.iter().max_by_key(|sale| sale.timestamp))
            .map(|s| s.transaction_signature.clone());

        for (idx, sale) in sorted_exits.iter().enumerate() {
            let sale_index = (idx + 1).to_string();

            let matched_fact = exits.iter().find(|ef| {
                ef.book == input.book && ef.sale_ref.as_deref() == Some(&sale.transaction_signature)
            });

            let is_final = final_sale_sig
                .as_ref()
                .is_some_and(|sig| sig == &sale.transaction_signature);

            let reason_col = match matched_fact {
                Some(ef) => ef.reason.clone(),
                None if is_final => match &input.position.closed_reason {
                    Some(cr) => {
                        match cr.strip_suffix(crate::positions::PENDING_VERIFICATION_SUFFIX) {
                            Some(stripped) => stripped.to_string(),
                            None => cr.to_string(),
                        }
                    }
                    None => String::new(),
                },
                None => String::new(),
            };

            let take_profit_level_col = match matched_fact.and_then(|ef| ef.take_profit_level) {
                Some(lvl) => lvl.to_string(),
                None => String::new(),
            };

            let percentage_col = format!("{}", sale.percentage);

            let trigger_price_col = match matched_fact.and_then(|ef| ef.trigger_price) {
                Some(tp) => format!("{tp}"),
                None => String::new(),
            };

            let fill_price_col = format!("{}", sale.price);

            let slippage_col = match matched_fact.and_then(|ef| ef.trigger_price) {
                Some(trigger)
                    if trigger.is_finite()
                        && trigger > 0.0
                        && sale.price.is_finite()
                        && sale.price > 0.0 =>
                {
                    let slip = (sale.price / trigger - 1.0) * 100.0;
                    format!("{slip}")
                }
                _ => String::new(),
            };

            let native_received_col = format!("{}", sale.native_received);

            let fees_sol_col = match sale.fees_raw {
                Some(f) => format!("{}", f as f64 / 1e9),
                None => String::new(),
            };

            writer.write_record([
                input.book.as_str(),
                &match input.position.id {
                    Some(id) => id.to_string(),
                    None => String::new(),
                },
                input.position.mint.as_str(),
                &sale_index,
                &sale.timestamp.to_rfc3339(),
                &reason_col,
                &take_profit_level_col,
                &percentage_col,
                &trigger_price_col,
                &fill_price_col,
                &slippage_col,
                &native_received_col,
                &fees_sol_col,
                sale.transaction_signature.as_str(),
            ])?;
        }
    }

    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| csv::Error::from(e.into_error()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::positions::{Opening, PositionManagement};

    /// An isolated trade log file opened by the store opener, as production opens its own.
    fn open_store(path: &std::path::Path) -> TradeLogStore {
        TradeLogStore::from_pool(
            database::open::pool_at(&database::catalog::FORK_TRADE_LOG, path, vec![]).unwrap(),
        )
    }

    #[test]
    fn fork_trade_log_store_is_not_an_entry_store() {
        let id = database::catalog::FORK_TRADE_LOG.id;
        assert!(crate::trader::admission::ENTRY_STORES
            .iter()
            .all(|spec| spec.id != id));
        assert!(crate::trader::admission::PAPER_ENTRY_STORES
            .iter()
            .all(|spec| spec.id != id));
    }

    #[test]
    fn fork_trade_log_schema_never_raises_the_fence() {
        assert_eq!(SCHEMA.min_reader_version, SCHEMA.baseline);
        assert!(!crate::database::schema::upgrade::fence_raised(&[
            &database::catalog::FORK_TRADE_LOG
        ]));
    }

    #[test]
    fn fork_trade_log_never_records_a_wallet() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(&dir.path().join("fork_trade_log.db"));
        store
            .write(&Fact::Entry(EntryFact {
                book: Book::Live,
                position_id: Some(1),
                entry_ref: "sig".to_string(),
                mint: "Mint".to_string(),
                strategy_id: None,
                decided_at: Utc::now(),
                token_created_at: None,
                market_cap_usd: None,
            }))
            .unwrap();
        let conn = store.conn().unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM fork_trade_log_metadata", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0);
    }

    fn test_position(id: i64, entry_price: f64, book: Book) -> Position {
        let mut pos = Position::opening(Opening {
            mint: "Mint1111111111111111111111111111111111111111".to_string(),
            symbol: "TEST".to_string(),
            name: "Test Token".to_string(),
            entry_price,
            entry_time: Utc::now() - chrono::Duration::minutes(30),
            size_native: 0.5,
            entry_signature: Some("entry_sig_123".to_string()),
            origin: PositionOrigin::Auto {
                strategy_id: Some("strat_entry".to_string()),
            },
            management: PositionManagement::AutoTrader,
            entry_liquidity: Some((100.0, "pool_1".to_string())),
            book,
        });
        pos.id = Some(id);
        pos.exit_time = Some(Utc::now());
        pos
    }

    #[test]
    fn trade_log_roundtrip_entry_and_exit_facts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let store = open_store(&db_path);

        let now = Utc::now();
        let entry = EntryFact {
            book: Book::Live,
            position_id: Some(10),
            entry_ref: "tx_entry_1".to_string(),
            mint: "MintA".to_string(),
            strategy_id: Some("stratA".to_string()),
            decided_at: now,
            token_created_at: Some(now - chrono::Duration::hours(24)),
            market_cap_usd: Some(50_000.0),
        };
        store.write(&Fact::Entry(entry.clone())).unwrap();

        let exit = ExitFact {
            book: Book::Live,
            position_id: Some(10),
            mint: "MintA".to_string(),
            decided_at: now,
            reason: "TakeProfit".to_string(),
            strategy_id: Some("stratA".to_string()),
            take_profit_level: Some(1),
            exit_percentage: Some(50.0),
            trigger_price: Some(1.5),
            sale_ref: Some("tx_sale_1".to_string()),
            submitted: true,
            error: None,
            peak: Some(Peak {
                price: 2.0,
                at: now,
            }),
        };
        store.write(&Fact::Exit(exit.clone())).unwrap();

        let entries = store.entry_facts(Book::Live).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].book, entry.book);
        assert_eq!(entries[0].position_id, entry.position_id);
        assert_eq!(entries[0].entry_ref, entry.entry_ref);
        assert_eq!(entries[0].mint, entry.mint);
        assert_eq!(entries[0].strategy_id, entry.strategy_id);
        assert_eq!(
            entries[0].decided_at.timestamp(),
            entry.decided_at.timestamp()
        );
        assert_eq!(
            entries[0].token_created_at.map(|t| t.timestamp()),
            entry.token_created_at.map(|t| t.timestamp())
        );
        assert_eq!(entries[0].market_cap_usd, entry.market_cap_usd);

        let exits = store.exit_facts(Book::Live).unwrap();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].book, exit.book);
        assert_eq!(exits[0].position_id, exit.position_id);
        assert_eq!(exits[0].mint, exit.mint);
        assert_eq!(exits[0].decided_at.timestamp(), exit.decided_at.timestamp());
        assert_eq!(exits[0].reason, exit.reason);
        assert_eq!(exits[0].strategy_id, exit.strategy_id);
        assert_eq!(exits[0].take_profit_level, exit.take_profit_level);
        assert_eq!(exits[0].exit_percentage, exit.exit_percentage);
        assert_eq!(exits[0].trigger_price, exit.trigger_price);
        assert_eq!(exits[0].sale_ref, exit.sale_ref);
        assert_eq!(exits[0].submitted, exit.submitted);
        assert_eq!(exits[0].error, exit.error);
        let p = exits[0].peak.as_ref().unwrap();
        assert_eq!(p.price, 2.0);
        assert_eq!(p.at.timestamp(), now.timestamp());
    }

    #[test]
    fn trade_log_books_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let store = open_store(&db_path);

        let now = Utc::now();
        let live_entry = EntryFact {
            book: Book::Live,
            position_id: Some(42),
            entry_ref: "tx_live".to_string(),
            mint: "MintLive".to_string(),
            strategy_id: None,
            decided_at: now,
            token_created_at: None,
            market_cap_usd: None,
        };
        let paper_entry = EntryFact {
            book: Book::Paper,
            position_id: Some(42),
            entry_ref: "tx_paper".to_string(),
            mint: "MintPaper".to_string(),
            strategy_id: None,
            decided_at: now,
            token_created_at: None,
            market_cap_usd: None,
        };
        store.write(&Fact::Entry(live_entry)).unwrap();
        store.write(&Fact::Entry(paper_entry)).unwrap();

        let live_exit = ExitFact {
            book: Book::Live,
            position_id: Some(42),
            mint: "MintLive".to_string(),
            decided_at: now,
            reason: "StopLoss".to_string(),
            strategy_id: None,
            take_profit_level: None,
            exit_percentage: None,
            trigger_price: None,
            sale_ref: None,
            submitted: true,
            error: None,
            peak: None,
        };
        let paper_exit = ExitFact {
            book: Book::Paper,
            position_id: Some(42),
            mint: "MintPaper".to_string(),
            decided_at: now,
            reason: "TakeProfit".to_string(),
            strategy_id: None,
            take_profit_level: Some(1),
            exit_percentage: None,
            trigger_price: None,
            sale_ref: None,
            submitted: true,
            error: None,
            peak: None,
        };
        store.write(&Fact::Exit(live_exit)).unwrap();
        store.write(&Fact::Exit(paper_exit)).unwrap();

        let live_entries = store.entry_facts(Book::Live).unwrap();
        let paper_entries = store.entry_facts(Book::Paper).unwrap();
        assert_eq!(live_entries.len(), 1);
        assert_eq!(paper_entries.len(), 1);
        assert_eq!(live_entries[0].mint, "MintLive");
        assert_eq!(paper_entries[0].mint, "MintPaper");

        let live_exits = store.exit_facts(Book::Live).unwrap();
        let paper_exits = store.exit_facts(Book::Paper).unwrap();
        assert_eq!(live_exits.len(), 1);
        assert_eq!(paper_exits.len(), 1);
        assert_eq!(live_exits[0].reason, "StopLoss");
        assert_eq!(paper_exits[0].reason, "TakeProfit");
    }

    #[test]
    fn submit_never_blocks_when_channel_full() {
        let (tx, _rx) = mpsc::channel(1);
        let submitter = Submitter::new(tx);
        let fact = Fact::Entry(EntryFact {
            book: Book::Live,
            position_id: Some(1),
            entry_ref: "ref1".to_string(),
            mint: "mint1".to_string(),
            strategy_id: None,
            decided_at: Utc::now(),
            token_created_at: None,
            market_cap_usd: None,
        });
        assert!(submitter.try_submit(fact.clone()));
        let before = dropped_count();
        assert!(!submitter.try_submit(fact));
        assert_eq!(dropped_count(), before + 1);
    }

    #[tokio::test]
    async fn writer_error_drops_fact() {
        // A regular file as the parent directory: the store opener cannot create the store.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not_a_dir");
        std::fs::write(&blocker, b"x").unwrap();
        let unopenable = blocker.join("fork_trade_log.db");
        let (tx, rx) = mpsc::channel(10);
        let writer_handle = tokio::spawn(run_writer(rx, move || {
            database::open::pool_at(&database::catalog::FORK_TRADE_LOG, &unopenable, vec![])
        }));

        let before = dropped_count();
        let fact = Fact::Entry(EntryFact {
            book: Book::Live,
            position_id: Some(1),
            entry_ref: "ref1".to_string(),
            mint: "mint1".to_string(),
            strategy_id: None,
            decided_at: Utc::now(),
            token_created_at: None,
            market_cap_usd: None,
        });
        tx.send(fact).await.unwrap();
        drop(tx);

        writer_handle.await.unwrap();
        assert!(dropped_count() > before);
    }

    #[test]
    fn note_peak_keeps_highest_only() {
        let now = Utc::now();
        let book = Book::Paper;
        let pid = 999;
        forget_peak(book, pid);

        note_peak(book, pid, 1.0, now);
        assert_eq!(peak(book, pid).unwrap().price, 1.0);

        note_peak(book, pid, 0.8, now + chrono::Duration::seconds(1));
        assert_eq!(peak(book, pid).unwrap().price, 1.0);

        note_peak(book, pid, -2.0, now);
        note_peak(book, pid, f64::NAN, now);
        note_peak(book, pid, 0.0, now);
        assert_eq!(peak(book, pid).unwrap().price, 1.0);

        let later = now + chrono::Duration::seconds(5);
        note_peak(book, pid, 1.5, later);
        let p = peak(book, pid).unwrap();
        assert_eq!(p.price, 1.5);
        assert_eq!(p.at, later);

        forget_peak(book, pid);
    }

    #[test]
    fn peak_removed_after_full_exit() {
        let book = Book::Live;
        let pid = 888;
        note_peak(book, pid, 2.5, Utc::now());
        assert!(peak(book, pid).is_some());
        forget_peak(book, pid);
        assert!(peak(book, pid).is_none());
    }

    #[test]
    fn positions_csv_row_matches_position() {
        let now = Utc::now();
        let entry_time = now - chrono::Duration::hours(2);
        let exit_time = now;
        let mut pos = test_position(100, 1.0, Book::Live);
        pos.entry_time = entry_time;
        pos.exit_time = Some(exit_time);
        pos.price_highest = 2.0;
        pos.price_lowest = 0.5;
        pos.entry_fee_raw = Some(5_000_000);
        pos.exit_fee_raw = Some(5_000_000);
        pos.pnl = Some(1.0);
        pos.pnl_percent = Some(100.0);

        let entry_fact = EntryFact {
            book: Book::Live,
            position_id: Some(100),
            entry_ref: "entry_sig_123".to_string(),
            mint: pos.mint.clone(),
            strategy_id: Some("strat_entry".to_string()),
            decided_at: entry_time,
            token_created_at: Some(entry_time - chrono::Duration::hours(5)),
            market_cap_usd: Some(100_000.0),
        };

        let exit_rec = ExitRecord {
            id: Some(1),
            position_id: 100,
            timestamp: exit_time,
            amount: Default::default(),
            price: 2.0,
            native_received: 2.0,
            transaction_signature: "exit_sig_1".to_string(),
            is_partial: false,
            percentage: 100.0,
            fees_raw: Some(5_000_000),
        };

        let exit_fact = ExitFact {
            book: Book::Live,
            position_id: Some(100),
            mint: pos.mint.clone(),
            decided_at: exit_time,
            reason: "TakeProfit".to_string(),
            strategy_id: Some("strat_exit".to_string()),
            take_profit_level: Some(1),
            exit_percentage: None,
            trigger_price: Some(1.9),
            sale_ref: Some("exit_sig_1".to_string()),
            submitted: true,
            error: None,
            peak: Some(Peak {
                price: 2.0,
                at: entry_time + chrono::Duration::minutes(60),
            }),
        };

        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[exit_rec],
        };

        let csv_bytes = positions_csv(&[input], &[entry_fact], &[exit_fact]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(records.len(), 1);
        let row = &records[0];

        assert_eq!(&row[0], "live");
        assert_eq!(&row[1], "100");
        assert_eq!(&row[2], &pos.mint);
        assert_eq!(&row[3], &pos.symbol);
        assert_eq!(&row[4], "strat_entry");
        assert_eq!(&row[5], &entry_time.to_rfc3339());
        assert_eq!(&row[6], &exit_time.to_rfc3339());
        assert_eq!(&row[7], "120"); // hold_minutes = 2 hours
        let token_age: f64 = row[8].parse().unwrap();
        assert!((token_age - 5.0).abs() < 1e-9); // token_age_hours_at_entry = 5 hours
        assert_eq!(&row[9], "100000"); // market_cap_usd_at_entry
        assert_eq!(&row[10], "100"); // entry_liquidity_sol
        assert_eq!(&row[11], "0.5"); // size_sol
        let max_pnl: f64 = row[12].parse().unwrap();
        assert!((max_pnl - 100.0).abs() < 1e-9); // max_pnl_pct (2.0 vs 1.0)
        let trough_pnl: f64 = row[13].parse().unwrap();
        assert!((trough_pnl - (-50.0)).abs() < 1e-9); // trough_pnl_pct (0.5 vs 1.0)
        assert_eq!(&row[14], "60"); // time_to_peak_minutes
        assert_eq!(&row[15], "true"); // tp1_filled
        assert_eq!(&row[16], "1"); // max_tp_level_filled
        assert_eq!(&row[17], "1"); // sale_count
        assert_eq!(&row[18], "TakeProfit"); // final_exit_reason
        assert_eq!(&row[19], "1.9"); // final_trigger_price
        assert_eq!(&row[20], "2"); // final_fill_price
        let final_slip: f64 = row[21].parse().unwrap();
        assert!((final_slip - ((2.0 / 1.9 - 1.0) * 100.0)).abs() < 1e-9);
        let fees_sol: f64 = row[22].parse().unwrap();
        assert!((fees_sol - 0.01).abs() < 1e-9); // network_fees_sol (10_000_000 / 1e9)
        assert_eq!(&row[23], "1"); // pnl_sol
        assert_eq!(&row[24], "100"); // pnl_pct
    }

    #[test]
    fn positions_csv_tp1_filled_from_rung_1_sale() {
        let pos = test_position(2, 1.0, Book::Live);
        let exit_rec = ExitRecord {
            id: Some(1),
            position_id: 2,
            timestamp: Utc::now(),
            amount: Default::default(),
            price: 1.5,
            native_received: 0.5,
            transaction_signature: "tp1_sig".to_string(),
            is_partial: true,
            percentage: 50.0,
            fees_raw: None,
        };
        let exit_fact = ExitFact {
            book: Book::Live,
            position_id: Some(2),
            mint: pos.mint.clone(),
            decided_at: Utc::now(),
            reason: "TakeProfit".to_string(),
            strategy_id: None,
            take_profit_level: Some(1),
            exit_percentage: Some(50.0),
            trigger_price: Some(1.5),
            sale_ref: Some("tp1_sig".to_string()),
            submitted: true,
            error: None,
            peak: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[exit_rec],
        };
        let csv_bytes = positions_csv(&[input], &[], &[exit_fact]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(&records[0][15], "true");
        assert_eq!(&records[0][16], "1");
    }

    #[test]
    fn positions_csv_tp1_false_when_logged_without_rung_1() {
        let pos = test_position(3, 1.0, Book::Live);
        let exit_rec = ExitRecord {
            id: Some(1),
            position_id: 3,
            timestamp: Utc::now(),
            amount: Default::default(),
            price: 0.9,
            native_received: 0.45,
            transaction_signature: "sl_sig".to_string(),
            is_partial: false,
            percentage: 100.0,
            fees_raw: None,
        };
        let exit_fact = ExitFact {
            book: Book::Live,
            position_id: Some(3),
            mint: pos.mint.clone(),
            decided_at: Utc::now(),
            reason: "StopLoss".to_string(),
            strategy_id: None,
            take_profit_level: None,
            exit_percentage: None,
            trigger_price: Some(0.9),
            sale_ref: Some("sl_sig".to_string()),
            submitted: true,
            error: None,
            peak: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[exit_rec],
        };
        let csv_bytes = positions_csv(&[input], &[], &[exit_fact]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(&records[0][15], "false");
        assert_eq!(&records[0][16], "0");
    }

    #[test]
    fn positions_csv_tp1_empty_when_not_logged() {
        let pos = test_position(4, 1.0, Book::Live);
        let exit_rec = ExitRecord {
            id: Some(1),
            position_id: 4,
            timestamp: Utc::now(),
            amount: Default::default(),
            price: 1.0,
            native_received: 0.5,
            transaction_signature: "unlogged_sig".to_string(),
            is_partial: false,
            percentage: 100.0,
            fees_raw: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[exit_rec],
        };
        let csv_bytes = positions_csv(&[input], &[], &[]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(&records[0][15], "");
        assert_eq!(&records[0][16], "");
    }

    #[test]
    fn positions_csv_max_pnl_pct_from_price_highest() {
        let mut pos = test_position(5, 1.0, Book::Live);
        pos.price_highest = 2.0;
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[],
        };
        let csv_bytes = positions_csv(&[input], &[], &[]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        let max_pnl: f64 = records[0][12].parse().unwrap();
        assert!((max_pnl - 100.0).abs() < 1e-9);
    }

    #[test]
    fn positions_csv_token_age_is_fractional_hours() {
        let pos = test_position(50, 1.0, Book::Live);
        let entry_fact = EntryFact {
            book: Book::Live,
            position_id: Some(50),
            entry_ref: "entry_sig_123".to_string(),
            mint: pos.mint.clone(),
            strategy_id: None,
            decided_at: pos.entry_time,
            token_created_at: Some(pos.entry_time - chrono::Duration::minutes(90)),
            market_cap_usd: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[],
        };
        let csv_bytes = positions_csv(&[input], &[entry_fact], &[]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        let age_hours: f64 = records[0][8].parse().unwrap();
        assert!((age_hours - 1.5).abs() < 1e-9);
    }

    #[test]
    fn positions_csv_missing_values_are_empty() {
        let mut pos = test_position(6, 1.0, Book::Live);
        pos.entry_liquidity_native = None;
        pos.price_lowest = 0.0;
        pos.pnl = None;
        pos.pnl_percent = None;
        pos.closed_reason = None;
        pos.entry_fee_raw = None;
        pos.exit_fee_raw = None;

        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[],
        };
        let csv_bytes = positions_csv(&[input], &[], &[]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        let row = &records[0];

        assert_eq!(&row[8], ""); // token_age_hours_at_entry
        assert_eq!(&row[9], ""); // market_cap_usd_at_entry
        assert_eq!(&row[10], ""); // entry_liquidity_sol
        assert_eq!(&row[13], ""); // trough_pnl_pct
        assert_eq!(&row[14], ""); // time_to_peak_minutes
        assert_eq!(&row[15], ""); // tp1_filled
        assert_eq!(&row[16], ""); // max_tp_level_filled
        assert_eq!(&row[18], ""); // final_exit_reason
        assert_eq!(&row[19], ""); // final_trigger_price
        assert_eq!(&row[20], ""); // final_fill_price
        assert_eq!(&row[21], ""); // final_slippage_vs_trigger_pct
        assert_eq!(&row[22], ""); // network_fees_sol
        assert_eq!(&row[23], ""); // pnl_sol
        assert_eq!(&row[24], ""); // pnl_pct
    }

    #[test]
    fn positions_csv_trough_unset_is_empty() {
        let mut pos = test_position(7, 1.0, Book::Live);
        pos.price_lowest = 0.0;
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[],
        };
        let csv_bytes = positions_csv(&[input], &[], &[]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(&records[0][13], "");
    }

    #[test]
    fn sales_csv_one_row_per_sale_joined_by_ref() {
        let pos = test_position(8, 1.0, Book::Live);
        let t1 = Utc::now() - chrono::Duration::minutes(10);
        let t2 = Utc::now();
        let s1 = ExitRecord {
            id: Some(1),
            position_id: 8,
            timestamp: t1,
            amount: Default::default(),
            price: 1.2,
            native_received: 0.3,
            transaction_signature: "ref_sale_1".to_string(),
            is_partial: true,
            percentage: 50.0,
            fees_raw: Some(1_000_000),
        };
        let s2 = ExitRecord {
            id: Some(2),
            position_id: 8,
            timestamp: t2,
            amount: Default::default(),
            price: 1.5,
            native_received: 0.4,
            transaction_signature: "ref_sale_2".to_string(),
            is_partial: false,
            percentage: 100.0,
            fees_raw: Some(2_000_000),
        };
        let ef1 = ExitFact {
            book: Book::Live,
            position_id: Some(8),
            mint: pos.mint.clone(),
            decided_at: t1,
            reason: "TakeProfit".to_string(),
            strategy_id: None,
            take_profit_level: Some(1),
            exit_percentage: Some(50.0),
            trigger_price: Some(1.2),
            sale_ref: Some("ref_sale_1".to_string()),
            submitted: true,
            error: None,
            peak: None,
        };
        let ef2 = ExitFact {
            book: Book::Live,
            position_id: Some(8),
            mint: pos.mint.clone(),
            decided_at: t2,
            reason: "TakeProfit".to_string(),
            strategy_id: None,
            take_profit_level: Some(2),
            exit_percentage: Some(100.0),
            trigger_price: Some(1.5),
            sale_ref: Some("ref_sale_2".to_string()),
            submitted: true,
            error: None,
            peak: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[s1, s2],
        };
        let csv_bytes = sales_csv(&[input], &[ef1, ef2]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        assert_eq!(records.len(), 2);

        assert_eq!(&records[0][3], "1");
        assert_eq!(&records[0][5], "TakeProfit");
        assert_eq!(&records[0][6], "1");
        assert_eq!(&records[0][9], "1.2");
        assert_eq!(&records[0][13], "ref_sale_1");

        assert_eq!(&records[1][3], "2");
        assert_eq!(&records[1][5], "TakeProfit");
        assert_eq!(&records[1][6], "2");
        assert_eq!(&records[1][9], "1.5");
        assert_eq!(&records[1][13], "ref_sale_2");
    }

    #[test]
    fn sales_csv_slippage_vs_trigger() {
        let pos = test_position(9, 1.0, Book::Live);
        let s = ExitRecord {
            id: Some(1),
            position_id: 9,
            timestamp: Utc::now(),
            amount: Default::default(),
            price: 2.1,
            native_received: 0.5,
            transaction_signature: "ref_slip".to_string(),
            is_partial: false,
            percentage: 100.0,
            fees_raw: None,
        };
        let ef = ExitFact {
            book: Book::Live,
            position_id: Some(9),
            mint: pos.mint.clone(),
            decided_at: Utc::now(),
            reason: "TakeProfit".to_string(),
            strategy_id: None,
            take_profit_level: Some(1),
            exit_percentage: None,
            trigger_price: Some(2.0),
            sale_ref: Some("ref_slip".to_string()),
            submitted: true,
            error: None,
            peak: None,
        };
        let input = ExportInput {
            book: Book::Live,
            position: &pos,
            exits: &[s],
        };
        let csv_bytes = sales_csv(&[input], &[ef]).unwrap();
        let mut reader = csv::Reader::from_reader(&csv_bytes[..]);
        let records: Vec<csv::StringRecord> = reader.records().map(|r| r.unwrap()).collect();
        let slippage: f64 = records[0][10].parse().unwrap();
        assert!((slippage - 5.0).abs() < 1e-9);
    }

    // ---- T21b: exit facts ----

    use crate::trader::paper::{PaperLegEvidence, PaperLegFill, PaperSellFill};
    use crate::trader::{TradeAction, TradePriority, TradeReason};

    fn exit_decision(
        book: Book,
        reason: TradeReason,
        rung: Option<u32>,
        pct: Option<f64>,
        trigger: f64,
    ) -> TradeDecision {
        TradeDecision {
            position_id: Some("42".to_string()),
            mint: "Mint1111111111111111111111111111111111111111".to_string(),
            action: TradeAction::Sell,
            reason,
            strategy_id: Some("exit_strat".to_string()),
            book,
            timestamp: Utc::now(),
            priority: TradePriority::High,
            price_native: Some(trigger),
            size_native: None,
            exit_percentage: pct,
            take_profit_level: rung,
            slippage_pct: None,
            paper_leg_key: None,
        }
    }

    fn paper_filled(decision: &TradeDecision, leg_ref: &str) -> TradeResult {
        let fill = PaperSellFill {
            token_amount: 1000.0,
            market_price_sol: 0.002,
            priced_from_pool: true,
            fill_price_sol: 0.0019,
            gross_sol: 1.9,
            referral_fee_sol: 0.0095,
            network_fee_sol: 0.000005,
            priority_fee_sol: 0.0001,
            net_proceeds_sol: 1.89,
            model: crate::trader::paper::PaperModel::Quote,
            quote: None,
        };
        TradeResult::paper(
            decision.clone(),
            PaperLegEvidence {
                leg_ref: leg_ref.to_string(),
                position_id: 42,
                fill: PaperLegFill::Sell(fill),
                replayed: false,
            },
        )
    }

    fn assert_paper_exit(reason: TradeReason, name: &str, rung: Option<u32>, pct: Option<f64>) {
        let decision = exit_decision(Book::Paper, reason, rung, pct, 0.002);
        let result = paper_filled(&decision, "leg-1");
        let fact = exit_fact(&decision, ExitOutcome::Done(&result));
        assert_eq!(fact.book, Book::Paper);
        assert_eq!(fact.position_id, Some(42));
        assert_eq!(fact.reason, name);
        assert_eq!(fact.take_profit_level, rung);
        assert_eq!(fact.exit_percentage, pct);
        assert_eq!(fact.trigger_price, Some(0.002));
        assert_eq!(fact.sale_ref.as_deref(), Some("leg-1"));
        assert_eq!(fact.strategy_id.as_deref(), Some("exit_strat"));
        assert!(fact.submitted);
        assert_eq!(fact.error, None);
        assert_eq!(fact.decided_at, decision.timestamp);
    }

    #[test]
    fn exit_fact_stop_loss() {
        assert_paper_exit(TradeReason::StopLoss, "StopLoss", None, None);
    }

    #[test]
    fn exit_fact_take_profit_rung_1() {
        assert_paper_exit(TradeReason::TakeProfit, "TakeProfit", Some(1), Some(50.0));
    }

    #[test]
    fn exit_fact_break_even() {
        assert_paper_exit(TradeReason::BreakEvenStop, "BreakEvenStop", None, None);
    }

    #[test]
    fn exit_fact_time_override() {
        assert_paper_exit(TradeReason::TimeOverride, "TimeOverride", None, None);
    }

    #[test]
    fn exit_fact_stagnation() {
        assert_paper_exit(TradeReason::TimeStagnation, "TimeStagnation", None, None);
    }

    #[test]
    fn exit_fact_strategy_exit() {
        assert_paper_exit(TradeReason::StrategyExit, "StrategyExit", None, None);
    }

    #[test]
    fn exit_fact_live_uses_tx_signature() {
        let decision = exit_decision(
            Book::Live,
            TradeReason::TakeProfit,
            Some(1),
            Some(50.0),
            0.002,
        );
        let result = TradeResult::success(decision.clone(), "SIG123".to_string(), None, None, None);
        let fact = exit_fact(&decision, ExitOutcome::Done(&result));
        assert_eq!(fact.sale_ref.as_deref(), Some("SIG123"));
        assert_eq!(fact.position_id, Some(42));
        assert!(fact.submitted);
    }

    #[test]
    fn exit_fact_failed_exit_recorded_unsubmitted() {
        let decision = exit_decision(Book::Live, TradeReason::StopLoss, None, None, 0.001);
        let fact = exit_fact(&decision, ExitOutcome::Failed("rpc timeout"));
        assert!(!fact.submitted);
        assert_eq!(fact.sale_ref, None);
        assert_eq!(fact.error.as_deref(), Some("rpc timeout"));
        assert_eq!(fact.trigger_price, Some(0.001));

        let refused = TradeResult::failure_at(
            decision.clone(),
            crate::trader::TradeStep::Quote,
            "no route".to_string(),
            0,
        );
        let fact = exit_fact(&decision, ExitOutcome::Done(&refused));
        assert!(!fact.submitted);
        assert_eq!(fact.sale_ref, None);
        assert_eq!(fact.error.as_deref(), Some("no route"));
    }

    #[test]
    fn record_exit_carries_the_peak_and_is_captured() {
        forget_peak(Book::Paper, 42);
        let at = Utc::now();
        note_peak(Book::Paper, 42, 0.004, at);
        let decision = exit_decision(
            Book::Paper,
            TradeReason::TakeProfit,
            Some(1),
            Some(50.0),
            0.004,
        );
        let result = paper_filled(&decision, "leg-tp1");
        let captured = capture_submitted(|| record_exit(&decision, ExitOutcome::Done(&result)));
        assert_eq!(captured.len(), 1);
        let Fact::Exit(fact) = &captured[0] else {
            panic!("expected an exit fact");
        };
        assert_eq!(fact.peak, Some(Peak { price: 0.004, at }));
        // A partial exit keeps the peak for the rest of the round.
        assert!(peak(Book::Paper, 42).is_some());
        forget_peak(Book::Paper, 42);
    }

    #[test]
    fn record_exit_forgets_peak_after_paper_full_exit_only() {
        let at = Utc::now();
        // Paper full exit, filled: forgotten.
        note_peak(Book::Paper, 42, 0.004, at);
        let decision = exit_decision(Book::Paper, TradeReason::StopLoss, None, None, 0.001);
        let result = paper_filled(&decision, "leg-sl");
        capture_submitted(|| record_exit(&decision, ExitOutcome::Done(&result)));
        assert!(peak(Book::Paper, 42).is_none());

        // Paper full exit that failed: kept.
        note_peak(Book::Paper, 42, 0.004, at);
        capture_submitted(|| record_exit(&decision, ExitOutcome::Failed("no quote")));
        assert!(peak(Book::Paper, 42).is_some());
        forget_peak(Book::Paper, 42);

        // Live full exit, submitted: kept (verification may still fail).
        note_peak(Book::Live, 42, 0.004, at);
        let live = exit_decision(Book::Live, TradeReason::StopLoss, None, None, 0.001);
        let sent = TradeResult::success(live.clone(), "SIG".to_string(), None, None, None);
        capture_submitted(|| record_exit(&live, ExitOutcome::Done(&sent)));
        assert!(peak(Book::Live, 42).is_some());
        forget_peak(Book::Live, 42);
    }

    #[test]
    fn record_exit_never_fails_when_log_unavailable() {
        // No tokio runtime on this thread: the queue cannot start, so the fact is dropped
        // and counted, and record_exit still returns normally.
        let decision = exit_decision(Book::Live, TradeReason::StopLoss, None, None, 0.001);
        let before = dropped_count();
        record_exit(&decision, ExitOutcome::Failed("x"));
        assert!(dropped_count() > before);
    }
}

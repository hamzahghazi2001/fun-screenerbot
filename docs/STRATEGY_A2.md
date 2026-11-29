# STRATEGY_A2 — strategy change after the first paper run (2026-11-29)

Short handoff for Claude Code. Full research: Project doc `claude/07_STRATEGY_RESEARCH_A2.md`.

## Why the change

Paper run 25–29 Nov (BreakoutRetest entry, exit A: -50% stop, +900% sell 90%, 48h):
- 7 closed, 1 win (+11%), realized -0.0733 SOL on 0.203 SOL deployed (-36% per trade). 2 open at -23% / -27%.
- 4 stops filled at -51% to -55% (5 s position monitor + 3/10/25% sell slippage ladder).
- Only 4 tokens passed filters (~163k rejected); tokens were 1–49 days old, not the 24–72h universe the exits were designed for.
- 9 entries over 5 tokens: re-entries 2–3h after a close. Paper never applies the live -15% loss blacklist, and the close cooldown was the default 15 min.
- Reported timeline implies 3 positions open at once under a 2-slot cap: unresolved (likely wrong exit labels or time zones; paper book refuses a third at `open.len() >= max_open`).

Diagnosis: wrong universe first, weak entry second, exits worked as designed.

## A2 in one paragraph

Young tokens (3–72h), entry on DexScreener buy/sell flow (no candles needed), sell 50% at +100% so the stake comes back, break-even on the rest, sell 40% more at 10x, giveback / liquidity-drop / 48h exits. The test question becomes "do ≥ 27–35% of entries double?", measurable in 40 trades. A random-entry baseline (S3) must be beaten or the signal has no edge.

All of A2 is config except the three tasks below. The owner applies config through the dashboard; Claude Code does not edit config.toml.

## New tasks (add to docs/TASKS.md under "## Day 3 — A2 measurement"; keep T11–T17 as they are)

Rules unchanged: never edit `src/wallets` or `src/chains/solana/swaps`; never push; never run the bot; no `--dangerously-skip-permissions`. Plan in `tasks/TXX.md` and show it before code.

- [ ] **T21 Trade excursion log + CSV export** · agy flash-high writes, claude reviews the exit hook
  - Goal: for every closed position on both books, persist and export: entry time, exit time, entry strategy id, token age and market cap at entry, peak and trough P&L % (`price_highest` / `price_lowest` already exist in `src/positions/types.rs` — reuse them, check they are persisted), time to peak, exit reason (stop / TP rung / break-even / time override / stagnation / strategy exit / manual), trigger price vs fill price for the exit, fees.
  - First step: inventory what is already stored (`src/positions/types.rs`, `state.rs`, `operations/close.rs`, `apply.rs`, ledger) and only add what is missing.
  - Files (expected): `src/positions/{types,state}.rs` + DB migration if needed, `src/trader/monitors/exit.rs` (record only, no behaviour change), `src/trader/paper/executor.rs`, one webserver route for CSV.
  - Tests: exit reason recorded for each exit path in paper; CSV row matches position; behaviour unchanged with export unused.

- [ ] **T23 SOL reserve before entry** · claude (money path)
  - Goal: `trader.min_sol_reserve_sol: f64 = 0.0` (off = upstream). When > 0, refuse a new entry if cached SOL balance − trade size − ~0.0021 SOL token-account rent − fee estimate < reserve. Paper uses its own paper balance. Recommended value 0.02.
  - Files: `src/config/schemas/trader.rs`, `src/trader/config.rs`, new `src/trader/safety/reserve.rs`, `src/trader/safety/mod.rs`, `src/trader/admission.rs`, `locales/en/config.ftl`.
  - Tests: `reserve_zero_matches_upstream`, `entry_refused_below_reserve`, `entry_allowed_at_exact_reserve`, `reserve_counts_rent_and_fees`.

- [ ] **T22 RandomGate entry condition (baseline)** · split like T05a/T05: T22a evaluator · claude, T22 registration · flash
  - Goal: ENTRY condition `RandomGate { pass_pct }` (0–100), seeded per (mint, evaluation minute) so a re-check in the same minute gives the same answer; true with probability pass_pct/100. Used only for the S3 baseline strategy.
  - Files: `src/strategies/conditions/random_gate.rs`, `src/strategies/conditions/mod.rs`, `src/strategies/conditions/catalog.rs`, `locales/en/strategies.ftl`, `tools/tests/fixtures/dashboard/trader/strategies_condition_schemas.json`.
  - Tests: `random_gate_0_never`, `random_gate_100_always`, `random_gate_deterministic_same_minute`, `random_gate_rate_close_to_pass_pct` (10k samples ±2pp), catalog/condition_schema listing tests.

Parked (not now): T20 never-re-enter (cooldown 1440 covers it), T19 min breakout (only if S2 is kept), T24 local candles (only if candles stay stale), slot-cap test (check Positions tab first). Old T11–T14 after ~80 logged trades; T15–T16 optional (config covers the runner); T17 any time.

## Order

T21 → T23 → T22 → (owner: push, build, install incl. T10c) → optional T15/T16 → T17.

## Success gate (owner judges, not code)

40 paper trades on distinct tokens: pass if ≥ 25% reach +100%, average net ≥ 0 per trade, S1 beats S3 by ≥ 10 points, stop fills within 8 points of trigger. Early kill at 20 trades if none reached +100% or average ≤ -40%.
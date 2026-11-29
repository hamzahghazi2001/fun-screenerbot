# TASKS — fork build plan (from docs/SPEC.md "Two days, hour by hour")

Loop per CLAUDE.md: write `tasks/TXX.md` from the real files → `scripts/agy-task.sh TXX <model>` →
review `git diff` + named tests → max 2 `--fix` → commit `TXX: <summary>` and tick here.
Each task is one feature, ≤ 4 files, and must leave `cargo nextest run --all-targets` green.
All new config fields default to upstream behaviour. 🔒 = stop and ask before committing.

Models: **opus** = claude-opus-4-6-thinking · **sonnet** = claude-sonnet-4-6 · **flash** = gemini-3.8-flash-medium · **flash-high** = gemini-3.8-flash-high (fallback on 429) · **claude** = written by Claude in-session (agy Claude models quota-capped until ~2026-11-30)

## Day 1 — holder gate, breakout-retest, live on exit A

### F0 Baseline
- [x] **T00 Baseline green run** · flash (baseline at dfe1c9b2e, `CARGO_BUILD_JOBS=2 cargo nextest run --all-targets --no-tests=fail`: 4001 passed, 0 failed, 116 skipped; recorded here, HANDOFF.md not created)
  - Goal: `cargo fetch`, warm `cargo build`, record the baseline `CARGO_BUILD_JOBS=2 cargo nextest run --all-targets --no-tests=fail` (pass/fail counts, any pre-existing failures) in docs/HANDOFF.md. No code changes.
  - Files: `docs/HANDOFF.md`
  - Tests: full suite (SPEC test 1). Any failure here blocks F1 until understood.

### F1 HolderGate (first feature)
Gate before T03 spec: read Explore Mode rejection reasons — does `max_top_holder_pct = 5` reject nearly everything (i.e. RugCheck leaves pool vaults in `topHolders`)? Put the answer and a sample `topHolders` payload into tasks/T03.md.

- [x] **T01 HolderGate config fields** · flash
  - Goal: append to `RugCheckFilters`: `holder_gate_enabled: bool = false`, `max_top_10_holders_pct: f64 = 20.0` (used only when the gate is on). Gate on ⇒ pool/LP/AMM holders excluded, top-1/3/10 computed on ordinary holders, empty `top_holders` rejects.
  - Files: `src/config/schemas/filtering.rs`, `locales/en/config.ftl`
  - Tests: `metadata_catalog_tests`, the RugCheck defaults test in `filtering.rs` (extend it to assert the two new defaults).

- [x] **T02 HolderGate rejection reasons** · sonnet
  - Goal: add `RugcheckTop10HoldersTooHigh` and `RugcheckTopHoldersMissing` to `FilterRejectionReason`, mapped to source RugCheck, with English labels.
  - Files: `src/filtering/sources/rejection.rs`, `src/filtering/sources/mod.rs`, `locales/en/filtering.ftl`
  - Tests: `cargo nextest run -E 'test(/rejection|filtering_sources/)'`

- [x] **T03 Pool-holder classifier (pure)** · opus
  - Goal: new `src/fork/holder_gate.rs`: `ordinary_holders(&[TokenHolder], &PoolContext) -> Vec<&TokenHolder>` excluding holders whose `owner`/`address` is a known AMM/LP authority or a pool vault of the token; `top_n_sum(.., n)` with the NaN rules of `three_largest_pcts`. Creates the `src/fork` module.
  - Files: `src/fork/holder_gate.rs`, `src/fork/mod.rs`, `src/lib.rs` (one `// FORK:` mod line)
  - Tests (inline `#[cfg(test)]`): `pool_vault_excluded`, `amm_authority_owner_excluded`, `ordinary_holder_kept`, `nan_pct_dropped`, `top10_sum_with_fewer_than_10_holders`.

- [x] **T04 Wire HolderGate into RugCheck stage** · opus
  - Goal: in `check_holder_distribution`, when `holder_gate_enabled`: empty list → `RugcheckTopHoldersMissing`; top-1/top-3 on ordinary holders; top-10 sum `>` `max_top_10_holders_pct` → `RugcheckTop10HoldersTooHigh`. Gate off ⇒ byte-for-byte upstream behaviour.
  - Files: `src/filtering/sources/rugcheck.rs`, `tests/filtering_sources.rs`
  - Tests: `holder_gate_excludes_pool_account`, `holder_gate_top10_exactly_20_passes`, `holder_gate_top10_above_20_rejects`, `holder_gate_empty_list_rejects`, `holder_gate_off_matches_upstream` (SPEC test 3, F1 part).
- [ ] **T04b (deferred): include RugCheck markets[].pubkey as pool accounts**, split into T04b-1 (TokenHolder pool_market field plus test literals) and T04b-2 (parse markets, gate, tests). Build only if live data shows many-pool tokens being over-rejected. Notes: curve1.json is the PUMP token with 442 markets and cannot back a real-vault test; use synthetic holders if built.

### F2 BreakoutRetest
- [x] **T05a BreakoutRetest evaluator (unregistered)** · flash-high (sonnet 429, ran on fallback)
  - Goal: new ENTRY condition per SPEC §"The entry rule tree" + F2 prompt: params `timeframe 5m, resistance_lookback 24, retest_window 1-12 (12), retest_tolerance_pct 1.5, max_candle_change_pct 25, require_higher_low true`; closed candles only; pseudocode and Err-vs-false table in tasks/T05a.md. Not registered yet.
  - Files: `src/strategies/conditions/breakout_retest.rs`, `src/strategies/conditions/mod.rs` (mod + pub use), `src/strategies/error_text.rs`, `locales/en/strategies.ftl` (error labels)
  - Tests: inline `breakout_retest_*`, `error_text` tests.

- [x] **T05 Register BreakoutRetest** · flash · 5 files (owner-approved: registration breaks two listing tests unless they change together)
  - Files: `src/strategies/conditions/mod.rs`, `locales/en/strategies.ftl`, `tools/tests/fixtures/dashboard/trader/strategies_condition_schemas.json`, `tests/strategies_engine.rs`, `tests/strategies_conditions.rs`
  - Tests: `cargo nextest run -E 'test(/catalog|condition_schema|registry_exposes|no_condition_window/)'`

- [x] **T06 BreakoutRetest boundary tests** · flash-high (T05a tests 9-12 covered only 3 of 10; added all 10 via the public evaluate path, no condition change)
  - Goal: 10 boundary tests; fix the condition only if one fails.
  - Files: `tests/strategies_conditions.rs`, `src/strategies/conditions/breakout_retest.rs`
  - Tests: `breakout_retest_tolerance_exactly_1_5_pct`, `..._candle_change_exactly_25_pct`, `..._23_candles_is_err`, `..._24_candles_ok`, `..._forming_candle_excluded`, `..._stale_series_is_err`, `..._no_retest_touch_false`, `..._close_below_level_false`, `..._higher_low_required`, `..._retest_window_expired_false` (SPEC test 2).

### Build + deploy prep
- [x] **T07 Trim CI to the Linux headless build** · flash (also removed the macOS release-gate test in tools/tests/macos_signing.test.mjs that read build.yml; actionlint not installed, YAML checked with PyYAML)
  - Goal: reduce `build.yml` to the single Linux headless job on `ubuntu-22.04` (glibc < 2.34), triggered on `v*` tags and `workflow_dispatch`, uploading the binary as an artifact.
  - Files: `.github/workflows/build.yml`
  - Tests: `actionlint` if installed, else YAML parse; no Rust change.

Manual gate (you): merge F1+F2 to `fork/main`, CI build, deploy, exit-A TOML + 48h EXIT strategy, entry tree TokenAge + BreakoutRetest, SPEC tests 4-6, then `trader.enabled = true`.

### F3 Dynamic sizing + third slot (money path)
- [x] **T08 Sizing config fields** · flash
  - Goal: append to `TraderConfig`: `dynamic_size_enabled = false`, `dynamic_size_pct = 10.0`, `dynamic_size_floor_sol = 0.001`, `dynamic_size_ceiling_sol = 10.0`, `third_slot_threshold_usd = 40.0`, `third_slot_max_positions = 3`.
  - Files: `src/config/schemas/trader.rs`, `locales/en/config.ftl`
  - Tests: `metadata_catalog_tests`, trader defaults test.

- [x] **T09 Sizing + slot math (pure)** · claude (fresh-session review pending, with T10)
  - Goal: `src/fork/balance.rs`: `dynamic_trade_size(balance_sol, &cfg) -> Result<f64>` (10%, clamped floor..ceiling, Err on NaN/≤0/unknown balance) and `slot_cap(balance_sol, sol_usd: Option<f64>, &cfg) -> usize` (≥ $40 → 3, missing/NaN price → base cap).
  - Files: `src/fork/balance.rs`, `src/fork/mod.rs`
  - Tests (inline): `size_floor_applies`, `size_ceiling_applies`, `size_nan_balance_err`, `slot_flip_exactly_40_usd`, `slot_below_40_usd_is_2`, `missing_price_gives_2_slots`.

- [x] **T10 Wire sizing into trader + semaphore** 🔒 if the balance cache lives under `src/wallets` · claude (balance read-only from src/wallets, owner-approved; semaphore in positions/worker.rs not state.rs; tests inline; third-slot race → T10b; fresh-session review of T09+T10+T10b done 2026-11-25: no blocker, one should-fix (permit check uncapped when dynamic sizing is switched off at runtime) closed by T10c)
  - Goal: `get_trade_size_native()` / `get_max_open_positions()` use T09 when enabled, reading a cached SOL balance (no new RPC); capacity check uses `slot_cap`; `GLOBAL_POSITION_SEMAPHORE` sized at `max(max_open_positions, third_slot_max_positions)` when enabled so 3 slots need no restart.
  - Files: `src/trader/config.rs`, `src/trader/safety/limits.rs`, `src/positions/state.rs`, `tests/trading.rs`
  - Tests: `dynamic_size_off_uses_trade_size_sol`, `dynamic_size_on_uses_balance`, `capacity_check_allows_third_slot_above_40`, `semaphore_sized_for_third_slot` (SPEC test 3, F3 part). Then fresh-session review (SPEC test 7).
- [x] **T10b Close the third-slot race** · claude (re-check slot cap after the permit in open.rs; permits_in_use accounts for boot overflow holders)
  - Files: `src/positions/state.rs`, `src/positions/operations/open.rs`, `src/trader/config.rs`, `tests/positions_lifecycle.rs`
  - Tests: `permit_check_*`, `racing_opens_cannot_take_the_third_slot_below_40`, `a_slot_is_released_at_most_once_however_many_paths_run`. Then fresh-session review of T09 + T10 + T10b (SPEC test 7).

- [x] **T10c Cap the permit check when dynamic sizing is off** · claude (off: `in_use <= max_open_positions`; was always allowed, so a semaphore booted with 3 permits let a third position open after a runtime switch-off)
  - Files: `src/trader/config.rs`
  - Tests: `permit_check_off_uses_max_open_positions`, `permit_check_switched_off_at_runtime_caps_third_permit`, `permit_check_*`, `racing_opens_cannot_take_the_third_slot_below_40`.

## Day 2 — score, runner-only trail, option to switch to exit B

### F4 CandidateScore + Telegram
- [ ] **T11 Score function (pure)** · claude
  - Goal: `src/fork/score.rs`: `score(&ScoreInputs) -> ScoreBreakdown` (chart quality from retest geometry, buyers from buy/sell counts + ratio, liquidity from `liquidity_sol`, minus capped AI penalty, clamped 0..=100). Missing input → Err.
  - Files: `src/fork/score.rs`, `src/fork/mod.rs`
  - Tests (inline): `score_clamped_0_100`, `ai_penalty_only_subtracts`, `no_ai_verdict_penalty_zero`, `missing_input_err`, `nan_inputs_err`.

- [ ] **T12 CandidateScore condition** · split like T05a/T05: T12a evaluator · claude, T12 registration (mod.rs, .ftl, fixture, listing tests) · flash
  - Goal: ENTRY condition `CandidateScore {min_score}` calling T11; true iff score ≥ min_score.
  - Files: `src/strategies/conditions/candidate_score.rs`, `src/strategies/conditions/mod.rs`, `locales/en/strategies.ftl`, `tools/tests/fixtures/dashboard/trader/strategies_condition_schemas.json`
  - Tests: `cargo nextest run -E 'test(/catalog|condition_schema/)'`

- [ ] **T13 CandidateScore tests** · flash-high
  - Files: `tests/strategies_conditions.rs`
  - Tests: `candidate_score_exactly_min_passes`, `candidate_score_below_min_false`, `candidate_score_missing_data_err`, `candidate_score_ai_cannot_raise`.

- [ ] **T14 Score line on "position opened"** · flash
  - Goal: `msg_position_opened` gets an optional score breakdown and prints one `Score NN/100 (chart a · buyers b · liq c · ai −d)` line; absent → no line.
  - Files: `src/telegram/messages.rs`, `src/telegram/notifier.rs` (+ the trader call site if it must pass the score; name it in tasks/T14.md, ≤ 4 total)
  - Tests: `position_opened_with_score_line`, `position_opened_without_score_unchanged`.

### F5 Runner-only trail (money path)
- [ ] **T15 Runner-only trail field** · flash
  - Goal: append `trailing_stop_runner_only: bool = false` to `TraderConfig`.
  - Files: `src/config/schemas/trader.rs`, `locales/en/config.ftl`
  - Tests: `metadata_catalog_tests`, trader defaults test.

- [ ] **T16 Runner-only trail logic** · claude
  - Goal: when on, the trail is skipped until every ladder step has filled, then arms at the last rung's fill price with peak reset; stop loss keeps precedence; trail and TP can never sell the same tokens in one tick.
  - Files: `src/trader/policy.rs`, `src/trader/evaluators/exit_rules.rs`, `tests/trader_exits.rs`
  - Tests: `runner_trail_silent_before_last_rung`, `runner_trail_arms_at_last_rung_with_peak_reset`, `runner_trail_stop_loss_still_first`, `runner_trail_no_double_sell_same_tick`, `runner_trail_off_matches_upstream` (SPEC test 3, F5 part). Then fresh-session review of T10 + T16 (SPEC test 7).

Manual gate (you): CI build, deploy between trades, `dynamic_size_enabled = true`, add `CandidateScore` to the entry tree, choose exit A or B (`[100,400]`/`[50,25]` + `trailing_stop_runner_only = true`).

### Wrap-up
- [ ] **T17 Rebase runbook** · flash
  - Goal: HANDOFF.md section: rebasing `fork/main` onto a new upstream `v*` tag (`git rerere`, `// FORK:` grep, full nextest, fixture/ftl re-check), plus deploy/rollback steps from SPEC.
  - Files: `docs/HANDOFF.md`
  - Tests: none (docs).

### F-OHLCV Filter-passed tokens first
- [x] **T18 OHLCV passed-first flag** · flash-medium
  - Goal: append `passed_first: bool = false` to `OhlcvConfig`.
  - Files: `src/config/schemas/ohlcv.rs`, `locales/en/config.ftl`
  - Tests: `fork_ohlcv_passed_first_defaults_off`, `metadata_catalog_tests`.

- [x] **T18b OHLCV passed-first wiring** · flash-high
  - Goal: when on, fetch held then passed tokens (sorted), skip all others, fetch passed tokens at High (not persisted), override Throttle, refresh only 5m natively for passed non-Critical tokens. Off = upstream.
  - Files: `src/fork/ohlcv_priority.rs`, `src/fork/mod.rs`, `src/ohlcvs/monitor.rs`
  - Tests: the nine `ohlcv_*` unit tests in tasks/T18b.md plus three existing monitor tests.

## Day 3 — A2 measurement

Source: docs/STRATEGY_A2.md (order T21 → T23 → T22).

- [ ] **T21 Trade excursion log + CSV export** · agy flash-high writes, claude reviews the exit hook
  - Goal: for every closed position on both books, persist and export: entry time, exit time, entry strategy id, token age and market cap at entry, peak and trough P&L % (`price_highest` / `price_lowest` already exist in `src/positions/types.rs` — reuse them, check they are persisted), time to peak, exit reason (stop / TP rung / break-even / time override / stagnation / strategy exit / manual), trigger price vs fill price for the exit, fees.
  - First step: inventory what is already stored (`src/positions/types.rs`, `state.rs`, `operations/close.rs`, `apply.rs`, ledger) and only add what is missing.
  - Files (expected): `src/positions/{types,state}.rs` + DB migration if needed, `src/trader/monitors/exit.rs` (record only, no behaviour change), `src/trader/paper/executor.rs`, one webserver route for CSV.
  - Tests: exit reason recorded for each exit path in paper; CSV row matches position; behaviour unchanged with export unused.
  - Split (tasks/T21.md): [x] **T21a** store, queue, peak map, CSV builders · flash-high · [x] **T21a2** `fork_trade_log` wallet-scoped catalog store (`// FORK:` in database/catalog.rs), never an entry store, never records a wallet · claude · [x] **T21b** exit hook (reason, rung, trigger price, sale ref) · claude · [ ] **T21c** entry + peak hooks · flash-high · [ ] **T21d** CSV route · flash-medium

- [x] **T26 TokenAge pool fallback** · claude (entry logic; done before T21c, unblocks the live paper strategy)
  - Goal: TokenAge reads the earlier valid on-chain or pool time (`Token::created_at().age_origin()`), never discovery; nothing writes `blockchain_created_at`, so TokenAge was always Unknown.
  - Files: `src/trader/evaluators/strategies.rs` (`strategy_market_data`, `// FORK:`); dashboard "Test against a token" uses the same function via `live_strategy_context`.
  - Tests: `token_age_uses_pool_time_when_on_chain_missing`, `token_age_prefers_earlier_of_on_chain_and_pool`, `token_age_unknown_when_only_discovery_time`.

- [ ] **T23 SOL reserve before entry** · claude (money path)
  - Goal: `trader.min_sol_reserve_sol: f64 = 0.0` (off = upstream). When > 0, refuse a new entry if cached SOL balance − trade size − ~0.0021 SOL token-account rent − fee estimate < reserve. Paper uses its own paper balance. Recommended value 0.02.
  - Files: `src/config/schemas/trader.rs`, `src/trader/config.rs`, new `src/trader/safety/reserve.rs`, `src/trader/safety/mod.rs`, `src/trader/admission.rs`, `locales/en/config.ftl`.
  - Tests: `reserve_zero_matches_upstream`, `entry_refused_below_reserve`, `entry_allowed_at_exact_reserve`, `reserve_counts_rent_and_fees`.

- [ ] **T22 RandomGate entry condition (baseline)** · split like T05a/T05: T22a evaluator · claude, T22 registration · flash
  - Goal: ENTRY condition `RandomGate { pass_pct }` (0–100), seeded per (mint, evaluation minute) so a re-check in the same minute gives the same answer; true with probability pass_pct/100. Used only for the S3 baseline strategy.
  - Files: `src/strategies/conditions/random_gate.rs`, `src/strategies/conditions/mod.rs`, `src/strategies/conditions/catalog.rs`, `locales/en/strategies.ftl`, `tools/tests/fixtures/dashboard/trader/strategies_condition_schemas.json`.
  - Tests: `random_gate_0_never`, `random_gate_100_always`, `random_gate_deterministic_same_minute`, `random_gate_rate_close_to_pass_pct` (10k samples ±2pp), catalog/condition_schema listing tests.

## Later (not in the 2 days)
Per-entry-strategy exit policy in `resolve_exit_policy()` (A and B side by side) · Solana Tracker bundler/insider filter · passphrase layer on the wallet key · paper-mode shadow clone of the entry strategy (dashboard, no code).

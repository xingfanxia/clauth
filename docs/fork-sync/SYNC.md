# Fork ↔ upstream sync contract

The fork (xingfanxia/clauth, branch `main`) tracks upstream (uwuclxdy/clauth,
branch `mommy`) by **periodic true git merges** — never squash-rebases, never
cherry-pick-only sweeps. Adopted 2026-07-20 (UPS-2, merge `c112469`); the
pre-history is one 0.12.0 squash baseline, so `git log --first-parent main`
reads as the fork's own timeline.

Why merges: history and ledger-cited hashes survive; PR #51's head IS this
branch, so a merge updates the PR without a force-push; each sync pays only the
incremental conflict cost. A squash-rebase re-pays the whole fork delta every
time and invalidates every hash `.agent/PROGRESS.md` and memory cite.

## Doing a sync

1. `git fetch upstream && git log --oneline $(git merge-base main upstream/mommy)..upstream/mommy`
   — read the delta first; know what's landing.
2. Branch: `git checkout -b sync/upstream-<date>`; merge: `git merge upstream/mommy`.
3. Resolve by the principles below. `cargo nextest run --locked --all-targets
   --all-features` (never plain `cargo test`: same tests, several times
   slower), `cargo clippy --locked --all-targets --all-features -- -D warnings`
   with CI's toolchain (`stable`) and `cargo fmt --all -- --check` must be
   green, debug and `--release`, before the sync is handed off.
4. Fast-forward `main` to the sync branch, deploy (daemon + proxy restart),
   push. PR #51 picks the merge up automatically.
5. Ledger the sync in `.agent/PROGRESS.md` (UPS-N) and update the fork-delta
   inventory below if it changed.
6. Audit by the INVENTORY, not by upstream's headlines: for every fork-delta
   line below, `git diff <old-merge-base> upstream/mommy` over the code that
   line touches and say what upstream changed around it. UPS-19 skipped this
   and shipped a bricking bug: upstream's new unmodelled-key carry re-wrote the
   fork's `session_feed` alias beside `rolling_token` (a duplicate field), so
   the first login after the deploy left `config.toml` unloadable. A green
   suite had no test combining the two; the inventory named the alias.
7. Exercise every WRITE path once after deploying, not only the read side:
   load and re-save each live `config.toml` and `profiles.toml` in a throwaway
   `HOME` copy (configs only, never credentials) and load the result.

## Resolution principles

1. **Divergence-reduction**: where both sides implement the same idea, take
   upstream's shape and re-express the fork delta on top of it. Every line the
   fork doesn't need to own is a line the next sync doesn't conflict on.
2. **Fork-only subsystems survive with behavior intact** (inventory below).
3. **Upstream-only features are adopted wholesale** — including their config
   and TUI surfaces — then gated through fork axes where an axis matters
   (e.g. settings sync skips codex-harness profiles).
4. **Hard-cap rule (the PR #55 bug class)**: the folding predicates
   (`is_exhausted_from_usage` / `is_exhausted_from_info` with a member line,
   `weekly_blocked`) fold per-member overrides; the literal 100% cap must be
   judged through `is_exhausted_hard` / `weekly_hard_blocked` or an explicit
   `WEEKLY_HARD_BLOCK_PCT` line. Upstream carries both forms itself now (since
   before UPS-23), so the sweep checks that no site passes a member line where
   the cap is meant:
   `grep -n 'is_exhausted_from_usage(\|is_exhausted_from_info(\|weekly_blocked(' src/ | grep -v WEEKLY_HARD_BLOCK_PCT`
   and read each hit that sits in a serving-sink or last-resort pass.
5. **Wire compatibility beats field names**: Rust fields follow upstream
   renames (`wrap_off` → `switch_off_when_spent`), but status.json keys and
   on-disk spellings ccsbar/ccu read stay stable (serde rename / literal key).
6. **Merge-both test hunks truncate**: when a `both` resolution concatenates
   two suites, the first side's last function often loses its tail before the
   second side's header. Every "unclosed delimiter" in the compile loop is
   this; restore the tail from `git show HEAD^1:<path>`.

## Fork-delta inventory (what upstream does not have)

- **Codex, on top of upstream's engine.** The fork's own codex engine
  (CDX-1..6: isolated homes, standby refresh, passive JSONL reader, the
  `clauth resume <codex-profile>` carryover, `CodexPollPacing`) was RETIRED in
  UPS-18 for upstream's #69, which the fork wrote. What the fork still owns:
  - codex routing through the fork's control socket and the per-harness drain
    (`socket.rs` `resolve`, `tick.rs` `drain_codex_switch`), and the forced
    codex poll a socket `refresh` asks for (`codex_poll_due`). Since UPS-24
    the forced set is drained BEFORE upstream's `codex_usage_tick_flagged`
    and passed in as its `forced` parameter (upstream drains it after the
    codex leg and never forces a codex poll); a tick that loses its lease
    after the codex leg hands the set back to `refetch_queue`;
  - the localhost injection proxy, `clauth codex-proxy` (`src/codex_proxy/*`;
    renamed from `clauth proxy` / `src/proxy/` in UPS-20, when upstream took
    `proxy` for its registry of `clauth-<service>-proxy` binaries and the
    daemon started supervising those). It no longer stands any usage leg down
    (the CDX-5 stand-down was removed in the UPS-19 audit). The LaunchAgent
    runs `clauth codex-proxy`;
  - codex's shared app-server daemon: the module is upstream's since PR #100
    MERGED (2026-10-14, `6abaed40`, deadline follow-up `d6058ee2`). The fork
    adds only `codex_daemon::stale_since_at` + `operator_home` (since UPS-24
    `runtime::operator_codex_home`, upstream's operator resolution; the fork's
    `actions::switch_codex_home` is deleted) for `status.json`'s
    `codex_app_server_stale` and the socket's `codex_daemon_restart`
    (ccsbar's restart button);
  - the `codex_usage_poll` kill switch, honored inside upstream's
    `codex_usage_tick_flagged` due filter (re-applied in UPS-24; upstream
    never reads it). `codex_poll_due` reads upstream's `CodexPolled` memo
    (its `stamp`) since UPS-26. Upstream's hourly codex reset-list read
    (`codex_resets_tick`, UPS-26) is a second routine `wham` read the switch
    does not stop;
  - `oauth::PROXY_AGENT`, the codex proxy's upstream agent (no recv timeout,
    a 2 h global backstop), on upstream's `tls_roots::root_certs()` trust
    store since UPS-24, and the proxy's own `PROXY_ACTIVITY` /
    `PROXY_STOPPING` pair that upstream's `standby_pass` now requires;
  - `clauth migrate-codex`, the one-time move onto the two-file layout.
- **Scheduler**: the per-harness pending switch queue
  (`VecDeque<PendingSwitchEntry>`, one winner per harness, a failed attempt
  re-queued at the FRONT so a newer tap still wins). Upstream's queue is a
  `HashSet<PendingSwitchTarget>`; its `key_rejected_cause` rides the fork's
  entry since UPS-20 (`enqueue_pending_switch_away`), and a test-only
  `PendingSwitchTarget` projection (and, since UPS-24, its reverse `From`
  into a scheduler entry) lets upstream's tests assert and stage it
  unchanged. Both scheduler enqueues carry upstream's `lease_is_current`
  gate. Upstream's drain returns early unless this process holds the fetch
  lease; the fork applies that guard to SCHEDULER entries only
  (`tick.rs` `entry_runs_here`) — a socket tap is the operator's own switch
  and runs whoever fetches usage, its AUTH-1 spend claimed with no lease
  ticket. The drain takes upstream's `stored_login` drop/defer, the macOS
  bare-item settle (`defer_switch_quietly`) and the `Stopping` requeue on the
  fork's per-harness loop; the give-up lives at the backoff gate (upstream's
  shape), keyed on the entry's own `retry_until`. Since UPS-28 the loop also
  takes upstream's no-op switch (`568e6f69`): the outgoing active is read off
  disk (`mirror_active_on_disk`), and a switch onto the account already active
  whose live slot serves no other account's stored login is `gated: false`
  (no bare-item settle, no AUTH-1 refresh; the hold re-checks and answers
  `GateNeeded`, re-queued quietly). Such a no-op is routine: the scan on the
  scheduler thread re-queues a target while the main loop's drain, which
  took the queue first, is still landing it (2026-12-03 in daemon.log: an
  auto-switch, then `switched to` the same account one tick later).
  SCW-1/SCW-2, RLS-1 and the
  recovery-scan gating the fork carried are upstream's now (verified in the
  UPS-19 audit); the hard-cap rule above still applies to every new site.
- **Daemon surface**: status.json fork fields (`forecast` — since UPS-23
  upstream's own walk, `next_auto_switch_target_with_usage`, run with the
  active marked as leaving — `burn_aware`,
  `weekly_switch_threshold`, `last_error`, `last_switch`, the codex keys
  `codex_snapshot_at` / `codex_rate_limit_reached` /
  `codex_plan_until(_estimated)` and `codex_reset_credits` — the last sourced
  from upstream's `UsageInfo::limit_resets.usable` since UPS-24, when upstream
  dropped `codex_reset_credits` from `UsageInfo` and began publishing
  `limit_resets` beside it), `no_five_hour_limit` (UPS-24: upstream keeps its
  plan verdict out of status.json; the fork publishes it per profile for
  ccsbar, from the same live-store-else-cache source as the queue slot;
  still fork-only after UPS-26, when upstream began drawing `no limit` in the
  TUI's Overview 5h cell from the same verdict),
  tokens.json feed, per-member gate/override
  socket commands (`fallback_config.rs`, persisting through upstream's
  `update_profile_config` read-modify-write since UPS-24 — `save_profile` is
  test-only upstream), the `clauth fallback` verb, `clauth doctor`, the
  per-step tick timer (`daemon/tick_timing.rs`, which names upstream's new
  tick steps too: `herdr_detect` since UPS-27), ccsbar/ccu client contracts.
  Since UPS-27 the drain logs through upstream's `auto_switch_log_line` /
  `switch_off_log_line` off `SwitchOutcome::left`, and the fork's RESCUE-2
  discard arm (`actions::switch_profile_discard_locked`) returns that
  outcome and runs upstream's `refuse_live_apply_before_credentials` like
  the closure it copies. Since UPS-28 `last_switch` is written only when the
  account moved (claude: the hold's `outcome.left` is not the target, and
  `from` is that `left`; codex: the active read before the switch is not the
  target), so a no-op switch never replaces the record ccsbar notifies from.
  Tests: `a_second_queued_switch_onto_the_new_active_keeps_last_switch_and_refreshes_nothing`,
  `a_user_tap_on_the_active_row_keeps_the_auto_switch_record`,
  `a_codex_switch_onto_the_active_codex_account_keeps_last_switch`.
- **Claude-side**: the identity anchor's EMAIL half (`account_email.json`)
  beside upstream's uuid anchor. Since UPS-21 the uuid side is upstream's
  `AnchorAction` model whole (a login install drops the anchor in-hold, a
  `Proven` uuid re-seeds after it, an off-disk capture proves nothing, and the
  `/profile` read repairs a wrong anchor); the fork only keeps the email in
  step: upstream's `seed_login_anchor` drops the email first (one fork line),
  the two in-hold uuid drops (`overwrite_captured_profile`, the snapshot sink)
  are `profile_cache::drop_account_anchor`, and
  upstream's `reconcile_identity_anchor_to_held` (its uuid writer, also reached
  from the macOS bare-item owner lookup with no `/profile` body) drops the
  email before a uuid moves (one fork line), and
  `reconcile_identity_anchor_held` refills it from the `/profile` answer
  whenever the anchor names that account with no email beside it. CAP-1's capture-time refresh from
  `~/.claude.json` is RETIRED (it trusted whatever login was live), and so is
  the snapshot's `account_email`/`live_login`. The config pane's fork
  "account" row gave way to upstream's own `email` row (`PlanInfo.email`);
  the overview's email column and status.json's `account_email` still read
  the fork file, a candidate for moving onto `PlanInfo.email`. The email
  column rides upstream's `OverviewWidths` layout since UPS-24: carved from
  real spare at the laid-out width, charged in the name widening, the chip
  shrink loop and `row_width`, and opened from slack in `filled` past
  `OVERVIEW_MAX_W` before the bars and gaps share it. Since UPS-27 the carve
  lives in upstream's `laid_out_columns` (`Columns::account`, `has_email`)
  and `charge_slot` charges it; the draw lays out through the fork's
  `OverviewWidths::new_with_email`, upstream's `new` stays test-only, and
  `render_overview_row_with` takes the email last. Also
  Claude-side: CAP-3, the browser login's refusal of an account a sibling
  profile already holds (`main.rs` browser snapshot; upstream's
  `capture_owner` covers `clauth capture` only); CAP-1/CAP-2 duplicate-login
  warnings in the daemon tick; RESCUE-1
  dead-live-login reclaim (`tick.rs` `reclaim_live_slot`, which since UPS-28
  enters upstream's unattended Keychain permit,
  `BareItemPlacement::enter(None).replacing_unread()`: upstream `9f2aa83f`
  makes a write over a bare item clauth could not read refuse unless a
  person answers, and gave the permit only to its own daemon writers; test
  `the_daemons_live_slot_reclaim_writes_over_an_unread_item`; RESCUE-2's
  `actions::switch_profile_discard_locked`
  is upstream's `switch_profile_discard_gated` closure with the gate run), CLA-SPLIT hardening on top of merged #53
  (genuinely-long-lived engagement gate, force-snapshot guard), auth-broken
  quarantine surfaces, the `--new` login guard (lost in the UPS-17 merge,
  restored in the UPS-19 audit; `--codex` / `--browser` are upstream's now),
  and the daemon follow that never captures a refresh-less live login over its
  owner's chain.
  **NOT the Keychain write ordering any more** — the fork's "Keychain FIRST,
  then mutate" relink was dropped in UPS-17 for upstream's
  `publish_credential_link` + `keychain_mirror_source(Leave|SignOut)` shape,
  which rebuilt that path around a rename-not-unlink publish and an explicit
  absent-source policy. Same failure the fork's ordering was written for, now
  upstream's to keep correct.
  **NOT browser OAuth login itself** — upstream has that (`src/oauth_login.rs`).
- ~~**CLA-FEED session-token feed**~~ — **GONE from the fork delta (UPS-17,
  2026-09-09).** Contributed as PR #59, MERGED upstream as `rolling-token`
  (upstream commit `7340d44`, seven review rounds), and adopted back wholesale
  by this sync: the fork's `session_feed` flag, `feed_session_token`,
  `arm_feed_from_disk`, `feed_install_gate`, `claude_feed_tick`,
  `MINT_HORIZON_MS` and the `clauth feed` verb are DELETED in favour of
  upstream's `rolling_token` / `stamp_rolling_token` / `arm_rolling_from_disk`
  / `rolling_install_gate` / `restamp_rolling_token` / `sidecar_kind_of` and
  the `clauth rolling-token` + `clauth static-token [--clear]` verbs. The one
  line the fork still owns is a serde ALIAS: `#[serde(alias = "session_feed")]`
  on `ProfileConfig::rolling_token`, so a profile this fork armed under the old
  key stays armed across the upgrade (upstream deliberately carries no alias —
  no released upstream ever wrote that key). A rewrite normalizes it to
  `rolling_token`. (The unmodelled-key carry that once wrote the alias beside
  its field and bricked the file, UPS-19, is gone: `config.toml` has been
  upstream's in-place writer since UPS-24 and the state files since UPS-25.)
  Upstream's in-place `config.toml` writer (toml_edit, UPS-24) special-cases
  only its own `kick_timer` alias, so the fork gives `session_feed` the same
  three arms in `profile.rs` (`modelled_scalar`, the `non_plain_edit` pair
  refusal, and `apply_config_edits` deleting the alias before it writes
  `rolling_token`): without them a disarm left the profile armed and an arm
  over `session_feed = false` bricked the file.
  Design rationale kept at `docs/cla-feed/DESIGN.md`, marked superseded.
- **EXP-2 codex 401 kick**: upstream's now (`kick_codex` + `KICK_BREAKER`);
  it only works while the codex usage leg runs, which is why the proxy
  stand-down had to go.
- ~~**Sessions/settings gating**~~ — **GONE from the fork delta (UPS-24).**
  The fork's `settings_sync::is_codex_profile_dir` keyed on the per-profile
  `harness = "codex"` line `migrate-codex` strips, so it caught nothing;
  upstream skips codex dirs by roster (`CodexState::load_with_position`).
- ~~**`keep_unset_models`**~~ — **GONE from the fork delta (UPS-27).** Merged
  upstream as PR #180 in the maintainer's design (`5522c6f1`, `f0c7a100` and
  follow-ups through `ac3aa2d1`): a switch removes or puts back a model key
  only while the live file holds the value clauth wrote, judged against the
  model entries of `~/.clauth/base-env.json`; a value clauth never wrote (a
  `/model` pick, a hand-set `CLAUDE_CODE_SUBAGENT_MODEL`) stays. The fork's
  flag, `keeps_unset_models` and its test are deleted. A live `profiles.toml`
  still holding `keep_unset_models = true` loads; the line is an unknown key
  that every in-place save keeps as written and nothing reads. The fork's one
  remaining `AppState` key, `codex_usage_poll`, rides upstream's in-place
  writer (UPS-25). Tests:
  `the_fork_state_keys_survive_an_in_place_save_and_write_once_when_set`,
  `the_fork_upgrade_keeps_the_operators_hand_set_models_across_switches`.
- **Smaller fork deltas** the earlier inventory did not list: the 0o600
  `~/.claude/settings.json` write (TECH-9 #16, `claude.rs`
  `land_live_settings`); the compiled-out self-updater (`update.rs`
  `FORK_BUILD`, read per thread in a test build so upstream's updater tests
  run). Since UPS-27 upstream's updater is an hourly loop in the daemon and
  every TUI (`82cba554`): the fork gate sits in `spawn` (so
  `spawn_for_daemon` starts nothing) and in `Updater::new`'s
  `can_self_install` (`should_self_replace`). Upstream's daemon also re-execs
  itself onto a binary replaced under it (`cf7cb210`); the fork's
  `ReexecWatch::observe` never reports due on a fork build, so a deploy's
  `rm` + `cp` is never probed or exec'd and launchd's restart stays the only
  one. Tests: `fork_build_*`, `a_fork_daemon_never_starts_the_hourly_update_loop`,
  `a_fork_build_never_reexecs_on_a_replaced_binary`. Also the `last_error` /
  `last_switch` records and `follow_state` persistence in the daemon, and
  `tokens.json` written through upstream's `atomic_write_600_fast` (the
  per-tick file upstream does not have).
- ~~**Durable atomic writes**~~ — **GONE from the fork delta (UPS-27).**
  Merged upstream as PR #187 (`9aa2ba60`, `25f9467c`, plus `ccfb45ac`,
  `da96b8a7`, `9c9cabc1`): `publish_temp` syncs the temp before the rename
  and the directory after it, `atomic_write_600_fast` skips both for the
  per-tick files. The fork's `sync_parent_dir` and writer bodies are deleted.
- ~~**The whole-id reset listing**~~ — **GONE from the fork delta (UPS-27).**
  Merged upstream as PR #188 (`f850d700`), identical to the fork's
  `e75f2faf`.
- ~~**`clauth use-reset`**~~ — **GONE from the fork delta (UPS-20).** Merged
  upstream as PR #92 and renamed there to `clauth limit-reset`; the fork took
  upstream's module whole. ccsbar's account menu runs `limit-reset`. Since
  UPS-26 (upstream `e14af42d`) a spend names its reset:
  `clauth limit-reset <name> <id> --yes`; `<name>` alone or `--list` prints
  the table, and `<name> --yes` with no id is a usage error (exit 2).
- ~~**The equal-mtime relink stamp and the rolling degrade**~~ — **GONE from
  the fork delta (UPS-26).** Upstream merged both in their reviewed forms:
  PR #175 as `3baaf8df` (every relink onto a different store is stamped, the
  fork's `40ebca4b` / `faad403f` checked equal mtimes only) and PR #176 as
  `6e4bb602` plus `e16b5f1a` (the fork's `88aaabe0`). The fork took
  `claude::keep_repoint_visible`, `runtime::stamp_store`, the
  `oauth.rs` degrade and the scheduler re-stamp arm as upstream has them.
- ~~**The unmodelled-key carry's alias guard**~~ — **GONE from the fork
  delta (UPS-23).** Merged upstream as PR #101 (2026-10-14, `2aa8ea2a`).
  Since UPS-25 the carry itself is gone upstream (`99ef4557`: the state files
  are edited in place), and with it the fork's doc line.

## Contributing back

Contribution branches are cut from `upstream/mommy`, never from fork `main`
(`feat/scoped-weekly-walk` = PR #55 is the template): port the feature onto
upstream's shape, let the fork adopt the upstream form back on the next sync.
The fork's standing upstream threads live in `.agent/PROGRESS.md`.

**Endgame status (UPS-17, 2026-09-09):** the maintainer closed the design
thread on 2026-09-02 — "#69 supersedes it and #51 will not be merged" — and
left PR #69 in CHANGES_REQUESTED with ten required items, roughly fourteen
minors, and a head that no longer merges or compiles against `mommy`. So the
fork keeps its own codex engine (path A) until #69's round 2 lands: the two
codex layers now coexist by design, this fork's on `Profile`/`AppState`, and
upstream's future one on `codex-profiles.toml`. When #69 merges, the "Codex
engine" bullet collapses and a one-off migration moves the codex names out of
`profiles.toml` (`profiles`, `active_codex_profile`, `codex_fallback_chain`,
per-profile `harness`) into upstream's roster — neither upstream's `AppState`
nor #69's `CodexState::load` migrates them, and upstream's serde drops unknown
keys on the next save.

**The original plan (UPS-7, 2026-07-25):** upstream owns the codex
design now — `docs/codex-plan.md` on `mommy` is the spec, and we implement it
as a six-part series on a branch cut from the **v0.14 tag** (branch cut from a
TAG, not `upstream/mommy` — the one deliberate exception to the rule above).
It is a state-layer rewrite, not a port: harness moves out of
`Profile`/`AppState` into a separate `codex-profiles.toml`, dirs gain a `-cx`
suffix, and the store-mode refusal becomes a forced
`-c cli_auth_credentials_store="file"`. When that series lands, the "Codex
engine" bullet above collapses to whatever the fork still adds on top —
budget for the inventory to shrink, not grow.

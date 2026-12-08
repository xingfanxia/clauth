//! The daemon's per-tick work, extracted from [`super::Daemon::run`]'s loop so it
//! is drivable in a test without the `sleep`/watchdog wrapper (TECH-5).
//!
//! [`Daemon::tick`](super::Daemon::tick) is one iteration of the run loop:
//! reload external config changes, execute any queued auto-switch / switch-off /
//! config edit, then rewrite `status.json`. The four drains and the token-list
//! rebuild live here; `write_status` and the loop scaffolding stay in `mod.rs`.
//! `tests/inline/daemon_mod.rs` pins each drain's current behavior against this
//! seam — this file changes NO runtime behavior versus the inlined loop body.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::actions::{GateNeeded, switch_off_locked, switch_profile_locked_gated};
use crate::fallback_config;
use crate::logline::logline;
use crate::profile::{ProfileName, load_config, reload_fingerprint};
use crate::usage::{
    Origin, PendingSwitchEntry, current_key_rejected_names, is_idle, now_ms,
    queued_switch_away_is_stale,
};

use super::{
    ConfigOp, LastError, LastSwitch, SwitchBackoff, active_diverged_unsaved, switch_backoff_ms,
};

/// Who the live `~/.claude/.credentials.json` login provably belongs to
/// (see `Daemon::follow_live_login`).
enum LiveOwner {
    Sibling(String),
    ActiveItself,
    Unknown(UnknownReason),
}

/// Why the live login couldn't be attributed — the reasons route to different
/// remedies, so collapsing them (the pre-RESCUE-1 behavior) turned a transient
/// probe outage into a permanent "resolve in the TUI" wedge.
enum UnknownReason {
    /// The probe PROVED an account that matches no stored anchor: a login
    /// someone made on purpose, alive and unowned — a human decision.
    ForeignAccount,
    /// The endpoint rejected the live access token (dead) — candidate for the
    /// dead-login rescue, pending the refresh leg's confirmation.
    AccessDead,
    /// Nothing proven either way: no access token, probe skipped (backoff), or
    /// a transport/throttle/shape failure. Retry later; never memoize.
    Unproven,
}

/// How long the follow/rescue network tier backs off after a round that proved
/// nothing (probe outage, throttle, transient refresh failure). Long enough to
/// ride out a throttling storm, short enough that a genuinely dead live login
/// is rescued within the half-hour instead of wedging for good.
const FOLLOW_PROBE_RETRY_MS: u64 = 30 * 60 * 1000;

/// The injected refresh-probe shape shared by `follow_live_login_with` and
/// `rescue_dead_live_login`: `oauth::refresh_result` in production, a closure
/// in tests.
type RefreshProbe<'a> =
    &'a dyn Fn(
        &str,
        Option<&str>,
    ) -> std::result::Result<crate::oauth::TokenResponse, crate::oauth::RefreshError>;

/// Map a switch [`Origin`] to the `status.json` `last_switch.trigger` string (TECH-8).
fn origin_trigger(origin: Origin) -> &'static str {
    match origin {
        Origin::User => "user",
        Origin::Scheduler => "scheduler",
    }
}

/// Profiles whose STORED access tokens are byte-identical, as
/// `(first-holder, duplicate)` pairs in profile order. No legitimate flow
/// produces this state — every pair means a capture wrote one profile's chain
/// over another's (see `Daemon::warn_duplicate_logins`).
pub(super) fn duplicate_login_pairs(config: &crate::profile::AppConfig) -> Vec<(String, String)> {
    let mut seen: Vec<(&str, &str)> = Vec::new(); // (access token, first holder)
    let mut pairs = Vec::new();
    for p in &config.profiles {
        let Some(tok) = p.access_token() else {
            continue;
        };
        if tok.is_empty() {
            continue;
        }
        match seen.iter().find(|(t, _)| *t == tok) {
            Some((_, first)) => pairs.push(((*first).to_string(), p.name.as_str().to_string())),
            None => seen.push((tok, p.name.as_str())),
        }
    }
    pairs
}

/// CAP-2: profiles whose identity ANCHORS (`account_id.json`) name the same
/// account, as `(first-holder, duplicate)` pairs in profile order. Catches
/// what the byte-identical check can't: two DIFFERENT token chains minted for
/// one account (the 2026-07-12 recurrence — a browser re-login into the wrong
/// account), which double-polls it exactly like a copied chain does. Anchors
/// only move through sanctioned captures and the usage fetcher's backfill, so
/// an equal pair is evidence, not coincidence.
/// Takes profile NAMES (not the config) so the caller can snapshot them under
/// the config lock and run the per-profile disk reads AFTER releasing it — a
/// stalled filesystem must never hold rank-Config against the fetcher threads.
pub(super) fn duplicate_account_pairs(names: &[String]) -> Vec<(String, String)> {
    let mut seen: Vec<(&str, &str)> = Vec::new(); // (account uuid, first holder)
    let mut pairs = Vec::new();
    let anchors: Vec<(&str, Option<String>)> = names
        .iter()
        .map(|name| {
            (
                name.as_str(),
                crate::profile_cache::load_profile_cache::<String>(
                    &crate::profile::ProfileName::from(name.as_str()),
                    crate::profile_cache::ACCOUNT_ID_CACHE_FILE,
                ),
            )
        })
        .collect();
    for (name, uuid) in &anchors {
        let Some(uuid) = uuid.as_deref().map(str::trim) else {
            continue;
        };
        // A whitespace-only anchor is shape drift, not an identity — two
        // blanks comparing equal must never pair (fetch_account_uuid contract).
        if uuid.is_empty() {
            continue;
        }
        match seen.iter().find(|(u, _)| *u == uuid) {
            Some((_, first)) => pairs.push(((*first).to_string(), (*name).to_string())),
            None => seen.push((uuid, name)),
        }
    }
    pairs
}

/// The account-anchor pairs worth their own logline: pairs already named by
/// the byte-identical token detector are dropped (a copied chain is also
/// anchor-identical once the backfill runs — one report per pair, under the
/// sharper token message). Both detectors emit `(first-holder, duplicate)` in
/// profile order, so equality is exact — no reordered-pair miss.
pub(super) fn account_only_pairs(
    token_pairs: &[(String, String)],
    account_pairs: Vec<(String, String)>,
) -> Vec<(String, String)> {
    account_pairs
        .into_iter()
        .filter(|p| !token_pairs.contains(p))
        .collect()
}

impl super::Daemon {
    /// One iteration of the run loop: reload external config, drain the queued
    /// auto-switch / switch-off / config edits, then rewrite `status.json`.
    /// Called each tick by [`super::Daemon::run`] (and directly by the inline
    /// tests). The initial `status.json` write and the watchdog heartbeat stay in
    /// `run`, so this method is exactly the observable per-tick work.
    pub(super) fn tick(&mut self) {
        // One shared window for the WHOLE tick: the two drains below take
        // state-lock acquisitions of their own (the switch drain's decision
        // read, any AUTH-1 refresh landing and its hold; the switch-off
        // drain's hold; on macOS a settle's carry into an owner's store), and
        // per-acquisition arming handed a tick draining a queued switch AND a
        // queued switch-off a fresh budget apiece — 40 s of stuck-keychain
        // shell-outs, or a full `STATE_LOCK_TIMEOUT` (25 s) flock wait per
        // acquisition, against the 30 s watchdog that aborts the daemon
        // mid-switch. The window bounds
        // both: this clamped scope caps each flock wait to what the window
        // leaves, and once the window or the watchdog deadline is spent the
        // next drain is SKIPPED rather than handed a wait — its queue is
        // untouched, so the next tick retries with a fresh window. Inner holds
        // spend what this leaves them and disarm nothing
        // (`lock::SharedSubprocessBudget`).
        let _tick_budget =
            crate::lock::SharedSubprocessBudget::arm_clamped(crate::lock::subprocess_budget());
        // The watchdog aborts once `now - heartbeat > WATCHDOG_DEADLINE`, and
        // `run` stamps the heartbeat TICK before this tick began (right after
        // the previous tick, then it sleeps TICK) — so a tick outliving
        // WATCHDOG_DEADLINE - TICK past its own start cannot land its
        // heartbeat in time. The gates below skip the next drain once the
        // window or this deadline is spent.
        let deadline = Instant::now() + super::WATCHDOG_DEADLINE.saturating_sub(super::TICK);
        // Safety net: a forget noted without an immediate drain still lands
        // before this tick's status write; the per-site drains keep this a
        // no-op.
        self.apply_forgets();
        // Each step is timed: a slow tick logs where it went, and the stall
        // reporter can name the step a tick is stuck in (`tick_timing`).
        use super::tick_timing::{Step, TickTimer};
        let mut timer = TickTimer::start();
        timer.enter(Step::Reload);
        self.reload_if_changed();
        timer.enter(Step::DeadLogins);
        // A dead-login record moves with no config change, cleared by the
        // process that fetches usage or removed by hand, so the reload seed
        // never sees it; the TUI runs the same pass.
        crate::usage::sync_dead_logins(
            &self.config,
            &self.third_party_broken,
            &mut self.dead_login_stats,
        );
        timer.enter(Step::FollowLiveLogin);
        self.follow_live_login();
        timer.enter(Step::DuplicateLogins);
        self.warn_duplicate_logins();
        timer.enter(Step::DayClaims);
        self.log_day_claim_notices();
        timer.enter(Step::BareItemScan);
        #[cfg(target_os = "macos")]
        {
            if self
                .bare_item_scan_ticks
                .is_multiple_of(super::BARE_ITEM_SCAN_EVERY_TICKS)
            {
                crate::claude::correct_bare_keychain_item_detached();
            }
            if self
                .bare_item_scan_ticks
                .is_multiple_of(super::STALE_COPY_SWEEP_EVERY_TICKS)
            {
                crate::runtime::sweep_stale_copied_bearers_detached();
            }
            self.bare_item_scan_ticks = self.bare_item_scan_ticks.wrapping_add(1);
        }
        timer.enter(Step::DrainSwitch);
        if !self.next_drain_skipped(deadline) {
            self.drain_pending_switch();
        }
        timer.enter(Step::DrainSwitchOff);
        if !self.next_drain_skipped(deadline) {
            self.drain_pending_switch_off();
        }
        timer.enter(Step::DrainConfigOps);
        self.drain_config_ops();
        timer.enter(Step::BackgroundHolds);
        self.reconcile_background_holds();
        // The status build's codex read also feeds the name notices, so a tick
        // reads `codex-profiles.toml` once and cannot judge a codex roster its
        // body did not describe.
        let codex = self.write_status_timed(Some(&mut timer));
        timer.enter(Step::NameNotices);
        self.log_name_notices(codex.as_ref());
        timer.enter(Step::PendingStrip);
        // Honour a strip the switch-time strip deferred (its sync lock was held)
        // with no live `clauth start` wrapper to reconcile it. Try-once: never
        // parks this tick behind a held sync lock, and no ranked lock is held
        // here, so entering the JsonSync rank is legal.
        crate::claude_json::try_honor_pending_strip();
        timer.enter(Step::PluginHeal);
        // Converge a broken plugin registration in the background. The gate is
        // agentgear's spawn-free pre-check (file reads, no `claude` spawn), and a
        // needed heal runs detached (throttled inside `heal_detached`), so this
        // never blocks the run loop.
        crate::plugin_host::heal_detached();
        timer.enter(Step::HerdrHeal);
        // Same shape for the herdr plugin: update a stale install in the
        // background, throttled inside its own `heal_detached`. Its saved
        // `[update]` toggle gates the network leg like the binary update,
        // read off the config this tick's reload just refreshed (a poisoned
        // config mutex falls back to the absent-table default: on).
        let auto_update = self
            .config
            .lock()
            .map(|c| c.state.update.auto_update)
            .unwrap_or(true);
        crate::herdr::heal_detached(auto_update);
        timer.enter(Step::McpSync);
        // Keep MCP server logins in step across every account's store.
        // Throttled and detached inside, so it never spends this tick's window;
        // its toggle off the config this tick's reload refreshed, a poisoned
        // config mutex reading on like the file's default.
        let sync_mcp = self
            .config
            .lock()
            .map(|c| c.state.sync_mcp_logins)
            .unwrap_or(true);
        crate::runtime::sync_mcp_logins_detached(sync_mcp);
        timer.enter(Step::HerdrDetect);
        // The `held question dot` watcher: on its cadence, rebuild clauth's
        // herdr override when herdr's cached remote manifest moved, or undo
        // what the toggle's off left. Off with nothing to undo, it reads only
        // clauth's own record; a due pass runs detached.
        #[cfg(not(windows))]
        {
            if self
                .herdr_detect_ticks
                .is_multiple_of(super::HERDR_DETECT_EVERY_TICKS)
            {
                // A poisoned config mutex falls back to the knob's default: off.
                let on = self
                    .config
                    .lock()
                    .is_ok_and(|c| c.state.herdr.held_question_dot);
                crate::herdr_detect::watch_detached(on);
            }
            self.herdr_detect_ticks = self.herdr_detect_ticks.wrapping_add(1);
        }
        if let Some(line) = timer.finish() {
            logline!("{line}");
        }
    }

    /// Hand this tick's background-tree work to the hold worker: adopt every
    /// configured account's fixed `runtime-bg` whose tree a Claude Code job
    /// names, and every handed-off `--with-fallback` per-launch tree a job
    /// names; release every hold no job names any more.
    ///
    /// This reads the job store, a config snapshot and, for the strip list,
    /// `profiles.toml` plus the `config.toml` of the account it names active
    /// (of every roster account when it names none), without the state flock,
    /// under the config mutex; then it returns. The blocking half — the
    /// rotation lock, the state flock, the tree build — runs on the worker. A
    /// tick that waited for it here would spend the run loop's watchdog budget
    /// on another process's lock.
    pub(super) fn reconcile_background_holds(&mut self) {
        let Ok(cfg) = self.config.lock() else {
            return;
        };
        let names: Vec<ProfileName> = cfg.profiles.iter().map(|p| p.name.clone()).collect();
        // A strip list that does not read off disk this tick strips the
        // snapshot's keys alone; the next tick reads it again.
        let stale_env_keys = match crate::actions::outgoing_env_keys_now(&cfg) {
            Ok(keys) => {
                self.strip_list_failure = None;
                keys
            }
            Err(e) => {
                let kind = e
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                    .map_or_else(|| "unparsed".to_string(), |io| format!("{:?}", io.kind()));
                if self.strip_list_failure.as_deref() != Some(kind.as_str()) {
                    logline!(
                        "clauth daemon: could not re-read the active account's env keys, \
                         background sessions use the loaded copy: {e:#}"
                    );
                    self.strip_list_failure = Some(kind);
                }
                crate::actions::outgoing_env_keys(&cfg)
            }
        };
        drop(cfg);
        self.background.reconcile(names, stale_env_keys);
    }

    /// CAP-1 tripwire: two profiles storing byte-identical access tokens means
    /// one was captured over with the other's chain — from that moment the
    /// pair double-polls ONE account (a rate-limit pin that looks like an API
    /// outage) while the clobbered profile's own account is orphaned. Nothing
    /// legitimate produces this state, so name it the moment it appears
    /// (memoized: once per distinct duplicate set, not per tick).
    fn warn_duplicate_logins(&mut self) {
        use std::hash::{Hash, Hasher};
        // Snapshot under the lock (in-memory only: tokens live in config, the
        // names are cheap clones); the per-profile anchor-file READS run after
        // release so slow disk never holds rank-Config against the fetchers.
        let (token_pairs, names) = {
            #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let cfg = self.config.lock().expect("config poisoned");
            let token_pairs = duplicate_login_pairs(&cfg);
            let names: Vec<String> = cfg
                .profiles
                .iter()
                .map(|p| p.name.as_str().to_string())
                .collect();
            (token_pairs, names)
        };
        let account_pairs = account_only_pairs(&token_pairs, duplicate_account_pairs(&names));
        let memo = if token_pairs.is_empty() && account_pairs.is_empty() {
            None
        } else {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (&token_pairs, &account_pairs).hash(&mut h);
            Some(h.finish())
        };
        if memo == self.dup_memo {
            return;
        }
        self.dup_memo = memo;
        for (first, second) in &token_pairs {
            logline!(
                "clauth daemon: profiles '{first}' and '{second}' hold the SAME login - \
                 one was captured over the other's account and they now double-poll it; \
                 re-run `clauth login` on the one that lost its own account"
            );
        }
        for (first, second) in &account_pairs {
            // Name the account when its email half is cached — "SAME ACCOUNT
            // (user@x)" turns the warning from a puzzle into an instruction.
            let email = crate::profile_cache::load_profile_cache::<String>(
                &crate::profile::ProfileName::from(first.as_str()),
                crate::profile_cache::ACCOUNT_EMAIL_CACHE_FILE,
            )
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
            logline!(
                "clauth daemon: profiles '{first}' and '{second}' are anchored to the \
                 SAME ACCOUNT{email} under different tokens - a re-login minted the \
                 wrong account and they now double-poll it; re-run `clauth login` on \
                 the one that lost its own account (with the browser logged into THAT \
                 account)"
            );
        }
    }

    /// Follow Claude Code to a sibling account (unattended sibling-divergence
    /// self-heal). When the ACTIVE profile's live link is Diverged and the
    /// live login PROVABLY belongs to a different stored profile, clauth's
    /// bookkeeping is simply behind reality — CC is already using that
    /// account (a `/login` into a known sibling, or a switch that
    /// half-landed). Capture the live pair into its own profile and make
    /// that profile active: no Keychain write, no live-file write, nothing
    /// logged out. This is what un-wedges the "deferring switch … unsaved
    /// credentials" loop without a human in the TUI.
    ///
    /// Proof of ownership, strongest first — the same bar as the adopt path,
    /// NOT the TUI's local `~/.claude.json` hint (unattended capture into a
    /// profile must never mis-attribute a login):
    ///   1. exact token equality with a sibling's stored pair (free, local);
    ///   2. the live token's account uuid fetched over the network matching
    ///      the sibling's cached identity anchor.
    ///
    /// A login matching the ACTIVE profile's own anchor is the adopt path's
    /// domain (same account, fresher pair) — left alone here. A login the
    /// endpoint CONFIRMS dead is the rescue's domain (RESCUE-1,
    /// [`Self::rescue_dead_live_login`]): a dead pair protects nothing, so
    /// parking it on a human wedges every switch behind a TUI nobody opens
    /// while the running `claude` stays signed out (observed 2026-07-14: a
    /// probe outage misclassified the active's own rotation as foreign, the
    /// live lineage died, and the daemon deferred switches for a day).
    /// Anything genuinely unprovable is left to the TUI, logged once per
    /// unique login; probe outages retry on a timer instead of memoizing the
    /// failure against the login.
    fn follow_live_login(&mut self) {
        let cfg = self.config.clone();
        // The gate's refresh claims its spend through this daemon's store and
        // stop flag, as every scheduler spend does; no fetch-tick lease ticket
        // (the follow is not a fetch tick's decision).
        let activity = self.activity.clone();
        let shutting_down = std::sync::Arc::clone(&self.shutting_down);
        let gate = move |name: &crate::profile::ProfileName| {
            crate::oauth::ensure_installable(
                &cfg,
                name,
                crate::oauth::refresh_result,
                Some((
                    &activity,
                    crate::usage::SpendGate::new(shutting_down.as_ref(), None),
                )),
            )
        };
        self.follow_live_login_with(
            &|tok| crate::usage::probe_account_identity(tok),
            &|rt, scopes| crate::oauth::refresh_result(rt, scopes),
            &gate,
        );
    }

    /// [`Self::follow_live_login_inner`] plus the RESCUE-2b durability wrap:
    /// any change to the memo/backoff pair is persisted so a daemon restart
    /// (launchd respawn, `pkill` deploy) can't void an armed anti-storm window
    /// or re-probe a memoized foreign login on every boot.
    pub(super) fn follow_live_login_with(
        &mut self,
        identity: &dyn Fn(&str) -> crate::usage::IdentityProbe,
        refresh: RefreshProbe,
        install_gate: &dyn Fn(&crate::profile::ProfileName) -> crate::oauth::AuthGate,
    ) {
        let before = (self.follow_memo, self.follow_retry_at);
        self.follow_live_login_inner(identity, refresh, install_gate);
        if (self.follow_memo, self.follow_retry_at) != before {
            super::save_follow_state(super::FollowState {
                memo: self.follow_memo,
                retry_at: self.follow_retry_at,
            });
        }
    }

    fn follow_live_login_inner(
        &mut self,
        identity: &dyn Fn(&str) -> crate::usage::IdentityProbe,
        refresh: RefreshProbe,
        install_gate: &dyn Fn(&crate::profile::ProfileName) -> crate::oauth::AuthGate,
    ) {
        use crate::claude::{LinkState, classify_credentials_link};

        let Some(active) = ({
            #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let cfg = self.config.lock().expect("config poisoned");
            cfg.state.active_profile.as_ref().cloned()
        }) else {
            self.follow_memo = None;
            return;
        };
        if !matches!(classify_credentials_link(&active), Ok(LinkState::Diverged)) {
            self.follow_memo = None;
            return;
        }
        // First login on a credential-less profile stays the TUI's
        // silent-adopt domain.
        if crate::claude::is_first_login(&active).unwrap_or(false) {
            return;
        }
        let fingerprint = crate::claude::live_creds_fingerprint();
        if fingerprint.is_none() {
            // No access token in the live file. Timer-gated as a class so a
            // Broken/Transient stored chain doesn't re-run the install gate
            // (or re-log) every tick.
            if crate::usage::now_ms() < self.follow_retry_at {
                return;
            }
            // Not a login at all: CC's logged-out SHELL (blanked tokens,
            // `expiresAt: 0` — written when its own refresh dies), or a file
            // with no OAuth block left. It still classifies Diverged, so
            // before RESCUE-1b it wedged every switch behind a TUI decision
            // about NOTHING (observed 2026-07-15). Nothing to probe, nothing
            // to preserve — reclaim on the spot, gated like every reclaim.
            let empty_shell = || {
                matches!(
                    crate::claude::read_claude_credentials(),
                    Ok(Some(live)) if crate::claude::live_login_is_empty(&live)
                )
            };
            if empty_shell() {
                self.reclaim_live_slot(
                    &active,
                    "is a logged-out shell (no tokens left)",
                    &empty_shell,
                    install_gate,
                );
                return;
            }
            // RESCUE-2b: blank access token but a refresh token PRESENT — a
            // torn write or an exotic client state. When that refresh token
            // byte-matches the active profile's own stored chain, the file is
            // a degraded copy of the SAME chain and relinking loses nothing:
            // reclaim. Anything else is left alone — but visibly, on the
            // timer, instead of the silent per-tick no-op this state used to
            // be (it never reached the tier-1 equality check below).
            let live_refresh = crate::claude::read_claude_credentials()
                .ok()
                .flatten()
                .and_then(|c| c.refresh_token().map(str::to_string))
                .filter(|t| !t.is_empty());
            let stored_refresh = {
                #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
                let cfg = self.config.lock().expect("config poisoned");
                cfg.find(&active)
                    .and_then(|p| p.refresh_token().map(str::to_string))
                    .filter(|t| !t.is_empty())
            };
            match (live_refresh, stored_refresh) {
                (Some(live_rt), Some(stored_rt)) if live_rt == stored_rt => {
                    let still_degraded = move || {
                        matches!(
                            crate::claude::read_claude_credentials(),
                            Ok(Some(l)) if l.access_token().filter(|t| !t.is_empty()).is_none()
                                && l.refresh_token() == Some(live_rt.as_str())
                        )
                    };
                    self.reclaim_live_slot(
                        &active,
                        "lost its access token but still holds the active profile's own \
                         refresh chain",
                        &still_degraded,
                        install_gate,
                    );
                }
                _ => {
                    self.follow_retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
                    logline!(
                        "clauth daemon: live login for '{active}' has no access token but an \
                         unrecognized refresh token - leaving it alone; retrying"
                    );
                }
            }
            return;
        }
        if fingerprint == self.follow_memo {
            return; // same login we already examined — nothing new to prove
        }

        let Ok(Some(live)) = crate::claude::read_claude_credentials() else {
            self.follow_memo = fingerprint;
            return;
        };
        // The network tier retries on a timer, not per tick: a probe that
        // proved nothing (outage, throttle) or a rescue that couldn't finish
        // must be re-attempted — memoizing the failure against the login was
        // how one bad probe wedged the daemon for good — but not at 1 Hz.
        // Token equality (tier 1) stays per-tick: it is free and local.
        let network_ok = crate::usage::now_ms() >= self.follow_retry_at;
        let owner = self.identify_live_owner(&active, &live, network_ok.then_some(identity));
        let owner = match owner {
            LiveOwner::Sibling(name) => name,
            LiveOwner::ActiveItself => {
                // Same account, fresher pair — `try_adopt_live_rotation`
                // heals this on the rotation leg. Quietly stand down.
                self.follow_memo = fingerprint;
                return;
            }
            LiveOwner::Unknown(reason) => {
                match reason {
                    UnknownReason::ForeignAccount => {
                        // A PROVEN account clauth doesn't hold: a live login
                        // someone made on purpose. Overwriting it would destroy
                        // their only copy — a human decision, memoized so it
                        // logs once per unique login.
                        self.follow_memo = fingerprint;
                        logline!(
                            "clauth daemon: live login for '{active}' matches no stored \
                             account - resolve in the TUI"
                        );
                    }
                    UnknownReason::AccessDead if network_ok => {
                        self.rescue_dead_live_login(
                            &active,
                            &live,
                            fingerprint,
                            refresh,
                            install_gate,
                        );
                    }
                    UnknownReason::AccessDead | UnknownReason::Unproven => {
                        if network_ok {
                            // Proved nothing this round — try again on the timer.
                            self.follow_retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
                        }
                    }
                }
                return;
            }
        };

        // RESCUE-2b: the adoption below mutates profile storage. Its failures
        // spend nothing, so they retry on the shared timer — memoizing them
        // (the pre-RESCUE-2 behavior) wedged a legitimately owned login behind
        // one transient local error for good. The attempt itself is timer-gated
        // so a sticky failure can't re-log at tick rate. Accepted trade: an
        // UNRELATED armed window (probe outage) also delays a tier-1 adoption
        // by up to 30 min — benign, CC already runs fine on the sibling's own
        // login; only clauth's active-pointer bookkeeping lags.
        if !network_ok {
            return;
        }
        // Capture only a FULL login. A refresh-less live login is a bearer the
        // owner projected (a rolling-token or static sidecar, or a half-landed
        // switch left pointing at one): tier 1 matches it on the access token,
        // and writing it over the owner's store destroyed that account's
        // refresh chain, unattended (UPS-19 audit, reproduced). The store
        // already holds the real chain, so following means moving the active
        // pointer and nothing else.
        let live_is_full_login = live.refresh_token().is_some_and(|t| !t.is_empty());
        let snapshot = if live_is_full_login {
            match crate::actions::capture_snapshot() {
                Ok(s) => Some(s),
                Err(e) => {
                    self.follow_retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
                    logline!("clauth daemon: could not capture the live login: {e:#}; retrying");
                    return;
                }
            }
        } else {
            None
        };
        let result = {
            #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let mut cfg = self.config.lock().expect("config poisoned");
            // Re-check under the lock: an interleaved switch changes the story.
            if cfg.state.active_profile.as_ref() != Some(&active) {
                return;
            }
            let owner = crate::profile::ProfileName::from(owner.as_str());
            let captured = match snapshot {
                Some(snapshot) => crate::profile::claim_profile_id(&owner).and_then(|account| {
                    crate::actions::overwrite_captured_profile(&mut cfg, &owner, &account, snapshot)
                }),
                None => Ok(()),
            };
            captured.and_then(|()| {
                // Narrow delta (TECH-7): this writer owns only
                // `active_profile`; a concurrent login/chain edit keeps
                // its own fields.
                cfg.state = crate::profile::update_app_state(|s, held| {
                    s.set_active(Some(owner.clone()), held);
                })?;
                Ok(())
            })
        };
        match result {
            Ok(()) => {
                // The write is left unadopted, as upstream's drains leave
                // theirs: the next tick's reload re-reads disk.
                self.rebuild_tokens();
                self.follow_memo = None;
                self.follow_retry_at = 0;
                logline!(
                    "clauth daemon: following claude code to '{owner}' - the live login is \
                     its account (was '{active}')"
                );
            }
            Err(e) => {
                self.follow_retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
                logline!(
                    "clauth daemon: failed to follow the live login to '{owner}': {e:#}; retrying"
                );
            }
        }
    }

    /// Ownership verdict for the live login, per the two proof tiers above.
    /// `identity` is `None` when the network tier is inside its retry backoff
    /// — tier 1 (token equality) still runs, and a miss reads as
    /// [`UnknownReason::Unproven`] rather than a fresh probe verdict.
    fn identify_live_owner(
        &self,
        active: &str,
        live: &crate::profile::ClaudeCredentials,
        identity: Option<&dyn Fn(&str) -> crate::usage::IdentityProbe>,
    ) -> LiveOwner {
        let live_access = live.access_token().filter(|t| !t.is_empty());
        let live_refresh = live.refresh_token().filter(|t| !t.is_empty());
        {
            #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let cfg = self.config.lock().expect("config poisoned");
            if let Some(p) = cfg.profiles.iter().find(|p| {
                (live_refresh.is_some() && p.refresh_token() == live_refresh)
                    || (live_access.is_some() && p.access_token() == live_access)
            }) {
                return if p.name.as_str() == active {
                    LiveOwner::ActiveItself
                } else {
                    LiveOwner::Sibling(p.name.as_str().to_string())
                };
            }
        }
        // Network tier — no config lock held across HTTP.
        let (Some(token), Some(identity)) = (live_access, identity) else {
            return LiveOwner::Unknown(UnknownReason::Unproven);
        };
        let uuid = match identity(token) {
            crate::usage::IdentityProbe::Proven(id) => id.uuid,
            crate::usage::IdentityProbe::Rejected => {
                return LiveOwner::Unknown(UnknownReason::AccessDead);
            }
            crate::usage::IdentityProbe::Indeterminate => {
                return LiveOwner::Unknown(UnknownReason::Unproven);
            }
        };
        if uuid.trim().is_empty() {
            return LiveOwner::Unknown(UnknownReason::Unproven);
        }
        #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
        let cfg = self.config.lock().expect("config poisoned");
        let mut anchors_complete = true;
        for p in &cfg.profiles {
            let anchor = crate::profile_cache::load_profile_cache::<String>(
                &p.name,
                crate::profile_cache::ACCOUNT_ID_CACHE_FILE,
            )
            .filter(|anchor| !anchor.trim().is_empty());
            match anchor {
                Some(anchor) if anchor == uuid.as_str() => {
                    return if p.name == active {
                        LiveOwner::ActiveItself
                    } else {
                        LiveOwner::Sibling(p.name.as_str().to_string())
                    };
                }
                Some(_) => {}
                None => {
                    // Only a profile that HOLDS a login can be the live
                    // login's owner; credential-less (API-key / not-yet-
                    // logged-in) profiles don't weaken the verdict.
                    let has_login = p.access_token().is_some_and(|t| !t.is_empty())
                        || p.refresh_token().is_some_and(|t| !t.is_empty());
                    if has_login {
                        anchors_complete = false;
                    }
                }
            }
        }
        if anchors_complete {
            LiveOwner::Unknown(UnknownReason::ForeignAccount)
        } else {
            // RESCUE-2b: a proven uuid that matches no ANCHORED profile proves
            // foreignness only when every stored login is anchored. Anchors are
            // legitimately absent in real flows (dropped on an unproven
            // re-login, backfilled by the next /profile poll), so with coverage
            // incomplete the live login could still be an owned account —
            // memoizing ForeignAccount here would wedge it behind the TUI for
            // good. Unproven retries on the timer instead. This branch only
            // runs on a completed network probe, so the log is once per
            // 30-min window, not per tick.
            logline!(
                "clauth daemon: live login for '{active}' matches no anchored account, but \
                 some stored logins have no identity anchor yet - cannot prove it foreign; \
                 retrying once anchors backfill"
            );
            LiveOwner::Unknown(UnknownReason::Unproven)
        }
    }

    /// RESCUE-1: reclaim the live slot from an endpoint-confirmed-DEAD foreign
    /// login. The divergence guard exists to protect a login the operator may
    /// hold nowhere else — but a dead pair protects nothing, and "protecting"
    /// it wedges every switch behind the TUI while the running `claude` stays
    /// signed out ("Login expired") for good.
    ///
    /// The access token was already `Rejected` by the identity endpoint; that
    /// alone is not proof (access tokens die of old age every 8h). The refresh
    /// leg settles it, with each outcome handled loss-free:
    ///   * **endpoint-confirmed dead** (`RefreshError::Invalid`) — nothing to
    ///     preserve; re-link the active profile's stored chain over the corpse
    ///     (AUTH-1-gated: only an installable stored login may take the slot,
    ///     and only while the corpse is still the login we probed).
    ///   * **refresh SUCCEEDED** — the pair was alive after all, and the probe
    ///     just consumed its single-use refresh token, so the fresh pair must
    ///     land straight back in the live file (`write_live_oauth_pair`). The
    ///     login survives; the next round re-identifies it with the fresh
    ///     access token and takes the follow/adopt path.
    ///   * **transient** — proves nothing; retry on the timer.
    fn rescue_dead_live_login(
        &mut self,
        active: &str,
        live: &crate::profile::ClaudeCredentials,
        fingerprint: Option<u64>,
        refresh: RefreshProbe,
        install_gate: &dyn Fn(&crate::profile::ProfileName) -> crate::oauth::AuthGate,
    ) {
        let retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
        let scopes = live.scopes_joined();
        match live.refresh_token().filter(|t| !t.is_empty()) {
            None => {
                // Access token rejected and no refresh token to chase: the
                // login is unusable by anyone. Fall through to the reclaim.
            }
            Some(rt) => match refresh(rt, scopes.as_deref()) {
                Err(crate::oauth::RefreshError::Invalid { .. }) => {
                    // Confirmed dead — fall through to the reclaim.
                }
                Ok(tokens) => {
                    // Concurrent-write guard: the fingerprint is re-verified
                    // INSIDE `write_live_oauth_pair`'s state flock (RESCUE-2c)
                    // — a fingerprint moved during the refresh roundtrip means
                    // a fresh CC login landed in the file, and our rotated
                    // pair continues the CORPSE's lineage that login just
                    // superseded; discarding it loses nothing.
                    match crate::claude::write_live_oauth_pair(&tokens, fingerprint) {
                        Ok(crate::claude::LiveWriteBack::Written) => {
                            // The login is healthy again — running sessions are
                            // unblocked NOW. The remaining follow/adopt
                            // bookkeeping re-probes on the ordinary timer: an
                            // instant retry would let a pathologically
                            // still-401ing (yet refreshable) token drive a
                            // per-tick rotation storm, spending a single-use
                            // refresh token every second.
                            self.follow_retry_at = retry_at;
                            logline!(
                                "clauth daemon: live login for '{active}' was alive after \
                                 all - rotated it in place; re-identifying on the next \
                                 probe window"
                            );
                        }
                        Ok(crate::claude::LiveWriteBack::Superseded) => {
                            // Benign: a fresh login (or a profile's own store)
                            // took the slot mid-rescue. Nothing lost — the next
                            // tick examines the fresh state from scratch.
                            // Deliberately no retry-timer arm: the common case
                            // is a REAL fresh login that must be probed/adopted
                            // promptly, and throttling it to protect against a
                            // hypothetical external writer planting a new dead
                            // login every tick would trade a real UX cost for
                            // a storm only CC itself could produce.
                        }
                        Err(e) => {
                            // The rotated pair could not be persisted — the
                            // live chain is now broken through our own probe.
                            // Loud, and terminal for this login: a re-login is
                            // the only recovery, exactly like a CC-side
                            // refresh crash at the same instant.
                            self.follow_memo = fingerprint;
                            logline!(
                                "clauth daemon: rescued live login for '{active}' but could \
                                 not write it back ({e:#}) - its chain is lost; run \
                                 `clauth login` or /login to recover"
                            );
                        }
                    }
                    return;
                }
                Err(crate::oauth::RefreshError::Transient(e)) => {
                    self.follow_retry_at = retry_at;
                    logline!(
                        "clauth daemon: live login for '{active}' looks dead but the \
                         endpoint would not confirm it ({}); retrying",
                        e.log_detail()
                    );
                    return;
                }
            },
        }
        self.reclaim_live_slot(
            &crate::profile::ProfileName::from(active),
            "is dead (endpoint-confirmed, matches no stored account)",
            // Overwrite exactly the corpse we probed: a fingerprint moved by
            // a concurrent CC write means fresh credentials landed there —
            // leave them and start over next tick.
            &|| crate::claude::live_creds_fingerprint() == fingerprint,
            install_gate,
        );
    }

    /// The guarded reclaim shared by the dead-login rescue and the logged-out
    /// shell path: the active profile's stored chain takes the live slot back.
    /// `cause` names why the live login forfeited protection (log wording);
    /// `still_unchanged` re-verifies — as late as possible, after the gate's
    /// potential HTTP refresh — that the live file still holds exactly what
    /// the caller judged, so a concurrently landed CC login is never
    /// overwritten.
    pub(super) fn reclaim_live_slot(
        &mut self,
        active: &crate::profile::ProfileName,
        cause: &str,
        still_unchanged: &dyn Fn() -> bool,
        install_gate: &dyn Fn(&crate::profile::ProfileName) -> crate::oauth::AuthGate,
    ) {
        // The loop's own thread, as in `drain_pending_switch` (upstream
        // `9f2aa83f`): nobody can answer whether to replace a macOS Keychain
        // item clauth could not read, so the reclaim keeps the daemon's rule
        // and writes over it, as it did before that commit. Without the
        // permit the item sink refuses and the dead live login stays in
        // front of every session.
        let _permit = crate::claude::BareItemPlacement::enter(None).replacing_unread();
        let retry_at = crate::usage::now_ms() + FOLLOW_PROBE_RETRY_MS;
        // AUTH-1: never install a dead token — the stored chain must itself
        // be installable before it may take the live slot back.
        match install_gate(active) {
            crate::oauth::AuthGate::Ready | crate::oauth::AuthGate::Refreshed => {}
            // The daemon is stopping: the gate refused the spend, so nothing
            // moved; the next run retries.
            crate::oauth::AuthGate::Stopping => return,
            crate::oauth::AuthGate::Broken => {
                self.follow_retry_at = retry_at;
                logline!(
                    "clauth daemon: live login for '{active}' {cause} but its stored login \
                     is dead too - run: clauth login {active}"
                );
                return;
            }
            crate::oauth::AuthGate::Transient(e) => {
                self.follow_retry_at = retry_at;
                logline!(
                    "clauth daemon: live login for '{active}' {cause} but its stored login \
                     could not be refreshed ({}); retrying",
                    e.text_with_status()
                );
                return;
            }
        }
        // RESCUE-2c: `still_unchanged` is evaluated INSIDE the state flock,
        // immediately before the relink — a concurrently landed CC login can
        // no longer slip into the check→mutate window and be destroyed.
        match crate::claude::force_link_profile_credentials_if(active, still_unchanged) {
            Ok(true) => {
                self.follow_memo = None;
                self.follow_retry_at = 0;
                logline!(
                    "clauth daemon: live login for '{active}' {cause} - reclaimed the live \
                     slot with '{active}'s stored login; running sessions are signed back in"
                );
            }
            Ok(false) => {
                // Superseded mid-reclaim — a fresh login landed. Start over
                // next tick; nothing was touched.
            }
            Err(e) => {
                self.follow_retry_at = retry_at;
                logline!("clauth daemon: failed to reclaim the live slot for '{active}': {e:#}");
            }
        }
    }

    /// Log once, per day and per config change, what today's day lists are
    /// doing that the operator did not write them to do. The headless half of
    /// the TUI's toast (`tui::app::warn_day_claim_notices`); nothing is broken
    /// by either state, but a run with no operator watching still has to leave
    /// the record of which lists were in play.
    ///
    /// Placed after `reload_if_changed` so an edit made this tick is what gets
    /// reported, and gated on the messages so the per-tick re-derivation does
    /// not repaint the same line until midnight.
    pub(super) fn log_day_claim_notices(&mut self) {
        // Clone the live broken map first (rank 295 below config 400), then
        // intersect with the SAME config snapshot the notices scan reads, so a
        // repair landing since the last tick drops the name at once.
        let broken_snapshot: HashMap<String, u64> = self
            .third_party_broken
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        #[allow(
            clippy::expect_used,
            reason = "config mutex poisoning is unrecoverable"
        )]
        let notices = {
            let cfg = self.config.lock().expect("config mutex poisoned");
            let key_rejected: HashSet<ProfileName> =
                current_key_rejected_names(&broken_snapshot, &cfg.profiles)
                    .into_iter()
                    .collect();
            cfg.day_claim_notices_today(&key_rejected)
        };
        if notices == self.day_claim_notices {
            return;
        }
        for msg in notices
            .iter()
            .filter(|m| !self.day_claim_notices.contains(m))
        {
            logline!("clauth: {msg}");
        }
        self.day_claim_notices = notices;
    }

    /// Log once per change which stored accounts the printed commands cannot
    /// address: the headless half of `tui::app::warn_name_notices`, gated the
    /// way [`Self::log_day_claim_notices`] is. `codex` is the tick's own roster
    /// read — the one `write_status` built `status.json` from — never a fresh
    /// load: two reads in one tick can disagree. A FAILED read judges the codex
    /// half against the last successful one, so the read's recovery re-raises
    /// nothing.
    pub(super) fn log_name_notices(&mut self, codex: Option<&crate::codex_profiles::CodexState>) {
        if let Some(codex) = codex {
            self.last_codex_roster.clear();
            self.last_codex_roster.extend_from_slice(codex.profiles());
        }
        #[allow(
            clippy::expect_used,
            reason = "config mutex poisoning is unrecoverable"
        )]
        let notices = self
            .config
            .lock()
            .expect("config mutex poisoned")
            .name_notices(self.last_codex_roster.iter());
        if notices == self.name_notices {
            return;
        }
        for notice in notices.iter().filter(|n| !self.name_notices.contains(n)) {
            logline!("{}", notice.cli_line());
        }
        self.name_notices = notices;
    }

    /// Whether the next drain must be skipped rather than handed a wait: the
    /// tick's shared window (keychain shell-outs AND flock waits) is spent, or
    /// the watchdog deadline is past. A skipped drain leaves its queue
    /// untouched — the first drain's re-queued switch and the pending
    /// switch-off retry on the next tick with a fresh window — and logs once
    /// so the skip is visible on the event line.
    fn next_drain_skipped(&self, deadline: Instant) -> bool {
        if !super::drains_exhausted(
            crate::lock::armed_budget_remaining(),
            Instant::now(),
            deadline,
        ) {
            return false;
        }
        let switch_pending = self.pending_switch.lock().is_ok_and(|g| !g.is_empty());
        let off_pending = self.pending_switch_off.lock().is_ok_and(|g| *g);
        if switch_pending || off_pending {
            logline!("clauth daemon: skipping queued switch work: tick budget or deadline spent");
        }
        true
    }

    /// Rebuild the scheduler's token snapshots from the current config (after a
    /// switch or a reload). Drops the `config` guard before taking the token
    /// lists — `TOKENS` is outer of `CONFIG`, so folding them inverts lock order.
    fn rebuild_tokens(&self) {
        // Snapshot under the config guard, then read each profile's anchor +
        // stored token off disk AFTER it drops — the anchor read must not widen
        // the config-lock hold.
        let (seeds, third_party) = {
            #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let cfg = self.config.lock().expect("config poisoned");
            (
                crate::usage::collect_token_seeds(&cfg),
                crate::usage::collect_third_party_entries(&cfg.profiles),
            )
        };
        let tokens = crate::usage::build_token_entries(seeds);
        #[allow(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
        {
            *self.usage_tokens.lock().expect("usage_tokens poisoned") = tokens;
            *self
                .third_party_tokens
                .lock()
                .expect("third_party_tokens poisoned") = third_party;
        }
    }

    /// Reload `profiles.toml` when it changed on disk (external `clauth login`,
    /// TUI edit). Replaces the shared config and rebuilds token lists so the
    /// scheduler picks up added/removed profiles.
    pub(super) fn reload_if_changed(&mut self) {
        let current = reload_fingerprint();
        if current == self.last_reload_fp {
            return;
        }
        match load_config() {
            Ok(new_config) => {
                self.refresh_interval
                    .store(new_config.state.refresh_interval_ms, Ordering::Relaxed);
                let profile_names: Vec<ProfileName> =
                    new_config.profiles.iter().map(|p| p.name.clone()).collect();
                let mut probes_off = Vec::new();
                if let Ok(mut c) = self.config.lock() {
                    probes_off = crate::usage::probes_switched_off(&c, &new_config);
                    *c = new_config;
                }
                // The reload re-read disk, so it adopts the fingerprint it just
                // re-read. The token list is rebuilt BEFORE the compare's
                // forget (the epoch bump): a partition landing between the two
                // must clone the REBUILT entry, never the old entry under a
                // post-bump epoch — that pairing stamps cadence for the old
                // credential and delays the new login's first fetch. The
                // reverse window, a partition between the rebuild and the
                // compare while the snapshot half still holds the old identity,
                // drops the rebuilt entry as stale for one tick; it self-heals
                // on the next compare, never a wrong reading.
                self.rebuild_tokens();
                crate::usage::reload_and_forget(&self.memory_stores(), &profile_names);
                self.dead_login_stats.clear();
                // A probe switched off elsewhere leaves the account as a
                // restart shows it. After the compare, since its forget
                // re-seeds the reading from disk.
                for name in &probes_off {
                    crate::usage::forget_probe_reading(&self.memory_stores(), name);
                }
                self.last_reload_fp = current;
                self.last_reload_error = None;
                logline!("clauth daemon: reloaded config");
            }
            Err(e) => {
                // The load failed, so the token list cannot rebuild. Still run
                // the compare against the still-current config: it applies this
                // process's pending forgets. An anchored copy-back leaves its
                // stale entry (the identity compare reads clean because the
                // anchor did not move), so that entry keeps fetching with its
                // old token until a reload succeeds.
                let profile_names: Vec<ProfileName> = self
                    .config
                    .lock()
                    .map(|c| c.profiles.iter().map(|p| p.name.clone()).collect())
                    .unwrap_or_default();
                crate::usage::reload_and_forget(&self.memory_stores(), &profile_names);
                // Keep the last-good fingerprint, so every tick retries the
                // load until one succeeds, a repair that keeps the broken
                // write's mtime included. The failure logs once per distinct
                // text; re-reading the same broken write every tick must not
                // re-log.
                let text = e.to_string();
                if self.last_reload_error.as_deref() != Some(text.as_str()) {
                    logline!("clauth daemon: config reload failed: {e}");
                    self.last_reload_error = Some(text);
                }
            }
        }
        // Either arm, after its forget: a verdict another process recorded
        // since the last seed reaches the walks, against the config in force.
        crate::usage::seed_dead_logins(&self.config, &self.third_party_broken);
    }

    /// Execute the queued switch. Drains the whole queue atomically, picks the
    /// winner per harness (User outranks Scheduler, last-writer-wins —
    /// [`crate::usage::select_switch_winner`]), and attempts it. A winner that
    /// can't land THIS tick — an unreadable store, the target still
    /// mid-fetch/rotation, an outgoing active with unsaved diverged credentials
    /// (the daemon can't prompt), or a transient refresh failure — is RE-QUEUED
    /// until it lands or its retry window closes, rather than dropped after one
    /// attempt (TECH-6: a user tap during a fetch window used to evaporate after
    /// the `{ok:true}` ack). Every skip/failure records a [`LastError`] so the
    /// deferral is observable in `status.json`; a stop signal parking the
    /// AUTH-1 gate, and an ungated hold answering [`GateNeeded`], re-queue with
    /// no line.
    ///
    /// A switch that moves nothing (the target already active) logs nothing
    /// and leaves `last_switch` alone, so ccsbar, which notifies off that
    /// record, never reports a switch that did not happen. A target already
    /// active whose live slot serves no login another account stores also
    /// skips the bare-item settle and the AUTH-1 gate, as every other switch
    /// entry point does (upstream `568e6f69`): the switch installs nothing,
    /// and the gate would refresh a stored token Claude Code may already have
    /// spent through the live slot, quarantining a healthy login.
    pub(super) fn drain_pending_switch(&mut self) {
        // The generation this drain started under: a scheduler entry's gate
        // ticket is built from it, so a release landing anywhere after the
        // guard spends the ticket.
        let generation = self.fetch_lease.generation();
        let entries: VecDeque<PendingSwitchEntry> = self
            .pending_switch
            .lock()
            .map_or_default(|mut g| std::mem::take(&mut *g));
        if entries.is_empty() {
            return;
        }
        // One winner PER HARNESS per round (CDX-4 §0.15): the two active
        // slots are independent, so a deferred claude switch must never hold
        // a codex rotation hostage (or vice versa).
        for harness in [
            crate::profile::Harness::Claude,
            crate::profile::Harness::Codex,
        ] {
            if let Some(winner) = crate::usage::select_switch_winner_for(&entries, harness) {
                self.attempt_switch_winner(winner, generation);
            }
        }
    }

    /// Whether `winner` may still execute in this process. A SCHEDULER entry
    /// queued under a fetch lease this instance no longer holds must not — the
    /// holder that took over decides (upstream's lease guard); the harness's
    /// backoff clears with the skip, whatever its target, so the next holder's
    /// scan re-derives the walk. A USER entry (a socket tap) is the operator's own decision and runs
    /// whoever fetches usage: the fork's socket is the only path ccsbar has.
    fn entry_runs_here(&mut self, winner: &PendingSwitchEntry) -> bool {
        if winner.origin == Origin::User || self.fetch_lease.fetches_here() {
            return true;
        }
        self.switch_backoff.remove(&winner.harness);
        false
    }

    /// Attempt one drained winner (see [`Self::drain_pending_switch`]).
    fn attempt_switch_winner(&mut self, winner: PendingSwitchEntry, generation: u64) {
        let now = now_ms();
        if !self.entry_runs_here(&winner) {
            return;
        }
        // A vanished target (deleted out-of-process after the enqueue — the
        // queue holds a raw name this process alone owns) is DROPPED, not
        // retried: no re-login can resurrect a profile that no longer exists,
        // and attempting it would run `switch_profile`'s side effects against
        // a ghost. Read off DISK, not the in-memory config: the reload that
        // would have seen the delete runs only at the top of this tick, so a
        // delete landing after it leaves the in-memory list stale here. The
        // logline keeps the drop observable.
        //
        // Which roster to ask is the winner's own harness: `is_configured`
        // reads `profiles.toml` alone, so asking it about a codex target
        // dropped EVERY codex switch as "deleted" before the codex path a few
        // lines below could take it — the socket's ok, then silence.
        let target_exists = match winner.harness {
            crate::harness::Harness::Claude => crate::profile::is_configured(
                &crate::profile::ProfileName::from(winner.target.as_str()),
            )
            .unwrap_or(false),
            crate::harness::Harness::Codex => crate::codex_profiles::CodexState::load()
                .is_ok_and(|s| s.holds(winner.target.as_str())),
        };
        if !target_exists {
            logline!(
                "clauth daemon: dropping queued switch to '{}': profile no longer exists (deleted?)",
                winner.target
            );
            self.set_last_error(
                now,
                format!(
                    "dropped switch to '{}': profile no longer exists (deleted?)",
                    winner.target
                ),
            );
            if self
                .switch_backoff
                .get(&winner.harness)
                .is_some_and(|b| b.target == winner.target)
            {
                self.switch_backoff.remove(&winner.harness);
            }
            return;
        }

        // The drain re-reads a claude target's login ON DISK, lock-free — the
        // in-memory `Profile` is stale until the next reload, and a login
        // deleted out-of-process after the enqueue must still stop the link.
        // Only the PROVEN-none outcome drops (linking it would install an empty
        // login into the global slot); an unreadable store defers through the
        // backoff below, and the give-up marks the member skipped until its
        // store reads again, never linking on a guess. Codex targets have no
        // claude store to read.
        let target = winner.target.clone();
        let unreadable = winner.harness == crate::harness::Harness::Claude
            && match crate::profile::stored_login(&target) {
                crate::profile::StoredLogin::HoldsNone => {
                    let line =
                        format!("dropping queued switch to '{target}': it has no login or api key");
                    logline!("clauth daemon: {line}");
                    self.set_last_error(now, line);
                    if self
                        .switch_backoff
                        .get(&winner.harness)
                        .is_some_and(|b| b.target == target)
                    {
                        self.switch_backoff.remove(&winner.harness);
                    }
                    return;
                }
                crate::profile::StoredLogin::HoldsLogin => false,
                crate::profile::StoredLogin::Unknown => true,
            };

        // Backoff gate (TECH-8): if this target is inside its backoff window from a
        // prior failure, re-queue without attempting or logging — this is what turns
        // a stuck switch's 1/tick retry+log storm into a spaced, deduped one. The
        // entry's TTL is checked here too: near the retry window's edge a capped
        // backoff step can reach past it, and gating on `not_before` alone would
        // keep requeueing an entry whose window has already closed. Keyed by
        // harness so a stuck claude target never gates a codex rotation.
        if let Some(b) = self.switch_backoff.get(&winner.harness)
            && b.target == winner.target
        {
            if now >= winner.retry_until {
                let line = if unreadable {
                    // The give-up line is the only trace of why the member
                    // leaves the walk, so it names the unreadable store whatever
                    // the last deferral was.
                    let last = if b.reason == crate::format::STORED_LOGIN_UNREADABLE {
                        String::new()
                    } else {
                        format!(" (last deferral: {})", b.reason)
                    };
                    format!(
                        "gave up switching to '{target}': {}{last}; skipping it until it reads again",
                        crate::format::STORED_LOGIN_UNREADABLE
                    )
                } else if b.reason.is_empty() {
                    // Only quiet waits deferred it (a bare-item lookup).
                    format!(
                        "gave up switching to '{target}' (clauth could not look up whose login \
                         the macOS Keychain holds in time)"
                    )
                } else {
                    format!(
                        "gave up switching to '{target}' (last deferral: {})",
                        b.reason
                    )
                };
                logline!("clauth daemon: {line}");
                self.set_last_error(now, line);
                if unreadable {
                    self.mark_skipped_unreadable(&target);
                }
                self.switch_backoff.remove(&winner.harness);
                return;
            }
            if now < b.not_before {
                self.requeue_quiet(winner);
                return;
            }
        }

        // A codex target takes the codex path — none of the claude gates below
        // (fetch activity, OAuth install gate, claude divergence) apply to a
        // profile that is never in either fetch leg. The entry's own harness
        // decides, stamped at enqueue by the roster that resolved it: a codex
        // roster lookup here as well sent a name held on BOTH rosters down the
        // codex path even when the claude one was meant (claude-first, as
        // `cmd_switch` and the socket resolve).
        let target_is_codex = winner.harness == crate::harness::Harness::Codex;
        if target_is_codex {
            self.drain_codex_switch(winner, now);
            return;
        }

        // AFTER the backoff gate: a pass inside `not_before` re-queues quietly
        // above. The first two retries are immediate (`switch_backoff_ms(1..=2)`
        // is 0), and only past that does the widening gap make it fire once per
        // fresh retry, never once per tick.
        if unreadable {
            self.fail_switch(winner, now, crate::format::STORED_LOGIN_UNREADABLE);
            return;
        }

        // Still mid-fetch/rotation — switching now would race the worker on the
        // single-use token/TokenList. Defer, keep retrying.
        if !is_idle(&self.activity, &winner.target) {
            self.fail_switch(winner, now, "target is mid-fetch");
            return;
        }

        // The outgoing active comes off disk, under the config guard and the
        // state flock, as every other switch entry point reads it (upstream
        // `568e6f69`): this tick's reload can predate a peer switch, and the
        // read decides the divergence below, the AUTH-1 exemption and the
        // `last_switch` record's `from`. Both drop before the settle and the
        // gate.
        let outgoing = {
            #[expect(
                clippy::expect_used,
                reason = "config mutex poisoning is unrecoverable"
            )]
            let mut cfg = self.config.lock().expect("config poisoned");
            match crate::lock::with_state_lock(|held| {
                crate::actions::mirror_active_on_disk(&mut cfg, held)
            }) {
                Ok(active) => active,
                Err(e) => {
                    drop(cfg);
                    self.fail_switch(winner, now, &format!("switch failed: {e}"));
                    return;
                }
            }
        };

        // Outgoing active has an uncaptured re-login. A SCHEDULER switch defers
        // to the operator (the daemon can't prompt, and the divergence may
        // resolve — keep retrying). A USER switch IS the operator's decision
        // (RESCUE-2): the tap outranks preserving a login clauth doesn't own,
        // so archive the unsaved login into `~/.clauth/quarantine/` (loss-free)
        // and proceed with discard semantics — before this, a socket-originated
        // user switch was structurally unable to get past a foreign live login
        // and wedged until that login died (observed 2026-07-16, ~33h).
        let mut discard_diverged = false;
        if let Some(active) = &outgoing
            && *active != target
            && active_diverged_unsaved(active)
        {
            if winner.origin == Origin::User {
                discard_diverged = true;
            } else {
                self.fail_switch(
                    winner,
                    now,
                    &format!(
                        "active '{active}' has unsaved credentials; {}",
                        crate::format::RESOLVE_IN_TUI
                    ),
                );
                return;
            }
        }

        // A switch onto the account already active installs the target's
        // STORED login only when the live slot serves a login another account
        // stores (the hold's relink), so that case stays settled and gated.
        // `outgoing` above is disk's active as of that read, so only a peer
        // switch landing after it leaves the decision stale: one onto the
        // target keeps the gate, as at the CLI and REST, and one off it meets
        // the hold, which re-checks.
        let gated = outgoing.as_ref() != Some(&target)
            || crate::claude::live_login_saved_elsewhere(&target);

        // An unattended switch must not strand every account on a spent one
        // over an item nobody can answer for. Entered here, on the loop's own
        // thread: a REST or MCP switch on a request thread gets no permit.
        let _permit = crate::claude::BareItemPlacement::enter(None).replacing_unread();

        // Above the AUTH-1 gate: when the target owns the bare item's login,
        // the gate would refresh the target's consumed predecessor and
        // quarantine it, while the settle saves the live successor into it
        // first. Off the loop: a `/profile` lookup it needs runs on a worker,
        // and the switch defers quietly until it answers. A refusal defers
        // like any other failure, retried inside the backoff window. An
        // ungated switch writes no item, and every Keychain read can raise a
        // dialog on the Mac's screen.
        #[cfg(target_os = "macos")]
        let _placed = if gated {
            // A switch onto an account whose install source holds no login
            // signs the bare item out, so the settle and the placement the
            // write runs under take `switch_settle_writer`, as the CLI and
            // REST switches do.
            let writer = crate::claude::switch_settle_writer(&target);
            match crate::claude::settle_bare_keychain_item_off_loop(writer) {
                Ok(settled) => {
                    if let Some(notice) = &settled.notice {
                        logline!("clauth daemon: {notice}");
                    }
                    Some(crate::claude::BareItemPlacement::enter_for(
                        settled.placed,
                        writer,
                    ))
                }
                Err(e) if crate::claude::is_bare_item_lookup_pending(&e) => {
                    self.defer_switch_quietly(winner, now);
                    return;
                }
                Err(e) => {
                    self.fail_switch(winner, now, &format!("{e:#}"));
                    return;
                }
            }
        } else {
            None
        };

        // AUTH-1 (Incident C): never install a stale/dead token. Refresh an expiring
        // target before install; a revoked token is quarantined (`auth_broken`) and
        // dropped — retrying can't help until `clauth login`. The gate does its HTTP
        // refresh with no config lock held, so it cannot wedge the run loop mid-lock.
        //
        // The spend is claimed inside the gate, under the rotation lock, right
        // before the POST: a stop signal that lands while the gate is parked on
        // the lock refuses the spend (the gate answers `Stopping`) and the
        // switch stays queued rather than failing. A scheduler entry's claim
        // carries this instance's lease ticket, so a watchdog release in that
        // same window refuses the refresh too; a user tap carries none. An
        // ungated switch (the target already active) refreshes nothing.
        if gated {
            let ticket = (winner.origin == Origin::Scheduler)
                .then(|| self.fetch_lease.ticket_at(generation));
            let gate = crate::usage::SpendGate::new(self.shutting_down.as_ref(), ticket);
            let answer = crate::oauth::ensure_installable_from_main_loop(
                &self.config,
                &target,
                crate::oauth::refresh_result,
                Some((&self.activity, gate)),
            );
            // A scheduler decision lost with the lease while the gate ran must
            // not execute — the holder that took over decides.
            if !self.entry_runs_here(&winner) {
                return;
            }
            match answer {
                crate::oauth::AuthGate::Ready | crate::oauth::AuthGate::Refreshed => {}
                crate::oauth::AuthGate::Stopping => {
                    self.requeue_quiet(winner);
                    return;
                }
                crate::oauth::AuthGate::Broken => {
                    // Terminal failure (drop, not retry) — clear any backoff for
                    // this target. The quarantine write is left unadopted: the
                    // next tick's reload re-reads disk and rebuilds the token
                    // list with the flag.
                    let msg = crate::format::login_expired(&target).line();
                    logline!("clauth daemon: {msg}");
                    self.set_last_error(now, msg);
                    self.switch_backoff.remove(&winner.harness);
                    return;
                }
                crate::oauth::AuthGate::Transient(e) => {
                    // The daemon log is an operator surface with no companion log
                    // of its own, so it names the status like CLI stderr does.
                    let reason = if e.is_login_change() {
                        e.text()
                    } else {
                        format!("refresh failed transiently ({})", e.text_with_status())
                    };
                    self.fail_switch(winner, now, &reason);
                    return;
                }
            }
        }

        // Test seam: a race test plants the peer write here, between the gate
        // decision above and the switch's hold below.
        #[cfg(test)]
        crate::testutil::switch_race_seam::run();

        // The config guard is taken FIRST (Config ranks outer of the state
        // flock — the order `lockorder` asserts), held across the switch, and
        // dropped before the republish below so its disk sweep runs under no
        // config guard.
        let broken_snapshot: HashMap<String, u64> =
            self.third_party_broken.lock().map_or_default(|m| m.clone());
        // The account the switch moves off, for its log line.
        let mut switched_from = None;
        let result = {
            #[expect(
                clippy::expect_used,
                reason = "config mutex poisoning is unrecoverable"
            )]
            let mut cfg = self.config.lock().expect("config poisoned");
            let key_rejected: HashSet<ProfileName> =
                current_key_rejected_names(&broken_snapshot, &cfg.profiles)
                    .into_iter()
                    .collect();
            // Revalidate under the fresh config (reloaded at the top of this
            // tick). Only a record that CARRIES a key-rejection cause can be
            // stale: a repair landing between the scan's queue and this dispatch
            // changes the active's fingerprint, so the switch-away it motivated
            // is dropped instead of moving off the just-repaired account. A
            // cause-absent (ordinary exhaustion/home) record executes even beside
            // an ambient stale mark.
            if queued_switch_away_is_stale(winner.key_rejected_cause.as_ref(), &cfg.profiles) {
                logline!(
                    "clauth daemon: dropping queued switch to '{}': active '{}' was re-keyed",
                    winner.target,
                    winner
                        .key_rejected_cause
                        .as_ref()
                        .map_or("", |(active, _)| active.as_str())
                );
                return;
            }
            // Destination-based: a move landing on the preferred (home) account
            // logs as a return whether the return pass or an exhaustion walk onto
            // a clear preferred put us there. Captured under the same lock so the
            // log names the two apart without threading the cause through the
            // switch action.
            let returning = cfg.is_home_today(&target, &key_rejected);
            let chain_weekly = cfg.state.weekly_switch_threshold_pct();
            // A delete landing between the early drop above and this hold is
            // caught by `switch_profile`'s own fresh membership gate
            // (`ensure_switch_target_ok`), which runs inside this same flock.
            crate::lock::with_state_lock(|held| {
                // RESCUE-2: re-check under the flock — the divergence may have
                // resolved (follow adopted it) since the gate above; archive +
                // discard only what is still genuinely unsaved.
                let discard =
                    discard_diverged && outgoing.as_ref().is_some_and(active_diverged_unsaved);
                let outcome = if let Some(active) = outgoing.as_ref().filter(|_| discard) {
                    let dest = crate::claude::archive_live_credentials(active)?;
                    logline!(
                        "clauth daemon: archived '{active}'s unsaved live login to {} - a \
                         user switch outranks it",
                        dest.display()
                    );
                    crate::actions::switch_profile_discard_locked(
                        &mut cfg,
                        &target,
                        Some(active),
                        held,
                    )?
                } else {
                    // Ungated, the hold re-checks the exemption: a peer switch
                    // or login landing since the read above answers
                    // `GateNeeded` rather than install a stored login no gate
                    // vouched for. (The discard arm above is always gated: it
                    // needs an outgoing active other than the target.)
                    switch_profile_locked_gated(&mut cfg, &target, gated)?
                };
                // The account left is the one `profiles.toml` named under the
                // switch's own hold, never this process's copy read before it:
                // a peer switch can land between the two, and a profile it
                // renamed or added since the last reload is on disk alone.
                if outcome.left.as_ref() != Some(&target) {
                    let cached = outcome.left.as_ref().and_then(|f| cfg.find(f)).cloned();
                    switched_from = Some((outcome.left, cached, chain_weekly));
                }
                Ok((returning, outcome.changed))
            })
        };
        match result {
            Ok((returning, changed)) => {
                // Strip AFTER the flock: the strip try-onces the .claude.json
                // sync lock, ranked OUTSIDE the state flock, so it must never
                // run under the hold above, and a strip it cannot take is
                // deferred to the next reconcile (never a tick wait).
                if changed {
                    crate::claude_json::strip_home_oauth_account();
                }
                self.rebuild_tokens();
                // Drain the switch's own forgets. The write is left unadopted:
                // the next tick's reload re-reads disk, so a copy-back that
                // landed on another profile is picked up instead of swallowed.
                self.apply_forgets();
                // TECH-8: record the hero event — only when the account moved.
                // A queued switch onto the account already active (a second
                // scheduler entry for the same walk, a tap on the active row,
                // a relink onto the target) leaves the record of the real
                // switch alone: ccsbar reads its `trigger` to tell an
                // auto-switch from the operator's own tap. `from` is the
                // account the hold left, not the pre-read `outgoing`.
                if let Some((left, _, _)) = &switched_from {
                    self.last_switch = Some(LastSwitch {
                        from: left.clone(),
                        to: Some(winner.target.clone()),
                        at_ms: now,
                        trigger: origin_trigger(winner.origin),
                    });
                }
                // Clear any failure backoff/dedup.
                self.switch_backoff.remove(&winner.harness);
                // The `cfg` guard is dropped at the block's end above, so this
                // republish holds no config lock. A no-op switch (target already
                // active) moves nothing: it logs nothing, and the feed on disk
                // already names this account.
                if changed {
                    match switched_from {
                        Some((left, cached, chain_weekly)) => {
                            let line = self.auto_switch_log_line(
                                left.as_ref(),
                                cached,
                                &target,
                                returning,
                                chain_weekly,
                            );
                            logline!("{line}");
                        }
                        None if returning => {
                            logline!("clauth daemon: returned to preferred account '{target}'");
                        }
                        None => logline!("clauth daemon: switched to '{target}'"),
                    }
                    crate::daemon::publish_status(&self.config);
                }
            }
            // The refusal precedes every side effect; the next drain re-derives
            // the exemption from fresh state.
            Err(e) if !gated && e.downcast_ref::<GateNeeded>().is_some() => {
                self.requeue_quiet(winner);
            }
            Err(e) => {
                // Apply so a half-switched capture does not leave the old
                // reading in the daemon's stores.
                self.apply_forgets();
                self.fail_switch(winner, now, &format!("switch failed: {e}"));
            }
        }
    }

    /// The codex arm of `drain_pending_switch` (fork): the socket's codex
    /// switch verb is queued like a claude one so ccsbar's tap lands through
    /// the daemon rather than a second writer.
    ///
    /// The switch itself is upstream's `switch_codex_profile`, which moves the
    /// active marker inside `CodexState::update` and nothing else — codex binds
    /// `auth.json` at session start, so there is no live file to displace and
    /// no foreign-login policy to choose. What the fork's own arm did with a
    /// `ForeignLivePolicy` belongs to the engine now: the quarantine set and
    /// the convergence rules decide it beside each store.
    fn drain_codex_switch(&mut self, winner: PendingSwitchEntry, now: u64) {
        let outgoing = crate::codex_profiles::CodexState::load()
            .ok()
            .and_then(|s| s.active_profile().cloned());
        let result = crate::actions::switch_codex_profile(winner.target.as_str()).map(|slot| {
            if let Some(slot) = slot {
                logline!(
                    "clauth daemon: {} now follows '{}'",
                    slot.display(),
                    winner.target
                );
            }
        });
        match result {
            Ok(()) => {
                self.switch_backoff.remove(&winner.harness);
                // A switch onto the codex account already active moves nothing:
                // like the claude arm, it neither logs nor replaces the record
                // of the last real switch.
                if outgoing.as_ref() != Some(&winner.target) {
                    self.last_switch = Some(LastSwitch {
                        from: outgoing,
                        to: Some(winner.target.clone()),
                        at_ms: now,
                        trigger: origin_trigger(winner.origin),
                    });
                    logline!("clauth daemon: codex switched to '{}'", winner.target);
                }
            }
            Err(e) => self.fail_switch(winner, now, &format!("codex switch failed: {e}")),
        }
    }

    /// Record the most recent switch skip/failure reason for `status.json` (TECH-6).
    fn set_last_error(&mut self, at_ms: u64, message: impl Into<String>) {
        self.last_error = Some(LastError {
            at_ms,
            message: message.into(),
        });
    }

    /// Handle a switch that couldn't execute (unreadable store / busy / diverged /
    /// transient / switch error). Advances exponential backoff for this target,
    /// DEDUPS the failure log (emits only when the target or reason changes — a
    /// stuck switch never logs 1/tick, TECH-8), and re-queues the entry for the
    /// retry window the backoff gate owns (the gate's give-up branch is the one
    /// that closes it, at the entry's own `retry_until`). A change of target
    /// resets the backoff. The entry (target + cause) is re-queued whole so a
    /// later repair still invalidates it at dispatch.
    fn fail_switch(&mut self, entry: PendingSwitchEntry, now: u64, reason: &str) {
        // All backoff/dedup state is keyed by the entry's HARNESS (CDX-4 review
        // MED) so a stuck claude switch and a stuck codex switch keep separate
        // slots and never wipe each other's spacing.
        let slot = self.switch_backoff.get(&entry.harness);
        let attempts = match slot {
            Some(b) if b.target == entry.target => b.attempts + 1,
            _ => 1,
        };
        // Dedup: only log when the (target, reason) pair changed since last time.
        let changed = slot.is_none_or(|b| b.target != entry.target || b.reason != reason);
        if changed {
            logline!(
                "clauth daemon: deferring switch to '{}': {reason}",
                entry.target
            );
            self.set_last_error(
                now,
                format!("deferring switch to '{}': {reason}", entry.target),
            );
            self.switch_failure_logs += 1;
        }
        self.switch_backoff.insert(
            entry.harness,
            SwitchBackoff {
                target: entry.target.clone(),
                attempts,
                not_before: now.saturating_add(switch_backoff_ms(attempts)),
                reason: reason.to_string(),
            },
        );
        self.requeue_quiet(entry);
    }

    /// The log line of an auto-switch from `left` onto `target`
    /// ([`crate::fallback::auto_switch_log_line`]) with `left`'s last reading.
    /// `left` is the name the switch's own hold reported and `cached` the copy
    /// it held for it; the name rides the line whatever a profile lookup can
    /// load. Called with no config guard held: the usage stores rank below it.
    fn auto_switch_log_line(
        &self,
        left: Option<&ProfileName>,
        cached: Option<crate::profile::Profile>,
        target: &ProfileName,
        returning: bool,
        chain_weekly: f64,
    ) -> String {
        let account = left.and_then(|name| self.left_account(name, cached));
        crate::fallback::auto_switch_log_line(
            "clauth daemon",
            left.map(ProfileName::as_str),
            target.as_str(),
            returning,
            account.as_ref(),
            chain_weekly,
        )
    }

    /// The log line of a wrap-off ([`crate::fallback::switch_off_log_line`])
    /// with the account it left and that account's last reading. Called with no
    /// config guard held: the usage stores rank below it.
    fn switch_off_log_line(
        &self,
        left: Option<&ProfileName>,
        cached: Option<crate::profile::Profile>,
        chain_weekly: f64,
    ) -> String {
        let account = left.and_then(|name| self.left_account(name, cached));
        crate::fallback::switch_off_log_line(
            "clauth daemon",
            left.map(ProfileName::as_str),
            account.as_ref(),
            chain_weekly,
        )
    }

    /// The account behind a chain-move log line: `name`'s profile from `cached`,
    /// else from disk, with the last reading held against it. `None` when
    /// neither loads — the line names the account and reads no figure.
    fn left_account(
        &self,
        name: &ProfileName,
        cached: Option<crate::profile::Profile>,
    ) -> Option<crate::fallback::LeftAccount> {
        crate::fallback::left_account(
            name,
            cached,
            &self.usage_store,
            &self.third_party_usage_store,
        )
    }

    /// [`Self::fail_switch`] for a wait that is no failure (a bare-item
    /// lookup still running): the same backoff and retry window, logging
    /// nothing and keeping the last reason a failure gave.
    #[cfg(target_os = "macos")]
    fn defer_switch_quietly(&mut self, entry: PendingSwitchEntry, now: u64) {
        let (attempts, reason) = match self.switch_backoff.get(&entry.harness) {
            Some(b) if b.target == entry.target => (b.attempts + 1, b.reason.clone()),
            _ => (1, String::new()),
        };
        self.switch_backoff.insert(
            entry.harness,
            SwitchBackoff {
                target: entry.target.clone(),
                attempts,
                not_before: now.saturating_add(switch_backoff_ms(attempts)),
                reason,
            },
        );
        self.requeue_quiet(entry);
    }

    /// Re-queue an entry honoring Origin precedence (a superseding target that
    /// arrived since the drain is never clobbered; a Scheduler retry yields to a
    /// User request for the same slot that landed in the gap). No logging — the
    /// backoff/dedup path owns the observability.
    ///
    /// The retry goes to the FRONT: the winner is the LAST entry of its origin
    /// ([`crate::usage::select_switch_winner`]), so a retry pushed to the back
    /// outranked a newer tap queued while this one was being attempted, and
    /// the newer tap, already answered `ok`, was silently dropped.
    pub(super) fn requeue_quiet(&mut self, entry: PendingSwitchEntry) {
        if let Ok(mut q) = self.pending_switch.lock() {
            let superseded = q.iter().any(|e| e.target == entry.target)
                || (entry.origin == Origin::Scheduler
                    && q.iter()
                        .any(|e| e.origin == Origin::User && e.harness == entry.harness));
            if !superseded {
                q.push_front(entry);
            }
        }
    }

    /// Mark a member whose stored login stays unreadable as skipped, so the
    /// auto-switch walk passes over it until the scan's lock-free re-read drops
    /// the name. In-memory only, never persisted.
    fn mark_skipped_unreadable(&self, target: &crate::profile::ProfileName) {
        if let Ok(mut s) = self.skipped_unreadable.lock() {
            s.insert(target.as_str().to_string());
        }
    }

    /// Execute a queued wrap-off (whole chain exhausted). Same divergence guard.
    pub(super) fn drain_pending_switch_off(&mut self) {
        let off = self
            .pending_switch_off
            .lock()
            .is_ok_and(|mut g| std::mem::replace(&mut *g, false));
        if !off {
            return;
        }
        // A switch-off queued under a ticket this instance no longer holds
        // must not execute — the holder that took over decides. The flag was
        // consumed above, so the record clears with the skip.
        if !self.fetch_lease.fetches_here() {
            return;
        }
        let active = self
            .config
            .lock()
            .ok()
            .and_then(|c| Option::clone(&c.state.active_profile));
        let Some(active) = active else {
            return; // already off
        };
        if active_diverged_unsaved(&active) {
            logline!(
                "clauth daemon: skipping switch-off: active '{active}' has unsaved credentials"
            );
            return;
        }
        // The loop's own thread, as in `drain_pending_switch`.
        let _permit = crate::claude::BareItemPlacement::enter(None).replacing_unread();
        // Settled before the guard and the flock, off the loop, as in
        // `drain_pending_switch`. A pending lookup or a refusal drops this
        // switch-off: the scheduler's next scan queues it again while the
        // chain stays spent, and settles off the memoized lookup then.
        #[cfg(target_os = "macos")]
        let _placed = match crate::claude::settle_bare_keychain_item_off_loop(
            crate::claude::BareItemWriter::SignOut,
        ) {
            Ok(settled) => {
                if let Some(notice) = &settled.notice {
                    logline!("clauth daemon: {notice}");
                }
                crate::claude::BareItemPlacement::enter(settled.placed)
            }
            Err(e) if crate::claude::is_bare_item_lookup_pending(&e) => return,
            Err(e) => {
                logline!("clauth daemon: switch-off failed: {e:#}");
                return;
            }
        };
        // Same guard-then-flock shape as `drain_pending_switch`: the guard is
        // taken first, held across the locked switch-off, and dropped before
        // the gated republish below.
        let result = {
            #[expect(
                clippy::expect_used,
                reason = "config mutex poisoning is unrecoverable"
            )]
            let mut cfg = self.config.lock().expect("config poisoned");
            // The account left comes back from the switch-off's own hold, never
            // this process's copy read before it: a peer switch can land between
            // the two, and a profile it renamed or added since the last reload is
            // on disk alone.
            switch_off_locked(&mut cfg).map(|left| {
                let cached = left.as_ref().and_then(|a| cfg.find(a)).cloned();
                (left, cached, cfg.state.weekly_switch_threshold_pct())
            })
        };
        match result {
            Ok((left, cached, chain_weekly)) => {
                let changed = left.is_some();
                if changed {
                    crate::claude_json::strip_home_oauth_account();
                }
                self.rebuild_tokens();
                // Drain the switch-off's own forgets; the write is left
                // unadopted, so the next tick's reload re-reads disk.
                self.apply_forgets();
                // TECH-8: a wrap-off is an executed switch (to = none).
                self.last_switch = Some(LastSwitch {
                    from: Some(active.clone()),
                    to: None,
                    at_ms: now_ms(),
                    trigger: "wrap_off",
                });
                let line = self.switch_off_log_line(left.as_ref(), cached, chain_weekly);
                logline!("{line}");
                if changed {
                    crate::daemon::publish_status(&self.config);
                }
            }
            Err(e) => {
                // Apply so the dropped login's reading does not survive in the
                // daemon's stores.
                self.apply_forgets();
                if !crate::actions::switch_off_hold_said(&e) {
                    logline!("clauth daemon: switch-off failed: {e}");
                }
            }
        }
    }

    /// Apply fallback-config edits the socket queued (add/remove/reorder chain
    /// members, per-member threshold, wrap-off). Each edit mutates + persists via
    /// the shared [`fallback_config`] primitives (transactional against their own
    /// writes). The writes are left unadopted, as every upstream writer leaves
    /// its own (UPS-24): the next tick's reload re-reads disk — one redundant
    /// reload, harmless since disk already equals memory, and a same-tick
    /// external edit is never swallowed. The token lists are untouched by
    /// chain/threshold/wrap-off edits, so no `rebuild_tokens` is needed.
    ///
    /// Lock order: drain the queue (rank `PendingConfigOps`) into a `Vec` and
    /// release it *before* taking `config` (rank `Config`, lower/outer), matching
    /// `drain_pending_switch`. The writes take the state flock (inner of
    /// `config`) — the established save order.
    pub(super) fn drain_config_ops(&mut self) {
        let ops: Vec<ConfigOp> = self
            .pending_config_ops
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        if ops.is_empty() {
            return;
        }
        {
            #[allow(
                clippy::expect_used,
                reason = "config mutex poisoning is unrecoverable"
            )]
            let mut cfg = self.config.lock().expect("config poisoned");
            for op in ops {
                let result = match op {
                    ConfigOp::FallbackAdd(name) => fallback_config::add(&mut cfg, &name),
                    ConfigOp::FallbackRemove(name) => fallback_config::remove(&mut cfg, &name),
                    ConfigOp::FallbackMove(name, dir) => {
                        fallback_config::move_member(&mut cfg, &name, dir)
                    }
                    ConfigOp::SetThreshold(name, value) => {
                        fallback_config::set_threshold(&mut cfg, &name, value)
                    }
                    ConfigOp::SetLastResort(name, on) => {
                        fallback_config::set_last_resort(&mut cfg, &name, on)
                    }
                    ConfigOp::SetMemberWeekly(name, value) => {
                        fallback_config::set_member_weekly(&mut cfg, &name, value)
                    }
                    ConfigOp::SetUsageGate(name, scoped, on) => {
                        fallback_config::set_usage_gate(&mut cfg, &name, scoped, on)
                    }
                    ConfigOp::SetWrapOff(on) => fallback_config::set_wrap_off(&mut cfg, on),
                    ConfigOp::SetWeeklyThreshold(v) => {
                        fallback_config::set_weekly_threshold(&mut cfg, v)
                    }
                    ConfigOp::Rename(old, new) => fallback_config::rename(&mut cfg, &old, &new),
                };
                match result {
                    Ok(_) => {}
                    Err(e) => logline!("clauth daemon: config edit failed: {e}"),
                }
            }
        }
    }
}

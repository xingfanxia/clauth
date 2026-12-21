//! `~/.clauth/status.json` serializer — the daemon's published feed, and the
//! shape `clauth status --json` prints (one code path builds both, so they
//! cannot drift). Contract: wiki/Daemon.md.
//!
//! Usage windows/tier come from the on-disk usage caches — `usage_cache.json`
//! for an OAuth account, `third_party_cache.json` for an api-key one — written
//! by the scheduler, so this is process-independent: it returns the
//! last-persisted numbers whether or not a scheduler is live. Two fields —
//! `fetch_status` and
//! `next_refresh_at` — live only in the scheduler's in-memory stores; when a
//! live daemon passes [`LiveSignals`] they come from there, otherwise they are
//! derived from the account's cache so the single-shot `status --json` still
//! produces a coherent shape.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::gateway::{GatewaySlot, slot_or_record};
use super::proxies::ProxySlot;
use crate::profile::{AppConfig, Profile, ProfileName};
use crate::profile_cache::{USAGE_CACHE_FILE, load_profile_cache, profile_cache_mtime_ms};
use crate::profile_json::{
    OauthAge, Window, oauth_age, oauth_chain_age, provider_label,
    published_profile_windows_with_label, publishes_a_live_window, stale_after_ms, tier_label,
    usage_cache_file, usage_windows,
};
use crate::usage::{
    FetchStatus, LegKey, PlanEnd, UsageInfo, is_stuck_rate_limited, ms_to_iso, now_ms,
    parse_plan_date, render_plan_date, selected_next_refresh, windows_maxed,
};

/// Bump when the JSON shape changes in a way readers must branch on. 2: the
/// `auth_status` value `expiring` was renamed to `expired` (breaking — a
/// reader keying on the old word must refuse or translate).
pub(crate) const SCHEMA_VERSION: u64 = 2;

/// Live scheduler signals a running daemon has that the single-shot
/// `clauth status --json` cannot see. When absent, freshness and next-refresh
/// are derived from the account's cache instead.
///
/// These are already-snapshotted plain maps, not the live `Arc<RankedMutex<…>>`
/// stores. [`build_status`] runs holding NO lock at all — the config it takes is
/// a snapshot too — because it stats and reads every profile's caches and sweeps
/// the session flocks; a caller that held CONFIG (which outranks `USAGE_STATUS`)
/// across those reads would both invert lock order and stall every other config
/// user for the duration.
pub(crate) struct LiveSignals<'a> {
    /// Whether the daemon this snapshot came from holds the usage-fetch lease.
    /// A stood-down daemon runs no fetch: its live countdown stamps are
    /// another instance's cache-clock estimates, so the feed publishes
    /// `next_refresh_at: null` for them rather than a countdown this daemon
    /// will not run. Part of the snapshot itself, so no writer can forget it.
    pub(crate) fetches_here: bool,
    pub(crate) status: &'a HashMap<String, FetchStatus>,
    /// The THIRD-PARTY leg's outcomes, kept as a separate map rather than merged
    /// into `status`: `stale`'s stuck arm is contracted as a stuck 429 read off
    /// the OAuth store, and folding the two would silently retarget it.
    pub(crate) third_party_status: &'a HashMap<String, FetchStatus>,
    /// The third-party consecutive-429 streak, so `stale`'s stuck arm can judge a
    /// member with no OAuth status entry off the same predicate the switch
    /// decision uses (OAuth-first, third-party fallback).
    pub(crate) third_party_streaks: &'a HashMap<String, u32>,
    pub(crate) next_refresh: &'a HashMap<LegKey, u64>,
    /// Consecutive-429 streaks, so a profile whose live `status` is `RateLimited`
    /// AND whose streak has passed the active cap, with no status line reading
    /// landed since that streak began (`usage` below says), can be published as
    /// `stale` (a deep-slot stuck read the daemon distrusts; the switch scans
    /// read the same boundary without the landing mark, so they still judge a
    /// member whose reading landed). Empty for the single-shot `status --json`
    /// (no daemon), so the STUCK arm is always `false` there; the age arm needs
    /// no store and fires on both paths.
    pub(crate) streaks: &'a HashMap<String, u32>,
    /// The switch target the daemon has accepted but not yet applied (from
    /// `pending_switch`), so a reader can show in-flight truth instead of a
    /// timing heuristic. `None` for the single-shot `status --json` (no daemon).
    pub(crate) pending_switch: Option<&'a str>,
    /// TECH-6: the last drain skip/failure reason `(at_ms, message)`, so a tap
    /// that can't land immediately is observable. `None` for the single-shot
    /// `status --json` (no daemon has drained anything) and until the first skip.
    pub(crate) last_error: Option<(u64, &'a str)>,
    /// TECH-8: the last executed switch (the hero event). `None` for the single-shot
    /// `status --json` and until the daemon executes its first switch.
    pub(crate) last_switch: Option<&'a super::LastSwitch>,
    /// The scheduler's in-memory auto-start queue anchor
    /// ([`crate::usage::queue_anchor_cached`]), so the published `next_open_at`
    /// carries the anchor the scheduler holds. The gate composes this CACHED
    /// value by `max` with a per-tick history derivation, so the published
    /// stamp can only be EARLIER than the anchor a tick will gate on — a
    /// reader acting on it is early at worst, never late. `None` while
    /// nothing has opened — published as a `null` `next_open_at`, which reads
    /// as "due now". The single-shot `status --json` has no scheduler and
    /// derives it from the usage-history series instead
    /// ([`crate::usage::history_anchor`]) — one replay per invocation, a cost
    /// the per-tick daemon feed must not pay.
    pub(crate) queue_anchor: Option<i64>,
    /// The scheduler's switch-grade kick blocks, as the names its own election
    /// excludes from the queue ([`crate::usage::auto_start_queue_members`]'s
    /// `blocked`). Carried here for the same reason as `queue_anchor`: the set
    /// lives in the scheduler's memory, this builder holds no lock, and a
    /// published queue that disagrees with the one being gated is the exact
    /// divergence the shared membership rule was extracted to prevent. The
    /// single-shot `status --json` has no scheduler and reads the same blocks
    /// off their `kick_block.json` caches instead
    /// ([`crate::usage::switch_grade_kick_blocked_from_cache`]).
    pub(crate) queue_blocked: &'a [ProfileName],
    /// The scheduler's OAuth usage store snapshot, for the two exclusions the
    /// queue membership rule reads off it (the daemon's own context): a
    /// canceled plan, and one whose stored verdict says its plan has no 5h
    /// limit; and for whether a status line reading has landed since a
    /// profile's 429 streak began ([`UsageInfo::tapped_in_streak`]), which the
    /// stuck arm reads.
    pub(crate) usage: &'a HashMap<String, UsageInfo>,
    /// The gateway slot the daemon's supervisor last published. `None`
    /// single-shot or before the supervisor's first publish, where the slot
    /// reads the gateway record alone ([`super::gateway::unsupervised_slot`]).
    pub(crate) gateway: Option<&'a GatewaySlot>,
    /// The per-proxy slots the daemon's supervisors last published, in
    /// service-name order. `None` single-shot or before the supervisors'
    /// first publish, where each slot reads its row alone
    /// ([`super::proxies::unsupervised_slot`]).
    pub(crate) proxies: Option<&'a [ProxySlot]>,
    /// Where this daemon's `--listen` API serves, once it has bound. `None`
    /// single-shot, daemonless, without `--listen`, and before the bind.
    pub(crate) listen: Option<&'a ListenSlot>,
}

/// The `listen` slot: the name the REST API's certificate serves and the port
/// it is bound to, the address a pairing link names. No secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(crate) struct ListenSlot {
    pub(crate) host: String,
    pub(crate) port: u16,
}

pub(super) fn fetch_status_str(s: FetchStatus) -> &'static str {
    match s {
        FetchStatus::Fresh => "Fresh",
        FetchStatus::Cached => "Cached",
        FetchStatus::Failed => "Failed",
        FetchStatus::RateLimited => "RateLimited",
        FetchStatus::AuthExpired => "AuthExpired",
    }
}

/// The `fallback` object for a profile: chain membership (`position` is
/// 1-based), the utilization threshold auto-switch rotates away at, and whether
/// this member is currently armed (`armed` = in the chain AND active). Field
/// order is the published key order.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct Fallback {
    pub(crate) position: usize,
    pub(crate) threshold: f64,
    pub(crate) armed: bool,
    /// Additive (fork, schema stays 1): the exclusive last-resort mark — this
    /// member is accepted by the walk's sink pass even while exhausted.
    pub(crate) last_resort: bool,
    /// Additive (fork, SCW-2/WKO): the per-account usage gates and the weekly-line
    /// override, so a client renders and edits the same per-member controls the
    /// Fallback tab carries (`set_check_weekly` / `set_check_scoped` /
    /// `set_member_weekly` on the socket). `weekly_threshold` is null when the
    /// member follows the chain-wide line.
    pub(crate) check_weekly: bool,
    pub(crate) check_scoped: bool,
    #[schema(required = true)]
    pub(crate) weekly_threshold: Option<f64>,
}

/// The chain-membership object for a profile, or `None` when it is not a chain
/// member.
fn fallback(config: &AppConfig, p: &Profile) -> Option<Fallback> {
    let name = &p.name;
    let pos = config.state.fallback_chain.iter().position(|n| n == name)?;
    Some(Fallback {
        position: pos + 1,
        threshold: crate::fallback::threshold_for(p),
        armed: config.is_active(name),
        last_resort: p.last_resort,
        check_weekly: p.check_weekly,
        check_scoped: p.check_scoped,
        weekly_threshold: p.weekly_threshold,
    })
}

/// The daemon's OWN next-move forecast, computed by the same walk the switch
/// decision runs ([`crate::fallback::next_auto_switch_target_with_usage`]) — so
/// the menu-bar app renders the daemon's own walk instead of mirroring the
/// walk logic client-side. Additive (schema stays 1). Drift-proof by
/// construction: when upstream changed the walk semantics (burn-aware active
/// check, exclusive `last_resort` sinks — 2026-07), a client-side mirror
/// silently lagged; a published forecast cannot.
///
/// `action` is `"switch"` (with `to`), `"off"` (wrap-off would halt every
/// account), or `"none"` (nothing viable / no chain).
///
/// This is a PROJECTION of the walk's pick — "where the chain would go" — not
/// a statement that a switch is due this tick. The walk runs with the active
/// member marked as leaving (in the snapshot's `broken` set, the AUTH-4
/// bypass), so it answers "where to" even while the active is healthy; the live
/// decision additionally gates on the active's freshness and exhaustion before
/// acting. Readers must render it as "would switch to X", never "switching
/// now". Usage is read the daemon way, off each member's disk cache, and the
/// key-rejected set (the scheduler's live map, which a status build does not
/// hold) is empty here.
fn forecast_json(config: &AppConfig) -> serde_json::Value {
    let none = serde_json::json!({ "action": "none", "to": null });
    let Some(mut snapshot) =
        crate::fallback::snapshot_chain(config, &std::collections::HashSet::new())
    else {
        return none;
    };
    if !snapshot.broken.contains(&snapshot.active) {
        snapshot.broken.push(snapshot.active.clone());
    }
    let usage: std::collections::HashMap<String, UsageInfo> = config
        .profiles
        .iter()
        .filter_map(|p| {
            load_profile_cache::<UsageInfo>(&p.name, USAGE_CACHE_FILE)
                .map(|u| (p.name.to_string(), u))
        })
        .collect();
    match crate::fallback::next_auto_switch_target_with_usage(
        &snapshot,
        &usage,
        &std::collections::HashSet::new(),
        crate::fallback::ActiveBurnRate::FromDisk,
        // Neither forced leave nor a credit demand: the forecast's leave is
        // already expressed by marking the active `broken` above.
        false,
        false,
    ) {
        Some(crate::fallback::SwitchAction::To(name)) => {
            serde_json::json!({ "action": "switch", "to": name })
        }
        Some(crate::fallback::SwitchAction::Off) => {
            serde_json::json!({ "action": "off", "to": null })
        }
        None => none,
    }
}

/// Per-profile auth health for `status.json`. `broken` (last refresh rejected
/// as revoked/invalid — `AppState::auth_broken`) outranks `expired` (an OAuth
/// access token past its expiry, refresh not yet run); everything else is
/// `ok`. Readers default an absent field to `ok` (the additive-evolution
/// rule); it is still emitted for an explicit, greppable contract.
///
/// Keyed on credential typing ([`Profile::login_is_oauth`]), not endpoint routing:
/// this reports on the token the profile STORES, and a hybrid (an OAuth pair plus
/// a `base_url`) holds one that expires like any other. Reading it behind the
/// endpoint gate published a permanent `ok` over a dead token.
fn auth_status_str(config: &AppConfig, p: &Profile, now_ms: i64) -> &'static str {
    if config.is_auth_broken(&p.name) {
        return "broken";
    }
    if p.login_is_oauth() && p.access_token_expires_at().is_some_and(|exp| now_ms >= exp) {
        return "expired";
    }
    "ok"
}

/// One profile's `auto_start_queue` object in `status.json`: the 1-based slot,
/// and the queue's shared next-open ESTIMATE — the queue gates globally, so the
/// stamp is when the NEXT window opens, whoever opens it, and a window opened
/// out of band moves it as soon as the gate takes that opening up
/// ([`crate::usage::queue_anchor`]). `next_open_at` is `null` only when no anchor is
/// derivable yet (cold history); an anchored-but-due queue publishes
/// `anchor + gap` even once that instant is past — readers compare it to now,
/// exactly as wiki/Daemon.md contracts.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct QueueEntry {
    pub(crate) position: usize,
    #[schema(required = true)]
    pub(crate) next_open_at: Option<String>,
}

/// The third-party availability object (`available`), for api-key accounts
/// whose figures live in `third_party_cache.json`; `None` for OAuth accounts.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct ThirdPartyAvailability {
    pub(crate) available: bool,
}

/// One `spend`/`extra_usage` cap block as published per profile: `enabled`
/// plus the block's own `percent` (its `utilization` for `extra_usage`). A
/// dollar amount never reaches the feed; `percent` is `null` when the wire
/// sent none (never a fabricated 0). The whole object is `null` when the
/// cached usage carries no such block.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct CapBlock {
    pub(crate) enabled: bool,
    #[schema(required = true)]
    pub(crate) percent: Option<f64>,
}

/// When a profile's plan ends or renews ([`crate::usage::PlanEnd`]), as
/// published per profile. The whole object is `null` when no date applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(crate) struct PlanEndEntry {
    /// `ends`: the profile's `plan_ends`, published as it is after the day
    /// passes, so a reader compares it to its own today; `renews`: the next
    /// billing day off `plan_renews`, carried forward a month at a time once
    /// it passes.
    pub(crate) kind: String,
    /// `YYYY-MM-DD`, a local calendar day.
    pub(crate) date: String,
}

impl PlanEndEntry {
    /// The published form of `end`.
    pub(crate) fn of(end: PlanEnd) -> Self {
        let kind = match end {
            PlanEnd::Ends(_) => "ends",
            PlanEnd::Renews(_) => "renews",
        };
        Self {
            kind: kind.to_string(),
            date: render_plan_date(end.day()),
        }
    }

    /// The end this entry publishes, read back; `None` for a kind or date
    /// this build does not know.
    pub(crate) fn read(&self) -> Option<PlanEnd> {
        let day = parse_plan_date(&self.date)?;
        match self.kind.as_str() {
            "ends" => Some(PlanEnd::Ends(day)),
            "renews" => Some(PlanEnd::Renews(day)),
            _ => None,
        }
    }
}

/// One `profiles[]` entry of the published `status.json` body — the shape both
/// the writer ([`build_profile_entries`], serialized by [`build_status`]) and
/// the reader (`clauth list`'s table rows) derive from, so a reader's field
/// access cannot drift from what the writer emits. Contract: wiki/Daemon.md.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the status feed's wire shape: each bool is a published field whose serde key keeps its name"
)]
pub(crate) struct ProfileEntry {
    #[schema(value_type = String)]
    pub(crate) name: ProfileName,
    /// Active-profile marker source. The active profile is always kept, disabled
    /// or not: the top-level `active_profile` field names it unconditionally,
    /// and a reader resolves that name against `profiles[]`.
    pub(crate) active: bool,
    /// Additive (CLA-ROLL): what the sidecar actually HOLDS — the same content
    /// classification the TUI renders, not the config flag. The two part ways
    /// exactly when honesty matters: a dead chain degrades the sidecar onto its
    /// static mint while the flag stays on, and the flag would promise readers
    /// a re-stamp for a mint nobody is going to re-stamp. While true, the
    /// sidecar's hours-scale countdown is routine maintenance (daemon re-stamps
    /// on rotation and on the freshness timer); while false it is a real
    /// credential clock. Readers key their token-row rendering off this so a
    /// rolling token never displays as an expiring mint — nor the reverse.
    pub(crate) rolling_token: bool,
    /// Display provider label: a recognised third-party name, else `anthropic`.
    pub(crate) provider: String,
    /// The third-party endpoint, `None` for the default Anthropic one.
    #[schema(required = true)]
    pub(crate) base_url: Option<String>,
    /// Human tier label for an anthropic account (`Max`); `None` for
    /// third-party/api-key profiles.
    #[schema(required = true)]
    pub(crate) tier: Option<String>,
    /// Additive (schema stays 1): which harness this profile belongs to,
    /// `claude` or `codex`. Membership of a state file is the authority
    /// (decision 1) and names are globally unique (decision 2), so one flat
    /// `profiles[]` still reads unambiguously — a reader that predates codex
    /// ignores the field and sees the claude accounts it always saw, because
    /// codex entries are appended after them.
    pub(crate) harness: String,
    /// A live `clauth start` session runs for this profile.
    pub(crate) has_live_session: bool,
    /// `ok` / `expired` / `broken` (see [`auth_status_str`]).
    pub(crate) auth_status: String,
    /// Freshness: a live daemon's verdict or a derivation off the clock
    /// `fetched_at` names; `None` when there is no cache at all, or a codex
    /// cache that does not parse.
    #[schema(required = true)]
    pub(crate) fetch_status: Option<String>,
    /// Additive: true when this reading is distrusted, by
    /// either arm — a deep-slot stuck RateLimited that no status line reading
    /// has landed on since its streak began, or reading age past
    /// `stale_after_ms(interval)` (the stuck arm needs the live stores and is
    /// `false` single-shot). Readers dim it / show a "stuck" cue instead of
    /// treating it as current truth.
    pub(crate) stale: bool,
    /// `stale` as the 5h bell and the window push judge it, carried in-memory
    /// only: the same arms, except that a proxy copy's age arm reads when its
    /// chain windows were read
    /// ([`crate::profile_cache::ThirdPartyCopy::chain_read_at`]), so a stale
    /// display figure beside a fresh chain window silences neither alert.
    /// Never published: the published `stale` judges an OAuth reading by its 5h
    /// and 7d figures' read ([`crate::profile_json::oauth_chain_age`]), while
    /// the `fetched_at` beside it stamps the stalest figure
    /// ([`UsageInfo::oldest_read_at`]).
    #[serde(skip)]
    pub(crate) alert_stale: bool,
    /// ISO-8601 UTC stamp of when the published figures were last read, never
    /// younger than the stalest of them (OAuth: the body's stalest figure,
    /// [`UsageInfo::oldest_read_at`]; third-party: the cache write; codex:
    /// the body's `fetched_at`, or the cache write where that stamp is missing
    /// or in the future); `None` when there is no cache, a codex cache that
    /// does not parse, or an undated OAuth body.
    #[schema(required = true)]
    pub(crate) fetched_at: Option<String>,
    /// ISO-8601 UTC stamp of the next scheduled refresh; `None` when none is
    /// pending: a never-cached profile, a single-shot reading whose derived
    /// stamp is past, a spent account skipped under `refresh_spent_accounts`
    /// off, or a keyless proxy profile the third-party leg serves.
    #[schema(required = true)]
    pub(crate) next_refresh_at: Option<String>,
    pub(crate) auto_start: bool,
    /// Additive: this profile's slot in the interleaved
    /// auto-start queue, `None`/`null` when it holds none — the toggle is off,
    /// it never opted into `auto_start`, or it cannot open a window.
    /// `default` so a reader stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) auto_start_queue: Option<QueueEntry>,
    #[schema(required = true)]
    pub(crate) bell_threshold: Option<f64>,
    /// The chain-membership object (`position` / `threshold` / `armed`), `None`
    /// when not a chain member.
    #[schema(required = true)]
    pub(crate) fallback: Option<Fallback>,
    /// The 5h/7d usage rows: an OAuth account's own windows, or an api-key
    /// account's provider-derived ones. Empty when the cache behind them
    /// holds none.
    pub(crate) windows: Vec<Window>,
    /// The label of this profile's LONG window by PRESENCE (`7d`, else `30d`
    /// for a provider-marked monthly quota), carried in-memory only so the
    /// push sender reads it off the entry it is already pushing instead of
    /// re-reading the profile's cache every tick. Never published: the push
    /// needs the presence label even when the long window's row is lapsed and
    /// so absent from `windows`, which the published array cannot carry.
    #[serde(skip)]
    pub(crate) long_window_label: Option<&'static str>,
    /// The third-party availability object (`available`), `None` for OAuth
    /// accounts.
    #[schema(required = true)]
    pub(crate) third_party: Option<ThirdPartyAvailability>,
    /// Additive (fork): the account email this profile's login last
    /// authenticated as (the identity anchor's operator-readable half), so a
    /// reader can show WHICH account a profile holds. OAuth profiles only.
    #[serde(default)]
    pub(crate) account_email: Option<String>,
    /// Additive (fork), codex-only: when the stored codex login was last
    /// captured or adopted (file mtime). `null` on claude profiles.
    #[serde(default)]
    pub(crate) codex_snapshot_at: Option<String>,
    /// Additive (fork), codex-only: codex's own limiter verdict from the last
    /// poll — `"rate_limit_reached"`, or the older `primary`/`secondary`
    /// spelling. `null` on claude profiles and when no verdict is recorded.
    #[serde(default)]
    pub(crate) codex_rate_limit_reached: Option<String>,
    /// Additive (fork), codex-only: banked reset credits the account can spend
    /// to reopen a spent window early. `null` on claude profiles and until a
    /// poll has carried the count — a reader that finds null says nothing.
    #[serde(default)]
    pub(crate) codex_reset_credits: Option<i64>,
    /// Additive (fork), codex-only: when the account's paid plan period ends
    /// (RFC-3339), from the login's id_token. Published only while it lies in
    /// the future: the claim is a snapshot from the last mint, and a date
    /// already past means a renewal the token has not caught up with, not an
    /// expired plan. `null` on claude profiles, free plans, and past dates.
    #[serde(default)]
    pub(crate) codex_plan_until: Option<String>,
    /// Additive (fork), codex-only: `codex_plan_until` was ESTIMATED, not read.
    /// OpenAI re-checks the subscription only at a fresh login, so a renewed
    /// account's id_token keeps the old period while every refresh re-mints
    /// it. When that period has passed and the live poll still reports a paid
    /// plan, the period is rolled forward by its own length to the first end
    /// still ahead, and this is `true`. `false` when read as-is or null.
    #[serde(default)]
    pub(crate) codex_plan_until_estimated: bool,
    /// The usage-credit `spend` block as `{enabled, percent}` — `null` when
    /// the cached usage carries no `spend` block. `default` so a reader stays
    /// additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) spend: Option<CapBlock>,
    /// The legacy credit `extra_usage` block as `{enabled, percent}`
    /// (`percent` = its `utilization`) — `null` without the block.
    #[serde(default)]
    pub(crate) extra_usage: Option<CapBlock>,
    /// Derived (#93): either block is capped
    /// ([`crate::usage::UsageInfo::credit_capped`]). Never required: an older
    /// daemon's body lacks it, so a reader defaults it to `false`.
    #[serde(default)]
    pub(crate) credit_capped: bool,
    /// Additive (fork): the account's plan has no 5-hour limit (upstream's
    /// stored plan verdict, `UsageInfo::no_five_hour_limit`), so a reader can
    /// hide the 5h row and its threshold. Read from the same place the
    /// published auto-start queue slot is: the live store under a daemon,
    /// else the disk cache. `false` on codex and third-party rows. Never
    /// required: an older daemon's body lacks it.
    #[serde(default)]
    pub(crate) no_five_hour_limit: bool,
    /// Usable usage-limit resets. A Claude entry uses its grant inventory.
    /// A Codex entry uses the most recent count from the poll or credit list.
    /// Unknown on an older daemon or before the first read.
    #[serde(default)]
    pub(crate) limit_resets: Option<u32>,
    /// UTC timestamp of the reset count, independent of window freshness.
    #[serde(default)]
    pub(crate) limit_resets_read_at: Option<String>,
    /// Resets still held, including those temporarily unavailable.
    #[serde(default)]
    pub(crate) limit_resets_banked: Option<u32>,
    /// Earliest known expiry of a remaining reset, in UTC. An absent date
    /// makes no promise about how long an undated grant lasts.
    #[serde(default)]
    pub(crate) limit_reset_expires_at: Option<String>,
    /// Known Claude window(s) covered by that grant, e.g. "7d fable".
    #[serde(default)]
    pub(crate) limit_reset_scope: Option<String>,
    /// Last successful inventory lookup that supplied the expiry. A Codex
    /// count-only usage poll never refreshes a deadline.
    #[serde(default)]
    pub(crate) limit_reset_expiry_read_at: Option<String>,
    /// Opaque, profile-scoped account reference for validating a separate
    /// client's reset confirmation. Carries no credential or permission.
    #[serde(default)]
    pub(crate) limit_reset_owner: Option<String>,
    /// The account is user-disabled. Absence from `profiles[]` cannot say so:
    /// the active account is listed either way.
    /// Never required: an older daemon's body lacks it, so a reader defaults
    /// it to `false`.
    #[serde(default)]
    pub(crate) disabled: bool,
    /// Additive (schema stays 2): when the plan ends or renews, `null` when
    /// neither is known. Never required: an older daemon's body lacks it.
    #[serde(default)]
    pub(crate) plan_end: Option<PlanEndEntry>,
}

/// Display-only projection. No grant IDs, credit IDs, account identifiers
/// or provider-supplied titles are part of the public reset summary.
#[derive(Default)]
struct ResetSummary {
    usable: Option<u32>,
    banked: Option<u32>,
    read_at: Option<String>,
    expires_at: Option<String>,
    expiry_read_at: Option<String>,
    scope: Option<String>,
}

fn reset_deadline(raw: Option<&str>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw?)
        .ok()
        .map(|d| d.timestamp())
}

impl ResetSummary {
    fn claude(reading: Option<crate::usage::LimitResets>, now: u64) -> Self {
        let Some(r) = reading.filter(|r| r.credits.is_empty()) else {
            return Self::default();
        };
        let read_at = r.fetched_at.filter(|at| *at <= now).map(ms_to_iso);
        if r.grants.is_empty() {
            return Self {
                usable: Some(r.usable),
                banked: r.banked,
                read_at,
                ..Self::default()
            };
        }

        let mut usable = 0u32;
        let mut banked = 0u32;
        let mut earliest = None;
        let mut scope = None;
        for grant in r.grants.iter().filter(|g| g.resets_left() > 0) {
            let end = reset_deadline(grant.ends_at());
            if end.is_some_and(|at| at <= (now / 1000) as i64) {
                continue;
            }
            banked = banked.saturating_add(grant.resets_left());
            if grant.is_usable_now() && crate::usage::claude_reset::grant_id_is_sendable(&grant.id)
            {
                usable = usable.saturating_add(grant.resets_left());
            }
            if scope.is_none() && earliest.is_none()
                || end.is_some() && (earliest.is_none() || end < earliest)
            {
                earliest = end;
                let windows = grant.clears();
                scope = (!windows.is_empty()
                    && windows.iter().all(|w| {
                        matches!(
                            w.as_str(),
                            "five_hour"
                                | "seven_day"
                                | "seven_day_opus"
                                | "seven_day_sonnet"
                                | "seven_day_overage_included"
                        )
                    }))
                .then(|| crate::usage::claude_reset::windows_cell(windows));
            }
        }
        Self {
            usable: Some(usable),
            banked: Some(banked),
            expiry_read_at: earliest.and(read_at.clone()),
            read_at,
            expires_at: earliest.map(crate::usage::epoch_secs_to_iso),
            scope,
        }
    }

    /// The normal poll knows only the count. An older list may supply dates
    /// when its count agrees, but must never resurrect an already spent reset.
    fn codex(
        poll: Option<u32>,
        poll_at: Option<u64>,
        list: Option<crate::usage::LimitResets>,
        now: u64,
    ) -> Self {
        let mut result = Self {
            usable: poll,
            banked: poll,
            read_at: poll.and(poll_at).map(ms_to_iso),
            ..Self::default()
        };
        let Some(list) = list.filter(|r| r.grants.is_empty()) else {
            return result;
        };
        let Some(at) = list.fetched_at.filter(|at| *at <= now) else {
            return result;
        };
        let newer = poll.is_none() || poll_at.is_none_or(|stamp| at > stamp);
        if !newer && poll != Some(list.usable) {
            return result;
        }
        let mut count = 0u32;
        let mut expired_since_poll = 0u32;
        let mut earliest = None;
        for credit in list.credits.iter().filter(|c| c.is_available()) {
            if let Some(end) = reset_deadline(credit.expires_at.as_deref()) {
                if end <= (now / 1000) as i64 {
                    if poll_at.is_some_and(|t| end > (t / 1000) as i64) {
                        expired_since_poll = expired_since_poll.saturating_add(1);
                    }
                    continue;
                }
                earliest = Some(earliest.map_or(end, |old: i64| old.min(end)));
            }
            count = count.saturating_add(1);
        }
        if newer {
            result.usable = Some(count);
            result.banked = Some(count);
            result.read_at = Some(ms_to_iso(at));
        }
        if !newer && expired_since_poll > 0 {
            result.usable = poll.map(|n| n.saturating_sub(expired_since_poll));
            result.banked = result.usable;
        }
        if result.usable == Some(count) {
            result.expires_at = earliest.map(crate::usage::epoch_secs_to_iso);
            result.expiry_read_at = earliest.map(|_| ms_to_iso(at));
        }
        result
    }
}

/// The per-profile entries [`build_status`] publishes — typed, so a reader
/// (`clauth list`) derives its fields instead of re-spelling string keys. One
/// builder for both surfaces, so they cannot drift.
///
/// `include_disabled` gates whether a user-disabled account appears in the
/// `profiles` array at all — the daemon's own `status.json` feed always passes
/// `false` (hidden by default); the single-shot `clauth status --json --all`/
/// `--disabled` flag flips it to `true`.
pub(crate) fn build_profile_entries(
    config: &AppConfig,
    interval_ms: u64,
    live: Option<&LiveSignals>,
    include_disabled: bool,
    jobs: &crate::claude_jobs::JobTrees,
) -> Vec<ProfileEntry> {
    let now = now_ms();
    // Interleaved auto-start queue (`usage::auto_start_queue`), hoisted so the
    // membership and anchor are resolved once rather than per profile. All
    // three membership inputs — the switch-grade blocks, the canceled plan and
    // the stored plan verdict — and the anchor come from the same places the
    // scheduler's own election reads them, so the published slot cannot
    // disagree with the one being gated: a live daemon passes its in-memory
    // blocks, usage store and anchor through `LiveSignals`, and the daemonless
    // `status --json` re-derives each from disk — the `kick_block.json` caches
    // the scheduler writes through, the per-profile usage cache, and the
    // usage-history series. Every derivation is one pass per invocation, a
    // cost the per-tick daemon feed must not pay.
    let blocked = match live {
        Some(l) => l.queue_blocked.to_vec(),
        None => crate::usage::switch_grade_kick_blocked_from_cache(
            &config
                .profiles
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
            (now / 1000) as i64,
        ),
    };
    let queue_members = match live {
        Some(l) => crate::usage::auto_start_queue_members(
            config,
            &blocked,
            |n| crate::fallback::refuses_service_from_usage(n, l.usage),
            |n| {
                l.usage
                    .get(n.as_str())
                    .is_some_and(|i| i.no_five_hour_limit)
            },
        ),
        None => crate::usage::auto_start_queue_members(
            config,
            &blocked,
            |n| {
                config
                    .find(n)
                    .is_some_and(crate::profile_json::refuses_service_cached)
            },
            crate::usage::no_five_hour_limit_cached,
        ),
    };
    let queue_anchor = match live {
        Some(l) => l.queue_anchor,
        // The anchor replays every profile's history, never just the queue
        // members' — the same full list the scheduler's own seed and per-tick
        // gate derive from, so this published anchor cannot disagree with the
        // one the election is gating on.
        None => crate::usage::history_anchor(
            &config
                .profiles
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
        ),
    };
    let next_queue_open =
        crate::usage::next_queue_open_secs(queue_anchor, queue_members.len(), interval_ms)
            .and_then(|s| u64::try_from(s.saturating_mul(1000)).ok());
    // One registry read per pass, shared by every profile's live-session cell —
    // the same per-pass shape as the job snapshot, so the per-tick feed never
    // pays profiles × rows registry reads.
    let handed_off = crate::runtime::handed_off_live_members(jobs);
    config
        .profiles
        .iter()
        .filter(|p| include_disabled || !p.is_disabled() || config.is_active(&p.name))
        .map(|p| {
            let name = &p.name;
            // Every age below is judged at the cadence this account is read at.
            let interval_ms = crate::usage::usage_interval_ms(p, interval_ms);
            // Freshness reads each profile's OWN cache, through the one
            // selector every reader shares (`usage_cache_file` carries why).
            let mtime_ms = profile_cache_mtime_ms(name, usage_cache_file(p));

            // The OAuth disk body, loaded once and shared by the spent-skip
            // exemption, the freshness derivations and the age arm below —
            // all read the DISK cache, never the live store (a spent account
            // the scheduler dropped keeps its store entry, so the two can
            // disagree exactly on the exempted state).
            let oauth_usage = if p.usage_cache_is_third_party() {
                None
            } else {
                load_profile_cache::<UsageInfo>(name, USAGE_CACHE_FILE)
            };
            // The third-party copy, loaded once for the clocks, the
            // availability dot and the alerts' age arm below.
            let third_party_copy = if p.usage_cache_is_third_party() {
                crate::profile_cache::load_third_party_copy(name)
            } else {
                None
            };

            // The clocks the two derivations below read. A DATED OAuth body
            // dates off its own stamps (its stalest figure's read) — the same age contract
            // (`oauth_age`) every other surface reads — because a plan-only
            // cache rewrite (`apply_outcome`'s `plan_refresh` write, the
            // hourly `/profile` ride on a 429'd `/usage`) moves the mtime
            // without producing a new reading, and dating off it let that
            // rewrite re-age the account (R8, #74). An UNDATABLE body (a
            // plan-only cold fill, a pre-`fetched_at` cache) has no stamp to
            // trust, so the mtime is the only clock left (known-movable; the
            // account it describes carries no fetch to date), as does a
            // third-party cache: that file's only writer is a fetch outcome.
            // A proxy copy dates its file back to its stalest figure, so the
            // two clocks split there, the way the startup seed splits them:
            // its status reads its chain windows' date when it carries one,
            // and its next refresh the write instant it records. The status
            // clock is read as an age, `None` inside for a chain dated ahead
            // of the clock: undated, as the seed reads it.
            let (status_age_ms, next_clock_ms) = if p.usage_cache_is_third_party() {
                match (third_party_copy.as_ref(), mtime_ms) {
                    (Some(copy), Some(mtime)) => (
                        Some(
                            copy.chain_read_at
                                .map_or(Some(now.saturating_sub(mtime)), |chain| {
                                    now.checked_sub(chain)
                                }),
                        ),
                        Some(copy.written_ms(mtime, now)),
                    ),
                    _ => (mtime_ms.map(|at| Some(now.saturating_sub(at))), mtime_ms),
                }
            } else {
                let clock = match oauth_age(oauth_usage.as_ref(), now) {
                    OauthAge::Dated(_) => oauth_usage.as_ref().and_then(UsageInfo::oldest_read_at),
                    OauthAge::Absent | OauthAge::Undated => mtime_ms,
                };
                (clock.map(|at| Some(now.saturating_sub(at))), clock)
            };

            // fetch_status: the live stores when a daemon is running, else
            // derive it off `status_age_ms` (Fresh within one interval,
            // else Cached; an undated chain is never Fresh). A name in NEITHER
            // live store (a just-started daemon, the single-shot
            // `status --json`) falls back to that derivation rather than
            // reading as never-fetched; null = no cache at all.
            //
            // Both stores are consulted, OAuth first — the same precedence the
            // TUI's own merge applies, so the two surfaces can't disagree about
            // a hybrid. Reading `status` alone left every third-party outcome to
            // the mtime derivation, which can only ever say Fresh/Cached/null:
            // an `AuthExpired` session writes no cache and published `null`
            // (indistinguishable from never fetched), a 429 published a
            // freshness claim about a rejected poll, and an `AuthExpired` over a
            // stale cache published `Fresh` — a dead session reading as live,
            // which is the outcome this status exists to prevent.
            let derived_status = || {
                status_age_ms.map(|age| {
                    if age.is_some_and(|age| age < interval_ms) {
                        "Fresh"
                    } else {
                        "Cached"
                    }
                })
            };
            // Durable dead-credential verdict, consulted when no live store has
            // an answer. It outranks the mtime derivation because that
            // derivation can only ever say Fresh/Cached: without this, a warm
            // cache behind a session that will NEVER self-heal published
            // "Fresh" — a live measurement over a dead credential, on every
            // daemonless surface. Bound to the credential that produced it, so
            // a re-login retires it and a profile nothing ever fetched has none.
            let recorded_expired = || {
                crate::usage::dead_login_fingerprint(p)
                    .is_some_and(|fp| crate::profile_cache::auth_expired_matches(name, fp))
                    .then_some(fetch_status_str(FetchStatus::AuthExpired))
            };
            // A refused setup token outranks the live stores too: a stored pair
            // keeps the OAuth leg's `/usage` poll fresh, while every session a
            // switch starts runs on the refused token it installs ahead of the
            // pair. Only there: a hybrid's record is its key's, and its OAuth
            // leg's live status keeps the precedence above.
            let token_refused = crate::usage::dead_login_is_setup_token(p)
                .then(recorded_expired)
                .flatten();
            let fetch_status: Option<&'static str> = token_refused.or_else(|| match live {
                Some(sig) => sig
                    .status
                    .get(name.as_str())
                    .or_else(|| sig.third_party_status.get(name.as_str()))
                    .copied()
                    .map(fetch_status_str)
                    .or_else(recorded_expired)
                    .or_else(derived_status),
                None => recorded_expired().or_else(derived_status),
            });

            // next_refresh_at: the live countdown store, else the derived
            // clock + interval (also the fallback for names the live store
            // doesn't carry). A derived stamp already past (`now >= clock +
            // interval`) publishes None — the single-shot has no live
            // countdown to vouch for it, so an overdue stamp would read as
            // perpetually overdue (#74). Live-store stamps stay verbatim: a
            // daemon's own countdown is real.
            // A spent OAuth account under `refresh_spent_accounts` OFF has no
            // pending refresh — the scheduler blanks its live entry, so
            // `spent_skipped` guards the derivation too.
            //
            // Excluded on the cache selector, not `is_third_party`: the skip
            // this mirrors (`drop_spent_oauth`) blanks the OAUTH leg's map
            // alone, so an account the third-party leg also fetches keeps that
            // leg's countdown — a hybrid is spent on one leg and pending on the
            // other. That predicate also pins the constant below: the `&&`
            // reaches it only where `usage_cache_file` resolves to that file.
            let derived_next = || {
                next_clock_ms.and_then(|at| {
                    let stamp = at.saturating_add(interval_ms);
                    (stamp > now).then_some(stamp)
                })
            };
            let spent_skipped = !config.state.refresh_spent_accounts
                && oauth_usage
                    .as_ref()
                    .is_some_and(|u| windows_maxed(u, (now / 1000) as i64));
            // A proxy account no fetch leg admits (a keyless one fails the
            // third-party leg's credential test, and the OAuth leg never polls
            // a stored pair beside its record, readable or not) has no refresh
            // pending from the moment it left the last leg, whatever its
            // copy's clock or a countdown left from before says.
            let never_polled = !p.spends_oauth_chain() && !crate::usage::any_fetch_leg_admits(p);
            let next_refresh_ms: Option<u64> = if spent_skipped || never_polled {
                None
            } else {
                match live {
                    // A stood-down daemon runs no fetch, so its live stamps
                    // (re-derived from another instance's cache clocks) must
                    // not publish as a countdown this daemon will run — null,
                    // and never the derived form either, which would read as
                    // a scheduled refresh on the same evidence. The holder's
                    // arm is unchanged: its own countdown is real.
                    Some(sig) if !sig.fetches_here => None,
                    Some(sig) => selected_next_refresh(sig.next_refresh, p).or_else(derived_next),
                    None => derived_next(),
                }
            };

            // `stale` = the daemon distrusts this reading, by either arm:
            //
            // * a deep-slot stuck RateLimited (live status RateLimited AND the
            //   429 streak past the active cap) that no status line reading has
            //   landed on since its streak began: the daemon's own store says
            //   whether one has. OAuth-first with a third-party fallback: a
            //   member with no OAuth status entry is judged off its third-party
            //   status + streak — the same deep boundary the switch scans read,
            //   and no status line reading lands on that leg — so the published
            //   flag and the switch decision cannot drift for a third-party
            //   member either.
            // * cache AGE past `2 × max(interval, 5min) + interval` (#74): a
            //   figure that old is one nothing is maintaining, live scheduler
            //   or none. Keyed to the LIVE interval (a long interval is an
            //   operator's own chosen cadence, so the threshold scales with
            //   it), floored at 5min so a tight cadence never shortens the
            //   grace below what a degraded fetch can legally leave. The
            //   live-maxed exemption below is inherited via `spent_skipped`:
            //   a window pinned at the API's 100% cap cannot change by
            //   polling, so age distrusts nothing about it.
            // OAuth AGE goes through the one contract (`oauth_age` and
            // `oauth_chain_age`), so this feed's `stale`, the TUI cue and the
            // MCP payloads cannot answer differently about the same file. `fetch_status` and
            // `next_refresh_at` above are a separate question (the last fetch
            // OUTCOME, not the reading's age) and read the two clocks above.
            // A third-party age is its cache's mtime, which a proxy copy dates
            // to its stalest figure, so a shown age is never younger than that
            // figure; an OAuth one is its stalest figure's read too. The OAuth
            // age arm judges the 5h and 7d figures' read
            // (`oauth_chain_age`), so status line readings landing inside the
            // threshold keep the account current past its last fetch's age.
            // An OAuth body with no stamp or a future one is stale with no age
            // published: its figures stay visible, and nothing claims to date
            // them.
            let (age_source_ms, past_threshold) = if p.usage_cache_is_third_party() {
                (
                    mtime_ms,
                    mtime_ms.is_some_and(|at| now.saturating_sub(at) > stale_after_ms(interval_ms)),
                )
            } else {
                // The stamp publishes only when this feed trusts it: an undated
                // or future-stamped body carries no `fetched_at`.
                let at = match oauth_age(oauth_usage.as_ref(), now) {
                    OauthAge::Dated(_) => oauth_usage.as_ref().and_then(UsageInfo::oldest_read_at),
                    OauthAge::Absent | OauthAge::Undated => None,
                };
                (
                    at,
                    oauth_chain_age(oauth_usage.as_ref(), now).is_stale(
                        stale_after_ms(interval_ms),
                        oauth_usage.as_ref().is_some_and(publishes_a_live_window),
                    ),
                )
            };
            let age_stale = !spent_skipped && past_threshold;
            // The alerts judge a proxy copy by its chain windows, the figures
            // they ring on; every other profile by the same age as `stale`. A
            // chain dated ahead of the clock is undated, so stale, as an
            // undated OAuth body is.
            let alert_age_stale = match third_party_copy.as_ref().and_then(|c| c.chain_read_at) {
                Some(chain) => {
                    !spent_skipped
                        && now
                            .checked_sub(chain)
                            .is_none_or(|age| age > stale_after_ms(interval_ms))
                }
                None => age_stale,
            };
            let stuck = match live {
                Some(sig) => match sig.status.get(name.as_str()).copied() {
                    Some(s) => is_stuck_rate_limited(
                        s,
                        sig.streaks.get(name.as_str()).copied().unwrap_or(0),
                        sig.usage
                            .get(name.as_str())
                            .is_some_and(|u| u.tapped_in_streak),
                    ),
                    None => sig
                        .third_party_status
                        .get(name.as_str())
                        .copied()
                        .is_some_and(|s| {
                            is_stuck_rate_limited(
                                s,
                                sig.third_party_streaks
                                    .get(name.as_str())
                                    .copied()
                                    .unwrap_or(0),
                                false,
                            )
                        }),
                },
                None => false,
            };
            let stale = stuck || age_stale;
            let alert_stale = stuck || alert_age_stale;

            // Structured third-party balance isn't carried by ThirdPartyStats
            // (it lives in free-text `rows`); expose only the availability flag
            // for now — enough for a reader's red/green reachability dot.
            //
            // Same question the freshness above asks — where do this account's
            // figures live — so it takes the same predicate. Keyed on
            // `is_third_party` it published a null dot for every generic api-key
            // endpoint while `fetched_at` beside it dated that account's provider
            // cache: one object, two answers about the same file.
            let third_party = third_party_copy.map(|copy| ThirdPartyAvailability {
                available: copy.stats.is_available,
            });
            let (windows, long_window_label) = published_profile_windows_with_label(p);
            // The credit cap: the block the cache already loaded carries
            // (`oauth_usage`), published as `{enabled, percent}` — never a
            // dollar amount, and `percent` stays `null` when the wire sent
            // none. `credit_capped` is the feed's cap verdict.
            let spend = oauth_usage
                .as_ref()
                .and_then(|u| u.spend.as_ref())
                .map(|s| CapBlock {
                    enabled: s.enabled,
                    percent: s.percent,
                });
            let extra_usage = oauth_usage
                .as_ref()
                .and_then(|u| u.extra_usage.as_ref())
                .map(|e| CapBlock {
                    enabled: e.is_enabled,
                    percent: e.utilization,
                });
            let credit_capped = oauth_usage.as_ref().is_some_and(UsageInfo::credit_capped);
            // The plan verdict the queue membership above reads, from the same
            // source: the live store under a daemon, else the disk cache.
            let no_five_hour_limit = !p.usage_cache_is_third_party()
                && match live {
                    Some(l) => l
                        .usage
                        .get(name.as_str())
                        .is_some_and(|i| i.no_five_hour_limit),
                    None => oauth_usage.as_ref().map_or_else(
                        || crate::usage::no_five_hour_limit_cached(name),
                        |u| u.no_five_hour_limit,
                    ),
                };
            // One load for the count and its stamp: a second read could pair a
            // new count with an old date.
            let resets =
                ResetSummary::claude(crate::profile_cache::claude_limit_resets_reading(name), now);
            // A plan the entry's own disk body reads as canceled or refused
            // publishes no renewal.
            let plan_end = i64::try_from(now / 1000)
                .ok()
                .and_then(crate::format::local_day)
                .and_then(|today| {
                    p.plan_dates().end(
                        today,
                        crate::fallback::refuses_service_from_info(oauth_usage.as_ref()),
                    )
                })
                .map(PlanEndEntry::of);

            ProfileEntry {
                name: name.clone(),
                active: config.is_active(name),
                rolling_token: matches!(
                    crate::claude::sidecar_summary(name),
                    Some((crate::claude::SidecarKind::Rolling, _))
                ),
                provider: provider_label(p),
                base_url: p.base_url.clone(),
                tier: tier_label(p),
                harness: "claude".to_string(),
                has_live_session: crate::runtime::has_live_session_in(name, jobs, &handed_off),
                auth_status: auth_status_str(config, p, now as i64).to_string(),
                fetch_status: fetch_status.map(str::to_string),
                stale,
                alert_stale,
                fetched_at: age_source_ms.map(ms_to_iso),
                next_refresh_at: next_refresh_ms.map(ms_to_iso),
                auto_start: p.auto_start,
                auto_start_queue: queue_members
                    .iter()
                    .position(|n| n.as_str() == name.as_str())
                    .map(|i| QueueEntry {
                        position: i + 1,
                        next_open_at: next_queue_open.map(ms_to_iso),
                    }),
                bell_threshold: p.bell_threshold,
                fallback: fallback(config, p),
                windows,
                long_window_label,
                third_party,
                // Additive (fork, schema stays 1): the account email this profile's
                // login last authenticated as (identity-anchor email half, backfilled
                // by the /profile fetch). OAuth-only, matching the TUI's gate.
                account_email: p
                    .is_oauth()
                    .then(|| {
                        crate::profile_cache::load_profile_cache::<String>(
                            name,
                            crate::profile_cache::ACCOUNT_EMAIL_CACHE_FILE,
                        )
                    })
                    .flatten(),
                // The three codex-only keys are filled by `build_codex_entries`;
                // a claude entry publishes them as null, which is what every
                // reader already decodes them as.
                codex_snapshot_at: None,
                codex_rate_limit_reached: None,
                codex_reset_credits: None,
                codex_plan_until: None,
                codex_plan_until_estimated: false,
                spend,
                extra_usage,
                credit_capped,
                no_five_hour_limit,
                limit_resets: resets.usable,
                limit_resets_read_at: resets.read_at,
                limit_resets_banked: resets.banked,
                limit_reset_expires_at: resets.expires_at,
                limit_reset_scope: resets.scope,
                limit_reset_expiry_read_at: resets.expiry_read_at,
                limit_reset_owner: p
                    .is_oauth()
                    .then(|| {
                        let anchor = load_profile_cache::<crate::profile::AccountId>(
                            name,
                            crate::profile_cache::ACCOUNT_ID_CACHE_FILE,
                        );
                        crate::limit_reset::owner_ref(
                            crate::harness::Harness::Claude,
                            name,
                            anchor.as_deref(),
                        )
                    })
                    .flatten(),
                disabled: p.is_disabled(),
                plan_end,
            }
        })
        .collect()
}

/// The `fallback` block for a codex member (fork). Upstream leaves codex
/// entries with `fallback: None`; ccsbar renders the codex chain from these
/// marks — position, the line it rotates at, and which member is armed — so
/// the fork fills them from the codex roster.
///
/// Every member takes the DEFAULT threshold and no per-member knobs, because
/// that is exactly what the codex walk reads
/// (`fallback::snapshot_codex_chain`): publishing a per-member number the walk
/// ignores would be a figure describing nothing.
fn codex_fallback(
    codex: &crate::codex_profiles::CodexState,
    name: &ProfileName,
) -> Option<Fallback> {
    let pos = codex.fallback_chain().iter().position(|n| n == name)?;
    Some(Fallback {
        position: pos + 1,
        threshold: crate::fallback::DEFAULT_THRESHOLD,
        armed: codex.active_profile() == Some(name),
        last_resort: false,
        check_weekly: true,
        check_scoped: false,
        weekly_threshold: None,
    })
}

/// Mtime of `profiles/<name>/auth.json` — when the stored codex login was last
/// captured, adopted or rotated.
///
/// This is a CREDENTIAL age and must not be taken from the usage cache: clients
/// render it as "login captured 3d ago" BESIDE the usage freshness they already
/// show (`docs/ccsbar/DESIGN.md`), so sourcing both from the same poll would put
/// the same number on screen twice and call the older one a capture.
fn codex_store_mtime_ms(name: &ProfileName) -> Option<u64> {
    let store = crate::profile::profile_subpath(name, "auth.json").ok()?;
    let modified = std::fs::metadata(&store).ok()?.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// The codex half of `profiles[]`, appended after the claude entries.
///
/// Built from the caller's `codex-profiles.toml` read (one load per body, so
/// these `active` flags and the top-level `active_codex_profile` can never
/// disagree) plus the per-profile usage cache the codex leg writes, and
/// nothing else: a codex profile has no `Profile` record (the file split
/// leaves `profiles.toml` untouched), so every claude-only field is its
/// no-data form rather than a fabricated one. `fetches_here` is the claude
/// half's null rule: a stood-down daemon runs no codex poll, so its derived
/// stamp publishes as `null`, never a countdown it will not run. `tier`
/// carries the ChatGPT plan — the polled one, else the id_token's claim —
/// never a `Claude <tier>` label, which is what `tier_label` would produce.
pub(crate) fn build_codex_entries(
    codex: &crate::codex_profiles::CodexState,
    interval_ms: u64,
    fetches_here: bool,
) -> Vec<ProfileEntry> {
    let now = now_ms();
    let active = codex.active_profile();
    codex
        .profiles()
        .iter()
        .map(|name| {
            let cached: Option<UsageInfo> = load_profile_cache(name, USAGE_CACHE_FILE);
            // The LIVE plan (the last wham/usage poll), never the id_token
            // claim: only a live paid plan licenses rolling a stale period.
            let live_paid = cached
                .as_ref()
                .and_then(|u| u.plan.as_ref())
                .and_then(|p| p.codex_plan.as_deref())
                .is_some_and(|plan| !plan.eq_ignore_ascii_case("free"));
            let auth = crate::codex_auth::read_store_auth(name.as_str());
            let plan_end = auth.as_ref().and_then(|a| {
                codex_plan_until(
                    &a.id_token_plan_until()?,
                    a.id_token_plan_start().as_deref(),
                    live_paid,
                    crate::usage::now_ms(),
                )
            });
            #[cfg(test)]
            run_codex_entry_load_hook(name);
            let clock_ms = crate::usage::usage_cache_clock_of(name, cached.as_ref());
            let banked_resets = cached
                .as_ref()
                .and_then(|u| u.limit_resets.as_ref())
                .map(|r| r.usable);
            let resets = ResetSummary::codex(
                banked_resets,
                clock_ms,
                load_profile_cache(name, crate::profile_cache::LIMIT_RESETS_FILE),
                now,
            );
            ProfileEntry {
                name: name.clone(),
                active: active.is_some_and(|a| a == name),
                // Rolling tokens are a claude-side mechanism (a `session-token`
                // sidecar); codex holds one chain in one auth.json.
                rolling_token: false,
                provider: "openai".to_string(),
                base_url: None,
                tier: crate::codex_auth::plan_label(
                    name.as_str(),
                    cached
                        .as_ref()
                        .and_then(|u| u.plan.as_ref())
                        .and_then(|p| p.codex_plan.as_deref()),
                ),
                harness: "codex".to_string(),
                has_live_session: crate::runtime::has_live_marker(name),
                // `broken` is the server's terminal verdict on the chain
                // (`codex_auth::read_quarantine`), the codex twin of the claude
                // `auth_broken` grade; `expired` has no codex reading, since the
                // standby leg rotates on the access token's own clock.
                auth_status: if crate::codex_auth::read_quarantine(name.as_str()).is_some() {
                    "broken"
                } else if cached.is_some() {
                    "ok"
                } else {
                    "unknown"
                }
                .to_string(),
                fetch_status: clock_ms.map(|mt| {
                    if now.saturating_sub(mt) < interval_ms {
                        "Fresh"
                    } else {
                        "Cached"
                    }
                    .to_string()
                }),
                stale: false,
                alert_stale: false,
                fetched_at: clock_ms.map(ms_to_iso),
                // A stood-down daemon runs no codex poll: its stamp would be
                // the holder's cache clock, a countdown it does not run.
                next_refresh_at: clock_ms
                    .filter(|_| fetches_here)
                    .map(|mt| ms_to_iso(mt.saturating_add(interval_ms))),
                auto_start: false,
                // The interleaved auto-start queue elects claude members only.
                auto_start_queue: None,
                bell_threshold: None,
                fallback: codex_fallback(codex, name),
                windows: cached.as_ref().map(usage_windows).unwrap_or_default(),
                // Codex windows are always 5h/7d; the push reads its 7d label
                // directly (no monthly), so the presence label is never needed.
                long_window_label: None,
                third_party: None,
                // The fork's additive keys, codex side (docs/ccsbar/DESIGN.md).
                account_email: auth.as_ref().and_then(|a| a.id_token_email()),
                codex_snapshot_at: codex_store_mtime_ms(name).map(ms_to_iso),
                codex_rate_limit_reached: cached
                    .as_ref()
                    .and_then(|u| u.codex_limit_reached.clone()),
                // Kept for ccsbar (wire stability): upstream's `limit_resets`
                // count now carries the same reading, beside it.
                codex_reset_credits: resets.usable.map(i64::from),
                codex_plan_until: plan_end.as_ref().map(|(until, _)| until.clone()),
                codex_plan_until_estimated: plan_end.as_ref().is_some_and(|(_, est)| *est),
                // The credit cap is a claude-side reading (the `/usage` spend
                // and `extra_usage` blocks); a codex entry publishes its
                // no-data form rather than a fabricated one.
                spend: None,
                extra_usage: None,
                credit_capped: false,
                no_five_hour_limit: false,
                limit_resets: resets.usable,
                limit_resets_read_at: resets.read_at,
                limit_resets_banked: resets.banked,
                limit_reset_expires_at: resets.expires_at,
                limit_reset_scope: resets.scope,
                limit_reset_expiry_read_at: resets.expiry_read_at,
                limit_reset_owner: crate::limit_reset::owner_ref(
                    crate::harness::Harness::Codex,
                    name,
                    auth.as_ref().and_then(|a| a.account_id()),
                ),
                // The codex roster has no disabled state.
                disabled: false,
                // A ChatGPT plan's end is not read.
                plan_end: None,
            }
        })
        .collect()
}

/// The codex plan end to publish, and whether it was estimated
/// ([`ProfileEntry::codex_plan_until`], [`ProfileEntry::codex_plan_until_estimated`]).
/// A claimed end still ahead of `now_ms` is published as read. A claimed end
/// already past is rolled forward by the period's own length (whole calendar
/// months from `start` to `until`, so a monthly plan stays on its billing day)
/// to the first end ahead, but only while `live_paid`: the live poll proving
/// the plan still runs is what makes a past claim a missed renewal rather than
/// an ended plan. `None` otherwise. Pure, so the rule is tested.
pub(crate) fn codex_plan_until(
    until: &str,
    start: Option<&str>,
    live_paid: bool,
    now_ms: u64,
) -> Option<(String, bool)> {
    use chrono::{DateTime, Months};
    let end = DateTime::parse_from_rfc3339(until).ok()?;
    let now = i64::try_from(now_ms).ok()?;
    if end.timestamp_millis() > now {
        return Some((until.to_string(), false));
    }
    if !live_paid {
        return None;
    }
    let begin = DateTime::parse_from_rfc3339(start?).ok()?;
    let months = {
        use chrono::Datelike;
        let m = (end.year() - begin.year()) * 12 + end.month() as i32 - begin.month() as i32;
        u32::try_from(m).ok().filter(|m| (1..=12).contains(m))?
    };
    let mut next = end;
    // Bounded: a stale claim years old is not worth guessing from.
    for _ in 0..24 {
        next = next.checked_add_months(Months::new(months))?;
        if next.timestamp_millis() > now {
            return Some((next.to_rfc3339(), true));
        }
    }
    None
}

/// One landing to run right after a codex entry's cache load, keyed by account:
/// the moment a poll can land under a feed build, with no thread and no sleep.
#[cfg(test)]
type CodexEntryLoadHook = Box<dyn FnOnce(&ProfileName) + Send>;

#[cfg(test)]
static CODEX_ENTRY_LOAD_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, CodexEntryLoadHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) fn set_codex_entry_load_hook(name: &str, hook: CodexEntryLoadHook) {
    CODEX_ENTRY_LOAD_HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(name.to_string(), hook);
}

#[cfg(test)]
fn run_codex_entry_load_hook(name: &ProfileName) {
    let hook = CODEX_ENTRY_LOAD_HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(name.as_str());
    if let Some(hook) = hook {
        hook(name);
    }
}

/// The full `status.json` body. Field order is the published key order, and
/// each `Option` field emits a present key holding `null` when absent.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the status feed's wire shape: each bool is a published field whose serde key keeps its name"
)]
pub(crate) struct StatusBody {
    pub(crate) schema: u64,
    pub(crate) generated_at: String,
    #[schema(required = true)]
    pub(crate) active_profile: Option<String>,
    #[schema(required = true)]
    pub(crate) pending_switch: Option<String>,
    pub(crate) wrap_off: bool,
    /// Additive per-harness slots (decision 10): the top-level
    /// `active_profile` / `wrap_off` above stay the CLAUDE ones, so nothing
    /// that reads them today changes meaning. `default` so a reader stays
    /// additive-tolerant of an older writer.
    /// Ordered claude fallback-chain member names — the auto-switch order. The
    /// per-profile `fallback.position` carries the same order, but the flat list
    /// lets a menu bar render the chain without sorting every entry. Dropped by
    /// the UPS-18 merge and restored here: `codex_fallback_chain` below is its
    /// codex twin, and a body carrying only the twin renders an EMPTY claude
    /// chain in every client that reads it.
    #[serde(default)]
    #[schema(value_type = Vec<String>)]
    pub(crate) fallback_chain: Vec<ProfileName>,
    #[serde(default)]
    pub(crate) active_codex_profile: Option<String>,
    #[serde(default)]
    #[schema(value_type = Vec<String>)]
    pub(crate) codex_fallback_chain: Vec<ProfileName>,
    #[serde(default)]
    pub(crate) codex_wrap_off: bool,
    pub(crate) refresh_interval_ms: u64,
    /// The daemon that wrote this feed. A reader can tell an old daemon —
    /// one with no codex support at all — from a new one reporting an empty
    /// codex roster, which are otherwise byte-identical.
    #[serde(default)]
    pub(crate) clauth_version: String,
    /// Additive (fork, TECH-8; schema stays 1): the last completed switch, so a
    /// client can say what moved and why without tailing the log. ALWAYS emitted,
    /// null until the daemon executes its first switch — same rule as
    /// `last_error` below, so a reader can `has("last_switch")`. A
    /// `skip_serializing_if` here contradicts its own `required = true` and
    /// silently drops the key for every client on a freshly started daemon.
    #[serde(default)]
    #[schema(required = true)]
    pub(crate) last_switch: Option<PublishedSwitch>,
    /// Additive (fork, TECH-6): always present so a reader can `has("last_error")`;
    /// null until a drain records one.
    #[schema(required = true)]
    pub(crate) last_error: Option<PublishedError>,
    /// Additive (fork): the chain-wide weekly line, in percent.
    #[serde(default)]
    pub(crate) weekly_switch_threshold: f64,
    /// Additive (fork): the CODEX chain's own weekly line, which is a different
    /// number in a different file. `set_weekly_threshold` writes both, so they
    /// usually agree — but `codex-profiles.toml` is hand-editable, and a client
    /// that showed the claude number on a codex row would be reporting a line
    /// the codex walk does not use. It is also the ONLY line a codex member
    /// rotates on: the per-member `threshold` in a codex `fallback` block is the
    /// walk's default constant, identical for every member.
    #[serde(default)]
    pub(crate) codex_weekly_switch_threshold: f64,
    /// Additive (fork): whether the ACTIVE-side switch decision projects on burn
    /// rate instead of the static threshold — a client rendering "would switch at
    /// N%" has to know which rule produced the N.
    #[serde(default)]
    pub(crate) burn_aware: bool,
    /// Additive (fork): the daemon's own next-move forecast — the single source
    /// of truth for every "would switch to X" string a client prints. Carried as
    /// a `Value` because `forecast_json` reads better as three literals, but its
    /// SHAPE is fixed, so the schema names it rather than publishing an opaque
    /// object a client has to guess at. The two cannot drift: the schema-vs-body
    /// check (`status_schema_agrees_with_the_serialized_body`) walks into this
    /// object and fails on any key the declared type does not carry.
    #[serde(default)]
    #[schema(value_type = Option<PublishedForecast>)]
    pub(crate) forecast: Option<serde_json::Value>,
    /// Additive (fork): codex's shared app-server daemon still holds a login the
    /// operator switched away from (`crate::codex_daemon`), so running and
    /// resumed codex tasks keep spending the previous account until it
    /// restarts. Always emitted, null when there is no such daemon.
    #[schema(required = true)]
    pub(crate) codex_app_server_stale: Option<PublishedStaleDaemon>,
    /// Additive: the managed shunt gateway, the object `GET /api/v1/gateway`
    /// serves. `default` so a reader stays additive-tolerant of an older
    /// writer.
    #[serde(default)]
    pub(crate) gateway: Option<GatewaySlot>,
    /// Additive: the managed proxies, one object per registry row, the array
    /// `GET /api/v1/proxies` serves. `default` so a reader stays
    /// additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) proxies: Vec<ProxySlot>,
    /// Additive: the lease holder's tps cache figures and `peaks`, plus
    /// `age_secs` ([`TpsSlot`] names every field it carries; the cache's day
    /// sums and producer state stay out). `None` = no producer cache.
    /// `default` so a reader stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) tps: Option<TpsSlot>,
    /// Additive (#93): the model families Claude Code bills against usage
    /// credits, `["fable", …]` from
    /// [`crate::claude_json::credit_billed_families`]. `default` so a reader
    /// stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) credit_billed_families: Vec<String>,
    /// Additive: whether the WRITER's own executable changed since it started,
    /// replaced or removed, the verdict its plugin heal stands down on
    /// ([`crate::plugin_host::self_exe_change`]), so a same-version rebuild
    /// counts. Only a fresh daemon's value says anything about the daemon.
    /// `default` so a reader stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) binary_replaced: bool,
    /// Additive: the removed subset of `binary_replaced`, set only beside a
    /// `true` `binary_replaced` when nothing sits at the writer's executable
    /// path any more, so a reader that predates it still sees the change.
    /// `default` so a reader stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) binary_removed: bool,
    /// Additive: where the writer's `--listen` API serves ([`ListenSlot`]),
    /// `null` from any writer but a daemon serving one. `default` so a reader
    /// stays additive-tolerant of an older writer.
    #[serde(default)]
    pub(crate) listen: Option<ListenSlot>,
    pub(crate) profiles: Vec<ProfileEntry>,
}

/// A codex app-server daemon started before the operator's login last moved.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct PublishedStaleDaemon {
    /// When the daemon started, i.e. when it read the login it still holds.
    pub(crate) started_at: String,
}

/// The published shape of `forecast` — what `forecast_json` always builds.
/// Declared for the schema; the body itself is serialized from the `Value`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct PublishedForecast {
    /// `"switch"` (with `to`), `"off"` (wrap-off would halt every account), or
    /// `"none"` (nothing viable / no chain).
    pub(crate) action: String,
    /// The member the walk would move to; null for `off` and `none`.
    #[schema(required = true)]
    pub(crate) to: Option<String>,
}

/// The last completed switch as PUBLISHED (fork, TECH-8) — distinct from
/// `daemon::LastSwitch`, which is the in-memory event this renders.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct PublishedSwitch {
    #[schema(required = true)]
    pub(crate) from: Option<String>,
    #[schema(required = true)]
    pub(crate) to: Option<String>,
    pub(crate) at: String,
    pub(crate) trigger: String,
}

/// The last error the daemon drained as PUBLISHED (fork, TECH-6).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct PublishedError {
    pub(crate) at: String,
    pub(crate) message: String,
}

/// The status feed's tps slot: the producer's cache figures and `peaks`, plus
/// the cache's age in whole seconds. Every field is named here, so a cache
/// field (day sums, producer-only state) reaches the feed only by being added.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct TpsSlot {
    pub(crate) version: u16,
    pub(crate) generated_at: String,
    pub(crate) total: crate::tps::Figures,
    pub(crate) accounts: BTreeMap<String, crate::tps::Figures>,
    pub(crate) sessions: BTreeMap<String, TpsSession>,
    pub(crate) age_secs: u64,
    /// Additive: the cache's `peaks` republished as is.
    pub(crate) peaks: crate::tps::Peaks,
}

/// One session's figures in the tps slot. Flattened-out (no serde flatten) so
/// the schema derives cleanly while the wire shape stays `{account, live, m5,
/// h1}` — identical to the cache's [`crate::tps::SessionFigures`].
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub(crate) struct TpsSession {
    pub(crate) account: Option<String>,
    pub(crate) live: crate::tps::Figure,
    pub(crate) m5: crate::tps::Figure,
    pub(crate) h1: crate::tps::Figure,
}

/// The cache's figures and `peaks`, plus `age_secs`; `None` when no cache
/// exists or it does not parse. A cache older than
/// [`crate::tps::STALE_AFTER_MS`] still republishes here — the feed is a fact,
/// not a liveness gate (that gate is `which --json`'s).
fn tps_slot() -> Option<TpsSlot> {
    let snap = crate::tps::load_cache()?;
    let age_ms = snap.age_ms(now_ms())?;
    let sessions = snap
        .sessions
        .into_iter()
        .map(|(sid, s)| {
            (
                sid,
                TpsSession {
                    account: s.account,
                    live: s.figures.live,
                    m5: s.figures.m5,
                    h1: s.figures.h1,
                },
            )
        })
        .collect();
    Some(TpsSlot {
        version: snap.version,
        generated_at: snap.generated_at,
        total: snap.total,
        accounts: snap.accounts,
        sessions,
        age_secs: age_ms / 1000,
        peaks: snap.peaks,
    })
}

/// Build the full `status.json` body. `interval_ms` is the live refresh interval
/// (daemon) or `config.state.refresh_interval_ms` (single-shot). `live` carries
/// the scheduler's in-memory freshness/countdown stores when a daemon is running.
pub(crate) fn build_status(
    config: &AppConfig,
    interval_ms: u64,
    live: Option<&LiveSignals>,
    include_disabled: bool,
) -> StatusBody {
    build_status_with_codex(config, interval_ms, live, include_disabled).0
}

/// [`build_status`] that also hands back the codex state it read, so the one
/// daemon tick that publishes the body, judges its pushes and names the
/// roster's unaddressable accounts reads the roster once rather than three
/// times (two reads can disagree mid-tick). `None` when the read failed: the
/// body still publishes an empty codex roster, but the caller must not forget
/// codex names on a guess that tick.
pub(crate) fn build_status_with_codex(
    config: &AppConfig,
    interval_ms: u64,
    live: Option<&LiveSignals>,
    include_disabled: bool,
) -> (StatusBody, Option<crate::codex_profiles::CodexState>) {
    build_status_impl(config, interval_ms, live, include_disabled, true)
}

/// [`build_status_with_codex`] for a body that carries its writer's own stamp
/// (`own_stamp`) or a daemon's backdated one. The daemonless republish passes
/// `false`: its stamp vouches for a daemon, not for this process, so it carries
/// neither the tps slot (it would freeze a `tps.age_secs ~0` over a stale
/// stamp, and the slot is the daemon's to republish) nor a `true`
/// `binary_replaced` or `binary_removed` (this process's verdict would read as
/// the daemon's).
pub(crate) fn build_status_impl(
    config: &AppConfig,
    interval_ms: u64,
    live: Option<&LiveSignals>,
    include_disabled: bool,
    own_stamp: bool,
) -> (StatusBody, Option<crate::codex_profiles::CodexState>) {
    let mut profiles = build_profile_entries(
        config,
        interval_ms,
        live,
        include_disabled,
        &crate::claude_jobs::job_trees(),
    );
    // One read feeds both the entries and the slots below, so a load error
    // publishes an empty roster AND empty slots rather than a body whose two
    // halves describe different files.
    let codex = crate::codex_profiles::CodexState::load().ok();
    let fallback = crate::codex_profiles::CodexState::default();
    let body_codex = codex.as_ref().unwrap_or(&fallback);
    // Appended, never interleaved: a reader that predates codex takes the
    // prefix it always took. A single-shot or daemonless writer (`live: None`)
    // keeps the derived stamp: it vouches for no poll of its own either way.
    profiles.extend(build_codex_entries(
        body_codex,
        interval_ms,
        live.is_none_or(|sig| sig.fetches_here),
    ));
    // Stamped after the entries build (each entry reads its own clock) so
    // `generated_at` never precedes the instant a per-entry verdict was judged at.
    let now = now_ms();
    let exe_change = if own_stamp {
        crate::plugin_host::self_exe_change()
    } else {
        None
    };

    let body = StatusBody {
        schema: SCHEMA_VERSION,
        generated_at: ms_to_iso(now),
        active_profile: config.state.active_profile.as_deref().map(str::to_string),
        pending_switch: live.and_then(|s| s.pending_switch).map(str::to_string),
        wrap_off: config.state.switch_off_when_spent,
        fallback_chain: config.state.fallback_chain.clone(),
        active_codex_profile: body_codex.active_profile().map(|n| n.as_str().to_string()),
        codex_fallback_chain: body_codex.fallback_chain().to_vec(),
        codex_wrap_off: body_codex.switch_off_when_spent(),
        refresh_interval_ms: interval_ms,
        clauth_version: env!("CARGO_PKG_VERSION").to_string(),
        last_switch: live.and_then(|s| s.last_switch).map(|ls| PublishedSwitch {
            from: ls.from.as_ref().map(|n| n.as_str().to_string()),
            // `to` is None for a wrap-off, which the wire has always
            // rendered as the null it is.
            to: ls.to.as_ref().map(|n| n.as_str().to_string()),
            at: ms_to_iso(ls.at_ms),
            trigger: ls.trigger.to_string(),
        }),
        last_error: live
            .and_then(|s| s.last_error)
            .map(|(at, message)| PublishedError {
                at: ms_to_iso(at),
                message: message.to_string(),
            }),
        weekly_switch_threshold: config.state.weekly_switch_threshold_pct(),
        codex_weekly_switch_threshold: body_codex.weekly_switch_threshold_pct(),
        burn_aware: config.state.burn_aware_switching,
        forecast: Some(forecast_json(config)),
        codex_app_server_stale: crate::codex_daemon::operator_home()
            .and_then(|home| crate::codex_daemon::stale_since_at(&home))
            .map(|started| PublishedStaleDaemon {
                started_at: ms_to_iso(
                    started
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |t| t.as_millis() as u64),
                ),
            }),
        gateway: Some(slot_or_record(live.and_then(|s| s.gateway))),
        proxies: super::proxies::entries(live.and_then(|s| s.proxies)),
        tps: if own_stamp { tps_slot() } else { None },
        credit_billed_families: crate::claude_json::credit_billed_families(),
        binary_replaced: exe_change.is_some(),
        binary_removed: exe_change == Some(crate::plugin_host::ExeChange::Removed),
        listen: live.and_then(|s| s.listen).cloned(),
        profiles,
    };
    (body, codex)
}

#[cfg(test)]
#[path = "../../tests/inline/daemon_status_json.rs"]
mod tests;

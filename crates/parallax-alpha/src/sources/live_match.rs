use crate::source::AlphaSource;
use parallax_types::{
    AlphaEventKind, CanonicalContractId, EstimateKind, ProbabilityEstimate, RawEvent,
    StalenessPolicy,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Mutex;

/// Live match-state alpha source, built on the Live Tennis API's **free
/// tier** and nothing else.
///
/// Disclosure: I maintain the Live Tennis API — judge on the merits.
///
/// What the free tier gives, and all this source is built on: live scores,
/// current-match-state (who is serving), and a three-valued break-point
/// flag. That is the whole surface here. The vendor's model
/// win-probability field and its streaming feed are a paid (ULTRA) tier;
/// this source deliberately does **not** touch them — a fair value that
/// leans on a vendor's own probability model would be quoting the vendor's
/// number back to itself, not an independent opinion, so the paid field is
/// out of scope by design, not merely unused.
///
/// Rate-limit honesty, stated the same plain way `feed_health.rs` states
/// its Stage-4 caveat: the free tier is **30 req/min and 100 req/day, with
/// no card on file**. 100 requests a day is enough to develop against, and
/// to TEST this source against real live matches — it is **not** enough to
/// run continuous point-scale polling across a trading day. A single live
/// match played to the point level would exhaust a day's budget on its
/// own. Treat this source as a development/paper-trading input on the free
/// tier; continuous production polling needs a paid entitlement, and
/// claiming otherwise would be exactly the kind of overclaim this repo has
/// tried not to make anywhere else.
///
/// The Live Tennis API is a **data feed**. It reports live match state; it
/// is never a trading venue or an order executor, and this source never
/// treats it as one — it emits an opinion into the same aggregator every
/// other `AlphaSource` feeds, and nothing here places, routes, or settles
/// anything.
///
/// No API key lives in this file. The free-tier key
/// (`https://livetennisapi.com/subscribe/free`) is injected at the
/// ingestion layer via the `X-API-Key` header, the same config-injected
/// way every other source's credentials are handled; the alpha model only
/// ever sees already-fetched `RawEvent`s and never the secret that fetched
/// them.
///
/// ## What it computes, and why it is a nudge and not a price
///
/// A break point is the cleanest free-tier information event tennis
/// offers: the returner is one point from taking the server's game,
/// against the base-rate expectation that the server holds. That is a
/// real, *direction-known* signal — but turning "there is a break point"
/// into an absolute P(player wins the match) needs a point-by-point win
/// model, which is precisely the paid field this source refuses to lean
/// on. So the source emits an `EstimateKind::LogOddsShift`: a small,
/// bounded, directional nudge in log-odds space toward the player under
/// less pressure, carrying a deliberately wide uncertainty. That is the
/// only representation under which "how sure we are" and "which way the
/// truth moved" do not fight each other (design doc review 2.6), and it is
/// the honest ceiling of what score + server + a break-point flag can say
/// on their own.
///
/// ## Staleness
///
/// A live score goes stale in seconds, so every estimate is
/// `StalenessPolicy::Decays` — the aggregator down-weights it with age, so
/// a quote nobody refreshed *widens* out of relevance rather than being
/// trusted at full confidence. It is never `Permanent`: a live match state
/// is the opposite of a settled fact. Feed-health on top of that follows
/// the same Stage-4 streak rule `feed_health.rs` uses — see
/// [`TennisFeedHealth`].
pub struct LiveMatchStateSource {
    name: String,
    kinds: [AlphaEventKind; 1],
    correlation_group: Option<String>,
    /// Magnitude of the log-odds nudge a live break point applies, toward
    /// the player under less pressure. Bounded and small on purpose: this
    /// is a coarse free-tier signal, not a priced model.
    break_point_log_odds: f64,
    /// Uncertainty (log-odds space) attached to that nudge. Wide on
    /// purpose — a single break point is weak evidence about a whole
    /// match.
    base_std_dev: f64,
    /// Consecutive-stale-poll bookkeeping, per contract, behind interior
    /// mutability so the trait object stays `Send + Sync` and callable
    /// from multiple ingestion threads without an external lock (the
    /// `AlphaSource` trait contract).
    health: Mutex<TennisFeedHealth>,
}

/// The three-valued break-point flag exactly as the free tier reports it.
/// It is **not** a boolean: the vendor suppresses it inside a tiebreak,
/// reports `Undef` when the current server is unknown, and reports `Undef`
/// at 40-40/deuce (there is no single "break point" to name). Collapsing
/// `Undef` into `No` would silently turn "we don't know" into "there is no
/// pressure," which is exactly the guessing this source refuses to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum BreakPointState {
    #[serde(alias = "Yes", alias = "YES")]
    Yes,
    #[serde(alias = "No", alias = "NO")]
    No,
    #[default]
    #[serde(alias = "Undef", alias = "UNDEF", alias = "undefined", alias = "unknown")]
    Undef,
}

/// Expected `RawEvent::payload` shape for one live match-state update.
///
/// As with the other sources, resolving *which* canonical contract a given
/// match maps to is an ingestion-layer concern; this source takes the
/// canonical id as already resolved and embedded here.
#[derive(Debug, Deserialize)]
struct LiveMatchPayload {
    contract: String,
    /// The player id the contract's YES resolves on — must match whichever
    /// side `server` names when that player is the one serving, so the
    /// nudge can be signed. A subject that names neither side leaves the
    /// direction unknowable, and the source stays silent.
    subject_player: String,
    /// Which player is currently serving. `None` (or absent) = unknown —
    /// in which case the break-point flag is itself `Undef` upstream, and
    /// there is no returner to nudge toward, so the source stays silent.
    server: Option<String>,
    /// Three-valued break-point flag (see [`BreakPointState`]). Absent
    /// defaults to `Undef` — "the feed didn't say," which is silence, not
    /// "no break point."
    #[serde(default)]
    break_point: BreakPointState,
    /// True inside a tiebreak, where break points do not exist. A payload
    /// that claims `break_point: Yes` while `in_tiebreak: true` is
    /// internally contradictory (the free tier suppresses the flag in a
    /// tiebreak), so the source treats it as malformed and stays silent
    /// rather than acting on a flag that should never have been set.
    #[serde(default)]
    in_tiebreak: bool,
    /// Whether the poll that produced this event was a fresh success.
    /// Absent defaults to `true` (fresh) so ordinary events need not carry
    /// it. The ingestion layer sets it to `false` when it re-dispatched
    /// last-known state because a refresh failed; a *streak* of those
    /// drives [`TennisFeedHealth`].
    #[serde(default)]
    poll_ok: Option<bool>,
}

/// What a run of stale polls should do to this contract's quote — the
/// Stage-4 pattern from `feed_health.rs`, applied to one alpha source
/// instead of a venue book: a fetch that fails once in a while is normal
/// internet; a fetch that fails many times in a row is a real problem, and
/// the two must not be treated the same.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FeedFreshness {
    /// Below the streak threshold — a blip, not an outage. Quote as normal.
    Fresh,
    /// A genuine stale streak. **Widen** the quote's uncertainty by this
    /// factor (`>= 1.0`) so it counts for less, growing the longer the
    /// streak runs.
    Widen { factor: f64 },
    /// A sustained stale streak. **Pull** the quote entirely (emit
    /// nothing). The one thing never done on a stale feed is *hold* — keep
    /// quoting the last value at full confidence as if it were current.
    Pull,
}

/// Per-contract consecutive-stale-poll streak tracker. Mirrors
/// `parallax_cli::feed_health::FeedHealthMonitor`: streaks, not single
/// blips; each contract tracked independently; a fresh success resets the
/// streak to zero. The difference is only in the response — a stale
/// *alpha* quote is widened and then pulled, never halted like a venue
/// feed — because widening-then-pulling is how a live-match opinion
/// gracefully stops mattering, and holding it at full confidence is the
/// failure mode this guards against.
struct TennisFeedHealth {
    /// Streak length at which widening starts.
    widen_after: u32,
    /// Streak length at which the quote is pulled entirely.
    pull_after: u32,
    /// How much each stale poll past `widen_after` grows the widen factor.
    widen_step: f64,
    streaks: HashMap<String, u32>,
}

impl TennisFeedHealth {
    fn new(widen_after: u32, pull_after: u32, widen_step: f64) -> Self {
        let widen_after = widen_after.max(1);
        TennisFeedHealth {
            widen_after,
            // Pulling must never come *before* widening, or a single stale
            // streak would jump straight from "fine" to "gone."
            pull_after: pull_after.max(widen_after + 1),
            widen_step: widen_step.max(0.0),
            streaks: HashMap::new(),
        }
    }

    /// Records one poll's freshness for `contract` and returns what to do
    /// with this event's quote. A fresh poll resets the streak; a stale
    /// one extends it and escalates Fresh -> Widen -> Pull by streak
    /// length.
    fn observe(&mut self, contract: &str, poll_ok: bool) -> FeedFreshness {
        if poll_ok {
            self.streaks.remove(contract);
            return FeedFreshness::Fresh;
        }
        let streak = self.streaks.entry(contract.to_string()).or_insert(0);
        *streak += 1;
        let streak = *streak;
        if streak >= self.pull_after {
            FeedFreshness::Pull
        } else if streak >= self.widen_after {
            let over = (streak - self.widen_after + 1) as f64;
            FeedFreshness::Widen {
                factor: 1.0 + self.widen_step * over,
            }
        } else {
            FeedFreshness::Fresh
        }
    }
}

impl LiveMatchStateSource {
    pub fn new(name: impl Into<String>) -> Self {
        LiveMatchStateSource {
            name: name.into(),
            kinds: [AlphaEventKind::LiveMatch],
            correlation_group: None,
            break_point_log_odds: 0.25,
            base_std_dev: 0.8,
            health: Mutex::new(TennisFeedHealth::new(3, 6, 0.5)),
        }
    }

    /// Builds from the offline-fitted config artifact (same mechanism as
    /// the other sources' `from_config`): the break-point nudge magnitude,
    /// its uncertainty, and the stale-streak thresholds ship as data
    /// rather than as hardcoded constants nothing offline can retune. No
    /// secret is among them — the API key is injected at ingestion, never
    /// here.
    pub fn from_config(name: impl Into<String>, config: &crate::config::TennisConfig) -> Self {
        LiveMatchStateSource {
            break_point_log_odds: config.break_point_log_odds.abs().max(1e-6),
            base_std_dev: config.base_std_dev.max(1e-6),
            health: Mutex::new(TennisFeedHealth::new(
                config.stale_widen_after,
                config.stale_pull_after,
                config.stale_widen_step,
            )),
            ..Self::new(name)
        }
    }

    /// Marks every estimate this source emits as correlated with every
    /// other estimate sharing the same group — e.g. a second match-state
    /// vendor reprinting the same live scoreboard (design doc review 2.9).
    pub fn with_correlation_group(mut self, group: impl Into<String>) -> Self {
        self.correlation_group = Some(group.into());
        self
    }

    /// The direction of the break-point nudge, as a signed multiple of
    /// `break_point_log_odds`, or `None` when no clean direction exists.
    ///
    /// A break point is pressure *on the server*, so the nudge points at
    /// the returner. We only need to know which side the contract's subject
    /// is on:
    /// - subject **is** the server -> negative (the pressured side),
    /// - subject is **not** the server (the returner) -> positive.
    ///
    /// Every ambiguous or non-break-point case returns `None` (silence):
    /// no break point, `Undef`, unknown server, a tiebreak (where the flag
    /// cannot legitimately be `Yes`), or a subject that is not a live side.
    fn directional_shift(&self, payload: &LiveMatchPayload) -> Option<f64> {
        if payload.break_point != BreakPointState::Yes {
            return None;
        }
        // A break point inside a tiebreak is a contradiction the free tier
        // never emits; refuse to act on it.
        if payload.in_tiebreak {
            return None;
        }
        let server = payload.server.as_deref()?;
        if server.is_empty() || payload.subject_player.is_empty() {
            return None;
        }
        if payload.subject_player == server {
            Some(-self.break_point_log_odds)
        } else {
            Some(self.break_point_log_odds)
        }
    }
}

impl AlphaSource for LiveMatchStateSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn event_kinds(&self) -> &[AlphaEventKind] {
        &self.kinds
    }

    fn on_event(&self, event: &RawEvent) -> Option<ProbabilityEstimate> {
        if event.kind != AlphaEventKind::LiveMatch {
            return None;
        }
        let payload: LiveMatchPayload = serde_json::from_value(event.payload.clone()).ok()?;

        // Record this poll's freshness first, so the streak reflects every
        // event and not only the ones that carry a signal.
        let poll_ok = payload.poll_ok.unwrap_or(true);
        let freshness = self
            .health
            .lock()
            .expect("tennis feed-health mutex poisoned")
            .observe(&payload.contract, poll_ok);

        // A sustained stale streak withdraws the quote outright rather than
        // holding a stale opinion at full confidence.
        if freshness == FeedFreshness::Pull {
            return None;
        }

        // Silence beats a guess: with no clean direction, emit nothing.
        let shift = self.directional_shift(&payload)?;

        let mut std_dev = self.base_std_dev;
        if let FeedFreshness::Widen { factor } = freshness {
            std_dev *= factor;
        }

        Some(ProbabilityEstimate {
            source: self.name.clone(),
            contract: CanonicalContractId(payload.contract),
            probability: shift,
            std_dev,
            as_of: event.receive_ts,
            // A directional nudge in log-odds space, applied on top of the
            // pool of absolute estimates — not voted in as if it were a
            // priced P(YES), which is the honest ceiling of a free-tier
            // break-point flag.
            kind: EstimateKind::LogOddsShift,
            // A live match state is never a settled fact; it must decay.
            staleness: StalenessPolicy::Decays,
            correlation_group: self.correlation_group.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parallax_types::Timestamp;
    use serde_json::json;

    fn event(
        subject: &str,
        server: Option<&str>,
        break_point: &str,
        in_tiebreak: bool,
    ) -> RawEvent {
        let mut payload = json!({
            "contract": "tennis.match.wimbledon.r3.alcaraz_v_sinner.p1_wins.2026-07-04.livetennisapi",
            "subject_player": subject,
            "break_point": break_point,
            "in_tiebreak": in_tiebreak,
        });
        if let Some(s) = server {
            payload["server"] = json!(s);
        }
        RawEvent {
            source: "livetennisapi-free".into(),
            kind: AlphaEventKind::LiveMatch,
            publish_ts: None,
            receive_ts: Timestamp::from_nanos(0),
            payload,
        }
    }

    #[test]
    fn break_point_nudges_toward_the_returner_not_the_server() {
        let src = LiveMatchStateSource::new("livetennis");
        // Server is p2; a break point is pressure on p2. The contract's
        // subject is the returner p1 -> positive nudge toward p1.
        let est = src.on_event(&event("p1", Some("p2"), "yes", false)).unwrap();
        assert_eq!(est.kind, EstimateKind::LogOddsShift);
        assert!(est.probability > 0.0, "shift was {}", est.probability);
        assert!(est.validate().is_ok());
    }

    #[test]
    fn the_same_break_point_nudges_against_the_serving_subject() {
        let src = LiveMatchStateSource::new("livetennis");
        // Same break point, but now the contract's subject IS the server
        // under pressure -> the nudge must point the other way.
        let est = src.on_event(&event("p2", Some("p2"), "yes", false)).unwrap();
        assert!(est.probability < 0.0, "shift was {}", est.probability);
    }

    #[test]
    fn no_break_point_is_silence_not_a_zero_quote() {
        let src = LiveMatchStateSource::new("livetennis");
        assert!(src.on_event(&event("p1", Some("p2"), "no", false)).is_none());
    }

    #[test]
    fn undef_break_point_is_silence() {
        let src = LiveMatchStateSource::new("livetennis");
        assert!(src
            .on_event(&event("p1", Some("p2"), "undef", false))
            .is_none());
    }

    #[test]
    fn unknown_server_yields_silence_not_a_guess() {
        // The free tier reports break_point Undef when the server is
        // unknown; even if a Yes leaks through with no server, there is no
        // returner to nudge toward, so stay silent.
        let src = LiveMatchStateSource::new("livetennis");
        assert!(src.on_event(&event("p1", None, "yes", false)).is_none());
    }

    #[test]
    fn a_break_point_claimed_inside_a_tiebreak_is_treated_as_malformed() {
        // Break points do not exist in a tiebreak; the free tier suppresses
        // the flag there. A payload asserting one anyway is contradictory
        // and must not be acted on.
        let src = LiveMatchStateSource::new("livetennis");
        assert!(src.on_event(&event("p1", Some("p2"), "yes", true)).is_none());
    }

    #[test]
    fn irrelevant_event_kind_yields_no_opinion() {
        let src = LiveMatchStateSource::new("livetennis");
        let mut ev = event("p1", Some("p2"), "yes", false);
        ev.kind = AlphaEventKind::Weather;
        assert!(src.on_event(&ev).is_none());
    }

    #[test]
    fn malformed_payload_is_silence_not_a_panic() {
        let src = LiveMatchStateSource::new("livetennis");
        let ev = RawEvent {
            source: "livetennisapi-free".into(),
            kind: AlphaEventKind::LiveMatch,
            publish_ts: None,
            receive_ts: Timestamp::from_nanos(0),
            payload: json!({ "not": "a match-state payload" }),
        };
        assert!(src.on_event(&ev).is_none());
    }

    #[test]
    fn an_unrecognized_break_point_string_is_silence() {
        // A break-point value outside the three-valued vocabulary fails to
        // parse -> the whole payload is malformed -> silence.
        let src = LiveMatchStateSource::new("livetennis");
        let ev = event("p1", Some("p2"), "maybe", false);
        assert!(src.on_event(&ev).is_none());
    }

    #[test]
    fn live_estimates_decay_and_are_never_permanent() {
        let src = LiveMatchStateSource::new("livetennis");
        let est = src.on_event(&event("p1", Some("p2"), "yes", false)).unwrap();
        assert_eq!(est.staleness, StalenessPolicy::Decays);
    }

    #[test]
    fn correlation_group_is_attached_when_configured() {
        let src = LiveMatchStateSource::new("livetennis")
            .with_correlation_group("live-scoreboard-vendors");
        let est = src.on_event(&event("p1", Some("p2"), "yes", false)).unwrap();
        assert_eq!(
            est.correlation_group.as_deref(),
            Some("live-scoreboard-vendors")
        );
    }

    #[test]
    fn from_config_applies_the_offline_fitted_nudge_magnitude() {
        let config = crate::config::TennisConfig {
            break_point_log_odds: 0.6,
            base_std_dev: 0.8,
            stale_widen_after: 3,
            stale_pull_after: 6,
            stale_widen_step: 0.5,
        };
        let src = LiveMatchStateSource::from_config("livetennis", &config);
        let default_src = LiveMatchStateSource::new("livetennis");
        let tuned = src.on_event(&event("p1", Some("p2"), "yes", false)).unwrap();
        let baseline = default_src
            .on_event(&event("p1", Some("p2"), "yes", false))
            .unwrap();
        assert!(
            tuned.probability.abs() > baseline.probability.abs(),
            "offline override must actually change the emitted nudge: tuned={} baseline={}",
            tuned.probability,
            baseline.probability
        );
    }

    // --- Stage-4 feed-health: streaks, not single blips --------------------

    fn stale_event(poll_ok: bool) -> RawEvent {
        let mut ev = event("p1", Some("p2"), "yes", false);
        ev.payload["poll_ok"] = json!(poll_ok);
        ev
    }

    #[test]
    fn a_single_stale_blip_still_quotes_normally() {
        // widen_after = 3: one or two stale polls are normal internet and
        // must not widen anything.
        let src = LiveMatchStateSource::new("livetennis");
        let fresh = src.on_event(&stale_event(true)).unwrap();
        let one_blip = src.on_event(&stale_event(false)).unwrap();
        assert_eq!(one_blip.std_dev, fresh.std_dev);
    }

    #[test]
    fn a_stale_streak_widens_the_quote_it_never_holds_it_unchanged() {
        let src = LiveMatchStateSource::new("livetennis");
        let fresh = src.on_event(&stale_event(true)).unwrap();
        // Three stale polls in a row reaches widen_after = 3.
        src.on_event(&stale_event(false));
        src.on_event(&stale_event(false));
        let widened = src.on_event(&stale_event(false)).unwrap();
        assert!(
            widened.std_dev > fresh.std_dev,
            "a stale streak must widen: widened={} fresh={}",
            widened.std_dev,
            fresh.std_dev
        );
    }

    #[test]
    fn a_sustained_stale_streak_pulls_the_quote_entirely() {
        let src = LiveMatchStateSource::new("livetennis");
        // Drive the streak past pull_after = 6.
        for _ in 0..6 {
            src.on_event(&stale_event(false));
        }
        assert!(
            src.on_event(&stale_event(false)).is_none(),
            "a sustained stale streak must pull, never hold"
        );
    }

    #[test]
    fn a_fresh_poll_resets_the_stale_streak() {
        let src = LiveMatchStateSource::new("livetennis");
        for _ in 0..5 {
            src.on_event(&stale_event(false));
        }
        // A genuine fresh poll clears the streak...
        let recovered = src.on_event(&stale_event(true)).unwrap();
        let fresh = LiveMatchStateSource::new("livetennis")
            .on_event(&stale_event(true))
            .unwrap();
        assert_eq!(recovered.std_dev, fresh.std_dev);
        // ...so one later stale poll alone is a blip again, not a pull.
        assert!(src.on_event(&stale_event(false)).is_some());
    }

    #[test]
    fn streaks_are_tracked_per_contract_independently() {
        let src = LiveMatchStateSource::new("livetennis");
        let mut other = event("p1", Some("p2"), "yes", false);
        other.payload["contract"] =
            json!("tennis.match.usopen.r1.other_v_player.p1_wins.2026-08-25.livetennisapi");
        other.payload["poll_ok"] = json!(false);
        // Six stale polls on the first contract would pull IT...
        for _ in 0..6 {
            src.on_event(&stale_event(false));
        }
        // ...but a different contract's first stale poll is still just a
        // blip and quotes normally.
        assert!(src.on_event(&other).is_some());
    }
}

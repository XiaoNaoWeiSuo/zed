use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use acp_thread::AcpThread;
pub use acp_thread::UserTurnTiming;
use db::kvp::KeyValueStore;
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, Subscription, TaskExt as _, WindowId,
};
use language_model::LanguageModelProviderId;
use serde::{Deserialize, Serialize};

const METRICS_KEY_PREFIX: &str = "agent-metrics/";
pub const METRICS_VERSION: u32 = 3;
const LEGACY_MAX_TOKENS_PER_SECOND: f32 = 5_000.0;
pub const MAX_HISTORY_SAMPLES: usize = 50;
const MAX_PERSISTED_SAMPLES: usize = 25;
const MAX_CHART_TOKENS_PER_SECOND: f32 = 10_000.0;
// This screens corrupt measurements without capping plausible generation speeds.
const MAX_MEASURED_TOKENS_PER_SECOND: f32 = 1_000_000.0;

fn is_valid_decode_rate(rate: f32) -> bool {
    rate.is_finite() && rate > 0.0 && rate <= MAX_MEASURED_TOKENS_PER_SECOND
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentRequestSample {
    pub cache_hit_rate: Option<f32>,
    pub tokens_per_second: Option<f32>,
    pub time_to_first_token_ms: Option<u64>,
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn push_sample<T>(samples: &mut VecDeque<T>, sample: T) {
    if samples.len() == MAX_HISTORY_SAMPLES {
        samples.pop_front();
    }
    samples.push_back(sample);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestPhase {
    Preparing,
    Compacting,
    Connecting,
    AwaitingOutput,
    Thinking,
    Streaming,
    Retrying,
    Tools,
}

#[derive(Default)]
pub(crate) struct TurnLatency {
    started_at: Option<Instant>,
    preparation_ms: Option<u64>,
    response_ms: Option<u64>,
    first_activity_ms: Option<u64>,
    request_attempts: u32,
    request_started_at: Option<Instant>,
    request_first_output_ms: Option<u64>,
    latest_request_first_output_ms: Option<u64>,
    phase: Option<RequestPhase>,
}

impl TurnLatency {
    pub(crate) fn start(&mut self, now: Instant) {
        *self = Self {
            started_at: Some(now),
            phase: Some(RequestPhase::Preparing),
            ..Self::default()
        };
    }

    fn elapsed_ms(&self, now: Instant) -> Option<u64> {
        self.started_at
            .map(|started_at| duration_ms(now.saturating_duration_since(started_at)))
    }

    pub(crate) fn begin_request(&mut self, now: Instant) {
        self.request_started_at = Some(now);
        self.request_first_output_ms = None;
        self.request_attempts = self.request_attempts.saturating_add(1);
        if self.preparation_ms.is_none() {
            self.preparation_ms = self.elapsed_ms(now);
        }
        self.phase = Some(RequestPhase::Connecting);
    }

    pub(crate) fn response_received(&mut self, now: Instant) {
        if self.response_ms.is_none() {
            self.response_ms = self.elapsed_ms(now);
        }
        self.phase = Some(RequestPhase::AwaitingOutput);
    }

    pub(crate) fn note_activity(&mut self, now: Instant) {
        if self.first_activity_ms.is_none() {
            self.first_activity_ms = self.elapsed_ms(now);
        }
    }

    pub(crate) fn note_request_output(&mut self, now: Instant) -> bool {
        if let Some(started_at) = self.request_started_at
            && self.request_first_output_ms.is_none()
        {
            self.request_first_output_ms =
                Some(duration_ms(now.saturating_duration_since(started_at)));
            return true;
        }
        false
    }

    pub(crate) fn has_started(&self) -> bool {
        self.started_at.is_some()
    }

    pub(crate) fn request_started_at(&self) -> Option<Instant> {
        self.request_started_at
    }

    pub(crate) fn finish_request(&mut self) -> Option<AgentRequestSample> {
        self.request_started_at.take()?;
        self.latest_request_first_output_ms = self.request_first_output_ms;
        Some(AgentRequestSample {
            time_to_first_token_ms: self.request_first_output_ms.take(),
            ..Default::default()
        })
    }

    pub(crate) fn set_phase(&mut self, phase: RequestPhase) {
        self.phase = Some(phase);
    }

    pub(crate) fn populate(&self, snapshot: &mut AgentMetricsSnapshot) {
        snapshot.preparation_ms = self.preparation_ms;
        snapshot.response_ms = self.response_ms;
        snapshot.first_activity_ms = self.first_activity_ms;
        snapshot.time_to_first_token_ms = self
            .request_first_output_ms
            .or(self.latest_request_first_output_ms);
        snapshot.request_attempts = self.request_attempts;
        snapshot.phase = self.phase;
    }
}

/// Metrics for the most recent turn in one agent session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentMetricsSnapshot {
    #[serde(default)]
    pub version: u32,
    pub running: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Fraction of input tokens served from the provider's prompt cache.
    pub cache_hit_rate: Option<f32>,
    /// Output tokens per second after the first token, excluding time to first
    /// token and including reasoning tokens.
    pub tokens_per_second: Option<f32>,
    /// Time from request start to its first output. External agents may report an activity proxy.
    pub time_to_first_token_ms: Option<u64>,
    #[serde(default)]
    pub preparation_ms: Option<u64>,
    #[serde(default)]
    pub response_ms: Option<u64>,
    #[serde(default)]
    pub first_activity_ms: Option<u64>,
    #[serde(default)]
    pub request_attempts: u32,
    #[serde(default)]
    pub phase: Option<RequestPhase>,
    pub context_used_tokens: Option<u64>,
    pub context_max_tokens: Option<u64>,
}

impl AgentMetricsSnapshot {
    pub fn provider_id(&self) -> Option<LanguageModelProviderId> {
        self.provider.clone().map(LanguageModelProviderId::from)
    }

    pub fn time_to_first_token(&self) -> Option<Duration> {
        self.time_to_first_token_ms.map(Duration::from_millis)
    }

    fn sanitize_persisted(&mut self) {
        self.running = false;
        self.phase = None;
        if self.version < METRICS_VERSION {
            self.time_to_first_token_ms = None;
        }
        let has_corrupt_rate = self
            .tokens_per_second
            .is_some_and(|rate| !is_valid_decode_rate(rate));
        let has_legacy_rate = self.version < 2
            && self
                .tokens_per_second
                .is_some_and(|rate| rate > LEGACY_MAX_TOKENS_PER_SECOND);
        if has_corrupt_rate || has_legacy_rate {
            self.tokens_per_second = None;
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedSessionMetrics {
    #[serde(flatten)]
    snapshot: AgentMetricsSnapshot,
    #[serde(default)]
    requests: VecDeque<AgentRequestSample>,
    #[serde(default)]
    turns: VecDeque<Duration>,
}

#[derive(Default)]
struct SessionPersistence {
    loaded: bool,
    working: bool,
    dirty: bool,
    initial_snapshot: bool,
    snapshot: Option<AgentMetricsSnapshot>,
}

fn latest_samples<T: Copy>(samples: Option<&VecDeque<T>>) -> VecDeque<T> {
    samples
        .into_iter()
        .flat_map(|samples| {
            samples
                .iter()
                .skip(samples.len().saturating_sub(MAX_PERSISTED_SAMPLES))
        })
        .copied()
        .collect()
}

fn restore_samples<T>(stored: VecDeque<T>, live: &mut VecDeque<T>) {
    for sample in stored.into_iter().rev().take(MAX_PERSISTED_SAMPLES) {
        if live.len() >= MAX_HISTORY_SAMPLES {
            break;
        }
        live.push_front(sample);
    }
}

/// Per-session metrics plus the session each window is currently viewing.
#[derive(Default)]
pub struct AgentRunMetrics {
    /// Keyed by window so a detached companion window and its source window
    /// do not overwrite each other's indicator state on every render.
    active_sessions: HashMap<WindowId, String>,
    snapshots: HashMap<String, AgentMetricsSnapshot>,
    user_turn_timings: HashMap<String, UserTurnTiming>,
    user_turn_sources: HashMap<String, (EntityId, [Subscription; 2])>,
    native_turn_sources: HashMap<String, (EntityId, Subscription)>,
    persistence: HashMap<String, SessionPersistence>,
    request_histories: HashMap<String, VecDeque<AgentRequestSample>>,
    turn_histories: HashMap<String, VecDeque<Duration>>,
}

struct GlobalAgentRunMetrics(Entity<AgentRunMetrics>);

impl Global for GlobalAgentRunMetrics {}

impl AgentRunMetrics {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalAgentRunMetrics>() {
            return global.0.clone();
        }
        let entity = cx.new(|_| Self::default());
        cx.on_window_closed({
            let metrics = entity.downgrade();
            move |cx, window_id| {
                if let Some(metrics) = metrics.upgrade() {
                    metrics.update(cx, |metrics, cx| {
                        metrics.clear_active_session(window_id, cx)
                    });
                }
            }
        })
        .detach();
        cx.set_global(GlobalAgentRunMetrics(entity.clone()));
        entity
    }

    pub fn active_snapshot(&self, window_id: WindowId) -> Option<&AgentMetricsSnapshot> {
        self.active_sessions
            .get(&window_id)
            .and_then(|session_id| self.snapshots.get(session_id))
    }

    pub fn snapshot_for(&self, session_id: &str) -> Option<&AgentMetricsSnapshot> {
        self.snapshots.get(session_id)
    }

    pub fn active_user_turn_timing(&self, window_id: WindowId) -> Option<UserTurnTiming> {
        self.user_turn_timing_for(self.active_sessions.get(&window_id)?)
    }

    /// The live start and latest frozen duration observed in this process.
    pub fn user_turn_timing_for(&self, session_id: &str) -> Option<UserTurnTiming> {
        self.user_turn_timings.get(session_id).copied()
    }

    pub fn observe_user_turns(&mut self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) {
        let entity_id = thread.entity_id();
        let session_id = thread.read(cx).session_id().to_string();
        if self
            .user_turn_sources
            .get(&session_id)
            .is_some_and(|(source_id, _)| *source_id == entity_id)
        {
            return;
        }

        let observation = cx.observe(thread, {
            let session_id = session_id.clone();
            move |this, thread, cx| {
                if !this.native_turn_sources.contains_key(&session_id) {
                    this.update_user_turn_timing(
                        &session_id,
                        thread.read(cx).user_turn_timing(),
                        cx,
                    );
                }
            }
        });
        let release = cx.observe_release(thread, {
            let session_id = session_id.clone();
            move |this, _, cx| {
                this.user_turn_sources.remove(&session_id);
                if !this.native_turn_sources.contains_key(&session_id) {
                    this.clear_live_turn(&session_id, cx);
                }
            }
        });
        self.user_turn_sources
            .insert(session_id.clone(), (entity_id, [observation, release]));
        if !self.native_turn_sources.contains_key(&session_id) {
            let timing = thread.read(cx).user_turn_timing();
            if timing == UserTurnTiming::default() {
                self.clear_live_turn(&session_id, cx);
            } else {
                self.update_user_turn_timing(&session_id, timing, cx);
            }
        }
    }

    pub(crate) fn start_native_turn(
        &mut self,
        session_id: String,
        thread: &Entity<crate::Thread>,
        started_at: Instant,
        cx: &mut Context<Self>,
    ) {
        let entity_id = thread.entity_id();
        // The ACP view can observe the same native loop. Use the native source
        // once it is available so the loop contributes exactly one duration.
        if self
            .native_turn_sources
            .get(&session_id)
            .is_none_or(|(source, _)| *source != entity_id)
        {
            let release = cx.observe_release(thread, {
                let session_id = session_id.clone();
                move |this, _, cx| this.clear_live_turn(&session_id, cx)
            });
            self.native_turn_sources
                .insert(session_id.clone(), (entity_id, release));
        }
        self.user_turn_timings
            .entry(session_id)
            .or_default()
            .started_at = Some(started_at);
        cx.notify();
    }

    pub(crate) fn finish_native_turn(
        &mut self,
        session_id: &str,
        entity_id: EntityId,
        cx: &mut Context<Self>,
    ) {
        if self
            .native_turn_sources
            .get(session_id)
            .is_some_and(|(source, _)| *source == entity_id)
            && let Some(mut timing) = self.user_turn_timing_for(session_id)
            && timing.finish(Instant::now())
        {
            self.update_user_turn_timing(session_id, timing, cx);
        }
    }

    fn clear_live_turn(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(timing) = self.user_turn_timings.get_mut(session_id)
            && timing.started_at.take().is_some()
        {
            cx.notify();
        }
    }

    fn update_user_turn_timing(
        &mut self,
        session_id: &str,
        mut timing: UserTurnTiming,
        cx: &mut Context<Self>,
    ) {
        if timing == UserTurnTiming::default() {
            return;
        }
        let previous = self
            .user_turn_timings
            .entry(session_id.to_owned())
            .or_default();
        let completed =
            timing
                .last_finished_at
                .zip(timing.last_duration)
                .filter(|(finished_at, _)| {
                    previous
                        .last_finished_at
                        .is_none_or(|previous| *finished_at > previous)
                });
        if completed.is_none() {
            timing.last_duration = previous.last_duration;
            timing.last_finished_at = previous.last_finished_at;
        }
        if *previous != timing {
            *previous = timing;
            cx.notify();
        }
        if let Some((_, duration)) = completed {
            push_sample(
                self.turn_histories
                    .entry(session_id.to_owned())
                    .or_default(),
                duration,
            );
            self.mark_dirty(session_id, cx);
        }
    }

    /// Completed model requests, oldest to newest. Missing measurements retain their request slot.
    pub fn request_history_for(&self, session_id: &str) -> Option<&VecDeque<AgentRequestSample>> {
        self.request_histories.get(session_id)
    }

    pub fn active_request_history(
        &self,
        window_id: WindowId,
    ) -> Option<&VecDeque<AgentRequestSample>> {
        self.request_history_for(self.active_sessions.get(&window_id)?)
    }

    /// Completed user message turns, oldest to newest.
    pub fn turn_history_for(&self, session_id: &str) -> Option<&VecDeque<Duration>> {
        self.turn_histories.get(session_id)
    }

    pub fn active_turn_history(&self, window_id: WindowId) -> Option<&VecDeque<Duration>> {
        self.turn_history_for(self.active_sessions.get(&window_id)?)
    }

    pub(crate) fn record_request(
        &mut self,
        session_id: String,
        mut sample: AgentRequestSample,
        cx: &mut Context<Self>,
    ) {
        sample.cache_hit_rate = sample
            .cache_hit_rate
            .filter(|rate| (0.0..=1.0).contains(rate));
        sample.tokens_per_second = sample
            .tokens_per_second
            .filter(|rate| (0.0 < *rate) && (*rate <= MAX_CHART_TOKENS_PER_SECOND));
        push_sample(
            self.request_histories
                .entry(session_id.clone())
                .or_default(),
            sample,
        );
        self.mark_dirty(&session_id, cx);
        cx.notify();
    }

    /// Drops the window's indicator state when the window no longer displays
    /// a conversation, so a detached thread's metrics do not linger in the
    /// window it came from.
    pub fn clear_active_session(&mut self, window_id: WindowId, cx: &mut Context<Self>) {
        if self.active_sessions.remove(&window_id).is_some() {
            cx.notify();
        }
    }

    pub fn set_active_session(
        &mut self,
        window_id: WindowId,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.active_sessions.get(&window_id).map(String::as_str) == Some(session_id.as_str()) {
            return;
        }
        self.active_sessions.insert(window_id, session_id.clone());
        self.sync_persistence(&session_id, cx);
        cx.notify();
    }

    pub(crate) fn initialize_session(
        &mut self,
        session_id: String,
        snapshot: AgentMetricsSnapshot,
        cx: &mut Context<Self>,
    ) {
        let persistence = self.persistence.entry(session_id.clone()).or_default();
        if persistence.initial_snapshot || !self.snapshots.contains_key(&session_id) {
            persistence.initial_snapshot = true;
            self.snapshots.insert(session_id.clone(), snapshot);
            cx.notify();
        }
        self.sync_persistence(&session_id, cx);
    }

    pub fn update_session(
        &mut self,
        session_id: String,
        snapshot: AgentMetricsSnapshot,
        persist: bool,
        cx: &mut Context<Self>,
    ) {
        let persistence = self.persistence.entry(session_id.clone()).or_default();
        persistence.initial_snapshot = false;
        if persist {
            if persistence.snapshot.as_ref() != Some(&snapshot) {
                persistence.snapshot = Some(snapshot.clone());
                persistence.dirty = true;
            }
            self.sync_persistence(&session_id, cx);
        }
        self.snapshots.insert(session_id, snapshot);
        cx.notify();
    }

    fn mark_dirty(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.persistence
            .entry(session_id.to_owned())
            .or_default()
            .dirty = true;
        self.sync_persistence(session_id, cx);
    }

    fn sync_persistence(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let persistence = self.persistence.entry(session_id.to_owned()).or_default();
        if persistence.working || (persistence.loaded && !persistence.dirty) {
            return;
        }
        persistence.working = true;
        let load = !persistence.loaded;
        let session_id = session_id.to_owned();
        let key = format!("{METRICS_KEY_PREFIX}{session_id}");
        let kvp = KeyValueStore::global(cx);
        cx.spawn(async move |this, cx| -> anyhow::Result<()> {
            if load {
                let stored = cx
                    .background_spawn({
                        let kvp = kvp.clone();
                        let key = key.clone();
                        async move {
                            kvp.read_kvp(&key)?
                                .map(|json| serde_json::from_str::<PersistedSessionMetrics>(&json))
                                .transpose()
                                .map_err(anyhow::Error::from)
                        }
                    })
                    .await;
                this.update(cx, |this, cx| match stored {
                    Ok(stored) => {
                        this.persistence
                            .entry(session_id.clone())
                            .or_default()
                            .loaded = true;
                        if let Some(stored) = stored {
                            this.restore_session(&session_id, stored);
                            cx.notify();
                        }
                        Ok(())
                    }
                    Err(error) => {
                        this.persistence
                            .entry(session_id.clone())
                            .or_default()
                            .working = false;
                        Err(error)
                    }
                })??;
            }

            // Build writes on the foreground and await each one before taking
            // another snapshot, so slower writes cannot replace newer data.
            while let Some(stored) =
                this.update(cx, |this, _| this.take_pending_write(&session_id))?
            {
                let result = cx
                    .background_spawn({
                        let kvp = kvp.clone();
                        let key = key.clone();
                        async move { kvp.write_kvp(key, serde_json::to_string(&stored)?).await }
                    })
                    .await;
                if let Err(error) = result {
                    this.update(cx, |this, _| {
                        let persistence = this.persistence.entry(session_id.clone()).or_default();
                        persistence.working = false;
                        persistence.dirty = true;
                    })?;
                    return Err(error);
                }
            }
            Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn restore_session(&mut self, session_id: &str, mut stored: PersistedSessionMetrics) {
        stored.snapshot.sanitize_persisted();
        let persistence = self.persistence.entry(session_id.to_owned()).or_default();
        persistence
            .snapshot
            .get_or_insert_with(|| stored.snapshot.clone());
        if std::mem::take(&mut persistence.initial_snapshot) {
            self.snapshots
                .insert(session_id.to_owned(), stored.snapshot);
        } else {
            self.snapshots
                .entry(session_id.to_owned())
                .or_insert(stored.snapshot);
        }
        let requests = self
            .request_histories
            .entry(session_id.to_owned())
            .or_default();
        restore_samples(stored.requests, requests);
        let turns = self
            .turn_histories
            .entry(session_id.to_owned())
            .or_default();
        restore_samples(stored.turns, turns);
        let timing = self
            .user_turn_timings
            .entry(session_id.to_owned())
            .or_default();
        if timing.last_duration.is_none() {
            timing.last_duration = turns.back().copied();
        }
    }

    fn take_pending_write(&mut self, session_id: &str) -> Option<PersistedSessionMetrics> {
        let persistence = self.persistence.get_mut(session_id)?;
        if !std::mem::take(&mut persistence.dirty) {
            persistence.working = false;
            return None;
        }
        Some(PersistedSessionMetrics {
            snapshot: persistence.snapshot.clone().unwrap_or_default(),
            requests: latest_samples(self.request_histories.get(session_id)),
            turns: latest_samples(self.turn_histories.get(session_id)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, WindowId};

    fn snapshot(model: &str) -> AgentMetricsSnapshot {
        AgentMetricsSnapshot {
            model: Some(model.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn turn_latency_preserves_first_events_across_retries() {
        let start = Instant::now();
        let mut latency = TurnLatency::default();
        let mut snapshot = AgentMetricsSnapshot::default();
        latency.start(start);
        latency.begin_request(start + Duration::from_millis(100));
        latency.set_phase(RequestPhase::Retrying);
        assert_eq!(
            latency.finish_request(),
            Some(AgentRequestSample::default())
        );
        latency.begin_request(start + Duration::from_millis(300));
        latency.response_received(start + Duration::from_millis(400));
        latency.note_activity(start + Duration::from_millis(600));
        assert!(latency.note_request_output(start + Duration::from_millis(600)));
        assert!(!latency.note_request_output(start + Duration::from_millis(650)));
        assert_eq!(
            latency
                .finish_request()
                .and_then(|sample| sample.time_to_first_token_ms),
            Some(300)
        );
        latency.set_phase(RequestPhase::Tools);
        latency.begin_request(start + Duration::from_millis(700));
        latency.response_received(start + Duration::from_millis(800));
        latency.note_request_output(start + Duration::from_millis(900));
        assert_eq!(
            latency
                .finish_request()
                .and_then(|sample| sample.time_to_first_token_ms),
            Some(200)
        );
        assert_eq!(latency.finish_request(), None);
        latency.populate(&mut snapshot);

        assert_eq!(snapshot.preparation_ms, Some(100));
        assert_eq!(snapshot.response_ms, Some(400));
        assert_eq!(snapshot.first_activity_ms, Some(600));
        assert_eq!(snapshot.time_to_first_token_ms, Some(200));
        assert_eq!(snapshot.request_attempts, 3);
    }

    #[test]
    fn latest_request_ttft_survives_the_next_request_start() {
        let start = Instant::now();
        let mut latency = TurnLatency::default();
        let mut snapshot = AgentMetricsSnapshot::default();
        latency.start(start);
        latency.begin_request(start + Duration::from_millis(100));
        latency.note_request_output(start + Duration::from_millis(250));
        assert!(latency.finish_request().is_some());

        latency.begin_request(start + Duration::from_millis(500));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.time_to_first_token_ms, Some(150));

        latency.note_request_output(start + Duration::from_millis(800));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.time_to_first_token_ms, Some(300));
    }

    #[test]
    fn lifecycle_events_do_not_fill_request_ttft() {
        let start = Instant::now();
        let mut latency = TurnLatency::default();
        let mut snapshot = AgentMetricsSnapshot {
            time_to_first_token_ms: Some(1),
            ..Default::default()
        };
        latency.start(start);
        latency.begin_request(start + Duration::from_millis(100));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.phase, Some(RequestPhase::Connecting));
        latency.response_received(start + Duration::from_millis(200));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.phase, Some(RequestPhase::AwaitingOutput));
        latency.note_activity(start + Duration::from_millis(300));
        latency.set_phase(RequestPhase::Thinking);
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.first_activity_ms, Some(300));
        assert_eq!(snapshot.time_to_first_token_ms, None);
        assert_eq!(snapshot.phase, Some(RequestPhase::Thinking));

        latency.note_request_output(start + Duration::from_millis(1_000));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.first_activity_ms, Some(300));
        assert_eq!(snapshot.time_to_first_token_ms, Some(900));
    }

    #[test]
    fn starting_next_turn_clears_latency() {
        let start = Instant::now();
        let mut latency = TurnLatency::default();
        let mut snapshot = AgentMetricsSnapshot::default();
        latency.start(start);
        latency.begin_request(start + Duration::from_millis(100));
        latency.response_received(start + Duration::from_millis(200));
        latency.note_request_output(start + Duration::from_millis(300));
        latency.populate(&mut snapshot);

        let next_start = start + Duration::from_secs(1);
        latency.start(next_start);
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.preparation_ms, None);
        assert_eq!(snapshot.response_ms, None);
        assert_eq!(snapshot.first_activity_ms, None);
        assert_eq!(snapshot.time_to_first_token_ms, None);
        assert_eq!(snapshot.request_attempts, 0);
        assert_eq!(snapshot.phase, Some(RequestPhase::Preparing));

        latency.begin_request(next_start + Duration::from_millis(50));
        latency.note_request_output(next_start + Duration::from_millis(150));
        latency.populate(&mut snapshot);
        assert_eq!(snapshot.preparation_ms, Some(50));
        assert_eq!(snapshot.time_to_first_token_ms, Some(100));
        assert_eq!(snapshot.request_attempts, 1);
    }

    #[test]
    fn persisted_metrics_clear_legacy_first_token_time_only() {
        let mut snapshot = AgentMetricsSnapshot {
            version: 2,
            running: true,
            time_to_first_token_ms: Some(100),
            tokens_per_second: Some(6_000.0),
            ..Default::default()
        };
        snapshot.sanitize_persisted();
        assert!(!snapshot.running);
        assert_eq!(snapshot.time_to_first_token_ms, None);
        assert_eq!(snapshot.tokens_per_second, Some(6_000.0));

        snapshot.version = METRICS_VERSION;
        snapshot.time_to_first_token_ms = Some(200);
        snapshot.sanitize_persisted();
        assert_eq!(snapshot.time_to_first_token_ms, Some(200));

        snapshot.version = 1;
        snapshot.sanitize_persisted();
        assert_eq!(snapshot.tokens_per_second, None);
    }

    #[gpui::test(seeds(1, 2, 3))]
    async fn metrics_restore_and_persist_latest_samples(cx: &mut TestAppContext) {
        let database = db::AppDatabase::test_new();
        let kvp = KeyValueStore::from_app_db(&database);
        cx.update(|cx| cx.set_global(database));
        let session_id = "history";
        let key = format!("{METRICS_KEY_PREFIX}{session_id}");
        let legacy = AgentMetricsSnapshot {
            version: METRICS_VERSION,
            running: true,
            phase: Some(RequestPhase::Streaming),
            time_to_first_token_ms: Some(10),
            ..snapshot("legacy")
        };
        kvp.write_kvp(
            key.clone(),
            serde_json::to_string(&legacy).expect("legacy JSON"),
        )
        .await
        .expect("seed metrics");

        let window_id = WindowId::from(1);
        let metrics = cx.new(|_| AgentRunMetrics::default());
        metrics.update(cx, |metrics, cx| {
            metrics.initialize_session(session_id.to_owned(), snapshot("initial model"), cx);
            metrics.set_active_session(window_id, session_id.to_owned(), cx);
        });
        cx.run_until_parked();
        metrics.read_with(cx, |metrics, _| {
            let snapshot = metrics.active_snapshot(window_id).expect("legacy snapshot");
            assert_eq!(snapshot.model.as_deref(), Some("legacy"));
            assert_eq!(snapshot.time_to_first_token_ms, Some(10));
            assert!(!snapshot.running);
            assert_eq!(snapshot.phase, None);
        });

        let start = Instant::now();
        let record = |metrics: &mut AgentRunMetrics, value, cx: &mut Context<AgentRunMetrics>| {
            let duration = Duration::from_millis(value);
            metrics.record_request(
                session_id.to_owned(),
                AgentRequestSample {
                    time_to_first_token_ms: (value != 60).then_some(value),
                    cache_hit_rate: Some(0.5),
                    tokens_per_second: Some(20.0),
                },
                cx,
            );
            let timing = UserTurnTiming {
                started_at: None,
                last_duration: Some(duration),
                last_finished_at: Some(start + duration),
            };
            metrics.update_user_turn_timing(session_id, timing, cx);
            metrics.update_user_turn_timing(session_id, timing, cx);
        };
        for value in 1..=60 {
            metrics.update(cx, |metrics, cx| {
                record(metrics, value, cx);
                metrics.update_session(
                    session_id.to_owned(),
                    snapshot(&value.to_string()),
                    true,
                    cx,
                );
            });
        }
        cx.run_until_parked();
        metrics.read_with(cx, |metrics, _| {
            let requests = metrics.active_request_history(window_id).expect("requests");
            let turns = metrics.active_turn_history(window_id).expect("turns");
            assert_eq!(requests.len(), 50);
            assert_eq!(turns.len(), 50);
            assert_eq!(
                requests
                    .front()
                    .and_then(|sample| sample.time_to_first_token_ms),
                Some(11)
            );
            assert_eq!(turns.front(), Some(&Duration::from_millis(11)));
        });
        let json = kvp
            .read_kvp(&key)
            .expect("read metrics")
            .expect("stored metrics");
        let stored: PersistedSessionMetrics = serde_json::from_str(&json).expect("metrics JSON");
        assert_eq!(stored.requests.len(), 25);
        assert_eq!(stored.turns.len(), 25);
        assert_eq!(stored.snapshot.model.as_deref(), Some("60"));
        let flat: AgentMetricsSnapshot = serde_json::from_str(&json).expect("flat snapshot");
        assert_eq!(flat, stored.snapshot);

        let restored = cx.new(|_| AgentRunMetrics::default());
        restored.update(cx, |metrics, cx| {
            metrics.set_active_session(window_id, session_id.to_owned(), cx);
            record(metrics, 61, cx);
            metrics.update_session(session_id.to_owned(), snapshot("live"), true, cx);
        });
        cx.run_until_parked();
        restored.read_with(cx, |metrics, _| {
            let requests = metrics
                .active_request_history(window_id)
                .expect("restored requests");
            let turns = metrics
                .active_turn_history(window_id)
                .expect("restored turns");
            assert_eq!(requests.len(), 26);
            assert_eq!(turns.len(), 26);
            assert_eq!(
                requests
                    .front()
                    .and_then(|sample| sample.time_to_first_token_ms),
                Some(36)
            );
            assert_eq!(
                requests
                    .get(24)
                    .and_then(|sample| sample.time_to_first_token_ms),
                None
            );
            assert_eq!(
                requests
                    .back()
                    .and_then(|sample| sample.time_to_first_token_ms),
                Some(61)
            );
            assert_eq!(turns.back(), Some(&Duration::from_millis(61)));
            assert_eq!(
                metrics
                    .active_snapshot(window_id)
                    .and_then(|snapshot| snapshot.model.as_deref()),
                Some("live")
            );
        });
        let json = kvp
            .read_kvp(&key)
            .expect("read metrics")
            .expect("stored metrics");
        let stored: PersistedSessionMetrics = serde_json::from_str(&json).expect("metrics JSON");
        assert_eq!(stored.requests.len(), 25);
        assert_eq!(stored.turns.len(), 25);
        assert_eq!(stored.snapshot.model.as_deref(), Some("live"));
        assert_eq!(stored.turns.front(), Some(&Duration::from_millis(37)));
    }

    #[gpui::test]
    fn active_sessions_are_scoped_to_each_window(cx: &mut TestAppContext) {
        let metrics = cx.new(|_| AgentRunMetrics::default());
        let window_a = WindowId::from(1);
        let window_b = WindowId::from(2);
        let timing_a = UserTurnTiming {
            started_at: Some(Instant::now()),
            ..Default::default()
        };
        let timing_b = UserTurnTiming {
            started_at: None,
            last_duration: Some(Duration::from_secs(2)),
            last_finished_at: Some(Instant::now()),
        };

        cx.update(|cx| {
            metrics.update(cx, |metrics, cx| {
                metrics.update_session("session-a".to_string(), snapshot("a"), false, cx);
                metrics.update_session("session-b".to_string(), snapshot("b"), false, cx);
                metrics.update_user_turn_timing("session-a", timing_a, cx);
                metrics.update_user_turn_timing("session-b", timing_b, cx);
                metrics.set_active_session(window_a, "session-a".to_string(), cx);
                metrics.set_active_session(window_b, "session-b".to_string(), cx);
            });
        });

        metrics.read_with(cx, |metrics, _| {
            assert_eq!(metrics.active_user_turn_timing(window_a), Some(timing_a));
            assert_eq!(metrics.active_user_turn_timing(window_b), Some(timing_b));
            assert_eq!(
                metrics
                    .active_snapshot(window_a)
                    .and_then(|snapshot| snapshot.model.as_deref()),
                Some("a"),
                "each window must see its own conversation's metrics"
            );
            assert_eq!(
                metrics
                    .active_snapshot(window_b)
                    .and_then(|snapshot| snapshot.model.as_deref()),
                Some("b")
            );
        });

        cx.update(|cx| {
            metrics.update(cx, |metrics, cx| {
                metrics.clear_active_session(window_a, cx);
            });
        });
        metrics.read_with(cx, |metrics, _| {
            assert!(metrics.active_snapshot(window_a).is_none());
            assert!(metrics.active_snapshot(window_b).is_some());
            assert_eq!(metrics.active_user_turn_timing(window_a), None);
            assert_eq!(metrics.active_user_turn_timing(window_b), Some(timing_b));
            assert_eq!(metrics.user_turn_timing_for("session-a"), Some(timing_a));
        });

        cx.update(|cx| {
            metrics.update(cx, |metrics, cx| {
                metrics.set_active_session(window_a, "session-b".to_string(), cx);
            });
        });
        metrics.read_with(cx, |metrics, _| {
            assert_eq!(metrics.active_user_turn_timing(window_a), Some(timing_b));
            assert_eq!(metrics.active_user_turn_timing(window_b), Some(timing_b));
        });
    }
}

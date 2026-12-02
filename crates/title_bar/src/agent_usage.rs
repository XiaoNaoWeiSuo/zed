mod turn_history;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use agent::run_metrics::{AgentMetricsSnapshot, AgentRunMetrics, RequestPhase};
use chrono::TimeZone as _;
use gpui::{
    Context, Entity, PathBuilder, Pixels, Render, Subscription, Task, Window, WindowId, canvas,
    point, px,
};
use language_model::{
    LanguageModelProvider, LanguageModelRegistry, ProviderUsage, ProviderUsageWindow,
};
use ui::{Tooltip, prelude::*};
use util::ResultExt;

const USAGE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const TURN_TIMER_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// Compact agent throughput metrics and the active provider's usage limits.
pub struct AgentUsageIndicator {
    window_id: WindowId,
    metrics: Entity<AgentRunMetrics>,
    usage: Option<ProviderUsage>,
    usage_source: Option<UsageSource>,
    last_usage_fetch: Option<Instant>,
    fetch_task: Option<Task<()>>,
    quota_source_revision: u64,
    quota_hovered: bool,
    _metrics_subscription: Subscription,
    _refresh_task: Task<()>,
    turn_timer_refresh_task: Option<Task<()>>,
}

struct UsageSource {
    provider: Arc<dyn LanguageModelProvider>,
    opencode_model: Option<String>,
}

impl UsageSource {
    fn resolve(snapshot: &AgentMetricsSnapshot, cx: &App) -> Option<Self> {
        let provider_id = snapshot.provider_id()?;
        let provider = LanguageModelRegistry::read_global(cx).provider(&provider_id)?;
        // OpenCode serves both Go and Zen under the same provider ID.
        let opencode_model = if provider_id.0.as_ref() == "opencode" {
            snapshot.model.clone()
        } else {
            None
        };
        Some(Self {
            provider,
            opencode_model,
        })
    }

    fn is_opencode(&self) -> bool {
        self.provider.id().0.as_ref() == "opencode"
    }
}

impl PartialEq for UsageSource {
    fn eq(&self, other: &Self) -> bool {
        // Registration can replace a provider without changing its ID.
        Arc::ptr_eq(&self.provider, &other.provider) && self.opencode_model == other.opencode_model
    }
}

impl AgentUsageIndicator {
    pub fn new(window: &Window, cx: &mut Context<Self>) -> Self {
        let window_id = window.window_handle().window_id();
        let metrics = AgentRunMetrics::global(cx);
        let _metrics_subscription = cx.observe(&metrics, |this, _, cx| {
            this.refresh_usage(cx);
            this.sync_turn_timer_refresh(cx);
            cx.notify();
        });

        let _refresh_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(USAGE_REFRESH_INTERVAL).await;
                if this.update(cx, |this, cx| this.refresh_usage(cx)).is_err() {
                    break;
                }
            }
        });

        let mut indicator = Self {
            window_id,
            metrics,
            usage: None,
            usage_source: None,
            last_usage_fetch: None,
            fetch_task: None,
            quota_source_revision: 0,
            quota_hovered: false,
            _metrics_subscription,
            _refresh_task,
            turn_timer_refresh_task: None,
        };
        indicator.sync_turn_timer_refresh(cx);
        indicator
    }

    fn sync_turn_timer_refresh(&mut self, cx: &mut Context<Self>) {
        let running = self
            .metrics
            .read(cx)
            .active_user_turn_timing(self.window_id)
            .is_some_and(|timing| timing.started_at.is_some());
        if !running {
            self.turn_timer_refresh_task = None;
        } else if self.turn_timer_refresh_task.is_none() {
            self.turn_timer_refresh_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(TURN_TIMER_REFRESH_INTERVAL)
                        .await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn metric_tooltip(
        &self,
        metric: turn_history::Metric,
    ) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + use<> {
        turn_history::tooltip(self.metrics.clone(), self.window_id, metric)
    }

    fn render_turn_timer(&self, cx: &App) -> Option<AnyElement> {
        let metrics = self.metrics.read(cx);
        let elapsed = metrics
            .active_user_turn_timing(self.window_id)
            .and_then(|timing| timing.elapsed(Instant::now()))
            .or_else(|| metrics.active_turn_history(self.window_id)?.back().copied())?;
        Some(
            div()
                .id("agent-turn-timer")
                .tooltip(self.metric_tooltip(turn_history::Metric::Duration))
                .child(
                    Label::new(format!("{} Turn", format_turn_duration(elapsed)))
                        .size(LabelSize::XSmall),
                )
                .into_any_element(),
        )
    }

    fn refresh_usage(&mut self, cx: &mut Context<Self>) {
        let (running, source) = self
            .metrics
            .read(cx)
            .active_snapshot(self.window_id)
            .map(|snapshot| (snapshot.running, UsageSource::resolve(snapshot, cx)))
            .unwrap_or_default();
        let source_changed = self.usage_source != source;
        if source_changed {
            self.fetch_task = None;
            self.usage = None;
            self.last_usage_fetch = None;
            self.quota_source_revision += 1;
            self.quota_hovered = false;
            self.usage_source = source;
            cx.notify();
        }
        let Some(source) = &self.usage_source else {
            return;
        };

        // OpenCode's usage windows move with requests, so keep them fresh while idle.
        if !running && !source_changed && !source.is_opencode() && self.usage.is_some() {
            return;
        }
        if self
            .fetch_task
            .as_ref()
            .is_some_and(|task| !task.is_ready())
            || self
                .last_usage_fetch
                .is_some_and(|fetched| fetched.elapsed() < USAGE_REFRESH_INTERVAL)
        {
            return;
        }

        let usage_task = source.provider.usage(cx);
        self.fetch_task = Some(cx.spawn(async move |this, cx| {
            let usage = usage_task.await;
            this.update(cx, |this, cx| {
                this.usage = usage;
                this.last_usage_fetch = Some(Instant::now());
                cx.notify();
            })
            .log_err();
        }));
    }

    fn render_quota_gauge(
        &self,
        source: &UsageSource,
        windows: &[ProviderUsageWindow],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mut tooltip = if source.is_opencode() {
            "OpenCode Go".to_string()
        } else {
            source.provider.name().0.to_string()
        };
        let mut remaining_fractions = Vec::new();
        for window in windows.iter().rev() {
            if !window.used_percent.is_finite() {
                continue;
            }
            let remaining = (100.0 - window.used_percent.clamp(0.0, 100.0)) / 100.0;
            let label = match window.label.as_str() {
                "5h" => "5-hour limit",
                "Weekly" => "Weekly limit",
                "Monthly" => "Monthly limit",
                label => label,
            };
            tooltip.push_str(&format!("\n{label} · {:.1}% remaining", remaining * 100.0));
            if let Some(reset) = Self::reset_label(window.resets_at_unix) {
                tooltip.push_str(&format!(" · {reset}"));
            }
            remaining_fractions.push(remaining);
        }
        if remaining_fractions.is_empty() {
            return None;
        }

        let hovered = self.quota_hovered;
        let gauge = canvas(
            move |bounds, _, cx| {
                let center = point(
                    bounds.origin.x + bounds.size.width * 0.5,
                    bounds.origin.y + bounds.size.height * 0.5,
                );
                let outer_radius = 8.0;
                let spacing = 6.0 / remaining_fractions.len().saturating_sub(1).max(2) as f32;
                let stroke_width = (spacing * if hovered { 0.7 } else { 0.5 }).min(2.0);
                let track_color = cx.theme().colors().border.opacity(0.5);
                remaining_fractions
                    .iter()
                    .enumerate()
                    .map(|(index, &remaining)| {
                        let radius = outer_radius - index as f32 * spacing;
                        let track = arc_path(center, radius, stroke_width, 0.0, 360.0);
                        let progress = if remaining > 0.0 {
                            arc_path(center, radius, stroke_width, -90.0, 360.0 * remaining)
                        } else {
                            None
                        };
                        (
                            track,
                            progress,
                            track_color,
                            Self::limit_color(remaining).color(cx),
                        )
                    })
                    .collect::<Vec<_>>()
            },
            |_bounds, rings, window, _| {
                for (track, progress, track_color, progress_color) in rings {
                    if let Some(track) = track {
                        window.paint_path(track, track_color);
                    }
                    if let Some(progress) = progress {
                        window.paint_path(progress, progress_color);
                    }
                }
            },
        )
        .size(px(20.));

        Some(
            div()
                // GPUI retains active tooltip state under the element ID.
                .id(("provider-quota-gauge", self.quota_source_revision))
                .size(px(20.))
                .on_hover(cx.listener(|this, hovered, _, cx| {
                    this.quota_hovered = *hovered;
                    cx.notify();
                }))
                .tooltip(Tooltip::text(tooltip))
                .child(gauge)
                .into_any_element(),
        )
    }

    fn limit_color(remaining: f32) -> Color {
        if remaining <= 0.10 {
            Color::Error
        } else if remaining <= 0.25 {
            Color::Warning
        } else {
            Color::Accent
        }
    }

    fn reset_label(resets_at_unix: Option<i64>) -> Option<String> {
        let timestamp = resets_at_unix?;
        let reset = chrono::Local.timestamp_opt(timestamp, 0).single()?;
        Some(format!("Resets {}", reset.format("%Y-%m-%d %H:%M")))
    }
}

impl Render for AgentUsageIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let turn_timer = self.render_turn_timer(cx);
        let metrics = self.metrics.read(cx);
        let history = metrics.active_request_history(self.window_id);
        let has_request_history = history.is_some_and(|history| !history.is_empty());
        let Some(snapshot) = metrics
            .active_snapshot(self.window_id)
            .filter(|snapshot| snapshot.running || snapshot.model.is_some() || has_request_history)
            .cloned()
        else {
            return match turn_timer {
                Some(timer) => h_flex().pr_1().child(timer).into_any_element(),
                None => div().into_any_element(),
            };
        };
        let cache_hit_rate = snapshot.cache_hit_rate.or_else(|| {
            history?
                .iter()
                .rev()
                .find_map(|sample| sample.cache_hit_rate)
        });
        let tokens_per_second = snapshot.tokens_per_second.or_else(|| {
            history?
                .iter()
                .rev()
                .find_map(|sample| sample.tokens_per_second)
        });
        let time_to_first_token = snapshot.time_to_first_token();
        let context = snapshot
            .context_used_tokens
            .zip(snapshot.context_max_tokens)
            .map(|(used, max)| format!("{}/{}", short_tokens(used), short_tokens(max)));

        let mut children: Vec<AnyElement> = Vec::new();
        if let Some(cache_hit_rate) = cache_hit_rate {
            children.push(
                div()
                    .id("agent-cache-hit-rate")
                    .tooltip(self.metric_tooltip(turn_history::Metric::Cache))
                    .child(
                        Label::new(format!("Cache {:.1}%", cache_hit_rate * 100.0))
                            .size(LabelSize::XSmall),
                    )
                    .into_any_element(),
            );
        }
        if let Some(tokens_per_second) = tokens_per_second {
            children.push(
                div()
                    .id("tokens-per-second")
                    .tooltip(self.metric_tooltip(turn_history::Metric::Decode))
                    .child(
                        Label::new(format!("{tokens_per_second:.0} tok/s")).size(LabelSize::XSmall),
                    )
                    .into_any_element(),
            );
        }
        if let Some(context) = context {
            children.push(
                Label::new(context)
                    .size(LabelSize::XSmall)
                    .into_any_element(),
            );
        }
        if let Some(phase) = snapshot.phase.filter(|_| snapshot.running) {
            let phase = phase_label(phase);
            children.push(
                div()
                    .id("agent-request-phase")
                    .tooltip(Tooltip::text(latency_tooltip(&snapshot)))
                    .child(Label::new(phase).size(LabelSize::XSmall))
                    .into_any_element(),
            );
        }
        if time_to_first_token.is_some() || has_request_history {
            let text = match time_to_first_token {
                Some(elapsed) if snapshot.provider.is_none() => {
                    format!("{:.2}s Activity", elapsed.as_secs_f32())
                }
                Some(elapsed) => format!("{:.2}s TTFT", elapsed.as_secs_f32()),
                None => "— TTFT".to_string(),
            };
            children.push(
                div()
                    .id("agent-time-to-first-text")
                    .tooltip(self.metric_tooltip(turn_history::Metric::Ttft))
                    .child(Label::new(text).size(LabelSize::XSmall))
                    .into_any_element(),
            );
        }

        children.extend(turn_timer);

        if let (Some(usage), Some(source)) = (&self.usage, &self.usage_source)
            && UsageSource::resolve(&snapshot, cx).as_ref() == Some(source)
        {
            if let Some(balance) = &usage.balance {
                children.push(
                    Label::new(balance.clone())
                        .size(LabelSize::XSmall)
                        .into_any_element(),
                );
            }
            children.extend(self.render_quota_gauge(source, &usage.windows, cx));
        }

        h_flex()
            .gap_2()
            .pr_1()
            .children(children)
            .into_any_element()
    }
}

fn phase_label(phase: RequestPhase) -> &'static str {
    match phase {
        RequestPhase::Preparing => "Preparing",
        RequestPhase::Compacting => "Compacting",
        RequestPhase::Connecting => "Connecting",
        RequestPhase::AwaitingOutput => "Awaiting output",
        RequestPhase::Thinking => "Thinking",
        RequestPhase::Streaming => "Streaming",
        RequestPhase::Retrying => "Retrying",
        RequestPhase::Tools => "Running tools",
    }
}

fn latency_tooltip(snapshot: &AgentMetricsSnapshot) -> String {
    if snapshot.provider.is_none() {
        return "External agent activity latency measures the first observed entry update. ACP does not expose provider request timing.".to_string();
    }
    let elapsed = |milliseconds: Option<u64>| {
        milliseconds
            .map(|milliseconds| format!("{:.2}s", milliseconds as f64 / 1_000.0))
            .unwrap_or_else(|| "Not recorded".to_string())
    };
    format!(
        "Preparation (from turn start): {}\nFirst provider response (from turn start): {}\nFirst event (from turn start): {}\nTTFT (from request start to first output): {}\nRequest attempts (including retries): {}",
        elapsed(snapshot.preparation_ms),
        elapsed(snapshot.response_ms),
        elapsed(snapshot.first_activity_ms),
        elapsed(snapshot.time_to_first_token_ms),
        snapshot.request_attempts,
    )
}

fn format_turn_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        return format!("{seconds}s");
    }

    let minutes = seconds / 60;
    let remaining_seconds = seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remaining_seconds:02}s");
    }

    let hours = minutes / 60;
    let remaining_minutes = minutes % 60;
    format!("{hours}h {remaining_minutes:02}m {remaining_seconds:02}s")
}

fn short_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.0}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn arc_path(
    center: gpui::Point<Pixels>,
    radius: f32,
    stroke_width: f32,
    start_degrees: f32,
    sweep_degrees: f32,
) -> Option<gpui::Path> {
    let mut builder = PathBuilder::stroke(px(stroke_width));
    let steps = ((sweep_degrees.abs() / 4.0).ceil() as usize).max(1);
    builder.move_to(angle_point(center, radius, start_degrees));
    for step in 1..=steps {
        let angle = start_degrees + sweep_degrees * step as f32 / steps as f32;
        builder.line_to(angle_point(center, radius, angle));
    }
    builder.build().ok()
}

fn angle_point(center: gpui::Point<Pixels>, radius: f32, degrees: f32) -> gpui::Point<Pixels> {
    let radians = degrees.to_radians();
    point(
        center.x + px(radius * radians.cos()),
        center.y + px(radius * radians.sin()),
    )
}

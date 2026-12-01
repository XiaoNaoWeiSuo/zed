use agent::run_metrics::{AgentRequestSample, AgentRunMetrics};
use gpui::{Bounds, Entity, PathBuilder, Subscription, WindowId, canvas, fill, point, size};
use std::time::Instant;
use ui::{Tooltip, prelude::*};

pub(super) fn tooltip(
    metrics: Entity<AgentRunMetrics>,
    window_id: WindowId,
    metric: Metric,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView {
    move |window, cx| {
        let history = cx.new(|cx| MetricHistory {
            _subscription: cx.observe(&metrics, |_, _, cx| cx.notify()),
            metrics: metrics.clone(),
            window_id,
            metric,
        });
        Tooltip::element(move |_, _| history.clone().into_any_element())(window, cx)
    }
}

struct MetricHistory {
    metrics: Entity<AgentRunMetrics>,
    window_id: WindowId,
    metric: Metric,
    _subscription: Subscription,
}

impl Render for MetricHistory {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = self.metrics.read(cx);
        let metric = self.metric;
        let (mut values, unit): (Vec<Option<f64>>, &str) = match metric {
            Metric::Duration => (
                metrics
                    .active_turn_history(self.window_id)
                    .into_iter()
                    .flatten()
                    .map(|duration| Some(duration.as_secs_f64() * 1_000.))
                    .collect(),
                "turn",
            ),
            _ => (
                metrics
                    .active_request_history(self.window_id)
                    .into_iter()
                    .flatten()
                    .map(|sample| metric.request_value(sample))
                    .collect(),
                "request",
            ),
        };
        let latest_value = values.iter().rev().find_map(|value| *value);
        match metric {
            Metric::Ttft => {
                let current = metrics
                    .active_snapshot(self.window_id)
                    .and_then(|snapshot| snapshot.time_to_first_token_ms)
                    .map(|time| time as f64);
                if current.is_some() && current != latest_value {
                    values.push(current);
                }
            }
            Metric::Duration => {
                if let Some(current) = metrics
                    .active_user_turn_timing(self.window_id)
                    .and_then(|timing| timing.started_at)
                    .map(|started_at| {
                        Instant::now()
                            .saturating_duration_since(started_at)
                            .as_secs_f64()
                            * 1_000.
                    })
                    && latest_value.is_none_or(|latest| (latest - current).abs() > 1.0)
                {
                    values.push(Some(current));
                }
            }
            Metric::Cache | Metric::Decode => {}
        }
        let count = values.len();
        let slots = count.clamp(10, 100);
        let count_label = if count == 1 {
            format!("1 {unit}")
        } else {
            format!("{count} {unit}s")
        };
        let mut content = v_flex().w(px(256.)).gap_2().child(
            h_flex()
                .justify_between()
                .child(Label::new(metric.name()).size(LabelSize::Small))
                .child(muted_label(count_label)),
        );
        if values.iter().any(Option::is_some) {
            content = content.child(metric.chart(values, slots)).child(
                h_flex()
                    .pl(px(79.))
                    .pr(px(5.))
                    .justify_between()
                    .child(muted_label(format!("{} {unit}s earlier", slots - 1)))
                    .child(muted_label("Latest")),
            );
        } else {
            content = content.child(muted_label("No measurements yet"));
        }
        if let Some(detail) = metric.detail(metrics, self.window_id) {
            content = content.child(Label::new(detail).size(LabelSize::Small));
        }
        content
    }
}

#[derive(Clone, Copy)]
pub(super) enum Metric {
    Cache,
    Decode,
    Ttft,
    Duration,
}

impl Metric {
    fn name(self) -> &'static str {
        match self {
            Self::Cache => "Cache hit rate",
            Self::Decode => "Decode rate",
            Self::Ttft => "Time to first token",
            Self::Duration => "Turn duration",
        }
    }

    fn request_value(self, sample: &AgentRequestSample) -> Option<f64> {
        match self {
            Self::Cache => sample.cache_hit_rate.map(|rate| f64::from(rate) * 100.),
            Self::Decode => sample.tokens_per_second.map(f64::from),
            Self::Ttft => sample.time_to_first_token_ms.map(|time| time as f64),
            Self::Duration => None,
        }
    }

    fn detail(self, metrics: &AgentRunMetrics, window_id: WindowId) -> Option<String> {
        Some(match self {
            Self::Cache => "Share of input tokens served from the provider’s prompt cache.".to_string(),
            Self::Decode => "Output tokens per second after the first token, including reasoning tokens. Time to first token is excluded.".to_string(),
            Self::Ttft => {
                let snapshot = metrics.active_snapshot(window_id)?;
                let details = super::latency_tooltip(snapshot);
                if snapshot.provider.is_some() {
                    format!("The chart measures each request from its start to its first nonempty text.\n\n{details}")
                } else {
                    details
                }
            }
            Self::Duration => {
                if metrics.active_user_turn_timing(window_id)?.started_at.is_some() {
                    "Elapsed time for the current user message turn, including tools and approvals."
                } else {
                    "Total time for the most recent user message turn, including tools and approvals."
                }.to_string()
            }
        })
    }

    fn tick(self, value: f64) -> String {
        match self {
            Self::Cache => format!("{value:.0}%"),
            Self::Decode if value >= 1_000. => format!("{}k tok/s", value / 1_000.),
            Self::Decode => format!("{value} tok/s"),
            Self::Ttft | Self::Duration if value >= 60_000. => {
                format!("{:.2} min", value / 60_000.)
            }
            Self::Ttft | Self::Duration if value >= 1_000. => {
                format!("{} s", value / 1_000.)
            }
            Self::Ttft | Self::Duration => format!("{value:.0} ms"),
        }
    }

    fn chart(self, values: Vec<Option<f64>>, slots: usize) -> Div {
        let (floor, ceiling) = match self {
            Self::Cache => cache_axis(values.iter().flatten().copied()),
            Self::Decode | Self::Ttft | Self::Duration => {
                let peak = values.iter().flatten().copied().fold(0., f64::max);
                (0., axis_ceiling(peak))
            }
        };
        h_flex()
            .gap_2()
            .items_center()
            .child(
                v_flex()
                    .w(px(66.))
                    .h_full()
                    .justify_between()
                    .items_end()
                    .children(
                        [ceiling, (floor + ceiling) / 2., floor]
                            .map(|tick| muted_label(self.tick(tick))),
                    ),
            )
            .child(plot(values, slots, floor, ceiling).flex_1().h_full())
            .h(px(47.))
    }
}

fn cache_axis(values: impl Iterator<Item = f64>) -> (f64, f64) {
    let (lowest, highest) = values.fold((100_f64, 0_f64), |(lowest, highest), value| {
        (lowest.min(value), highest.max(value))
    });
    let floor = (((lowest - 1.) / 5.).floor() * 5.).clamp(0., 90.);
    let ceiling = (((highest + 1.) / 5.).ceil() * 5.).clamp(floor + 10., 100.);
    (floor, ceiling)
}

fn axis_ceiling(peak: f64) -> f64 {
    let half = (peak / 2.).max(0.5);
    let magnitude = 10_f64.powf(half.log10().floor());
    let step = [1., 2., 2.5, 5., 10.]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|step| *step >= half)
        .unwrap_or(half);
    2. * step
}

fn muted_label(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::XSmall).color(Color::Muted)
}

fn plot(values: Vec<Option<f64>>, slots: usize, floor: f64, ceiling: f64) -> gpui::Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let colors = cx.theme().colors();
            let inset = px(5.);
            let width = (bounds.size.width - inset * 2.).max(px(0.));
            let height = (bounds.size.height - inset * 2.).max(px(0.));
            let origin = bounds.origin + point(inset, inset);
            for fraction in [0., 0.5, 1.] {
                window.paint_quad(fill(
                    Bounds::new(
                        point(origin.x, origin.y + height * fraction),
                        size(width, px(1.)),
                    ),
                    colors.border,
                ));
            }
            let color = Color::Accent.color(cx);
            let mut line = PathBuilder::stroke(px(1.5));
            let mut previous = false;
            let offset = slots.saturating_sub(values.len());
            for (index, value) in values.iter().enumerate() {
                let Some(value) = value else {
                    previous = false;
                    continue;
                };
                let position = point(
                    origin.x + width * ((offset + index) as f32 / (slots - 1) as f32),
                    origin.y + height * ((ceiling - value) / (ceiling - floor)) as f32,
                );
                if previous {
                    line.line_to(position);
                } else {
                    line.move_to(position);
                }
                previous = true;
                window.paint_quad(fill(
                    Bounds::new(position - point(px(1.5), px(1.5)), size(px(3.), px(3.))),
                    color,
                ));
            }
            if let Ok(path) = line.build() {
                window.paint_path(path, color);
            }
        },
    )
}

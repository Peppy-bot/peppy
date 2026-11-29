//! `peppy stack benchmark`: thin client that drives the `stack_benchmark`
//! action on the daemon and renders the per-interface latency report as one
//! table of synthetic probes (svc-probe / act-probe / node-probe):
//! messaging-path *round-trips* carrying schema-sized payloads, excluding any
//! handler execution. Clock-independent. A topic edge's node-probe targets
//! the producer node's framework, not the topic itself.
//!
//! Benchmarking never triggers a real handler, never publishes onto a real
//! topic, and never creates a goal. The rate, the losses and the delivery
//! latency of the live messages of each topic are what `peppy stack topics`
//! shows.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use core_node_api::encoding::{
    DEFAULT_SAMPLES, InterfaceLatency, MeasurementKind, StackBenchmarkFeedback, StackBenchmarkGoal,
    StackBenchmarkResult,
};
use latency_report::baseline::{self, StoredStats};
use latency_report::environment::CpuEnvironment;
use latency_report::format::{fmt_delta, fmt_duration};
use peppylib::core_node::transport::send_goal;
use tracing::info;

use super::super::action_poll::{AfterGoal, CtrlC, FollowedGoal, poll_action_to_completion};
use super::super::node::TimeoutConfig;
use crate::commands::colors::{
    BINDING_COLOR, MEASURE_ACTION_COLOR, MEASURE_NODE_COLOR, MEASURE_SERVICE_COLOR, NODE_COLOR,
    paint,
};
use crate::commands::table::{render_table, wrap};
use crate::commands::{CALLER_INSTANCE_ID, GOAL_TIMEOUT, SCROLLING_OUTPUT_LINES};
use crate::context::AppContext;
use crate::error::{Error, Result};
use crate::terminal::ScrollingOutput;

/// Subdirectory under `target/` for this command's same-machine baseline.
const BASELINE_SUBDIR: &str = "stack-benchmark";
/// Idle watchdog: the daemon emits feedback per edge; a long gap means a hang.
/// Generous because a single dead edge can take a few probe timeouts to skip.
const CLI_IDLE_TIMEOUT: Duration = Duration::from_mins(5);
/// Absolute ceiling so the command can never wedge forever.
const CLI_MAX_TIMEOUT: Duration = Duration::from_hours(1);

pub(super) fn benchmark(
    ctx: &Arc<AppContext>,
    samples: u32,
    warmup: u32,
    per_sample_timeout_ms: u64,
) -> Result<()> {
    crate::commands::block_on(benchmark_async(ctx, samples, warmup, per_sample_timeout_ms))
}

async fn benchmark_async(
    ctx: &Arc<AppContext>,
    samples: u32,
    warmup: u32,
    per_sample_timeout_ms: u64,
) -> Result<()> {
    let conn = ctx.connect_to_daemon().await?;

    let goal = StackBenchmarkGoal::new(samples, warmup, per_sample_timeout_ms);

    // The daemon resolves 0 to DEFAULT_SAMPLES when it decodes the goal, so mirror
    // that here for every place we show the count to the user. The goal keeps the
    // raw value as the "use the default" sentinel on the wire.
    let effective_samples = if samples == 0 {
        DEFAULT_SAMPLES
    } else {
        samples
    };

    info!(
        "Benchmarking stack on daemon '{}' ({} samples, {} warmup per interface)",
        conn.target_core_node, effective_samples, warmup
    );

    let mut action_handle = send_goal(
        &goal,
        conn.messenger,
        &conn.core_node_name,
        CALLER_INSTANCE_ID,
        Some(&conn.target_core_node),
        GOAL_TIMEOUT,
    )
    .await
    .map_err(|e| Error::ExecutionFailed(format!("Failed to send benchmark goal: {e}")))?;

    crate::commands::action_poll::accepted_goal(&action_handle, "Benchmark")?;

    // Drain feedback (progress lines) until the daemon ends the goal.
    let timeouts = TimeoutConfig {
        idle_secs: CLI_IDLE_TIMEOUT.as_secs(),
        max_secs: CLI_MAX_TIMEOUT.as_secs(),
        flags: false,
    };
    let mut scrolling = ScrollingOutput::new(SCROLLING_OUTPUT_LINES);
    let result = poll_action_to_completion(
        conn.messenger,
        &mut action_handle,
        &timeouts,
        &mut scrolling,
        |payload, output| {
            if let Ok(feedback) = StackBenchmarkFeedback::decode(payload) {
                output.add_line(&feedback.line);
            }
        },
        |payload| {
            StackBenchmarkResult::decode(payload)
                .map_err(|e| format!("Failed to decode benchmark result: {e}"))
        },
        &FollowedGoal {
            doing: "Benchmark",
            log_path: None,
        },
        AfterGoal::CommandEnds,
        &mut CtrlC::listen(),
    )
    .await?;

    render_report(&result, effective_samples);
    Ok(())
}

/// Stable per-row key for the same-machine baseline.
fn row_key(row: &InterfaceLatency) -> String {
    format!(
        "{}|{}|{}",
        row.edge_label(),
        row.link_id,
        row.measurement.as_str()
    )
}

fn measurement_label(kind: MeasurementKind) -> &'static str {
    match kind {
        MeasurementKind::ServiceProbe => "svc-probe",
        MeasurementKind::ActionProbe => "act-probe",
        MeasurementKind::NodeProbe => "node-probe",
    }
}

/// Distinct color per measurement kind so the `measure` column reads at a glance:
/// blue service-probe, magenta action-probe, cyan node-probe. The legend
/// paints the same labels the same way as a key.
fn measurement_color(kind: MeasurementKind) -> &'static str {
    match kind {
        MeasurementKind::ServiceProbe => MEASURE_SERVICE_COLOR,
        MeasurementKind::ActionProbe => MEASURE_ACTION_COLOR,
        MeasurementKind::NodeProbe => MEASURE_NODE_COLOR,
    }
}

/// How wide the `note` column may grow before its text wraps to a new physical
/// line within the box cell. Keeps a long note (e.g. a probe's payload summary)
/// from widening the whole table on a narrow terminal.
const NOTE_WRAP_COLS: usize = 18;

/// The `edge` cell, tinted with the shared `stack` palette and wrapped onto
/// three lines so the (often long) node identities never force a wide column:
/// the consumer, then the kind arrow + producer (`➔` for an interface-
/// implementation edge, `→` for a direct one), then the consumed interface indented
/// beneath the producer. The column then only needs to fit the widest single
/// node label rather than the whole `from → to/iface` string. Node labels are
/// cyan, as `stack list` colors them. Mirrors [`InterfaceLatency::edge_label`]
/// but colored and wrapped; the plain `edge_label` still backs the baseline key.
fn edge_cell(row: &InterfaceLatency, colorize: bool) -> String {
    let arrow = if row.via_contract.is_some() {
        "➔"
    } else {
        "→"
    };
    format!(
        "{}\n{arrow} {}\n  /{}",
        paint(
            colorize,
            NODE_COLOR,
            &format!("{}:{}", row.from_node, row.from_tag)
        ),
        paint(
            colorize,
            NODE_COLOR,
            &format!("{}:{}", row.to_node, row.to_tag)
        ),
        row.interface_name,
    )
}

fn render_report(result: &StackBenchmarkResult, samples: u32) {
    let colorize = crate::terminal::colors_enabled();
    let env = CpuEnvironment::detect();
    println!("\nenv: {}", env.summary_line());
    if env.is_noisy() {
        println!(
            "note: turbo and/or shared-host load make absolute latency swing run-to-run. \
             For stable comparisons use a quiet host with turbo disabled."
        );
    }

    if result.rows.is_empty() {
        println!("\nNo interface edges found in the running stack; nothing to benchmark.");
        return;
    }

    let baseline_path = baseline::baseline_path(BASELINE_SUBDIR);
    let previous = baseline::load(&baseline_path);

    let rows: Vec<&InterfaceLatency> = result.rows.iter().collect();
    let table = render_report_table(
        &rows,
        &previous,
        colorize,
        samples,
        crate::terminal::stdout_width(),
    );
    print!("{table}");

    println!("{}", benchmark_legend(colorize));

    // Persist this run's stats as the same-machine baseline for the next run's
    // Δp50 column. Only rows that actually measured (count > 0) update it.
    let mut current: BTreeMap<String, StoredStats> = previous;
    for row in &result.rows {
        if row.count > 0 {
            current.insert(
                row_key(row),
                StoredStats {
                    p50_ns: row.p50_ns,
                    p90_ns: row.p90_ns,
                    mean_ns: row.mean_ns,
                },
            );
        }
    }
    if let Err(err) = baseline::save(&baseline_path, &current) {
        eprintln!(
            "warning: failed to save latency baseline to {}: {err}",
            baseline_path.display()
        );
    }
}

/// The table of the probes under its title: what its rows measure, and over
/// how many samples per interface.
fn render_report_table(
    rows: &[&InterfaceLatency],
    previous: &BTreeMap<String, StoredStats>,
    colorize: bool,
    samples: u32,
    max_width: Option<usize>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "\nSynthetic probes: handler-free round-trips, schema-sized payloads \
         ({samples} samples/interface)"
    );
    let rows = display_rows(rows, previous, colorize);
    render_table(&mut out, &HEADERS, &[rows], max_width);
    out
}

/// Column headers of the table of the probes.
const HEADERS: [&str; 9] = [
    "edge", "binding", "measure", "p50", "p90", "mean", "n", "Δp50", "note",
];

/// Footnote legend beneath the table: one category per block, its variants
/// aligned on their own lines so a reader can scan each meaning instead of
/// parsing a run-on sentence. The `measure` labels are painted in the same
/// colors as the `measure` column so the legend doubles as a color key. The
/// leading `\` swallows the newline after the opening quote so the text starts at
/// `Legend:`.
fn benchmark_legend(colorize: bool) -> String {
    let svc = paint(colorize, MEASURE_SERVICE_COLOR, "svc-probe ");
    let act = paint(colorize, MEASURE_ACTION_COLOR, "act-probe ");
    let node = paint(colorize, MEASURE_NODE_COLOR, "node-probe");
    format!(
        "\
Legend:
  edge       →  direct dependency (depends_on.nodes)
             ➔  resolved through contract implementation (the note names the contract)
  synthetic  round-trips on a single clock; the producer's framework replies and
             handlers never run, with payloads sized from the message schema
             {svc}  round-trip to the service
             {act}  round-trip to the action's goal service (no goal is created)
             {node}  topic edge: round-trip to the producer node's framework,
                         reply sized from the topic schema (the topic itself is
                         never published; topic QoS does not apply)
  binding    the dependency binding this edge was measured through; a node can
             consume the same interface from one producer via several bindings
  note       the contract (➔ edges) and, for probe rows, the measured payload
             sizes (request → response; `≥` = schema lower bound)
  Δp50       median vs the previous run on this machine

Benchmarking never triggers a real handler, never publishes onto a real topic,
and never creates a goal. `peppy stack topics` shows the rate, the losses and
the delivery latency of the live messages of each topic."
    )
}

/// Build the box-table data rows (one per measured row), tinted with the shared
/// `stack` palette and with the wide `edge`/`note` cells wrapped. `previous`
/// supplies the Δp50 baseline. The cells follow [`HEADERS`]. Pure (no IO) so
/// it can be unit-tested.
fn display_rows(
    rows: &[&InterfaceLatency],
    previous: &BTreeMap<String, StoredStats>,
    colorize: bool,
) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| {
            let delta = match previous.get(&row_key(row)).map(|s| s.p50_ns) {
                Some(prev) if prev > 0 => fmt_delta(row.p50_ns, prev),
                _ => "-".to_string(),
            };
            let dur = |ns: u64| {
                if row.count == 0 {
                    "-".to_string()
                } else {
                    fmt_duration(Duration::from_nanos(ns))
                }
            };
            // The `➔` arrow + legend already say "via contract implementation",
            // so the note only names the contract (tinted like the labels it
            // relates), followed by any measurement diagnostic / payload summary.
            // Wrapped so a long note doesn't widen the whole table.
            let iface = row
                .via_contract
                .as_deref()
                .map(|i| paint(colorize, NODE_COLOR, i));
            let note = match (iface, &row.note) {
                (Some(iface), Some(n)) => format!("{iface}; {n}"),
                (Some(iface), None) => iface,
                (None, Some(n)) => n.clone(),
                (None, None) => String::new(),
            };
            let measure = paint(
                colorize,
                measurement_color(row.measurement),
                measurement_label(row.measurement),
            );
            vec![
                edge_cell(row, colorize),
                paint(colorize, BINDING_COLOR, &row.link_id),
                measure,
                dur(row.p50_ns),
                dur(row.p90_ns),
                dur(row.mean_ns),
                row.count.to_string(),
                delta,
                wrap(&note, NOTE_WRAP_COLS),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_node_api::encoding::InterfaceKind;
    use unicode_width::UnicodeWidthStr;

    #[expect(
        clippy::too_many_arguments,
        reason = "a test helper takes each value that a test varies as one argument"
    )]
    fn row(
        from: &str,
        to: &str,
        interface: &str,
        link_id: &str,
        via: Option<&str>,
        kind: InterfaceKind,
        measurement: MeasurementKind,
        note: Option<&str>,
    ) -> InterfaceLatency {
        InterfaceLatency {
            from_node: from.to_string(),
            from_tag: "v1".to_string(),
            to_node: to.to_string(),
            to_tag: "v1".to_string(),
            interface_name: interface.to_string(),
            link_id: link_id.to_string(),
            via_contract: via.map(str::to_string),
            kind,
            measurement,
            p50_ns: 5_500_000,
            p90_ns: 7_550_000,
            mean_ns: 5_610_000,
            count: 200,
            samples_ns: vec![],
            note: note.map(str::to_string),
        }
    }

    /// Rows mirroring the real stack: a direct action edge, a
    /// contract-implementation service-probe edge whose payload note is long
    /// enough to exercise wrapping, and the node-probe of a
    /// contract-implementation topic edge.
    fn sample_rows() -> Vec<InterfaceLatency> {
        vec![
            row(
                "my_python_robot_backbone",
                "my_python_robot_arm",
                "move_arm",
                "right_robot_arm",
                None,
                InterfaceKind::Action,
                MeasurementKind::ActionProbe,
                None,
            ),
            row(
                "my_python_robot_brain",
                "uvc_camera_python_mock",
                "video_stream_info",
                "camera",
                Some("uvc_camera:v1"),
                InterfaceKind::Service,
                MeasurementKind::ServiceProbe,
                Some("payload 64B → 4.0KB (rebuild producer for sized replies)"),
            ),
            row(
                "uvc_camera_video_reconstruction_rust",
                "uvc_camera_python_mock",
                "video_stream",
                "camera",
                Some("uvc_camera:v1"),
                InterfaceKind::Topic,
                MeasurementKind::NodeProbe,
                Some("payload 0B → ≥56B"),
            ),
        ]
    }

    /// The rows of `rows` as `render_report` hands them to the table.
    fn borrowed(rows: &[InterfaceLatency]) -> Vec<&InterfaceLatency> {
        rows.iter().collect()
    }

    #[test]
    fn edge_cell_wraps_onto_three_lines_with_kind_arrow() {
        let rows = sample_rows();
        // Direct edge uses the light arrow; consumer / arrow + producer /
        // indented interface, so no single line carries the full path.
        let direct = edge_cell(&rows[0], false);
        assert_eq!(
            direct,
            "my_python_robot_backbone:v1\n→ my_python_robot_arm:v1\n  /move_arm"
        );
        // Contract-implementation edge uses the heavy arrow.
        let contract_edge = edge_cell(&rows[2], false);
        assert_eq!(
            contract_edge,
            "uvc_camera_video_reconstruction_rust:v1\n➔ uvc_camera_python_mock:v1\n  /video_stream"
        );
    }

    #[test]
    fn note_names_interface_and_wraps_long_payload_note() {
        let rows = sample_rows();
        let displayed = display_rows(&borrowed(&rows), &BTreeMap::new(), false);
        // A direct edge with no diagnostic has an empty note.
        assert_eq!(displayed[0][8], "");
        // The svc-probe row's note leads with the interface, then the wrapped
        // payload summary.
        let note = &displayed[1][8];
        assert!(note.starts_with("uvc_camera:v1;"));
        assert!(note.contains('\n'), "long note should wrap");
        assert!(
            note.lines()
                .all(|l| UnicodeWidthStr::width(l) <= NOTE_WRAP_COLS),
            "every note line within wrap width:\n{note}"
        );
    }

    #[test]
    fn the_measure_cell_names_the_probe_in_its_own_color() {
        let rows = sample_rows();
        // Without color the third cell is the plain measure label.
        let plain = display_rows(&borrowed(&rows), &BTreeMap::new(), false);
        assert_eq!(plain[0][2], "act-probe");
        assert_eq!(plain[1][2], "svc-probe");
        assert_eq!(plain[2][2], "node-probe");
        // With color each kind carries its own distinct code.
        let colored = display_rows(&borrowed(&rows), &BTreeMap::new(), true);
        assert!(colored[0][2].starts_with(MEASURE_ACTION_COLOR));
        assert!(colored[1][2].starts_with(MEASURE_SERVICE_COLOR));
        assert!(colored[2][2].starts_with(MEASURE_NODE_COLOR));
        let colors = [
            MEASURE_ACTION_COLOR,
            MEASURE_SERVICE_COLOR,
            MEASURE_NODE_COLOR,
        ];
        for (i, a) in colors.iter().enumerate() {
            for b in &colors[i + 1..] {
                assert_ne!(a, b, "measure colors must be pairwise distinct");
            }
        }
    }

    #[test]
    fn legend_color_key_stays_aligned_and_plain_when_uncolored() {
        // Painting the labels must not shift their printed width: the colored and
        // plain legends agree once escape codes are stripped, and the plain legend
        // carries none. (The renderer strips ANSI before measuring, so equal
        // visible width = aligned.)
        let plain = benchmark_legend(false);
        assert!(
            !plain.contains('\x1b'),
            "no-color legend must be escape-free"
        );
        let stripped = benchmark_legend(true)
            .replace(MEASURE_SERVICE_COLOR, "")
            .replace(MEASURE_ACTION_COLOR, "")
            .replace(MEASURE_NODE_COLOR, "")
            .replace(crate::commands::colors::RESET, "");
        assert_eq!(stripped, plain, "color codes must be width-neutral");
        // The legend names each measurement label, the safety guarantee and
        // the command that measures the live messages.
        for label in ["svc-probe", "act-probe", "node-probe"] {
            assert!(plain.contains(label), "legend missing {label}");
        }
        assert!(plain.contains("never publishes onto a real topic"));
        assert!(plain.contains("`peppy stack topics`"));
    }

    #[test]
    fn the_report_table_renders_under_its_title() {
        let rows = sample_rows();
        let previous = BTreeMap::new();
        let mut expected = String::from(
            "\nSynthetic probes: handler-free round-trips, schema-sized payloads \
             (200 samples/interface)\n",
        );
        render_table(
            &mut expected,
            &HEADERS,
            &[display_rows(&borrowed(&rows), &previous, false)],
            None,
        );
        assert_eq!(
            render_report_table(&borrowed(&rows), &previous, false, 200, None),
            expected
        );
    }

    #[test]
    fn the_table_renders_a_box_and_stays_narrow() {
        let rows = sample_rows();
        let mut out = String::new();
        render_table(
            &mut out,
            &HEADERS,
            &[display_rows(&borrowed(&rows), &BTreeMap::new(), false)],
            None,
        );

        // Box-drawing borders like `stack list`.
        assert!(out.contains('┌') && out.contains('│') && out.contains('└'));
        // Headers present.
        for h in HEADERS {
            assert!(out.contains(h), "missing header {h}");
        }
        // Every rendered line shares one display width (aligned box) and the
        // wrapped layout keeps the whole table comfortably under a wide column.
        let widths: Vec<usize> = out
            .lines()
            .filter(|l| l.starts_with(['┌', '├', '└', '│']))
            .map(UnicodeWidthStr::width)
            .collect();
        assert!(
            widths
                .array_windows()
                .all(|[previous, next]| previous == next),
            "box lines misaligned: {widths:?}"
        );
        let table_width = widths.first().copied().unwrap_or(0);
        assert!(
            table_width <= 145,
            "table too wide ({table_width} cols) for a small terminal"
        );
    }
}

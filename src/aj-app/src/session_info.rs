//! Frontend-agnostic thread info digest.
//!
//! Turns an [`aj_wire::SessionInfo`] into an ordered list of [`InfoRow`]s:
//! labelled sections, key/value pairs, and blank spacers between
//! sections. The frontend renders these rows as styled spans; keeping
//! the digest here keeps its content independent of how it is drawn.

use aj_session::SessionStats;
use aj_wire::{SessionInfo, UsageBucket};
use chrono::{DateTime, Utc};

/// Copy all recorded session facts into their wire representation.
pub fn to_wire(stats: &SessionStats) -> aj_wire::SessionInfo {
    aj_wire::SessionInfo {
        session_id: stats.session_id.clone(),
        path: stats.path.clone(),
        project: stats.project.clone(),
        created_at: stats.created_at,
        last_activity: stats.last_activity,
        size_bytes: stats.size_bytes,
        total_entries: stats.total_entries,
        user_messages: stats.user_messages,
        predecessors: stats
            .predecessors
            .iter()
            .map(|p| aj_wire::PredecessorUsage {
                id: p.id,
                tag: p.tag.clone(),
                tokens: p.usage.total_tokens,
                cost: p.usage.cost.total,
                unpriced: p.unpriced,
            })
            .collect(),
        assistant_messages: stats.assistant_messages,
        tool_results: stats.tool_results,
        tool_calls: stats.tool_calls,
        tool_call_counts: stats.tool_call_counts.clone(),
        subagents: stats.subagents,
        compactions: stats.compactions,
        usage: stats.usage.clone(),
        usage_breakdown: stats
            .usage_breakdown
            .iter()
            .map(|bucket| aj_wire::UsageBucket {
                provider: bucket.provider.clone(),
                model: bucket.model.clone(),
                account: bucket.account.clone(),
                usage: bucket.usage.clone(),
                responses: bucket.responses,
                unpriced_responses: bucket.unpriced_responses,
            })
            .collect(),
        compaction_usage: stats.compaction_usage.clone(),
        settings: aj_wire::RecordedSettings {
            oracle_model: stats
                .settings
                .oracle_model
                .clone()
                .map(|(api, name)| aj_wire::RecordedModel { api, name }),
            oracle_thinking: stats.settings.oracle_thinking.clone(),
            oracle_speed: stats.settings.oracle_speed.clone(),
            oracle_verbosity: stats.settings.oracle_verbosity.clone(),
            model: stats
                .settings
                .model
                .as_ref()
                .map(|(api, name)| aj_wire::RecordedModel {
                    api: api.clone(),
                    name: name.clone(),
                }),
            accounts: stats.settings.accounts.clone(),
            thinking: stats.settings.thinking.clone(),
            speed: stats.settings.speed.clone(),
            verbosity: stats.settings.verbosity.clone(),
        },
        thread_env: stats.session_env.clone(),
    }
}

pub struct Contribution {
    pub label: String,
    pub tokens: String,
    pub cost: String,
}

/// One section heading, lineage table, key/value pair, environment pair or spacer.
///
/// Environment text stays typed until the frontend's terminal boundary because
/// its validation permits arbitrary non-NUL values and almost-arbitrary keys.
/// A terminal frontend must quote and escape it rather than applying the
/// display rules used for ordinary digest fields.
pub enum InfoRow {
    Lineage {
        predecessors: Vec<Contribution>,
        current: Contribution,
        total: Contribution,
    },
    Header(String),
    Kv {
        key: String,
        value: String,
    },
    Env {
        key: String,
        value: String,
    },
    Blank,
}

fn kv(key: &str, value: &str) -> InfoRow {
    InfoRow::Kv {
        key: key.to_string(),
        value: value.to_string(),
    }
}

/// Identity and location from the client directory at the time of the request.
#[derive(Default)]
pub struct ThreadHeading {
    pub id: Option<aj_session::ThreadId>,
    pub label: String,
    pub tag: Option<String>,
    pub parent: Option<String>,
    pub directory: Option<String>,
}

fn lineage(stats: &SessionInfo, heading: &ThreadHeading) -> InfoRow {
    let labels = crate::directory::ThreadLabels::from_ids(
        stats.predecessors.iter().map(|p| p.id).chain(heading.id),
    );
    let contribution = |label: String, count, cost, unknown| Contribution {
        label,
        tokens: tokens(count),
        cost: match (unknown, cost) {
            (true, 0.0) => "unpriced".into(),
            (true, _) => format!("{} + unpriced", cost_label(cost)),
            _ => cost_label(cost),
        },
    };
    let mut count = stats.usage.total_tokens;
    let mut cost = stats.usage.cost.total;
    let mut unknown = stats
        .usage_breakdown
        .iter()
        .any(|b| b.unpriced_responses > 0)
        || (stats.compaction_usage.total_tokens > 0 && stats.compaction_usage.cost.total == 0.0);
    let name = heading.tag.as_ref().unwrap_or(&heading.label);
    let current = contribution(format!("● {name}"), count, cost, unknown);
    let predecessors = stats
        .predecessors
        .iter()
        .map(|p| {
            count += p.tokens;
            cost += p.cost;
            unknown |= p.unpriced;
            let label = p
                .tag
                .clone()
                .unwrap_or_else(|| format!("#{}", labels.label(p.id)));
            contribution(label, p.tokens, p.cost, p.unpriced)
        })
        .collect();
    InfoRow::Lineage {
        predecessors,
        current,
        total: contribution("Total".into(), count, cost, unknown),
    }
}

/// Facts for one user thread.
pub fn digest(stats: &SessionInfo, heading: &ThreadHeading) -> Vec<InfoRow> {
    let mut rows = vec![
        InfoRow::Header("Thread".into()),
        kv("tag", heading.tag.as_deref().unwrap_or("(none)")),
    ];
    if let Some(parent) = &heading.parent {
        rows.push(kv("forked from", parent));
    }
    if let Some(directory) = &heading.directory {
        rows.push(kv("directory", directory));
    }
    rows.extend([
        kv("project", project_name(stats)),
        kv("created", &timestamp(stats.created_at, "(unknown)")),
        kv("last activity", &timestamp(stats.last_activity, "(none)")),
        kv("prompts", &stats.user_messages.to_string()),
        InfoRow::Blank,
        InfoRow::Header("Usage".into()),
    ]);
    if !stats.predecessors.is_empty() {
        rows.extend([
            lineage(stats, heading),
            InfoRow::Blank,
            InfoRow::Header("This thread".into()),
        ]);
    }
    rows.extend([
        kv("cost", &cost_summary(stats)),
        kv("total tokens", &tokens(stats.usage.total_tokens)),
        kv("input", &tokens(stats.usage.input)),
        kv("output", &tokens(stats.usage.output)),
        kv("cache read", &tokens(stats.usage.cache_read)),
        kv("cache write", &tokens(stats.usage.cache_write)),
        kv("of which compaction", &compaction_label(stats)),
    ]);

    if !stats.usage_breakdown.is_empty() {
        rows.extend([InfoRow::Blank, InfoRow::Header("Usage by model".into())]);
        for bucket in &stats.usage_breakdown {
            rows.push(kv(&bucket_key(bucket), &bucket_value(bucket)));
        }
    }

    if stats.tool_calls > 0 {
        rows.extend([
            InfoRow::Blank,
            InfoRow::Header(format!("Tool calls ({})", stats.tool_calls)),
        ]);
        for (name, count) in &stats.tool_call_counts {
            rows.push(kv(name, &count.to_string()));
        }
    }
    rows.extend([
        InfoRow::Blank,
        InfoRow::Header("Thread settings".to_string()),
        kv("model", &model_label(stats)),
        kv(
            "thinking",
            stats.settings.thinking.as_deref().unwrap_or("(default)"),
        ),
        kv(
            "speed",
            stats.settings.speed.as_deref().unwrap_or("(default)"),
        ),
        kv(
            "verbosity",
            stats.settings.verbosity.as_deref().unwrap_or("(default)"),
        ),
        InfoRow::Blank,
        InfoRow::Header("Thread Oracle settings".to_string()),
        kv(
            "model",
            &stats
                .settings
                .oracle_model
                .as_ref()
                .map(|model| format!("{} / {}", model.api, model.name))
                .unwrap_or_else(|| "(default)".to_string()),
        ),
        kv(
            "thinking",
            stats
                .settings
                .oracle_thinking
                .as_deref()
                .unwrap_or("(default)"),
        ),
        kv(
            "verbosity",
            stats
                .settings
                .oracle_verbosity
                .as_deref()
                .unwrap_or("(default)"),
        ),
    ]);

    if let Some(env) = &stats.thread_env {
        rows.push(InfoRow::Blank);
        rows.push(InfoRow::Header("Thread environment".to_string()));
        for (key, value) in env {
            rows.push(InfoRow::Env {
                key: key.clone(),
                value: value.clone(),
            });
        }
    }

    rows.extend([InfoRow::Blank, InfoRow::Header("Details".into())]);
    if let Some(id) = heading.id {
        rows.push(kv("thread", &id.to_string()));
    }
    rows.push(kv("session", &stats.session_id));
    rows.push(kv("file", &stats.path.display().to_string()));
    if let Some(bytes) = stats.size_bytes {
        rows.push(kv("transcript size", &size_label(bytes)));
    }
    rows.push(kv("responses", &stats.assistant_messages.to_string()));
    rows.push(kv("tool results", &stats.tool_results.to_string()));
    rows
}

fn project_name(stats: &SessionInfo) -> &str {
    if stats.project.is_empty() {
        "(unknown)"
    } else {
        &stats.project
    }
}

fn model_label(stats: &SessionInfo) -> String {
    match &stats.settings.model {
        Some(model) => format!("{} / {}", model.api, model.name),
        None => "(default)".to_string(),
    }
}

fn timestamp(value: Option<DateTime<Utc>>, fallback: &str) -> String {
    match value {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        None => fallback.to_string(),
    }
}

fn tokens(count: u64) -> String {
    let digits = count.to_string();
    if digits.len() < 5 {
        return digits;
    }
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn size_label(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{} KB", b / 1024),
        b => format!("{} MB", b / (1024 * 1024)),
    }
}

/// Format a recorded dollar cost to four decimal places.
///
/// Four places keep a sub-cent amount visible, matching the HTML export's
/// cost line.
fn cost_label(total: f64) -> String {
    format!("${total:.4}")
}

fn cost_summary(stats: &SessionInfo) -> String {
    let mut label = cost_label(stats.usage.cost.total);
    let responses: usize = stats.usage_breakdown.iter().map(|b| b.responses).sum();
    let unpriced: usize = stats
        .usage_breakdown
        .iter()
        .map(|b| b.unpriced_responses)
        .sum();
    if unpriced > 0 {
        label.push_str(&format!(" · {unpriced} of {responses} responses unpriced"));
    }
    label
}

fn bucket_key(bucket: &UsageBucket) -> String {
    let provider = without_control_characters(&bucket.provider);
    let model = without_control_characters(&bucket.model);
    let key = format!("{provider} / {model}");
    let key = match &bucket.account {
        Some(account) if account.is_empty() => format!("{key} (Unnamed account)"),
        Some(account) => format!("{key} ({})", without_control_characters(account)),
        None => key,
    };
    let speed =
        without_control_characters(bucket.usage.served_speed.as_deref().unwrap_or("unknown"));
    format!("{key} [{speed}]")
}

fn without_control_characters(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

fn bucket_value(bucket: &UsageBucket) -> String {
    let cost = if bucket.unpriced_responses > 0 && bucket.unpriced_responses == bucket.responses {
        "unpriced".to_string()
    } else {
        cost_label(bucket.usage.cost.total)
    };
    let mut value = format!("{} tokens · {cost}", tokens(bucket.usage.total_tokens));
    if bucket.unpriced_responses > 0 && bucket.unpriced_responses < bucket.responses {
        value.push_str(&format!(" · {} unpriced", bucket.unpriced_responses));
    }
    value
}

/// The compaction share of the session's spend, as runs, tokens and
/// dollars.
///
/// Compaction is the one cost with no message behind it, so without a
/// line of its own it is spend the reader cannot attribute to anything
/// they remember doing.
fn compaction_label(stats: &SessionInfo) -> String {
    let runs = stats.compactions;
    if runs == 0 {
        return "(none)".to_string();
    }
    let plural = if runs == 1 { "run" } else { "runs" };
    let usage = &stats.compaction_usage;
    format!(
        "{runs} {plural}, {} tokens, {}",
        tokens(usage.total_tokens),
        cost_label(usage.cost.total)
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use aj_models::types::{Usage, UsageCost};
    use aj_session::{RecordedSettings, UsageBucket};

    use super::*;

    fn sample_stats() -> SessionStats {
        SessionStats {
            session_id: "2026-06-19-14-22-03-512".to_string(),
            path: PathBuf::from("/home/u/.aj/sessions.sqlite3"),
            project: "home-u-proj".to_string(),
            created_at: None,
            last_activity: None,
            size_bytes: Some(48 * 1024),
            total_entries: 127,
            user_messages: 15,
            predecessors: vec![],
            assistant_messages: 18,
            tool_results: 30,
            tool_calls: 31,
            tool_call_counts: vec![("read_file".to_string(), 12), ("Bash".to_string(), 8)],
            subagents: 2,
            compactions: 1,
            usage: Usage {
                input: 1_000,
                output: 2_000,
                cache_read: 500,
                cache_write: 250,
                total_tokens: 3_750,
                served_speed: None,
                cost: UsageCost {
                    input: 0.10,
                    output: 0.20,
                    cache_read: 0.01,
                    cache_write: 0.02,
                    total: 0.33,
                },
            },
            usage_breakdown: vec![
                UsageBucket {
                    provider: "anthropic".to_string(),
                    model: "claude-sonnet-4-5".to_string(),
                    account: None,
                    usage: Usage {
                        input: 700,
                        output: 1_200,
                        cache_read: 300,
                        cache_write: 50,
                        total_tokens: 2_250,
                        served_speed: None,
                        cost: UsageCost {
                            input: 0.08,
                            output: 0.18,
                            cache_read: 0.02,
                            cache_write: 0.02,
                            total: 0.30,
                        },
                    },
                    responses: 12,
                    unpriced_responses: 0,
                },
                UsageBucket {
                    provider: "open\nai".to_string(),
                    model: "gpt-\r5".to_string(),
                    account: Some("wo\u{7}rk".to_string()),
                    usage: Usage {
                        input: 300,
                        output: 800,
                        cache_read: 200,
                        cache_write: 200,
                        total_tokens: 1_500,
                        served_speed: None,
                        cost: UsageCost {
                            input: 0.02,
                            output: 0.005,
                            cache_read: 0.003,
                            cache_write: 0.002,
                            total: 0.03,
                        },
                    },
                    responses: 6,
                    unpriced_responses: 0,
                },
            ],
            compaction_usage: Usage::default(),
            settings: RecordedSettings {
                accounts: Default::default(),
                model: Some(("anthropic".to_string(), "claude-sonnet-4-5".to_string())),
                thinking: Some("medium".to_string()),
                speed: None,
                verbosity: None,
                oracle_model: None,
                oracle_thinking: None,
                oracle_speed: None,
                oracle_verbosity: None,
            },
            session_env: None,
        }
    }

    /// Render the digest to a `(kind, key, value)` view so the order,
    /// section headers, formatted values, and the blank spacers between
    /// sections can all be asserted from one pass.
    #[derive(Debug, PartialEq)]
    enum RowView {
        Header(String),
        Kv(String, String),
        Env(String, String),
        Blank,
    }

    fn view(rows: &[InfoRow]) -> Vec<RowView> {
        rows.iter()
            .map(|r| match r {
                InfoRow::Header(t) => RowView::Header(t.clone()),
                InfoRow::Kv { key, value } => RowView::Kv(key.clone(), value.clone()),
                InfoRow::Env { key, value } => RowView::Env(key.clone(), value.clone()),
                InfoRow::Blank => RowView::Blank,
                InfoRow::Lineage { .. } => panic!("unexpected lineage on a root"),
            })
            .collect()
    }

    #[test]
    fn thread_usage_precedes_details_and_does_not_itemize_agents() {
        let id = aj_session::ThreadId::from_u128(19);
        let mut stats = to_wire(&sample_stats());
        stats.usage.total_tokens = 12345678;
        let rows = digest(
            &stats,
            &ThreadHeading {
                id: Some(id),
                tag: Some("retry".into()),
                ..Default::default()
            },
        );
        assert_eq!(value_of(&rows, "thread"), id.to_string());
        assert_eq!(value_of(&rows, "tag"), "retry");
        assert_eq!(value_of(&rows, "prompts"), "15");
        assert_eq!(value_of(&rows, "total tokens"), "12,345,678");
        assert_eq!(value_of(&rows, "cost"), "$0.3300");
        assert_eq!(value_of(&rows, "read_file"), "12");
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row, InfoRow::Kv{key,..} if key=="sub-agents"))
        );
        let headings: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                InfoRow::Header(title) => Some(title.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            headings,
            [
                "Thread",
                "Usage",
                "Usage by model",
                "Tool calls (31)",
                "Thread settings",
                "Thread Oracle settings",
                "Details"
            ]
        );
    }

    #[test]
    fn digest_labels_recorded_served_speeds_through_the_wire() {
        let mut stats = sample_stats();
        stats.settings.speed = Some("fast".into());
        let template = stats.usage_breakdown[0].clone();
        stats.usage_breakdown = [
            None,
            Some("standard"),
            Some("fast"),
            Some("ultrafast"),
            Some("flex"),
            Some("custom\n\u{7}tier\r"),
        ]
        .into_iter()
        .map(|speed| {
            let mut bucket = template.clone();
            bucket.usage.served_speed = speed.map(str::to_string);
            bucket
        })
        .collect();
        let encoded = serde_json::to_string(&to_wire(&stats)).unwrap();
        let wire: SessionInfo = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            wire.usage_breakdown[5].usage.served_speed.as_deref(),
            Some("custom\n\u{7}tier\r")
        );
        let rows = digest(&wire, &ThreadHeading::default());
        assert_eq!(value_of(&rows, "speed"), "fast");
        let actual: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                InfoRow::Kv { key, value } if key.starts_with("anthropic /") => {
                    Some((key.as_str(), value.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    "anthropic / claude-sonnet-4-5 [unknown]",
                    "2250 tokens · $0.3000"
                ),
                (
                    "anthropic / claude-sonnet-4-5 [standard]",
                    "2250 tokens · $0.3000"
                ),
                (
                    "anthropic / claude-sonnet-4-5 [fast]",
                    "2250 tokens · $0.3000"
                ),
                (
                    "anthropic / claude-sonnet-4-5 [ultrafast]",
                    "2250 tokens · $0.3000"
                ),
                (
                    "anthropic / claude-sonnet-4-5 [flex]",
                    "2250 tokens · $0.3000"
                ),
                (
                    "anthropic / claude-sonnet-4-5 [customtier]",
                    "2250 tokens · $0.3000"
                ),
            ]
        );
    }

    #[test]
    fn digest_shows_oracle_records_independently_of_main_settings() {
        let mut stats = sample_stats();
        stats.settings.oracle_model = Some(("openai".into(), "gpt-5.5".into()));
        stats.settings.oracle_thinking = Some("off".into());
        stats.settings.oracle_speed = Some("fast".into());
        stats.settings.oracle_verbosity = Some("default".into());

        let rows = view(&digest(&to_wire(&stats), &ThreadHeading::default()));
        let oracle = rows
            .iter()
            .position(|row| row == &RowView::Header("Thread Oracle settings".into()))
            .expect("Thread Oracle settings section");
        assert_eq!(
            &rows[oracle + 1..oracle + 4],
            &[
                RowView::Kv("model".into(), "openai / gpt-5.5".into()),
                RowView::Kv("thinking".into(), "off".into()),
                RowView::Kv("verbosity".into(), "default".into()),
            ]
        );
    }

    /// Environment is recorded state, not a defaulted setting. A recorded map
    /// appears as its own section immediately below Settings, while an old log
    /// with no environment record keeps the prior digest shape.
    #[test]
    fn digest_lists_the_recorded_environment_only_when_it_exists() {
        let without_env = view(&digest(
            &to_wire(&sample_stats()),
            &ThreadHeading::default(),
        ));
        assert!(
            !without_env
                .iter()
                .any(|row| row == &RowView::Header("Thread environment".to_string())),
            "an absent environment grew a section: {without_env:?}",
        );

        let mut stats = sample_stats();
        stats.session_env = Some(std::collections::BTreeMap::new());
        let empty = view(&digest(&to_wire(&stats), &ThreadHeading::default()));
        let env = empty
            .iter()
            .position(|row| row == &RowView::Header("Thread environment".to_string()))
            .expect("a recorded empty environment keeps its section");
        assert_eq!(
            &empty[env..env + 2],
            &[
                RowView::Header("Thread environment".to_string()),
                RowView::Blank
            ],
            "Some(empty) stays distinct from an unrecorded environment",
        );

        stats.session_env = Some(std::collections::BTreeMap::from([
            ("BEADS_ACTOR".to_string(), "azurite".to_string()),
            ("WORKTREE".to_string(), "/home/ubuntu/work/aj-1".to_string()),
        ]));
        let rows = view(&digest(&to_wire(&stats), &ThreadHeading::default()));
        let settings = rows
            .iter()
            .position(|row| row == &RowView::Header("Thread settings".to_string()))
            .expect("Thread settings section");
        let env = rows
            .iter()
            .position(|row| row == &RowView::Header("Thread environment".to_string()))
            .expect("Thread environment section");
        let details = rows
            .iter()
            .position(|row| row == &RowView::Header("Details".to_string()))
            .expect("Details section");

        assert!(settings < env && env < details, "section order: {rows:?}");
        assert_eq!(
            &rows[env..details],
            &[
                RowView::Header("Thread environment".to_string()),
                RowView::Env("BEADS_ACTOR".to_string(), "azurite".to_string()),
                RowView::Env("WORKTREE".to_string(), "/home/ubuntu/work/aj-1".to_string(),),
                RowView::Blank,
            ],
        );
    }

    /// Compaction spend has no message behind it, so it gets its own line.
    #[test]
    fn the_compaction_line_reports_runs_and_their_spend() {
        let mut stats = sample_stats();
        stats.compactions = 3;
        stats.compaction_usage = Usage {
            total_tokens: 40_900,
            cost: UsageCost {
                total: 0.25,
                ..UsageCost::default()
            },
            ..Usage::default()
        };
        assert_eq!(
            value_of(
                &digest(&to_wire(&stats), &ThreadHeading::default()),
                "of which compaction"
            ),
            "3 runs, 40,900 tokens, $0.2500"
        );

        stats.compactions = 0;
        assert_eq!(
            value_of(
                &digest(&to_wire(&stats), &ThreadHeading::default()),
                "of which compaction"
            ),
            "(none)"
        );
    }

    #[test]
    fn digest_distinguishes_partially_and_fully_unpriced_usage() {
        let mut stats = sample_stats();
        stats.usage.cost.total = 0.30;
        stats.usage_breakdown[0].unpriced_responses = 1;
        stats.usage_breakdown[1].usage.cost = UsageCost::default();
        stats.usage_breakdown[1].unpriced_responses = 6;

        let rows = digest(&to_wire(&stats), &ThreadHeading::default());

        assert_eq!(
            value_of(&rows, "cost"),
            "$0.3000 · 7 of 18 responses unpriced"
        );
        assert_eq!(
            value_of(&rows, "anthropic / claude-sonnet-4-5 [unknown]"),
            "2250 tokens · $0.3000 · 1 unpriced"
        );
        assert_eq!(
            value_of(&rows, "openai / gpt-5 (work) [unknown]"),
            "1500 tokens · unpriced"
        );
    }

    fn value_of(rows: &[InfoRow], key: &str) -> String {
        rows.iter()
            .find_map(|r| match r {
                InfoRow::Kv { key: k, value } if k == key => Some(value.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {key} row"))
    }

    /// An untagged session says so rather than dropping the row, so the page's
    /// shape does not depend on whether a label happens to be set.
    #[test]
    fn an_untagged_session_reads_as_none() {
        let rows = view(&digest(
            &to_wire(&sample_stats()),
            &ThreadHeading::default(),
        ));
        assert!(
            rows.contains(&RowView::Kv("tag".to_string(), "(none)".to_string())),
            "{rows:?}",
        );
    }
}

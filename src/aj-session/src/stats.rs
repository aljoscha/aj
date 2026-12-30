//! Recorded activity of a whole session or one user thread and its runs.
//! Both count work even after compaction. Frozen prefixes are reported separately.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use aj_agent::events::AgentId;
use aj_agent::message::AgentMessageKind;
use aj_models::types::{AssistantContent, Message, Usage};
use chrono::{DateTime, Utc};

use crate::log::{LogEntry, LogEntryKind, RecordedSettings, ThreadKind, ThreadLog};
use crate::persistence::parse_session_id_created_at;
use crate::sqlite::{SqliteError, SqliteStore};

/// Usage and response counts for one provider, model, account, and served speed.
#[derive(Debug, Clone)]
pub struct UsageBucket {
    /// Provider recorded on the responses.
    pub provider: String,
    /// Model recorded on the responses.
    pub model: String,
    /// Account label recorded on the responses, when available.
    pub account: Option<String>,
    /// Accumulated token usage and recorded cost for the responses.
    /// `served_speed` identifies this homogeneous bucket, not the requested speed.
    pub usage: Usage,
    /// Number of assistant responses in this bucket.
    pub responses: usize,
    /// Responses that carried tokens but no recorded cost.
    pub unpriced_responses: usize,
}

fn compare_usage_buckets(a: &UsageBucket, b: &UsageBucket) -> Ordering {
    b.usage
        .cost
        .total
        .total_cmp(&a.usage.cost.total)
        .then_with(|| b.usage.total_tokens.cmp(&a.usage.total_tokens))
        .then_with(|| a.provider.cmp(&b.provider))
        .then_with(|| a.model.cmp(&b.model))
        .then_with(|| a.account.cmp(&b.account))
        .then_with(|| a.usage.served_speed.cmp(&b.usage.served_speed))
}

/// One ancestor’s own usage through the inherited local clock.
#[derive(Debug, Clone)]
pub struct PredecessorUsage {
    pub id: crate::ThreadId,
    pub tag: Option<String>,
    pub usage: Usage,
    pub unpriced: bool,
}

/// A read-only digest of a [`ThreadLog`].
///
/// Counts span the requested scope, not the current model context.
#[derive(Debug, Clone)]
pub struct SessionStats {
    /// The id the session is listed under (`aj list-threads --full`).
    pub session_id: String,
    /// The database that stores the session, shared with other sessions.
    pub path: PathBuf,
    /// The project the session is stored under.
    pub project: String,
    /// Session creation time for the original thread, fork time for a fork.
    pub created_at: Option<DateTime<Utc>>,
    /// Last owned activity for a thread, latest message time for a session.
    pub last_activity: Option<DateTime<Utc>>,
    /// Summed length of stored entries. A draft has no stored size.
    pub size_bytes: Option<u64>,
    pub total_entries: usize,
    /// Direct prompts for a thread. Whole-session totals also count agent instructions.
    pub user_messages: usize,
    pub predecessors: Vec<PredecessorUsage>,
    pub assistant_messages: usize,
    pub tool_results: usize,
    /// Model tool calls and recorded nested calls, including unfinished calls.
    pub tool_calls: usize,
    /// Per-tool call counts, sorted most-used first and ties broken by
    /// name so the order is stable across runs.
    pub tool_call_counts: Vec<(String, usize)>,
    pub subagents: usize,
    pub compactions: usize,
    /// Assistant messages plus compaction summaries, including delegated work.
    /// Costs are recorded at response time. Unknown pricing contributes zero.
    pub usage: Usage,
    /// Assistant-response usage grouped by provider, model, optional account,
    /// and served speed recorded on each response. Compaction spend is excluded
    /// because its entries identify no provider or model. Responses without
    /// an account label or served speed remain in distinct `None` buckets.
    /// Buckets are sorted by cost descending, then tokens descending, then the
    /// full provider, model, account, and served speed key ascending.
    pub usage_breakdown: Vec<UsageBucket>,
    /// The share of `usage` spent on compaction summaries rather than on
    /// the thread itself, summed from the compaction entries that
    /// recorded any.
    pub compaction_usage: Usage,
    /// Model, thinking, speed, and verbosity currently recorded on the user
    /// thread.
    pub settings: RecordedSettings,
    /// Complete environment on the active user thread. `None` differs from a
    /// recorded empty map.
    pub session_env: Option<BTreeMap<String, String>>,
}

impl ThreadLog {
    /// Compute the aggregate [`SessionStats`] for this log.
    ///
    /// The whole session is read from the store for this, which is
    /// blocking database I/O. A caller that must not hold the log for
    /// that long plans [`Self::whole`] and runs
    /// [`ThreadRead::stats`](crate::log::ThreadRead::stats) elsewhere.
    pub fn stats(&self) -> Result<SessionStats, crate::log::SessionError> {
        self.whole().stats()
    }
}

pub(crate) enum Source<'a> {
    Session(Option<u64>),
    Thread {
        store: &'a SqliteStore,
        owner: crate::ThreadId,
        prefixes: Vec<(crate::ThreadId, u64)>,
        upto: u64,
    },
    Draft,
}

impl SessionStats {
    pub(crate) fn over(
        state: &crate::log::LogSnapshot,
        database: PathBuf,
        project: String,
        source: Source<'_>,
    ) -> Result<Self, SqliteError> {
        let mut user_messages = 0;
        let mut assistant_messages = 0;
        let mut tool_results = 0;
        let mut tool_calls = 0;
        let mut subagents = 0;
        let mut compactions = 0;
        let mut total_entries = 0;
        let mut usage = Usage::default();
        let mut usage_buckets = HashMap::new();
        let mut compaction_usage = Usage::default();
        let mut last_activity: Option<DateTime<Utc>> = None;
        let mut per_tool: HashMap<String, usize> = HashMap::new();

        let mut count_calls = |content: &[AssistantContent]| {
            for content in content {
                if let AssistantContent::ToolCall(call) = content {
                    tool_calls += 1;
                    *per_tool.entry(call.name.clone()).or_insert(0) += 1;
                }
            }
        };

        let session = matches!(source, Source::Session(_));
        let mut count = |entry: &LogEntry| {
            total_entries += 1;
            match &entry.entry {
                LogEntryKind::Message { message } => {
                    if session && let Some(ts) = entry.timestamp {
                        last_activity = Some(last_activity.map_or(ts, |cur| cur.max(ts)));
                    }
                    match message.as_stored_wire() {
                        Some(Message::User(_)) => {
                            user_messages +=
                                usize::from(session || entry.thread == ThreadKind::Main)
                        }
                        Some(Message::Assistant(a)) => {
                            assistant_messages += 1;
                            usage.accumulate(&a.usage);
                            let account = a.account.clone();
                            let key = (
                                a.provider.clone(),
                                a.model.clone(),
                                account.clone(),
                                a.usage.served_speed.clone(),
                            );
                            let bucket = usage_buckets.entry(key).or_insert_with(|| UsageBucket {
                                provider: a.provider.clone(),
                                model: a.model.clone(),
                                account,
                                usage: Usage {
                                    served_speed: a.usage.served_speed.clone(),
                                    ..Usage::default()
                                },
                                responses: 0,
                                unpriced_responses: 0,
                            });
                            bucket.usage.accumulate(&a.usage);
                            bucket.responses += 1;
                            if a.usage.total_tokens > 0 && a.usage.cost.total == 0.0 {
                                bucket.unpriced_responses += 1;
                            }
                            count_calls(&a.content);
                        }
                        Some(Message::ToolResult(_)) => tool_results += 1,
                        None => {
                            // Nested calls are audit records, not additional model responses.
                            if let AgentMessageKind::ToolActivity(activity) = &message.kind
                                && let Message::Assistant(a) = &activity.message
                            {
                                count_calls(&a.content);
                            }
                        }
                    }
                }
                LogEntryKind::SubAgentSpawn { .. } => subagents += 1,
                LogEntryKind::Compaction {
                    usage: entry_usage, ..
                } => {
                    compactions += 1;
                    usage.accumulate(entry_usage);
                    compaction_usage.accumulate(entry_usage);
                }
                _ => {}
            }
        };

        let mut predecessors = Vec::new();
        let mut created_at = parse_session_id_created_at(state.session_id());
        let size_bytes = match source {
            Source::Session(size) => {
                for entry in state.entries_in_order() {
                    count(entry);
                }
                size
            }
            Source::Thread {
                store,
                owner,
                upto,
                prefixes,
            } => {
                for (id, cut) in prefixes {
                    let mut usage = Usage::default();
                    let mut unpriced = false;
                    store.visit_owned(id, cut, |_, entry| {
                        let part = match &entry.entry {
                            LogEntryKind::Message { message } => match message.as_stored_wire() {
                                Some(Message::Assistant(a)) => &a.usage,
                                _ => return,
                            },
                            LogEntryKind::Compaction { usage, .. } => usage,
                            _ => return,
                        };
                        usage.accumulate(part);
                        unpriced |= part.total_tokens > 0 && part.cost.total == 0.0;
                    })?;
                    predecessors.push(PredecessorUsage {
                        id,
                        tag: store.thread_label(id)?,
                        usage,
                        unpriced,
                    });
                }
                if !predecessors.is_empty() {
                    created_at = parse_session_id_created_at(&owner.to_string());
                }
                let mut first = None;
                let mut last = None;
                let size = store.visit_owned(owner, upto, |seq, entry| {
                    count(entry);
                    if seq == 1 {
                        first = entry.timestamp;
                    }
                    if seq == upto {
                        last = entry.timestamp;
                    }
                })?;
                last_activity = last.or(first).or(created_at);
                Some(size)
            }
            Source::Draft => None,
        };

        let mut tool_call_counts: Vec<(String, usize)> = per_tool.into_iter().collect();
        tool_call_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut usage_breakdown: Vec<UsageBucket> = usage_buckets.into_values().collect();
        usage_breakdown.sort_by(compare_usage_buckets);

        let settings = state
            .head()
            .map(|head| state.linearize(head, AgentId::Main).settings())
            .unwrap_or_default();

        Ok(SessionStats {
            session_id: state.session_id().to_string(),
            path: database,
            project,
            created_at,
            last_activity,
            size_bytes,
            total_entries,
            user_messages,
            predecessors,
            assistant_messages,
            tool_results,
            tool_calls,
            tool_call_counts,
            subagents,
            compactions,
            usage,
            usage_breakdown,
            compaction_usage,
            settings,
            session_env: state.session_env().cloned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::log::test_support::message_entry;
    use std::collections::BTreeMap;

    use aj_agent::events::{AgentId, AgentSettings};
    use aj_agent::message::AgentMessage;
    use aj_models::types::{
        AssistantContent, AssistantMessage, Message, StopReason, TextContent, ToolCall,
        ToolResultMessage, Usage, UserContent, UserMessage,
    };
    use serde_json::json;

    use crate::log::{LogEntryKind, RecordedSettings, ThreadLog};
    use crate::persistence::ProjectSessions;

    fn text(body: &str) -> TextContent {
        TextContent {
            text: body.to_string(),
            text_signature: None,
        }
    }

    fn user(body: &str) -> Message {
        Message::User(UserMessage {
            content: vec![UserContent::Text(text(body))],
            timestamp: 0,
        })
    }

    fn assistant_with_calls(calls: &[&str]) -> Message {
        let mut content = vec![AssistantContent::Text(text("ok"))];
        for (i, name) in calls.iter().enumerate() {
            content.push(AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: format!("call-{i}"),
                name: name.to_string(),
                arguments: json!({}),
            }));
        }
        Message::Assistant(AssistantMessage {
            content,
            api: "test".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-test".to_string(),
            account: None,
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        })
    }

    fn tool_result(id: &str, name: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            content: vec![UserContent::Text(text("done"))],
            details: None,
            is_error: false,
            timestamp: 0,
        })
    }

    /// Build a small user thread and assert the digest counts
    /// each message kind, every tool call, and ranks the per-tool breakdown.
    #[test]
    fn stats_count_messages_and_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();

        log.append(AgentId::Main, message_entry(AgentMessage::wire(user("hi"))))
            .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_with_calls(&[
                "read_file",
                "read_file",
                "Bash",
            ]))),
        )
        .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(tool_result("call-0", "read_file"))),
        )
        .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(tool_result("call-1", "read_file"))),
        )
        .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(tool_result("call-2", "Bash"))),
        )
        .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_with_calls(&["read_file"]))),
        )
        .unwrap();

        let stats = log.stats().unwrap();
        assert_eq!(stats.user_messages, 1);
        assert_eq!(stats.assistant_messages, 2);
        assert_eq!(stats.tool_results, 3);
        assert_eq!(stats.tool_calls, 4);
        // read_file (3) outranks Bash (1). Ties would break by name.
        assert_eq!(
            stats.tool_call_counts,
            vec![("read_file".to_string(), 3), ("Bash".to_string(), 1)]
        );
        assert_eq!(stats.session_id, log.session_id());
        assert_eq!(stats.path, log.path());
        assert!(stats.last_activity.is_some());
    }

    #[test]
    fn stats_empty_log_is_all_zero() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let log = ThreadLog::create(&persistence).unwrap();
        let stats = log.stats().unwrap();
        assert_eq!(stats.user_messages, 0);
        assert_eq!(stats.assistant_messages, 0);
        assert_eq!(stats.tool_results, 0);
        assert_eq!(stats.tool_calls, 0);
        assert!(stats.tool_call_counts.is_empty());
        assert!(stats.last_activity.is_none());
        assert_eq!(stats.session_env, None);
        assert!(log.latest_leaf(AgentId::Main).is_none());
    }

    #[test]
    fn stats_preserves_an_explicitly_empty_session_env() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();
        log.set_system_prompt("p".into()).expect("root");
        log.append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: BTreeMap::new(),
            },
        )
        .expect("empty env");

        assert_eq!(log.stats().unwrap().session_env, Some(BTreeMap::new()));
    }

    #[test]
    fn stats_reads_session_env_from_active_branch() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();
        let expected = BTreeMap::from([("BEADS_ACTOR".to_string(), "session-actor".to_string())]);
        let root = log.set_system_prompt("p".into()).expect("root");
        let env = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: expected.clone(),
                },
            )
            .expect("env");
        assert_eq!(log.stats().unwrap().session_env, Some(expected.clone()));
        // The first message stores the session, so the head has stored
        // entries to move to.
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(user("hello"))),
        )
        .expect("message");
        assert_eq!(log.stats().unwrap().session_env, Some(expected.clone()));
        let stats = log.history_at(&root.id).unwrap().unwrap().stats().unwrap();
        assert_eq!(stats.settings, RecordedSettings::default());
        assert_eq!(stats.session_env, None);
        assert_eq!(
            log.history_at(&env.id)
                .unwrap()
                .unwrap()
                .stats()
                .unwrap()
                .session_env,
            Some(expected)
        );
    }

    #[test]
    fn thread_stats_include_owned_work_but_inherit_only_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = ProjectSessions::new(dir.path().to_path_buf());
        let mut main = ThreadLog::create(&db).unwrap();
        let env = BTreeMap::from([("MODE".to_string(), "dev".to_string())]);
        main.append(AgentId::Main, LogEntryKind::EnvChange { env: env.clone() })
            .unwrap();
        main.append(
            AgentId::Main,
            LogEntryKind::SpeedChange {
                speed: "fast".into(),
            },
        )
        .unwrap();
        let prompt = |s| message_entry(AgentMessage::wire(user(s)));
        let reply =
            |tokens| message_entry(AgentMessage::wire(assistant_with_usage(tokens, 0, 1.0)));
        main.append(AgentId::Main, prompt("main")).unwrap();
        let at = main.append(AgentId::Main, reply(100)).unwrap().id;
        let id = main.fork(&at, vec![prompt("fork")], None).unwrap();
        main.append(AgentId::Main, reply(200)).unwrap();
        let mut fork = ThreadLog::open_thread(&db, main.session_id(), id).unwrap();
        let first = fork.append(AgentId::Main, reply(10)).unwrap().id;
        fork.append_subagent_spawn(
            1,
            first.clone(),
            "task",
            "agent",
            None,
            true,
            &spawn_settings(),
            false,
        )
        .unwrap();
        fork.append(AgentId::Sub(1), prompt("task")).unwrap();
        let last = fork.append(AgentId::Sub(1), reply(20)).unwrap();
        let before = fork.read_history(AgentId::Main);
        fork.append_compaction(
            AgentId::Main,
            "summary".into(),
            first,
            vec![],
            10,
            None,
            None,
            Usage {
                total_tokens: 5,
                ..Usage::default()
            },
        )
        .unwrap();
        let before = before.thread_stats().unwrap();
        assert_eq!(
            before.created_at,
            crate::session_created_at(&id.to_string())
        );
        assert_eq!(
            before.last_activity,
            fork.whole()
                .read()
                .unwrap()
                .get(&last.id)
                .unwrap()
                .timestamp
        );
        assert_eq!(before.usage.total_tokens, 30);
        assert_eq!(before.user_messages, 1);
        assert_eq!(before.usage_breakdown[0].responses, 2);
        assert_eq!(before.settings.speed.as_deref(), Some("fast"));
        assert_eq!(before.session_env, Some(env));

        let now = crate::ThreadRead::of_stored_thread(&db, main.session_id(), id)
            .unwrap()
            .thread_stats()
            .unwrap();
        assert_eq!(now.usage.total_tokens, 35);
        assert_eq!(now.compaction_usage.total_tokens, 5);
        let original = main.read_history(AgentId::Main).thread_stats().unwrap();
        assert_eq!(original.usage.total_tokens, 300);
        let session = main.stats().unwrap();
        assert_eq!(session.user_messages, 3);
        assert_eq!(session.usage.total_tokens, 335);
        assert_eq!(
            session.size_bytes.unwrap(),
            original.size_bytes.unwrap() + now.size_bytes.unwrap()
        );
        assert!(original.predecessors.is_empty());
        let cut = fork.append(AgentId::Main, reply(7)).unwrap().id;
        let child = fork.fork(&cut, vec![prompt("nested")], None).unwrap();
        fork.append(AgentId::Sub(1), reply(400)).unwrap();
        fork.append(AgentId::Main, reply(500)).unwrap();
        let stats = crate::ThreadRead::of_stored_thread(&db, main.session_id(), child)
            .unwrap()
            .thread_stats()
            .unwrap();
        assert_eq!(stats.usage.total_tokens, 0);
        let chain: Vec<_> = stats
            .predecessors
            .iter()
            .map(|p| (p.id, p.usage.total_tokens, p.usage.cost.total))
            .collect();
        assert_eq!(
            chain,
            [(main.thread_id().unwrap(), 100, 1.0), (id, 42, 3.0)]
        );
        assert!(stats.predecessors[1].unpriced);
    }

    /// Build an assistant message carrying explicit token usage and a
    /// total dollar cost, used to exercise the per-session aggregation.
    fn assistant_with_usage(input: u64, output: u64, cost_total: f64) -> Message {
        let mut usage = Usage {
            input,
            output,
            total_tokens: input + output,
            ..Usage::default()
        };
        usage.cost.total = cost_total;
        assistant_for("anthropic", "claude-test", usage)
    }

    fn assistant_for(provider: &str, model: &str, usage: Usage) -> Message {
        assistant_for_account(provider, model, None, usage)
    }

    fn assistant_for_account(
        provider: &str,
        model: &str,
        account: Option<&str>,
        usage: Usage,
    ) -> Message {
        Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(text("ok"))],
            api: "test".to_string(),
            provider: provider.to_string(),
            model: model.to_string(),
            account: account.map(str::to_string),
            response_id: None,
            usage,
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        })
    }

    fn measured_usage(tokens: [u64; 4], costs: [f64; 5]) -> Usage {
        measured_usage_with_total(tokens, tokens.iter().sum(), costs)
    }

    fn measured_usage_with_total(tokens: [u64; 4], total_tokens: u64, costs: [f64; 5]) -> Usage {
        Usage {
            input: tokens[0],
            output: tokens[1],
            cache_read: tokens[2],
            cache_write: tokens[3],
            total_tokens,
            served_speed: None,
            cost: aj_models::types::UsageCost {
                input: costs[0],
                output: costs[1],
                cache_read: costs[2],
                cache_write: costs[3],
                total: costs[4],
            },
        }
    }

    fn spawn_settings() -> AgentSettings {
        AgentSettings {
            context_window: 0,
            provider: "zeta".to_string(),
            model_id: "tie-z".to_string(),
            thinking: "off".to_string(),
            thinking_display: String::new(),
            speed: "standard".to_string(),
            verbosity: "default".to_string(),
        }
    }

    /// Build a log holding one assistant message and one compaction
    /// checkpoint carrying `usage`, the shape a compacted session has on
    /// disk. Returns the log and the guard owning its directory.
    fn log_with_compaction(usage: Usage) -> (tempfile::TempDir, ThreadLog) {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();
        let first_kept = {
            log.append(AgentId::Main, message_entry(AgentMessage::wire(user("hi"))))
                .unwrap();
            log.append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_with_usage(100, 50, 0.10))),
            )
            .unwrap()
            .id
        };
        log.append_compaction(
            AgentId::Main,
            "summary".into(),
            first_kept,
            Vec::new(),
            1_000,
            None,
            None,
            usage,
        )
        .unwrap();
        (dir, log)
    }

    /// A compaction's own spend reaches both the session total and its
    /// own subtotal.
    ///
    /// The summarizer exchange is never a message entry, so this entry
    /// is the only place the spend exists: a fold that misses it loses
    /// the money rather than misplacing it.
    #[test]
    fn stats_folds_compaction_spend_into_the_total_and_its_subtotal() {
        let mut usage = Usage {
            input: 40_000,
            output: 900,
            total_tokens: 40_900,
            served_speed: Some("fast".into()),
            ..Usage::default()
        };
        usage.cost.total = 0.25;
        let (_dir, log) = log_with_compaction(usage);

        let stats = log.stats().unwrap();
        assert_eq!(stats.compactions, 1, "the fixture must record a compaction");
        // The total first: a reader who checks one number checks this one.
        assert!(
            (stats.usage.cost.total - 0.35).abs() < 1e-9,
            "session total is the turn's $0.10 plus the summarizer's $0.25, got {}",
            stats.usage.cost.total
        );
        assert_eq!(
            stats.usage.total_tokens, 41_050,
            "the turn's 150 tokens plus the summarizer's 40900"
        );
        // The four counts and not only the total. A fold that adds the
        // summarizer's `total_tokens` and dollars while leaving the counts
        // behind keeps this total right and stops the overlay's four token
        // rows from summing to it, which is ws-6w5's defect arriving through
        // the compaction door.
        assert_eq!(
            stats.usage.input, 40_100,
            "the turn's 100 input plus the summarizer's 40000"
        );
        assert_eq!(
            stats.usage.output, 950,
            "the turn's 50 output plus the summarizer's 900"
        );
        assert!(
            (stats.compaction_usage.cost.total - 0.25).abs() < 1e-9,
            "the compaction line reports the summarizer's share, got {}",
            stats.compaction_usage.cost.total
        );
        assert_eq!(stats.compaction_usage.total_tokens, 40_900);
        assert_eq!(stats.compaction_usage.served_speed, None);
        assert_eq!(stats.usage.served_speed, None);
        assert_eq!(
            stats.usage_breakdown.len(),
            1,
            "compaction spend never creates a usage bucket"
        );
        let bucket = &stats.usage_breakdown[0];
        assert_eq!(
            (
                bucket.provider.as_str(),
                bucket.model.as_str(),
                bucket.account.as_deref(),
                bucket.usage.total_tokens,
                bucket.usage.cost.total,
                bucket.responses,
            ),
            ("anthropic", "claude-test", None, 150, 0.10, 1),
            "the assistant response remains its own 150-token, $0.10 bucket"
        );
    }

    /// The digest sums token usage and dollar cost across every assistant
    /// message in the file.
    #[test]
    fn stats_aggregate_usage_across_assistant_messages() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();

        log.append(AgentId::Main, message_entry(AgentMessage::wire(user("hi"))))
            .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_with_usage(100, 50, 0.10))),
        )
        .unwrap();
        let mut second = Usage {
            input: 200,
            output: 80,
            total_tokens: 280,
            ..Usage::default()
        };
        second.cost.total = 0.25;
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_for(
                "anthropic",
                "claude-test",
                second,
            ))),
        )
        .unwrap();

        let stats = log.stats().unwrap();
        assert_eq!(stats.usage.input, 300);
        assert_eq!(stats.usage.output, 130);
        assert_eq!(stats.usage.total_tokens, 430);
        assert!((stats.usage.cost.total - 0.35).abs() < 1e-9);
    }

    /// Usage buckets preserve each response's identity across user threads
    /// and sub-agent threads, aggregate every usage dimension, count unpriced
    /// responses, and follow the ruled stable order.
    #[test]
    fn stats_breaks_usage_down_by_recorded_response_identity_across_the_whole_log() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();

        let root = log
            .append(
                AgentId::Main,
                message_entry(AgentMessage::wire(user("root"))),
            )
            .unwrap()
            .id;

        // This thread is abandoned below. Its two responses must remain in
        // the file-level buckets even though settings follows another head.
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_for(
                "anthropic",
                "high",
                measured_usage([0, 20, 30, 50], [0.0, 1.0, 1.0, 3.0, 5.0]),
            ))),
        )
        .unwrap();
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(assistant_for(
                "beta",
                "high",
                measured_usage([100, 100, 100, 100], [0.1, 0.2, 0.3, 1.4, 2.0]),
            ))),
        )
        .unwrap();

        let branch = log
            .fork(
                &root,
                vec![LogEntryKind::Message {
                    message: AgentMessage::wire(assistant_for(
                        "anthropic",
                        "high",
                        measured_usage_with_total([0, 0, 0, 0], 50, [1.0, 1.0, 1.0, 1.0, 0.0]),
                    )),
                }],
                None,
            )
            .unwrap();
        let mut branch = ThreadLog::open_thread(&persistence, log.session_id(), branch).unwrap();
        branch
            .append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_for(
                    "anthropic",
                    "high",
                    Usage::default(),
                ))),
            )
            .unwrap();
        branch
            .append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_for_account(
                    "anthropic",
                    "high",
                    Some("personal"),
                    measured_usage([10, 20, 30, 40], [0.4, 0.6, 1.0, 2.0, 4.0]),
                ))),
            )
            .unwrap();
        branch
            .append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_for_account(
                    "anthropic",
                    "high",
                    Some("work"),
                    measured_usage([20, 20, 20, 20], [0.3, 0.5, 0.7, 1.5, 3.0]),
                ))),
            )
            .unwrap();
        let active_head = branch
            .append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_for(
                    "alpha",
                    "tie-a",
                    measured_usage([75, 75, 75, 75], [0.2, 0.4, 0.6, 0.8, 2.0]),
                ))),
            )
            .unwrap()
            .id;

        branch
            .append_subagent_spawn(
                7,
                active_head,
                "measure",
                "agent",
                None,
                true,
                &spawn_settings(),
                false,
            )
            .unwrap();
        branch
            .append(
                AgentId::Sub(7),
                LogEntryKind::Message {
                    message: AgentMessage::wire(assistant_for(
                        "alpha",
                        "tie-z",
                        measured_usage([60, 70, 80, 90], [0.5, 0.5, 0.5, 0.5, 2.0]),
                    )),
                },
            )
            .unwrap();
        branch
            .append(
                AgentId::Sub(7),
                LogEntryKind::Message {
                    message: AgentMessage::wire(assistant_for(
                        "zeta",
                        "tie-a",
                        measured_usage([90, 80, 70, 60], [0.8, 0.6, 0.4, 0.2, 2.0]),
                    )),
                },
            )
            .unwrap();

        let stats = log.stats().unwrap();
        assert_eq!(
            stats.usage_breakdown.len(),
            7,
            "account labels must keep one provider/model pair in distinct usage rows"
        );
        let actual: Vec<_> = stats
            .usage_breakdown
            .iter()
            .map(|bucket| {
                (
                    bucket.provider.as_str(),
                    bucket.model.as_str(),
                    bucket.account.as_deref(),
                    (
                        bucket.usage.input,
                        bucket.usage.output,
                        bucket.usage.cache_read,
                        bucket.usage.cache_write,
                        bucket.usage.total_tokens,
                    ),
                    (
                        bucket.usage.cost.input,
                        bucket.usage.cost.output,
                        bucket.usage.cost.cache_read,
                        bucket.usage.cost.cache_write,
                        bucket.usage.cost.total,
                    ),
                    bucket.responses,
                    bucket.unpriced_responses,
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    "anthropic",
                    "high",
                    None,
                    (0, 20, 30, 50, 150),
                    (1.0, 2.0, 2.0, 4.0, 5.0),
                    3,
                    1,
                ),
                (
                    "anthropic",
                    "high",
                    Some("personal"),
                    (10, 20, 30, 40, 100),
                    (0.4, 0.6, 1.0, 2.0, 4.0),
                    1,
                    0,
                ),
                (
                    "anthropic",
                    "high",
                    Some("work"),
                    (20, 20, 20, 20, 80),
                    (0.3, 0.5, 0.7, 1.5, 3.0),
                    1,
                    0,
                ),
                (
                    "beta",
                    "high",
                    None,
                    (100, 100, 100, 100, 400),
                    (0.1, 0.2, 0.3, 1.4, 2.0),
                    1,
                    0,
                ),
                (
                    "alpha",
                    "tie-a",
                    None,
                    (75, 75, 75, 75, 300),
                    (0.2, 0.4, 0.6, 0.8, 2.0),
                    1,
                    0,
                ),
                (
                    "alpha",
                    "tie-z",
                    None,
                    (60, 70, 80, 90, 300),
                    (0.5, 0.5, 0.5, 0.5, 2.0),
                    1,
                    0,
                ),
                (
                    "zeta",
                    "tie-a",
                    None,
                    (90, 80, 70, 60, 300),
                    (0.8, 0.6, 0.4, 0.2, 2.0),
                    1,
                    0,
                ),
            ],
        );
        assert_eq!(stats.assistant_messages, 9);
        assert_eq!(stats.usage.total_tokens, 1_630);
        assert!((stats.usage.cost.total - 20.0).abs() < f64::EPSILON);
    }

    #[test]
    fn resumed_stats_group_by_served_speed_not_requested_speed() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = ThreadLog::create(&persistence).unwrap();
        log.set_system_prompt("p".into()).unwrap();
        log.append(
            AgentId::Main,
            LogEntryKind::SpeedChange {
                speed: "fast".into(),
            },
        )
        .unwrap();

        // The first response was requested fast but actually served standard.
        // Equal bucket totals also exercise the served-speed ordering tie-break.
        for (speed, tokens, cost) in [
            (
                Some("standard"),
                [10, 20, 30, 40],
                [0.1, 0.2, 0.3, 0.4, 1.0],
            ),
            (Some("fast"), [5, 10, 15, 20], [0.05, 0.1, 0.15, 0.2, 0.5]),
            (None, [10, 20, 30, 40], [0.1, 0.2, 0.3, 0.4, 1.0]),
            (Some("fast"), [5, 10, 15, 20], [0.05, 0.1, 0.15, 0.2, 0.5]),
        ] {
            let mut usage = measured_usage(tokens, cost);
            usage.served_speed = speed.map(str::to_string);
            log.append(
                AgentId::Main,
                message_entry(AgentMessage::wire(assistant_for_account(
                    "provider",
                    "model",
                    Some("work"),
                    usage,
                ))),
            )
            .unwrap();
        }
        let id = log.session_id().to_string();
        let stored_speeds: Vec<_> = persistence
            .read_entries(&id)
            .unwrap()
            .iter()
            .map(|entry| serde_json::to_value(entry).unwrap())
            .filter_map(|entry| entry.pointer("/message/usage").cloned())
            .map(|usage| usage.get("served_speed").cloned())
            .collect();
        assert_eq!(
            stored_speeds,
            vec![
                Some(json!("standard")),
                Some(json!("fast")),
                None,
                Some(json!("fast"))
            ],
            "the unknown response must omit the field, as legacy records do",
        );
        drop(log);

        let resumed = ThreadLog::resume(&persistence, &id).unwrap();
        let stats = resumed.stats().unwrap();
        assert_eq!(stats.settings.speed.as_deref(), Some("fast"));
        let buckets: Vec<_> = stats
            .usage_breakdown
            .iter()
            .map(|bucket| {
                assert_eq!(bucket.provider, "provider");
                assert_eq!(bucket.model, "model");
                assert_eq!(bucket.account.as_deref(), Some("work"));
                assert_eq!(
                    (
                        bucket.usage.input,
                        bucket.usage.output,
                        bucket.usage.cache_read,
                        bucket.usage.cache_write,
                        bucket.usage.total_tokens
                    ),
                    (10, 20, 30, 40, 100)
                );
                assert_eq!(
                    (
                        bucket.usage.cost.input,
                        bucket.usage.cost.output,
                        bucket.usage.cost.cache_read,
                        bucket.usage.cost.cache_write,
                        bucket.usage.cost.total
                    ),
                    (0.1, 0.2, 0.3, 0.4, 1.0)
                );
                (
                    bucket.usage.served_speed.as_deref(),
                    bucket.responses,
                    bucket.unpriced_responses,
                )
            })
            .collect();
        assert_eq!(
            buckets,
            vec![(None, 1, 0), (Some("fast"), 2, 0), (Some("standard"), 1, 0)]
        );
        assert_eq!(stats.assistant_messages, 4);
        assert_eq!(
            (
                stats.usage.input,
                stats.usage.output,
                stats.usage.cache_read,
                stats.usage.cache_write,
                stats.usage.total_tokens
            ),
            (30, 60, 90, 120, 300)
        );
        assert_eq!(stats.usage.cost.total, 3.0);
        assert_eq!(stats.usage.served_speed, None);
    }

    #[test]
    fn usage_bucket_order_uses_the_optional_account_before_served_speed() {
        let bucket = |account: Option<&str>| super::UsageBucket {
            provider: "same-provider".to_string(),
            model: "same-model".to_string(),
            account: account.map(str::to_string),
            usage: measured_usage([25, 25, 25, 25], [0.0, 0.0, 0.0, 1.0, 1.0]),
            responses: 1,
            unpriced_responses: 0,
        };
        let mut buckets = [bucket(Some("zeta")), bucket(Some("alpha")), bucket(None)];

        buckets.sort_by(super::compare_usage_buckets);

        assert_eq!(
            buckets
                .iter()
                .map(|bucket| bucket.account.as_deref())
                .collect::<Vec<_>>(),
            vec![None, Some("alpha"), Some("zeta")],
        );
    }
}

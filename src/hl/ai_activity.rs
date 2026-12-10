use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Serialize, Serializer};

const MAX_RUNS: usize = 8;
const MAX_EVENTS: usize = 24;
const MAX_TEXT_CHARS: usize = 900;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AiFeature {
    Debate,
    Placement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AiRunStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AiEventKind {
    Progress,
    Thought,
    Result,
}

#[derive(Clone, Debug, Serialize)]
struct AiEvent {
    at_unix: u64,
    stage: String,
    kind: AiEventKind,
    text: String,
}

#[derive(Clone, Debug, Serialize)]
struct AiRunSnapshot {
    id: u64,
    feature: AiFeature,
    started_unix: u64,
    status: AiRunStatus,
    events: VecDeque<AiEvent>,
}

impl AiRunSnapshot {
    fn push(&mut self, stage: &str, kind: AiEventKind, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(AiEvent {
            at_unix: unix_now(),
            stage: stage.to_string(),
            kind,
            text: text.chars().take(MAX_TEXT_CHARS).collect(),
        });
    }
}

#[derive(Debug, Default)]
struct AiActivityState {
    next_id: u64,
    runs: VecDeque<AiRunSnapshot>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AiActivity(Arc<Mutex<AiActivityState>>);

impl Serialize for AiActivity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let state = self.0.lock().expect("AI activity lock poisoned");
        let newest_first: Vec<_> = state.runs.iter().rev().cloned().collect();
        drop(state);
        newest_first.serialize(serializer)
    }
}

impl AiActivity {
    pub(crate) fn begin(&self, feature: AiFeature, text: &str) -> AiRunLog {
        let mut state = self.0.lock().expect("AI activity lock poisoned");
        state.next_id += 1;
        let id = state.next_id;
        if state.runs.len() == MAX_RUNS {
            let oldest_completed = state
                .runs
                .iter()
                .position(|run| run.status != AiRunStatus::Running);
            state.runs.remove(oldest_completed.unwrap_or(0));
        }
        let mut run = AiRunSnapshot {
            id,
            feature,
            started_unix: unix_now(),
            status: AiRunStatus::Running,
            events: VecDeque::new(),
        };
        run.push("", AiEventKind::Progress, text);
        state.runs.push_back(run);
        AiRunLog {
            activity: self.clone(),
            id,
        }
    }

    pub(crate) fn finish(&self, feature: AiFeature, status: AiRunStatus, text: &str) {
        let mut state = self.0.lock().expect("AI activity lock poisoned");
        if let Some(run) = state
            .runs
            .iter_mut()
            .rev()
            .find(|run| run.feature == feature)
            .filter(|run| run.status == AiRunStatus::Running)
        {
            run.status = status;
            run.push("", AiEventKind::Result, text);
        }
    }
}

#[derive(Clone)]
pub(crate) struct AiRunLog {
    activity: AiActivity,
    id: u64,
}

impl AiRunLog {
    pub(crate) fn record(&self, stage: &str, kind: AiEventKind, text: &str) {
        let mut state = self.activity.0.lock().expect("AI activity lock poisoned");
        let Some(run) = state
            .runs
            .iter_mut()
            .rev()
            .find(|run| run.id == self.id && run.status == AiRunStatus::Running)
        else {
            return;
        };
        if kind == AiEventKind::Thought {
            if let Some(last) = run
                .events
                .iter_mut()
                .rev()
                .find(|event| event.stage == stage)
                .filter(|last| last.kind == AiEventKind::Thought)
            {
                let remaining = MAX_TEXT_CHARS.saturating_sub(last.text.chars().count());
                last.text.extend(text.chars().take(remaining));
                return;
            }
        }
        run.push(stage, kind, text);
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

use crate::error::{AgyError, AgyResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

pub const TASK_CONTEXT_NOTE: &str = "Task notes are not live refs or authorization. This does not compact the host conversation or prove task completion.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationSummary {
    pub snapshot: Option<String>,
    pub complete: Option<bool>,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedCondition {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property: Option<String>,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historical: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnresolvedAction {
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    pub code: String,
    pub delivery: String,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskContextCapsule {
    pub session_id: String,
    pub revision: u64,
    pub goal: String,
    pub constraints: Vec<String>,
    pub next_step: String,
    pub window_id: Option<String>,
    pub last_observation: Option<ObservationSummary>,
    pub verified_conditions: Vec<VerifiedCondition>,
    pub unresolved_action: Option<UnresolvedAction>,
    pub needs_observation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_note: Option<String>,
    pub memory_only: bool,
    pub note: String,
}

/// Truncate a string to at most `max_utf16_units` UTF-16 code units without splitting a surrogate pair.
fn bound_utf16(value: &str, max_utf16_units: usize) -> String {
    let mut count = 0usize;
    let mut byte_end = 0usize;
    for ch in value.chars() {
        let len16 = ch.len_utf16();
        if count + len16 > max_utf16_units {
            break;
        }
        count += len16;
        byte_end += ch.len_utf8();
    }
    value[..byte_end].to_string()
}

/// Compact session-local task intent and recovery state manager, ported 1-to-1 from `src/task-context.mjs`.
#[derive(Debug, Clone)]
pub struct TaskContext {
    pub goal: String,
    pub constraints: Vec<String>,
    pub next_step: String,
    pub revision: u64,
    pub read_revision: u64,
    pub window_id: Option<String>,
    pub observation: Option<ObservationSummary>,
    pub verified: Vec<VerifiedCondition>,
    pub uncertainty: Option<UnresolvedAction>,
    pub needs_observation: bool,
    pub recovery_note: Option<String>,
}

impl Default for TaskContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskContext {
    pub fn new() -> Self {
        Self {
            goal: String::new(),
            constraints: Vec::new(),
            next_step: String::new(),
            revision: 0,
            read_revision: 0,
            window_id: None,
            observation: None,
            verified: Vec::new(),
            uncertainty: None,
            needs_observation: true,
            recovery_note: None,
        }
    }

    pub fn record(&mut self, method: &str, args: &Value, reply: &AgyResult<Value>) {
        self.revision += 1;
        let Ok(data) = reply else {
            return;
        };

        if matches!(method, "observe" | "find") {
            self.window_id = data
                .get("window_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let scope = args
                .get("root_ref")
                .and_then(Value::as_str)
                .unwrap_or("window")
                .to_string();
            self.observation = Some(ObservationSummary {
                snapshot: data
                    .get("snapshot")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                complete: data.get("complete").and_then(Value::as_bool),
                scope,
            });
            self.read_revision = self.revision;
            self.needs_observation = false;
        }

        let op_str = args.get("operation").and_then(Value::as_str);
        let verification_passed =
            data.get("verification").and_then(Value::as_str) == Some("passed");

        if method == "query"
            && (matches!(op_str, Some("get" | "is" | "focused")) || verification_passed)
        {
            self.read_revision = self.revision;
        }

        if method == "read"
            && matches!(
                data.get("source").and_then(Value::as_str),
                Some("uia_text" | "windows_ocr")
            )
        {
            self.read_revision = self.revision;
        }

        if verification_passed {
            let operation = args
                .get("action")
                .and_then(Value::as_str)
                .or(op_str)
                .map(str::to_string);
            let reference = args.get("ref").and_then(Value::as_str).map(str::to_string);
            let property = args
                .get("expect")
                .and_then(|e| e.get("property"))
                .and_then(Value::as_str)
                .or_else(|| args.get("property").and_then(Value::as_str))
                .map(str::to_string);

            self.verified.push(VerifiedCondition {
                source: method.to_string(),
                operation,
                reference,
                property,
                revision: self.revision,
                historical: None,
            });
            if self.verified.len() > 6 {
                let start = self.verified.len() - 6;
                self.verified.drain(0..start);
            }
        }
    }

    pub fn uncertain(
        &mut self,
        method: &str,
        args: &Value,
        code: impl Into<String>,
        delivery: Option<&str>,
    ) {
        self.revision += 1;
        let operation = args
            .get("action")
            .and_then(Value::as_str)
            .or_else(|| args.get("operation").and_then(Value::as_str))
            .map(str::to_string);
        self.uncertainty = Some(UnresolvedAction {
            method: method.to_string(),
            operation,
            code: code.into(),
            delivery: delivery.unwrap_or("unknown").to_string(),
            revision: self.revision,
        });
        self.needs_observation = true;
    }

    pub fn invalidate(&mut self) {
        self.window_id = None;
        self.observation = None;
        self.needs_observation = true;
        self.read_revision = 0;
        for cond in &mut self.verified {
            cond.reference = None;
            cond.historical = Some(true);
        }
    }

    pub fn update(
        &mut self,
        goal: Option<String>,
        constraints: Option<Vec<String>>,
        next_step: Option<String>,
        session_id: &str,
    ) -> TaskContextCapsule {
        if let Some(g) = goal {
            self.goal = g;
        }
        if let Some(c) = constraints {
            self.constraints = c;
        }
        if let Some(n) = next_step {
            self.next_step = n;
        }
        self.revision += 1;
        self.read(session_id)
    }

    pub fn reconcile(
        &mut self,
        recovery_note: String,
        session_id: &str,
    ) -> AgyResult<TaskContextCapsule> {
        let Some(unc) = &self.uncertainty else {
            return Err(AgyError::new(
                "FRESH_READ_REQUIRED",
                "Read the current UI after the uncertain action before reconciling. No action was sent.",
            ));
        };
        if self.read_revision <= unc.revision {
            return Err(AgyError::new(
                "FRESH_READ_REQUIRED",
                "Read the current UI after the uncertain action before reconciling. No action was sent.",
            ));
        }
        self.recovery_note = Some(recovery_note);
        self.uncertainty = None;
        self.revision += 1;
        Ok(self.read(session_id))
    }

    pub fn compact(&mut self, session_id: &str) -> TaskContextCapsule {
        self.goal = bound_utf16(&self.goal, 400);
        self.constraints = self
            .constraints
            .iter()
            .take(8)
            .map(|item| bound_utf16(item, 160))
            .collect();
        self.next_step = bound_utf16(&self.next_step, 300);
        if self.verified.len() > 3 {
            let start = self.verified.len() - 3;
            self.verified.drain(0..start);
        }
        self.revision += 1;
        self.read(session_id)
    }

    pub fn read(&self, session_id: &str) -> TaskContextCapsule {
        TaskContextCapsule {
            session_id: session_id.to_string(),
            revision: self.revision,
            goal: self.goal.clone(),
            constraints: self.constraints.clone(),
            next_step: self.next_step.clone(),
            window_id: self.window_id.clone(),
            last_observation: self.observation.clone(),
            verified_conditions: self.verified.clone(),
            unresolved_action: self.uncertainty.clone(),
            needs_observation: self.needs_observation,
            recovery_note: self.recovery_note.clone(),
            memory_only: true,
            note: TASK_CONTEXT_NOTE.to_string(),
        }
    }

    /// Dispatches a `desktop_context` JSON command (`read` | `update` | `compact` | `reconcile`)
    /// matching `TaskContext.command(args, session_id)` in `src/task-context.mjs`.
    pub fn command(&mut self, args: &Value, session_id: &str) -> AgyResult<Value> {
        let op = args
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("read");
        let capsule = match op {
            "update" => {
                let goal = args.get("goal").and_then(Value::as_str).map(str::to_string);
                let constraints = args
                    .get("constraints")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    });
                let next_step = args
                    .get("next_step")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.update(goal, constraints, next_step, session_id)
            }
            "reconcile" => {
                let note = args
                    .get("recovery_note")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.reconcile(note, session_id)?
            }
            "compact" => self.compact(session_id),
            _ => self.read(session_id),
        };
        serde_json::to_value(capsule).map_err(|e| AgyError::new("INTERNAL_ERROR", e.to_string()))
    }
}

/// Multi-session `TaskContext` container matching `DesktopController` session switching, reset, and helper epoch invalidation.
#[derive(Debug, Clone)]
pub struct TaskContextStore {
    active_session: String,
    contexts: HashMap<String, TaskContext>,
}

impl Default for TaskContextStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskContextStore {
    pub fn new() -> Self {
        let mut contexts = HashMap::new();
        contexts.insert("default".to_string(), TaskContext::new());
        Self {
            active_session: "default".to_string(),
            contexts,
        }
    }

    pub fn active_session(&self) -> &str {
        &self.active_session
    }

    pub fn current(&self) -> &TaskContext {
        self.contexts
            .get(&self.active_session)
            .expect("active session always exists")
    }

    pub fn current_mut(&mut self) -> &mut TaskContext {
        let key = self.active_session.clone();
        self.contexts.entry(key).or_default()
    }

    pub fn switch_session(&mut self, session_id: impl Into<String>) {
        let id = session_id.into();
        self.contexts.entry(id.clone()).or_default();
        self.active_session = id;
    }

    pub fn reset_active_session(&mut self) {
        let id = self.active_session.clone();
        self.contexts.insert(id, TaskContext::new());
    }

    pub fn end_session(&mut self, ended_id: &str, next_session_id: Option<&str>) {
        self.contexts.remove(ended_id);
        let next = next_session_id.unwrap_or("default").to_string();
        self.contexts.entry(next.clone()).or_default();
        self.active_session = next;
    }

    pub fn invalidate_all(&mut self) {
        for ctx in self.contexts.values_mut() {
            ctx.invalidate();
        }
    }

    /// Mirrors `DesktopController.#epoch()` when the native helper restarts:
    /// preserves the active session's invalidated capsule under `"default"` and clears sibling sessions.
    pub fn on_helper_generation_reset(&mut self) {
        let mut active = self.current().clone();
        active.invalidate();
        self.contexts.clear();
        self.active_session = "default".to_string();
        self.contexts.insert("default".to_string(), active);
    }

    pub fn command(&mut self, args: &Value) -> AgyResult<Value> {
        let session_id = self.active_session.clone();
        self.current_mut().command(args, &session_id)
    }
}

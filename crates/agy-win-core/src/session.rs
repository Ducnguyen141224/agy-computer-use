use crate::args::arg_text;
use crate::native::{interactive_desktop, InputLease};
use crate::state::{DesktopEngine, SessionSnapshot, WorkflowLeaseState};
use agy_protocol::{AgyError, AgyResult, VisionHooks};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use uuid::Uuid;

impl DesktopEngine {
    pub fn session(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let operation = arg_text(args, "operation", 40)?.unwrap_or_else(|| "info".to_string());

        match operation.as_str() {
            "info" => Ok(json!({
                "session_id": self.current_session,
                "refs": self.references.len(),
                "snapshots": self.observations.len(),
                "memory_only": true
            })),
            "list" => {
                let mut list: Vec<String> = self.sessions.keys().cloned().collect();
                if !list.contains(&self.current_session) {
                    list.push(self.current_session.clone());
                }
                Ok(json!({
                    "current": self.current_session,
                    "sessions": list,
                    "memory_only": true
                }))
            }
            "reset" => {
                self.clear_desktop_state(hooks);
                Ok(json!({
                    "session_id": self.current_session,
                    "reset": true
                }))
            }
            "end" => {
                let id = arg_text(args, "session_id", 100)?
                    .unwrap_or_else(|| self.current_session.clone());
                if id != self.current_session {
                    if self.sessions.remove(&id).is_none() {
                        return Err(AgyError::new(
                            "SESSION_NOT_FOUND",
                            "Session does not exist.",
                        ));
                    }
                    return Ok(json!({ "ended": id }));
                }
                self.clear_desktop_state(hooks);
                self.sessions.remove(&id);
                self.current_session = "default".to_string();
                if let Some(saved) = self.sessions.remove("default") {
                    self.restore_session_snapshot(saved);
                }
                Ok(json!({
                    "ended": id,
                    "session_id": self.current_session
                }))
            }
            "start" | "switch" => {
                if self.sessions.len() >= 8 && operation == "start" {
                    return Err(AgyError::new(
                        "CACHE_LIMIT",
                        "End an old session before starting another.",
                    ));
                }
                let next = if operation == "start" {
                    format!("session-{}", Uuid::new_v4().simple())
                } else {
                    arg_text(args, "session_id", 100)?
                        .ok_or_else(|| AgyError::invalid_argument("session_id is required."))?
                };
                if next == self.current_session {
                    return Ok(json!({
                        "session_id": self.current_session,
                        "memory_only": true
                    }));
                }
                let saved = if operation == "switch" {
                    let Some(s) = self.sessions.remove(&next) else {
                        return Err(AgyError::new(
                            "SESSION_NOT_FOUND",
                            "Session does not exist in this server process.",
                        ));
                    };
                    Some(s)
                } else {
                    None
                };

                let cur_snap = SessionSnapshot {
                    windows: self.windows.clone(),
                    references: self.references.clone(),
                    observations: self.observations.clone(),
                    observation_order: self.observation_order.clone(),
                    captures: self.captures.clone(),
                    capture_order: self.capture_order.clone(),
                    window_geometry: self.window_geometry.clone(),
                    clipboard_snapshots: self.clipboard_snapshots.clone(),
                    cursor_profiles: self.cursor_profiles.clone(),
                    cursor_agent: self.cursor_agent.clone(),
                    cursor_require_agent: self.cursor_require_agent,
                };
                self.sessions.insert(self.current_session.clone(), cur_snap);
                self.clear_desktop_state(hooks);
                if let Some(state) = saved {
                    self.restore_session_snapshot(state);
                }
                self.current_session = next;
                Ok(json!({
                    "session_id": self.current_session,
                    "memory_only": true
                }))
            }
            _ => Err(AgyError::invalid_argument("Unknown session operation.")),
        }
    }

    fn restore_session_snapshot(&mut self, state: SessionSnapshot) {
        self.windows = state.windows;
        self.references = state.references;
        self.observations = state.observations;
        self.observation_order = state.observation_order;
        self.captures = state.captures;
        self.capture_order = state.capture_order;
        self.window_geometry = state.window_geometry;
        self.clipboard_snapshots = state.clipboard_snapshots;
        self.cursor_profiles = state.cursor_profiles;
        self.cursor_agent = state.cursor_agent;
        self.cursor_require_agent = state.cursor_require_agent;
    }

    pub fn workflow_lease(&mut self, args: &Value, hooks: &dyn VisionHooks) -> AgyResult<Value> {
        let Some(obj) = args.as_object() else {
            return Err(AgyError::invalid_argument(
                "Invalid internal lease request.",
            ));
        };
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "operation" | "token"))
        {
            return Err(AgyError::invalid_argument(
                "Invalid internal lease request.",
            ));
        }
        let op = arg_text(args, "operation", 40)?;
        if op.as_deref() == Some("begin") {
            if !self.allow_current_desktop_for_testing && !interactive_desktop() {
                return Err(AgyError::new(
                    "DESKTOP_UNAVAILABLE",
                    "The default interactive desktop is unavailable, locked, or differs from the helper desktop.",
                ));
            }
            self.check_stop(hooks)?;
            if self.workflow_lease.is_some() {
                return Err(AgyError::new(
                    "INPUT_BUSY",
                    "A workflow already owns this helper's input lease.",
                ));
            }
            let lease = InputLease::acquire()?;
            let token = Uuid::new_v4().simple().to_string();
            let deadline = Instant::now() + Duration::from_secs(95);
            if let Err(e) =
                hooks.control_request("control_start", &json!({ "operation": "control_start" }))
            {
                drop(lease);
                return Err(e);
            }
            self.workflow_lease = Some(WorkflowLeaseState {
                _lease: lease,
                token: token.clone(),
                deadline,
                presentation_token: None,
            });
            return Ok(json!({ "token": token }));
        }

        let req_tok = arg_text(args, "token", 120)?;
        let valid_end = op.as_deref() == Some("end")
            && self
                .workflow_lease
                .as_ref()
                .is_some_and(|wl| Some(wl.token.as_str()) == req_tok.as_deref());
        if !valid_end {
            return Err(AgyError::invalid_argument("Unknown internal lease token."));
        }
        self.release_workflow_lease(hooks);
        Ok(json!({ "released": true }))
    }

    pub fn ensure_workflow_presentation(&mut self, hooks: &dyn VisionHooks) {
        if let Some(ref mut wl) = self.workflow_lease {
            if wl.presentation_token.is_none() {
                if let Ok(res) =
                    hooks.presentation_request(&json!({ "operation": "begin_desktop" }))
                {
                    wl.presentation_token =
                        res.get("token").and_then(Value::as_str).map(str::to_string);
                }
            }
        }
    }

    pub fn release_workflow_lease(&mut self, hooks: &dyn VisionHooks) {
        if let Some(mut wl) = self.workflow_lease.take() {
            if let Some(ptok) = wl.presentation_token.take() {
                let _ = hooks.presentation_request(&json!({
                    "operation": "end",
                    "token": ptok
                }));
            }
        }
    }
}

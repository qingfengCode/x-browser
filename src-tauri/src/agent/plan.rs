//! Plan mode (计划-执行分离) — a port of deepseek-harness packages/plan/plan-mode.
//!
//! The run has a per-task plan-mode boolean. While active the engine injects a
//! plan-first policy into the system prompt: the model must write a COMPLETE
//! markdown plan (starting with a `#` heading) before acting. `enter_plan_mode`
//! switches the run into planning-only; `exit_plan_mode` submits the plan for
//! USER APPROVAL (Approve / Keep planning, via the same ask channel as
//! ask_user_question). Approval exits plan mode and returns the approved plan;
//! rejection keeps planning. The state is per-task and cleared when the run
//! ends, mirroring todo.rs.

use std::collections::HashMap;
use std::sync::LazyLock;
use parking_lot::Mutex;

/// Per-task plan state, keyed by task id. `pending_exit` holds a submitted
/// plan awaiting user approval; `active` stays true until approval lands.
#[derive(Clone, Debug)]
pub struct PlanState {
    pub active: bool,
    pub pending_exit: Option<String>,
}

static STATE: LazyLock<Mutex<HashMap<String, PlanState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Enter plan mode (idempotent). Returns a message for the model describing
/// the rules — kept self-contained because chat-mode runs have no plan-policy
/// injection.
pub fn enter(task_id: &str) -> Result<String, String> {
    let mut guard = STATE.lock();
    let active = guard.get(task_id).map(|s| s.active).unwrap_or(false);
    if active {
        return Ok(
            "Plan mode is already active: write out the complete markdown plan, then submit it with exit_plan_mode for approval."
                .into(),
        );
    }
    guard.insert(
        task_id.to_string(),
        PlanState {
            active: true,
            pending_exit: None,
        },
    );
    Ok(
        "Plan mode activated: before any action, write out a COMPLETE markdown plan of the whole \
         task (starting with a `#` heading). You may use read-only tools (get_state, extract, \
         read_file, screenshot, list_files) to inform the plan, but no page mutations. When the \
         plan is ready, call exit_plan_mode to submit it for user approval; only after approval \
         may you start executing."
            .into(),
    )
}

pub fn is_active(task_id: &str) -> bool {
    STATE
        .lock()
        .get(task_id)
        .map(|s| s.active)
        .unwrap_or(false)
}

/// Validate and stage a submitted plan for user approval. The plan must be a
/// complete markdown document starting with a `#` heading (deepseek-harness
/// requirement — a headingless blob is a failed plan, not a submission).
pub fn submit_exit(task_id: &str, plan: &str) -> Result<String, String> {
    let mut guard = STATE.lock();
    let state = guard.get_mut(task_id).ok_or("exit_plan_mode: plan mode is not active — call enter_plan_mode first")?;
    if !state.active {
        return Err("exit_plan_mode: plan mode is not active — call enter_plan_mode first".into());
    }
    let trimmed = plan.trim();
    if trimmed.is_empty() {
        return Err("exit_plan_mode: `plan` must be a complete markdown plan, starting with a `#` heading".into());
    }
    if !trimmed.starts_with('#') {
        return Err("exit_plan_mode: the plan must start with a `#` markdown heading".into());
    }
    state.pending_exit = Some(trimmed.to_string());
    Ok(trimmed.to_string())
}

/// User approved the submitted plan: exit plan mode and return the approved
/// plan text (the caller injects it into the context so the model executes
/// against the approved document). No-op (None) when nothing is pending.
pub fn confirm_exit(task_id: &str) -> Option<String> {
    let mut guard = STATE.lock();
    let state = guard.get_mut(task_id)?;
    let plan = state.pending_exit.take()?;
    state.active = false;
    Some(plan)
}

/// User rejected the plan (or the approval timed out): stay in plan mode,
/// discard the pending submission.
pub fn reject_exit(task_id: &str) {
    if let Some(state) = STATE.lock().get_mut(task_id) {
        state.pending_exit = None;
    }
}

/// Nobody answered the approval in time (unattended run: MCP/script/schedule
/// triggered, no human at the screen). Waiting forever would deadlock the run
/// inside plan mode, so the engine exits it autonomously — mirroring
/// ask_user_question's timeout semantics ("skip and continue") rather than
/// the blocking confirm. Dangerous actions stay fenced by the per-action
/// confirmation dialogs, so this downgrade is safe to take. Returns the
/// pending plan (if any) so the model keeps executing against it.
pub fn force_exit(task_id: &str) -> Option<String> {
    let mut guard = STATE.lock();
    let state = guard.get_mut(task_id)?;
    let plan = state.pending_exit.take();
    state.active = false;
    plan
}

/// Release the task's plan state when its run ends.
pub fn clear(task_id: &str) {
    STATE.lock().remove(task_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_is_idempotent_and_flips_state() {
        assert!(!is_active("p1"));
        assert!(enter("p1").unwrap().contains("Plan mode activated"));
        assert!(is_active("p1"));
        assert!(enter("p1").unwrap().contains("already active"));
        clear("p1");
        assert!(!is_active("p1"));
    }

    #[test]
    fn submit_validates_plan_shape() {
        enter("p2").unwrap();
        assert!(submit_exit("p2", "").is_err());
        assert!(submit_exit("p2", "do stuff").is_err(), "must start with #");
        let plan = submit_exit("p2", "# 访问站点\n1. navigate\n2. extract");
        assert!(plan.is_ok());
        // A second submission replaces the first (last write wins).
        let plan2 = submit_exit("p2", "# 修订计划\n1. extract first");
        assert!(plan2.unwrap().contains("修订计划"));
        clear("p2");
    }

    #[test]
    fn approval_flow_exits_plan_mode_and_returns_plan() {
        enter("p3").unwrap();
        assert!(submit_exit("p3", "# plan").is_ok());
        let approved = confirm_exit("p3").unwrap();
        assert!(approved.starts_with("# plan"));
        assert!(!is_active("p3"));
        // After approval there is nothing left to confirm.
        assert!(confirm_exit("p3").is_none());
        clear("p3");
    }

    #[test]
    fn rejection_keeps_plan_mode_active() {
        enter("p4").unwrap();
        submit_exit("p4", "# plan").unwrap();
        reject_exit("p4");
        assert!(is_active("p4"));
        // Can re-submit after a rejection.
        assert!(submit_exit("p4", "# revised plan").is_ok());
        clear("p4");
    }

    #[test]
    fn submit_without_enter_is_rejected() {
        assert!(submit_exit("nobody", "# plan").is_err());
    }

    #[test]
    fn force_exit_leaves_plan_mode_and_returns_pending_plan() {
        enter("p5").unwrap();
        submit_exit("p5", "# unattended plan").unwrap();
        let plan = force_exit("p5").unwrap();
        assert!(plan.starts_with("# unattended plan"));
        assert!(!is_active("p5"), "timeout must not deadlock the run in plan mode");
        clear("p5");
    }
}

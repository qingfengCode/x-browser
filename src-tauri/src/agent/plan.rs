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
//!
//! An approval that NOBODY answers in time is not an approval. An unattended
//! run (MCP server / script runner — nobody at the screen) leaves plan mode
//! via [`force_exit`] so it is not deadlocked; an interactive run stays in
//! plan mode via [`expire_approval`], and its later submissions are refused
//! instead of re-opening a dialog every 120s.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Per-task plan state, keyed by task id. `pending_exit` holds a submitted
/// plan awaiting user approval; `active` stays true until approval lands.
/// `approval_expired` latches an interactive run's unanswered approval (see
/// [`expire_approval`]).
#[derive(Clone, Debug)]
pub struct PlanState {
    pub active: bool,
    pub pending_exit: Option<String>,
    pub approval_expired: bool,
}

static STATE: LazyLock<Mutex<HashMap<String, PlanState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The tool result for an interactive run whose plan approval went
/// unanswered: plan mode stays ON (nothing is approved) and the model is told
/// to wind the run down instead of re-submitting.
pub const APPROVAL_EXPIRED_MESSAGE: &str = "用户未在 120 秒内审批计划，本次运行内不会再弹出审批。计划未获批准，plan mode 保持开启——不要执行计划中的任何改动操作，也不要再次调用 exit_plan_mode（会直接返回同样的结果）。请调用 done 结束本次任务：success=false，在 error 中写明「计划已提交，等待用户审批」，并把计划原文放进 summary 交给用户；用户确认后可重新发起任务。";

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
            approval_expired: false,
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
    STATE.lock().get(task_id).map(|s| s.active).unwrap_or(false)
}

/// Validate and stage a submitted plan for user approval. The plan must be a
/// complete markdown document starting with a `#` heading (deepseek-harness
/// requirement — a headingless blob is a failed plan, not a submission).
pub fn submit_exit(task_id: &str, plan: &str) -> Result<String, String> {
    let mut guard = STATE.lock();
    let state = guard
        .get_mut(task_id)
        .ok_or("exit_plan_mode: plan mode is not active — call enter_plan_mode first")?;
    if !state.active {
        return Err("exit_plan_mode: plan mode is not active — call enter_plan_mode first".into());
    }
    // The user already let an approval go unanswered this run: a new
    // submission would re-open a dialog every 120s until the step budget ran
    // out. Refuse it here too, so the latch holds even if a caller forgets
    // to consult `approval_expired` first.
    if state.approval_expired {
        return Err(APPROVAL_EXPIRED_MESSAGE.into());
    }
    let trimmed = plan.trim();
    if trimmed.is_empty() {
        return Err(
            "exit_plan_mode: `plan` must be a complete markdown plan, starting with a `#` heading"
                .into(),
        );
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

/// User rejected the plan: stay in plan mode, discard the pending
/// submission (the model may refine it and submit again).
pub fn reject_exit(task_id: &str) {
    if let Some(state) = STATE.lock().get_mut(task_id) {
        state.pending_exit = None;
    }
}

/// Nobody answered the approval in time and the run is INTERACTIVE (scene
/// runner / chat sidebar): the user has not approved anything, so plan mode
/// stays on and the pending submission is dropped. The latch
/// (`approval_expired`) makes every later `exit_plan_mode` in this run
/// return at once — a timeout must not become a loop that re-opens the
/// dialog every 120s. (Before this, a timeout simply left plan mode and told
/// the model to execute: reading a long plan for two minutes was all it took
/// to bypass the approval gate.)
pub fn expire_approval(task_id: &str) {
    if let Some(state) = STATE.lock().get_mut(task_id) {
        state.pending_exit = None;
        state.approval_expired = true;
    }
}

/// Whether this run's plan approval already went unanswered (see
/// [`expire_approval`]).
pub fn approval_expired(task_id: &str) -> bool {
    STATE
        .lock()
        .get(task_id)
        .map(|s| s.approval_expired)
        .unwrap_or(false)
}

/// Nobody answered the approval in time and the run is UNATTENDED (MCP
/// server / script runner, no human at the screen). Waiting forever would
/// deadlock the run inside plan mode, so the engine leaves it autonomously.
/// This is a timeout release, NOT an approval — callers must not word it as
/// one — and it is reserved for unattended runs; an interactive run takes
/// [`expire_approval`] instead. Per-action confirmation dialogs still fence
/// the dangerous steps. Returns the pending plan (if any) so the model keeps
/// executing against it.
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
        assert!(
            !is_active("p5"),
            "timeout must not deadlock the run in plan mode"
        );
        clear("p5");
    }

    /// An INTERACTIVE run's unanswered approval is not an approval: plan mode
    /// stays on and later submissions are refused without a new dialog.
    #[test]
    fn expired_approval_keeps_plan_mode_and_refuses_resubmission() {
        enter("p6").unwrap();
        assert!(!approval_expired("p6"));
        submit_exit("p6", "# waiting for the user").unwrap();
        expire_approval("p6");
        assert!(is_active("p6"), "a timeout must not leave plan mode");
        assert!(approval_expired("p6"));
        // Nothing is pending: a late `confirm_exit` cannot release the plan.
        assert!(confirm_exit("p6").is_none());
        assert!(is_active("p6"));
        // Re-submitting is refused — no second 120s dialog.
        let err = submit_exit("p6", "# try again").unwrap_err();
        assert_eq!(err, APPROVAL_EXPIRED_MESSAGE);
        assert!(is_active("p6"));
        // The message must say the plan was NOT approved and how to finish.
        assert!(err.contains("未获批准"));
        assert!(err.contains("done"));
        // The latch lasts for the run; a fresh plan session starts clean.
        clear("p6");
        assert!(!approval_expired("p6"));
        enter("p6").unwrap();
        assert!(!approval_expired("p6"));
        assert!(submit_exit("p6", "# fresh").is_ok());
        clear("p6");
    }

    /// The unattended release leaves no latch behind, and a task with no
    /// plan session has no expired approval either.
    #[test]
    fn force_exit_and_unknown_tasks_do_not_latch() {
        enter("p7").unwrap();
        submit_exit("p7", "# plan").unwrap();
        assert!(force_exit("p7").is_some());
        assert!(!is_active("p7"));
        assert!(!approval_expired("p7"));
        clear("p7");
        assert!(!approval_expired("never-started"));
        expire_approval("never-started"); // no-op, must not create state
        assert!(!is_active("never-started"));
    }
}

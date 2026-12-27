//! Goals + automatic rounds — a port of deepseek-harness packages/goal and
//! goal-round-driver.
//!
//! The model may create a goal for a long-running task (`create_goal`). While
//! a goal is ACTIVE the engine treats the model's `done()` call as the end of
//! a ROUND rather than the end of the run: a fresh `<goal_round>` prompt is
//! injected and the next round starts automatically, until the goal completes,
//! is blocked, or `max_rounds` is exhausted (harness maxGoalRounds, default
//! here 64 given the 500-step hard cap). Failure rounds count consecutively —
//! after 3 (harness blockedAfterConsecutiveRounds) the goal is auto-blocked
//! with a `<goal_blocked>` wrap-up prompt. State is per-task and cleared when
//! the run ends, mirroring todo.rs.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Default round budget (harness uses 256; the agent's hard step cap is 500,
/// so 64 rounds of work is already a very long run).
pub const DEFAULT_MAX_ROUNDS: u32 = 64;
/// Consecutive failed rounds after which the goal is auto-blocked.
pub const BLOCKED_AFTER_CONSECUTIVE_ROUNDS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Active,
    Paused,
    Completed,
    Blocked,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Phase::Active => "active",
            Phase::Paused => "paused",
            Phase::Completed => "completed",
            Phase::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GoalState {
    pub objective: String,
    pub phase: Phase,
    /// Rounds already started by the round-driver (each `done()` with an
    /// active goal starts one more).
    pub rounds_started: u32,
    pub max_rounds: u32,
    pub blocked_reason: Option<String>,
    /// Consecutive `done()` rounds that reported failure; resets on success.
    pub consecutive_blocked: u32,
}

static STATE: LazyLock<Mutex<HashMap<String, GoalState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// What the loop should do when the model calls `done()`.
#[derive(Debug, PartialEq, Eq)]
pub enum GoalDecision {
    /// No active, armed goal: end the run as usual.
    Finish,
    /// Start another round; `prompt` is the `<goal_round>` (or wrap-up)
    /// message to inject before the next model turn.
    Continue { prompt: String },
}

/// Create a goal (fails if one already exists for this run — the engine holds
/// a single goal per task, harness GoalService semantics).
pub fn create(task_id: &str, objective: &str, max_rounds: u32) -> Result<String, String> {
    let objective = objective.trim();
    if objective.is_empty() {
        return Err("create_goal: `objective` is required".into());
    }
    let mut guard = STATE.lock();
    if guard.contains_key(task_id) {
        return Err(
            "create_goal: this run already has a goal — use update_goal (edit/pause/resume/complete/block/clear) instead"
                .into(),
        );
    }
    // 0 means "unset" (default budget); absurd values are clamped so a
    // typo'd max_rounds=1_000_000 can't outlive the step cap by accident.
    let max_rounds = if max_rounds == 0 {
        DEFAULT_MAX_ROUNDS
    } else {
        max_rounds.clamp(1, 1_000)
    };
    let state = GoalState {
        objective: objective.to_string(),
        phase: Phase::Active,
        rounds_started: 0,
        max_rounds,
        blocked_reason: None,
        consecutive_blocked: 0,
    };
    guard.insert(task_id.to_string(), state.clone());
    Ok(format!(
        "{}\nAutomatic rounds are ON: done() now ends the ROUND, not the run — to finish the goal, call update_goal(action=complete) first, then done().",
        render(&state)
    ))
}

/// Render the current goal for the model, or a nudge when none exists.
pub fn get(task_id: &str) -> String {
    let guard = STATE.lock();
    match guard.get(task_id) {
        Some(state) => render(state),
        None => {
            "No goal for this run. For long-running tasks call create_goal(objective) — the run \
             then continues automatically until the goal completes or is blocked."
                .into()
        }
    }
}

/// Apply an action from `update_goal`: edit / pause / resume / complete /
/// block / clear. Returns a message for the model.
pub fn update(
    task_id: &str,
    action: &str,
    objective: Option<&str>,
    reason: Option<&str>,
) -> Result<String, String> {
    let mut guard = STATE.lock();
    let state = guard
        .get_mut(task_id)
        .ok_or("update_goal: no goal for this run — call create_goal first")?;
    match action {
        "edit" => {
            let objective = objective.map(str::trim).filter(|s| !s.is_empty());
            match objective {
                Some(o) => {
                    state.objective = o.to_string();
                    state.consecutive_blocked = 0;
                    Ok(format!("Goal updated: {}", render(state)))
                }
                None => Err("update_goal(edit): a non-empty `objective` is required".into()),
            }
        }
        "pause" => {
            if state.phase != Phase::Active {
                return Err(format!(
                    "update_goal(pause): goal is {} — only active goals pause",
                    state.phase.label()
                ));
            }
            state.phase = Phase::Paused;
            Ok(format!(
                "Goal paused — done() will now finish the run: {}",
                render(state)
            ))
        }
        "resume" => {
            if state.phase != Phase::Paused {
                return Err(format!(
                    "update_goal(resume): goal is {} — only paused goals resume",
                    state.phase.label()
                ));
            }
            state.phase = Phase::Active;
            Ok(format!(
                "Goal resumed — automatic rounds are on again: {}",
                render(state)
            ))
        }
        "complete" => {
            if state.phase == Phase::Completed {
                return Err("update_goal(complete): goal is already completed".into());
            }
            state.phase = Phase::Completed;
            Ok(format!(
                "Goal completed 🎉 — wrap up with done(): {}",
                render(state)
            ))
        }
        "block" => {
            state.phase = Phase::Blocked;
            state.blocked_reason = Some(reason.unwrap_or("blocked by agent").to_string());
            Ok(format!(
                "Goal blocked — wrap up with done(): {}",
                render(state)
            ))
        }
        "clear" => {
            guard.remove(task_id);
            Ok("Goal cleared — this run now ends with done() as usual.".into())
        }
        other => Err(format!(
            "update_goal: unknown action '{}' — use one of edit|pause|resume|complete|block|clear",
            other
        )),
    }
}

/// First `done` outcome recorded for one model turn (replayed when advancing
/// the goal after all sibling tool calls of the turn finish).
#[derive(Debug, Clone)]
pub struct DoneOutcome {
    pub success: bool,
    pub summary: String,
    pub args: serde_json::Value,
}

/// Coalesces `done` calls within ONE model turn so [`round_driver`] runs at
/// most once per model turn regardless of how many parallel `done` calls the
/// model emitted. First `done` wins deterministically; later ones return
/// `false` from `record` so the loop acknowledges them with a plain
/// `"duplicate done ignored"` tool_result without touching goal counters.
#[derive(Debug, Default)]
pub struct TurnDoneTracker {
    first: Option<DoneOutcome>,
}

impl TurnDoneTracker {
    /// Record a `done` call of the current model turn. Returns `true` only for
    /// the turn's first `done` (stores it); `false` for duplicates.
    pub fn record(&mut self, outcome: DoneOutcome) -> bool {
        if self.first.is_some() {
            false
        } else {
            self.first = Some(outcome);
            true
        }
    }

    /// Take the turn's first `done` outcome (`None` if none or already taken).
    pub fn take(&mut self) -> Option<DoneOutcome> {
        self.first.take()
    }
}

/// The round-driver decision at a `done()` boundary. `success` is the model's
/// own self-report (done(success=...)); a goal turns done() into a round
/// boundary as long as it stays active and armed.
pub fn round_driver(task_id: &str, success: bool) -> GoalDecision {
    let mut guard = STATE.lock();
    let Some(state) = guard.get_mut(task_id) else {
        return GoalDecision::Finish;
    };
    if state.phase != Phase::Active {
        return GoalDecision::Finish;
    }
    if success {
        state.consecutive_blocked = 0;
        if state.rounds_started >= state.max_rounds {
            state.phase = Phase::Blocked;
            state.blocked_reason =
                Some(format!("round limit reached ({} rounds)", state.max_rounds));
            return GoalDecision::Continue {
                prompt: wrapup_blocked(state),
            };
        }
        state.rounds_started += 1;
        GoalDecision::Continue {
            prompt: round_prompt(state),
        }
    } else {
        state.consecutive_blocked += 1;
        // A failed round still spends one of the budgeted rounds: only counting
        // the successful ones let `Round: n/m` under-report and let a goal
        // outlive its stated budget (the run's step cap was the only thing
        // bounding it).
        if state.rounds_started >= state.max_rounds {
            state.phase = Phase::Blocked;
            state.blocked_reason =
                Some(format!("round limit reached ({} rounds)", state.max_rounds));
            return GoalDecision::Continue {
                prompt: wrapup_blocked(state),
            };
        }
        state.rounds_started += 1;
        if state.consecutive_blocked >= BLOCKED_AFTER_CONSECUTIVE_ROUNDS {
            state.phase = Phase::Blocked;
            state.blocked_reason = Some(format!(
                "{} consecutive failed rounds",
                BLOCKED_AFTER_CONSECUTIVE_ROUNDS
            ));
            GoalDecision::Continue {
                prompt: wrapup_blocked(state),
            }
        } else {
            GoalDecision::Continue {
                prompt: format!(
                    "<goal_round>\nObjective: {}\nThis round reported no progress ({} consecutive failed rounds; the goal auto-blocks after {}). Change strategy or verify the current page state before continuing — do not repeat the same failing action.",
                    state.objective,
                    state.consecutive_blocked,
                    BLOCKED_AFTER_CONSECUTIVE_ROUNDS
                ),
            }
        }
    }
}

/// Disarm the goal (e.g. the model hit its output token limit — harness
/// disarms on max-tokens so a truncated turn doesn't re-trigger rounds).
/// Returns true when an ACTIVE goal was paused: the caller must then tell
/// the model, because a paused goal silently turns its next `done()` into
/// the end of the run instead of another round.
/// Whether `task_id` currently has an ACTIVE (non-paused, non-blocked) goal.
/// Plain runs without an active goal end immediately on `done` without running
/// sibling tools after it; goal rounds defer `round_driver` to after the loop.
pub fn is_active(task_id: &str) -> bool {
    STATE
        .lock()
        .get(task_id)
        .is_some_and(|state| state.phase == Phase::Active)
}

pub fn disarm(task_id: &str) -> bool {
    match STATE.lock().get_mut(task_id) {
        Some(state) if state.phase == Phase::Active => {
            state.phase = Phase::Paused;
            true
        }
        _ => false,
    }
}

/// The run is ending while its goal is still ACTIVE — the model replied in
/// plain text instead of finishing the objective, or the hard step cap cut
/// the run off. Nothing can continue the goal after that, so the goal is
/// marked blocked and a USER-facing line is returned for the final report.
/// (The step-limit path used to append the model-facing `<goal_blocked>`
/// wrap-up — "summarize … then call done()" — to the result: an instruction
/// to a model whose loop had already ended, shown to the user.) None when
/// there is no active goal.
pub fn abandon_active(task_id: &str, how_ended: &str) -> Option<String> {
    let mut guard = STATE.lock();
    let state = guard.get_mut(task_id)?;
    if state.phase != Phase::Active {
        return None;
    }
    state.phase = Phase::Blocked;
    state.blocked_reason = Some(how_ended.to_string());
    Some(format!(
        "注意：目标「{}」未被标记为完成——{}（已启动 {}/{} 轮）。",
        state.objective, how_ended, state.rounds_started, state.max_rounds
    ))
}

/// Why a goal is still unfinished at the end of a run: ONLY when its phase
/// is `Blocked` (explicit block, consecutive failures, or round budget
/// exhausted). `Paused` is an intentional stop — `update_goal(pause)` and
/// the truncation-disarm nudge both promise the model that `done()` will now
/// finish the run, so a paused goal does NOT turn `done(success=true)` into
/// an error. `Active` goals that end on a plain-text reply are already caught
/// by `abandon_active` (which transitions them to `Blocked` with a reason).
pub fn unfinished_reason(task_id: &str) -> Option<String> {
    let guard = STATE.lock();
    let state = guard.get(task_id)?;
    match state.phase {
        Phase::Blocked => Some(
            state
                .blocked_reason
                .clone()
                .unwrap_or_else(|| "目标已被标记为受阻".into()),
        ),
        Phase::Active | Phase::Paused | Phase::Completed => None,
    }
}

/// Release the task's goal when its run ends.
pub fn clear(task_id: &str) {
    STATE.lock().remove(task_id);
}

fn round_prompt(state: &GoalState) -> String {
    format!(
        "<goal_round>\nObjective: {}\nRound: {}/{}\nThe run continues automatically until the goal completes, is blocked, or the rounds run out. Keep working toward the objective. IMPORTANT: while the goal stays active, done() ends the ROUND, not the run — to finish, first call update_goal(action=complete), then done(). If you hit a wall, change strategy; report a hard blocker with update_goal(action=block, reason=...).",
        state.objective, state.rounds_started, state.max_rounds
    )
}

fn wrapup_blocked(state: &GoalState) -> String {
    format!(
        "<goal_blocked>\nThe goal was marked blocked: {}. Stop working on it. Wrap up: summarize what was accomplished and what remains, then call done().",
        state.blocked_reason.as_deref().unwrap_or("unknown")
    )
}

fn render(state: &GoalState) -> String {
    let mut s = format!(
        "Goal: {}\nPhase: {} | Rounds started: {}/{} | consecutive failed rounds: {}",
        state.objective,
        state.phase.label(),
        state.rounds_started,
        state.max_rounds,
        state.consecutive_blocked
    );
    if let Some(reason) = &state.blocked_reason {
        s.push_str(&format!("\nBlocked reason: {}", reason));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_requires_objective_and_is_singleton() {
        assert!(create("g1", "", 0).is_err());
        let out = create("g1", "fill the order", 0).unwrap();
        assert!(out.contains("active"));
        assert!(create("g1", "another", 0).is_err());
        clear("g1");
    }

    #[test]
    fn update_state_machine() {
        create("g2", "task", 4).unwrap();
        // edit replaces the objective and resets failure count.
        update("g2", "edit", Some("revised task"), None).unwrap();
        assert!(get("g2").contains("revised task"));
        assert!(update("g2", "pause", None, None)
            .unwrap()
            .contains("paused"));
        assert!(update("g2", "pause", None, None).is_err(), "double pause");
        assert!(update("g2", "resume", None, None)
            .unwrap()
            .contains("resumed"));
        assert!(update("g2", "complete", None, None)
            .unwrap()
            .contains("completed"));
        assert!(
            update("g2", "complete", None, None).is_err(),
            "double complete"
        );
        assert!(update("g2", "clear", None, None).is_ok());
        assert!(get("g2").contains("No goal"));
        assert!(
            update("g2", "edit", Some("x"), None).is_err(),
            "cleared goal"
        );
    }

    #[test]
    fn round_driver_continues_until_rounds_exhausted() {
        create("g3", "long task", 2).unwrap();
        let GoalDecision::Continue { prompt } = round_driver("g3", true) else {
            panic!("first round must continue");
        };
        assert!(prompt.contains("Round: 1/2"));
        let GoalDecision::Continue { prompt } = round_driver("g3", true) else {
            panic!("second round must continue");
        };
        assert!(prompt.contains("Round: 2/2"));
        // Round budget exhausted → auto-block with wrap-up, then Finish.
        let GoalDecision::Continue { prompt } = round_driver("g3", true) else {
            panic!("exhaustion must inject the blocked wrap-up");
        };
        assert!(prompt.contains("goal_blocked"));
        assert!(prompt.contains("round limit reached"));
        assert_eq!(round_driver("g3", true), GoalDecision::Finish);
        clear("g3");
    }

    #[test]
    fn three_consecutive_failures_block() {
        create("g4", "hard task", 10).unwrap();
        for _ in 0..2 {
            let GoalDecision::Continue { prompt } = round_driver("g4", false) else {
                panic!("must keep retrying");
            };
            assert!(prompt.contains("consecutive failed rounds"));
            assert!(prompt.contains("Change strategy"));
        }
        let GoalDecision::Continue { prompt } = round_driver("g4", false) else {
            panic!("third failure must block");
        };
        assert!(prompt.contains("goal_blocked"));
        assert_eq!(
            round_driver("g4", true),
            GoalDecision::Finish,
            "blocked goals finish"
        );
        clear("g4");
    }

    #[test]
    fn success_resets_failure_counter() {
        create("g5", "flaky", 10).unwrap();
        let GoalDecision::Continue { .. } = round_driver("g5", false) else {
            panic!();
        };
        let GoalDecision::Continue { prompt } = round_driver("g5", true) else {
            panic!();
        };
        // The failed round above spent budget too (failed rounds count against
        // max_rounds), so this successful one is round 2 — and it resets the
        // consecutive-failure counter.
        assert!(prompt.contains("Round: 2/10"));
        // One failure after a success resets the consecutive counter.
        let GoalDecision::Continue { prompt } = round_driver("g5", false) else {
            panic!();
        };
        assert!(prompt.contains("1 consecutive failed rounds"));
        clear("g5");
    }

    #[test]
    fn paused_or_completed_goals_finish() {
        create("g6", "t", 5).unwrap();
        update("g6", "pause", None, None).unwrap();
        assert_eq!(round_driver("g6", true), GoalDecision::Finish);
        update("g6", "resume", None, None).unwrap();
        update("g6", "complete", None, None).unwrap();
        assert_eq!(round_driver("g6", true), GoalDecision::Finish);
        clear("g6");
    }

    /// `unfinished_reason` marks ONLY `Blocked` goals unfinished. A paused
    /// goal (`update_goal(pause)` or truncation disarm) deliberately finishes
    /// on the next `done()`, matching update_goal's result text, the
    /// truncation-disarm nudge and `round_driver` returning `Finish`.
    #[test]
    fn unfinished_reason_only_blocks_blocked_phase_not_paused() {
        // Absent -> None.
        assert!(unfinished_reason("g-unf-none").is_none());

        // Active -> None here; plain-text abandonment is handled by
        // abandon_active (which flips it to Blocked and then returns Some).
        create("g-unf", "objective", 5).unwrap();
        assert!(unfinished_reason("g-unf").is_none());
        assert!(matches!(
            round_driver("g-unf", true),
            GoalDecision::Continue { .. }
        ));

        // Pause via update_goal -> round_driver Finish AND unfinished_reason None.
        create("g-unf-pause", "objective", 5).unwrap();
        update("g-unf-pause", "pause", None, None).unwrap();
        assert_eq!(round_driver("g-unf-pause", true), GoalDecision::Finish);
        assert_eq!(
            unfinished_reason("g-unf-pause"),
            None,
            "paused goal finishes on done()"
        );

        // Truncation disarm also pauses -> None.
        create("g-unf-disarm", "objective", 5).unwrap();
        assert!(disarm("g-unf-disarm"));
        assert_eq!(
            unfinished_reason("g-unf-disarm"),
            None,
            "disarmed goal not unfinished"
        );

        // Blocked -> Some(reason).
        update("g-unf-pause", "resume", None, None).unwrap();
        update("g-unf-pause", "block", None, Some("need login")).unwrap();
        assert_eq!(unfinished_reason("g-unf-pause"), Some("need login".into()));
        assert_eq!(round_driver("g-unf-pause", true), GoalDecision::Finish);

        // Completed -> None.
        update("g-unf", "complete", None, None).unwrap();
        assert_eq!(unfinished_reason("g-unf"), None);

        // Plain-text exit while active -> abandon_active blocks it -> Some.
        create("g-unf-abandon", "objective", 5).unwrap();
        assert!(abandon_active("g-unf-abandon", "ended in plain text").is_some());
        assert!(unfinished_reason("g-unf-abandon").is_some());

        for id in ["g-unf", "g-unf-pause", "g-unf-disarm", "g-unf-abandon"] {
            clear(id);
        }
    }

    #[test]
    fn disarm_and_abandon() {
        create("g7", "t", 5).unwrap();
        assert!(disarm("g7"), "an active goal is disarmed");
        assert!(!disarm("g7"), "already paused — nothing to disarm");
        assert_eq!(round_driver("g7", true), GoalDecision::Finish);
        update("g7", "resume", None, None).unwrap();
        // The run ends with the goal active → a user-facing notice, and the
        // goal is left blocked (never "active" on a finished run).
        let notice = abandon_active("g7", "达到步数上限").unwrap();
        assert!(notice.contains("达到步数上限"));
        assert!(notice.contains("「t」"), "names the objective: {notice}");
        assert!(
            !notice.contains("done()"),
            "addresses the user, not the model"
        );
        assert!(get("g7").contains("blocked"));
        assert!(abandon_active("g7", "x").is_none(), "no longer active");
        clear("g7");
        // Completed and absent goals produce no notice.
        create("g8", "t", 5).unwrap();
        update("g8", "complete", None, None).unwrap();
        assert!(abandon_active("g8", "x").is_none());
        clear("g8");
        assert!(abandon_active("nobody", "x").is_none());
    }

    /// M20: multiple `done`s in ONE model turn advance the goal at most once
    /// per turn, and phase=Blocked still runs one `<goal_blocked>` wrap-up turn
    /// before `round_driver` returns `Finish`.
    #[test]
    fn turn_done_tracker_advances_once_per_turn_with_wrapup_turn() {
        let task_id = "g-turn-coalesce-test";
        create(task_id, "finish carefully", 10).unwrap();

        // Turn 1: three parallel done(success=false). Only first is recorded.
        let mut t1 = TurnDoneTracker::default();
        assert!(t1.record(DoneOutcome {
            success: false,
            summary: "fail 1".into(),
            args: serde_json::json!({"success": false}),
        }));
        assert!(!t1.record(DoneOutcome {
            success: false,
            summary: "fail 2".into(),
            args: serde_json::json!({"success": false}),
        }));
        assert!(!t1.record(DoneOutcome {
            success: false,
            summary: "fail 3".into(),
            args: serde_json::json!({"success": false}),
        }));
        // Non-done siblings don't touch the tracker.
        let out1 = t1.take().unwrap();
        assert_eq!(out1.summary, "fail 1", "first done wins deterministically");
        assert!(t1.take().is_none(), "already taken — at most one advance");
        assert!(matches!(
            round_driver(task_id, out1.success),
            GoalDecision::Continue { .. }
        ));
        let s1 = get(task_id);
        assert!(
            s1.contains("Rounds started: 1/10"),
            "one round, not 3: {s1}"
        );
        assert!(s1.contains("consecutive failed rounds: 1"), "{s1}");
        assert_eq!(unfinished_reason(task_id), None);

        // Turn 2: two failed done → 2nd consecutive failure, still Active.
        let mut t2 = TurnDoneTracker::default();
        t2.record(DoneOutcome {
            success: false,
            summary: "t2 fail".into(),
            args: serde_json::json!({}),
        });
        t2.record(DoneOutcome {
            success: false,
            summary: "dup".into(),
            args: serde_json::json!({}),
        });
        let out2 = t2.take().unwrap();
        let GoalDecision::Continue { prompt: p2 } = round_driver(task_id, out2.success) else {
            panic!("second failure must still Continue");
        };
        assert!(
            !p2.contains("<goal_blocked>"),
            "not blocked at 2 failures: {p2}"
        );
        assert_eq!(unfinished_reason(task_id), None);

        // Turn 3: third failure blocks the goal BUT returns wrap-up Continue.
        let mut t3 = TurnDoneTracker::default();
        t3.record(DoneOutcome {
            success: false,
            summary: "t3 fail".into(),
            args: serde_json::json!({}),
        });
        t3.record(DoneOutcome {
            success: false,
            summary: "dup3".into(),
            args: serde_json::json!({}),
        });
        let out3 = t3.take().unwrap();
        let GoalDecision::Continue { prompt: p3 } = round_driver(task_id, out3.success) else {
            panic!("third failure must return wrap-up Continue, not Finish");
        };
        assert!(p3.contains("<goal_blocked>"), "{p3}");
        assert_eq!(
            unfinished_reason(task_id).as_deref(),
            Some("3 consecutive failed rounds")
        );

        // Turn 4 (wrap-up turn): done() now returns Finish once, and the goal
        // is reported unfinished (error) even if model says success=true.
        assert_eq!(round_driver(task_id, true), GoalDecision::Finish);
        assert!(unfinished_reason(task_id).is_some());

        clear(task_id);
    }
}

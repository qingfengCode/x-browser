//! Task bookkeeping tools: the todo_write checklist, human-in-the-loop
//! questions, plan-mode enter/submit, and goal management. None of these
//! touch the page.

use serde_json::json;
use tauri::Emitter;

use super::util::{arg_u64, ask_user_via_channel, first_answer_text};
use super::ToolCtx;
use crate::llm::ToolCall;

pub(super) async fn run(
    ctx: &ToolCtx<'_>,
    tc: &ToolCall,
    args: &serde_json::Value,
) -> Result<String, String> {
    let ToolCtx {
        app,
        controller,
        task_id,
        step,
        tc_index,
        unattended,
        ..
    } = ctx;
    let (step, tc_index) = (*step, *tc_index);

    match tc.function.name.as_str() {
        // --- task checklist (todo_write: whole-list replacement) -----------
        "todo_write" => {
            // Pure bookkeeping — no page effect, so never gated by the
            // confirmation contract. Whole-list replacement, engine-side
            // canonical state, counts echoed back to the model.
            let items = args.get("items").cloned().unwrap_or(json!([]));
            let out = crate::agent::todo::apply(task_id, &items)?;
            // Notify the frontend (no listener yet — reserved for a future
            // task-checklist panel in the run view).
            let _ = app.emit(
                "xbr://agent-todos",
                json!({ "taskId": task_id, "items": items }),
            );
            Ok(out)
        }
        // --- human-in-the-loop: the model asks the user a question -----------
        "ask_user_question" => {
            // Pauses the run until the user answers (or the timeout); the
            // answers come back to the model as the tool result, one per
            // question in order. Frontend shows a dialog on xbr://agent-ask-user.
            let questions = args.get("questions").cloned().unwrap_or(json!([]));
            let count = questions.as_array().map(|a| a.len()).unwrap_or(0);
            if count == 0 {
                return Err("ask_user_question requires a non-empty `questions` array".into());
            }
            if count > 5 {
                return Err("ask_user_question supports at most 5 questions per call".into());
            }
            let req_id = format!("{}-{}-ask-{}", task_id, step, tc_index);
            match ask_user_via_channel(app, controller, task_id, &req_id, questions).await {
                Some(answers) => Ok(format!(
                    "User answered:\n{}",
                    serde_json::to_string_pretty(&answers).unwrap_or_default()
                )),
                None => {
                    controller.dismiss_ask(&req_id);
                    Err("用户未在 120 秒内回答，问题已跳过。请基于已有信息继续，或把问题改得更具体后再次询问。".into())
                }
            }
        }
        // --- plan mode (计划-执行分离): enter / submit-for-approval -----------
        "enter_plan_mode" => crate::agent::plan::enter(task_id),
        "exit_plan_mode" => {
            // An earlier submission already went unanswered this run: refuse
            // at once instead of opening another 120s dialog (see
            // `approval_timeout`).
            if crate::agent::plan::approval_expired(task_id) {
                return Ok(crate::agent::plan::APPROVAL_EXPIRED_MESSAGE.into());
            }
            // The plan is validated engine-side (complete markdown, `#`
            // heading — deepseek-harness exit_plan_mode), then handed to the
            // user for approval through the SAME dialog channel as
            // ask_user_question. Approval exits plan mode and returns the
            // approved plan; rejection keeps planning.
            let plan = args.get("plan").and_then(|v| v.as_str()).unwrap_or("");
            let submitted = crate::agent::plan::submit_exit(task_id, plan)?;
            let preview: String = {
                let chars: Vec<char> = submitted.chars().collect();
                if chars.len() > 3_000 {
                    format!(
                        "{}…（完整计划共 {} 字符，审批通过后将在上下文中生效）",
                        chars[..3_000].iter().collect::<String>(),
                        chars.len()
                    )
                } else {
                    submitted.clone()
                }
            };
            let req_id = format!("{}-{}-plan-{}", task_id, step, tc_index);
            let questions = json!([{
                "question": format!("Agent 请求退出规划模式并开始执行，请审批它的计划：\n\n{}", preview),
                "header": "Plan approval",
                "options": [
                    { "label": "Approve (Recommended)", "description": "批准计划，agent 按批准的计划开始执行" },
                    { "label": "Keep planning", "description": "计划不完整或方向不对，agent 继续完善计划后重新提交" }
                ],
                "multi_select": false,
            }]);
            match ask_user_via_channel(app, controller, task_id, &req_id, questions).await {
                Some(answers) => {
                    let verdict = first_answer_text(&answers);
                    if is_plan_approval(&verdict) {
                        if let Some(plan) = crate::agent::plan::confirm_exit(task_id) {
                            Ok(format!(
                                "用户已批准计划。你已退出 plan mode，现在按批准的计划逐步执行：\n\n{}",
                                plan
                            ))
                        } else {
                            Ok("用户已批准。已退出 plan mode，开始执行计划。".into())
                        }
                    } else {
                        crate::agent::plan::reject_exit(task_id);
                        Ok("用户未批准该计划。请继续留在 plan mode：根据反馈完善计划（需要澄清时可用 ask_user_question 询问具体要求），然后再次调用 exit_plan_mode 重新提交。".into())
                    }
                }
                None => {
                    controller.dismiss_ask(&req_id);
                    match approval_timeout(task_id, *unattended) {
                        // Unattended run (MCP / script): nobody will ever
                        // answer — released so the run is not deadlocked in
                        // plan mode. NOT an approval, and worded that way.
                        Some(plan) => Ok(unattended_release_message(&plan)),
                        // Interactive run: the user has not answered, so
                        // nothing is approved — plan mode stays on.
                        None => Ok(crate::agent::plan::APPROVAL_EXPIRED_MESSAGE.into()),
                    }
                }
            }
        }
        // --- goals: long-running objectives with automatic rounds -----------
        "get_goal" => Ok(crate::agent::goal::get(task_id)),
        "create_goal" => {
            let objective = args
                .get("objective")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let max_rounds = arg_u64(args, "max_rounds").unwrap_or(0) as u32;
            crate::agent::goal::create(task_id, &objective, max_rounds)
        }
        "update_goal" => {
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let objective = args
                .get("objective")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            crate::agent::goal::update(task_id, &action, objective.as_deref(), reason.as_deref())
        }
        other => Err(format!("meta: unknown tool {}", other)),
    }
}

/// What an unanswered plan approval means for the run.
///
/// - Unattended (MCP server / script runner): nobody will ever answer — leave
///   plan mode and hand back the pending plan, so the run is not deadlocked.
///   This is a timeout release, never an approval.
/// - Interactive (scene runner / chat sidebar): the user simply has not
///   answered, so the plan is NOT approved — plan mode stays on, and later
///   submissions are refused so the model cannot loop on the 120s dialog.
///
/// Returns the plan the run may proceed with, if any. Before this split, a
/// timeout always left plan mode: a user who took two minutes to read the
/// plan had "approved" it.
fn approval_timeout(task_id: &str, unattended: bool) -> Option<String> {
    if unattended {
        crate::agent::plan::force_exit(task_id)
    } else {
        crate::agent::plan::expire_approval(task_id);
        None
    }
}

/// The tool result for the unattended timeout release — it must never read
/// as "the user approved".
fn unattended_release_message(plan: &str) -> String {
    format!(
        "用户未在 120 秒内审批计划（无人值守运行超时放行，并非用户批准）。已自动退出 plan mode——请只按已提交的计划执行，不要扩大范围；危险操作仍需确认。\n\n继续以该计划为准执行：\n\n{}",
        plan
    )
}

/// Whether a free-text plan verdict means "approve".
///
/// The dialog offers "Approve (Recommended)" / "Keep planning", but the user
/// can also type an answer. Negatives are checked FIRST: a plain substring
/// test made "不同意"/"不批准" match the approval words, which silently
/// turned an explicit rejection into an approval and left plan mode — the
/// human gate defeated by one word. "没问题，批准" has no negative phrase and
/// still approves.
fn is_plan_approval(verdict: &str) -> bool {
    let text = verdict.trim().to_ascii_lowercase();
    if text.is_empty() {
        return false;
    }
    const NEGATIVE: &[&str] = &[
        "不批准",
        "不同意",
        "不通过",
        "不允许",
        "不接受",
        "不采纳",
        "不认可",
        "不赞成",
        "不认同",
        "不用了",
        "不可以",
        "不能",
        "没法",
        "无法",
        "不需要",
        "不太",
        "不是很",
        "未批准",
        "未同意",
        "未通过",
        "未接受",
        "没批准",
        "没同意",
        "没通过",
        "没有批准",
        "没有同意",
        "没有通过",
        "先不",
        "暂不",
        "别批准",
        "勿批准",
        "拒绝",
        "反对",
        "驳回",
        "继续规划",
        "继续计划",
        "keep planning",
        "disapprove",
        "unapprov",
        "not approve",
        "don't approve",
        "do not approve",
        "can't",
        "cant approve",
        "won't",
        "wont approve",
        "cannot",
        "reject",
        "deny",
        "decline",
    ];
    if NEGATIVE.iter().any(|n| text.contains(n)) {
        return false;
    }
    const POSITIVE: &[&str] = &["approve", "批准", "同意", "通过", "可以执行", "没问题"];
    POSITIVE.iter().any(|p| text.contains(p))
}

#[cfg(test)]
mod tests {
    use super::{approval_timeout, is_plan_approval, unattended_release_message};

    #[test]
    fn option_labels_are_classified() {
        assert!(is_plan_approval("Approve (Recommended)"));
        assert!(!is_plan_approval("Keep planning"));
    }

    #[test]
    fn explicit_negation_is_not_approval() {
        for verdict in [
            "不同意",
            "不批准",
            "我不同意这个计划",
            "不能批准",
            "不能同意",
            "不能通过",
            "不通过",
            "未批准",
            "没有通过",
            "不太同意",
            "不赞成",
            "拒绝",
            "先不执行，继续规划",
            "disapprove",
            "do not approve",
            "not approve",
            "can't approve",
            "won't approve",
            "I cannot approve this",
        ] {
            assert!(!is_plan_approval(verdict), "{verdict:?} must not approve");
        }
    }

    #[test]
    fn custom_approval_text_still_approves() {
        for verdict in [
            "批准",
            "同意",
            "我同意",
            "通过",
            "没问题，批准吧",
            "approve",
        ] {
            assert!(is_plan_approval(verdict), "{verdict:?} must approve");
        }
    }

    #[test]
    fn empty_or_unrelated_verdicts_do_not_approve() {
        assert!(!is_plan_approval(""));
        assert!(!is_plan_approval("   "));
        assert!(!is_plan_approval("再想想"));
    }

    /// Only an unattended run is released from plan mode on timeout. An
    /// interactive run keeps plan mode (nothing is approved) and refuses to
    /// re-open the dialog; the unattended release is never worded as an
    /// approval.
    #[test]
    fn approval_timeout_keeps_interactive_runs_in_plan_mode() {
        use crate::agent::plan;
        const INTERACTIVE: &str = "meta-interactive-timeout";
        const UNATTENDED: &str = "meta-unattended-timeout";

        plan::enter(INTERACTIVE).unwrap();
        plan::submit_exit(INTERACTIVE, "# interactive plan").unwrap();
        assert_eq!(approval_timeout(INTERACTIVE, false), None);
        assert!(
            plan::is_active(INTERACTIVE),
            "an interactive timeout must not leave plan mode"
        );
        assert!(plan::approval_expired(INTERACTIVE));
        assert!(
            plan::submit_exit(INTERACTIVE, "# again").is_err(),
            "no second 120s dialog"
        );

        plan::enter(UNATTENDED).unwrap();
        plan::submit_exit(UNATTENDED, "# unattended plan").unwrap();
        let released = approval_timeout(UNATTENDED, true).unwrap();
        assert!(released.contains("# unattended plan"));
        assert!(
            !plan::is_active(UNATTENDED),
            "an unattended run must not deadlock in plan mode"
        );
        assert!(!plan::approval_expired(UNATTENDED));
        let msg = unattended_release_message(&released);
        assert!(msg.contains("并非用户批准"), "{msg}");
        assert!(!msg.contains("已批准") && !msg.contains("批准了"), "{msg}");

        plan::clear(INTERACTIVE);
        plan::clear(UNATTENDED);
    }
}

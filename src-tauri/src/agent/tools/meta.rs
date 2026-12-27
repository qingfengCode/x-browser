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
            // Validate + normalize BEFORE `ask_user_via_channel` registers the
            // pending oneshot or emits any event: malformed payloads must fail
            // fast, never arm a 120s channel the frontend cannot render.
            let questions = normalize_ask_questions(args)?;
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
                    // The ask Drop guard already dismissed the pending entry
                    // and emitted `dialog-closed`.
                    Ok(approval_timeout(task_id))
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

/// Validate and normalize `ask_user_question` payloads to the frontend's
/// `AskQuestion` contract (`{question, header?, options: [{label, description}], multi_select}`).
/// Mirrors `normalizeAsk` in `useAgentDialogs.ts` (string options allowed;
/// object options use `label`, falling back to a non-empty `description` when
/// `label` is omitted), except malformed entries are REJECTED rather than
/// silently dropped: dropping a question or option changes what the user was
/// asked. `options: null` is present-but-not-an-array and is refused.
fn normalize_ask_questions(args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let questions = args
        .get("questions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "ask_user_question requires a non-empty `questions` array".to_string())?;
    if questions.is_empty() {
        return Err("ask_user_question requires a non-empty `questions` array".into());
    }
    if questions.len() > 5 {
        return Err("ask_user_question supports at most 5 questions per call".into());
    }

    let mut normalized = Vec::with_capacity(questions.len());
    for (qi, q) in questions.iter().enumerate() {
        let obj = q
            .as_object()
            .ok_or_else(|| format!("ask_user_question: questions[{}] 必须是对象", qi))?;
        let question = obj
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "ask_user_question: questions[{}].question 必须是非空字符串",
                    qi
                )
            })?;

        let header = match obj.get("header") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(format!(
                    "ask_user_question: questions[{}].header 必须是字符串",
                    qi
                ))
            }
        };

        let mut options_out = Vec::new();
        match obj.get("options") {
            None => {}
            Some(serde_json::Value::Array(items)) => {
                for (oi, item) in items.iter().enumerate() {
                    let option = match item {
                        serde_json::Value::String(s) if !s.trim().is_empty() => {
                            json!({ "label": s.trim(), "description": "" })
                        }
                        serde_json::Value::String(_) => {
                            return Err(format!(
                                "ask_user_question: questions[{}].options[{}] label 不能为空",
                                qi, oi
                            ))
                        }
                        serde_json::Value::Object(o) => {
                            if o.get("label").is_some_and(|v| !v.is_null() && !v.is_string()) {
                                return Err(format!(
                                    "ask_user_question: questions[{}].options[{}].label 必须是字符串",
                                    qi, oi
                                ));
                            }
                            if o.get("description")
                                .is_some_and(|v| !v.is_null() && !v.is_string())
                            {
                                return Err(format!(
                                    "ask_user_question: questions[{}].options[{}].description 必须是字符串",
                                    qi, oi
                                ));
                            }
                            let label = o.get("label").and_then(|v| v.as_str()).unwrap_or("");
                            let description =
                                o.get("description").and_then(|v| v.as_str()).unwrap_or("");
                            let chosen = if !label.trim().is_empty() {
                                label
                            } else if !description.trim().is_empty() {
                                description
                            } else {
                                return Err(format!(
                                    "ask_user_question: questions[{}].options[{}] 缺少非空 label",
                                    qi, oi
                                ));
                            };
                            json!({ "label": chosen, "description": description })
                        }
                        _ => {
                            return Err(format!(
                                "ask_user_question: questions[{}].options[{}] 必须是 label 字符串或选项对象",
                                qi, oi
                            ))
                        }
                    };
                    options_out.push(option);
                }
            }
            Some(_) => {
                return Err(format!(
                    "ask_user_question: questions[{}].options 若提供必须是数组",
                    qi
                ))
            }
        }

        let multi_select = match obj.get("multi_select") {
            None => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(_) => {
                return Err(format!(
                    "ask_user_question: questions[{}].multi_select 必须是布尔值",
                    qi
                ))
            }
        };

        let mut out = serde_json::Map::new();
        out.insert("question".into(), json!(question));
        out.insert("options".into(), serde_json::Value::Array(options_out));
        out.insert("multi_select".into(), json!(multi_select));
        if let Some(header) = header {
            out.insert("header".into(), json!(header));
        }
        normalized.push(serde_json::Value::Object(out));
    }
    Ok(serde_json::Value::Array(normalized))
}

/// What an unanswered plan approval means for the run: ALWAYS keep plan mode
/// active and never treat a timeout as permission to execute (`script-`,
/// `mcp-` and `task-` runs now have a visible global dialog host, and letting
/// "unattended" runs auto-exit plan mode on timeout failed OPEN while their
/// dangerous tools failed closed on timeout). Latch further submissions for
/// this run so the model does not loop on 120s dialogs.
fn approval_timeout(task_id: &str) -> String {
    crate::agent::plan::expire_approval(task_id);
    crate::agent::plan::APPROVAL_EXPIRED_MESSAGE.to_string()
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
        "别同意",
        "别通过",
        "别执行",
        "勿批准",
        "勿同意",
        "勿通过",
        "请勿批准",
        "请勿同意",
        "请勿通过",
        "未获批准",
        "未获同意",
        "未获通过",
        "不予批准",
        "不予同意",
        "不予通过",
        "不要批准",
        "不要同意",
        "不要通过",
        "不要执行",
        "不必批准",
        "不必同意",
        "不必通过",
        "无需批准",
        "无需同意",
        "无需通过",
        "毋须批准",
        "毋须同意",
        "毋须通过",
        "不需要批准",
        "不要执行",
        "不要开始",
        "不要继续",
        "不必执行",
        "无需执行",
        "毋须执行",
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
    use super::{approval_timeout, is_plan_approval, normalize_ask_questions};
    use serde_json::json;

    #[test]
    fn ask_questions_reject_malformed_items_without_arming_channel() {
        let bad = [
            json!({}),
            json!({"questions": null}),
            json!({"questions": []}),
            json!({"questions": "pick one"}),
            json!({"questions": [null]}),
            json!({"questions": [7]}),
            json!({"questions": [[]]}),
            json!({"questions": [{"question": null}]}),
            json!({"questions": [{"question": 42}]}),
            json!({"questions": [{"question": "   "}]}),
            json!({"questions": [{"question": "ok", "options": null}]}),
            json!({"questions": [{"question": "ok", "options": {"label": "a"}}]}),
            json!({"questions": [{"question": "ok", "options": [null]}]}),
            json!({"questions": [{"question": "ok", "options": [12]}]}),
            json!({"questions": [{"question": "ok", "options": [""]}]}),
            json!({"questions": [{"question": "ok", "options": [{}]}]}),
            json!({"questions": [{"question": "ok", "options": [{"label": 3}]}]}),
            json!({"questions": [{"question": "ok", "multi_select": "true"}]}),
            json!({"questions": [{"question": "ok", "multi_select": null}]}),
            json!({"questions": [{"question": "ok", "header": 1}]}),
        ];
        for input in bad {
            // `normalize_ask_questions` is called with `?` BEFORE
            // `ask_user_via_channel` (register_ask + event emit), so every Err
            // here returns from `run` without registering or emitting a dialog.
            assert!(
                normalize_ask_questions(&input).is_err(),
                "{input} must fail"
            );
        }
    }

    #[test]
    fn ask_questions_normalize_to_frontend_contract() {
        let input = json!({
            "questions": [
                {
                    "question": "  选哪个方案？  ",
                    "header": "方案",
                    "options": ["甲", {"label": "乙", "description": "说明"}, {"description": "丙"}],
                    "multi_select": true
                },
                { "question": "确认继续吗？" }
            ]
        });
        let out = normalize_ask_questions(&input).unwrap();
        let qs = out.as_array().unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0]["question"], "选哪个方案？");
        assert_eq!(qs[0]["header"], "方案");
        assert_eq!(qs[0]["multi_select"], true);
        assert_eq!(
            qs[0]["options"][0],
            json!({"label": "甲", "description": ""})
        );
        assert_eq!(
            qs[0]["options"][1],
            json!({"label": "乙", "description": "说明"})
        );
        assert_eq!(
            qs[0]["options"][2],
            json!({"label": "丙", "description": "丙"})
        );
        assert_eq!(qs[1]["options"], json!([]));
        assert_eq!(qs[1]["multi_select"], false);
    }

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
            "不要批准",
            "不要同意",
            "不要通过",
            "不必批准",
            "不必同意",
            "不必通过",
            "无需批准",
            "无需同意",
            "无需通过",
            "毋须批准",
            "毋须同意",
            "毋须通过",
            "不需要批准",
            "用户说：不要同意这个方案",
            "别同意",
            "勿同意",
            "请勿同意",
            "别通过",
            "勿通过",
            "别批准",
            "未获批准",
            "未获同意",
            "不予批准",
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
            "没问题，批准",
            "不要改计划，批准吧",
            "不用改代码了，同意执行",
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

    /// NO run kind — interactive, `script-`, `mcp-` or `task-` — ever exits
    /// plan mode on an unanswered approval timeout. Plan mode stays active,
    /// nothing is approved, and further submissions are refused so the model
    /// cannot loop on the 120s dialog.
    #[test]
    fn approval_timeout_keeps_every_run_kind_in_plan_mode() {
        use crate::agent::plan;
        for id in [
            "meta-interactive-timeout",
            "meta-unattended-timeout",
            "script-123",
            "mcp-abc",
            "task-def",
        ] {
            plan::enter(id).unwrap();
            plan::submit_exit(id, "# submitted plan").unwrap();
            let msg = approval_timeout(id);
            assert!(
                plan::is_active(id),
                "{id}: timeout must NOT leave plan mode"
            );
            assert!(
                plan::approval_expired(id),
                "{id}: latch further submissions"
            );
            assert!(
                plan::submit_exit(id, "# again").is_err(),
                "{id}: no second 120s dialog"
            );
            assert!(msg.contains("未在 120 秒内审批计划"), "{id}: {msg}");
            assert!(msg.contains("plan mode 保持开启"), "{id}: {msg}");
            assert!(msg.contains("计划未获批准"), "{id}: {msg}");
            plan::clear(id);
        }
    }
}

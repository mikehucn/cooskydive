//! Tests for [`super`] (`engine`).

use super::*;

#[test]
fn stall_with_no_action_line_may_retry_once() {
    assert!(stall_retry_allowed(Some("model stream stall timeout (60s)"), true));
}

#[test]
fn stall_after_an_action_line_is_not_retried() {
    // 负例：已经执行过动作再断流，重试会把同一次点击做两遍。
    assert!(!stall_retry_allowed(Some("model stream stall timeout (60s)"), false));
    assert!(!stall_retry_allowed(Some("fast action connect error"), true));
    assert!(!stall_retry_allowed(None, true));
}

#[test]
fn empty_model_is_not_configured_and_named_model_is() {
    assert!(!model_configured(""));
    assert!(!model_configured("   "));
    assert!(model_configured("vision-model"));
}

#[test]
fn failed_model_call_does_not_announce_completion() {
    assert_eq!(task_done_event_text(false, None, &EndReason::Error), None);
    assert_eq!(
        task_done_event_text(true, None, &EndReason::Done).as_deref(),
        Some("回复：任务完成")
    );
    // 负例：模型已经口头回复过时，终态不再另报任务完成。
    assert_eq!(
        task_done_event_text(true, Some("回复：已回到文档第一页。"), &EndReason::Done).as_deref(),
        Some("")
    );
}

#[test]
fn unfinished_task_does_not_announce_completion() {
    assert_eq!(
        task_done_event_text(false, None, &EndReason::MaxSteps).as_deref(),
        Some("任务未确认完成")
    );
    assert_eq!(
        task_done_event_text(false, Some("回复：我在，请说需要我做什么。"), &EndReason::MaxSteps)
            .as_deref(),
        Some("任务未确认完成")
    );
    // 负例：复核没确认完成时，即使模型走过 done，也不能报任务完成。
    assert_ne!(
        task_done_event_text(false, None, &EndReason::Done).as_deref(),
        Some("回复：任务完成")
    );
}

#[test]
fn two_identical_two_step_signatures_are_a_cycle() {
    let sigs = vec![
        "press ENTER".to_string(),
        "press F2".to_string(),
        "press ENTER".to_string(),
        "press F2".to_string(),
    ];
    assert_eq!(detect_cycle(&sigs), 2);
}

#[test]
fn a_two_step_sequence_that_appears_once_is_not_a_cycle() {
    let sigs = vec!["press ENTER".to_string(), "press F2".to_string()];
    assert_eq!(detect_cycle(&sigs), 0);
}

#[test]
fn cycle_detection_does_not_key_off_a_filename_or_named_key() {
    // 负例：换成普通点击签名，重复两段同样判定为循环；只出现一次不判定。
    let repeated = vec![
        "click 10 10".to_string(),
        "click 20 20".to_string(),
        "click 10 10".to_string(),
        "click 20 20".to_string(),
    ];
    assert_eq!(detect_cycle(&repeated), 2);
    let once = vec!["type report.txt".to_string(), "press ENTER".to_string()];
    assert_eq!(detect_cycle(&once), 0);
}

#[test]
fn fourth_reflection_is_the_final_check() {
    assert!(!reflection_round_is_final(3));
    assert!(reflection_round_is_final(4));
}

#[test]
fn unconfirmed_cycle_end_is_visible_and_not_completion() {
    let text = task_done_event_text(false, None, &EndReason::Cycle);
    assert_eq!(text.as_deref(), Some("任务停在重复动作，未确认完成"));
    assert_ne!(text.as_deref(), Some("回复：任务完成"));
    assert_ne!(text.as_deref(), Some(""));
}

#[test]
fn unfinished_text_does_not_depend_on_a_filename_or_named_key() {
    // 负例：结束文案只看结束原因，不看具体按键名或文件名。
    assert_eq!(
        unfinished_task_text(&EndReason::Cycle),
        "任务停在重复动作，未确认完成"
    );
    assert_eq!(unfinished_task_text(&EndReason::BurstEscalated), "任务未确认完成");
    assert_eq!(unfinished_task_text(&EndReason::MaxSteps), "任务未确认完成");
}

#[test]
fn model_call_error_does_not_start_another_reflection() {
    assert!(!should_reflect("smart", &EndReason::Error, false, false, true));
    assert!(!should_reflect("always", &EndReason::Error, true, false, true));
}

#[test]
fn gui_action_still_reflects_and_plain_overlay_does_not() {
    assert!(should_reflect("smart", &EndReason::Done, true, false, false));
    // 负例：只做了覆盖层提示、没有界面动作时，不因为普通完成就再反思一轮。
    assert!(!should_reflect("smart", &EndReason::Done, false, true, false));
}

fn reply_cmd(verb: &str, text: &str) -> ActionCommand {
    ActionCommand {
        verb: verb.to_string(),
        args: serde_json::json!({ "text": text }),
        raw: format!("{verb} \"{text}\""),
    }
}

#[test]
fn say_and_done_in_one_step_keep_a_single_reply() {
    let say = reply_cmd("say", "已进入问答模式，请直接提问。");
    let done = reply_cmd("done", "已进入问答模式");
    let commands = vec![say.clone(), done.clone()];
    let results = vec![ActionResult::ok(&say), ActionResult::ok(&done)];
    assert_eq!(
        step_reply_text(&commands, &results).as_deref(),
        Some("已进入问答模式，请直接提问。")
    );
    let spoken = reply_cmd("say", "我在，请说。");
    let receipt = reply_cmd("done", "已应答");
    assert_eq!(
        step_reply_text(
            &[spoken.clone(), receipt.clone()],
            &[ActionResult::ok(&spoken), ActionResult::ok(&receipt)],
        )
        .as_deref(),
        Some("我在，请说。")
    );
    // 负例：只有完成说明、没有单独回答时，仍保留这一句，而不是丢掉。
    let only_done = vec![done.clone()];
    let only_done_results = vec![ActionResult::ok(&done)];
    assert_eq!(
        step_reply_text(&only_done, &only_done_results).as_deref(),
        Some("已进入问答模式")
    );
    let click = ActionCommand {
        verb: "click".into(),
        args: serde_json::json!({ "x": 1, "y": 2 }),
        raw: "click 1 2".into(),
    };
    assert_eq!(step_reply_text(&[click.clone()], &[ActionResult::ok(&click)]), None);
}

#[test]
fn readonly_qa_allows_answers_and_blocks_operations() {
    assert!(readonly_allows_verb("say"));
    assert!(readonly_allows_verb("done"));
    assert!(readonly_allows_verb("wait"));
    // 负例：点击和打开应用在只读问答里不能执行。
    assert!(!readonly_allows_verb("click"));
    assert!(!readonly_allows_verb("open_app"));
    assert!(!readonly_allows_verb("run_bash"));
}

#[test]
fn hud_pause_blocks_only_the_voice_source() {
    assert!(hud_pause_blocks(true, "voice"));
    // 负例：打字录入（聊天框勾选电脑控制发送）在暂停录入时不受影响。
    assert!(!hud_pause_blocks(true, "text"));
    assert!(!hud_pause_blocks(false, "voice"));
    assert!(!hud_pause_blocks(false, "text"));
}

#[test]
fn paused_queue_does_not_start_the_next_command() {
    assert!(!should_start_queued_command(true, false));
    assert!(should_start_queued_command(false, false));
    // 负例：插队模式本来就不从队列取下一条。
    assert!(!should_start_queued_command(false, true));
}

#[test]
fn soft_pause_gate_returns_immediately_when_clear() {
    let flag = AtomicBool::new(false);
    let start = Instant::now();
    wait_soft_pause_gate(&flag);
    assert!(start.elapsed() < std::time::Duration::from_millis(200));
}

#[test]
fn soft_pause_gate_waits_until_cleared() {
    let flag = Arc::new(AtomicBool::new(true));
    let worker_flag = flag.clone();
    let handle = std::thread::spawn(move || {
        let start = Instant::now();
        wait_soft_pause_gate(&worker_flag);
        start.elapsed()
    });
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(!handle.is_finished());
    flag.store(false, Ordering::SeqCst);
    let elapsed = handle.join().expect("gate worker panicked");
    assert!(elapsed >= std::time::Duration::from_millis(150));
    assert!(elapsed < std::time::Duration::from_secs(3));
}

fn result(verb: &str) -> ActionResult {
    ActionResult {
        verb: verb.to_string(),
        ok: true,
        error: String::new(),
        args: serde_json::json!({}),
        simulated: false,
    }
}

#[test]
fn say_only_step_is_not_a_gui_action() {
    assert!(!step_had_gui_action(&[result("say")]));
    assert!(!step_had_gui_action(&[result("done")]));
    assert!(!step_had_gui_action(&[result("noop")]));
    assert!(!step_had_gui_action(&[result("label")]));
}

#[test]
fn click_and_wait_steps_are_gui_actions() {
    assert!(step_had_gui_action(&[result("click")]));
    assert!(step_had_gui_action(&[result("wait")]));
    assert!(step_had_gui_action(&[result("say"), result("open_url")]));
}

#[test]
fn business_words_do_not_change_gui_action_detection() {
    // 负例：动词之外的业务词不参与判断。界面动作只看动词。
    let mut spoken = result("say");
    spoken.args = serde_json::json!({"text": "打开浏览器并搜索今天的日期"});
    assert!(!step_had_gui_action(&[spoken]));
    assert!(step_had_gui_action(&[result("open_app")]));
}

fn cmd(verb: &str, raw: &str, args: serde_json::Value) -> ActionCommand {
    ActionCommand {
        verb: verb.to_string(),
        args,
        raw: raw.to_string(),
    }
}

#[test]
fn prev_step_summary_marks_outcomes_and_click_landing() {
    let click = cmd("click", "click 640 420", serde_json::json!({"x": 640, "y": 420}));
    let ty = cmd("type", "type \"hello\"", serde_json::json!({"text": "hello"}));
    let cmds = vec![click.clone(), ty.clone()];
    let results = vec![
        ActionResult::ok(&click),
        ActionResult::err(&ty, "focus lost"),
    ];
    let summary = prev_step_results_summary(&cmds, &results);
    assert!(summary.contains("click 640 420 -> OK @(640,420)"), "{summary}");
    assert!(summary.contains("type \"hello\" -> ERR(focus lost)"), "{summary}");
}

#[test]
fn prev_step_summary_caps_at_eight_lines() {
    let cmds: Vec<ActionCommand> = (0..10)
        .map(|i| cmd("wait", &format!("wait {i}"), serde_json::json!({"ms": i})))
        .collect();
    let results: Vec<ActionResult> = cmds.iter().map(ActionResult::ok).collect();
    let summary = prev_step_results_summary(&cmds, &results);
    let lines: Vec<&str> = summary.lines().collect();
    assert_eq!(lines.len(), 9, "{summary}");
    assert!(lines[0].starts_with("wait 0"));
    assert!(lines[1].starts_with("wait 1"));
    assert!(lines[2].contains("(+2 more)"), "{summary}");
    assert!(lines[8].starts_with("wait 9"));
}

#[test]
fn tier_selection_by_previous_step_kind() {
    let click = cmd("click", "click 1 2", serde_json::json!({"x": 1, "y": 2}));
    let ty = cmd("type", "type \"x\"", serde_json::json!({"text": "x"}));
    let wait = cmd("wait", "wait 300", serde_json::json!({"ms": 300}));
    let ok = |c: &ActionCommand| ActionResult::ok(c);
    // 点击后确认档约 76%，输入后约 65%，其他动作维持全档。
    let (e, q) = next_tier_after(&[click.clone()], &[ok(&click)], 1470, 65);
    assert!((1100..=1130).contains(&e) && q == 55, "{e}/{q}");
    let (e, q) = next_tier_after(&[ty.clone()], &[ok(&ty)], 1470, 65);
    assert!((940..=970).contains(&e) && q == 55, "{e}/{q}");
    assert_eq!(next_tier_after(&[wait.clone()], &[ok(&wait)], 1470, 65), (1470, 65));
    // 点击+输入混合步优先确认档（先定位再输入，落点仍需看清）。
    let (e, _) = next_tier_after(&[click.clone(), ty.clone()], &[ok(&click), ok(&ty)], 1470, 65);
    assert!((1100..=1130).contains(&e), "{e}");
    // 负例：任一步出错即回全档，不在模糊帧上继续排错。
    let err = ActionResult::err(&click, "sendinput failed");
    assert_eq!(next_tier_after(&[click.clone()], &[err], 1470, 65), (1470, 65));
    // 小配置边长按下限 640 截断且不超过配置值。
    let (e, _) = next_tier_after(&[ty.clone()], &[ok(&ty)], 800, 65);
    assert_eq!(e, 640);
}

#[test]
fn incomplete_prefix_covers_lead_ins_and_trailing_particles() {
    // Mini 精确集：纯 lead-in 整串命中。
    assert!(is_incomplete_partial_prefix("你好帮我把"));
    assert!(is_incomplete_partial_prefix("请问"));
    assert!(is_incomplete_partial_prefix("我想"));
    // 尾字规则：以 的 结尾的半句仍在等宾语。
    assert!(is_incomplete_partial_prefix("打开记事本的"));
    // 负例：完整短语不拦截（已构成可执行命令时另有 instant 路径先行）。
    assert!(!is_incomplete_partial_prefix("打开记事本"));
    assert!(!is_incomplete_partial_prefix("open notepad"));
}

#[test]
fn count_lines_matches_document_semantics() {
    assert_eq!(count_lines(""), 1);
    assert_eq!(count_lines("一行"), 1);
    assert_eq!(count_lines("一行\n第二行"), 2);
    // 尾换行只是终止最后一行，不构成可导航的额外行（WPS 复制文本尾带 \r\n）。
    assert_eq!(count_lines("一行\n第二行\n"), 2);
    assert_eq!(count_lines("一行\r\n"), 1);
    assert_eq!(count_lines("a\r\nb"), 2);
}

#[test]
fn ink_lifecycle_auto_clear_matrix() {
    // 无墨迹 → 不清；有墨迹且非本句刚画 → 新轮次自动清。
    assert!(!should_auto_clear_ink(false, false, false, false));
    assert!(should_auto_clear_ink(true, false, false, false));
    // 本句partial期间刚画的墨迹（recent_partial）保留，不误清。
    assert!(!should_auto_clear_ink(true, true, true, false));
    // 本句画的墨迹但无recent partial（上一任务遗留）→ 仍清。
    assert!(should_auto_clear_ink(true, true, false, false));
    // 新文本本身是清除指令 → 不重复自动清（走指令自身路径）。
    assert!(!should_auto_clear_ink(true, false, false, true));

    let cmd = |verb: &str, args: serde_json::Value| ActionCommand {
        verb: verb.to_string(),
        args,
        raw: String::new(),
    };
    assert!(is_overlay_ink(&cmd("pen", serde_json::json!({"points": [1, 2, 3, 4]}))));
    assert!(is_overlay_ink(&cmd("label", serde_json::json!({"x": 1, "y": 2, "text": "x"}))));
    assert!(is_overlay_ink(&cmd("circle", serde_json::json!({"x": 1, "y": 2, "r": 3, "color": "rose"}))));
    // 负例：应用内真实拖画（无 color 的 stroke/ellipse）不是墨迹；业务动作不是墨迹。
    assert!(!is_overlay_ink(&cmd("stroke", serde_json::json!({"points": [1, 2, 3, 4]}))));
    assert!(!is_overlay_ink(&cmd("ellipse", serde_json::json!({"x": 1, "y": 2, "rx": 3, "ry": 4}))));
    assert!(!is_overlay_ink(&cmd("type", serde_json::json!({"text": "周报"}))));
}

#[test]
fn cursor_badge_point_only_for_real_pointer_actions() {
    let cmd = |verb: &str, args: serde_json::Value| ActionCommand {
        verb: verb.to_string(),
        args,
        raw: String::new(),
    };
    // 真实移动鼠标的动作亮徽标：点击类取坐标、drag 取终点、stroke 取首点。
    assert_eq!(
        cursor_badge_point(&cmd("click", serde_json::json!({"x": 10, "y": 20}))),
        Some((10, 20))
    );
    assert_eq!(
        cursor_badge_point(&cmd("drag", serde_json::json!({"x": 1, "y": 2, "x2": 30, "y2": 40}))),
        Some((30, 40))
    );
    assert_eq!(
        cursor_badge_point(&cmd("stroke", serde_json::json!({"points": [10, 20, 30, 40]}))),
        Some((10, 20))
    );
    assert_eq!(
        cursor_badge_point(&cmd("circle", serde_json::json!({"x": 5, "y": 6, "r": 3}))),
        Some((5, 6))
    );
    // 负例：覆盖层墨迹不移动鼠标 → 不亮；缺坐标 → 不亮；业务词动作 → 不亮。
    assert_eq!(
        cursor_badge_point(&cmd("circle", serde_json::json!({"x": 5, "y": 6, "r": 3, "color": "rose"}))),
        None
    );
    assert_eq!(
        cursor_badge_point(&cmd("pen", serde_json::json!({"points": [10, 20, 30, 40]}))),
        None
    );
    assert_eq!(cursor_badge_point(&cmd("click", serde_json::json!({"x": 10}))), None);
    assert_eq!(
        cursor_badge_point(&cmd("type", serde_json::json!({"text": "周报"}))),
        None
    );
}

#[test]
fn fast_open_app_name_matches_only_whole_open_commands() {
    assert_eq!(fast_open_app_name("打开微信").as_deref(), Some("微信"));
    assert_eq!(fast_open_app_name("请打开记事本。").as_deref(), Some("记事本"));
    assert_eq!(fast_open_app_name("open Notepad").as_deref(), Some("Notepad"));
    assert_eq!(fast_open_app_name("启动计算器").as_deref(), Some("计算器"));
    // 负例：复合指令、带第二动词或分隔符时回落模型路径，不直达。
    assert_eq!(fast_open_app_name("打开记事本写周报"), None);
    assert_eq!(fast_open_app_name("打开浏览器搜索天气"), None);
    assert_eq!(fast_open_app_name("打开https://example.com"), None);
    assert_eq!(fast_open_app_name("打开"), None);
    assert_eq!(fast_open_app_name("把记事本打开"), None);
    // 激活口令不走打开快路径，避免对不上时改去启动程序。
    assert_eq!(fast_open_app_name("激活文档"), None);
}

#[test]
fn show_desktop_command_matches_whole_phrases_only() {
    assert!(show_desktop_command("返回桌面"));
    assert!(show_desktop_command("显示桌面。"));
    assert!(show_desktop_command("show desktop"));
    // 负例：长句里提到桌面不触发。
    assert!(!show_desktop_command("返回桌面继续工作"));
    assert!(!show_desktop_command("打开桌面上的文件"));
}

#[test]
fn arbitration_folds_same_source_and_replaces_other_goals() {
    let running = crate::cmd_queue::normalize_cmd("打开记事本写周报");
    // 同源补充/修正（含一字编辑与包含关系）折叠为备注，不重启任务。
    assert_eq!(
        arbitration_decision(&crate::cmd_queue::normalize_cmd("打开记事本写周报"), &running),
        Arbitration::InjectNote
    );
    assert_eq!(
        arbitration_decision(&crate::cmd_queue::normalize_cmd("记事本写周报"), &running),
        Arbitration::InjectNote
    );
    // 负例：无关新目标不在步界被吞成备注，走替换。
    assert_eq!(
        arbitration_decision(&crate::cmd_queue::normalize_cmd("打开画图画圆"), &running),
        Arbitration::ReplaceAtBoundary
    );
    // 运行目标未知时按替换处理（与既有 interrupt 语义一致，不静默丢弃）。
    assert_eq!(arbitration_decision("打开画图", ""), Arbitration::ReplaceAtBoundary);
}

#[test]
fn wait_stop_predicate_covers_cancel_notes_and_expiry() {
    assert!(!wait_should_stop(false, false, false));
    assert!(wait_should_stop(true, false, false));
    assert!(wait_should_stop(false, true, false));
    assert!(wait_should_stop(false, false, true));
}

fn raws(cmds: &[ActionCommand]) -> Vec<&str> {
    cmds.iter().map(|c| c.raw.as_str()).collect()
}

#[test]
fn edit_nav_sequences_anchor_then_step_to_unit_end() {
    // 绝对行导航：Ctrl+Home 锚点 + 向下 (n-1) + End 落行尾。
    assert_eq!(raws(&edit_nav_commands(&EditNav::Line(1))), ["hotkey ctrl+home", "press end"]);
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::Line(3))),
        ["hotkey ctrl+home", "press down", "press down", "press end"]
    );
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::Paragraph(2))),
        ["hotkey ctrl+home", "hotkey ctrl+down", "press end"]
    );
    assert_eq!(raws(&edit_nav_commands(&EditNav::NextLine(1))), ["press down", "press end"]);
    // 相对计数：方向输入重复 N 次后落单位尾（计数为 1 时与旧单步逐字一致）。
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::PrevLine(3))),
        ["press up", "press up", "press up", "press end"]
    );
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::NextParagraph(2))),
        ["hotkey ctrl+down", "hotkey ctrl+down", "press end"]
    );
    assert_eq!(raws(&edit_nav_commands(&EditNav::NewLine)), ["press enter"]);
}

#[test]
fn edit_delete_sequences_select_then_delete() {
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::DeleteLine(1))),
        ["hotkey ctrl+home", "press home", "hotkey shift+end", "press delete"]
    );
    assert_eq!(
        raws(&edit_nav_commands(&EditNav::DeleteParagraph(2))),
        [
            "hotkey ctrl+home",
            "hotkey ctrl+down",
            "hotkey ctrl+shift+down",
            "press delete"
        ]
    );
    // 负例：删除是显式选区删除，不退化为单键 Backspace。
    assert!(!raws(&edit_nav_commands(&EditNav::DeleteLine(1))).contains(&"press backspace"));
}

#[test]
fn edit_delete_span_tail_and_head_sequences() {
    // 行尾删：锚定行首 -> End -> Shift+Left×count -> Delete（光标落选区起点）。
    assert_eq!(
        raws(&edit_delete_commands(&EditDelete::Span {
            unit: EditUnit::Line,
            unit_index: 1,
            tail: true,
            count: 3,
        })),
        [
            "hotkey ctrl+home",
            "press home",
            "press end",
            "hotkey shift+left",
            "hotkey shift+left",
            "hotkey shift+left",
            "press delete"
        ]
    );
    // 行首删：锚点后 Shift+Right×count。
    assert_eq!(
        raws(&edit_delete_commands(&EditDelete::Span {
            unit: EditUnit::Line,
            unit_index: 2,
            tail: false,
            count: 2,
        })),
        [
            "hotkey ctrl+home",
            "press down",
            "press home",
            "hotkey shift+right",
            "hotkey shift+right",
            "press delete"
        ]
    );
}

#[test]
fn edit_delete_char_and_relative_sequences() {
    assert_eq!(
        raws(&edit_delete_commands(&EditDelete::CharAt {
            unit: EditUnit::Line,
            unit_index: 1,
            char_index: 3,
        })),
        [
            "hotkey ctrl+home",
            "press home",
            "press right",
            "press right",
            "hotkey shift+right",
            "press delete"
        ]
    );
    assert_eq!(
        raws(&edit_delete_commands(&EditDelete::Before { count: 2 })),
        ["press backspace", "press backspace"]
    );
    assert_eq!(
        raws(&edit_delete_commands(&EditDelete::After { count: 1 })),
        ["press delete"]
    );
}

#[test]
fn edit_delete_from_wire_validates_counts() {
    let ok = serde_json::json!({"kind": "delete-span", "unit": "line", "unitIndex": 1, "side": "tail", "count": 3});
    assert_eq!(
        EditDelete::from_wire(&ok),
        Some(EditDelete::Span {
            unit: EditUnit::Line,
            unit_index: 1,
            tail: true,
            count: 3,
        })
    );
    // 负例：计数 0 或超上限 500 拒绝构造（防整篇误删话术）。
    let zero = serde_json::json!({"kind": "delete-before", "count": 0});
    assert_eq!(EditDelete::from_wire(&zero), None);
    let huge = serde_json::json!({"kind": "delete-after", "count": 501});
    assert_eq!(EditDelete::from_wire(&huge), None);
    let bad_kind = serde_json::json!({"kind": "delete-everything", "count": 1});
    assert_eq!(EditDelete::from_wire(&bad_kind), None);
}

#[test]
fn edit_nav_from_kind_index_maps_wire_kinds() {
    assert_eq!(EditNav::from_kind_index("line", 4), Some(EditNav::Line(4)));
    assert_eq!(EditNav::from_kind_index("delete-page", 2), Some(EditNav::DeletePage(2)));
    assert_eq!(EditNav::from_kind_index("next-paragraph", 1), Some(EditNav::NextParagraph(1)));
    assert_eq!(EditNav::from_kind_index("prev-line", 3), Some(EditNav::PrevLine(3)));
    assert_eq!(EditNav::from_kind_index("new-line", 1), Some(EditNav::NewLine));
    // 负例：序号 0 与未知 kind 不构造目标（JS 侧同口径先挡）。
    assert_eq!(EditNav::from_kind_index("line", 0), None);
    assert_eq!(EditNav::from_kind_index("chapter", 1), None);
}

fn gate_with_progress(end: &EndReason) -> bool {
    continuation_allowed(end, 2, 0, 1, false, 0, false, None, None, true, true, false)
}

#[test]
fn continuation_allowed_after_progress_in_allowlisted_ends() {
    assert!(gate_with_progress(&EndReason::Escalated));
    assert!(gate_with_progress(&EndReason::Done));
    assert!(gate_with_progress(&EndReason::BurstEscalated));
    assert!(gate_with_progress(&EndReason::MaxSteps));
}

#[test]
fn continuation_never_allowed_for_terminal_ends() {
    // 负例：出错、重复动作、空转、无动作停步、用户停/被取代都不能靠续跑复读。
    assert!(!gate_with_progress(&EndReason::Error));
    assert!(!gate_with_progress(&EndReason::Cycle));
    assert!(!gate_with_progress(&EndReason::EmptyStop));
    assert!(!gate_with_progress(&EndReason::Stopped));
    assert!(!gate_with_progress(&EndReason::Superseded));
}

#[test]
fn continuation_budget_zero_used_up_and_clamped() {
    // 预算 0 = 关闭（现状行为）。
    assert!(!continuation_allowed(
        &EndReason::Escalated, 0, 0, 1, false, 0, false, None, None, true, true, false
    ));
    assert!(!continuation_allowed(
        &EndReason::Escalated, 2, 2, 1, false, 0, false, None, None, true, true, false
    ));
    // 配置再大也只认 5：已用 5 次后不再续跑，已用 4 次仍可续最后一次。
    assert!(!continuation_allowed(
        &EndReason::Escalated, 12, 5, 1, false, 0, false, None, None, true, true, false
    ));
    assert!(continuation_allowed(
        &EndReason::Escalated, 12, 4, 1, false, 0, false, None, None, true, true, false
    ));
}

#[test]
fn continuation_requires_segment_progress() {
    // 无新签名且画面无变化：不续跑。
    assert!(!continuation_allowed(
        &EndReason::Done, 2, 1, 0, false, 0, false, None, None, true, true, false
    ));
    // 画面变化本身算进展。
    assert!(continuation_allowed(
        &EndReason::Done, 2, 1, 0, true, 0, false, None, None, true, true, false
    ));
    // 没有界面动作（纯问答回合）不续跑。
    assert!(!continuation_allowed(
        &EndReason::Done, 2, 0, 1, true, 0, false, None, None, false, true, false
    ));
    // 总步数预算耗尽、取消中：不续跑。
    assert!(!continuation_allowed(
        &EndReason::Done, 2, 0, 1, false, 0, false, None, None, true, false, false
    ));
    assert!(!continuation_allowed(
        &EndReason::Done, 2, 0, 1, false, 0, false, None, None, true, true, true
    ));
}

#[test]
fn continuation_stops_on_same_escalate_reason() {
    // 同一原因（大小写/空白归一化后）重复 escalate：不再续跑。
    assert!(!continuation_allowed(
        &EndReason::Escalated,
        2,
        1,
        1,
        false,
        0,
        false,
        Some("  Window Blocked  "),
        Some("window blocked"),
        true,
        true,
        false,
    ));
    // 换了原因（说明已换路）仍可续跑；原因内容本身不驱动判定。
    assert!(continuation_allowed(
        &EndReason::Escalated,
        2,
        1,
        1,
        false,
        0,
        false,
        Some("window blocked"),
        Some("target app missing"),
        true,
        true,
        false,
    ));
    assert!(continuation_allowed(
        &EndReason::Escalated,
        2,
        1,
        1,
        false,
        0,
        false,
        None,
        Some("window blocked"),
        true,
        true,
        false,
    ));
}

#[test]
fn continuation_allowed_once_after_single_signature_cycle() {
    // 单签名重复且本段有新签名：允许一次换路续跑。
    assert!(continuation_allowed(
        &EndReason::Cycle,
        2,
        0,
        3,
        false,
        1,
        false,
        None,
        None,
        true,
        true,
        false,
    ));
    // 已经用过一次 Cycle 续跑：不再放行。
    assert!(!continuation_allowed(
        &EndReason::Cycle,
        2,
        1,
        3,
        true,
        1,
        true,
        None,
        None,
        true,
        true,
        false,
    ));
}

#[test]
fn continuation_rejects_multi_action_cycles_and_no_new_signatures() {
    // 两步以上循环不放行（仍是拒绝名单语义，不靠续跑换路）。
    assert!(!continuation_allowed(
        &EndReason::Cycle,
        2,
        0,
        3,
        true,
        2,
        false,
        None,
        None,
        true,
        true,
        false,
    ));
    // Cycle 续跑只认新签名，画面变化不算进展。
    assert!(!continuation_allowed(
        &EndReason::Cycle,
        2,
        0,
        0,
        true,
        1,
        false,
        None,
        None,
        true,
        true,
        false,
    ));
}

#[test]
fn reflection_quick_pass_requires_done_clean_and_fresh() {
    assert!(reflection_quick_pass(&EndReason::Done, false, false, true));
    // 负例：逐项破坏成立条件都必须回反思。
    assert!(!reflection_quick_pass(&EndReason::Done, false, true, true));
    assert!(!reflection_quick_pass(&EndReason::Done, true, false, true));
    assert!(!reflection_quick_pass(&EndReason::Escalated, false, false, true));
    assert!(!reflection_quick_pass(&EndReason::Done, false, false, false));
}

#[test]
fn checkpoint_expects_change_only_for_direct_input_verbs() {
    let cmd = |verb: &str, args: serde_json::Value| ActionCommand {
        verb: verb.to_string(),
        args,
        raw: verb.to_string(),
    };
    assert!(checkpoint_expects_change(&cmd(
        "click",
        serde_json::json!({"x": 1, "y": 2})
    )));
    assert!(checkpoint_expects_change(&cmd(
        "click_desc",
        serde_json::json!({"text": "Save"})
    )));
    assert!(checkpoint_expects_change(&cmd(
        "hotkey",
        serde_json::json!({"keys": "ctrl+e"})
    )));
    assert!(checkpoint_expects_change(&cmd(
        "type",
        serde_json::json!({"text": "hi"})
    )));
    // 负例：覆盖层动作不设变化预期（带 color 的圆/椭圆是覆盖层绘制）。
    assert!(!checkpoint_expects_change(&cmd(
        "pen",
        serde_json::json!({"points": [1, 2]})
    )));
    assert!(!checkpoint_expects_change(&cmd(
        "label",
        serde_json::json!({"text": "x"})
    )));
    assert!(!checkpoint_expects_change(&cmd(
        "circle",
        serde_json::json!({"color": "coral"})
    )));
    // 无 color 的 circle 是应用内拖拽，应期待变化。
    assert!(checkpoint_expects_change(&cmd(
        "circle",
        serde_json::json!({})
    )));
    assert!(!checkpoint_expects_change(&cmd(
        "wait",
        serde_json::json!({"ms": 500})
    )));
    assert!(!checkpoint_expects_change(&cmd(
        "done",
        serde_json::json!({})
    )));
}

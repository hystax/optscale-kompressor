use super::*;
use serde_json::json;

fn background_task_running(body: &Value) -> bool {
    background_wait(body).is_some()
}

fn with_messages(messages: Value) -> Value {
    json!({"model": "claude-opus-5-5", "messages": messages})
}

#[test]
fn a_started_background_task_is_running_until_it_is_reported() {
    let started = json!([
        {"role": "user", "content": "train it"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash",
            "input": {"command": "python train.py", "run_in_background": true}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command running in background with ID: b2s048qdc. Output is being written to: /tmp/x.output."}]},
    ]);
    assert!(background_task_running(&with_messages(started.clone())));

    let mut reported = started.as_array().unwrap().clone();
    reported.push(json!({"role": "user", "content": [{"type": "text", "text":
        "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n<task-notification>\n<task-id>b2s048qdc</task-id>\n<status>completed</status>"}]}));
    assert!(!background_task_running(&with_messages(json!(reported))));
}

#[test]
fn a_command_moved_to_the_background_counts_and_so_does_any_one_of_several() {
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [
            {"type": "text", "text": "Command did not complete within its 600s timeout and was moved to the background (ID: boc9wtynk). You will be notified when it completes."}]}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
            "content": "Command running in background with ID: aaa111."}]},
        {"role": "system", "content": "<task-id>aaa111</task-id>"},
    ]));
    assert!(
        background_task_running(&body),
        "boc9wtynk has not been reported"
    );
}

#[test]
fn a_wait_on_watches_alone_lasts_as_long_as_the_longest_lives() {
    let started = |text: &str| {
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_m",
            "content": text}]})
    };
    let ten = started(
        "Monitor started (task aaa111, expires in 10m unless the source ends first; you get one notice at expiry \u{2014} re-arm if you still need the watch). You will be notified on each event.",
    );
    let one_hour =
        started("Monitor started (task bbb222, expires in 1h unless the source ends first).");
    let silent = started("Monitor started (task ccc333). You will be notified on each event.");

    let wait = background_wait(&with_messages(json!([ten.clone()])));
    assert_eq!(wait, Some(Wait::Watch(Some(Duration::from_secs(600)))));
    assert_eq!(
        wait.unwrap().max_pings(Duration::from_secs(270), 11),
        3,
        "ten minutes is three pings, not the background cap"
    );
    assert_eq!(
        background_wait(&with_messages(json!([ten.clone(), one_hour]))),
        Some(Wait::Watch(Some(Duration::from_secs(3600)))),
        "the longest watch decides"
    );
    assert_eq!(
        background_wait(&with_messages(json!([ten.clone(), silent]))),
        Some(Wait::Watch(None)),
        "one that does not say leaves the wait open"
    );
    assert_eq!(
        Wait::Watch(None).max_pings(Duration::from_secs(270), 11),
        11
    );

    // A command running beside the watch is a task again: it has no expiry.
    let command = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_c",
        "content": "Command running in background with ID: ddd444."}]});
    assert_eq!(
        background_wait(&with_messages(json!([ten, command]))),
        Some(Wait::Task)
    );
}

#[test]
fn a_watch_lifetime_reads_seconds_minutes_and_hours_and_nothing_else() {
    assert_eq!(duration_in("90s unless"), Some(Duration::from_secs(90)));
    assert_eq!(duration_in("10m"), Some(Duration::from_secs(600)));
    assert_eq!(duration_in("2h;"), Some(Duration::from_secs(7200)));
    assert_eq!(duration_in("soon"), None);
    assert_eq!(duration_in("10 minutes"), None);
    assert_eq!(duration_in("10d"), None);
}

#[test]
fn a_task_the_model_stops_is_ended_by_the_stop() {
    let started = json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command did not complete within its 600s timeout and was moved to the background (ID: bxf73rkc1). You will be notified when it completes."}]},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_2", "name": "TaskStop",
            "input": {"task_id": "bxf73rkc1"}}]},
    ]);
    assert!(background_task_running(&with_messages(started.clone())));

    let mut stopped = started.as_array().unwrap().clone();
    stopped.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
        "content": "{\"message\":\"Successfully stopped task: bxf73rkc1 (cd /app && python compress.py)\",\"task_id\":\"bxf73rkc1\",\"task_type\":\"local_bash\"}"}]}));
    assert!(!background_task_running(&with_messages(json!(stopped))));
}

#[test]
fn a_monitor_watch_is_running_until_it_expires_however_many_events_it_sends() {
    let started = json!([
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Monitor",
            "input": {"description": "parameter search completion", "timeout_ms": 600000,
                "command": "until [ -s /tmp/w/out.txt ]; do sleep 5; done"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Monitor started (task b166z0pbd, expires in 10m unless the source ends first; you get one notice at expiry \u{2014} re-arm if you still need the watch). You will be notified on each event."}]},
    ]);
    assert!(background_task_running(&with_messages(started.clone())));

    // An event, as Claude Code 2.1.316 sends it: a `system` message, the
    // watch still running.
    let mut evented = started.as_array().unwrap().clone();
    evented.push(json!({"role": "system", "content": [{"type": "text", "text":
        "[SYSTEM NOTIFICATION - NOT USER INPUT]\n<task-notification>\n<task-id>b166z0pbd</task-id>\n<summary>Monitor event: \"parameter search completion\"</summary>\n<event>mixE raw 0.6283</event>\n</task-notification>"}]}));
    assert!(
        background_task_running(&with_messages(json!(evented.clone()))),
        "an event is not the watch's end"
    );

    let mut expired = evented;
    expired.push(json!({"role": "user", "content": [{"type": "text", "text":
        "<system-reminder>\n<task-notification>\n<task-id>b166z0pbd</task-id>\n<summary>Monitor event: \"parameter search completion\"</summary>\n<event>[Monitor expired after 10m with 1 event delivered. Re-arm it if you still need the watch.]</event>\n</task-notification>"}]}));
    assert!(!background_task_running(&with_messages(json!(expired))));
}

#[test]
fn an_event_does_not_lend_its_reading_to_the_next_notification() {
    // Two notifications in one message: a task's completion, then a watch's
    // event. Each is read up to its own closing tag.
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command running in background with ID: aaa111."}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
            "content": "Monitor started (task bbb222, expires in 10m)."}]},
        {"role": "user", "content": "<task-notification><task-id>aaa111</task-id><status>completed</status></task-notification><task-notification><task-id>bbb222</task-id><event>tick</event></task-notification>"},
    ]));
    assert_eq!(
        background_wait(&body),
        Some(Wait::Watch(Some(Duration::from_secs(600)))),
        "bbb222 is still watching, for at most its ten minutes"
    );
}

#[test]
fn a_scheduled_wake_is_a_wait_until_it_is_delivered_or_stopped() {
    let scheduled = json!([
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "ScheduleWakeup",
            "input": {"delaySeconds": 1200, "prompt": "<<autonomous-loop-dynamic>>", "reason": "fallback heartbeat"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Next wakeup scheduled for 09:59:00 (in 1202s). If you owe the user a status update this tick, write it now as ordinary response text; then end the turn."}]},
        {"role": "assistant", "content": [{"type": "text", "text": "Waiting."}]},
    ]);
    assert!(background_task_running(&with_messages(scheduled.clone())));

    let mut delivered = scheduled.as_array().unwrap().clone();
    delivered.push(json!({"role": "user", "content": [{"type": "text", "text":
        "# Autonomous loop tick (dynamic pacing)\n\nYou scheduled this tick via the ScheduleWakeup tool (not a recurring cron)."}]}));
    assert!(!background_task_running(&with_messages(json!(
        delivered.clone()
    ))));

    let mut set_again = delivered.clone();
    set_again.push(scheduled[1].clone());
    assert!(background_task_running(&with_messages(json!(
        set_again.clone()
    ))));

    let mut stopped = set_again;
    stopped.push(
        json!({"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_2",
        "name": "ScheduleWakeup", "input": {"stop": true}}]}),
    );
    stopped.push(
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
        "content": "Loop stopped."}]}),
    );
    assert!(!background_task_running(&with_messages(json!(stopped))));
}

#[test]
fn a_wake_with_its_own_prompt_is_delivered_as_that_prompt() {
    let scheduled = json!([
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "ScheduleWakeup",
            "input": {"delaySeconds": 600, "noop": true, "prompt": "check rstan install", "reason": "fallback"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Next wakeup scheduled for 15:17:00 (in 620s). If you owe the user a status update this tick, write it now as ordinary response text; then end the turn."}]},
        {"role": "assistant", "content": [{"type": "text", "text": "Waiting."}]},
    ]);
    assert_eq!(
        background_wait(&with_messages(scheduled.clone())),
        Some(Wait::Wake(Some(Duration::from_secs(620))))
    );

    let mut quoted = scheduled.as_array().unwrap().clone();
    quoted.push(
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
        "content": "check rstan install"}]}),
    );
    assert!(
        background_task_running(&with_messages(json!(quoted))),
        "a tool result is not the wake"
    );

    for delivered in [
        json!("check rstan install"),
        json!([{"type": "text", "text": "check rstan install\n"}]),
    ] {
        let mut messages = scheduled.as_array().unwrap().clone();
        messages.push(json!({"role": "user", "content": delivered}));
        assert!(!background_task_running(&with_messages(json!(messages))));
    }
}

#[test]
fn a_wake_is_kept_warm_until_it_is_due_and_a_task_until_the_cap() {
    let interval = Duration::from_secs(270);
    let wake = |secs| Wait::Wake(Some(Duration::from_secs(secs)));
    assert_eq!(wake(230).max_pings(interval, 11), 1);
    assert_eq!(wake(620).max_pings(interval, 11), 3);
    assert_eq!(wake(1241).max_pings(interval, 11), 5);
    assert_eq!(wake(7200).max_pings(interval, 11), 11);
    assert_eq!(Wait::Wake(None).max_pings(interval, 11), 11);
    assert_eq!(Wait::Task.max_pings(interval, 11), 11);
}

#[test]
fn a_watch_expiry_compression_folded_is_read_from_the_client_body() {
    // As 2.0.12 forwarded it on the 2026-11-17 keep-warm check: cross-turn
    // dedup folded the reminder boilerplate, `<task-id>` line included.
    let reminder = "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n\
            This is an automated background-task event, NOT a message from the user.\n";
    let started = json!({"role": "user", "content": [{"type": "tool_result",
        "tool_use_id": "toolu_1",
        "content": "Monitor started (task b8hgxv4tt, expires in 10m unless the source \
                ends first; you get one notice at expiry)."}]});
    let expired = |head: &str| {
        json!({"role": "user", "content": format!(
            "{head}<event>[Monitor expired after 10m with 2 events delivered. \
                 Re-arm it if you still need the watch.]</event>\n\
                 </task-notification>\n</system-reminder>")})
    };
    let client = with_messages(json!([
        started.clone(),
        expired(&format!(
            "{reminder}\n<task-notification>\n<task-id>b8hgxv4tt</task-id>\n\
                 <summary>Monitor event: \"fasttext training results\"</summary>\n"
        )),
    ]));
    let sent = with_messages(json!([
        started,
        expired(
            "<system-reminder>\n[... 8 lines omitted; shown in full earlier in this conversation]\n"
        ),
    ]));

    // the hazard: the forwarded body alone still reads a running watch
    assert_eq!(
        background_wait(&sent),
        Some(Wait::Watch(Some(Duration::from_secs(600))))
    );
    let bytes = serde_json::to_vec(&client).unwrap();
    assert_eq!(client_background_wait(Some(&bytes), &sent), None);
    // an unchanged body is read as sent, and an unreadable one falls back
    assert_eq!(client_background_wait(None, &client), None);
    assert_eq!(
        client_background_wait(Some(b"not json"), &sent),
        Some(Wait::Watch(Some(Duration::from_secs(600))))
    );
}

#[test]
fn a_task_running_beside_a_wake_is_waited_on_without_a_due_time() {
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command running in background with ID: aaa111."}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
            "content": "Next wakeup scheduled for 15:17:00 (in 620s)."}]},
    ]));
    assert_eq!(
        background_wait(&body),
        Some(Wait::Wake(Some(Duration::from_secs(620)))),
        "the client is back when the wake fires, or sooner"
    );
    let unsaid = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command running in background with ID: aaa111."}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
            "content": "Next wakeup scheduled for 15:17:00."}]},
    ]));
    assert_eq!(background_wait(&unsaid), Some(Wait::Task));
}

#[test]
fn a_wake_due_past_the_background_cap_is_kept_warm_until_it_is_due() {
    // crack-7z-hash in `10-20-42`: a cracker still running, a 1840 s wake,
    // and a final answer before it.
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
            "content": "Command running in background with ID: bxfn37gdo. Output is being written to: /tmp/x.output. You will be notified when it completes."}]},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_2", "name": "ScheduleWakeup",
            "input": {"delaySeconds": 1800, "noop": true, "prompt": "Check john 7z cracking progress", "reason": "slow hash"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2",
            "content": "Next wakeup scheduled for 13:00:00 (in 1840s). If you owe the user a status update this tick, write it now as ordinary response text; then end the turn."}]},
        {"role": "assistant", "content": [{"type": "text", "text": "Done. Solution: honeybear"}]},
    ]));
    let wait = background_wait(&body).unwrap();
    assert_eq!(wait, Wait::Wake(Some(Duration::from_secs(1840))));
    let interval = Duration::from_secs(270);
    assert_eq!(wait.max_pings(interval, wait.cap(4, 11)), 7);
    assert_eq!(Wait::Wake(Some(Duration::from_secs(9000))).cap(4, 11), 11);
    assert_eq!(Wait::Wake(None).cap(4, 11), 4);
    assert_eq!(Wait::Task.cap(4, 11), 4);
    assert_eq!(Wait::Watch(Some(Duration::from_secs(600))).cap(4, 11), 4);
    assert_eq!(
        Wait::Task.cap(20, 11),
        11,
        "the background cap never exceeds the other"
    );
}

#[test]
fn a_notification_for_another_task_does_not_end_this_one() {
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t",
            "content": "Command running in background with ID: b_one-1."}]},
        {"role": "user", "content": "<task-notification><task-id>b_two-2</task-id></task-notification>"},
    ]));
    assert!(background_task_running(&body));
}

#[test]
fn an_id_is_read_whole_and_a_marker_with_none_is_ignored() {
    assert_eq!(
        ids_after(
            "running in background with ID: b2s_04-8qdc. Output",
            BACKGROUND_STARTED[0]
        ),
        vec!["b2s_04-8qdc".to_string()]
    );
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t",
            "content": "Command running in background with ID: ."}]},
    ]));
    assert!(!background_task_running(&body), "no id, nothing to wait on");
}

#[test]
fn the_model_naming_a_task_is_not_the_client_starting_one() {
    // Only the client's own report starts a task; an assistant that says
    // it is waiting on one has not started anything.
    let body = with_messages(json!([
        {"role": "assistant", "content": [{"type": "text",
            "text": "Waiting on the quantized run (b2s048qdc)."}]},
    ]));
    assert!(!background_task_running(&body));
}

#[test]
fn a_notification_sent_as_a_system_string_is_read() {
    let body = with_messages(json!([
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [
            {"type": "text", "text": "Command did not complete within its 600s timeout and was moved to the background (ID: boc9wtynk)."}]}]},
        {"role": "system", "content": "[SYSTEM NOTIFICATION - NOT USER INPUT]\n<task-id>boc9wtynk</task-id>"},
    ]));
    assert!(!background_task_running(&body));
}

#[test]
fn a_conversation_without_background_tasks_has_none_running() {
    let body = with_messages(json!([
        {"role": "user", "content": "run the tests"},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]},
    ]));
    assert!(!background_task_running(&body));
    assert!(!background_task_running(&json!({})));
}

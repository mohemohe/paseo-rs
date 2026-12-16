use paseo_core::provider_history::{ProviderHistoryPlan::*, plan_provider_history};
use paseo_core::timeline::{ProjectedTimelineRow, TimelineEntry};
use serde_json::json;

fn prompt(id: &str) -> TimelineEntry {
    TimelineEntry::new(json!({"type":"user_message","messageId":id,"text":id}))
}

fn reply() -> TimelineEntry {
    TimelineEntry::new(json!({"type":"assistant_message","text":"different output"}))
}

fn row(seq: i64, id: &str) -> ProjectedTimelineRow {
    serde_json::from_value(
        json!({"seqStart":seq,"seqEnd":seq,"seq":seq,"timestamp":"t","item":prompt(id).item}),
    )
    .unwrap()
}

#[test]
fn matches_only_prompts_and_appends_from_original_index() {
    let rows = [row(1, "a"), row(3, "b")];
    let mut entries = vec![prompt("a"), reply(), prompt("a"), prompt("b"), reply()];
    assert_eq!(plan_provider_history(&rows, &entries, 0), Unchanged);
    entries.extend([prompt("c"), reply(), prompt("d")]);
    assert_eq!(
        plan_provider_history(&rows, &entries, 0),
        Append { from: 5 }
    );
    assert_eq!(plan_provider_history(&rows, &entries[..2], 0), Diverged);
    entries[3] = prompt("x");
    assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
}

#[test]
fn edited_prompts_and_missing_ids_diverge() {
    for (index, text) in [(0, "edited"), (1, "edited"), (0, "a "), (0, "fix it")] {
        let mut rows = [row(1, "a"), row(2, "b")];
        if text == "fix it" {
            rows[0].row.item["text"] = json!("fix  it");
        }
        let mut entries = [prompt("a"), prompt("b"), prompt("c")];
        entries[index].item["text"] = json!(text);
        assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
    }
    let mut missing = prompt("a");
    missing.item["messageId"] = json!(null);
    assert_eq!(plan_provider_history(&[], &[missing], 0), Diverged);
    let mut local = row(1, "a");
    local.row.item["messageId"] = json!(null);
    assert_eq!(plan_provider_history(&[local], &[prompt("a")], 0), Diverged);
}

#[test]
fn matches_provider_copy_and_respects_pending_submissions() {
    let mut local = row(1, "local");
    local.row.item["clientMessageId"] = json!("client");
    assert_eq!(
        plan_provider_history(std::slice::from_ref(&local), &[], 0),
        Unchanged
    );
    assert_eq!(
        plan_provider_history(std::slice::from_ref(&local), &[prompt("a")], 0),
        Diverged
    );
    let pending = local.clone();
    local.row.provider_message_id = Some("a".into());
    local.row.provider_prompt_text = Some("a".into());
    local.seq_start = 2;
    assert_eq!(
        plan_provider_history(&[pending, local], &[prompt("a"), prompt("b")], 0),
        Append { from: 1 }
    );
}

#[test]
fn bundled_clients_are_distinct_but_conflicting_repeats_diverge() {
    let mut entries = [prompt("a"), prompt("b"), prompt("c")];
    for (i, entry) in entries[..2].iter_mut().enumerate() {
        entry.provider_message_id = Some("batch".into());
        entry.item["clientMessageId"] = json!(i.to_string());
    }
    let mut rows = [row(1, "a"), row(2, "b")];
    for r in &mut rows {
        r.row.provider_message_id = Some("batch".into());
    }
    assert_eq!(plan_provider_history(&rows, &entries[..2], 0), Unchanged);
    assert_eq!(
        plan_provider_history(&rows, &entries, 0),
        Append { from: 2 }
    );
    entries[1].item["clientMessageId"] = json!("0");
    assert_eq!(plan_provider_history(&[], &entries, 0), Diverged);
}

#[test]
fn uses_only_active_segment_after_rewind_or_switch() {
    let rows = [row(1, "old"), row(3, "a"), row(7, "c")];
    assert_eq!(
        plan_provider_history(&rows, &[prompt("a"), prompt("b"), prompt("c")], 1),
        Diverged
    );
    assert_eq!(
        plan_provider_history(&rows, &[prompt("a"), prompt("c"), prompt("d")], 1),
        Append { from: 2 }
    );
}

#[test]
fn attachment_matches_rendered_blocks_and_detects_edits() {
    let mut local = row(1, "typed");
    local.row.provider_prompt_text = Some("typed\n\npasted".into());
    let rows = [local];
    let mut entry = prompt("typed");
    entry.item["text"] = json!("typed\n\npasted");
    assert_eq!(plan_provider_history(&rows, &[entry], 0), Unchanged);
    assert_eq!(
        plan_provider_history(&rows, &[prompt("typed")], 0),
        Diverged
    );
}

#[test]
fn one_provider_message_matches_ordered_queue_rows() {
    let mut rows = [row(1, "a"), row(2, "b"), row(3, "c")];
    for r in &mut rows {
        r.row.provider_message_id = Some("batch".into());
        r.row.item["clientMessageId"] = r.row.item["messageId"].clone();
    }
    let mut entries = [prompt("batch"), reply(), prompt("external")];
    entries[0].item["text"] = json!("a\n\nb\n\nc");
    assert_eq!(plan_provider_history(&rows, &entries[..2], 0), Unchanged);
    assert_eq!(
        plan_provider_history(&rows, &entries, 0),
        Append { from: 2 }
    );
    rows[1].row.provider_prompt_text = Some(String::new());
    entries[0].item["text"] = json!("a\n\nc");
    assert_eq!(plan_provider_history(&rows, &entries[..2], 0), Unchanged);
    assert_eq!(
        plan_provider_history(&rows, &entries, 0),
        Append { from: 2 }
    );
    rows.swap(0, 2);
    assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
}

#[test]
fn matches_full_rendered_attachment_and_empty_image_prompt() {
    let mut rows = [row(1, "paste"), row(2, "shot")];
    let rendered = format!("typed\n\n{}", "x".repeat(300 * 1024));
    rows[0].row.provider_prompt_text = Some(rendered.clone());
    rows[0].row.item["text"] = json!("typed");
    rows[1].row.item["text"] = json!("");
    let mut entries = [prompt("paste"), prompt("shot"), prompt("next")];
    entries[0].item["text"] = json!(rendered);
    entries[1].item["text"] = json!("");
    assert_eq!(plan_provider_history(&rows, &entries[..2], 0), Unchanged);
    assert_eq!(
        plan_provider_history(&rows, &entries, 0),
        Append { from: 2 }
    );
    entries[0].item["text"] = json!(format!("{rendered}!"));
    assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
}

#[test]
fn peer_delivery_does_not_start_an_external_turn() {
    let mut peer = row(2, "peer");
    peer.row.item = json!({"type":"tool_call","name":"agent_message"});
    let entries = [
        prompt("first"),
        TimelineEntry::new(peer.row.item.clone()),
        reply(),
        prompt("later"),
    ];
    let rows = [row(1, "first"), peer, row(3, "later")];
    assert_eq!(
        plan_provider_history(&rows[..2], &entries[..3], 0),
        Unchanged
    );
    assert_eq!(
        plan_provider_history(&rows[..2], &entries, 0),
        Append { from: 3 }
    );
    assert_eq!(plan_provider_history(&rows, &entries, 0), Unchanged);
}

#[test]
fn projected_batch_ignores_deliveries_but_checks_human_body_and_provider_id() {
    let mut human = row(1, "typed");
    human.row.provider_message_id = Some("batch".into());
    human.row.provider_prompt_text = Some("old\n\nquote <paseo-message".into());
    let rows = [human];
    let mut entries = [
        TimelineEntry::new(json!({"type":"tool_call","name":"agent_message"})),
        TimelineEntry::new(json!({"type":"tool_call","name":"agent_finished"})),
        TimelineEntry::new(
            json!({"type":"user_message","messageId":"batch","clientMessageId":"q","text":"old\n\nquote <paseo-message"}),
        ),
    ];
    assert_eq!(plan_provider_history(&rows, &entries, 0), Unchanged);
    entries[2].item["messageId"] = json!("other");
    assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
    entries[2].item["messageId"] = json!("batch");
    entries[2].item["text"] = json!("new\n\nquote <paseo-message");
    assert_eq!(plan_provider_history(&rows, &entries, 0), Diverged);
}

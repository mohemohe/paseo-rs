//! Cursor pagination matching upstream `pagination/sortable-pager.ts` and
//! `pagination/cursor.ts`: base64url-encoded JSON cursors carrying the active
//! sort spec, the sort values of the last returned entry, and its id.

use paseo_protocol::{SortDirection, WorkspaceSort, WorkspaceSortKey};
use serde_json::{Value, json};
use std::cmp::Ordering;

use crate::services::workspace::EntrySortValues;

const LABEL: &str = "fetch_workspaces";

pub(crate) struct CursorError(pub String);

pub(crate) fn normalize_sort(sort: Option<Vec<WorkspaceSort>>) -> Vec<WorkspaceSort> {
    let mut deduped: Vec<WorkspaceSort> = Vec::new();
    for entry in sort.unwrap_or_default() {
        if deduped.iter().any(|existing| existing.key == entry.key) {
            continue;
        }
        deduped.push(entry);
    }
    deduped
}

// Empty sort selects discovery. Use the same tuple for sorting and seeking.
fn discovery_key(entry: &EntrySortValues) -> (u8, std::cmp::Reverse<i64>, &str) {
    (
        entry.match_rank.unwrap_or(u8::MAX),
        std::cmp::Reverse(entry.activity_at.as_i64().unwrap_or_default()),
        &entry.id,
    )
}

fn compare_values(key: WorkspaceSortKey, left: &Value, right: &Value) -> Ordering {
    if left == right {
        return Ordering::Equal;
    }
    if left.is_null() {
        return Ordering::Less;
    }
    if right.is_null() {
        return Ordering::Greater;
    }
    match (left.as_f64(), right.as_f64()) {
        (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
        _ => {
            let left = left.as_str().unwrap_or_default();
            let right = right.as_str().unwrap_or_default();
            if key == WorkspaceSortKey::Name {
                crate::services::collation::compare_names(left, right)
            } else {
                left.cmp(right)
            }
        }
    }
}

fn directed(base: Ordering, direction: SortDirection) -> Ordering {
    match direction {
        SortDirection::Asc => base,
        SortDirection::Desc => base.reverse(),
    }
}

pub(crate) fn compare_entries(
    left: &EntrySortValues,
    right: &EntrySortValues,
    sort: &[WorkspaceSort],
) -> Ordering {
    if sort.is_empty() {
        return discovery_key(left).cmp(&discovery_key(right));
    }
    for spec in sort {
        let base = compare_values(
            spec.key,
            left.value_for(spec.key),
            right.value_for(spec.key),
        );
        if base != Ordering::Equal {
            return directed(base, spec.direction);
        }
    }
    left.id.cmp(&right.id)
}

pub(crate) enum DecodedCursor {
    Discovery { rank: u8, recency: i64, id: String },
    Sorted { values: Vec<Value>, id: String },
}

pub(crate) fn compare_with_cursor(
    entry: &EntrySortValues,
    cursor: &DecodedCursor,
    sort: &[WorkspaceSort],
) -> Ordering {
    let (values, id) = match cursor {
        DecodedCursor::Discovery { rank, recency, id } => {
            return discovery_key(entry).cmp(&(*rank, std::cmp::Reverse(*recency), id.as_str()));
        }
        DecodedCursor::Sorted { values, id } => (values, id),
    };
    for (spec, value) in sort.iter().zip(values) {
        let base = compare_values(spec.key, entry.value_for(spec.key), value);
        if base != Ordering::Equal {
            return directed(base, spec.direction);
        }
    }
    entry.id.cmp(id)
}

pub(crate) fn encode_cursor(entry: &EntrySortValues, sort: &[WorkspaceSort]) -> String {
    if sort.is_empty() {
        let payload = json!({
            "mode": "workspace_discovery",
            "hasQuery": entry.match_rank.is_some(),
            "matchClassRank": entry.match_rank,
            "recencyMs": entry.activity_at,
            "id": entry.id,
        });
        return base64url_encode(payload.to_string().as_bytes());
    }
    let sort_json: Vec<Value> = sort
        .iter()
        .map(|spec| {
            json!({
                "key": sort_key_name(spec.key),
                "direction": match spec.direction {
                    SortDirection::Asc => "asc",
                    SortDirection::Desc => "desc",
                },
            })
        })
        .collect();
    let mut values = serde_json::Map::new();
    for spec in sort {
        values.insert(
            sort_key_name(spec.key).to_owned(),
            entry.value_for(spec.key).clone(),
        );
    }
    let payload = json!({
        "sort": sort_json,
        "values": Value::Object(values),
        "id": entry.id,
    });
    base64url_encode(payload.to_string().as_bytes())
}

fn sort_key_name(key: WorkspaceSortKey) -> &'static str {
    match key {
        WorkspaceSortKey::StatusPriority => "status_priority",
        WorkspaceSortKey::ActivityAt => "activity_at",
        WorkspaceSortKey::Name => "name",
        WorkspaceSortKey::ProjectId => "project_id",
    }
}

fn parse_sort_key(name: &str) -> Option<WorkspaceSortKey> {
    match name {
        "status_priority" => Some(WorkspaceSortKey::StatusPriority),
        "activity_at" => Some(WorkspaceSortKey::ActivityAt),
        "name" => Some(WorkspaceSortKey::Name),
        "project_id" => Some(WorkspaceSortKey::ProjectId),
        _ => None,
    }
}

fn invalid() -> CursorError {
    CursorError(format!("Invalid {LABEL} cursor"))
}

pub(crate) fn decode_cursor(
    token: &str,
    sort: &[WorkspaceSort],
    has_query: bool,
) -> Result<DecodedCursor, CursorError> {
    let bytes = base64url_decode(token).ok_or_else(invalid)?;
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    let payload: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let object = payload.as_object().ok_or_else(invalid)?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?
        .to_owned();
    if sort.is_empty() {
        if payload["mode"] != "workspace_discovery" {
            return Err(invalid());
        }
        let query = payload["hasQuery"].as_bool().ok_or_else(invalid)?;
        let recency = payload["recencyMs"].as_i64().ok_or_else(invalid)?;
        let rank = match object.get("matchClassRank").ok_or_else(invalid)? {
            Value::Null => u8::MAX,
            value => value
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(invalid)?,
        };
        if query != has_query {
            return Err(CursorError(format!(
                "{LABEL} cursor does not match current sort"
            )));
        }
        return Ok(DecodedCursor::Discovery {
            rank: if query { rank } else { u8::MAX },
            recency,
            id,
        });
    }
    let sort_entries = object
        .get("sort")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let values = object
        .get("values")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;

    let mut cursor_sort = Vec::with_capacity(sort_entries.len());
    for entry in sort_entries {
        let entry_object = entry.as_object().ok_or_else(invalid)?;
        let key = entry_object
            .get("key")
            .and_then(Value::as_str)
            .and_then(parse_sort_key)
            .ok_or_else(invalid)?;
        let direction = match entry_object.get("direction").and_then(Value::as_str) {
            Some("asc") => SortDirection::Asc,
            Some("desc") => SortDirection::Desc,
            _ => return Err(invalid()),
        };
        cursor_sort.push(WorkspaceSort { key, direction });
    }

    let mismatched = cursor_sort.len() != sort.len()
        || cursor_sort
            .iter()
            .zip(sort.iter())
            .any(|(cursor, current)| {
                cursor.key != current.key || cursor.direction != current.direction
            });
    if mismatched {
        return Err(CursorError(format!(
            "{LABEL} cursor does not match current sort"
        )));
    }

    let values = sort
        .iter()
        .map(|spec| {
            values
                .get(sort_key_name(spec.key))
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect();
    Ok(DecodedCursor::Sorted { values, id })
}

pub(in crate::services) fn base64url_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(*chunk.get(1).unwrap_or(&0));
        let third = u32::from(*chunk.get(2).unwrap_or(&0));
        let combined = (first << 16) | (second << 8) | third;
        output.push(ALPHABET[(combined >> 18) as usize & 0x3f] as char);
        output.push(ALPHABET[(combined >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(combined >> 6) as usize & 0x3f] as char);
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[combined as usize & 0x3f] as char);
        }
    }
    output
}

pub(in crate::services) fn base64url_decode(token: &str) -> Option<Vec<u8>> {
    if token.len() % 4 == 1 {
        return None;
    }
    let mut values = Vec::with_capacity(token.len());
    for byte in token.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return None,
        };
        values.push(value);
    }
    let mut output = Vec::with_capacity(values.len() * 3 / 4);
    for chunk in values.chunks(4) {
        let mut combined = 0u32;
        for (index, value) in chunk.iter().enumerate() {
            combined |= u32::from(*value) << (18 - index * 6);
        }
        output.push((combined >> 16) as u8);
        if chunk.len() > 2 {
            output.push((combined >> 8) as u8);
        }
        if chunk.len() > 3 {
            output.push(combined as u8);
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_cursor_preserves_accent_order_and_id_ties() {
        let sort = [WorkspaceSort {
            key: WorkspaceSortKey::Name,
            direction: SortDirection::Asc,
        }];
        let entry = |id: &str, name: &str| EntrySortValues {
            id: id.into(),
            name: json!(name),
            status_priority: Value::Null,
            activity_at: Value::Null,
            match_rank: None,
            project_id: Value::Null,
        };
        let mut entries = [entry("c", "f"), entry("b", "é"), entry("a", "é")];
        entries.sort_by(|a, b| compare_entries(a, b, &sort));
        assert_eq!(entries.each_ref().map(|e| e.id.as_str()), ["a", "b", "c"]);
        let token = encode_cursor(&entries[0], &sort);
        let cursor = decode_cursor(&token, &sort, false).unwrap_or_else(|err| panic!("{}", err.0));
        assert_eq!(
            entries
                .each_ref()
                .map(|e| compare_with_cursor(e, &cursor, &sort)),
            [Ordering::Equal, Ordering::Greater, Ordering::Greater]
        );
    }
}

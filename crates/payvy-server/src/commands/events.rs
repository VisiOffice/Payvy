use chrono::Duration;
use payvy_store as store;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};

/// How young an event may be and still be held back from a forward
/// (`after_id`) read: a transaction that started earlier can commit after
/// one that started later, so the cursor must never run ahead of commits
/// still in flight. Events are stamped with the application clock
/// (`Cx::now`, via `Cx::emit`), so this compares like with like.
pub const EVENT_CURSOR_MARGIN_SECONDS: i64 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    entity_id: Option<Uuid>,
    kinds: Option<Vec<String>>,
    after_id: Option<i64>,
    limit: Option<i64>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let kinds = match input.kinds {
        Some(k) if !k.is_empty() && k.len() <= 20 && k.iter().all(|s| !s.trim().is_empty()) => k,
        Some(_) => {
            return Err(CommandError::Invalid("kinds is 1 to 20 event kinds".into()));
        }
        None => Vec::new(),
    };
    if let Some(after_id) = input.after_id {
        if after_id < 0 {
            return Err(CommandError::Invalid("after_id is 0 or more".into()));
        }
        let not_after = cx.now - Duration::seconds(EVENT_CURSOR_MARGIN_SECONDS);
        let events = store::list_events_after(
            &mut cx.tx,
            input.entity_id,
            &kinds,
            after_id,
            not_after,
            limit,
        )
        .await?;
        let next_after_id = events.last().map_or(after_id, |e| e.id);
        return Ok(json!({ "events": events, "next_after_id": next_after_id }));
    }
    Ok(
        json!({ "events": store::list_events_filtered(&mut cx.tx, input.entity_id, &kinds, limit).await? }),
    )
}

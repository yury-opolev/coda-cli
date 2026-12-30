//! What the chat missed, read from the engine's own history.
//!
//! An entry's id is its place and a hash of its content: `"12-9f86d081884c7d65"`. The place finds
//! it at once. The hash finds it again after the places moved, and proves that the entry at a
//! place is still the same one.

use std::collections::HashSet;

use coda_client::{ClientError, Connection};
use coda_proto::history::{GetHistoryResult, HistoryBlock, HistoryEntry};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api::{self, HistoryWindow};

/// How far back is looked. Older entries are only counted.
const LOOK_BACK: i64 = 1000;
const PAGE: i64 = 200;
/// Past the end of any history: the engine answers with the length and no entries.
const PAST_THE_END: i64 = 1 << 40;

/// The answer to `session/getHistory` of the bridge.
#[derive(Debug, PartialEq)]
pub struct Missed {
    pub answer: Value,
    /// The answer has every event up to here, also of the turn that runs. `None`: the engine
    /// does not say.
    pub cursor: Option<i64>,
    /// The user's texts that are newer than the start of the read.
    pub recent: Vec<String>,
}

/// The texts that came from the chat in this run. The chat has them already.
pub type FromChat = HashSet<String>;

/// Names a text in [`FromChat`].
pub fn text_key(text: &str) -> String {
    short_hash(text.trim().as_bytes())
}

/// The complete entries after `after`, at most `limit`, and what the running turn wrote so far.
pub async fn missed(
    engine: &Connection,
    after: Option<&str>,
    limit: usize,
    from_chat: &FromChat,
) -> Result<Missed, ClientError> {
    let known = length(engine).await?;
    let start = (known - LOOK_BACK).max(0);
    let mut entries = Vec::new();
    let mut since = start;
    let last = loop {
        let mut page = page(engine, since, PAGE).await?;
        entries.append(&mut page.entries);
        if !page.truncated || page.next_index <= since {
            break page;
        }
        since = page.next_index;
    };
    let live = last.live_entries.unwrap_or_default();
    let answer = select(&entries, &live, start, after, limit, from_chat);
    let new = entries.iter().filter(|entry| entry.index >= known).chain(&live);
    let recent = new.filter(|entry| entry.role == "user").filter_map(words).collect();
    Ok(Missed { answer, cursor: last.cursor, recent })
}

/// The id of the newest complete entry.
pub async fn newest(engine: &Connection) -> Result<Option<String>, ClientError> {
    let last = (length(engine).await? - 1).max(0);
    Ok(page(engine, last, PAGE).await?.entries.last().map(id_of))
}

async fn length(engine: &Connection) -> Result<i64, ClientError> {
    Ok(page(engine, PAST_THE_END, 1).await?.total_known)
}

async fn page(engine: &Connection, since: i64, limit: i64) -> Result<GetHistoryResult, ClientError> {
    let window = HistoryWindow { since_index: Some(since), limit: Some(limit), ..HistoryWindow::default() };
    api::get_history(engine, &window).await
}

fn select(
    entries: &[HistoryEntry],
    live: &[HistoryEntry],
    start: i64,
    after: Option<&str>,
    limit: usize,
    from_chat: &FromChat,
) -> Value {
    let known = after.and_then(|after| position(entries, after));
    // The known entry is older than what was read: what lies between was missed too.
    let place = after.and_then(|after| after.split_once('-')?.0.parse::<i64>().ok());
    let unread = match (known, place) {
        (None, Some(place)) if place < start => (start - place - 1).max(0),
        (None, None) => start,
        _ => 0,
    };
    let entries = &entries[known.map_or(0, |known| known + 1)..];
    let mut shown: Vec<_> = entries.iter().filter_map(|entry| line(entry, &id_of(entry), from_chat)).collect();
    // The running turn has no place yet: with the id of the last complete entry it is no progress.
    let complete = entries.last().map(id_of).or_else(|| after.map(str::to_owned));
    shown.extend(live.iter().filter_map(|entry| line(entry, complete.as_deref().unwrap_or(""), from_chat)));
    let omitted = shown.len().saturating_sub(limit);
    shown.drain(..omitted);
    json!({ "entries": shown, "omitted": omitted as i64 + unread })
}

fn position(entries: &[HistoryEntry], id: &str) -> Option<usize> {
    let hash = id.split_once('-')?.1;
    entries
        .iter()
        .rposition(|entry| id_of(entry) == id)
        .or_else(|| entries.iter().rposition(|entry| hash_of(entry) == hash))
}

fn id_of(entry: &HistoryEntry) -> String {
    format!("{}-{}", entry.index, hash_of(entry))
}

fn hash_of(entry: &HistoryEntry) -> String {
    short_hash(json!([entry.role, entry.blocks]).to_string().as_bytes())
}

fn short_hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// The text of an entry; `None` when it has no words, such as the result of a tool.
fn words(entry: &HistoryEntry) -> Option<String> {
    let words: Vec<_> = entry
        .blocks
        .iter()
        .filter_map(|block| match block {
            HistoryBlock::Text { text, .. } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
        .collect();
    (!words.is_empty()).then(|| words.join("\n\n"))
}

/// One entry for the chat.
fn line(entry: &HistoryEntry, id: &str, from_chat: &FromChat) -> Option<Value> {
    let text = words(entry)?;
    if entry.runtime_origin.is_some() {
        return Some(json!({ "id": id, "role": "note", "text": "A background task ended." }));
    }
    if entry.role != "user" {
        return Some(json!({ "id": id, "role": "assistant", "text": text }));
    }
    let origin = if from_chat.contains(&text_key(&text)) { "remote" } else { "terminal" };
    Some(json!({ "id": id, "role": "user", "origin": origin, "text": text }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use coda_client::{connect, Inbound};

    fn entry(index: i64, role: &str, text: &str) -> HistoryEntry {
        let kind = if role == "user" { "userPrompt" } else { "assistant" };
        let blocks = json!([{ "kind": "text", "text": text }]);
        let entry = json!({ "index": index, "role": role, "entryKind": kind, "blocks": blocks });
        serde_json::from_value(entry).unwrap()
    }

    fn tool(index: i64) -> HistoryEntry {
        let blocks = json!([{ "kind": "toolResult", "callId": format!("c{index}"), "isError": false, "content": "42" }]);
        let entry = json!({ "index": index, "role": "user", "entryKind": "toolResults", "blocks": blocks });
        serde_json::from_value(entry).unwrap()
    }

    fn texts(answer: &Value) -> Vec<&str> {
        answer["entries"].as_array().unwrap().iter().map(|entry| entry["text"].as_str().unwrap()).collect()
    }

    fn chosen(entries: &[HistoryEntry], after: Option<&str>, limit: usize) -> Value {
        select(entries, &[], 0, after, limit, &FromChat::new())
    }

    #[test]
    fn it_goes_on_after_the_entry_that_the_chat_has() {
        let entries = [entry(0, "user", "one"), tool(1), entry(2, "assistant", "two"), entry(3, "user", "three")];
        let answer = chosen(&entries, Some(&id_of(&entries[0])), 50);
        assert_eq!(texts(&answer), ["two", "three"]);
        assert_eq!(answer["entries"][1]["origin"], "terminal");
        assert_eq!(answer["entries"][1]["id"], id_of(&entries[3]));
        assert_eq!(answer["omitted"], 0);
        assert_eq!(texts(&chosen(&entries, Some(&id_of(&entries[3])), 50)), Vec::<&str>::new());
        let limited = chosen(&entries, None, 1);
        assert_eq!((texts(&limited), &limited["omitted"]), (vec!["three"], &json!(2)));
    }

    #[test]
    fn a_moved_entry_is_found_and_a_replaced_one_is_not_taken_for_it() {
        let known = id_of(&entry(7, "assistant", "two"));
        // The conversation was compacted: the same entry has another place.
        let moved = [entry(0, "user", "summary"), entry(1, "assistant", "two"), entry(2, "user", "three")];
        assert_eq!(texts(&chosen(&moved, Some(&known), 50)), ["three"]);
        // Rewound and written again: at place 7 is something else now.
        let other = [entry(6, "user", "one"), entry(7, "assistant", "new")];
        assert_eq!(texts(&chosen(&other, Some(&known), 50)), ["one", "new"]);
        assert_eq!(texts(&chosen(&other, Some("rubbish"), 50)), ["one", "new"]);
    }

    #[test]
    fn what_was_not_read_is_counted() {
        let entries = [entry(1000, "user", "new")];
        let old = id_of(&entry(989, "assistant", "old"));
        assert_eq!(select(&entries, &[], 1000, Some(&old), 50, &FromChat::new())["omitted"], 10);
        assert_eq!(select(&entries, &[], 1000, None, 50, &FromChat::new())["omitted"], 1000);
    }

    #[test]
    fn what_came_from_the_chat_is_marked_and_a_task_is_one_line() {
        let from_chat = FromChat::from([text_key("from my phone")]);
        let mut task = entry(1, "user", "<task>long output</task>");
        task.runtime_origin = serde_json::from_value(json!({ "kind": "taskCompletion" })).unwrap();
        let answer = select(&[entry(0, "user", "from my phone\n"), task], &[], 0, None, 50, &from_chat);
        assert_eq!(answer["entries"][0]["origin"], "remote");
        assert_eq!((&answer["entries"][1]["role"], texts(&answer)[1]), (&json!("note"), "A background task ended."));
    }

    #[test]
    fn the_running_turn_is_shown_and_is_no_progress() {
        let entries = [entry(0, "user", "one")];
        let live = [entry(0, "user", "two"), entry(1, "assistant", "half an ans")];
        let answer = select(&entries, &live, 0, None, 50, &FromChat::new());
        assert_eq!(texts(&answer), ["one", "two", "half an ans"]);
        assert_eq!(answer["entries"][2]["id"], id_of(&entries[0]));
        let known = id_of(&entries[0]);
        let answer = select(&entries, &live, 0, Some(&known), 50, &FromChat::new());
        assert_eq!((texts(&answer), &answer["entries"][1]["id"]), (vec!["two", "half an ans"], &json!(known)));
    }

    /// An engine with `total` entries that gives at most 100 in a page.
    fn engine(total: i64) -> Connection {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (input, output) = tokio::io::split(ours);
        let (engine, _, _) = connect(input, output);
        let (input, output) = tokio::io::split(theirs);
        let (connection, mut inbound, _) = connect(input, output);
        tokio::spawn(async move {
            let _open = connection;
            while let Some(Inbound::Request { method, params, responder }) = inbound.recv().await {
                assert_eq!(method, "session/getHistory");
                let params = params.unwrap();
                let since = params["sinceIndex"].as_i64().unwrap().min(total);
                let next = (since + params["limit"].as_i64().unwrap().min(100)).min(total);
                let entries: Vec<_> =
                    (since..next).map(|index| entry(index, "assistant", &format!("t{index}"))).collect();
                responder.respond(json!({
                    "sessionId": "s1", "engineInstanceId": "e1", "isLiveSession": true, "historyEpoch": 1,
                    "cursor": 77, "historyLength": total, "entries": entries, "nextIndex": next,
                    "totalKnown": total, "truncated": next < total,
                }));
            }
        });
        engine
    }

    #[tokio::test]
    async fn every_page_of_a_long_history_is_read() {
        let engine = engine(1250);
        let known = id_of(&entry(1000, "assistant", "t1000"));
        let missed = missed(&engine, Some(&known), 50, &FromChat::new()).await.unwrap();
        assert_eq!(missed.cursor, Some(77));
        let texts = texts(&missed.answer);
        assert_eq!((texts.len(), texts[0], texts[49]), (50, "t1200", "t1249"));
        assert_eq!(missed.answer["omitted"], 199);
        let last = newest(&engine).await.unwrap();
        assert_eq!(last, Some(id_of(&entry(1249, "assistant", "t1249"))));
    }

    #[tokio::test]
    async fn a_new_session_has_nothing() {
        let engine = engine(0);
        let missed = missed(&engine, None, 10, &FromChat::new()).await.unwrap();
        assert_eq!(missed.answer, json!({ "entries": [], "omitted": 0 }));
        assert_eq!(newest(&engine).await.unwrap(), None);
    }
}

use crate::model::{ChatInfo, Message};
use anyhow::Result;
use rusqlite::{Connection, params};

pub fn initialize(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS chats (chat_key TEXT PRIMARY KEY, chat_name TEXT NOT NULL DEFAULT '', chat_type TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, chat_key TEXT NOT NULL REFERENCES chats(chat_key), ts_ms INTEGER NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL, source TEXT NOT NULL, source_id TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_dedup ON messages(chat_key, ts_ms, sender, body);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(body, tokenize='trigram');")?;
    Ok(())
}

pub fn import(conn: &mut Connection, chat: &ChatInfo, messages: &[Message]) -> Result<usize> {
    let tx = conn.transaction()?;
    tx.execute("INSERT INTO chats(chat_key, chat_name, chat_type) VALUES (?1,?2,?3) ON CONFLICT(chat_key) DO UPDATE SET chat_name=excluded.chat_name, chat_type=excluded.chat_type", params![chat.chat_key, chat.chat_name, chat.chat_type])?;
    let mut count = 0;
    for m in messages {
        let inserted = tx.execute("INSERT OR IGNORE INTO messages(chat_key, ts_ms, sender, body, source, source_id) VALUES (?1,?2,?3,?4,?5,?6)", params![m.chat_key, m.ts_ms, m.sender, m.body, m.source, m.source_id])?;
        if inserted == 1 {
            tx.execute(
                "INSERT INTO messages_fts(rowid, body) VALUES (?1,?2)",
                params![tx.last_insert_rowid(), m.body],
            )?;
            count += 1;
        }
    }
    tx.commit()?;
    Ok(count)
}

/// One search hit: the message plus a snippet of its body around the match,
/// with the matched text wrapped in `[` `]`.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message: Message,
    pub snippet: String,
}

/// Search outcome: `total` counts every match (before `limit` is applied),
/// `hits` holds at most `limit` of them, oldest first.
#[derive(Debug, Clone)]
pub struct SearchResults {
    pub total: usize,
    pub hits: Vec<SearchHit>,
}

/// Build a snippet around the first occurrence of `query` in `body`,
/// wrapping the match in `[` `]` and marking truncated ends with `…`.
/// Used for short (LIKE) queries, which cannot use the FTS5 `snippet()`
/// function. Falls back to the head of the body when there is no exact
/// occurrence (e.g. an ASCII case difference under LIKE).
pub fn make_snippet(body: &str, query: &str) -> String {
    const CONTEXT: usize = 16;
    let chars: Vec<char> = body.chars().collect();
    let query_len = query.chars().count();
    let Some(byte_idx) = body.find(query) else {
        let end = chars.len().min(CONTEXT * 2 + query_len);
        let mut out: String = chars[..end].iter().collect();
        if end < chars.len() {
            out.push('…');
        }
        return out;
    };
    let char_idx = body[..byte_idx].chars().count();
    let start = char_idx.saturating_sub(CONTEXT);
    let end = (char_idx + query_len + CONTEXT).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..char_idx]);
    out.push('[');
    out.extend(&chars[char_idx..char_idx + query_len]);
    out.push(']');
    out.extend(&chars[char_idx + query_len..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Convenience wrapper kept for callers that only need the messages.
#[allow(dead_code)]
pub fn search(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    limit: usize,
) -> Result<Vec<Message>> {
    Ok(search_hits(conn, query, chat, None, None, limit)?
        .hits
        .into_iter()
        .map(|h| h.message)
        .collect())
}

/// `since_ms` is an inclusive lower bound on `ts_ms`; `until_ms` is an
/// exclusive upper bound. Callers build both from JST calendar dates
/// (see `model::jst_day_start_ms`), so `--until 2025-10-31` covers the
/// whole JST day by passing the start of 2025-11-01 as `until_ms`.
pub fn search_hits(
    conn: &Connection,
    query: &str,
    chat: Option<&str>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    limit: usize,
) -> Result<SearchResults> {
    let long = query.chars().count() >= 3;
    let term = if long {
        format!("\"{}\"", query.replace('"', "\"\""))
    } else {
        query.to_string()
    };
    // Long queries join the FTS index so SQLite's snippet() can highlight the
    // match; short queries fall back to LIKE plus make_snippet().
    let (count_sql, sql) = if long {
        (
            format!(
                "SELECT count(*) FROM messages m JOIN chats c USING(chat_key) JOIN messages_fts ON messages_fts.rowid=m.id WHERE messages_fts MATCH :term AND {CHAT_FILTER} AND {DATE_FILTER}"
            ),
            format!(
                "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id, snippet(messages_fts, 0, '[', ']', '…', 16) FROM messages m JOIN chats c USING(chat_key) JOIN messages_fts ON messages_fts.rowid=m.id WHERE messages_fts MATCH :term AND {CHAT_FILTER} AND {DATE_FILTER} ORDER BY m.ts_ms ASC,m.id ASC LIMIT :limit"
            ),
        )
    } else {
        (
            format!(
                "SELECT count(*) FROM messages m JOIN chats c USING(chat_key) WHERE m.body LIKE '%' || :term || '%' AND {CHAT_FILTER} AND {DATE_FILTER}"
            ),
            format!(
                "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id, NULL FROM messages m JOIN chats c USING(chat_key) WHERE m.body LIKE '%' || :term || '%' AND {CHAT_FILTER} AND {DATE_FILTER} ORDER BY m.ts_ms ASC,m.id ASC LIMIT :limit"
            ),
        )
    };
    let total: i64 = conn.query_row(
        &count_sql,
        rusqlite::named_params! { ":term": term, ":chat": chat, ":since": since_ms, ":until": until_ms },
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::named_params! {
            ":term": term,
            ":chat": chat,
            ":since": since_ms,
            ":until": until_ms,
            ":limit": i64::try_from(limit).unwrap_or(i64::MAX),
        },
        |r| Ok((map_message(r)?, r.get::<_, Option<String>>(7)?)),
    )?;
    let mut hits = Vec::new();
    for row in rows {
        let (message, snippet) = row?;
        let snippet = snippet.unwrap_or_else(|| make_snippet(&message.body, query));
        hits.push(SearchHit { message, snippet });
    }
    Ok(SearchResults {
        total: usize::try_from(total).unwrap_or(0),
        hits,
    })
}

/// JST date-range filter; `:since` is inclusive, `:until` is exclusive,
/// and a NULL bound leaves that side open.
const DATE_FILTER: &str =
    "(:since IS NULL OR m.ts_ms >= :since) AND (:until IS NULL OR m.ts_ms < :until)";

/// LIKE substring match on chat name or key; `:chat` NULL matches every chat.
const CHAT_FILTER: &str = "(:chat IS NULL OR c.chat_name LIKE '%' || :chat || '%' OR c.chat_key LIKE '%' || :chat || '%')";

fn map_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        chat_key: r.get(0)?,
        chat_name: r.get(1)?,
        ts_ms: r.get(2)?,
        sender: r.get(3)?,
        body: r.get(4)?,
        source: r.get(5)?,
        source_id: r.get(6)?,
    })
}

/// All messages of the chats matching `chat` (substring of name or key; `None`
/// = every chat) within `[since_ms, until_ms)` (either bound `None` = open),
/// oldest first.
pub fn export_messages(
    conn: &Connection,
    chat: Option<&str>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT m.chat_key,c.chat_name,m.ts_ms,m.sender,m.body,m.source,m.source_id FROM messages m JOIN chats c USING(chat_key) WHERE {CHAT_FILTER} AND {DATE_FILTER} ORDER BY m.ts_ms ASC,m.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::named_params! { ":chat": chat, ":since": since_ms, ":until": until_ms },
        map_message,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dedup_and_search() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let (name, messages) = crate::export::parse_export(
            "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:12\tBob\t明日は雨らしい",
        )
        .unwrap();
        let chat = ChatInfo {
            chat_key: format!("export:{name}"),
            chat_name: name,
            chat_type: String::new(),
        };
        assert_eq!(import(&mut conn, &chat, &messages).unwrap(), 1);
        assert_eq!(import(&mut conn, &chat, &messages).unwrap(), 0);
        for query in ["雨ら", "明日は"] {
            assert_eq!(search(&conn, query, None, 50).unwrap().len(), 1);
        }
        assert_eq!(search(&conn, "明日は", Some("Alice"), 50).unwrap().len(), 1);
        assert!(search(&conn, "雨ら", Some("Bob"), 50).unwrap().is_empty());
        for query in ["\" OR *", "hello\"world", "***", ""] {
            search(&conn, query, None, 50).unwrap();
        }
        let count: i64 = conn
            .query_row("SELECT count(*) FROM messages_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
    #[test]
    fn failed_import_rolls_back_message_and_fts() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let (name, mut messages) = crate::export::parse_export(
            "[LINE] Aliceとのトーク履歴\n2025/10/31(金)\n09:12\tBob\thello",
        )
        .unwrap();
        let chat = ChatInfo {
            chat_key: format!("export:{name}"),
            chat_name: name,
            chat_type: String::new(),
        };
        let mut bad = messages[0].clone();
        bad.chat_key = "missing".into();
        messages.push(bad);
        assert!(import(&mut conn, &chat, &messages).is_err());
        for table in ["messages", "messages_fts", "chats"] {
            let count: i64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }
    }

    #[test]
    fn search_hits_reports_total_before_limit_and_snippets() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let chat = ChatInfo {
            chat_key: "export:Alice".into(),
            chat_name: "Alice".into(),
            chat_type: String::new(),
        };
        let base = 1_761_869_520_000;
        import(
            &mut conn,
            &chat,
            &[
                message(&chat, base, "明日は雨らしいので傘を持っていく"),
                message(&chat, base + 60_000, "明日は晴れらしい"),
                message(&chat, base + 120_000, "関係ない話"),
            ],
        )
        .unwrap();
        // Total counts all matches even when limit truncates the hits.
        let results = search_hits(&conn, "明日は", None, None, None, 1).unwrap();
        assert_eq!(results.total, 2);
        assert_eq!(results.hits.len(), 1);
        // FTS5 snippet() wraps the match in [ ].
        assert!(
            results.hits[0].snippet.contains("[明日は]"),
            "snippet: {}",
            results.hits[0].snippet
        );
        // Short LIKE queries get a Rust-built snippet with the same markers.
        let short = search_hits(&conn, "雨ら", None, None, None, 50).unwrap();
        assert_eq!(short.total, 1);
        assert!(short.hits[0].snippet.contains("[雨ら]"));
        // Chat filter applies to the total as well.
        assert_eq!(
            search_hits(&conn, "明日は", Some("Bob"), None, None, 50)
                .unwrap()
                .total,
            0
        );
    }

    #[test]
    fn search_hits_filters_by_jst_date_range() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let chat = ChatInfo {
            chat_key: "export:Alice".into(),
            chat_name: "Alice".into(),
            chat_type: String::new(),
        };
        // JST boundaries for 2025-10-31: [10-31 00:00 JST, 11-01 00:00 JST).
        let day_start = crate::model::jst_day_start_ms("2025-10-31").unwrap();
        let next_day = crate::model::jst_day_start_ms("2025-11-01").unwrap();
        import(
            &mut conn,
            &chat,
            &[
                message(&chat, day_start - 1, "明日は前日"),
                message(&chat, day_start, "明日は当日始端"),
                message(&chat, next_day - 1, "明日は当日終端"),
                message(&chat, next_day, "明日は翌日"),
            ],
        )
        .unwrap();
        // --since 2025-10-31 --until 2025-10-31: both JST bounds inclusive
        // as calendar dates; the first and last instants of the day match.
        let both = search_hits(&conn, "明日は", None, Some(day_start), Some(next_day), 50).unwrap();
        assert_eq!(both.total, 2);
        assert_eq!(both.hits[0].message.body, "明日は当日始端");
        assert_eq!(both.hits[1].message.body, "明日は当日終端");
        // Open-ended bounds.
        assert_eq!(
            search_hits(&conn, "明日は", None, Some(day_start), None, 50)
                .unwrap()
                .total,
            3
        );
        assert_eq!(
            search_hits(&conn, "明日は", None, None, Some(next_day), 50)
                .unwrap()
                .total,
            3
        );
        assert_eq!(
            search_hits(&conn, "明日は", None, None, None, 50)
                .unwrap()
                .total,
            4
        );
    }

    #[test]
    fn make_snippet_windows_and_marks_truncation() {
        let body = "あいうえおかきくけこさしすせそたちつてとなにぬねの明日は雨らしいはひふへほまみむめもやゆよらりるれろわをん";
        let snippet = make_snippet(body, "明日は");
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(snippet.contains("[明日は]"));
        assert_eq!(make_snippet("明日は雨", "明日は"), "[明日は]雨");
        // No exact occurrence: head of the body, truncated with ….
        assert!(make_snippet(&"x".repeat(100), "zzz").ends_with('…'));
    }

    fn message(chat: &ChatInfo, ts_ms: i64, body: &str) -> Message {
        Message {
            chat_key: chat.chat_key.clone(),
            chat_name: chat.chat_name.clone(),
            ts_ms,
            sender: "Bob".into(),
            body: body.into(),
            source: "export".into(),
            source_id: None,
        }
    }

    #[test]
    fn export_messages_orders_and_filters() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let alice = ChatInfo {
            chat_key: "export:Alice".into(),
            chat_name: "Alice".into(),
            chat_type: String::new(),
        };
        let group = ChatInfo {
            chat_key: "c0123abcd".into(),
            chat_name: "Fictional Group".into(),
            chat_type: "GROUP".into(),
        };
        let base = 1_761_869_520_000; // 2025-10-31 09:12 JST
        // Inserted out of order; the same-ms pair must fall back to id order.
        import(
            &mut conn,
            &alice,
            &[
                message(&alice, base + 60_000, "second"),
                message(&alice, base, "first"),
            ],
        )
        .unwrap();
        import(
            &mut conn,
            &group,
            &[message(&group, base - 86_400_000, "earlier")],
        )
        .unwrap();

        let all = export_messages(&conn, None, None, None).unwrap();
        let bodies: Vec<&str> = all.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["earlier", "first", "second"]);
        assert_eq!(all[1].chat_name, "Alice");

        let filtered = export_messages(&conn, Some("Alice"), None, None).unwrap();
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|m| m.chat_key == "export:Alice"));
        // Matching also works on the chat key, like the search --chat filter.
        assert_eq!(
            export_messages(&conn, Some("c0123"), None, None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            export_messages(&conn, Some("Group"), None, None)
                .unwrap()
                .len(),
            1
        );
        assert!(
            export_messages(&conn, Some("Nobody"), None, None)
                .unwrap()
                .is_empty()
        );

        // Date range: [since, until) — since inclusive, until exclusive.
        let ranged = export_messages(&conn, None, Some(base), Some(base + 60_000)).unwrap();
        let bodies: Vec<&str> = ranged.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["first"]);
        let since_only = export_messages(&conn, None, Some(base), None).unwrap();
        assert_eq!(since_only.len(), 2);
        let until_only = export_messages(&conn, None, None, Some(base)).unwrap();
        let bodies: Vec<&str> = until_only.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["earlier"]);
        // The range composes with the chat filter.
        let alice_ranged = export_messages(&conn, Some("Alice"), Some(base + 1), None).unwrap();
        assert_eq!(alice_ranged.len(), 1);
        assert_eq!(alice_ranged[0].body, "second");
    }
}
